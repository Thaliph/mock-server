//! GW-125: gateway TLS handshake flood under 1 CPU (`taskset`), 4-turn semaphore bound,
//! HelloRetryRequest 2nd ClientHello turn enforcement, stalled-after-ClientHello clients,
//! and explicit mutant verification (no turns, and turn only around `into_connection`).
//!
//! Run in release mode for the full 512-loop / 20 s flood budget:
//!   `cargo test --release -p mimic-sidecar --test gateway_tls_flood -- --nocapture`

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::capture_logs;
use common::gateway_rig::free_port;
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use mesh_api::mesh_api_live;
use mimic_core::gateway::view::{GatewayRouteView, GatewayView, ListenerView};
use mimic_core::mesh::policy::defaults;
use mimic_core::mesh::route::{BackendView, MatchView, PathView, RuleView};
use mimic_core::mesh::view::{FORMAT, ServiceView};
use mimic_runtime::admin;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::gateway::config::{GatewayConfig, GatewayController};
use mimic_sidecar::gateway::follow::GatewayFollower;
use mimic_sidecar::gateway::serve::Gateway;
use mimic_sidecar::gateway::tls::{
    HANDSHAKE_TURNS, TurnMode, hrr_trigger_kx_group, in_handshake_turn, run_mutant_handshake_check,
};
use rustls::client::Resumption;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{ClientConfig, RootCertStore, SignatureAlgorithm, SignatureScheme};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

const TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(not(debug_assertions))]
const FLOOD_LOOPS: usize = 512;
#[cfg(debug_assertions)]
const FLOOD_LOOPS: usize = 32;

#[cfg(not(debug_assertions))]
const FLOOD_SECS: u64 = 20;
#[cfg(debug_assertions)]
const FLOOD_SECS: u64 = 3;

#[derive(Debug)]
struct CountingSigningKey {
    inner: Arc<dyn SigningKey>,
    unsigned: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
}

#[derive(Debug)]
struct CountingSigner {
    inner: Box<dyn Signer>,
    unsigned: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
}

impl Signer for CountingSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        self.total.fetch_add(1, Ordering::SeqCst);
        if !in_handshake_turn() {
            self.unsigned.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.sign(message)
    }

    fn scheme(&self) -> SignatureScheme {
        self.inner.scheme()
    }
}

impl SigningKey for CountingSigningKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        let inner = self.inner.choose_scheme(offered)?;
        Some(Box::new(CountingSigner {
            inner,
            unsigned: self.unsigned.clone(),
            total: self.total.clone(),
        }))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        self.inner.algorithm()
    }
}

fn wrap_certified_key(
    ck: Arc<CertifiedKey>,
    unsigned: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
) -> Arc<CertifiedKey> {
    let wrapped: Arc<dyn SigningKey> = Arc::new(CountingSigningKey {
        inner: ck.key.clone(),
        unsigned,
        total,
    });
    Arc::new(CertifiedKey::new(ck.cert.clone(), wrapped))
}

