//! TSM-03: the sidecar agrees with `mimic_core::traffic::state` (spec §3.1). Each case sets the
//! inputs of a row, drives the real sidecar in process, and classifies what happened from what
//! can be seen from outside: the answer on the wire, the `connection` line, the mock's
//! counters and the connections that the destination accepted. The state seen must be the one
//! that `state` gives for the inputs.
//!
//! Not driven here: rows 1 to 3 (INJ-14, INJ-15), row 8 (#607), the miss
//! reason `overload`, the TLS reasons `upstream_untrusted` and `client_cert_requested`
//! (TLS-18, TLS-19), and `tls-http` or `tls-other` behind a passthrough entry (the sidecar
//! passes the ClientHello through before it can tell them from `tls-passed`).

mod common;

use std::collections::BTreeSet;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::mesh_pods::{H1Client, Pod, view_on};
use common::mock_rig::{AUTHORITY, Dest, Ex, Options, Rig, TlsSetup, limits, record, rig_with};
use mimic_core::Mode;
use mimic_core::discovery::egress::EgressSet;
use mimic_core::discovery::observed::Observation;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Direction as CoreDirection, Exchange, Report, Via};
use mimic_core::discovery::scope::ScopeKey;
use mimic_core::mock::{Miss, Tier};
use mimic_core::proxy::tls::Reason;
use mimic_core::traffic::{MatchPolicy, Outbound, Sidecar, State, TcpPolicy, Traffic, state};
use mimic_sidecar::mesh::{MeshConfig, MeshState};
use mimic_sidecar::tls::ca::{CaMetrics, CaState};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName,
};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector, client::TlsStream};

const TIMEOUT: Duration = Duration::from_secs(5);
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 0xd2, 0x16, 0x2f];
const HTTP_REPLY: &[u8] =
    b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\ncontent-type: text/plain\r\n\r\nok";
const GREETING: &[u8] = b"5.7.0-mysql\n";
const EHLO: &[u8] = b"EHLO x\r\n";
const EHLO_REPLY: &[u8] = b"250 ok\r\n";

// --- the recorded set and the requests -----------------------------------------------------

