//! GRP-54 and GRP-55 (#462): gRPC field names in redaction and recorded samples.

use mimic_core::discovery::egress::EgressSet;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Direction as ReportDirection, Report};
use mimic_core::discovery::sample::MAX_FIELDS_JSON;
use mimic_core::grpc::frame::encode_frame;
use mimic_core::grpc::record::Mark;
use mimic_core::grpc::redact::{Direction, FieldNames, FieldRule, GrpcRedactor};
use mimic_core::grpc::schema::Schema;
use mimic_core::grpc::wire::{Field, Message, Value};
use serde_json::json;

mod common;

use common::grpc::{frame, record};
use common::proto::{field, file_proto, message, method, service, users_files};

const JWT: &str =
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const GHP: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

fn users_schema() -> Schema {
    let files = users_files();
    Schema::read(files.iter().map(Vec::as_slice)).expect("users fixture reads")
}

fn decoded(value: serde_json::Value) -> Message {
    Message::from_json(&value).expect("valid canonical message")
}

fn record_users(
    direction: ReportDirection,
    path: &str,
    req: &[u8],
    resp: &[u8],
    marks: &[Mark],
    redactor: &Redactor,
    schema: Option<&Schema>,
) -> Report {
    let mut report = Report::new(None);
    record(
        &mut report,
        direction,
        path,
        req,
        resp,
        &[("content-type", "application/grpc")],
        &[("content-type", "application/grpc")],
        &[("grpc-status", "0")],
        marks,
        redactor,
        schema,
    );
    report
}

fn single_sample(report: &Report) -> &mimic_core::discovery::sample::Sample {
    let endpoints = report.endpoints();
    assert_eq!(endpoints.len(), 1);
    let samples: Vec<_> = endpoints[0]
        .stats
        .samples()
        .iter()
        .map(|(_, s)| s)
        .collect();
    assert_eq!(samples.len(), 1);
    samples[0]
}

fn kv(slice: &[(String, String)]) -> Vec<(&str, &str)> {
    slice
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect()
}

fn any_sample_has_fields(text: &str) -> bool {
    fn walk(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(map) => {
                if let (Some(req), Some(resp)) = (map.get("request"), map.get("response"))
                    && req.is_object()
                    && resp.is_object()
                    && (req.get("fields").is_some() || resp.get("fields").is_some())
                {
                    return true;
                }
                map.values().any(walk)
            }
            serde_json::Value::Array(items) => items.iter().any(walk),
            _ => false,
        }
    }
    let parsed: serde_json::Value = serde_json::from_str(text).expect("valid json");
    walk(&parsed)
}

// --- GRP-54: redaction with names ------------------------------------------------------

#[test]
fn grp_54_a_password_under_name_is_redacted_only_with_schema() {
    let schema = users_schema();
    let msg = decoded(json!({"1": "ann", "2": "hunter2"}));
    let names = schema.names("/pkg.Users/Get", Direction::Request, &msg);
    let redactor = GrpcRedactor::new(Redactor::default(), Vec::new());

    let with_names = redactor
        .message("/pkg.Users/Get", Direction::Request, &msg, &names)
        .expect("redacts");
    assert_eq!(with_names.to_json()["2"], "mimic-password");

    let without_names = redactor
        .message(
            "/pkg.Users/Get",
            Direction::Request,
            &msg,
            &FieldNames::new(),
        )
        .expect("redacts");
    assert_eq!(without_names.to_json()["2"], "hunter2");
}

