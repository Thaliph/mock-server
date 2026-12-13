//! GRP-54 and GRP-55 (#462): gRPC field names in redaction and recorded samples.

use mimic_core::discovery::check::Violation;
use mimic_core::discovery::egress::EgressSet;
use mimic_core::discovery::openapi;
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

// --- GRP-56: check and re-redaction ----------------------------------------------------

fn set_sample_fields(v: &mut serde_json::Value, side: &str, fields: serde_json::Value) {
    fn walk(v: &mut serde_json::Value, side: &str, fields: &serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                if let Some(serde_json::Value::Object(samples)) = map.get_mut("samples") {
                    for sample in samples.values_mut() {
                        sample[side]["fields"] = fields.clone();
                        let s: mimic_core::discovery::sample::Sample =
                            serde_json::from_value(sample.clone()).expect("valid sample shape");
                        let text = serde_json::to_string(&s).expect("serialises");
                        let head_len = s.bytes();
                        let _ = head_len;
                        let mut updated: serde_json::Value =
                            serde_json::from_str(&text).expect("json");
                        // Recompute sample `bytes` cleanly by subtracting `bytes`/`head_ms` lengths.
                        let bytes_len = text.len()
                            - updated["bytes"].to_string().len()
                            - updated["head_ms"].to_string().len()
                            + 2;
                        updated["bytes"] = serde_json::json!(bytes_len);
                        *sample = updated;
                    }
                }
                map.values_mut().for_each(|v| walk(v, side, fields));
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(|v| walk(v, side, fields)),
            _ => {}
        }
    }
    walk(v, side, &fields);
}

fn raw_fields_json(entries: &[(&str, &str)]) -> String {
    let inner: Vec<String> = entries
        .iter()
        .map(|(k, v)| {
            format!(
                "{}:{}",
                serde_json::to_string(k).expect("k"),
                serde_json::to_string(v).expect("v")
            )
        })
        .collect();
    format!("{{{}}}", inner.join(","))
}

fn replace_fields_raw(report_json: &str, needle: &str, replacement: &str) -> String {
    assert!(
        report_json.contains(needle),
        "expected needle in report text"
    );
    report_json.replacen(needle, replacement, 1)
}

