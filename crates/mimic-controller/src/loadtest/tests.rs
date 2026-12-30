//! F11 step 7: the reconciler (LDT-07, LDT-09, LDT-10, the status part of LDT-14, the signing
//! part of LDT-20). The tests need the Valkey of `MIMIC_TEST_VALKEY_URL`; those that count the
//! runs or the reserved bytes of the whole cluster use a database of their own.

use std::time::{Duration, SystemTime};

use mimic_core::discovery::observed::Observation;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Direction, Exchange, Limits as ReportLimits, Report};
use mimic_core::load::job::job_name;
use mimic_core::load::summary::{EndpointRow, MimicError, PodResults, Stats, Summary};
use mimic_core::load::ticket;
use mimic_core::mesh::reason::Reason;
use mimic_runtime::metrics::Metrics;
use p256::ecdsa::signature::Verifier;
use p256::pkcs8::DecodePublicKey;
use serde_json::{Value, json};

use std::sync::atomic::Ordering;

use super::*;
use crate::store::load::{MAX_SUMMARY, StoredPost};
use crate::store::{Push, StoreConfig, StoreMetrics};
use crate::tls_ca::{Seed, derive_root};
use crate::workloads::MockSettings;

const LIMITS: ReportLimits = ReportLimits {
    max_literals: 32,
    max_endpoints: 256,
    max_authorities: 64,
    sample_budget: 1 << 20,
};

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    rand::fill(&mut bytes[..]);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", hex(6))
}

fn valkey(db: Option<u8>) -> redis::Client {
    let url = std::env::var("MIMIC_TEST_VALKEY_URL")
        .unwrap_or_else(|_| panic!("MIMIC_TEST_VALKEY_URL is not set: start a Valkey >= 9.0"));
    let url = match db {
        Some(db) => format!("{}/{db}", url.trim_end_matches('/')),
        None => url,
    };
    redis::Client::open(url).expect("a valid URL")
}

/// A cluster that remembers what it was asked.
#[derive(Default)]
struct FakeCluster {
    objects: Mutex<BTreeMap<(String, &'static str, String), Value>>,
    deleted: Mutex<Vec<(String, &'static str, String)>>,
    statuses: Mutex<BTreeMap<(String, String), Value>>,
    states: Mutex<BTreeMap<String, JobState>>,
    fail_create: std::sync::atomic::AtomicBool,
    /// A post that lands while `job_state` is being answered: after the pass read the pods'
    /// results and before it judges the Job.
    late_post: Mutex<Option<(Arc<Store>, Test, StoredPost)>>,
    /// An event that lands while `job_state` is being answered (the mode watch, for one).
    late_event: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

fn kind_of(kind: Kind) -> &'static str {
    match kind {
        Kind::Job => "Job",
        Kind::NetworkPolicy => "NetworkPolicy",
    }
}

impl Cluster for FakeCluster {
    fn create<'a>(&'a self, ns: &'a str, kind: Kind, object: &'a Value) -> ClusterFuture<'a, bool> {
        Box::pin(async move {
            if self.fail_create.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("refused".to_string());
            }
            let name = object["metadata"]["name"].as_str().unwrap_or_default();
            let key = (ns.to_string(), kind_of(kind), name.to_string());
            let mut objects = self.objects.lock().unwrap();
            Ok(objects.insert(key, object.clone()).is_none())
        })
    }

    fn delete<'a>(&'a self, ns: &'a str, kind: Kind, name: &'a str) -> ClusterFuture<'a, ()> {
        Box::pin(async move {
            let key = (ns.to_string(), kind_of(kind), name.to_string());
            self.objects.lock().unwrap().remove(&key);
            self.deleted.lock().unwrap().push(key);
            Ok(())
        })
    }

    fn job_state<'a>(&'a self, _ns: &'a str, name: &'a str) -> ClusterFuture<'a, JobState> {
        Box::pin(async move {
            let event = self.late_event.lock().unwrap().take();
            if let Some(event) = event {
                event();
            }
            let late = self.late_post.lock().unwrap().take();
            if let Some((store, test, post)) = late {
                let (ns, dep, uid) = (&test.namespace, &test.deployment, &test.uid);
                store.load_post(ns, dep, uid, "0", &post).await.unwrap();
            }
            Ok(*self
                .states
                .lock()
                .unwrap()
                .get(name)
                .unwrap_or(&JobState::Running))
        })
    }

    fn apply_status<'a>(
        &'a self,
        ns: &'a str,
        name: &'a str,
        status: &'a Value,
    ) -> ClusterFuture<'a, ()> {
        Box::pin(async move {
            self.statuses
                .lock()
                .unwrap()
                .insert((ns.to_string(), name.to_string()), status.clone());
            Ok(())
        })
    }
}

impl FakeCluster {
    fn jobs(&self) -> Vec<String> {
        self.of("Job")
    }

    fn of(&self, kind: &str) -> Vec<String> {
        let objects = self.objects.lock().unwrap();
        objects
            .keys()
            .filter(|k| k.1 == kind)
            .map(|k| k.2.clone())
            .collect()
    }

    fn status(&self, ns: &str, name: &str) -> Value {
        self.statuses
            .lock()
            .unwrap()
            .get(&(ns.to_string(), name.to_string()))
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn was_deleted(&self, kind: &str, name: &str) -> bool {
        self.deleted
            .lock()
            .unwrap()
            .iter()
            .any(|d| d.1 == kind && d.2 == name)
    }
}

struct Fx {
    rec: Reconciler,
    cluster: Arc<FakeCluster>,
    metrics: Metrics,
}

fn config() -> Config {
    Config {
        max_runs: 1000,
        max_namespace_runs: 1000,
        max_pending: 16,
        store_budget: 1 << 40,
        limits: Limits {
            max_concurrency: 256,
            max_rate: 2000,
            max_duration_ms: 1_800_000,
            pod_concurrency: 128,
        },
        max_endpoints: 64,
        max_plan: 8 << 20,
        start_timeout: Duration::from_secs(300),
        resources: json!({"limits": {"memory": "256Mi"}}),
        image: "mimic@sha256:00".to_string(),
        controller_url: "https://mimic.mimic-system.svc:8444".to_string(),
        controller_namespace: "mimic-system".to_string(),
        controller_port: 8444,
        network: Some(Network {
            controller_labels: BTreeMap::from([("app".to_string(), "mimic".to_string())]),
            dns_namespace: "kube-system".to_string(),
            dns_labels: BTreeMap::from([("k8s-app".to_string(), "kube-dns".to_string())]),
            metrics_from: vec![],
        }),
        status_interval: Duration::from_secs(30),
        pod_window: Duration::from_secs(300),
    }
}

/// A reconciler on the Valkey database `db` (flushed when given), with its own fake cluster.
async fn fx(db: Option<u8>, edit: impl FnOnce(&mut Config)) -> Fx {
    let client = valkey(db);
    if db.is_some() {
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        redis::cmd("FLUSHDB")
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
    }
    fx_on(client, edit)
}

/// A second replica on the same Valkey and the same cluster.
fn fx_on(client: redis::Client, edit: impl FnOnce(&mut Config)) -> Fx {
    let mut metrics = Metrics::new("controller", "test");
    let store = Store::new(
        client,
        StoreConfig {
            ttl: Duration::from_secs(3600),
            limits: LIMITS,
            max_deployments: 50,
            max_assets: 8,
        },
        StoreMetrics::register(metrics.registry_mut()),
    );
    let seed = Arc::new(SeedSlot::new());
    seed.set(Seed::generate(SystemTime::now()));
    let cert = Arc::new(CertSlot::new());
    cert.set_ca_pem(b"-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n");
    let cluster = Arc::new(FakeCluster::default());
    let tests = Arc::new(Tests::default());
    let mut config = config();
    edit(&mut config);
    let rec = Reconciler {
        config,
        store,
        workloads: Arc::new(WorkloadCache::synced_with(&[])),
        tests: tests.clone(),
        runs: Arc::new(RunIndex::default()),
        slices: Arc::new(SliceCache::default()),
        cluster: cluster.clone(),
        mirrors: None,
        seed,
        cert,
        metrics: LoadMetrics::register(metrics.registry_mut(), tests),
        state: Mutex::new(BTreeMap::new()),
    };
    Fx {
        rec,
        cluster,
        metrics,
    }
}

impl Fx {
    /// Another replica: same Valkey, same cluster, same objects.
    fn replica(&self, client: redis::Client) -> Fx {
        let mut other = fx_on(client, |c| *c = self.rec.config.clone());
        other.rec.cluster = self.cluster.clone();
        other.rec.tests = self.rec.tests.clone();
        other.rec.workloads = self.rec.workloads.clone();
        other.rec.slices = self.rec.slices.clone();
        other.rec.seed = self.rec.seed.clone();
        other
    }