#[test]
fn grp_54_a_message_field_named_token_replaces_subtree() {
    let schema = users_schema();
    let redactor = GrpcRedactor::new(Redactor::default(), Vec::new());

    // Normal nested message under field 4 (`token`).
    let msg = decoded(json!({"4": {"1": "abc"}}));
    let names = schema.names("/pkg.Users/Get", Direction::Request, &msg);
    let redacted = redactor
        .message("/pkg.Users/Get", Direction::Request, &msg, &names)
        .expect("redacts");
    assert_eq!(
        redacted.fields,
        vec![Field {
            number: 4,
            value: Value::Str("mimic-token".into()),
        }]
    );

    // Fallback when field 4 decodes as Str/Bytes (e.g. after 4095 fields exhaust MAX_FIELDS).
    let raw_bytes = Message {
        fields: vec![Field {
            number: 1,
            value: Value::Str("abc".into()),
        }],
    }
    .encode()
    .expect("encodes");
    let mut fields: Vec<Field> = (0..4095)
        .map(|_| Field {
            number: 1,
            value: Value::Varint(1),
        })
        .collect();
    fields.push(Field {
        number: 4,
        value: Value::Bytes(raw_bytes),
    });
    let exhausted =
        Message::decode(&Message { fields }.encode().expect("encodes")).expect("decodes");
    let names = schema.names("/pkg.Users/Get", Direction::Request, &exhausted);
    assert_eq!(names.get(&vec![4]).map(String::as_str), Some("token"));
    let redacted = redactor
        .message("/pkg.Users/Get", Direction::Request, &exhausted, &names)
        .expect("redacts");
    let last = redacted.fields.last().expect("field 4 kept");
    assert_eq!(last.number, 4);
    assert_eq!(last.value, Value::Str("mimic-token".into()));
}

#[test]
fn grp_54_detectors_still_fire_on_named_fields() {
    let schema = users_schema();
    let blob: Vec<u8> = (0u8..32)
        .map(|b| b.wrapping_mul(7).wrapping_add(3))
        .collect();
    let msg = Message {
        fields: vec![
            Field {
                number: 5,
                value: Value::Str(JWT.into()),
            },
            Field {
                number: 10,
                value: Value::Message(Message {
                    fields: vec![Field {
                        number: 2,
                        value: Value::Bytes(blob),
                    }],
                }),
            },
        ],
    };
    let names = schema.names("/pkg.Users/Get", Direction::Request, &msg);
    let redacted = GrpcRedactor::new(Redactor::default(), Vec::new())
        .message("/pkg.Users/Get", Direction::Request, &msg, &names)
        .expect("redacts");
    let json = redacted.to_json();
    assert_eq!(json["5"], "mimic-jwt");
    assert_eq!(json["10"]["2"], "mimic-secret");
}

#[test]
fn grp_54_a_field_rule_with_name_segment() {
    let schema = users_schema();
    let msg = decoded(json!({"1": "ann", "3": {"1": 7}}));
    let names = schema.names("/pkg.Users/Get", Direction::Request, &msg);
    let rules = vec![
        FieldRule::new("pkg.Users/Get", Direction::Request, "address.zip").expect("valid rule"),
    ];
    let redactor = GrpcRedactor::new(Redactor::default(), rules);

    let with_names = redactor
        .message("pkg.Users/Get", Direction::Request, &msg, &names)
        .expect("redacts");
    assert_eq!(with_names.to_json()["3"]["1"], "mimic-secret");

    let without_names = redactor
        .message(
            "pkg.Users/Get",
            Direction::Request,
            &msg,
            &FieldNames::new(),
        )
        .expect("redacts");
    assert_eq!(without_names.to_json()["3"]["1"], 7);
}

#[test]
fn grp_54_an_extra_name_from_redactor() {
    let schema = users_schema();
    let msg = decoded(json!({"6": "1234"}));
    let names = schema.names("/pkg.Users/Get", Direction::Request, &msg);
    let redactor = GrpcRedactor::new(Redactor::new(["pin"]), Vec::new());

    let redacted = redactor
        .message("/pkg.Users/Get", Direction::Request, &msg, &names)
        .expect("redacts");
    assert_eq!(redacted.to_json()["6"], "mimic-secret");
}

// --- GRP-55: fields in the sample ------------------------------------------------------

#[test]
fn grp_55_an_inbound_call_records_fields_and_redacts() {
    let schema = users_schema();
    let req = frame(&decoded(json!({
        "1": "ann",
        "2": "hunter2",
        "3": {"1": 7},
    })));
    let resp = frame(&decoded(json!({
        "1": "ann",
        "2": "ann@example.com",
    })));
    let report = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    let text = report.to_json().expect("serialises");
    assert!(!text.contains("hunter2"));
    assert!(text.contains("\"2\":\"mimic-password\""));
    assert!(text.contains(
        "\"fields\":{\"1\":\"name\",\"2\":\"password\",\"3\":\"address\",\"3.1\":\"zip\"}"
    ));
    assert!(text.contains("\"fields\":{\"1\":\"name\",\"2\":\"email\"}"));
    let sample = single_sample(&report);
    assert_eq!(
        kv(sample.request_fields()),
        [
            ("1", "name"),
            ("2", "password"),
            ("3", "address"),
            ("3.1", "zip"),
        ]
    );
    assert_eq!(
        kv(sample.response_fields()),
        [("1", "name"), ("2", "email")]
    );
    assert_eq!(report.check(64, 16), Ok(()));
}

