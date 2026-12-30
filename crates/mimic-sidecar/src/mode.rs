//! The mode state of the sidecar (spec §3, §8 "Mode state"): `none`, `discovery` or `mock`, with the
//! latency factor, the TCP policy (#608) and the match policy (#607). It starts from the state
//! file of the pod, else from `MIMIC_MODE` and `MIMIC_MOCK_TCP` (match always starts `strict`),
//! and follows the `Mimic-Mode`, `Mimic-Latency-Factor`, `Mimic-Mock-Tcp` and `Mimic-Mock-Match`
//! headers of the egress pulls (§7.7). An external sidecar with neither makes no real call until
//! the first answer (§7.11, #900). It also holds its workload lists here (§7.11, #887). The mock
//! (`crate::mock`) reads it when an outbound connection or request begins.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mimic_core::Mode;
use mimic_core::discovery::paths::Paths;
use mimic_core::discovery::policy::{parse_discovery_until_epoch, parse_discovery_until_header};
use mimic_core::discovery::redact::Redactor;
use mimic_core::mock::{
    DEFAULT_FACTOR, MatchPolicy, TcpPolicy, factor_number, parse_factor, parse_factor_header,
    parse_match_header, parse_match_headers_header, parse_mode_header, parse_tcp_header,
    sanitize_match_headers,
};
use mimic_core::proxy::tls::Exclusions;
use mimic_runtime::config::{ConfigError, Env};
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;

use crate::tcp_log::TcpLog;

const MODE_VAR: &str = "MIMIC_MODE";
const FACTOR_VAR: &str = "MIMIC_MOCK_LATENCY_FACTOR";
const PASSTHROUGH_VAR: &str = "MIMIC_MOCK_PASSTHROUGH";
const MAX_PENDING_VAR: &str = "MIMIC_MOCK_MAX_PENDING";
const TCP_VAR: &str = "MIMIC_MOCK_TCP";
const DISCOVERY_UNTIL_VAR: &str = "MIMIC_DISCOVERY_UNTIL";
const MAX_PENDING_RANGE: std::ops::RangeInclusive<usize> = 1..=65_536;
/// Mocked requests pending at once unless `MIMIC_MOCK_MAX_PENDING` says otherwise.
pub const DEFAULT_MAX_PENDING: usize = 1024;

/// The state file is read up to this many bytes: a valid one has about 40.
const MAX_STATE_BYTES: u64 = 1024;
/// A `value` of `mode unknown` is cut to this many bytes.
const MAX_VALUE_BYTES: usize = 32;

/// `MIMIC_MODE`, `MIMIC_MOCK_LATENCY_FACTOR` and `MIMIC_MOCK_PASSTHROUGH`, and where the
/// mode is saved.
#[derive(Debug, Clone)]
pub struct ModeConfig {
    pub mode: Mode,
    /// `MIMIC_MODE` is not set: `mode` is only a default, and an external sidecar does not follow
    /// it (spec §7.11, #900).
    pub mode_unset: bool,
    /// Latency factor in hundredths.
    pub factor: u32,
    /// Hosts, suffixes and addresses that mock mode passes through (spec §8).
    pub passthrough: Exclusions,
    /// `MIMIC_TLS_EXCLUDE` and `MIMIC_DISCOVERY_REDACT_NAMES`, to which the workload lists are
    /// added. `main` sets them from the configuration of their own modules.
    pub exclusions: Exclusions,
    pub redact_names: Vec<String>,
    /// `MIMIC_DISCOVERY_PATHS`, to which the workload list is added (spec §7.11, #986).
    pub paths: Vec<String>,
    /// The role `external`, set by `main`: before its lists, the sidecar records nothing and
    /// decrypts nothing (spec §7.11, #887).
    pub external: bool,
    /// Mocked requests pending at once (spec §8 "Bounds").
    pub max_pending: usize,
    /// The TCP policy until a pull says otherwise (spec §8 "Opaque TCP in mock", #608).
    pub tcp: TcpPolicy,
    /// Optional UTC discovery deadline (Unix epoch seconds) from `MIMIC_DISCOVERY_UNTIL` (#985).
    pub discovery_until: Option<u64>,
    /// `<MIMIC_TRUST_DIR>/state/mode`.
    pub state_file: PathBuf,
}

impl ModeConfig {
    pub fn from_env(env: &Env, trust_dir: &Path) -> Result<ModeConfig, ConfigError> {
        let given = env.optional(MODE_VAR);
        let mode = match given {
            None => Mode::Discovery,
            Some(value) => value
                .parse()
                .map_err(|reason| ConfigError::invalid(MODE_VAR, value, reason))?,
        };
        let factor = match env.optional(FACTOR_VAR) {
            None => DEFAULT_FACTOR,
            Some(value) => parse_factor(value).ok_or_else(|| {
                ConfigError::invalid(FACTOR_VAR, value, "expected a decimal from 0 to 100")
            })?,
        };
        let passthrough = match env.optional(PASSTHROUGH_VAR) {
            None => Exclusions::default(),
            Some(value) => Exclusions::parse(value)
                .map_err(|reason| ConfigError::invalid(PASSTHROUGH_VAR, value, reason))?,
        };
        let max_pending = match env.optional(MAX_PENDING_VAR) {
            None => DEFAULT_MAX_PENDING,
            Some(value) => value
                .parse::<usize>()
                .ok()
                .filter(|n| MAX_PENDING_RANGE.contains(n))
                .ok_or_else(|| {
                    ConfigError::invalid(
                        MAX_PENDING_VAR,
                        value,
                        "expected a number from 1 to 65536",
                    )
                })?,
        };
        let tcp = match env.optional(TCP_VAR) {
            None => TcpPolicy::Relay,
            Some(value) => value
                .parse()
                .map_err(|reason| ConfigError::invalid(TCP_VAR, value, reason))?,
        };
        let discovery_until = match env.optional(DISCOVERY_UNTIL_VAR) {
            None => None,
            Some(value) => Some(parse_discovery_until_epoch(value).ok_or_else(|| {
                ConfigError::invalid(
                    DISCOVERY_UNTIL_VAR,
                    value,
                    "expected positive Unix epoch seconds",
                )
            })?),
        };
        Ok(ModeConfig {
            mode,
            mode_unset: given.is_none(),
            factor,
            passthrough,
            exclusions: Exclusions::default(),
            redact_names: Vec::new(),
            paths: Vec::new(),
            external: false,
            max_pending,
            tcp,
            discovery_until,
            state_file: trust_dir.join("state").join("mode"),
        })
    }
}

