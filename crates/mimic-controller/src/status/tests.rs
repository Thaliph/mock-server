//! CTL-18, status reconciler; MWC-04, the condition `ModeApplied`. The tests need a Valkey >= 9.0
//! whose URL is in `MIMIC_TEST_VALKEY_URL` (for example `redis://127.0.0.1:6379`, no password).

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use mimic_core::Mode;
use mimic_core::discovery::observed::Observation;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Direction, Exchange, Limits, Report, Via};
use mimic_core::discovery::scope::ScopeKey;
use mimic_core::mock::{Applied, ModeAppliedInput, mode_applied};
use mimic_runtime::metrics::Metrics;
use serde_json::{Value, json};

use super::*;
use crate::store::{Push, StoreConfig, StoreMetrics};

const LIMITS: Limits = Limits {
    max_literals: 32,
    max_endpoints: 256,
    max_authorities: 64,
    sample_budget: 1 << 20,
};
const WINDOW: Duration = Duration::from_secs(300);

#[derive(Default)]
struct FakeSink {
    calls: Mutex<Vec<(String, String, Value)>>,
    modes: Mutex<Vec<(String, String, Value)>>,
    mock_statuses: Mutex<Vec<(String, String, Option<Value>)>>,
    applied: Mutex<Vec<(String, String, Applied)>>,
    fail: AtomicBool,
    hang: AtomicBool,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

/// Decrements the in-flight count when the apply ends or is abandoned.
struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FakeSink {
    fn calls(&self) -> Vec<(String, String, Value)> {
        self.calls.lock().unwrap().clone()
    }

    /// The `status.mode` of each apply, in the order of `calls`.
    fn modes(&self) -> Vec<(String, String, Value)> {
        self.modes.lock().unwrap().clone()
    }

    /// The `observedGeneration` and the condition of each apply, in the order of `calls`.
    fn applied(&self) -> Vec<(String, String, Applied)> {
        self.applied.lock().unwrap().clone()
    }

    /// The `status.mock` of each apply, in the order of `calls`.
    fn mock_statuses(&self) -> Vec<(String, String, Option<Value>)> {
        self.mock_statuses.lock().unwrap().clone()
    }
}

impl StatusSink for FakeSink {
    fn apply<'a>(
        &'a self,
        ns: &'a str,
        name: &'a str,
        discovery: &'a Value,
        mode: &'a Value,
        mock: Option<&'a Value>,
        applied: &'a Applied,
    ) -> ApplyFuture<'a> {
        Box::pin(async move {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            let _in_flight = InFlight(&self.in_flight);
            self.calls
                .lock()
                .unwrap()
                .push((ns.into(), name.into(), discovery.clone()));
            self.modes
                .lock()
                .unwrap()
                .push((ns.into(), name.into(), mode.clone()));
            self.mock_statuses
                .lock()
                .unwrap()
                .push((ns.into(), name.into(), mock.cloned()));
            self.applied
                .lock()
                .unwrap()
                .push((ns.into(), name.into(), applied.clone()));
            if self.hang.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if self.fail.load(Ordering::SeqCst) {
                Err("refused".into())
            } else {
                Ok(())
            }
        })
    }
}

/// What the fake API server answers for the status of a deployment.
#[derive(Clone, Copy)]
enum Answer {
    Ready(u64),
    NotFound,
    /// A failure, as the HTTP status code or `timeout`.
    Fail(&'static str),
    Hang,
}

/// A fake reader of `deployments/status`: each deployment answers `Ready(0)` until told otherwise.
#[derive(Default)]
struct FakeReader {
    answers: Mutex<BTreeMap<(String, String), Answer>>,
    reads: Mutex<Vec<(String, String)>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl FakeReader {
    fn answer(&self, ns: &str, deployment: &str, answer: Answer) {
        self.answers
            .lock()
            .unwrap()
            .insert((ns.into(), deployment.into()), answer);
    }

    fn reads(&self) -> Vec<(String, String)> {
        self.reads.lock().unwrap().clone()
    }
}

impl DeploymentReader for FakeReader {
    fn ready_replicas<'a>(&'a self, ns: &'a str, deployment: &'a str) -> ReadFuture<'a> {
        Box::pin(async move {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            let _in_flight = InFlight(&self.in_flight);
            self.reads
                .lock()
                .unwrap()
                .push((ns.into(), deployment.into()));
            let answer = self
                .answers
                .lock()
                .unwrap()
                .get(&(ns.to_string(), deployment.to_string()))
                .copied()
                .unwrap_or(Answer::Ready(0));
            match answer {
                Answer::Ready(n) => Ok(Ready::Replicas(n)),
                Answer::NotFound => Ok(Ready::NotFound),
                Answer::Fail(error) => Err(error.to_string()),
                Answer::Hang => std::future::pending().await,
            }
        })
    }
}

fn valkey_url() -> String {
    std::env::var("MIMIC_TEST_VALKEY_URL").unwrap_or_else(|_| {
        panic!(
            "MIMIC_TEST_VALKEY_URL is not set: start a Valkey >= 9.0 (image of \
             `scripts/pinned-image.sh valkey`) and set it, e.g. redis://127.0.0.1:6379"
        )
    })
}

fn unique(prefix: &str) -> String {
    let mut bytes = [0u8; 6];
    rand::fill(&mut bytes[..]);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}-{hex}")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

struct Setup {
    reconciler: Reconciler,
    sink: Arc<FakeSink>,
    reader: Arc<FakeReader>,
    metrics: Metrics,
}

fn setup(url: &str, workloads: &[(&str, &str, &str)]) -> Setup {
    let mut metrics = Metrics::new("controller", "test");
    let store_metrics = StoreMetrics::register(metrics.registry_mut());
    let status_metrics = StatusMetrics::register(metrics.registry_mut());
    let config = StoreConfig {
        ttl: Duration::from_secs(3600),
        limits: LIMITS,
        max_deployments: 50,
        max_assets: 8,
    };
    let client = redis::Client::open(url).expect("valid URL");
    let sink = Arc::new(FakeSink::default());
    let reader = Arc::new(FakeReader::default());
    let reconciler = Reconciler {
        store: Store::new(client, config, store_metrics),
        cache: Arc::new(WorkloadCache::synced_with(workloads)),
        sink: sink.clone(),
        metrics: status_metrics,
        window: WINDOW,
        apply_timeout: Duration::from_millis(200),
        reader: reader.clone(),
        read_timeout: Duration::from_millis(200),
        unread: Default::default(),
        down: AtomicBool::new(false),
        mock_conflicts: Default::default(),
        pods: None,
    };
    Setup {
        reconciler,
        sink,
        reader,
        metrics,
    }
}

/// What the watch delivers back into the cache after the last apply to `name`: the applied
/// `status.discovery`, `status.mode`, `observedGeneration` and conditions, and the
/// `metadata.generation` of the object.
fn deliver(s: &Setup, ns: &str, name: &str, generation: i64) {
    let last = |list: Vec<(String, String, Value)>| {
        list.into_iter()
            .rev()
            .find(|c| c.0 == ns && c.1 == name)
            .map(|c| c.2)
            .expect("an apply to deliver")
    };
    let cache = &s.reconciler.cache;
    cache.set_status(ns, name, Some(last(s.sink.calls())));
    cache.set_mode_status(ns, name, Some(last(s.sink.modes())));
    let last_mock = s
        .sink
        .mock_statuses()
        .into_iter()
        .rev()
        .find(|c| c.0 == ns && c.1 == name)
        .and_then(|c| c.2);
    cache.set_mock_status(ns, name, last_mock);
    let applied = s
        .sink
        .applied()
        .into_iter()
        .rev()
        .find(|c| c.0 == ns && c.1 == name)
        .expect("an apply to deliver")
        .2;
    cache.set_held(
        ns,
        name,
        generation,
        Some(applied.observed_generation),
        Some(json!([applied.condition.to_json()])),
    );
}

/// The `status.mode`, `observedGeneration` and conditions of a pass without pods, as a cluster
/// returns them: the CRD defaults leave `readyReplicas` out of what was applied.
fn settled(cache: &WorkloadCache, ns: &str, name: &str) {
    cache.set_mode_status(
        ns,
        name,
        Some(json!({"mode": "none", "pods": 0, "otherPods": 0})),
    );
    let following = mode_applied(&ModeAppliedInput {
        mode: Mode::None,
        pods: 0,
        other_pods: 0,
        instances: 0,
        other_instances: 0,
        vm: false,
        ready_replicas: 0,
        discovery_pods: 0,
        coverage: None,
        generation: 0,
        cached: None,
        now_ms: 0,
    });
    cache.set_held(
        ns,
        name,
        0,
        Some(0),
        Some(json!([following.condition.to_json()])),
    );
}

async fn push(store: &Arc<Store>, ns: &str, dep: &str, pod: &str, paths: &[&str]) {
    let mut report = Report::new(Some(pod.to_string()));
    for path in paths {
        report.record(
            &LIMITS,
            &Redactor::default(),
            &Exchange {
                direction: Direction::Inbound,
                port: 80,
                method: "GET",
                path,
                status: 200,
                head_ms: 3,
                host: Some("svc"),
                grpc: false,
                grpc_schema: None,
                observation: Observation::default(),
            },
        );
    }
    report.stamp(now_ms() / 86_400_000);
    let push = Push {
        pod: pod.to_string(),
        seq: None,
        json: report.to_json().expect("serialises"),
        is_final: false,
    };
    store.push(ns, dep, push).await.expect("push applied");
}

/// One inbound and one outbound exchange (authority `api.example.com:443`).
async fn push_both(store: &Arc<Store>, ns: &str, dep: &str, pod: &str) {
    let mut report = Report::new(Some(pod.to_string()));
    for (key, direction, path) in [
        (ScopeKey::Port(80), Direction::Inbound, "/a"),
        (
            ScopeKey::Authority("api.example.com:443".to_string()),
            Direction::Outbound,
            "/v1",
        ),
    ] {
        report.record_at(
            key,
            &Via {
                tls: false,
                sni: None,
                dst: None,
            },
            &LIMITS,
            &Redactor::default(),
            &Exchange {
                direction,
                port: 80,
                method: "GET",
                path,
                status: 200,
                head_ms: 3,
                host: Some("svc"),
                grpc: false,
                grpc_schema: None,
                observation: Observation::default(),
            },
        );
    }
    report.stamp(now_ms() / 86_400_000);
    let push = Push {
        pod: pod.to_string(),
        seq: None,
        json: report.to_json().expect("serialises"),
        is_final: false,
    };
    store.push(ns, dep, push).await.expect("push applied");
}

fn count(metrics: &Metrics, result: &str) -> f64 {
    metrics
        .encode()
        .lines()
        .find(|l| l.starts_with("mimic_status_updates_total") && l.contains(result))
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0)
}