    /// A deployment with a mock (or discovery) `MimicWorkload`, one ready pod, a stored report
    /// of one endpoint (`GET /a`) and a pull of that pod in the mode.
    async fn deployment(&self, ns: &str, dep: &str, mock: bool) {
        self.deployment_with(ns, dep, mock, false).await;
    }

    async fn deployment_with(&self, ns: &str, dep: &str, mock: bool, grpc: bool) {
        let name = format!("{dep}-w");
        self.rec.workloads.apply(ns, &name, dep, vec![], vec![]);
        self.rec.workloads.set_mock(
            ns,
            &name,
            MockSettings {
                mock,
                ..MockSettings::default()
            },
        );
        let pod = format!("{dep}-5d9c8f7b6-bcdfg");
        let slice: k8s_openapi::api::discovery::v1::EndpointSlice = serde_json::from_value(json!({
            "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
            "metadata": {"name": format!("{dep}-s"), "namespace": ns},
            "addressType": "IPv4",
            "endpoints": [{"addresses": ["10.0.0.7"], "conditions": {"ready": true},
                           "targetRef": {"kind": "Pod", "name": pod}}],
        }))
        .unwrap();
        self.rec.slices.apply(slice);
        self.rec.slices.mark_synced();
        self.pull(ns, dep, &pod, if mock { "mock" } else { "discovery" })
            .await;
        self.report(ns, dep, grpc).await;
    }

    async fn pull(&self, ns: &str, dep: &str, pod: &str, mode: &str) {
        let mut conn = self.conn().await;
        redis::cmd("HSET")
            .arg(format!("mimic:v1:{{{ns}/{dep}}}:pulls"))
            .arg(pod)
            .arg(format!("{mode} {}", now_ms()))
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
    }

    async fn conn(&self) -> redis::aio::MultiplexedConnection {
        self.rec.store.connection().await.unwrap()
    }

    async fn report(&self, ns: &str, dep: &str, grpc: bool) {
        let pod = format!("{dep}-5d9c8f7b6-bcdfg");
        let mut report = Report::new(Some(pod.clone()));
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
                grpc,
                grpc_schema: None,
                observation: Observation::default(),
            },
        );
        report.stamp(now_ms() / 86_400_000);
        let push = Push {
            pod,
            seq: None,
            json: report.to_json().unwrap(),
            is_final: false,
        };
        self.rec.store.push(ns, dep, push).await.expect("pushed");
    }

    /// A `MimicLoadTest` created at `created`.
    fn test(&self, ns: &str, name: &str, dep: &str, created: u64) -> Test {
        let test = Test {
            namespace: ns.to_string(),
            name: name.to_string(),
            uid: format!("{}-6a3f-4c58-9e11-2f7d3a8b4c60", hex(4)),
            deployment: dep.to_string(),
            created_ms: created,
            spec: TestSpec {
                concurrency: 10,
                rate: None,
                model: mimic_core::load::schedule::LoadModel::Closed,
                model_raw: None,
                max_consecutive_refusals: None,
                duration_ms: 60_000,
                ramp_up_ms: 0,
                timeout_ms: 10_000,
                include: None,
                exclude: BTreeSet::new(),
                credentials: vec![],
                secret_name: None,
                max_refusal_percent: None,
                max_error_percent: None,
                max_approximate_percent: None,
                max_fallback_percent: None,
                isolation: mimic_core::load::isolation::IsolationSpec::default(),
                isolation_mode_raw: None,
                allowed_passthrough_raw: Vec::new(),
            },
            stop: false,
            status: Value::Null,
        };
        self.rec.tests.apply(test.clone());
        test
    }

    /// The test as the cluster would hold it after the last status apply.
    fn settle(&self, test: &Test) -> Test {
        let mut test = self
            .rec
            .tests
            .list()
            .into_iter()
            .find(|t| t.name == test.name && t.namespace == test.namespace)
            .unwrap();
        test.status = self.cluster.status(&test.namespace, &test.name);
        self.rec.tests.apply(test.clone());
        test
    }

    /// One pass, then the cluster's status is what the next pass reads.
    async fn pass(&self, now: u64) {
        self.rec.tick(now).await;
        for test in self.rec.tests.list() {
            self.settle(&test);
        }
    }

    fn status(&self, test: &Test) -> Value {
        self.cluster.status(&test.namespace, &test.name)
    }

    fn phase(&self, test: &Test) -> (String, String) {
        let s = self.status(test);
        (
            s["phase"].as_str().unwrap_or("").to_string(),
            s["reason"].as_str().unwrap_or("").to_string(),
        )
    }

    fn edit(&self, test: &Test, change: impl FnOnce(&mut Test)) {
        let mut current = self
            .rec
            .tests
            .list()
            .into_iter()
            .find(|t| t.name == test.name && t.namespace == test.namespace)
            .unwrap();
        change(&mut current);
        self.rec.tests.apply(current);
    }

    async fn post(
        &self,
        test: &Test,
        index: u64,
        final_post: bool,
        reason: Option<&str>,
        requests: u64,
    ) {
        let mut stats = Stats::default();
        for _ in 0..requests {
            stats.response(200, 1500);
        }
        self.post_stats(test, index, final_post, reason, stats)
            .await;
    }

    /// The post of the pod `index` with these results for the plan's one endpoint.
    async fn post_stats(
        &self,
        test: &Test,
        index: u64,
        final_post: bool,
        reason: Option<&str>,
        stats: Stats,
    ) {
        let post = StoredPost {
            final_post,
            reason: reason.map(str::to_string),
            results: PodResults {
                endpoints: vec![stats],
            },
        };
        self.rec
            .store
            .load_post(
                &test.namespace,
                &test.deployment,
                &test.uid,
                &index.to_string(),
                &post,
            )
            .await
            .unwrap();
    }

    async fn active(&self, test: &Test) -> Option<bool> {
        self.rec
            .store
            .load_active(&test.namespace, &test.deployment, &test.uid)
            .await
            .unwrap()
    }
}

fn running_fixture_ns() -> String {
    unique("shop")
}

#[tokio::test]
async fn ldt_07_discovery_waits_then_not_mock_after_the_start_timeout() {
    let f = fx(None, |c| c.start_timeout = Duration::from_secs(5)).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", false).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    assert_eq!(f.phase(&test), ("Pending".into(), "WaitingForMock".into()));
    assert!(f.cluster.jobs().is_empty());
    f.pass(t0 + 6000).await;
    assert_eq!(f.phase(&test), ("Failed".into(), "NotMock".into()));
    assert!(f.cluster.jobs().is_empty());
    assert_eq!(f.active(&test).await, None);
}

#[tokio::test]
async fn ldt_07_a_deployment_without_a_target_waits_then_has_no_targets() {
    let f = fx(None, |c| c.start_timeout = Duration::from_secs(5)).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    f.rec.slices.replace(vec![]);
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    assert_eq!(
        f.phase(&test),
        ("Pending".into(), "WaitingForTargets".into())
    );
    f.pass(t0 + 6000).await;
    assert_eq!(f.phase(&test), ("Failed".into(), "NoTargets".into()));
}

#[tokio::test]
async fn ldt_07_mock_and_mock_pulls_create_the_job_and_the_run_is_running() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let mut test = f.test(&ns, "t1", "pay", t0);
    test.spec.concurrency = 200;
    f.rec.tests.apply(test.clone());
    f.pass(t0 + 1000).await;
    assert_eq!(f.phase(&test), ("Running".into(), "".into()));
    let name = job_name(&test.uid);
    assert_eq!(f.cluster.jobs(), std::slice::from_ref(&name));
    assert_eq!(f.cluster.of("NetworkPolicy"), std::slice::from_ref(&name));
    let job = f.cluster.objects.lock().unwrap()[&(ns.clone(), "Job", name)].clone();
    assert_eq!(job["spec"]["parallelism"], 2);
    assert_eq!(
        job["spec"]["template"]["spec"]["containers"][0]["image"],
        "mimic@sha256:00"
    );
    let status = f.status(&test);
    assert!(
        status["startTime"]
            .as_str()
            .is_some_and(|s| s.ends_with('Z'))
    );
    assert_eq!(status["targets"], 1);
    assert_eq!(f.active(&test).await, Some(false));
    // The load API knows the run.
    assert_eq!(
        f.rec.runs.get(&ns, "t1").map(|r| r.uid),
        Some(test.uid.clone())
    );
    // One start line, with the fields of the criterion and no ticket.
    f.pass(t0 + 2000).await;
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let started: Vec<Value> = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["message"] == "load test started" && v["namespace"] == ns.as_str())
        .collect();
    assert_eq!(started.len(), 1, "{raw}");
    assert_eq!(started[0]["concurrency"], 200);
    assert_eq!(started[0]["deployment"], "pay");
    assert_eq!(started[0]["uid"], test.uid.as_str());
    assert!(!raw.contains("v1."), "{raw}");
}

