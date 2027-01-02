//! LDT-11 (sidecar load marker and `/load` probe) and the verification side of LDT-20: an
//! inbound sidecar in process, a fake app, tickets signed with the root of the test's
//! `MIMIC_TLS_CA`. Every wait has a deadline.

mod common;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request as AxumRequest, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{Logs, capture_logs, counted};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http2::SendRequest;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::Mode;
use mimic_core::load::ticket::{self, Payload};
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig};
use mimic_sidecar::listener::{Direction, OriginalDst, Shared, TunnelMetrics, spawn_listener};
use mimic_sidecar::load::{LoadConfig, Marker};
use mimic_sidecar::mode::{Announced, ModeConfig, ModeState};
use mimic_sidecar::red::ProxyMetrics;
use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

const TIMEOUT: Duration = Duration::from_secs(10);
const NAMESPACE: &str = "shop";
const DEPLOYMENT: &str = "payment";
const POD: &str = "payment-6d4c8f9b7-xxxxx";
const UID: &str = "0b1f6d8a-3c52-4a63-9d0e-6a8f1f6d3c11";

// --- tickets ----------------------------------------------------------------------------

/// A deployment root: its certificate and the key that signs tickets.
struct Root {
    der: Vec<u8>,
    pkcs8: Vec<u8>,
}

fn root(name: &str) -> Root {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, name.to_string());
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = params.self_signed(&key).unwrap();
    Root {
        der: cert.der().to_vec(),
        pkcs8: key.serialize_der(),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn payload(namespace: &str, deployment: &str, uid: &str, exp: u64) -> Payload {
    Payload {
        deployment: deployment.into(),
        exp,
        namespace: namespace.into(),
        uid: uid.into(),
    }
}

fn sign(root: &Root, payload: &Payload) -> String {
    ticket::issue(payload, |input| {
        let rng = SystemRandom::new();
        let key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &root.pkcs8, &rng).unwrap();
        key.sign(&rng, input).unwrap().as_ref().to_vec()
    })
}

fn valid(root: &Root) -> String {
    sign(root, &payload(NAMESPACE, DEPLOYMENT, UID, now() + 600))
}

// --- the fake apps ----------------------------------------------------------------------

/// What an app received: the request line (HTTP/1) and the headers, names in lower case.
#[derive(Clone, Debug, Default)]
struct Seen {
    /// The head as received (HTTP/1), without its blank line.
    raw: String,
    line: String,
    headers: Vec<(String, String)>,
}

impl Seen {
    fn header(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

struct App {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
    /// Bytes read from every connection, whatever they were.
    bytes: Arc<AtomicUsize>,
}

/// Reads one HTTP/1 message (head, then `content-length` bytes) from `s`.
async fn read_message(s: &mut TcpStream, pending: &mut Vec<u8>) -> Option<(String, Vec<u8>)> {
    loop {
        if let Some(p) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&pending[..p]).into_owned();
            let length = head
                .lines()
                .find_map(|l| {
                    let (n, v) = l.split_once(':')?;
                    n.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if pending.len() >= p + 4 + length {
                let body = pending[p + 4..p + 4 + length].to_vec();
                pending.drain(..p + 4 + length);
                return Some((head, body));
            }
        }
        let mut buf = vec![0u8; 64 * 1024];
        match s.read(&mut buf).await {
            Ok(n) if n > 0 => pending.extend_from_slice(&buf[..n]),
            _ => return None,
        }
    }
}

fn seen_of(head: &str) -> Seen {
    let mut lines = head.lines();
    let line = lines.next().unwrap_or_default().to_string();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Seen {
        raw: head.to_string(),
        line,
        headers,
    }
}

/// An HTTP/1 app: answers `200` with `extra` response head lines.
async fn app_h1(extra: &'static str) -> App {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let bytes = Arc::new(AtomicUsize::new(0));
    let (log, count) = (seen.clone(), bytes.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            let (log, count) = (log.clone(), count.clone());
            tokio::spawn(async move {
                let mut pending = Vec::new();
                loop {
                    let Some((head, _)) = read_message(&mut s, &mut pending).await else {
                        return;
                    };
                    count.fetch_add(head.len() + 4, Ordering::SeqCst);
                    log.lock().unwrap().push(seen_of(&head));
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\n{extra}content-length: 2\r\n\r\nok"
                    );
                    if s.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    App { addr, seen, bytes }
}

/// A stream that counts the bytes read from it.
struct Counting {
    inner: TcpStream,
    bytes: Arc<AtomicUsize>,
}

impl tokio::io::AsyncRead for Counting {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let polled = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        self.bytes
            .fetch_add(buf.filled().len() - before, Ordering::SeqCst);
        polled
    }
}

impl tokio::io::AsyncWrite for Counting {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// An h2c app: answers `200` with the `extra` headers.
async fn app_h2(extra: &'static [(&'static str, &'static str)]) -> App {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let bytes = Arc::new(AtomicUsize::new(0));
    let count = bytes.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = listener.accept().await else {
                return;
            };
            let log = log.clone();
            let s = Counting {
                inner: s,
                bytes: count.clone(),
            };
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let log = log.clone();
                    async move {
                        let headers = req
                            .headers()
                            .iter()
                            .map(|(n, v)| (n.as_str().to_string(), v.to_str().unwrap().into()))
                            .collect();
                        log.lock().unwrap().push(Seen {
                            raw: String::new(),
                            line: format!("{} {}", req.method(), req.uri().path()),
                            headers,
                        });
                        let mut response = Response::builder().status(200);
                        for (n, v) in extra {
                            response = response.header(*n, *v);
                        }
                        Ok::<_, Infallible>(response.body(Full::new(Bytes::from("ok"))).unwrap())
                    }
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(s), service)
                    .await;
            });
        }
    });
    App { addr, seen, bytes }
}

// --- the sidecar ------------------------------------------------------------------------

struct Rig {
    addr: SocketAddr,
    metrics: Arc<Metrics>,
    mode: ModeState,
    discovery: Discovery,
    marker: Marker,
    logs: Logs,
}

async fn rig(app: &App, mode: Mode, root: Option<&Root>) -> Rig {
    rig_with(app, mode, root, true, None).await
}

/// `enabled`: the pod has `MIMIC_LOAD_ENABLED`; `stall`: the detection stall.
async fn rig_with(
    app: &App,
    mode: Mode,
    root: Option<&Root>,
    enabled: bool,
    stall: Option<Duration>,
) -> Rig {
    rig_meshed(app, mode, root, enabled, stall, None).await
}

