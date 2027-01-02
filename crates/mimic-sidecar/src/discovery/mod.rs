//! Endpoint discovery in the sidecar (spec §6): the capture tap of the HTTP/1 relay, the
//! bounded queue, the single recorder thread that owns the local report, the
//! `mimic_discovery_*` metrics and `GET /discovery` (loopback peers only). The inference, the
//! redaction and the merge are pure and live in `mimic_core::discovery`.

mod capture;
mod config;
pub(crate) mod decode;
mod metrics;
mod recorder;
mod redactions;
mod reflection;
mod ship;

use std::collections::BTreeSet;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use axum::Router;
use axum::extract::{ConnectInfo, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use mimic_core::discovery::paths::Paths;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Limits, Report};
use mimic_runtime::metrics::Metrics;

use crate::mode::ModeState;

pub(crate) use capture::{Capture, Meta, Reservation};
pub use capture::{CaptureBudget, Tap};
pub use config::DiscoveryConfig;
pub(crate) use config::parse_names;
pub use metrics::DiscoveryMetrics;
pub(crate) use ship::retry_after_of;
pub use ship::{ShipConfig, Shipper, Target};
pub(crate) use ship::{controller_server_name, controller_target};

/// What the shipper and the recorder share (spec §7.2, "Shipping client").
#[derive(Default)]
pub(crate) struct Handoff {
    /// Sample bytes of the pending report: the current report may use the rest of the budget.
    pending_samples: AtomicUsize,
    /// The part of `pending_samples` held by the pending report's outbound scopes: they share
    /// half of the budget with the egress report.
    pending_egress_samples: AtomicUsize,
    /// Counts the freezes. Written under the report's lock.
    epoch: AtomicU64,
    /// Endpoints of the pending report, for the gauges. Written under the report's lock.
    pending_keys: Mutex<BTreeSet<recorder::Key>>,
    /// Sample bytes and endpoints of the egress report (spec §6.1), for the gauges and the
    /// budget of the inbound samples. Written under the egress report's lock.
    egress_samples: AtomicUsize,
    egress_keys: Mutex<BTreeSet<recorder::Key>>,
}

/// Discovery of one sidecar: the local report and the thread that fills it.
pub struct Discovery {
    report: Arc<Mutex<Report>>,
    /// The outbound exchanges (spec §6.1): frozen with the inbound report when shipping, kept
    /// for the life of the process without a controller.
    egress: Arc<Mutex<Report>>,
    limits: Limits,
    pod: Option<String>,
    handoff: Arc<Handoff>,
    budget: Arc<capture::Budget>,
    tap: Tap,
    metrics: DiscoveryMetrics,
    reflection: Arc<OnceLock<Arc<reflection::Reflection>>>,
    mode: Arc<OnceLock<ModeState>>,
}

impl Discovery {
    /// Starts the recorder thread. The thread logs through the subscriber of the caller and
    /// ends when the last [`Tap`] is dropped.
    pub fn start(config: &DiscoveryConfig, pod: Option<String>) -> io::Result<Discovery> {
        let report = Arc::new(Mutex::new(Report::new(pod.clone())));
        let egress = Arc::new(Mutex::new(Report::new(pod.clone())));
        let handoff = Arc::new(Handoff::default());
        let budget = Arc::new(capture::Budget::new(config.capture_budget));
        let metrics = DiscoveryMetrics::default();
        let (queue, records) = sync_channel(config.queue);
        let tap = Tap::new(queue, budget.clone(), metrics.clone());
        let reflection = Arc::new(OnceLock::new());
        let mut recorder = recorder::Recorder::new(
            report.clone(),
            egress.clone(),
            config.limits(),
            Redactor::new(config.redact_names.iter().map(String::as_str)),
            metrics.clone(),
            handoff.clone(),
            reflection.clone(),
        );
        recorder.paths = Arc::new(Paths::new(config.paths.iter().map(String::as_str)));
        let mode = recorder.mode.clone();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        std::thread::Builder::new()
            .name("mimic-discovery".into())
            .spawn(move || {
                tracing::dispatcher::with_default(&dispatch, || recorder.run(records));
            })?;
        Ok(Discovery {
            report,
            egress,
            limits: config.limits(),
            pod,
            handoff,
            budget,
            tap,
            metrics,
            reflection,
            mode,
        })
    }

