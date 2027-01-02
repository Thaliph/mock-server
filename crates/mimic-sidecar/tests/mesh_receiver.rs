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
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig, Tap};
use mimic_sidecar::listener::{Direction, Shared, TunnelMetrics};
use mimic_sidecar::mesh::certificate::CertificateState;
use mimic_sidecar::mesh::{MeshConfig, MeshState, MeshTlsSignals};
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

use crate::common::admission::from_env;
use crate::common::{capture_logs, closed_port, no_poll_after_the_end};
use certificate_api::{Authority, IDENTITY, leaf};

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
    let cert_pem = authority.sign(&leaf(id, 24 * 3600), key.public_key());
    Credentials::accept(&key, &cert_pem, &authority.pem, now_secs()).unwrap()
}

/// A caller that trusts the receiver of `authority`, with a certificate of a root that the receiver
/// does not know.
fn untrusted_creds(authority: &Authority) -> Credentials {
    let other = Authority::new();
    let key = MeshKey::generate().unwrap();
    let cert = other.sign(&leaf(CART, 24 * 3600), key.public_key());
    let roots = format!("{}\n{}", authority.pem, other.pem);
    Credentials::accept(&key, &cert, &roots, now_secs()).unwrap()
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

/// The receiver in front of an app: the defaults are [`Rig::new`].
struct Rig {
    mode: TlsMode,
    stall: Duration,
    plain_ports: Vec<u16>,
    tap: Option<Tap>,
    credentials: Credentials,
    /// The state of the mesh. It gives the mode, in place of `mode`.
    mesh: Option<MeshState>,
}

/// A [`Rig`] that accepts connections at `addr`.
struct Running {
    addr: SocketAddr,
    shared: Arc<Shared>,
    metrics: Metrics,
    certificate: CertificateState,
}

impl Rig {
    /// The receiver of [`IDENTITY`], with a certificate of `authority`.
    fn new(mode: TlsMode, authority: &Authority) -> Rig {
        Rig {
            mode,
            stall: Duration::from_secs(30),
            plain_ports: Vec::new(),
            tap: None,
            credentials: creds_for(authority, IDENTITY),
            mesh: None,
        }
    }

    async fn spawn(self, app: SocketAddr) -> Running {
        let mut metrics = Metrics::new("sidecar", "test");
        let certificate = CertificateState::new(self.mode);
        certificate.install_for_test(self.credentials);
        let signals = match &self.mesh {
            Some(mesh) => mesh.tls_signals().clone(),
            None => MeshTlsSignals::default(),
        };
        signals.register(&mut metrics);
        let dst = Arc::new(move |_: &TcpStream| Ok(app));
        let mut shared = Shared::new(vec![], TunnelMetrics::default(), dst)
            .with_max_connections(2048)
            .with_detect_stall(self.stall)
            .with_mesh_certificate(certificate.clone())
            .with_mesh_tls_signals(signals)
            .with_mesh_tls(self.mode)
            .with_mesh_plain_ports(self.plain_ports);
        if let Some(tap) = self.tap {
            shared = shared.with_discovery(tap);
        }
        if let Some(mesh) = self.mesh {
            shared = shared.with_mesh(mesh);
        }
        let shared = Arc::new(shared);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        mimic_sidecar::listener::spawn_listener(listener, Direction::Inbound, shared.clone());
        Running {
            addr,
            shared,
            metrics,
            certificate,
        }
    }
}

#[tokio::test]
async fn mtl_16_mesh_http1_and_discovery_and_access_log_and_no_alpn_refused() {
    let logs = capture_logs();
    let authority = Authority::new();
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

    let Running {
        addr: inbound,
        shared,
        ..
    } = Rig {
        tap: Some(discovery.tap()),
        ..Rig::new(TlsMode::Permissive, &authority)
    }
    .spawn(app_addr)
    .await;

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
async fn mtl_16_each_connection_uses_the_one_configuration_of_the_last_certificate() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let (old, new) = (Authority::new(), Authority::new());
    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let Running {
        addr,
        shared,
        certificate,
        ..
    } = Rig::new(TlsMode::Permissive, &old).spawn(app_addr).await;

    // Two handshakes that do not end: each one holds the configuration.
    let config = certificate.held().unwrap().receiver.unwrap();
    let before = Arc::strong_count(&config);
    let hello = real_mesh_client_hello(&creds_for(&old, CART), IDENTITY);
    let mut open = Vec::new();
    for _ in 0..2 {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&hello).await.unwrap();
        open.push(client);
    }
    crate::common::until("two handshakes with this configuration", || {
        Arc::strong_count(&config) >= before + 2
    })
    .await;

    // The next connection has the key and the roots of the new certificate.
    certificate.install_for_test(creds_for(&new, IDENTITY));
    let next = certificate.held().unwrap().receiver.unwrap();
    assert!(!Arc::ptr_eq(&config, &next));
    connect_mesh(addr, &creds_for(&new, CART), IDENTITY).await;
    shared.shutdown();
}