/// Like [`rig_with`], with the mesh `state` on (RTY-18): the inbound side strips `x-mimic-*`.
async fn rig_meshed(
    app: &App,
    mode: Mode,
    root: Option<&Root>,
    enabled: bool,
    stall: Option<Duration>,
    mesh: Option<&mimic_sidecar::mesh::MeshState>,
) -> Rig {
    let logs = capture_logs();
    let mut metrics = Metrics::new("sidecar", "test");
    let mode = ModeState::start(
        &ModeConfig {
            mode,
            ..ModeConfig::default()
        },
        &mut metrics,
    )
    .await;
    let discovery = Discovery::start(&DiscoveryConfig::default(), Some(POD.into())).unwrap();
    discovery.register(&mut metrics);
    let marker = Marker::new(
        LoadConfig {
            namespace: NAMESPACE.into(),
            deployment: DEPLOYMENT.into(),
            pod: POD.into(),
            root_der: root.map(|r| r.der.clone()),
        },
        mode.clone(),
        &mut metrics,
    );
    let tunnel = TunnelMetrics::register(&mut metrics);
    let proxy = ProxyMetrics::register(&mut metrics, 50);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let dst = app.addr;
    let original: OriginalDst = Arc::new(move |_| Ok(dst));
    let mut shared = Shared::new(vec![addr], tunnel, original)
        .with_proxy_metrics(proxy)
        .with_discovery(discovery.tap());
    if enabled {
        shared = shared.with_load(marker.clone());
    }
    if let Some(mesh) = mesh {
        mesh.register(&mut metrics);
        shared = shared.with_mesh(mesh.clone());
    }
    if let Some(stall) = stall {
        shared = shared.with_detect_stall(stall);
    }
    let shared = Arc::new(shared);
    spawn_listener(listener, Direction::Inbound, shared);
    Rig {
        addr,
        metrics: Arc::new(metrics),
        mode,
        discovery,
        marker,
        logs,
    }
}

impl Rig {
    async fn switch(&self, mode: Mode) {
        self.mode
            .observe(Announced {
                mode: Ok(mode),
                factor: None,
                tcp: None,
                matching: None,
                match_headers: None,
                discovery_until: None,
            })
            .await;
    }

    /// The value of the series that starts with `series`, 0 when there is none.
    fn counter(&self, series: &str) -> u64 {
        self.metrics
            .encode()
            .lines()
            .find(|l| l.starts_with(series))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    fn load_counter(&self, result: &str) -> u64 {
        self.counter(&format!("mimic_load_inbound_total{{result=\"{result}\"}}"))
    }
}

// --- HTTP/1 client ----------------------------------------------------------------------

struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

async fn read_answer(c: &mut TcpStream, pending: &mut Vec<u8>) -> Answer {
    let (head, body) = tokio::time::timeout(TIMEOUT, read_message(c, pending))
        .await
        .expect("answered in time")
        .expect("a response");
    let seen = seen_of(&head);
    Answer {
        status: seen.line.split(' ').nth(1).unwrap().parse().unwrap(),
        headers: seen.headers,
        body,
    }
}

fn get(ticket: Option<&str>) -> Vec<u8> {
    let marker = ticket
        .map(|t| format!("mimic-load-run: {t}\r\n"))
        .unwrap_or_default();
    format!("GET /pay HTTP/1.1\r\nHost: app.test:8080\r\n{marker}\r\n").into_bytes()
}

/// One request on a new connection.
async fn call(addr: SocketAddr, request: &[u8]) -> Answer {
    let mut c = TcpStream::connect(addr).await.unwrap();
    c.write_all(request).await.unwrap();
    read_answer(&mut c, &mut Vec::new()).await
}

// --- the h2c client ---------------------------------------------------------------------

async fn h2c(addr: SocketAddr) -> SendRequest<Full<Bytes>> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tcp))
            .await
            .unwrap();
    tokio::spawn(conn);
    send
}

async fn h2_call(sender: &mut SendRequest<Full<Bytes>>, ticket: Option<&str>) -> Answer {
    let mut request = Request::builder().uri("http://app.test:8080/pay");
    if let Some(ticket) = ticket {
        request = request.header("mimic-load-run", ticket);
    }
    let response = tokio::time::timeout(
        TIMEOUT,
        sender.send_request(request.body(Full::new(Bytes::new())).unwrap()),
    )
    .await
    .expect("answered in time")
    .unwrap();
    let (parts, body) = response.into_parts();
    let body = tokio::time::timeout(TIMEOUT, body.collect())
        .await
        .expect("body in time")
        .unwrap()
        .to_bytes();
    Answer {
        status: parts.status.as_u16(),
        headers: parts
            .headers
            .iter()
            .map(|(n, v)| (n.as_str().to_string(), v.to_str().unwrap().into()))
            .collect(),
        body: body.to_vec(),
    }
}

// --- LDT-11: forwarded ------------------------------------------------------------------

/// What a forwarded load request leaves behind, on both protocols.
async fn assert_forwarded(rig: &Rig, app: &App, answer: &Answer, protocol: &str) {
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, b"ok");
    assert_eq!(
        answer.header("x-mimic-load"),
        vec!["ok"],
        "exactly one marker: {:?}",
        answer.headers
    );
    let seen = app.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].header("mimic-load-run").is_empty(),
        "the app got the ticket: {:?}",
        seen[0]
    );
    counted(
        &rig.metrics,
        "mimic_load_inbound_total{result=\"forwarded\"} 1",
    )
    .await;
    counted(
        &rig.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"load\"} 1",
    )
    .await;
    assert_eq!(
        rig.counter(&format!(
            "mimic_http_requests_total{{direction=\"inbound\",protocol=\"{protocol}\",authority=\"app.test:8080\",status_class=\"2xx\"}}"
        )),
        1,
        "{}",
        rig.metrics.encode()
    );
    let access = rig.logs.access_exactly(1).await;
    assert_eq!(access[0]["load_run"], UID, "{access:?}");
    assert_eq!(access[0]["direction"], "inbound");
    // Not recorded: nothing reaches the report, whatever the recorder does with its queue.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(rig.discovery.report().endpoints().is_empty());
    assert_eq!(
        rig.counter("mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"}"),
        0
    );
}

#[tokio::test]
async fn ldt_11_http1_in_mock_a_valid_ticket_reaches_the_app_without_the_header() {
    let root = root("deployment root");
    let app = app_h1("").await;
    let rig = rig(&app, Mode::Mock, Some(&root)).await;
    let answer = call(rig.addr, &get(Some(&valid(&root)))).await;
    assert_forwarded(&rig, &app, &answer, "http1").await;
    let seen = app.seen.lock().unwrap().clone();
    assert_eq!(seen[0].line, "GET /pay HTTP/1.1");
    assert_eq!(seen[0].header("host"), vec!["app.test:8080"]);
}

#[tokio::test]
async fn ldt_11_http1_the_marker_of_the_app_is_replaced_by_one_ok() {
    let root = root("deployment root");
    // Both spellings, and a refusal text: none of them reaches the client.
    let app =
        app_h1("x-mimic-load: refused; reason=mode\r\nX-Mimic-Load: ok\r\nx-mimic-load: ok\r\n")
            .await;
    let rig = rig(&app, Mode::Mock, Some(&root)).await;
    let answer = call(rig.addr, &get(Some(&valid(&root)))).await;
    assert_forwarded(&rig, &app, &answer, "http1").await;
}

#[tokio::test]
async fn ldt_11_h2c_in_mock_a_valid_ticket_reaches_the_app_without_the_header() {
    let root = root("deployment root");
    let app = app_h2(&[]).await;
    let rig = rig(&app, Mode::Mock, Some(&root)).await;
    let mut sender = h2c(rig.addr).await;
    let answer = h2_call(&mut sender, Some(&valid(&root))).await;
    assert_forwarded(&rig, &app, &answer, "h2").await;
}

