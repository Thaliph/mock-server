//! `MimicWorkload` status (spec §7.4): every `MIMIC_STATUS_INTERVAL` the status of each
//! workload of the cache is computed from the store and from the ready replicas of its
//! deployment (`deployments/status`), and applied when it differs: the discovery counts, the
//! mode counts, `observedGeneration` and the condition `ModeApplied` (#606).

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use kube::api::{Api, ApiResource, DynamicObject, GroupVersionKind, Patch, PatchParams};
use mimic_core::discovery::status::discovery;
use mimic_core::mock::{
    Applied, Condition, Coverage, CoverageState, ExpectedPod, ModeAppliedInput, convergence,
    evaluate_coverage, mode_applied, relayed_status, sets_status,
};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;
use serde::Deserialize;
use serde_json::{Value, json};

use tokio::sync::OnceCell;

use crate::lenient::Lenient;
use crate::store::{ReadError, Store, valid_name};
use crate::workloads::WorkloadCache;

type Labels = Vec<(String, String)>;

/// `mimic_status_updates_total`, `mimic_status_deployment_reads_total` and
/// `mimic_store_deployments` and `mimic_status_pods_without_sidecar`.
#[derive(Clone, Default)]
pub struct StatusMetrics {
    updates: Family<Labels, Counter>,
    reads: Family<Labels, Counter>,
    deployments: Gauge,
    without_sidecar: Gauge,
}

impl StatusMetrics {
    pub fn register(registry: &mut Registry) -> StatusMetrics {
        let metrics = StatusMetrics::default();
        registry.register(
            "status_updates",
            "MimicWorkload status applies",
            metrics.updates.clone(),
        );
        registry.register(
            "status_deployment_reads",
            "Reads of deployments/status by the status pass",
            metrics.reads.clone(),
        );
        registry.register(
            "store_deployments",
            "Deployments with data in the store at the last status pass",
            metrics.deployments.clone(),
        );
        registry.register(
            "status_pods_without_sidecar",
            "Ready pods without a sidecar at the last status pass",
            metrics.without_sidecar.clone(),
        );
        metrics
    }
}

pub type ApplyFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// Applies a `status.discovery`, a `status.mode`, `status.observedGeneration` and the condition
/// `ModeApplied` to a `MimicWorkload`.
pub trait StatusSink: Send + Sync {
    fn apply<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
        discovery: &'a Value,
        mode: &'a Value,
        mock: Option<&'a Value>,
        applied: &'a Applied,
    ) -> ApplyFuture<'a>;
}

/// What a read of `deployments/status` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ready {
    /// `status.readyReplicas` (0 when the Deployment does not report it).
    Replicas(u64),
    /// The API server answered `404`: the ready replicas are 0.
    NotFound,
}

/// The error of a failed read is the HTTP status code or `timeout`, never a body.
pub type ReadFuture<'a> = Pin<Box<dyn Future<Output = Result<Ready, String>> + Send + 'a>>;

/// Reads the ready replicas of a Deployment.
pub trait DeploymentReader: Send + Sync {
    fn ready_replicas<'a>(&'a self, namespace: &'a str, deployment: &'a str) -> ReadFuture<'a>;
}

