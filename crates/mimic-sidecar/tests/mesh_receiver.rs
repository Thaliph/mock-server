//! MTL-16, MTL-17: inbound mesh receiver tests (`off` and `permissive` modes).
//!
//! Uses an in-process `listener::Shared` fixture with real `CertificateState`, a fake app, and a
//! `mimic-mesh-tls` caller (plus plain HTTP/TLS/server-first clients).

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{CONNECTION, SEC_WEBSOCKET_ACCEPT, UPGRADE};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::mesh::identity::Identity;
use mimic_core::mesh::tls::TlsMode;
use mimic_mesh_tls::{Credentials, MeshKey};
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig, Tap};
use mimic_sidecar::listener::{Direction, Shared, TunnelMetrics};
use mimic_sidecar::mesh::certificate::CertificateState;
use rustls::pki_types::ServerName;
use rustls::time_provider::DefaultTimeProvider;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

#[path = "common/certificate_api.rs"]
mod certificate_api;
mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use crate::common::{capture_logs, closed_port};
use certificate_api::{Authority, IDENTITY, leaf, uri};

const CART: &str = "spiffe://cluster.local/ns/shop/app/cart";

fn clock() -> Arc<DefaultTimeProvider> {
    Arc::new(DefaultTimeProvider)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn creds_for(authority: &Authority, id: &str) -> Credentials {
    let key = MeshKey::generate().unwrap();
    let mut params = leaf(24 * 3600);
    params.subject_alt_names = vec![uri(id)];
    let cert_pem = authority.sign(&params, key.public_key());
    Credentials::accept(&key, &cert_pem, &authority.pem, now_secs()).unwrap()
}

async fn connect_mesh(
    addr: SocketAddr,
    caller: &Credentials,
    expected_id: &str,
) -> tokio_rustls::client::TlsStream<TcpStream> {
    let expected = BTreeSet::from([Identity::parse(expected_id).unwrap().application]);
    let cfg = Arc::new(caller.caller(expected, clock()).unwrap());
    let connector = TlsConnector::from(cfg);
    let tcp = TcpStream::connect(addr).await.unwrap();
    let name = ServerName::try_from("mimic.invalid").unwrap();
    connector.connect(name, tcp).await.unwrap()
}

async fn spawn_receiver(
    app_addr: SocketAddr,
    mode: TlsMode,
    server_creds: Credentials,
    tap: Option<Tap>,
) -> (SocketAddr, Arc<Shared>) {
    let cert_state = CertificateState::new(mode);
    cert_state.install_for_test(server_creds);
    let mut shared = Shared::new(
        vec![],
        TunnelMetrics::default(),
        Arc::new(move |_| Ok(app_addr)),
    )
    .with_mesh_certificate(cert_state)
    .with_mesh_tls(mode);
    if let Some(tap) = tap {
        shared = shared.with_discovery(tap);
    }
    let shared = Arc::new(shared);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    mimic_sidecar::listener::spawn_listener(listener, Direction::Inbound, shared.clone());
    (addr, shared)
}

#[tokio::test]
async fn mtl_16_mesh_http1_and_discovery_and_access_log_and_no_alpn_refused() {
    let logs = capture_logs();
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);
    let discovery = Discovery::start(&DiscoveryConfig::default(), Some("pay".into())).unwrap();

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        let (mut s, _) = app_listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = s.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("GET /hello HTTP/1.1"));
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
            .await
            .unwrap();
    });

    let (inbound, shared) =
        spawn_receiver(app_addr, TlsMode::Permissive, server, Some(discovery.tap())).await;

    let mut tls = connect_mesh(inbound, &caller, IDENTITY).await;
    tls.write_all(b"GET /hello HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    tls.read_to_end(&mut resp).await.unwrap();
    let text = String::from_utf8_lossy(&resp);
    assert!(
        text.starts_with("HTTP/1.1 200 OK"),
        "expected HTTP 200 response ({} bytes)",
        text.len()
    );
    assert!(
        text.ends_with("ok"),
        "expected ok body ({} bytes)",
        text.len()
    );

    app.await.unwrap();
    let line = logs
        .access_exactly(1)
        .await
        .into_iter()
        .find(|v| {
            v["message"] == "http exchange" && v["direction"] == "inbound" && v["path"] == "/hello"
        })
        .expect("inbound mesh access line");
    assert_eq!(line["mesh_tls"], serde_json::json!(true), "mesh_tls field");
    assert_eq!(line["peer"], serde_json::json!("shop/cart"), "peer field");

    // Discovery recorded the inbound exchange identically to a plain call.
    crate::common::until("discovery records mesh exchange", || {
        discovery.report().endpoints().iter().any(|ep| {
            ep.direction == mimic_core::discovery::report::Direction::Inbound
                && ep.template == "/hello"
        })
    })
    .await;

    // A caller offering no ALPN protocol must be refused after the handshake.
    let expected = BTreeSet::from([Identity::parse(IDENTITY).unwrap().application]);
    let mut no_alpn = caller.caller(expected, clock()).unwrap();
    no_alpn.alpn_protocols.clear();
    let tcp = TcpStream::connect(inbound).await.unwrap();
    let connector = TlsConnector::from(Arc::new(no_alpn));
    let name = ServerName::try_from("mimic.invalid").unwrap();
    let res = tokio::time::timeout(Duration::from_secs(3), async {
        match connector.connect(name, tcp).await {
            Err(_) => true,
            Ok(mut s) => {
                let _ = s
                    .write_all(b"GET /no-alpn HTTP/1.1\r\nHost: pay\r\n\r\n")
                    .await;
                let mut buf = [0u8; 64];
                !matches!(s.read(&mut buf).await, Ok(n) if n > 0)
            }
        }
    })
    .await
    .expect("no-ALPN caller closed promptly");
    assert!(res, "no-ALPN caller must not reach app");

    shared.shutdown();
}

