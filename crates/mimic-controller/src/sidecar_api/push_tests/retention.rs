//! #609 (spec §7.3 "Retention in mock", §7.7 `:pulls`): MRT-01 and MRT-04 on the controller,
//! with a Valkey. A deployment in mock keeps its outbound data and its keys.

use mimic_core::discovery::report::Via;
use mimic_core::discovery::scope::ScopeKey;
use mimic_core::discovery::store::merge_bounded;

use super::egress::{pull, request, stored_outbound};
use super::grpc::grpc_report_of;
use super::v2::{AUTHORITY, outbound_report};
use super::*;
use crate::store::{Push, SeqId, StoreError};
use crate::workloads::{MockSettings, WorkloadCache};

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
            ..MockSettings::default()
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
        is_final: false,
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
async fn mrt_01_a_write_before_the_workload_cache_has_synced_keeps_the_outbound_part() {
    let ns = unique("shop");
    let mut metrics = Metrics::new("controller", "test");
    let store = Store::new(
        redis::Client::open(valkey_url()).expect("a valid URL"),
        StoreConfig {
            ttl: Duration::from_secs(DAY),
            limits: LIMITS,
            max_deployments: 50,
            max_assets: 8,
        },
        StoreMetrics::register(metrics.registry_mut()),
    );
    let cache = Arc::new(WorkloadCache::new());
    assert!(!cache.is_synced());
    store.set_workloads(cache);
    let k = keys(&ns, "pay").unwrap();
    assert_eq!(
        store
            .push(&ns, "pay", push_of("pay", 1, &aged(OLD_DAYS)))
            .await,
        Ok(Outcome::Applied)
    );
    let outbound = get(&k.outbound).await.expect("an :outbound");
    let grpc = get(&k.grpc).await.expect("a :grpc");
    let mut fresh = report_of(&["/fresh"]);
    fresh.stamp(today());
    assert_eq!(
        store.push(&ns, "pay", push_of("pay", 2, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(get(&k.outbound).await, Some(outbound));
    assert_eq!(get(&k.grpc).await, Some(grpc));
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

/// Makes `deployment` a deployment in mock, by a `MimicWorkload` of its own.
fn mock_workload(s: &Setup, deployment: &str) {
    let name = format!("{deployment}-workload");
    s.api
        .workloads
        .apply(&s.ns, &name, deployment, Vec::new(), Vec::new());
    s.api.workloads.set_mock(
        &s.ns,
        &name,
        MockSettings {
            mock: true,
            discovery: false,
            factor: 100,
            passthrough: Vec::new(),
            ..MockSettings::default()
        },
    );
}

/// The score of `member` in the sorted set `key`, in Unix ms.
async fn score(key: &str, member: &str) -> Option<u64> {
    redis::cmd("ZSCORE")
        .arg(key)
        .arg(member)
        .query_async::<Option<f64>>(&mut conn().await)
        .await
        .unwrap()
        .map(|s| s as u64)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[tokio::test]
async fn mrt_04_pulls_in_mock_keep_the_deployment_in_the_indexes_and_counted_against_the_cap() {
    let mut options = ttl_options();
    options.max_deployments = 2;
    let s = setup(options);
    for deployment in ["a", "b", "d"] {
        mock_workload(&s, deployment);
    }
    seed(&s, "a").await;
    seed(&s, "b").await;
    // A deployment that is in no index, with a key that a pull must not refresh.
    let d = keys(&s.ns, "d").unwrap();
    let _: () = redis::pipe()
        .cmd("SET")
        .arg(&d.report)
        .arg("{}")
        .ignore()
        .cmd("PEXPIRE")
        .arg(&d.report)
        .arg(100_000)
        .ignore()
        .query_async(&mut conn().await)
        .await
        .unwrap();
    // 14 s of pulls, every 2 s, with no push: past the TTL of 10 s.
    for _ in 0..7 {
        for deployment in ["a", "b", "d"] {
            let got = pull(&s, deployment, None).await;
            assert_eq!(got.header("mimic-mode"), Some("mock"));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let k = keys(&s.ns, "a").unwrap();
    for deployment in ["a", "b"] {
        let at = score(&k.ns_index, deployment)
            .await
            .expect("a deployment in mock stays in the namespace index");
        assert!(
            now_ms() - at <= 10_000,
            "its score is not older than the TTL"
        );
        let member = format!("{}/{deployment}", s.ns);
        let at = score(&k.workloads, &member)
            .await
            .expect("a deployment in mock stays in the workloads index");
        assert!(now_ms() - at <= 10_000);
    }
    assert_eq!(
        score(&k.ns_index, "d").await,
        None,
        "a pull adds no deployment to the index"
    );
    assert_eq!(score(&k.workloads, &format!("{}/d", s.ns)).await, None);
    assert!(
        pttl(&d.report).await > 50_000,
        "a pull refreshes no key of a deployment that is not in the index"
    );
    // The namespace is full: a third deployment is refused.
    let mut fresh = report_of(&["/fresh"]);
    fresh.stamp(today());
    assert_eq!(
        s.api.store.push(&s.ns, "c", push_of("c", 1, &fresh)).await,
        Err(StoreError::Deployments)
    );
}

/// One outbound exchange of the authority, whose response header `name` holds `value` (an
/// outbound request view redacts every request header outside an allowlist).
fn outbound_with_header(name: &str, value: &str) -> Report {
    let headers = [(name, value)];
    let mut report = Report::new(Some(pod_of("pay")));
    report.record_at(
        ScopeKey::Authority(AUTHORITY.to_string()),
        &Via {
            tls: true,
            sni: Some("api.example.com"),
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 443,
            method: "GET",
            path: "/v1/x",
            status: 200,
            head_ms: 3,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation {
                resp_headers: &headers,
                ..Observation::default()
            },
        },
    );
    report.stamp(today());
    report
}

const TENANT: &str = "CANARYtenantvalue67890";

fn redactions(s: &Setup) -> u64 {
    s.api.store.redactions.load(Ordering::SeqCst)
}

#[tokio::test]
async fn mrt_05_a_new_redact_name_applies_to_the_stored_samples_at_the_next_push_in_mock() {
    let s = setup(Options::default());
    mode(&s, true);
    let store = &s.api.store;
    let k = keys(&s.ns, "pay").unwrap();
    let held = outbound_with_header("x-xtrafield", TENANT);
    assert!(held.to_json().unwrap().contains(TENANT), "the name is new");
    assert_eq!(
        store.push(&s.ns, "pay", push_of("pay", 1, &held)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(redactions(&s), 1, "the first write redacts once");
    let before = get(&k.outbound).await.expect("an :outbound");
    assert!(before.contains(TENANT), "no rule covers the name yet");

    // The same rules: nothing runs again, and the bytes stay.
    let mut fresh = report_of(&["/fresh"]);
    fresh.stamp(today());
    assert_eq!(
        store.push(&s.ns, "pay", push_of("pay", 2, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(redactions(&s), 1, "a set of rules is applied once");
    assert_eq!(get(&k.outbound).await, Some(before));

    // A new name: the next push redacts the stored sample, in mock.
    s.api.workloads.apply(
        &s.ns,
        "pay-workload",
        "pay",
        Vec::new(),
        vec!["xtrafield".to_string()],
    );
    assert_eq!(
        store.push(&s.ns, "pay", push_of("pay", 3, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(redactions(&s), 2, "a new name applies the rules again");
    let after = get(&k.outbound).await.expect("an :outbound");
    assert!(!after.contains(TENANT), "the stored sample is redacted");
    assert!(after.contains(AUTHORITY), "the scope stays");
    let answered = pull(&s, "pay", None).await;
    assert_eq!(answered.status, 200);
    assert!(
        !String::from_utf8_lossy(&answered.bytes).contains(TENANT),
        "the egress answer holds no old value"
    );
}

#[tokio::test]
async fn pth_07_declared_paths_apply_to_the_stored_report_at_the_next_push() {
    let s = setup(Options::default());
    let store = &s.api.store;
    let push = async |sequence, paths: &[&str]| {
        let mut report = report_of(paths);
        report.stamp(today());
        let push = push_of("pay", sequence, &report);
        assert_eq!(
            store.push(&s.ns, "pay", push).await,
            Ok(Outcome::Applied),
            "push {sequence}"
        );
    };
    let templates = async || -> Vec<String> {
        let k = keys(&s.ns, "pay").unwrap();
        let stored = get(&k.report).await.expect("a :report");
        let report = Report::from_json(&stored).unwrap();
        report.endpoints().into_iter().map(|e| e.template).collect()
    };
    push(1, &["/p/ab", "/p/cd"]).await;
    assert_eq!(templates().await, ["/p/ab", "/p/cd"]);
    assert_eq!(redactions(&s), 1);

    let declare = |paths: &[&str]| {
        let paths = paths.iter().map(|p| p.to_string()).collect();
        s.api.workloads.set_paths(&s.ns, "pay-workload", paths);
    };
    declare(&["/p/{sku}", "/p/search"]);
    push(2, &["/other"]).await;
    assert_eq!(templates().await, ["/other", "/p/{p_id}"]);
    assert_eq!(redactions(&s), 2, "the new paths apply once");

    // A pod that does not have the paths yet sends its literals.
    push(3, &["/p/ef", "/p/search"]).await;
    assert_eq!(templates().await, ["/other", "/p/search", "/p/{p_id}"]);
    assert_eq!(redactions(&s), 2);

    // More literals than the limit elsewhere: the declared one stays.
    declare(&["/p/{sku}", "/p/search", "/q/keep"]);
    let many: Vec<String> = (0..=LIMITS.max_literals)
        .map(|i| format!("/q/v{i}x"))
        .collect();
    let mut many: Vec<&str> = many.iter().map(String::as_str).collect();
    many.push("/q/keep");
    push(4, &many).await;
    push(5, &["/q/keep", "/q/one-more"]).await;
    assert_eq!(
        templates().await,
        ["/other", "/p/search", "/p/{p_id}", "/q/keep", "/q/{q_id}"]
    );
}

#[tokio::test]
async fn mrt_05_a_write_that_conflicts_does_not_mark_the_rules_as_applied() {
    let s = setup(Options::default());
    let store = &s.api.store;
    let k = keys(&s.ns, "pay").unwrap();
    let meta = k.meta.clone();
    // A write by another replica between the read and the write of the first attempt.
    store.intrude_once(Box::pin(async move {
        let _: i64 = redis::cmd("HINCRBY")
            .arg(&meta)
            .arg("version")
            .arg(1)
            .query_async(&mut conn().await)
            .await
            .unwrap();
    }));
    let held = outbound_with_header("x-xtrafield", TENANT);
    assert_eq!(
        store.push(&s.ns, "pay", push_of("pay", 1, &held)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(
        redactions(&s),
        2,
        "the attempt that conflicted did not mark the rules, so the next one applies them"
    );
}

fn replica_store(ns: &str, redact: &[&str]) -> Arc<Store> {
    let mut metrics = Metrics::new("controller", "test");
    let store = Store::new(
        redis::Client::open(valkey_url().as_str()).expect("a valid URL"),
        StoreConfig {
            ttl: Duration::from_secs(30 * DAY),
            limits: LIMITS,
            max_deployments: 50,
            max_assets: 8,
        },
        StoreMetrics::register(metrics.registry_mut()),
    );
    let workloads = Arc::new(WorkloadCache::synced_with_settings(&[(
        ns,
        "pay-workload",
        "pay",
        &[],
        redact,
    )]));
    store.set_workloads(workloads);
    store
}

#[tokio::test]
async fn mrt_06_two_replicas_share_redaction_digest_in_meta_across_all_orders() {
    let mut c = conn().await;

    // Order 1: A(new) -> B(old) -> A(new) -> A2(new).
    let ns = unique("mrt06a");
    let k = keys(&ns, "pay").unwrap();
    let store_a = replica_store(&ns, &["xtrafield"]);
    let store_b = replica_store(&ns, &[]);
    let store_a2 = replica_store(&ns, &["xtrafield"]);
    let mut fresh = report_of(&["/fresh"]);
    fresh.stamp(today());
    let tainted = outbound_with_header("x-xtrafield", TENANT);

    assert_eq!(
        store_a.push(&ns, "pay", push_of("pay", 1, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(store_a.redactions.load(Ordering::SeqCst), 1);

    // B (stale cache without `xtrafield`) writes a sample containing `TENANT`.
    assert_eq!(
        store_b.push(&ns, "pay", push_of("pay", 2, &tainted)).await,
        Ok(Outcome::Applied)
    );
    assert!(
        get(&k.outbound).await.unwrap().contains(TENANT),
        "stale replica stored unredacted sample"
    );

    // Next push on A (already saw its own digest earlier in memory) MUST see `:meta` changed
    // and re-redact the sample B stored!
    assert_eq!(
        store_a.push(&ns, "pay", push_of("pay", 3, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(store_a.redactions.load(Ordering::SeqCst), 2);
    assert!(
        !get(&k.outbound).await.unwrap().contains(TENANT),
        "up-to-date replica re-redacted stored sample after stale write"
    );

    // Fresh replica A2 with the same rule digest skips redundant re-redaction.
    assert_eq!(
        store_a2.push(&ns, "pay", push_of("pay", 4, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(store_a2.redactions.load(Ordering::SeqCst), 0);

    // Rolling upgrade: missing `redaction_digest` in `:meta` triggers one re-redaction, then caches.
    let _: i64 = redis::cmd("HDEL")
        .arg(&k.meta)
        .arg("redaction_digest")
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(
        store_a2.push(&ns, "pay", push_of("pay", 5, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(store_a2.redactions.load(Ordering::SeqCst), 1);
    let digest: Option<String> = redis::cmd("HGET")
        .arg(&k.meta)
        .arg("redaction_digest")
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(digest.as_ref().is_some_and(|d| d.len() == 64));
    assert_eq!(
        store_a2.push(&ns, "pay", push_of("pay", 6, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert_eq!(store_a2.redactions.load(Ordering::SeqCst), 1);

    // Order 2: B(old) -> A(new).
    let ns2 = unique("mrt06b");
    let k2 = keys(&ns2, "pay").unwrap();
    let old_b = replica_store(&ns2, &[]);
    let new_a = replica_store(&ns2, &["xtrafield"]);
    assert_eq!(
        old_b.push(&ns2, "pay", push_of("pay", 1, &tainted)).await,
        Ok(Outcome::Applied)
    );
    assert!(get(&k2.outbound).await.unwrap().contains(TENANT));
    assert_eq!(
        new_a.push(&ns2, "pay", push_of("pay", 2, &fresh)).await,
        Ok(Outcome::Applied)
    );
    assert!(!get(&k2.outbound).await.unwrap().contains(TENANT));
    assert_eq!(new_a.redactions.load(Ordering::SeqCst), 1);
}