/// The only field of a Deployment that the controller reads: serde drops the rest (the
/// `env` values of its pod template included) while it parses the answer.
#[derive(Deserialize)]
struct Answer {
    status: Option<AnswerStatus>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnswerStatus {
    ready_replicas: Option<i64>,
}

/// `GET` on `deployments/status`, as `mimic-controller`.
pub struct KubeReader {
    client: Arc<OnceCell<kube::Client>>,
}

impl KubeReader {
    /// `client` is set once the cluster client is available; reads fail until then.
    pub fn new(client: Arc<OnceCell<kube::Client>>) -> KubeReader {
        KubeReader { client }
    }
}

impl DeploymentReader for KubeReader {
    fn ready_replicas<'a>(&'a self, namespace: &'a str, deployment: &'a str) -> ReadFuture<'a> {
        Box::pin(async move {
            // The names go into the path: the CRD pattern is not the only guard.
            if !valid_name(namespace) || !valid_name(deployment) {
                return Err("invalid name".to_string());
            }
            let client = self.client.get().ok_or("no Kubernetes client yet")?;
            let request = kube::core::Request::new(format!(
                "/apis/apps/v1/namespaces/{namespace}/deployments"
            ))
            .get_subresource("status", deployment)
            .map_err(|_| "invalid name".to_string())?;
            match client.request::<Answer>(request).await {
                Ok(answer) => {
                    let ready = answer.status.and_then(|s| s.ready_replicas).unwrap_or(0);
                    Ok(Ready::Replicas(u64::try_from(ready).unwrap_or(0)))
                }
                Err(kube::Error::Api(status)) if status.code == 404 => Ok(Ready::NotFound),
                // The code only: the body can hold anything of the Deployment.
                Err(kube::Error::Api(status)) => Err(status.code.to_string()),
                Err(_) => Err("request failed".to_string()),
            }
        })
    }
}

/// Server-side apply on the status subresource, as `mimic-controller`.
pub struct KubeSink {
    client: Arc<OnceCell<kube::Client>>,
}

impl KubeSink {
    /// `client` is set once the cluster client is available; applies fail until then.
    pub fn new(client: Arc<OnceCell<kube::Client>>) -> KubeSink {
        KubeSink { client }
    }
}

/// The body of the status apply: what the controller owns of the status.
pub fn status_body(
    name: &str,
    discovery: &Value,
    mode: &Value,
    mock: Option<&Value>,
    applied: &Applied,
) -> Value {
    let mut status = json!({
        "discovery": discovery,
        "mode": mode,
        "observedGeneration": applied.observed_generation,
        "conditions": [applied.condition.to_json()],
    });
    if let Some(mock) = mock {
        status["mock"] = mock.clone();
    }
    json!({
        "apiVersion": "mimic.platform.io/v1alpha1",
        "kind": "MimicWorkload",
        "metadata": {"name": name},
        "status": status,
    })
}

impl StatusSink for KubeSink {
    fn apply<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
        discovery: &'a Value,
        mode: &'a Value,
        mock: Option<&'a Value>,
        applied: &'a Applied,
    ) -> ApplyFuture<'a> {
        Box::pin(async move {
            let client = self.client.get().ok_or("no Kubernetes client yet")?;
            let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
                "mimic.platform.io",
                "v1alpha1",
                "MimicWorkload",
            ));
            let api = Api::<Lenient<DynamicObject>>::namespaced_with(
                client.clone(),
                namespace,
                &resource,
            );
            let body = status_body(name, discovery, mode, mock, applied);
            api.patch_status(name, &apply_params(), &Patch::Apply(&body))
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }
}

const MANAGER: &str = "mimic-controller";

/// The parameters of the status apply. Forced: `status.discovery` is owned by the controller
/// alone, so a conflict is never a second owner to respect (and would repeat at every pass).
fn apply_params() -> PatchParams {
    PatchParams::apply(MANAGER).force()
}

/// The status as the cluster returns it: the CRD defaults `endpoints.inbound` and
/// `totalEndpoints` to 0 (for the `Endpoints` printer column), which a stored status may omit.
fn defaulted(status: &Value) -> Value {
    let mut status = status.clone();
    if let Some(object) = status.as_object_mut() {
        object
            .entry("totalEndpoints")
            .or_insert_with(|| Value::from(0u64));
    }
    if let Some(endpoints) = status.get_mut("endpoints").and_then(Value::as_object_mut) {
        endpoints
            .entry("inbound")
            .or_insert_with(|| Value::from(0u64));
    }
    status
}