#[tokio::test]
async fn ldt_11_h2c_the_marker_of_the_app_is_replaced_by_one_ok() {
    let root = root("deployment root");
    let app = app_h2(&[
        ("x-mimic-load", "refused; reason=mode"),
        ("x-mimic-load", "ok"),
    ])
    .await;
    let rig = rig(&app, Mode::Mock, Some(&root)).await;
    let mut sender = h2c(rig.addr).await;
    let answer = h2_call(&mut sender, Some(&valid(&root))).await;
    assert_forwarded(&rig, &app, &answer, "h2").await;
}

/// A load request's answer under a meshed inbound side (RTY-18): one `x-mimic-load: ok` and
/// none of the app's other `x-mimic-*` fields.
fn meshed() -> mimic_sidecar::mesh::MeshState {
    mimic_sidecar::mesh::MeshState::new(&mimic_sidecar::mesh::MeshConfig {
        enabled: true,
        ..mimic_sidecar::mesh::MeshConfig::default()
    })
}

#[tokio::test]
async fn rty_18_http1_a_load_answer_has_one_ok_and_none_of_the_app_mimic_fields() {
    // Every test that drives the sidecar captures: see `capture_logs`.
    let _logs = common::capture_logs();
    let root = root("deployment root");
    let app = app_h1(
        "x-mimic-load: refused; reason=mode\r\nX-Mimic-Error: overloaded\r\nx-mimic-endpoint: 10.0.0.9:80\r\nX-Keep: 1\r\n",
    )
    .await;
    let state = meshed();
    let rig = rig_meshed(&app, Mode::Mock, Some(&root), true, None, Some(&state)).await;
    let answer = call(rig.addr, &get(Some(&valid(&root)))).await;
    assert_forwarded(&rig, &app, &answer, "http1").await;
    let mimic: Vec<&str> = answer
        .headers
        .iter()
        .map(|(n, _)| n.as_str())
        .filter(|n| n.starts_with("x-mimic-"))
        .collect();
    assert_eq!(mimic, vec!["x-mimic-load"], "only the sidecar's field");
    assert_eq!(answer.header("x-keep"), vec!["1"]);
    assert_eq!(rig.counter("mimic_mesh_stripped_headers_total"), 3);
}

#[tokio::test]
async fn rty_18_h2c_a_load_answer_has_one_ok_and_none_of_the_app_mimic_fields() {
    // Every test that drives the sidecar captures: see `capture_logs`.
    let _logs = common::capture_logs();
    let root = root("deployment root");
    let app = app_h2(&[
        ("x-mimic-load", "refused; reason=mode"),
        ("x-mimic-error", "overloaded"),
        ("x-keep", "1"),
    ])
    .await;
    let state = meshed();
    let rig = rig_meshed(&app, Mode::Mock, Some(&root), true, None, Some(&state)).await;
    let mut sender = h2c(rig.addr).await;
    let answer = h2_call(&mut sender, Some(&valid(&root))).await;
    assert_forwarded(&rig, &app, &answer, "h2").await;
    let mimic: Vec<&str> = answer
        .headers
        .iter()
        .map(|(n, _)| n.as_str())
        .filter(|n| n.starts_with("x-mimic-"))
        .collect();
    assert_eq!(mimic, vec!["x-mimic-load"], "only the sidecar's field");
    assert_eq!(answer.header("x-keep"), vec!["1"]);
    assert_eq!(rig.counter("mimic_mesh_stripped_headers_total"), 2);
}

// --- LDT-11 / LDT-20: refused -----------------------------------------------------------

struct Case {
    name: &'static str,
    mode: Mode,
    ticket: String,
    /// Absent: the sidecar has no `MIMIC_TLS_CA`.
    root: bool,
    reason: &'static str,
}

fn cases(good: &Root) -> Vec<Case> {
    let other = root("another deployment root");
    let mode_ticket = valid(good);
    let case = |name, mode, ticket: String, root, reason| Case {
        name,
        mode,
        ticket,
        root,
        reason,
    };
    // The payload of a valid ticket changed to another uid, under the old signature.
    let tampered = {
        let original = valid(good);
        let signature = original.rsplit('.').next().unwrap().to_string();
        let changed = payload(NAMESPACE, DEPLOYMENT, "another-uid", now() + 600);
        format!("v1.{}.{signature}", URL_SAFE_NO_PAD.encode(changed.bytes()))
    };
    let mut flipped = valid(good).into_bytes();
    let last = flipped.len() - 2;
    flipped[last] = if flipped[last] == b'A' { b'B' } else { b'A' };
    vec![
        case("discovery", Mode::Discovery, mode_ticket, true, "mode"),
        case(
            "another deployment",
            Mode::Discovery,
            sign(good, &payload(NAMESPACE, "ledger", UID, now() + 600)),
            true,
            "workload",
        ),
        case(
            "another namespace",
            Mode::Mock,
            sign(good, &payload("other", DEPLOYMENT, UID, now() + 600)),
            true,
            "workload",
        ),
        case("changed payload", Mode::Discovery, tampered, true, "ticket"),
        case(
            "changed signature",
            Mode::Mock,
            String::from_utf8(flipped).unwrap(),
            true,
            "ticket",
        ),
        case("another root", Mode::Mock, valid(&other), true, "ticket"),
        case(
            "expired",
            Mode::Mock,
            sign(good, &payload(NAMESPACE, DEPLOYMENT, UID, now() - 10)),
            true,
            "ticket",
        ),
        case(
            "malformed",
            Mode::Discovery,
            "not-a-ticket".into(),
            true,
            "ticket",
        ),
        case(
            "no prefix",
            Mode::Mock,
            valid(good).strip_prefix("v1.").unwrap().into(),
            true,
            "ticket",
        ),
        case("no MIMIC_TLS_CA", Mode::Mock, valid(good), false, "ticket"),
    ]
}

fn assert_refused(answer: &Answer, reason: &str, name: &str) {
    assert_eq!(answer.status, 599, "{name}");
    assert_eq!(
        answer.header("x-mimic-load"),
        vec![format!("refused; reason={reason}")],
        "{name}"
    );
    assert_eq!(answer.header("content-length"), vec!["0"], "{name}");
    assert!(answer.body.is_empty(), "{name}");
}

#[tokio::test]
async fn ldt_11_http1_refusals_answer_599_and_the_app_receives_no_byte() {
    let good = root("deployment root");
    for case in cases(&good) {
        let app = app_h1("").await;
        let rig = rig(&app, case.mode, case.root.then_some(&good)).await;
        let answer = call(rig.addr, &get(Some(&case.ticket))).await;
        assert_refused(&answer, case.reason, case.name);
        assert_eq!(app.bytes.load(Ordering::SeqCst), 0, "{}", case.name);
        assert!(app.seen.lock().unwrap().is_empty(), "{}", case.name);
        counted(
            &rig.metrics,
            &format!(
                "mimic_load_inbound_total{{result=\"refused_{}\"}} 1",
                case.reason
            ),
        )
        .await;
        assert_eq!(rig.load_counter("forwarded"), 0, "{}", case.name);
        assert!(rig.discovery.report().endpoints().is_empty());
    }
}

