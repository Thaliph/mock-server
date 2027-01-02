//! MSX-03 and MSX-07 (I): strict miss policy (`no_match`) across HTTP/1.1, h2c, TLS and gRPC,
//! and delivery of `Mimic-Mock-Match` via the pull client, mesh view switch and restart
//! (spec §7.7, §8, #607).

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::mock_rig::{AUTHORITY, Dest, Ex, Options, TlsSetup, record, rig_with};
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::body::Bytes;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use mimic_core::Mode;
use mimic_core::discovery::egress::EgressSet;
use mimic_core::discovery::report::Report;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::discovery::Target;
use mimic_sidecar::egress::{EgressConfig, EgressMetrics, Puller, Snapshot};
use mimic_sidecar::mesh::{Follower, MeshConfig, MeshState};
use mimic_sidecar::mode::{ModeConfig, ModeState};
use mimic_sidecar::tls::ca::{CaMetrics, CaState};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName,
};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};

const TIMEOUT: Duration = Duration::from_secs(5);
const CANARY: &str = "CANARYSECRET-msx03-9f2a7c";

/// One sample of `GET /users/1` on `GET /users/{users_id}` and one unary gRPC sample on
/// `/pkg.Svc/Call`, built by the recorder so nothing is volatile.
fn msx_set() -> EgressSet {
    let mut report = Report::new(None);
    record(
        &mut report,
        &Ex {
            method: "GET",
            path: "/users/1",
            status: 200,
            head_ms: 0,
            grpc: false,
            resp_body: Some(r#"{"id":1,"name":"alice"}"#),
        },
    );
    let value: Value = serde_json::from_str(r#"{"1":"a"}"#).unwrap();
    let encoded = mimic_core::grpc::wire::Message::from_json(&value)
        .unwrap()
        .encode()
        .unwrap();
    let framed = mimic_core::grpc::frame::encode_frame(false, &encoded).unwrap();
    let req_headers = [("content-type", "application/grpc")];
    let resp_headers = [("content-type", "application/grpc")];
    let resp_trailers = [("grpc-status", "0")];
    report.record_at(
        mimic_core::discovery::scope::ScopeKey::Authority(AUTHORITY.into()),
        &mimic_core::discovery::report::Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &common::mock_rig::limits(),
        &mimic_core::discovery::redact::Redactor::default(),
        &mimic_core::discovery::report::Exchange {
            direction: mimic_core::discovery::report::Direction::Outbound,
            port: 8080,
            method: "POST",
            path: "/pkg.Svc/Call",
            status: 200,
            head_ms: 0,
            host: None,
            grpc: true,
            grpc_schema: None,
            observation: mimic_core::discovery::observed::Observation {
                query: "",
                req_headers: &req_headers,
                req_body: Some(&framed),
                resp_headers: &resp_headers,
                resp_body: Some(&framed),
                resp_trailers: &resp_trailers,
                resp_marks: &[],
            },
        },
    );
    EgressSet::project(&report)
}

#[derive(Clone)]
enum ApiReply {
    Ok {
        mode: &'static str,
        matching: Option<String>,
        set_json: String,
    },
    NotModified {
        mode: &'static str,
        matching: Option<String>,
    },
    Status(u16),
    Silent,
}

struct FakeApi {
    addr: SocketAddr,
    ca_pem: String,
    seen: Arc<Mutex<Vec<Instant>>>,
}

impl FakeApi {
    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

fn api_tls() -> (ServerConfig, String) {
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

async fn fake_egress_api(script: Vec<ApiReply>, fallback: ApiReply) -> FakeApi {
    let (config, ca_pem) = api_tls();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let script = Arc::new(Mutex::new(VecDeque::from(script)));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_in = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, script, seen, fallback) = (
                acceptor.clone(),
                script.clone(),
                seen_in.clone(),
                fallback.clone(),
            );
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = service_fn(move |_req: Request<hyper::body::Incoming>| {
                    let (script, seen, fallback) = (script.clone(), seen.clone(), fallback.clone());
                    async move {
                        seen.lock().unwrap().push(Instant::now());
                        let reply = script.lock().unwrap().pop_front().unwrap_or(fallback);
                        let response = match reply {
                            ApiReply::Ok {
                                mode,
                                matching,
                                set_json,
                            } => {
                                let mut b = hyper::Response::builder()
                                    .status(200)
                                    .header("etag", "\"1-msx\"")
                                    .header("content-type", "application/json")
                                    .header("mimic-mode", mode);
                                if let Some(m) = matching {
                                    b = b.header("mimic-mock-match", m);
                                }
                                b.body(
                                    Full::new(Bytes::from(set_json))
                                        .map_err(|e| match e {})
                                        .boxed(),
                                )
                                .unwrap()
                            }
                            ApiReply::NotModified { mode, matching } => {
                                let mut b = hyper::Response::builder()
                                    .status(304)
                                    .header("etag", "\"1-msx\"")
                                    .header("mimic-mode", mode);
                                if let Some(m) = matching {
                                    b = b.header("mimic-mock-match", m);
                                }
                                b.body(Full::new(Bytes::new()).map_err(|e| match e {}).boxed())
                                    .unwrap()
                            }
                            ApiReply::Status(code) => hyper::Response::builder()
                                .status(code)
                                .body(Full::new(Bytes::new()).map_err(|e| match e {}).boxed())
                                .unwrap(),
                            ApiReply::Silent => {
                                std::future::pending::<()>().await;
                                unreachable!()
                            }
                        };
                        Ok::<_, std::convert::Infallible>(response)
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    FakeApi { addr, ca_pem, seen }
}

fn start_puller(
    api: &FakeApi,
    dir: &Path,
    snapshot: Snapshot,
    interval: Duration,
    metrics: &mut Metrics,
) {
    let token = dir.join("token");
    std::fs::write(&token, "token").unwrap();
    let config = EgressConfig {
        interval,
        max_bytes: 4 << 20,
        timeout: Duration::from_secs(5),
        state_file: Default::default(),
        target: Some(Target {
            url: format!("https://{}", api.addr),
            ca: api.ca_pem.clone(),
            server_name: None,
            token_file: token,
            workload: "front".into(),
        }),
    };
    let egress = EgressMetrics::default();
    egress.register(metrics);
    let puller = Puller::new(config, egress, snapshot)
        .unwrap()
        .expect("a target");
    tokio::spawn(puller.run(std::future::pending()));
}

async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..500 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timeout: {what}");
}

struct H1Reply {
    status: u16,
    raw: String,
    body: String,
}

async fn h1_send(addr: SocketAddr, req: &str) -> H1Reply {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    read_h1_reply(&mut s, &mut Vec::new()).await
}

async fn read_h1_reply<S: AsyncReadExt + Unpin>(s: &mut S, buf: &mut Vec<u8>) -> H1Reply {
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let mut tmp = [0u8; 4096];
        let n = tokio::time::timeout(TIMEOUT, s.read(&mut tmp))
            .await
            .expect("head in time")
            .unwrap();
        assert!(n > 0, "eof before head");
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0);
    buf.drain(..head_end);
    while buf.len() < len {
        let mut tmp = [0u8; 4096];
        let n = tokio::time::timeout(TIMEOUT, s.read(&mut tmp))
            .await
            .expect("body in time")
            .unwrap();
        assert!(n > 0, "eof before body");
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[..len]).into_owned();
    buf.drain(..len);
    H1Reply {
        status,
        raw: head,
        body,
    }
}

fn header_ci<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then_some(v.trim())
    })
}

async fn h2_send(
    sender: &mut hyper::client::conn::http2::SendRequest<Full<Bytes>>,
    req: Request<Full<Bytes>>,
) -> (hyper::Response<()>, Bytes) {
    tokio::time::timeout(TIMEOUT, sender.ready())
        .await
        .expect("h2 ready")
        .unwrap();
    let resp = tokio::time::timeout(TIMEOUT, sender.send_request(req))
        .await
        .expect("h2 resp")
        .unwrap();
    let (parts, body) = resp.into_parts();
    let collected = tokio::time::timeout(TIMEOUT, body.collect())
        .await
        .expect("h2 body")
        .unwrap()
        .to_bytes();
    (hyper::Response::from_parts(parts, ()), collected)
}

fn tls_ca_for_users() -> (Arc<CaState>, CertificateDer<'static>) {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "root".to_string());
    let root_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let root_cert = params.self_signed(&root_key).unwrap();
    let root_der = root_cert.der().clone();
    let root = Issuer::new(params, root_key);

    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "inter".to_string());
    let cert = params.signed_by(&key, &root).unwrap();
    let ca = Arc::new(CaState::new(CaMetrics::default()).unwrap());
    ca.install_intermediate(root_der.as_ref(), key, &cert.pem())
        .unwrap();
    (ca, root_der)
}

