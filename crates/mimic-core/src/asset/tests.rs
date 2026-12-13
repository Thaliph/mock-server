//! AEX-01: the asset file (spec §7.5).

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{AssetFile, Refusal, Source};
use crate::discovery::egress::EgressSet;
use crate::discovery::observed::Observation;
use crate::discovery::redact::Redactor;
use crate::discovery::report::{Direction, Exchange, Limits, Report, Via};
use crate::discovery::scope::ScopeKey;

const LIMITS: Limits = Limits {
    max_literals: 8,
    max_endpoints: 64,
    max_authorities: 16,
    sample_budget: 1 << 20,
};

/// A recorded outbound report of `format`: one call with a JSON answer.
fn set_of(format: u32) -> EgressSet {
    let mut r = Report::new(None);
    r.record_at(
        ScopeKey::Authority("api.example.com:443".into()),
        &Via {
            tls: true,
            sni: None,
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 0,
            method: "GET",
            path: "/v1/users",
            status: 200,
            head_ms: 3,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation {
                query: "page=2",
                req_headers: &[("accept", "application/json")],
                resp_headers: &[("content-type", "application/json")],
                resp_body: Some(br#"{"id":7,"name":"ada"}"#),
                ..Observation::default()
            },
        },
    );
    EgressSet::project_as(&r, format)
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A valid file as a JSON value, built by hand.
fn file() -> Value {
    let set = set_of(2).to_json().unwrap();
    json!({
        "asset": hex(set.as_bytes()),
        "format": "mimic-asset/1",
        "set": serde_json::from_str::<Value>(&set).unwrap(),
        "source": {
            "deployment": "pay",
            "environment": "prod",
            "namespace": "shop",
            "pinned_at": "2026-12-09T09:00:00.123Z",
        },
    })
}

fn read(v: &Value) -> Result<AssetFile, Refusal> {
    AssetFile::from_json(&v.to_string(), usize::MAX)
}

fn with(pointer: &str, value: Value) -> Value {
    let mut v = file();
    *v.pointer_mut(pointer).unwrap() = value;
    v
}

#[test]
fn aex_01_a_text_over_the_cap_is_too_large_before_any_parse() {
    let text = file().to_string();
    let n = text.len();
    assert_eq!(AssetFile::from_json(&text, n - 1), Err(Refusal::TooLarge));
    assert!(AssetFile::from_json(&text, n).is_ok());
    // Not JSON, but too large first.
    let junk = "x".repeat(65);
    assert_eq!(AssetFile::from_json(&junk, 64), Err(Refusal::TooLarge));
    assert_eq!(AssetFile::from_json(&junk, 65), Err(Refusal::Invalid));
    assert_eq!(Refusal::TooLarge.reason(), "too_large");
}

#[test]
fn aex_01_each_bad_part_is_invalid() {
    let mut extra_top = file();
    extra_top["note"] = json!("x");
    let mut extra_source = file();
    extra_source["source"]["user"] = json!("x");
    let mut extra_set = file();
    extra_set["set"]["extra"] = json!(1);
    let mut no_source_field = file();
    no_source_field["source"]
        .as_object_mut()
        .unwrap()
        .remove("pinned_at");
    // A set of format 1 with its own right digest: refused for its format, not its digest.
    let one = set_of(1).to_json().unwrap();
    let mut format_one = with("/set", serde_json::from_str(&one).unwrap());
    format_one["asset"] = json!(hex(one.as_bytes()));
    let cases: Vec<(&str, String)> = vec![
        ("not JSON", "{\"asset\":".to_string()),
        ("an array", "[]".to_string()),
        ("an unknown top key", extra_top.to_string()),
        ("an unknown source key", extra_source.to_string()),
        ("no pinned_at", no_source_field.to_string()),
        (
            "format 2",
            with("/format", json!("mimic-asset/2")).to_string(),
        ),
        ("a number format", with("/format", json!(1)).to_string()),
        ("a refused set", with("/set/format", json!(3)).to_string()),
        ("an unknown set key", extra_set.to_string()),
        ("a set of format 1", format_one.to_string()),
        (
            "upper-case asset",
            with(
                "/asset",
                json!(file()["asset"].as_str().unwrap().to_uppercase()),
            )
            .to_string(),
        ),
        (
            "short asset",
            with("/asset", json!(&file()["asset"].as_str().unwrap()[1..])).to_string(),
        ),
        (
            "namespace of 64",
            with("/source/namespace", json!("a".repeat(64))).to_string(),
        ),
        (
            "namespace with a dot",
            with("/source/namespace", json!("a.b")).to_string(),
        ),
        (
            "namespace upper case",
            with("/source/namespace", json!("Shop")).to_string(),
        ),
        (
            "empty namespace",
            with("/source/namespace", json!("")).to_string(),
        ),
        (
            "deployment of 254",
            with(
                "/source/deployment",
                json!(format!("{}.b", "a".repeat(252))),
            )
            .to_string(),
        ),
        (
            "deployment with an empty label",
            with("/source/deployment", json!("a..b")).to_string(),
        ),
        (
            "deployment ending in -",
            with("/source/deployment", json!("pay-")).to_string(),
        ),
        (
            "environment Prod_1",
            with("/source/environment", json!("Prod_1")).to_string(),
        ),
        (
            "environment of 64",
            with("/source/environment", json!("e".repeat(64))).to_string(),
        ),
        (
            "environment null",
            with("/source/environment", Value::Null).to_string(),
        ),
        (
            "pinned_at not a time",
            with("/source/pinned_at", json!("yesterday")).to_string(),
        ),
        (
            "pinned_at without zone",
            with("/source/pinned_at", json!("2026-12-09T09:00:00")).to_string(),
        ),
        (
            "pinned_at day 30 of February",
            with("/source/pinned_at", json!("2026-02-30T09:00:00Z")).to_string(),
        ),
        (
            "pinned_at hour 24",
            with("/source/pinned_at", json!("2026-12-09T24:00:00Z")).to_string(),
        ),
        (
            "pinned_at empty fraction",
            with("/source/pinned_at", json!("2026-12-09T09:00:00.Z")).to_string(),
        ),
        (
            "pinned_at offset 24",
            with("/source/pinned_at", json!("2026-12-09T09:00:00+24:00")).to_string(),
        ),
        (
            "pinned_at date only",
            with("/source/pinned_at", json!("2026-12-09")).to_string(),
        ),
        (
            "pinned_at a number",
            with("/source/pinned_at", json!(1_765_270_800_000u64)).to_string(),
        ),
    ];
    for (case, text) in cases {
        assert_eq!(
            AssetFile::from_json(&text, usize::MAX),
            Err(Refusal::Invalid),
            "{case}"
        );
    }
    assert_eq!(Refusal::Invalid.reason(), "invalid");
}

#[test]
fn aex_01_the_largest_names_pass() {
    for (pointer, value) in [
        ("/source/namespace", "n".repeat(63)),
        (
            "/source/deployment",
            format!(
                "{}.{}.{}.{}",
                "a".repeat(63),
                "b".repeat(63),
                "c".repeat(63),
                "d".repeat(61)
            ),
        ),
        ("/source/environment", "e".repeat(63)),
        ("/source/deployment", "0-a.b-9".to_string()),
    ] {
        let got = read(&with(pointer, json!(value)));
        assert!(got.is_ok(), "{pointer}");
    }
    let mut no_environment = file();
    no_environment["source"]
        .as_object_mut()
        .unwrap()
        .remove("environment");
    assert_eq!(read(&no_environment).unwrap().source.environment, None);
}

#[test]
fn aex_01_pinned_at_becomes_utc_to_the_millisecond() {
    let pinned = |at: &str| read(&with("/source/pinned_at", json!(at))).map(|f| f.source.pinned_at);
    assert_eq!(
        pinned("2026-12-09T10:00:00.123456789012345678901234567890+01:00").as_deref(),
        Ok("2026-12-09T09:00:00.123Z")
    );
    assert_eq!(
        pinned("2026-12-09T09:00:00Z").as_deref(),
        Ok("2026-12-09T09:00:00.000Z")
    );
    assert_eq!(
        pinned("2026-12-09t09:00:00.5z").as_deref(),
        Ok("2026-12-09T09:00:00.500Z")
    );
    assert_eq!(
        pinned("2026-12-31T23:30:00.019-01:00").as_deref(),
        Ok("2027-01-01T00:30:00.019Z")
    );
    assert_eq!(
        pinned("2024-03-01T00:30:00+01:00").as_deref(),
        Ok("2024-02-29T23:30:00.000Z")
    );
    assert_eq!(
        pinned("0000-01-01T00:00:00Z").as_deref(),
        Ok("0000-01-01T00:00:00.000Z")
    );
    assert_eq!(
        pinned("9999-12-31T23:59:59.999Z").as_deref(),
        Ok("9999-12-31T23:59:59.999Z")
    );
    // Year 10000 and year -1 in UTC.
    assert_eq!(pinned("9999-12-31T23:59:59-01:00"), Err(Refusal::Invalid));
    assert_eq!(pinned("0000-01-01T00:30:00+01:00"), Err(Refusal::Invalid));
}

#[test]
fn aex_01_the_largest_source_is_467_bytes() {
    let source = Source {
        deployment: format!(
            "{}.{}.{}.{}",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(61)
        ),
        environment: Some("e".repeat(63)),
        namespace: "n".repeat(63),
        pinned_at: "2026-12-09T10:00:00.123456789012345678901234567890+01:00".into(),
    };
    let v = with("/source", serde_json::to_value(&source).unwrap());
    let read_back = read(&v).unwrap().source;
    assert_eq!(read_back.deployment.len(), 253);
    assert_eq!(serde_json::to_string(&read_back).unwrap().len(), 467);
}

#[test]
fn aex_01_a_wrong_asset_is_a_digest_refusal() {
    let other = hex(b"another set");
    assert_eq!(read(&with("/asset", json!(other))), Err(Refusal::Digest));
    // A changed set with the asset of the original set.
    assert_eq!(
        read(&with(
            "/set/authorities/api.example.com:443/endpoints/0/statuses/200",
            json!(5)
        )),
        Err(Refusal::Digest)
    );
    assert_eq!(Refusal::Digest.reason(), "digest");
}

#[test]
fn aex_01_a_valid_file_gives_the_canonical_set_and_the_source() {
    let set = set_of(2);
    let canonical = set.to_json().unwrap();
    let got = read(&file()).unwrap();
    assert_eq!(got.bytes, canonical);
    assert_eq!(got.asset, hex(canonical.as_bytes()));
    assert_eq!(got.set, set);
    assert_eq!(
        got.source,
        Source {
            deployment: "pay".into(),
            environment: Some("prod".into()),
            namespace: "shop".into(),
            pinned_at: "2026-12-09T09:00:00.123Z".into(),
        }
    );
    // The same set with other whitespace and key order: the same bytes and digest.
    let pretty = serde_json::to_string_pretty(&file()).unwrap();
    let mut reordered = String::from("{\"source\":");
    reordered.push_str(&file()["source"].to_string());
    reordered.push_str(",\"set\":  ");
    reordered.push_str(&serde_json::to_string_pretty(&file()["set"]).unwrap());
    reordered.push_str(&format!(
        ",\n\"format\":\"mimic-asset/1\",\"asset\":\"{}\"}}",
        got.asset
    ));
    for text in [pretty, reordered] {
        let again = AssetFile::from_json(&text, usize::MAX).unwrap();
        assert_eq!(again.bytes, canonical);
        assert_eq!(again.asset, got.asset);
    }
}

#[test]
fn aex_01_to_json_writes_sorted_keys_and_the_set_bytes_unchanged() {
    let canonical = set_of(2).to_json().unwrap();
    // Bytes that are not canonical go in as they are.
    let set_bytes = serde_json::to_string_pretty(&set_of(2)).unwrap();
    let mut source = Source {
        deployment: "pay".into(),
        environment: None,
        namespace: "shop".into(),
        pinned_at: "2026-12-09T09:00:00.123Z".into(),
    };
    let out = AssetFile::to_json(set_bytes.as_bytes(), &source);
    let want = format!(
        "{{\"asset\":\"{}\",\"format\":\"mimic-asset/1\",\"set\":{set_bytes},\"source\":{{\"deployment\":\"pay\",\"namespace\":\"shop\",\"pinned_at\":\"2026-12-09T09:00:00.123Z\"}}}}",
        hex(set_bytes.as_bytes())
    );
    assert_eq!(String::from_utf8(out).unwrap(), want);
    source.environment = Some("prod".into());
    let out = AssetFile::to_json(canonical.as_bytes(), &source);
    let want = format!(
        "{{\"asset\":\"{}\",\"format\":\"mimic-asset/1\",\"set\":{canonical},\"source\":{{\"deployment\":\"pay\",\"environment\":\"prod\",\"namespace\":\"shop\",\"pinned_at\":\"2026-12-09T09:00:00.123Z\"}}}}",
        hex(canonical.as_bytes())
    );
    assert_eq!(String::from_utf8(out.clone()).unwrap(), want);
    let back = AssetFile::from_json(std::str::from_utf8(&out).unwrap(), usize::MAX).unwrap();
    assert_eq!(back.bytes, canonical);
    assert_eq!(back.source, source);
}