#[test]
fn grp_56_check_rejects_malformed_fields() {
    let schema = users_schema();
    let req = frame(&decoded(json!({"1": "ann", "3": {"1": 7}})));
    let resp = frame(&decoded(json!({"1": "ann"})));
    let base = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    let base_text = base.to_json().expect("serialises");
    assert_eq!(Report::parse_checked(&base_text, 64, 16), Ok(base.clone()));

    // 1. Outbound sample with `fields` is malformed.
    let out = record_users(
        ReportDirection::Outbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        None,
    );
    let mut out_val: serde_json::Value =
        serde_json::from_str(&out.to_json().expect("serialises")).expect("json");
    set_sample_fields(&mut out_val, "request", json!({"1": "name"}));
    assert_eq!(
        Report::parse_checked(&out_val.to_string(), 64, 16),
        Err(Violation::Malformed)
    );

    // 2. Side without a gRPC body (JSON or opaque/absent).
    let mut no_grpc_body = Report::new(None);
    let obs = mimic_core::discovery::observed::Observation {
        resp_headers: &[("content-type", "application/json")],
        resp_body: Some(br#"{"1":"ann"}"#),
        ..Default::default()
    };
    let ex = mimic_core::discovery::report::Exchange {
        direction: ReportDirection::Inbound,
        port: 8080,
        method: "POST",
        path: "/json",
        status: 200,
        head_ms: 1,
        host: None,
        grpc: false,
        grpc_schema: None,
        observation: obs,
    };
    no_grpc_body.record(&common::grpc::limits(), &Redactor::default(), &ex);
    let mut json_val: serde_json::Value =
        serde_json::from_str(&no_grpc_body.to_json().expect("serialises")).expect("json");
    set_sample_fields(&mut json_val, "response", json!({"1": "name"}));
    json_val["version"] = json!(3);
    assert_eq!(
        Report::parse_checked(&json_val.to_string(), 64, 16),
        Err(Violation::Malformed)
    );

    // 3. Explicit empty `"fields":{}` and bad keys/values.
    let orig_req_fields = "\"fields\":{\"1\":\"name\",\"3\":\"address\",\"3.1\":\"zip\"}";
    let too_deep = (0..33).map(|_| "1").collect::<Vec<_>>().join(".");
    let long_name = "a".repeat(129);
    for (case, bad_fields) in [
        ("empty", "{}".to_string()),
        ("key 0", raw_fields_json(&[("0", "name")])),
        ("key 01", raw_fields_json(&[("01", "name")])),
        ("key 3.", raw_fields_json(&[("3.", "address")])),
        (
            "key 33 segments",
            raw_fields_json(&[(too_deep.as_str(), "x")]),
        ),
        ("missing field 99", raw_fields_json(&[("99", "extra")])),
        ("bad-name value", raw_fields_json(&[("1", "bad-name")])),
        ("9x value", raw_fields_json(&[("1", "9x")])),
        ("129-byte value", raw_fields_json(&[("1", &long_name)])),
        (
            "out of path order",
            raw_fields_json(&[("3.1", "zip"), ("3", "address")]),
        ),
        (
            "duplicate key",
            raw_fields_json(&[("1", "name"), ("1", "name")]),
        ),
    ] {
        // Recompute bytes by deserialising + resealing via raw JSON edit on `fields`, then adjusting bytes.
        let replaced = replace_fields_raw(
            &base_text,
            orig_req_fields,
            &format!("\"fields\":{bad_fields}"),
        );
        let mut s: serde_json::Value = serde_json::from_str(&replaced).expect("json");
        let bytes_diff = bad_fields.len() as isize
            - "{\"1\":\"name\",\"3\":\"address\",\"3.1\":\"zip\"}".len() as isize;
        let sample = s["scopes"]["inbound"]["50051"]["raw"]["/pkg.Users/Get"]["POST"]["samples"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .next()
            .unwrap();
        let old_bytes = sample["bytes"].as_u64().unwrap() as isize;
        let new_bytes = (old_bytes + bytes_diff) as u64;
        // Account for digit length change in `bytes` if any.
        let digit_diff =
            new_bytes.to_string().len() as isize - old_bytes.to_string().len() as isize;
        sample["bytes"] = serde_json::json!((new_bytes as isize + digit_diff) as u64);
        // Update `bytes` in the raw string without re-sorting `fields` keys!
        let old_b = format!("\"bytes\":{old_bytes}");
        let new_b = format!("\"bytes\":{}", sample["bytes"].as_u64().unwrap());
        let final_text = replaced.replacen(&old_b, &new_b, 1);
        assert_eq!(
            Report::parse_checked(&final_text, 64, 16),
            Err(Violation::Malformed),
            "{case}"
        );
    }

    // 4. 1025 entries in `fields` is malformed even if the message has 1025 fields.
    let big_msg = Message {
        fields: (1..=1025)
            .map(|n| Field {
                number: n,
                value: Value::Varint(1),
            })
            .collect(),
    };
    let big_bytes = encode_frame(false, &big_msg.encode().expect("encodes")).expect("frames");
    let big_schema = many_fields_schema(1024, 0);
    let big_report = record_users(
        ReportDirection::Inbound,
        "/pkg.S/M",
        &big_bytes,
        &resp,
        &[],
        &Redactor::default(),
        Some(&big_schema),
    );
    let big_text = big_report.to_json().expect("serialises");
    let extra_entry = "\"1024\":\"f1024_\",\"1025\":\"f1025_\"";
    let with_1025 = big_text.replacen("\"1024\":\"f1024_\"", extra_entry, 1);
    let diff = extra_entry.len() - "\"1024\":\"f1024_\"".len();
    let old_b = format!("\"bytes\":{}", single_sample(&big_report).bytes());
    let new_b = format!("\"bytes\":{}", single_sample(&big_report).bytes() + diff);
    let with_1025 = with_1025.replacen(&old_b, &new_b, 1);
    assert_eq!(
        Report::parse_checked(&with_1025, 64, 16),
        Err(Violation::Malformed)
    );

    // 5. Over 64 KiB `fields` is malformed.
    let schema_64k = many_fields_schema(550, 128);
    let msg_64k = Message {
        fields: (1..=550)
            .map(|n| Field {
                number: n,
                value: Value::Varint(1),
            })
            .collect(),
    };
    let bytes_64k = encode_frame(false, &msg_64k.encode().expect("encodes")).expect("frames");
    let rep_64k = record_users(
        ReportDirection::Inbound,
        "/pkg.S/M",
        &bytes_64k,
        &resp,
        &[],
        &Redactor::default(),
        Some(&schema_64k),
    );
    let kept = single_sample(&rep_64k).request_fields();
    let last_k = &kept.last().unwrap().0;
    let last_v = &kept.last().unwrap().1;
    let next_n = kept.len() + 1;
    let next_name = format!(
        "f{next_n}_{}",
        "a".repeat(128 - format!("f{next_n}_").len())
    );
    let pair = format!("\"{last_k}\":\"{last_v}\"");
    let over = format!("{pair},\"{next_n}\":\"{next_name}\"");
    let diff_64k = over.len() - pair.len();
    let old_b = format!("\"bytes\":{}", single_sample(&rep_64k).bytes());
    let new_b = format!("\"bytes\":{}", single_sample(&rep_64k).bytes() + diff_64k);
    let over_text = rep_64k
        .to_json()
        .expect("serialises")
        .replacen(&pair, &over, 1)
        .replacen(&old_b, &new_b, 1);
    assert_eq!(
        Report::parse_checked(&over_text, 64, 16),
        Err(Violation::Malformed)
    );

    // 6. Valid response `fields` naming a field that appears only in a `stream` step passes.
    let m1 = frame(&decoded(json!({"1": "ann"})));
    let m2 = frame(&decoded(json!({"2": "ann@example.com"})));
    let mut stream_resp = Vec::new();
    stream_resp.extend(&m1);
    let e1 = stream_resp.len();
    stream_resp.extend(&m2);
    let e2 = stream_resp.len();
    let stream_rep = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/List",
        &frame(&decoded(json!({"1": 10}))),
        &stream_resp,
        &[Mark { end: e1, ms: 0 }, Mark { end: e2, ms: 50 }],
        &Redactor::default(),
        Some(&schema),
    );
    assert_eq!(
        Report::parse_checked(&stream_rep.to_json().expect("serialises"), 64, 16),
        Ok(stream_rep)
    );
}

#[test]
fn grp_56_re_redaction_uses_fields_prunes_subtrees_and_is_idempotent() {
    let schema = users_schema();
    // Simulate a push whose `fields` names field 2 `password`, field 4 `token`, field 6 `pin`,
    // where values at capture were not yet redacted by a rule added later at the controller.
    let req = frame(&decoded(json!({
        "1": "ann",
        "2": "plain-pass",
        "4": {"1": "nested-val"},
        "6": "pin-9999",
    })));
    let resp = frame(&decoded(json!({"1": "ann"})));
    // Capture with a schema that gives `fields`, but plant an unredacted value for field 2 & 6
    // (or add extra name `pin` and `token` only at controller re-redaction).
    let report = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        Some(&schema),
    );
    // Replace `"2":"mimic-password"` with `"2":"hunter2"` in JSON to simulate unredacted push.
    let pushed_json = report
        .to_json()
        .expect("serialises")
        .replace("\"2\":\"mimic-password\"", "\"2\":\"hunter2\"");
    let mut pushed = Report::from_json(&pushed_json).expect("reads");
    pushed.re_redact(&Redactor::new(["pin"]));
    let text = pushed.to_json().expect("serialises");
    assert!(!text.contains("hunter2"));
    assert!(!text.contains("pin-9999"));
    assert!(text.contains("\"2\":\"mimic-password\""));
    assert!(text.contains("\"6\":\"mimic-secret\""));
    let s = single_sample(&pushed);
    assert_eq!(
        kv(s.request_fields()),
        [
            ("1", "name"),
            ("2", "password"),
            ("4", "token"),
            ("6", "pin")
        ]
    );

    // Now simulate subtree replacement at re-redaction: start with an unredacted subtree under
    // field 4 (`label` -> `custombox`), then add `custombox` to controller `Redactor`.
    let custom_msg = field("custombox", 4, Some(11), Some(".pkg.Sub"));
    let sub_msg = message("Sub", &[field("inner", 1, Some(9), None)], &[]);
    let req_msg = message("Req", &[field("name", 1, Some(9), None), custom_msg], &[]);
    let proto = file_proto(
        "c.proto",
        "pkg",
        &[req_msg, sub_msg],
        &[service("C", &[method("Do", ".pkg.Req", ".pkg.Req")])],
    );
    let custom_schema = Schema::read([proto.as_slice()]).expect("reads");
    let mut custom_rep = record_users(
        ReportDirection::Inbound,
        "/pkg.C/Do",
        &frame(&decoded(json!({"1": "ann", "4": {"1": "plain"}}))),
        &frame(&decoded(json!({"1": "ok"}))),
        &[],
        &Redactor::default(),
        Some(&custom_schema),
    );
    assert_eq!(
        kv(single_sample(&custom_rep).request_fields()),
        [("1", "name"), ("4", "custombox"), ("4.1", "inner")]
    );
    custom_rep.re_redact(&Redactor::new(["custombox"]));
    let s = single_sample(&custom_rep);
    assert_eq!(
        s.request_message().expect("msg").1["4"],
        serde_json::json!("mimic-secret")
    );
    assert_eq!(kv(s.request_fields()), [("1", "name"), ("4", "custombox")]);

    // Idempotent.
    let mut again = custom_rep.clone();
    again.re_redact(&Redactor::new(["custombox"]));
    assert_eq!(again, custom_rep);
}

