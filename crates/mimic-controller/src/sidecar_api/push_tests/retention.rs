//! #609 (spec §7.3 "Retention in mock", §7.7 `:pulls`): MRT-01 and MRT-04 on the controller,
//! with a Valkey. A deployment in mock keeps its outbound data and its keys.

use mimic_core::discovery::store::merge_bounded;

use super::egress::{pull, request, stored_outbound};
use super::grpc::grpc_report_of;
use super::v2::{AUTHORITY, outbound_report};
use super::*;
use crate::store::{Push, SeqId};
use crate::workloads::MockSettings;

const SESSION: &str = "0123456789abcdef0123456789abcdef";
const OLD_DAYS: u64 = 40;

/// Sets `spec.mode` of the `MimicWorkload` naming `pay`.
fn mode(s: &Setup, mock: bool) {
    s.api.workloads.set_mock(
        &s.ns,
        "pay-workload",
        MockSettings {
            mock,
            discovery: !mock,
            factor: 100,
            passthrough: Vec::new(),
        },
    );
}

/// Inbound and outbound data, plain and gRPC, last seen `days` ago.
fn aged(days: u64) -> Report {
    let report = merge_bounded(
        outbound_report(&[AUTHORITY]),
        grpc_report_of("/pkg.Users/Get", true),
        &LIMITS,
    )
    .report;
    let mut report = report;
    report.stamp(today() - days);
    report
}

fn push_of(deployment: &str, seq: u64, report: &Report) -> Push {
    Push {
        pod: pod_of(deployment),
        seq: Some(SeqId::parse(SESSION, seq).expect("valid seq")),
        json: report.to_json().expect("serialises"),
    }
}

async fn get(key: &str) -> Option<String> {
    redis::cmd("GET")
        .arg(key)
        .query_async(&mut conn().await)
        .await
        .unwrap()
}

/// The `mimic_store_expired_total` lines of `s`, by kind.
fn expired(s: &Setup) -> BTreeMap<String, u64> {
    s.metrics
        .encode()
        .lines()
        .filter_map(|l| l.strip_prefix("mimic_store_expired_total{kind=\""))
        .filter_map(|l| {
            let (kind, value) = l.split_once("\"} ")?;
            Some((kind.to_string(), value.parse().ok()?))
        })
        .collect()
}

fn count(counts: &BTreeMap<String, u64>, kind: &str) -> u64 {
    counts.get(kind).copied().unwrap_or(0)
}

/// The expiry of `key` in ms: -2 without the key.
async fn pttl(key: &str) -> i64 {
    redis::cmd("PTTL")
        .arg(key)
        .query_async(&mut conn().await)
        .await
        .unwrap()
}

async fn etags(s: &Setup) -> (String, String) {
    let token = token(&s.ns, "pay", "t");
    let format = |n: u8| {
        let (router, token) = (s.router.clone(), token.clone());
        async move {
            let got = request(
                &router,
                Method::GET,
                Some(&token),
                "pay",
                &format!("?format={n}"),
                None,
            )
            .await;
            assert_eq!(got.status, 200, "the pull is answered");
            got.etag()
        }
    };
    (format(1).await, format(2).await)
}