/// `GET /users/{id}` (12 exchanges) and `POST /orders` with the body `{"item":"a","qty":1}`.
fn set() -> EgressSet {
    let mut report = Report::new(None);
    for id in 1..=12 {
        let path = format!("/users/{id}");
        let body = format!("{{\"id\":{id},\"name\":\"user\"}}");
        record(
            &mut report,
            &Ex {
                method: "GET",
                path: &path,
                status: 200,
                head_ms: 5,
                grpc: false,
                resp_body: Some(&body),
            },
        );
    }
    let headers = [("content-type", "application/json")];
    report.record_at(
        ScopeKey::Authority(AUTHORITY.into()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &limits(),
        &Redactor::default(),
        &Exchange {
            direction: CoreDirection::Outbound,
            port: 8080,
            method: "POST",
            path: "/orders",
            status: 201,
            head_ms: 5,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation {
                query: "",
                req_headers: &headers,
                req_body: Some(br#"{"item":"a","qty":1}"#),
                resp_headers: &headers,
                resp_body: Some(br#"{"order":1}"#),
                resp_trailers: &[],
                resp_marks: &[],
            },
        },
    );
    EgressSet::project(&report)
}

fn get(path: &str, host: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n")
}

/// The request that the §8 tiers give this result for.
fn raw(request: Result<Tier, Miss>) -> String {
    let post = |body: &str| {
        format!(
            "POST /orders HTTP/1.1\r\nHost: {AUTHORITY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    match request {
        Ok(Tier::Exact) => post(r#"{"item":"a","qty":1}"#),
        Ok(Tier::Endpoint) => post(r#"{"item":"a","qty":2}"#),
        Ok(Tier::Fallback) => post(r#"{"zzz":1}"#),
        Err(Miss::Endpoint) => get("/nothing", AUTHORITY),
        Err(Miss::Authority) => get("/users/3", "other.test:8080"),
        Err(Miss::Connect) => {
            format!("CONNECT {AUTHORITY} HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n")
        }
        Err(Miss::Upgrade) => format!(
            "GET /users/3 HTTP/1.1\r\nHost: {AUTHORITY}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        ),
        Err(Miss::Overload) => panic!("overload is not driven here"),
        // The sidecar looks up with `lenient` until #607 step 3.
        Err(Miss::NoMatch) => panic!("no_match is not driven here"),
        Err(Miss::ModeUnknown) => panic!("mode_unknown is not driven here"),
    }
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    })
}

fn status(head: &str) -> u16 {
    head.split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// The head of one answer; `None` when the connection ends first.
async fn read_head<S: AsyncRead + Unpin>(s: &mut S) -> Option<String> {
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(p) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            return Some(String::from_utf8_lossy(&got[..p]).into_owned());
        }
        let read = tokio::time::timeout(TIMEOUT, s.read(&mut buf))
            .await
            .expect("an answer or a close in time");
        match read {
            Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
            _ => return None,
        }
    }
}

// --- what was seen ----------------------------------------------------------------------

/// What an outside observer saw of one request or connection.
struct Seen {
    /// Connections that the destination accepted.
    accepted: usize,
    /// The head of the HTTP answer, if the client got one.
    head: Option<String>,
    /// The client saw the connection end, with no answer.
    closed: bool,
    /// The bytes of the client reached the destination unchanged, and what the destination
    /// sent reached the client unchanged.
    delivered: bool,
    /// `mimic_mock_connections_total{decision="tunnel"}`.
    tunnel: u64,
    /// The `result` of the `connection` line, read when the client saw a close.
    result: Option<String>,
}

fn classify(seen: &Seen) -> State {
    if seen.accepted > 0 {
        assert_eq!(
            seen.accepted, 1,
            "the destination accepts one connection for one client connection"
        );
        assert!(
            seen.delivered,
            "the destination was reached, bytes not delivered"
        );
        return match seen.tunnel {
            0 => State::Live,
            1 => State::Relayed,
            n => panic!("{n} tunnels"),
        };
    }
    assert_eq!(seen.tunnel, 0, "a tunnel without a connection");
    match (&seen.head, seen.closed) {
        (Some(head), _) if status(head) != 599 && header(head, "x-mimic-match").is_some() => {
            State::Mocked
        }
        (Some(head), _)
            if status(head) == 599 && header(head, "x-mimic-miss").as_deref() == Some("1") =>
        {
            State::Miss
        }
        (None, true) if seen.result.as_deref() == Some("mock_closed") => State::Closed,
        _ => panic!(
            "no state fits: head {:?}, closed {}, result {:?}",
            seen.head, seen.closed, seen.result
        ),
    }
}

async fn eventually_eq(bytes: &Mutex<Vec<u8>>, want: &[u8]) -> bool {
    for _ in 0..250 {
        if *bytes.lock().unwrap() == want {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

fn tunnel(rig: &Rig) -> u64 {
    rig.counter("mimic_mock_connections_total{decision=\"tunnel\"}")
}

/// The one `connection` line that the mock closed. Lines of earlier cases of the test can
/// arrive late, so the line is looked for, not counted.
async fn closed_line(rig: &Rig) -> Option<serde_json::Value> {
    for _ in 0..250 {
        let lines = rig.logs.messages("connection").await;
        let closed: Vec<_> = lines
            .iter()
            .filter(|l| l["result"] == "mock_closed")
            .collect();
        assert!(closed.len() < 2, "two mock_closed lines: {lines:?}");
        if let [line] = closed.as_slice() {
            return Some((*line).clone());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    None
}

async fn closed_result(rig: &Rig) -> Option<String> {
    let line = closed_line(rig).await?;
    line["result"].as_str().map(str::to_string)
}

/// The request of the case is the one that the mock answered: the tier or the miss reason that
/// the sidecar gives is the one of the input.
async fn input_matches(rig: &Rig, matching: MatchPolicy, request: Result<Tier, Miss>, head: &str) {
    if status(head) == 599 {
        let miss = match request {
            Err(miss) => miss,
            Ok(Tier::Endpoint | Tier::Fallback) if matching == MatchPolicy::Strict => Miss::NoMatch,
            Ok(tier) => panic!("{tier:?} was a miss under {matching:?}"),
        };
        for _ in 0..250 {
            let access = rig.logs.messages("http exchange").await;
            let missed: Vec<_> = access.iter().filter(|l| l["mock"] == "miss").collect();
            if let [line] = missed.as_slice() {
                assert_eq!(line["mock_miss"], miss.as_str(), "{access:?}");
                return;
            }
            assert!(missed.len() < 2, "{access:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no access line of the miss");
    } else if let Some(tier) = header(head, "x-mimic-match") {
        assert_eq!(Ok(tier.as_str()), request.map(Tier::as_str), "{head}");
    }
}

/// The `Seen` of one HTTP exchange.
async fn http_seen(
    rig: &Rig,
    matching: MatchPolicy,
    request: Result<Tier, Miss>,
    head: Option<String>,
    sent: &[u8],
    received: &Mutex<Vec<u8>>,
    accepted: usize,
) -> Seen {
    let mut seen = Seen {
        accepted,
        delivered: false,
        closed: head.is_none(),
        tunnel: tunnel(rig),
        result: None,
        head: head.clone(),
    };
    match &head {
        Some(head) if accepted == 0 => input_matches(rig, matching, request, head).await,
        Some(head) => {
            seen.delivered = status(head) == 200
                && header(head, "x-mimic-match").is_none()
                && eventually_eq(received, sent).await;
        }
        None => seen.result = closed_result(rig).await,
    }
    seen
}

fn outbound(
    mode: Mode,
    passthrough: bool,
    mesh: bool,
    matching: MatchPolicy,
    traffic: Traffic,
) -> Outbound {
    Outbound {
        sidecar: Sidecar::Injected,
        mode,
        passthrough,
        mesh,
        matching,
        tcp: TcpPolicy::Relay,
        traffic,
    }
}

/// Delivers `Mimic-Mock-Match` via the pull-answer parser when the rig starts in mock.
async fn apply_match(rig: &Rig, o: &Outbound) {
    if o.mode == Mode::Mock {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("mimic-mode", "mock".parse().unwrap());
        headers.insert("mimic-mock-match", o.matching.as_str().parse().unwrap());
        rig.mode
            .observe(mimic_sidecar::mode::Announced::from_headers(&headers))
            .await;
    }
}

fn options(o: &Outbound, passthrough: &'static str, dest: Dest) -> Options {
    Options {
        mode: Some(o.mode),
        passthrough: if o.passthrough { passthrough } else { "" },
        tcp: Some(o.tcp),
        dest,
        ..Options::default()
    }
}

const HTTP_DEST: Dest = Dest::Hold {
    greeting: b"",
    reply: HTTP_REPLY,
};

// --- plain HTTP --------------------------------------------------------------------------

async fn drive_http(o: &Outbound, request: Result<Tier, Miss>) -> Seen {
    let rig = rig_with(set(), 100, 1024, None, options(o, "users.test", HTTP_DEST)).await;
    apply_match(&rig, o).await;
    let raw = raw(request);
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(raw.as_bytes()).await.unwrap();
    let head = read_head(&mut tcp).await;
    let accepted = rig.accepted.load(Ordering::SeqCst);
    http_seen(
        &rig,
        o.matching,
        request,
        head,
        raw.as_bytes(),
        &rig.received,
        accepted,
    )
    .await
}

/// The mesh-routed variant: the app dials the ClusterIP `cluster`, the view has the pod.
async fn drive_mesh(o: &Outbound, request: Result<Tier, Miss>) -> Seen {
    let (pod, cluster) = (Pod::http1("pod", 0).await, Pod::http1("cluster", 0).await);
    let state = MeshState::new(&MeshConfig {
        enabled: true,
        seed: Some(1),
        ..MeshConfig::default()
    });
    state.hold(view_on(cluster.addr, &[pod.addr], 0, true), "\"1-a\"");
    let rig = rig_with(
        set(),
        100,
        1024,
        None,
        Options {
            dst: Some(cluster.addr),
            mesh: Some(state),
            ..options(o, "users.test", Dest::Drop)
        },
    )
    .await;
    apply_match(&rig, o).await;
    let raw = raw(request);
    let mut client = H1Client::connect(rig.addr).await;
    client.send(raw.as_bytes()).await;
    let answer = client.read().await;
    let accepted = pod.counts.accepted() + cluster.counts.accepted();
    let received = Mutex::new(Vec::new());
    let head = answer.as_ref().map(|(head, _)| head.clone());
    let mut seen = http_seen(&rig, o.matching, request, head, b"", &received, accepted).await;
    if accepted > 0 {
        let (_, body) = answer.expect("an answer");
        // Live is the destination or a pod of its Service (spec §3.1): in `mock` a passthrough
        // connection is mesh-routed as in `discovery` (#549).
        let served = pod.counts.requests() + cluster.counts.requests();
        seen.delivered = (body == b"pod" || body == b"cluster") && served == 1;
    }
    seen
}

fn requests_of_mock() -> Vec<Result<Tier, Miss>> {
    vec![
        Ok(Tier::Exact),
        Ok(Tier::Endpoint),
        Ok(Tier::Fallback),
        Err(Miss::Endpoint),
        Err(Miss::Authority),
        Err(Miss::Connect),
        Err(Miss::Upgrade),
    ]
}

/// The requests that a mock would not all answer: the state is the same for each (`any`).
fn requests_of_live() -> Vec<Result<Tier, Miss>> {
    vec![Ok(Tier::Exact), Err(Miss::Endpoint)]
}

type Case = (Mode, bool, MatchPolicy, Vec<Result<Tier, Miss>>);

fn cases() -> Vec<Case> {
    vec![
        (Mode::None, false, MatchPolicy::Strict, requests_of_live()),
        (
            Mode::Discovery,
            false,
            MatchPolicy::Strict,
            requests_of_live(),
        ),
        (Mode::None, true, MatchPolicy::Strict, requests_of_live()),
        (
            Mode::Discovery,
            true,
            MatchPolicy::Strict,
            requests_of_live(),
        ),
        (Mode::Mock, true, MatchPolicy::Strict, requests_of_live()),
        // Row 7: `endpoint` and `fallback` with `lenient`.
        (
            Mode::Mock,
            false,
            MatchPolicy::Lenient,
            vec![Ok(Tier::Endpoint), Ok(Tier::Fallback)],
        ),
        // Rows 6, 8 and 9: `strict`.
        (Mode::Mock, false, MatchPolicy::Strict, requests_of_mock()),
    ]
}

async fn agree(o: &Outbound, seen: &Seen, states: &mut BTreeSet<&'static str>) {
    let seen = classify(seen);
    assert_eq!(seen, state(o), "{o:?}");
    states.insert(seen.as_str());
}

#[tokio::test]
async fn tsm_03_http_rows_agree_with_the_state_function() {
    let mut states = BTreeSet::new();
    for (mode, passthrough, matching, requests) in cases() {
        for request in requests {
            let o = outbound(mode, passthrough, false, matching, Traffic::Http(request));
            agree(&o, &drive_http(&o, request).await, &mut states).await;
        }
    }
    assert_eq!(states, BTreeSet::from(["live", "mocked", "miss"]));
}

#[tokio::test]
async fn tsm_03_mesh_routed_http_rows_agree_with_the_state_function() {
    let mut states = BTreeSet::new();
    // An upgrade is not balanced in `none` and `discovery` (MSH-65); in `mock` it is a miss.
    for (mode, passthrough, requests) in [
        (Mode::None, false, requests_of_live()),
        (Mode::Discovery, false, requests_of_live()),
        (Mode::Mock, true, requests_of_live()),
        (
            Mode::Mock,
            false,
            vec![Ok(Tier::Exact), Err(Miss::Endpoint), Err(Miss::Upgrade)],
        ),
    ] {
        for request in requests {
            let o = outbound(
                mode,
                passthrough,
                true,
                MatchPolicy::Strict,
                Traffic::Http(request),
            );
            agree(&o, &drive_mesh(&o, request).await, &mut states).await;
        }
    }
    assert_eq!(states, BTreeSet::from(["live", "mocked", "miss"]));
}

// --- TLS -----------------------------------------------------------------------------------

fn provider() -> Arc<tokio_rustls::rustls::crypto::CryptoProvider> {
    Arc::new(mimic_mesh_tls::ring_provider())
}

fn authority(name: &str) -> (Issuer<'static, KeyPair>, CertificateDer<'static>) {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, name.to_string());
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = params.self_signed(&key).unwrap();
    (Issuer::new(params, key), cert.der().clone())
}

/// The deployment root and a `CaState` holding an intermediate under it.
fn ca_state() -> (Arc<CaState>, CertificateDer<'static>) {
    let (root, root_der) = authority("mimic root");
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "mimic intermediate".to_string());
    let cert = params.signed_by(&key, &root).unwrap();
    let state = Arc::new(CaState::new(CaMetrics::default()).unwrap());
    state
        .install_intermediate(root_der.as_ref(), key, &cert.pem())
        .unwrap();
    (state, root_der)
}

fn pem(der: &CertificateDer<'_>) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(der.as_ref());
    let lines: Vec<&str> = b64
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        lines.join("\n")
    )
}

async fn tls_client(
    addr: SocketAddr,
    root: &CertificateDer<'static>,
) -> io::Result<TlsStream<TcpStream>> {
    let mut roots = RootCertStore::empty();
    roots.add(root.clone()).unwrap();
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tcp = TcpStream::connect(addr).await?;
    let name = ServerName::try_from("users.test").unwrap();
    tokio::time::timeout(
        TIMEOUT,
        TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "handshake"))?
}

/// A TLS destination for `users.test` that the sidecar trusts: it counts the connections,
/// keeps what it reads, answers an HTTP request with `HTTP_REPLY` and anything else with `S`.
struct TlsDest {
    addr: SocketAddr,
    trust: tempfile::TempDir,
    accepted: Arc<AtomicUsize>,
    received: Arc<Mutex<Vec<u8>>>,
}

async fn tls_dest() -> TlsDest {
    let (ca, ca_der) = authority("destination ca");
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![
        SanType::DnsName("users.test".try_into().unwrap()),
        SanType::IpAddress("127.0.0.1".parse().unwrap()),
    ];
    let cert = params.signed_by(&key, &ca).unwrap();
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dest = TlsDest {
        addr: listener.local_addr().unwrap(),
        trust: tempfile::tempdir().unwrap(),
        accepted: Arc::default(),
        received: Arc::default(),
    };
    std::fs::create_dir_all(dest.trust.path().join("trust/0")).unwrap();
    std::fs::write(dest.trust.path().join("trust/0/image-ca.pem"), pem(&ca_der)).unwrap();
    let (count, bytes) = (dest.accepted.clone(), dest.received.clone());
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            count.fetch_add(1, Ordering::SeqCst);
            let (acceptor, bytes) = (acceptor.clone(), bytes.clone());
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut replied = false;
                let mut buf = [0u8; 4096];
                while let Ok(n) = tls.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let reply = {
                        let mut all = bytes.lock().unwrap();
                        all.extend_from_slice(&buf[..n]);
                        if replied {
                            None
                        } else {
                            replied = true;
                            Some(if all.starts_with(b"GET") || all.starts_with(b"POST") {
                                HTTP_REPLY
                            } else {
                                &b"S"[..]
                            })
                        }
                    };
                    if let Some(reply) = reply {
                        let _ = tls.write_all(reply).await;
                    }
                }
            });
        }
    });
    dest
}

/// A TLS ClientHello offering TLS 1.1 at most, with this SNI: the sidecar cannot intercept it.
fn hello(sni: &str) -> Vec<u8> {
    let mut ext = Vec::new();
    let host = sni.as_bytes();
    let mut list = vec![0u8];
    list.extend_from_slice(&(host.len() as u16).to_be_bytes());
    list.extend_from_slice(host);
    let mut data = (list.len() as u16).to_be_bytes().to_vec();
    data.extend_from_slice(&list);
    ext.extend_from_slice(&[0, 0]);
    ext.extend_from_slice(&(data.len() as u16).to_be_bytes());
    ext.extend_from_slice(&data);
    let mut body = vec![0x03, 0x02];
    body.extend_from_slice(&[7u8; 32]);
    body.push(0);
    body.extend_from_slice(&[0, 2, 0x00, 0x2f]);
    body.extend_from_slice(&[1, 0]);
    body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
    body.extend_from_slice(&ext);
    let mut handshake = vec![1, 0];
    handshake.extend_from_slice(&(body.len() as u16).to_be_bytes());
    handshake.extend_from_slice(&body);
    let mut record = vec![0x16, 0x03, 0x01];
    record.extend_from_slice(&(handshake.len() as u16).to_be_bytes());
    record.extend_from_slice(&handshake);
    record
}

/// A sidecar in front of `dest` (a TLS destination it trusts) when given, else of the rig's
/// own listener. `ca` is its intermediate; `exclude` is `MIMIC_TLS_EXCLUDE`.
async fn tls_rig(
    o: &Outbound,
    exclude: &'static str,
    ca: Option<Arc<CaState>>,
    dest: Option<&TlsDest>,
) -> Rig {
    rig_with(
        set(),
        100,
        1024,
        None,
        Options {
            tls: Some(TlsSetup { exclude, ca }),
            dst: dest.map(|d| d.addr),
            trust: dest.map(|d| d.trust.path().to_path_buf()),
            ..options(
                o,
                "users.test",
                Dest::Hold {
                    greeting: b"",
                    reply: b"",
                },
            )
        },
    )
    .await
}

/// `tls-http`: a decrypted HTTP request, in `discovery` to a TLS destination, in `mock` to
/// the snapshot.
async fn drive_tls_http(o: &Outbound, request: Result<Tier, Miss>) -> Seen {
    let (ca, root) = ca_state();
    let raw = raw(request);
    if o.mode == Mode::Mock {
        let rig = tls_rig(o, "", Some(ca), None).await;
        apply_match(&rig, o).await;
        let mut tls = tls_client(rig.addr, &root).await.expect("a handshake");
        tls.write_all(raw.as_bytes()).await.unwrap();
        let head = read_head(&mut tls).await;
        let accepted = rig.accepted.load(Ordering::SeqCst);
        return http_seen(
            &rig,
            o.matching,
            request,
            head,
            raw.as_bytes(),
            &rig.received,
            accepted,
        )
        .await;
    }
    let dest = tls_dest().await;
    let rig = tls_rig(o, "", Some(ca), Some(&dest)).await;
    let mut tls = tls_client(rig.addr, &root).await.expect("a handshake");
    tls.write_all(raw.as_bytes()).await.unwrap();
    let head = read_head(&mut tls).await;
    let accepted = dest.accepted.load(Ordering::SeqCst);
    http_seen(
        &rig,
        o.matching,
        request,
        head,
        raw.as_bytes(),
        &dest.received,
        accepted,
    )
    .await
}

/// `tls-other`: a decrypted stream that is not HTTP (a PostgreSQL `SSLRequest`).
async fn drive_tls_other(o: &Outbound) -> Seen {
    let (ca, root) = ca_state();
    if o.mode == Mode::Mock {
        let rig = tls_rig(o, "", Some(ca), None).await;
        let mut tls = tls_client(rig.addr, &root).await.expect("a handshake");
        tls.write_all(&SSL_REQUEST).await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(TIMEOUT, tls.read_to_end(&mut out))
            .await
            .expect("closed in time");
        assert!(out.is_empty(), "{out:?}");
        let accepted = rig.accepted.load(Ordering::SeqCst);
        return Seen {
            accepted,
            head: None,
            closed: true,
            delivered: false,
            tunnel: tunnel(&rig),
            result: closed_result(&rig).await,
        };
    }
    let dest = tls_dest().await;
    let rig = tls_rig(o, "", Some(ca), Some(&dest)).await;
    let mut tls = tls_client(rig.addr, &root).await.expect("a handshake");
    tls.write_all(&SSL_REQUEST).await.unwrap();
    let mut answer = [0u8; 1];
    tokio::time::timeout(TIMEOUT, tls.read_exact(&mut answer))
        .await
        .expect("answered in time")
        .unwrap();
    Seen {
        accepted: dest.accepted.load(Ordering::SeqCst),
        head: None,
        closed: false,
        delivered: &answer == b"S" && eventually_eq(&dest.received, &SSL_REQUEST).await,
        tunnel: tunnel(&rig),
        result: None,
    }
}

/// What a client of raw bytes saw.
struct Wire {
    delivered: bool,
    closed: bool,
}

/// Waits until the destination holds exactly `sent` and the client holds exactly `back`
/// (delivered), or the client saw the end of its connection (closed), or 5 s passed.
async fn settle(
    received: &Mutex<Vec<u8>>,
    tcp: &mut TcpStream,
    sent: &[u8],
    back: &[u8],
    got: &mut Vec<u8>,
) -> Wire {
    let mut buf = [0u8; 4096];
    for _ in 0..250 {
        if *received.lock().unwrap() == sent && got == back {
            return Wire {
                delivered: true,
                closed: false,
            };
        }
        let _ = tokio::time::timeout(Duration::from_millis(20), tcp.readable()).await;
        match tcp.try_read(&mut buf) {
            Ok(0) => {
                return Wire {
                    delivered: false,
                    closed: true,
                };
            }
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => {
                return Wire {
                    delivered: false,
                    closed: true,
                };
            }
        }
    }
    Wire {
        delivered: false,
        closed: false,
    }
}

async fn raw_seen(rig: &Rig, wire: Wire) -> Seen {
    let accepted = rig.accepted.load(Ordering::SeqCst);
    Seen {
        accepted,
        head: None,
        closed: wire.closed,
        delivered: wire.delivered,
        tunnel: tunnel(rig),
        result: if wire.closed && accepted == 0 {
            closed_result(rig).await
        } else {
            None
        },
    }
}

/// `tls-other`, an alert from the client (`client_rejected`): a client that trusts another
/// root rejects the leaf of the mock.
async fn drive_tls_client_rejected(o: &Outbound) -> Seen {
    let (ca, _) = ca_state();
    let rig = tls_rig(o, "", Some(ca), None).await;
    let (_, wrong_root) = ca_state();
    assert!(tls_client(rig.addr, &wrong_root).await.is_err());
    let seen = raw_seen(
        &rig,
        Wire {
            delivered: false,
            closed: true,
        },
    )
    .await;
    let line = closed_line(&rig).await.expect("a connection line");
    assert_eq!(
        line["interception"], "client_rejected",
        "the connection line names the interception"
    );
    seen
}

/// `tls-passed`: a ClientHello that §5 passes through, for this reason. The client sends the
/// hello and waits for the destination to hold it, or for the close.
async fn drive_tls_passed(o: &Outbound, reason: Reason) -> Seen {
    let (ca, _) = ca_state();
    let (exclude, ca) = match reason {
        Reason::Excluded => ("users.test", Some(ca)),
        Reason::NoCa => ("", None),
        Reason::Unsupported | Reason::ModeNone => ("", Some(ca)),
        Reason::UpstreamUntrusted | Reason::ClientCertRequested | Reason::ClientRejected => {
            panic!("{reason:?} is not driven here")
        }
    };
    let rig = tls_rig(o, exclude, ca, None).await;
    let client_hello = hello("users.test");
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(&client_hello).await.unwrap();
    let wire = settle(&rig.received, &mut tcp, &client_hello, b"", &mut Vec::new()).await;
    let seen = raw_seen(&rig, wire).await;
    let series = format!(
        "mimic_tls_connections_total{{interception=\"{}\"}}",
        reason.as_str()
    );
    assert_eq!(rig.counter(&series), 1, "{series}");
    seen
}

#[tokio::test]
async fn tsm_03_tls_http_rows_agree_with_the_state_function() {
    let mut states = BTreeSet::new();
    for (mode, matching, requests) in [
        (Mode::Discovery, MatchPolicy::Strict, requests_of_live()),
        (
            Mode::Mock,
            MatchPolicy::Lenient,
            vec![Ok(Tier::Endpoint), Ok(Tier::Fallback)],
        ),
        (
            Mode::Mock,
            MatchPolicy::Strict,
            vec![
                Ok(Tier::Exact),
                Ok(Tier::Endpoint),
                Ok(Tier::Fallback),
                Err(Miss::Endpoint),
                Err(Miss::Authority),
            ],
        ),
    ] {
        for request in requests {
            let o = outbound(mode, false, false, matching, Traffic::TlsHttp(request));
            agree(&o, &drive_tls_http(&o, request).await, &mut states).await;
        }
    }
    assert_eq!(states, BTreeSet::from(["live", "mocked", "miss"]));
}

#[tokio::test]
async fn tsm_03_tls_other_rows_agree_with_the_state_function() {
    let mut states = BTreeSet::new();
    for mode in [Mode::Discovery, Mode::Mock] {
        let o = outbound(mode, false, false, MatchPolicy::Strict, Traffic::TlsOther);
        agree(&o, &drive_tls_other(&o).await, &mut states).await;
    }
    let o = outbound(
        Mode::Mock,
        false,
        false,
        MatchPolicy::Strict,
        Traffic::TlsOther,
    );
    agree(&o, &drive_tls_client_rejected(&o).await, &mut states).await;
    assert_eq!(states, BTreeSet::from(["live", "closed"]));
}

#[tokio::test]
async fn tsm_03_tls_passed_rows_agree_with_the_state_function() {
    let mut states = BTreeSet::new();
    let reasons = [Reason::Excluded, Reason::NoCa, Reason::Unsupported];
    let mut cases = vec![(Mode::None, false, Reason::ModeNone)];
    for mode in [Mode::Discovery, Mode::Mock] {
        cases.extend(reasons.iter().map(|r| (mode, false, *r)));
    }
    // Behind a passthrough entry the hello goes through as it is (row 5).
    cases.push((Mode::Mock, true, Reason::NoCa));
    cases.push((Mode::Mock, true, Reason::Unsupported));
    for (mode, passthrough, reason) in cases {
        let o = outbound(
            mode,
            passthrough,
            false,
            MatchPolicy::Strict,
            Traffic::TlsPassed(reason),
        );
        agree(&o, &drive_tls_passed(&o, reason).await, &mut states).await;
    }
    assert_eq!(states, BTreeSet::from(["live", "closed"]));
}

// --- opaque TCP ----------------------------------------------------------------------------

/// `tcp`: client-first bytes that are not HTTP and not TLS. `silent`: the client says nothing,
/// the destination speaks first, then the client answers.
async fn drive_tcp(o: &Outbound) -> Seen {
    let silent = o.traffic == Traffic::Silent;
    let dest = if silent {
        Dest::Hold {
            greeting: GREETING,
            reply: EHLO_REPLY,
        }
    } else {
        Dest::Hold {
            greeting: b"",
            reply: b"S",
        }
    };
    // The destination is 127.0.0.1: an IP entry matches it. A refused silent client is closed
    // at the stall of its first bytes (30 s by default): a short one keeps the test fast.
    let rig = rig_with(
        set(),
        100,
        1024,
        None,
        Options {
            stall: Some(Duration::from_secs(2)),
            ..options(o, "127.0.0.1", dest)
        },
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    let mut got = Vec::new();
    let wire = if silent {
        let wire = settle(&rig.received, &mut tcp, b"", GREETING, &mut got).await;
        if wire.delivered {
            tcp.write_all(EHLO).await.unwrap();
            let back = [GREETING, EHLO_REPLY].concat();
            settle(&rig.received, &mut tcp, EHLO, &back, &mut got).await
        } else {
            wire
        }
    } else {
        tcp.write_all(&SSL_REQUEST).await.unwrap();
        settle(&rig.received, &mut tcp, &SSL_REQUEST, b"S", &mut got).await
    };
    raw_seen(&rig, wire).await
}

#[tokio::test]
async fn tsm_03_tcp_and_silent_rows_agree_with_the_state_function() {
    let mut states = BTreeSet::new();
    for traffic in [Traffic::Tcp, Traffic::Silent] {
        for (mode, passthrough, tcp) in [
            (Mode::None, false, TcpPolicy::Relay),
            (Mode::Discovery, false, TcpPolicy::Relay),
            // Row 5: a passthrough IP entry in `mock` is live with either policy (#608).
            (Mode::Mock, true, TcpPolicy::Relay),
            (Mode::Mock, true, TcpPolicy::Refuse),
            // Row 11, then row 12 (#608).
            (Mode::Mock, false, TcpPolicy::Relay),
            (Mode::Mock, false, TcpPolicy::Refuse),
        ] {
            let o = Outbound {
                tcp,
                ..outbound(mode, passthrough, false, MatchPolicy::Strict, traffic)
            };
            agree(&o, &drive_tcp(&o).await, &mut states).await;
        }
    }
    assert_eq!(states, BTreeSet::from(["live", "relayed", "closed"]));
}
