//! DCP-04: the workloads file (spec §7.12).

use serde_json::{Value, json};

use super::{KEYS, Refusal, WorkloadsFile};

/// The size limit of the controller (spec §7.12).
const MAX: usize = 1 << 20;

/// The paths of the keys of `spec`, that `scripts/check-chart.sh` compares with the CRD.
const SPEC_KEYS: &str = include_str!("spec_keys.txt");

fn item(name: &str, spec: Value) -> Value {
    json!({
        "apiVersion": "mimic.platform.io/v1alpha1",
        "kind": "MimicWorkload",
        "metadata": {"name": name},
        "spec": spec,
    })
}

/// A `spec` with each key that the CRD has, except `vm`.
fn full_spec() -> Value {
    json!({
        "deployment": "front",
        "discovery": {
            "paths": ["/products/{sku}", "users.shop.svc:8080/users/{id}"],
            "excludeDeployments": ["billing"],
            "redact": ["x-tenant-key", "Pin_2"],
            "until": "2030-01-01T00:00:00Z",
        },
        "mock": {
            "asset": "0123456789abcdef".repeat(4),
            "assetImport": true,
            "latencyFactor": 0.5,
            "match": "lenient",
            "matchHeaders": ["X-Tenant", "x-api-version"],
            "passthrough": ["*.example.com", "10.0.0.1"],
            "tcp": "refuse",
        },
        "mode": "mock",
        "tls": {"exclude": ["db.example.com", "::1"]},
    })
}

fn read(items: Value) -> Result<WorkloadsFile, Refusal> {
    WorkloadsFile::from_json(&json!({ "items": items }).to_string(), MAX)
}

fn invalid(item: Option<usize>, field: Option<&str>) -> Refusal {
    Refusal::Invalid {
        item,
        field: field.map(str::to_string),
    }
}

/// `value` with `new` at the JSON pointer `at`, or without the key when `new` is `None`.
fn with(mut value: Value, at: &str, new: Option<Value>) -> Value {
    let (parent, key) = at.rsplit_once('/').expect("a pointer");
    let parent = value
        .pointer_mut(parent)
        .and_then(Value::as_object_mut)
        .expect("the parent is an object");
    match new {
        Some(new) => parent.insert(key.to_string(), new),
        None => parent.remove(key),
    };
    value
}

/// The refusal of `bad` as the second item, then as the first one: the same field each time.
fn assert_field(bad: Value, field: &str) {
    let good = item("good", json!({"deployment": "good"}));
    assert_eq!(
        read(json!([good.clone(), bad.clone()])),
        Err(invalid(Some(1), Some(field)))
    );
    assert_eq!(read(json!([bad, good])), Err(invalid(Some(0), Some(field))));
}

#[test]
fn dcp_04_a_text_longer_than_max_is_too_large_before_any_parse() {
    let text = json!({"items": []}).to_string();
    assert!(WorkloadsFile::from_json(&text, text.len()).is_ok());
    assert_eq!(
        WorkloadsFile::from_json(&text, text.len() - 1),
        Err(Refusal::TooLarge)
    );
    // Not JSON: a parse would say `invalid`.
    assert_eq!(WorkloadsFile::from_json("{{{", 2), Err(Refusal::TooLarge));
    assert_eq!(Refusal::TooLarge.reason(), "too_large");
    assert_eq!(invalid(None, None).reason(), "invalid");
}

#[test]
fn dcp_04_a_text_that_is_not_an_object_has_no_item_and_no_field() {
    let texts = ["", "{", "[]", "null", "7", "\"items\"", "{\"items\":[]} x"];
    for (case, text) in texts.into_iter().enumerate() {
        let refused = WorkloadsFile::from_json(text, MAX);
        assert_eq!(refused, Err(invalid(None, None)), "case {case}");
    }
}

#[test]
fn dcp_04_items_that_are_absent_not_an_array_or_too_many_give_the_field_items() {
    let refused = Err(invalid(None, Some("items")));
    assert_eq!(WorkloadsFile::from_json("{}", MAX), refused);
    assert_eq!(read(json!({"0": {}})), refused);
    assert_eq!(read(Value::Null), refused);
    let many = |n: usize| -> Value {
        (0..n)
            .map(|i| item(&format!("w{i}"), json!({"deployment": "front"})))
            .collect()
    };
    assert_eq!(read(many(257)), refused);
    assert_eq!(read(many(256)).map(|f| f.items.len()), Ok(256));
    assert_eq!(read(json!([])).map(|f| f.items.len()), Ok(0));
}