impl Default for ModeConfig {
    fn default() -> ModeConfig {
        ModeConfig {
            mode: Mode::Discovery,
            mode_unset: false,
            factor: DEFAULT_FACTOR,
            passthrough: Exclusions::default(),
            exclusions: Exclusions::default(),
            redact_names: Vec::new(),
            paths: Vec::new(),
            external: false,
            max_pending: DEFAULT_MAX_PENDING,
            tcp: TcpPolicy::Relay,
            discovery_until: None,
            state_file: PathBuf::new(),
        }
    }
}

/// What an answer of the controller says about the mode: a `200`, a `304`, or a refusal that
/// carries it (#900).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announced {
    /// `Err` holds the value as received (cut), empty when the header is absent.
    pub mode: Result<Mode, String>,
    pub factor: Option<u32>,
    /// `Mimic-Mock-Tcp` (#608): `None` when absent, `Err` with the value (cut) when invalid.
    pub tcp: Option<Result<TcpPolicy, String>>,
    /// `Mimic-Mock-Match` (#607): `None` when absent, `Err` with the value (cut) when invalid.
    pub matching: Option<Result<MatchPolicy, String>>,
    /// `Mimic-Mock-Match-Headers` (#989): `None` when absent, `Err` with the value (cut) when invalid.
    pub match_headers: Option<Result<Vec<String>, String>>,
    /// `Mimic-Discovery-Until` (#985): `None` when absent, `Some(Ok(Some(ts)))` when bounded,
    /// `Some(Ok(None))` when empty (unbounded or not discovery), `Some(Err(raw))` when invalid.
    pub discovery_until: Option<Result<Option<u64>, String>>,
}

impl Announced {
    /// Reads `Mimic-Mode`, `Mimic-Latency-Factor`, `Mimic-Mock-Tcp`, `Mimic-Mock-Match`,
    /// `Mimic-Mock-Match-Headers`, and `Mimic-Discovery-Until` of an answer.
    pub fn from_headers(headers: &reqwest::header::HeaderMap) -> Announced {
        let values = |name: &str| -> Vec<&str> {
            headers
                .get_all(name)
                .iter()
                .map(|v| v.to_str().unwrap_or("\u{fffd}"))
                .collect()
        };
        let modes = values("mimic-mode");
        let mode = parse_mode_header(&modes).ok_or_else(|| cut(&modes.join(",")));
        let tcp = values("mimic-mock-tcp");
        let matching = values("mimic-mock-match");
        let match_headers = values("mimic-mock-match-headers");
        let until = values("mimic-discovery-until");
        Announced {
            mode,
            factor: parse_factor_header(&values("mimic-latency-factor")),
            tcp: (!tcp.is_empty())
                .then(|| parse_tcp_header(&tcp).ok_or_else(|| cut(&tcp.join(",")))),
            matching: (!matching.is_empty())
                .then(|| parse_match_header(&matching).ok_or_else(|| cut(&matching.join(",")))),
            match_headers: (!match_headers.is_empty()).then(|| {
                parse_match_headers_header(&match_headers)
                    .ok_or_else(|| cut(&match_headers.join(",")))
            }),
            discovery_until: (!until.is_empty())
                .then(|| parse_discovery_until_header(&until).ok_or_else(|| cut(&until.join(",")))),
        }
    }
}

fn redact_names(value: &str) -> Result<Vec<String>, String> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    crate::discovery::parse_names(value)
}