#[tokio::test]
async fn ctl_18_every_workload_naming_the_deployment_gets_the_status() {
    let ns = unique("ctl18");
    let s = setup(
        &valkey_url(),
        &[
            (&ns, "w1", "users"),
            (&ns, "w2", "users"),
            (&ns, "w3", "front"),
        ],
    );
    push(
        &s.reconciler.store,
        &ns,
        "users",
        "users-a",
        &["/a", "/b/1"],
    )
    .await;
    push(&s.reconciler.store, &ns, "users", "users-b", &["/a"]).await;
    s.reconciler.tick(now_ms()).await;
    let calls = s.sink.calls();
    let by_name = |name: &str| calls.iter().find(|c| c.1 == name).map(|c| c.2.clone());
    let users = by_name("w1").expect("w1 applied");
    assert_eq!(by_name("w2"), Some(users.clone()));
    assert_eq!(users["endpoints"], json!({"inbound": 2}));
    assert_eq!(users["totalEndpoints"], json!(2));
    assert_eq!(users["pods"], json!(2));
    assert_eq!(users["exchanges"], json!(3));
    assert!(users["lastPushTime"].as_str().unwrap().ends_with('Z'));
    // A deployment without data gets the empty status.
    assert_eq!(
        by_name("w3"),
        Some(
            json!({"endpoints": {}, "totalEndpoints": 0, "exchanges": 0, "sampleBytes": 0, "pods": 0})
        )
    );
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|c| c.0 == ns));
    assert_eq!(count(&s.metrics, "ok"), 3.0);
}

#[tokio::test]
async fn ctl_18_an_unchanged_status_sends_no_request() {
    let ns = unique("ctl18");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users")]);
    push(&s.reconciler.store, &ns, "users", "users-a", &["/a"]).await;
    let now = now_ms();
    s.reconciler.tick(now).await;
    let first = s.sink.calls();
    assert_eq!(first.len(), 1);
    // The watch delivers the applied status back into the cache.
    deliver(&s, &ns, "w1", 0);
    s.reconciler.tick(now + 1000).await;
    s.reconciler.tick(now + 2000).await;
    assert_eq!(s.sink.calls().len(), 1);
    // A change of the input (a new pod) is applied once.
    push(&s.reconciler.store, &ns, "users", "users-b", &["/a"]).await;
    s.reconciler.tick(now_ms()).await;
    let calls = s.sink.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].2["pods"], json!(2));
}

#[tokio::test]
async fn ctl_18_a_pod_leaves_the_status_after_the_window() {
    let ns = unique("ctl18");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users")]);
    push(&s.reconciler.store, &ns, "users", "users-a", &["/a"]).await;
    let now = now_ms();
    s.reconciler.tick(now).await;
    let later = now + WINDOW.as_millis() as u64 + 5000;
    s.reconciler.tick(later).await;
    let calls = s.sink.calls();
    assert_eq!(calls[0].2["pods"], json!(1));
    assert_eq!(calls[1].2["pods"], json!(0));
    assert_eq!(calls[1].2["endpoints"], json!({"inbound": 1}));
}

#[tokio::test]
async fn ctl_18_a_failed_apply_is_counted_and_retried_at_the_next_pass() {
    let ns = unique("ctl18");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users")]);
    s.sink.fail.store(true, Ordering::SeqCst);
    s.reconciler.tick(now_ms()).await;
    s.sink.fail.store(false, Ordering::SeqCst);
    s.reconciler.tick(now_ms()).await;
    assert_eq!(s.sink.calls().len(), 2);
    assert_eq!(count(&s.metrics, "error"), 1.0);
    assert_eq!(count(&s.metrics, "ok"), 1.0);
}

#[tokio::test]
async fn ctl_18_while_valkey_is_down_no_request_is_sent_and_one_warn_is_written() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("ctl18");
    let s = setup("redis://127.0.0.1:1", &[(&ns, "w1", "users")]);
    for _ in 0..3 {
        s.reconciler.tick(now_ms()).await;
    }
    assert!(s.sink.calls().is_empty());
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let warns = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["level"] == "WARN" && v["message"] == "status not updated")
        .count();
    assert_eq!(warns, 1, "{raw}");
    assert_eq!(count(&s.metrics, "error"), 0.0);
}

#[tokio::test]
async fn ctl_18_recovery_clears_the_outage_and_applies_the_status() {
    let ns = unique("ctl18");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users")]);
    s.reconciler.down.store(true, Ordering::SeqCst);
    s.reconciler.tick(now_ms()).await;
    assert!(!s.reconciler.down.load(Ordering::SeqCst));
    assert_eq!(s.sink.calls().len(), 1);
}

#[test]
fn ctl_18_the_cache_lists_workloads_with_the_status_they_hold() {
    let cache = WorkloadCache::synced_with(&[("shop", "w1", "api"), ("shop", "w2", "web")]);
    cache.set_status("shop", "w1", Some(json!({"pods": 1})));
    let targets = cache.targets();
    assert_eq!(targets.len(), 2);
    assert_eq!(
        (targets[0].name.as_str(), targets[0].deployment.as_str()),
        ("w1", "api")
    );
    assert_eq!(targets[0].status, Some(json!({"pods": 1})));
    assert_eq!(targets[1].status, None);
    cache.remove("shop", "w1");
    assert_eq!(cache.targets().len(), 1);
    cache.set_status("shop", "gone", Some(json!({})));
    assert_eq!(cache.targets().len(), 1);
}

#[test]
fn ctl_18_the_status_apply_is_forced_under_the_controller_manager() {
    let params = apply_params();
    assert!(params.force);
    assert_eq!(params.field_manager.as_deref(), Some("mimic-controller"));
}

#[tokio::test]
async fn ctl_18_an_apply_that_hangs_is_abandoned_counted_and_logged() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("ctl18");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users"), (&ns, "w2", "users")]);
    s.sink.hang.store(true, Ordering::SeqCst);
    let pass = s.reconciler.tick(now_ms());
    tokio::time::timeout(Duration::from_secs(5), pass)
        .await
        .expect("the pass ends although the apply hangs");
    // Both workloads were tried: the hanging one did not hold the pass.
    assert_eq!(s.sink.calls().len(), 2);
    assert_eq!(count(&s.metrics, "error"), 2.0);
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(raw.contains("status apply failed"), "{raw}");
}

#[tokio::test]
async fn ctl_18_a_status_without_the_defaulted_inbound_count_is_unchanged() {
    let ns = unique("ctl18");
    let s = setup(&valkey_url(), &[(&ns, "w1", "front")]);
    // The CRD defaults `endpoints.inbound` to 0, so the watch returns it.
    s.reconciler.cache.set_status(
        &ns,
        "w1",
        Some(json!({"endpoints": {"inbound": 0}, "totalEndpoints": 0, "exchanges": 0, "sampleBytes": 0, "pods": 0})),
    );
    // The watch delivers the applied `status.mode` and conditions back as well.
    settled(&s.reconciler.cache, &ns, "w1");
    s.reconciler.tick(now_ms()).await;
    assert!(s.sink.calls().is_empty());
}

#[tokio::test]
async fn shr_12_a_status_without_the_defaulted_total_is_unchanged() {
    let ns = unique("shr12");
    let s = setup(&valkey_url(), &[(&ns, "w1", "front")]);
    // Neither default is stored: the cache holds what the controller applied.
    s.reconciler.cache.set_status(
        &ns,
        "w1",
        Some(json!({"endpoints": {}, "exchanges": 0, "sampleBytes": 0, "pods": 0})),
    );
    // The watch delivers the applied `status.mode` and conditions back as well.
    settled(&s.reconciler.cache, &ns, "w1");
    s.reconciler.tick(now_ms()).await;
    assert!(s.sink.calls().is_empty());
    // A status of a controller up to F7 with data differs by the total.
    push(&s.reconciler.store, &ns, "front", "front-a", &["/a"]).await;
    s.reconciler.cache.set_status(
        &ns,
        "w1",
        Some(json!({"endpoints": {"inbound": 1}, "exchanges": 1, "sampleBytes": 0, "pods": 1})),
    );
    s.reconciler.tick(now_ms()).await;
    let calls = s.sink.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].2["totalEndpoints"], json!(1));
}

#[tokio::test]
async fn shr_12_outbound_endpoints_and_the_total_are_applied() {
    let ns = unique("shr12");
    let s = setup(&valkey_url(), &[(&ns, "w1", "front")]);
    push_both(&s.reconciler.store, &ns, "front", "front-a").await;
    s.reconciler.tick(now_ms()).await;
    let calls = s.sink.calls();
    assert_eq!(calls.len(), 1);
    let status = &calls[0].2;
    assert_eq!(status["endpoints"], json!({"inbound": 1, "outbound": 1}));
    assert_eq!(status["totalEndpoints"], json!(2));
    // The exchanges currently held, both directions.
    assert_eq!(status["exchanges"], json!(2));
}

fn unreadable_errors(capture: &crate::webhook::tests::Capture, ns: &str) -> usize {
    String::from_utf8(capture.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["level"] == "ERROR" && v["namespace"] == ns)
        .filter(|v| {
            v["message"]
                .as_str()
                .is_some_and(|m| m.ends_with("unreadable"))
        })
        .count()
}

async fn corrupt(ns: &str, dep: &str, field: &str, value: &str, pods: bool) {
    let k = crate::store::keys(ns, dep).unwrap();
    let key = if pods { k.pods } else { k.meta };
    let mut conn = redis::Client::open(valkey_url().as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let _: () = redis::cmd("HSET")
        .arg(key)
        .arg(field)
        .arg(value)
        .query_async(&mut conn)
        .await
        .unwrap();
}

#[tokio::test]
async fn ctl_18_an_unreadable_meta_is_logged_once_per_streak() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("ctl18");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users")]);
    push(&s.reconciler.store, &ns, "users", "users-a", &["/a"]).await;
    corrupt(&ns, "users", "exchanges", "many", false).await;
    for _ in 0..3 {
        s.reconciler.tick(now_ms()).await;
    }
    assert_eq!(unreadable_errors(&capture, &ns), 1);
    assert!(s.sink.calls().is_empty());
    // Readable again, then broken again: a new streak, a new line.
    corrupt(&ns, "users", "exchanges", "7", false).await;
    s.reconciler.tick(now_ms()).await;
    assert_eq!(s.sink.calls().len(), 1);
    corrupt(&ns, "users", "exchanges", "many", false).await;
    s.reconciler.tick(now_ms()).await;
    s.reconciler.tick(now_ms()).await;
    assert_eq!(unreadable_errors(&capture, &ns), 2);
}

#[tokio::test]
async fn ctl_18_unreadable_pods_are_logged_as_pods() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("ctl18");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users")]);
    push(&s.reconciler.store, &ns, "users", "users-a", &["/a"]).await;
    corrupt(&ns, "users", "users-a", "yesterday", true).await;
    s.reconciler.tick(now_ms()).await;
    s.reconciler.tick(now_ms()).await;
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert_eq!(raw.matches("stored pods unreadable").count(), 1, "{raw}");
    assert_eq!(raw.matches("stored meta unreadable").count(), 0, "{raw}");
}

#[tokio::test]
async fn ctl_18_hung_applies_run_concurrently_within_a_fixed_bound() {
    let ns = unique("ctl18");
    let names: Vec<String> = (0..20).map(|i| format!("w{i:02}")).collect();
    let workloads: Vec<(&str, &str, &str)> = names
        .iter()
        .map(|n| (ns.as_str(), n.as_str(), "users"))
        .collect();
    let s = setup(&valkey_url(), &workloads);
    s.sink.hang.store(true, Ordering::SeqCst);
    let started = std::time::Instant::now();
    s.reconciler.tick(now_ms()).await;
    // 20 hung applies of 200 ms: 3 rounds of 8 at most, not 20 in a row (4 s). #293 note 25.
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert_eq!(s.sink.calls().len(), 20);
    assert_eq!(s.sink.max_in_flight.load(Ordering::SeqCst), 8);
    assert_eq!(count(&s.metrics, "error"), 20.0);
}

