//! AEX-02 (and the property part of AEX-01): the redaction check of an egress set (spec §7.3,
//! §7.5). Canaries never appear in assertion messages.

use proptest::prelude::*;
use serde_json::{Value, json};

use super::egress::{EgressSet, RedactionChange};
use super::observed::Observation;
use super::redact::Redactor;
use super::report::{Direction, Exchange, Limits, Report, Via};
use super::sample::Sample;
use super::scope::ScopeKey;
use crate::asset::{AssetFile, Source};
use crate::grpc::frame::encode_frame;
use crate::grpc::wire::{Field, Message, Value as Wire};

const LIMITS: Limits = Limits {
    max_literals: 32,
    max_endpoints: 256,
    max_authorities: 64,
    sample_budget: 1 << 20,
};
const AUTHORITY: &str = "api.example.com:443";
/// A host that the `sk-` detector catches.
const CAUGHT: &str = "sk-a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f.example.com:443";
const JWT: &str =
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk";
/// The names a redactor of the tests can add to the built-in ones.
const POOL: [&str; 3] = ["xtrafield", "custid", "zonecode"];
/// The name of the canary tests, which the pin redactor lacks.
const NAME: &str = "xtrafield";

fn names(mask: u8) -> Vec<&'static str> {
    POOL.iter()
        .enumerate()
        .filter(|(i, _)| mask >> i & 1 == 1)
        .map(|(_, n)| *n)
        .collect()
}

fn redactor(mask: u8) -> Redactor {
    Redactor::new(names(mask))
}

fn frame(fields: Vec<Field>) -> Vec<u8> {
    encode_frame(false, &Message { fields }.encode().unwrap()).unwrap()
}

fn text(s: &str) -> Wire {
    Wire::Str(s.to_string())
}

/// One outbound call of the generator.
#[derive(Debug, Clone)]
struct Call {
    grpc: bool,
    form: bool,
    /// The index in `POOL` of the name the value goes under.
    name: usize,
    value: String,
    depth: usize,
    caught_host: bool,
}

fn call() -> impl Strategy<Value = Call> {
    (
        prop::bool::weighted(0.5),
        any::<bool>(),
        0usize..3,
        "[A-Za-z0-9]{4,24}",
        0usize..4,
        prop::bool::weighted(0.2),
    )
        .prop_map(|(grpc, form, name, value, depth, caught_host)| Call {
            grpc,
            form,
            name,
            value,
            depth,
            caught_host,
        })
}

fn nested(depth: usize, name: &str, value: &str) -> String {
    let mut body = json!({"keep": "visible", name: value});
    for _ in 0..depth {
        body = json!({"a": body, "b": 1});
    }
    body.to_string()
}

/// Records `c` as an outbound exchange with `sidecar`, as a sidecar would.
fn record(report: &mut Report, sidecar: &Redactor, c: &Call) {
    let name = POOL[c.name];
    let header = format!("x-{name}");
    let url = format!("https://h.example/cb?{name}={}&x=1", c.value);
    let link = format!("<{url}>; rel=\"next\"");
    let query = format!("{name}={}&page=2", c.value);
    let bin = format!("x-{name}-bin");
    let json_body = nested(c.depth, name, &c.value);
    let form_body = format!("ok=1&{name}={}", c.value);
    let message = frame(vec![
        Field {
            number: 1,
            value: text(&c.value),
        },
        Field {
            number: 2,
            value: Wire::Message(Message {
                fields: vec![Field {
                    number: 1,
                    value: text("alice"),
                }],
            }),
        },
    ]);
    let key = ScopeKey::Authority(if c.caught_host { CAUGHT } else { AUTHORITY }.into());
    let via = Via {
        tls: true,
        sni: None,
        dst: None,
    };
    if c.grpc {
        let req: Vec<(&str, &str)> = vec![
            ("content-type", "application/grpc"),
            (&bin, "AAEC"),
            ("grpc-timeout", "1S"),
        ];
        let resp: Vec<(&str, &str)> = vec![
            ("content-type", "application/grpc"),
            (&header, &c.value),
            ("x-meta-bin", "AAEC"),
        ];
        let trailers: Vec<(&str, &str)> = vec![("grpc-status", "0"), (&header, &c.value)];
        report.record_at(
            key,
            &via,
            &LIMITS,
            sidecar,
            &Exchange {
                direction: Direction::Outbound,
                port: 0,
                method: "POST",
                path: "/pkg.Users/Get",
                status: 200,
                head_ms: 2,
                host: None,
                grpc: true,
                grpc_schema: None,
                observation: Observation {
                    query: "",
                    req_headers: &req,
                    req_body: Some(&message),
                    resp_headers: &resp,
                    resp_body: Some(&message),
                    resp_trailers: &trailers,
                    resp_marks: &[],
                },
            },
        );
        return;
    }
    let media = if c.form {
        "application/x-www-form-urlencoded"
    } else {
        "application/json"
    };
    let req: Vec<(&str, &str)> = vec![
        ("accept", "application/json"),
        ("content-type", media),
        (&header, &c.value),
        ("referer", &url),
    ];
    let resp: Vec<(&str, &str)> = vec![
        ("content-type", "application/json"),
        (&header, &c.value),
        ("location", &url),
        ("link", &link),
    ];
    let req_body = if c.form { &form_body } else { &json_body };
    report.record_at(
        key,
        &via,
        &LIMITS,
        sidecar,
        &Exchange {
            direction: Direction::Outbound,
            port: 0,
            method: "POST",
            path: "/v1/users/items",
            status: 200,
            head_ms: 2,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation {
                query: &query,
                req_headers: &req,
                req_body: Some(req_body.as_bytes()),
                resp_headers: &resp,
                resp_body: Some(json_body.as_bytes()),
                resp_trailers: &[],
                resp_marks: &[],
            },
        },
    );
}

