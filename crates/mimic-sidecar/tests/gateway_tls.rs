//! GW-108, GW-109, GW-110, GW-123: gateway HTTPS listener TLS termination, SNI selection,
//! TLS 1.2/1.3 & cipher/ALPN/no-early-data hardening, 421 misdirected refusal & rate limiting,
//! and fail-closed port protocol mismatch recovery (spec §7.10, §12.51).

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::capture_logs;
use common::gateway_rig::free_port;
use common::h2_frames;
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use mesh_api::mesh_api_live;
use mimic_core::gateway::view::{GatewayRouteView, GatewayView, ListenerView};
use mimic_core::mesh::policy::{Policy, defaults};
use mimic_core::mesh::route::{BackendView, MatchView, PathView, RuleView};
use mimic_core::mesh::view::{FORMAT, ServiceView};
use mimic_runtime::admin;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::gateway::config::{GatewayConfig, GatewayController};
use mimic_sidecar::gateway::follow::GatewayFollower;
use mimic_sidecar::gateway::serve::Gateway;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, PKCS_ECDSA_P256_SHA256,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, HandshakeKind, RootCertStore,
    SignatureScheme,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tower::ServiceExt;

const TIMEOUT: Duration = Duration::from_secs(5);

fn vip(last: u8) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 244, 9, last)), 80)
}

fn svc_view(pods: Vec<SocketAddr>, policy: Option<Policy>) -> ServiceView {
    let eps: Vec<_> = pods
        .into_iter()
        .map(|a| json!({"ip": a.ip(), "port": a.port(), "ready": true}))
        .collect();
    serde_json::from_value(json!({
        "endpoints": { "80": eps },
        "generations": {},
        "ips": [],
        "policy": policy.unwrap_or_else(defaults),
        "ports": { "80": { "name": "http", "targetPort": 80 } }
    }))
    .unwrap()
}

fn gw_view(
    listeners: BTreeMap<u16, Vec<ListenerView>>,
    services: BTreeMap<String, ServiceView>,
) -> GatewayView {
    let value = json!({
        "format": FORMAT,
        "gateway": "shop/web-gw",
        "generations": {},
        "listeners": listeners,
        "services": services,
    });
    GatewayView::from_json(&value.to_string()).expect("gateway view")
}

fn prefix_rule(service_name: &str) -> RuleView {
    RuleView {
        name: None,
        matches: vec![MatchView {
            path: Some(PathView {
                kind: "PathPrefix".to_string(),
                value: "/".to_string(),
            }),
            ..MatchView::default()
        }],
        filters: None,
        timeouts: None,
        backends: vec![BackendView {
            invalid: None,
            service: Some(service_name.to_string()),
            port: Some(80),
            weight: 1,
        }],
    }
}

fn counter_for(metrics: &str, name: &str, needles: &[&str]) -> f64 {
    metrics
        .lines()
        .filter(|l| l.starts_with(name) && needles.iter().all(|n| l.contains(n)))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

/// Generates an ephemeral CA and leaf certificate signed by it (`rcgen`, ECDSA P-256).
struct TestCertBundle {
    ca_der: CertificateDer<'static>,
    leaf_pem: String,
    priv_pem: String,
    leaf_der: CertificateDer<'static>,
}

fn make_bundle(ca_cn: &str, sans: &[&str]) -> TestCertBundle {
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.distinguished_name.push(DnType::CommonName, ca_cn);
    let ca_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let ca_cert = ca_params.self_signed(&ca_kp).unwrap();
    let issuer = Issuer::from_params(&ca_params, &ca_kp);

    let leaf_params =
        CertificateParams::new(sans.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()).unwrap();
    let leaf_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_kp, &issuer).unwrap();

    TestCertBundle {
        ca_der: ca_cert.der().clone(),
        leaf_pem: leaf_cert.pem(),
        priv_pem: leaf_kp.serialize_pem(),
        leaf_der: leaf_cert.der().clone(),
    }
}

/// Writes `<cert_root>/<dir_name>` using kubelet's atomic `..data` symlink layout.
fn write_kubelet_cert(cert_root: &Path, dir_name: &str, crt_pem: &str, priv_pem: &str) {
    let slot_dir = cert_root.join(dir_name);
    let ver_dir = slot_dir.join("..v1");
    fs::create_dir_all(&ver_dir).unwrap();
    fs::write(ver_dir.join("tls.crt"), crt_pem).unwrap();
    fs::write(ver_dir.join("tls.key"), priv_pem).unwrap();
    symlink("..v1", slot_dir.join("..data")).unwrap();
    symlink("..data/tls.crt", slot_dir.join("tls.crt")).unwrap();
    symlink("..data/tls.key", slot_dir.join("tls.key")).unwrap();
}

async fn start_backend(reply: &'static str) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let hits = hits_bg.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let hits = hits.clone();
                    async move {
                        let _ = req.into_body().collect().await;
                        hits.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(
                            reply.as_bytes(),
                        ))))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .auto_date_header(false)
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    (addr, hits)
}