#[tokio::test]
async fn ldt_20_the_ticket_is_signed_by_the_current_root_of_the_deployment() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let first = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    let stored = f
        .rec
        .store
        .load_run(&ns, "pay", &first.uid)
        .await
        .unwrap()
        .unwrap();
    let parsed = ticket::parse(&stored.ticket).expect("a ticket");
    assert_eq!(parsed.payload.namespace, ns);
    assert_eq!(parsed.payload.deployment, "pay");
    assert_eq!(parsed.payload.uid, first.uid);
    // exp: the run's deadline in seconds (duration + start timeout + 60 s after the start).
    assert!(parsed.payload.exp * 1000 >= t0 + 60_000 + 300_000 + 60_000);
    let verifies = |seed: &Seed, parsed: &ticket::Parsed| {
        let root = derive_root(seed, &ns, "pay").unwrap();
        let key = p256::ecdsa::VerifyingKey::from_public_key_der(&root.public_key_der()).unwrap();
        let signature = p256::ecdsa::Signature::from_slice(&parsed.signature).unwrap();
        key.verify(&parsed.signed, &signature).is_ok()
    };
    let seed = f.rec.seed.get().unwrap();
    assert!(verifies(&seed, &parsed));
    // After a CA rotation the next run is signed by the new root, not the old one.
    let rotated = Seed::generate(SystemTime::now());
    f.rec.seed.set(rotated);
    let second = f.test(&ns, "t2", "other", t0);
    f.deployment(&ns, "other", true).await;
    f.pass(t0 + 2000).await;
    let stored = f
        .rec
        .store
        .load_run(&ns, "other", &second.uid)
        .await
        .unwrap()
        .unwrap();
    let parsed = ticket::parse(&stored.ticket).expect("a ticket");
    let current = f.rec.seed.get().unwrap();
    let root = derive_root(&current, &ns, "other").unwrap();
    let key = p256::ecdsa::VerifyingKey::from_public_key_der(&root.public_key_der()).unwrap();
    let signature = p256::ecdsa::Signature::from_slice(&parsed.signature).unwrap();
    assert!(key.verify(&parsed.signed, &signature).is_ok());
    let old = derive_root(&seed, &ns, "other").unwrap();
    let old = p256::ecdsa::VerifyingKey::from_public_key_der(&old.public_key_der()).unwrap();
    assert!(old.verify(&parsed.signed, &signature).is_err());
}

#[tokio::test]
async fn ldt_07_a_second_run_on_the_deployment_is_busy_and_a_third_in_the_namespace_too() {
    let f = fx(None, |c| c.max_namespace_runs = 2).await;
    let ns = running_fixture_ns();
    for dep in ["d1", "d2", "d3"] {
        f.deployment(&ns, dep, true).await;
    }
    let t0 = now_ms();
    let a = f.test(&ns, "a", "d1", t0);
    let b = f.test(&ns, "b", "d1", t0 + 1);
    let c = f.test(&ns, "c", "d2", t0 + 2);
    let d = f.test(&ns, "d", "d3", t0 + 3);
    f.pass(t0 + 1000).await;
    assert_eq!(f.phase(&a), ("Running".into(), "".into()));
    assert_eq!(f.phase(&b).0, "Failed");
    assert_eq!(f.phase(&b).1, "Busy");
    assert_eq!(f.phase(&c), ("Running".into(), "".into()));
    assert_eq!(f.phase(&d), ("Failed".into(), "NamespaceBusy".into()));
    assert_eq!(f.cluster.jobs().len(), 2);
}

#[tokio::test]
async fn ldt_07_past_max_runs_the_run_is_cluster_busy() {
    let f = fx(Some(6), |c| c.max_runs = 1).await;
    let (ns1, ns2) = (running_fixture_ns(), running_fixture_ns());
    f.deployment(&ns1, "pay", true).await;
    f.deployment(&ns2, "pay", true).await;
    let t0 = now_ms();
    let a = f.test(&ns1, "a", "pay", t0);
    let b = f.test(&ns2, "b", "pay", t0 + 1);
    f.pass(t0 + 1000).await;
    assert_eq!(f.phase(&a).0, "Running");
    assert_eq!(f.phase(&b), ("Failed".into(), "ClusterBusy".into()));
}

#[tokio::test]
async fn ldt_07_the_store_budget_refuses_a_run_that_does_not_fit_until_the_first_ended() {
    // One plan of a few hundred bytes reserves plan + 256 KiB + 192 KiB: 700 KiB holds one.
    let f = fx(Some(7), |c| c.store_budget = 700 << 10).await;
    let (ns1, ns2) = (running_fixture_ns(), running_fixture_ns());
    f.deployment(&ns1, "pay", true).await;
    f.deployment(&ns2, "pay", true).await;
    let t0 = now_ms();
    let a = f.test(&ns1, "a", "pay", t0);
    let b = f.test(&ns2, "b", "pay", t0 + 1);
    f.pass(t0 + 1000).await;
    assert_eq!(f.phase(&a).0, "Running");
    assert_eq!(f.phase(&b), ("Failed".into(), "StoreFull".into()));
    // Once the first ended the same request is admitted.
    f.edit(&a, |t| t.stop = true);
    f.pass(t0 + 2000).await;
    assert_eq!(f.phase(&a), ("Aborted".into(), "Stopped".into()));
    let c = f.test(&ns2, "c", "pay", t0 + 3);
    f.pass(t0 + 3000).await;
    assert_eq!(f.phase(&c).0, "Running");
}

#[tokio::test]
async fn ldt_07_the_third_pending_run_of_a_namespace_fails_and_the_first_two_wait() {
    let f = fx(None, |c| c.max_pending = 2).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", false).await;
    let t0 = now_ms();
    let a = f.test(&ns, "a", "pay", t0);
    let b = f.test(&ns, "b", "pay", t0 + 1);
    let c = f.test(&ns, "c", "pay", t0 + 2);
    f.pass(t0 + 1000).await;
    assert_eq!(f.phase(&a).0, "Pending");
    assert_eq!(f.phase(&b).0, "Pending");
    assert_eq!(f.phase(&c), ("Failed".into(), "TooManyPending".into()));
}

#[tokio::test]
async fn ldt_07_two_replicas_create_one_job_per_run_and_admit_at_most_max_runs() {
    let f = fx(Some(8), |c| c.max_runs = 2).await;
    let g = f.replica(valkey(Some(8)));
    let nss: Vec<String> = (0..4).map(|_| running_fixture_ns()).collect();
    let t0 = now_ms();
    let mut tests = Vec::new();
    for (i, ns) in nss.iter().enumerate() {
        f.deployment(ns, "pay", true).await;
        tests.push(f.test(ns, "t", "pay", t0 + i as u64));
    }
    tokio::join!(f.rec.tick(t0 + 1000), g.rec.tick(t0 + 1000));
    let jobs = f.cluster.jobs();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    let running = nss
        .iter()
        .filter(|ns| f.cluster.status(ns, "t")["phase"] == "Running")
        .count();
    let busy = nss
        .iter()
        .filter(|ns| f.cluster.status(ns, "t")["reason"] == "ClusterBusy")
        .count();
    assert_eq!((running, busy), (2, 2));
}

#[tokio::test]
async fn ldt_07_invalid_values_no_report_no_endpoints_and_disabled_fail_with_their_reason() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let mut big = f.test(&ns, "big", "pay", t0);
    big.spec.concurrency = 257;
    f.rec.tests.apply(big.clone());
    // No stored report.
    f.rec.workloads.apply(&ns, "w2", "bare", vec![], vec![]);
    f.rec.workloads.set_mock(
        &ns,
        "w2",
        MockSettings {
            mock: true,
            ..MockSettings::default()
        },
    );
    f.pull(&ns, "bare", "bare-5d9c8f7b6-bcdfg", "mock").await;
    let slice: k8s_openapi::api::discovery::v1::EndpointSlice = serde_json::from_value(json!({
        "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
        "metadata": {"name": "bare-s", "namespace": ns}, "addressType": "IPv4",
        "endpoints": [{"addresses": ["10.0.0.8"], "conditions": {"ready": true},
                       "targetRef": {"kind": "Pod", "name": "bare-5d9c8f7b6-bcdfg"}}],
    }))
    .unwrap();
    f.rec.slices.apply(slice);
    let bare = f.test(&ns, "bare", "bare", t0 + 1);
    // Only a gRPC endpoint.
    f.deployment_with(&ns, "rpc", true, true).await;
    let rpc = f.test(&ns, "rpc", "rpc", t0 + 2);
    f.pass(t0 + 1000).await;
    let invalid = f.status(&big);
    assert_eq!(
        (invalid["phase"].as_str(), invalid["reason"].as_str()),
        (Some("Failed"), Some("Invalid"))
    );
    assert!(
        invalid["message"]
            .as_str()
            .unwrap()
            .contains("spec.concurrency")
    );
    assert_eq!(f.phase(&bare), ("Failed".into(), "NoReport".into()));
    assert_eq!(f.phase(&rpc), ("Failed".into(), "NoEndpoints".into()));
    assert_eq!(f.status(&rpc)["skipped"], json!({"grpc": 1}));
    assert_eq!(
        f.status(&rpc)["coverage"],
        json!({
            "totalExchanges": 1,
            "coveredExchanges": 0,
            "skippedExchanges": 1,
            "coveragePermille": 0,
            "coveragePercent": 0.0,
            "skippedByReason": {"grpc": 1},
        })
    );
    assert!(f.cluster.jobs().is_empty());

    let off = fx(None, |c| c.max_runs = 0).await;
    off.deployment(&ns, "pay", true).await;
    let t = off.test(&ns, "t", "pay", t0);
    off.pass(t0 + 1000).await;
    assert_eq!(off.phase(&t), ("Failed".into(), "Disabled".into()));
}

