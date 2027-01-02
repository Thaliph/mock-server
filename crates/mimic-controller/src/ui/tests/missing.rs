//! #1027: `GET /v1/workloads/<ns>/<dep>/missing` (spec §7.5): MIS-08 (I).

use mimic_core::mock::{Missing, MissingCalls};
use serde_json::json;

use super::*;

fn list(template: &str, count: u64, last_seen: u64, truncated: bool) -> MissingCalls {
    let call = Missing {
        authority: "users.test:80".into(),
        count,
        last_seen,
        method: "GET".into(),
        reason: "no_match".into(),
        template: template.into(),
    };
    MissingCalls {
        calls: vec![call],
        truncated,
    }
}

#[tokio::test]
async fn mis_08_the_route_gives_the_union_of_the_pods() {
    let store = store(&valkey_url());
    let ns = unique("mis08");
    let path = format!("/v1/workloads/{ns}/pay/missing");
    let none = get(&store, &path).await;
    assert_eq!(
        (none.status, none.json()),
        (200, json!({ "calls": [], "truncated": false }))
    );
    for (pod, sent) in [
        ("pay-1", list("/a", 2, 1_700_000_000, false)),
        ("pay-2", list("/a", 3, 1_700_000_001, true)),
        ("pay-3", list("/b", 1, 1_700_000_002, false)),
    ] {
        store.write_missing(&ns, "pay", pod, &sent).await.unwrap();
    }
    let answer = get(&store, &path).await;
    let entry = |template: &str, count: u64, last_seen: &str, pods: u64| {
        json!({
            "authority": "users.test:80",
            "count": count,
            "last_seen": last_seen,
            "method": "GET",
            "pods": pods,
            "reason": "no_match",
            "template": template,
        })
    };
    let want = json!({
        "calls": [
            entry("/b", 1, "2023-11-14T22:13:22Z", 1),
            entry("/a", 5, "2023-11-14T22:13:21Z", 2),
        ],
        "truncated": true,
    });
    assert_eq!((answer.status, answer.json()), (200, want));

    // A field that does not parse does not hide the others.
    let key = keys(&ns, "pay").unwrap().missing;
    hset(&key, "pay-2", "{").await;
    let answer = get(&store, &path).await.json();
    assert_eq!(answer["calls"][1]["count"], 2);
    let bad = get(&store, &format!("/v1/workloads/{ns}/Pay/missing")).await;
    assert_eq!(bad.status, 400);
    let written = call_host(&store, Method::POST, &path, "127.0.0.1", Some("localhost")).await;
    assert_eq!(written.status, 405);
}

/// The behaviour of the page itself is checked in a browser; this test holds its wiring.
#[test]
fn mis_09_the_deployment_page_reads_the_route_and_has_a_text_for_each_reason() {
    let js = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/mimic.js")).unwrap();
    for (case, needle) in [
        (1, "api(apiPath(ns, dep, \"/missing\"))"),
        (2, "missingBlock(results[4])"),
        (3, "if (calls.length === 0) {\n      return [];"),
        (4, "show([title, el(\"p\", \"No data\")].concat(missing));"),
    ] {
        assert!(js.contains(needle), "case {case}");
    }
    let texts = js.split("var MISSING_REASONS = {").nth(1).unwrap();
    let texts = texts.split("};").next().unwrap();
    for reason in ["authority", "endpoint", "no_match", "connect", "upgrade"] {
        assert!(texts.contains(&format!("    {reason}: \"")), "{reason}");
    }
}
