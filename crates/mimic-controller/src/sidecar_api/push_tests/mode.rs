//! F10 step 2: the mode on the egress route (spec §7.7) and `:pulls` (§7.3): MCK-08.

use super::egress::{Pulled, pull, push_report, request};
use super::v2::{AUTHORITY, outbound_report};
use super::*;
use crate::workloads::MockSettings;

const SESSION: &str = "0123456789abcdef0123456789abcdef";

/// Sets `spec.mode` and `spec.mock.latencyFactor` (hundredths) of a `MimicWorkload` naming `pay`.
fn workload(s: &Setup, namespace: &str, name: &str, mock: bool, factor: u32) {
    s.api
        .workloads
        .apply(namespace, name, "pay", vec![], vec![]);
    s.api.workloads.set_mock(
        namespace,
        name,
        MockSettings {
            mock,
            discovery: !mock,
            factor,
            passthrough: Vec::new(),
            tcp: crate::workloads::TcpPolicy::Relay,
            matching: mimic_core::mock::MatchPolicy::Strict,
            asset: None,
            asset_import: false,
        },
    );
}

/// Sets `spec.mode` of a `MimicWorkload` naming `pay` to `none`.
fn silent_workload(s: &Setup, namespace: &str, name: &str) {
    s.api
        .workloads
        .apply(namespace, name, "pay", vec![], vec![]);
    s.api
        .workloads
        .set_mock(namespace, name, MockSettings::default());
}

fn modes(answer: &Pulled) -> (Option<&str>, Option<&str>) {
    (
        answer.header("mimic-mode"),
        answer.header("mimic-latency-factor"),
    )
}