#[tokio::test]
async fn ctl_18_concurrent_applies_still_skip_unchanged_statuses() {
    let ns = unique("ctl18");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users"), (&ns, "w2", "users")]);
    s.reconciler.tick(now_ms()).await;
    let first = s.sink.calls();
    assert_eq!(first.len(), 2);
    for call in &first {
        deliver(&s, &ns, &call.1, 0);
        // The cluster returns the defaults of the counts whether stored or not.
        s.reconciler
            .cache
            .set_mode_status(&ns, &call.1, Some(json!({"mode": "none"})));
    }
    s.reconciler.tick(now_ms()).await;
    assert_eq!(s.sink.calls().len(), 2);
}

// --- MCK-09 -----------------------------------------------------------------------------

async fn pulled(ns: &str, dep: &str, pod: &str, field: &str) {
    let k = crate::store::keys(ns, dep).unwrap();
    let mut conn = redis::Client::open(valkey_url().as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let _: () = redis::cmd("HSET")
        .arg(k.pulls)
        .arg(pod)
        .arg(field)
        .query_async(&mut conn)
        .await
        .unwrap();
}

fn mock_settings() -> mimic_core::mock::MockSettings {
    mimic_core::mock::MockSettings {
        mock: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn mck_09_status_mode_counts_the_pods_following_the_mode_and_the_others() {
    let ns = unique("mck09");
    let mut s = setup(&valkey_url(), &[(&ns, "w1", "front")]);
    s.reconciler.window = Duration::from_secs(10);
    s.reconciler.cache.set_mock(&ns, "w1", mock_settings());
    let now = now_ms();
    pulled(&ns, "front", "front-a", &format!("mock {now}")).await;
    pulled(&ns, "front", "front-b", &format!("mock {now}")).await;
    pulled(&ns, "front", "front-c", &format!("discovery {now}")).await;
    s.reconciler.tick(now).await;
    let modes = s.sink.modes();
    assert_eq!(modes.len(), 1);
    assert_eq!(
        modes[0].2,
        json!({"mode": "mock", "pods": 2, "otherPods": 1, "readyReplicas": 0})
    );
    // The two mock pods pull again; the third never does: past the window it is in no count.
    let later = now + 40_000;
    pulled(&ns, "front", "front-a", &format!("mock {}", later - 1000)).await;
    pulled(&ns, "front", "front-b", &format!("mock {}", later - 1000)).await;
    s.reconciler.tick(later).await;
    let modes = s.sink.modes();
    assert_eq!(modes.len(), 2);
    assert_eq!(
        modes[1].2,
        json!({"mode": "mock", "pods": 2, "otherPods": 0, "readyReplicas": 0})
    );
}

#[tokio::test]
async fn non_06_status_mode_counts_the_pods_in_none() {
    let ns = unique("non06");
    let mut s = setup(&valkey_url(), &[(&ns, "w1", "front")]);
    s.reconciler.window = Duration::from_secs(10);
    let now = now_ms();
    pulled(&ns, "front", "front-a", &format!("none {now}")).await;
    pulled(&ns, "front", "front-b", &format!("none {now}")).await;
    pulled(&ns, "front", "front-c", &format!("discovery {now}")).await;
    s.reconciler.tick(now).await;
    let modes = s.sink.modes();
    assert_eq!(modes.len(), 1);
    assert_eq!(
        modes[0].2,
        json!({"mode": "none", "pods": 2, "otherPods": 1, "readyReplicas": 0})
    );
}

#[tokio::test]
async fn mck_09_a_deployment_without_pulls_gets_its_mode_and_zero_counts() {
    let ns = unique("mck09");
    let s = setup(&valkey_url(), &[(&ns, "w1", "front")]);
    s.reconciler.tick(now_ms()).await;
    assert_eq!(
        s.sink.modes()[0].2,
        json!({"mode": "none", "pods": 0, "otherPods": 0, "readyReplicas": 0})
    );
}

#[tokio::test]
async fn mck_09_a_status_mode_that_changed_only_by_its_defaults_is_not_applied_again() {
    let ns = unique("mck09");
    let s = setup(&valkey_url(), &[(&ns, "w1", "front")]);
    s.reconciler.cache.set_mock(&ns, "w1", mock_settings());
    s.reconciler.tick(now_ms()).await;
    deliver(&s, &ns, "w1", 0);
    // The cluster returns the defaults of `pods`, `otherPods` and `readyReplicas` (0) whether
    // stored or not.
    s.reconciler
        .cache
        .set_mode_status(&ns, "w1", Some(json!({"mode": "mock"})));
    s.reconciler.tick(now_ms()).await;
    assert_eq!(s.sink.calls().len(), 1);
    // A different mode is applied.
    s.reconciler
        .cache
        .set_mode_status(&ns, "w1", Some(json!({"mode": "discovery"})));
    s.reconciler.tick(now_ms()).await;
    assert_eq!(s.sink.calls().len(), 2);
}

#[tokio::test]
async fn mck_09_an_unreadable_pulls_field_is_skipped_and_logged_once() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("mck09");
    let s = setup(&valkey_url(), &[(&ns, "w1", "front")]);
    let now = now_ms();
    pulled(&ns, "front", "front-a", &format!("none {now}")).await;
    pulled(&ns, "front", "front-b", "garbage").await;
    s.reconciler.tick(now).await;
    s.reconciler.tick(now).await;
    assert_eq!(
        s.sink.modes()[0].2,
        json!({"mode": "none", "pods": 1, "otherPods": 0, "readyReplicas": 0})
    );
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert_eq!(raw.matches("stored pulls unreadable").count(), 1, "{raw}");
}

#[test]
fn mck_09_the_crd_prints_a_mode_pods_column() {
    let crd = include_str!("../../../../deploy/helm/mimic/templates/crd.yaml");
    assert!(
        crd.contains(
            "- name: Mode pods\n          type: integer\n          jsonPath: .status.mode.pods"
        ),
        "printer column missing"
    );
    for field in ["mode:", "otherPods:"] {
        assert!(crd.contains(field));
    }
}

// --- MTC-06, MTC-01 (#608) ------------------------------------------------------------

async fn relayed_field(ns: &str, dep: &str, pod: &str, field: Option<&str>) {
    let k = crate::store::keys(ns, dep).unwrap();
    let mut conn = redis::Client::open(valkey_url().as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let mut cmd = match field {
        Some(_) => redis::cmd("HSET"),
        None => redis::cmd("HDEL"),
    };
    cmd.arg(k.relayed).arg(pod);
    if let Some(field) = field {
        cmd.arg(field);
    }
    let _: () = cmd.query_async(&mut conn).await.unwrap();
}

async fn sets_field(ns: &str, dep: &str, pod: &str, field: Option<&str>) {
    let k = crate::store::keys(ns, dep).unwrap();
    let mut conn = redis::Client::open(valkey_url().as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let mut cmd = match field {
        Some(_) => redis::cmd("HSET"),
        None => redis::cmd("HDEL"),
    };
    cmd.arg(k.sets).arg(pod);
    if let Some(field) = field {
        cmd.arg(field);
    }
    let _: () = cmd.query_async(&mut conn).await.unwrap();
}

#[tokio::test]
async fn mav_03_status_mode_lists_at_most_4_distinct_in_window_sets_and_skips_unreadable() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("mav03");
    let mut s = setup(&valkey_url(), &[(&ns, "w1", "front")]);
    s.reconciler.window = Duration::from_secs(10);
    s.reconciler.cache.set_mock(&ns, "w1", mock_settings());
    let now = now_ms();
    pulled(&ns, "front", "front-a", &format!("mock {now}")).await;
    pulled(&ns, "front", "front-b", &format!("discovery {now}")).await;
    pulled(&ns, "front", "front-c", &format!("mock {now}")).await;
    pulled(&ns, "front", "front-d", &format!("mock {now}")).await;
    pulled(&ns, "front", "front-e", &format!("mock {now}")).await;
    pulled(
        &ns,
        "front",
        "front-old",
        &format!("mock {}", now.saturating_sub(20_000)),
    )
    .await;

    sets_field(&ns, "front", "front-a", Some("2-zeta")).await;
    sets_field(&ns, "front", "front-b", Some("2-alpha")).await;
    sets_field(&ns, "front", "front-c", Some("2-gamma")).await;
    sets_field(&ns, "front", "front-d", Some("2-delta")).await;
    sets_field(&ns, "front", "front-e", Some("2-beta")).await;
    sets_field(&ns, "front", "front-old", Some("2-old")).await;

    s.reconciler.tick(now).await;
    assert_eq!(
        s.sink.modes()[0].2,
        json!({
            "mode": "mock",
            "pods": 4,
            "otherPods": 1,
            "readyReplicas": 0,
            "sets": ["2-alpha", "2-beta", "2-delta", "2-gamma"],
        })
    );

    // An unreadable `:sets` field is skipped and logged once per streak.
    sets_field(&ns, "front", "front-a", Some("bad etag")).await;
    sets_field(&ns, "front", "front-c", None).await;
    sets_field(&ns, "front", "front-d", None).await;
    sets_field(&ns, "front", "front-e", None).await;
    s.reconciler.tick(now).await;
    s.reconciler.tick(now).await;
    assert_eq!(
        s.sink.modes().last().unwrap().2,
        json!({
            "mode": "mock",
            "pods": 4,
            "otherPods": 1,
            "readyReplicas": 0,
            "sets": ["2-alpha"],
        })
    );
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        raw.matches("stored sets unreadable").count(),
        1,
        "logged once per streak"
    );

    // Empty sets omits `status.mode.sets`.
    sets_field(&ns, "front", "front-a", None).await;
    sets_field(&ns, "front", "front-b", None).await;
    s.reconciler.tick(now).await;
    assert_eq!(
        s.sink.modes().last().unwrap().2,
        json!({
            "mode": "mock",
            "pods": 4,
            "otherPods": 1,
            "readyReplicas": 0,
        })
    );
}

#[tokio::test]
async fn mtc_06_status_mode_lists_the_relayed_destinations_of_the_pods_in_mock() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("mtc06");
    let mut s = setup(&valkey_url(), &[(&ns, "w1", "front")]);
    s.reconciler.window = Duration::from_secs(10);
    s.reconciler.cache.set_mock(&ns, "w1", mock_settings());
    let now = now_ms();
    pulled(&ns, "front", "front-a", &format!("mock {now}")).await;
    pulled(&ns, "front", "front-b", &format!("mock {now}")).await;
    pulled(&ns, "front", "front-c", &format!("discovery {now}")).await;
    let a = "10.0.0.2:5432,[fd00::1]:6379";
    relayed_field(&ns, "front", "front-a", Some(a)).await;
    relayed_field(&ns, "front", "front-b", Some("10.0.0.1:80,more")).await;
    relayed_field(&ns, "front", "front-c", Some("10.0.0.3:80")).await;
    s.reconciler.tick(now).await;
    assert_eq!(
        s.sink.modes()[0].2,
        json!({"mode": "mock", "pods": 2, "otherPods": 1, "readyReplicas": 0,
            "relayed": ["10.0.0.1:80", "10.0.0.2:5432", "[fd00::1]:6379"],
            "relayedTruncated": true})
    );

    // Without `more`: `relayedTruncated` is absent. An unreadable field is skipped.
    relayed_field(&ns, "front", "front-b", Some("db:5432")).await;
    s.reconciler.tick(now).await;
    s.reconciler.tick(now).await;
    let modes = s.sink.modes();
    assert_eq!(
        modes.last().unwrap().2,
        json!({"mode": "mock", "pods": 2, "otherPods": 1, "readyReplicas": 0,
            "relayed": ["10.0.0.2:5432", "[fd00::1]:6379"]})
    );
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        raw.matches("stored relayed unreadable").count(),
        1,
        "logged once per streak"
    );

    // No field left: both fields are absent.
    relayed_field(&ns, "front", "front-a", None).await;
    relayed_field(&ns, "front", "front-b", None).await;
    s.reconciler.tick(now).await;
    assert_eq!(
        s.sink.modes().last().unwrap().2,
        json!({"mode": "mock", "pods": 2, "otherPods": 1, "readyReplicas": 0})
    );

    // Outside mock, the fields of pods in discovery are not listed.
    relayed_field(&ns, "front", "front-a", Some(a)).await;
    s.reconciler.cache.set_mock(
        &ns,
        "w1",
        mimic_core::mock::MockSettings {
            discovery: true,
            ..Default::default()
        },
    );
    s.reconciler.tick(now).await;
    assert_eq!(
        s.sink.modes().last().unwrap().2,
        json!({"mode": "discovery", "pods": 1, "otherPods": 2, "readyReplicas": 0})
    );
}