/// A `status.mode` as the cluster returns it: the CRD defaults the counts to 0.
fn defaulted_mode(status: &Value) -> Value {
    let mut status = status.clone();
    if let Some(object) = status.as_object_mut() {
        for count in ["pods", "otherPods", "readyReplicas"] {
            object.entry(count).or_insert_with(|| Value::from(0u64));
        }
    }
    status
}

/// How many status applies run at once (#293 note 25): a slow API server delays a pass by one
/// timeout per batch, not per workload.
const APPLY_CONCURRENCY: usize = 8;

/// How many reads of `deployments/status` run at once.
const READ_CONCURRENCY: usize = 8;

/// A read of `deployments/status` that takes longer is abandoned.
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Pod cache source used to compute per-pod UID injection coverage (spec §7.4, #966).
pub trait PodCoverageSource: Send + Sync {
    /// Returns `(synced, pods)` for `namespace`/`deployment`.
    fn expected_pods(&self, namespace: &str, deployment: &str) -> (bool, Vec<ExpectedPod>);
}

impl PodCoverageSource for crate::mesh::Hub {
    fn expected_pods(&self, namespace: &str, deployment: &str) -> (bool, Vec<ExpectedPod>) {
        self.expected_pods(namespace, deployment)
    }
}

pub struct Reconciler {
    pub store: Arc<Store>,
    pub cache: Arc<WorkloadCache>,
    pub sink: Arc<dyn StatusSink>,
    pub metrics: StatusMetrics,
    pub window: Duration,
    /// An apply that takes longer is abandoned.
    pub apply_timeout: Duration,
    pub reader: Arc<dyn DeploymentReader>,
    /// A read of `deployments/status` that takes longer is abandoned.
    pub read_timeout: Duration,
    /// The deployments whose last read failed and was logged: `deployment status not read` is
    /// written once per failure streak.
    pub unread: Mutex<BTreeSet<(String, String)>>,
    /// Whether `status not updated` was already logged for the current outage.
    pub down: AtomicBool,
    /// Deployments whose last conflict status already logged `mock asset conflict` (#611).
    pub mock_conflicts: Mutex<BTreeSet<(String, String)>>,
    /// Optional pod cache for per-pod UID injection coverage (spec §7.4, #966).
    pub pods: Option<Arc<dyn PodCoverageSource>>,
}

impl Reconciler {
    /// A reconciler with the timeouts of the controller: 10 s for an apply, [`READ_TIMEOUT`] for
    /// a read.
    pub fn new(
        store: Arc<Store>,
        cache: Arc<WorkloadCache>,
        sink: Arc<dyn StatusSink>,
        reader: Arc<dyn DeploymentReader>,
        metrics: StatusMetrics,
        window: Duration,
    ) -> Reconciler {
        Reconciler {
            store,
            cache,
            sink,
            metrics,
            window,
            apply_timeout: Duration::from_secs(10),
            reader,
            read_timeout: READ_TIMEOUT,
            unread: Default::default(),
            down: Default::default(),
            mock_conflicts: Default::default(),
            pods: None,
        }
    }

    /// Attaches a pod cache source for per-pod UID injection coverage (#966).
    pub fn with_pods(mut self, pods: Arc<dyn PodCoverageSource>) -> Self {
        self.pods = Some(pods);
        self
    }
}

/// What one pass computed for one deployment from the store and the effective mode.
struct Computed {
    status: Value,
    /// `status.mode` without `readyReplicas`.
    mode: Value,
    /// `status.mock`, `None` when unpinned (#611).
    mock: Option<Value>,
    pods: u64,
    other_pods: u64,
    instances: u64,
    other_instances: u64,
    has_vm: bool,
    discovery_pods: u64,
    coverage: Option<Coverage>,
}

/// A status to apply to one `MimicWorkload`.
struct Change {
    target: crate::workloads::Target,
    status: Value,
    mode: Value,
    mock: Option<Value>,
    applied: Applied,
    /// The `status` or the `reason` of `ModeApplied` changes: the apply writes `mode applied
    /// changed`.
    announce: bool,
}

impl Reconciler {
    /// One read of `deployments/status`, bounded by `read_timeout` and counted.
    pub async fn read(&self, namespace: &str, deployment: &str) -> Result<Ready, String> {
        let result = match tokio::time::timeout(
            self.read_timeout,
            self.reader.ready_replicas(namespace, deployment),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err("timeout".to_string()),
        };
        let label = match &result {
            Ok(Ready::Replicas(_)) => "ok",
            Ok(Ready::NotFound) => "not_found",
            Err(_) => "error",
        };
        self.metrics
            .reads
            .get_or_create(&vec![("result".to_string(), label.to_string())])
            .inc();
        result
    }

    /// The ready replicas of each deployment, one read each, at most [`READ_CONCURRENCY`] at once.
    /// A deployment whose read failed is absent from the answer; the first failure of a streak is
    /// logged.
    async fn ready_replicas(
        &self,
        deployments: BTreeSet<(String, String)>,
        all: &BTreeSet<(String, String)>,
    ) -> BTreeMap<(String, String), u64> {
        let results: Vec<_> = futures::stream::iter(deployments)
            .map(|key| async move {
                let result = self.read(&key.0, &key.1).await;
                (key, result)
            })
            .buffer_unordered(READ_CONCURRENCY)
            .collect()
            .await;
        let mut unread = self.unread.lock().unwrap_or_else(PoisonError::into_inner);
        // A deployment without a `MimicWorkload` any more leaves the set.
        unread.retain(|key| all.contains(key));
        let mut ready = BTreeMap::new();
        for (key, result) in results {
            match result {
                Ok(found) => {
                    unread.remove(&key);
                    ready.insert(
                        key,
                        match found {
                            Ready::Replicas(n) => n,
                            Ready::NotFound => 0,
                        },
                    );
                }
                Err(error) => {
                    if unread.insert(key.clone()) {
                        tracing::warn!(
                            namespace = key.0,
                            deployment = key.1,
                            error,
                            "deployment status not read"
                        );
                    }
                }
            }
        }
        ready
    }

    /// One pass at `now_ms` (Unix milliseconds).
    pub async fn tick(&self, now_ms: u64) {
        let window_ms = u64::try_from(self.window.as_millis()).unwrap_or(u64::MAX);
        // Left at its last value while Valkey is unreachable (the reads below log the outage).
        if let Ok(count) = self.store.workload_count().await {
            self.metrics
                .deployments
                .set(i64::try_from(count).unwrap_or(i64::MAX));
        }
        let targets = self.cache.targets();
        let all: BTreeSet<(String, String)> = targets
            .iter()
            .map(|t| (t.namespace.clone(), t.deployment.clone()))
            .collect();
        // One read of the store per deployment, however many workloads name it.
        let mut computed: BTreeMap<(String, String), Computed> = BTreeMap::new();
        let mut readable = Vec::new();
        for target in targets {
            let key = (target.namespace.clone(), target.deployment.clone());
            let mut valkey_down = false;
            if !computed.contains_key(&key) {
                let read = match self.store.status_input(&key.0, &key.1).await {
                    Ok((meta, pods)) => match self.store.pulls(&key.0, &key.1).await {
                        Ok(pulls) => match self.store.relayed(&key.0, &key.1).await {
                            Ok(relayed) => self
                                .store
                                .sets(&key.0, &key.1)
                                .await
                                .map(|sets| (meta, pods, pulls, relayed, sets)),
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                };
                match read {
                    Ok((meta, pods, pulls, relayed, sets)) => {
                        self.down.store(false, Ordering::SeqCst);
                        if let Err(ReadError::Unavailable) = self
                            .store
                            .sweep_sessions(&key.0, &key.1, window_ms, now_ms)
                            .await
                        {
                            if !self.down.swap(true, Ordering::SeqCst) {
                                tracing::warn!("status not updated");
                            }
                            valkey_down = true;
                        }
                        let status = discovery(meta.as_ref(), &pods, window_ms, now_ms);
                        let eff = self.cache.effective(&key.0, &key.1);
                        let conflict = eff.asset_conflict;
                        {
                            let mut seen = self
                                .mock_conflicts
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            if conflict {
                                if seen.insert(key.clone()) {
                                    tracing::warn!(
                                        namespace = key.0.as_str(),
                                        deployment = key.1.as_str(),
                                        "mock asset conflict"
                                    );
                                }
                            } else {
                                seen.remove(&key);
                            }
                        }
                        if self.cache.is_synced()
                            && let Err(ReadError::Unavailable) = self
                                .store
                                .sync_assets(&key.0, &key.1, eff.asset.as_deref())
                                .await
                        {
                            if !self.down.swap(true, Ordering::SeqCst) {
                                tracing::warn!("status not updated");
                            }
                            break;
                        }
                        let mock_status = match eff.asset.as_deref() {
                            Some(asset) => {
                                match self.store.asset_exists(&key.0, &key.1, asset).await {
                                    Ok(available) => Some(json!({
                                        "asset": asset,
                                        "assetAvailable": available,
                                    })),
                                    Err(ReadError::Unavailable) => {
                                        if !self.down.swap(true, Ordering::SeqCst) {
                                            tracing::warn!("status not updated");
                                        }
                                        break;
                                    }
                                    Err(_) => None,
                                }
                            }
                            None => None,
                        };
                        let effective = eff.mode();
                        let found = convergence(effective, &pulls, window_ms, now_ms);
                        self.store
                            .pulls_unreadable(&key.0, &key.1, found.unreadable);
                        let listed = relayed_status(effective, &pulls, &relayed, window_ms, now_ms);
                        self.store
                            .relayed_unreadable(&key.0, &key.1, listed.unreadable);
                        let active_sets = sets_status(&pulls, &sets, window_ms, now_ms);
                        self.store
                            .sets_unreadable(&key.0, &key.1, active_sets.unreadable);
                        let has_vm = self.cache.has_vm(&key.0, &key.1);
                        let mut mode = json!({
                            "mode": effective.as_str(),
                            "pods": found.pods,
                            "otherPods": found.other_pods,
                        });
                        if has_vm {
                            mode["instances"] = json!(found.instances);
                            mode["otherInstances"] = json!(found.other_instances);
                        }
                        // Both absent when the union is empty (spec §7.4, #608).
                        if !listed.relayed.is_empty() {
                            mode["relayed"] = json!(listed.relayed);
                        }
                        if listed.truncated {
                            mode["relayedTruncated"] = json!(true);
                        }
                        if !active_sets.sets.is_empty() {
                            mode["sets"] = json!(active_sets.sets);
                        }
                        let coverage = self.pods.as_ref().map(|source| {
                            let (synced, expected) = source.expected_pods(&key.0, &key.1);
                            evaluate_coverage(
                                effective, &expected, synced, &pulls, window_ms, now_ms,
                            )
                        });
                        if let Some(cov) = coverage {
                            mode["coverage"] = cov.to_json();
                        }
                        let discovery_pods = status["pods"].as_u64().unwrap_or(0);
                        computed.insert(
                            key.clone(),
                            Computed {
                                status,
                                mode,
                                mock: mock_status,
                                pods: found.pods,
                                other_pods: found.other_pods,
                                instances: found.instances,
                                other_instances: found.other_instances,
                                has_vm,
                                discovery_pods,
                                coverage,
                            },
                        );
                    }
                    Err(ReadError::Unavailable) => {
                        if !self.down.swap(true, Ordering::SeqCst) {
                            tracing::warn!("status not updated");
                        }
                        // The reads that already succeeded in this pass are valid: their
                        // applies (requests to the API server, not to Valkey) still run
                        // below. No further read is attempted, so no later deployment is
                        // computed.
                        break;
                    }
                    // Logged by the store; the other workloads still get their status.
                    Err(_) => continue,
                }
            }
            readable.push((target, key));
            if valkey_down {
                break;
            }
        }
        let ready = self
            .ready_replicas(computed.keys().cloned().collect(), &all)
            .await;
        // A deployment whose read failed adds 0; the term of a deployment is at least 0 (HA-10).
        let without_sidecar: u64 = computed
            .iter()
            .filter_map(|(key, found)| {
                let ready = *ready.get(key)?;
                let missing = match found.coverage.filter(|c| c.state != CoverageState::Unknown) {
                    Some(cov) => cov.uninjected.max(
                        ready
                            .saturating_sub(cov.active)
                            .saturating_sub(cov.other_mode),
                    ),
                    None => ready
                        .saturating_sub(found.pods)
                        .saturating_sub(found.other_pods),
                };
                Some(missing)
            })
            .sum();
        self.metrics
            .without_sidecar
            .set(i64::try_from(without_sidecar).unwrap_or(i64::MAX));
        let mut changed = Vec::new();
        for (target, key) in readable {
            // A failed read leaves the status of the deployment as it is.
            let (Some(found), Some(&ready_replicas)) = (computed.get(&key), ready.get(&key)) else {
                continue;
            };
            let mut mode = found.mode.clone();
            mode["readyReplicas"] = json!(ready_replicas);
            let cached = target
                .conditions
                .as_ref()
                .and_then(Condition::from_conditions);
            let applied = mode_applied(&ModeAppliedInput {
                mode: self.cache.effective(&key.0, &key.1).mode(),
                pods: found.pods,
                other_pods: found.other_pods,
                instances: found.instances,
                other_instances: found.other_instances,
                vm: found.has_vm,
                ready_replicas,
                discovery_pods: found.discovery_pods,
                coverage: found.coverage,
                generation: target.generation,
                cached: cached.as_ref(),
                now_ms,
            });
            if target.status.as_ref().map(defaulted) == Some(defaulted(&found.status))
                && target.mode_status.as_ref().map(defaulted_mode) == Some(defaulted_mode(&mode))
                && target.mock_status == found.mock
                && target.observed_generation == Some(applied.observed_generation)
                && cached.as_ref() == Some(&applied.condition)
            {
                continue;
            }
            let announce = cached.as_ref().is_none_or(|c| {
                c.status != applied.condition.status || c.reason != applied.condition.reason
            });
            changed.push(Change {
                target,
                status: found.status.clone(),
                mode,
                mock: found.mock.clone(),
                applied,
                announce,
            });
        }
        // At most APPLY_CONCURRENCY applies at once, each bounded by its own timeout.
        futures::stream::iter(changed)
            .for_each_concurrent(APPLY_CONCURRENCY, |change| async move {
                self.apply_one(&change).await;
            })
            .await;
    }

    async fn apply_one(&self, change: &Change) {
        let Change {
            target,
            status,
            mode,
            mock,
            applied,
            announce,
        } = change;
        let result = match tokio::time::timeout(
            self.apply_timeout,
            self.sink.apply(
                &target.namespace,
                &target.name,
                status,
                mode,
                mock.as_ref(),
                applied,
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(format!("no answer within {:?}", self.apply_timeout)),
        };
        let label = if result.is_ok() { "ok" } else { "error" };
        self.metrics
            .updates
            .get_or_create(&vec![("result".to_string(), label.to_string())])
            .inc();
        match result {
            Ok(()) if *announce => tracing::info!(
                namespace = target.namespace,
                workload = target.name,
                deployment = target.deployment,
                mode = mode["mode"].as_str().unwrap_or_default(),
                status = applied.condition.status.as_str(),
                reason = applied.condition.reason,
                "mode applied changed"
            ),
            Ok(()) => {}
            Err(error) => tracing::warn!(
                namespace = target.namespace,
                workload = target.name,
                error,
                "status apply failed"
            ),
        }
    }

    /// Passes every `interval`, for ever.
    pub async fn run(self, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
            self.tick(now_ms).await;
        }
    }
}

#[cfg(test)]
mod tests;
