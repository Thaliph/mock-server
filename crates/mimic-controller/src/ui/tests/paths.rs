//! #986: the causes and the merges of `GET /v1/workloads/<ns>/<dep>/endpoints` (spec §7.5):
//! PTH-08 (I).

use serde_json::json;

use super::*;
use crate::workloads::WorkloadCache;

#[tokio::test]
async fn pth_08_the_route_gives_the_causes_and_the_places_near_the_limit() {
    let store = store(&valkey_url());
    let ns = unique("pth08");
    let workloads = Arc::new(WorkloadCache::synced_with_settings(&[(
        &ns,
        "w",
        "pay",
        &[],
        &[],
    )]));
    workloads.set_paths(&ns, "w", vec!["/p/{sku}".into()]);
    store.set_workloads(workloads);
    // 24 literals under /near: three quarters of the limit of 32; 33 under /over.
    let paths: Vec<String> = (0..24)
        .map(|i| format!("/near/n{i}x"))
        .chain((0..33).map(|i| format!("/over/o{i}x")))
        .chain(["/p/ab".to_string(), "/u/42".to_string()])
        .collect();
    let calls: Vec<(&str, u16)> = paths.iter().map(|p| (p.as_str(), 200)).collect();
    let push = push_of("pay-1", 1, &calls);
    store.push(&ns, "pay", push).await.expect("push applied");
    let answer = get(&store, &format!("/v1/workloads/{ns}/pay/endpoints")).await;
    assert_eq!(answer.status, 200);
    let body = answer.json();
    let causes = |template: &str| {
        let rows = body["endpoints"].as_array().unwrap();
        let row = rows.iter().find(|row| row["template"] == template);
        row.expect("the endpoint is in the list")["parameters"].clone()
    };
    assert_eq!(causes("/p/{p_id}"), json!(["declared"]));
    assert_eq!(causes("/over/{over_id}"), json!(["limit"]));
    assert_eq!(causes("/u/{u_id}"), json!(["value"]));
    assert_eq!(causes("/near/n0x"), json!(null));
    let merge = |template: &str, literals: u64, merged: bool| {
        json!({
            "direction": "inbound",
            "limit": 32,
            "literals": literals,
            "merged": merged,
            "port": 80,
            "template": template,
        })
    };
    let want = json!([
        merge("/near/{near_id}", 24, false),
        merge("/over/{over_id}", 0, true)
    ]);
    assert_eq!(body["merges"], want);
    assert_eq!(body["merges_truncated"], false);
}

/// The behaviour of the page itself is checked in a browser; this test holds its wiring.
#[test]
fn pth_08_the_deployment_page_shows_the_merges() {
    let js = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/mimic.js")).unwrap();
    for needle in ["mergesBlock(", ".merges", "spec.discovery.paths"] {
        assert!(js.contains(needle), "mimic.js lacks {needle}");
    }
}