/// A report that passes the §7.3 check: the calls recorded with `sidecar`, and optionally a
/// JWT as a literal segment, as a faulty sidecar would send it.
fn report(sidecar: &Redactor, calls: &[Call], jwt_segment: bool) -> Report {
    let mut r = Report::new(None);
    for c in calls {
        record(&mut r, sidecar, c);
    }
    let mut json = r.to_json().unwrap();
    if jwt_segment {
        json = json.replace("\"users\":", &format!("\"{JWT}\":"));
    }
    Report::parse_checked(&json, 256, 64).unwrap()
}

fn source() -> Source {
    Source {
        deployment: "pay".into(),
        environment: None,
        namespace: "prod".into(),
        pinned_at: "2026-12-09T09:00:00.000Z".into(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(10_000))]

    /// AEX-02: a pinned set is a fixed point of the check, for the pin redactor, the built-in
    /// one and each redactor with fewer names. AEX-01: it reads back through a file.
    #[test]
    fn aex_02_a_pinned_set_is_a_fixed_point_and_aex_01_reads_back(
        sidecar in 0u8..8,
        x in 0u8..8,
        y in 0u8..8,
        calls in prop::collection::vec(call(), 1..4),
        jwt_segment in any::<bool>(),
    ) {
        let r = report(&redactor(sidecar), &calls, jwt_segment);
        let mut pinned = r.clone();
        pinned.re_redact(&redactor(x));
        let set = EgressSet::project(&pinned);
        prop_assert_eq!(set.redaction_change(&redactor(x)), None);
        prop_assert_eq!(set.redaction_change(&Redactor::default()), None);
        prop_assert_eq!(set.redaction_change(&redactor(x & y)), None);
        let bytes = set.to_json().unwrap();
        let file = AssetFile::to_json(bytes.as_bytes(), &source());
        let back = AssetFile::from_json(std::str::from_utf8(&file).unwrap(), usize::MAX);
        prop_assert!(back.is_ok());
        prop_assert_eq!(back.unwrap().bytes, bytes);
    }
}

/// Where a canary goes in a sample.
#[derive(Debug, Clone, Copy)]
enum Place {
    Query,
    ReqHeader,
    RespHeader,
    ReqForm,
    RespForm,
    ReqJson { depth: usize, wrap: bool },
    RespJson { depth: usize, wrap: bool },
    Location,
    Referer,
    Link,
    ReqMessage,
    RespMessage,
    Trailer,
    Bin { response: bool },
}

impl Place {
    fn grpc(self) -> bool {
        matches!(
            self,
            Place::ReqMessage | Place::RespMessage | Place::Trailer | Place::Bin { .. }
        )
    }

    /// Only the name catches the canary: the pin redactor leaves it.
    fn by_name_only(self) -> bool {
        !matches!(
            self,
            Place::ReqHeader
                | Place::Referer
                | Place::ReqMessage
                | Place::RespMessage
                | Place::Bin { .. }
        )
    }
}

