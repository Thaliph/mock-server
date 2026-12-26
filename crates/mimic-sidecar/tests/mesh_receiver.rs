//! MTL-16, MTL-17: inbound mesh receiver tests (`off` and `permissive` modes).
//!
//! Uses an in-process `listener::Shared` fixture with real `CertificateState`, a fake app, and a
//! `mimic-mesh-tls` caller (plus plain HTTP/TLS clients).

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mimic_core::mesh::identity::Identity;
use mimic_core::mesh::tls::TlsMode;
use mimic_mesh_tls::{Credentials, MeshKey};
use mimic_sidecar::discovery::Tap;
use mimic_sidecar::listener::{Direction, Shared, TunnelMetrics};
use mimic_sidecar::mesh::certificate::CertificateState;
use rustls::pki_types::ServerName;
use rustls::time_provider::DefaultTimeProvider;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

use crate::common::certificate_api::{Authority, IDENTITY, leaf, uri};
use crate::common::{capture_logs, closed_port};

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
    let cert_pem = authority.sign(&params, &key.public_key());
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
async fn mtl_16_mesh_http1_and_access_log_and_no_alpn_refused() {
    let logs = capture_logs();
    let authority = Authority::new();
    let server = creds_for(&authority, IDENTITY);
    let caller = creds_for(&authority, CART);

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

    let (inbound, shared) = spawn_receiver(app_addr, TlsMode::Permissive, server, None).await;

    let mut tls = connect_mesh(inbound, &caller, IDENTITY).await;
    tls.write_all(b"GET /hello HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    tls.read_to_end(&mut resp).await.unwrap();
    let text = String::from_utf8_lossy(&resp);
    assert!(text.starts_with("HTTP/1.1 200 OK"), "got: {text}");
    assert!(text.ends_with("ok"), "got: {text}");

    app.await.unwrap();
    let found = logs.lines().into_iter().find(|v| {
        v["message"] == "http exchange" && v["direction"] == "inbound" && v["path"] == "/hello"
    });
    let line = found.expect("inbound mesh access line");
    assert_eq!(line["mesh_tls"], serde_json::json!(true), "line: {line}");
    assert_eq!(line["peer"], serde_json::json!("shop/cart"), "line: {line}");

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
                let _ = s.write_all(b"GET /no-alpn HTTP/1.1\r\nHost: pay\r\n\r\n").await;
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
        Shared::new(vec![], TunnelMetrics::default(), Arc::new(move |_| Ok(dead)))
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
        "got: {text}"
    );
    assert!(text.contains("x-mimic-error: connect-failed"), "got: {text}");
    assert!(text.contains("x-mimic-endpoint:"), "got: {text}");
    assert!(text.contains("x-mimic-origin:"), "got: {text}");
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
    assert_eq!(&reply, b"OK");
    app.await.unwrap();
    shared.shutdown();
}

#[tokio::test]
async fn mtl_17_plain_app_tls_passes_through_unchanged() {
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
    assert_eq!(&reply, b"HI");
    app.await.unwrap();
    shared.shutdown();
}