#[test]
fn mtc_01_the_crd_has_spec_mock_tcp_relay_or_refuse_with_relay_by_default() {
    let crd = include_str!("../../../../deploy/helm/mimic/templates/crd.yaml");
    let tcp = crd
        .split_once("\n                    tcp:\n")
        .map(|(_, rest)| rest)
        .expect("spec.mock.tcp");
    let block: String = tcp
        .lines()
        .take_while(|line| line.starts_with("                      "))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(block.contains("type: string"), "not a string");
    assert!(
        block.contains("enum: [relay, refuse]"),
        "not relay or refuse"
    );
    assert!(block.contains("default: relay"), "not relay by default");
    // The status of #608.
    let relayed = crd
        .split_once("\n                    relayed:\n")
        .map(|(_, rest)| rest)
        .expect("status.mode.relayed");
    let block: String = relayed
        .lines()
        .take_while(|line| line.starts_with("                      "))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(block.contains("type: array"), "not an array");
    assert!(block.contains("maxItems: 8"), "not at most 8");
    assert!(
        crd.contains("\n                    relayedTruncated:\n"),
        "no relayedTruncated"
    );
}

#[test]
fn msx_06_the_crd_has_spec_mock_match_strict_or_lenient_with_strict_by_default() {
    let crd = include_str!("../../../../deploy/helm/mimic/templates/crd.yaml");
    let matching = crd
        .split_once("\n                    match:\n")
        .map(|(_, rest)| rest)
        .expect("spec.mock.match");
    let block: String = matching
        .lines()
        .take_while(|line| line.starts_with("                      "))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(block.contains("type: string"), "not a string");
    assert!(
        block.contains("enum: [strict, lenient]"),
        "not strict or lenient"
    );
    assert!(block.contains("default: strict"), "not strict by default");
}

fn deployments_gauge(metrics: &Metrics) -> i64 {
    metrics
        .encode()
        .lines()
        .find_map(|l| l.strip_prefix("mimic_store_deployments "))
        .and_then(|v| v.parse().ok())
        .expect("mimic_store_deployments is exposed")
}

/// `ZCARD mimic:v1:workloads`, read around a pass: the key is shared with the other tests.
async fn workloads_card(url: &str) -> i64 {
    let client = redis::Client::open(url).expect("valid URL");
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    redis::cmd("ZCARD")
        .arg("mimic:v1:workloads")
        .query_async(&mut conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn mon_07_the_deployments_gauge_counts_the_workloads_set_at_each_pass() {
    let url = valkey_url();
    let (ns1, ns2) = (unique("mon07a"), unique("mon07b"));
    let s = setup(&url, &[]);
    assert_eq!(deployments_gauge(&s.metrics), 0, "0 before the first pass");
    let store = &s.reconciler.store;
    push(store, &ns1, "a", "a-1", &["/a"]).await;
    push(store, &ns1, "b", "b-1", &["/a"]).await;
    push(store, &ns2, "a", "a-1", &["/a"]).await;

    let before = workloads_card(&url).await;
    s.reconciler.tick(now_ms()).await;
    let after = workloads_card(&url).await;
    let value = deployments_gauge(&s.metrics);
    assert!(before >= 3, "{before}");
    assert!(
        (before.min(after)..=before.max(after)).contains(&value),
        "{value} not in {before}..{after}"
    );

    let client = redis::Client::open(url.as_str()).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    let removed: i64 = redis::cmd("ZREM")
        .arg("mimic:v1:workloads")
        .arg(format!("{ns1}/b"))
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let before = workloads_card(&url).await;
    s.reconciler.tick(now_ms()).await;
    let after = workloads_card(&url).await;
    let next = deployments_gauge(&s.metrics);
    assert!(
        (before.min(after)..=before.max(after)).contains(&next),
        "{next} not in {before}..{after}"
    );
}

// --- MWC-04 -----------------------------------------------------------------------------

type Logs = crate::webhook::tests::Capture;

/// The log lines of `message` for the namespace `ns`.
fn logged(capture: &Logs, message: &str, ns: &str) -> Vec<Value> {
    String::from_utf8(capture.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["message"] == message && v["namespace"] == ns)
        .collect()
}

fn raw_logs(capture: &Logs) -> String {
    String::from_utf8(capture.0.lock().unwrap().clone()).unwrap()
}

/// `mimic_status_deployment_reads_total{result=...}`.
fn reads(metrics: &Metrics, result: &str) -> f64 {
    let label = format!("result=\"{result}\"");
    metrics
        .encode()
        .lines()
        .find(|l| l.starts_with("mimic_status_deployment_reads_total") && l.contains(&label))
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0)
}

/// A workload `w1` of generation 4 on the deployment `users`, with 2 ready replicas and 2 pods that
/// pulled the effective mode (`none`): the condition is `True`.
async fn following(url: &str, ns: &str) -> (Setup, u64) {
    let s = setup(url, &[(ns, "w1", "users")]);
    s.reconciler.cache.set_held(ns, "w1", 4, None, None);
    s.reader.answer(ns, "users", Answer::Ready(2));
    let now = now_ms();
    pulled(ns, "users", "users-a", &format!("none {now}")).await;
    pulled(ns, "users", "users-b", &format!("none {now}")).await;
    (s, now)
}

#[tokio::test]
async fn mwc_04_the_first_pass_applies_the_condition_and_the_next_ones_send_nothing() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("mwc04");
    let (s, now) = following(&valkey_url(), &ns).await;
    s.reconciler.tick(now).await;
    assert_eq!(
        s.sink.modes()[0].2,
        json!({"mode": "none", "pods": 2, "otherPods": 0, "readyReplicas": 2})
    );
    let applied = s.sink.applied();
    assert_eq!(applied.len(), 1);
    let applied = &applied[0].2;
    assert_eq!(applied.observed_generation, 4);
    let c = &applied.condition;
    assert_eq!(
        (c.status.as_str(), c.reason.as_str(), c.observed_generation),
        ("True", "PodsFollowing", 4)
    );
    assert_eq!(
        c.last_transition_time,
        mimic_core::discovery::status::rfc3339_seconds(now)
    );
    let lines = logged(&capture, "mode applied changed", &ns);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["level"], "INFO");
    assert_eq!(
        (
            &lines[0]["workload"],
            &lines[0]["deployment"],
            &lines[0]["mode"],
            &lines[0]["status"],
            &lines[0]["reason"],
        ),
        (
            &json!("w1"),
            &json!("users"),
            &json!("none"),
            &json!("True"),
            &json!("PodsFollowing")
        )
    );
    // The watch delivers the applied status back: the next passes send nothing and log nothing.
    deliver(&s, &ns, "w1", 4);
    s.reconciler.tick(now + 1000).await;
    s.reconciler.tick(now + 2000).await;
    assert_eq!(s.sink.calls().len(), 1);
    assert_eq!(logged(&capture, "mode applied changed", &ns).len(), 1);
}

#[tokio::test]
async fn mwc_04_a_new_generation_alone_causes_one_apply_without_a_line() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("mwc04");
    let (s, now) = following(&valkey_url(), &ns).await;
    s.reconciler.tick(now).await;
    deliver(&s, &ns, "w1", 4);
    let held = s.reconciler.cache.targets().remove(0);
    s.reconciler
        .cache
        .set_held(&ns, "w1", 5, held.observed_generation, held.conditions);
    s.reconciler.tick(now + 60_000).await;
    let applied = s.sink.applied();
    assert_eq!(applied.len(), 2);
    let (first, second) = (&applied[0].2, &applied[1].2);
    assert_eq!(
        (
            second.observed_generation,
            second.condition.observed_generation
        ),
        (5, 5)
    );
    // Only the two generations differ: the time is the cached one, though the pass is a minute later.
    let mut rest = second.clone();
    rest.observed_generation = 4;
    rest.condition.observed_generation = 4;
    assert_eq!(&rest, first);
    assert_eq!(s.sink.modes()[1].2, s.sink.modes()[0].2);
    assert_eq!(logged(&capture, "mode applied changed", &ns).len(), 1);
    deliver(&s, &ns, "w1", 5);
    s.reconciler.tick(now + 120_000).await;
    assert_eq!(s.sink.calls().len(), 2);
}

#[tokio::test]
async fn mwc_04_a_third_ready_replica_gives_pods_without_sidecar_a_new_time_and_a_line() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("mwc04");
    let (s, now) = following(&valkey_url(), &ns).await;
    s.reconciler.tick(now).await;
    deliver(&s, &ns, "w1", 4);
    s.reader.answer(&ns, "users", Answer::Ready(3));
    s.reconciler.tick(now + 60_000).await;
    let applied = s.sink.applied();
    assert_eq!(applied.len(), 2);
    let c = &applied[1].2.condition;
    assert_eq!(
        (c.status.as_str(), c.reason.as_str()),
        ("False", "PodsWithoutSidecar")
    );
    assert_eq!(
        c.last_transition_time,
        mimic_core::discovery::status::rfc3339_seconds(now + 60_000)
    );
    assert_ne!(
        c.last_transition_time,
        applied[0].2.condition.last_transition_time
    );
    assert_eq!(s.sink.modes()[1].2["readyReplicas"], json!(3));
    let lines = logged(&capture, "mode applied changed", &ns);
    assert_eq!(lines.len(), 2);
    assert_eq!(
        (&lines[1]["status"], &lines[1]["reason"]),
        (&json!("False"), &json!("PodsWithoutSidecar"))
    );
}

#[tokio::test]
async fn mwc_04_pods_without_sidecar_then_no_pulls_keeps_the_time_and_logs_the_change() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("mwc04");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users")]);
    s.reconciler.cache.set_held(&ns, "w1", 4, None, None);
    s.reader.answer(&ns, "users", Answer::Ready(2));
    let now = now_ms();
    s.reconciler.tick(now).await;
    deliver(&s, &ns, "w1", 4);
    // A pod pushes a report, and no pod pulls the mode.
    push(&s.reconciler.store, &ns, "users", "users-a", &["/a"]).await;
    s.reconciler.tick(now + 60_000).await;
    let applied = s.sink.applied();
    assert_eq!(applied.len(), 2);
    assert_eq!(applied[0].2.condition.reason, "PodsWithoutSidecar");
    let c = &applied[1].2.condition;
    assert_eq!((c.status.as_str(), c.reason.as_str()), ("False", "NoPulls"));
    assert_eq!(
        c.last_transition_time,
        applied[0].2.condition.last_transition_time
    );
    let lines = logged(&capture, "mode applied changed", &ns);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["reason"], "NoPulls");
}