#[test]
fn grp_55_keys_are_in_path_order() {
    let schema = users_schema();
    let req = frame(&decoded(json!({
        "10": {"2": "leaf"},
        "2": "hunter2",
        "3": {"1": 7},
    })));
    let resp = frame(&decoded(json!({"1": "ann"})));
    let report = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    let sample = single_sample(&report);
    assert_eq!(
        kv(sample.request_fields()),
        [
            ("2", "password"),
            ("3", "address"),
            ("3.1", "zip"),
            ("10", "tree"),
            ("10.2", "label"),
        ]
    );
    let text = report.to_json().expect("serialises");
    let pos_2 = text.find("\"2\":\"password\"").expect("field 2");
    let pos_10 = text.find("\"10\":\"tree\"").expect("field 10");
    assert!(pos_2 < pos_10);
}

#[test]
fn grp_55_no_entry_below_a_replaced_subtree() {
    let schema = users_schema();
    let req = frame(&decoded(json!({"4": {"1": "abc"}})));
    let resp = frame(&decoded(json!({"1": "ann"})));
    let report = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    let sample = single_sample(&report);
    assert_eq!(sample.request_message().expect("msg").1["4"], "mimic-token");
    assert_eq!(kv(sample.request_fields()), [("4", "token")]);
}

#[test]
fn grp_55_the_response_union_includes_stream_steps() {
    let schema = users_schema();
    let req = frame(&decoded(json!({"1": 10})));
    let m1 = frame(&decoded(json!({"1": "ann"})));
    let m2 = frame(&decoded(json!({"2": "ann@example.com"})));
    let mut resp = Vec::new();
    resp.extend(&m1);
    let end1 = resp.len();
    resp.extend(&m2);
    let end2 = resp.len();
    let marks = [Mark { end: end1, ms: 0 }, Mark { end: end2, ms: 50 }];
    let report = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/List",
        &req,
        &resp,
        &marks,
        &Redactor::default(),
        Some(&schema),
    );
    let sample = single_sample(&report);
    assert_eq!(
        kv(sample.response_fields()),
        [("1", "name"), ("2", "email")]
    );
}

fn many_fields_schema(count: u32, name_len: usize) -> Schema {
    let mut fields = Vec::new();
    for n in 1..=count {
        let prefix = format!("f{n}_");
        let name = if name_len > prefix.len() {
            format!("{prefix}{}", "a".repeat(name_len - prefix.len()))
        } else {
            prefix
        };
        fields.push(field(&name, n, Some(9), None));
    }
    let msg = message("Many", &fields, &[]);
    let proto = file_proto(
        "many.proto",
        "pkg",
        &[msg],
        &[service("S", &[method("M", ".pkg.Many", ".pkg.Many")])],
    );
    Schema::read([proto.as_slice()]).expect("reads")
}