#[tokio::test]
async fn mtl_16_mesh_h2c_and_grpc_work() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let authority = Authority::new();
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

    let Running {
        addr: inbound,
        shared,
        ..
    } = Rig::new(TlsMode::Permissive, &authority)
        .spawn(app_addr)
        .await;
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
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let authority = Authority::new();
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

    let Running {
        addr: inbound,
        shared,
        ..
    } = Rig::new(TlsMode::Permissive, &authority)
        .spawn(app_addr)
        .await;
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
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let authority = Authority::new();
    let caller = creds_for(&authority, CART);
    let dead = closed_port().await;
    let dir = tempfile::tempdir().unwrap();
    let mode = [("MIMIC_MESH_TLS", "permissive")];
    let Running {
        addr: inbound,
        shared,
        ..
    } = Rig {
        mesh: Some(from_env(dir.path(), &mode)),
        ..Rig::new(TlsMode::Permissive, &authority)
    }
    .spawn(dead)
    .await;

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
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let authority = Authority::new();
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

    let Running {
        addr: inbound,
        shared,
        ..
    } = Rig::new(TlsMode::Permissive, &authority)
        .spawn(app_addr)
        .await;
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
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let authority = Authority::new();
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

    let Running {
        addr: inbound,
        shared,
        ..
    } = Rig::new(TlsMode::Permissive, &authority)
        .spawn(app_addr)
        .await;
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
async fn mtl_16_a_failed_handshake_is_a_reset_on_the_two_sides() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let hello = real_mesh_client_hello(&creds_for(&Authority::new(), CART), IDENTITY);
    for mode in [TlsMode::Off, TlsMode::Permissive] {
        let app = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dst = app.local_addr().unwrap();
        // No certificate yet: each handshake fails.
        let f = crate::common::fixture_configured(
            Direction::Inbound,
            move |_| Some(dst),
            move |shared| {
                shared
                    .with_mesh_certificate(CertificateState::new(mode))
                    .with_mesh_tls(mode)
            },
        )
        .await;
        let mut client = TcpStream::connect(f.addr).await.unwrap();
        let (mut app, _) = app.accept().await.unwrap();
        client.write_all(&hello).await.unwrap();
        for side in [&mut client, &mut app] {
            let read = tokio::time::timeout(Duration::from_secs(3), side.read(&mut [0u8; 1])).await;
            let kind = read.expect("an end in time").map_err(|e| e.kind());
            assert_eq!(kind, Err(std::io::ErrorKind::ConnectionReset), "{mode:?}");
        }
    }
}

#[tokio::test]
async fn mtl_16_a_refused_certificate_gets_an_alert_then_a_reset() {
    let _logs = capture_logs();
    let authority = Authority::new();
    let caller = untrusted_creds(&authority);
    for mode in [TlsMode::Off, TlsMode::Permissive, TlsMode::Strict] {
        let app = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let Running {
            addr: inbound,
            shared: _shared,
            ..
        } = Rig::new(mode, &authority)
            .spawn(app.local_addr().unwrap())
            .await;
        let expected = BTreeSet::from([Identity::parse(IDENTITY).unwrap().application]);
        let config = Arc::new(caller.caller(expected, clock()).unwrap());
        let name = ServerName::try_from("mimic.invalid").unwrap();
        let mut tls = rustls::ClientConnection::new(config, name).unwrap();
        let mut tcp = TcpStream::connect(inbound).await.unwrap();
        let mut alert = None;
        let end = loop {
            let mut out = Vec::new();
            while tls.wants_write() {
                tls.write_tls(&mut out).unwrap();
            }
            tcp.write_all(&out).await.unwrap();
            let mut buf = [0u8; 4096];
            let read = tokio::time::timeout(Duration::from_secs(3), tcp.read(&mut buf)).await;
            match read.expect("an end in time") {
                Ok(0) => break None,
                Ok(n) => {
                    let mut bytes = &buf[..n];
                    while !bytes.is_empty() {
                        tls.read_tls(&mut bytes).unwrap();
                        if let Err(e) = tls.process_new_packets() {
                            alert = Some(e);
                        }
                    }
                }
                Err(e) => break Some(e.kind()),
            }
        };
        let refused = rustls::Error::AlertReceived(rustls::AlertDescription::CertificateUnknown);
        assert_eq!(alert, Some(refused), "{mode:?}");
        assert_eq!(end, Some(std::io::ErrorKind::ConnectionReset), "{mode:?}");
    }
}

#[tokio::test]
async fn mtl_17_a_server_first_app_answers_a_plain_client() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    for mode in [TlsMode::Off, TlsMode::Permissive] {
        let authority = Authority::new();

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
        let Running {
            addr: banner_in,
            shared: banner_shared,
            ..
        } = Rig::new(mode, &authority).spawn(banner_addr).await;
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
}

#[tokio::test]
async fn mtl_17_the_tls_of_the_app_reaches_it_unchanged() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let authority = Authority::new();
    let caller = creds_for(&authority, CART);
    let expected = BTreeSet::from([Identity::parse(IDENTITY).unwrap().application]);
    for mode in [TlsMode::Off, TlsMode::Permissive] {
        for alpn in [
            &[&b"h2"[..]][..],
            &[b"http/1.1"],
            &[b"h2", b"http/1.1"],
            &[],
        ] {
            let mut config = caller.caller(expected.clone(), clock()).unwrap();
            config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
            let hello = client_hello(config);
            let app = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let Running {
                addr: inbound,
                shared,
                ..
            } = Rig::new(mode, &authority)
                .spawn(app.local_addr().unwrap())
                .await;
            let mut client = TcpStream::connect(inbound).await.unwrap();
            let (mut app, _) = app.accept().await.unwrap();
            // In two parts, as two segments of a network.
            let (one, two) = hello.split_at(hello.len() / 2);
            client.write_all(one).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            client.write_all(two).await.unwrap();
            let mut got = vec![0u8; hello.len()];
            tokio::time::timeout(Duration::from_secs(3), app.read_exact(&mut got))
                .await
                .unwrap_or_else(|_| panic!("{mode:?} {alpn:?}: no ClientHello"))
                .unwrap();
            assert!(got == hello, "{mode:?} {alpn:?}: the ClientHello changed");
            app.write_all(b"HI").await.unwrap();
            let mut reply = [0u8; 2];
            client.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"HI", "{mode:?} {alpn:?}");
            shared.shutdown();
        }
    }
}

/// Builds a real TLS 1.3 ClientHello offering ALPN `mimic-mesh/1` so `rustls::ServerConnection`
/// accepts it and holds the handshake slot waiting for Certificate/Finished (MTL-18, MTL-22).
fn real_mesh_client_hello(caller: &Credentials, expected_id: &str) -> Vec<u8> {
    let expected = BTreeSet::from([Identity::parse(expected_id).unwrap().application]);
    client_hello(caller.caller(expected, clock()).unwrap())
}

