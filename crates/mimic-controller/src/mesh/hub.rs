//! The hub of the mesh view (spec §7.2, §7.9): the objects the watches deliver, the snapshot
//! published after a debounce, the views built from it, cached and long-polled.
//!
//! The view itself is `mimic_core::mesh::view::build`, a pure function; nothing here decides
//! what a sidecar may see. What the hub adds is time: coalescing of changes, a cache bounded in
//! bytes, and held requests with a budget of their own.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use mimic_core::Mode;
use mimic_core::discovery::egress::matches_etag;
use mimic_core::gateway::attach::{Attached, attach};
use mimic_core::gateway::view as gateway_view;
use mimic_core::mesh::input::{
    Config, EndpointSlice, ParentGateway, ReferenceGrant, Route, Service, Snapshot, TargetKind,
};
use mimic_core::mesh::policy::Winners;
use mimic_core::mesh::route::compile;
#[cfg(test)]
use mimic_core::mesh::view::FORMAT;
use mimic_core::mesh::view::{Limits, build_format};
use prometheus_client::metrics::gauge::Gauge;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use super::config::MeshConfig;
use super::convert::{ConfigObserved, Key, RouteObserved};
use super::metrics::{MeshMetrics, label};
use super::pods::Pod;
use super::table::Table;

/// The longest wait between two publications while changes keep arriving.
const MAX_DEBOUNCE: Duration = Duration::from_secs(1);

/// The views built at the same time. A build uses one CPU for the whole of it: the webhook, the
/// sidecar API and the probes need the others.
const MAX_BUILDS: usize = 2;

/// What a watch delivers, as `kube::runtime::watcher::Event` does.
#[derive(Debug, Clone, PartialEq)]
pub enum Event<T> {
    /// A (re)list starts.
    Init,
    InitApply(Key, T),
    /// The (re)list is complete: it replaces what the watch held.
    InitDone,
    Apply(Key, T),
    Delete(Key),
}

impl<A, B> Event<(A, B)> {
    /// The two halves of an event on a pair.
    pub fn split(self) -> (Event<A>, Event<B>) {
        match self {
            Event::Init => (Event::Init, Event::Init),
            Event::InitApply(k, (a, b)) => (Event::InitApply(k.clone(), a), Event::InitApply(k, b)),
            Event::InitDone => (Event::InitDone, Event::InitDone),
            Event::Apply(k, (a, b)) => (Event::Apply(k.clone(), a), Event::Apply(k, b)),
            Event::Delete(k) => (Event::Delete(k.clone()), Event::Delete(k)),
        }
    }
}

#[derive(Default)]
struct Tables {
    services: Table<Service>,
    slices: Table<EndpointSlice>,
    configs: Table<Config>,
    /// What the cluster holds of the status of each config: not part of a view, as `route_status`.
    config_status: Table<ConfigObserved>,
    deployments: Table<()>,
    /// Part of view readiness from step 11 (`MTL-39`).
    pods: Table<Pod>,
    grants: Table<ReferenceGrant>,
    /// The `ReferenceGrant` CRD is not installed: nobody consents.
    grants_absent: bool,
    routes: Table<Route>,
    /// What the cluster holds of the status of each route: not part of a view, so a change of it
    /// builds none.
    route_status: Table<RouteObserved>,
    /// The `HTTPRoute` CRD is installed: `None` until the first look.
    gateway_api: Option<bool>,
    /// The `Gateway` CRD is installed: `None` until the first look, and always with the gateway
    /// off (§7.10).
    gateway_crd: Option<bool>,
    /// The Gateways of mimic classes in the listed namespaces, sorted by `(namespace, name)`.
    gateways: Vec<ParentGateway>,
    /// `gateway::Reconciler` listed Gateways at least once (cleared when CRD disappears).
    gateways_synced: bool,
}

impl Tables {
    /// A Gateway API kind looked at is not installed.
    fn gateway_api_absent(&self) -> bool {
        self.gateway_api == Some(false) || self.gateway_crd == Some(false)
    }

    fn synced(&self) -> bool {
        self.services.synced
            && self.slices.synced
            && self.configs.synced
            && self.deployments.synced
            && self.pods.synced
            && (self.grants.synced || self.grants_absent)
            && (self.routes.synced || self.gateway_api == Some(false))
    }
}

/// What views are built from: a snapshot of the objects, and the winning `MimicConfig` of each
/// Deployment (for the cache key).
pub struct Published {
    /// 0 until the first publication.
    pub epoch: u64,
    /// Every list was complete when it was taken.
    pub synced: bool,
    /// Every Gateway list in `gateway::Reconciler` completed at least once.
    pub gateways_synced: bool,
    pub gateway_crd: Option<bool>,
    pub snapshot: Snapshot,
    pub attached: Arc<Attached>,
    own: BTreeMap<Key, (String, i64)>,
}

/// A built view, shared between the deployments with the same inputs.
pub struct Entry {
    pub etag: String,
    pub json: String,
    gzip: OnceLock<Vec<u8>>,
    /// The gzip copy was counted in the cache (see [`Hub::compress`]).
    charged: std::sync::atomic::AtomicBool,
}

