//! The sidecar's CA client (spec §5, §7.2): an intermediate key that lives in memory only, its
//! certification by the controller, renewal at half-life, and leaf certificates issued per SNI.

use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mimic_core::proxy::tls::{Backoff, Bounded, MEMORY_CAPACITY, Validity, ca_usable, fetch_due};
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Unit;
use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    PublicKeyData, SanType,
};
use rustls::crypto::ring::sign::any_ecdsa_type;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::sign::{CertifiedKey, SigningKey};
use time::OffsetDateTime;
use x509_parser::certificate::X509Certificate;
use x509_parser::pem::Pem;
use x509_parser::prelude::FromDer;

use super::CaConfig;

const ENDPOINT: &str = "/v1/tls/intermediate";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The controller's answer is one certificate; anything larger is not from it.
const MAX_RESPONSE: usize = 64 * 1024;

/// DER of the first certificate in `pem`, if it parses.
pub fn first_certificate(pem: &str) -> Option<Vec<u8>> {
    Pem::iter_from_buffer(pem.as_bytes())
        .map_while(Result::ok)
        .find(|p| p.label == "CERTIFICATE")
        .map(|p| p.contents)
        .filter(|der| X509Certificate::from_der(der).is_ok())
}

/// Remaining lifetime threshold for renewing a 1 h VM intermediate (spec §7.11, VM-10).
pub const EXTERNAL_RENEW_BEFORE_SECS: u64 = 30 * 60;

/// Clock hook returning Unix seconds (defaults to wall clock; tests pause/advance it).
pub type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

/// True when an external sidecar must request a new intermediate: none, unusable, or strictly
/// less than 30 minutes of validity remaining.
pub fn external_fetch_due(validity: Option<Validity>, now: u64) -> bool {
    validity.is_none_or(|v| {
        !v.usable(now) || v.not_after.saturating_sub(now) < EXTERNAL_RENEW_BEFORE_SECS
    })
}