#[tokio::test]
async fn mtl_16_mesh_h2c_and_grpc_work() {
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        let (tcp, _) = app_listener.accept().await.unwrap();
        let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
            let mut resp = Response::new(Full::new(Bytes::from_static(b"grpc-ok")));
            resp.headers_mut().insert(
                "content-type",
                req.headers()
                    .get("content-type")
                    .cloned()
                    .unwrap_or_else(|| "application/grpc".parse().unwrap()),
            );
            resp.headers_mut()
                .insert("grpc-status", "0".parse().unwrap());
            Ok::<_, Infallible>(resp)
        });
        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(tcp), svc)
            .await;
    });

    let (inbound, shared) = spawn_receiver(app_addr, TlsMode::Permissive, server, None).await;
    let tls = connect_mesh(inbound, &caller, IDENTITY).await;
    let (mut sender, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    let conn_task = tokio::spawn(conn);
    let req = Request::builder()
        .method("POST")
        .uri("http://pay/pkg.Svc/Call")
        .header("content-type", "application/grpc")
        .body(Full::new(Bytes::from_static(b"\x00\x00\x00\x00\x00")))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "h2c/gRPC status");
    assert_eq!(
        resp.headers()
            .get("grpc-status")
            .and_then(|v| v.to_str().ok()),
        Some("0"),
        "grpc-status header"
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"grpc-ok", "h2c/gRPC body");
    drop(sender);
    let _ = conn_task.await;
    app.abort();
    shared.shutdown();
}

#[tokio::test]
async fn mtl_16_mesh_websocket_upgrade_works() {
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        let (mut s, _) = app_listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = s.read(&mut buf).await.unwrap();
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\n{}: websocket\r\n{}: Upgrade\r\n{}: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
            UPGRADE, CONNECTION, SEC_WEBSOCKET_ACCEPT
        );
        s.write_all(resp.as_bytes()).await.unwrap();
        let mut msg = [0u8; 4];
        s.read_exact(&mut msg).await.unwrap();
        s.write_all(&msg).await.unwrap();
    });

    let (inbound, shared) = spawn_receiver(app_addr, TlsMode::Permissive, server, None).await;
    let mut tls = connect_mesh(inbound, &caller, IDENTITY).await;
    let req = "GET /ws HTTP/1.1\r\nHost: pay\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    tls.write_all(req.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut tmp = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        tls.read_exact(&mut tmp).await.unwrap();
        head.push(tmp[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101 Switching Protocols"),
        "expected 101 upgrade ({} bytes)",
        head.len()
    );
    tls.write_all(b"ping").await.unwrap();
    let mut echoed = [0u8; 4];
    tls.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"ping", "websocket tunnel echo");
    app.await.unwrap();
    shared.shutdown();
}