#[tokio::test]
async fn ldt_11_h2c_refusals_answer_599_and_the_app_receives_no_byte() {
    let good = root("deployment root");
    for case in cases(&good) {
        let app = app_h2(&[]).await;
        let rig = rig(&app, case.mode, case.root.then_some(&good)).await;
        let mut sender = h2c(rig.addr).await;
        let answer = h2_call(&mut sender, Some(&case.ticket)).await;
        assert_refused(&answer, case.reason, case.name);
        assert!(app.seen.lock().unwrap().is_empty(), "{}", case.name);
        assert_eq!(app.bytes.load(Ordering::SeqCst), 0, "{}", case.name);
        counted(
            &rig.metrics,
            &format!(
                "mimic_load_inbound_total{{result=\"refused_{}\"}} 1",
                case.reason
            ),
        )
        .await;
    }
}

#[tokio::test]
async fn ldt_11_a_pull_to_discovery_refuses_the_next_request_on_the_same_connection() {
    let root = root("deployment root");
    let app = app_h1("").await;
    let rig = rig(&app, Mode::Mock, Some(&root)).await;
    let ticket = valid(&root);
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    let mut pending = Vec::new();
    c.write_all(&get(Some(&ticket))).await.unwrap();
    let first = read_answer(&mut c, &mut pending).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.header("x-mimic-load"), vec!["ok"]);
    rig.switch(Mode::Discovery).await;
    c.write_all(&get(Some(&ticket))).await.unwrap();
    let second = read_answer(&mut c, &mut pending).await;
    assert_refused(&second, "mode", "after the pull");
    assert_eq!(app.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn ldt_11_a_marked_request_after_plain_ones_on_a_connection_is_checked_too() {
    let root = root("deployment root");
    let app = app_h1("").await;
    let rig = rig(&app, Mode::Discovery, Some(&root)).await;
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    let mut pending = Vec::new();
    c.write_all(&get(None)).await.unwrap();
    let plain = read_answer(&mut c, &mut pending).await;
    assert_eq!(plain.status, 200);
    assert!(plain.header("x-mimic-load").is_empty());
    c.write_all(&get(Some(&valid(&root)))).await.unwrap();
    let marked = read_answer(&mut c, &mut pending).await;
    assert_refused(&marked, "mode", "marked after a plain request");
    assert_eq!(marked.header("connection"), vec!["close"]);
    // The refused connection is closed once answered.
    let mut rest = Vec::new();
    tokio::time::timeout(TIMEOUT, c.read_to_end(&mut rest))
        .await
        .expect("closed in time")
        .ok();
    assert!(rest.is_empty());
    assert_eq!(app.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn ldt_11_a_request_head_in_pieces_is_judged_whole() {
    let root = root("deployment root");
    let app = app_h1("").await;
    let rig = rig(&app, Mode::Discovery, Some(&root)).await;
    let request = get(Some(&valid(&root)));
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    let (a, b) = request.split_at(request.len() / 2);
    c.write_all(a).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Nothing of an unfinished head reaches the app.
    assert_eq!(app.bytes.load(Ordering::SeqCst), 0);
    c.write_all(b).await.unwrap();
    let answer = read_answer(&mut c, &mut Vec::new()).await;
    assert_refused(&answer, "mode", "split head");
    assert!(app.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ldt_11_requests_without_the_header_behave_as_before() {
    let root = root("deployment root");
    let app = app_h1("").await;
    let rig = rig(&app, Mode::Discovery, Some(&root)).await;
    let request =
        b"GET /pay?x=1 HTTP/1.1\r\nHost: app.test:8080\r\nX-Mimic-Load-Other: 1\r\nAccept: */*\r\n\r\n";
    let answer = call(rig.addr, request).await;
    assert_eq!(answer.status, 200);
    assert!(answer.header("x-mimic-load").is_empty());
    let seen = app.seen.lock().unwrap().clone();
    assert_eq!(seen[0].header("x-mimic-load-other"), vec!["1"]);
    assert_eq!(rig.load_counter("forwarded"), 0);
    assert_eq!(rig.load_counter("refused_mode"), 0);
    // The exchange is discovered as ever.
    counted(
        &rig.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"} 1",
    )
    .await;
    let h2 = app_h2(&[]).await;
    let rig = self::rig(&h2, Mode::Discovery, Some(&root)).await;
    let mut sender = h2c(rig.addr).await;
    let answer = h2_call(&mut sender, None).await;
    assert_eq!(answer.status, 200);
    assert!(answer.header("x-mimic-load").is_empty());
}

#[tokio::test]
async fn ldt_11_one_warning_per_reason_per_mode_period() {
    let root = root("deployment root");
    let app = app_h1("").await;
    let rig = rig(&app, Mode::Discovery, Some(&root)).await;
    let warnings = |reason: &str| {
        rig.logs
            .text()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["message"] == "load request refused" && v["reason"] == reason)
            .inspect(|v| assert_eq!(v["level"], "WARN"))
            .count()
    };
    for _ in 0..3 {
        call(rig.addr, &get(Some("garbage"))).await;
        call(rig.addr, &get(Some(&valid(&root)))).await;
    }
    rig.logs.settled().await;
    assert_eq!(warnings("ticket"), 1);
    assert_eq!(warnings("mode"), 1);
    // A new period: the mode changed.
    rig.switch(Mode::Mock).await;
    rig.switch(Mode::Discovery).await;
    call(rig.addr, &get(Some("garbage"))).await;
    rig.logs.settled().await;
    assert_eq!(warnings("ticket"), 2);
    assert_eq!(warnings("mode"), 1);
}

// --- LDT-11: the probe ------------------------------------------------------------------

async fn probe(rig: &Rig, method: &str) -> (StatusCode, Vec<u8>) {
    let response = rig
        .marker
        .router()
        .oneshot(
            AxumRequest::builder()
                .method(method)
                .uri("/load")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

#[tokio::test]
async fn ldt_11_get_load_answers_the_identity_and_the_mode() {
    let app = app_h1("").await;
    let rig = rig(&app, Mode::Mock, None).await;
    let (status, body) = probe(&rig, "GET").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        String::from_utf8(body).unwrap(),
        format!(
            r#"{{"deployment":"{DEPLOYMENT}","mode":"mock","namespace":"{NAMESPACE}","pod":"{POD}"}}"#
        )
    );
    rig.switch(Mode::Discovery).await;
    let (_, body) = probe(&rig, "GET").await;
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["mode"], "discovery");
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let (status, _) = probe(&rig, method).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
    }
}

// --- LDT-11: the head is relayed in place -----------------------------------------------

/// An app that records the raw heads it receives, answers `101` to a request with `Upgrade`
/// and then echoes, and answers `200` to any other.
async fn app_upgrade() -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let raw = Arc::new(Mutex::new(Vec::new()));
    let log = raw.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            let log = log.clone();
            tokio::spawn(async move {
                let mut pending = Vec::new();
                while let Some((head, _)) = read_message(&mut s, &mut pending).await {
                    log.lock().unwrap().extend_from_slice(head.as_bytes());
                    if head.to_ascii_lowercase().contains("upgrade: websocket") {
                        let reply = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
                        if s.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                        let mut buf = [0u8; 64];
                        while let Ok(n) = s.read(&mut buf).await {
                            if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                        return;
                    }
                    let reply = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                    if s.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (addr, raw)
}

const UPGRADE: &[u8] =
    b"GET /ws HTTP/1.1\r\nHost: app.test:8080\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n";

async fn upgrades(c: &mut TcpStream, pending: &mut Vec<u8>) {
    c.write_all(UPGRADE).await.unwrap();
    let answer = read_answer(c, pending).await;
    assert_eq!(answer.status, 101);
    c.write_all(b"ping").await.unwrap();
    let mut echo = [0u8; 4];
    tokio::time::timeout(TIMEOUT, c.read_exact(&mut echo))
        .await
        .expect("echoed in time")
        .unwrap();
    assert_eq!(&echo, b"ping");
}

/// An `App` view of an app at `addr`, for the rig.
fn app_at(addr: SocketAddr) -> App {
    App {
        addr,
        seen: Arc::default(),
        bytes: Arc::default(),
    }
}

#[tokio::test]
async fn ldt_11_an_unmarked_upgrade_before_any_marked_request_still_upgrades() {
    let root = root("deployment root");
    let (addr, _) = app_upgrade().await;
    let rig = rig(&app_at(addr), Mode::Mock, Some(&root)).await;
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    upgrades(&mut c, &mut Vec::new()).await;
}

#[tokio::test]
async fn ldt_11_a_marked_request_followed_by_an_upgrade_on_the_same_connection() {
    let root = root("deployment root");
    let (addr, raw) = app_upgrade().await;
    let rig = rig(&app_at(addr), Mode::Mock, Some(&root)).await;
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    let mut pending = Vec::new();
    c.write_all(&get(Some(&valid(&root)))).await.unwrap();
    let first = read_answer(&mut c, &mut pending).await;
    assert_eq!(first.header("x-mimic-load"), vec!["ok"]);
    upgrades(&mut c, &mut pending).await;
    let raw = String::from_utf8(raw.lock().unwrap().clone()).unwrap();
    assert!(!raw.contains("mimic-load-run"), "{raw}");
}

#[tokio::test]
async fn ldt_11_the_head_is_rewritten_in_place_and_the_rest_is_untouched() {
    let root = root("deployment root");
    let app = app_h1("X-Answer-Case: Kept\r\nx-mimic-load: refused; reason=mode\r\n").await;
    let rig = rig(&app, Mode::Mock, Some(&root)).await;
    let request = format!(
        "GET /pay?q=1 HTTP/1.1\r\nHost: app.test:8080\r\nX-Custom-Case: A\r\nMimic-Load-Run: {}\r\nAccept: */*\r\nX-Dup: 1\r\nX-Dup: 2\r\n\r\n",
        valid(&root)
    );
    let answer = call(rig.addr, request.as_bytes()).await;
    assert_eq!(answer.header("x-mimic-load"), vec!["ok"]);
    assert_eq!(answer.header("x-answer-case"), vec!["Kept"]);
    let seen = app.seen.lock().unwrap().clone();
    assert_eq!(
        seen[0].raw,
        "GET /pay?q=1 HTTP/1.1\r\nHost: app.test:8080\r\nX-Custom-Case: A\r\nAccept: */*\r\nX-Dup: 1\r\nX-Dup: 2"
    );
}

#[tokio::test]
async fn ldt_11_a_marked_post_keeps_its_body() {
    let root = root("deployment root");
    let app = app_h1("").await;
    let rig = rig(&app, Mode::Mock, Some(&root)).await;
    let request = format!(
        "POST /pay HTTP/1.1\r\nHost: a\r\nmimic-load-run: {}\r\nContent-Length: 5\r\n\r\nhello",
        valid(&root)
    );
    let answer = call(rig.addr, request.as_bytes()).await;
    assert_eq!(answer.status, 200);
    assert_eq!(app.seen.lock().unwrap().len(), 1);
}

/// An app that records every byte of a connection and never answers.
async fn raw_app() -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let raw = Arc::new(Mutex::new(Vec::new()));
    let log = raw.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 {
                        return;
                    }
                    log.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
        }
    });
    (addr, raw)
}

async fn received(raw: &Arc<Mutex<Vec<u8>>>, want: usize) -> Vec<u8> {
    for _ in 0..500 {
        if raw.lock().unwrap().len() >= want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    raw.lock().unwrap().clone()
}

#[tokio::test]
async fn ldt_11_a_head_of_64_kib_without_its_end_reaches_the_app_unchanged() {
    let root = root("deployment root");
    let (addr, raw) = raw_app().await;
    let rig = rig(&app_at(addr), Mode::Discovery, Some(&root)).await;
    let mut head = format!(
        "GET /pay HTTP/1.1\r\nHost: a\r\nmimic-load-run: {}\r\n",
        valid(&root)
    );
    for n in 0..20 {
        head.push_str(&format!("x-pad-{n}: {}\r\n", "a".repeat(4000)));
    }
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    c.write_all(head.as_bytes()).await.unwrap();
    let got = received(&raw, head.len()).await;
    assert_eq!(got, head.as_bytes());
    assert_eq!(rig.load_counter("refused_mode"), 0);
}

#[tokio::test]
async fn ldt_11_a_head_that_never_completes_is_released_after_the_stall() {
    let root = root("deployment root");
    let (addr, raw) = raw_app().await;
    let rig = rig_with(
        &app_at(addr),
        Mode::Discovery,
        Some(&root),
        true,
        Some(Duration::from_millis(300)),
    )
    .await;
    let partial = format!(
        "GET /pay HTTP/1.1\r\nHost: a\r\nmimic-load-run: {}\r\nx-half: 1",
        valid(&root)
    );
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    c.write_all(partial.as_bytes()).await.unwrap();
    let got = received(&raw, partial.len()).await;
    assert_eq!(got, partial.as_bytes());
    drop(c);
}

#[tokio::test]
async fn ldt_11_a_client_closing_mid_head_sees_its_bytes_forwarded() {
    let root = root("deployment root");
    let (addr, raw) = raw_app().await;
    let rig = rig(&app_at(addr), Mode::Discovery, Some(&root)).await;
    let partial = format!(
        "GET /pay HTTP/1.1\r\nHost: a\r\nmimic-load-run: {}\r\nx-half: 1",
        valid(&root)
    );
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    c.write_all(partial.as_bytes()).await.unwrap();
    c.shutdown().await.unwrap();
    let got = received(&raw, partial.len()).await;
    assert_eq!(got, partial.as_bytes());
}

#[tokio::test]
async fn ldt_11_a_header_name_with_a_space_before_the_colon_is_no_marker() {
    let root = root("deployment root");
    let (addr, raw) = raw_app().await;
    let rig = rig(&app_at(addr), Mode::Discovery, Some(&root)).await;
    let request = format!(
        "GET /pay HTTP/1.1\r\nHost: a\r\nmimic-load-run : {}\r\n\r\n",
        valid(&root)
    );
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    c.write_all(request.as_bytes()).await.unwrap();
    let got = received(&raw, request.len()).await;
    assert_eq!(got, request.as_bytes());
    assert_eq!(rig.load_counter("refused_mode"), 0);
}

#[tokio::test]
async fn ldt_11_without_load_enabled_the_header_is_an_ordinary_one() {
    let root = root("deployment root");
    let app = app_h1("").await;
    let rig = rig_with(&app, Mode::Discovery, Some(&root), false, None).await;
    let ticket = valid(&root);
    let answer = call(rig.addr, &get(Some(&ticket))).await;
    assert_eq!(answer.status, 200);
    assert!(answer.header("x-mimic-load").is_empty());
    let seen = app.seen.lock().unwrap().clone();
    assert_eq!(seen[0].header("mimic-load-run"), vec![ticket.as_str()]);
}

#[tokio::test]
async fn ldt_11_without_load_enabled_a_partial_head_is_forwarded_at_once() {
    let root = root("deployment root");
    let (addr, raw) = raw_app().await;
    let rig = rig_with(&app_at(addr), Mode::Discovery, Some(&root), false, None).await;
    let partial = b"GET /a HTTP/1.1\r\nHost: a\r\nx-half: 1";
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    c.write_all(partial).await.unwrap();
    assert_eq!(received(&raw, partial.len()).await, partial);
}

// --- ADM-26: the marker before the admission --------------------------------------------

/// A plain `GET path` on a new connection to `rig`.
async fn plain(addr: SocketAddr, path: &str) -> (TcpStream, std::time::Instant) {
    let mut c = TcpStream::connect(addr).await.unwrap();
    let written = std::time::Instant::now();
    c.write_all(format!("GET {path} HTTP/1.1\r\nHost: app.test:8080\r\n\r\n").as_bytes())
        .await
        .unwrap();
    (c, written)
}

fn assert_admission_refused(answer: &Answer, error: &str, name: &str) {
    assert_eq!(answer.status, 503, "{name}");
    assert_eq!(answer.header("x-mimic-error"), vec![error], "{name}");
    assert_eq!(
        answer.header("x-mimic-origin"),
        vec!["inbound; pod=p"],
        "{name}"
    );
    assert_eq!(answer.header("x-mimic-endpoint").len(), 1, "{name}");
    assert_eq!(answer.header("content-length"), vec!["0"], "{name}");
    assert!(answer.header("x-mimic-load").is_empty(), "{name}");
}

#[tokio::test]
async fn adm_26_http1_the_marker_is_checked_before_admission() {
    let root = root("deployment root");
    let app = common::admission::App::http1(1000).await;
    let state = common::mesh_pods::meshed(Some("p"), |_| {});
    state.hold(common::admission::contract(1, 1000), "\"1-a\"");
    let rig = rig_meshed(
        &app_at(app.addr),
        Mode::Mock,
        Some(&root),
        true,
        None,
        Some(&state),
    )
    .await;
    let (mut held, _) = plain(rig.addr, "/slow").await;
    common::until("the app holds /slow", || app.counts.in_flight() == 1).await;

    // (1) A refused ticket takes no place: the plain request after it is queued.
    let mut x = TcpStream::connect(rig.addr).await.unwrap();
    x.write_all(&get(Some("not-a-ticket"))).await.unwrap();
    let (mut y, written) = plain(rig.addr, "/r2").await;
    assert_refused(
        &read_answer(&mut x, &mut Vec::new()).await,
        "ticket",
        "invalid",
    );
    let answer = read_answer(&mut y, &mut Vec::new()).await;
    assert_admission_refused(&answer, "queue-timeout", "plain");
    assert!(written.elapsed() >= Duration::from_millis(150));
    // A refused `GET` keeps its connection (ADM-20): no `connection` field.
    assert!(answer.header("connection").is_empty(), "plain");

    // (2) A valid ticket is queued and refused like any request.
    let mut z = TcpStream::connect(rig.addr).await.unwrap();
    z.write_all(&get(Some(&valid(&root)))).await.unwrap();
    let answer = read_answer(&mut z, &mut Vec::new()).await;
    assert_admission_refused(&answer, "queue-timeout", "valid ticket");
    assert!(answer.header("connection").is_empty(), "valid ticket");
    assert!(!app.got("/pay"), "{}", app.raw_text());

    // (3) With the slot free, a valid ticket is admitted and marked.
    let first = read_answer(&mut held, &mut Vec::new()).await;
    assert_eq!(first.status, 200);
    app.counts
        .delay_ms
        .store(0, std::sync::atomic::Ordering::SeqCst);
    let answer = call(rig.addr, &get(Some(&valid(&root)))).await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.header("x-mimic-load"), vec!["ok"]);
    assert!(
        app.got("/pay") && !app.got("mimic-load-run"),
        "{}",
        app.raw_text()
    );
}

#[tokio::test]
async fn adm_26_h2c_the_marker_is_checked_before_admission() {
    let root = root("deployment root");
    let app = common::admission::App::h2c(1000).await;
    let state = common::mesh_pods::meshed(Some("p"), |_| {});
    state.hold(common::admission::contract(1, 1000), "\"1-a\"");
    let rig = rig_meshed(
        &app_at(app.addr),
        Mode::Mock,
        Some(&root),
        true,
        None,
        Some(&state),
    )
    .await;
    let mut first = h2c(rig.addr).await;
    let held = tokio::spawn(async move { h2_call(&mut first, None).await.status });
    common::until("the app holds the first", || app.counts.in_flight() == 1).await;

    // (1) The refused ticket and a plain request at the same time, on two connections.
    let (mut x, mut y) = (h2c(rig.addr).await, h2c(rig.addr).await);
    let written = std::time::Instant::now();
    let (refused, queued) =
        tokio::join!(h2_call(&mut x, Some("not-a-ticket")), h2_call(&mut y, None));
    assert_refused(&refused, "ticket", "invalid");
    assert_admission_refused(&queued, "queue-timeout", "plain");
    assert!(written.elapsed() >= Duration::from_millis(150));

    // (2) A valid ticket is queued and refused like any request.
    let answer = h2_call(&mut y, Some(&valid(&root))).await;
    assert_admission_refused(&answer, "queue-timeout", "valid ticket");
    assert_eq!(app.counts.requests(), 1);

    // (3) With the slot free, a valid ticket is admitted and marked.
    assert_eq!(held.await.unwrap(), 200);
    app.counts
        .delay_ms
        .store(0, std::sync::atomic::Ordering::SeqCst);
    let answer = h2_call(&mut y, Some(&valid(&root))).await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.header("x-mimic-load"), vec!["ok"]);
}

// --- ADM-56: refused_admission ------------------------------------------------------------

const LOAD_RESULTS: [&str; 5] = [
    "forwarded",
    "refused_admission",
    "refused_mode",
    "refused_ticket",
    "refused_workload",
];

/// The ADM-26 set-up on `app`: contract 1/1000 held, a meshed inbound rig in mode `mock`.
async fn admission_rig(app: SocketAddr, root: &Root) -> (Rig, mimic_sidecar::mesh::MeshState) {
    let state = common::mesh_pods::meshed(Some("p"), |_| {});
    state.hold(common::admission::contract(1, 1000), "\"1-a\"");
    let rig = rig_meshed(
        &app_at(app),
        Mode::Mock,
        Some(root),
        true,
        None,
        Some(&state),
    )
    .await;
    (rig, state)
}

fn assert_load_counts(rig: &Rig, forwarded: u64, refused_admission: u64, step: &str) {
    assert_eq!(
        (
            rig.load_counter("forwarded"),
            rig.load_counter("refused_admission")
        ),
        (forwarded, refused_admission),
        "{step}"
    );
    for result in ["refused_mode", "refused_ticket", "refused_workload"] {
        assert_eq!(rig.load_counter(result), 0, "{step}: {result}");
    }
}

#[tokio::test]
async fn adm_56_http1_a_load_request_refused_by_admission_counts_refused_admission() {
    let root = root("deployment root");
    let app = common::admission::App::http1(1000).await;
    let (rig, _state) = admission_rig(app.addr, &root).await;
    // (0) Every series exists at 0 from the start.
    let scrape = rig.metrics.encode();
    for result in LOAD_RESULTS {
        let series = format!("mimic_load_inbound_total{{result=\"{result}\"}} 0");
        assert!(scrape.lines().any(|l| l == series), "{series}");
    }
    // (1) R1 holds the slot: forwarded once admitted, before the app answers.
    let mut a = TcpStream::connect(rig.addr).await.unwrap();
    a.write_all(&get(Some(&valid(&root)))).await.unwrap();
    common::until("the app holds R1", || app.counts.in_flight() == 1).await;
    assert_load_counts(&rig, 1, 0, "R1 admitted");
    // (2) R2 with a valid ticket is queued, then refused.
    let r2 = call(rig.addr, &get(Some(&valid(&root)))).await;
    assert_admission_refused(&r2, "queue-timeout", "R2");
    assert_load_counts(&rig, 1, 1, "R2 refused");
    // (3) A plain request refused by the contract is not a load request.
    let (mut r3, _) = plain(rig.addr, "/p").await;
    assert_admission_refused(
        &read_answer(&mut r3, &mut Vec::new()).await,
        "queue-timeout",
        "R3",
    );
    assert_load_counts(&rig, 1, 1, "R3 refused");
    // (4) R1's answer counts nothing more.
    let r1 = read_answer(&mut a, &mut Vec::new()).await;
    assert_eq!(r1.status, 200);
    assert_eq!(r1.header("x-mimic-load"), vec!["ok"]);
    assert_load_counts(&rig, 1, 1, "R1 answered");
    // (5) The access lines are unchanged.
    let access = rig.logs.access_exactly(3).await;
    let refused: Vec<&serde_json::Value> = access
        .iter()
        .filter(|e| e["path"] == "/pay" && e["status"] == 503)
        .collect();
    assert_eq!(refused.len(), 1, "{access:?}");
    assert_eq!(refused[0]["reason"], "queue-timeout", "{access:?}");
    assert!(
        !refused[0].as_object().unwrap().contains_key("load_run"),
        "{access:?}"
    );
    let admitted: Vec<&serde_json::Value> = access.iter().filter(|e| e["status"] == 200).collect();
    assert_eq!(admitted.len(), 1, "{access:?}");
    assert_eq!(admitted[0]["load_run"], UID, "{access:?}");
}

#[tokio::test]
async fn adm_56_h2c_a_load_stream_refused_by_admission_counts_refused_admission() {
    let root = root("deployment root");
    let app = common::admission::App::h2c(1000).await;
    let (rig, _state) = admission_rig(app.addr, &root).await;
    let ticket = valid(&root);
    // (1) The first load stream holds the slot.
    let mut first = h2c(rig.addr).await;
    let held = tokio::spawn({
        let ticket = ticket.clone();
        async move { h2_call(&mut first, Some(&ticket)).await }
    });
    common::until("the app holds the first", || app.counts.in_flight() == 1).await;
    assert_load_counts(&rig, 1, 0, "first admitted");
    // (2) A second load stream on another connection is refused.
    let mut other = h2c(rig.addr).await;
    let answer = h2_call(&mut other, Some(&ticket)).await;
    assert_admission_refused(&answer, "queue-timeout", "second");
    assert_load_counts(&rig, 1, 1, "second refused");
    // (3) A plain stream refused by the contract counts nothing.
    let answer = h2_call(&mut other, None).await;
    assert_admission_refused(&answer, "queue-timeout", "plain");
    assert_load_counts(&rig, 1, 1, "plain refused");
    // (4) The held stream answers.
    let held = held.await.unwrap();
    assert_eq!(held.status, 200);
    assert_eq!(held.header("x-mimic-load"), vec!["ok"]);
    assert_load_counts(&rig, 1, 1, "first answered");
}

/// An app that answers the first request with `blank` bytes of blank lines (`CRLF`) and then
/// keeps its connection open without a byte more.
async fn blank_app(blank: usize) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut s, _)) = listener.accept().await else {
            return;
        };
        let mut pending = Vec::new();
        if read_message(&mut s, &mut pending).await.is_none() {
            return;
        }
        if s.write_all(&b"\r\n".repeat(blank / 2)).await.is_err() {
            return;
        }
        // Open, silent: the read ends when the sidecar closes.
        let _ = s.read(&mut [0u8; 1]).await;
    });
    addr
}