/// Generates a test CA and a CA-signed RSA-2048 end-entity leaf at runtime via `openssl`.
fn generate_rsa_2048(dir: &Path, san: &str) -> (String, String, CertificateDer<'static>) {
    let ca_crt = dir.join("ca.crt");
    let ca_prv = dir.join("ca.prv");
    let leaf_csr = dir.join("leaf.csr");
    let leaf_crt = dir.join("leaf.crt");
    let leaf_prv = dir.join("leaf.prv");
    let ext_cfg = dir.join("ext.cnf");
    fs::write(
        &ext_cfg,
        format!("basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:{san}\n"),
    )
    .unwrap();

    let s1 = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-subj",
            "/CN=gw125-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-days",
            "1",
            "-keyout",
        ])
        .arg(&ca_prv)
        .arg("-out")
        .arg(&ca_crt)
        .status()
        .expect("openssl ca failed");
    assert!(s1.success(), "openssl ca exited non-zero");

    let s2 = Command::new("openssl")
        .args([
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            &format!("/CN={san}"),
            "-keyout",
        ])
        .arg(&leaf_prv)
        .arg("-out")
        .arg(&leaf_csr)
        .status()
        .expect("openssl csr failed");
    assert!(s2.success(), "openssl csr exited non-zero");

    let s3 = Command::new("openssl")
        .args(["x509", "-req", "-days", "1", "-CAcreateserial", "-in"])
        .arg(&leaf_csr)
        .arg("-CA")
        .arg(&ca_crt)
        .arg("-CAkey")
        .arg(&ca_prv)
        .arg("-extfile")
        .arg(&ext_cfg)
        .arg("-out")
        .arg(&leaf_crt)
        .status()
        .expect("openssl sign failed");
    assert!(s3.success(), "openssl sign exited non-zero");

    let leaf_pem = fs::read_to_string(&leaf_crt).unwrap();
    let ca_pem = fs::read_to_string(&ca_crt).unwrap();
    let prv_pem = fs::read_to_string(&leaf_prv).unwrap();
    let ca_parsed = x509_parser::pem::Pem::iter_from_buffer(ca_pem.as_bytes())
        .next()
        .unwrap()
        .unwrap();
    let ca_der = CertificateDer::from(ca_parsed.contents);
    let chain_pem = format!("{leaf_pem}\n{ca_pem}");
    (chain_pem, prv_pem, ca_der)
}

fn load_certified_key(crt_pem: &str, prv_pem: &str) -> Arc<CertifiedKey> {
    let certs: Vec<CertificateDer<'static>> =
        x509_parser::pem::Pem::iter_from_buffer(crt_pem.as_bytes())
            .map(|p| CertificateDer::from(p.unwrap().contents))
            .collect();
    let prv = x509_parser::pem::Pem::iter_from_buffer(prv_pem.as_bytes())
        .next()
        .unwrap()
        .unwrap();
    let der = PrivateKeyDer::try_from(prv.contents).unwrap();
    let provider = rustls::crypto::ring::default_provider();
    let signer = provider.key_provider.load_private_key(der).unwrap();
    Arc::new(CertifiedKey::new(certs, signer))
}

fn write_kubelet_cert(cert_root: &Path, dir_name: &str, crt_pem: &str, prv_pem: &str) {
    let slot_dir = cert_root.join(dir_name);
    let ver_dir = slot_dir.join("..v1");
    fs::create_dir_all(&ver_dir).unwrap();
    fs::write(ver_dir.join("tls.crt"), crt_pem).unwrap();
    fs::write(ver_dir.join("tls.key"), prv_pem).unwrap();
    symlink("..v1", slot_dir.join("..data")).unwrap();
    symlink("..data/tls.crt", slot_dir.join("tls.crt")).unwrap();
    symlink("..data/tls.key", slot_dir.join("tls.key")).unwrap();
}