#[tokio::test]
async fn ldt_09_posts_of_two_pods_merge_into_the_status_and_the_run_completes() {
    let f = fx(None, |c| c.status_interval = Duration::from_secs(1)).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let mut test = f.test(&ns, "t1", "pay", t0);
    test.spec.concurrency = 200;
    f.rec.tests.apply(test.clone());
    f.pass(t0 + 1000).await;
    assert_eq!(f.phase(&test).0, "Running");
    f.post(&test, 0, false, None, 5).await;
    f.post(&test, 1, false, None, 7).await;
    f.pass(t0 + 10_000).await;
    let status = f.status(&test);
    assert_eq!(status["phase"], "Running");
    assert_eq!(status["pods"], 2);
    assert_eq!(status["results"]["total"]["requests"], 12);
    assert_eq!(status["results"]["endpoints"][0]["template"], "/a");
    // The same posts again change nothing.
    f.post(&test, 0, false, None, 5).await;
    f.pass(t0 + 12_000).await;
    assert_eq!(f.status(&test)["results"]["total"]["requests"], 12);
    // Both final: Completed, with the merged results.
    f.post(&test, 0, true, Some("Completed"), 5).await;
    f.post(&test, 1, true, Some("Completed"), 7).await;
    f.pass(t0 + 14_000).await;
    let status = f.status(&test);
    assert_eq!(
        (status["phase"].as_str(), status["reason"].as_str()),
        (Some("Succeeded"), Some("Completed"))
    );
    assert_eq!(status["results"]["total"]["requests"], 12);
    assert!(status["endTime"].as_str().is_some());
    // The stored run keeps the summary only; the slot and the reservation are gone.
    let mut conn = f.conn().await;
    let key = format!("mimic:v1:{{{ns}/pay}}:load:{}", test.uid);
    let mut fields: Vec<String> = redis::cmd("HKEYS")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .unwrap();
    fields.sort();
    assert_eq!(
        fields,
        [
            "end", "phase", "pods", "reason", "spec", "start", "stop", "summary"
        ]
    );
    let member = format!("{ns}/pay/{}", test.uid);
    let reserved: Option<String> = redis::cmd("HGET")
        .arg("mimic:v1:loads:reserved")
        .arg(&member)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(reserved, None);
    let late = StoredPost {
        final_post: false,
        reason: None,
        results: PodResults::default(),
    };
    assert_eq!(
        f.rec
            .store
            .load_post(&ns, "pay", &test.uid, "0", &late)
            .await
            .unwrap(),
        None
    );
    // One end line and one count.
    assert!(
        f.metrics
            .encode()
            .contains("load_runs_total{phase=\"Succeeded\",reason=\"Completed\"} 1")
    );
}

#[tokio::test]
async fn adm_60_posts_with_mimic_errors_merge_into_the_status_and_the_stored_summary() {
    let f = fx(None, |c| c.status_interval = Duration::from_secs(1)).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let mut test = f.test(&ns, "t1", "pay", t0);
    test.spec.concurrency = 200;
    f.rec.tests.apply(test.clone());
    f.pass(t0 + 1000).await;
    let stats = |ok: u64, refusals: &[(Reason, u64)]| {
        let mut s = Stats::default();
        for _ in 0..ok {
            s.response(200, 1500);
        }
        for (reason, n) in refusals {
            for _ in 0..*n {
                s.refusal(MimicError::new(*reason).unwrap());
            }
        }
        s
    };
    let a = stats(5, &[(Reason::Overloaded, 3)]);
    let b = stats(7, &[(Reason::QueueTimeout, 2), (Reason::ConnectFailed, 1)]);
    f.post_stats(&test, 0, false, None, a.clone()).await;
    f.post_stats(&test, 1, false, None, b.clone()).await;
    f.pass(t0 + 10_000).await;
    let status = f.status(&test);
    let merged = json!({"connect-failed": 1, "overloaded": 3, "queue-timeout": 2});
    for row in [
        &status["results"]["total"],
        &status["results"]["endpoints"][0],
    ] {
        assert_eq!(
            (&row["requests"], &row["statuses"], &row["mimicErrors"]),
            (&json!(18), &json!({"2xx": 12}), &merged),
            "{row}"
        );
    }
    f.post_stats(&test, 0, true, Some("Completed"), a).await;
    f.post_stats(&test, 1, true, Some("Completed"), b).await;
    f.pass(t0 + 14_000).await;
    assert_eq!(f.status(&test)["phase"], "Succeeded");
    let mut conn = f.conn().await;
    let key = format!("mimic:v1:{{{ns}/pay}}:load:{}", test.uid);
    let stored: String = redis::cmd("HGET")
        .arg(&key)
        .arg("summary")
        .query_async(&mut conn)
        .await
        .unwrap();
    let row =
        r#""errors":{},"mimicErrors":{"connect-failed":1,"overloaded":3,"queue-timeout":2},"rps""#;
    assert_eq!(stored.matches(row).count(), 2, "{stored}");
}

#[tokio::test]
async fn ldt_21_finished_run_with_80_percent_refusals_fails_configured_1_percent_threshold() {
    let make_stats = || {
        let mut s = Stats::default();
        for _ in 0..2 {
            s.response(200, 1_500);
        }
        for _ in 0..8 {
            s.refusal(MimicError::new(Reason::Overloaded).unwrap());
        }
        s.missed(3);
        s
    };

    // With maxRefusalPercent=1, 80% refusals (8/10) must fail with ThresholdExceeded.
    let f = fx(None, |c| c.status_interval = Duration::from_secs(1)).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let mut test = f.test(&ns, "t-fail", "pay", t0);
    test.spec.max_refusal_percent = Some(1);
    f.rec.tests.apply(test.clone());
    f.pass(t0 + 1_000).await;
    f.post_stats(&test, 0, true, Some("Completed"), make_stats())
        .await;
    f.pass(t0 + 11_000).await;
    let status = f.status(&test);
    assert_eq!(
        (status["phase"].as_str(), status["reason"].as_str()),
        (Some("Failed"), Some("ThresholdExceeded")),
        "80% refusals with 1% threshold must fail with ThresholdExceeded: {status}"
    );
    assert_eq!(
        status["results"]["total"]["offered"], 13,
        "total offered must equal requests (10) + missed (3): {status}"
    );
    assert_eq!(
        status["results"]["total"]["useful2xx"], 2,
        "total useful2xx must equal 2: {status}"
    );
    assert_eq!(
        status["results"]["total"]["refusals"], 8,
        "total refusals must equal 8: {status}"
    );
    assert_eq!(
        status["results"]["total"]["timedResponses"], 2,
        "total timedResponses must equal 2: {status}"
    );
    assert!(
        status["message"]
            .as_str()
            .unwrap_or_default()
            .contains("maxRefusalPercent"),
        "failure message must name maxRefusalPercent: {status}"
    );

    // Without thresholds, the same traffic still finishes Succeeded/Completed.
    let f2 = fx(None, |c| c.status_interval = Duration::from_secs(1)).await;
    let ns2 = running_fixture_ns();
    f2.deployment(&ns2, "pay", true).await;
    let t1 = now_ms();
    let test2 = f2.test(&ns2, "t-ok", "pay", t1);
    f2.pass(t1 + 1_000).await;
    f2.post_stats(&test2, 0, true, Some("Completed"), make_stats())
        .await;
    f2.pass(t1 + 11_000).await;
    assert_eq!(
        f2.phase(&test2),
        ("Succeeded".into(), "Completed".into()),
        "absent thresholds must preserve Succeeded/Completed"
    );
}

#[tokio::test]
async fn ldt_21_invalid_threshold_above_100_fails_invalid() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let mut test = f.test(&ns, "t-bad", "pay", t0);
    test.spec.max_refusal_percent = Some(101);
    f.rec.tests.apply(test.clone());
    f.pass(t0 + 1_000).await;
    assert_eq!(
        f.phase(&test),
        ("Failed".into(), "Invalid".into()),
        "maxRefusalPercent above 100 must fail Invalid"
    );
}