#[tokio::test]
async fn adm_35_blank_lines_before_a_load_answer_are_not_held_past_64_kib() {
    let root = root("deployment root");
    let blank = 96 * 1024;
    let rig = rig(&app_at(blank_app(blank).await), Mode::Mock, Some(&root)).await;
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    c.write_all(&get(Some(&valid(&root)))).await.unwrap();
    // The answer holds no status line yet: the hold keeps at most 64 KiB of blank lines, and the
    // codec skips the ones it releases. Without the bound, nothing comes before the 30 s stall.
    let mut got = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while got.len() < 64 * 1024 {
        match tokio::time::timeout_at(deadline, c.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => got.extend_from_slice(&buf[..n]),
            other => panic!("{} bytes, then {other:?}", got.len()),
        }
    }
    assert!(got.len() <= blank);
    assert!(got.iter().all(|&b| b == b'\r' || b == b'\n'));
}

async fn streaming_app() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_srv = seen.clone();
    tokio::spawn(async move {
        let Ok((mut s, _)) = listener.accept().await else {
            return;
        };
        let mut pending = Vec::new();
        if read_message(&mut s, &mut pending).await.is_none() {
            return;
        }
        seen_srv.fetch_add(1, Ordering::SeqCst);
        let parts: [&[u8]; 3] = [
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n1\r\na\r\n",
            b"1\r\nb\r\n",
            b"1\r\nc\r\n0\r\n\r\n",
        ];
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            if s.write_all(part).await.is_err() {
                return;
            }
        }
        // Wait for sidecar close after the refused second request.
        let mut buf = [0u8; 64];
        while let Ok(n) = s.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
    });
    (addr, seen)
}