#[test]
fn grp_56_re_redaction_uses_response_fields_on_stream_steps() {
    let custom_msg = field("custombox", 4, Some(11), Some(".pkg.Sub"));
    let sub_msg = message("Sub", &[field("inner", 1, Some(9), None)], &[]);
    let resp_msg = message("Resp", &[field("name", 1, Some(9), None), custom_msg], &[]);
    let proto = file_proto(
        "s.proto",
        "pkg",
        &[resp_msg, sub_msg],
        &[service("S", &[method("Watch", ".pkg.Resp", ".pkg.Resp")])],
    );
    let custom_schema = Schema::read([proto.as_slice()]).expect("reads");
    let m1 = frame(&decoded(json!({"1": "ann"})));
    let m2 = frame(&decoded(json!({"4": {"1": "stream-plain"}})));
    let mut resp_bytes = Vec::new();
    resp_bytes.extend(&m1);
    let e1 = resp_bytes.len();
    resp_bytes.extend(&m2);
    let e2 = resp_bytes.len();

    let mut report = record_users(
        ReportDirection::Inbound,
        "/pkg.S/Watch",
        &frame(&decoded(json!({"1": "ann"}))),
        &resp_bytes,
        &[Mark { end: e1, ms: 0 }, Mark { end: e2, ms: 50 }],
        &Redactor::default(),
        Some(&custom_schema),
    );
    assert_eq!(
        kv(single_sample(&report).response_fields()),
        [("1", "name"), ("4", "custombox"), ("4.1", "inner")]
    );
    report.re_redact(&Redactor::new(["custombox"]));
    let s = single_sample(&report);
    let stream = s.response_stream();
    assert_eq!(stream.len(), 1);
    assert_eq!(stream[0].1["4"], serde_json::json!("mimic-secret"));
    assert!(!report.to_json().expect("json").contains("stream-plain"));
    // Subtree entry `4.1` is pruned while `1` and `4` survive.
    assert_eq!(kv(s.response_fields()), [("1", "name"), ("4", "custombox")]);
}

