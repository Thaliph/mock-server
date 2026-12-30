//! The sidecar follows its mesh view (spec §7.9, design §4.3): a long-poll client of
//! `GET /v1/workloads/<deployment>/mesh`, the table of ClusterIP:port → Service it builds from
//! the view, the persisted last view, the classification of outbound connections, and the
//! balancing of the in-scope cleartext HTTP ones over the pods of the view (spec §7.9).

mod admit;
pub mod certificate;
mod dial;
pub(crate) mod follow;
pub(crate) mod framing;
mod gate;
pub(crate) mod handshake;
mod metrics;
mod pool;
pub mod receiver;
pub mod replay;
mod router;
mod serve;
mod signal;
mod store;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mimic_core::mesh::tls::{ModeTracker, TlsMode};
use mimic_core::mesh::view::{FORMAT, FORMAT_2, Limits, View, merge_format1_onto_format2};
use mimic_core::mesh::{mirror, tls};
use mimic_runtime::config::{ConfigError, Env};
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Unit;

use crate::discovery::Target;
use signal::Signals;

pub(crate) use admit::{Admitter, Slot};
pub(crate) use dial::Dialed;
pub use follow::Follower;
pub(crate) use gate::{Gate, Progress};
pub use handshake::MeshTlsSignals;
pub(crate) use metrics::{INVALID_BACKEND, NO_BACKEND, REDIRECT_BACKEND};
pub(crate) use pool::Protocol;
pub use replay::{Replay, ReplayBudget};
pub(crate) use router::{Backend, Router};
#[cfg(test)]
pub(crate) use serve::take_examined;
pub(crate) use serve::{
    Ended, Head, MeshBody, REFUSAL_LINGER, REFUSED, RouteExec, Serving, answer, count_request,
    execute_route, field_list, head_kind, own_answer, redirect_answer, request_parts, serve,
    strip_headers, strip_hop_by_hop,
};

const MESH_VAR: &str = "MIMIC_MESH";
const TLS_VAR: &str = "MIMIC_MESH_TLS";
pub(crate) const STALE_VAR: &str = "MIMIC_MESH_STALE_AFTER";
const STARTUP_VAR: &str = "MIMIC_MESH_STARTUP_WAIT";
const SERVICES_VAR: &str = "MIMIC_MESH_MAX_SERVICES";
const ENDPOINTS_VAR: &str = "MIMIC_MESH_MAX_ENDPOINTS";
const BYTES_VAR: &str = "MIMIC_MESH_MAX_VIEW_BYTES";
pub(crate) const POOL_IDLE_VAR: &str = "MIMIC_MESH_POOL_IDLE_TIMEOUT";
pub(crate) const CONNECT_VAR: &str = "MIMIC_MESH_CONNECT_TIMEOUT";
const OPAQUE_VAR: &str = "MIMIC_MESH_OPAQUE_PORTS";
pub(crate) const RETRY_BUFFER_VAR: &str = "MIMIC_MESH_RETRY_BUFFER";
pub(crate) const RETRY_TOTAL_VAR: &str = "MIMIC_MESH_RETRY_BUFFER_TOTAL";
pub(crate) const ENDPOINT_LABELS_VAR: &str = "MIMIC_METRICS_MAX_ENDPOINTS";

pub(crate) const KIB: usize = 1024;
pub(crate) const MIB: usize = 1024 * KIB;

/// A held request lasts as long as the controller's `MIMIC_MESH_WATCH_TIMEOUT` (at most 10 m).
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(11 * 60);
/// The period of the admission signals (spec §4.1 "Signals").
const SIGNALS_TICK: Duration = Duration::from_millis(100);

/// The ports of server-first or never-HTTP protocols (spec §7.9).
pub const DEFAULT_OPAQUE_PORTS: [u16; 10] = [25, 587, 3306, 4444, 5432, 6379, 9300, 11211, 22, 21];

