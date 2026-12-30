//! MCK-27 (#988): `POST /v1/workloads/{deployment}/match-breakdown` and `:match_breakdown`.

use std::collections::BTreeMap;

use mimic_core::mock::breakdown::{MAX_BREAKDOWN_BYTES, MatchTierCounts, PodMatchBreakdown};

use super::*;

fn payload(exact: u64, endpoint: u64, fallback: u64, miss: u64) -> Vec<u8> {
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
    .to_json()
}

async fn post_breakdown(s: &Setup, deployment: &str, token: Option<&str>, body: Vec<u8>) -> Answer {
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(format!("/v1/workloads/{deployment}/match-breakdown"))
        .header("content-length", body.len());
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let mut req = req.body(Body::from(body)).unwrap();
    req.extensions_mut().insert(Peer(PEER.parse().unwrap()));
    let resp = s.router.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let retry_after = resp
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    Answer {
        status,
        retry_after,
        bytes: bytes.to_vec(),
    }
}

#[tokio::test]
async fn mck_27_post_match_breakdown_stores_per_pod_and_enforces_bounds_and_auth() {
    let s = setup(Options::default());
    let own = token(&s.ns, "pay", "t");

    // Unauthorized fails 401.
    let unauth = post_breakdown(&s, "pay", None, payload(1, 0, 0, 0)).await;
    assert_eq!(unauth.status, 401);

    // Valid snapshot stores under :match_breakdown.
    let ok = post_breakdown(&s, "pay", Some(&own), payload(4, 1, 1, 0)).await;
    assert_eq!(ok.status, 200);
    let stored: BTreeMap<String, String> = redis::cmd("HGETALL")
        .arg(keys(&s.ns, "pay").unwrap().match_breakdown)
        .query_async(&mut conn().await)
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    let parsed = PodMatchBreakdown::parse(stored.values().next().unwrap().as_bytes()).unwrap();
    assert_eq!(
        parsed.by_endpoint["GET users.test:80/users/{users_id}"].exact,
        4
    );

    // Oversized body fails 413.
    let big = post_breakdown(&s, "pay", Some(&own), vec![b' '; MAX_BREAKDOWN_BYTES + 1]).await;
    assert_eq!(big.status, 413);

    // Malformed body fails 400.
    let bad = post_breakdown(&s, "pay", Some(&own), b"{".to_vec()).await;
    assert_eq!(bad.status, 400);

    // Empty snapshot removes pod entry.
    let empty = PodMatchBreakdown::default().to_json();
    let cleared = post_breakdown(&s, "pay", Some(&own), empty).await;
    assert_eq!(cleared.status, 200);
    let stored_after: BTreeMap<String, String> = redis::cmd("HGETALL")
        .arg(keys(&s.ns, "pay").unwrap().match_breakdown)
        .query_async(&mut conn().await)
        .await
        .unwrap();
    assert!(stored_after.is_empty());
}
