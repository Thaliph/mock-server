//! The egress pull client of the sidecar (spec §7.7): pulls the deployment's aggregated
//! egress from the controller and holds it in memory, in every mode, and follows the mode
//! the controller announces with it (F10).

mod metrics;
mod pull;
mod store;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::extract::{ConnectInfo, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use mimic_core::discovery::egress::{EgressSet, normalize_etag};
use mimic_core::mock::Index;
use mimic_runtime::config::{ConfigError, Env};

use crate::discovery::Target;
use crate::mode::ModeState;

pub use metrics::EgressMetrics;
pub use pull::Puller;

const INTERVAL_VAR: &str = "MIMIC_EGRESS_PULL_INTERVAL";
const MAX_BYTES_VAR: &str = "MIMIC_EGRESS_MAX_BYTES";

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
const GIB: usize = 1024 * MIB;

/// Time allowed for one pull, the body included.
const PULL_TIMEOUT: Duration = Duration::from_secs(30);

/// Where and how often the egress set is pulled.
#[derive(Debug, Clone)]
pub struct EgressConfig {
    pub interval: Duration,
    /// Largest body read from the controller, in bytes.
    pub max_bytes: usize,
    /// Time allowed for one pull.
    pub timeout: Duration,
    /// `None` without `MIMIC_CONTROLLER_URL`: nothing is pulled.
    pub target: Option<Target>,
    /// `<MIMIC_TRUST_DIR>/state/egress.json`. Empty disables persistence (unit tests).
    pub state_file: PathBuf,
}

impl EgressConfig {
    pub fn from_env(env: &Env, trust_dir: &Path) -> Result<EgressConfig, ConfigError> {
        let interval = env.duration_or(INTERVAL_VAR, Duration::from_secs(60))?;
        if !(Duration::from_secs(1)..=Duration::from_secs(3600)).contains(&interval) {
            return Err(ConfigError::invalid(
                INTERVAL_VAR,
                env.optional(INTERVAL_VAR).unwrap_or_default(),
                "expected a duration from 1s to 1h",
            ));
        }
        Ok(EgressConfig {
            interval,
            max_bytes: size(env, MAX_BYTES_VAR, 4 * MIB)?,
            timeout: PULL_TIMEOUT,
            target: Target::from_env(env)?,
            state_file: if trust_dir.as_os_str().is_empty() {
                PathBuf::new()
            } else {
                trust_dir.join("state").join("egress.json")
            },
        })
    }
}

/// `<n>`, `<n>Ki`, `<n>Mi` or `<n>Gi`, from 64Ki to 1Gi.
fn size(env: &Env, var: &str, default: usize) -> Result<usize, ConfigError> {
    let Some(value) = env.optional(var) else {
        return Ok(default);
    };
    let (digits, unit) = match value {
        v if v.ends_with("Ki") => (&v[..v.len() - 2], KIB),
        v if v.ends_with("Mi") => (&v[..v.len() - 2], MIB),
        v if v.ends_with("Gi") => (&v[..v.len() - 2], GIB),
        v => (v, 1),
    };
    let bytes = (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse::<usize>().ok())
        .flatten()
        .and_then(|n| n.checked_mul(unit));
    match bytes {
        Some(n) if (64 * KIB..=GIB).contains(&n) => Ok(n),
        _ => Err(ConfigError::invalid(
            var,
            value,
            "expected a size such as 4Mi (<n>, <n>Ki, <n>Mi or <n>Gi) from 64Ki to 1Gi",
        )),
    }
}

/// What the sidecar holds of the controller's egress set.
#[derive(Default)]
struct Held {
    /// The snapshot as the mock reads it; it replaces the typed set (spec §8 "Bounds").
    set: Option<Arc<Index>>,
    etag: Option<String>,
    /// Validated unquoted `ETag` for `mock_set` logs and `mimic_mock_set_info` (spec §4.1, §9, #610).
    mock_set: Option<Arc<str>>,
    /// The last `200` or `304`.
    pulled: Option<SystemTime>,
    /// Size of the body the set was read from.
    bytes: usize,
}

/// The egress snapshot, shared between the pull client and its readers. Persisted across sidecar
/// restarts in `<MIMIC_TRUST_DIR>/state/egress.json` (spec §7.7, #612).
#[derive(Clone, Default)]
pub struct Snapshot(Arc<Mutex<Held>>, ModeState);

/// The names listed by the line `mock trailer invalid`.
const MAX_INVALID_NAMES: usize = 16;

impl Snapshot {
    /// An empty snapshot of a sidecar in this mode state.
    pub fn new(mode: ModeState) -> Snapshot {
        Snapshot(Arc::default(), mode)
    }