#[tokio::test]
async fn mtl_16_mesh_connect_failed_answers_503_inside_tls() {
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);
    let dead = closed_port().await;

    let cert_state = CertificateState::new(TlsMode::Permissive);
    cert_state.install_for_test(server);
    let dir = tempfile::tempdir().unwrap();
    let mesh = crate::common::admission::from_env(dir.path(), &[("MIMIC_MESH", "on")]);
    let shared = Arc::new(
        Shared::new(
            vec![],
            TunnelMetrics::default(),
            Arc::new(move |_| Ok(dead)),
        )
        .with_mesh(mesh)
        .with_mesh_certificate(cert_state)
        .with_mesh_tls(TlsMode::Permissive),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let inbound = listener.local_addr().unwrap();
    mimic_sidecar::listener::spawn_listener(listener, Direction::Inbound, shared.clone());

    let mut tls = connect_mesh(inbound, &caller, IDENTITY).await;
    tls.write_all(b"GET /down HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    let _ = tls.read_to_end(&mut resp).await;
    let text = String::from_utf8_lossy(&resp);
    assert!(
        text.starts_with("HTTP/1.1 503 Service Unavailable"),
        "expected HTTP 503 response ({} bytes)",
        text.len()
    );
    assert!(
        text.contains("x-mimic-error: connect-failed"),
        "missing x-mimic-error header"
    );
    assert!(
        text.contains("x-mimic-endpoint:"),
        "missing x-mimic-endpoint header"
    );
    assert!(
        text.contains("x-mimic-origin:"),
        "missing x-mimic-origin header"
    );
    shared.shutdown();
}

#[tokio::test]
async fn mtl_16_mesh_app_tls_inside_mesh_passes_through() {
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);
    let inner_hello: Vec<u8> = vec![
        0x16, 0x03, 0x01, 0x00, 0x3b, 0x01, 0x00, 0x00, 0x37, 0x03, 0x03, 0x22, 0x22, 0x22, 0x22,
        0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22,
        0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x00, 0x00,
        0x02, 0x13, 0x01, 0x01, 0x00, 0x00, 0x0c, 0x00, 0x10, 0x00, 0x08, 0x00, 0x06, 0x02, b'h',
        b'2', 0x00, 0x00, 0x00,
    ];
    let expected_inner = inner_hello.clone();

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        let (mut s, _) = app_listener.accept().await.unwrap();
        let mut buf = vec![0u8; expected_inner.len()];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, expected_inner, "app sees inner TLS bytes unchanged");
        s.write_all(b"OK").await.unwrap();
    });

    let (inbound, shared) = spawn_receiver(app_addr, TlsMode::Permissive, server, None).await;
    let mut tls = connect_mesh(inbound, &caller, IDENTITY).await;
    tls.write_all(&inner_hello).await.unwrap();
    let mut reply = [0u8; 2];
    tls.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"OK", "inner TLS reply");
    app.await.unwrap();
    shared.shutdown();
}

#[tokio::test]
async fn mtl_16_mesh_server_first_works_in_permissive() {
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        let (mut s, _) = app_listener.accept().await.unwrap();
        s.write_all(b"220 ready\r\n").await.unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"HELO", "app receives reply after banner");
        s.write_all(b"250 ok\r\n").await.unwrap();
    });

    let (inbound, shared) = spawn_receiver(app_addr, TlsMode::Permissive, server, None).await;
    let mut tls = connect_mesh(inbound, &caller, IDENTITY).await;
    let mut banner = [0u8; 11];
    tls.read_exact(&mut banner).await.unwrap();
    assert_eq!(&banner, b"220 ready\r\n", "banner inside mTLS");
    tls.write_all(b"HELO").await.unwrap();
    let mut reply = [0u8; 8];
    tls.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"250 ok\r\n", "reply after banner");
    app.await.unwrap();
    shared.shutdown();
}