#[tokio::test]
async fn mrt_01_a_push_in_mock_keeps_the_outbound_part_whatever_its_age() {
    let s = setup(Options {
        ttl: Duration::from_secs(DAY),
        ..Options::default()
    });
    mode(&s, true);
    let k = keys(&s.ns, "pay").unwrap();
    let store = &s.api.store;
    assert_eq!(
        store
            .push(&s.ns, "pay", push_of("pay", 1, &aged(OLD_DAYS)))
            .await,
        Ok(Outcome::Applied)
    );
    let outbound = get(&k.outbound).await.expect("an :outbound");
    let grpc = get(&k.grpc).await.expect("a :grpc");
    assert!(
        outbound.contains(AUTHORITY),
        "the stored outbound part holds the scope"
    );
    let digest = store.outbound_digest(&s.ns, "pay").await.unwrap();
    let etags_before = etags(&s).await;
    let before = expired(&s);

    // Fresh inbound data, applied in mock: the outbound part, 40 days old, stays.
    let mut fresh = report_of(&["/fresh"]);
    fresh.stamp(today());
    assert_eq!(
        store.push(&s.ns, "pay", push_of("pay", 2, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(get(&k.outbound).await, Some(outbound.clone()));
    assert_eq!(get(&k.grpc).await, Some(grpc.clone()));
    assert_eq!(store.outbound_digest(&s.ns, "pay").await.unwrap(), digest);
    assert_eq!(etags(&s).await, etags_before);
    assert_eq!(expired(&s), before, "no outbound item is counted in mock");
    let report = get(&k.report).await.expect("a :report");
    assert!(
        report.contains("/fresh"),
        "the fresh inbound data is stored"
    );

    // The mode leaves mock: the next write drops what is older than the TTL.
    mode(&s, false);
    let meta = stored_meta(&s, "pay").await;
    let endpoints: u64 = meta["endpoints_outbound"].parse().unwrap();
    assert_eq!(endpoints, 2, "two outbound endpoints are stored");
    assert_eq!(
        store.push(&s.ns, "pay", push_of("pay", 3, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(stored_outbound(&s, "pay").await, None);
    assert_eq!(get(&k.grpc).await, None);
    let after = expired(&s);
    assert_eq!(
        count(&after, "endpoint") - count(&before, "endpoint"),
        endpoints
    );
    assert_eq!(count(&after, "authority") - count(&before, "authority"), 1);
    assert!(
        count(&after, "sample") > count(&before, "sample"),
        "outbound samples are counted"
    );
}

#[tokio::test]
async fn mrt_01_a_push_with_the_mode_discovery_drops_the_old_outbound_part() {
    let s = setup(Options {
        ttl: Duration::from_secs(DAY),
        ..Options::default()
    });
    mode(&s, false);
    let k = keys(&s.ns, "pay").unwrap();
    let store = &s.api.store;
    let mut fresh = report_of(&["/fresh"]);
    fresh.stamp(today());
    assert_eq!(
        store
            .push(&s.ns, "pay", push_of("pay", 1, &aged(OLD_DAYS)))
            .await,
        Ok(Outcome::Applied)
    );
    assert_eq!(
        store.push(&s.ns, "pay", push_of("pay", 2, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(get(&k.outbound).await, None);
    assert_eq!(get(&k.grpc).await, None);
    assert!(
        count(&expired(&s), "endpoint") >= 2,
        "the old outbound endpoints are counted"
    );
}

#[tokio::test]
async fn mrt_01_inbound_data_still_expires_in_mock() {
    let s = setup(Options {
        ttl: Duration::from_secs(DAY),
        ..Options::default()
    });
    mode(&s, true);
    let k = keys(&s.ns, "pay").unwrap();
    let store = &s.api.store;
    assert_eq!(
        store
            .push(&s.ns, "pay", push_of("pay", 1, &aged(OLD_DAYS)))
            .await,
        Ok(Outcome::Applied)
    );
    let report = get(&k.report).await.expect("a :report");
    assert!(!report.contains("/in"), "the old inbound data is dropped");
    assert!(
        count(&expired(&s), "endpoint") >= 1,
        "the old inbound endpoints are counted"
    );
    assert!(get(&k.outbound).await.is_some());
}

/// Pushes a fresh report of `deployment` to the store, so that its four keys exist with the
/// expiry of the store.
async fn seed(s: &Setup, deployment: &str) {
    let mut report = merge_bounded(
        outbound_report(&[AUTHORITY]),
        grpc_report_of("/pkg.Users/Get", true),
        &LIMITS,
    )
    .report;
    report.stamp(today());
    assert_eq!(
        s.api
            .store
            .push(&s.ns, deployment, push_of(deployment, 1, &report))
            .await,
        Ok(Outcome::Applied)
    );
    for key in data_keys(s, deployment) {
        let ttl = pttl(&key).await;
        assert!(
            (1..=10_000).contains(&ttl),
            "a seeded key has the expiry of the store"
        );
    }
}

fn data_keys(s: &Setup, deployment: &str) -> [String; 4] {
    let k = keys(&s.ns, deployment).unwrap();
    [k.report, k.outbound, k.grpc, k.meta]
}

fn ttl_options() -> Options {
    Options {
        ttl: Duration::from_secs(10),
        ..Options::default()
    }
}

#[tokio::test]
async fn mrt_04_pulls_in_mock_keep_the_keys_of_the_deployment_and_of_no_other() {
    let s = setup(ttl_options());
    mode(&s, true);
    seed(&s, "pay").await;
    seed(&s, "web").await;
    let started = std::time::Instant::now();
    let mut held = None;
    // 30 s of pulls, every 2 s, with no push.
    for _ in 0..15 {
        let got = pull(&s, "pay", held.as_deref()).await;
        assert!(matches!(got.status, 200 | 304), "the pull is answered");
        assert_eq!(got.header("mimic-mode"), Some("mock"));
        held = Some(got.etag());
        tokio::time::sleep(Duration::from_millis(500)).await;
        for key in data_keys(&s, "pay") {
            let ttl = pttl(&key).await;
            assert!(
                ttl > 0 && ttl <= 10_000,
                "a pulled key keeps an expiry of at most the TTL"
            );
        }
        if started.elapsed() > Duration::from_secs(12) {
            for key in data_keys(&s, "web") {
                assert_eq!(pttl(&key).await, -2, "the other deployment expires");
            }
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    assert!(started.elapsed() >= Duration::from_secs(30));
}

#[tokio::test]
async fn mrt_04_pulls_in_discovery_do_not_refresh_the_keys() {
    let s = setup(ttl_options());
    mode(&s, false);
    seed(&s, "pay").await;
    let started = std::time::Instant::now();
    let mut held = None;
    while started.elapsed() < Duration::from_secs(9) {
        let got = pull(&s, "pay", held.as_deref()).await;
        assert!(matches!(got.status, 200 | 304), "the pull is answered");
        assert_eq!(got.header("mimic-mode"), Some("discovery"));
        held = Some(got.etag());
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    for key in data_keys(&s, "pay") {
        assert_eq!(pttl(&key).await, -2, "a data key expires after the TTL");
    }
}

#[tokio::test]
async fn mrt_04_a_pull_creates_no_key_but_the_pulls_field() {
    let s = setup(ttl_options());
    mode(&s, true);
    let got = pull(&s, "pay", None).await;
    assert_eq!(got.status, 200, "the pull is answered");
    let k = keys(&s.ns, "pay").unwrap();
    for _ in 0..200 {
        let pulls: i64 = redis::cmd("HLEN")
            .arg(&k.pulls)
            .query_async(&mut conn().await)
            .await
            .unwrap();
        if pulls == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for key in data_keys(&s, "pay") {
        assert_eq!(pttl(&key).await, -2, "a pull creates no data key");
    }
    let pulls: i64 = redis::cmd("HLEN")
        .arg(&k.pulls)
        .query_async(&mut conn().await)
        .await
        .unwrap();
    assert_eq!(pulls, 1);
}