/// Where the view comes from, and how it ages.
#[derive(Debug, Clone)]
pub struct MeshConfig {
    /// `MIMIC_MESH`: `off` (also unset) pulls no view and classifies nothing.
    pub enabled: bool,
    /// `MIMIC_MESH_TLS`: the mode of the mesh connections at the start (spec §7.13 "Start").
    pub tls: TlsMode,
    /// `MIMIC_MESH_STALE_AFTER`.
    pub stale_after: Duration,
    /// `MIMIC_MESH_STARTUP_WAIT`.
    pub startup_wait: Duration,
    /// `MIMIC_MESH_MAX_*`.
    pub limits: Limits,
    /// `<MIMIC_TRUST_DIR>/state/mesh.json`.
    pub state_file: PathBuf,
    /// `None` without `MIMIC_CONTROLLER_URL`: nothing is pulled.
    pub target: Option<Target>,
    /// Time allowed for one request, held ones included.
    pub timeout: Duration,
    /// `MIMIC_MESH_POOL_IDLE_TIMEOUT`.
    pub pool_idle_timeout: Duration,
    /// `MIMIC_MESH_CONNECT_TIMEOUT`: time allowed to connect to a pod.
    pub connect_timeout: Duration,
    /// How long a pod whose connect failed is avoided by the choice (spec §7.9); a field, not a
    /// variable: tests shorten it.
    pub avoid_failed_for: Duration,
    /// `MIMIC_METRICS_MAX_ENDPOINTS`.
    pub max_endpoint_labels: usize,
    /// `MIMIC_MESH_OPAQUE_PORTS`: in-scope connections to these ports keep the byte relay.
    pub opaque_ports: std::collections::BTreeSet<u16>,
    /// `MIMIC_POD_NAME`: the pod's name, written in `x-mimic-origin` (spec §4.1).
    pub pod: Option<String>,
    /// `MIMIC_MESH_RETRY_BUFFER`: request body bytes held per request so that it can be retried.
    pub retry_buffer: usize,
    /// `MIMIC_MESH_RETRY_BUFFER_TOTAL`: the same for all the requests of the sidecar together.
    pub retry_buffer_total: usize,
    /// The middle of the delay before a retry after a trusted refusal (±50 %); a field, not a
    /// variable: tests shorten it.
    pub refusal_delay: Duration,
    /// Copies in flight per mirror Service port (spec §7.9 "Mirrors"); a field, not a variable:
    /// M4 decides whether `circuitBreaker.maxRequests` replaces it.
    pub mirror_max_in_flight: usize,
    /// Copies in flight for the sidecar in total; a field, not a variable.
    pub mirror_max_in_flight_total: usize,
    /// The deadline of a copy from the request head when the rule has no shorter timeout; a
    /// field, not a variable: tests shorten it.
    pub mirror_timeout: Duration,
    /// A fixed seed for the random draws (tests); `None`: seeded from the system.
    pub seed: Option<u64>,
    /// Tests only (ADM-29): a pod address dialled at another address, as the callee pod's own
    /// redirection to its sidecar does in a cluster. In one network namespace a sidecar cannot
    /// both be reached at the pod address and dial its app there, so a test that runs meshed
    /// callers and callees in process names the apps as the pods and dials their sidecars.
    /// Never read from the environment, the view or any API: only a test that builds a
    /// `MeshConfig` in code fills it, and [`MeshConfig::from_env`] leaves it empty.
    #[doc(hidden)]
    pub redirect: BTreeMap<SocketAddr, SocketAddr>,
    /// Interval between probes for view format 2 while falling back to format 1 (spec §7.13,
    /// MTL-40); a field, not a variable: tests shorten it.
    #[doc(hidden)]
    pub format2_retry: Duration,
}

impl Default for MeshConfig {
    fn default() -> MeshConfig {
        MeshConfig {
            enabled: false,
            tls: TlsMode::Off,
            stale_after: Duration::from_secs(60),
            startup_wait: Duration::from_secs(2),
            limits: Limits::default(),
            state_file: PathBuf::new(),
            target: None,
            timeout: REQUEST_TIMEOUT,
            pool_idle_timeout: Duration::from_secs(90),
            connect_timeout: Duration::from_secs(2),
            avoid_failed_for: Duration::from_secs(5),
            max_endpoint_labels: 256,
            opaque_ports: DEFAULT_OPAQUE_PORTS.into_iter().collect(),
            pod: None,
            retry_buffer: 64 * KIB,
            retry_buffer_total: 8 * MIB,
            refusal_delay: Duration::from_millis(25),
            mirror_max_in_flight: mirror::MAX_IN_FLIGHT,
            mirror_max_in_flight_total: mirror::MAX_IN_FLIGHT_TOTAL,
            mirror_timeout: Duration::from_millis(mirror::TIMEOUT_MS),
            seed: None,
            redirect: BTreeMap::new(),
            format2_retry: Duration::from_secs(60),
        }
    }
}

impl MeshConfig {
    pub fn from_env(env: &Env, trust_dir: &Path) -> Result<MeshConfig, ConfigError> {
        let defaults = MeshConfig::default();
        let enabled = match env.optional(MESH_VAR) {
            Some("on") => true,
            // Unset: as before M1. The webhook always writes it (spec §10.3).
            None | Some("off") => false,
            Some(other) => {
                return Err(ConfigError::invalid(MESH_VAR, other, "expected on or off"));
            }
        };
        let tls = match env.optional(TLS_VAR) {
            None => TlsMode::Off,
            Some(value) => value
                .parse()
                .map_err(|expected: &str| ConfigError::invalid(TLS_VAR, value, expected))?,
        };
        let limits = Limits {
            max_services: number(env, SERVICES_VAR, defaults.limits.max_services, 100_000)?,
            max_endpoints: number(env, ENDPOINTS_VAR, defaults.limits.max_endpoints, 1_000_000)?,
            max_view_bytes: size(
                env,
                BYTES_VAR,
                defaults.limits.max_view_bytes,
                64 * KIB..=256 * MIB,
            )?,
        };
        Ok(MeshConfig {
            enabled,
            tls,
            stale_after: duration(
                env,
                STALE_VAR,
                defaults.stale_after,
                Duration::from_secs(1),
                Duration::from_secs(3600),
            )?,
            startup_wait: duration(
                env,
                STARTUP_VAR,
                defaults.startup_wait,
                Duration::ZERO,
                Duration::from_secs(60),
            )?,
            limits,
            state_file: trust_dir.join("state").join("mesh.json"),
            target: Target::from_env(env)?,
            pool_idle_timeout: duration(
                env,
                POOL_IDLE_VAR,
                defaults.pool_idle_timeout,
                Duration::from_secs(1),
                Duration::from_secs(3600),
            )?,
            connect_timeout: duration(
                env,
                CONNECT_VAR,
                defaults.connect_timeout,
                Duration::from_millis(100),
                Duration::from_secs(10),
            )?,
            max_endpoint_labels: number(
                env,
                ENDPOINT_LABELS_VAR,
                defaults.max_endpoint_labels,
                10_000,
            )?,
            opaque_ports: opaque_ports(env)?,
            pod: env.optional("MIMIC_POD_NAME").map(str::to_string),
            retry_buffer: size(env, RETRY_BUFFER_VAR, defaults.retry_buffer, 0..=MIB)?,
            retry_buffer_total: size(
                env,
                RETRY_TOTAL_VAR,
                defaults.retry_buffer_total,
                MIB..=64 * MIB,
            )?,
            // Tests only, never from the environment (ADM-29).
            redirect: BTreeMap::new(),
            format2_retry: Duration::from_secs(60),
            ..defaults
        })
    }
}