#[tokio::test]
async fn mtl_17_plain_app_tls_and_server_first_pass_through_unchanged() {
    for mode in [TlsMode::Off, TlsMode::Permissive] {
        let authority = Authority::new();
        let server = creds_for(&authority, IDENTITY);

        // Plain server-first protocol does not deadlock in off or permissive.
        let banner_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let banner_addr = banner_listener.local_addr().unwrap();
        let banner_app = tokio::spawn(async move {
            let (mut s, _) = banner_listener.accept().await.unwrap();
            s.write_all(b"SSH-2.0\r\n").await.unwrap();
            let mut reply = [0u8; 2];
            s.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"ok", "server-first reply");
        });
        let (banner_in, banner_shared) = spawn_receiver(banner_addr, mode, server, None).await;
        let mut plain_client = TcpStream::connect(banner_in).await.unwrap();
        let mut got = [0u8; 9];
        tokio::time::timeout(Duration::from_secs(3), plain_client.read_exact(&mut got))
            .await
            .expect("plain banner arrives promptly")
            .unwrap();
        assert_eq!(&got, b"SSH-2.0\r\n", "plain banner bytes");
        plain_client.write_all(b"ok").await.unwrap();
        banner_app.await.unwrap();
        banner_shared.shutdown();
    }

    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let app_hello: Vec<u8> = vec![
        0x16, 0x03, 0x01, 0x00, 0x3b, 0x01, 0x00, 0x00, 0x37, 0x03, 0x03, 0x11, 0x11, 0x11, 0x11,
        0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11,
        0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x00, 0x00,
        0x02, 0x13, 0x01, 0x01, 0x00, 0x00, 0x0c, 0x00, 0x10, 0x00, 0x08, 0x00, 0x06, 0x02, b'h',
        b'2', 0x00, 0x00, 0x00,
    ];
    let expected = app_hello.clone();

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        let (mut s, _) = app_listener.accept().await.unwrap();
        let mut buf = vec![0u8; expected.len()];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, expected, "app sees original ClientHello byte for byte");
        s.write_all(b"HI").await.unwrap();
    });

    let (inbound, shared) = spawn_receiver(app_addr, TlsMode::Permissive, server, None).await;
    let mut s = TcpStream::connect(inbound).await.unwrap();
    s.write_all(&app_hello).await.unwrap();
    let mut reply = [0u8; 2];
    s.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"HI", "app TLS reply");
    app.await.unwrap();
    shared.shutdown();
}

/// Builds a real TLS 1.3 ClientHello offering ALPN `mimic-mesh/1` so `rustls::ServerConnection`
/// accepts it and holds the handshake slot waiting for Certificate/Finished (MTL-18, MTL-22).
fn real_mesh_client_hello(caller: &Credentials, expected_id: &str) -> Vec<u8> {
    let expected = BTreeSet::from([Identity::parse(expected_id).unwrap().application]);
    let cfg = Arc::new(caller.caller(expected, clock()).unwrap());
    let name = ServerName::try_from("mimic.invalid").unwrap();
    let mut conn = rustls::ClientConnection::new(cfg, name).unwrap();
    let mut hello = Vec::new();
    conn.write_tls(&mut hello).unwrap();
    hello
}

async fn connect_from_ip(local_ip: &str, remote: SocketAddr) -> TcpStream {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    let bind: SocketAddr = format!("{local_ip}:0").parse().unwrap();
    socket.bind(bind).unwrap();
    socket.connect(remote).await.unwrap()
}