impl Entry {
    /// What it weighs in the cache: the view, and its gzip copy once that is counted.
    fn cost(&self) -> u64 {
        let zipped = if self.charged.load(std::sync::atomic::Ordering::SeqCst) {
            self.gzip.get().map_or(0, Vec::len)
        } else {
            0
        };
        (self.json.len() + zipped) as u64
    }

    /// The view, gzip-compressed; go through [`Hub::compress`] first so that the cache counts it.
    pub fn gzip(&self) -> &[u8] {
        self.gzip.get_or_init(|| {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            // Into memory: neither step can fail.
            let _ = encoder.write_all(self.json.as_bytes());
            encoder.finish().unwrap_or_default()
        })
    }
}

/// What the hub needs of a mesh view or a gateway view that was built.
struct Built {
    etag: String,
    json: String,
    truncated: usize,
    identities_truncated: usize,
    skipped: Vec<String>,
    skipped_routes: Vec<String>,
}

macro_rules! built {
    ($view:expr) => {{
        let view = $view;
        Built {
            etag: view.etag,
            json: view.json,
            truncated: view.truncated,
            identities_truncated: view.identities_truncated,
            skipped: view.skipped,
            skipped_routes: view.skipped_routes,
        }
    }};
}

/// What a request for a view is answered with.
pub enum Answer {
    View(Arc<Entry>),
    /// The `If-None-Match` held the current `ETag` until the timeout.
    NotModified(String),
    /// The watch budget is spent.
    Busy,
    /// The watches have not listed everything yet.
    NotReady,
    /// The Gateway is not in the published snapshot, or is not accepted.
    NotFound,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CacheKey {
    Mesh {
        namespace: String,
        mode: Mode,
        format: u32,
        own: Option<(String, i64)>,
    },
    Gateway {
        namespace: String,
        name: String,
        format: u32,
    },
}

struct Slot {
    epoch: u64,
    entry: Arc<Entry>,
    used: u64,
}

#[derive(Default)]
struct Cache {
    slots: BTreeMap<CacheKey, Slot>,
    bytes: u64,
    tick: u64,
}

/// The held requests of each pod and of each namespace (spec §7.2, MSH-80). Default per-pod cap
/// 2 leaves room for one overlap when a StatefulSet pod restarts with the same name.
#[derive(Default)]
struct Holds {
    pods: BTreeMap<(String, String), usize>,
    namespaces: BTreeMap<String, usize>,
}

/// One held request in the counts of its pod and namespace; they go down when it is dropped,
/// whatever way the request ends (answered, timed out, cancelled).
struct Share {
    holds: Arc<Mutex<Holds>>,
    namespace: String,
    pod: String,
}

impl Share {
    /// Counts a held request of `pod` of `namespace`, unless either is at its cap.
    fn take(
        holds: &Arc<Mutex<Holds>>,
        namespace: &str,
        pod: &str,
        per_pod: usize,
        per_namespace: usize,
    ) -> Option<Share> {
        let mut counts = lock(holds);
        let in_namespace = counts.namespaces.get(namespace).copied().unwrap_or(0);
        let key = (namespace.to_string(), pod.to_string());
        let in_pod = counts.pods.get(&key).copied().unwrap_or(0);
        if in_pod >= per_pod || in_namespace >= per_namespace {
            return None;
        }
        counts.pods.insert(key, in_pod + 1);
        counts
            .namespaces
            .insert(namespace.to_string(), in_namespace + 1);
        Some(Share {
            holds: holds.clone(),
            namespace: namespace.to_string(),
            pod: pod.to_string(),
        })
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let mut counts = lock(&self.holds);
        let key = (self.namespace.clone(), self.pod.clone());
        if let Some(n) = counts.pods.get_mut(&key) {
            *n -= 1;
            if *n == 0 {
                counts.pods.remove(&key);
            }
        }
        if let Some(n) = counts.namespaces.get_mut(&self.namespace) {
            *n -= 1;
            if *n == 0 {
                counts.namespaces.remove(&self.namespace);
            }
        }
    }
}

/// A held request: it holds a share of the watch budget and counts in `mimic_mesh_watches`.
struct Watch {
    _permit: OwnedSemaphorePermit,
    _share: Share,
    gauge: Gauge,
}

impl Watch {
    fn new(permit: OwnedSemaphorePermit, share: Share, gauge: Gauge) -> Watch {
        gauge.inc();
        Watch {
            _permit: permit,
            _share: share,
            gauge,
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.gauge.dec();
    }
}

/// A view being built: leaves the map of gates when it ends, nobody else waiting.
struct Gate<'a> {
    hub: &'a Hub,
    key: CacheKey,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for Gate<'_> {
    fn drop(&mut self) {
        let mut gates = lock(&self.hub.gates);
        // The map and this guard hold it: nobody waits.
        if Arc::strong_count(&self.lock) == 2 {
            gates.remove(&self.key);
        }
    }
}

pub struct Hub {
    config: MeshConfig,
    metrics: MeshMetrics,
    tables: Mutex<Tables>,
    /// Counts the changes; the debouncer waits on it.
    dirty: watch::Sender<u64>,
    published: watch::Sender<Arc<Published>>,
    /// Counts the changes of the observed route statuses; the status writer waits on it.
    observed: watch::Sender<u64>,
    /// The same for the configs.
    observed_configs: watch::Sender<u64>,
    cache: Mutex<Cache>,
    /// One lock per view being built: the others of that key wait for it, the other keys do not.
    gates: Mutex<BTreeMap<CacheKey, Arc<tokio::sync::Mutex<()>>>>,
    /// A permit for each view being built ([`MAX_BUILDS`]).
    builds: Arc<Semaphore>,
    watches: Arc<Semaphore>,
    holds: Arc<Mutex<Holds>>,
    /// When each pod was last answered a `200` view, for the pacing of spec §7.2; the entries older
    /// than the interval are dropped when another is written.
    answered: Mutex<BTreeMap<(String, String), tokio::time::Instant>>,
    /// What one namespace may hold: its share of the budget, at least the per-pod cap.
    namespace_cap: usize,
    closed: watch::Sender<bool>,
}

/// The newest publication; the guard of the channel does not live across an await.
fn latest(changes: &mut watch::Receiver<Arc<Published>>) -> Arc<Published> {
    changes.borrow_and_update().clone()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

macro_rules! feeder {
    ($name:ident, $table:ident, $value:ty) => {
        pub fn $name(&self, event: Event<$value>) {
            if lock(&self.tables).$table.feed(event) {
                self.dirty();
            }
        }
    };
}

impl Hub {
    pub fn new(config: MeshConfig, metrics: MeshMetrics) -> Arc<Hub> {
        let watches = Arc::new(Semaphore::new(config.max_watches));
        let namespace_cap = (config.max_watches * config.watch_namespace_percent / 100)
            .max(config.max_watches_per_pod)
            .min(config.max_watches);
        Arc::new(Hub {
            config,
            metrics,
            tables: Mutex::default(),
            dirty: watch::channel(0).0,
            published: watch::channel(Arc::new(Published {
                epoch: 0,
                synced: false,
                gateways_synced: false,
                gateway_crd: None,
                snapshot: Snapshot::default(),
                attached: Arc::new(attach(&Snapshot::default())),
                own: BTreeMap::new(),
            }))
            .0,
            observed: watch::channel(0).0,
            observed_configs: watch::channel(0).0,
            cache: Mutex::default(),
            gates: Mutex::default(),
            builds: Arc::new(Semaphore::new(MAX_BUILDS)),
            watches,
            holds: Arc::default(),
            answered: Mutex::default(),
            namespace_cap,
            closed: watch::channel(false).0,
        })
    }

    feeder!(feed_services, services, Service);
    feeder!(feed_slices, slices, EndpointSlice);
    feeder!(feed_configs, configs, Config);
    feeder!(feed_deployments, deployments, ());

    /// Format 2 views read the pod cache, so a change marks the hub dirty (`MTL-39`).
    pub fn feed_pods(&self, event: Event<Pod>) {
        let changed = {
            let mut tables = lock(&self.tables);
            let changed = tables.pods.feed(event);
            if changed {
                self.count("pod", tables.pods.items.len());
            }
            changed
        };
        if changed {
            self.dirty();
        }
    }

    /// The pod of the cache with these three values. `None` also before the first complete list.
    pub fn pod(&self, namespace: &str, name: &str, uid: &str) -> Option<Pod> {
        let tables = lock(&self.tables);
        let pod = tables
            .pods
            .items
            .get(&(namespace.to_string(), name.to_string()))?;
        (pod.uid == uid).then(|| pod.clone())
    }

    /// Non-terminated pods of `namespace`/`deployment` in the pod cache, ordered by name (#966).
    /// Returns `(false, [])` until the pod cache has completed its first full list.
    pub fn expected_pods(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> (bool, Vec<mimic_core::mock::ExpectedPod>) {
        let tables = lock(&self.tables);
        if !tables.pods.synced {
            return (false, Vec::new());
        }
        let pods = tables
            .pods
            .items
            .iter()
            .filter(|((ns, _), pod)| {
                ns == namespace && pod.deployment.as_deref() == Some(deployment)
            })
            .map(|((_, name), pod)| mimic_core::mock::ExpectedPod {
                name: name.clone(),
                uid: pod.uid.clone(),
                injected: pod.injected,
            })
            .collect();
        (true, pods)
    }

    /// `mimic_mesh_objects`.
    fn count(&self, kind: &str, n: usize) {
        self.metrics
            .objects
            .get_or_create(&label("kind", kind))
            .set(i64::try_from(n).unwrap_or(i64::MAX));
    }

    pub fn feed_grants(&self, event: Event<ReferenceGrant>) {
        let changed = {
            let mut tables = lock(&self.tables);
            let was_absent = std::mem::take(&mut tables.grants_absent);
            tables.grants.feed(event) || was_absent
        };
        if changed {
            self.dirty();
        }
    }

    /// The `ReferenceGrant` CRD is not installed (or no longer): nobody consents.
    pub fn grants_absent(&self) {
        let changed = {
            let mut tables = lock(&self.tables);
            let changed = !tables.grants_absent;
            tables.grants = Table::default();
            tables.grants_absent = true;
            changed
        };
        if changed {
            self.dirty();
        }
    }

    pub fn feed_routes(&self, event: Event<Route>) {
        let changed = {
            let mut tables = lock(&self.tables);
            let was_absent = tables.gateway_api == Some(false);
            self.presence(&mut tables, |t| t.gateway_api = Some(true));
            tables.routes.feed(event) || was_absent
        };
        if changed {
            self.dirty();
        }
    }

    /// Active mesh `HTTPRoute` mirrors defined in `namespace` or targeting a parent Service in
    /// `namespace`, sorted deterministically (`<route_ns>/<route_name>-><mirror_ns>/<mirror_name>`).
    pub fn active_mirrors(&self, namespace: &str) -> Vec<String> {
        let mut found = BTreeSet::new();
        let tables = lock(&self.tables);
        for route in tables.routes.items.values() {
            let affects_ns = route.namespace == namespace
                || route.parents.iter().any(|p| {
                    p.kind == "Service"
                        && p.namespace.as_deref().unwrap_or(&route.namespace) == namespace
                });
            if !affects_ns {
                continue;
            }
            for rule in &route.rules {
                for filter in &rule.filters {
                    if let Some(mirror) = &filter.request_mirror {
                        let mirror_ns = mirror.namespace.as_deref().unwrap_or(&route.namespace);
                        found.insert(format!(
                            "{}/{}->{mirror_ns}/{}",
                            route.namespace, route.name, mirror.name
                        ));
                    }
                }
            }
        }
        found.into_iter().collect()
    }

    /// What the cluster holds of a config's status (CRV-03), fed by the same watch as the config.
    pub fn feed_config_status(&self, event: Event<ConfigObserved>) {
        if lock(&self.tables).config_status.feed(event) {
            self.observed_configs.send_modify(|n| *n += 1);
        }
    }

    /// What the cluster holds of the status of config `key`.
    pub fn observed_config(&self, key: &Key) -> Option<ConfigObserved> {
        lock(&self.tables).config_status.items.get(key).cloned()
    }

    /// Counts the changes of the observed config statuses; the status writer waits on it.
    pub fn config_changes(&self) -> watch::Receiver<u64> {
        self.observed_configs.subscribe()
    }

    /// What the cluster holds of a route's status (RTE-14), fed by the same watch as the route.
    pub fn feed_route_status(&self, event: Event<RouteObserved>) {
        if lock(&self.tables).route_status.feed(event) {
            self.observed.send_modify(|n| *n += 1);
        }
    }

    /// What the cluster holds of the status of route `key`.
    pub fn observed_route(&self, key: &Key) -> Option<RouteObserved> {
        lock(&self.tables).route_status.items.get(key).cloned()
    }

    /// Counts the changes of the observed route statuses; the status writer waits on it.
    pub fn route_changes(&self) -> watch::Receiver<u64> {
        self.observed.subscribe()
    }

    /// `mimic_mesh_route_status_total`.
    pub fn count_route_status(&self, result: &str) {
        self.metrics
            .route_status
            .get_or_create(&label("result", result))
            .inc();
    }

    /// The `HTTPRoute` CRD is not installed (or no longer): there are no routes. Logged once per
    /// change, not once per look.
    pub fn routes_absent(&self) {
        let changed = {
            let mut tables = lock(&self.tables);
            let changed = tables.gateway_api != Some(false);
            tables.routes = Table::default();
            tables.route_status = Table::default();
            self.presence(&mut tables, |t| t.gateway_api = Some(false));
            changed
        };
        if changed {
            self.dirty();
        }
    }

    /// The `Gateway` CRD is installed or not (§7.10). Clearing a missing CRD empties `gateways`.
    pub fn gateway_crd(&self, present: bool) {
        let changed = {
            let mut tables = lock(&self.tables);
            self.presence(&mut tables, |t| t.gateway_crd = Some(present));
            if !present && (!tables.gateways.is_empty() || tables.gateways_synced) {
                tables.gateways.clear();
                tables.gateways_synced = false;
                true
            } else {
                false
            }
        };
        if changed {
            self.dirty();
        }
    }

    /// Applies a change of presence of a Gateway API kind: `mimic_mesh_gateway_api_present` is 1
    /// when no kind looked at is absent. Logged once per change of that, not once per look.
    fn presence(&self, tables: &mut Tables, change: impl FnOnce(&mut Tables)) {
        let was_absent = tables.gateway_api_absent();
        change(tables);
        let absent = tables.gateway_api_absent();
        if absent && !was_absent {
            tracing::warn!("gateway api crds missing");
        } else if was_absent && !absent {
            tracing::info!("gateway api crds found");
        }
        self.metrics.gateway_api_present.set(i64::from(!absent));
    }

    /// Something a view depends on changed (an object, a mode).
    pub fn dirty(&self) {
        self.dirty.send_modify(|n| *n += 1);
    }

    #[cfg(test)]
    pub fn metrics(&self) -> &MeshMetrics {
        &self.metrics
    }

    pub fn published(&self) -> Arc<Published> {
        self.published.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<Published>> {
        self.published.subscribe()
    }

    /// Ends the held requests (the process is stopping).
    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    /// Takes the snapshot of what the watches hold now and publishes it: the held requests
    /// look at their view again.
    pub fn publish_now(&self) {
        let (snapshot, synced, gateways_synced, gateway_crd) = {
            let t = lock(&self.tables);
            let grants = (!t.grants_absent).then(|| t.grants.items.values().cloned().collect());
            self.count("service", t.services.items.len());
            self.count("endpointslice", t.slices.items.len());
            self.count("mimicconfig", t.configs.items.len());
            self.count("referencegrant", t.grants.items.len());
            self.count("httproute", t.routes.items.len());
            self.count("deployment", t.deployments.items.len());
            let snapshot = Snapshot {
                cluster: self.config.cluster.clone(),
                services: t.services.items.values().cloned().collect(),
                slices: t.slices.items.values().cloned().collect(),
                configs: t.configs.items.values().cloned().collect(),
                grants,
                routes: t.routes.items.values().cloned().collect(),
                deployments: t.deployments.items.keys().cloned().collect(),
                gateways: t.gateways.clone(),
                pods: t
                    .pods
                    .items
                    .iter()
                    .map(|((ns, name), pod)| pod.to_input(ns, name))
                    .collect(),
                tls_mode: self.config.tls_mode,
            };
            (snapshot, t.synced(), t.gateways_synced, t.gateway_crd)
        };
        let attached = Arc::new(attach(&snapshot));
        self.count_routes(&snapshot);
        let winners = Winners::new(&snapshot.configs);
        let targets: BTreeSet<Key> = snapshot
            .configs
            .iter()
            .flat_map(|c| {
                c.targets
                    .iter()
                    .filter(|t| t.kind == TargetKind::Deployment)
                    .map(|t| (c.namespace.clone(), t.name.clone()))
            })
            .collect();
        let own = targets
            .into_iter()
            .filter_map(|(ns, name)| {
                let w = winners.get(TargetKind::Deployment, &ns, &name)?;
                Some(((ns, name), (w.name.clone(), w.generation)))
            })
            .collect();
        self.published.send_modify(|current| {
            *current = Arc::new(Published {
                epoch: current.epoch + 1,
                synced,
                gateways_synced,
                gateway_crd,
                snapshot,
                attached,
                own,
            });
        });
    }

    /// Replaces the published Gateway list from `gateway::Reconciler`, marking `dirty` only when
    /// the sorted list or sync state changed (prevents status-write feedback loops, GW-48).
    pub fn set_gateways(&self, mut gateways: Vec<ParentGateway>) {
        gateways.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
        let changed = {
            let mut tables = lock(&self.tables);
            if tables.gateways_synced && tables.gateways == gateways {
                false
            } else {
                tables.gateways = gateways;
                tables.gateways_synced = true;
                true
            }
        };
        if changed {
            self.dirty();
        }
    }

    #[cfg(test)]
    pub async fn gateway_view(
        &self,
        published: &Arc<Published>,
        namespace: &str,
        name: &str,
    ) -> Option<Arc<Entry>> {
        self.gateway_view_format(published, namespace, name, FORMAT)
            .await
    }

    pub async fn gateway_view_format(
        &self,
        published: &Arc<Published>,
        namespace: &str,
        name: &str,
        format: u32,
    ) -> Option<Arc<Entry>> {
        let key = CacheKey::Gateway {
            namespace: namespace.to_string(),
            name: name.to_string(),
            format,
        };
        let gateway_id = format!("{namespace}/{name}");
        self.view_or_build(
            key,
            published,
            move |published, _| {
                let (snapshot, attached) = (&published.snapshot, &published.attached);
                let view = gateway_view::build_format(snapshot, attached, &gateway_id, format)?;
                Some(built!(view))
            },
            |built| {
                tracing::warn!(
                    namespace,
                    gateway = name,
                    left_out = built.truncated,
                    skipped = built.skipped.join(","),
                    routes = built.skipped_routes.join(","),
                    "gateway view truncated"
                );
            },
            |entry| {
                tracing::info!(
                    namespace,
                    gateway = name,
                    etag = %entry.etag,
                    "gateway view changed"
                );
            },
        )
        .await
    }

    #[cfg(test)]
    pub async fn answer_gateway(
        &self,
        namespace: &str,
        pod: &str,
        gateway: &str,
        held: &[&str],
        on_hold: &(dyn Fn() + Send + Sync),
    ) -> Answer {
        self.answer_gateway_format(namespace, pod, gateway, FORMAT, held, on_hold)
            .await
    }

    pub async fn answer_gateway_format(
        &self,
        namespace: &str,
        pod: &str,
        gateway: &str,
        format: u32,
        held: &[&str],
        on_hold: &(dyn Fn() + Send + Sync),
    ) -> Answer {
        self.answer_with(namespace, pod, held, on_hold, |published| async move {
            check_gateway(&published, namespace, gateway)?;
            self.gateway_view_format(&published, namespace, gateway, format)
                .await
                .ok_or(Answer::NotFound)
        })
        .await
    }

    /// `mimic_mesh_routes`: the routes with a Service parent, programmed or not.
    fn count_routes(&self, snapshot: &Snapshot) {
        let (mut programmed, mut unsupported) = (0, 0);
        for route in &snapshot.routes {
            if !route
                .parents
                .iter()
                .any(|p| p.group.is_empty() && p.kind == "Service")
            {
                continue;
            }
            if compile(route, &snapshot.services, snapshot.grants.as_deref()).programmed {
                programmed += 1;
            } else {
                unsupported += 1;
            }
        }
        for (state, n) in [("programmed", programmed), ("unsupported", unsupported)] {
            self.metrics
                .routes
                .get_or_create(&label("state", state))
                .set(n);
        }
    }

    /// Publishes the changes, coalesced: the debounce after a quiet period, doubled up to one
    /// second while changes keep arriving (spec §7.2).
    pub async fn run(self: Arc<Hub>) {
        let mut dirty = self.dirty.subscribe();
        let ceiling = MAX_DEBOUNCE.max(self.config.debounce);
        loop {
            if dirty.changed().await.is_err() {
                return;
            }
            let mut wait = self.config.debounce;
            loop {
                dirty.mark_unchanged();
                tokio::time::sleep(wait).await;
                let busy = dirty.has_changed().unwrap_or(false);
                dirty.mark_unchanged();
                self.publish_now();
                if !busy {
                    break;
                }
                wait = (wait * 2).min(ceiling);
                // A change within the next wait: the stream goes on, and so does the doubling.
                if !matches!(
                    tokio::time::timeout(wait, dirty.changed()).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        }
    }

    /// The view of `deployment` of `namespace`, built or cached.
    async fn view(
        &self,
        published: &Arc<Published>,
        namespace: &str,
        deployment: &str,
        mode: Mode,
        format: u32,
    ) -> Arc<Entry> {
        let own = published
            .own
            .get(&(namespace.to_string(), deployment.to_string()))
            .cloned();
        let key = CacheKey::Mesh {
            namespace: namespace.to_string(),
            mode,
            format,
            own,
        };
        let (ns, name) = (namespace.to_string(), deployment.to_string());
        self.view_or_build(
            key,
            published,
            move |published, limits| {
                let snapshot = &published.snapshot;
                let view = build_format(snapshot, &ns, &name, mode, limits, format);
                Some(built!(view))
            },
            |built| {
                tracing::warn!(
                    namespace,
                    deployment,
                    left_out = built.truncated,
                    skipped = built.skipped.join(","),
                    routes = built.skipped_routes.join(","),
                    "mesh view truncated"
                );
            },
            |entry| {
                tracing::info!(
                    namespace,
                    mode = mode.as_str(),
                    etag = %entry.etag,
                    "mesh view changed"
                );
            },
        )
        .await
        .expect("mesh view always builds")
    }

    /// The cached view of `key`, else the one that `build` makes from `published`. `None`: there
    /// is no such view.
    async fn view_or_build(
        &self,
        key: CacheKey,
        published: &Arc<Published>,
        build: impl FnOnce(&Published, &Limits) -> Option<Built> + Send + 'static,
        warn_truncated: impl FnOnce(&Built),
        on_change: impl FnOnce(&Entry),
    ) -> Option<Arc<Entry>> {
        let epoch = published.epoch;
        if let Some(entry) = self.cached(&key, epoch) {
            return Some(entry);
        }
        let gate_lock = self.gate_of(&key);
        let gate = Gate {
            hub: self,
            key: key.clone(),
            lock: gate_lock,
        };
        // Waits without blocking a worker; the gate leaves the map when this ends, also on a panic.
        let _building = gate.lock.lock().await;
        // Another request may have built it while this one waited.
        if let Some(entry) = self.cached(&key, epoch) {
            return Some(entry);
        }
        let Some((built, took)) = self.build(published, build).await else {
            let mut cache = lock(&self.cache);
            if let Some(old) = cache.slots.remove(&key) {
                cache.bytes = cache.bytes.saturating_sub(old.entry.cost());
                self.metrics
                    .cache_bytes
                    .set(i64::try_from(cache.bytes).unwrap_or(i64::MAX));
            }
            return None;
        };
        let entry = self.record_built(built, took, warn_truncated);
        let changed = {
            let mut cache = lock(&self.cache);
            cache.tick += 1;
            let tick = cache.tick;
            self.admit(&mut cache, key, epoch, tick, &entry)
        };
        if changed {
            on_change(&entry);
        }
        Some(entry)
    }

    fn gate_of(&self, key: &CacheKey) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.gates).entry(key.clone()).or_default().clone()
    }

    fn cached(&self, key: &CacheKey, epoch: u64) -> Option<Arc<Entry>> {
        let mut cache = lock(&self.cache);
        cache.tick += 1;
        let tick = cache.tick;
        // A request that waited for a build can hold an older publication: it gets the newer view,
        // and does not put the older one back.
        let slot = cache
            .slots
            .get_mut(key)
            .filter(|slot| slot.epoch >= epoch)?;
        slot.used = tick;
        Some(slot.entry.clone())
    }

    /// Runs `build` on a blocking thread, and says how long it took. A large view takes seconds:
    /// on a worker, it would stop the requests of the webhook, whose timeout is 2 s.
    async fn build(
        &self,
        published: &Arc<Published>,
        build: impl FnOnce(&Published, &Limits) -> Option<Built> + Send + 'static,
    ) -> Option<(Built, Duration)> {
        let permit = self.builds.clone().acquire_owned().await;
        let (published, limits) = (published.clone(), self.config.limits.clone());
        let task = tokio::task::spawn_blocking(move || {
            // Until the end of the build, also when the request that asked for it is gone. What the
            // build reads goes first.
            let _permit = permit;
            let (published, limits) = (published, limits);
            let started = Instant::now();
            build(&published, &limits).map(|built| (built, started.elapsed()))
        });
        match task.await {
            Ok(built) => built,
            Err(error) => match error.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                // The runtime stops before the build started: this request ends with it.
                Err(_) => std::future::pending().await,
            },
        }
    }

    /// Counts a build, and makes the entry of its view.
    fn record_built(
        &self,
        built: Built,
        took: Duration,
        warn_truncated: impl FnOnce(&Built),
    ) -> Arc<Entry> {
        self.metrics.build_duration.observe(took.as_secs_f64());
        let truncated = built.truncated as u64;
        let result = if truncated > 0 { "truncated" } else { "ok" };
        self.metrics
            .builds
            .get_or_create(&label("result", result))
            .inc();
        if truncated > 0 {
            self.metrics.truncated.inc_by(truncated);
            warn_truncated(&built);
        }
        let identities_truncated = built.identities_truncated as u64;
        if identities_truncated > 0 {
            self.metrics
                .identities_truncated
                .inc_by(identities_truncated);
        }
        Arc::new(Entry {
            etag: built.etag,
            json: built.json,
            gzip: OnceLock::new(),
            charged: Default::default(),
        })
    }

    /// Caches a view, least recently used out first; a view over the whole budget is not cached.
    /// Returns true when `entry.etag` differs from the previously cached slot (or none existed).
    fn admit(
        &self,
        cache: &mut Cache,
        key: CacheKey,
        epoch: u64,
        tick: u64,
        entry: &Arc<Entry>,
    ) -> bool {
        let changed = cache.slots.remove(&key).is_none_or(|old| {
            cache.bytes = cache.bytes.saturating_sub(old.entry.cost());
            old.entry.etag != entry.etag
        });
        let size = entry.cost();
        if size <= self.config.cache_bytes {
            self.make_room(cache, size, None);
            cache.bytes += size;
            cache.slots.insert(
                key,
                Slot {
                    epoch,
                    entry: entry.clone(),
                    used: tick,
                },
            );
        }
        self.metrics
            .cache_bytes
            .set(i64::try_from(cache.bytes).unwrap_or(i64::MAX));
        changed
    }

    /// Evicts the least recently used slots (not `keep`) until `size` more bytes fit.
    fn make_room(&self, cache: &mut Cache, size: u64, keep: Option<&CacheKey>) {
        while cache.bytes + size > self.config.cache_bytes {
            let Some(oldest) = cache
                .slots
                .iter()
                .filter(|(key, _)| Some(*key) != keep)
                .min_by_key(|(_, slot)| slot.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(slot) = cache.slots.remove(&oldest) {
                cache.bytes = cache.bytes.saturating_sub(slot.entry.cost());
            }
        }
    }

    /// Compresses a view for a sidecar that accepts gzip, and counts the copy in the cache budget
    /// while the view is cached (a copy of a view that is not cached lives with its answer).
    pub fn compress(&self, entry: &Arc<Entry>) {
        use std::sync::atomic::Ordering::SeqCst;
        let size = entry.gzip().len() as u64;
        let mut cache = lock(&self.cache);
        let Some(key) = cache
            .slots
            .iter()
            .find(|(_, slot)| Arc::ptr_eq(&slot.entry, entry))
            .map(|(key, _)| key.clone())
        else {
            return;
        };
        // Under the lock, with the slot found: the flag and the bytes change together, so that no
        // admit or eviction subtracts a copy that was not added.
        if entry.charged.swap(true, SeqCst) {
            return;
        }
        self.make_room(&mut cache, size, Some(&key));
        cache.bytes += size;
        if cache.bytes > self.config.cache_bytes
            && let Some(slot) = cache.slots.remove(&key)
        {
            // Alone it is over the budget: the view is served, not kept.
            cache.bytes = cache.bytes.saturating_sub(slot.entry.cost());
        }
        self.metrics
            .cache_bytes
            .set(i64::try_from(cache.bytes).unwrap_or(i64::MAX));
    }

    /// Tests: a build waits while each permit is taken.
    #[cfg(test)]
    pub fn builds(&self) -> Arc<Semaphore> {
        self.builds.clone()
    }

    /// Tests: the locks of the builds that run or that a request waits for.
    #[cfg(test)]
    pub fn turns(&self) -> usize {
        lock(&self.gates).len()
    }

    /// Tests: no publication while the result lives.
    #[cfg(test)]
    pub fn hold_tables(&self) -> impl Drop + '_ {
        lock(&self.tables)
    }

    /// Tests: the cache holds exactly what its entries weigh.
    #[cfg(test)]
    pub fn cache_consistent(&self) -> bool {
        let cache = lock(&self.cache);
        cache.bytes == cache.slots.values().map(|s| s.entry.cost()).sum::<u64>()
    }

    /// Notes that `pod` is answered a `200` view now.
    fn note_view(&self, namespace: &str, pod: &str) {
        let interval = self.config.min_view_interval;
        if interval.is_zero() {
            return;
        }
        let now = tokio::time::Instant::now();
        let mut answered = lock(&self.answered);
        answered.retain(|_, at| now.saturating_duration_since(*at) < interval);
        answered.insert((namespace.to_string(), pod.to_string()), now);
    }

    /// When `pod` may next be answered a changed view, if that is still to come.
    fn view_due(&self, namespace: &str, pod: &str) -> Option<tokio::time::Instant> {
        let due = *lock(&self.answered).get(&(namespace.to_string(), pod.to_string()))?
            + self.config.min_view_interval;
        (due > tokio::time::Instant::now()).then_some(due)
    }

    /// Answers a request for the view of `deployment` of `namespace`. `held` are the values of
    /// `If-None-Match`: when one is the current `ETag` the request waits for a change, up to
    /// `MIMIC_MESH_WATCH_TIMEOUT`; `on_hold` is called once it is held. `mode` is read at every look, so a mode that changes wakes it.
    /// `pod` is the pod that asks (of `namespace`): it holds at most
    /// `MIMIC_SIDECAR_API_MAX_WATCHES_PER_POD` requests, and its namespace a share of the budget.
    #[cfg(test)]
    pub async fn answer(
        &self,
        namespace: &str,
        pod: &str,
        deployment: &str,
        mode: &(dyn Fn() -> Mode + Send + Sync),
        held: &[&str],
        on_hold: &(dyn Fn() + Send + Sync),
    ) -> Answer {
        self.answer_format(namespace, pod, deployment, FORMAT, mode, held, on_hold)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn answer_format(
        &self,
        namespace: &str,
        pod: &str,
        deployment: &str,
        format: u32,
        mode: &(dyn Fn() -> Mode + Send + Sync),
        held: &[&str],
        on_hold: &(dyn Fn() + Send + Sync),
    ) -> Answer {
        self.answer_with(namespace, pod, held, on_hold, |published| async move {
            if published.epoch == 0 || !published.synced {
                return Err(Answer::NotReady);
            }
            Ok(self
                .view(&published, namespace, deployment, mode(), format)
                .await)
        })
        .await
    }

    async fn answer_with<F, Fut>(
        &self,
        namespace: &str,
        pod: &str,
        held: &[&str],
        on_hold: &(dyn Fn() + Send + Sync),
        resolve: F,
    ) -> Answer
    where
        F: Fn(Arc<Published>) -> Fut,
        Fut: std::future::Future<Output = Result<Arc<Entry>, Answer>>,
    {
        let mut changes = self.published.subscribe();
        // The snapshot is not kept while the request waits: a view is all it needs.
        let mut entry = match resolve(latest(&mut changes)).await {
            Ok(entry) => entry,
            Err(answer) => return answer,
        };
        let current = |entry: &Entry| held.iter().any(|h| matches_etag(h, &entry.etag));
        if !current(&entry) {
            self.note_view(namespace, pod);
            return Answer::View(entry);
        }
        let held_etag = entry.etag.clone();
        let Some(share) = Share::take(
            &self.holds,
            namespace,
            pod,
            self.config.max_watches_per_pod,
            self.namespace_cap,
        ) else {
            return Answer::Busy;
        };
        let Ok(permit) = self.watches.clone().try_acquire_owned() else {
            return Answer::Busy;
        };
        let _watch = Watch::new(permit, share, self.metrics.watches.clone());
        // Only now, with a share of the watch budget, may the connection leave the listener's cap.
        on_hold();
        let deadline = tokio::time::Instant::now() + self.config.watch_timeout;
        let mut closed = self.closed.subscribe();
        loop {
            // What woke it, as plain values: no guard of a channel lives across the awaits below.
            let woken = tokio::select! {
                changed = changes.changed() => changed.is_ok(),
                () = tokio::time::sleep_until(deadline) => false,
                () = async { let _ = closed.wait_for(|closed| *closed).await; } => false,
            };
            if !woken {
                return Answer::NotModified(held_etag);
            }
            entry = match resolve(latest(&mut changes)).await {
                Ok(entry) => entry,
                Err(answer) => return answer,
            };
            if current(&entry) {
                continue;
            }
            // Pacing: a pod answered a view less than the interval ago waits for the rest of it,
            // then gets the latest view, the changes of the wait coalesced.
            if let Some(due) = self.view_due(namespace, pod) {
                let stop = tokio::select! {
                    () = tokio::time::sleep_until(due.min(deadline)) => false,
                    () = async { let _ = closed.wait_for(|closed| *closed).await; } => true,
                };
                if stop || tokio::time::Instant::now() >= deadline {
                    return Answer::NotModified(held_etag);
                }
                entry = match resolve(latest(&mut changes)).await {
                    Ok(entry) => entry,
                    Err(answer) => return answer,
                };
                if current(&entry) {
                    continue;
                }
            }
            self.note_view(namespace, pod);
            return Answer::View(entry);
        }
    }
}

fn check_gateway(published: &Published, namespace: &str, gateway: &str) -> Result<(), Answer> {
    if !published.gateways_synced {
        return Err(Answer::NotReady);
    }
    if !published
        .snapshot
        .gateways
        .iter()
        .any(|g| g.accepted && g.namespace == namespace && g.name == gateway)
    {
        return Err(Answer::NotFound);
    }
    if published.epoch == 0 || !published.synced {
        return Err(Answer::NotReady);
    }
    Ok(())
}
