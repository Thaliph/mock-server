//! The hub of the mesh view (spec §7.2, §7.9): the objects the watches deliver, the snapshot
//! published after a debounce, the views built from it, cached and long-polled.
//!
//! The view itself is `mimic_core::mesh::view::build`, a pure function; nothing here decides
//! what a sidecar may see. What the hub adds is time: coalescing of changes, a cache bounded in
//! bytes, and held requests with a budget of their own.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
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
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, watch};
use tracing::dispatcher::{self, Dispatch};
use tracing::instrument::WithSubscriber;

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

/// How long after its build a view of an older publication is still served (spec §7.2).
const OLDER_VIEW_FOR: Duration = Duration::from_secs(60);

/// The `ETag`s whose last publication the hub remembers, and the longest one: a request can hold any
/// text.
const MAX_KNOWN: usize = 8192;
const MAX_ETAG: usize = 130;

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
    /// The gzip copy of `json`: each sidecar asks for it.
    pub gzip: Vec<u8>,
}

impl Entry {
    fn new(etag: String, json: String) -> Entry {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        // Into memory: neither step can fail.
        let _ = encoder.write_all(json.as_bytes());
        let gzip = encoder.finish().unwrap_or_default();
        Entry { etag, json, gzip }
    }

    /// What it weighs in the cache.
    fn cost(&self) -> u64 {
        (self.json.len() + self.gzip.len()) as u64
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

impl CacheKey {
    fn namespace(&self) -> &str {
        match self {
            CacheKey::Mesh { namespace, .. } | CacheKey::Gateway { namespace, .. } => namespace,
        }
    }

    /// Written when the cache did not hold a view of this `ETag`.
    fn log_change(&self, etag: &str) {
        match self {
            CacheKey::Mesh {
                namespace, mode, ..
            } => {
                tracing::info!(namespace, mode = mode.as_str(), etag, "mesh view changed");
            }
            CacheKey::Gateway {
                namespace, name, ..
            } => {
                tracing::info!(namespace, gateway = name, etag, "gateway view changed");
            }
        }
    }
}

struct Slot {
    epoch: u64,
    entry: Arc<Entry>,
    built: tokio::time::Instant,
    used: u64,
}

#[derive(Default)]
struct Cache {
    slots: BTreeMap<CacheKey, Slot>,
    bytes: u64,
    tick: u64,
    /// The newest publication that each `ETag` can be of ([`Cache::note`]).
    known: BTreeMap<String, u64>,
}

impl Cache {
    fn remove(&mut self, key: &CacheKey) -> Option<Arc<Entry>> {
        let entry = self.slots.remove(key)?.entry;
        self.bytes = self.bytes.saturating_sub(entry.cost());
        Some(entry)
    }

    /// Notes that the view `etag` is of the publication `epoch`, or of an older one. The oldest ones are
    /// forgotten first: a request that holds one of them waits for the newest view.
    fn note(&mut self, etag: &str, epoch: u64) {
        if let Some(known) = self.known.get_mut(etag) {
            *known = epoch.max(*known);
            return;
        }
        if self.known.len() >= MAX_KNOWN {
            let oldest = self.known.values().min().copied();
            self.known.retain(|_, epoch| Some(*epoch) != oldest);
        }
        self.known.insert(etag.to_string(), epoch);
    }

    /// The view of `key` of an older publication, for a request that holds `held`: only one built a
    /// short time ago, and never one that is older than the view that the request holds.
    fn older(&self, key: &CacheKey, held: &[&str]) -> Option<Arc<Entry>> {
        let slot = self.slots.get(key)?;
        let newer = match held {
            [] => true,
            [held] => self.known.get(*held).is_some_and(|of| *of < slot.epoch),
            _ => false,
        };
        (newer && slot.built.elapsed() < OLDER_VIEW_FOR).then(|| slot.entry.clone())
    }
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

/// One turn at a time for each key: the others of that key wait for its end, the other keys do not.
struct Turns<K>(Mutex<BTreeMap<K, Queue>>);

/// The lock of a key, and how many turns hold it or wait for it: with none left, the key goes.
#[derive(Default)]
struct Queue {
    lock: Arc<tokio::sync::Mutex<()>>,
    turns: usize,
}

/// A turn, which waits while it holds nothing. It is owned, so that it can go with the work to another
/// thread.
struct Turn<K: Ord> {
    turns: Arc<Turns<K>>,
    key: K,
    held: Option<OwnedMutexGuard<()>>,
}

impl<K: Ord + Clone> Turns<K> {
    async fn wait(self: &Arc<Self>, key: K) -> Turn<K> {
        let lock = {
            let mut queues = lock(&self.0);
            let queue = queues.entry(key.clone()).or_default();
            queue.turns += 1;
            queue.lock.clone()
        };
        // Before the wait: a request that ends while it waits leaves too.
        let mut turn = Turn {
            turns: self.clone(),
            key,
            held: None,
        };
        turn.held = Some(lock.lock_owned().await);
        turn
    }
}

impl<K: Ord> Drop for Turn<K> {
    fn drop(&mut self) {
        self.held = None;
        let mut queues = lock(&self.turns.0);
        if let Some(queue) = queues.get_mut(&self.key) {
            queue.turns -= 1;
            if queue.turns == 0 {
                queues.remove(&self.key);
            }
        }
    }
}

/// Runs `work` on a blocking thread, with the log subscriber of the caller, and waits for its end.
/// `work` goes on to its end if the caller is gone.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let logs = dispatcher::get_default(Clone::clone);
    let task = tokio::task::spawn_blocking(move || dispatcher::with_default(&logs, work));
    match task.await {
        Ok(done) => done,
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // The runtime stops before the work started: the caller ends with it.
            Err(_) => std::future::pending().await,
        },
    }
}

/// Work that goes on in a task of its own when the request that waits for it ends.
struct Outlive<T: Send + 'static> {
    /// `None` after its end.
    work: Option<Pin<Box<dyn Future<Output = T> + Send>>>,
    logs: Dispatch,
}

