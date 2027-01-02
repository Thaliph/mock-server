//! MCK-27 (#988): `GET /v1/workloads/{namespace}/{deployment}/match-breakdown`.

use std::collections::BTreeMap;

use mimic_core::mock::breakdown::{MatchTierCounts, PodMatchBreakdown};

use super::*;

fn pod_snap(exact: u64, endpoint: u64, fallback: u64, miss: u64) -> PodMatchBreakdown {
    let mut by_endpoint = BTreeMap::new();
    by_endpoint.insert(
        "GET users.test:80/users/{users_id}".to_string(),
        MatchTierCounts {
            exact,
            endpoint,
            fallback,
            miss,
        },
    );
    PodMatchBreakdown {
        by_endpoint,
        truncated: false,
    }
}

#[tokio::test]
async fn mck_27_get_match_breakdown_merges_pods_and_checks_thresholds() {
    let store = store(&valkey_url());
    let ns = unique("mck27");
    let path = format!("/v1/workloads/{ns}/pay/match-breakdown");

    // Empty returns passed with zeros.
    let none = get(&store, &path).await;
    assert_eq!(none.status, 200);
    assert_eq!(none.json()["total"], 0);
    assert_eq!(none.json()["passed"], true);
    assert_eq!(none.json()["truncated"], false);

    // Two pods merge: (2,1,0,0) + (2,0,1,0) = (4,1,1,0) -> approximate = 333 permille.
    store
        .write_match_breakdown(&ns, "pay", "pay-1", &pod_snap(2, 1, 0, 0))
        .await
        .unwrap();
    store
        .write_match_breakdown(&ns, "pay", "pay-2", &pod_snap(2, 0, 1, 0))
        .await
        .unwrap();

    let ok = get(&store, &format!("{path}?maxApproximatePermille=333")).await;
    assert_eq!(ok.status, 200);
    let body = ok.json();
    assert_eq!(body["total"], 6);
    assert_eq!(body["sharesPermille"]["approximate"], 333);
    assert_eq!(body["passed"], true);

    let fail = get(&store, &format!("{path}?maxApproximatePermille=300")).await;
    assert_eq!(fail.status, 200);
    assert_eq!(fail.json()["passed"], false);
    assert!(
        !fail.json()["violations"].as_array().unwrap().is_empty(),
        "expected violations when approximate 333 > 300"
    );

    // Invalid or out-of-range query param returns 400.
    assert_eq!(
        get(&store, &format!("{path}?maxApproximatePermille=1001"))
            .await
            .status,
        400
    );
    assert_eq!(
        get(&store, &format!("{path}?maxFallbackPermille=abc"))
            .await
            .status,
        400
    );
}