#[tokio::test]
async fn mwc_04_a_404_gives_zero_ready_replicas_and_true() {
    let ns = unique("mwc04");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users")]);
    s.reader.answer(&ns, "users", Answer::NotFound);
    s.reconciler.tick(now_ms()).await;
    assert_eq!(s.sink.modes()[0].2["readyReplicas"], json!(0));
    let c = &s.sink.applied()[0].2.condition;
    assert_eq!(
        (c.status.as_str(), c.reason.as_str()),
        ("True", "PodsFollowing")
    );
    assert_eq!(reads(&s.metrics, "not_found"), 1.0);
    assert_eq!(
        (reads(&s.metrics, "ok"), reads(&s.metrics, "error")),
        (0.0, 0.0)
    );
}

#[tokio::test]
async fn mwc_04_a_403_changes_nothing_for_that_deployment_and_writes_one_warn() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("mwc04");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users"), (&ns, "w2", "front")]);
    s.reader.answer(&ns, "users", Answer::Fail("403"));
    let now = now_ms();
    s.reconciler.tick(now).await;
    // The other deployment still gets its apply.
    assert_eq!(s.sink.calls().len(), 1);
    assert_eq!(s.sink.calls()[0].1, "w2");
    deliver(&s, &ns, "w2", 0);
    s.reconciler.tick(now + 1000).await;
    s.reconciler.tick(now + 2000).await;
    assert_eq!(s.sink.calls().len(), 1);
    let warns = logged(&capture, "deployment status not read", &ns);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(warns[0]["level"], "WARN");
    assert_eq!(
        (&warns[0]["deployment"], &warns[0]["error"]),
        (&json!("users"), &json!("403"))
    );
    assert_eq!(reads(&s.metrics, "error"), 3.0);
    assert_eq!(reads(&s.metrics, "ok"), 3.0);

    // A successful read ends the streak: the deployment is applied, and the next failure is logged.
    s.reader.answer(&ns, "users", Answer::Ready(0));
    s.reconciler.tick(now + 3000).await;
    assert_eq!(
        s.sink.calls().iter().filter(|c| c.1 == "w1").count(),
        1,
        "the recovered deployment is applied"
    );
    deliver(&s, &ns, "w1", 0);
    s.reader.answer(&ns, "users", Answer::Fail("403"));
    s.reconciler.tick(now + 4000).await;
    s.reconciler.tick(now + 5000).await;
    assert_eq!(logged(&capture, "deployment status not read", &ns).len(), 2);
    assert_eq!(
        (reads(&s.metrics, "ok"), reads(&s.metrics, "error")),
        (7.0, 5.0)
    );
}

#[tokio::test]
async fn mwc_04_a_read_that_does_not_answer_is_abandoned_and_logged_as_a_timeout() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("mwc04");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users"), (&ns, "w2", "front")]);
    s.reader.answer(&ns, "users", Answer::Hang);
    let now = now_ms();
    for pass in 0..3 {
        let tick = s.reconciler.tick(now + pass * 1000);
        tokio::time::timeout(Duration::from_secs(5), tick)
            .await
            .expect("the pass ends although the read hangs");
        if pass == 0 {
            deliver(&s, &ns, "w2", 0);
        }
    }
    let calls = s.sink.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "w2");
    let warns = logged(&capture, "deployment status not read", &ns);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(
        (&warns[0]["deployment"], &warns[0]["error"]),
        (&json!("users"), &json!("timeout"))
    );
    assert_eq!(reads(&s.metrics, "error"), 3.0);
}

#[tokio::test]
async fn mwc_04_two_workloads_of_one_deployment_cause_one_read_per_pass() {
    let ns = unique("mwc04");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users"), (&ns, "w2", "users")]);
    s.reader.answer(&ns, "users", Answer::Ready(0));
    s.reconciler.tick(now_ms()).await;
    assert_eq!(s.reader.reads(), vec![(ns.clone(), "users".to_string())]);
    assert_eq!(s.sink.applied().len(), 2);
    s.reconciler.tick(now_ms()).await;
    assert_eq!(s.reader.reads().len(), 2);
    assert_eq!(reads(&s.metrics, "ok"), 2.0);
}

#[tokio::test]
async fn mwc_04_twenty_deployments_cause_at_most_eight_reads_at_once() {
    let ns = unique("mwc04");
    let names: Vec<String> = (0..20).map(|i| format!("d{i:02}")).collect();
    let workloads: Vec<(&str, &str, &str)> = names
        .iter()
        .map(|n| (ns.as_str(), n.as_str(), n.as_str()))
        .collect();
    let s = setup(&valkey_url(), &workloads);
    for name in &names {
        s.reader.answer(&ns, name, Answer::Hang);
    }
    s.reconciler.tick(now_ms()).await;
    assert_eq!(s.reader.reads().len(), 20);
    assert_eq!(s.reader.max_in_flight.load(Ordering::SeqCst), 8);
    assert_eq!(reads(&s.metrics, "error"), 20.0);
    assert!(s.sink.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn mwc_04_a_read_stops_after_ten_seconds() {
    assert_eq!(READ_TIMEOUT, Duration::from_secs(10));
    // No Valkey in this test: the paused clock would fire its own timeouts.
    let s = setup("redis://127.0.0.1:1", &[]);
    s.reader.answer("shop", "users", Answer::Hang);
    // The reconciler of the controller (main.rs builds it the same way) holds the 10 s.
    let reconciler = Reconciler::new(
        s.reconciler.store.clone(),
        s.reconciler.cache.clone(),
        s.sink.clone(),
        s.reader.clone(),
        s.reconciler.metrics.clone(),
        WINDOW,
    );
    let read = reconciler.read("shop", "users");
    tokio::pin!(read);
    assert!(futures::poll!(read.as_mut()).is_pending());
    tokio::time::advance(Duration::from_millis(9_900)).await;
    assert!(futures::poll!(read.as_mut()).is_pending());
    assert_eq!(reads(&s.metrics, "error"), 0.0);
    tokio::time::advance(Duration::from_millis(200)).await;
    // One poll, no await: awaiting would let the paused clock jump to a later timer.
    assert_eq!(
        futures::poll!(read.as_mut()),
        std::task::Poll::Ready(Err("timeout".to_string()))
    );
    assert_eq!(reads(&s.metrics, "error"), 1.0);
}

#[tokio::test]
async fn mwc_04_a_read_failure_of_any_kind_is_counted_as_an_error() {
    let s = setup("redis://127.0.0.1:1", &[]);
    s.reader.answer("shop", "a", Answer::Ready(1));
    s.reader.answer("shop", "b", Answer::NotFound);
    s.reader.answer("shop", "c", Answer::Fail("500"));
    assert_eq!(s.reconciler.read("shop", "a").await, Ok(Ready::Replicas(1)));
    assert_eq!(s.reconciler.read("shop", "b").await, Ok(Ready::NotFound));
    assert_eq!(s.reconciler.read("shop", "c").await, Err("500".to_string()));
    assert_eq!(
        (
            reads(&s.metrics, "ok"),
            reads(&s.metrics, "not_found"),
            reads(&s.metrics, "error")
        ),
        (1.0, 1.0, 1.0)
    );
}

#[test]
fn mwc_04_the_status_apply_holds_the_counts_the_generation_and_the_condition() {
    let applied = mode_applied(&ModeAppliedInput {
        mode: Mode::None,
        pods: 2,
        other_pods: 0,
        instances: 0,
        other_instances: 0,
        vm: false,
        ready_replicas: 2,
        discovery_pods: 0,
        coverage: None,
        generation: 4,
        cached: None,
        now_ms: 1_796_205_600_000,
    });
    let discovery = json!({"pods": 0});
    let mode = json!({"mode": "none", "pods": 2, "otherPods": 0, "readyReplicas": 2});
    assert_eq!(
        status_body("w1", &discovery, &mode, None, &applied),
        json!({
            "apiVersion": "mimic.platform.io/v1alpha1",
            "kind": "MimicWorkload",
            "metadata": {"name": "w1"},
            "status": {
                "discovery": {"pods": 0},
                "mode": {"mode": "none", "pods": 2, "otherPods": 0, "readyReplicas": 2},
                "observedGeneration": 4,
                "conditions": [{
                    "type": "ModeApplied",
                    "status": "True",
                    "reason": "PodsFollowing",
                    "message": "Each ready pod follows the effective mode.",
                    "observedGeneration": 4,
                    "lastTransitionTime": "2026-12-02T10:00:00Z",
                }],
            },
        })
    );
}

#[test]
fn mwc_04_the_cache_holds_the_generation_and_the_condition() {
    let cache = WorkloadCache::synced_with(&[("shop", "w1", "api")]);
    let targets = cache.targets();
    assert_eq!(
        (targets[0].generation, targets[0].observed_generation),
        (0, None)
    );
    assert_eq!(targets[0].conditions, None);
    cache.set_held(
        "shop",
        "w1",
        7,
        Some(6),
        Some(json!([{"type": "ModeApplied"}])),
    );
    let targets = cache.targets();
    assert_eq!(
        (targets[0].generation, targets[0].observed_generation),
        (7, Some(6))
    );
    assert_eq!(
        targets[0].conditions,
        Some(json!([{"type": "ModeApplied"}]))
    );
    // An unknown workload is ignored; a removed one leaves nothing behind.
    cache.set_held("shop", "gone", 1, None, None);
    cache.remove("shop", "w1");
    cache.apply("shop", "w1", "api", vec![], vec![]);
    assert_eq!(cache.targets()[0].generation, 0);
}

// The reader against a fake API server.

/// A literal `env` value of the Deployment that must not reach a log line or a status.
const CANARY: &str = "canary-7c1e4b90-literal-env-value";

fn deployment(ready: Option<u64>) -> Value {
    let mut status = json!({"replicas": 3, "updatedReplicas": 3});
    if let Some(ready) = ready {
        status["readyReplicas"] = json!(ready);
    }
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "users", "namespace": "shop"},
        "spec": {"template": {"spec": {"containers": [
            {"name": "app", "env": [{"name": "API_TOKEN", "value": CANARY}]}
        ]}}},
        "status": status,
    })
}

/// A reader whose API server answers every request with `status` and `body`; the requests are
/// recorded as `METHOD path`.
fn api(status: u16, body: Value, seen: &Arc<Mutex<Vec<String>>>) -> KubeReader {
    let seen = seen.clone();
    let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
        let (seen, body) = (seen.clone(), body.clone());
        async move {
            seen.lock()
                .unwrap()
                .push(format!("{} {}", request.method(), request.uri().path()));
            Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(kube::client::Body::from(body.to_string().into_bytes()))
                    .unwrap(),
            )
        }
    });
    let client = kube::Client::new(service, "default");
    KubeReader::new(Arc::new(OnceCell::new_with(Some(client))))
}

fn forbidden() -> Value {
    json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": "Forbidden",
        "code": 403, "message": format!("deployments.apps \"users\" is forbidden: {CANARY}")})
}