fn cut(value: &str) -> String {
    let mut end = value.len().min(MAX_VALUE_BYTES);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Where the current mode comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// An external sidecar that does not know its mode.
    Start,
    Env,
    State,
    Pull,
    Expiry,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Start => "start",
            Source::Env => "env",
            Source::State => "state",
            Source::Pull => "pull",
            Source::Expiry => "expiry",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ToLabel {
    to: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ModeLabel {
    mode: &'static str,
}

/// The headers of the workload lists (spec §7.7, #887).
const LIST_HEADERS: [&str; 4] = [
    "mimic-mock-passthrough",
    "mimic-tls-exclude",
    "mimic-discovery-redact",
    "mimic-discovery-paths",
];

/// The workload lists of an external sidecar, each added to the entries of its variable (spec
/// §7.11, #887). `None`: the controller sent none, and the variable alone applies.
#[derive(Clone, Default)]
pub struct Lists {
    pub passthrough: Option<Arc<Exclusions>>,
    pub exclusions: Option<Arc<Exclusions>>,
    pub redactor: Option<Redactor>,
    pub paths: Option<Arc<Paths>>,
}

/// The value held of a list header, and whether the warning of an invalid one is written.
#[derive(Default)]
struct Held {
    value: Option<String>,
    invalid: bool,
    /// The warning that the controller never sent the list is written.
    missing: bool,
}

/// Every mode, for the series that exist from the start.
const MODES: [Mode; 3] = [Mode::None, Mode::Discovery, Mode::Mock];

struct Current {
    mode: Mode,
    factor: u32,
    tcp: TcpPolicy,
    matching: MatchPolicy,
    discovery_until: Option<u64>,
    /// Answers without a valid mode are under way: their warning is written.
    unknown: bool,
    /// Answers in mock with an invalid `Mimic-Mock-Tcp` are under way: their warning is written.
    tcp_unknown: bool,
    /// Answers with an invalid `Mimic-Mock-Match` are under way: their warning is written.
    match_unknown: bool,
    /// Opt-in allowlisted business headers for mock matching (#989).
    match_headers: Vec<String>,
    /// Answers with an invalid `Mimic-Mock-Match-Headers` are under way: their warning is written.
    match_headers_unknown: bool,
    /// Redact names pulled via `Mimic-Discovery-Redact` on an external sidecar (#887, #989).
    pulled_redact_names: Option<Vec<String>>,
    /// Answers with an invalid `Mimic-Discovery-Until` are under way: their warning is written.
    until_unknown: bool,
    /// The last write of the state file failed: its warning is written.
    unsaved: bool,
    lists: Lists,
    /// By [`LIST_HEADERS`].
    held: [Held; 4],
}

fn base_redactor(config: &ModeConfig, pulled: Option<&[String]>) -> Redactor {
    match pulled {
        Some(names) => Redactor::new(config.redact_names.iter().chain(names).map(String::as_str)),
        None => Redactor::new(config.redact_names.iter().map(String::as_str)),
    }
}

/// Rebuilds `current.lists.redactor` and re-sanitizes `current.match_headers`.
/// On an external sidecar, never sets `lists.redactor` before `pulled_redact_names` is known,
/// preserving `gate_recording()` (spec §7.11, #887).
fn rebuild_redactor(config: &ModeConfig, current: &mut Current) {
    if config.external {
        let Some(pulled) = current.pulled_redact_names.as_deref() else {
            return;
        };
        let base = base_redactor(config, Some(pulled));
        current.match_headers =
            sanitize_match_headers(current.match_headers.iter().map(String::as_str), &base);
        current.lists.redactor = Some(
            base.with_allowed_outbound_headers(current.match_headers.iter().map(String::as_str)),
        );
    } else {
        let base = base_redactor(config, None);
        current.match_headers =
            sanitize_match_headers(current.match_headers.iter().map(String::as_str), &base);
        current.lists.redactor = Some(
            base.with_allowed_outbound_headers(current.match_headers.iter().map(String::as_str)),
        );
    }
}

struct Inner {
    /// The variables, to which the workload lists are added.
    config: ModeConfig,
    current: Mutex<Current>,
    state_file: PathBuf,
    gauge: Gauge,
    /// `mimic_mode{mode}`: 1 for the current mode, 0 for the others.
    modes: Family<ModeLabel, Gauge>,
    /// What discovery reads to decide whether to record: see [`ModeState::recording`].
    recording: Arc<AtomicBool>,
    /// `mimic_mock_latency_factor`: the factor held as a decimal, in both modes.
    factor_gauge: Gauge<f64, AtomicU64>,
    /// `mimic_mock_mode_switches_total{to}`.
    switches: Family<ToLabel, Counter>,
    /// Counts the changes of mode: a period of the miss log (spec §8) is one value.
    epoch: AtomicU64,
    /// The mode and the TCP policy, for the connections that wait for a change of them (spec §8
    /// "Switching").
    watch: tokio::sync::watch::Sender<(Mode, TcpPolicy)>,
    /// False in an external sidecar until something gives its mode: the mode and the policy then
    /// refuse each call (spec §7.11, #900).
    known: tokio::sync::watch::Sender<bool>,
    /// Set when a view changed the mode: the pull client pulls at once (spec §7.9, #608).
    pull_now: tokio::sync::Notify,
    /// Wakes the background discovery-expiry task when `discovery_until` changes or `Inner` drops (#985).
    expiry_wake: Arc<tokio::sync::Notify>,
    /// What is logged of opaque TCP in mock (#608).
    tcp_log: TcpLog,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.expiry_wake.notify_one();
    }
}

/// The mode and latency factor of the sidecar, shared between the pull client and its readers.
#[derive(Clone)]
pub struct ModeState(Arc<Inner>);

impl Default for ModeState {
    /// Discovery, factor 1, no state file.
    fn default() -> ModeState {
        ModeState::new(&ModeConfig::default())
    }
}

impl ModeState {
    fn new(config: &ModeConfig) -> ModeState {
        let known = !(config.external && config.mode_unset);
        let (mode, tcp) = if known {
            (config.mode, config.tcp)
        } else {
            (Mode::Mock, TcpPolicy::Refuse)
        };
        let discovery_until = (mode == Mode::Discovery)
            .then_some(config.discovery_until)
            .flatten();
        ModeState(Arc::new(Inner {
            current: Mutex::new(Current {
                mode,
                factor: config.factor,
                tcp,
                matching: MatchPolicy::Strict,
                discovery_until,
                unknown: false,
                tcp_unknown: false,
                match_unknown: false,
                match_headers: Vec::new(),
                match_headers_unknown: false,
                pulled_redact_names: None,
                until_unknown: false,
                unsaved: false,
                lists: Lists::default(),
                held: Default::default(),
            }),
            config: config.clone(),
            state_file: config.state_file.clone(),
            gauge: Gauge::default(),
            modes: Family::default(),
            recording: Arc::new(AtomicBool::new(mode != Mode::None && !config.external)),
            factor_gauge: Gauge::default(),
            switches: Family::default(),
            epoch: AtomicU64::new(0),
            watch: tokio::sync::watch::Sender::new((mode, tcp)),
            known: tokio::sync::watch::Sender::new(known),
            pull_now: tokio::sync::Notify::new(),
            expiry_wake: Arc::new(tokio::sync::Notify::new()),
            tcp_log: TcpLog::default(),
        }))
    }

    /// The state at start: the state file when it holds a valid one, else the configuration,
    /// else unknown (an external sidecar, spec §7.11).
    /// Registers `mimic_mock_mode`.
    pub async fn start(config: &ModeConfig, metrics: &mut Metrics) -> ModeState {
        let state = ModeState::new(config);
        metrics.registry_mut().register(
            "mock_mode",
            "1 when the sidecar is in mock mode, 0 in discovery and none",
            state.0.gauge.clone(),
        );
        metrics.registry_mut().register(
            "mode",
            "1 for the mode the sidecar is in (none, discovery or mock), 0 for the others",
            state.0.modes.clone(),
        );
        // All series exist from the start, at 0.
        for mode in MODES {
            let _ = state
                .0
                .switches
                .get_or_create(&ToLabel { to: mode.as_str() });
        }
        metrics.registry_mut().register(
            "mock_mode_switches",
            "Mode changes applied, by the mode taken",
            state.0.switches.clone(),
        );
        state.0.tcp_log.register(metrics);
        metrics.registry_mut().register(
            "mock_latency_factor",
            "Latency factor held (it applies in mock mode only)",
            state.0.factor_gauge.clone(),
        );
        let mut source = if state.known() {
            Source::Env
        } else {
            Source::Start
        };
        if !config.state_file.as_os_str().is_empty() {
            let path = config.state_file.clone();
            let read = tokio::task::spawn_blocking(move || read_state(&path))
                .await
                .unwrap_or_else(|_| Err("read task failed".to_string()));
            match read {
                Ok(Some((mode, factor, tcp, discovery_until))) => {
                    let mut current = state.current();
                    (current.mode, current.factor) = (mode, factor);
                    // A file written before #608 has no policy: `MIMIC_MOCK_TCP` gives it.
                    current.tcp = tcp.unwrap_or(config.tcp);
                    current.discovery_until = (mode == Mode::Discovery)
                        .then_some(discovery_until)
                        .flatten();
                    state.0.known.send_replace(true);
                    source = Source::State;
                }
                Ok(None) => {}
                Err(reason) => {
                    tracing::warn!(target: "mock", reason, "mode state ignored");
                }
            }
        }
        let expired = {
            let mut current = state.current();
            if current.mode == Mode::Discovery
                && current
                    .discovery_until
                    .is_some_and(|until| now_secs() >= until)
            {
                current.mode = Mode::None;
                current.discovery_until = None;
                true
            } else {
                false
            }
        };
        if expired {
            source = Source::Expiry;
            let (mode, factor) = state.get();
            state.save(mode, factor, state.tcp(), None).await;
        }
        let (mode, factor) = state.get();
        let tcp = state.tcp();
        let matching = state.matching();
        state.0.watch.send_replace((mode, tcp));
        state.publish(mode, factor);
        changed(mode, None, factor, tcp, matching, source);
        state.spawn_expiry_task();
        state
    }

    fn spawn_expiry_task(&self) {
        let weak = Arc::downgrade(&self.0);
        let wake = self.0.expiry_wake.clone();
        tokio::spawn(async move {
            loop {
                let notified = wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let until = {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    let state = ModeState(inner);
                    let until = state.discovery_until();
                    if let Some(deadline) = until {
                        let now = now_secs();
                        if now >= deadline {
                            state.expire_if_due(now);
                            continue;
                        }
                    }
                    until
                };
                match until {
                    Some(deadline) => {
                        let now = now_secs();
                        let wait_secs = deadline.saturating_sub(now).min(86_400);
                        if wait_secs == 0 {
                            continue;
                        }
                        tokio::select! {
                            () = notified => {}
                            () = tokio::time::sleep(std::time::Duration::from_secs(wait_secs)) => {}
                        }
                    }
                    None => notified.await,
                }
            }
        });
    }

    /// Shows `mode` and `factor` in the gauges and to discovery.
    fn publish(&self, mode: Mode, factor: u32) {
        self.gate_recording();
        self.0.gauge.set(i64::from(mode == Mode::Mock));
        for known in MODES {
            self.0
                .modes
                .get_or_create(&ModeLabel {
                    mode: known.as_str(),
                })
                .set(i64::from(known == mode));
        }
        self.0.factor_gauge.set(f64::from(factor) / 100.0);
    }

    fn gate_recording(&self) {
        let current = self.current();
        let names = !self.0.config.external || current.lists.redactor.is_some();
        self.0
            .recording
            .store(current.mode != Mode::None && names, Ordering::Release);
    }

    /// Whether TLS can be decrypted: an external sidecar without its list does not know what the
    /// user excluded (spec §7.11, #887).
    pub(crate) fn exclusions_known(&self) -> bool {
        !self.0.config.external || self.current().lists.exclusions.is_some()
    }

    /// False while the mode is `none`, and in an external sidecar without the names to redact:
    /// nothing is recorded, nothing is kept for discovery.
    pub fn recording(&self) -> Arc<AtomicBool> {
        self.0.recording.clone()
    }

    fn current(&self) -> MutexGuard<'_, Current> {
        self.0
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self) -> (Mode, u32) {
        let current = self.current();
        (current.mode, current.factor)
    }

    pub fn mode(&self) -> Mode {
        self.get().0
    }

    /// False in an external sidecar until something gives its mode (spec §7.11, #900).
    pub fn known(&self) -> bool {
        *self.0.known.borrow()
    }

    /// Resolves once the mode is known (at once when it is).
    pub async fn becomes_known(&self) {
        // The sender lives as long as `self`.
        let _ = self.0.known.subscribe().wait_for(|known| *known).await;
    }

    /// Changes with each change of mode.
    pub fn epoch(&self) -> u64 {
        self.0.epoch.load(Ordering::Acquire)
    }

    /// Resolves once the mode is `mode` (at once when it is). Used by open connections to
    /// notice a switch.
    pub async fn reaches(&self, mode: Mode) {
        let mut watch = self.0.watch.subscribe();
        // The sender lives as long as `self`.
        let _ = watch.wait_for(|current| current.0 == mode).await;
    }

    /// Resolves once the mode is not `mode` (at once when it already is not).
    pub async fn leaves(&self, mode: Mode) {
        let mut watch = self.0.watch.subscribe();
        let _ = watch.wait_for(|current| current.0 != mode).await;
    }

    /// Asks the pull client for a pull at once; a pull in flight ends first (spec §7.9).
    pub fn request_pull(&self) {
        self.0.pull_now.notify_one();
    }

    /// Resolves when a pull was asked for since the last time it resolved.
    pub async fn pull_requested(&self) {
        self.0.pull_now.notified().await;
    }

    /// The `Mimic-Relayed` of the next pull (spec §7.7): `None` outside mock or with an empty
    /// relayed set.
    pub fn relayed_header(&self) -> Option<String> {
        if self.mode() != Mode::Mock {
            return None;
        }
        self.0.tcp_log.header(self.epoch())
    }

    /// A relayed connection to `dst` (spec §8 "Relayed connections"), in the current mode
    /// period; returns that period.
    pub fn relayed(&self, dst: std::net::SocketAddr, traffic: &'static str) -> u64 {
        let epoch = self.epoch();
        self.0.tcp_log.relayed(epoch, dst, traffic);
        epoch
    }

    /// Resolves with the period once the mode is `mock` with `relay`, or with `None` once it
    /// is `mock` with `refuse` (at once when it already is either).
    pub async fn in_mock(&self) -> Option<u64> {
        let mut watch = self.0.watch.subscribe();
        let policy = watch
            .wait_for(|current| current.0 == Mode::Mock)
            .await
            .map_or(TcpPolicy::Refuse, |current| current.1);
        (policy == TcpPolicy::Relay).then(|| self.epoch())
    }

    /// Resolves once the state is no longer `mock` with `relay`.
    pub async fn leaves_relay(&self) {
        let mut watch = self.0.watch.subscribe();
        let _ = watch
            .wait_for(|current| *current != (Mode::Mock, TcpPolicy::Relay))
            .await;
    }

    /// What is logged of opaque TCP in mock.
    pub fn tcp_log(&self) -> &TcpLog {
        &self.0.tcp_log
    }

    /// The TCP policy held (spec §8 "Opaque TCP in mock").
    pub fn tcp(&self) -> TcpPolicy {
        self.current().tcp
    }

    /// The match policy held (spec §8 "Match policy", #607).
    pub fn matching(&self) -> MatchPolicy {
        self.current().matching
    }

    /// The allowlisted non-secret business headers held for mock matching (#989).
    pub fn match_headers(&self) -> Vec<String> {
        self.current().match_headers.clone()
    }

    /// The UTC discovery deadline (Unix epoch seconds), if discovery is time-bounded (#985).
    pub fn discovery_until(&self) -> Option<u64> {
        let current = self.current();
        (current.mode == Mode::Discovery)
            .then_some(current.discovery_until)
            .flatten()
    }

    /// Switches `discovery` to `none` (`source: expiry`) when `now >= discovery_until` (#985).
    /// Returns `true` if a transition happened.
    pub fn expire_if_due(&self, now: u64) -> bool {
        let (factor, tcp, matching) = {
            let mut current = self.current();
            if current.mode != Mode::Discovery
                || !current.discovery_until.is_some_and(|until| now >= until)
            {
                return false;
            }
            current.mode = Mode::None;
            current.discovery_until = None;
            (current.factor, current.tcp, current.matching)
        };
        self.0.epoch.fetch_add(1, Ordering::AcqRel);
        self.0.watch.send_replace((Mode::None, tcp));
        self.publish(Mode::None, factor);
        self.0
            .switches
            .get_or_create(&ToLabel {
                to: Mode::None.as_str(),
            })
            .inc();
        changed(
            Mode::None,
            Some(Mode::Discovery),
            factor,
            tcp,
            matching,
            Source::Expiry,
        );
        if !self.0.state_file.as_os_str().is_empty() {
            let state = self.clone();
            tokio::spawn(async move {
                state.save(Mode::None, factor, tcp, None).await;
            });
        }
        true
    }

    /// The workload lists held (spec §7.11, #887).
    pub fn lists(&self) -> Lists {
        self.current().lists.clone()
    }

    /// Applies the workload lists of a `200` or `304`. An absent header or an invalid value keeps
    /// the list held (one warning per streak of invalid values).
    pub fn observe_lists(&self, headers: &reqwest::header::HeaderMap) {
        let config = &self.0.config;
        if !config.external {
            return;
        }
        for (at, header) in LIST_HEADERS.into_iter().enumerate() {
            let Some(value) = headers.get(header) else {
                let held = &mut self.current().held[at];
                if config.external && held.value.is_none() && !held.missing {
                    held.missing = true;
                    tracing::warn!(target: "mock", header, "workload list missing");
                }
                continue;
            };
            // An invalid entry, so that a value that is not text is refused below.
            let value = value.to_str().unwrap_or("\u{fffd}");
            let mut current = self.current();
            let entries = if current.held[at].value.as_deref() == Some(value) {
                current.held[at].invalid = false;
                continue;
            } else if at == 2 {
                redact_names(value).map(|names| {
                    let count = names.len();
                    current.pulled_redact_names = Some(names);
                    rebuild_redactor(config, &mut current);
                    count
                })
            } else if at == 3 {
                Paths::parse(value).map(|list| {
                    let all = config.paths.iter().chain(list.entries());
                    current.lists.paths = Some(Arc::new(Paths::new(all.map(String::as_str))));
                    list.entries().len()
                })
            } else {
                Exclusions::parse(value).map(|list| {
                    let entries = list.len();
                    if at == 0 {
                        current.lists.passthrough = Some(Arc::new(config.passthrough.and(list)));
                    } else {
                        current.lists.exclusions = Some(Arc::new(config.exclusions.and(list)));
                    }
                    entries
                })
            };
            let first = !std::mem::replace(&mut current.held[at].invalid, entries.is_err());
            if entries.is_ok() {
                current.held[at].value = Some(value.to_string());
            }
            drop(current);
            match entries {
                Ok(entries) => {
                    tracing::info!(target: "mock", header, entries, "workload list changed");
                }
                Err(_) if first => tracing::warn!(target: "mock", header, "workload list invalid"),
                Err(_) => {}
            }
        }
        self.gate_recording();
    }

    /// The latency factor in hundredths.
    pub fn factor(&self) -> u32 {
        self.get().1
    }

    /// Applies `Mimic-Mock-Match-Headers` from an answer (#989). Absent or invalid values keep
    /// the current list (one warning per streak); an empty value clears it.
    fn observe_match_headers(&self, header: Option<Result<Vec<String>, String>>) {
        let config = &self.0.config;
        match header {
            Some(Ok(raw)) => {
                let mut current = self.current();
                current.match_headers_unknown = false;
                let base = base_redactor(config, current.pulled_redact_names.as_deref());
                let sanitized = sanitize_match_headers(raw.iter().map(String::as_str), &base);
                if sanitized != current.match_headers {
                    current.match_headers = sanitized.clone();
                    rebuild_redactor(config, &mut current);
                    drop(current);
                    tracing::info!(target: "mock", headers = ?sanitized, "mock match headers changed");
                }
            }
            Some(Err(value)) => {
                let mut current = self.current();
                if !std::mem::replace(&mut current.match_headers_unknown, true) {
                    drop(current);
                    tracing::warn!(target: "mock", value, "mock match headers unknown");
                }
            }
            None => {
                self.current().match_headers_unknown = false;
            }
        }
    }

    /// Applies the mode of an answer. An answer without a valid `Mimic-Mode` keeps
    /// the current one (one warning per streak of them). In mock, a valid `Mimic-Mock-Tcp`
    /// gives the policy; an absent or invalid one keeps it (one warning per streak, #608).
    /// In every mode, a valid `Mimic-Mock-Match` gives the match policy; an absent or invalid
    /// one keeps it (one warning per streak, #607).
    pub async fn observe(&self, announced: Announced) {
        let mode = match announced.mode {
            Ok(mode) => mode,
            Err(value) => {
                let mut current = self.current();
                if !std::mem::replace(&mut current.unknown, true) {
                    drop(current);
                    tracing::warn!(target: "mock", value, "mode unknown");
                }
                return;
            }
        };
        self.observe_match_headers(announced.match_headers);
        let (previous, previous_factor, previous_tcp, previous_matching, previous_until) = {
            let mut current = self.current();
            current.unknown = false;
            (
                current.mode,
                current.factor,
                current.tcp,
                current.matching,
                current.discovery_until,
            )
        };
        let known = self.known();
        // The policy of a sidecar that did not know its mode is not one to keep.
        let kept_tcp = if known {
            previous_tcp
        } else {
            self.0.config.tcp
        };
        let factor = announced.factor.unwrap_or(previous_factor);
        let tcp = match announced.tcp {
            Some(Ok(tcp)) if mode == Mode::Mock => {
                self.current().tcp_unknown = false;
                tcp
            }
            Some(Err(value)) if mode == Mode::Mock => {
                let mut current = self.current();
                if !std::mem::replace(&mut current.tcp_unknown, true) {
                    drop(current);
                    tracing::warn!(target: "mock", value, "mock tcp unknown");
                }
                kept_tcp
            }
            None if mode == Mode::Mock => {
                self.current().tcp_unknown = false;
                kept_tcp
            }
            _ => kept_tcp,
        };
        let matching = match announced.matching {
            Some(Ok(matching)) => {
                self.current().match_unknown = false;
                matching
            }
            Some(Err(value)) => {
                let mut current = self.current();
                if !std::mem::replace(&mut current.match_unknown, true) {
                    drop(current);
                    tracing::warn!(target: "mock", value, "mock match unknown");
                }
                previous_matching
            }
            None => {
                self.current().match_unknown = false;
                previous_matching
            }
        };
        let discovery_until = match announced.discovery_until {
            Some(Ok(until)) => {
                self.current().until_unknown = false;
                (mode == Mode::Discovery).then_some(until).flatten()
            }
            Some(Err(value)) => {
                let mut current = self.current();
                if !std::mem::replace(&mut current.until_unknown, true) {
                    drop(current);
                    tracing::warn!(target: "mock", value, "discovery until unknown");
                }
                (mode == Mode::Discovery)
                    .then_some(previous_until)
                    .flatten()
            }
            None => {
                self.current().until_unknown = false;
                (mode == Mode::Discovery)
                    .then_some(previous_until)
                    .flatten()
            }
        };
        // The first answer is saved also when it changes no value: the next start then knows the mode.
        if known
            && (mode, factor, tcp, matching, discovery_until)
                == (
                    previous,
                    previous_factor,
                    previous_tcp,
                    previous_matching,
                    previous_until,
                )
        {
            return;
        }
        // Saved before it is applied, so that a restart never resumes an older mode. The state
        // file does not hold the match policy (#607).
        if !known
            || (mode, factor, tcp, discovery_until)
                != (previous, previous_factor, previous_tcp, previous_until)
        {
            self.save(mode, factor, tcp, discovery_until).await;
        }
        {
            let mut current = self.current();
            (
                current.mode,
                current.factor,
                current.tcp,
                current.matching,
                current.discovery_until,
            ) = (mode, factor, tcp, matching, discovery_until);
            // The first known mode also starts a period: the misses before it do not use its log limit.
            if !known || mode != previous {
                self.0.epoch.fetch_add(1, Ordering::AcqRel);
            }
        }
        if discovery_until != previous_until {
            self.0.expiry_wake.notify_one();
        }
        if (mode, tcp) != (previous, previous_tcp) {
            self.0.watch.send_replace((mode, tcp));
        }
        if (mode, factor) != (previous, previous_factor) {
            self.publish(mode, factor);
        }
        if !known {
            self.0.known.send_replace(true);
        }
        // Counted when applied, whether or not the state file was written (spec §9).
        if mode != previous {
            self.0
                .switches
                .get_or_create(&ToLabel { to: mode.as_str() })
                .inc();
        }
        changed(mode, Some(previous), factor, tcp, matching, Source::Pull);
    }

    /// Writes the state file through a temporary file and a rename. A failure is one warning
    /// per streak and changes nothing else.
    async fn save(&self, mode: Mode, factor: u32, tcp: TcpPolicy, discovery_until: Option<u64>) {
        let path = self.0.state_file.clone();
        let failure = tokio::task::spawn_blocking(move || {
            write_state(&path, mode, factor, tcp, discovery_until)
        })
        .await
        .unwrap_or_else(|_| Err("write task failed".to_string()))
        .err();
        let mut current = self.current();
        match failure {
            None => current.unsaved = false,
            Some(reason) => {
                if !std::mem::replace(&mut current.unsaved, true) {
                    drop(current);
                    tracing::warn!(target: "mock", reason, "mode state not saved");
                }
            }
        }
    }
}