/// Sleep duration until an external sidecar's 30-minute renewal window opens.
pub fn external_until_renewal(validity: Option<Validity>, now: u64) -> Duration {
    let Some(v) = validity else {
        return Duration::from_secs(1);
    };
    let target = v.not_after.saturating_sub(EXTERNAL_RENEW_BEFORE_SECS);
    Duration::from_secs((target + 1).saturating_sub(now)).max(Duration::from_millis(100))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ResultLabel {
    result: &'static str,
}

/// `mimic_tls_intermediate_requests_total{result}` and
/// `mimic_tls_intermediate_expiry_timestamp_seconds` (spec §9).
#[derive(Clone, Default)]
pub struct CaMetrics {
    requests: Family<ResultLabel, Counter>,
    expiry: Gauge,
}

impl CaMetrics {
    pub fn register(metrics: &mut Metrics) -> CaMetrics {
        let ca = CaMetrics::default();
        // Every series exists from the start, at 0.
        for result in ["ok", "error", "mismatch"] {
            let _ = ca.requests.get_or_create(&ResultLabel { result });
        }
        let registry = metrics.registry_mut();
        registry.register(
            "tls_intermediate_requests",
            "Intermediate certification requests to the controller",
            ca.requests.clone(),
        );
        registry.register_with_unit(
            "tls_intermediate_expiry_timestamp",
            "notAfter of the current intermediate, 0 when none",
            Unit::Seconds,
            ca.expiry.clone(),
        );
        ca
    }

    fn count(&self, result: &'static str) {
        self.requests.get_or_create(&ResultLabel { result }).inc();
    }
}

/// An accepted intermediate: its window, its issuing handle and its certificate.
pub(crate) struct Current {
    pub(crate) validity: Validity,
    issuer: Issuer<'static, KeyPair>,
    der: CertificateDer<'static>,
}

struct Inner {
    current: Option<Arc<Current>>,
    /// Leaves of the current intermediate by name; emptied when it changes.
    leaves: Bounded<String, Arc<CertifiedKey>>,
}

/// The intermediate and the leaves issued under it. Shared by the renewal task and the
/// connections.
pub struct CaState {
    inner: Mutex<Inner>,
    /// One leaf key for the whole process (spec §5).
    leaf_key: KeyPair,
    leaf_signer: Arc<dyn SigningKey>,
    metrics: CaMetrics,
    clock: ClockFn,
}

impl CaState {
    pub fn new(metrics: CaMetrics) -> Result<CaState, String> {
        CaState::with_clock(metrics, Arc::new(unix_now))
    }

    #[doc(hidden)]
    pub fn with_clock(metrics: CaMetrics, clock: ClockFn) -> Result<CaState, String> {
        let leaf_key = KeyPair::generate().map_err(|e| e.to_string())?;
        let der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
        let leaf_signer = any_ecdsa_type(&der).map_err(|e| e.to_string())?;
        Ok(CaState {
            inner: Mutex::new(Inner {
                current: None,
                leaves: Bounded::new(MEMORY_CAPACITY),
            }),
            leaf_key,
            leaf_signer,
            metrics,
            clock,
        })
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding the lock leaves plain data behind; carry on with it.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Window of the current intermediate, if any.
    pub fn validity(&self) -> Option<Validity> {
        self.lock().current.as_ref().map(|c| c.validity)
    }

    /// An intermediate exists and is within its validity now.
    pub fn usable(&self) -> bool {
        ca_usable(self.validity(), self.now())
    }

    /// Installs `pem` as the intermediate for `key` if it chains to `root_der`, as the renewal
    /// task does with the controller's answer (for embedders and tests without a controller).
    pub fn install_intermediate(
        &self,
        root_der: &[u8],
        key: KeyPair,
        pem: &str,
    ) -> Result<(), String> {
        match accept(root_der, key, pem, self.now()) {
            Ok(current) => {
                self.install(current);
                Ok(())
            }
            Err(Failure::Error(e) | Failure::Mismatch(e)) => Err(e),
        }
    }

    pub(crate) fn install_with_metric(&self, current: Current) {
        self.metrics.count("ok");
        tracing::info!(
            not_after = current.validity.not_after,
            "intermediate certificate installed"
        );
        self.install(current);
    }

    fn install(&self, current: Current) {
        self.metrics
            .expiry
            .set(i64::try_from(current.validity.not_after).unwrap_or(i64::MAX));
        let mut inner = self.lock();
        inner.current = Some(Arc::new(current));
        inner.leaves.clear();
    }

    /// Drops an intermediate that is no longer within its validity.
    fn expire(&self) {
        let now = self.now();
        let mut inner = self.lock();
        if inner
            .current
            .as_ref()
            .is_some_and(|c| !c.validity.usable(now))
        {
            inner.current = None;
            inner.leaves.clear();
            self.metrics.expiry.set(0);
        }
    }

    /// The certified leaf for `name` (a DNS name, or an IP literal for a ClientHello without
    /// SNI), issued on first use. `None` without a usable intermediate.
    pub fn leaf(&self, name: &str) -> Option<Arc<CertifiedKey>> {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        let now = self.now();
        let current = {
            let inner = self.lock();
            let current = inner.current.clone()?;
            if !current.validity.usable(now) {
                return None;
            }
            if let Some(leaf) = inner.leaves.get(&name) {
                return Some(leaf.clone());
            }
            current
        };
        // Signing runs without the lock: other connections keep looking leaves up meanwhile.
        let certified = self.issue(&current, &name).ok()?;
        let mut inner = self.lock();
        // Cached only if the intermediate it was signed under is still the current one.
        if inner
            .current
            .as_ref()
            .is_some_and(|now| Arc::ptr_eq(now, &current))
        {
            inner.leaves.insert(name, certified.clone());
        }
        Some(certified)
    }

    fn issue(&self, ca: &Current, name: &str) -> Result<Arc<CertifiedKey>, rcgen::Error> {
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![match name.parse::<IpAddr>() {
            Ok(ip) => SanType::IpAddress(ip),
            Err(_) => SanType::DnsName(name.try_into()?),
        }];
        params
            .distinguished_name
            .push(DnType::CommonName, name.to_string());
        params.is_ca = IsCa::NoCa;
        params.use_authority_key_identifier_extension = true;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let window = ca.validity.leaf();
        params.not_before = at(window.not_before);
        params.not_after = at(window.not_after);
        let leaf = params.signed_by(&self.leaf_key, &ca.issuer)?;
        Ok(Arc::new(CertifiedKey::new(
            vec![leaf.der().clone(), ca.der.clone()],
            self.leaf_signer.clone(),
        )))
    }
}

fn at(secs: u64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(i64::try_from(secs).unwrap_or(i64::MAX))
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// Why a request produced no usable intermediate.
pub(crate) enum Failure {
    /// Transport, status or answer problem: retry.
    Error(String),
    /// The controller's certificate does not chain to `MIMIC_TLS_CA`.
    Mismatch(String),
}

/// Verifies the controller certificate against a configured DNS name instead of the URL host
/// (`MIMIC_CONTROLLER_SERVER_NAME`, spec §7.11).
#[derive(Debug)]
struct FixedServerNameVerifier {
    inner: Arc<dyn rustls::client::danger::ServerCertVerifier>,
    server_name: rustls::pki_types::ServerName<'static>,
}

impl rustls::client::danger::ServerCertVerifier for FixedServerNameVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        self.inner.verify_server_cert(
            end_entity,
            intermediates,
            &self.server_name,
            ocsp_response,
            now,
        )
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// The client for the sidecar API: it trusts `controller_ca` only, follows no redirect and
/// uses no proxy. When `server_name` is set, verifies that DNS name in the server certificate
/// instead of the URL host.
pub(crate) fn api_client(
    controller_ca: &str,
    server_name: Option<&str>,
    timeout: Duration,
) -> Result<reqwest::Client, String> {
    // Already installed by an earlier call: the existing provider is the same one.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if let Some(name) = server_name {
        let mut roots = rustls::RootCertStore::empty();
        for pem in Pem::iter_from_buffer(controller_ca.as_bytes()).map_while(Result::ok) {
            if pem.label == "CERTIFICATE" {
                roots
                    .add(CertificateDer::from(pem.contents))
                    .map_err(|e| e.to_string())?;
            }
        }
        if roots.is_empty() {
            return Err("controller CA has no PEM certificate".into());
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            provider.clone(),
        )
        .build()
        .map_err(|e| e.to_string())?;
        let override_name =
            rustls::pki_types::ServerName::try_from(name.to_string()).map_err(|e| e.to_string())?;
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(FixedServerNameVerifier {
                inner,
                server_name: override_name,
            }))
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        builder
            .tls_backend_preconfigured(tls)
            .build()
            .map_err(|e| e.to_string())
    } else {
        let anchor =
            reqwest::Certificate::from_pem(controller_ca.as_bytes()).map_err(|e| e.to_string())?;
        builder
            .tls_certs_only([anchor])
            .build()
            .map_err(|e| e.to_string())
    }
}

/// Upper bound on a projected service-account token file (kubelet tokens are a few KiB).
const MAX_TOKEN_BYTES: usize = 64 * 1024;

/// Reads a token file up to [`MAX_TOKEN_BYTES`], refusing oversized or non-UTF-8 files without
/// reading unbounded bytes into memory.
pub(crate) async fn read_token_capped(path: &Path) -> Result<String, String> {
    use tokio::io::AsyncReadExt;

    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("token file: {}", e.kind()))?;
    let mut bytes = Vec::new();
    file.take(MAX_TOKEN_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| format!("token file: {}", e.kind()))?;
    if bytes.len() > MAX_TOKEN_BYTES {
        return Err("token file: too large".to_string());
    }
    String::from_utf8(bytes).map_err(|_| "token file: not UTF-8".to_string())
}