#[tokio::test]
async fn mwc_04_the_reader_gets_the_status_of_the_deployment_and_keeps_the_ready_replicas() {
    let seen = Arc::default();
    let reader = api(200, deployment(Some(2)), &seen);
    assert_eq!(
        reader.ready_replicas("shop", "users").await,
        Ok(Ready::Replicas(2))
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["GET /apis/apps/v1/namespaces/shop/deployments/users/status".to_string()]
    );
    // A Deployment without ready pod omits the field.
    let reader = api(200, deployment(None), &seen);
    assert_eq!(
        reader.ready_replicas("shop", "users").await,
        Ok(Ready::Replicas(0))
    );
}

#[tokio::test]
async fn mwc_04_the_reader_maps_404_to_not_found_and_other_codes_to_the_code_only() {
    let seen = Arc::default();
    let gone = json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
        "reason": "NotFound", "code": 404, "message": "deployments.apps \"users\" not found"});
    assert_eq!(
        api(404, gone, &seen).ready_replicas("shop", "users").await,
        Ok(Ready::NotFound)
    );
    let error = api(403, forbidden(), &seen)
        .ready_replicas("shop", "users")
        .await
        .unwrap_err();
    assert_eq!(error, "403");
    // Before the cluster client exists, the read fails without a body.
    let none = KubeReader::new(Arc::new(OnceCell::new()));
    assert!(none.ready_replicas("shop", "users").await.is_err());
}

#[tokio::test]
async fn mwc_04_a_literal_env_value_of_the_deployment_reaches_no_log_line_and_no_status() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("mwc04");
    let seen = Arc::default();
    let mut s = setup(&valkey_url(), &[(&ns, "w1", "users"), (&ns, "w2", "front")]);
    // `users` answers its Deployment, `front` is forbidden with a message that holds the canary.
    let ok = Arc::new(api(200, deployment(Some(2)), &seen));
    let denied = Arc::new(api(403, forbidden(), &seen));
    s.reconciler.reader = Arc::new(Routed {
        ok,
        denied,
        denied_deployment: "front",
    });
    s.reconciler.tick(now_ms()).await;
    let applied = s.sink.applied();
    assert_eq!(applied.len(), 1);
    assert_eq!(s.sink.modes()[0].2["readyReplicas"], json!(2));
    let warns = logged(&capture, "deployment status not read", &ns);
    assert_eq!(warns.len(), 1);
    assert_eq!(warns[0]["error"], "403");
    let everything = format!(
        "{} {:?} {:?} {:?}",
        raw_logs(&capture),
        s.sink.calls(),
        s.sink.modes(),
        applied
    );
    assert!(!everything.contains(CANARY));
}

/// Sends the deployment `denied_deployment` to one reader and the others to the other.
struct Routed {
    ok: Arc<KubeReader>,
    denied: Arc<KubeReader>,
    denied_deployment: &'static str,
}

impl DeploymentReader for Routed {
    fn ready_replicas<'a>(&'a self, namespace: &'a str, deployment: &'a str) -> ReadFuture<'a> {
        let reader = if deployment == self.denied_deployment {
            &self.denied
        } else {
            &self.ok
        };
        reader.ready_replicas(namespace, deployment)
    }
}