/// `:pulls` once `done` holds: the write runs after the answer.
async fn pulls_when(
    s: &Setup,
    deployment: &str,
    done: impl Fn(&BTreeMap<String, String>) -> bool,
) -> BTreeMap<String, String> {
    for _ in 0..200 {
        let found = pulls(s, deployment).await;
        if done(&found) {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("`:pulls` never reached the expected state");
}

async fn pulls(s: &Setup, deployment: &str) -> BTreeMap<String, String> {
    let key = keys(&s.ns, deployment).unwrap().pulls;
    redis::cmd("HGETALL")
        .arg(key)
        .query_async(&mut conn().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn mck_08_200_and_304_carry_the_mode_outside_the_etag() {
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &outbound_report(&[AUTHORITY])).await;
    workload(&s, &s.ns, "pay-workload", true, 50);

    let first = pull(&s, "pay", None).await;
    assert_eq!(first.status, 200, "{}", first.text());
    assert_eq!(modes(&first), (Some("mock"), Some("0.5")));
    let held = first.etag();
    let cached = pull(&s, "pay", Some(&held)).await;
    assert_eq!((cached.status, cached.etag()), (304, held.clone()));
    assert_eq!(modes(&cached), (Some("mock"), Some("0.5")));

    // `spec.mode` is set to `discovery`: still a 304 with the same ETag, and no factor.
    workload(&s, &s.ns, "pay-workload", false, 50);
    let switched = pull(&s, "pay", Some(&held)).await;
    assert_eq!((switched.status, switched.etag()), (304, held.clone()));
    assert_eq!(modes(&switched), (Some("discovery"), None));
    let full = pull(&s, "pay", None).await;
    assert_eq!(
        (full.status, full.etag(), full.text()),
        (200, held.clone(), first.text())
    );
    assert_eq!(modes(&full), (Some("discovery"), None));

    // A second `MimicWorkload` in `mock` turns it back to mock (factor 1: `1`).
    workload(&s, &s.ns, "second", true, 100);
    let again = pull(&s, "pay", Some(&held)).await;
    assert_eq!(
        (again.status, modes(&again)),
        (304, (Some("mock"), Some("1")))
    );

    // A pod of namespace `b` gets the mode of its own deployment, never that of `a`.
    let b = unique("elsewhere");
    workload(&s, &b, "pay-workload", false, 100);
    let tok = token(&b, "pay", "t");
    let other = request(&s.router, Method::GET, Some(&tok), "pay", "?format=1", None).await;
    assert_eq!(other.status, 200);
    assert_eq!(modes(&other), (Some("discovery"), None));
}

#[tokio::test]
async fn non_06_a_deployment_without_a_workload_is_none_and_follows_its_workloads() {
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &outbound_report(&[AUTHORITY])).await;

    // No `MimicWorkload`: `none`, and no factor.
    let first = pull(&s, "pay", None).await;
    assert_eq!(first.status, 200, "{}", first.text());
    assert_eq!(modes(&first), (Some("none"), None));
    let held = first.etag();

    // A `MimicWorkload` saying `none` changes nothing.
    silent_workload(&s, &s.ns, "pay-workload");
    let same = pull(&s, "pay", Some(&held)).await;
    assert_eq!((same.status, modes(&same)), (304, (Some("none"), None)));

    // `discovery`, then `mock`, then the workload deleted: every answer keeps the ETag.
    workload(&s, &s.ns, "pay-workload", false, 100);
    let discovery = pull(&s, "pay", Some(&held)).await;
    assert_eq!(
        (discovery.status, discovery.etag(), modes(&discovery)),
        (304, held.clone(), (Some("discovery"), None))
    );
    workload(&s, &s.ns, "pay-workload", true, 100);
    let mock = pull(&s, "pay", Some(&held)).await;
    assert_eq!(
        (mock.status, modes(&mock)),
        (304, (Some("mock"), Some("1")))
    );
    s.api.workloads.remove(&s.ns, "pay-workload");
    let gone = pull(&s, "pay", Some(&held)).await;
    assert_eq!((gone.status, modes(&gone)), (304, (Some("none"), None)));

    // `:pulls` records the mode the pod was told.
    let found = pulls_when(&s, "pay", |p| {
        p.values().any(|field| field.starts_with("none "))
    })
    .await;
    assert!(found.values().all(|field| !field.starts_with("turbo ")));
}

#[tokio::test]
async fn non_06_a_pod_in_none_leaves_nothing_in_valkey_but_its_pulls_field() {
    let s = setup(Options::default());
    let first = pull(&s, "pay", None).await;
    assert_eq!(first.status, 200, "{}", first.text());
    assert_eq!(modes(&first), (Some("none"), None));
    let found = pulls_when(&s, "pay", |p| !p.is_empty()).await;
    assert!(found.values().all(|field| field.starts_with("none ")));
    // No `:pods`, report or egress key: the only key of the deployment is `:pulls`.
    let pattern = format!("mimic:v1:{{{}/pay}}*", s.ns);
    let mut keys: Vec<String> = redis::cmd("KEYS")
        .arg(pattern)
        .query_async(&mut conn().await)
        .await
        .unwrap();
    keys.sort();
    assert_eq!(keys, [format!("mimic:v1:{{{}/pay}}:pulls", s.ns)]);
}

#[tokio::test]
async fn mck_08_refusals_carry_no_mode_header() {
    let s = setup(Options::default());
    workload(&s, &s.ns, "pay-workload", true, 100);
    let tok = token(&s.ns, "pay", "t");
    let steps = [
        (None, "?format=1", 401),
        (Some("other-pod"), "?format=1", 403),
        (Some(tok.as_str()), "?format=3", 400),
    ];
    for (credential, query, status) in steps {
        let answer = request(&s.router, Method::GET, credential, "pay", query, None).await;
        assert_eq!(answer.status, status);
        assert_eq!(modes(&answer), (None, None), "{status}");
    }
    let answer = request(
        &s.router,
        Method::POST,
        Some(&tok),
        "pay",
        "?format=1",
        None,
    )
    .await;
    assert_eq!((answer.status, modes(&answer)), (405, (None, None)));
}

#[tokio::test]
async fn mck_08_429_carries_no_mode_header() {
    let limited = setup(Options {
        rate: 1,
        ..Options::default()
    });
    workload(&limited, &limited.ns, "pay-workload", true, 100);
    let _ = pull(&limited, "pay", None).await;
    let _ = pull(&limited, "pay", None).await;
    let answer = pull(&limited, "pay", None).await;
    assert_eq!((answer.status, modes(&answer)), (429, (None, None)));
}

#[tokio::test]
async fn mck_21_503_and_507_carry_the_mode_of_the_deployment() {
    let down = setup(Options {
        valkey: "redis://127.0.0.1:1".to_string(),
        ..Options::default()
    });
    workload(&down, &down.ns, "pay-workload", true, 50);
    let answer = pull(&down, "pay", None).await;
    assert_eq!(
        (answer.status, modes(&answer)),
        (503, (Some("mock"), Some("0.5")))
    );
    assert_eq!(answer.header("mimic-mock-tcp"), Some("relay"));
    assert_eq!(answer.header("mimic-mock-match"), Some("strict"));
    assert_eq!(answer.header("retry-after"), Some("1"));
    assert_eq!(answer.header("etag"), None);
    workload(&down, &down.ns, "pay-workload", false, 100);
    let answer = pull(&down, "pay", None).await;
    assert_eq!(
        (answer.status, modes(&answer)),
        (503, (Some("discovery"), None))
    );

    let large = setup(Options {
        max_egress: 64 << 10,
        ..Options::default()
    });
    workload(&large, &large.ns, "pay-workload", true, 100);
    push_report(&large, "pay", SESSION, 1, &super::egress::fat_report("k")).await;
    let answer = pull(&large, "pay", None).await;
    assert_eq!(
        (answer.status, modes(&answer)),
        (507, (Some("mock"), Some("1")))
    );
}

/// The mode of a refusal is the one of the time it is written, as for a `200`: Valkey can hold a
/// pull for seconds, and the user can set `mock` in that time.
#[tokio::test]
async fn mck_21_a_mode_changed_during_a_pull_is_the_one_of_the_refusal() {
    let valkey = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s = setup(Options {
        valkey: format!("redis://{}", valkey.local_addr().unwrap()),
        ..Options::default()
    });
    workload(&s, &s.ns, "pay-workload", false, 100);
    // Valkey accepts and never answers. The mode changes, then the connection is lost.
    let changed = async {
        let (held, _) = valkey.accept().await.unwrap();
        workload(&s, &s.ns, "pay-workload", true, 50);
        drop(held);
        drop(valkey);
    };
    let (answer, ()) = tokio::join!(pull(&s, "pay", None), changed);
    assert_eq!(
        (answer.status, modes(&answer)),
        (503, (Some("mock"), Some("0.5")))
    );
}

/// Before its first list the cache has no workload, so its mode would be `none`: a sidecar in
/// `mock` that applied it would make real calls.
#[tokio::test]
async fn mck_21_a_503_carries_no_mode_before_the_cache_is_synced() {
    let s = setup(Options {
        valkey: "redis://127.0.0.1:1".to_string(),
        synced: false,
        ..Options::default()
    });
    let answer = pull(&s, "pay", None).await;
    assert_eq!((answer.status, modes(&answer)), (503, (None, None)));
    assert_eq!(answer.header("mimic-mock-match"), None);
}

#[tokio::test]
async fn mck_08_each_pull_writes_pulls_with_the_expiry_of_pods_fields() {
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &outbound_report(&[AUTHORITY])).await;
    workload(&s, &s.ns, "pay-workload", true, 100);
    let first = pull(&s, "pay", None).await;
    let before = pulls_when(&s, "pay", |p| p.contains_key(&pod_of("pay"))).await;
    let (mode, ms) = before[&pod_of("pay")].split_once(' ').unwrap();
    assert_eq!(mode, "mock");
    let ms: u64 = ms.parse().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(now.saturating_sub(ms) < 10_000, "{ms} vs {now}");
    let key = keys(&s.ns, "pay").unwrap().pulls;
    let mut c = conn().await;
    let field_ttl: Vec<i64> = redis::cmd("HPTTL")
        .arg(&key)
        .arg("FIELDS")
        .arg(1)
        .arg(pod_of("pay"))
        .query_async(&mut c)
        .await
        .unwrap();
    // `MIMIC_STORE_TTL` is 30 days in the test setup: the field lasts one day, at most.
    assert!((1..=86_400_000).contains(&field_ttl[0]), "{field_ttl:?}");
    let key_ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(
        key_ttl > 86_400_000,
        "the key lives as long as the store TTL: {key_ttl}"
    );

    // A 304 writes it too, with the new mode.
    workload(&s, &s.ns, "pay-workload", false, 100);
    let cached = pull(&s, "pay", Some(&first.etag())).await;
    assert_eq!(cached.status, 304);
    let after = pulls_when(&s, "pay", |p| {
        p.get(&pod_of("pay"))
            .is_some_and(|v| v.starts_with("discovery "))
    })
    .await;
    assert!(after[&pod_of("pay")].starts_with("discovery "), "{after:?}");
    // Other deployments' keys are untouched.
    assert!(pulls(&s, "web").await.is_empty());
}

#[tokio::test]
async fn mck_08_a_failing_pulls_write_is_counted_and_the_pull_still_answered() {
    let s = setup(Options::default());
    workload(&s, &s.ns, "pay-workload", true, 50);
    // A string where the hash belongs: `HSET` is refused.
    let key = keys(&s.ns, "pay").unwrap().pulls;
    let _: () = redis::cmd("SET")
        .arg(&key)
        .arg("x")
        .query_async(&mut conn().await)
        .await
        .unwrap();
    let answer = pull(&s, "pay", None).await;
    assert_eq!(answer.status, 200);
    assert_eq!(modes(&answer), (Some("mock"), Some("0.5")));
    // The write runs after the answer: wait for its task.
    wait_for(&s, "mimic_store_writes_total{result=\"error\"} 1").await;
}

async fn wait_for(s: &Setup, series: &str) {
    for _ in 0..200 {
        if s.metrics.encode().contains(series) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{series} never appeared:\n{}", s.metrics.encode());
}

#[tokio::test]
async fn mck_08_a_stalled_pulls_write_never_delays_the_answer_and_over_16_are_dropped() {
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &outbound_report(&[AUTHORITY])).await;
    workload(&s, &s.ns, "pay-workload", true, 100);
    s.api.store.stall_pulls.store(true, Ordering::SeqCst);
    let started = std::time::Instant::now();
    for _ in 0..40 {
        let answer = pull(&s, "pay", None).await;
        assert_eq!(
            (answer.status, answer.header("mimic-mode")),
            (200, Some("mock"))
        );
    }
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    wait_for(&s, "mimic_store_writes_total{result=\"dropped\"} 24").await;
    // Released: the 16 in flight are written.
    s.api.store.stall_pulls.store(false, Ordering::SeqCst);
    for _ in 0..200 {
        if pulls(&s, "pay").await.contains_key(&pod_of("pay")) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the writes in flight never finished");
}

#[tokio::test]
async fn mwc_05_pull_with_pod_uid_claim_writes_three_token_pulls_entry() {
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &outbound_report(&[AUTHORITY])).await;
    workload(&s, &s.ns, "pay-workload", true, 100);
    let tok = format!("ns|{}|{}|t|uid-test-1", s.ns, pod_of("pay"));
    let answer = request(&s.router, Method::GET, Some(&tok), "pay", "?format=1", None).await;
    assert_eq!(
        answer.status, 200,
        "pull with pod UID claim should succeed with 200"
    );
    let found = pulls_when(&s, "pay", |p| {
        p.get(&pod_of("pay"))
            .is_some_and(|v| v.ends_with(" uid-test-1"))
    })
    .await;
    let parsed = mimic_core::mock::parse_pull(&found[&pod_of("pay")])
        .expect("3-token :pulls value should parse cleanly");
    assert_eq!(
        parsed.0,
        mimic_core::Mode::Mock,
        "parsed mode should be mock"
    );
    assert_eq!(
        parsed.2,
        Some("uid-test-1"),
        "parsed pod UID should match TokenReview claim"
    );
}

/// Names that TLS-06 accepts for one pod, because its generated prefix is truncated.
fn long_names(count: usize) -> (String, Vec<String>) {
    let prefix = "a".repeat(58);
    let names = (0..count).map(|i| format!("{prefix}-{i}")).collect();
    (format!("{prefix}x2k9p"), names)
}

async fn pull_as(s: &Setup, namespace: &str, pod: &str, deployment: &str) {
    let tok = format!("ns|{namespace}|{pod}|t");
    let answer = request(
        &s.router,
        Method::GET,
        Some(&tok),
        deployment,
        "?format=1",
        None,
    )
    .await;
    assert_eq!(answer.status, 200, "{}", answer.text());
}

/// Whether one of the three keys that a pull writes exists.
async fn noted(namespace: &str, deployment: &str) -> bool {
    let k = keys(namespace, deployment).unwrap();
    let found: i64 = redis::cmd("EXISTS")
        .arg(&[k.pulls, k.relayed, k.sets])
        .query_async(&mut conn().await)
        .await
        .unwrap();
    found > 0
}

async fn noted_soon(namespace: &str, deployment: &str) {
    for _ in 0..200 {
        if noted(namespace, deployment).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the pull of {deployment} was never noted");
}

/// The deployments that have a place in the namespace of `s`, by name.
async fn places(s: &Setup) -> Vec<String> {
    let mut index: Vec<String> = redis::cmd("ZRANGE")
        .arg(keys(&s.ns, "pay").unwrap().pulls_index)
        .arg(0)
        .arg(-1)
        .query_async(&mut conn().await)
        .await
        .unwrap();
    index.sort();
    index
}

#[tokio::test]
async fn mck_24_the_noted_pulls_of_a_namespace_are_limited() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let s = setup(Options {
        max_deployments: 2,
        ..Options::default()
    });
    let (pod, names) = long_names(5);
    for name in &names[..2] {
        pull_as(&s, &s.ns, &pod, name).await;
        noted_soon(&s.ns, name).await;
    }
    for (refused, name) in (1..).zip(&names[2..]) {
        pull_as(&s, &s.ns, &pod, name).await;
        wait_for(
            &s,
            &format!("mimic_store_writes_total{{result=\"refused\"}} {refused}"),
        )
        .await;
        assert!(!noted(&s.ns, name).await, "{name} is over the limit");
    }

    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let warned = logs.matches("pull notes limit reached").count();
    assert_eq!(warned, 1, "one WARN per namespace");

    // A name that has a place keeps it.
    let key = keys(&s.ns, &names[0]).unwrap().pulls;
    let _: () = redis::cmd("DEL")
        .arg(&key)
        .query_async(&mut conn().await)
        .await
        .unwrap();
    pull_as(&s, &s.ns, &pod, &names[0]).await;
    noted_soon(&s.ns, &names[0]).await;

    // A `MimicWorkload` names `pay`: its pull is noted in a full namespace.
    pull_as(&s, &s.ns, &pod_of("pay"), "pay").await;
    noted_soon(&s.ns, "pay").await;
    assert_eq!(places(&s).await, names[..2], "`pay` takes no place");

    let other = unique("elsewhere");
    pull_as(&s, &other, &pod, &names[2]).await;
    noted_soon(&other, &names[2]).await;
}

#[tokio::test]
async fn mck_24_an_old_pull_leaves_its_place_and_a_new_one_keeps_it() {
    let s = setup(Options {
        max_deployments: 2,
        ttl: Duration::from_secs(3),
        ..Options::default()
    });
    let (pod, names) = long_names(3);
    let started = tokio::time::Instant::now();
    for name in &names[..2] {
        pull_as(&s, &s.ns, &pod, name).await;
        noted_soon(&s.ns, name).await;
    }
    // The second name pulls again, so its place lasts until 5 s. That of the first ends at 3 s.
    tokio::time::sleep_until(started + Duration::from_secs(2)).await;
    pull_as(&s, &s.ns, &pod, &names[1]).await;
    tokio::time::sleep_until(started + Duration::from_millis(3700)).await;
    pull_as(&s, &s.ns, &pod, &names[2]).await;
    noted_soon(&s.ns, &names[2]).await;
    assert_eq!(places(&s).await, names[1..]);
    let index_ttl: i64 = redis::cmd("PTTL")
        .arg(keys(&s.ns, "pay").unwrap().pulls_index)
        .query_async(&mut conn().await)
        .await
        .unwrap();
    assert!((1..=3000).contains(&index_ttl), "{index_ttl}");
    assert!(!noted(&s.ns, &names[0]).await);
}