    /// The handle the proxy captures exchanges with.
    pub fn tap(&self) -> Tap {
        self.tap.clone()
    }

    /// Follows the names to redact that `mode` holds (spec §7.11, #887); set once, at start.
    pub fn follow(&self, mode: ModeState) {
        let _ = self.mode.set(mode);
    }

    /// Enables gRPC server reflection for inbound `h2c` exchanges (spec §6.5).
    /// `forbidden` holds the sidecar's own listener addresses (proxy and admin) so a lookup
    /// can never connect to the sidecar itself.
    pub fn enable_reflection(
        &self,
        forbidden: Vec<SocketAddr>,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let _ = self.reflection.get_or_init(|| {
            reflection::Reflection::start(forbidden, self.metrics.clone(), shutdown)
        });
    }

    /// The shipping client, or `None` (after one INFO line) without a target.
    pub fn shipper(&self, config: ShipConfig) -> Result<Option<Shipper>, String> {
        if config.target.is_none() {
            tracing::info!(target: "discovery", "report shipping disabled");
            return Ok(None);
        }
        ship::Shipper::new(
            config,
            ship::Parts {
                report: self.report.clone(),
                egress: self.egress.clone(),
                limits: self.limits,
                pod: self.pod.clone(),
                handoff: self.handoff.clone(),
                budget: self.budget.clone(),
                metrics: self.metrics.clone(),
            },
        )
        .map(Some)
    }

    /// Exposes the `mimic_discovery_*` metrics in `metrics`.
    pub fn register(&self, metrics: &mut Metrics) {
        self.metrics.register(metrics);
    }

    /// A copy of the current report: the inbound exchanges that have not been frozen for
    /// shipping yet, with the outbound part (spec §7.2).
    pub fn report(&self) -> Report {
        current(&self.report, &self.egress, &self.limits)
    }

    /// `GET /discovery`, for the admin listener. Answered to loopback peers only: the admin
    /// router must be served with connection info.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/discovery", get(serve))
            .with_state(Served {
                report: self.report.clone(),
                egress: self.egress.clone(),
                limits: self.limits,
            })
    }
}

/// What `GET /discovery` serves.
#[derive(Clone)]
struct Served {
    report: Arc<Mutex<Report>>,
    egress: Arc<Mutex<Report>>,
    limits: Limits,
}

/// The inbound report with the egress report merged in. The locks are taken one after the
/// other, never together.
fn current(report: &Mutex<Report>, egress: &Mutex<Report>, limits: &Limits) -> Report {
    let mut merged = report
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let outbound = egress
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    merged.merge(limits, outbound);
    merged
}

async fn serve(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(served): State<Served>,
) -> Response {
    if !peer.ip().to_canonical().is_loopback() {
        return (
            StatusCode::FORBIDDEN,
            "discovery is answered to loopback peers only\n",
        )
            .into_response();
    }
    // Serialising a large report must not stall the admin listener's worker.
    let json = tokio::task::spawn_blocking(move || {
        current(&served.report, &served.egress, &served.limits).to_json()
    })
    .await;
    answer(json, &SERIALISATION_LOGGED)
}

/// Set once the first serialisation failure was logged.
static SERIALISATION_LOGGED: AtomicBool = AtomicBool::new(false);

/// The response for a serialisation. A failure answers 500 and is logged once (`logged`),
/// with no part of the report in the line.
fn answer(
    json: Result<Result<String, serde_json::Error>, tokio::task::JoinError>,
    logged: &AtomicBool,
) -> Response {
    let error = match json {
        Ok(Ok(json)) => {
            return ([(header::CONTENT_TYPE, "application/json")], json).into_response();
        }
        Ok(Err(e)) => e.to_string(),
        Err(e) => e.to_string(),
    };
    if !logged.swap(true, Ordering::Relaxed) {
        tracing::error!(target: "discovery", error, "discovery serialisation failed");
    }
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsc_14_a_serialisation_failure_answers_500_and_is_logged_once() {
        let logged = AtomicBool::new(false);
        let failure = serde_json::from_str::<()>("x").unwrap_err();
        let response = answer(Ok(Err(failure)), &logged);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(logged.load(Ordering::Relaxed));
        let response = answer(Ok(Ok("{}".into())), &logged);
        assert_eq!(response.status(), StatusCode::OK);
    }
}
