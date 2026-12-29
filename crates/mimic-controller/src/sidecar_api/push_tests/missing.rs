//! #1027: `POST /v1/workloads/{deployment}/missing` (spec §7.2) and `:missing` (§7.3): MIS-06 and
//! MIS-07 (I).

use mimic_core::mock::{MAX_MISSING_BYTES, Missing, MissingCalls};

use super::*;

const ROUTE: &str = "/v1/workloads/{deployment}/missing";

fn list(templates: &[&str]) -> Vec<u8> {
    let calls = templates
        .iter()
        .map(|template| Missing {
            authority: "users.test:80".into(),
            count: 2,
            last_seen: 1_700_000_000,
            method: "GET".into(),
            reason: "no_match".into(),
            template: (*template).into(),
        })
        .collect();
    let list = MissingCalls {
        calls,
        truncated: false,
    };
    list.to_json()
}

async fn post(s: &Setup, token: Option<&str>, method: Method, body: Vec<u8>) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri("/v1/workloads/pay/missing")
        .header("content-length", body.len());
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let mut request = request.body(Body::from(body)).unwrap();
    request.extensions_mut().insert(Peer(PEER.parse().unwrap()));
    let response = s.router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Answer {
        status,
        retry_after: None,
        bytes: bytes.to_vec(),
    }
}

async fn stored(s: &Setup) -> BTreeMap<String, String> {
    redis::cmd("HGETALL")
        .arg(keys(&s.ns, "pay").unwrap().missing)
        .query_async(&mut conn().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn mis_06_a_list_replaces_the_one_of_its_pod_and_an_empty_one_removes_it() {
    let s = setup(Options::default());
    let own = token(&s.ns, "pay", "t");
    for templates in [&["/a", "/b"][..], &["/c"][..]] {
        let answer = post(&s, Some(&own), Method::POST, list(templates)).await;
        assert_eq!(answer.status, 200);
    }
    let held = stored(&s).await;
    assert_eq!(held.keys().collect::<Vec<_>>(), [&pod_of("pay")]);
    assert_eq!(held[&pod_of("pay")].as_bytes(), list(&["/c"]));
    let expiry: Vec<i64> = redis::cmd("HPTTL")
        .arg(keys(&s.ns, "pay").unwrap().missing)
        .arg("FIELDS")
        .arg(1)
        .arg(pod_of("pay"))
        .query_async(&mut conn().await)
        .await
        .unwrap();
    assert!(expiry[0] > 0 && expiry[0] <= (DAY * 1000) as i64);

    let answer = post(&s, Some(&own), Method::POST, list(&[])).await;
    assert_eq!(answer.status, 200);
    assert!(stored(&s).await.is_empty());
}

#[tokio::test]
async fn mis_06_what_is_not_valid_is_refused_and_not_stored() {
    let s = setup(Options::default());
    let own = token(&s.ns, "pay", "t");
    let other = token(&s.ns, "other", "t");
    let good = || list(&["/a"]);
    for (case, token, method, body, status) in [
        (1, None, Method::POST, good(), 401),
        (2, Some(&other), Method::POST, good(), 403),
        (3, Some(&own), Method::GET, Vec::new(), 405),
        (4, Some(&own), Method::POST, b"{}".to_vec(), 400),
        (5, Some(&own), Method::POST, list(&["a?b"]), 400),
        (
            6,
            Some(&own),
            Method::POST,
            vec![b' '; MAX_MISSING_BYTES + 1],
            413,
        ),
        // The workload is checked before the body.
        (
            7,
            Some(&other),
            Method::POST,
            vec![b' '; MAX_MISSING_BYTES + 1],
            403,
        ),
    ] {
        let answer = post(&s, token.map(String::as_str), method, body).await;
        assert_eq!(answer.status, status, "case {case}");
    }
    assert!(stored(&s).await.is_empty());
    let refused =
        format!("mimic_sidecar_api_requests_total{{endpoint=\"{ROUTE}\",result=\"invalid\"}}");
    assert_eq!(series(&s.metrics, &refused), Some(2.0));
}

#[tokio::test]
async fn mis_06_the_detectors_run_again_before_the_store() {
    let s = setup(Options::default());
    let own = token(&s.ns, "pay", "t");
    let answer = post(
        &s,
        Some(&own),
        Method::POST,
        list(&["/reset/canary@example.test"]),
    )
    .await;
    assert_eq!(answer.status, 200);
    let held = stored(&s).await;
    assert_eq!(held[&pod_of("pay")].as_bytes(), list(&["/reset/{param2}"]));
}

#[tokio::test]
async fn mis_07_a_deployment_holds_the_lists_of_64_pods() {
    let s = setup(Options::default());
    let own = token(&s.ns, "pay", "t");
    let key = keys(&s.ns, "pay").unwrap().missing;
    for pod in 0..64 {
        let () = redis::cmd("HSET")
            .arg(&key)
            .arg(format!("pay-{pod}"))
            .arg(list(&["/a"]))
            .query_async(&mut conn().await)
            .await
            .unwrap();
    }
    let answer = post(&s, Some(&own), Method::POST, list(&["/b"])).await;
    assert_eq!(answer.status, 507);
    assert_eq!(stored(&s).await.len(), 64);
    // A pod that has a place keeps it.
    let () = redis::cmd("HDEL")
        .arg(&key)
        .arg("pay-0")
        .query_async(&mut conn().await)
        .await
        .unwrap();
    for templates in [&["/b"][..], &["/c"][..]] {
        let answer = post(&s, Some(&own), Method::POST, list(templates)).await;
        assert_eq!(answer.status, 200);
    }
    assert_eq!(stored(&s).await.len(), 64);
}

#[tokio::test]
async fn mis_07_503_when_valkey_is_down() {
    let s = setup(Options {
        valkey: "redis://127.0.0.1:1".to_string(),
        ..Options::default()
    });
    let own = token(&s.ns, "pay", "t");
    let answer = post(&s, Some(&own), Method::POST, list(&["/a"])).await;
    assert_eq!(answer.status, 503);
}