impl<T: Send + 'static> Outlive<T> {
    fn new(work: impl Future<Output = T> + Send + 'static) -> Outlive<T> {
        Outlive {
            work: Some(Box::pin(work)),
            logs: dispatcher::get_default(Clone::clone),
        }
    }
}

impl<T: Send + 'static> Future for Outlive<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        // Taken out for the poll: work that panics does not go on.
        let Some(mut work) = self.work.take() else {
            return Poll::Pending;
        };
        let done = work.as_mut().poll(cx);
        if done.is_pending() {
            self.work = Some(work);
        }
        done
    }
}

impl<T: Send + 'static> Drop for Outlive<T> {
    fn drop(&mut self) {
        if let (Some(work), Ok(runtime)) = (self.work.take(), tokio::runtime::Handle::try_current())
        {
            runtime.spawn(work.with_subscriber(self.logs.clone()));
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
    /// One build at a time for each view.
    views: Arc<Turns<CacheKey>>,
    /// One build at a time for each namespace: with many views to build, a namespace does not take
    /// the permits of the others.
    namespaces: Arc<Turns<String>>,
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
            views: Arc::new(Turns(Mutex::default())),
            namespaces: Arc::new(Turns(Mutex::default())),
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
        self: &Arc<Self>,
        published: &Arc<Published>,
        namespace: &str,
        name: &str,
    ) -> Option<Arc<Entry>> {
        self.gateway_view_format(published, namespace, name, FORMAT, None)
            .await
    }

    pub async fn gateway_view_format(
        self: &Arc<Self>,
        published: &Arc<Published>,
        namespace: &str,
        name: &str,
        format: u32,
        older_than: Option<&[&str]>,
    ) -> Option<Arc<Entry>> {
        let key = CacheKey::Gateway {
            namespace: namespace.to_string(),
            name: name.to_string(),
            format,
        };
        let (ns, name) = (namespace.to_string(), name.to_string());
        self.view_or_build(key, published, older_than, move |published, _| {
            let (snapshot, attached) = (&published.snapshot, &published.attached);
            let gateway_id = format!("{ns}/{name}");
            let view = gateway_view::build_format(snapshot, attached, &gateway_id, format)?;
            let built = built!(view);
            if built.truncated > 0 {
                tracing::warn!(
                    namespace = ns,
                    gateway = name,
                    left_out = built.truncated,
                    skipped = built.skipped.join(","),
                    routes = built.skipped_routes.join(","),
                    "gateway view truncated"
                );
            }
            Some(built)
        })
        .await
    }

    #[cfg(test)]
    pub async fn answer_gateway(
        self: &Arc<Self>,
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
        self: &Arc<Self>,
        namespace: &str,
        pod: &str,
        gateway: &str,
        format: u32,
        held: &[&str],
        on_hold: &(dyn Fn() + Send + Sync),
    ) -> Answer {
        self.answer_with(
            namespace,
            pod,
            held,
            on_hold,
            |published, older| async move {
                check_gateway(&published, namespace, gateway)?;
                self.gateway_view_format(&published, namespace, gateway, format, older)
                    .await
                    .ok_or(Answer::NotFound)
            },
        )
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
                // A large cluster takes long: the workers answer the webhook meanwhile. One
                // publication at a time, in order.
                let hub = self.clone();
                blocking(move || hub.publish_now()).await;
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
        self: &Arc<Self>,
        published: &Arc<Published>,
        namespace: &str,
        deployment: &str,
        mode: Mode,
        format: u32,
        older_than: Option<&[&str]>,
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
        self.view_or_build(key, published, older_than, move |published, limits| {
            let snapshot = &published.snapshot;
            let view = build_format(snapshot, &ns, &name, mode, limits, format);
            let built = built!(view);
            if built.truncated > 0 {
                tracing::warn!(
                    namespace = ns,
                    deployment = name,
                    left_out = built.truncated,
                    skipped = built.skipped.join(","),
                    routes = built.skipped_routes.join(","),
                    "mesh view truncated"
                );
            }
            Some(built)
        })
        .await
        .expect("mesh view always builds")
    }

    /// The view of `key` of `published` or of a newer publication. `None`: there is no such view.
    ///
    /// `older_than` holds the `ETag`s of a request that can also get a view of an older publication, when
    /// the newest one is late (spec §7.2). Without that, a publication during each build and a request
    /// shorter than a build give no view at all.
    async fn view_or_build(
        self: &Arc<Self>,
        key: CacheKey,
        published: &Arc<Published>,
        older_than: Option<&[&str]>,
        build: impl FnOnce(&Published, &Limits) -> Option<Built> + Send + 'static,
    ) -> Option<Arc<Entry>> {
        if let Some([held]) = older_than
            && held.len() <= MAX_ETAG
        {
            self.note_held(held, published.epoch);
        }
        let mut newest = std::pin::pin!(self.newest(key.clone(), published, build));
        loop {
            tokio::select! {
                biased;
                entry = &mut newest => return entry,
                () = tokio::time::sleep(self.config.older_view_after), if older_than.is_some() => {
                    let older = lock(&self.cache).older(&key, older_than.unwrap_or_default());
                    if older.is_some() {
                        return older;
                    }
                }
            }
        }
    }

    /// Notes the `ETag` that a request holds: no publication after `epoch` is the origin of this view,
    /// so a view of a later one is newer.
    fn note_held(&self, etag: &str, epoch: u64) {
        let mut cache = lock(&self.cache);
        if !cache.known.contains_key(etag) {
            cache.note(etag, epoch);
        }
    }

    /// The cached view of `key`, else the one that `build` makes from `published`. `None`: there
    /// is no such view.
    ///
    /// The build, the gzip copy and the cache are the work of a blocking thread. A large view takes
    /// seconds: on a worker, it would stop the requests of the webhook, whose timeout is 2 s. The
    /// request can also end before the build, or while the build waits: its view is cached for the next
    /// one.
    async fn newest(
        self: &Arc<Self>,
        key: CacheKey,
        published: &Arc<Published>,
        build: impl FnOnce(&Published, &Limits) -> Option<Built> + Send + 'static,
    ) -> Option<Arc<Entry>> {
        let epoch = published.epoch;
        if let Some(entry) = self.cached(&key, epoch) {
            return Some(entry);
        }
        // Each request waits in this order: the view, the namespace, the permit.
        let view = self.views.wait(key.clone()).await;
        // Another request may have built it while this one waited.
        if let Some(entry) = self.cached(&key, epoch) {
            return Some(entry);
        }
        // From here the work holds the turn of the view: there is one at most for each key.
        let (hub, published) = (self.clone(), published.clone());
        Outlive::new(async move {
            let namespace = hub.namespaces.wait(key.namespace().to_string()).await;
            let permit = hub.builds.clone().acquire_owned().await;
            blocking(move || {
                // Until the end of the build.
                let _turns = (view, namespace, permit);
                // What the build reads goes first.
                let published = published;
                let started = Instant::now();
                let Some(built) = build(&published, &hub.config.limits) else {
                    hub.forget(&key);
                    return None;
                };
                let entry = hub.record_built(built, started);
                hub.admit(key, epoch, &entry);
                Some(entry)
            })
            .await
        })
        .await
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

    /// Counts a build that began at `started`, and makes the entry of its view.
    fn record_built(&self, built: Built, started: Instant) -> Arc<Entry> {
        self.metrics
            .build_duration
            .observe(started.elapsed().as_secs_f64());
        let truncated = built.truncated as u64;
        let result = if truncated > 0 { "truncated" } else { "ok" };
        self.metrics
            .builds
            .get_or_create(&label("result", result))
            .inc();
        self.metrics.truncated.inc_by(truncated);
        self.metrics
            .identities_truncated
            .inc_by(built.identities_truncated as u64);
        Arc::new(Entry::new(built.etag, built.json))
    }

    /// Caches a view, least recently used out first; a view over the whole budget is not cached.
    fn admit(&self, key: CacheKey, epoch: u64, entry: &Arc<Entry>) {
        let log_key = key.clone();
        if self.replace(key, epoch, entry) {
            // Without the lock of the cache: a write of a log line can wait.
            log_key.log_change(&entry.etag);
        }
    }

    /// Whether the cache did not hold a view of this `ETag` for `key`.
    fn replace(&self, key: CacheKey, epoch: u64, entry: &Arc<Entry>) -> bool {
        let mut cache = lock(&self.cache);
        cache.note(&entry.etag, epoch);
        let old = cache.remove(&key);
        let changed = old.is_none_or(|old| old.etag != entry.etag);
        let size = entry.cost();
        if size <= self.config.cache_bytes {
            while cache.bytes + size > self.config.cache_bytes {
                let oldest = cache.slots.iter().min_by_key(|(_, slot)| slot.used);
                let Some(oldest) = oldest.map(|(key, _)| key.clone()) else {
                    break;
                };
                cache.remove(&oldest);
            }
            cache.bytes += size;
            cache.tick += 1;
            let slot = Slot {
                epoch,
                entry: entry.clone(),
                built: tokio::time::Instant::now(),
                used: cache.tick,
            };
            cache.slots.insert(key, slot);
        }
        self.count_cache(&cache);
        changed
    }

    /// Drops the view of `key` from the cache: there is no such view any more.
    fn forget(&self, key: &CacheKey) {
        let mut cache = lock(&self.cache);
        cache.remove(key);
        self.count_cache(&cache);
    }

    /// `mimic_mesh_view_cache_bytes`.
    fn count_cache(&self, cache: &Cache) {
        self.metrics
            .cache_bytes
            .set(i64::try_from(cache.bytes).unwrap_or(i64::MAX));
    }

    /// Tests: the views and the namespaces that a build holds or that a request waits for.
    #[cfg(test)]
    pub fn turns(&self) -> usize {
        lock(&self.views.0).len() + lock(&self.namespaces.0).len()
    }

    /// Tests: a build waits while each permit is taken.
    #[cfg(test)]
    pub fn builds(&self) -> Arc<Semaphore> {
        self.builds.clone()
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
        self: &Arc<Self>,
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
        self: &Arc<Self>,
        namespace: &str,
        pod: &str,
        deployment: &str,
        format: u32,
        mode: &(dyn Fn() -> Mode + Send + Sync),
        held: &[&str],
        on_hold: &(dyn Fn() + Send + Sync),
    ) -> Answer {
        self.answer_with(
            namespace,
            pod,
            held,
            on_hold,
            |published, older| async move {
                if published.epoch == 0 || !published.synced {
                    return Err(Answer::NotReady);
                }
                Ok(self
                    .view(&published, namespace, deployment, mode(), format, older)
                    .await)
            },
        )
        .await
    }

    /// `resolve` finds the view in a publication. Its second value is for the first look only, which has
    /// a limit of time: what [`Hub::view_or_build`] calls `older_than`.
    async fn answer_with<'h, F, Fut>(
        &self,
        namespace: &str,
        pod: &str,
        held: &'h [&'h str],
        on_hold: &(dyn Fn() + Send + Sync),
        resolve: F,
    ) -> Answer
    where
        F: Fn(Arc<Published>, Option<&'h [&'h str]>) -> Fut,
        Fut: std::future::Future<Output = Result<Arc<Entry>, Answer>>,
    {
        let mut changes = self.published.subscribe();
        // The snapshot is not kept while the request waits: a view is all it needs.
        let mut entry = match resolve(latest(&mut changes), Some(held)).await {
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
            entry = match resolve(latest(&mut changes), None).await {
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
                entry = match resolve(latest(&mut changes), None).await {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msh_26_the_hub_remembers_a_limited_number_of_etags_the_newest_ones() {
        let mut cache = Cache::default();
        for epoch in 1..=MAX_KNOWN as u64 {
            cache.note(&format!("e{epoch}"), epoch);
        }
        // A view can come back: it is as new as its newest publication.
        cache.note("e1", 9000);
        cache.note("e9", 3);
        assert_eq!((cache.known["e1"], cache.known["e9"]), (9000, 9));
        cache.note("last", 9001);
        assert_eq!(cache.known.len(), MAX_KNOWN);
        assert!(!cache.known.contains_key("e2"));
        assert!(cache.known.contains_key("e1") && cache.known.contains_key("e3"));
    }
}