#[tokio::test]
async fn ldt_09_a_final_post_with_a_reason_ends_the_run_as_that_reason() {
    for (reason, phase, ended) in [
        ("ModeLeft", "Aborted", "ModeLeft"),
        ("Unverified", "Aborted", "Unverified"),
        ("NoTargets", "Failed", "NoTargets"),
    ] {
        let f = fx(None, |_| {}).await;
        let ns = running_fixture_ns();
        f.deployment(&ns, "pay", true).await;
        let t0 = now_ms();
        let test = f.test(&ns, "t1", "pay", t0);
        f.pass(t0 + 1000).await;
        f.post(&test, 0, true, Some(reason), 3).await;
        f.pass(t0 + 2000).await;
        assert_eq!(f.phase(&test), (phase.into(), ended.into()));
        assert_eq!(f.status(&test)["results"]["total"]["requests"], 3);
        assert!(f.cluster.was_deleted("Job", &job_name(&test.uid)));
    }
}

#[tokio::test]
async fn ldt_09_a_failed_job_fails_the_run_with_the_results_posted_so_far() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    f.post(&test, 0, false, None, 4).await;
    f.cluster
        .states
        .lock()
        .unwrap()
        .insert(job_name(&test.uid), JobState::Failed);
    f.pass(t0 + 2000).await;
    assert_eq!(f.phase(&test), ("Failed".into(), "JobFailed".into()));
    assert_eq!(f.status(&test)["results"]["total"]["requests"], 4);
    assert_eq!(f.active(&test).await, None);
}

#[tokio::test]
async fn ldt_10_a_failed_job_after_the_mode_left_during_the_check_is_mode_left() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    let workloads = f.rec.workloads.clone();
    let wns = ns.clone();
    // The pass saw mock mode; the generator then died of the refusal, and the watch event
    // reached the controller while the Job was read.
    *f.cluster.late_event.lock().unwrap() = Some(Box::new(move || {
        workloads.set_mock(&wns, "pay-w", MockSettings::default());
    }));
    f.cluster
        .states
        .lock()
        .unwrap()
        .insert(job_name(&test.uid), JobState::Failed);
    f.pass(t0 + 2000).await;
    assert_eq!(f.phase(&test), ("Aborted".into(), "ModeLeft".into()));
    assert!(f.cluster.was_deleted("Job", &job_name(&test.uid)));
    let fields = f
        .rec
        .store
        .load_fields(&ns, "pay", &test.uid)
        .await
        .unwrap();
    assert_eq!(fields["stop"], "1");
    assert_eq!(f.active(&test).await, None);
}

#[tokio::test]
async fn ldt_10_a_failed_job_with_a_mode_left_final_post_landing_late_is_mode_left() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    let post = StoredPost {
        final_post: true,
        reason: Some("ModeLeft".to_string()),
        results: PodResults {
            endpoints: vec![Stats::default()],
        },
    };
    *f.cluster.late_post.lock().unwrap() = Some((f.rec.store.clone(), test.clone(), post));
    f.cluster
        .states
        .lock()
        .unwrap()
        .insert(job_name(&test.uid), JobState::Failed);
    f.pass(t0 + 2000).await;
    assert_eq!(f.phase(&test), ("Aborted".into(), "ModeLeft".into()));
}

#[tokio::test]
async fn ldt_09_a_failed_job_with_a_late_unverified_or_no_targets_post_ends_with_it() {
    for (reason, phase) in [("Unverified", "Aborted"), ("NoTargets", "Failed")] {
        let f = fx(None, |_| {}).await;
        let ns = running_fixture_ns();
        f.deployment(&ns, "pay", true).await;
        let t0 = now_ms();
        let test = f.test(&ns, "t1", "pay", t0);
        f.pass(t0 + 1000).await;
        let post = StoredPost {
            final_post: true,
            reason: Some(reason.to_string()),
            results: PodResults {
                endpoints: vec![Stats::default()],
            },
        };
        *f.cluster.late_post.lock().unwrap() = Some((f.rec.store.clone(), test.clone(), post));
        f.cluster
            .states
            .lock()
            .unwrap()
            .insert(job_name(&test.uid), JobState::Failed);
        f.pass(t0 + 2000).await;
        assert_eq!(f.phase(&test), (phase.into(), reason.into()));
    }
}

#[tokio::test]
async fn ldt_09_a_failed_job_with_a_completed_final_post_landing_late_stays_job_failed() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    let post = StoredPost {
        final_post: true,
        reason: Some("Completed".to_string()),
        results: PodResults {
            endpoints: vec![Stats::default()],
        },
    };
    *f.cluster.late_post.lock().unwrap() = Some((f.rec.store.clone(), test.clone(), post));
    f.cluster
        .states
        .lock()
        .unwrap()
        .insert(job_name(&test.uid), JobState::Failed);
    f.pass(t0 + 2000).await;
    assert_eq!(f.phase(&test), ("Failed".into(), "JobFailed".into()));
}

#[tokio::test]
async fn ldt_09_a_completed_job_without_every_final_post_is_no_report() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    f.post(&test, 0, false, None, 4).await;
    f.cluster
        .states
        .lock()
        .unwrap()
        .insert(job_name(&test.uid), JobState::Complete);
    f.pass(t0 + 2000).await;
    f.pass(t0 + 3000).await;
    assert_eq!(f.phase(&test), ("Failed".into(), "NoReport".into()));
    assert_eq!(f.active(&test).await, None);
}

#[test]
fn ldt_09_a_summary_over_the_cap_keeps_the_total_and_drops_the_rows() {
    let row = |n: usize| EndpointRow {
        method: "GET".into(),
        port: 80,
        template: format!("/{}", "x".repeat(n)),
        row: mimic_core::load::summary::summary(
            &mimic_core::load::plan::Plan::default(),
            &[],
            1000,
        )
        .total,
    };
    let small = Summary {
        total: row(0).row,
        endpoints: vec![row(10)],
    };
    assert_eq!(summary_json(&small), serde_json::to_string(&small).unwrap());
    let big = Summary {
        total: row(0).row,
        endpoints: (0..64).map(|_| row(4096)).collect(),
    };
    let json = summary_json(&big);
    assert!(json.len() < MAX_SUMMARY, "{}", json.len());
    let parsed: Summary = serde_json::from_str(&json).unwrap();
    assert!(parsed.endpoints.is_empty());
    assert_eq!(parsed.total, big.total);
}

#[tokio::test]
async fn ldt_10_the_mode_leaving_mock_deletes_the_job_and_frees_the_slot() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    assert_eq!(f.phase(&test).0, "Running");
    f.rec
        .workloads
        .set_mock(&ns, "pay-w", MockSettings::default());
    f.pass(t0 + 1500).await;
    assert_eq!(f.phase(&test), ("Aborted".into(), "ModeLeft".into()));
    let name = job_name(&test.uid);
    assert!(f.cluster.was_deleted("Job", &name));
    assert!(f.cluster.was_deleted("NetworkPolicy", &name));
    // The stop flag was set (and is kept) and the run is no longer active.
    let fields = f
        .rec
        .store
        .load_fields(&ns, "pay", &test.uid)
        .await
        .unwrap();
    assert_eq!(fields["stop"], "1");
    assert_eq!(f.active(&test).await, None);
    // A new run on the deployment is admitted once it is back in mock.
    f.rec.workloads.set_mock(
        &ns,
        "pay-w",
        MockSettings {
            mock: true,
            ..MockSettings::default()
        },
    );
    f.pull(&ns, "pay", "pay-5d9c8f7b6-bcdfg", "mock").await;
    let next = f.test(&ns, "t2", "pay", t0 + 2000);
    f.pass(t0 + 3000).await;
    assert_eq!(f.phase(&next).0, "Running");
}

#[tokio::test]
async fn ldt_10_spec_stop_aborts_as_stopped_and_deleting_the_object_frees_the_slot() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    f.edit(&test, |t| t.stop = true);
    f.pass(t0 + 1500).await;
    assert_eq!(f.phase(&test), ("Aborted".into(), "Stopped".into()));
    assert!(f.cluster.was_deleted("Job", &job_name(&test.uid)));
    assert_eq!(
        f.rec
            .store
            .load_fields(&ns, "pay", &test.uid)
            .await
            .unwrap()["stop"],
        "1"
    );
    // Deleted object: the run is released, the index forgets it.
    let other = f.test(&ns, "t2", "pay", t0 + 2000);
    f.pass(t0 + 3000).await;
    assert_eq!(f.phase(&other).0, "Running");
    let gone = f.rec.tests.remove(&ns, "t2").unwrap();
    f.rec.deleted(&gone).await;
    assert_eq!(f.active(&other).await, None);
    assert!(f.rec.runs.get(&ns, "t2").is_none());
    assert!(f.cluster.was_deleted("Job", &job_name(&other.uid)));
}

