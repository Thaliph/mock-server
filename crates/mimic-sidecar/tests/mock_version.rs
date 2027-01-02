//! MAV-01 (`mock_set` access log field) and MAV-02 (`mimic_mock_set_info{etag}` gauge): spec
//! §4.1, §9, §12.40 (#610).

mod common;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::capture_logs;
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use mimic_core::Mode;
use mimic_core::discovery::egress::EgressSet;
use mimic_core::discovery::observed::Observation;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Direction as CoreDirection, Exchange, Limits, Report, Via};
use mimic_core::discovery::scope::ScopeKey;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::discovery::Target;
use mimic_sidecar::egress::{EgressConfig, EgressMetrics, Puller, Snapshot};
use mimic_sidecar::listener::{Direction, OriginalDst, Shared, TunnelMetrics, spawn_listener};
use mimic_sidecar::mock::Mock;
use mimic_sidecar::mode::{ModeConfig, ModeState};
use mimic_sidecar::red::ProxyMetrics;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const TIMEOUT: Duration = Duration::from_secs(10);
const AUTHORITY: &str = "users.test:8080";

fn limits() -> Limits {
    Limits {
        max_literals: 8,
        max_endpoints: 256,
        max_authorities: 64,
        sample_budget: 16 << 20,
    }
}

fn egress_set(head_ms: u64) -> EgressSet {
    let mut report = Report::new(None);
    let resp = [("content-type", "application/json")];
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
            method: "GET",
            path: "/users/1",
            status: 200,
            head_ms,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation {
                query: "",
                req_headers: &[],
                req_body: None,
                resp_headers: &resp,
                resp_body: Some(br#"{"id":1}"#),
                resp_trailers: &[],
                resp_marks: &[],
            },
        },
    );
    EgressSet::project(&report)
}

async fn send_http1(addr: SocketAddr, raw: &[u8]) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw).await.unwrap();
    let mut pending = Vec::new();
    let deadline = tokio::time::Instant::now() + TIMEOUT;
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
                return String::from_utf8_lossy(&pending[..p + 4 + length]).into_owned();
            }
        }
        let mut buf = [0u8; 4096];
        match tokio::time::timeout_at(deadline, stream.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => return String::from_utf8_lossy(&pending).into_owned(),
            Ok(Ok(n)) => pending.extend_from_slice(&buf[..n]),
            Ok(Err(_)) => return String::from_utf8_lossy(&pending).into_owned(),
        }
    }
}

fn access_exchanges(logs: &common::Logs) -> Vec<Value> {
    let raw = logs.text();
    raw.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v["message"] == "http exchange")
        .collect()
}

async fn wait_exchanges(logs: &common::Logs, min_len: usize) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let lines = access_exchanges(logs);
        if lines.len() >= min_len {
            return lines;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for access lines"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn http_echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    addr
}

/// A mock-mode outbound listener in front of an echo server, with its snapshot and mode.
async fn mock_listener(metrics: &mut Metrics) -> (SocketAddr, Snapshot, ModeState) {
    let dst = http_echo_server().await;
    let config = ModeConfig {
        mode: Mode::Mock,
        factor: 100,
        ..ModeConfig::default()
    };
    let mode = ModeState::start(&config, metrics).await;
    let snapshot = Snapshot::new(mode.clone());
    let mock = Mock::new(snapshot.clone(), 1, Redactor::default());
    mock.register(metrics);
    let tunnel = TunnelMetrics::register(metrics);
    let proxy = ProxyMetrics::register(metrics, 50);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let original: OriginalDst = Arc::new(move |_| Ok(dst));
    let shared = Arc::new(
        Shared::new(vec![addr], tunnel, original)
            .with_proxy_metrics(proxy)
            .with_mock(mock),
    );
    spawn_listener(listener, Direction::Outbound, shared);
    (addr, snapshot, mode)
}

fn mock_pending(metrics: &Metrics) -> Option<u64> {
    metrics
        .encode()
        .lines()
        .find(|line| line.starts_with("mimic_mock_pending "))?
        .rsplit(' ')
        .next()?
        .parse()
        .ok()
}