fn tls_client_config(root: &CertificateDer<'static>, alpn: &[&[u8]]) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(root.clone()).unwrap();
    let mut cfg = ClientConfig::builder_with_provider(Arc::new(mimic_mesh_tls::ring_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Arc::new(cfg)
}

fn grpc_frame(json: &str) -> Bytes {
    let value: Value = serde_json::from_str(json).unwrap();
    let payload = mimic_core::grpc::wire::Message::from_json(&value)
        .unwrap()
        .encode()
        .unwrap();
    Bytes::from(mimic_core::grpc::frame::encode_frame(false, &payload).unwrap())
}

// --- MSX-03 ---------------------------------------------------------------------------------

#[tokio::test]
async fn msx_03_strict_answers_exact_and_misses_non_exact_over_h1_h2c_tls_and_grpc() {
    let (ca, root) = tls_ca_for_users();
    let set = msx_set();
    let set_json = serde_json::to_string(&set).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let api = fake_egress_api(
        vec![],
        ApiReply::Ok {
            mode: "mock",
            matching: Some("strict".into()),
            set_json,
        },
    )
    .await;

    let rig = rig_with(
        EgressSet {
            authorities: Default::default(),
            format: 2,
        },
        0,
        1024,
        None,
        Options {
            tls: Some(TlsSetup {
                exclude: "",
                ca: Some(ca),
            }),
            dest: Dest::Drop,
            ..Options::default()
        },
    )
    .await;
    let mut pull_metrics = Metrics::new("sidecar", "pull");
    start_puller(
        &api,
        dir.path(),
        rig.snapshot.clone(),
        Duration::from_secs(60),
        &mut pull_metrics,
    );
    wait_for("first strict pull applied", || {
        api.count() >= 1 && rig.snapshot.endpoints() > 0
    })
    .await;

    // HTTP/1.1 exact hit vs non-exact misses.
    let exact = h1_send(
        rig.addr,
        &format!("GET /users/1 HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n"),
    )
    .await;
    assert_eq!(exact.status, 200);
    assert_eq!(header_ci(&exact.raw, "x-mimic-match"), Some("exact"));

    for path in ["/users/1?msx=1", "/users/2"] {
        let miss = h1_send(
            rig.addr,
            &format!("GET {path} HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n"),
        )
        .await;
        assert_eq!(miss.status, 599, "{path}");
        assert_eq!(header_ci(&miss.raw, "x-mimic-miss"), Some("1"));
        assert_eq!(header_ci(&miss.raw, "content-length"), Some("0"));
        assert!(miss.body.is_empty());
    }

    let access = rig.logs.access_exactly(3).await;
    assert_eq!(access[0]["mock"], "exact");
    for line in &access[1..] {
        assert_eq!(line["mock"], "miss");
        assert_eq!(line["mock_miss"], "no_match");
    }
    assert_eq!(rig.counter("mimic_mock_miss_total{reason=\"no_match\"}"), 2);
    assert_eq!(rig.counter("mimic_mock_requests_total{result=\"miss\"}"), 2);

    // 1000 misses over the 2 signatures -> exactly 2 WARN `mock miss` lines with `reason: no_match`.
    for batch in 0..10 {
        let mut s = TcpStream::connect(rig.addr).await.unwrap();
        let mut reqs = String::new();
        for i in 0..100 {
            let p = if i % 2 == 0 {
                "/users/1?msx=1"
            } else {
                "/users/2"
            };
            reqs.push_str(&format!("GET {p} HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n"));
        }
        s.write_all(reqs.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        for _ in 0..100 {
            let r = read_h1_reply(&mut s, &mut buf).await;
            assert_eq!(r.status, 599);
        }
        let _ = batch;
    }
    rig.logs.settled().await;
    let miss_warns: Vec<Value> = rig
        .logs
        .messages("mock miss")
        .await
        .into_iter()
        .filter(|l| l["reason"] == "no_match")
        .collect();
    assert_eq!(miss_warns.len(), 2, "{miss_warns:#?}");
    for w in &miss_warns {
        assert_eq!(w["level"], "WARN");
    }
    assert_eq!(
        rig.counter("mimic_mock_miss_total{reason=\"no_match\"}"),
        1002
    );
    assert_eq!(
        rig.counter("mimic_mock_requests_total{result=\"miss\"}"),
        1002
    );

    // Canary in query, header and body -> miss `no_match`, canary never in stdout, /metrics, or reply.
    let body = format!(r#"{{"secret":"{CANARY}"}}"#);
    let canary_req = format!(
        "GET /users/1?q={CANARY} HTTP/1.1\r\nHost: {AUTHORITY}\r\nX-Secret: {CANARY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let canary_reply = h1_send(rig.addr, &canary_req).await;
    assert_eq!(canary_reply.status, 599);
    assert!(!canary_reply.raw.contains(CANARY));
    assert!(!canary_reply.body.contains(CANARY));

    // h2c: HTTP exact + misses + gRPC exact + non-exact miss (599).
    let tcp = TcpStream::connect(rig.addr).await.unwrap();
    let (mut h2_send_req, h2_conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        TokioIo::new(tcp),
    )
    .await
    .unwrap();
    tokio::spawn(h2_conn);

    let (head, _) = h2_send(
        &mut h2_send_req,
        Request::builder()
            .uri(format!("http://{AUTHORITY}/users/1"))
            .body(Full::new(Bytes::new()))
            .unwrap(),
    )
    .await;
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["x-mimic-match"], "exact");

    for path in ["/users/1?msx=1", "/users/2"] {
        let (head, body) = h2_send(
            &mut h2_send_req,
            Request::builder()
                .uri(format!("http://{AUTHORITY}{path}"))
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await;
        assert_eq!(head.status(), 599);
        assert_eq!(head.headers()["x-mimic-miss"], "1");
        assert!(body.is_empty());
    }

    let (grpc_ok, _) = h2_send(
        &mut h2_send_req,
        Request::builder()
            .method("POST")
            .uri(format!("http://{AUTHORITY}/pkg.Svc/Call"))
            .header("content-type", "application/grpc")
            .body(Full::new(grpc_frame(r#"{"1":"a"}"#)))
            .unwrap(),
    )
    .await;
    assert_eq!(grpc_ok.status(), 200);

    let (grpc_miss, grpc_miss_body) = h2_send(
        &mut h2_send_req,
        Request::builder()
            .method("POST")
            .uri(format!("http://{AUTHORITY}/pkg.Svc/Call"))
            .header("content-type", "application/grpc")
            .body(Full::new(grpc_frame(r#"{"1":"b"}"#)))
            .unwrap(),
    )
    .await;
    assert_eq!(grpc_miss.status(), 599);
    assert_eq!(grpc_miss.headers()["x-mimic-miss"], "1");
    assert!(grpc_miss_body.is_empty());

    // Intercepted TLS with SNI `users.test`.
    let tls_cfg = tls_client_config(&root, &[b"http/1.1"]);
    let tcp = TcpStream::connect(rig.addr).await.unwrap();
    let mut tls = tokio_rustls::TlsConnector::from(tls_cfg)
        .connect(ServerName::try_from("users.test").unwrap(), tcp)
        .await
        .unwrap();
    tls.write_all(format!("GET /users/1 HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut tbuf = Vec::new();
    let tls_ok = read_h1_reply(&mut tls, &mut tbuf).await;
    assert_eq!(tls_ok.status, 200);
    assert_eq!(header_ci(&tls_ok.raw, "x-mimic-match"), Some("exact"));

    for path in ["/users/1?msx=1", "/users/2"] {
        tls.write_all(format!("GET {path} HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let tls_miss = read_h1_reply(&mut tls, &mut tbuf).await;
        assert_eq!(tls_miss.status, 599);
        assert_eq!(header_ci(&tls_miss.raw, "x-mimic-miss"), Some("1"));
    }

    rig.logs.settled().await;
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
    let metrics_text = rig.metrics.encode();
    assert!(!metrics_text.contains(CANARY));
    let all_logs = rig.logs.text();
    assert!(!all_logs.contains(CANARY));
}

// --- MSX-07 ---------------------------------------------------------------------------------

#[tokio::test]
async fn msx_07_policy_starts_strict_switches_keeps_on_absent_or_bad_and_ignores_state() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("state").join("mode");
    let set = msx_set();
    let long_bad = "x".repeat(40);
    let api = fake_egress_api(
        vec![
            ApiReply::NotModified {
                mode: "mock",
                matching: Some("lenient".into()),
            },
            ApiReply::NotModified {
                mode: "mock",
                matching: None,
            },
            ApiReply::Status(503),
            ApiReply::NotModified {
                mode: "mock",
                matching: Some("LENIENT".into()),
            },
            ApiReply::NotModified {
                mode: "mock",
                matching: Some("exact".into()),
            },
            ApiReply::NotModified {
                mode: "mock",
                matching: Some("lenient".into()),
            },
            ApiReply::NotModified {
                mode: "mock",
                matching: Some(long_bad.clone()),
            },
        ],
        ApiReply::NotModified {
            mode: "mock",
            matching: Some("lenient".into()),
        },
    )
    .await;

    let rig = rig_with(
        set,
        0,
        1024,
        None,
        Options {
            mode: Some(Mode::Mock),
            state_file: Some(state_file.clone()),
            dest: Dest::Drop,
            ..Options::default()
        },
    )
    .await;

    // Starts with `mode changed` carrying `match: strict` and `source: env`.
    let initial = rig.logs.messages("mode changed").await;
    assert_eq!(initial.len(), 1);
    assert_eq!(
        (initial[0]["match"].as_str(), initial[0]["source"].as_str()),
        (Some("strict"), Some("env"))
    );
    let miss_before = h1_send(
        rig.addr,
        &format!("GET /users/2 HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n"),
    )
    .await;
    assert_eq!(miss_before.status, 599);

    let mut pull_metrics = Metrics::new("sidecar", "pull");
    // Pull 1 (`304` `lenient`) -> `GET /users/2` becomes `200` `x-mimic-match: fallback`, no restart.
    start_puller(
        &api,
        dir.path(),
        rig.snapshot.clone(),
        Duration::from_millis(50),
        &mut pull_metrics,
    );
    wait_for("pull 1 switches to lenient", || {
        rig.mode.matching() == mimic_core::mock::MatchPolicy::Lenient
    })
    .await;
    let switched_hit = h1_send(
        rig.addr,
        &format!("GET /users/2 HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n"),
    )
    .await;
    assert_eq!(switched_hit.status, 200);
    assert_eq!(
        header_ci(&switched_hit.raw, "x-mimic-match"),
        Some("fallback")
    );

    // Wait for all 7 scripted pulls (absent, 503 failed, LENIENT, exact, lenient, 40-char unknown).
    wait_for("all scripted pulls ran", || api.count() >= 7).await;
    // Still `lenient` throughout absent, 503, `LENIENT`, `exact`, and long invalid value.
    assert_eq!(rig.mode.matching(), mimic_core::mock::MatchPolicy::Lenient);
    let after_bad = h1_send(
        rig.addr,
        &format!("GET /users/2 HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n"),
    )
    .await;
    assert_eq!(after_bad.status, 200);
    assert_eq!(header_ci(&after_bad.raw, "x-mimic-match"), Some("fallback"));

    rig.logs.settled().await;
    let changed = rig.logs.messages("mode changed").await;
    assert_eq!(changed.len(), 2, "{changed:#?}");
    assert_eq!(
        (changed[1]["match"].as_str(), changed[1]["source"].as_str()),
        (Some("lenient"), Some("pull"))
    );

    let unknown = rig.logs.messages("mock match unknown").await;
    assert_eq!(unknown.len(), 2, "{unknown:#?}");
    assert_eq!(unknown[0]["level"], "WARN");
    assert_eq!(unknown[0]["value"], "LENIENT");
    assert_eq!(unknown[1]["value"], "x".repeat(32).as_str());

    // State file is written when mode/factor/tcp changes: enter mock from discovery with lenient,
    // verify state file has no `match`, then restart with a silent controller.
    let dir2 = tempfile::tempdir().unwrap();
    let state_file2 = dir2.path().join("state").join("mode");
    let to_mock_api = fake_egress_api(
        vec![],
        ApiReply::NotModified {
            mode: "mock",
            matching: Some("lenient".into()),
        },
    )
    .await;
    let rig2 = rig_with(
        msx_set(),
        0,
        1024,
        None,
        Options {
            mode: Some(Mode::Discovery),
            state_file: Some(state_file2.clone()),
            dest: Dest::Drop,
            ..Options::default()
        },
    )
    .await;
    let mut m2 = Metrics::new("sidecar", "save");
    start_puller(
        &to_mock_api,
        dir2.path(),
        rig2.snapshot.clone(),
        Duration::from_secs(60),
        &mut m2,
    );
    wait_for("discovery -> mock with lenient saved", || {
        rig2.mode.mode() == Mode::Mock
            && rig2.mode.matching() == mimic_core::mock::MatchPolicy::Lenient
            && state_file2.exists()
    })
    .await;
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_file2).unwrap()).unwrap();
    assert_eq!(saved["mode"], "mock");
    assert!(saved.get("match").is_none(), "{saved:?}");
    let _ = state_file;

    // Restart with the same `/mimic` state file and a silent controller: `match: strict`, `source: state`.
    let silent_api = fake_egress_api(vec![], ApiReply::Silent).await;
    let restarted = rig_with(
        EgressSet {
            authorities: Default::default(),
            format: 2,
        },
        0,
        1024,
        None,
        Options {
            mode: Some(Mode::Discovery),
            state_file: Some(state_file2),
            dest: Dest::Drop,
            ..Options::default()
        },
    )
    .await;
    let mut restart_metrics = Metrics::new("sidecar", "restart");
    start_puller(
        &silent_api,
        dir2.path(),
        restarted.snapshot.clone(),
        Duration::from_secs(60),
        &mut restart_metrics,
    );
    let restart_changed = restarted.logs.messages("mode changed").await;
    assert_eq!(restart_changed.len(), 1);
    assert_eq!(
        (
            restart_changed[0]["match"].as_str(),
            restart_changed[0]["source"].as_str(),
            restart_changed[0]["mode"].as_str(),
        ),
        (Some("strict"), Some("state"), Some("mock"))
    );
    let reply = h1_send(
        restarted.addr,
        &format!("GET /users/1 HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n"),
    )
    .await;
    assert_eq!(reply.status, 599);
}

#[tokio::test]
async fn msx_07_discovery_pull_gives_strict_before_mesh_view_switches_to_mock() {
    let logs = common::capture_logs();
    let dir = tempfile::tempdir().unwrap();
    let set = msx_set();
    let set_json = serde_json::to_string(&set).unwrap();
    let api = fake_egress_api(
        vec![ApiReply::Ok {
            mode: "discovery",
            matching: Some("strict".into()),
            set_json,
        }],
        ApiReply::Silent,
    )
    .await;

    let mut metrics = Metrics::new("sidecar", "test");
    let mode = ModeState::start(
        &ModeConfig {
            mode: Mode::Discovery,
            ..ModeConfig::default()
        },
        &mut metrics,
    )
    .await;
    let snapshot = Snapshot::new(mode.clone());
    start_puller(
        &api,
        dir.path(),
        snapshot.clone(),
        Duration::from_secs(3600),
        &mut metrics,
    );
    wait_for("discovery pull applied", || {
        api.count() >= 1 && snapshot.endpoints() > 0
    })
    .await;

    let view = mesh_api::view_json(&[], "mock", true, &[]);
    let mesh = mesh_api::mesh_api(
        vec![mesh_api::Reply::View(view, "\"1\"")],
        mesh_api::Reply::Hold,
    )
    .await;
    let env =
        mimic_runtime::config::Env::from_pairs([("MIMIC_MESH".to_string(), "on".to_string())]);
    let mut cfg = MeshConfig::from_env(&env, dir.path()).unwrap();
    let token = dir.path().join("mesh-token");
    std::fs::write(&token, "token").unwrap();
    cfg.target = Some(mimic_sidecar::discovery::Target {
        url: format!("https://{}", mesh.addr),
        ca: mesh.ca_pem.clone(),
        server_name: None,
        token_file: token,
        workload: "front".into(),
    });
    let mesh_state = MeshState::new(&cfg);
    mesh_state.register(&mut metrics);
    let follower = Follower::new(cfg, mesh_state, mode.clone())
        .unwrap()
        .expect("a target");
    tokio::spawn(follower.run(std::future::pending()));
    wait_for("view applies mock", || mode.mode() == Mode::Mock).await;

    // Wire a listener over `snapshot` / `mode` to issue the first `GET /users/2` after switch.
    let mock = mimic_sidecar::mock::Mock::new(
        snapshot,
        1024,
        mimic_core::discovery::redact::Redactor::default(),
    );
    mock.register(&mut metrics);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tunnel = mimic_sidecar::listener::TunnelMetrics::register(&mut metrics);
    let proxy = mimic_sidecar::red::ProxyMetrics::register(&mut metrics, 50);
    let shared = Arc::new(
        mimic_sidecar::listener::Shared::new(
            vec![addr],
            tunnel,
            Arc::new(|_| Ok("127.0.0.1:1".parse().unwrap())),
        )
        .with_proxy_metrics(proxy)
        .with_mock(mock),
    );
    mimic_sidecar::listener::spawn_listener(
        listener,
        mimic_sidecar::listener::Direction::Outbound,
        shared,
    );

    let reply = h1_send(
        addr,
        &format!("GET /users/2 HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n"),
    )
    .await;
    assert_eq!(reply.status, 599);
    assert_eq!(header_ci(&reply.raw, "x-mimic-miss"), Some("1"));
    let access = logs.access_exactly(1).await;
    assert_eq!(access[0]["mock"], "miss");
    assert_eq!(access[0]["mock_miss"], "no_match");
}