#[tokio::test]
async fn ldt_14_no_ticket_or_credential_name_value_reaches_the_status() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let mut test = f.test(&ns, "t1", "pay", t0);
    test.spec.secret_name = Some("canary-secret-name".into());
    test.spec.credentials = vec![CredentialField {
        field: "header/authorization".into(),
        key: "token".into(),
    }];
    f.rec.tests.apply(test.clone());
    f.pass(t0 + 1000).await;
    f.post(&test, 0, true, Some("Completed"), 2).await;
    f.pass(t0 + 2000).await;
    let stored = f
        .rec
        .store
        .load_fields(&ns, "pay", &test.uid)
        .await
        .unwrap();
    let status = f.status(&test).to_string();
    for text in [status, stored["summary"].clone(), stored["spec"].clone()] {
        assert!(!text.contains("v1.") && !text.contains("Bearer"), "{text}");
    }
    assert_eq!(f.phase(&test).0, "Succeeded");
}

#[tokio::test]
async fn ldt_09_the_slot_lasts_until_the_run_deadline_and_no_longer() {
    let f = fx(None, |c| c.start_timeout = Duration::from_secs(300)).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    assert_eq!(f.phase(&test).0, "Running");
    // A missed delete event leaks nothing: the member's score is start + duration + start
    // timeout + 60 s (the Job's `activeDeadlineSeconds`), and the next admission drops it.
    let member = format!("{ns}/pay/{}", test.uid);
    let mut conn = f.conn().await;
    let score: f64 = redis::cmd("ZSCORE")
        .arg("mimic:v1:loads:active")
        .arg(&member)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(score as u64, t0 + 1000 + (60 + 300 + 60) * 1000);
}

#[tokio::test]
async fn ldt_09_the_replica_that_loses_the_end_leaves_the_status_of_the_winner() {
    let f = fx(Some(9), |_| {}).await;
    let g = f.replica(valkey(Some(9)));
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    f.post(&test, 0, false, None, 5).await;
    let stale = f.rec.tests.list().remove(0);
    f.edit(&test, |t| t.stop = true);
    f.pass(t0 + 2000).await;
    assert_eq!(f.phase(&test), ("Aborted".into(), "Stopped".into()));
    assert_eq!(f.status(&test)["results"]["total"]["requests"], 5);
    // The other replica decided on the same event, with a stale view, and lost the end script.
    let mut stale = stale;
    stale.stop = true;
    g.rec
        .end(&stale, "Aborted", "ModeLeft", "", t0 + 2001, true)
        .await;
    assert_eq!(f.phase(&test), ("Aborted".into(), "Stopped".into()));
    assert_eq!(f.status(&test)["results"]["total"]["requests"], 5);
}

#[tokio::test]
async fn ldt_07_an_admitted_run_whose_job_was_not_created_is_ended_not_left_in_valkey() {
    for variant in ["stop", "timeout"] {
        let f = fx(None, |c| c.start_timeout = Duration::from_secs(5)).await;
        let ns = running_fixture_ns();
        f.deployment(&ns, "pay", true).await;
        let t0 = now_ms();
        let test = f.test(&ns, "t1", "pay", t0);
        f.cluster.fail_create.store(true, Ordering::SeqCst);
        f.pass(t0 + 1000).await;
        // Admitted (slot, plan, ticket stored) but the Job was refused: still Pending.
        assert_eq!(f.phase(&test).0, "", "{variant}");
        assert_eq!(f.active(&test).await, Some(false), "{variant}");
        f.cluster.fail_create.store(false, Ordering::SeqCst);
        let (phase, reason) = if variant == "stop" {
            f.edit(&test, |t| t.stop = true);
            ("Aborted", "Stopped")
        } else {
            f.rec
                .workloads
                .set_mock(&ns, "pay-w", MockSettings::default());
            ("Failed", "NotMock")
        };
        f.pass(t0 + 6000).await;
        assert_eq!(f.phase(&test), (phase.into(), reason.into()), "{variant}");
        assert_eq!(f.active(&test).await, None, "{variant}");
        assert!(
            f.cluster.was_deleted("Job", &job_name(&test.uid)),
            "{variant}"
        );
        // The slot is free: another run on the deployment is not Busy.
        f.rec.workloads.set_mock(
            &ns,
            "pay-w",
            MockSettings {
                mock: true,
                ..MockSettings::default()
            },
        );
        f.pull(&ns, "pay", "pay-5d9c8f7b6-bcdfg", "mock").await;
        let next = f.test(&ns, "t2", "pay", t0 + 7000);
        f.pass(t0 + 7000).await;
        assert_eq!(f.phase(&next).0, "Running", "{variant}");
    }
}

fn lines_of(capture: &crate::webhook::tests::Capture, message: &str, ns: &str) -> Vec<Value> {
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    raw.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["message"] == message && v["namespace"] == ns)
        .collect()
}

#[tokio::test]
async fn ldt_09_the_replica_that_loses_the_end_takes_the_pods_of_the_stored_run() {
    let f = fx(Some(10), |_| {}).await;
    let g = f.replica(valkey(Some(10)));
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let mut test = f.test(&ns, "t1", "pay", t0);
    test.spec.concurrency = 200;
    f.rec.tests.apply(test.clone());
    f.pass(t0 + 1000).await;
    let stale = f.rec.tests.list().remove(0);
    assert_eq!(stale.status["pods"], 0);
    f.post(&test, 0, false, None, 5).await;
    f.post(&test, 1, false, None, 7).await;
    f.edit(&test, |t| t.stop = true);
    f.pass(t0 + 2000).await;
    assert_eq!(f.status(&test)["pods"], 2);
    // The other replica lost the end script with a status from before the posts.
    g.rec
        .end(&stale, "Aborted", "ModeLeft", "", t0 + 2001, true)
        .await;
    let status = f.status(&test);
    assert_eq!(status["reason"], "Stopped");
    assert_eq!(status["pods"], 2);
}

#[tokio::test]
async fn ldt_10_a_pending_end_that_cannot_read_the_slot_logs_once_and_is_retried() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    // A Valkey nobody listens on.
    let f = fx_on(redis::Client::open("redis://127.0.0.1:1").unwrap(), |_| {});
    let ns = running_fixture_ns();
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.edit(&test, |t| t.stop = true);
    f.pass(t0 + 1000).await;
    f.pass(t0 + 1500).await;
    f.pass(t0 + 2000).await;
    assert_eq!(f.phase(&test).0, "");
    let lines = lines_of(&capture, "load test end deferred", &ns);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["level"], "WARN");
}

#[tokio::test]
async fn ldt_10_a_relist_with_another_uid_ends_the_run_of_the_old_one() {
    let f = fx(Some(11), |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let old = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    assert_eq!(f.active(&old).await, Some(false));
    // Deleted and recreated under the same name while the watch was down.
    let mut new = old.clone();
    new.uid = format!("{}-6a3f-4c58-9e11-2f7d3a8b4c61", hex(4));
    new.status = Value::Null;
    new.created_ms = t0 + 1500;
    f.rec.resync(vec![new.clone()]).await;
    assert_eq!(f.active(&old).await, None);
    assert!(f.cluster.was_deleted("Job", &job_name(&old.uid)));
    let kept = f.rec.tests.list();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].uid, new.uid);
    // The slot is free for the new object.
    f.pass(t0 + 2000).await;
    assert_eq!(f.phase(&new).0, "Running");
    assert_eq!(f.active(&new).await, Some(false));
}

#[tokio::test]
async fn ldt_09_the_pods_of_a_run_are_read_back_off_while_nothing_changes() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    // Reads at +2000, +2500, +3500, +5500, then every 4 s: the last is +17500.
    let mut t = t0 + 2000;
    while t <= t0 + 17_500 {
        f.pass(t).await;
        t += 500;
    }
    f.post(&test, 0, true, Some("Completed"), 3).await;
    while t < t0 + 21_500 {
        f.pass(t).await;
        assert_eq!(f.phase(&test).0, "Running", "at +{}", t - t0);
        t += 500;
    }
    f.pass(t).await;
    assert_eq!(f.phase(&test), ("Succeeded".into(), "Completed".into()));
}

#[tokio::test]
async fn ldt_07_a_run_waiting_for_the_seed_logs_once_and_goes_on_when_it_comes() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let mut f = fx(None, |_| {}).await;
    let seed = f.rec.seed.clone();
    f.rec.seed = Arc::new(SeedSlot::new());
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    for i in 1..=4 {
        f.pass(t0 + i * 500).await;
    }
    assert_eq!(f.phase(&test).0, "");
    let lines = lines_of(&capture, "load test admission waiting", &ns);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["level"], "WARN");
    assert_eq!(lines[0]["reason"], "seed");
    f.rec.seed = seed;
    f.pass(t0 + 3000).await;
    assert_eq!(f.phase(&test).0, "Running");
    assert_eq!(
        lines_of(&capture, "load test admission waiting", &ns).len(),
        1
    );
}