fn place() -> impl Strategy<Value = Place> {
    prop_oneof![
        Just(Place::Query),
        Just(Place::ReqHeader),
        Just(Place::RespHeader),
        Just(Place::ReqForm),
        Just(Place::RespForm),
        (0usize..6, any::<bool>()).prop_map(|(depth, wrap)| Place::ReqJson { depth, wrap }),
        (0usize..6, any::<bool>()).prop_map(|(depth, wrap)| Place::RespJson { depth, wrap }),
        Just(Place::Location),
        Just(Place::Referer),
        Just(Place::Link),
        Just(Place::ReqMessage),
        Just(Place::RespMessage),
        Just(Place::Trailer),
        any::<bool>().prop_map(|response| Place::Bin { response }),
    ]
}

/// The pin redactor: the names of `x` but `NAME`.
fn pin() -> Redactor {
    Redactor::new(["custid"])
}

fn x() -> Redactor {
    Redactor::new([NAME, "custid"])
}

/// The set that `pin` makes of one plain call (gRPC or not) to `AUTHORITY`.
fn pinned(grpc: bool) -> EgressSet {
    let c = Call {
        grpc,
        form: false,
        name: 1,
        value: "plain".into(),
        depth: 0,
        caught_host: false,
    };
    let mut r = report(&pin(), &[c], false);
    r.re_redact(&pin());
    EgressSet::project(&r)
}

fn json_value(depth: usize, wrap: bool, canary: &str) -> Value {
    let leaf = if wrap {
        json!({"inner": canary})
    } else {
        json!(canary)
    };
    let mut body = json!({"keep": "visible", NAME: leaf});
    for _ in 0..depth {
        body = json!({"a": body, "b": 1});
    }
    body
}

/// `set` with `canary` under `NAME` at `place` of its first sample, which is sealed again so
/// that the set passes its check.
fn plant(set: &EgressSet, place: Place, canary: &str) -> EgressSet {
    let mut v = serde_json::to_value(set).unwrap();
    let sample = &mut v["authorities"][AUTHORITY]["endpoints"][0]["samples"][0];
    let header = format!("x-{NAME}");
    let url = format!("https://h.example/cb?{NAME}={canary}&x=1");
    let push = |list: &mut Value, name: &str, value: &str| {
        list.as_array_mut().unwrap().push(json!([name, value]));
    };
    let form = json!({
        "media": "application/x-www-form-urlencoded",
        "value": [["ok", "1"], [NAME, canary]],
    });
    let json_body = |depth, wrap| json!({"media": "application/json", "value": json_value(depth, wrap, canary)});
    match place {
        Place::Query => push(&mut sample["request"]["query"], NAME, canary),
        Place::ReqHeader => push(&mut sample["request"]["headers"], &header, canary),
        Place::RespHeader => push(&mut sample["response"]["headers"], &header, canary),
        Place::ReqForm => sample["request"]["body"] = form,
        Place::RespForm => sample["response"]["body"] = form,
        Place::ReqJson { depth, wrap } => sample["request"]["body"] = json_body(depth, wrap),
        Place::RespJson { depth, wrap } => sample["response"]["body"] = json_body(depth, wrap),
        Place::Location => push(&mut sample["response"]["headers"], "location", &url),
        Place::Referer => push(&mut sample["request"]["headers"], "referer", &url),
        Place::Link => push(
            &mut sample["response"]["headers"],
            "link",
            &format!("<{url}>; rel=\"next\""),
        ),
        Place::ReqMessage => sample["request"]["body"]["value"][NAME] = json!(canary),
        Place::RespMessage => sample["response"]["body"]["value"][NAME] = json!(canary),
        Place::Trailer => push(&mut sample["response"]["trailers"], &header, canary),
        Place::Bin { response } => {
            let side = if response { "response" } else { "request" };
            push(
                &mut sample[side]["headers"],
                &format!("x-{NAME}-bin"),
                canary,
            );
        }
    }
    let mut s: Sample = serde_json::from_value(sample.take()).unwrap();
    s.reseal();
    *sample = serde_json::to_value(&s).unwrap();
    let planted = EgressSet::from_json(&v.to_string());
    assert!(planted.is_ok(), "the planted set fails its check");
    planted.unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(10_000))]

    /// AEX-02: a canary under a name of `x` that the pin redactor lacks is a sample change.
    #[test]
    fn aex_02_a_canary_under_a_name_the_pin_lacks_is_a_sample_change(
        place in place(),
        canary in "CANARY[A-Za-z0-9]{8,24}",
    ) {
        let base = pinned(place.grpc());
        prop_assert_eq!(base.redaction_change(&x()), None);
        let set = plant(&base, place, &canary);
        let change = set.redaction_change(&x());
        prop_assert_eq!(change, Some(RedactionChange::Sample));
        prop_assert_eq!(change.map(RedactionChange::class), Some("sample"));
        if place.by_name_only() {
            prop_assert_eq!(set.redaction_change(&pin()), None);
        }
    }
}