fn counter_value(text: &str, prefix: &str) -> u64 {
    text.lines()
        .find_map(|line| {
            line.strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix(' '))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

fn scrape(metrics: &mimic_runtime::metrics::Metrics) -> String {
    metrics.encode()
}

fn is_reset_or_eof(res: &std::io::Result<usize>) -> bool {
    match res {
        Ok(0) => true,
        Err(e) => matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
        ),
        Ok(_) => false,
    }
}

async fn spawn_receiver_with_metrics(
    app_addr: SocketAddr,
    mode: TlsMode,
    server_creds: Credentials,
) -> (SocketAddr, Arc<Shared>, mimic_runtime::metrics::Metrics) {
    let mut metrics = mimic_runtime::metrics::Metrics::new("sidecar", "test");
    let cert_state = CertificateState::new(mode);
    cert_state.install_for_test(server_creds);
    let receiver = mimic_sidecar::mesh::receiver::ReceiverState::new();
    receiver.register(&mut metrics);
    let shared = Arc::new(
        Shared::new(
            vec![],
            TunnelMetrics::default(),
            Arc::new(move |_| Ok(app_addr)),
        )
        .with_max_connections(2048)
        .with_mesh_certificate(cert_state)
        .with_mesh_receiver(receiver)
        .with_mesh_tls(mode),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    mimic_sidecar::listener::spawn_listener(listener, Direction::Inbound, shared.clone());
    (addr, shared, metrics)
}

#[tokio::test]
async fn mtl_18_off_immediate_permissive_hold_and_late_client_hello() {
    let authority = Authority::new();
    let caller = creds_for(&authority, CART);
    let hello = real_mesh_client_hello(&caller, IDENTITY);

    // 1. In `off`, silent plain client gets server-first banner in < 250 ms.
    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        let (mut s, _) = app_listener.accept().await.unwrap();
        s.write_all(b"220 ready\r\n").await.unwrap();
        let mut buf = [0u8; 16];
        let _ = s.read(&mut buf).await;
    });
    let (inbound, shared, metrics) =
        spawn_receiver_with_metrics(app_addr, TlsMode::Off, creds_for(&authority, IDENTITY)).await;
    let t0 = std::time::Instant::now();
    let mut s = TcpStream::connect(inbound).await.unwrap();
    let mut banner = [0u8; 11];
    s.read_exact(&mut banner).await.unwrap();
    let elapsed_off = t0.elapsed();
    assert_eq!(&banner, b"220 ready\r\n");
    assert!(
        elapsed_off < Duration::from_millis(250),
        "off banner took {elapsed_off:?}"
    );
    drop(s);
    app.await.unwrap();
    crate::common::until("off plain count recorded", || {
        counter_value(
            &scrape(&metrics),
            "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"plain\"}",
        ) == 1
    })
    .await;
    shared.shutdown();

    // 2. In `permissive`, silent plain client gets banner in [100 ms, 300 ms), and a client
    //    that sends first gets its answer immediately (< 100 ms).
    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut s, _) = app_listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                s.write_all(b"220 ready\r\n").await.unwrap();
                if let Ok(n) = s.read(&mut buf).await
                    && n > 0
                {
                    let _ = s.write_all(b"OK\r\n").await;
                }
            });
        }
    });
    let (inbound, shared, _) = spawn_receiver_with_metrics(
        app_addr,
        TlsMode::Permissive,
        creds_for(&authority, IDENTITY),
    )
    .await;
    let t0 = std::time::Instant::now();
    let mut s = TcpStream::connect(inbound).await.unwrap();
    let mut banner = [0u8; 11];
    s.read_exact(&mut banner).await.unwrap();
    let elapsed_perm = t0.elapsed();
    assert_eq!(&banner, b"220 ready\r\n");
    assert!(
        elapsed_perm >= Duration::from_millis(95) && elapsed_perm < Duration::from_millis(300),
        "permissive banner took {elapsed_perm:?}"
    );
    drop(s);

    // Client-first plain HTTP request gets its answer without waiting for the 100 ms hold.
    let app_http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_http_addr = app_http_listener.local_addr().unwrap();
    let app_http = tokio::spawn(async move {
        let (mut s, _) = app_http_listener.accept().await.unwrap();
        let mut buf = [0u8; 256];
        let _ = s.read(&mut buf).await.unwrap();
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
            .await
            .unwrap();
    });
    let (inbound_http, shared_http, _) = spawn_receiver_with_metrics(
        app_http_addr,
        TlsMode::Permissive,
        creds_for(&authority, IDENTITY),
    )
    .await;
    let t0 = std::time::Instant::now();
    let mut s = TcpStream::connect(inbound_http).await.unwrap();
    s.write_all(b"GET /fast HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).await.unwrap();
    assert!(resp.starts_with(b"HTTP/1.1 200 OK"));
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "client-first permissive took {:?}",
        t0.elapsed()
    );
    app_http.await.unwrap();
    shared_http.shutdown();
    app.abort();
    shared.shutdown();

    // 3. Late ClientHello 300 ms after accept gets reset and counts failed/late in both modes;
    //    no byte of the app is sent twice.
    for mode in [TlsMode::Off, TlsMode::Permissive] {
        let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app_addr = app_listener.local_addr().unwrap();
        let app = tokio::spawn(async move {
            let (mut s, _) = app_listener.accept().await.unwrap();
            s.write_all(b"220 banner\r\n").await.unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
            let _ = s.write_all(b"220 tail\r\n").await;
            let mut buf = [0u8; 16];
            let _ = s.read(&mut buf).await;
        });
        let (inbound, shared, metrics) =
            spawn_receiver_with_metrics(app_addr, mode, creds_for(&authority, IDENTITY)).await;
        let mut s = TcpStream::connect(inbound).await.unwrap();
        let mut banner = [0u8; 12];
        s.read_exact(&mut banner).await.unwrap();
        assert_eq!(&banner, b"220 banner\r\n");
        tokio::time::sleep(Duration::from_millis(300)).await;
        s.write_all(&hello).await.unwrap();
        let mut rest = Vec::new();
        let read_res = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut rest))
            .await
            .expect("late ClientHello closed promptly");
        assert!(
            !rest.windows(12).any(|w| w == b"220 banner\r\n"),
            "{mode:?}: banner sent twice"
        );
        assert!(
            matches!(read_res, Ok(0)) || read_res.is_err(),
            "{mode:?}: expected reset/close, got {read_res:?} with {rest:?}"
        );
        crate::common::until("late metric recorded", || {
            let text = scrape(&metrics);
            counter_value(
                &text,
                "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"late\"}",
            ) == 1
        })
        .await;
        let text = scrape(&metrics);
        assert_eq!(
            counter_value(
                &text,
                "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"failed\"}"
            ),
            1,
            "{mode:?}: failed connection count"
        );
        app.abort();
        shared.shutdown();
    }
}