fn client_config(ca_der: CertificateDer<'static>, force_hrr: bool) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(ca_der).unwrap();
    let mut provider = rustls::crypto::ring::default_provider();
    if force_hrr {
        // Put an unsupported group before X25519 so client sends no X25519 key_share while
        // advertising X25519; server replies with HelloRetryRequest for X25519.
        provider.kx_groups = vec![
            hrr_trigger_kx_group(),
            rustls::crypto::ring::kx_group::X25519,
        ];
    }
    let mut cfg = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.resumption = Resumption::disabled();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

#[tokio::test]
async fn gw_125_mutant_checks_catch_no_turns_and_into_connection_only() {
    let dir = tempfile::tempdir().unwrap();
    let (crt_pem, prv_pem, _) = generate_rsa_2048(dir.path(), "flood.example.com");
    let base_ck = load_certified_key(&crt_pem, &prv_pem);

    // 1. Production TurnMode::All: normal AND HRR have 0 unsigned signatures, peak <= 4.
    for hrr in [false, true] {
        let unsigned = Arc::new(AtomicUsize::new(0));
        let total = Arc::new(AtomicUsize::new(0));
        let ck = wrap_certified_key(base_ck.clone(), unsigned.clone(), total.clone());
        let peak = run_mutant_handshake_check(ck, hrr, TurnMode::All)
            .await
            .expect("All mode handshake must succeed");
        assert!(
            total.load(Ordering::SeqCst) >= 1,
            "must sign during handshake"
        );
        assert_eq!(
            unsigned.load(Ordering::SeqCst),
            0,
            "zero unsigned signatures"
        );
        assert!((1..=HANDSHAKE_TURNS).contains(&peak));
    }

    // 2. Mutant 1 (no turns): wrapper MUST catch unsigned signature (> 0).
    let unsigned_none = Arc::new(AtomicUsize::new(0));
    let total_none = Arc::new(AtomicUsize::new(0));
    let ck_none = wrap_certified_key(base_ck.clone(), unsigned_none.clone(), total_none.clone());
    run_mutant_handshake_check(ck_none, false, TurnMode::None)
        .await
        .expect("None mutant handshake completes");
    assert!(total_none.load(Ordering::SeqCst) >= 1);
    assert!(
        unsigned_none.load(Ordering::SeqCst) >= 1,
        "wrapper must catch gateway without turns"
    );

    // 3. Mutant 2 (turn only around into_connection) with HRR: 2nd ClientHello signs without turn!
    let unsigned_hrr = Arc::new(AtomicUsize::new(0));
    let total_hrr = Arc::new(AtomicUsize::new(0));
    let ck_hrr = wrap_certified_key(base_ck, unsigned_hrr.clone(), total_hrr.clone());
    run_mutant_handshake_check(ck_hrr, true, TurnMode::IntoConnectionOnly)
        .await
        .expect("IntoConnectionOnly HRR mutant handshake completes");
    assert!(total_hrr.load(Ordering::SeqCst) >= 1);
    assert!(
        unsigned_hrr.load(Ordering::SeqCst) >= 1,
        "wrapper must catch turn-only-around-into_connection mutant on HRR"
    );
}

#[tokio::test]
#[ignore = "spawned by gw_125_handshake_flood_normal_hrr_and_stalled_clients under taskset -c 0"]
async fn gw_125_child_server() {
    let _logs = capture_logs();
    let dir_str = std::env::var("MIMIC_GW125_DIR").expect("MIMIC_GW125_DIR");
    let work_dir = Path::new(&dir_str);
    let cert_root = work_dir.join("certs");

    // Backend for HTTP listener.
    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = backend_listener.accept().await {
            tokio::spawn(async move {
                let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    let _ = req.into_body().collect().await;
                    Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(b"http-ok"))))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .auto_date_header(false)
                    .serve_connection(TokioIo::new(tcp), svc)
                    .await;
            });
        }
    });

    let vip_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 244, 15, 1)), 80);
    let mut no_retry = defaults();
    no_retry.retries = 0;
    let svc_val: ServiceView = serde_json::from_value(json!({
        "endpoints": { "80": [{"ip": vip_b.ip(), "port": 80, "ready": true}] },
        "generations": {},
        "ips": [],
        "policy": no_retry,
        "ports": { "80": { "name": "http", "targetPort": 80 } }
    }))
    .unwrap();

    let http_port = free_port();
    let https_port = free_port();
    let admin_port = free_port();

    let rule = RuleView {
        name: None,
        matches: vec![MatchView {
            path: Some(PathView {
                kind: "PathPrefix".into(),
                value: "/".into(),
            }),
            ..MatchView::default()
        }],
        filters: None,
        timeouts: None,
        backends: vec![BackendView {
            invalid: None,
            service: Some("shop/app".into()),
            port: Some(80),
            weight: 1,
        }],
    };
    let listeners = BTreeMap::from([
        (
            http_port,
            vec![ListenerView {
                certificates: None,
                hostname: "*".into(),
                name: "http".into(),
                routes: vec![GatewayRouteView {
                    hostnames: vec!["*".into()],
                    name: "shop/http".into(),
                    rules: vec![rule.clone()],
                }],
            }],
        ),
        (
            https_port,
            vec![ListenerView {
                certificates: Some(vec!["rsa-tls".into()]),
                hostname: "flood.example.com".into(),
                name: "https".into(),
                routes: vec![GatewayRouteView {
                    hostnames: vec!["flood.example.com".into()],
                    name: "shop/https".into(),
                    rules: vec![rule],
                }],
            }],
        ),
    ]);
    let view = GatewayView::from_json(
        &json!({
            "format": FORMAT,
            "gateway": "shop/flood-gw",
            "generations": {},
            "listeners": listeners,
            "services": { "shop/app": svc_val },
        })
        .to_string(),
    )
    .unwrap();

    let (api, _api_tx) = mesh_api_live((view.to_json(), "\"1-flood\"".into()), TIMEOUT).await;
    let auth_file = work_dir.join("auth-cred");
    fs::write(&auth_file, "gw-test-cred").unwrap();

    let config = GatewayConfig {
        ports: vec![http_port, https_port],
        https_ports: BTreeSet::from([https_port]),
        max_connections: 1024,
        cert_dir: cert_root,
        cert_poll: Duration::from_millis(100),
        controller: Some(GatewayController {
            url: format!("https://{}", api.addr),
            ca: api.ca_pem.clone(),
            server_name: None,
            token_file: auth_file,
            gateway_name: "flood-gw".into(),
        }),
        redirect: BTreeMap::from([(vip_b, backend_addr)]),
        ..GatewayConfig::default()
    };

    let unsigned = Arc::new(AtomicUsize::new(0));
    let total = Arc::new(AtomicUsize::new(0));
    let gw = Gateway::new(config.clone());
    {
        let u = unsigned.clone();
        let t = total.clone();
        gw.set_cert_wrapper(Arc::new(move |ck| {
            wrap_certified_key(ck, u.clone(), t.clone())
        }));
    }

    let follower = GatewayFollower::new(&config, gw.state().clone())
        .unwrap()
        .unwrap();
    let bound = gw.bind(false).unwrap();
    gw.spawn(bound);

    let mut metrics = Metrics::new("gateway", "test");
    gw.state().register(&mut metrics);
    let metrics = Arc::new(metrics);
    let router = admin::router(metrics.clone(), gw.readiness());
    let admin_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), admin_port);
    let admin_listener = admin::bind(admin_addr).await.unwrap();

    tokio::spawn(follower.run(std::future::pending()));
    tokio::spawn(gw.state().clone().run_age(std::future::pending()));
    tokio::spawn(gw.state().certs().clone().run(std::future::pending()));

    let stop_file = work_dir.join("stop");
    let stop_fut = async move {
        loop {
            if stop_file.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };

    let admin_handle = tokio::spawn(admin::serve_until(
        admin_listener,
        router,
        Duration::from_secs(2),
        stop_fut,
    ));

    // Wait until view is applied and rsa-tls is loaded.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let m = metrics.encode();
        let loaded = m
            .lines()
            .filter(|l| {
                l.starts_with("mimic_gateway_certificates") && l.contains("state=\"loaded\"")
            })
            .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
            .sum::<f64>();
        if loaded >= 1.0 && gw.state().certs().get("rsa-tls").is_some() {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    fs::write(
        work_dir.join("ready.json"),
        json!({
            "http_port": http_port,
            "https_port": https_port,
            "admin_port": admin_port,
        })
        .to_string(),
    )
    .unwrap();

    let _ = admin_handle.await;
    gw.shutdown();
    gw.drain(Duration::from_secs(2)).await;

    fs::write(
        work_dir.join("stats.json"),
        json!({
            "unsigned_signatures": unsigned.load(Ordering::SeqCst),
            "peak_turns": gw.handshake_peak_turns(),
            "total_signatures": total.load(Ordering::SeqCst),
        })
        .to_string(),
    )
    .unwrap();
}

async fn http_probe(addr: SocketAddr, path: &str, host: &str) -> Duration {
    let start = Instant::now();
    let mut tcp = tokio::time::timeout(Duration::from_secs(1), TcpStream::connect(addr))
        .await
        .unwrap_or_else(|_| panic!("probe {path} ({addr}) connect timeout"))
        .unwrap_or_else(|e| panic!("probe {path} ({addr}) connect error: {e}"));
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    tokio::time::timeout(Duration::from_secs(1), tcp.write_all(req.as_bytes()))
        .await
        .unwrap_or_else(|_| panic!("probe {path} ({addr}) write timeout"))
        .unwrap_or_else(|e| panic!("probe {path} ({addr}) write error: {e}"));
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), tcp.read_to_end(&mut buf))
        .await
        .unwrap_or_else(|_| panic!("probe {path} ({addr}) read timeout"))
        .unwrap_or_else(|e| panic!("probe {path} ({addr}) read error: {e}"));
    let text = String::from_utf8_lossy(&buf);
    assert!(
        text.starts_with("HTTP/1.1 200"),
        "probe {path} ({addr}) must return 200 (got {} bytes)",
        text.len()
    );
    start.elapsed()
}