fn changed(
    mode: Mode,
    previous: Option<Mode>,
    factor: u32,
    tcp: TcpPolicy,
    matching: MatchPolicy,
    source: Source,
) {
    tracing::info!(
        target: "mock",
        mode = mode.as_str(),
        previous = previous.map(Mode::as_str),
        latency_factor = f64::from(factor) / 100.0,
        tcp = tcp.as_str(),
        r#match = matching.as_str(),
        source = source.as_str(),
        "mode changed"
    );
}

type SavedState = (Mode, u32, Option<TcpPolicy>, Option<u64>);

/// The saved mode, factor, policy (absent from a file written before #608), and optional discovery
/// deadline (#985); `None` without a file.
fn read_state(path: &Path) -> Result<Option<SavedState>, String> {
    let Some(text) = crate::files::read_regular(path, MAX_STATE_BYTES)? else {
        return Ok(None);
    };
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|_| "not a JSON object".to_string())?;
    let mode = value
        .get("mode")
        .and_then(|m| m.as_str())
        .and_then(|m| m.parse::<Mode>().ok())
        .ok_or("invalid mode")?;
    let factor = value
        .get("latency_factor")
        .filter(|f| f.is_number())
        .and_then(|f| parse_factor(&f.to_string()))
        .ok_or("invalid latency_factor")?;
    let tcp = match value.get("tcp") {
        None => None,
        Some(tcp) => Some(
            tcp.as_str()
                .and_then(|t| t.parse::<TcpPolicy>().ok())
                .ok_or("invalid tcp")?,
        ),
    };
    let discovery_until = match value.get("discovery_until") {
        None => None,
        Some(raw) => Some(
            raw.as_u64()
                .filter(|&ts| ts > 0)
                .ok_or("invalid discovery_until")?,
        ),
    };
    Ok(Some((mode, factor, tcp, discovery_until)))
}