#[tokio::test]
async fn mtl_18_permissive_delayed_mesh_peer_works() {
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        let (mut s, _) = app_listener.accept().await.unwrap();
        s.write_all(b"BANNER\r\n").await.unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"PING");
        s.write_all(b"PONG").await.unwrap();
    });

    let (inbound, shared, metrics) =
        spawn_receiver_with_metrics(app_addr, TlsMode::Permissive, server).await;

    // 300 ms one-way delay relay including TCP handshake: wait for the client's first flight
    // (ClientHello), delay 300 ms, then connect to `inbound` and deliver it immediately so
    // `accept()` and the ClientHello arrive together as on a real 300 ms link.
    let delay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let delay_addr = delay_listener.local_addr().unwrap();
    let relay = tokio::spawn(async move {
        let (mut c, _) = delay_listener.accept().await.unwrap();
        let mut first = [0u8; 4096];
        let n = c.read(&mut first).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut s = TcpStream::connect(inbound).await.unwrap();
        s.write_all(&first[..n]).await.unwrap();
        let (mut cr, mut cw) = c.split();
        let (mut sr, mut sw) = s.split();
        let c2s = async {
            let mut buf = [0u8; 4096];
            loop {
                let n = cr.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                sw.write_all(&buf[..n]).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let s2c = async {
            let mut buf = [0u8; 4096];
            loop {
                let n = sr.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                cw.write_all(&buf[..n]).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let _ = tokio::join!(c2s, s2c);
    });

    let expected = BTreeSet::from([Identity::parse(IDENTITY).unwrap().application]);
    let cfg = Arc::new(caller.caller(expected, clock()).unwrap());
    let connector = TlsConnector::from(cfg);
    let tcp = TcpStream::connect(delay_addr).await.unwrap();
    let name = ServerName::try_from("mimic.invalid").unwrap();
    let mut tls = tokio::time::timeout(Duration::from_secs(5), connector.connect(name, tcp))
        .await
        .expect("delayed mesh handshake finished within 5 s")
        .unwrap();
    let mut banner = [0u8; 8];
    tls.read_exact(&mut banner).await.unwrap();
    assert_eq!(&banner, b"BANNER\r\n");
    tls.write_all(b"PING").await.unwrap();
    let mut pong = [0u8; 4];
    tls.read_exact(&mut pong).await.unwrap();
    assert_eq!(&pong, b"PONG");
    drop(tls);
    app.await.unwrap();
    relay.abort();
    assert_eq!(
        counter_value(
            &scrape(&metrics),
            "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"mtls\"}"
        ),
        1
    );
    shared.shutdown();
}

#[tokio::test]
async fn mtl_22_handshake_slot_limits_and_timeout_and_early_close() {
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);
    let hello = real_mesh_client_hello(&caller, IDENTITY);

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = app_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                if let Ok(n) = s.read(&mut buf).await
                    && n > 0
                {
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                        )
                        .await;
                }
            });
        }
    });

    let (inbound, shared, metrics) =
        spawn_receiver_with_metrics(app_addr, TlsMode::Permissive, server).await;

    // Open 16 stalled whole-ClientHello connections from each of 17 loopback addresses (272 total).
    // 256 hold slots; 16 get reset with reason="limit".
    let mut held = Vec::with_capacity(272);
    for ip_idx in 1..=17u8 {
        let ip = format!("127.0.0.{ip_idx}");
        for _ in 0..16 {
            let mut s = connect_from_ip(&ip, inbound).await;
            s.write_all(&hello).await.unwrap();
            held.push(s);
        }
    }

    // Wait briefly for all 272 handshakes to be registered/rejected.
    crate::common::until("16 connections rejected with limit", || {
        counter_value(
            &scrape(&metrics),
            "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"limit\"}",
        ) >= 16
    })
    .await;
    assert_eq!(
        counter_value(
            &scrape(&metrics),
            "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"limit\"}",
        ),
        16
    );

    // While all 256 slots are full, a valid peer on a new address (127.0.0.18) gets reset.
    let mut blocked = connect_from_ip("127.0.0.18", inbound).await;
    blocked.write_all(&hello).await.unwrap();
    let mut tmp = [0u8; 4096];
    let res = tokio::time::timeout(Duration::from_secs(1), blocked.read(&mut tmp))
        .await
        .expect("overflow peer reset promptly");
    assert!(
        is_reset_or_eof(&res),
        "expected reset while full, got {res:?}"
    );
    drop(blocked);

    // Close one of the 256 held connections before 5 s ends; it must free a slot so a valid peer
    // succeeds immediately.
    drop(held.remove(0));
    crate::common::until("early close frees slot as protocol failure", || {
        let m = scrape(&metrics);
        counter_value(
            &m,
            "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"protocol\"}",
        ) >= 1
    })
    .await;

    let mut tls = connect_mesh(inbound, &caller, IDENTITY).await;
    tls.write_all(b"GET /slot HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    tls.read_to_end(&mut resp).await.unwrap();
    assert!(resp.starts_with(b"HTTP/1.1 200 OK"));
    drop(tls);

    // Wait for the remaining 255 held handshakes to time out within 6 s.
    crate::common::until("255 handshakes timed out", || {
        let m = scrape(&metrics);
        counter_value(
            &m,
            "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"timeout\"}",
        ) == 255
    })
    .await;
    drop(held);
    app.abort();
    shared.shutdown();
}