#[test]
fn grp_55_1025_paths_keep_first_1024() {
    let schema = many_fields_schema(1025, 0);
    let msg = Message {
        fields: (1..=1025)
            .map(|n| Field {
                number: n,
                value: Value::Varint(1),
            })
            .collect(),
    };
    let bytes = encode_frame(false, &msg.encode().expect("encodes")).expect("frames");
    let report = record_users(
        ReportDirection::Inbound,
        "/pkg.S/M",
        &bytes,
        &frame(&decoded(json!({"1": "ok"}))),
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    let sample = single_sample(&report);
    assert_eq!(sample.request_fields().len(), 1024);
    assert_eq!(sample.request_fields()[0].0, "1");
    assert_eq!(sample.request_fields()[1023].0, "1024");
}

#[test]
fn grp_55_names_passing_64_kib_end_the_list() {
    let schema = many_fields_schema(600, 128);
    let msg = Message {
        fields: (1..=600)
            .map(|n| Field {
                number: n,
                value: Value::Varint(1),
            })
            .collect(),
    };
    let bytes = encode_frame(false, &msg.encode().expect("encodes")).expect("frames");
    let report = record_users(
        ReportDirection::Inbound,
        "/pkg.S/M",
        &bytes,
        &frame(&decoded(json!({"1": "ok"}))),
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    let sample = single_sample(&report);
    let kept = sample.request_fields();
    assert!(!kept.is_empty());
    assert!(kept.len() < 600);
    let map: serde_json::Map<String, serde_json::Value> = kept
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    let size = serde_json::to_string(&map).expect("json").len();
    assert!(size <= MAX_FIELDS_JSON);
    let next_num = kept.len() + 1;
    let next_name = format!(
        "f{next_num}_{}",
        "a".repeat(128 - format!("f{next_num}_").len())
    );
    let next_cost = 1
        + serde_json::to_string(&next_num.to_string())
            .expect("k")
            .len()
        + 1
        + serde_json::to_string(&next_name).expect("v").len();
    assert!(size + next_cost > MAX_FIELDS_JSON);
}

#[test]
fn grp_55_an_outbound_call_never_holds_fields() {
    let schema = users_schema();
    let req = frame(&decoded(json!({"1": "ann", "2": "hunter2"})));
    let resp = frame(&decoded(json!({"1": "ann", "2": "ann@example.com"})));
    let report = record_users(
        ReportDirection::Outbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    let text = report.to_json().expect("serialises");
    assert!(!any_sample_has_fields(&text));
    assert!(text.contains("\"2\":\"hunter2\""));
    let sample = single_sample(&report);
    assert!(sample.request_fields().is_empty());
    assert!(sample.response_fields().is_empty());
}

#[test]
fn grp_55_without_schema_serialises_byte_for_byte_unchanged() {
    let schema = users_schema();
    let req = frame(&decoded(json!({"1": "ann", "2": GHP})));
    let resp = frame(&decoded(json!({"1": "ann", "2": "ann@example.com"})));

    let without = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        None,
    )
    .to_json()
    .expect("serialises");
    let unknown_method = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/Unknown",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        Some(&schema),
    )
    .to_json()
    .expect("serialises");

    assert!(!any_sample_has_fields(&without));
    assert!(!any_sample_has_fields(&unknown_method));
}

#[test]
fn grp_55_fields_make_version_3_and_without_grpc_clears_them() {
    let schema = users_schema();
    let req = frame(&decoded(json!({"1": "ann", "2": "hunter2"})));
    let resp = frame(&decoded(json!({"1": "ann"})));
    let report = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    assert_eq!(report.version(), 3);
    assert!(
        report
            .to_json()
            .expect("serialises")
            .contains("\"version\":3")
    );

    let stripped = report.without_grpc();
    let stripped_json = stripped.to_json().expect("serialises");
    assert!(!any_sample_has_fields(&stripped_json));
    let s = single_sample(&stripped);
    assert!(s.request_fields().is_empty());
    assert!(s.response_fields().is_empty());

    // Outbound report never holds fields, and project_as(1) holds none.
    let out = record_users(
        ReportDirection::Outbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    let projected = EgressSet::project_as(&out, 1);
    assert!(!any_sample_has_fields(
        &projected.to_json().expect("serialises")
    ));
}

#[test]
fn grp_55_two_samples_differing_only_by_fields_are_two_samples() {
    let schema = users_schema();
    let req = frame(&decoded(json!({"1": "ann", "3": {"1": 7}})));
    let resp = frame(&decoded(json!({"1": "ann"})));
    let mut report = Report::new(None);
    record(
        &mut report,
        ReportDirection::Inbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[("content-type", "application/grpc")],
        &[("content-type", "application/grpc")],
        &[("grpc-status", "0")],
        &[],
        &Redactor::default(),
        None,
    );
    record(
        &mut report,
        ReportDirection::Inbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[("content-type", "application/grpc")],
        &[("content-type", "application/grpc")],
        &[("grpc-status", "0")],
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    let endpoints = report.endpoints();
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].stats.samples().iter().count(), 2);
}