fn write_state(
    path: &Path,
    mode: Mode,
    factor: u32,
    tcp: TcpPolicy,
    discovery_until: Option<u64>,
) -> Result<(), String> {
    let error = |what: &str, e: std::io::Error| format!("{what}: {}", e.kind());
    let dir = path.parent().ok_or("no directory")?;
    std::fs::create_dir_all(dir).map_err(|e| error("create directory", e))?;
    let mut state = serde_json::json!({
        "latency_factor": factor_number(factor),
        "mode": mode.as_str(),
    });
    // `relay` is left out, so that the file stays the one MCK-10 reads: a file without `tcp`
    // takes `MIMIC_MOCK_TCP`, which can only make a restart refuse, never relay (#608).
    if tcp == TcpPolicy::Refuse {
        state["tcp"] = serde_json::Value::from(tcp.as_str());
    }
    if mode == Mode::Discovery
        && let Some(until) = discovery_until
    {
        state["discovery_until"] = serde_json::Value::from(until);
    }
    let text = state.to_string();
    let temporary = dir.join("mode.tmp");
    std::fs::write(&temporary, text).map_err(|e| error("write", e))?;
    std::fs::rename(&temporary, path).map_err(|e| error("rename", e))
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderMap, HeaderValue};

    use super::*;

    fn headers_with(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    #[tokio::test]
    async fn mck_25_sidecar_mode_applies_match_headers_and_preserves_external_recording_gate() {
        // In-cluster sidecar applies Mimic-Mock-Match-Headers even when mode/factor/tcp/match do not change.
        let in_cluster = ModeState::new(&ModeConfig {
            mode: Mode::Discovery,
            redact_names: vec!["x-custom-secret".to_string()],
            external: false,
            ..ModeConfig::default()
        });
        let h1 = headers_with(&[
            ("mimic-mode", "discovery"),
            (
                "mimic-mock-match-headers",
                "x-api-version,x-tenant,x-custom-secret",
            ),
        ]);
        in_cluster.observe(Announced::from_headers(&h1)).await;
        assert_eq!(
            in_cluster.match_headers(),
            vec!["x-api-version", "x-tenant"]
        );
        let redactor = in_cluster
            .lists()
            .redactor
            .expect("in-cluster redactor updated")
            .outbound_request();
        assert!(!redactor.header_name_matches("x-tenant"));
        assert!(redactor.header_name_matches("x-custom-secret"));

        // Invalid header keeps previous list; absent header keeps previous list; empty clears it.
        let bad = headers_with(&[
            ("mimic-mode", "discovery"),
            ("mimic-mock-match-headers", "INVALID"),
        ]);
        in_cluster.observe(Announced::from_headers(&bad)).await;
        assert_eq!(
            in_cluster.match_headers(),
            vec!["x-api-version", "x-tenant"]
        );
        let absent = headers_with(&[("mimic-mode", "discovery")]);
        in_cluster.observe(Announced::from_headers(&absent)).await;
        assert_eq!(
            in_cluster.match_headers(),
            vec!["x-api-version", "x-tenant"]
        );
        let empty = headers_with(&[
            ("mimic-mode", "discovery"),
            ("mimic-mock-match-headers", ""),
        ]);
        in_cluster.observe(Announced::from_headers(&empty)).await;
        assert!(in_cluster.match_headers().is_empty());

        // External sidecar keeps recording gated until Mimic-Discovery-Redact arrives.
        let external = ModeState::new(&ModeConfig {
            mode: Mode::Discovery,
            external: true,
            ..ModeConfig::default()
        });
        assert!(!external.recording().load(Ordering::Acquire));
        let mh = headers_with(&[
            ("mimic-mode", "discovery"),
            ("mimic-mock-match-headers", "x-tenant,x-dyn-secret"),
        ]);
        external.observe(Announced::from_headers(&mh)).await;
        assert!(
            external.lists().redactor.is_none(),
            "external redactor must remain None until Mimic-Discovery-Redact arrives"
        );
        assert!(
            !external.recording().load(Ordering::Acquire),
            "external recording gate must stay closed until redact list arrives"
        );

        let lists = headers_with(&[
            ("mimic-mock-passthrough", ""),
            ("mimic-tls-exclude", ""),
            ("mimic-discovery-redact", "x-dyn-secret"),
        ]);
        external.observe_lists(&lists);
        assert!(external.recording().load(Ordering::Acquire));
        assert_eq!(external.match_headers(), vec!["x-tenant"]);
        let ext_redactor = external
            .lists()
            .redactor
            .expect("external redactor built")
            .outbound_request();
        assert!(!ext_redactor.header_name_matches("x-tenant"));
        assert!(ext_redactor.header_name_matches("x-dyn-secret"));
    }

    #[tokio::test]
    async fn dsc_26_sidecar_auto_expires_discovery_without_controller_and_persists_deadline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_file = dir.path().join("state").join("mode");
        let config = ModeConfig {
            mode: Mode::Discovery,
            state_file: state_file.clone(),
            ..ModeConfig::default()
        };
        let mut metrics = Metrics::new("sidecar", "0");
        let state = ModeState::start(&config, &mut metrics).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_secs();
        let deadline = now + 3600;

        state
            .observe(Announced {
                mode: Ok(Mode::Discovery),
                factor: None,
                tcp: None,
                matching: None,
                match_headers: None,
                discovery_until: Some(Ok(Some(deadline))),
            })
            .await;
        assert_eq!(state.mode(), Mode::Discovery);
        assert_eq!(state.discovery_until(), Some(deadline));

        let saved = std::fs::read_to_string(&state_file).expect("state file saved");
        assert!(saved.contains(&deadline.to_string()), "state file: {saved}");

        // Restarting from the persisted state file preserves the deadline before expiry.
        let mut metrics_after = Metrics::new("sidecar", "0");
        let restarted = ModeState::start(&config, &mut metrics_after).await;
        assert_eq!(restarted.mode(), Mode::Discovery);
        assert_eq!(restarted.discovery_until(), Some(deadline));

        // Without any controller message, reaching the deadline flips discovery -> none.
        state.expire_if_due(deadline);
        assert_eq!(state.mode(), Mode::None);
        assert_eq!(state.discovery_until(), None);
        assert!(!state.recording().load(Ordering::Acquire));

        restarted.expire_if_due(deadline);
        assert_eq!(restarted.mode(), Mode::None);
        assert_eq!(restarted.discovery_until(), None);
        assert!(!restarted.recording().load(Ordering::Acquire));
    }
}