#[tokio::test]
async fn ldt_07_a_run_waiting_for_valkey_logs_once() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let f = fx_on(redis::Client::open("redis://127.0.0.1:1").unwrap(), |_| {});
    f.rec.slices.mark_synced();
    let ns = running_fixture_ns();
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    for i in 1..=4 {
        f.pass(t0 + i * 500).await;
    }
    assert_eq!(f.phase(&test).0, "");
    let lines = lines_of(&capture, "load test admission waiting", &ns);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["reason"], "valkey");
}

#[tokio::test]
async fn ldt_10_an_apply_with_another_uid_ends_the_run_of_the_old_one() {
    let f = fx(Some(12), |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let old = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    assert_eq!(f.active(&old).await, Some(false));
    // The Delete event was missed: the next one is the Apply of the recreated object.
    let mut new = old.clone();
    new.uid = format!("{}-6a3f-4c58-9e11-2f7d3a8b4c62", hex(4));
    new.status = Value::Null;
    new.created_ms = t0 + 1500;
    f.rec.applied(new.clone()).await;
    assert_eq!(f.active(&old).await, None);
    assert!(f.cluster.was_deleted("Job", &job_name(&old.uid)));
    assert_eq!(f.rec.tests.list()[0].uid, new.uid);
    // A plain update of the same uid ends nothing.
    f.pass(t0 + 2000).await;
    assert_eq!(f.phase(&new).0, "Running");
    f.rec.applied(f.rec.tests.list().remove(0)).await;
    assert_eq!(f.active(&new).await, Some(false));
}

#[tokio::test]
async fn ldt_09_a_final_post_landing_before_the_job_check_is_not_no_report() {
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    let post = StoredPost {
        final_post: true,
        reason: Some("Completed".to_string()),
        results: PodResults {
            endpoints: vec![Stats::default()],
        },
    };
    *f.cluster.late_post.lock().unwrap() = Some((f.rec.store.clone(), test.clone(), post));
    f.cluster
        .states
        .lock()
        .unwrap()
        .insert(job_name(&test.uid), JobState::Complete);
    // The pass reads no post, then the final one lands, then the Job is seen `Complete`.
    f.pass(t0 + 2000).await;
    assert_eq!(f.phase(&test), ("Succeeded".into(), "Completed".into()));
}

#[tokio::test]
async fn ldt_07_a_change_of_reason_during_an_outage_logs_the_new_reason() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let mut f = fx(None, |_| {}).await;
    let seed = f.rec.seed.clone();
    f.rec.seed = Arc::new(SeedSlot::new());
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 500).await;
    f.rec.seed = seed;
    f.rec.cert = Arc::new(CertSlot::new());
    f.pass(t0 + 1000).await;
    f.pass(t0 + 1500).await;
    let lines = lines_of(&capture, "load test admission waiting", &ns);
    let reasons: Vec<&Value> = lines.iter().map(|l| &l["reason"]).collect();
    assert_eq!(reasons, ["seed", "ca"], "{lines:?}");
    assert_eq!(f.phase(&test).0, "");
}

#[tokio::test]
async fn ldt_09_unreadable_pods_results_log_once_per_outage() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let f = fx(None, |_| {}).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    let t0 = now_ms();
    let test = f.test(&ns, "t1", "pay", t0);
    f.pass(t0 + 1000).await;
    let key = format!("mimic:v1:{{{ns}/pay}}:load:{}", test.uid);
    let mut conn = valkey(None)
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let hset = |value: &'static str| {
        let mut command = redis::cmd("HSET");
        command.arg(&key).arg("0").arg(value);
        command
    };
    hset("garbage").query_async::<()>(&mut conn).await.unwrap();
    for i in 2..=4 {
        f.pass(t0 + i * 500).await;
    }
    let lines = lines_of(&capture, "load test posts unreadable", &ns);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["level"], "WARN");
    // The read works again, then fails again: a new outage, a new line.
    redis::cmd("HDEL")
        .arg(&key)
        .arg("0")
        .query_async::<()>(&mut conn)
        .await
        .unwrap();
    f.pass(t0 + 2500).await;
    hset("garbage").query_async::<()>(&mut conn).await.unwrap();
    f.pass(t0 + 3000).await;
    f.pass(t0 + 3500).await;
    assert_eq!(
        lines_of(&capture, "load test posts unreadable", &ns).len(),
        2
    );
    assert_eq!(f.phase(&test).0, "Running");
}

#[derive(Default)]
struct FakeMirrors(Mutex<BTreeMap<String, Vec<String>>>);

impl FakeMirrors {
    fn set(&self, ns: &str, mirrors: Vec<String>) {
        self.0.lock().unwrap().insert(ns.to_string(), mirrors);
    }
}

impl MirrorSource for FakeMirrors {
    fn active_mirrors(&self, namespace: &str) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .get(namespace)
            .cloned()
            .unwrap_or_default()
    }
}

#[tokio::test]
async fn ldt_22_strict_isolation_preflight_blocks_tcp_relay_unapproved_passthrough_and_mirrors() {
    use mimic_core::load::isolation::{IsolationMode, IsolationSpec};
    use mimic_core::traffic::TcpPolicy;

    let mut f = fx(None, |_| {}).await;
    let mirrors = Arc::new(FakeMirrors::default());
    f.rec.mirrors = Some(mirrors.clone());
    let ns = unique("iso-ns");
    let dep = "api";
    let t0 = now_ms();
    f.deployment(&ns, dep, true).await;

    let strict_test = |name: &str, allowed: &[&str]| {
        let mut t = f.test(&ns, name, dep, t0);
        t.spec.isolation = IsolationSpec {
            mode: IsolationMode::Strict,
            allowed_passthrough: allowed.iter().map(|s| (*s).to_string()).collect(),
            allow_mirrors: false,
        };
        t.spec.isolation_mode_raw = Some("strict".to_string());
        t.spec.allowed_passthrough_raw = allowed.iter().map(|s| (*s).to_string()).collect();
        t
    };

    // 1. Default tcp: relay fails IsolationViolation with no Job created.
    let wname = format!("{dep}-w");
    let t1 = strict_test("iso-tcp", &[]);
    f.rec.tests.apply(t1.clone());
    f.pass(t0 + 500).await;
    assert_eq!(
        f.phase(&t1),
        ("Failed".into(), "IsolationViolation".into()),
        "strict preflight must reject tcp relay"
    );
    assert!(
        f.cluster.objects.lock().unwrap().is_empty(),
        "no Job or NetworkPolicy may be created on preflight failure"
    );
    f.rec.tests.remove(&ns, "iso-tcp");

    // 2. tcp: refuse + unapproved passthrough fails IsolationViolation.
    f.rec.workloads.set_mock(
        &ns,
        &wname,
        MockSettings {
            mock: true,
            tcp: TcpPolicy::Refuse,
            passthrough: vec!["db.internal:5432".to_string()],
            ..MockSettings::default()
        },
    );
    let t2 = strict_test("iso-pass", &["otel.internal:4317"]);
    f.rec.tests.apply(t2.clone());
    f.pass(t0 + 1000).await;
    assert_eq!(
        f.phase(&t2),
        ("Failed".into(), "IsolationViolation".into()),
        "strict preflight must reject unapproved passthrough"
    );
    assert!(
        f.cluster.objects.lock().unwrap().is_empty(),
        "no Job or NetworkPolicy may be created on passthrough violation"
    );
    f.rec.tests.remove(&ns, "iso-pass");

    // 3. Approved passthrough + active mirror fails IsolationViolation.
    f.rec.workloads.set_mock(
        &ns,
        &wname,
        MockSettings {
            mock: true,
            tcp: TcpPolicy::Refuse,
            passthrough: vec!["otel.internal:4317".to_string()],
            ..MockSettings::default()
        },
    );
    mirrors.set(&ns, vec![format!("{ns}/r->{ns}/canary")]);
    let t3 = strict_test("iso-mir", &["otel.internal:4317"]);
    f.rec.tests.apply(t3.clone());
    f.pass(t0 + 1500).await;
    assert_eq!(
        f.phase(&t3),
        ("Failed".into(), "IsolationViolation".into()),
        "strict preflight must reject active mirrors when allowMirrors is false"
    );
    assert!(
        f.cluster.objects.lock().unwrap().is_empty(),
        "no Job or NetworkPolicy may be created on mirror violation"
    );
    f.rec.tests.remove(&ns, "iso-mir");

    // 4. Clean strict profile (refuse tcp, approved passthrough, no mirrors) is admitted.
    mirrors.set(&ns, vec![]);
    let t4 = strict_test("iso-ok", &["otel.internal:4317"]);
    f.rec.tests.apply(t4.clone());
    f.pass(t0 + 2000).await;
    assert_eq!(
        f.phase(&t4).0,
        "Running",
        "clean strict isolation run must be admitted to Running"
    );
}