/// Why [`post_json`] gives no response.
pub(crate) enum PostError {
    /// The token file, with the cause.
    Token(String),
    Http(reqwest::Error),
}

/// Posts the JSON `body` to `url` with the token of `token_file`, which is read for each request: the
/// kubelet or the operator changes it.
pub(crate) async fn post_json(
    http: &reqwest::Client,
    url: &str,
    token_file: &Path,
    body: String,
) -> Result<reqwest::Response, PostError> {
    let token = read_token_capped(token_file)
        .await
        .map_err(PostError::Token)?;
    http.post(url)
        .bearer_auth(token.trim())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(PostError::Http)
}

/// The body of `response`, read chunk by chunk: an endless answer is refused at the cap, not
/// buffered.
pub(crate) async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| e.without_url().to_string())?
    {
        if bytes.len() + chunk.len() > MAX_RESPONSE {
            return Err("answer too large".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Requests, renews and installs the intermediate.
pub struct CaClient {
    config: CaConfig,
    state: Arc<CaState>,
    http: reqwest::Client,
    renew_before_secs: Option<u64>,
    clock: ClockFn,
}

impl CaClient {
    pub fn new(config: CaConfig, state: Arc<CaState>) -> Result<CaClient, String> {
        let http = api_client(
            &config.controller_ca,
            config.server_name.as_deref(),
            REQUEST_TIMEOUT,
        )?;
        Ok(CaClient {
            config,
            state,
            http,
            renew_before_secs: None,
            clock: Arc::new(unix_now),
        })
    }

    /// Builds a client for role `external`: renews when less than 30 minutes of validity remain
    /// (spec §7.11, VM-10).
    pub fn for_external(config: CaConfig, state: Arc<CaState>) -> Result<CaClient, String> {
        let mut client = CaClient::new(config, state)?;
        client.renew_before_secs = Some(EXTERNAL_RENEW_BEFORE_SECS);
        Ok(client)
    }

    #[doc(hidden)]
    pub fn with_clock(mut self, clock: ClockFn) -> Self {
        self.clock = clock;
        self
    }

    fn due(&self, validity: Option<Validity>, now: u64) -> bool {
        if self.renew_before_secs.is_some() {
            external_fetch_due(validity, now)
        } else {
            fetch_due(validity, now)
        }
    }

    fn sleep_duration(&self, validity: Option<Validity>, now: u64) -> Duration {
        if self.renew_before_secs.is_some() {
            external_until_renewal(validity, now)
        } else {
            until_renewal(validity, now)
        }
    }

    /// Keeps an intermediate current for the life of the process.
    pub async fn run(self) {
        let mut backoff = Backoff::default();
        loop {
            let now = (self.clock)();
            self.state.expire();
            let validity = self.state.validity();
            if !self.due(validity, now) {
                tokio::time::sleep(self.sleep_duration(validity, now)).await;
                continue;
            }
            match self.fetch().await {
                Ok(current) => {
                    backoff.success();
                    self.state.install_with_metric(current);
                }
                Err(failure) => {
                    let wait = backoff.failure();
                    match failure {
                        Failure::Error(reason) => {
                            self.state.metrics.count("error");
                            tracing::warn!(%reason, retry_in_seconds = wait.as_secs(), "intermediate request failed");
                        }
                        Failure::Mismatch(reason) => {
                            self.state.metrics.count("mismatch");
                            tracing::error!(%reason, retry_in_seconds = wait.as_secs(), "tls ca mismatch");
                        }
                    }
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }

    async fn fetch(&self) -> Result<Current, Failure> {
        let now = (self.clock)();
        let (key, answer) = request_intermediate(
            &self.http,
            &self.config.controller_url,
            &self.config.token_file,
            &self.config.deployment,
        )
        .await?;
        accept(&self.config.root_der, key, &answer.certificate, now)
    }
}

pub(crate) async fn fetch_intermediate(
    http: &reqwest::Client,
    controller_url: &str,
    token_file: &Path,
    deployment: &str,
    root_der: &[u8],
    now: u64,
) -> Result<Current, Failure> {
    let (key, answer) = request_intermediate(http, controller_url, token_file, deployment).await?;
    accept(root_der, key, &answer.certificate, now)
}

pub(crate) async fn fetch_with_root(
    http: &reqwest::Client,
    controller_url: &str,
    token_file: &Path,
    deployment: &str,
    now: u64,
) -> Result<(String, Vec<u8>, Current), Failure> {
    let (key, answer) = request_intermediate(http, controller_url, token_file, deployment).await?;
    let root_pem = answer
        .root
        .filter(|r| !r.is_empty() && r.len() <= MAX_RESPONSE)
        .ok_or_else(|| Failure::Error("missing root certificate".into()))?;
    let root_der = first_certificate(&root_pem)
        .ok_or_else(|| Failure::Error("invalid root certificate".into()))?;
    let current = accept(&root_der, key, &answer.certificate, now)?;
    Ok((root_pem, root_der, current))
}

async fn request_intermediate(
    http: &reqwest::Client,
    controller_url: &str,
    token_file: &Path,
    deployment: &str,
) -> Result<(KeyPair, Answer), Failure> {
    let key = KeyPair::generate().map_err(|e| Failure::Error(e.to_string()))?;
    let body = serde_json::json!({
        "deployment": deployment,
        "public_key": STANDARD.encode(key.subject_public_key_info()),
    });
    let url = format!("{controller_url}{ENDPOINT}");
    let response = post_json(http, &url, token_file, body.to_string())
        .await
        .map_err(|e| match e {
            PostError::Token(error) => Failure::Error(error),
            // Without the URL: it is the configured one, and nothing else is useful here.
            PostError::Http(error) => Failure::Error(error.without_url().to_string()),
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(Failure::Error(format!("status {status}")));
    }
    let bytes = read_capped(response).await.map_err(Failure::Error)?;
    let answer: Answer =
        serde_json::from_slice(&bytes).map_err(|_| Failure::Error("malformed answer".into()))?;
    Ok((key, answer))
}

#[derive(serde::Deserialize)]
struct Answer {
    certificate: String,
    #[serde(default)]
    root: Option<String>,
}

/// Sleep until the renewal is due: half of the validity has elapsed (whole seconds, as
/// [`Validity::renewal_due`] counts).
fn until_renewal(validity: Option<Validity>, now: u64) -> Duration {
    let Some(v) = validity else {
        return Duration::from_secs(1);
    };
    let half = v.not_before + v.not_after.saturating_sub(v.not_before) / 2;
    Duration::from_secs((half + 1).saturating_sub(now)).max(Duration::from_millis(100))
}

/// Checks that `pem` certifies `key` and chains to `root_der`, then builds the handle that
/// signs leaves.
fn accept(root_der: &[u8], key: KeyPair, pem: &str, now: u64) -> Result<Current, Failure> {
    let mismatch = |why: &str| Failure::Mismatch(why.to_string());
    let der = first_certificate(pem).ok_or_else(|| Failure::Error("no certificate".into()))?;
    let (_, cert) =
        X509Certificate::from_der(&der).map_err(|_| mismatch("unparsable certificate"))?;
    let (_, root) = X509Certificate::from_der(root_der).map_err(|_| mismatch("unparsable root"))?;
    if cert.public_key().raw != key.subject_public_key_info().as_slice() {
        return Err(mismatch("certificate is for another key"));
    }
    if cert.issuer().as_raw() != root.subject().as_raw() {
        return Err(mismatch("issuer is not the deployment root"));
    }
    if cert.verify_signature(Some(root.public_key())).is_err() {
        return Err(mismatch(
            "signature does not verify against the deployment root",
        ));
    }
    if !cert.is_ca() {
        return Err(mismatch("not a CA certificate"));
    }
    let validity = Validity {
        not_before: u64::try_from(cert.validity().not_before.timestamp()).unwrap_or(0),
        not_after: u64::try_from(cert.validity().not_after.timestamp()).unwrap_or(0),
    };
    if !validity.usable(now) {
        return Err(Failure::Error("certificate not within its validity".into()));
    }
    let der = CertificateDer::from(der);
    let issuer = Issuer::from_ca_cert_der(&der, key).map_err(|e| Failure::Error(e.to_string()))?;
    Ok(Current {
        validity,
        issuer,
        der,
    })
}
