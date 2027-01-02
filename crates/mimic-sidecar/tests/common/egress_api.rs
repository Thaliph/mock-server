//! A fake sidecar API over TLS that answers each egress pull `304` with scripted `Mimic-Mode`
//! and `Mimic-Mock-Tcp` headers, and records the `Mimic-Relayed` of each pull (#608).
#![allow(dead_code)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::discovery::Target;
use mimic_sidecar::egress::{EgressConfig, EgressMetrics, Puller, Snapshot};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// The `Mimic-Mode` and `Mimic-Mock-Tcp` of one `304` of the fake egress API.
pub type Headers = (&'static str, Option<&'static str>);

/// Each egress request seen: when, and its `Mimic-Relayed` values.
pub type Pulls = Arc<Mutex<Vec<(Instant, Vec<String>)>>>;

/// The fake egress API and the pulls it saw.
pub struct EgressApi {
    pub addr: SocketAddr,
    pub ca_pem: String,
    pub seen: Pulls,
    /// More headers of each answer.
    extra: Arc<Mutex<Vec<Header>>>,
    /// The status of each next answer.
    pub status: Arc<AtomicU16>,
}

/// One header of an answer.
pub type Header = (&'static str, String);

pub fn tls_config() -> (ServerConfig, String) {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "controller ca".to_string());
    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let ca_pem = params.self_signed(&ca_key).unwrap().pem();
    let ca = Issuer::new(params, ca_key);
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().unwrap())];
    let cert = params.signed_by(&key, &ca).unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(mimic_mesh_tls::ring_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.der().to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    (config, ca_pem)
}

/// Answers each egress pull `304` with the next headers of `script`, then `fallback`.
pub async fn egress_api(script: Vec<Headers>, fallback: Headers) -> EgressApi {
    let (config, ca_pem) = tls_config();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let script: Arc<Mutex<VecDeque<Headers>>> = Arc::new(Mutex::new(script.into()));
    let seen: Pulls = Arc::default();
    let seen_in = seen.clone();
    let extra: Arc<Mutex<Vec<Header>>> = Arc::default();
    let extra_in = extra.clone();
    let status = Arc::new(AtomicU16::new(304));
    let status_in = status.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, script, seen) = (acceptor.clone(), script.clone(), seen_in.clone());
            let (extra, status) = (extra_in.clone(), status_in.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = service_fn(move |request: Request<Incoming>| {
                    let (script, seen) = (script.clone(), seen.clone());
                    let (extra, status) = (extra.clone(), status.clone());
                    async move {
                        let relayed = request
                            .headers()
                            .get_all("mimic-relayed")
                            .iter()
                            .map(|v| v.to_str().unwrap_or("").to_string())
                            .collect();
                        seen.lock().unwrap().push((Instant::now(), relayed));
                        let (mode, tcp) = script.lock().unwrap().pop_front().unwrap_or(fallback);
                        let mut response = Response::builder()
                            .status(status.load(Ordering::SeqCst))
                            .header("etag", "\"1-aa\"")
                            .header("mimic-mode", mode);
                        if let Some(tcp) = tcp {
                            response = response.header("mimic-mock-tcp", tcp);
                        }
                        for (name, value) in extra.lock().unwrap().iter() {
                            response = response.header(*name, value);
                        }
                        let body = Full::new(Bytes::new()).map_err(|e| match e {}).boxed();
                        Ok::<_, std::convert::Infallible>(response.body(body).unwrap())
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    EgressApi {
        addr,
        ca_pem,
        seen,
        extra,
        status,
    }
}

impl EgressApi {
    pub fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// Adds `headers` to each next answer, and returns when the sidecar applied one of them.
    pub async fn answer_with(&self, headers: Vec<Header>) {
        *self.extra.lock().unwrap() = headers;
        // Pulls are serial: at the second one, the answer of the first one is applied.
        let applied = self.count() + 2;
        for _ in 0..500 {
            if self.count() >= applied {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no pull in 5 s");
    }
}

pub fn target(url: SocketAddr, ca: &str, dir: &Path) -> Target {
    let token = dir.join("token");
    std::fs::write(&token, "token").unwrap();
    Target {
        url: format!("https://{url}"),
        ca: ca.to_string(),
        server_name: None,
        token_file: token,
        workload: "pay".into(),
    }
}

/// Starts the pull client of `snapshot` against `api`, pulling every `interval`.
pub fn start_puller(api: &EgressApi, dir: &Path, snapshot: Snapshot, interval: Duration) {
    let config = EgressConfig {
        interval,
        max_bytes: 4 << 20,
        timeout: Duration::from_secs(5),
        target: Some(target(api.addr, &api.ca_pem, dir)),
        state_file: Default::default(),
    };
    let mut metrics = Metrics::new("sidecar", "test");
    let egress = EgressMetrics::default();
    egress.register(&mut metrics);
    let puller = Puller::new(config, egress, snapshot)
        .unwrap()
        .expect("a target");
    tokio::spawn(puller.run(std::future::pending()));
}

impl EgressApi {
    /// The `Mimic-Relayed` values of each pull so far.
    pub fn relayed(&self) -> Vec<Vec<String>> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, r)| r.clone())
            .collect()
    }
}