async fn run_flood_phase(
    https_addr: SocketAddr,
    http_addr: SocketAddr,
    admin_addr: SocketAddr,
    cfg: Arc<ClientConfig>,
    duration_secs: u64,
) {
    let stop = Arc::new(AtomicBool::new(false));
    let buckets: Arc<Vec<AtomicUsize>> = Arc::new(
        (0..=duration_secs as usize)
            .map(|_| AtomicUsize::new(0))
            .collect(),
    );
    let start = Instant::now();

    let mut handles = Vec::with_capacity(FLOOD_LOOPS + 1);
    for _ in 0..FLOOD_LOOPS {
        let stop = stop.clone();
        let cfg = cfg.clone();
        let buckets = buckets.clone();
        handles.push(tokio::spawn(async move {
            let connector = TlsConnector::from(cfg);
            while !stop.load(Ordering::Relaxed) {
                let Ok(Ok(tcp)) =
                    tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(https_addr))
                        .await
                else {
                    continue;
                };
                let name = ServerName::try_from("flood.example.com".to_string()).unwrap();
                // Timeout exceeds server header_timeout (10s) so a client never abandons a
                // handshake and reconnects while the server still holds the prior slot.
                if let Ok(Ok(mut tls)) =
                    tokio::time::timeout(Duration::from_secs(12), connector.connect(name, tcp))
                        .await
                {
                    let sec = start.elapsed().as_secs() as usize;
                    if let Some(b) = buckets.get(sec) {
                        b.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = tls.shutdown().await;
                    let mut drain = [0u8; 1];
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), tls.read(&mut drain)).await;
                }
            }
        }));
    }

    // Probe task: /healthz, /readyz, and HTTP listener every 200ms, each must answer < 1s.
    let probe_stop = stop.clone();
    let probe = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(200));
        while !probe_stop.load(Ordering::Relaxed) {
            interval.tick().await;
            let d_health = http_probe(admin_addr, "/healthz", "localhost").await;
            let d_ready = http_probe(admin_addr, "/readyz", "localhost").await;
            let d_http = http_probe(http_addr, "/", "plain.example").await;
            assert!(d_health < Duration::from_secs(1), "/healthz exceeded 1s");
            assert!(d_ready < Duration::from_secs(1), "/readyz exceeded 1s");
            assert!(d_http < Duration::from_secs(1), "HTTP listener exceeded 1s");
        }
    });

    tokio::time::sleep(Duration::from_secs(duration_secs)).await;
    stop.store(true, Ordering::SeqCst);
    probe.await.expect("probe task panicked");
    // Drain all flood loops concurrently before starting the next phase so prior connections
    // do not overlap with the next phase's 512 loops against max_connections.
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    for h in handles {
        let abort_handle = h.abort_handle();
        if tokio::time::timeout_at(drain_deadline, h).await.is_err() {
            abort_handle.abort();
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    // At least one handshake completed in each full second of the flood.
    for sec in 0..duration_secs as usize {
        let n = buckets[sec].load(Ordering::Relaxed);
        assert!(n >= 1, "second {sec} completed 0 handshakes during flood");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gw_125_handshake_flood_normal_hrr_and_stalled_clients() {
    let dir = tempfile::tempdir().unwrap();
    let cert_root = dir.path().join("certs");
    let (crt_pem, prv_pem, ca_der) = generate_rsa_2048(dir.path(), "flood.example.com");
    write_kubelet_cert(&cert_root, "rsa-tls", &crt_pem, &prv_pem);

    let exe = std::env::current_exe().unwrap();
    let mut cmd = if Path::new("/usr/bin/taskset").exists() {
        let mut c = Command::new("/usr/bin/taskset");
        c.args(["-c", "0"]).arg(&exe);
        c
    } else {
        Command::new(&exe)
    };
    let mut child = cmd
        .args(["--exact", "gw_125_child_server", "--ignored", "--nocapture"])
        .env("MIMIC_GW125_DIR", dir.path())
        .spawn()
        .expect("spawn gw_125_child_server");

    let ready_path = dir.path().join("ready.json");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready_path.exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "child server exited early"
        );
        assert!(
            Instant::now() < deadline,
            "child server did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let ready: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&ready_path).unwrap()).unwrap();
    let http_addr = SocketAddr::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        ready["http_port"].as_u64().unwrap() as u16,
    );
    let https_addr = SocketAddr::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        ready["https_port"].as_u64().unwrap() as u16,
    );
    let admin_addr = SocketAddr::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        ready["admin_port"].as_u64().unwrap() as u16,
    );

    // Run 1: Normal TLS 1.3 flood (no resumption).
    let cfg_normal = client_config(ca_der.clone(), false);
    run_flood_phase(
        https_addr,
        http_addr,
        admin_addr,
        cfg_normal.clone(),
        FLOOD_SECS,
    )
    .await;

    // Run 2: HelloRetryRequest TLS 1.3 flood.
    let cfg_hrr = client_config(ca_der.clone(), true);
    run_flood_phase(https_addr, http_addr, admin_addr, cfg_hrr, FLOOD_SECS).await;

    // Run 3: 100 clients send a full ClientHello and then nothing; new client completes within 1s.
    let mut stalled = Vec::with_capacity(100);
    for _ in 0..100 {
        let mut client = rustls::ClientConnection::new(
            cfg_normal.clone(),
            ServerName::try_from("flood.example.com".to_string()).unwrap(),
        )
        .unwrap();
        let mut ch = Vec::new();
        client.write_tls(&mut ch).unwrap();
        let mut tcp = TcpStream::connect(https_addr).await.unwrap();
        tcp.write_all(&ch).await.unwrap();
        stalled.push(tcp);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let start_new = Instant::now();
    let tcp_new = TcpStream::connect(https_addr).await.unwrap();
    let _tls_new = tokio::time::timeout(
        Duration::from_secs(1),
        TlsConnector::from(cfg_normal).connect(
            ServerName::try_from("flood.example.com".to_string()).unwrap(),
            tcp_new,
        ),
    )
    .await
    .expect("new client must complete handshake within 1s despite 100 stalled clients")
    .expect("new client handshake succeeded");
    assert!(start_new.elapsed() < Duration::from_secs(1));
    drop(stalled);

    // Stop child and verify turn invariants.
    fs::write(dir.path().join("stop"), b"1").unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "child server exited with failure");
    let stats: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("stats.json")).unwrap()).unwrap();
    let total_sigs = stats["total_signatures"].as_u64().unwrap();
    let unsigned_sigs = stats["unsigned_signatures"].as_u64().unwrap();
    let peak_turns = stats["peak_turns"].as_u64().unwrap();
    eprintln!(
        "gw_125 stats: total_signatures={total_sigs} unsigned_signatures={unsigned_sigs} peak_turns={peak_turns}"
    );
    assert!(total_sigs >= 2, "must record RSA-2048 signatures");
    assert_eq!(unsigned_sigs, 0, "0 signatures allowed without a held turn");
    assert!(
        peak_turns <= HANDSHAKE_TURNS as u64,
        "peak concurrent turns must be <= {HANDSHAKE_TURNS}"
    );
}
