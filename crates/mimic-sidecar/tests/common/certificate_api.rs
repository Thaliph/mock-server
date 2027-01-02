//! A fake sidecar API that answers `POST /v1/mesh/certificate` as a test says, and the authority
//! that signs its answers. A request on another route gets no answer.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType, SubjectPublicKeyInfo,
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::net::TcpListener;

pub const ROUTE: &str = "/v1/mesh/certificate";
pub const IDENTITY: &str = "spiffe://cluster.local/ns/shop/app/pay";

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

pub fn at(secs: u64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(secs as i64).unwrap()
}

pub fn uri(id: &str) -> SanType {
    SanType::URI(id.try_into().unwrap())
}

/// A certificate of the form of §7.13 "Leaf certificate" that ends in `lifetime` seconds.
pub fn leaf(lifetime: u64) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params.subject_alt_names = vec![uri(IDENTITY)];
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    params.not_before = at(unix_now() - 3600);
    params.not_after = at(unix_now() + lifetime);
    params
}

pub struct Authority {
    issuer: Issuer<'static, KeyPair>,
    pub pem: String,
    /// The first 16 hex characters of the SHA-256 of the root.
    pub root: String,
}

impl Authority {
    pub fn new() -> Authority {
        Authority::with(|_| {})
    }

    /// An authority whose root has one change.
    pub fn with(change: impl FnOnce(&mut CertificateParams)) -> Authority {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "mimic mesh");
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        params.not_before = at(unix_now() - 3600);
        params.not_after = at(unix_now() + 24 * 365 * 3600);
        change(&mut params);
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = params.self_signed(&key).unwrap();
        let digest = Sha256::digest(cert.der());
        Authority {
            pem: cert.pem(),
            root: digest[..8].iter().map(|b| format!("{b:02x}")).collect(),
            issuer: Issuer::new(params, key),
        }
    }

    /// The PEM of a certificate for the public key `spki` (DER).
    pub fn sign(&self, params: &CertificateParams, spki: &[u8]) -> String {
        let subject = SubjectPublicKeyInfo::from_der(spki).unwrap();
        params.signed_by(&subject, &self.issuer).unwrap().pem()
    }

    /// The answer `200` of the controller to a request for `spki`.
    pub fn answer(&self, params: &CertificateParams, spki: &[u8]) -> Answer {
        answer(&self.sign(params, spki), &self.pem)
    }
}

pub fn answer(certificate: &str, roots: &str) -> Answer {
    let body = serde_json::json!({"certificate": certificate, "roots": roots});
    Answer::Body(body.to_string())
}

pub enum Answer {
    /// `200` with this body.
    Body(String),
    /// A status with no body, and its `Retry-After`.
    Status(u16, Option<u32>),
    /// No answer for an hour.
    Hold,
}

/// One request, on any route.
#[derive(Clone)]
pub struct Seen {
    pub at: Instant,
    pub line: String,
    pub authorization: String,
    pub body: String,
}

impl Seen {
    /// The DER of the public key in the body of a certificate request.
    pub fn key(&self) -> Vec<u8> {
        let body: serde_json::Value = serde_json::from_str(&self.body).unwrap();
        STANDARD
            .decode(body["public_key"].as_str().unwrap())
            .unwrap()
    }
}

pub struct CertificateApi {
    pub addr: SocketAddr,
    pub ca_pem: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl CertificateApi {
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// The certificate requests so far.
    pub fn requests(&self) -> Vec<Seen> {
        let route = format!("POST {ROUTE}");
        self.seen()
            .into_iter()
            .filter(|seen| seen.line == route)
            .collect()
    }

    /// Waits until there are `count` certificate requests, and gives them.
    pub fn wait(&self, count: usize, timeout: Duration) -> Vec<Seen> {
        let deadline = Instant::now() + timeout;
        loop {
            let requests = self.requests();
            if requests.len() >= count {
                return requests;
            }
            assert!(
                Instant::now() < deadline,
                "{} of {count} certificate requests after {timeout:?}",
                requests.len()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Answers the certificate request number `n` (from 0) for the public key `spki` with
/// `answer(n, spki)`.
pub async fn certificate_api(
    answer: impl Fn(usize, &[u8]) -> Answer + Send + Sync + 'static,
) -> CertificateApi {
    let (acceptor, ca_pem) = super::mesh_api::acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (answer, count) = (Arc::new(answer), Arc::new(Mutex::new(0)));
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let api = CertificateApi {
        addr,
        ca_pem,
        seen: seen.clone(),
    };
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, answer) = (acceptor.clone(), answer.clone());
            let (seen, count) = (seen.clone(), count.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = service_fn(move |req: Request<Incoming>| {
                    let (answer, seen, count) = (answer.clone(), seen.clone(), count.clone());
                    async move {
                        let at = Instant::now();
                        let line = format!("{} {}", req.method(), req.uri().path());
                        let authorization = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        let certificate = req.uri().path() == ROUTE;
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let request = Seen {
                            at,
                            line,
                            authorization,
                            body: String::from_utf8(body.to_vec()).unwrap(),
                        };
                        seen.lock().unwrap().push(request.clone());
                        let reply = if certificate {
                            let mut count = count.lock().unwrap();
                            *count += 1;
                            answer(*count - 1, &request.key())
                        } else {
                            Answer::Hold
                        };
                        let response = Response::builder();
                        let (response, body) = match reply {
                            Answer::Body(body) => (response, Bytes::from(body)),
                            Answer::Status(status, None) => (response.status(status), Bytes::new()),
                            Answer::Status(status, Some(secs)) => (
                                response
                                    .status(status)
                                    .header("retry-after", secs.to_string()),
                                Bytes::new(),
                            ),
                            Answer::Hold => {
                                tokio::time::sleep(Duration::from_secs(3600)).await;
                                return Err("held");
                            }
                        };
                        Ok(response.body(Full::new(body)).unwrap())
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    api
}