#[test]
fn dcp_04_an_item_that_is_not_an_object_has_no_field() {
    let good = item("good", json!({"deployment": "good"}));
    for bad in [json!("x"), json!([]), Value::Null] {
        assert_eq!(read(json!([good, bad])), Err(invalid(Some(1), None)));
    }
}

#[test]
fn dcp_04_two_items_with_one_name_give_the_second_one() {
    let named = |name| item(name, json!({"deployment": "front"}));
    assert_eq!(
        read(json!([named("a"), named("b"), named("a")])),
        Err(invalid(Some(2), Some("metadata.name")))
    );
    // The first item that is not valid wins.
    assert_eq!(
        read(json!([named("a"), named("B"), named("a")])),
        Err(invalid(Some(1), Some("metadata.name")))
    );
}

#[test]
fn dcp_04_an_item_that_is_not_valid_gives_its_index_and_the_path_of_the_key() {
    let base = item("bad", full_spec());
    let long = format!("{}.{}", "a".repeat(200), "b".repeat(53));
    let cases = [
        ("/apiVersion", None),
        ("/apiVersion", Some(json!("mimic.platform.io/v1"))),
        ("/kind", None),
        ("/kind", Some(json!("MimicConfig"))),
        ("/metadata/name", None),
        ("/metadata/name", Some(json!("Front"))),
        ("/metadata/name", Some(json!("a..b"))),
        ("/metadata/name", Some(json!("-a"))),
        ("/metadata/name", Some(json!(long))),
        ("/spec", None),
        ("/spec", Some(json!([]))),
        ("/spec/deployment", None),
        ("/spec/deployment", Some(json!("front_1"))),
        ("/spec/deployment", Some(json!(3))),
        ("/spec/mode", Some(json!("Mock"))),
        ("/spec/mode", Some(Value::Null)),
        ("/spec/mock", Some(json!([]))),
        ("/spec/mock/latencyFactor", Some(json!(101))),
        ("/spec/mock/latencyFactor", Some(json!(100.01))),
        ("/spec/mock/latencyFactor", Some(json!(-0.1))),
        ("/spec/mock/latencyFactor", Some(json!("1"))),
        ("/spec/mock/asset", Some(json!("ab".repeat(31)))),
        ("/spec/mock/asset", Some(json!("AB".repeat(32)))),
        ("/spec/mock/assetImport", Some(json!("true"))),
        ("/spec/mock/match", Some(json!("exact"))),
        ("/spec/mock/tcp", Some(json!("close"))),
        ("/spec/mock/passthrough", Some(json!(["a", 1]))),
        ("/spec/mock/passthrough", Some(json!(["a*.example.com"]))),
        ("/spec/mock/passthrough", Some(json!(vec!["a"; 257]))),
        ("/spec/discovery", Some(json!("redact"))),
        ("/spec/discovery/paths", Some(json!("/a"))),
        ("/spec/discovery/paths", Some(json!(["/a", "a"]))),
        ("/spec/discovery/paths", Some(json!(["/a?b"]))),
        ("/spec/discovery/paths", Some(json!(vec!["/a"; 65]))),
        ("/spec/discovery/redact", Some(json!("pin"))),
        ("/spec/discovery/redact", Some(json!(["pin", ""]))),
        ("/spec/discovery/redact", Some(json!(["a".repeat(65)]))),
        ("/spec/discovery/redact", Some(json!(["a b"]))),
        ("/spec/discovery/redact", Some(json!(vec!["a"; 65]))),
        ("/spec/tls/exclude", Some(json!([""]))),
        ("/spec/tls/exclude", Some(json!(["*."]))),
        ("/spec/tls/exclude", Some(json!(["::1 "]))),
        ("/spec/tls/exclude", Some(json!(["[::1]"]))),
        ("/spec/tls/exclude", Some(json!(["a.example.com:"]))),
        ("/spec/tls/exclude", Some(json!(["a".repeat(64)]))),
        ("/spec/tls/exclude", Some(json!(["a.".repeat(127)]))),
        ("/spec/tls/exclude", Some(json!(vec!["a"; 257]))),
        // The keys that the schema does not have, and `vm`.
        ("/spec/modes", Some(json!("mock"))),
        ("/spec/mock/Asset", Some(json!("x"))),
        ("/spec/assetImport", Some(json!(true))),
        ("/spec/tls.exclude", Some(json!(["a"]))),
        ("/spec/vm", Some(json!({"serviceAccountName": "front"}))),
        // A key beside `spec` that is not a key of a `MimicWorkload`.
        ("/mode", Some(json!("mock"))),
        ("/Status", Some(json!({}))),
    ];
    for (at, new) in cases {
        assert_field(with(base.clone(), at, new), &at[1..].replace('/', "."));
    }
    // `metadata` that is absent or not an object: the name is the key that is missing.
    assert_field(with(base.clone(), "/metadata", None), "metadata.name");
    assert_field(with(base, "/metadata", Some(json!("a"))), "metadata.name");
}