#[tokio::test]
async fn mtl_22_half_client_hello_takes_no_slot_and_stays_open_past_6s() {
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);
    let full = real_mesh_client_hello(&caller, IDENTITY);
    let half_hello = &full[..20];

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = app_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                if let Ok(n) = s.read(&mut buf).await
                    && n > 0
                {
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                        )
                        .await;
                }
            });
        }
    });

    let (inbound, shared, metrics) =
        spawn_receiver_with_metrics(app_addr, TlsMode::Permissive, server).await;

    // 300 half-ClientHello connections (> 256 slot cap) take no handshake slot.
    let mut halves = Vec::with_capacity(300);
    for i in 0..300usize {
        let ip = format!("127.0.0.{}", (i % 10) + 1);
        let mut s = connect_from_ip(&ip, inbound).await;
        s.write_all(half_hello).await.unwrap();
        halves.push(s);
    }

    // Valid peer is served in < 1 s while all 300 half-ClientHello connections are open.
    let t0 = std::time::Instant::now();
    let mut tls = connect_mesh(inbound, &caller, IDENTITY).await;
    tls.write_all(b"GET /half HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    tls.read_to_end(&mut resp).await.unwrap();
    assert!(resp.starts_with(b"HTTP/1.1 200 OK"));
    assert!(t0.elapsed() < Duration::from_secs(1));
    drop(tls);

    // Wait 6.2 s: in `permissive`, half-ClientHello connections must remain open (no reset/timeout).
    tokio::time::sleep(Duration::from_millis(6200)).await;
    assert_eq!(
        counter_value(
            &scrape(&metrics),
            "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"timeout\"}"
        ),
        0
    );
    assert_eq!(
        counter_value(
            &scrape(&metrics),
            "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"limit\"}"
        ),
        0
    );
    drop(halves);
    app.abort();
    shared.shutdown();
}