fn client_config_for_ca(
    ca_der: CertificateDer<'static>,
    versions: &[&'static rustls::SupportedProtocolVersion],
    alpn: Vec<Vec<u8>>,
) -> ClientConfig {
    let mut roots = RootCertStore::empty();
    roots.add(ca_der).unwrap();
    let mut cfg =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(versions)
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    cfg.alpn_protocols = alpn;
    cfg
}

/// Verifier that checks exact equality against one expected leaf DER (used for no-SNI test).
#[derive(Debug)]
struct ExactCertVerifier(CertificateDer<'static>);

impl ServerCertVerifier for ExactCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if end_entity.as_ref() == self.0.as_ref() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General("unexpected leaf certificate".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Builds a minimal raw TLS ClientHello record with explicit legacy version, cipher suites, and SNI.
fn build_raw_client_hello(legacy_ver: u16, suites: &[u16], sni: Option<&str>) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&legacy_ver.to_be_bytes());
    body.extend_from_slice(&[0x42u8; 32]); // random
    body.push(0); // session_id len
    body.extend_from_slice(&((suites.len() * 2) as u16).to_be_bytes());
    for s in suites {
        body.extend_from_slice(&s.to_be_bytes());
    }
    body.push(1); // compression methods len
    body.push(0); // null compression

    let mut exts = Vec::new();
    if let Some(name) = sni {
        let nb = name.as_bytes();
        let entry_len = 1 + 2 + nb.len();
        let list_len = entry_len;
        exts.extend_from_slice(&0x0000u16.to_be_bytes()); // server_name ext
        exts.extend_from_slice(&((list_len + 2) as u16).to_be_bytes());
        exts.extend_from_slice(&(list_len as u16).to_be_bytes());
        exts.push(0); // host_name type
        exts.extend_from_slice(&(nb.len() as u16).to_be_bytes());
        exts.extend_from_slice(nb);
    }
    // supported_groups (secp256r1) + signature_algorithms (ecdsa_secp256r1_sha256, rsa_pss_rsae_sha256)
    exts.extend_from_slice(&0x000au16.to_be_bytes());
    exts.extend_from_slice(&4u16.to_be_bytes());
    exts.extend_from_slice(&2u16.to_be_bytes());
    exts.extend_from_slice(&0x0017u16.to_be_bytes());
    exts.extend_from_slice(&0x000du16.to_be_bytes());
    exts.extend_from_slice(&6u16.to_be_bytes());
    exts.extend_from_slice(&4u16.to_be_bytes());
    exts.extend_from_slice(&0x0403u16.to_be_bytes());
    exts.extend_from_slice(&0x0804u16.to_be_bytes());

    body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    body.extend_from_slice(&exts);

    let mut hs = Vec::new();
    hs.push(0x01); // ClientHello
    let blen = body.len();
    hs.push(((blen >> 16) & 0xff) as u8);
    hs.push(((blen >> 8) & 0xff) as u8);
    hs.push((blen & 0xff) as u8);
    hs.extend_from_slice(&body);

    let mut rec = Vec::new();
    rec.push(0x16); // Handshake
    rec.extend_from_slice(&0x0301u16.to_be_bytes()); // record version TLS 1.0
    rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    rec.extend_from_slice(&hs);
    rec
}

async fn wait_ready(router: &axum::Router) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let req = axum::http::Request::get("/readyz")
            .body(axum::body::Body::empty())
            .unwrap();
        if router.clone().oneshot(req).await.unwrap().status().as_u16() == 200 {
            return;
        }
        assert!(Instant::now() < deadline, "gateway did not become ready");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn tls_get(
    addr: SocketAddr,
    cfg: Arc<ClientConfig>,
    sni: &str,
    host_hdr: &str,
) -> (String, Option<Vec<u8>>) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let connector = TlsConnector::from(cfg);
    let server_name = ServerName::try_from(sni.to_string()).unwrap();
    let mut tls = tokio::time::timeout(TIMEOUT, connector.connect(server_name, tcp))
        .await
        .expect("tls connect timeout")
        .expect("tls connect failed");
    let alpn = tls.get_ref().1.alpn_protocol().map(|p| p.to_vec());
    let req = format!("GET / HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n");
    tls.write_all(req.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    let _ = tokio::time::timeout(TIMEOUT, tls.read_to_end(&mut resp))
        .await
        .expect("tls read timeout");
    (String::from_utf8_lossy(&resp).into_owned(), alpn)
}

#[tokio::test]
async fn gw_108_tls_termination_sni_default_listener_access_line_and_http_coexistence() {
    let logs = capture_logs();
    let (addr_a, _) = start_backend("from-a").await;
    let (addr_w, _) = start_backend("from-w").await;
    let (addr_d, _) = start_backend("from-d").await;
    let (addr_h, _) = start_backend("from-http").await;

    let mut no_retry = defaults();
    no_retry.retries = 0;
    let (vip_a, vip_w, vip_d, vip_h) = (vip(1), vip(2), vip(3), vip(4));
    let redirect = BTreeMap::from([
        (vip_a, addr_a),
        (vip_w, addr_w),
        (vip_d, addr_d),
        (vip_h, addr_h),
    ]);
    let services = BTreeMap::from([
        (
            "shop/a".to_string(),
            svc_view(vec![vip_a], Some(no_retry.clone())),
        ),
        (
            "shop/w".to_string(),
            svc_view(vec![vip_w], Some(no_retry.clone())),
        ),
        (
            "shop/d".to_string(),
            svc_view(vec![vip_d], Some(no_retry.clone())),
        ),
        (
            "shop/h".to_string(),
            svc_view(vec![vip_h], Some(no_retry.clone())),
        ),
    ]);

    let cert_a = make_bundle("ca-a", &["a.example.com"]);
    let cert_w = make_bundle("ca-w", &["*.example.com"]);
    let cert_d = make_bundle("ca-d", &["default.example.com"]);

    let dir = tempfile::tempdir().unwrap();
    let cert_root = dir.path().join("certs");
    write_kubelet_cert(&cert_root, "a-tls", &cert_a.leaf_pem, &cert_a.priv_pem);
    write_kubelet_cert(&cert_root, "w-tls", &cert_w.leaf_pem, &cert_w.priv_pem);
    write_kubelet_cert(&cert_root, "d-tls", &cert_d.leaf_pem, &cert_d.priv_pem);

    let https_port = free_port();
    let http_port = free_port();

    let make_view = |with_default: bool| {
        let mut tls_listeners = vec![
            ListenerView {
                certificates: Some(vec!["a-tls".into()]),
                hostname: "a.example.com".into(),
                name: "a".into(),
                routes: vec![GatewayRouteView {
                    hostnames: vec!["a.example.com".into()],
                    name: "shop/ra".into(),
                    rules: vec![prefix_rule("shop/a")],
                }],
            },
            ListenerView {
                certificates: Some(vec!["w-tls".into()]),
                hostname: "*.example.com".into(),
                name: "wild".into(),
                routes: vec![GatewayRouteView {
                    hostnames: vec!["*.example.com".into()],
                    name: "shop/rw".into(),
                    rules: vec![prefix_rule("shop/w")],
                }],
            },
        ];
        if with_default {
            tls_listeners.push(ListenerView {
                certificates: Some(vec!["d-tls".into()]),
                hostname: "*".into(),
                name: "default".into(),
                routes: vec![GatewayRouteView {
                    hostnames: vec!["*".into()],
                    name: "shop/rd".into(),
                    rules: vec![prefix_rule("shop/d")],
                }],
            });
        }
        let listeners = BTreeMap::from([
            (https_port, tls_listeners),
            (
                http_port,
                vec![ListenerView {
                    certificates: None,
                    hostname: "*".into(),
                    name: "plain".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["*".into()],
                        name: "shop/rh".into(),
                        rules: vec![prefix_rule("shop/h")],
                    }],
                }],
            ),
        ]);
        gw_view(listeners, services.clone())
    };

    let (api, api_tx) =
        mesh_api_live((make_view(false).to_json(), "\"1-v1\"".into()), TIMEOUT).await;
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "gw-test-cred").unwrap();

    let config = GatewayConfig {
        ports: vec![http_port, https_port],
        https_ports: BTreeSet::from([https_port]),
        cert_dir: cert_root,
        cert_poll: Duration::from_millis(100),
        controller: Some(GatewayController {
            url: format!("https://{}", api.addr),
            ca: api.ca_pem.clone(),
            server_name: None,
            token_file: auth_file,
            gateway_name: "web-gw".into(),
        }),
        redirect,
        ..GatewayConfig::default()
    };

    let gw = Gateway::new(config.clone());
    let follower = GatewayFollower::new(&config, gw.state().clone())
        .unwrap()
        .unwrap();
    let bound = gw.bind(false).unwrap();
    let http_addr = bound.iter().find(|(_, a)| a.port() == http_port).unwrap().1;
    let https_addr = bound
        .iter()
        .find(|(_, a)| a.port() == https_port)
        .unwrap()
        .1;
    gw.spawn(bound);

    let mut metrics = Metrics::new("gateway", "test");
    gw.state().register(&mut metrics);
    let metrics = Arc::new(metrics);
    let router = admin::router(metrics.clone(), gw.readiness());

    tokio::spawn(follower.run(std::future::pending()));
    tokio::spawn(gw.state().clone().run_age(std::future::pending()));
    tokio::spawn(gw.state().certs().clone().run(std::future::pending()));

    wait_ready(&router).await;
    // Wait until a-tls and w-tls are loaded in CertStore.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if counter_for(
            &metrics.encode(),
            "mimic_gateway_certificates",
            &["state=\"loaded\""],
        ) >= 2.0
        {
            break;
        }
        assert!(Instant::now() < deadline, "certificates did not load");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 1. SNI a.example.com verifies a-tls and routes to backend A.
    let cfg_a = Arc::new(client_config_for_ca(
        cert_a.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"http/1.1".to_vec()],
    ));
    let (resp_a, _) = tls_get(https_addr, cfg_a, "a.example.com", "a.example.com").await;
    assert!(resp_a.starts_with("HTTP/1.1 200"));
    assert!(resp_a.ends_with("from-a"));

    // 2. SNI b.example.com verifies w-tls and routes to backend W.
    let cfg_w = Arc::new(client_config_for_ca(
        cert_w.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"http/1.1".to_vec()],
    ));
    let (resp_w, _) = tls_get(https_addr, cfg_w, "b.example.com", "b.example.com").await;
    assert!(resp_w.starts_with("HTTP/1.1 200"));
    assert!(resp_w.ends_with("from-w"));

    // 3. SNI none.org gets a TLS alert and increments result="no_certificate" by 1.
    let before_nocert = counter_for(
        &metrics.encode(),
        "mimic_gateway_tls_handshakes_total",
        &["result=\"no_certificate\""],
    );
    let tcp_none = TcpStream::connect(https_addr).await.unwrap();
    let cfg_any = Arc::new(client_config_for_ca(
        cert_a.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"http/1.1".to_vec()],
    ));
    let res_none = tokio::time::timeout(
        TIMEOUT,
        TlsConnector::from(cfg_any).connect(
            ServerName::try_from("none.org".to_string()).unwrap(),
            tcp_none,
        ),
    )
    .await
    .expect("handshake should fail promptly");
    assert!(res_none.is_err(), "unmatched SNI must fail with TLS alert");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let after_nocert = counter_for(
        &metrics.encode(),
        "mimic_gateway_tls_handshakes_total",
        &["result=\"no_certificate\""],
    );
    assert_eq!(after_nocert, before_nocert + 1.0);

    // 4. Add default `*` listener with d-tls: client without SNI gets d-tls and routes to backend D.
    let _ = api_tx.send((make_view(true).to_json(), "\"2-v2\"".into()));
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if counter_for(
            &metrics.encode(),
            "mimic_gateway_certificates",
            &["state=\"loaded\""],
        ) >= 3.0
        {
            break;
        }
        assert!(Instant::now() < deadline, "d-tls did not load");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut cfg_nosni =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(ExactCertVerifier(cert_d.leaf_der.clone())))
            .with_no_client_auth();
    cfg_nosni.enable_sni = false;
    cfg_nosni.alpn_protocols = vec![b"http/1.1".to_vec()];
    let (resp_d, _) = tls_get(
        https_addr,
        Arc::new(cfg_nosni),
        "default.example.com",
        "any.test",
    )
    .await;
    assert!(resp_d.starts_with("HTTP/1.1 200"));
    assert!(resp_d.ends_with("from-d"));

    // 5. Plain HTTP listener in the same process still serves HTTP.
    let mut plain = TcpStream::connect(http_addr).await.unwrap();
    plain
        .write_all(b"GET / HTTP/1.1\r\nHost: plain.test\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut plain_resp = Vec::new();
    plain.read_to_end(&mut plain_resp).await.unwrap();
    let plain_text = String::from_utf8_lossy(&plain_resp);
    assert!(plain_text.starts_with("HTTP/1.1 200"));
    assert!(plain_text.ends_with("from-http"));

    // 6. Access lines: tls: true, sni (absent when no SNI), listener; no access line for failed handshake.
    logs.settled().await;
    let lines = logs.access();
    assert_eq!(
        lines.len(),
        4,
        "3 TLS + 1 HTTP requests, 0 for failed handshake"
    );
    assert_eq!(lines[0]["tls"], true);
    assert_eq!(lines[0]["sni"], "a.example.com");
    assert_eq!(lines[0]["listener"], "a");
    assert_eq!(lines[1]["tls"], true);
    assert_eq!(lines[1]["sni"], "b.example.com");
    assert_eq!(lines[1]["listener"], "wild");
    assert_eq!(lines[2]["tls"], true);
    assert!(
        lines[2].get("sni").is_none(),
        "no-SNI request must omit sni"
    );
    assert_eq!(lines[2]["listener"], "default");
    assert!(lines[3].get("tls").is_none());
    assert_eq!(lines[3]["listener"], "plain");

    gw.shutdown();
    gw.drain(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn gw_109_tls_versions_ciphers_alpn_no_early_data_plain_http_h2_preface_and_header_timeout() {
    let _logs = capture_logs();
    let (addr_a, hits_a) = start_backend("ok-109").await;
    let mut no_retry = defaults();
    no_retry.retries = 0;
    let vip_a = vip(11);
    let redirect = BTreeMap::from([(vip_a, addr_a)]);
    let services = BTreeMap::from([("shop/a".to_string(), svc_view(vec![vip_a], Some(no_retry)))]);
    let cert_a = make_bundle("ca-109", &["a.example.com"]);

    let dir = tempfile::tempdir().unwrap();
    let cert_root = dir.path().join("certs");
    write_kubelet_cert(&cert_root, "a-tls", &cert_a.leaf_pem, &cert_a.priv_pem);

    let https_port = free_port();
    let view = gw_view(
        BTreeMap::from([(
            https_port,
            vec![ListenerView {
                certificates: Some(vec!["a-tls".into()]),
                hostname: "a.example.com".into(),
                name: "a".into(),
                routes: vec![GatewayRouteView {
                    hostnames: vec!["a.example.com".into()],
                    name: "shop/ra".into(),
                    rules: vec![prefix_rule("shop/a")],
                }],
            }],
        )]),
        services,
    );
    let (api, _api_tx) = mesh_api_live((view.to_json(), "\"1-109\"".into()), TIMEOUT).await;
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "gw-test-cred").unwrap();

    let config = GatewayConfig {
        ports: vec![https_port],
        https_ports: BTreeSet::from([https_port]),
        header_timeout: Duration::from_secs(1),
        cert_dir: cert_root,
        cert_poll: Duration::from_millis(100),
        controller: Some(GatewayController {
            url: format!("https://{}", api.addr),
            ca: api.ca_pem.clone(),
            server_name: None,
            token_file: auth_file,
            gateway_name: "web-gw".into(),
        }),
        redirect,
        ..GatewayConfig::default()
    };
    let gw = Gateway::new(config.clone());
    let follower = GatewayFollower::new(&config, gw.state().clone())
        .unwrap()
        .unwrap();
    let bound = gw.bind(false).unwrap();
    let https_addr = bound[0].1;
    gw.spawn(bound);

    let mut metrics = Metrics::new("gateway", "test");
    gw.state().register(&mut metrics);
    let metrics = Arc::new(metrics);
    let router = admin::router(metrics.clone(), gw.readiness());

    tokio::spawn(follower.run(std::future::pending()));
    tokio::spawn(gw.state().clone().run_age(std::future::pending()));
    tokio::spawn(gw.state().certs().clone().run(std::future::pending()));
    wait_ready(&router).await;

    let deadline = Instant::now() + TIMEOUT;
    loop {
        if counter_for(
            &metrics.encode(),
            "mimic_gateway_certificates",
            &["state=\"loaded\""],
        ) >= 1.0
        {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 1. TLS 1.2 succeeds.
    let cfg_12 = Arc::new(client_config_for_ca(
        cert_a.ca_der.clone(),
        &[&rustls::version::TLS12],
        vec![b"http/1.1".to_vec()],
    ));
    let (r12, alpn12) = tls_get(https_addr, cfg_12, "a.example.com", "a.example.com").await;
    assert!(r12.starts_with("HTTP/1.1 200"));
    assert_eq!(alpn12.as_deref(), Some(&b"http/1.1"[..]));

    // 2. TLS 1.3 succeeds, and ALPN [h2, http/1.1] selects http/1.1.
    let cfg_13 = Arc::new(client_config_for_ca(
        cert_a.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"h2".to_vec(), b"http/1.1".to_vec()],
    ));
    let (r13, alpn13) = tls_get(https_addr, cfg_13, "a.example.com", "a.example.com").await;
    assert!(r13.starts_with("HTTP/1.1 200"));
    assert_eq!(alpn13.as_deref(), Some(&b"http/1.1"[..]));

    // 3. ALPN [h2] only -> alert no_application_protocol.
    let cfg_h2 = Arc::new(client_config_for_ca(
        cert_a.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"h2".to_vec()],
    ));
    let tcp_h2 = TcpStream::connect(https_addr).await.unwrap();
    let err_h2 = TlsConnector::from(cfg_h2)
        .connect(
            ServerName::try_from("a.example.com".to_string()).unwrap(),
            tcp_h2,
        )
        .await
        .expect_err("h2-only ALPN must be rejected");
    let inner_tls = err_h2.get_ref().and_then(|e| e.downcast_ref::<TlsError>());
    assert!(
        matches!(
            inner_tls,
            Some(TlsError::AlertReceived(
                rustls::AlertDescription::NoApplicationProtocol
            ))
        ),
        "expected no_application_protocol alert"
    );

    // 4. Raw TLS 1.1 ClientHello -> TLS alert (0x15) and no ServerHello.
    let ch_11 = build_raw_client_hello(0x0302, &[0xc02f], Some("a.example.com"));
    let mut c11 = TcpStream::connect(https_addr).await.unwrap();
    c11.write_all(&ch_11).await.unwrap();
    let mut buf11 = [0u8; 64];
    let n11 = tokio::time::timeout(TIMEOUT, c11.read(&mut buf11))
        .await
        .unwrap()
        .unwrap();
    assert!(n11 >= 7, "expected TLS alert record for TLS 1.1");
    assert_eq!(
        buf11[0], 0x15,
        "first record must be an alert, not ServerHello"
    );

    // 5. Raw TLS 1.2 ClientHello with only CBC/RSA suites -> alert handshake_failure (40).
    let ch_cbc = build_raw_client_hello(0x0303, &[0x002f, 0xc013], Some("a.example.com"));
    let mut c_cbc = TcpStream::connect(https_addr).await.unwrap();
    c_cbc.write_all(&ch_cbc).await.unwrap();
    let mut buf_cbc = [0u8; 64];
    let n_cbc = tokio::time::timeout(TIMEOUT, c_cbc.read(&mut buf_cbc))
        .await
        .unwrap()
        .unwrap();
    assert!(
        n_cbc >= 7,
        "expected TLS alert record for legacy cipher suites"
    );
    assert_eq!(buf_cbc[0], 0x15);
    assert_eq!(buf_cbc[6], 40, "expected handshake_failure (40) alert");

    // 6. Resumed session with early data enabled: early data is refused.
    let mut cfg_ed = client_config_for_ca(
        cert_a.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"http/1.1".to_vec()],
    );
    cfg_ed.enable_early_data = true;
    let cfg_ed = Arc::new(cfg_ed);
    let (r_first, _) = tls_get(https_addr, cfg_ed.clone(), "a.example.com", "a.example.com").await;
    assert!(r_first.starts_with("HTTP/1.1 200"));
    // Second connection using the same ClientConfig (resumed session).
    let tcp_res = TcpStream::connect(https_addr).await.unwrap();
    let mut tls_res = TlsConnector::from(cfg_ed)
        .connect(
            ServerName::try_from("a.example.com".to_string()).unwrap(),
            tcp_res,
        )
        .await
        .expect("resumed handshake");
    assert_eq!(
        tls_res.get_ref().1.handshake_kind(),
        Some(HandshakeKind::Resumed),
        "second connection must resume via shared server session cache"
    );
    assert!(
        !tls_res.get_ref().1.is_early_data_accepted(),
        "early data must be refused"
    );
    tls_res
        .write_all(b"GET / HTTP/1.1\r\nHost: a.example.com\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut r_res = Vec::new();
    let _ = tls_res.read_to_end(&mut r_res).await;
    assert!(String::from_utf8_lossy(&r_res).starts_with("HTTP/1.1 200"));

    // 7. Plain HTTP on HTTPS port gets no HTTP answer and closes.
    let mut c_plain = TcpStream::connect(https_addr).await.unwrap();
    c_plain
        .write_all(b"GET / HTTP/1.1\r\nHost: a.example.com\r\n\r\n")
        .await
        .unwrap();
    let mut plain_out = Vec::new();
    let _ = tokio::time::timeout(TIMEOUT, c_plain.read_to_end(&mut plain_out))
        .await
        .expect("plain HTTP on HTTPS port must close");
    assert!(
        !String::from_utf8_lossy(&plain_out).contains("HTTP/"),
        "plain HTTP on HTTPS port must never get an HTTP answer"
    );

    // 8. Post-TLS HTTP/2 preface + SETTINGS gets no HTTP/2 frame and reaches no backend.
    let hits_before_h2 = hits_a.load(Ordering::SeqCst);
    let cfg_post_h2 = Arc::new(client_config_for_ca(
        cert_a.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"http/1.1".to_vec()],
    ));
    let tcp_post_h2 = TcpStream::connect(https_addr).await.unwrap();
    let mut tls_post_h2 = TlsConnector::from(cfg_post_h2)
        .connect(
            ServerName::try_from("a.example.com".to_string()).unwrap(),
            tcp_post_h2,
        )
        .await
        .unwrap();
    tls_post_h2
        .write_all(&h2_frames::client_start())
        .await
        .unwrap();
    let mut h2_out = Vec::new();
    let _ = tokio::time::timeout(TIMEOUT, tls_post_h2.read_to_end(&mut h2_out))
        .await
        .expect("H2 preface over TLS must close");
    // Must not start with an HTTP/2 SETTINGS frame header (type 0x04 at byte 3).
    assert!(
        !(h2_out.len() >= 9 && h2_out[3] == 0x04),
        "must not answer with HTTP/2 frame on HTTPS listener"
    );
    assert_eq!(
        hits_a.load(Ordering::SeqCst),
        hits_before_h2,
        "H2 preface over TLS must reach no backend"
    );

    // 9. Half ClientHello stops -> closed within header_timeout (1s) + 1s, result="failed" grows.
    let failed_before = counter_for(
        &metrics.encode(),
        "mimic_gateway_tls_handshakes_total",
        &["result=\"failed\""],
    );
    let full_ch = build_raw_client_hello(0x0303, &[0x1301], Some("a.example.com"));
    let start = Instant::now();
    let mut c_half = TcpStream::connect(https_addr).await.unwrap();
    c_half
        .write_all(&full_ch[..full_ch.len() / 2])
        .await
        .unwrap();
    let mut sink = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(2), c_half.read_to_end(&mut sink)).await;
    assert!(closed.is_ok(), "half ClientHello must close within 2s");
    assert!(
        start.elapsed() >= Duration::from_millis(850),
        "must wait for header_timeout before closing"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    let failed_after = counter_for(
        &metrics.encode(),
        "mimic_gateway_tls_handshakes_total",
        &["result=\"failed\""],
    );
    assert!(
        failed_after >= failed_before + 1.0,
        "half ClientHello timeout must increment result=failed"
    );

    gw.shutdown();
    gw.drain(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn gw_110_misdirected_returns_421_closes_and_rate_limits_refusal_lines() {
    let logs = capture_logs();
    let (addr_a, hits_a) = start_backend("from-a").await;
    let (addr_w, hits_w) = start_backend("from-w").await;
    let mut no_retry = defaults();
    no_retry.retries = 0;
    let (vip_a, vip_w) = (vip(21), vip(22));
    let redirect = BTreeMap::from([(vip_a, addr_a), (vip_w, addr_w)]);
    let services = BTreeMap::from([
        (
            "shop/a".to_string(),
            svc_view(vec![vip_a], Some(no_retry.clone())),
        ),
        ("shop/w".to_string(), svc_view(vec![vip_w], Some(no_retry))),
    ]);
    let cert_a = make_bundle("ca-110-a", &["a.example.com"]);
    let cert_w = make_bundle("ca-110-w", &["*.example.com"]);

    let dir = tempfile::tempdir().unwrap();
    let cert_root = dir.path().join("certs");
    write_kubelet_cert(&cert_root, "a-tls", &cert_a.leaf_pem, &cert_a.priv_pem);
    write_kubelet_cert(&cert_root, "w-tls", &cert_w.leaf_pem, &cert_w.priv_pem);

    let https_port = free_port();
    let view = gw_view(
        BTreeMap::from([(
            https_port,
            vec![
                ListenerView {
                    certificates: Some(vec!["a-tls".into()]),
                    hostname: "a.example.com".into(),
                    name: "a".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["a.example.com".into()],
                        name: "shop/ra".into(),
                        rules: vec![prefix_rule("shop/a")],
                    }],
                },
                ListenerView {
                    certificates: Some(vec!["w-tls".into()]),
                    hostname: "*.example.com".into(),
                    name: "wild".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["*.example.com".into()],
                        name: "shop/rw".into(),
                        rules: vec![prefix_rule("shop/w")],
                    }],
                },
            ],
        )]),
        services,
    );
    let (api, _api_tx) = mesh_api_live((view.to_json(), "\"1-110\"".into()), TIMEOUT).await;
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "gw-test-cred").unwrap();

    let config = GatewayConfig {
        ports: vec![https_port],
        https_ports: BTreeSet::from([https_port]),
        cert_dir: cert_root,
        cert_poll: Duration::from_millis(100),
        controller: Some(GatewayController {
            url: format!("https://{}", api.addr),
            ca: api.ca_pem.clone(),
            server_name: None,
            token_file: auth_file,
            gateway_name: "web-gw".into(),
        }),
        redirect,
        ..GatewayConfig::default()
    };
    let gw = Gateway::new(config.clone());
    let follower = GatewayFollower::new(&config, gw.state().clone())
        .unwrap()
        .unwrap();
    let bound = gw.bind(false).unwrap();
    let https_addr = bound[0].1;
    gw.spawn(bound);

    let mut metrics = Metrics::new("gateway", "test");
    gw.state().register(&mut metrics);
    let metrics = Arc::new(metrics);
    let router = admin::router(metrics.clone(), gw.readiness());

    tokio::spawn(follower.run(std::future::pending()));
    tokio::spawn(gw.state().clone().run_age(std::future::pending()));
    tokio::spawn(gw.state().certs().clone().run(std::future::pending()));
    wait_ready(&router).await;

    let deadline = Instant::now() + TIMEOUT;
    loop {
        if counter_for(
            &metrics.encode(),
            "mimic_gateway_certificates",
            &["state=\"loaded\""],
        ) >= 2.0
        {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let cfg_w = Arc::new(client_config_for_ca(
        cert_w.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"http/1.1".to_vec()],
    ));

    // 1. SNI x.example.com (wild) + Host: a.example.com -> 421 misdirected, connection: close, empty body, closes.
    let tcp = TcpStream::connect(https_addr).await.unwrap();
    let mut tls = TlsConnector::from(cfg_w.clone())
        .connect(
            ServerName::try_from("x.example.com".to_string()).unwrap(),
            tcp,
        )
        .await
        .unwrap();
    tls.write_all(b"GET / HTTP/1.1\r\nHost: a.example.com\r\n\r\n")
        .await
        .unwrap();
    let mut raw_421 = Vec::new();
    tokio::time::timeout(TIMEOUT, tls.read_to_end(&mut raw_421))
        .await
        .expect("421 must close connection")
        .unwrap();
    let resp_421 = String::from_utf8_lossy(&raw_421);
    assert!(resp_421.starts_with("HTTP/1.1 421"));
    let lower = resp_421.to_ascii_lowercase();
    assert!(lower.contains("x-mimic-error: misdirected"));
    assert!(lower.contains("connection: close"));
    let (_, body_421) = resp_421.split_once("\r\n\r\n").unwrap();
    assert!(body_421.is_empty(), "421 body must be empty");
    assert_eq!(hits_a.load(Ordering::SeqCst), 0);
    assert_eq!(hits_w.load(Ordering::SeqCst), 0);

    // 2. SNI x.example.com + Host: y.example.com -> 200 from wild.
    let (resp_ok, _) = tls_get(https_addr, cfg_w.clone(), "x.example.com", "y.example.com").await;
    assert!(resp_ok.starts_with("HTTP/1.1 200"));
    assert!(resp_ok.ends_with("from-w"));
    assert_eq!(hits_w.load(Ordering::SeqCst), 1);

    // 3. SNI x.example.com + Host: other.org -> 404 no-route.
    let (resp_404, _) = tls_get(https_addr, cfg_w.clone(), "x.example.com", "other.org").await;
    assert!(resp_404.starts_with("HTTP/1.1 404"));
    assert!(
        resp_404
            .to_ascii_lowercase()
            .contains("x-mimic-error: no-route")
    );

    // 4. 30 misdirected requests within one second -> at most 10 access lines in window, then WARN.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let before_burst = logs
        .access()
        .into_iter()
        .filter(|l| l["reason"] == "misdirected")
        .count();
    for _ in 0..30 {
        let (r, _) = tls_get(https_addr, cfg_w.clone(), "x.example.com", "a.example.com").await;
        assert!(r.starts_with("HTTP/1.1 421"));
    }
    logs.settled().await;
    let burst_lines = logs
        .access()
        .into_iter()
        .filter(|l| l["reason"] == "misdirected")
        .count()
        - before_burst;
    assert!(
        burst_lines <= 10,
        "at most 10 misdirected access lines in one window, got {burst_lines}"
    );
    // Trigger the next window to flush the suppression WARN.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (r, _) = tls_get(https_addr, cfg_w, "x.example.com", "a.example.com").await;
    assert!(r.starts_with("HTTP/1.1 421"));
    logs.settled().await;
    let warned = logs.json().into_iter().any(|l| {
        l["level"] == "WARN"
            && l["message"] == "refusal log limit reached"
            && l["reason"] == "misdirected"
            && l["direction"] == "gateway"
    });
    assert!(warned, "expected refusal log limit WARN for misdirected");
    assert_eq!(hits_a.load(Ordering::SeqCst), 0);

    gw.shutdown();
    gw.drain(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn gw_123_port_protocol_mismatch_fails_closed_and_recovers_on_next_view() {
    let _logs = capture_logs();
    let (addr_a, hits_a) = start_backend("from-tls").await;
    let (addr_b, hits_b) = start_backend("from-http").await;
    let mut no_retry = defaults();
    no_retry.retries = 0;
    let (vip_a, vip_b) = (vip(31), vip(32));
    let redirect = BTreeMap::from([(vip_a, addr_a), (vip_b, addr_b)]);
    let services = BTreeMap::from([
        (
            "shop/a".to_string(),
            svc_view(vec![vip_a], Some(no_retry.clone())),
        ),
        ("shop/b".to_string(), svc_view(vec![vip_b], Some(no_retry))),
    ]);

    let cert_a = make_bundle("ca-123", &["a.example.com"]);
    let dir = tempfile::tempdir().unwrap();
    let cert_root = dir.path().join("certs");
    write_kubelet_cert(&cert_root, "a-tls", &cert_a.leaf_pem, &cert_a.priv_pem);

    let http_port = free_port();
    let https_port = free_port();

    let mismatched_view = gw_view(
        BTreeMap::from([
            (
                http_port,
                vec![ListenerView {
                    certificates: Some(vec!["a-tls".into()]),
                    hostname: "a.example.com".into(),
                    name: "wrong-tls".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["a.example.com".into()],
                        name: "shop/ra".into(),
                        rules: vec![prefix_rule("shop/a")],
                    }],
                }],
            ),
            (
                https_port,
                vec![ListenerView {
                    certificates: None,
                    hostname: "b.example.com".into(),
                    name: "wrong-http".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["b.example.com".into()],
                        name: "shop/rb".into(),
                        rules: vec![prefix_rule("shop/b")],
                    }],
                }],
            ),
        ]),
        services.clone(),
    );

    let matching_view = gw_view(
        BTreeMap::from([
            (
                http_port,
                vec![ListenerView {
                    certificates: None,
                    hostname: "b.example.com".into(),
                    name: "good-http".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["b.example.com".into()],
                        name: "shop/rb".into(),
                        rules: vec![prefix_rule("shop/b")],
                    }],
                }],
            ),
            (
                https_port,
                vec![ListenerView {
                    certificates: Some(vec!["a-tls".into()]),
                    hostname: "a.example.com".into(),
                    name: "good-tls".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["a.example.com".into()],
                        name: "shop/ra".into(),
                        rules: vec![prefix_rule("shop/a")],
                    }],
                }],
            ),
        ]),
        services,
    );

    let (api, api_tx) =
        mesh_api_live((mismatched_view.to_json(), "\"1-bad\"".into()), TIMEOUT).await;
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "gw-test-cred").unwrap();

    let config = GatewayConfig {
        ports: vec![http_port, https_port],
        https_ports: BTreeSet::from([https_port]),
        cert_dir: cert_root,
        cert_poll: Duration::from_millis(100),
        controller: Some(GatewayController {
            url: format!("https://{}", api.addr),
            ca: api.ca_pem.clone(),
            server_name: None,
            token_file: auth_file,
            gateway_name: "web-gw".into(),
        }),
        redirect,
        ..GatewayConfig::default()
    };
    let gw = Gateway::new(config.clone());
    let follower = GatewayFollower::new(&config, gw.state().clone())
        .unwrap()
        .unwrap();
    let bound = gw.bind(false).unwrap();
    let http_addr = bound.iter().find(|(_, a)| a.port() == http_port).unwrap().1;
    let https_addr = bound
        .iter()
        .find(|(_, a)| a.port() == https_port)
        .unwrap()
        .1;
    gw.spawn(bound);

    let mut metrics = Metrics::new("gateway", "test");
    gw.state().register(&mut metrics);
    let metrics = Arc::new(metrics);
    let router = admin::router(metrics.clone(), gw.readiness());

    tokio::spawn(follower.run(std::future::pending()));
    tokio::spawn(gw.state().clone().run_age(std::future::pending()));
    tokio::spawn(gw.state().certs().clone().run(std::future::pending()));
    wait_ready(&router).await;

    let deadline = Instant::now() + TIMEOUT;
    loop {
        if counter_for(
            &metrics.encode(),
            "mimic_gateway_certificates",
            &["state=\"loaded\""],
        ) >= 1.0
        {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 1. Cleartext port with HTTPS view listener -> 404 no-route, backend gets nothing.
    let mut c_http = TcpStream::connect(http_addr).await.unwrap();
    c_http
        .write_all(b"GET / HTTP/1.1\r\nHost: a.example.com\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut http_out = Vec::new();
    c_http.read_to_end(&mut http_out).await.unwrap();
    let http_text = String::from_utf8_lossy(&http_out);
    assert!(http_text.starts_with("HTTP/1.1 404"));
    assert!(
        http_text
            .to_ascii_lowercase()
            .contains("x-mimic-error: no-route")
    );
    assert_eq!(hits_a.load(Ordering::SeqCst), 0);

    // 2. HTTPS port with HTTP view listener -> TLS handshake fails (no_certificate), cleartext gets no HTTP answer.
    let before_nocert = counter_for(
        &metrics.encode(),
        "mimic_gateway_tls_handshakes_total",
        &["result=\"no_certificate\""],
    );
    let cfg_a = Arc::new(client_config_for_ca(
        cert_a.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"http/1.1".to_vec()],
    ));
    let tcp_tls = TcpStream::connect(https_addr).await.unwrap();
    let res = TlsConnector::from(cfg_a.clone())
        .connect(
            ServerName::try_from("b.example.com".to_string()).unwrap(),
            tcp_tls,
        )
        .await;
    assert!(
        res.is_err(),
        "HTTPS port with HTTP view listener must fail handshake"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    let after_nocert = counter_for(
        &metrics.encode(),
        "mimic_gateway_tls_handshakes_total",
        &["result=\"no_certificate\""],
    );
    assert_eq!(after_nocert, before_nocert + 1.0);

    let mut c_plain_on_tls = TcpStream::connect(https_addr).await.unwrap();
    c_plain_on_tls
        .write_all(b"GET / HTTP/1.1\r\nHost: b.example.com\r\n\r\n")
        .await
        .unwrap();
    let mut plain_on_tls = Vec::new();
    let _ = tokio::time::timeout(TIMEOUT, c_plain_on_tls.read_to_end(&mut plain_on_tls)).await;
    assert!(!String::from_utf8_lossy(&plain_on_tls).contains("HTTP/"));
    assert_eq!(hits_b.load(Ordering::SeqCst), 0);

    // 3. Push corrected view: within 1s both ports work without restart.
    let _ = api_tx.send((matching_view.to_json(), "\"2-good\"".into()));
    let recover_deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let mut c = TcpStream::connect(http_addr).await.unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nHost: b.example.com\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut out = Vec::new();
        let _ = c.read_to_end(&mut out).await;
        if String::from_utf8_lossy(&out).ends_with("from-http") {
            break;
        }
        assert!(
            Instant::now() < recover_deadline,
            "HTTP port did not recover within 1s"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let (tls_resp, _) = tls_get(https_addr, cfg_a, "a.example.com", "a.example.com").await;
    assert!(tls_resp.starts_with("HTTP/1.1 200"));
    assert!(tls_resp.ends_with("from-tls"));

    gw.shutdown();
    gw.drain(Duration::from_secs(2)).await;
}

#[derive(Debug)]
struct GateSigningKey {
    inner: Arc<dyn rustls::sign::SigningKey>,
    gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    entered: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
}

impl rustls::sign::SigningKey for GateSigningKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn rustls::sign::Signer>> {
        let inner = self.inner.choose_scheme(offered)?;
        Some(Box::new(GateSigner {
            inner,
            gate: self.gate.clone(),
            entered: self.entered.clone(),
            total: self.total.clone(),
        }))
    }

    fn algorithm(&self) -> rustls::SignatureAlgorithm {
        self.inner.algorithm()
    }
}

#[derive(Debug)]
struct GateSigner {
    inner: Box<dyn rustls::sign::Signer>,
    gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    entered: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
}

impl rustls::sign::Signer for GateSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, TlsError> {
        self.total.fetch_add(1, Ordering::SeqCst);
        self.entered.fetch_add(1, Ordering::SeqCst);
        let (lock, cv) = &*self.gate;
        let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*open {
            open = cv.wait(open).unwrap_or_else(|e| e.into_inner());
        }
        drop(open);
        self.inner.sign(message)
    }

    fn scheme(&self) -> SignatureScheme {
        self.inner.scheme()
    }
}

#[tokio::test]
async fn gw_125_disconnected_client_hello_releases_slot_without_burning_turn() {
    use mimic_sidecar::gateway::tls::HANDSHAKE_TURNS;

    let dir = tempfile::tempdir().unwrap();
    let cert_root = dir.path().join("certs");
    let cert_a = make_bundle("ca-disc", &["a.example.com"]);
    write_kubelet_cert(&cert_root, "a-tls", &cert_a.leaf_pem, &cert_a.priv_pem);

    let (backend_a, _) = start_backend("from-a").await;
    let (backend_http, _) = start_backend("from-http").await;
    let vip_a = vip(41);
    let vip_http = vip(42);
    let http_port = free_port();
    let https_port = free_port();

    let services = BTreeMap::from([
        ("shop/a".to_string(), svc_view(vec![vip_a], None)),
        ("shop/http".to_string(), svc_view(vec![vip_http], None)),
    ]);
    let view = gw_view(
        BTreeMap::from([
            (
                https_port,
                vec![ListenerView {
                    certificates: Some(vec!["a-tls".into()]),
                    hostname: "a.example.com".into(),
                    name: "a".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["a.example.com".into()],
                        name: "shop/ra".into(),
                        rules: vec![prefix_rule("shop/a")],
                    }],
                }],
            ),
            (
                http_port,
                vec![ListenerView {
                    certificates: None,
                    hostname: "plain.test".into(),
                    name: "plain".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["plain.test".into()],
                        name: "shop/rh".into(),
                        rules: vec![prefix_rule("shop/http")],
                    }],
                }],
            ),
        ]),
        services,
    );

    let (api, _api_tx) = mesh_api_live((view.to_json(), "\"1-disc\"".into()), TIMEOUT).await;
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "gw-test-cred").unwrap();

    let config = GatewayConfig {
        ports: vec![http_port, https_port],
        https_ports: BTreeSet::from([https_port]),
        max_connections: 8,
        header_timeout: Duration::from_secs(10),
        cert_dir: cert_root,
        cert_poll: Duration::from_millis(100),
        controller: Some(GatewayController {
            url: format!("https://{}", api.addr),
            ca: api.ca_pem.clone(),
            server_name: None,
            token_file: auth_file,
            gateway_name: "disconnect-gw".into(),
        }),
        redirect: BTreeMap::from([(vip_a, backend_a), (vip_http, backend_http)]),
        ..GatewayConfig::default()
    };

    struct OpenGateOnDrop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl Drop for OpenGateOnDrop {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
            *open = true;
            cv.notify_all();
        }
    }

    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let _gate_guard = OpenGateOnDrop(gate.clone());
    let entered = Arc::new(AtomicUsize::new(0));
    let total_signs = Arc::new(AtomicUsize::new(0));

    let gw = Gateway::new(config.clone());
    {
        let gate = gate.clone();
        let entered = entered.clone();
        let total = total_signs.clone();
        gw.set_cert_wrapper(Arc::new(move |ck| {
            Arc::new(rustls::sign::CertifiedKey::new(
                ck.cert.clone(),
                Arc::new(GateSigningKey {
                    inner: ck.key.clone(),
                    gate: gate.clone(),
                    entered: entered.clone(),
                    total: total.clone(),
                }),
            ))
        }));
    }

    let follower = GatewayFollower::new(&config, gw.state().clone())
        .unwrap()
        .unwrap();
    let bound = gw.bind(false).unwrap();
    let http_addr = bound.iter().find(|(_, a)| a.port() == http_port).unwrap().1;
    let https_addr = bound
        .iter()
        .find(|(_, a)| a.port() == https_port)
        .unwrap()
        .1;
    gw.spawn(bound);

    let mut metrics = Metrics::new("gateway", "test");
    gw.state().register(&mut metrics);
    let metrics = Arc::new(metrics);
    let router = admin::router(metrics.clone(), gw.readiness());

    tokio::spawn(follower.run(std::future::pending()));
    tokio::spawn(gw.state().clone().run_age(std::future::pending()));
    tokio::spawn(gw.state().certs().clone().run(std::future::pending()));

    wait_ready(&router).await;
    let load_deadline = Instant::now() + TIMEOUT;
    loop {
        if counter_for(
            &metrics.encode(),
            "mimic_gateway_certificates",
            &["state=\"loaded\""],
        ) >= 1.0
        {
            break;
        }
        assert!(Instant::now() < load_deadline, "a-tls did not load");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let cfg_a = Arc::new(client_config_for_ca(
        cert_a.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"http/1.1".to_vec()],
    ));

    // Occupy all HANDSHAKE_TURNS (4) inside SigningKey::sign.
    let mut active_clients = Vec::with_capacity(HANDSHAKE_TURNS);
    for _ in 0..HANDSHAKE_TURNS {
        let cfg = cfg_a.clone();
        active_clients.push(tokio::spawn(async move {
            tls_get(https_addr, cfg, "a.example.com", "a.example.com").await
        }));
    }
    let fill_deadline = Instant::now() + TIMEOUT;
    while entered.load(Ordering::SeqCst) < HANDSHAKE_TURNS {
        assert!(
            Instant::now() < fill_deadline,
            "4 turns did not enter SigningKey::sign"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Build a valid TLS 1.3 ClientHello for a.example.com.
    let mut raw_client = rustls::ClientConnection::new(
        cfg_a.clone(),
        ServerName::try_from("a.example.com".to_string()).unwrap(),
    )
    .unwrap();
    let mut client_hello = Vec::new();
    raw_client.write_tls(&mut client_hello).unwrap();

    // Send 16 ClientHellos followed by immediate FIN (8) or RST (8) while all 4 turns are held.
    // Without peer-disconnect eviction in acquire_turn, 4 of these exhaust max_connections=8 for 10s.
    let before_failed = counter_for(
        &metrics.encode(),
        "mimic_gateway_tls_handshakes_total",
        &["result=\"failed\""],
    );
    for i in 0..16usize {
        let mut tcp = TcpStream::connect(https_addr).await.unwrap();
        tcp.write_all(&client_hello).await.unwrap();
        if i % 2 == 0 {
            let _ = tcp.shutdown().await;
        } else {
            let _ = socket2::SockRef::from(&tcp).set_linger(Some(Duration::ZERO));
        }
        drop(tcp);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Wait briefly (< 2s, far below header_timeout=10s) for all 16 disconnects to be recorded.
    let fail_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let after = counter_for(
            &metrics.encode(),
            "mimic_gateway_tls_handshakes_total",
            &["result=\"failed\""],
        );
        if after >= before_failed + 16.0 {
            break;
        }
        assert!(
            Instant::now() < fail_deadline,
            "disconnected ClientHellos did not abort promptly"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Unrelated HTTP listener must still answer 200 promptly (max_connections=8 not exhausted).
    let mut plain = tokio::time::timeout(Duration::from_secs(1), TcpStream::connect(http_addr))
        .await
        .expect("HTTP connect timeout")
        .expect("HTTP connect error");
    plain
        .write_all(b"GET / HTTP/1.1\r\nHost: plain.test\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut plain_resp = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), plain.read_to_end(&mut plain_resp))
        .await
        .expect("HTTP read timeout")
        .expect("HTTP read error");
    let plain_text = String::from_utf8_lossy(&plain_resp);
    assert!(
        plain_text.starts_with("HTTP/1.1 200") && plain_text.ends_with("from-http"),
        "HTTP listener must remain reachable while turns are busy (got {} bytes)",
        plain_text.len()
    );

    // Release the 4 held turns and verify ZERO extra signing turns were burned on dead peers.
    {
        let (lock, cv) = &*gate;
        let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
        *open = true;
        cv.notify_all();
    }
    for h in active_clients {
        let (resp, _) = h.await.expect("active TLS client failed");
        assert!(resp.starts_with("HTTP/1.1 200") && resp.ends_with("from-a"));
    }
    assert_eq!(
        total_signs.load(Ordering::SeqCst),
        HANDSHAKE_TURNS,
        "disconnected peers must not burn any handshake signing turns"
    );

    gw.shutdown();
    gw.drain(Duration::from_secs(2)).await;
}