/// `MIMIC_MESH_OPAQUE_PORTS`: at most 256 ports from 1 to 65535, or `none` (an empty value is
/// unset, like any variable).
fn opaque_ports(env: &Env) -> Result<std::collections::BTreeSet<u16>, ConfigError> {
    let Some(value) = env.optional(OPAQUE_VAR) else {
        return Ok(DEFAULT_OPAQUE_PORTS.into_iter().collect());
    };
    let invalid = |why: &str| ConfigError::invalid(OPAQUE_VAR, value, why.to_string());
    let mut ports = std::collections::BTreeSet::new();
    if value.trim() == "none" {
        return Ok(ports);
    }
    let entries: Vec<&str> = value.split(',').collect();
    if entries.len() > 256 {
        return Err(invalid("expected at most 256 ports"));
    }
    for entry in entries {
        match entry.trim().parse::<u16>() {
            Ok(port) if port > 0 => {
                ports.insert(port);
            }
            _ => return Err(invalid("expected comma-separated ports from 1 to 65535")),
        }
    }
    Ok(ports)
}

pub(crate) fn duration(
    env: &Env,
    var: &str,
    default: Duration,
    min: Duration,
    max: Duration,
) -> Result<Duration, ConfigError> {
    let reason = format!(
        "expected a duration from {}ms to {}ms",
        min.as_millis(),
        max.as_millis()
    );
    duration_in(env, var, default, min..=max, &reason)
}

/// The duration `var` (default `default`) when it is in `range`, else `reason`, naming the
/// variable and its value.
pub(crate) fn duration_in(
    env: &Env,
    var: &str,
    default: Duration,
    range: std::ops::RangeInclusive<Duration>,
    reason: &str,
) -> Result<Duration, ConfigError> {
    let value = env.duration_or(var, default)?;
    if range.contains(&value) {
        return Ok(value);
    }
    Err(ConfigError::invalid(
        var,
        env.optional(var).unwrap_or_default(),
        reason,
    ))
}

pub(crate) fn number(
    env: &Env,
    var: &str,
    default: usize,
    max: usize,
) -> Result<usize, ConfigError> {
    let value = env.parse_or(var, default)?;
    if (1..=max).contains(&value) {
        return Ok(value);
    }
    Err(ConfigError::invalid(
        var,
        &value.to_string(),
        format!("expected a number from 1 to {max}"),
    ))
}

/// `<n>`, `<n>Ki` or `<n>Mi` within `range`.
fn human(bytes: usize) -> String {
    match bytes {
        n if n >= MIB && n % MIB == 0 => format!("{}Mi", n / MIB),
        n if n >= KIB && n % KIB == 0 => format!("{}Ki", n / KIB),
        n => n.to_string(),
    }
}

pub(crate) fn size(
    env: &Env,
    var: &str,
    default: usize,
    range: std::ops::RangeInclusive<usize>,
) -> Result<usize, ConfigError> {
    let Some(value) = env.optional(var) else {
        return Ok(default);
    };
    let (digits, unit) = match value {
        v if v.ends_with("Ki") => (&v[..v.len() - 2], KIB),
        v if v.ends_with("Mi") => (&v[..v.len() - 2], MIB),
        v => (v, 1),
    };
    let bytes = (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse::<usize>().ok())
        .flatten()
        .and_then(|n| n.checked_mul(unit));
    match bytes {
        Some(n) if range.contains(&n) => Ok(n),
        _ => Err(ConfigError::invalid(
            var,
            value,
            format!(
                "expected a size such as 4Mi (<n>, <n>Ki or <n>Mi) from {} to {}",
                human(*range.start()),
                human(*range.end())
            ),
        )),
    }
}

/// How long to wait after the `failures`-th failure in a row (0 for the first): 1, 2, 4 … 30 s,
/// times `factor` (0.5 to 1, a random number in the client), never below 1 s.
pub fn retry_delay(failures: u32, factor: f64) -> Duration {
    let base = 1u64 << failures.min(5);
    tls::retry_delay(Duration::from_secs(base.min(30)), factor, None).max(Duration::from_secs(1))
}