#[tokio::test]
async fn ldt_11_a_load_refusal_comes_after_the_whole_earlier_response() {
    let _logs = capture_logs();
    let root = root("deployment root");
    let (addr, seen) = streaming_app().await;
    let rig = rig(&app_at(addr), Mode::Discovery, Some(&root)).await;
    let mut c = TcpStream::connect(rig.addr).await.unwrap();
    let mut both = get(None);
    both.extend_from_slice(&get(Some(&valid(&root))));
    c.write_all(&both).await.unwrap();

    let mut got = Vec::new();
    tokio::time::timeout(TIMEOUT, c.read_to_end(&mut got))
        .await
        .expect("closed after refusal")
        .unwrap();
    let raw = String::from_utf8(got).expect("utf8 wire bytes");
    let streamed = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n1\r\na\r\n1\r\nb\r\n1\r\nc\r\n0\r\n\r\n";
    assert!(
        raw.starts_with(streamed),
        "earlier streamed body cut off before load refusal"
    );
    let tail = &raw[streamed.len()..];
    assert!(tail.starts_with("HTTP/1.1 599 "), "missing 599 refusal");
    assert!(tail.contains("x-mimic-load: refused; reason=mode\r\n"));
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn ldt_22_isolated_mock_run_sends_zero_requests_to_canary_db_and_mirror_including_mode_switch()
 {
    use mimic_core::discovery::redact::Redactor;
    use mimic_core::mock::TcpPolicy;
    use mimic_sidecar::egress::Snapshot;
    use mimic_sidecar::listener::Direction;
    use mimic_sidecar::mock::Mock;

    let _logs = capture_logs();
    let root = root("isolated root");

    // Canary raw TCP database listener: must see 0 accepted connections.
    let db_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db_addr = db_listener.local_addr().unwrap();
    let db_hits = Arc::new(AtomicUsize::new(0));
    let db_hits_srv = db_hits.clone();
    let db_task = tokio::spawn(async move {
        while let Ok((mut s, _)) = db_listener.accept().await {
            db_hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = s.shutdown().await;
        }
    });

    // Canary HTTP mirror/backend listener: must see 0 accepted connections.
    let mirror_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mirror_addr = mirror_listener.local_addr().unwrap();
    let mirror_hits = Arc::new(AtomicUsize::new(0));
    let mirror_hits_srv = mirror_hits.clone();
    let mirror_task = tokio::spawn(async move {
        while let Ok((mut s, _)) = mirror_listener.accept().await {
            mirror_hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            let _ = s.shutdown().await;
        }
    });

    // Isolated sidecar in mock mode with TcpPolicy::Refuse and empty passthrough.
    let mut metrics = Metrics::new("sidecar", "test");
    let mode = ModeState::start(
        &ModeConfig {
            mode: Mode::Mock,
            tcp: TcpPolicy::Refuse,
            ..ModeConfig::default()
        },
        &mut metrics,
    )
    .await;
    let snapshot = Snapshot::new(mode.clone());
    let mock = Mock::new(snapshot, 100, Redactor::default());
    mock.register(&mut metrics);
    let marker = Marker::new(
        LoadConfig {
            namespace: NAMESPACE.into(),
            deployment: DEPLOYMENT.into(),
            pod: POD.into(),
            root_der: Some(root.der.clone()),
        },
        mode.clone(),
        &mut metrics,
    );
    let tunnel = TunnelMetrics::register(&mut metrics);
    let proxy = ProxyMetrics::register(&mut metrics, 50);

    // Outbound listener pointing at canary DB (raw TCP) and canary mirror (HTTP).
    let out_db_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let out_db_addr = out_db_listener.local_addr().unwrap();
    let db_shared = Arc::new(
        Shared::new(
            vec![out_db_addr],
            tunnel.clone(),
            Arc::new(move |_| Ok(db_addr)),
        )
        .with_proxy_metrics(proxy.clone())
        .with_mock(mock.clone())
        .with_load(marker.clone()),
    );
    spawn_listener(out_db_listener, Direction::Outbound, db_shared.clone());

    let out_http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let out_http_addr = out_http_listener.local_addr().unwrap();
    let http_shared = Arc::new(
        Shared::new(
            vec![out_http_addr],
            tunnel.clone(),
            Arc::new(move |_| Ok(mirror_addr)),
        )
        .with_proxy_metrics(proxy.clone())
        .with_mock(mock)
        .with_load(marker.clone()),
    );
    spawn_listener(out_http_listener, Direction::Outbound, http_shared.clone());

    // Separate inbound app listener so inbound TCP pre-connects are never confused with the canary mirror.
    let inbound_app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let inbound_app_addr = inbound_app_listener.local_addr().unwrap();
    let inbound_app_bytes = Arc::new(AtomicUsize::new(0));
    let inbound_app_bytes_srv = inbound_app_bytes.clone();
    let inbound_app_task = tokio::spawn(async move {
        while let Ok((mut s, _)) = inbound_app_listener.accept().await {
            let bytes = inbound_app_bytes_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                if let Ok(n) = s.read(&mut buf).await {
                    bytes.fetch_add(n, Ordering::SeqCst);
                }
            });
        }
    });
    let in_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let in_addr = in_listener.local_addr().unwrap();
    let in_shared = Arc::new(
        Shared::new(
            vec![in_addr],
            tunnel,
            Arc::new(move |_| Ok(inbound_app_addr)),
        )
        .with_proxy_metrics(proxy)
        .with_load(marker),
    );
    spawn_listener(in_listener, Direction::Inbound, in_shared.clone());

    // 1. Outbound raw TCP call to canary DB while in strict mock -> refused (0 bytes to DB).
    let mut tcp = TcpStream::connect(out_db_addr).await.unwrap();
    tcp.write_all(b"\x00\x00\x00\x08\x04\xd2\x16\x2f")
        .await
        .unwrap();
    let mut tcp_buf = Vec::new();
    let _ = tokio::time::timeout(TIMEOUT, tcp.read_to_end(&mut tcp_buf))
        .await
        .expect("raw tcp closed under refuse policy");

    // 2. Outbound HTTP call to canary mirror while in mock -> answered by mock (0 hits to mirror).
    let mut http = TcpStream::connect(out_http_addr).await.unwrap();
    http.write_all(b"GET /mirror HTTP/1.1\r\nHost: canary\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut http_buf = Vec::new();
    let _ = tokio::time::timeout(TIMEOUT, http.read_to_end(&mut http_buf))
        .await
        .expect("mock answered outbound HTTP");

    // 3. Switch mock -> discovery; load-marked inbound request must be refused 599 before reaching app or mirror.
    mode.observe(Announced {
        mode: Ok(Mode::Discovery),
        factor: None,
        tcp: None,
        matching: None,
        match_headers: None,
        discovery_until: None,
    })
    .await;
    let mut marked = TcpStream::connect(in_addr).await.unwrap();
    marked.write_all(&get(Some(&valid(&root)))).await.unwrap();
    let mut marked_buf = Vec::new();
    tokio::time::timeout(TIMEOUT, marked.read_to_end(&mut marked_buf))
        .await
        .expect("refused load request closed")
        .unwrap();
    let reply = String::from_utf8(marked_buf).expect("utf8 refusal");
    assert!(
        reply.starts_with("HTTP/1.1 599 ")
            && reply.contains("x-mimic-load: refused; reason=mode\r\n"),
        "expected load mode refusal after mock->discovery switch, got: {reply}"
    );

    // Give listeners a brief moment to settle, then verify zero canary hits and zero app bytes.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        db_hits.load(Ordering::SeqCst),
        0,
        "canary DB must receive zero connections during isolated run"
    );
    assert_eq!(
        mirror_hits.load(Ordering::SeqCst),
        0,
        "canary mirror must receive zero requests during isolated run and mode switch"
    );
    assert_eq!(
        inbound_app_bytes.load(Ordering::SeqCst),
        0,
        "inbound app must receive zero bytes for refused load request after mode switch"
    );

    db_task.abort();
    mirror_task.abort();
    inbound_app_task.abort();
    db_shared.shutdown();
    http_shared.shutdown();
    in_shared.shutdown();
}
