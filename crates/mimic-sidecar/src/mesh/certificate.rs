//! The mesh certificate of the sidecar (spec §7.13 "Identity and certificates", "Readiness"): the
//! client of `POST /v1/mesh/certificate`, what the sidecar holds, and `/readyz/mesh`. The private
//! key is only in the memory of this process, inside [`Credentials`].

use std::error::Error;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use mimic_core::mesh::certificate::{Answer, MAX_ANSWER, request};
use mimic_core::mesh::tls::{TlsMode, renewal_delay, retry_delay};
use mimic_core::proxy::tls::Backoff;
use mimic_mesh_tls::{Credentials, MeshKey};
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Unit;
use rustls::ServerConfig;
use rustls::time_provider::DefaultTimeProvider;
use tokio::time::Instant;

use super::ResultLabel;
use super::follow::{Body, read_capped};
use crate::discovery::retry_after_of;
use crate::tls::ca::{PostError, api_client, post_json};

const ENDPOINT: &str = "/v1/mesh/certificate";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The renewal and the end of the certificate are compared with the clock at least this often: the
/// clock can jump.
const CHECK: Duration = Duration::from_secs(60);

/// The time since the Unix epoch (defaults to the system clock; tests change it).
pub type Clock = Arc<dyn Fn() -> Duration + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct RootLabel {
    root: String,
}

/// What the sidecar has from one answer.
#[derive(Clone)]
pub struct Held {
    pub credentials: Arc<Credentials>,
    /// The configuration of the inbound mesh connections, built once for each certificate. `None` if
    /// `rustls` refuses it.
    pub receiver: Option<Arc<ServerConfig>>,
}

struct Inner {
    /// Swapped whole: a reader has the key, the certificate and the roots of one answer.
    held: RwLock<Option<Held>>,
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
        self.held().map(|held| held.credentials)
    }

    /// The last certificate, as [`CertificateState::current`], with its configuration.
    pub fn held(&self) -> Option<Held> {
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

    /// The mode in force is `off`: no traffic waits for a certificate.
    pub(crate) fn mode_is_off(&self) {
        self.0.ready.store(true, Ordering::Release);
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
        let receiver = new.receiver(Arc::new(DefaultTimeProvider)).ok();
        let held = Held {
            credentials: new.clone(),
            receiver: receiver.map(Arc::new),
        };
        let old = self
            .0
            .held
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(held);
        self.0.ready.store(true, Ordering::Release);
        let label = |root: &String| RootLabel { root: root.clone() };
        for root in new.roots() {
            self.0.roots.get_or_create(&label(root)).set(1);
        }
        for root in old.iter().flat_map(|old| old.credentials.roots()) {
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

/// Why a request has no complete answer: a fixed text, because the text of `error` and of its sources
/// comes from other crates and can hold the names of the certificate.
fn cause(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "no answer in 10 s"
    } else if untrusted(error) {
        "the certificate of the controller is not trusted"
    } else {
        "no connection to the controller"
    }
}

/// `rustls` refused the certificate of the server.
fn untrusted(error: &(dyn Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(error) = next {
        if let Some(rustls::Error::InvalidCertificate(_)) = error.downcast_ref() {
            return true;
        }
        // The `source` of an `io::Error` is not the error that it holds, but the source of this one.
        next = match error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
        {
            Some(held) => Some(held),
            None => error.source(),
        };
    }
    false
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
    /// The renewal of the certificate held, on the wall clock (since the Unix epoch).
    renew_at: Duration,
    clock: Clock,
    check: Duration,
}

impl CertificateClient {
    /// The client of the sidecar API at `url`, which has a certificate of `ca`. With `server_name`,
    /// this certificate must have that name and not the host of `url`.
    pub fn new(
        url: &str,
        ca: &str,
        server_name: Option<&str>,
        token_file: PathBuf,
        state: CertificateState,
    ) -> Result<CertificateClient, String> {
        Ok(CertificateClient {
            http: api_client(ca, server_name, REQUEST_TIMEOUT)?,
            url: format!("{url}{ENDPOINT}"),
            token_file,
            state,
            backoff: Backoff::default(),
            failing: false,
            expired: false,
            renew_at: Duration::ZERO,
            clock: Arc::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
            }),
            check: CHECK,
        })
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
        let body = request(key.public_key());
        let response = post_json(&self.http, &self.url, &self.token_file, body)
            .await
            .map_err(|e| match e {
                PostError::Token(error) => Failure::error(error),
                PostError::Http(error) => Failure::error(cause(&error)),
            })?;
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
                Body::Error(error) => Failure::error(cause(&error)),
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
        let now = (self.clock)();
        let delay = renewal_delay(now, not_after, rand::random_range(0.0..=1.0));
        self.renew_at = (now + delay).min(Duration::from_secs(not_after));
        delay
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

    /// Waits for `delay`. A clock that goes ahead does not wait for the renewal: the wait ends when
    /// the wall clock is at `renew_at`. After a failed request, only `delay` counts.
    async fn wait(&mut self, delay: Duration) {
        let end = Instant::now() + delay;
        loop {
            let left = self.check_end();
            let now = Instant::now();
            if now >= end || (!self.failing && (self.clock)() >= self.renew_at) {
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