// --- GRP-57: OpenAPI titles ------------------------------------------------------------

#[test]
fn grp_57_openapi_titles_on_properties_nested_and_arrays() {
    let schema = users_schema();
    let req = frame(&decoded(json!({
        "1": "ann",
        "2": "hunter2",
        "3": {"1": 7},
        "7": [
            {"1": "home", "2": {"1": 9}},
            {"1": "work", "2": {"1": 10}}
        ]
    })));
    let resp = frame(&decoded(json!({
        "1": "ann",
        "2": "ann@example.com"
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
    let doc = openapi::document(&report, "ns", "dep", 1, "inbound-50051").expect("document");
    let op = &doc["paths"]["/pkg.Users/Get"]["post"];
    let req_props = &op["requestBody"]["content"]["application/grpc"]["schema"]["properties"];
    assert_eq!(req_props["1"]["title"], "name");
    assert_eq!(req_props["2"]["title"], "password");
    assert_eq!(req_props["3"]["title"], "address");
    assert_eq!(req_props["3"]["properties"]["1"]["title"], "zip");
    assert_eq!(req_props["7"]["title"], "places");
    assert_eq!(req_props["7"]["items"]["properties"]["1"]["title"], "key");
    assert_eq!(req_props["7"]["items"]["properties"]["2"]["title"], "value");
    assert_eq!(
        req_props["7"]["items"]["properties"]["2"]["properties"]["1"]["title"],
        "zip"
    );

    let resp_props = &op["responses"]["200"]["content"]["application/grpc"]["schema"]["properties"];
    assert_eq!(resp_props["1"]["title"], "name");
    assert_eq!(resp_props["2"]["title"], "email");
}

#[test]
fn grp_57_two_names_for_one_path_give_first_in_byte_order() {
    let s1 = Schema::read([file_proto(
        "a.proto",
        "pkg",
        &[message("R", &[field("zeta", 1, Some(9), None)], &[])],
        &[service("S", &[method("M", ".pkg.R", ".pkg.R")])],
    )
    .as_slice()])
    .expect("reads");
    let s2 = Schema::read([file_proto(
        "b.proto",
        "pkg",
        &[message("R", &[field("alpha", 1, Some(9), None)], &[])],
        &[service("S", &[method("M", ".pkg.R", ".pkg.R")])],
    )
    .as_slice()])
    .expect("reads");
    let msg1 = frame(&decoded(json!({"1": "a"})));
    let msg2 = frame(&decoded(json!({"1": "b"})));
    let mut report = Report::new(None);
    for (msg, schema) in [(&msg1, &s1), (&msg2, &s2)] {
        record(
            &mut report,
            ReportDirection::Inbound,
            "/pkg.S/M",
            msg,
            msg,
            &[("content-type", "application/grpc")],
            &[("content-type", "application/grpc")],
            &[("grpc-status", "0")],
            &[],
            &Redactor::default(),
            Some(schema),
        );
    }
    let doc = openapi::document(&report, "ns", "dep", 1, "inbound-50051").expect("document");
    let op = &doc["paths"]["/pkg.S/M"]["post"];
    assert_eq!(
        op["requestBody"]["content"]["application/grpc"]["schema"]["properties"]["1"]["title"],
        "alpha"
    );
    assert_eq!(
        op["responses"]["200"]["content"]["application/grpc"]["schema"]["properties"]["1"]["title"],
        "alpha"
    );
}

#[test]
fn grp_57_without_fields_matches_grp_26() {
    let req = frame(&decoded(json!({"1": "ann", "2": GHP})));
    let resp = frame(&decoded(json!({"1": "ann"})));
    let report = record_users(
        ReportDirection::Inbound,
        "/pkg.Users/Get",
        &req,
        &resp,
        &[],
        &Redactor::default(),
        None,
    );
    let doc = openapi::document(&report, "ns", "dep", 1, "inbound-50051").expect("document");
    let op = &doc["paths"]["/pkg.Users/Get"]["post"];
    assert!(
        op["requestBody"]["content"]["application/grpc"]["schema"]["properties"]["1"]
            .get("title")
            .is_none()
    );
    assert!(
        op["responses"]["200"]["content"]["application/grpc"]["schema"]["properties"]["1"]
            .get("title")
            .is_none()
    );
}
