//! #608 step 2: `Mimic-Mock-Tcp` on the egress answer, and `Mimic-Relayed` checked and written
//! to `:relayed` (spec §7.3, §7.7): MTC-06 (I).

use super::egress::{Pulled, pull, push_report};
use super::v2::{AUTHORITY, outbound_report};
use super::*;
use crate::workloads::{MockSettings, TcpPolicy};

/// Sets `spec.mode` and `spec.mock.tcp` of the `MimicWorkload` of `pay`.
fn workload(s: &Setup, mode: &str, tcp: TcpPolicy) {
    s.api
        .workloads
        .apply(&s.ns, "pay-workload", "pay", vec![], vec![]);
    s.api.workloads.set_mock(
        &s.ns,
        "pay-workload",
        MockSettings {
            mock: mode == "mock",
            discovery: mode == "discovery",
            tcp,
            ..MockSettings::default()
        },
    );
}

/// A pull by the pod of `pay` that sends each of `relayed` as a `Mimic-Relayed` value.
async fn pull_relayed(s: &Setup, none_match: Option<&str>, relayed: &[&str]) -> Pulled {
    let tok = token(&s.ns, "pay", "t");
    let mut request = Request::builder()
        .method(Method::GET)
        .uri("/v1/workloads/pay/egress?format=1")
        .header("authorization", format!("Bearer {tok}"));
    if let Some(value) = none_match {
        request = request.header("if-none-match", value);
    }
    for value in relayed {
        request = request.header("mimic-relayed", *value);
    }
    let mut request = request.body(Body::empty()).unwrap();
    request.extensions_mut().insert(Peer(PEER.parse().unwrap()));
    let response = s.router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Pulled {
        status,
        headers,
        bytes: bytes.to_vec(),
    }
}

async fn relayed(s: &Setup) -> BTreeMap<String, String> {
    let key = keys(&s.ns, "pay").unwrap().relayed;
    redis::cmd("HGETALL")
        .arg(key)
        .query_async(&mut conn().await)
        .await
        .unwrap()
}