/// What a lookup of an original destination says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// A ClusterIP and port of a Service of the view.
    InScope,
    /// Any other destination, also before the first view.
    Unscoped,
    /// The view of this workload says `"mesh": false`: nothing is classified.
    Off,
}

/// The table of a view: `<ClusterIP>:<port>` of each port of each Service. Built whole and
/// swapped whole, so a lookup reads one table or the other.
#[derive(Default)]
pub struct Table {
    /// A view was applied.
    loaded: bool,
    /// The view's `mesh` switch.
    enabled: bool,
    routes: HashMap<(IpAddr, u16), Arc<str>>,
    /// The balancing state of each route, when the table is built with a router.
    backends: HashMap<(IpAddr, u16), Arc<Backend>>,
}

impl Table {
    /// The table of `view` with the balancing state `router` holds for each of its routes.
    fn build_routed(view: &View, router: &Router) -> Table {
        let mut table = Table::build(view);
        for (key, service) in &view.services {
            for ip in &service.ips {
                for port in service.ports.keys() {
                    if let Some(backend) = router.backend(key, *port) {
                        table.backends.insert((ip.to_canonical(), *port), backend);
                    }
                }
            }
        }
        table
    }

    pub fn build(view: &View) -> Table {
        let mut routes = HashMap::new();
        for (key, service) in &view.services {
            let key: Arc<str> = Arc::from(key.as_str());
            for ip in &service.ips {
                for port in service.ports.keys() {
                    routes.insert((ip.to_canonical(), *port), key.clone());
                }
            }
        }
        Table {
            loaded: true,
            enabled: view.mesh,
            routes,
            backends: HashMap::new(),
        }
    }

    /// The Service whose ClusterIP and port these are.
    pub fn lookup(&self, ip: IpAddr, port: u16) -> Option<&str> {
        self.routes.get(&(ip.to_canonical(), port)).map(|k| &**k)
    }