#[tokio::test]
async fn mwc_04_an_invalid_deployment_name_is_counted_as_an_error_and_never_requested() {
    let seen = Arc::default();
    let mut s = setup("redis://127.0.0.1:1", &[]);
    s.reconciler.reader = Arc::new(api(200, deployment(Some(2)), &seen));
    for bad in ["../users", "a/b", "", "Users", "a b", "users?x=1"] {
        assert_eq!(
            s.reconciler.read("shop", bad).await,
            Err("invalid name".to_string()),
            "deployment {bad:?}"
        );
    }
    // The namespace goes into the path as well.
    assert_eq!(
        s.reconciler.read("../kube-system", "users").await,
        Err("invalid name".to_string())
    );
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(reads(&s.metrics, "error"), 7.0);
    // A valid name still goes out.
    assert_eq!(
        s.reconciler.read("shop", "users").await,
        Ok(Ready::Replicas(2))
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn shp_02_status_pass_sweeps_stale_sessions_once_across_two_replicas_and_keeps_pulling_pods()
{
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("shp02st");
    let url = valkey_url();
    let r1 = setup(&url, &[(&ns, "w1", "users")]);
    let r2 = setup(&url, &[(&ns, "w1", "users")]);
    r1.reader.answer(&ns, "users", Answer::Ready(2));
    r2.reader.answer(&ns, "users", Answer::Ready(2));

    let sess = "0123456789abcdef0123456789abcdef";
    let mut c = redis::Client::open(url.as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let k = crate::store::keys(&ns, "users").unwrap();
    for pod in ["pod-stale", "pod-mock"] {
        let mut report = Report::new(Some(pod.to_string()));
        report.record(
            &LIMITS,
            &Redactor::default(),
            &Exchange {
                direction: Direction::Inbound,
                port: 80,
                method: "GET",
                path: "/a",
                status: 200,
                head_ms: 3,
                host: Some("svc"),
                grpc: false,
                grpc_schema: None,
                observation: Observation::default(),
            },
        );
        report.stamp(now_ms() / 86_400_000);
        r1.reconciler
            .store
            .push(
                &ns,
                "users",
                Push {
                    pod: pod.to_string(),
                    seq: Some(crate::store::SeqId::parse(sess, 1).unwrap()),
                    json: report.to_json().unwrap(),
                    is_final: false,
                },
            )
            .await
            .unwrap();
    }

    let now = now_ms();
    let old = now.saturating_sub(301_000).to_string();
    let recent = now.saturating_sub(10_000).to_string();
    for pod in ["pod-stale", "pod-mock"] {
        let _: () = redis::cmd("HSET")
            .arg(&k.sessions)
            .arg(format!("{pod}/{sess}"))
            .arg(&old)
            .query_async(&mut c)
            .await
            .unwrap();
    }
    let _: () = redis::cmd("HSET")
        .arg(&k.pulls)
        .arg("pod-mock")
        .arg(format!("mock {recent}"))
        .query_async(&mut c)
        .await
        .unwrap();

    r1.reconciler.tick(now).await;
    r2.reconciler.tick(now).await;

    let expired = |metrics: &Metrics| -> f64 {
        metrics
            .encode()
            .lines()
            .find(|l| l.starts_with("mimic_store_sessions_total") && l.contains("end=\"expired\""))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0)
    };
    assert_eq!(expired(&r1.metrics) + expired(&r2.metrics), 1.0);
    let left: Vec<String> = redis::cmd("HKEYS")
        .arg(&k.sessions)
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(left, vec![format!("pod-mock/{sess}")]);

    let warns = logged(&capture, "session expired without final report", &ns);
    assert_eq!(warns.len(), 1);
    assert_eq!(warns[0]["deployment"], "users");
    assert_eq!(warns[0]["pod"], "pod-stale");
    assert_eq!(warns[0]["session"], sess);
}

fn without_sidecar_gauge(metrics: &Metrics) -> Option<i64> {
    metrics
        .encode()
        .lines()
        .find_map(|l| l.strip_prefix("mimic_status_pods_without_sidecar "))
        .and_then(|v| v.parse().ok())
}

/// Two workloads on `users`, 3 ready replicas and one pod that pulled the effective mode.
async fn three_ready_one_pulling(ns: &str) -> (Setup, u64) {
    let s = setup(&valkey_url(), &[(ns, "w1", "users"), (ns, "w2", "users")]);
    s.reconciler.cache.set_held(ns, "w1", 4, None, None);
    s.reconciler.cache.set_held(ns, "w2", 4, None, None);
    s.reader.answer(ns, "users", Answer::Ready(3));
    let now = now_ms();
    pulled(ns, "users", "users-a", &format!("none {now}")).await;
    (s, now)
}

#[tokio::test]
async fn ha_10_the_gauge_counts_the_ready_pods_without_a_sidecar_once_per_deployment() {
    let ns = unique("ha10");
    let (s, now) = three_ready_one_pulling(&ns).await;
    assert_eq!(
        without_sidecar_gauge(&s.metrics),
        Some(0),
        "0 before the first pass"
    );
    s.reconciler.tick(now).await;
    assert_eq!(without_sidecar_gauge(&s.metrics), Some(2));
    // Three more pods pull: 4 pods for 3 ready replicas, no negative term.
    for pod in ["users-b", "users-c", "users-d"] {
        pulled(&ns, "users", pod, &format!("none {now}")).await;
    }
    s.reconciler.tick(now + 1000).await;
    assert_eq!(without_sidecar_gauge(&s.metrics), Some(0));
}

#[tokio::test]
async fn ha_10_a_failed_read_of_the_deployment_status_adds_nothing() {
    let ns = unique("ha10");
    let (s, now) = three_ready_one_pulling(&ns).await;
    s.reconciler.tick(now).await;
    assert_eq!(without_sidecar_gauge(&s.metrics), Some(2));
    s.reader.answer(&ns, "users", Answer::Fail("500"));
    s.reconciler.tick(now + 1000).await;
    assert_eq!(without_sidecar_gauge(&s.metrics), Some(0));
}

#[tokio::test]
async fn map_04_sync_assets_slides_pinned_expires_unpinned_and_requires_synced_cache() {
    use crate::store::{PinOutcome, sha256_hex};
    use crate::workloads::MockSettings;
    use mimic_core::discovery::egress::{EgressSet, FORMAT};

    let ns = unique("map04e");
    let mut metrics = Metrics::new("controller", "test");
    let store_metrics = StoreMetrics::register(metrics.registry_mut());
    let status_metrics = StatusMetrics::register(metrics.registry_mut());
    let cfg = StoreConfig {
        ttl: Duration::from_secs(3600),
        limits: LIMITS,
        max_deployments: 50,
        max_assets: 8,
    };
    let client = redis::Client::open(valkey_url().as_str()).expect("valid URL");
    let store = Store::new(client, cfg, store_metrics);
    let sink = Arc::new(FakeSink::default());
    let reader = Arc::new(FakeReader::default());

    let mut report = Report::new(None);
    report.record_at(
        ScopeKey::Authority("api.test:80".to_string()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 80,
            method: "GET",
            path: "/a",
            status: 200,
            head_ms: 1,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation::default(),
        },
    );
    let b1 = EgressSet::project_as(&report, FORMAT)
        .to_json()
        .unwrap()
        .into_bytes();
    let d1 = sha256_hex(&b1);

    let mut report2 = Report::new(None);
    report2.record_at(
        ScopeKey::Authority("api.test:80".to_string()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 80,
            method: "GET",
            path: "/b",
            status: 200,
            head_ms: 1,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation::default(),
        },
    );
    let b2 = EgressSet::project_as(&report2, FORMAT)
        .to_json()
        .unwrap()
        .into_bytes();
    let d2 = sha256_hex(&b2);

    assert_eq!(
        store.pin_asset(&ns, "users", &d1, &b1, 1000).await,
        Ok(PinOutcome::Created)
    );
    assert_eq!(
        store.pin_asset(&ns, "users", &d2, &b2, 2000).await,
        Ok(PinOutcome::Created)
    );

    let k = crate::store::keys(&ns, "users").unwrap();
    let mut c = redis::Client::open(valkey_url().as_str())
        .expect("valid URL")
        .get_multiplexed_async_connection()
        .await
        .expect("Valkey connection");
    // Set an expiry on d1 and PERSIST d2 before cache is synced: unsynced reconciler must NOT PERSIST d1 or expire d2.
    let _: i64 = redis::cmd("PEXPIRE")
        .arg(k.asset(&d1))
        .arg(60_000)
        .query_async(&mut c)
        .await
        .unwrap();
    let _: i64 = redis::cmd("PERSIST")
        .arg(k.asset(&d2))
        .query_async(&mut c)
        .await
        .unwrap();

    let unsynced = Arc::new(WorkloadCache::new());
    unsynced.apply(&ns, "w1", "users", vec![], vec![]);
    unsynced.set_mock(
        &ns,
        "w1",
        MockSettings {
            mock: true,
            asset: Some(d1.clone()),
            ..MockSettings::default()
        },
    );
    let r_unsynced = Reconciler::new(
        store.clone(),
        unsynced,
        sink.clone(),
        reader.clone(),
        status_metrics.clone(),
        WINDOW,
    );
    r_unsynced.tick(now_ms()).await;

    let pttl_d1: i64 = redis::cmd("PTTL")
        .arg(k.asset(&d1))
        .query_async(&mut c)
        .await
        .unwrap();
    let pttl_d2: i64 = redis::cmd("PTTL")
        .arg(k.asset(&d2))
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(pttl_d1 > 0);
    assert_eq!(pttl_d2, -1);

    // Now with a synced cache pinning d1: d1 and :assets slide to the full TTL, d2 keeps its own.
    let synced = Arc::new(WorkloadCache::synced_with(&[(&ns, "w1", "users")]));
    synced.set_held(&ns, "w1", 1, None, None);
    synced.set_mock(
        &ns,
        "w1",
        MockSettings {
            mock: true,
            asset: Some(d1.clone()),
            ..MockSettings::default()
        },
    );
    let r_synced = Reconciler::new(store, synced.clone(), sink, reader, status_metrics, WINDOW);
    r_synced.tick(now_ms()).await;

    let pttl_d1: i64 = redis::cmd("PTTL")
        .arg(k.asset(&d1))
        .query_async(&mut c)
        .await
        .unwrap();
    let pttl_idx: i64 = redis::cmd("PTTL")
        .arg(&k.assets)
        .query_async(&mut c)
        .await
        .unwrap();
    let pttl_d2: i64 = redis::cmd("PTTL")
        .arg(k.asset(&d2))
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(pttl_d1 > 0 && pttl_d1 <= 3_600_000);
    assert!(pttl_idx > 0 && pttl_idx <= 3_600_000);
    assert!(pttl_d2 > 0 && pttl_d2 <= 3_600_000);

    // Second tick does not reset d2's existing TTL back up, and removes expired members from :assets.
    tokio::time::sleep(Duration::from_millis(30)).await;
    r_synced.tick(now_ms()).await;
    let pttl_d2_after: i64 = redis::cmd("PTTL")
        .arg(k.asset(&d2))
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(pttl_d2_after > 0 && pttl_d2_after <= pttl_d2);

    // Delete d2 key manually -> next tick prunes stale d2 member from :assets.
    let _: i64 = redis::cmd("DEL")
        .arg(k.asset(&d2))
        .query_async(&mut c)
        .await
        .unwrap();
    r_synced.tick(now_ms()).await;
    let score: Option<f64> = redis::cmd("ZSCORE")
        .arg(&k.assets)
        .arg(&d2)
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(score, None);

    // Unpinning d1 starts expiry on both d1 and :assets.
    synced.set_mock(
        &ns,
        "w1",
        MockSettings {
            mock: true,
            asset: None,
            ..MockSettings::default()
        },
    );
    r_synced.tick(now_ms()).await;
    let pttl_d1: i64 = redis::cmd("PTTL")
        .arg(k.asset(&d1))
        .query_async(&mut c)
        .await
        .unwrap();
    let pttl_idx: i64 = redis::cmd("PTTL")
        .arg(&k.assets)
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(pttl_d1 > 0 && pttl_d1 <= 3_600_000);
    assert!(pttl_idx > 0 && pttl_idx <= 3_600_000);
}

#[tokio::test]
async fn map_04_pinned_asset_slides_ttl_each_pass_and_expires_once_the_workload_is_gone() {
    use crate::store::{PinOutcome, sha256_hex};
    use crate::workloads::MockSettings;
    use mimic_core::discovery::egress::{EgressSet, FORMAT};

    let ns = unique("map04g");
    let mut metrics = Metrics::new("controller", "test");
    let store = Store::new(
        redis::Client::open(valkey_url().as_str()).expect("valid URL"),
        StoreConfig {
            ttl: Duration::from_secs(3600),
            limits: LIMITS,
            max_deployments: 50,
            max_assets: 8,
        },
        StoreMetrics::register(metrics.registry_mut()),
    );
    let mut report = Report::new(None);
    report.record_at(
        ScopeKey::Authority("api.test:80".to_string()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 80,
            method: "GET",
            path: "/a",
            status: 200,
            head_ms: 1,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation::default(),
        },
    );
    let bytes = EgressSet::project_as(&report, FORMAT)
        .to_json()
        .unwrap()
        .into_bytes();
    let digest = sha256_hex(&bytes);
    assert_eq!(
        store.pin_asset(&ns, "users", &digest, &bytes, 1000).await,
        Ok(PinOutcome::Created)
    );
    let k = crate::store::keys(&ns, "users").unwrap();
    let mut c = redis::Client::open(valkey_url().as_str())
        .expect("valid URL")
        .get_multiplexed_async_connection()
        .await
        .expect("Valkey connection");
    let reader_conn = c.clone();
    let pttl = |key: String| {
        let mut c = reader_conn.clone();
        async move {
            redis::cmd("PTTL")
                .arg(key)
                .query_async::<i64>(&mut c)
                .await
                .unwrap()
        }
    };

    let cache = Arc::new(WorkloadCache::synced_with(&[(&ns, "w1", "users")]));
    cache.set_held(&ns, "w1", 1, None, None);
    cache.set_mock(
        &ns,
        "w1",
        MockSettings {
            mock: true,
            asset: Some(digest.clone()),
            ..MockSettings::default()
        },
    );
    let reader = Arc::new(FakeReader::default());
    reader.answer(&ns, "users", Answer::Ready(0));
    let reconciler = Reconciler::new(
        store,
        cache.clone(),
        Arc::new(FakeSink::default()),
        reader,
        StatusMetrics::register(metrics.registry_mut()),
        WINDOW,
    );

    // Each pass moves the expiry out to the full TTL: a key that was about to expire slides back.
    let _: i64 = redis::cmd("PEXPIRE")
        .arg(k.asset(&digest))
        .arg(1_000)
        .query_async(&mut c)
        .await
        .unwrap();
    let _: i64 = redis::cmd("PEXPIRE")
        .arg(&k.assets)
        .arg(1_000)
        .query_async(&mut c)
        .await
        .unwrap();
    reconciler.tick(now_ms()).await;
    for key in [k.asset(&digest), k.assets.clone()] {
        let left = pttl(key).await;
        assert!(left > 3_000_000 && left <= 3_600_000, "{left}");
    }

    // The `MimicWorkload` goes away: no pass visits the deployment, the keys keep a finite TTL.
    cache.remove(&ns, "w1");
    reconciler.tick(now_ms()).await;
    for key in [k.asset(&digest), k.assets.clone()] {
        let left = pttl(key).await;
        assert!(left > 0 && left <= 3_600_000, "{left}");
    }
}

#[tokio::test]
async fn map_04_status_mock_reflects_availability_clears_when_unpinned_and_warns_conflict() {
    use crate::store::{PinOutcome, sha256_hex};
    use crate::workloads::MockSettings;
    use mimic_core::discovery::egress::{EgressSet, FORMAT};

    let ns = unique("map04s");
    let s = setup(&valkey_url(), &[(&ns, "w1", "users"), (&ns, "w2", "users")]);
    s.reconciler.cache.set_held(&ns, "w1", 1, None, None);
    s.reconciler.cache.set_held(&ns, "w2", 1, None, None);
    s.reader.answer(&ns, "users", Answer::Ready(0));

    let mut report = Report::new(None);
    report.record_at(
        ScopeKey::Authority("api.test:80".to_string()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 80,
            method: "GET",
            path: "/a",
            status: 200,
            head_ms: 1,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation::default(),
        },
    );
    let b1 = EgressSet::project_as(&report, FORMAT)
        .to_json()
        .unwrap()
        .into_bytes();
    let d1 = sha256_hex(&b1);
    let d2 = "b".repeat(64);
    assert_eq!(
        s.reconciler
            .store
            .pin_asset(&ns, "users", &d1, &b1, 1000)
            .await,
        Ok(PinOutcome::Created)
    );

    let (capture, _guard) = crate::webhook::tests::capture_logs();
    s.reconciler.cache.set_mock(
        &ns,
        "w1",
        MockSettings {
            mock: true,
            asset: Some(d1.clone()),
            ..MockSettings::default()
        },
    );
    s.reconciler.cache.set_mock(
        &ns,
        "w2",
        MockSettings {
            mock: true,
            asset: Some(d2.clone()),
            ..MockSettings::default()
        },
    );

    let now = now_ms();
    s.reconciler.tick(now).await;
    deliver(&s, &ns, "w1", 1);
    deliver(&s, &ns, "w2", 1);

    let mocks = s.sink.mock_statuses();
    assert_eq!(
        mocks.last().unwrap().2,
        Some(json!({ "asset": d1, "assetAvailable": true }))
    );
    // One WARN per streak: later passes with the same conflict write none.
    s.reconciler.tick(now + 500).await;
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert_eq!(raw.matches("mock asset conflict").count(), 1);

    // Resolve conflict and delete d1 from Valkey -> assetAvailable flips false.
    s.reconciler
        .cache
        .set_mock(&ns, "w2", MockSettings::default());
    let k = crate::store::keys(&ns, "users").unwrap();
    let mut c = redis::Client::open(valkey_url().as_str())
        .expect("valid URL")
        .get_multiplexed_async_connection()
        .await
        .expect("Valkey connection");
    let _: i64 = redis::cmd("DEL")
        .arg(k.asset(&d1))
        .query_async(&mut c)
        .await
        .unwrap();
    s.reconciler.tick(now + 1000).await;
    deliver(&s, &ns, "w1", 1);
    let mocks = s.sink.mock_statuses();
    assert_eq!(
        mocks.last().unwrap().2,
        Some(json!({ "asset": d1, "assetAvailable": false }))
    );
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert_eq!(raw.matches("mock asset conflict").count(), 1);

    // A new conflict starts a new streak and logs again.
    s.reconciler.cache.set_mock(
        &ns,
        "w2",
        MockSettings {
            mock: true,
            asset: Some(d2.clone()),
            ..MockSettings::default()
        },
    );
    s.reconciler.tick(now + 1500).await;
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert_eq!(raw.matches("mock asset conflict").count(), 2);
    s.reconciler
        .cache
        .set_mock(&ns, "w2", MockSettings::default());

    // Unpinning passes None so SSA clears status.mock.
    s.reconciler.cache.set_mock(
        &ns,
        "w1",
        MockSettings {
            mock: true,
            asset: None,
            ..MockSettings::default()
        },
    );
    s.reconciler.tick(now + 2000).await;
    let mocks = s.sink.mock_statuses();
    assert_eq!(mocks.last().unwrap().2, None);
}

#[tokio::test]
async fn aim_04_sources_keep_a_finite_ttl_once_the_workload_is_gone() {
    use crate::store::{PinOutcome, sha256_hex};
    use crate::workloads::MockSettings;
    use mimic_core::asset::Source;
    use mimic_core::discovery::egress::{EgressSet, FORMAT};

    let ns = unique("aim04g");
    let mut metrics = Metrics::new("controller", "test");
    let store = Store::new(
        redis::Client::open(valkey_url().as_str()).expect("valid URL"),
        StoreConfig {
            ttl: Duration::from_secs(3600),
            limits: LIMITS,
            max_deployments: 50,
            max_assets: 8,
        },
        StoreMetrics::register(metrics.registry_mut()),
    );
    let mut report = Report::new(None);
    report.record_at(
        ScopeKey::Authority("api.test:80".to_string()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 80,
            method: "GET",
            path: "/a",
            status: 200,
            head_ms: 1,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation::default(),
        },
    );
    let bytes = EgressSet::project_as(&report, FORMAT)
        .to_json()
        .unwrap()
        .into_bytes();
    let digest = sha256_hex(&bytes);
    let source = Source {
        deployment: "users".to_string(),
        environment: None,
        namespace: "prod".to_string(),
        pinned_at: "2026-12-09T10:00:00.000Z".to_string(),
    };
    assert_eq!(
        store
            .import_asset(&ns, "users", &digest, &bytes, 1000, &source)
            .await,
        Ok(PinOutcome::Created)
    );
    let k = crate::store::keys(&ns, "users").unwrap();
    let mut c = redis::Client::open(valkey_url().as_str())
        .expect("valid URL")
        .get_multiplexed_async_connection()
        .await
        .expect("Valkey connection");

    let cache = Arc::new(WorkloadCache::synced_with(&[(&ns, "w1", "users")]));
    cache.set_held(&ns, "w1", 1, None, None);
    cache.set_mock(
        &ns,
        "w1",
        MockSettings {
            mock: true,
            asset: Some(digest.clone()),
            ..MockSettings::default()
        },
    );
    let reader = Arc::new(FakeReader::default());
    reader.answer(&ns, "users", Answer::Ready(0));
    let reconciler = Reconciler::new(
        store,
        cache.clone(),
        Arc::new(FakeSink::default()),
        reader,
        StatusMetrics::register(metrics.registry_mut()),
        WINDOW,
    );

    // A pass slides the sources out to the full TTL, as it does `:assets`.
    let _: i64 = redis::cmd("PEXPIRE")
        .arg(&k.asset_sources)
        .arg(1_000)
        .query_async(&mut c)
        .await
        .unwrap();
    reconciler.tick(now_ms()).await;
    let left: i64 = redis::cmd("PTTL")
        .arg(&k.asset_sources)
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(left > 3_000_000 && left <= 3_600_000, "{left}");

    // The `MimicWorkload` goes away: no pass visits the deployment, the sources keep a finite TTL.
    cache.remove(&ns, "w1");
    reconciler.tick(now_ms()).await;
    let left: i64 = redis::cmd("PTTL")
        .arg(&k.asset_sources)
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(left > 0 && left <= 3_600_000, "{left}");
}

#[tokio::test]
async fn vm_17_status_counts_vm_instances_separately_and_omits_fields_without_spec_vm() {
    let ns = unique("shop");
    let s = setup(
        &valkey_url(),
        &[(&ns, "pay-w", "pay"), (&ns, "cart-w", "cart")],
    );
    s.reconciler
        .cache
        .set_vm(&ns, "pay-w", Some("vm-pay".into()));
    s.reconciler.cache.set_held(&ns, "pay-w", 1, None, None);
    s.reconciler.cache.set_held(&ns, "cart-w", 1, None, None);
    s.reader.answer(&ns, "pay", Answer::Ready(2));
    s.reader.answer(&ns, "cart", Answer::Ready(1));

    let now = now_ms();
    let k_pay = crate::store::keys(&ns, "pay").unwrap();
    let k_cart = crate::store::keys(&ns, "cart").unwrap();
    let mut conn = redis::Client::open(valkey_url().as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    // 2 pods + 1 VM instance (`vm:vm-1`) pulled the effective mode (`none`).
    let _: () = redis::cmd("HSET")
        .arg(&k_pay.pulls)
        .arg("pay-a")
        .arg(format!("none {now}"))
        .arg("pay-b")
        .arg(format!("none {now}"))
        .arg("vm:vm-1")
        .arg(format!("none {now}"))
        .query_async(&mut conn)
        .await
        .unwrap();
    // Non-VM workload `cart`: 1 pod pulled `none`.
    let _: () = redis::cmd("HSET")
        .arg(&k_cart.pulls)
        .arg("cart-a")
        .arg(format!("none {now}"))
        .query_async(&mut conn)
        .await
        .unwrap();

    // 1. 2 ready replicas, 2 pods, 1 instance -> ModeApplied True.
    s.reconciler.tick(now).await;
    let pay_mode = s
        .sink
        .modes()
        .into_iter()
        .find(|(_, w, _)| w == "pay-w")
        .unwrap()
        .2;
    assert_eq!(pay_mode["pods"], 2);
    assert_eq!(pay_mode["otherPods"], 0);
    assert_eq!(pay_mode["instances"], 1);
    assert_eq!(pay_mode["otherInstances"], 0);
    assert_eq!(pay_mode["readyReplicas"], 2);
    let pay_cond = s
        .sink
        .applied()
        .into_iter()
        .find(|(_, w, _)| w == "pay-w")
        .unwrap()
        .2
        .condition;
    assert_eq!(pay_cond.status, mimic_core::mock::ConditionStatus::True);
    assert_eq!(pay_cond.reason, "PodsFollowing");
    let cart_mode = s
        .sink
        .modes()
        .into_iter()
        .find(|(_, w, _)| w == "cart-w")
        .unwrap()
        .2;
    assert!(cart_mode.get("instances").is_none(), "{cart_mode}");
    assert!(cart_mode.get("otherInstances").is_none(), "{cart_mode}");
    assert_eq!(s.reconciler.metrics.without_sidecar.get(), 0);

    // 2. 3 ready replicas -> PodsWithoutSidecar and mimic_status_pods_without_sidecar == 1.
    s.sink.calls.lock().unwrap().clear();
    s.sink.modes.lock().unwrap().clear();
    s.sink.applied.lock().unwrap().clear();
    s.reader.answer(&ns, "pay", Answer::Ready(3));
    s.reconciler.tick(now).await;
    let pay_cond = s
        .sink
        .applied()
        .into_iter()
        .find(|(_, w, _)| w == "pay-w")
        .unwrap()
        .2
        .condition;
    assert_eq!(pay_cond.status, mimic_core::mock::ConditionStatus::False);
    assert_eq!(pay_cond.reason, "PodsWithoutSidecar");
    assert_eq!(s.reconciler.metrics.without_sidecar.get(), 1);

    // 3. vm-1 last pulled another mode -> otherInstances 1 and InstancesNotFollowing.
    s.sink.calls.lock().unwrap().clear();
    s.sink.modes.lock().unwrap().clear();
    s.sink.applied.lock().unwrap().clear();
    s.reader.answer(&ns, "pay", Answer::Ready(2));
    let _: () = redis::cmd("HSET")
        .arg(&k_pay.pulls)
        .arg("vm:vm-1")
        .arg(format!("discovery {now}"))
        .query_async(&mut conn)
        .await
        .unwrap();
    s.reconciler.tick(now).await;
    let pay_mode = s
        .sink
        .modes()
        .into_iter()
        .find(|(_, w, _)| w == "pay-w")
        .unwrap()
        .2;
    assert_eq!(pay_mode["instances"], 0);
    assert_eq!(pay_mode["otherInstances"], 1);
    let pay_cond = s
        .sink
        .applied()
        .into_iter()
        .find(|(_, w, _)| w == "pay-w")
        .unwrap()
        .2
        .condition;
    assert_eq!(pay_cond.status, mimic_core::mock::ConditionStatus::False);
    assert_eq!(pay_cond.reason, "InstancesNotFollowing");
}

#[tokio::test]
async fn mwc_05_status_pass_writes_coverage_and_flags_fail_open_pod() {
    struct FakePods {
        synced: bool,
        pods: Vec<mimic_core::mock::ExpectedPod>,
    }

    impl PodCoverageSource for FakePods {
        fn expected_pods(
            &self,
            _namespace: &str,
            deployment: &str,
        ) -> (bool, Vec<mimic_core::mock::ExpectedPod>) {
            if deployment == "pay" {
                (self.synced, self.pods.clone())
            } else {
                (self.synced, Vec::new())
            }
        }
    }

    let url = valkey_url();
    let ns = unique("mwc05");
    let mut s = setup(&url, &[(&ns, "pay-w", "pay")]);
    s.reconciler.cache.set_held(&ns, "pay-w", 1, None, None);
    s.reconciler.pods = Some(Arc::new(FakePods {
        synced: true,
        pods: vec![
            mimic_core::mock::ExpectedPod {
                name: "pay-0".into(),
                uid: "uid-0".into(),
                injected: true,
            },
            mimic_core::mock::ExpectedPod {
                name: "pay-1".into(),
                uid: "uid-1-new".into(),
                injected: false,
            },
        ],
    }));
    let now = now_ms();
    let k_pay = crate::store::keys(&ns, "pay").unwrap();
    let mut conn = redis::Client::open(url.as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let _: () = redis::cmd("HSET")
        .arg(&k_pay.pulls)
        .arg("pay-0")
        .arg(format!("none {now} uid-0"))
        .arg("pay-1")
        .arg(format!("none {now} uid-1-old"))
        .query_async(&mut conn)
        .await
        .unwrap();
    s.reader.answer(&ns, "pay", Answer::Ready(2));
    s.reconciler.tick(now).await;

    let pay_mode = s
        .sink
        .modes()
        .into_iter()
        .find(|(_, w, _)| w == "pay-w")
        .expect("pay-w status applied")
        .2;
    assert_eq!(
        pay_mode["coverage"]["state"], "partial",
        "coverage state should be partial when one pod is fail-open"
    );
    assert_eq!(pay_mode["coverage"]["expected"], 2, "expected should be 2");
    assert_eq!(pay_mode["coverage"]["injected"], 1, "injected should be 1");
    assert_eq!(pay_mode["coverage"]["active"], 1, "active should be 1");
    assert_eq!(
        pay_mode["coverage"]["uninjected"], 1,
        "uninjected should be 1"
    );
    assert_eq!(
        pay_mode["coverage"]["otherMode"], 0,
        "otherMode should be 0"
    );
    assert_eq!(pay_mode["coverage"]["stale"], 1, "stale should be 1");

    let pay_cond = s
        .sink
        .applied()
        .into_iter()
        .find(|(_, w, _)| w == "pay-w")
        .expect("pay-w condition applied")
        .2
        .condition;
    assert_eq!(
        pay_cond.status,
        mimic_core::mock::ConditionStatus::False,
        "ModeApplied must be False when a pod is uninjected despite 2 fresh pulls"
    );
    assert_eq!(
        pay_cond.reason, "PodsWithoutSidecar",
        "ModeApplied reason must be PodsWithoutSidecar"
    );
    assert_eq!(
        s.reconciler.metrics.without_sidecar.get(),
        1,
        "without_sidecar gauge must reflect uninjected pod count"
    );
}
