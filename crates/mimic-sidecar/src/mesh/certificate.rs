//! The mesh certificate of the sidecar (spec §7.13 "Identity and certificates", "Readiness"): the
//! client of `POST /v1/mesh/certificate`, what the sidecar holds, and `/readyz/mesh`. The private
//! key is only in the memory of this process, inside [`Credentials`].

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mimic_core::mesh::tls::{TlsMode, renewal_delay, retry_delay};
use mimic_core::proxy::tls::Backoff;
use mimic_mesh_tls::{Credentials, MeshKey};
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Unit;
use serde::Deserialize;
use tokio::time::Instant;

use super::follow::{Body, read_capped, retry_after_of};
use super::{MeshConfig, ResultLabel};
use crate::tls::ca::api_client;

const ENDPOINT: &str = "/v1/mesh/certificate";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The answer is one certificate and at most four roots; anything larger is not from the controller.
const MAX_ANSWER: usize = 64 * 1024;
/// The end of the certificate is compared with the clock at least this often: the clock can jump.
const CHECK: Duration = Duration::from_secs(60);

/// The time since the Unix epoch (defaults to the system clock; tests change it).
pub type Clock = Arc<dyn Fn() -> Duration + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct RootLabel {
    root: String,
}

struct Inner {
    /// Swapped whole: a reader has the key, the certificate and the roots of one answer.
    held: RwLock<Option<Arc<Credentials>>>,
    /// What `/readyz/mesh` answers. It never goes back to `false`.
    ready: AtomicBool,
    requests: Family<ResultLabel, Counter>,
    expiry: Gauge,
    roots: Family<RootLabel, Gauge>,
}

/// The certificate that the sidecar holds, shared between the client and its readers.
#[derive(Clone)]
pub struct CertificateState(Arc<Inner>);

impl CertificateState {
    /// `mode`: the mode in force at the start.
    pub fn new(mode: TlsMode) -> CertificateState {
        CertificateState(Arc::new(Inner {
            held: RwLock::new(None),
            ready: AtomicBool::new(mode == TlsMode::Off),
            requests: Family::default(),
            expiry: Gauge::default(),
            roots: Family::default(),
        }))
    }

    pub fn register(&self, metrics: &mut Metrics) {
        // Every series exists from the start, at 0.
        for result in ["ok", "error", "invalid"] {
            let _ = self.0.requests.get_or_create(&ResultLabel { result });
        }
        let registry = metrics.registry_mut();
        registry.register(
            "mesh_certificate_requests",
            "Mesh certificate requests to the controller, by result",
            self.0.requests.clone(),
        );
        registry.register_with_unit(
            "mesh_certificate_expiry_timestamp",
            "notAfter of the mesh certificate held, 0 without one",
            Unit::Seconds,
            self.0.expiry.clone(),
        );
        registry.register(
            "mesh_trust_root",
            "1 for each trusted root of the mesh that the process holds",
            self.0.roots.clone(),
        );
    }

    /// The last certificate, which can be expired, with its key and its roots.
    pub fn current(&self) -> Option<Arc<Credentials>> {
        self.0
            .held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The first certificate came, or the mode in force was `off` once.
    pub fn ready(&self) -> bool {
        self.0.ready.load(Ordering::Acquire)
    }

    #[doc(hidden)]
    pub fn install_for_test(&self, credentials: Credentials) {
        self.install(credentials);
    }

    fn count(&self, result: &'static str) {
        self.0.requests.get_or_create(&ResultLabel { result }).inc();
    }

    fn install(&self, credentials: Credentials) {
        let new = Arc::new(credentials);
        let old = self
            .0
            .held
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(new.clone());
        self.0.ready.store(true, Ordering::Release);
        let label = |root: &String| RootLabel { root: root.clone() };
        for root in new.roots() {
            self.0.roots.get_or_create(&label(root)).set(1);
        }
        for root in old.iter().flat_map(|old| old.roots()) {
            if !new.roots().contains(root) {
                self.0.roots.remove(&label(root));
            }
        }
        let not_after = new.validity().not_after;
        self.0
            .expiry
            .set(i64::try_from(not_after).unwrap_or(i64::MAX));
        self.count("ok");
    }
}

/// `GET /readyz/mesh`. Without a state, the mesh is off: the answer is always `200`.
pub fn router(state: Option<CertificateState>) -> Router {
    Router::new().route(
        "/readyz/mesh",
        get(move || async move {
            if state.is_none_or(|state| state.ready()) {
                (StatusCode::OK, "ready\n")
            } else {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "not ready: waiting for the mesh certificate\n",
                )
            }
        }),
    )
}

/// Why a request gave no certificate.
struct Failure {
    /// The `result` label.
    result: &'static str,
    /// The field `error` of the line. It holds no byte of the answer.
    error: String,
    retry_after: Option<Duration>,
}

impl Failure {
    fn error(error: impl Into<String>) -> Failure {
        Failure {
            result: "error",
            error: error.into(),
            retry_after: None,
        }
    }

    fn invalid(reason: impl std::fmt::Display) -> Failure {
        Failure {
            result: "invalid",
            error: format!("answer refused: {reason}"),
            retry_after: None,
        }
    }
}