#[tokio::test]
async fn mtl_22_ten_ip_whole_hello_flood_serves_valid_peer_under_limit() {
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);
    let hello = real_mesh_client_hello(&caller, IDENTITY);

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = app_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                if let Ok(n) = s.read(&mut buf).await
                    && n > 0
                {
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                        )
                        .await;
                }
            });
        }
    });

    let (inbound, shared, metrics) =
        spawn_receiver_with_metrics(app_addr, TlsMode::Permissive, server).await;

    // 1000 whole-ClientHello connections from 10 source IPs (100 per IP).
    // Only 16 per IP (160 total) hold slots; the other 840 are reset with reason="limit".
    let mut held = Vec::with_capacity(160);
    for ip_idx in 1..=10u8 {
        let ip = format!("127.0.0.{ip_idx}");
        for j in 0..100usize {
            let mut s = connect_from_ip(&ip, inbound).await;
            s.write_all(&hello).await.unwrap();
            if j < 16 {
                held.push(s);
            } else {
                drop(s);
            }
        }
    }

    crate::common::until("840 flood connections rejected with limit", || {
        counter_value(
            &scrape(&metrics),
            "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"limit\"}",
        ) >= 840
    })
    .await;

    // Valid peer from an 11th address is served in < 1 s during the flood.
    let t0 = std::time::Instant::now();
    let expected = BTreeSet::from([Identity::parse(IDENTITY).unwrap().application]);
    let cfg = Arc::new(caller.caller(expected, clock()).unwrap());
    let tcp = connect_from_ip("127.0.0.11", inbound).await;
    let mut tls = TlsConnector::from(cfg)
        .connect(ServerName::try_from("mimic.invalid").unwrap(), tcp)
        .await
        .unwrap();
    tls.write_all(b"GET /flood HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    tls.read_to_end(&mut resp).await.unwrap();
    assert!(resp.starts_with(b"HTTP/1.1 200 OK"));
    assert!(t0.elapsed() < Duration::from_secs(1));
    drop(tls);
    drop(held);
    app.abort();
    shared.shutdown();
}