fn client_hello(config: rustls::ClientConfig) -> Vec<u8> {
    let name = ServerName::try_from("mimic.invalid").unwrap();
    let mut conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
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

fn scrape(metrics: &Metrics) -> String {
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

fn is_reset(res: &std::io::Result<usize>) -> bool {
    matches!(res, Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset)
}

#[tokio::test]
async fn mtl_18_off_immediate_permissive_hold_and_late_client_hello() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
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
    let Running {
        addr: inbound,
        shared,
        metrics,
        ..
    } = Rig::new(TlsMode::Off, &authority).spawn(app_addr).await;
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
    let Running {
        addr: inbound,
        shared,
        ..
    } = Rig::new(TlsMode::Permissive, &authority)
        .spawn(app_addr)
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
    let Running {
        addr: inbound_http,
        shared: shared_http,
        ..
    } = Rig::new(TlsMode::Permissive, &authority)
        .spawn(app_http_addr)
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
        let Running {
            addr: inbound,
            shared,
            metrics,
            ..
        } = Rig::new(mode, &authority).spawn(app_addr).await;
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
async fn mtl_18_the_app_of_a_late_client_hello_gets_a_reset_and_no_byte_of_it() {
    let authority = Authority::new();
    let hello = real_mesh_client_hello(&creds_for(&authority, CART), IDENTITY);
    for mode in [TlsMode::Off, TlsMode::Permissive] {
        let logs = capture_logs();
        let app = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dst = app.local_addr().unwrap();
        let running = Rig::new(mode, &authority).spawn(dst).await;
        let mut client = TcpStream::connect(running.addr).await.unwrap();
        let (mut app, _) = app.accept().await.unwrap();
        app.write_all(b"220 ready\r\n").await.unwrap();
        client.read_exact(&mut [0u8; 11]).await.unwrap();
        // In two parts: the first one does not reach the app before the second one decides.
        client.write_all(&hello[..100]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.write_all(&hello[100..]).await.unwrap();
        let mut got = Vec::new();
        let end = tokio::time::timeout(Duration::from_secs(5), app.read_to_end(&mut got));
        let end = end.await.expect("the app sees the end in time");
        assert!(is_reset(&end), "{mode:?}: the app got {end:?}");
        assert_eq!(got.len(), 0, "{mode:?}: bytes of the ClientHello");
        let line = &logs.access_exactly(1).await[0];
        assert_eq!(line["result"], "client_abort", "{mode:?}");
        assert!(line["mesh_tls"].is_null(), "{mode:?}: a plain connection");
        assert_eq!(line["bytes_out"], 11, "{mode:?}");
        running.shared.shutdown();
    }
}

#[tokio::test]
async fn mtl_18_a_mesh_client_hello_after_the_settings_of_the_app_is_not_late() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    // The header of the SETTINGS that an HTTP/2 server sends at the accept.
    const SETTINGS: [u8; 9] = [0, 0, 0, 4, 0, 0, 0, 0, 0];
    let authority = Authority::new();
    for mode in [TlsMode::Off, TlsMode::Permissive] {
        let app = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let Running {
            addr: inbound,
            shared,
            ..
        } = Rig::new(mode, &authority)
            .spawn(app.local_addr().unwrap())
            .await;
        let tcp = TcpStream::connect(inbound).await.unwrap();
        let (mut app, _) = app.accept().await.unwrap();
        app.write_all(&SETTINGS).await.unwrap();
        // Longer than the 100 ms of `permissive`.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let expected = BTreeSet::from([Identity::parse(IDENTITY).unwrap().application]);
        let caller = creds_for(&authority, CART);
        let config = Arc::new(caller.caller(expected, clock()).unwrap());
        let name = ServerName::try_from("mimic.invalid").unwrap();
        let connector = TlsConnector::from(config);
        let mut tls = connector.connect(name, tcp).await.unwrap();
        tls.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
            .await
            .unwrap();
        tls.write_all(&SETTINGS).await.unwrap();
        let mut got = [0u8; 9];
        let read = tokio::time::timeout(Duration::from_secs(3), tls.read_exact(&mut got)).await;
        read.expect("the frames of the sidecar in time").unwrap();
        assert_eq!(got[3], 4, "{mode:?}: SETTINGS in the mesh connection");
        shared.shutdown();
    }
}

#[tokio::test]
async fn mtl_18_permissive_delayed_mesh_peer_works() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let authority = Authority::new();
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

    let Running {
        addr: inbound,
        shared,
        metrics,
        ..
    } = Rig::new(TlsMode::Permissive, &authority)
        .spawn(app_addr)
        .await;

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
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let authority = Authority::new();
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

    let Running {
        addr: inbound,
        shared,
        metrics,
        ..
    } = Rig::new(TlsMode::Permissive, &authority)
        .spawn(app_addr)
        .await;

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

/// The peak memory of this process, which is more than the sidecar: also the clients, the app and
/// the other tests.
fn peak_below_the_limit() {
    let peak = crate::common::peak_rss(std::process::id());
    assert!(peak < 128 * 1024 * 1024, "{peak} bytes");
}

#[tokio::test]
async fn mtl_22_a_thousand_half_client_hellos_take_no_slot_and_end_at_the_stall() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    mimic_sidecar::listener::raise_fd_limit();
    let authority = Authority::new();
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

    // A stall after the 5 s of a handshake: the two limits cannot be taken for each other.
    let stall = Duration::from_secs(8);
    let Running {
        addr: inbound,
        shared,
        metrics,
        ..
    } = Rig {
        stall,
        ..Rig::new(TlsMode::Permissive, &authority)
    }
    .spawn(app_addr)
    .await;

    // 1000 connections with half a ClientHello, 100 from each address.
    let mut halves = Vec::with_capacity(1000);
    for i in 0..1000usize {
        let ip = format!("127.0.0.{}", (i % 10) + 1);
        let mut s = connect_from_ip(&ip, inbound).await;
        s.write_all(half_hello).await.unwrap();
        halves.push(s);
    }

    // Valid peer is served in < 1 s while they are all open.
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

    // Each one is still open after 6 s, then the stall of §4.1 resets it.
    tokio::time::sleep(Duration::from_millis(6200)).await;
    let mut buf = [0u8; 1];
    for s in &halves {
        let read = s.try_read(&mut buf).map_err(|e| e.kind());
        assert_eq!(read, Err(std::io::ErrorKind::WouldBlock), "open after 6 s");
    }
    for s in &mut halves {
        let read = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf)).await;
        let kind = read.expect("the stall ends it").map_err(|e| e.kind());
        assert_eq!(kind, Err(std::io::ErrorKind::ConnectionReset));
    }
    let scraped = scrape(&metrics);
    let count = |name: &str| {
        let prefix = format!("mimic_mesh_tls_{name}\"}}");
        counter_value(&scraped, &prefix)
    };
    assert_eq!(
        count("connections_total{direction=\"inbound\",result=\"plain"),
        1000
    );
    assert_eq!(
        count("connections_total{direction=\"inbound\",result=\"failed"),
        0
    );
    peak_below_the_limit();
    drop(halves);
    app.abort();
    shared.shutdown();
}