#[tokio::test]
async fn ldt_22_strict_isolation_aborts_running_test_on_egress_violation() {
    use mimic_core::load::isolation::{IsolationMode, IsolationSpec};
    use mimic_core::traffic::TcpPolicy;

    let mut f = fx(None, |_| {}).await;
    let mirrors = Arc::new(FakeMirrors::default());
    f.rec.mirrors = Some(mirrors.clone());
    let ns = unique("iso-run");
    let dep = "api";
    let wname = format!("{dep}-w");
    let t0 = now_ms();
    f.deployment(&ns, dep, true).await;
    f.rec.workloads.set_mock(
        &ns,
        &wname,
        MockSettings {
            mock: true,
            tcp: TcpPolicy::Refuse,
            ..MockSettings::default()
        },
    );

    let mut test = f.test(&ns, "iso-live", dep, t0);
    test.spec.isolation = IsolationSpec {
        mode: IsolationMode::Strict,
        allowed_passthrough: BTreeSet::new(),
        allow_mirrors: false,
    };
    test.spec.isolation_mode_raw = Some("strict".to_string());
    f.rec.tests.apply(test.clone());
    f.pass(t0 + 500).await;
    assert_eq!(f.phase(&test).0, "Running");

    // Mid-run mutation: tcp changes to relay -> Aborted/IsolationViolation, Job deleted.
    f.rec.workloads.set_mock(
        &ns,
        &wname,
        MockSettings {
            mock: true,
            tcp: TcpPolicy::Relay,
            ..MockSettings::default()
        },
    );
    f.pass(t0 + 1000).await;
    assert_eq!(
        f.phase(&test),
        ("Aborted".into(), "IsolationViolation".into()),
        "running strict isolation test must abort when tcp switches to relay"
    );
    let job = (ns.clone(), "Job", job_name(&test.uid));
    assert!(
        f.cluster.deleted.lock().unwrap().contains(&job),
        "generator Job must be deleted on IsolationViolation abort"
    );
}

#[tokio::test]
async fn ldt_24_controller_defaults_omitted_rate_to_capped_open_model_and_validates_closed() {
    let f = fx(None, |_| {}).await;
    let ns = unique("model");
    let dep = "api";
    let dep_closed = "api-closed";
    let t0 = now_ms();
    f.deployment(&ns, dep, true).await;
    f.deployment(&ns, dep_closed, true).await;

    // 1. Omitted model and rate -> defaults to open model with capped rate concurrency * 10.
    let raw = serde_json::from_value(json!({
        "apiVersion": "mimic.platform.io/v1alpha1",
        "kind": "MimicLoadTest",
        "metadata": {
            "name": "open-default",
            "namespace": ns,
            "uid": "11111111-6a3f-4c58-9e11-2f7d3a8b4c60",
            "creationTimestamp": "2026-12-29T10:00:00Z",
        },
        "spec": {
            "deployment": dep,
            "duration": "60s",
            "concurrency": 12,
        }
    }))
    .expect("valid object");
    let parsed = super::parse(&raw).expect("parses");
    assert_eq!(
        parsed.spec.model,
        mimic_core::load::schedule::LoadModel::Open
    );
    assert_eq!(parsed.spec.rate, None);
    f.rec.tests.apply(parsed.clone());
    f.pass(t0 + 500).await;
    assert_eq!(f.phase(&parsed).0, "Running");
    let info = f
        .rec
        .runs
        .get(&ns, "open-default")
        .expect("run registered in RunIndex");
    assert_eq!(
        info.rate,
        Some(120),
        "omitted model and rate must derive concurrency * 10"
    );

    // 2. Explicit closed model with maxConsecutiveRefusals keeps rate None and forwards cap.
    let mut closed = f.test(&ns, "closed-ok", dep_closed, t0 + 100);
    closed.spec.model = mimic_core::load::schedule::LoadModel::Closed;
    closed.spec.model_raw = Some("closed".into());
    closed.spec.rate = None;
    closed.spec.max_consecutive_refusals = Some(4);
    f.rec.tests.apply(closed.clone());
    f.pass(t0 + 600).await;
    let closed_info = f
        .rec
        .runs
        .get(&ns, "closed-ok")
        .expect("closed run registered");
    assert_eq!(closed_info.rate, None);
    assert_eq!(closed_info.max_consecutive_refusals, Some(4));

    // 3. Closed model with explicit rate -> Failed/Invalid.
    let mut bad_closed = f.test(&ns, "closed-rate", dep, t0 + 200);
    bad_closed.spec.model = mimic_core::load::schedule::LoadModel::Closed;
    bad_closed.spec.model_raw = Some("closed".into());
    bad_closed.spec.rate = Some(10);
    f.rec.tests.apply(bad_closed.clone());
    f.pass(t0 + 700).await;
    assert_eq!(f.phase(&bad_closed), ("Failed".into(), "Invalid".into()));

    // 4. Unknown model -> Failed/Invalid.
    let mut bad_model = f.test(&ns, "bad-model", dep, t0 + 300);
    bad_model.spec.model_raw = Some("burst".into());
    f.rec.tests.apply(bad_model.clone());
    f.pass(t0 + 800).await;
    assert_eq!(f.phase(&bad_model), ("Failed".into(), "Invalid".into()));

    // 5. maxConsecutiveRefusals: 0 -> Failed/Invalid.
    let mut zero_cap = f.test(&ns, "zero-cap", dep, t0 + 400);
    zero_cap.spec.max_consecutive_refusals = Some(0);
    f.rec.tests.apply(zero_cap.clone());
    f.pass(t0 + 900).await;
    assert_eq!(f.phase(&zero_cap), ("Failed".into(), "Invalid".into()));
}

#[tokio::test]
async fn mck_27_loadtest_lenient_match_thresholds_fail_when_exceeded_and_pass_within_limit() {
    use mimic_core::mock::breakdown::{MatchTierCounts, PodMatchBreakdown};
    use std::collections::BTreeMap;

    let make_breakdown = || {
        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert(
            "GET pay.test:80/charge".to_string(),
            MatchTierCounts {
                exact: 4,
                endpoint: 1,
                fallback: 1,
                miss: 0,
            },
        );
        PodMatchBreakdown {
            by_endpoint,
            truncated: false,
        }
    };
    let make_stats = || {
        let mut s = Stats::default();
        for _ in 0..6 {
            s.response(200, 1_500);
        }
        s
    };

    // Approximate share is 333 permille (33.3%). With maxApproximatePercent=20 -> ThresholdExceeded.
    let f = fx(None, |c| c.status_interval = Duration::from_secs(1)).await;
    let ns = running_fixture_ns();
    f.deployment(&ns, "pay", true).await;
    f.rec
        .store
        .write_match_breakdown(&ns, "pay", "pay-0", &make_breakdown())
        .await
        .unwrap();
    let t0 = now_ms();
    let mut test = f.test(&ns, "t-approx-fail", "pay", t0);
    test.spec.max_approximate_percent = Some(20);
    f.rec.tests.apply(test.clone());
    f.pass(t0 + 1_000).await;
    f.post_stats(&test, 0, true, Some("Completed"), make_stats())
        .await;
    f.pass(t0 + 11_000).await;
    let status = f.status(&test);
    assert_eq!(
        (status["phase"].as_str(), status["reason"].as_str()),
        (Some("Failed"), Some("ThresholdExceeded")),
        "33.3% approximate with 20% limit must fail ThresholdExceeded: {status}"
    );
    assert!(
        status["message"]
            .as_str()
            .unwrap_or_default()
            .contains("maxApproximatePercent"),
        "message must name maxApproximatePercent: {status}"
    );

    // With maxApproximatePercent=40 and maxFallbackPercent=20 (fallback 16.6% <= 20%) -> Succeeded.
    let f2 = fx(None, |c| c.status_interval = Duration::from_secs(1)).await;
    let ns2 = running_fixture_ns();
    f2.deployment(&ns2, "pay", true).await;
    f2.rec
        .store
        .write_match_breakdown(&ns2, "pay", "pay-0", &make_breakdown())
        .await
        .unwrap();
    let t1 = now_ms();
    let mut test2 = f2.test(&ns2, "t-approx-ok", "pay", t1);
    test2.spec.max_approximate_percent = Some(40);
    test2.spec.max_fallback_percent = Some(20);
    f2.rec.tests.apply(test2.clone());
    f2.pass(t1 + 1_000).await;
    f2.post_stats(&test2, 0, true, Some("Completed"), make_stats())
        .await;
    f2.pass(t1 + 11_000).await;
    assert_eq!(
        f2.phase(&test2),
        ("Succeeded".into(), "Completed".into()),
        "within lenient thresholds must succeed"
    );

    // maxApproximatePercent > 100 -> Invalid.
    let f3 = fx(None, |_| {}).await;
    let ns3 = running_fixture_ns();
    f3.deployment(&ns3, "pay", true).await;
    let t2 = now_ms();
    let mut bad = f3.test(&ns3, "t-approx-bad", "pay", t2);
    bad.spec.max_approximate_percent = Some(101);
    f3.rec.tests.apply(bad.clone());
    f3.pass(t2 + 1_000).await;
    assert_eq!(f3.phase(&bad), ("Failed".into(), "Invalid".into()));
}