    pub fn len(&self) -> usize {
        self.routes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
pub(crate) struct ResultLabel {
    pub(crate) result: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct KindLabel {
    kind: &'static str,
}

/// The view held.
struct Held {
    view: Arc<View>,
    etag: String,
    unquoted_etag: Arc<str>,
}

struct Contact {
    /// The last `200` or `304`, or the `fetchedAt` of a view read from the file.
    at: Option<Instant>,
    /// The stale warning of this streak is written.
    stale_warned: bool,
}

/// Live mesh TLS mode state backed by a monotonic clock for deterministic grace timing
/// (spec §7.13, MTL-40, MTL-41, MTL-42).
type TlsClock = Arc<dyn Fn() -> Duration + Send + Sync>;

struct TlsState {
    start_mode: TlsMode,
    tracker: ModeTracker,
    plain_ports: Vec<u16>,
    last_v2: Option<Arc<View>>,
    origin: Option<Instant>,
    clock: Option<TlsClock>,
}

impl TlsState {
    fn now(&mut self) -> Duration {
        if let Some(clock) = &self.clock {
            return clock();
        }
        let now = Instant::now();
        let origin = *self.origin.get_or_insert(now);
        now.saturating_duration_since(origin)
    }

    fn current_now(&self) -> Duration {
        if let Some(clock) = &self.clock {
            return clock();
        }
        match self.origin {
            Some(origin) => Instant::now().saturating_duration_since(origin),
            None => Duration::ZERO,
        }
    }
}

/// Shared mesh runtime environment (router, replay buffer, shutdown flag) used by both the
/// sidecar mesh role and the gateway role.
#[derive(Clone)]
pub(crate) struct MeshEnv {
    pub(crate) router: Arc<Router>,
    pub(crate) replay: Arc<ReplayBudget>,
    pub(crate) retry_buffer: usize,
    pub(crate) stopping: Arc<AtomicBool>,
}

impl MeshEnv {
    pub(crate) fn new(router: Router, replay_total: usize, retry_buffer: usize) -> MeshEnv {
        MeshEnv {
            router: Arc::new(router),
            replay: ReplayBudget::new(replay_total, Gauge::default()),
            retry_buffer,
            stopping: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn register_metrics(&self, metrics: &mut Metrics) {
        let registry = metrics.registry_mut();
        registry.register_with_unit(
            "mesh_retry_buffer",
            "Request body bytes held for replay by all the requests of the sidecar",
            Unit::Bytes,
            self.replay.gauge().clone(),
        );
        self.router.metrics.register(registry);
    }

    pub(crate) fn router(&self) -> &Router {
        &self.router
    }

    pub(crate) fn replay(&self) -> Replay {
        self.replay.replay(self.retry_buffer)
    }

    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    pub(crate) fn replay_share(&self) -> usize {
        self.retry_buffer
    }
}

struct Inner {
    table: RwLock<Arc<Table>>,
    held: Mutex<Option<Held>>,
    contact: Mutex<Contact>,
    tls: Mutex<TlsState>,
    started: Instant,
    /// The sidecar pulls a view: readiness waits for it.
    follows: bool,
    stale_after: Duration,
    startup_wait: Duration,
    limits: Limits,
    state_file: PathBuf,
    pulls: Family<ResultLabel, Counter>,
    services: Gauge,
    endpoints: Gauge,
    age: Gauge,
    unscoped: Counter,
    env: MeshEnv,
    opaque_ports: std::collections::BTreeSet<u16>,
    /// The pod's name when it is valid in `x-mimic-origin`.
    pod: Option<String>,
    /// Set once a view is held: readiness stays.
    seen: AtomicBool,
    certificate: OnceLock<certificate::CertificateState>,
    /// The pod's admission contract, from the view held (spec §4.1 "Admission contract").
    admitter: Admitter,
    /// `mimic_admission_*` (spec §4.1 "Signals").
    signals: Signals,
    /// `mimic_mesh_tls_*` (spec §9).
    tls_signals: MeshTlsSignals,
}

/// The view held by the sidecar, shared between the client, the listeners and the probes.
#[derive(Clone)]
pub struct MeshState(Arc<Inner>);

impl Default for MeshState {
    fn default() -> MeshState {
        MeshState::new(&MeshConfig::default())
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl MeshState {
    pub fn new(config: &MeshConfig) -> MeshState {
        MeshState(Arc::new(Inner {
            table: RwLock::new(Arc::default()),
            held: Mutex::new(None),
            contact: Mutex::new(Contact {
                at: None,
                stale_warned: false,
            }),
            tls: Mutex::new(TlsState {
                start_mode: config.tls,
                tracker: ModeTracker::new(config.tls, None),
                plain_ports: Vec::new(),
                last_v2: None,
                origin: None,
                clock: None,
            }),
            started: Instant::now(),
            follows: config.enabled && config.target.is_some(),
            stale_after: config.stale_after,
            startup_wait: config.startup_wait,
            limits: config.limits.clone(),
            state_file: config.state_file.clone(),
            pulls: Family::default(),
            services: Gauge::default(),
            endpoints: Gauge::default(),
            age: Gauge::default(),
            unscoped: Counter::default(),
            opaque_ports: config.opaque_ports.clone(),
            pod: config.pod.clone().filter(|pod| {
                mimic_core::mesh::refusal::origin(format!("inbound; pod={pod}").as_bytes())
                    .is_some()
            }),
            env: MeshEnv::new(
                Router::new(config),
                config.retry_buffer_total,
                config.retry_buffer,
            ),
            seen: AtomicBool::new(false),
            certificate: OnceLock::new(),
            admitter: Admitter::new(),
            signals: Signals::default(),
            tls_signals: MeshTlsSignals::default(),
        }))
    }

    pub fn register(&self, metrics: &mut Metrics) {
        // Every series exists from the start, at 0.
        for result in ["ok", "not_modified", "older", "invalid", "error"] {
            let _ = self.0.pulls.get_or_create(&ResultLabel { result });
        }
        let registry = metrics.registry_mut();
        registry.register(
            "mesh_view_pulls",
            "Mesh view requests of the sidecar, by result",
            self.0.pulls.clone(),
        );
        registry.register_with_unit(
            "mesh_view_age",
            "Time since the last 200 or 304 of the mesh view, 0 without a view",
            Unit::Seconds,
            self.0.age.clone(),
        );
        registry.register(
            "mesh_view_services",
            "Services in the mesh view held by the sidecar",
            self.0.services.clone(),
        );
        registry.register(
            "mesh_view_endpoints",
            "Endpoints in the mesh view held by the sidecar",
            self.0.endpoints.clone(),
        );
        registry.register(
            "mesh_unscoped_connections",
            "Outbound connections whose destination is not a Service port of the mesh view",
            self.0.unscoped.clone(),
        );
        self.0.env.register_metrics(metrics);
        metrics
            .registry_mut()
            .register_collector(Box::new(self.0.signals.clone()));
    }

    /// The buffer of a request that may be sent again (spec §7.9 "Retries", "Bodies").
    pub fn replay(&self) -> Replay {
        self.0.env.replay()
    }

    /// `SIGTERM` came: no copy starts any more (spec §7.9 "Mirrors").
    pub fn stop(&self) {
        self.0.env.stop();
    }

    /// The counters and the lines of the mesh connections, in the two directions. A process that opens
    /// or accepts them registers it.
    pub fn tls_signals(&self) -> &MeshTlsSignals {
        &self.0.tls_signals
    }

    pub(crate) fn env(&self) -> &MeshEnv {
        &self.0.env
    }

    pub(crate) fn router(&self) -> &Router {
        self.0.env.router()
    }

    /// The balancing state of the Service port `dst` is the ClusterIP and port of, when it is
    /// in the view and the mesh is on for this workload.
    pub(crate) fn route(&self, dst: SocketAddr) -> Option<Arc<Backend>> {
        if self.0.opaque_ports.contains(&dst.port()) || self.stale() {
            return None;
        }
        let table = self.0.table.read().unwrap_or_else(PoisonError::into_inner);
        if !table.enabled {
            return None;
        }
        table
            .backends
            .get(&(dst.ip().to_canonical(), dst.port()))
            .cloned()
    }

    pub(crate) fn pull(&self, result: &'static str) {
        self.0.pulls.get_or_create(&ResultLabel { result }).inc();
    }

    /// The table in use now; a holder of it keeps this one whatever is swapped after.
    pub fn table(&self) -> Arc<Table> {
        self.0
            .table
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Classifies an original destination: one read of the table and one hash lookup.
    pub fn scope(&self, dst: SocketAddr) -> Scope {
        let table = self.0.table.read().unwrap_or_else(PoisonError::into_inner);
        if !table.loaded {
            Scope::Unscoped
        } else if !table.enabled {
            Scope::Off
        } else if table.lookup(dst.ip(), dst.port()).is_some() {
            Scope::InScope
        } else {
            Scope::Unscoped
        }
    }

    /// [`MeshState::scope`], counted when the destination is unscoped.
    pub fn classify(&self, dst: SocketAddr) -> Scope {
        let scope = self.scope(dst);
        if scope == Scope::Unscoped {
            self.0.unscoped.inc();
        }
        scope
    }

    pub fn unscoped_connections(&self) -> u64 {
        self.0.unscoped.get()
    }

    /// The `ETag` of the view held.
    pub fn etag(&self) -> Option<String> {
        lock(&self.0.held).as_ref().map(|h| h.etag.clone())
    }

    /// The unquoted `ETag` and age in milliseconds of the view held, without holding both locks.
    pub(crate) fn view_snapshot(&self) -> (Option<Arc<str>>, Option<u64>) {
        let etag = lock(&self.0.held).as_ref().map(|h| h.unquoted_etag.clone());
        let age_ms = lock(&self.0.contact)
            .at
            .map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
        (etag, age_ms)
    }

    /// Whether a mesh view has been loaded into the lookup table.
    pub(crate) fn loaded(&self) -> bool {
        self.0
            .table
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .loaded
    }

    /// Whether `port` is listed in `MIMIC_MESH_OPAQUE_PORTS`.
    pub(crate) fn is_opaque_port(&self, port: u16) -> bool {
        self.0.opaque_ports.contains(&port)
    }

    /// The certificate whose readiness (`/readyz/mesh`) does not wait any more once a view says
    /// `off` (spec §7.13 "Readiness").
    pub fn set_certificate(&self, certificate: certificate::CertificateState) {
        let _ = self.0.certificate.set(certificate);
    }

    /// The target mesh TLS mode in force (spec §7.13, MTL-41).
    pub fn current_tls_mode(&self) -> TlsMode {
        lock(&self.0.tls).tracker.current()
    }

    /// The effective mesh TLS mode for inbound receiver decisions (spec §7.13, MTL-41, MTL-42).
    pub fn receiver_tls_mode(&self) -> TlsMode {
        let tls = lock(&self.0.tls);
        tls.tracker.receiver_mode(tls.current_now())
    }

    /// The effective mesh TLS mode for outbound caller decisions (spec §7.13, MTL-41).
    #[allow(dead_code)]
    pub fn caller_tls_mode(&self) -> TlsMode {
        let tls = lock(&self.0.tls);
        tls.tracker.caller_mode(tls.current_now())
    }

    /// The pod ports open to plain connections in `strict` mode (spec §7.13, MTL-42).
    pub fn plain_ports(&self) -> Vec<u16> {
        lock(&self.0.tls).plain_ports.clone()
    }

    /// Replaces the monotonic clock used for TLS mode transition grace windows.
    pub fn with_tls_clock(&self, clock: Arc<dyn Fn() -> Duration + Send + Sync>) {
        lock(&self.0.tls).clock = Some(clock);
    }

    /// Holds `view` as pulled now, whatever it replaces.
    pub fn hold(&self, view: View, etag: &str) {
        let _ = self.install(Arc::new(view), etag, Instant::now(), "pull");
    }

    /// Whether `view` has a lower generation than the view held for an object both know. The keys
    /// name the object with its UID, so a recreated object is unknown, never older.
    fn regresses(&self, view: &View) -> bool {
        let held = lock(&self.0.held);
        let Some(held) = held.as_ref() else {
            return false;
        };
        mimic_core::mesh::view::generations_regress(
            &held.view.generations,
            &view.generations,
            &held.view.services,
            &view.services,
        )
    }

    /// Applies a pulled view unless it is older than the one held (design §4.3).
    /// Returns the effective view installed (which keeps format-2 fields when merging format 1).
    pub(crate) fn offer(&self, view: Arc<View>, etag: &str) -> Option<Arc<View>> {
        if self.regresses(&view) {
            return None;
        }
        Some(self.install(view, etag, Instant::now(), "pull"))
    }

    fn install(
        &self,
        view: Arc<View>,
        etag: &str,
        contact: Instant,
        source: &'static str,
    ) -> Arc<View> {
        let view = {
            let mut tls = lock(&self.0.tls);
            if view.format == FORMAT_2 {
                let parsed_mode = view
                    .tls
                    .as_ref()
                    .and_then(|t| t.mode.parse::<TlsMode>().ok());
                let ports = view
                    .tls
                    .as_ref()
                    .map(|t| t.plain_ports.clone())
                    .unwrap_or_default();
                tls.plain_ports = ports;
                tls.last_v2 = Some(view.clone());
                if source == "state" {
                    tls.tracker = ModeTracker::new(tls.start_mode, parsed_mode);
                } else if let Some(mode) = parsed_mode {
                    let now = tls.now();
                    tls.tracker.apply_view(mode, now, false);
                }
                if tls.tracker.current() == TlsMode::Off
                    && let Some(certificate) = self.0.certificate.get()
                {
                    certificate.mode_is_off();
                }
                view
            } else if view.format == FORMAT
                && let Some(prev_v2) = tls.last_v2.as_ref()
            {
                let whole = if view.mesh { &view } else { prev_v2 }.services.len();
                let merged = merge_format1_onto_format2(&view, prev_v2, &self.0.limits);
                let left_out = whole - merged.services.len();
                if left_out > 0 {
                    tracing::warn!(target: "mesh", left_out, etag, "mesh view truncated");
                }
                Arc::new(merged)
            } else {
                view
            }
        };
        self.router().apply(&view);
        let table = Arc::new(Table::build_routed(&view, self.router()));
        let (services, endpoints) = (view.services.len(), view.service_endpoint_count());
        // Pulled or persisted alike; a view of `"mesh": false` has none (spec §4.1).
        let previous = self.0.admitter.set_contract(view.admission);
        if previous != view.admission {
            let (now, before) = (view.admission, previous);
            tracing::info!(
                target: "mesh",
                concurrency = now.map(|c| c.concurrency),
                rps = now.map(|c| c.rps),
                previous_concurrency = before.map(|c| c.concurrency),
                previous_rps = before.map(|c| c.rps),
                etag,
                "admission contract changed"
            );
        }
        self.admission_tick();
        *self.0.table.write().unwrap_or_else(PoisonError::into_inner) = table;
        self.0
            .services
            .set(i64::try_from(services).unwrap_or(i64::MAX));
        self.0
            .endpoints
            .set(i64::try_from(endpoints).unwrap_or(i64::MAX));
        let previous = lock(&self.0.held).replace(Held {
            view: view.clone(),
            etag: etag.to_string(),
            unquoted_etag: Arc::from(etag.trim_matches('"')),
        });
        drop(previous);
        self.0.seen.store(true, Ordering::Release);
        {
            let mut c = lock(&self.0.contact);
            c.at = Some(contact);
            c.stale_warned = false;
        }
        tracing::info!(
            target: "mesh",
            services,
            endpoints,
            etag,
            source,
            "mesh view applied"
        );
        view
    }

    /// A `304`, or the same view again: the view held is fresh.
    pub(crate) fn touch(&self) {
        let mut c = lock(&self.0.contact);
        c.at = Some(Instant::now());
        c.stale_warned = false;
    }

    /// Test hook (#443): the next pooled checkout hands out a connection that is already
    /// closed, as a pod closing it between the readiness check and the write would.
    #[doc(hidden)]
    pub fn poison_next_checkout(&self) {
        self.router().pools.poison_next();
    }

    /// Test hook (#443): the next fresh connection to a pod (a reconnect) is refused.
    #[doc(hidden)]
    pub fn refuse_next_reconnect(&self) {
        self.router().pools.refuse_next_fresh();
    }

    /// Test hook (#446): the retry budgets and the warning limiters held.
    #[doc(hidden)]
    pub fn retry_state_for_test(&self) -> (usize, usize) {
        self.router().retry_state()
    }

    /// Test hook (#449): the route deadlines armed now.
    #[doc(hidden)]
    pub fn armed_timers_for_test(&self) -> usize {
        self.router()
            .timers
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Test hook (#449): the retries counted in the budget window of Service `key`.
    #[doc(hidden)]
    pub fn window_retries_for_test(&self, key: &str) -> u64 {
        self.router().window_retries(key)
    }

    /// Test hook (#452): the requests counted in the budget window of Service `key`.
    #[doc(hidden)]
    pub fn window_requests_for_test(&self, key: &str) -> u64 {
        self.router().window_requests(key)
    }

    /// Test hook (#452): the `k`-th next value of the sidecar's random source (1: the next),
    /// without drawing it.
    #[doc(hidden)]
    pub fn peek_random_for_test(&self, k: u64) -> u64 {
        self.router().peek_random(k)
    }

    /// Test hook (#452): how many values the sidecar's random source gave so far.
    #[doc(hidden)]
    pub fn draws_for_test(&self) -> u64 {
        self.router().draws()
    }

    /// The view says `"mesh": false`: the workload's routing is off (spec §7.9).
    pub(crate) fn off(&self) -> bool {
        let table = self.0.table.read().unwrap_or_else(PoisonError::into_inner);
        table.loaded && !table.enabled
    }

    /// The inbound side removes the `x-mimic-*` fields of its app's responses (spec §4.1): the
    /// mesh is on, which holds for a state, unless the view held says `"mesh": false`.
    pub(crate) fn strips(&self) -> bool {
        !self.off()
    }

    /// The app sent a response the codec cannot frame and its connection is closed (spec §4.1).
    pub(crate) fn unframed_close(&self) {
        self.router().metrics.unframed_close();
    }

    /// The inbound side answered a refused app connection (spec §4.1 "Refused app connections"):
    /// the `x-mimic-origin` value to write, and the count.
    pub(crate) fn inbound_refusal(&self) -> String {
        self.router().metrics.inbound_refusal();
        self.origin()
    }

    /// The `x-mimic-origin` value of an answer the inbound side writes itself (spec §4.1); it
    /// counts nothing.
    pub(crate) fn origin(&self) -> String {
        match &self.0.pod {
            Some(pod) => format!("inbound; pod={pod}"),
            None => "inbound".to_string(),
        }
    }

    /// The admission state of the pod's inbound requests (spec §4.1 "Admission contract").
    pub(crate) fn admitter(&self) -> &Admitter {
        &self.0.admitter
    }

    /// One tick of the admission signals (spec §4.1 "Signals"): `run_age` calls it every
    /// 100 ms, `install` at each view.
    pub fn admission_tick(&self) {
        self.0.signals.tick(&self.0.admitter);
    }

    /// Test hook (#453): the admission counts now.
    #[doc(hidden)]
    pub fn admission_counts_for_test(&self) -> mimic_core::mesh::admission::Counts {
        self.0.admitter.counts()
    }

    /// `n` `x-mimic-*` fields were removed from a response of the app.
    pub(crate) fn stripped(&self, n: usize) {
        if n > 0 {
            self.router().metrics.stripped(n);
        }
    }

    /// The view is older than `MIMIC_MESH_STALE_AFTER`: its pod addresses are not used.
    pub(crate) fn stale(&self) -> bool {
        lock(&self.0.contact)
            .at
            .is_some_and(|at| at.elapsed() >= self.0.stale_after)
    }

    /// Removes the per-pod series of the endpoints that left the view 5 minutes before `now`.
    pub fn evict(&self, now: Instant) {
        self.router().metrics.evict(now);
    }

    /// Updates `mimic_mesh_view_age_seconds` and writes the stale warning once per streak.
    pub fn tick(&self) {
        self.evict(Instant::now());
        self.router().sweep();
        let (age, warn) = {
            let mut c = lock(&self.0.contact);
            let Some(at) = c.at else {
                return;
            };
            let age = at.elapsed();
            let warn = age >= self.0.stale_after && !std::mem::replace(&mut c.stale_warned, true);
            (age, warn)
        };
        self.0
            .age
            .set(i64::try_from(age.as_secs()).unwrap_or(i64::MAX));
        if warn {
            tracing::warn!(
                target: "mesh",
                age_seconds = age.as_secs(),
                stale_after_seconds = self.0.stale_after.as_secs(),
                "mesh view stale"
            );
        }
    }

    /// Ticks every second, and the admission signals every 100 ms, until `stop` completes.
    /// Once `MIMIC_MESH_STARTUP_WAIT` has passed without a view, held or persisted, the
    /// contract is unknown: one warning (spec §4.1).
    pub async fn run_age(self, stop: impl std::future::Future<Output = ()>) {
        let ticking = async {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                self.tick();
            }
        };
        let signals = async {
            let mut interval = tokio::time::interval(SIGNALS_TICK);
            // A stalled runtime gives one longer step, not a burst of ticks.
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                self.admission_tick();
            }
        };
        let unknown = async {
            tokio::time::sleep_until((self.0.started + self.0.startup_wait).into()).await;
            if !self.0.seen.load(Ordering::Acquire) {
                tracing::warn!(target: "mesh", "admission contract unknown");
            }
        };
        tokio::select! {
            () = stop => {}
            ((), (), ()) = async { tokio::join!(unknown, ticking, signals) } => {}
        }
    }

    /// `Ok` once the sidecar can take traffic: it holds a view, does not follow one, or has
    /// waited `MIMIC_MESH_STARTUP_WAIT` for it.
    pub fn ready(&self) -> Result<(), String> {
        if !self.0.follows
            || self.0.seen.load(Ordering::Acquire)
            || self.0.started.elapsed() >= self.0.startup_wait
        {
            Ok(())
        } else {
            Err("waiting for the mesh view".to_string())
        }
    }

    /// Reads the view of the state file, when there is a valid one (spec §7.9). Its mode is not
    /// applied: the mode comes from the mode state file.
    pub async fn restore(&self) {
        let path = self.0.state_file.clone();
        if path.as_os_str().is_empty() {
            return;
        }
        let limits = self.0.limits.clone();
        let read = tokio::task::spawn_blocking(move || store::read(&path, &limits))
            .await
            .unwrap_or_else(|_| Err("read task failed".to_string()));
        match read {
            Ok(Some((fetched_at, view, etag))) => {
                let age = Duration::from_secs(unix_now().saturating_sub(fetched_at));
                let contact = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
                self.install(Arc::new(view), &etag, contact, "state");
            }
            Ok(None) => {}
            Err(reason) => tracing::warn!(target: "mesh", reason, "mesh state ignored"),
        }
    }

    /// Writes the view held to the state file; a failure is a warning and nothing else. The next
    /// start reads the file with the same bounds: a view that it would refuse does not replace the
    /// last one, which holds the mode (spec §7.13 "Saved view").
    pub(crate) async fn save(&self, view: &View) {
        let path = self.0.state_file.clone();
        if path.as_os_str().is_empty() {
            return;
        }
        let json = view.to_json();
        let limits = self.0.limits.clone();
        let written = tokio::task::spawn_blocking(move || {
            View::from_json(&json, &limits)?;
            store::write(&path, unix_now(), &json)
        })
        .await
        .unwrap_or_else(|_| Err("write task failed".to_string()));
        if let Err(reason) = written {
            tracing::warn!(target: "mesh", reason, "mesh state not saved");
        }
    }

    pub(crate) fn limits(&self) -> &Limits {
        &self.0.limits
    }
}