#[tokio::test]
async fn mav_01_access_line_carries_lookup_time_mock_set_and_omits_pre_lookup_or_no_etag() {
    let logs = capture_logs();
    let mut metrics = Metrics::new("sidecar", "test");
    let (addr, snapshot, mode) = mock_listener(&mut metrics).await;

    // Check 1: verify Snapshot::current() exposes (Index, Option<Arc<str>>).
    assert!(snapshot.current().is_none());

    // Before first snapshot: authority miss has no mock_set.
    let rep = send_http1(
        addr,
        b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rep.starts_with("HTTP/1.1 599"));
    let lines = wait_exchanges(&logs, 1).await;
    assert_eq!(lines[0]["mock"], "miss");
    assert_eq!(lines[0]["mock_miss"], "authority");
    assert!(lines[0].get("mock_set").is_none());

    // Load snapshot with valid ETag: exact, endpoint miss, authority miss carry mock_set.
    snapshot.load(egress_set(0), "\"2-alpha\"");
    assert_eq!(
        snapshot.current().and_then(|(_, s)| s).as_deref(),
        Some("2-alpha")
    );
    let rep = send_http1(
        addr,
        b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rep.starts_with("HTTP/1.1 200"));
    let rep = send_http1(
        addr,
        b"GET /missing HTTP/1.1\r\nHost: users.test:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rep.starts_with("HTTP/1.1 599"));
    let rep = send_http1(
        addr,
        b"GET /users/1 HTTP/1.1\r\nHost: other.test:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rep.starts_with("HTTP/1.1 599"));

    // Pre-lookup misses (connect, upgrade) omit mock_set.
    let rep = send_http1(
        addr,
        b"CONNECT users.test:8080 HTTP/1.1\r\nHost: users.test:8080\r\n\r\n",
    )
    .await;
    assert!(rep.starts_with("HTTP/1.1 599"));
    let rep = send_http1(
        addr,
        b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
    )
    .await;
    assert!(rep.starts_with("HTTP/1.1 599"));

    let lines = wait_exchanges(&logs, 6).await;
    assert_eq!(lines[1]["mock"], "exact");
    assert_eq!(lines[1]["mock_set"], "2-alpha");
    assert_eq!(lines[2]["mock_miss"], "endpoint");
    assert_eq!(lines[2]["mock_set"], "2-alpha");
    assert_eq!(lines[3]["mock_miss"], "authority");
    assert_eq!(lines[3]["mock_set"], "2-alpha");
    assert_eq!(lines[4]["mock_miss"], "connect");
    assert!(lines[4].get("mock_set").is_none());
    assert_eq!(lines[5]["mock_miss"], "upgrade");
    assert!(lines[5].get("mock_set").is_none());

    // Under the default strict policy (#607), a lookup that only an endpoint tier would answer is a
    // `no_match` miss: it reached the snapshot, so it carries mock_set.
    let rep = send_http1(
        addr,
        b"GET /users/1?page=2 HTTP/1.1\r\nHost: users.test:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rep.starts_with("HTTP/1.1 599"));
    let lines = wait_exchanges(&logs, 7).await;
    assert_eq!(lines[6]["mock_miss"], "no_match");
    assert_eq!(lines[6]["mock_set"], "2-alpha");

    // Snapshot swap during simulated latency + overload miss (max_pending = 1):
    snapshot.load(egress_set(500), "\"2-first\"");
    let slow = tokio::spawn(send_http1(
        addr,
        b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\nConnection: close\r\n\r\n",
    ));
    // The slow request holds the only slot once the pending gauge reads 1; it then decides
    // without another await point, so the snapshot swap below comes after its lookup.
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while mock_pending(&metrics) != Some(1) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the slow request to take the slot"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Overload while first is pending -> omits mock_set.
    let over = send_http1(
        addr,
        b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(over.starts_with("HTTP/1.1 599"));
    // Swap snapshot before slow finishes sleeping.
    snapshot.load(egress_set(0), "\"2-second\"");
    assert!(slow.await.unwrap().starts_with("HTTP/1.1 200"));
    // Next request uses the new snapshot.
    let after = send_http1(
        addr,
        b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(after.starts_with("HTTP/1.1 200"));

    let lines = wait_exchanges(&logs, 10).await;
    assert_eq!(lines[7]["mock_miss"], "overload");
    assert!(lines[7].get("mock_set").is_none());
    assert_eq!(lines[8]["mock"], "exact");
    assert_eq!(lines[8]["mock_set"], "2-first");
    assert_eq!(lines[9]["mock"], "exact");
    assert_eq!(lines[9]["mock_set"], "2-second");

    // Snapshot loaded with empty/invalid ETag omits mock_set.
    snapshot.load(egress_set(0), "");
    let rep = send_http1(
        addr,
        b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rep.starts_with("HTTP/1.1 200"));
    let lines = wait_exchanges(&logs, 11).await;
    assert_eq!(lines[10]["mock"], "exact");
    assert!(lines[10].get("mock_set").is_none());

    // Non-mock mode (discovery) omits mock_set even when snapshot holds a valid ETag.
    snapshot.load(egress_set(0), "\"2-second\"");
    mode.observe(mimic_sidecar::mode::Announced {
        mode: Ok(Mode::Discovery),
        factor: Some(100),
        tcp: Some(Ok(mimic_core::mock::TcpPolicy::Relay)),
        matching: None,
        match_headers: None,
        discovery_until: None,
    })
    .await;
    let rep = send_http1(
        addr,
        b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rep.starts_with("HTTP/1.1 200"));
    let lines = wait_exchanges(&logs, 12).await;
    assert!(lines[11].get("mock").is_none());
    assert!(lines[11].get("mock_set").is_none());
}

#[tokio::test]
async fn mav_01_snapshot_restored_from_disk_serves_without_mock_set() {
    let logs = capture_logs();
    let mut metrics = Metrics::new("sidecar", "test");
    let (addr, snapshot, _mode) = mock_listener(&mut metrics).await;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state").join("egress.json");
    tokio::fs::create_dir(state.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&state, egress_set(0).to_json().unwrap())
        .await
        .unwrap();

    snapshot
        .restore(&state, 4 << 20, &EgressMetrics::default())
        .await;
    assert!(snapshot.etag().is_none());
    assert!(snapshot.current().is_some_and(|(_, set)| set.is_none()));

    let rep = send_http1(
        addr,
        b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rep.starts_with("HTTP/1.1 200"));
    let lines = wait_exchanges(&logs, 1).await;
    assert_eq!(lines[0]["mock"], "exact");
    assert!(lines[0].get("mock_set").is_none());
}

#[derive(Clone)]
enum ApiReply {
    Ok(String, Option<&'static str>),
    NotModified,
}

async fn start_fake_api(script: Arc<Mutex<VecDeque<ApiReply>>>) -> (SocketAddr, String) {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "controller ca".to_string());
    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let ca_cert = params.self_signed(&ca_key).unwrap();
    let ca_pem = ca_cert.pem();
    let issuer = Issuer::new(params, ca_key);

    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut srv_params = CertificateParams::default();
    srv_params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().unwrap())];
    let cert = srv_params.signed_by(&key, &issuer).unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(mimic_mesh_tls::ring_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.der().to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, script) = (acceptor.clone(), script.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = service_fn(move |_req: Request<Incoming>| {
                    let script = script.clone();
                    async move {
                        let reply = script
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or(ApiReply::NotModified);
                        let mut builder = Response::builder();
                        let body = match reply {
                            ApiReply::Ok(json, etag) => {
                                builder = builder.status(200);
                                if let Some(etag) = etag {
                                    builder = builder.header("etag", etag);
                                }
                                Full::new(Bytes::from(json))
                            }
                            ApiReply::NotModified => {
                                builder = builder.status(304);
                                Full::new(Bytes::new())
                            }
                        };
                        Ok::<_, std::convert::Infallible>(builder.body(body).unwrap())
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    (addr, ca_pem)
}

fn mock_set_info_lines(metrics: &Metrics) -> Vec<String> {
    metrics
        .encode()
        .lines()
        .filter(|line| line.starts_with("mimic_mock_set_info{"))
        .map(str::to_string)
        .collect()
}

fn total_pulls(metrics: &Metrics) -> u64 {
    metrics
        .encode()
        .lines()
        .filter(|line| line.starts_with("mimic_egress_pulls_total{"))
        .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

async fn wait_pulls(metrics: &Metrics, want: u64) {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while total_pulls(metrics) < want {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for settled pull"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

type Running = (
    tempfile::TempDir,
    Arc<Metrics>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
);

/// A puller of the fake API with this script, over a snapshot that `held` may fill first.
async fn start_puller(script: Vec<ApiReply>, held: Option<&str>) -> Running {
    let (addr, ca) = start_fake_api(Arc::new(Mutex::new(VecDeque::from(script)))).await;
    let dir = tempfile::tempdir().unwrap();
    let token_path = dir.path().join("token");
    tokio::fs::write(&token_path, "test-token").await.unwrap();

    let mut metrics = Metrics::new("sidecar", "test");
    let config = ModeConfig::default();
    let mode = ModeState::start(&config, &mut metrics).await;
    let snapshot = Snapshot::new(mode);
    if let Some(etag) = held {
        snapshot.load(egress_set(0), etag);
    }
    let egress_metrics = EgressMetrics::default();
    egress_metrics.register(&mut metrics);
    let metrics = Arc::new(metrics);

    let puller = Puller::new(
        EgressConfig {
            interval: Duration::from_millis(80),
            max_bytes: 1 << 20,
            timeout: Duration::from_secs(5),
            target: Some(Target {
                url: format!("https://{addr}"),
                ca,
                server_name: None,
                token_file: token_path,
                workload: "pay".to_string(),
            }),
            state_file: Default::default(),
        },
        egress_metrics,
        snapshot,
    )
    .unwrap()
    .unwrap();

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(puller.run(async move {
        let _ = stop_rx.await;
    }));
    (dir, metrics, stop_tx, task)
}

/// A `304` carries no body, so only its own branch can export the series of a snapshot that
/// was held before the first pull (here loaded, as a restore with an `ETag` would).
#[tokio::test]
async fn mav_02_not_modified_exports_the_series_of_the_held_snapshot() {
    let (_dir, metrics, stop_tx, task) =
        start_puller(vec![ApiReply::NotModified], Some("\"2-held\"")).await;
    assert!(mock_set_info_lines(&metrics).is_empty());
    wait_pulls(&metrics, 1).await;
    assert_eq!(
        mock_set_info_lines(&metrics),
        vec![r#"mimic_mock_set_info{etag="2-held"} 1"#]
    );
    let _ = stop_tx.send(());
    let _ = task.await;
}

#[tokio::test]
async fn mav_02_mock_set_info_tracks_active_etag_with_at_most_one_series_per_pod() {
    let set_json = egress_set(0).to_json().unwrap();
    let (_dir, metrics, stop_tx, task) = start_puller(
        vec![
            ApiReply::Ok(set_json.clone(), Some("\"2-aaa\"")),
            ApiReply::NotModified,
            ApiReply::Ok(set_json.clone(), Some("\"2-bbb\"")),
            ApiReply::Ok(set_json.clone(), Some("\"bad etag value\"")),
            ApiReply::Ok(set_json.clone(), Some("\"2-ccc\"")),
            ApiReply::Ok(set_json, None),
        ],
        None,
    )
    .await;
    assert!(mock_set_info_lines(&metrics).is_empty());

    wait_pulls(&metrics, 1).await;
    assert_eq!(
        mock_set_info_lines(&metrics),
        vec![r#"mimic_mock_set_info{etag="2-aaa"} 1"#]
    );

    wait_pulls(&metrics, 2).await;
    assert_eq!(
        mock_set_info_lines(&metrics),
        vec![r#"mimic_mock_set_info{etag="2-aaa"} 1"#]
    );

    wait_pulls(&metrics, 3).await;
    assert_eq!(
        mock_set_info_lines(&metrics),
        vec![r#"mimic_mock_set_info{etag="2-bbb"} 1"#]
    );

    wait_pulls(&metrics, 4).await;
    assert!(mock_set_info_lines(&metrics).is_empty());

    wait_pulls(&metrics, 5).await;
    assert_eq!(
        mock_set_info_lines(&metrics),
        vec![r#"mimic_mock_set_info{etag="2-ccc"} 1"#]
    );

    wait_pulls(&metrics, 6).await;
    assert!(mock_set_info_lines(&metrics).is_empty());

    let _ = stop_tx.send(());
    let _ = task.await;
}