/// `:relayed` once `done` holds: the write runs after the answer.
async fn relayed_when(
    s: &Setup,
    done: impl Fn(&BTreeMap<String, String>) -> bool,
) -> BTreeMap<String, String> {
    for _ in 0..200 {
        let found = relayed(s).await;
        if done(&found) {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("`:relayed` never reached the expected state");
}

/// `:pulls` of `pay` holds a field written at or after `after` (Unix ms) for its pod: the
/// write of that pull ended.
async fn pulled_since(s: &Setup, after: u128) {
    let key = keys(&s.ns, "pay").unwrap().pulls;
    for _ in 0..200 {
        let pulls: BTreeMap<String, String> = redis::cmd("HGETALL")
            .arg(&key)
            .query_async(&mut conn().await)
            .await
            .unwrap();
        let at = pulls
            .get(&pod_of("pay"))
            .and_then(|f| f.split_once(' '))
            .and_then(|(_, ms)| ms.parse::<u128>().ok());
        if at.is_some_and(|at| at >= after) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the `:pulls` write never ended");
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

#[tokio::test]
async fn mtc_06_answers_in_mock_carry_the_tcp_policy_and_4xx_do_not() {
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &outbound_report(&[AUTHORITY])).await;
    workload(&s, "mock", TcpPolicy::Refuse);
    let first = pull(&s, "pay", None).await;
    assert_eq!(first.status, 200, "{}", first.text());
    assert_eq!(first.header("mimic-mock-tcp"), Some("refuse"));
    let held = first.etag();
    let cached = pull(&s, "pay", Some(&held)).await;
    assert_eq!(
        (cached.status, cached.header("mimic-mock-tcp")),
        (304, Some("refuse"))
    );

    workload(&s, "mock", TcpPolicy::Relay);
    let relay = pull(&s, "pay", Some(&held)).await;
    assert_eq!(
        (relay.status, relay.header("mimic-mock-tcp")),
        (304, Some("relay"))
    );
    // The policy is outside the ETag.
    assert_eq!(relay.etag(), held);

    // `refuse` in discovery and in none: no header.
    for mode in ["discovery", "none"] {
        workload(&s, mode, TcpPolicy::Refuse);
        let full = pull(&s, "pay", None).await;
        assert_eq!((full.status, full.header("mimic-mock-tcp")), (200, None));
        let cached = pull(&s, "pay", Some(&held)).await;
        assert_eq!(
            (cached.status, cached.header("mimic-mock-tcp")),
            (304, None)
        );
    }

    // Refusals before the caller is authorized, and of a bad request, carry no policy.
    workload(&s, "mock", TcpPolicy::Refuse);
    let tok = token(&s.ns, "pay", "t");
    for (credential, query, status) in [
        (None, "?format=1", 401),
        (Some("other-pod"), "?format=1", 403),
        (Some(tok.as_str()), "?format=3", 400),
    ] {
        let answer =
            super::egress::request(&s.router, Method::GET, credential, "pay", query, None).await;
        assert_eq!(answer.status, status);
        assert_eq!(answer.header("mimic-mock-tcp"), None);
    }
    // Without Valkey: a sidecar that enters mock on this answer must also refuse (#900).
    let down = setup(Options {
        valkey: "redis://127.0.0.1:1".to_string(),
        ..Options::default()
    });
    workload(&down, "mock", TcpPolicy::Refuse);
    let answer = pull(&down, "pay", None).await;
    assert_eq!(
        (answer.status, answer.header("mimic-mock-tcp")),
        (503, Some("refuse"))
    );
}

#[tokio::test]
async fn mtc_06_a_valid_header_is_written_canonical_with_the_expiry_of_pulls() {
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &outbound_report(&[AUTHORITY])).await;
    workload(&s, "mock", TcpPolicy::Relay);
    let first = pull_relayed(&s, None, &["[fd00::1]:6379,10.0.0.1:05432,more"]).await;
    assert_eq!(first.status, 200, "{}", first.text());
    let found = relayed_when(&s, |r| r.contains_key(&pod_of("pay"))).await;
    assert_eq!(found[&pod_of("pay")], "10.0.0.1:5432,[fd00::1]:6379,more");
    let key = keys(&s.ns, "pay").unwrap().relayed;
    let mut c = conn().await;
    let field_ttl: Vec<i64> = redis::cmd("HPTTL")
        .arg(&key)
        .arg("FIELDS")
        .arg(1)
        .arg(pod_of("pay"))
        .query_async(&mut c)
        .await
        .unwrap();
    // As `:pulls`: the field lasts one day at most, the key the store TTL (30 days here).
    assert!((1..=86_400_000).contains(&field_ttl[0]), "{field_ttl:?}");
    let key_ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(key_ttl > 86_400_000, "{key_ttl}");

    // A 304 writes it too.
    let cached = pull_relayed(&s, Some(&first.etag()), &["10.0.0.2:80"]).await;
    assert_eq!(cached.status, 304);
    let found = relayed_when(&s, |r| {
        r.get(&pod_of("pay")).map(String::as_str) == Some("10.0.0.2:80")
    })
    .await;
    assert_eq!(found.len(), 1);

    // The next pull without the header removes the field.
    let next = pull_relayed(&s, Some(&first.etag()), &[]).await;
    assert_eq!(next.status, 304);
    let found = relayed_when(&s, |r| !r.contains_key(&pod_of("pay"))).await;
    assert!(found.is_empty());
}

#[tokio::test]
async fn mtc_06_a_bad_header_changes_nothing_in_the_answer_removes_the_field_and_warns_once() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &outbound_report(&[AUTHORITY])).await;
    workload(&s, "mock", TcpPolicy::Refuse);
    let good = pull_relayed(&s, None, &["10.0.0.1:5432"]).await;
    assert_eq!(good.status, 200);
    relayed_when(&s, |r| r.contains_key(&pod_of("pay"))).await;

    let nine: Vec<String> = (1..=9).map(|i| format!("10.0.0.{i}:80")).collect();
    let bad_values = [
        vec![nine.join(",")],
        vec!["db:5432".to_string()],
        vec!["10.0.0.1:0".to_string()],
        vec!["10.0.0.1:80".to_string(), "10.0.0.2:80".to_string()],
    ];
    for bad in &bad_values {
        let bad: Vec<&str> = bad.iter().map(String::as_str).collect();
        let before = now_ms();
        let answer = pull_relayed(&s, None, &bad).await;
        assert_eq!(
            (answer.status, answer.etag(), answer.text()),
            (200, good.etag(), good.text())
        );
        assert_eq!(answer.header("mimic-mode"), Some("mock"));
        assert_eq!(answer.header("mimic-mock-tcp"), Some("refuse"));
        let cached = pull_relayed(&s, Some(&good.etag()), &bad).await;
        assert_eq!((cached.status, cached.etag()), (304, good.etag()));
        pulled_since(&s, before).await;
        let found = relayed_when(&s, |r| !r.contains_key(&pod_of("pay"))).await;
        assert!(found.is_empty());
        // Back to a valid value before the next bad one.
        let _ = pull_relayed(&s, None, &["10.0.0.1:5432"]).await;
        relayed_when(&s, |r| r.contains_key(&pod_of("pay"))).await;
    }
    let warnings: Vec<Value> = super::lines(&capture)
        .into_iter()
        .filter(|l| l["message"] == "relayed header refused")
        .collect();
    assert_eq!(warnings.len(), 1, "one WARN per deployment");
    assert_eq!(warnings[0]["level"], "WARN");
    assert_eq!(warnings[0]["namespace"], s.ns.as_str());
    assert_eq!(warnings[0]["deployment"], "pay");
}