#[tokio::test]
async fn mtl_22_ten_ip_whole_hello_flood_serves_valid_peer_under_limit() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    let authority = Authority::new();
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

    let Running {
        addr: inbound,
        shared,
        metrics,
        ..
    } = Rig::new(TlsMode::Permissive, &authority)
        .spawn(app_addr)
        .await;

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
    peak_below_the_limit();
    drop(held);
    app.abort();
    shared.shutdown();
}

#[tokio::test]
async fn mtl_16_strict_decrypted_protocols_and_connect_failed() {
    let logs = capture_logs();
    let authority = Authority::new();
    let caller = creds_for(&authority, CART);
    let discovery = Discovery::start(&DiscoveryConfig::default(), Some("pay".into())).unwrap();

    // 1. HTTP/1 + discovery + access line in strict mode.
    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        let (mut s, _) = app_listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = s.read(&mut buf).await.unwrap();
        assert!(
            String::from_utf8_lossy(&buf[..n]).starts_with("GET /strict HTTP/1.1"),
            "app sees strict HTTP/1 request"
        );
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
            .await
            .unwrap();
    });
    let Running {
        addr: inbound,
        shared,
        ..
    } = Rig {
        tap: Some(discovery.tap()),
        ..Rig::new(TlsMode::Strict, &authority)
    }
    .spawn(app_addr)
    .await;
    let mut tls = connect_mesh(inbound, &caller, IDENTITY).await;
    tls.write_all(b"GET /strict HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    tls.read_to_end(&mut resp).await.unwrap();
    let text = String::from_utf8_lossy(&resp);
    assert!(
        text.starts_with("HTTP/1.1 200 OK") && text.ends_with("ok"),
        "expected HTTP 200 ok in strict mode ({} bytes)",
        text.len()
    );
    app.await.unwrap();
    let line = logs
        .access_exactly(1)
        .await
        .into_iter()
        .find(|v| {
            v["message"] == "http exchange" && v["direction"] == "inbound" && v["path"] == "/strict"
        })
        .expect("inbound strict mesh access line");
    assert_eq!(
        line["mesh_tls"],
        serde_json::json!(true),
        "strict mesh_tls field"
    );
    assert_eq!(
        line["peer"],
        serde_json::json!("shop/cart"),
        "strict peer field"
    );
    crate::common::until("discovery records strict HTTP/1 exchange", || {
        discovery.report().endpoints().iter().any(|ep| {
            ep.direction == mimic_core::discovery::report::Direction::Inbound
                && ep.template == "/strict"
        })
    })
    .await;
    shared.shutdown();

    // 2. h2c / gRPC in strict mode must stay HTTP/2 even when server sends SETTINGS first.
    let h2_discovery = Discovery::start(&DiscoveryConfig::default(), Some("pay".into())).unwrap();
    let h2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let h2_addr = h2_listener.local_addr().unwrap();
    let h2_app = tokio::spawn(async move {
        let (tcp, _) = h2_listener.accept().await.unwrap();
        let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
            let mut resp = Response::new(Full::new(Bytes::from_static(b"strict-grpc")));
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
    let Running {
        addr: h2_in,
        shared: h2_shared,
        ..
    } = Rig {
        tap: Some(h2_discovery.tap()),
        ..Rig::new(TlsMode::Strict, &authority)
    }
    .spawn(h2_addr)
    .await;
    let h2_tls = connect_mesh(h2_in, &caller, IDENTITY).await;
    let (mut sender, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(h2_tls))
            .await
            .unwrap();
    let conn_task = tokio::spawn(conn);
    let req = Request::builder()
        .method("POST")
        .uri("http://pay/pkg.Svc/Strict")
        .header("content-type", "application/grpc")
        .body(Full::new(Bytes::from_static(b"\x00\x00\x00\x00\x00")))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "strict h2c/gRPC status must be 200"
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        &body[..],
        b"strict-grpc",
        "strict h2c/gRPC body byte for byte"
    );
    drop(sender);
    let _ = conn_task.await;
    crate::common::until("discovery records strict h2c/gRPC exchange", || {
        h2_discovery.report().endpoints().iter().any(|ep| {
            ep.direction == mimic_core::discovery::report::Direction::Inbound
                && ep.template == "/pkg.Svc/Strict"
        })
    })
    .await;
    h2_app.abort();
    h2_shared.shutdown();

    // 3. WebSocket Upgrade in strict mode.
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_app = tokio::spawn(async move {
        let (mut s, _) = ws_listener.accept().await.unwrap();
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
    let Running {
        addr: ws_in,
        shared: ws_shared,
        ..
    } = Rig::new(TlsMode::Strict, &authority).spawn(ws_addr).await;
    let mut ws_tls = connect_mesh(ws_in, &caller, IDENTITY).await;
    ws_tls
        .write_all(b"GET /ws HTTP/1.1\r\nHost: pay\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut tmp = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        ws_tls.read_exact(&mut tmp).await.unwrap();
        head.push(tmp[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101 Switching Protocols"),
        "expected 101 upgrade in strict mode ({} bytes)",
        head.len()
    );
    ws_tls.write_all(b"pong").await.unwrap();
    let mut echoed = [0u8; 4];
    ws_tls.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"pong", "strict websocket tunnel echo");
    ws_app.await.unwrap();
    ws_shared.shutdown();

    // 4. App TLS inside mesh passes through byte for byte in strict mode.
    let inner_hello: Vec<u8> = vec![
        0x16, 0x03, 0x01, 0x00, 0x3b, 0x01, 0x00, 0x00, 0x37, 0x03, 0x03, 0x33, 0x33, 0x33, 0x33,
        0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33,
        0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x00, 0x00,
        0x02, 0x13, 0x01, 0x01, 0x00, 0x00, 0x0c, 0x00, 0x10, 0x00, 0x08, 0x00, 0x06, 0x02, b'h',
        b'2', 0x00, 0x00, 0x00,
    ];
    let expected_inner = inner_hello.clone();
    let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_addr = tls_listener.local_addr().unwrap();
    let tls_app = tokio::spawn(async move {
        let (mut s, _) = tls_listener.accept().await.unwrap();
        let mut buf = vec![0u8; expected_inner.len()];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(
            buf, expected_inner,
            "strict app sees inner TLS ClientHello byte for byte"
        );
        s.write_all(b"OK").await.unwrap();
    });
    let Running {
        addr: tls_in,
        shared: tls_shared,
        ..
    } = Rig::new(TlsMode::Strict, &authority).spawn(tls_addr).await;
    let mut outer = connect_mesh(tls_in, &caller, IDENTITY).await;
    outer.write_all(&inner_hello).await.unwrap();
    let mut reply = [0u8; 2];
    outer.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"OK", "strict inner TLS reply");
    tls_app.await.unwrap();
    tls_shared.shutdown();

    // 5. Server-first protocol in strict mode.
    let sf_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sf_addr = sf_listener.local_addr().unwrap();
    let sf_app = tokio::spawn(async move {
        let (mut s, _) = sf_listener.accept().await.unwrap();
        s.write_all(b"220 strict-banner\r\n").await.unwrap();
        let mut buf = [0u8; 2];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ok", "strict server-first client bytes");
        s.write_all(b"bye").await.unwrap();
    });
    let Running {
        addr: sf_in,
        shared: sf_shared,
        ..
    } = Rig::new(TlsMode::Strict, &authority).spawn(sf_addr).await;
    let mut sf_tls = connect_mesh(sf_in, &caller, IDENTITY).await;
    let mut banner = [0u8; 19];
    sf_tls.read_exact(&mut banner).await.unwrap();
    assert_eq!(
        &banner, b"220 strict-banner\r\n",
        "strict server-first banner"
    );
    sf_tls.write_all(b"ok").await.unwrap();
    let mut bye = [0u8; 3];
    sf_tls.read_exact(&mut bye).await.unwrap();
    assert_eq!(&bye, b"bye", "strict server-first reply");
    sf_app.await.unwrap();
    sf_shared.shutdown();

    // 6. Connect failure answers 503 connect-failed with three fields inside mesh TLS.
    let dead = closed_port().await;
    let dir = tempfile::tempdir().unwrap();
    let Running {
        addr: cf_in,
        shared: cf_shared,
        ..
    } = Rig {
        mesh: Some(from_env(dir.path(), &[("MIMIC_MESH_TLS", "strict")])),
        ..Rig::new(TlsMode::Strict, &authority)
    }
    .spawn(dead)
    .await;
    let mut cf_tls = connect_mesh(cf_in, &caller, IDENTITY).await;
    cf_tls
        .write_all(b"GET /down HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut cf_resp = Vec::new();
    let _ = cf_tls.read_to_end(&mut cf_resp).await;
    let cf_text = String::from_utf8_lossy(&cf_resp);
    assert!(
        cf_text.starts_with("HTTP/1.1 503 Service Unavailable"),
        "expected HTTP 503 in strict mode ({} bytes)",
        cf_text.len()
    );
    assert!(
        cf_text.contains("x-mimic-error: connect-failed"),
        "missing x-mimic-error header in strict 503"
    );
    assert!(
        cf_text.contains("x-mimic-endpoint:"),
        "missing x-mimic-endpoint header in strict 503"
    );
    assert!(
        cf_text.contains("x-mimic-origin:"),
        "missing x-mimic-origin header in strict 503"
    );
    cf_shared.shutdown();
}

#[tokio::test]
async fn mtl_16_the_end_of_the_grace_closes_the_client_of_an_app_that_refuses() {
    let _logs = capture_logs();
    let check = no_poll_after_the_end();
    let authority = Authority::new();
    let hello = real_mesh_client_hello(&creds_for(&authority, CART), IDENTITY);
    // A silent client, then one that stopped inside a ClientHello.
    for sent in [&[][..], &hello[..100]] {
        let running = Rig {
            mesh: Some(common::mesh_pods::meshed(None, |_| {})),
            ..Rig::new(TlsMode::Permissive, &authority)
        }
        .spawn(closed_port().await)
        .await;
        let mut client = TcpStream::connect(running.addr).await.unwrap();
        client.write_all(sent).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        running.shared.shutdown();
        let left = running.shared.drain(Duration::from_millis(100)).await;
        assert_eq!(left, 1, "the client waited until the end of the grace");
        let mut got = Vec::new();
        let end = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut got));
        let _ = end.await.expect("closed at the end of the grace");
        assert_eq!(got.len(), 0, "no answer");
        check();
    }
}

#[tokio::test]
async fn mtl_19_strict_refuses_plain_app_tls_untrusted_silent_and_allows_plain_ports() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let logs = capture_logs();
    let authority = Authority::new();
    let caller = creds_for(&authority, CART);
    let untrusted_caller = untrusted_creds(&authority);

    // Receiver #1: strict with empty plain_ports.
    let app_conns = Arc::new(AtomicUsize::new(0));
    let app_conns_srv = app_conns.clone();
    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = app_listener.accept().await else {
                break;
            };
            app_conns_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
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
    let Running {
        addr: inbound,
        shared,
        metrics,
        ..
    } = Rig::new(TlsMode::Strict, &authority).spawn(app_addr).await;

    // Run silent client concurrently so total test time stays ~5-6 s.
    let silent = tokio::spawn(async move {
        let t0 = std::time::Instant::now();
        let mut s = TcpStream::connect(inbound).await.unwrap();
        let mut buf = [0u8; 16];
        let res = tokio::time::timeout(Duration::from_secs(7), s.read(&mut buf))
            .await
            .expect("silent client closed within 7s");
        (res, t0.elapsed())
    });

    // 1. Plain HTTP request refused, 0 app connections.
    let mut plain = TcpStream::connect(inbound).await.unwrap();
    plain
        .write_all(b"GET / HTTP/1.1\r\nHost: pay\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0u8; 16];
    let res = plain.read(&mut buf).await;
    assert!(
        is_reset(&res),
        "strict plain HTTP must get a reset, got {res:?}"
    );

    // 2. App TLS (non-mesh ALPN) refused, 0 app connections.
    let app_hello: Vec<u8> = vec![
        0x16, 0x03, 0x01, 0x00, 0x3b, 0x01, 0x00, 0x00, 0x37, 0x03, 0x03, 0x44, 0x44, 0x44, 0x44,
        0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44,
        0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x00, 0x00,
        0x02, 0x13, 0x01, 0x01, 0x00, 0x00, 0x0c, 0x00, 0x10, 0x00, 0x08, 0x00, 0x06, 0x02, b'h',
        b'2', 0x00, 0x00, 0x00,
    ];
    let mut app_tls = TcpStream::connect(inbound).await.unwrap();
    app_tls.write_all(&app_hello).await.unwrap();
    let res = app_tls.read(&mut buf).await;
    assert!(
        is_reset(&res),
        "strict app TLS must get a reset, got {res:?}"
    );

    // 3. Mesh client certificate from another root refused with reason="untrusted".
    let untrusted_expected = BTreeSet::from([Identity::parse(IDENTITY).unwrap().application]);
    let untrusted_cfg = Arc::new(
        untrusted_caller
            .caller(untrusted_expected, clock())
            .unwrap(),
    );
    let tcp = TcpStream::connect(inbound).await.unwrap();
    let untrusted_addr = tcp.local_addr().unwrap().to_string();
    let untrusted_rejected = tokio::time::timeout(Duration::from_secs(3), async {
        match TlsConnector::from(untrusted_cfg)
            .connect(ServerName::try_from("mimic.invalid").unwrap(), tcp)
            .await
        {
            Err(_) => true,
            Ok(mut s) => {
                let _ = s
                    .write_all(b"GET /untrusted HTTP/1.1\r\nHost: pay\r\n\r\n")
                    .await;
                let mut resp_buf = [0u8; 64];
                !matches!(s.read(&mut resp_buf).await, Ok(n) if n > 0)
            }
        }
    })
    .await
    .expect("untrusted client closed within 3s");
    assert!(
        untrusted_rejected,
        "untrusted root client must get no answer"
    );

    // Wait for silent client refusal after ~5 s.
    let (silent_res, silent_elapsed) = silent.await.unwrap();
    assert!(
        is_reset(&silent_res),
        "strict silent client must get a reset, got {silent_res:?}"
    );
    assert!(
        silent_elapsed >= Duration::from_millis(4500)
            && silent_elapsed <= Duration::from_millis(6500),
        "strict silent client closed in {silent_elapsed:?}, expected 4.5s..=6.5s"
    );

    // Confirm 0 app connections and exact counters before sending the valid mesh call.
    assert_eq!(
        app_conns.load(Ordering::SeqCst),
        0,
        "app must see 0 connections on all four refusals"
    );
    crate::common::until("untrusted failure counter recorded", || {
        counter_value(
            &scrape(&metrics),
            "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"untrusted\"}",
        ) >= 1
    })
    .await;
    let scraped = scrape(&metrics);
    assert_eq!(
        counter_value(
            &scraped,
            "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"refused\"}"
        ),
        3,
        "plain, app TLS, and silent must each count refused once"
    );
    assert_eq!(
        counter_value(
            &scraped,
            "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"failed\"}"
        ),
        1,
        "untrusted client cert must count failed once"
    );
    assert_eq!(
        counter_value(
            &scraped,
            "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"untrusted\"}"
        ),
        1,
        "untrusted client cert must count reason=untrusted once"
    );
    let failed = logs.messages("mesh handshake failed").await;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["reason"], "untrusted");
    assert_eq!(failed[0]["peer"], untrusted_addr, "the line names the peer");

    // 4. Valid mesh peer succeeds and app counts exactly 1 connection.
    let mut valid = connect_mesh(inbound, &caller, IDENTITY).await;
    valid
        .write_all(b"GET /ok HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    valid.read_to_end(&mut resp).await.unwrap();
    assert!(
        resp.starts_with(b"HTTP/1.1 200 OK") && resp.ends_with(b"ok"),
        "valid mesh peer must receive 200 ok ({} bytes)",
        resp.len()
    );
    assert_eq!(
        app_conns.load(Ordering::SeqCst),
        1,
        "app must see exactly 1 connection from valid peer"
    );
    assert_eq!(
        counter_value(
            &scrape(&metrics),
            "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"mtls\"}"
        ),
        1,
        "valid mesh peer must count mtls once"
    );
    app.abort();
    shared.shutdown();

    // Receiver #2: strict with app port listed in plain_ports.
    let plain_conns = Arc::new(AtomicUsize::new(0));
    let plain_conns_srv = plain_conns.clone();
    let p_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p_addr = p_listener.local_addr().unwrap();
    let p_app = tokio::spawn(async move {
        let (mut s, _) = p_listener.accept().await.unwrap();
        plain_conns_srv.fetch_add(1, Ordering::SeqCst);
        let mut req_buf = [0u8; 512];
        let _ = s.read(&mut req_buf).await.unwrap();
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
            .await
            .unwrap();
    });
    let Running {
        addr: p_in,
        shared: p_shared,
        metrics: p_metrics,
        ..
    } = Rig {
        plain_ports: vec![p_addr.port()],
        ..Rig::new(TlsMode::Strict, &authority)
    }
    .spawn(p_addr)
    .await;
    let mut p_client = TcpStream::connect(p_in).await.unwrap();
    p_client
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut p_resp = Vec::new();
    p_client.read_to_end(&mut p_resp).await.unwrap();
    assert!(
        p_resp.starts_with(b"HTTP/1.1 200 OK") && p_resp.ends_with(b"ok"),
        "plainPorts must allow plain HTTP in strict mode ({} bytes)",
        p_resp.len()
    );
    assert_eq!(
        plain_conns.load(Ordering::SeqCst),
        1,
        "plainPorts app must count 1 connection"
    );
    let p_scraped = scrape(&p_metrics);
    assert_eq!(
        counter_value(
            &p_scraped,
            "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"plain\"}"
        ),
        1,
        "plainPorts call must count plain once"
    );
    assert_eq!(
        counter_value(
            &p_scraped,
            "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"refused\"}"
        ),
        0,
        "plainPorts call must not count refused"
    );
    p_app.await.unwrap();
    p_shared.shutdown();

    // Receiver #3: server-first app on a port in plain_ports behaves as permissive.
    let sf_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sf_addr = sf_listener.local_addr().unwrap();
    let sf_app = tokio::spawn(async move {
        let (mut s, _) = sf_listener.accept().await.unwrap();
        s.write_all(b"220 plain-port\r\n").await.unwrap();
        let mut r = [0u8; 2];
        let _ = s.read(&mut r).await;
    });
    let Running {
        addr: sf_in,
        shared: sf_shared,
        ..
    } = Rig {
        plain_ports: vec![sf_addr.port()],
        ..Rig::new(TlsMode::Strict, &authority)
    }
    .spawn(sf_addr)
    .await;
    let t0 = std::time::Instant::now();
    let mut sf_client = TcpStream::connect(sf_in).await.unwrap();
    let mut banner = [0u8; 16];
    sf_client.read_exact(&mut banner).await.unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(
        &banner, b"220 plain-port\r\n",
        "plainPorts server-first banner"
    );
    assert!(
        elapsed >= Duration::from_millis(80),
        "plainPorts server-first must hold like permissive (~100ms), got {elapsed:?}"
    );
    let _ = sf_client.write_all(b"ok").await;
    sf_app.await.unwrap();
    sf_shared.shutdown();
}

#[tokio::test]
async fn mtl_19_one_line_each_second_counts_the_refused_connections_that_it_leaves_out() {
    let logs = capture_logs();
    let rig = Rig::new(TlsMode::Strict, &Authority::new());
    let app = closed_port().await;
    let Running { addr, metrics, .. } = rig.spawn(app).await;
    let refused = async |total: u64| {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        assert!(is_reset(&client.read(&mut [0u8; 1]).await));
        let name = "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"refused\"}";
        assert_eq!(counter_value(&scrape(&metrics), name), total);
        client.local_addr().unwrap().to_string()
    };
    let first = refused(1).await;
    for total in 2..=5 {
        refused(total).await;
    }
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let last = refused(6).await;
    let lines = logs.messages("mesh plain connection refused").await;
    let of = |line: &serde_json::Value| (line["peer"].clone(), line["suppressed"].clone());
    assert_eq!(lines.len(), 2);
    assert_eq!(of(&lines[0]), (first.into(), 0.into()));
    assert_eq!(of(&lines[1]), (last.into(), 4.into()));
    assert_eq!(lines[0]["dst"], app.to_string());
}

#[tokio::test]
async fn mtl_22_strict_half_client_hello_resets_within_6s_with_timeout() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    use std::sync::atomic::{AtomicUsize, Ordering};

    let authority = Authority::new();
    let caller = creds_for(&authority, CART);
    let hello = real_mesh_client_hello(&caller, IDENTITY);
    let half = hello[..hello.len() / 2].to_vec();

    let strict_conns = Arc::new(AtomicUsize::new(0));
    let strict_conns_srv = strict_conns.clone();
    let s_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s_addr = s_listener.local_addr().unwrap();
    let s_app = tokio::spawn(async move {
        let mut sockets = Vec::new();
        loop {
            let Ok((s, _)) = s_listener.accept().await else {
                break;
            };
            strict_conns_srv.fetch_add(1, Ordering::SeqCst);
            sockets.push(s);
        }
    });
    let Running {
        addr: s_in,
        shared: s_shared,
        metrics: s_metrics,
        ..
    } = Rig::new(TlsMode::Strict, &authority).spawn(s_addr).await;

    let p_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p_addr = p_listener.local_addr().unwrap();
    let p_app = tokio::spawn(async move {
        let mut sockets = Vec::new();
        loop {
            let Ok((s, _)) = p_listener.accept().await else {
                break;
            };
            sockets.push(s);
        }
    });
    let Running {
        addr: p_in,
        shared: p_shared,
        ..
    } = Rig {
        plain_ports: vec![p_addr.port()],
        ..Rig::new(TlsMode::Strict, &authority)
    }
    .spawn(p_addr)
    .await;

    let half_s = half.clone();
    let strict_fut = async move {
        let t0 = std::time::Instant::now();
        let mut s = TcpStream::connect(s_in).await.unwrap();
        s.write_all(&half_s).await.unwrap();
        let mut buf = [0u8; 16];
        let res = tokio::time::timeout(Duration::from_secs(7), s.read(&mut buf))
            .await
            .expect("strict half ClientHello must reset within 7s");
        (res, t0.elapsed())
    };
    let plain_port_fut = async move {
        let mut s = TcpStream::connect(p_in).await.unwrap();
        s.write_all(&half).await.unwrap();
        let mut buf = [0u8; 16];
        let res = tokio::time::timeout(Duration::from_millis(5500), s.read(&mut buf)).await;
        (res, s)
    };

    let ((strict_res, strict_elapsed), (plain_res, plain_sock)) =
        tokio::join!(strict_fut, plain_port_fut);
    assert!(
        is_reset(&strict_res),
        "strict half ClientHello must get a reset, got {strict_res:?}"
    );
    assert!(
        strict_elapsed >= Duration::from_millis(4500)
            && strict_elapsed <= Duration::from_millis(6000),
        "strict half ClientHello reset in {strict_elapsed:?}, expected 4.5s..=6s"
    );
    assert_eq!(
        strict_conns.load(Ordering::SeqCst),
        0,
        "strict app must see 0 connections for half ClientHello"
    );
    let scraped = scrape(&s_metrics);
    assert_eq!(
        counter_value(
            &scraped,
            "mimic_mesh_tls_failures_total{direction=\"inbound\",reason=\"timeout\"}"
        ),
        1,
        "strict half ClientHello must count reason=timeout once"
    );
    assert_eq!(
        counter_value(
            &scraped,
            "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"failed\"}"
        ),
        1,
        "strict half ClientHello must count failed once"
    );
    assert_eq!(
        counter_value(
            &scraped,
            "mimic_mesh_tls_connections_total{direction=\"inbound\",result=\"refused\"}"
        ),
        0,
        "strict half ClientHello must not count refused"
    );
    assert!(
        plain_res.is_err(),
        "plainPorts half ClientHello must stay open past 5.5s (30s stall), got {plain_res:?}"
    );
    drop(plain_sock);
    s_app.abort();
    p_app.abort();
    s_shared.shutdown();
    p_shared.shutdown();
}

#[tokio::test]
async fn mtl_42_receiver_mode_changes_from_view_with_120s_grace() {
    let _logs = capture_logs(); // see its comment: a parallel test loses its access lines
    use std::sync::atomic::{AtomicU64, Ordering};

    use mimic_core::mesh::view::View;

    let authority = Authority::new();
    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app_task = tokio::spawn(async move {
        while let Ok((mut s, _)) = app_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = s.shutdown().await;
            });
        }
    });
    let cfg = MeshConfig {
        enabled: true,
        tls: TlsMode::Strict,
        ..MeshConfig::default()
    };
    let mesh = MeshState::new(&cfg);
    let clock_secs = Arc::new(AtomicU64::new(0));
    let clock_ref = clock_secs.clone();
    mesh.with_tls_clock(Arc::new(move || {
        Duration::from_secs(clock_ref.load(Ordering::Acquire))
    }));

    let view_with = |mode: &str, plain_ports: &[u16], etag: &str| {
        let json = serde_json::json!({
            "cluster": "local",
            "format": 2,
            "generations": {},
            "identities": {},
            "mesh": true,
            "mode": "discovery",
            "pending": {},
            "services": {},
            "tls": {"mode": mode, "plainPorts": plain_ports}
        })
        .to_string();
        let v = View::from_json(&json, &cfg.limits).expect("valid v2 view");
        mesh.hold(v, etag);
    };

    let Running {
        addr: inbound,
        shared,
        ..
    } = Rig {
        mesh: Some(mesh.clone()),
        ..Rig::new(TlsMode::Strict, &authority)
    }
    .spawn(app_addr)
    .await;

    let plain_ok = || async {
        let mut s = TcpStream::connect(inbound).await.unwrap();
        s.write_all(b"GET /ping HTTP/1.1\r\nHost: pay\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        let res = s.read_to_end(&mut buf).await;
        res.is_ok() && String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200 OK")
    };

    // strict -> off: plain connection served at once.
    view_with("off", &[], "\"2-off1\"");
    assert!(
        plain_ok().await,
        "strict->off must serve plain connection immediately"
    );

    // off -> strict: plain served at t=0 and t=119s, refused at t=120s.
    view_with("strict", &[], "\"2-strict1\"");
    assert!(
        plain_ok().await,
        "off->strict must serve plain connection at t=0"
    );
    clock_secs.store(119, Ordering::Release);
    assert!(
        plain_ok().await,
        "off->strict must still serve plain connection at t=119s"
    );
    clock_secs.store(120, Ordering::Release);
    assert!(
        !plain_ok().await,
        "off->strict must refuse plain connection at t=120s"
    );

    // strict -> permissive: plain served at once.
    view_with("permissive", &[], "\"2-perm1\"");
    assert!(
        plain_ok().await,
        "strict->permissive must serve plain connection immediately"
    );

    // permissive -> strict: plain refused at once.
    view_with("strict", &[], "\"2-strict2\"");
    assert!(
        !plain_ok().await,
        "permissive->strict must refuse plain connection immediately"
    );

    // Opening app port in plainPorts allows plain connection even in strict.
    view_with("strict", &[app_addr.port()], "\"2-strict-plain\"");
    assert!(
        plain_ok().await,
        "strict view listing app port in plainPorts must serve plain connection"
    );

    app_task.abort();
    shared.shutdown();
}