#[test]
fn dcp_04_the_values_at_the_limits_of_the_schema_are_valid() {
    let long = format!("{}.{}", "a".repeat(200), "b".repeat(52));
    let cases = [
        ("/metadata/name", json!(long)),
        // The CRD has no limit of 63 characters for a label.
        ("/spec/deployment", json!(long)),
        ("/spec/mode", json!("none")),
        ("/spec/mode", json!("discovery")),
        ("/spec/mock", json!({})),
        ("/spec/mock/latencyFactor", json!(0)),
        ("/spec/mock/latencyFactor", json!(100)),
        ("/spec/mock/match", json!("strict")),
        ("/spec/mock/tcp", json!("relay")),
        ("/spec/mock/passthrough", json!(vec!["a"; 256])),
        ("/spec/discovery/paths", json!(vec!["/a/{b}/"; 64])),
        ("/spec/discovery/redact", json!(vec!["a".repeat(64); 64])),
        ("/spec/tls/exclude", json!([])),
        (
            "/spec/tls/exclude",
            json!(["_a.B-c.", "*.a_b", "::ffff:10.0.0.1"]),
        ),
        (
            "/spec/tls/exclude",
            json!([format!("{}a", "a.".repeat(126))]),
        ),
    ];
    for (at, new) in cases {
        let file = read(json!([with(item("w", full_spec()), at, Some(new))]));
        assert_eq!(file.map(|f| f.items.len()), Ok(1), "{at}");
    }
}

#[test]
fn dcp_04_the_path_of_a_long_key_is_cut_to_128_characters() {
    for letter in ["k", "é"] {
        let key = letter.repeat(200);
        let spec = with(full_spec(), &format!("/{key}"), Some(json!(1)));
        assert_field(
            item("bad", spec),
            &format!("spec.{}", letter.repeat(128 - "spec.".len())),
        );
        let beside = with(item("bad", full_spec()), &format!("/{key}"), Some(json!(1)));
        assert_field(beside, &letter.repeat(128));
    }
}

