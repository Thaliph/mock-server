//! `MimicWorkload` status (spec §7.4): every `MIMIC_STATUS_INTERVAL` the status of each
//! workload of the cache is computed from the store and applied when it differs.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use kube::api::{Api, ApiResource, DynamicObject, GroupVersionKind, Patch, PatchParams};
use mimic_core::discovery::status::discovery;
use mimic_core::mock::{Applied, Condition, ModeAppliedInput, convergence, mode_applied};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;
use serde_json::{Value, json};

use tokio::sync::OnceCell;

use crate::store::{ReadError, Store};
use crate::workloads::WorkloadCache;

type Labels = Vec<(String, String)>;

/// `mimic_status_updates_total`, `mimic_status_deployment_reads_total` and
/// `mimic_store_deployments`.
#[derive(Clone, Default)]
pub struct StatusMetrics {
    updates: Family<Labels, Counter>,
    reads: Family<Labels, Counter>,
    deployments: Gauge,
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
        let _ = (&self.client, namespace, deployment);
        Box::pin(async move { unimplemented!() })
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
fn status_body(name: &str, discovery: &Value, mode: &Value, applied: &Applied) -> Value {
    let _ = (name, discovery, mode, applied);
    unimplemented!()
}

impl StatusSink for KubeSink {
    fn apply<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
        discovery: &'a Value,
        mode: &'a Value,
        applied: &'a Applied,
    ) -> ApplyFuture<'a> {
        Box::pin(async move {
            let client = self.client.get().ok_or("no Kubernetes client yet")?;
            let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
                "mimic.platform.io",
                "v1alpha1",
                "MimicWorkload",
            ));
            let api = Api::<DynamicObject>::namespaced_with(client.clone(), namespace, &resource);
            let body = status_body(name, discovery, mode, applied);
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
}

impl Reconciler {
    /// One read of `deployments/status`, bounded by `read_timeout` and counted.
    pub async fn read(&self, namespace: &str, deployment: &str) -> Result<Ready, String> {
        let _ = (namespace, deployment);
        unimplemented!()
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
        // One read per deployment, however many workloads name it.
        let mut computed: BTreeMap<(String, String), (Value, Value)> = BTreeMap::new();
        let mut changed = Vec::new();
        for target in self.cache.targets() {
            let key = (target.namespace.clone(), target.deployment.clone());
            let (status, mode) = match computed.get(&key) {
                Some(found) => found.clone(),
                None => {
                    let read = match self.store.status_input(&key.0, &key.1).await {
                        Ok((meta, pods)) => self
                            .store
                            .pulls(&key.0, &key.1)
                            .await
                            .map(|pulls| (meta, pods, pulls)),
                        Err(e) => Err(e),
                    };
                    match read {
                        Ok((meta, pods, pulls)) => {
                            self.down.store(false, Ordering::SeqCst);
                            let status = discovery(meta.as_ref(), &pods, window_ms, now_ms);
                            let effective = self.cache.effective(&key.0, &key.1).mode();
                            let found = convergence(effective, &pulls, window_ms, now_ms);
                            self.store
                                .pulls_unreadable(&key.0, &key.1, found.unreadable);
                            let mode = json!({
                                "mode": effective.as_str(),
                                "pods": found.pods,
                                "otherPods": found.other_pods,
                                "readyReplicas": 0,
                            });
                            computed.insert(key, (status.clone(), mode.clone()));
                            (status, mode)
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
            };
            if target.status.as_ref().map(defaulted) == Some(defaulted(&status))
                && target.mode_status.as_ref().map(defaulted_mode) == Some(defaulted_mode(&mode))
            {
                continue;
            }
            let applied = mode_applied(&ModeAppliedInput {
                mode: self
                    .cache
                    .effective(&target.namespace, &target.deployment)
                    .mode(),
                pods: mode["pods"].as_u64().unwrap_or(0),
                other_pods: mode["otherPods"].as_u64().unwrap_or(0),
                ready_replicas: 0,
                discovery_pods: status["pods"].as_u64().unwrap_or(0),
                generation: target.generation,
                cached: target
                    .conditions
                    .as_ref()
                    .and_then(Condition::from_conditions)
                    .as_ref(),
                now_ms,
            });
            changed.push((target, status, mode, applied));
        }
        // At most APPLY_CONCURRENCY applies at once, each bounded by its own timeout.
        futures::stream::iter(changed)
            .for_each_concurrent(
                APPLY_CONCURRENCY,
                |(target, status, mode, applied)| async move {
                    self.apply_one(&target, &status, &mode, &applied).await;
                },
            )
            .await;
    }

    async fn apply_one(
        &self,
        target: &crate::workloads::Target,
        status: &Value,
        mode: &Value,
        applied: &Applied,
    ) {
        let result = match tokio::time::timeout(
            self.apply_timeout,
            self.sink
                .apply(&target.namespace, &target.name, status, mode, applied),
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
        if let Err(error) = result {
            tracing::warn!(
                namespace = target.namespace,
                workload = target.name,
                error,
                "status apply failed"
            );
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