#[derive(Deserialize)]
struct Answer {
    certificate: String,
    roots: String,
}

/// Requests the first certificate at start, then renews it for the life of the process.
pub struct CertificateClient {
    http: reqwest::Client,
    url: String,
    token_file: PathBuf,
    state: CertificateState,
    backoff: Backoff,
    /// The last request failed, and the line of this streak is written.
    failing: bool,
    /// The line of the certificate that expired is written.
    expired: bool,
    clock: Clock,
    check: Duration,
}

impl CertificateClient {
    /// The client, or `None` when the mesh is off or there is no controller to ask.
    pub fn new(
        config: &MeshConfig,
        state: CertificateState,
    ) -> Result<Option<CertificateClient>, String> {
        let Some(target) = config.target.as_ref().filter(|_| config.enabled) else {
            return Ok(None);
        };
        Ok(Some(CertificateClient {
            http: api_client(&target.ca, target.server_name.as_deref(), REQUEST_TIMEOUT)?,
            url: format!("{}{ENDPOINT}", target.url),
            token_file: target.token_file.clone(),
            state,
            backoff: Backoff::default(),
            failing: false,
            expired: false,
            clock: Arc::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
            }),
            check: CHECK,
        }))
    }

    #[doc(hidden)]
    pub fn with_clock(mut self, clock: Clock, check: Duration) -> Self {
        self.clock = clock;
        self.check = check;
        self
    }

    /// Runs until `stop` completes; a request in flight is abandoned.
    pub async fn run(mut self, stop: impl Future<Output = ()>) {
        tokio::select! {
            () = stop => {}
            () = async {
                loop {
                    let delay = match self.fetch().await {
                        Ok(credentials) => self.succeeded(credentials),
                        Err(failure) => self.failed(failure),
                    };
                    self.wait(delay).await;
                }
            } => {}
        }
    }

    async fn fetch(&self) -> Result<Credentials, Failure> {
        // A new key for each request. The key of a refused request is dropped here.
        let key = MeshKey::generate().map_err(Failure::error)?;
        // Read for every request: the kubelet rotates the token.
        let token = tokio::fs::read_to_string(&self.token_file)
            .await
            .map_err(|e| Failure::error(format!("token file: {}", e.kind())))?;
        let body = serde_json::json!({"public_key": STANDARD.encode(key.public_key())});
        let response = self
            .http
            .post(&self.url)
            .bearer_auth(token.trim())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            // Without the URL: it is the configured one, and nothing else is useful here.
            .map_err(|e| Failure::error(e.without_url().to_string()))?;
        let status = response.status();
        if status != StatusCode::OK {
            return Err(Failure {
                retry_after: retry_after_of(&response),
                ..Failure::error(format!("status {status}"))
            });
        }
        let body = read_capped(response, MAX_ANSWER)
            .await
            .map_err(|e| match e {
                Body::TooLarge => Failure::invalid(format!("over {MAX_ANSWER} bytes")),
                Body::Error(error) => Failure::error(error),
            })?;
        let answer: Answer = serde_json::from_slice(&body)
            .map_err(|_| Failure::invalid("not the JSON of a certificate"))?;
        let now = (self.clock)().as_secs();
        Credentials::accept(&key, &answer.certificate, &answer.roots, now).map_err(Failure::invalid)
    }

    /// The wait before the renewal of `credentials`, which the sidecar now holds.
    fn succeeded(&mut self, credentials: Credentials) -> Duration {
        let not_after = credentials.validity().not_after;
        tracing::info!(
            target: "mesh",
            identity = %credentials.identity(),
            not_after,
            root = credentials.root(),
            "mesh certificate loaded"
        );
        self.state.install(credentials);
        self.backoff.success();
        self.failing = false;
        self.expired = false;
        renewal_delay((self.clock)(), not_after, rand::random_range(0.0..=1.0))
    }

    /// The wait before the next try.
    fn failed(&mut self, failure: Failure) -> Duration {
        self.state.count(failure.result);
        if !self.failing {
            self.failing = true;
            tracing::warn!(target: "mesh", error = failure.error, "mesh certificate request failed");
        }
        retry_delay(
            self.backoff.failure(),
            rand::random_range(0.5..=1.0),
            failure.retry_after,
        )
    }

    /// Waits for `delay`. The certificate can expire meanwhile: after failed requests, or before its
    /// renewal when the clock jumped. In the second case, the wait ends.
    async fn wait(&mut self, delay: Duration) {
        let end = Instant::now() + delay;
        loop {
            let left = self.check_end();
            let now = Instant::now();
            if now >= end || (left.is_zero() && !self.failing) {
                return;
            }
            let next = if left.is_zero() { self.check } else { left };
            tokio::time::sleep((end - now).min(next).min(self.check)).await;
        }
    }

    /// The time that the certificate has left, and the line when there is none. Without a
    /// certificate, there is nothing to expire.
    fn check_end(&mut self) -> Duration {
        let Some(held) = self.state.current() else {
            return Duration::MAX;
        };
        let left = Duration::from_secs(held.validity().not_after).saturating_sub((self.clock)());
        if left.is_zero() && !self.expired {
            self.expired = true;
            tracing::error!(target: "mesh", "mesh certificate expired");
        }
        left
    }
}