#[test]
fn dcp_04_the_path_of_a_key_holds_no_character_that_is_not_safe_to_print() {
    let cases = [
        ("a\n\u{1b}[31m\u{202e}b", r"a\n\u{1b}[31m\u{202e}b"),
        ("\0\u{7f}\u{85}\u{2028}", r"\0\u{7f}\u{85}\u{2028}"),
        ("\u{61c}\u{200e}\u{200f}", r"\u{61c}\u{200e}\u{200f}"),
        (
            "\u{202a}\u{202d}\u{2066}\u{2069}",
            r"\u{202a}\u{202d}\u{2066}\u{2069}",
        ),
        ("a\"\\é", r#"a\"\\é"#),
    ];
    for (key, shown) in cases {
        let at = format!("/{key}");
        let spec = with(full_spec(), &at, Some(json!(1)));
        assert_field(item("bad", spec), &format!("spec.{shown}"));
        assert_field(with(item("bad", full_spec()), &at, Some(json!(1))), shown);
    }
    // The escape comes before the cut: 64 line feeds fill the 128 characters.
    let feeds = with(
        item("bad", full_spec()),
        &format!("/{}", "\n".repeat(200)),
        Some(json!(1)),
    );
    assert_field(feeds, &r"\n".repeat(64));
}

/// A file of one item with `spec` as text, for what a `Value` cannot hold.
fn read_spec(spec: &str) -> Result<WorkloadsFile, Refusal> {
    let text = item("w", json!("SPEC"))
        .to_string()
        .replace("\"SPEC\"", spec);
    WorkloadsFile::from_json(&format!("{{\"items\":[{text}]}}"), MAX)
}

#[test]
fn dcp_04_the_last_value_of_a_key_that_is_there_two_times_counts() {
    let file = read_spec(r#"{"deployment":"front","mode":"BAD","mode":"none"}"#);
    let spec = file.map(|f| f.items[0].spec.clone());
    assert_eq!(spec, Ok(json!({"deployment": "front", "mode": "none"})));
    assert_eq!(
        read_spec(r#"{"deployment":"front","mode":"none","mode":"BAD"}"#),
        Err(invalid(Some(0), Some("spec.mode")))
    );
}

/// `serde_json` reads an object with its private key of `RawValue` as the JSON text that the key
/// holds. The content gets the same checks.
#[test]
fn dcp_04_the_content_of_a_raw_value_key_is_checked() {
    let raw = |spec: Value| {
        read_spec(&json!({"$serde_json::private::RawValue": spec.to_string()}).to_string())
    };
    let good = json!({"deployment": "front"});
    assert_eq!(raw(good.clone()).map(|f| f.items[0].spec.clone()), Ok(good));
    assert_eq!(
        raw(json!({"deployment": "front", "vm": {}})),
        Err(invalid(Some(0), Some("spec.vm")))
    );
}

#[test]
fn dcp_04_the_output_of_kubectl_is_a_valid_file() {
    let object = |name: &str, spec: Value| {
        json!({
            "apiVersion": "mimic.platform.io/v1alpha1",
            "kind": "MimicWorkload",
            "metadata": {
                "name": name,
                "namespace": "shop",
                "resourceVersion": "812",
                "generation": 3,
                "managedFields": [{
                    "apiVersion": "mimic.platform.io/v1alpha1",
                    "fieldsType": "FieldsV1",
                    "fieldsV1": {"f:spec": {"f:deployment": {}, "f:mode": {}}},
                    "manager": "kubectl-create",
                    "operation": "Update",
                    "time": "2026-12-22T10:00:00Z",
                }],
            },
            "spec": spec,
            "status": {"mode": {"mode": "discovery", "pods": 1}, "vm": 1},
        })
    };
    let text = json!({
        "apiVersion": "v1",
        "kind": "List",
        "metadata": {"resourceVersion": ""},
        "items": [object("web", full_spec()), object("api", json!({"deployment": "api"}))],
    })
    .to_string();
    let file = WorkloadsFile::from_json(&text, MAX).expect("a valid file");
    // In the order of the file, with the `spec` as written.
    assert_eq!(file.items.len(), 2);
    assert_eq!(file.items[0].name, "web");
    assert_eq!(file.items[0].spec, full_spec());
    assert_eq!(file.items[1].name, "api");
    assert_eq!(file.items[1].spec, json!({"deployment": "api"}));
}

#[test]
fn dcp_04_no_error_holds_a_value_of_the_file() {
    const CANARY: &str = "Canary Value";
    let pointers = SPEC_KEYS
        .lines()
        .map(|k| format!("/{}", k.replace('.', "/")));
    let others = [
        "/apiVersion",
        "/kind",
        "/metadata",
        "/metadata/name",
        "/spec",
        "/spec/x",
    ];
    for at in pointers.chain(others.map(str::to_string)) {
        for value in [json!(CANARY), json!([CANARY]), json!({"x": [CANARY]})] {
            let refused = read(json!([with(item("w", full_spec()), &at, Some(value))]));
            let shown = format!("{:?}", refused.expect_err("a value that is not valid"));
            assert!(!shown.contains(CANARY), "{at}");
        }
    }
    // A text that `serde_json` refuses after it read the value.
    let cut = WorkloadsFile::from_json(&format!("{{\"items\": \"{CANARY}\", 7"), MAX);
    assert_eq!(cut, Err(invalid(None, None)));
}

/// The paths of the keys of `value`, with those of its objects.
fn paths(value: &Value, parent: &str, out: &mut Vec<String>) {
    for (key, value) in value.as_object().into_iter().flatten() {
        let path = format!("{parent}.{key}");
        paths(value, &path, out);
        out.push(path);
    }
}

#[test]
fn dcp_04_spec_keys_lists_the_keys_that_the_parser_accepts() {
    let listed: Vec<&str> = SPEC_KEYS.lines().collect();
    assert!(!listed.is_empty() && listed.is_sorted());
    // No key that the parser accepts is missing from the list.
    let mut accepted: Vec<_> = KEYS.iter().map(|(p, k, _)| format!("{p}.{k}")).collect();
    accepted.sort();
    assert_eq!(accepted, listed);
    // The parser accepts each key of the list.
    let mut full = Vec::new();
    paths(&full_spec(), "spec", &mut full);
    full.sort();
    assert_eq!(full, listed);
    assert!(read(json!([item("w", full_spec())])).is_ok());
}