    /// Restores the saved egress snapshot from `state_file` before listeners bind (SNP-02, SNP-03).
    /// Missing files stay silent; invalid, oversized or non-regular files log one WARN.
    pub async fn restore(&self, state_file: &Path, max_bytes: usize, metrics: &EgressMetrics) {
        if state_file.as_os_str().is_empty() {
            return;
        }
        let path = state_file.to_path_buf();
        let read = tokio::task::spawn_blocking(move || {
            store::read(&path, max_bytes).map(|found| {
                found.map(|(set, bytes, mtime)| {
                    let endpoints = set.endpoint_count();
                    (Index::build(set), endpoints, bytes, mtime)
                })
            })
        })
        .await
        .unwrap_or_else(|_| Err("read task failed".to_string()));
        match read {
            Ok(Some((index, endpoints, bytes, mtime))) => {
                self.replace(index, None, bytes, mtime);
                metrics.set_snapshot(endpoints, bytes);
                tracing::info!(target: "egress", endpoints, bytes, "egress snapshot restored");
            }
            Ok(None) => {}
            Err(reason) => {
                tracing::warn!(target: "egress", reason, "egress state ignored");
            }
        }
    }

    /// The mode the pulls update and the summary shows.
    pub fn mode(&self) -> &ModeState {
        &self.1
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The `ETag` of the set held, `None` before the first `200`.
    pub fn etag(&self) -> Option<String> {
        self.held().etag.clone()
    }

    /// When the last `200` or `304` came.
    pub fn pulled(&self) -> Option<SystemTime> {
        self.held().pulled
    }

    pub fn endpoints(&self) -> usize {
        self.held()
            .set
            .as_ref()
            .map_or(0, |set| set.endpoint_count())
    }

    /// Size of the body of the set held, 0 without one.
    pub fn bytes(&self) -> usize {
        self.held().bytes
    }

    /// The index of the snapshot held, for the mock; `None` before the first `200`. Requests
    /// pending when the snapshot is swapped keep the one they began with.
    pub fn index(&self) -> Option<Arc<Index>> {
        self.held().set.clone()
    }

    /// The index and validated unquoted `ETag` of the snapshot held under one lock (#610).
    pub fn current(&self) -> Option<(Arc<Index>, Option<Arc<str>>)> {
        let held = self.held();
        held.set.clone().map(|set| (set, held.mock_set.clone()))
    }

    pub(super) fn mock_set(&self) -> Option<Arc<str>> {
        self.held().mock_set.clone()
    }

    /// Holds `set` as if it was pulled now, with this `ETag`.
    pub fn load(&self, set: EgressSet, etag: &str) {
        self.replace(
            Index::build(set),
            Some(etag.to_string()),
            0,
            SystemTime::now(),
        );
    }

    /// Replaces the set. The old one is dropped here, after the new one was accepted and
    /// outside the lock.
    fn replace(&self, set: Index, etag: Option<String>, bytes: usize, now: SystemTime) {
        let mock_set = etag
            .as_deref()
            .and_then(normalize_etag)
            .map(Arc::<str>::from);
        // Names only, once per installed set (spec §8, "Answer"): a recorded value is never logged.
        let invalid = set.invalid_trailers();
        if !invalid.is_empty() {
            let count = invalid.len();
            let names = invalid
                .into_iter()
                .take(MAX_INVALID_NAMES)
                .collect::<Vec<_>>()
                .join(",");
            tracing::warn!(target: "egress", count, names, "mock trailer invalid");
        }
        let old = std::mem::replace(
            &mut *self.held(),
            Held {
                set: Some(Arc::new(set)),
                etag,
                mock_set,
                pulled: Some(now),
                bytes,
            },
        );
        drop(old);
    }

    /// The local view (spec §7.7): what the pod could mock, no sample and no field name.
    pub fn summary(&self) -> String {
        // The lock is held for a clone only: the pull's swap never waits for the serialisation.
        let (set, etag, pulled) = {
            let held = self.held();
            (held.set.clone(), held.etag.clone(), held.pulled)
        };
        let (mode, factor) = (self.1.mode(), self.1.factor());
        let pulled = pulled.and_then(|at| {
            time::OffsetDateTime::from(at)
                .format(&time::format_description::well_known::Rfc3339)
                .ok()
        });
        match (&set, &pulled) {
            // No `ETag` (a restored file, or a controller that sent none): `etag` is `null`.
            (Some(set), Some(pulled)) => set.summary(etag.as_deref(), pulled, mode, factor),
            _ => mimic_core::discovery::egress::summary(None, mode, factor),
        }
    }

    /// `GET /egress`, for the admin listener. Answered to loopback peers only: the admin
    /// router must be served with connection info.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/egress", get(serve))
            .with_state(self.clone())
    }

    /// A `304`: the set is kept.
    fn touch(&self, now: SystemTime) {
        self.held().pulled = Some(now);
    }
}

async fn serve(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(snapshot): State<Snapshot>,
) -> Response {
    if !peer.ip().to_canonical().is_loopback() {
        return (
            StatusCode::FORBIDDEN,
            "egress is answered to loopback peers only\n",
        )
            .into_response();
    }
    // A large set must not stall the admin listener's worker.
    match tokio::task::spawn_blocking(move || snapshot.summary()).await {
        Ok(json) => ([(header::CONTENT_TYPE, "application/json")], json).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snp_04_the_default_cap_fits_the_trust_volume() {
        let config = EgressConfig::from_env(&Env::from_pairs([]), Path::new("")).unwrap();
        assert_eq!(config.max_bytes, 4 * MIB);
        assert!(mimic_core::inject::egress_cap_fits(
            config.max_bytes,
            mimic_core::inject::TRUST_VOLUME_LIMIT_MIB as usize * MIB,
        ));
    }
}