fn renamed(set: &EgressSet, authority: Option<&str>, template: Option<&str>) -> EgressSet {
    let mut v = serde_json::to_value(set).unwrap();
    if let Some(t) = template {
        v["authorities"][AUTHORITY]["endpoints"][0]["template"] = json!(t);
    }
    if let Some(a) = authority {
        let map = v["authorities"].as_object_mut().unwrap();
        let moved = map.remove(AUTHORITY).unwrap();
        map.insert(a.to_string(), moved);
    }
    EgressSet::from_json(&v.to_string()).unwrap()
}

#[test]
fn aex_02_a_jwt_literal_segment_is_a_template_change() {
    let set = renamed(&pinned(false), None, Some(&format!("/v1/{JWT}/items")));
    let change = set.redaction_change(&Redactor::default());
    assert_eq!(change, Some(RedactionChange::Template));
    assert_eq!(change.map(RedactionChange::class), Some("template"));
    // The same template without the JWT changes nothing.
    let plain = renamed(&pinned(false), None, Some("/v1/{id}/items"));
    assert_eq!(plain.redaction_change(&Redactor::default()), None);
}

#[test]
fn aex_02_a_caught_host_is_an_authority_change() {
    let set = renamed(&pinned(false), Some(CAUGHT), None);
    let change = set.redaction_change(&Redactor::default());
    assert_eq!(change, Some(RedactionChange::Authority));
    assert_eq!(change.map(RedactionChange::class), Some("authority"));
    // The redacted host is kept as it is.
    let redacted = renamed(&pinned(false), Some("<redacted>:443"), None);
    assert_eq!(redacted.redaction_change(&Redactor::default()), None);
}

#[test]
fn aex_02_the_first_class_is_authority_then_template_then_sample() {
    let canary = "CANARYq1w2e3r4t5y6";
    let sample = plant(&pinned(false), Place::Query, canary);
    let template = renamed(&sample, None, Some(&format!("/v1/{JWT}/items")));
    let all = renamed(&template, Some(CAUGHT), None);
    assert_eq!(all.redaction_change(&x()), Some(RedactionChange::Authority));
    assert_eq!(
        template.redaction_change(&x()),
        Some(RedactionChange::Template)
    );
    assert_eq!(sample.redaction_change(&x()), Some(RedactionChange::Sample));
    // The answer is one of three fixed words, whatever the set holds.
    let debug = format!("{:?}", all.redaction_change(&x()));
    assert_eq!(debug, "Some(Authority)");
}

#[test]
fn aex_02_the_request_has_the_outbound_view_and_the_response_not() {
    let base = pinned(false);
    let header = |side: &str| {
        let mut v = serde_json::to_value(&base).unwrap();
        let sample = &mut v["authorities"][AUTHORITY]["endpoints"][0]["samples"][0];
        sample[side]["headers"]
            .as_array_mut()
            .unwrap()
            .push(json!(["x-plain", "visible"]));
        let mut s: Sample = serde_json::from_value(sample.take()).unwrap();
        s.reseal();
        *sample = serde_json::to_value(&s).unwrap();
        EgressSet::from_json(&v.to_string()).unwrap()
    };
    // A header outside the allowlist of §6.1 is redacted in a request only.
    assert_eq!(
        header("request").redaction_change(&Redactor::default()),
        Some(RedactionChange::Sample)
    );
    assert_eq!(
        header("response").redaction_change(&Redactor::default()),
        None
    );
}

#[test]
fn aex_02_a_canary_in_a_valid_grpc_message_field_gives_none() {
    // Carry from #718 (§11.1): an outbound gRPC sample keeps field numbers only, so a plain
    // value in a valid message field caught by no value/entropy detector gives `None`.
    let base = pinned(true);
    let plain_canary = "CANARYnumericfield1";
    let with_message = |side: &str| {
        let mut v = serde_json::to_value(&base).unwrap();
        let sample = &mut v["authorities"][AUTHORITY]["endpoints"][0]["samples"][0];
        sample[side]["body"]["value"] = json!({"1": "alice", "2": plain_canary});
        let mut s: Sample = serde_json::from_value(sample.take()).unwrap();
        s.reseal();
        *sample = serde_json::to_value(&s).unwrap();
        EgressSet::from_json(&v.to_string()).unwrap()
    };
    for side in ["request", "response"] {
        let set = with_message(side);
        assert_eq!(set.redaction_change(&x()), None);
        assert_eq!(set.redaction_change(&Redactor::default()), None);
    }
}
