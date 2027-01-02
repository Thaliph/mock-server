//! VM-10, VM-12 and VM-22: `mimic-sidecar` role `external` root fetch, `state/root.pem` persistence,
//! `trust/host/` bundle generation, 30-minute renewal window for 1h intermediates, and saved
//! mode/mock snapshot restart behavior, and the start without a known mode (spec §7.11, §12.50).

mod common;

use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::capture_logs;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use mimic_core::discovery::redact::Redactor;
use mimic_runtime::metrics::Metrics;
use mimic_runtime::testing::{Process, http_get, wait_status};
use mimic_sidecar::egress::{EgressMetrics, Snapshot};
use mimic_sidecar::listener::Direction;
use mimic_sidecar::mock::Mock;
use mimic_sidecar::mode::{ModeConfig, ModeState};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256, PublicKeyData, SanType, SubjectPublicKeyInfo,
};
use serde_json::json;
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

const BIN: &str = env!("CARGO_BIN_EXE_mimic-sidecar");

struct FakePki {
    ctrl_ca_pem: String,
    ctrl_tls: Arc<ServerConfig>,
    root_pem: String,
    root_issuer: Issuer<'static, KeyPair>,
}

fn make_fake_pki() -> FakePki {
    let _ = mimic_mesh_tls::ring_provider().install_default();

    // Controller HTTPS cert (SAN 127.0.0.1).
    let mut ctrl_ca_params = CertificateParams::default();
    ctrl_ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ctrl_ca_params
        .distinguished_name
        .push(DnType::CommonName, "ctrl-ca");
    let ctrl_ca_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let ctrl_ca_cert = ctrl_ca_params.self_signed(&ctrl_ca_kp).unwrap();
    let ctrl_issuer = Issuer::from_params(&ctrl_ca_params, &ctrl_ca_kp);

    let mut leaf_params = CertificateParams::default();
    leaf_params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().unwrap())];
    let leaf_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_kp, &ctrl_issuer).unwrap();
    let mut ctrl_cfg =
        ServerConfig::builder_with_provider(Arc::new(mimic_mesh_tls::ring_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf_cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_kp.serialize_der())),
            )
            .unwrap();
    ctrl_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

    // Workload root CA (returned in `root` key on VM listener).
    let mut root_params = CertificateParams::default();
    root_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    root_params
        .distinguished_name
        .push(DnType::CommonName, "workload-root");
    let root_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let root_cert = root_params.self_signed(&root_kp).unwrap();
    let root_issuer = Issuer::new(root_params, root_kp);

    FakePki {
        ctrl_ca_pem: ctrl_ca_cert.pem(),
        ctrl_tls: Arc::new(ctrl_cfg),
        root_pem: root_cert.pem(),
        root_issuer,
    }
}

fn sign_short_intermediate(
    issuer: &Issuer<'static, KeyPair>,
    spki_b64: &str,
    issued_unix: i64,
) -> String {
    let der = STANDARD.decode(spki_b64).unwrap();
    let spki = SubjectPublicKeyInfo::from_der(&der).unwrap();
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.not_before = OffsetDateTime::from_unix_timestamp(issued_unix - 3600).unwrap();
    params.not_after = OffsetDateTime::from_unix_timestamp(issued_unix + 3600).unwrap();
    params.signed_by(&spki, issuer).unwrap().pem()
}

struct ControllerState {
    down: AtomicBool,
    intermediate_reqs: AtomicUsize,
    /// Age of the first intermediate that the controller issues; the later ones are new.
    first_age_secs: AtomicU64,
    egress_body: Mutex<String>,
    egress_mode: Mutex<String>,
    egress_etag: Mutex<String>,
    /// The `Mimic-Mode` of the refusals while the controller is down.
    refusal_mode: Mutex<Option<String>>,
}

async fn start_vm_controller(
    pki: Arc<FakePki>,
    state: Arc<ControllerState>,
    addr: Option<SocketAddr>,
) -> (SocketAddr, tokio::sync::oneshot::Sender<()>) {
    let bind = addr.unwrap_or_else(|| "127.0.0.1:0".parse().unwrap());
    let listener = TcpListener::bind(bind).await.unwrap();
    let local_addr = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(pki.ctrl_tls.clone());
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => {
                    let Ok((tcp, _)) = res else { break; };
                    let acceptor = acceptor.clone();
                    let pki = pki.clone();
                    let state = state.clone();
                    tokio::spawn(async move {
                        let Ok(tls) = acceptor.accept(tcp).await else { return; };
                        let service = service_fn(move |req: Request<Incoming>| {
                            let pki = pki.clone();
                            let state = state.clone();
                            async move {
                                let path = req.uri().path().to_string();
                                let method = req.method().clone();
                                let body_bytes = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|c| c.to_bytes())
                                    .unwrap_or_default();
                                if state.down.load(Ordering::SeqCst) {
                                    let mut refusal = Response::builder();
                                    if let Some(mode) = &*state.refusal_mode.lock().unwrap() {
                                        refusal = refusal.header("mimic-mode", mode);
                                    }
                                    return Ok::<_, hyper::Error>(
                                        refusal
                                            .status(StatusCode::SERVICE_UNAVAILABLE)
                                            .body(Full::new(Bytes::new()))
                                            .unwrap(),
                                    );
                                }
                                if method == Method::POST && path == "/v1/tls/intermediate" {
                                    let age = match state.intermediate_reqs.fetch_add(1, Ordering::SeqCst) {
                                        0 => state.first_age_secs.load(Ordering::SeqCst),
                                        _ => 0,
                                    };
                                    let parsed: serde_json::Value =
                                        serde_json::from_slice(&body_bytes).unwrap();
                                    let spki = parsed["public_key"].as_str().unwrap();
                                    let now = OffsetDateTime::now_utc().unix_timestamp();
                                    let cert_pem =
                                        sign_short_intermediate(&pki.root_issuer, spki, now - age as i64);
                                    let body = json!({
                                        "certificate": cert_pem,
                                        "root": pki.root_pem,
                                    })
                                    .to_string();
                                    return Ok(Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from(body)))
                                        .unwrap());
                                }
                                if method == Method::GET && path == "/v1/workloads/pay/egress" {
                                    let body = state.egress_body.lock().unwrap().clone();
                                    let mode = state.egress_mode.lock().unwrap().clone();
                                    let etag = state.egress_etag.lock().unwrap().clone();
                                    return Ok(Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .header("etag", etag)
                                        .header("mimic-mode", mode)
                                        .body(Full::new(Bytes::from(body)))
                                        .unwrap());
                                }
                                Ok(Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(Full::new(Bytes::new()))
                                    .unwrap())
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(tls), service)
                            .await;
                    });
                }
            }
        }
    });
    (local_addr, stop_tx)
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn external_env<'a>(
    url: &'a str,
    ca_pem: &'a str,
    auth_file: &'a str,
    trust_dir: &'a str,
) -> Vec<(&'a str, &'a str)> {
    vec![
        ("MIMIC_ROLE", "external"),
        ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
        ("MIMIC_INBOUND_ADDRS", "127.0.0.1:0"),
        ("MIMIC_OUTBOUND_ADDRS", "127.0.0.1:0"),
        ("MIMIC_SHUTDOWN_GRACE", "2s"),
        ("MIMIC_WORKLOAD", "pay"),
        ("MIMIC_POD_NAMESPACE", "shop"),
        ("MIMIC_CONTROLLER_URL", url),
        ("MIMIC_CONTROLLER_CA", ca_pem),
        ("MIMIC_TLS_TOKEN_FILE", auth_file),
        ("MIMIC_TRUST_DIR", trust_dir),
    ]
}

fn save_mode(trust_dir: &Path, mode: &str) {
    let state = trust_dir.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let saved = json!({"latency_factor": 1, "mode": mode}).to_string();
    fs::write(state.join("mode"), saved).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_10_root_fetch_trust_bundle_and_permissions() {
    let _logs = capture_logs();
    let pki = Arc::new(make_fake_pki());
    let state = Arc::new(ControllerState {
        down: AtomicBool::new(false),
        intermediate_reqs: AtomicUsize::new(0),
        first_age_secs: AtomicU64::new(0),
        egress_body: Mutex::new(json!({"format": 2, "authorities": {}}).to_string()),
        egress_mode: Mutex::new("discovery".into()),
        egress_etag: Mutex::new("\"1-vm10\"".into()),
        refusal_mode: Mutex::new(None),
    });
    let (ctrl_addr, _stop) = start_vm_controller(pki.clone(), state.clone(), None).await;
    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm10-cred").unwrap();
    let trust_dir = dir.path().join("trust_root");
    let url = format!("https://{ctrl_addr}");

    let env = external_env(
        &url,
        &pki.ctrl_ca_pem,
        auth_file.to_str().unwrap(),
        trust_dir.to_str().unwrap(),
    );
    let mut proc = Process::spawn(BIN, &env);
    let admin = proc.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));

    // state/ mode 0700, state/root.pem mode 0644 matching controller root, no bin/ dir.
    let state_dir = trust_dir.join("state");
    assert_eq!(mode_of(&state_dir), 0o700);
    let root_path = state_dir.join("root.pem");
    assert!(
        root_path.is_file(),
        "state/root.pem must exist before readyz"
    );
    assert_eq!(mode_of(&root_path), 0o644);
    assert_eq!(
        fs::read_to_string(&root_path).unwrap().trim(),
        pki.root_pem.trim()
    );
    assert!(
        !trust_dir.join("bin").exists(),
        "external role must write no bin/"
    );

    // trust/host/ mode 0755 with all 5 files mode 0644; ca-bundle.pem ends with root.
    let host_dir = trust_dir.join("trust").join("host");
    assert_eq!(mode_of(&host_dir), 0o755);
    for name in [
        "image-ca.pem",
        "mimic-ca.pem",
        "ca-bundle.pem",
        "node-extra-ca.pem",
        "truststore.p12",
    ] {
        let p = host_dir.join(name);
        assert!(p.is_file(), "missing trust file {name}");
        assert_eq!(mode_of(&p), 0o644, "wrong mode on {name}");
    }
    let bundle = fs::read_to_string(host_dir.join("ca-bundle.pem")).unwrap();
    let root_pem_trimmed = pki.root_pem.trim();
    assert!(
        bundle.trim().ends_with(root_pem_trimmed),
        "ca-bundle.pem must end with the workload root"
    );

    proc.terminate();
    let _ = proc.wait_exit(Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_10_saved_root_starts_fast_when_controller_is_down() {
    let _logs = capture_logs();
    let pki = Arc::new(make_fake_pki());
    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm10-cred").unwrap();
    let trust_dir = dir.path().join("trust_root");
    let state_dir = trust_dir.join("state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(state_dir.join("root.pem"), &pki.root_pem).unwrap();
    save_mode(&trust_dir, "discovery");

    // Closed port: controller unreachable.
    let dead_port = common::gateway_rig::free_port();
    let url = format!("https://127.0.0.1:{dead_port}");
    let env = external_env(
        &url,
        &pki.ctrl_ca_pem,
        auth_file.to_str().unwrap(),
        trust_dir.to_str().unwrap(),
    );
    let started = Instant::now();
    let mut proc = Process::spawn(BIN, &env);
    let admin = proc.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(2));
    assert!(started.elapsed() < Duration::from_secs(2));

    let bundle = fs::read_to_string(trust_dir.join("trust/host/ca-bundle.pem")).unwrap();
    assert!(bundle.trim().ends_with(pki.root_pem.trim()));
    proc.terminate();
    let _ = proc.wait_exit(Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_10_saved_root_waits_for_intermediate_before_ready() {
    let _logs = capture_logs();
    let pki = Arc::new(make_fake_pki());
    let state = Arc::new(ControllerState {
        down: AtomicBool::new(false),
        intermediate_reqs: AtomicUsize::new(0),
        first_age_secs: AtomicU64::new(0),
        egress_body: Mutex::new("{}".into()),
        egress_mode: Mutex::new("discovery".into()),
        egress_etag: Mutex::new("\"v1\"".into()),
        refusal_mode: Mutex::new(None),
    });
    // Delay the controller response by 300 ms to simulate startup latency.
    let bind = "127.0.0.1:0".parse::<SocketAddr>().unwrap();
    let listener = TcpListener::bind(bind).await.unwrap();
    let ctrl_addr = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(pki.ctrl_tls.clone());
    let pki_srv = pki.clone();
    let state_srv = state.clone();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => {
                    let Ok((tcp, _)) = res else { break; };
                    let acceptor = acceptor.clone();
                    let pki = pki_srv.clone();
                    let state = state_srv.clone();
                    tokio::spawn(async move {
                        let Ok(tls) = acceptor.accept(tcp).await else { return; };
                        let service = service_fn(move |req: Request<Incoming>| {
                            let pki = pki.clone();
                            let state = state.clone();
                            async move {
                                let path = req.uri().path().to_string();
                                let method = req.method().clone();
                                let body_bytes = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|c| c.to_bytes())
                                    .unwrap_or_default();
                                if method == Method::POST && path == "/v1/tls/intermediate" {
                                    tokio::time::sleep(Duration::from_millis(300)).await;
                                    state.intermediate_reqs.fetch_add(1, Ordering::SeqCst);
                                    let parsed: serde_json::Value =
                                        serde_json::from_slice(&body_bytes).unwrap();
                                    let spki = parsed["public_key"].as_str().unwrap();
                                    let now = OffsetDateTime::now_utc().unix_timestamp();
                                    let cert_pem = sign_short_intermediate(&pki.root_issuer, spki, now);
                                    let body = json!({
                                        "certificate": cert_pem,
                                        "root": pki.root_pem,
                                    })
                                    .to_string();
                                    return Ok::<_, hyper::Error>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "application/json")
                                            .body(Full::new(Bytes::from(body)))
                                            .unwrap(),
                                    );
                                }
                                if method == Method::GET && path == "/v1/workloads/pay/egress" {
                                    return Ok(Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .header("etag", "\"v1\"")
                                        .header("mimic-mode", "discovery")
                                        .body(Full::new(Bytes::from("{}")))
                                        .unwrap());
                                }
                                Ok(Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(Full::new(Bytes::new()))
                                    .unwrap())
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(tls), service)
                            .await;
                    });
                }
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm10-cred").unwrap();
    let trust_dir = dir.path().join("trust_root");
    let state_dir = trust_dir.join("state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(state_dir.join("root.pem"), &pki.root_pem).unwrap();
    save_mode(&trust_dir, "discovery");

    let url = format!("https://{ctrl_addr}");
    let env = external_env(
        &url,
        &pki.ctrl_ca_pem,
        auth_file.to_str().unwrap(),
        trust_dir.to_str().unwrap(),
    );
    let mut proc = Process::spawn(BIN, &env);
    let admin = proc.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(3));
    let (_, metrics) = http_get(admin, "/metrics");
    assert!(
        metrics.contains("mimic_tls_intermediate_requests_total{result=\"ok\"} 1"),
        "with a saved root and a 300 ms controller, intermediate must be loaded at /readyz 200: {metrics}"
    );
    assert!(state.intermediate_reqs.load(Ordering::SeqCst) >= 1);
    proc.terminate();
    let _ = proc.wait_exit(Duration::from_secs(5));
    let _ = stop_tx.send(());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_10_saved_root_erroring_controller_ready_within_2s() {
    let _logs = capture_logs();
    let pki = Arc::new(make_fake_pki());
    let state = Arc::new(ControllerState {
        down: AtomicBool::new(true),
        intermediate_reqs: AtomicUsize::new(0),
        first_age_secs: AtomicU64::new(0),
        egress_body: Mutex::new("{}".into()),
        egress_mode: Mutex::new("discovery".into()),
        egress_etag: Mutex::new("\"v1\"".into()),
        refusal_mode: Mutex::new(None),
    });
    let (ctrl_addr, stop_tx) = start_vm_controller(pki.clone(), state, None).await;

    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm10-cred").unwrap();
    let trust_dir = dir.path().join("trust_root");
    let state_dir = trust_dir.join("state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(state_dir.join("root.pem"), &pki.root_pem).unwrap();
    save_mode(&trust_dir, "discovery");

    let url = format!("https://{ctrl_addr}");
    let env = external_env(
        &url,
        &pki.ctrl_ca_pem,
        auth_file.to_str().unwrap(),
        trust_dir.to_str().unwrap(),
    );
    let started = Instant::now();
    let mut proc = Process::spawn(BIN, &env);
    let admin = proc.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(2));
    assert!(started.elapsed() < Duration::from_secs(2));
    proc.terminate();
    let _ = proc.wait_exit(Duration::from_secs(5));
    let _ = stop_tx.send(());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_10_missing_root_waits_10s_then_saves_on_recovery() {
    let _logs = capture_logs();
    let pki = Arc::new(make_fake_pki());
    let state = Arc::new(ControllerState {
        down: AtomicBool::new(true),
        intermediate_reqs: AtomicUsize::new(0),
        first_age_secs: AtomicU64::new(0),
        egress_body: Mutex::new(json!({"format": 2, "authorities": {}}).to_string()),
        egress_mode: Mutex::new("discovery".into()),
        egress_etag: Mutex::new("\"1-vm10\"".into()),
        refusal_mode: Mutex::new(None),
    });
    let (ctrl_addr, _stop) = start_vm_controller(pki.clone(), state.clone(), None).await;
    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm10-cred").unwrap();
    let trust_dir = dir.path().join("trust_root");
    save_mode(&trust_dir, "discovery");
    let url = format!("https://{ctrl_addr}");
    let env = external_env(
        &url,
        &pki.ctrl_ca_pem,
        auth_file.to_str().unwrap(),
        trust_dir.to_str().unwrap(),
    );

    let started = Instant::now();
    let mut proc = Process::spawn(BIN, &env);
    let line = proc.wait_log(Duration::from_secs(15), |v| {
        v["message"] == "admin listening"
    });
    let admin: SocketAddr = line["addr"].as_str().expect("addr field").parse().unwrap();
    let elapsed = started.elapsed();
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));
    assert!(
        elapsed >= Duration::from_secs(9) && elapsed <= Duration::from_secs(13),
        "expected ~10s wait without root, got {elapsed:?}"
    );
    proc.wait_log(Duration::from_secs(2), |v| {
        v["level"] == "INFO" && v["message"] == "root not available"
    });
    assert!(!trust_dir.join("state/root.pem").exists());
    let bundle = fs::read_to_string(trust_dir.join("trust/host/ca-bundle.pem")).unwrap();
    assert!(!bundle.contains(pki.root_pem.trim()));

    // Bring controller back: sidecar saves root.pem and logs "root saved, restart to intercept".
    state.down.store(false, Ordering::SeqCst);
    proc.wait_log(Duration::from_secs(15), |v| {
        v["level"] == "INFO" && v["message"] == "root saved, restart to intercept"
    });
    assert!(trust_dir.join("state/root.pem").is_file());
    assert_eq!(mode_of(&trust_dir.join("state/root.pem")), 0o644);
    // Intermediate must not be installed without restart.
    assert!(
        !proc
            .logs()
            .iter()
            .any(|v| v["message"] == "intermediate certificate installed"),
        "must not intercept after late root save without restart"
    );

    proc.terminate();
    let _ = proc.wait_exit(Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_12_restarts_into_saved_mock_mode_when_controller_is_stopped() {
    let _logs = capture_logs();
    let pki = Arc::new(make_fake_pki());

    // Fake upstream: must receive zero requests after restart into saved mock mode.
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_hits_bg = upstream_hits.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = up_listener.accept().await {
            up_hits_bg.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
    });

    let egress_json = {
        use mimic_core::discovery::egress::EgressSet;
        use mimic_core::discovery::observed::Observation;
        use mimic_core::discovery::redact::Redactor;
        use mimic_core::discovery::report::{Direction, Exchange, Limits, Report, Via};
        use mimic_core::discovery::scope::ScopeKey;
        let authority = format!("127.0.0.1:{}", up_addr.port());
        let mut report = Report::new(None);
        let limits = Limits {
            max_literals: 8,
            max_endpoints: 256,
            max_authorities: 64,
            sample_budget: 16 << 20,
        };
        report.record_at(
            ScopeKey::Authority(authority),
            &Via {
                tls: false,
                sni: None,
                dst: Some(up_addr),
            },
            &limits,
            &Redactor::default(),
            &Exchange {
                direction: Direction::Outbound,
                port: up_addr.port(),
                method: "GET",
                path: "/hello",
                status: 200,
                head_ms: 2,
                host: None,
                grpc: false,
                grpc_schema: None,
                observation: Observation {
                    query: "",
                    req_headers: &[],
                    req_body: None,
                    resp_headers: &[("content-type", "application/json")],
                    resp_body: Some(br#"{"saved":true}"#),
                    resp_trailers: &[],
                    resp_marks: &[],
                },
            },
        );
        EgressSet::project(&report).to_json().unwrap()
    };

    let state = Arc::new(ControllerState {
        down: AtomicBool::new(false),
        intermediate_reqs: AtomicUsize::new(0),
        first_age_secs: AtomicU64::new(0),
        egress_body: Mutex::new(egress_json),
        egress_mode: Mutex::new("mock".into()),
        egress_etag: Mutex::new("\"1-vm12\"".into()),
        refusal_mode: Mutex::new(None),
    });
    let (ctrl_addr, stop_ctrl) = start_vm_controller(pki.clone(), state.clone(), None).await;
    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm12-cred").unwrap();
    let trust_dir = dir.path().join("trust_root");
    let url = format!("https://{ctrl_addr}");
    let mut env = external_env(
        &url,
        &pki.ctrl_ca_pem,
        auth_file.to_str().unwrap(),
        trust_dir.to_str().unwrap(),
    );
    env.push(("MIMIC_EGRESS_PULL_INTERVAL", "1s"));

    // Run 1: pull mock mode + snapshot and persist both to MIMIC_TRUST_DIR/state.
    let mut proc1 = Process::spawn(BIN, &env);
    let admin1 = proc1.admin_addr();
    wait_status(admin1, "/readyz", 200, Duration::from_secs(5));
    proc1.wait_log(Duration::from_secs(8), |v| {
        v["message"] == "mode changed" && v["mode"] == "mock"
    });
    let saved_deadline = Instant::now() + Duration::from_secs(5);
    while !trust_dir.join("state/egress.json").is_file() {
        assert!(
            Instant::now() < saved_deadline,
            "state/egress.json was not written after pull"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(trust_dir.join("state/mode").is_file());
    assert!(trust_dir.join("state/egress.json").is_file());
    proc1.terminate();
    let _ = proc1.wait_exit(Duration::from_secs(5));

    // Stop fake controller completely.
    let _ = stop_ctrl.send(());
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Run 2: restart external sidecar with same MIMIC_TRUST_DIR and dead controller.
    let mut proc2 = Process::spawn(BIN, &env);
    let admin2 = proc2.admin_addr();
    wait_status(admin2, "/readyz", 200, Duration::from_secs(5));
    proc2.wait_log(Duration::from_secs(5), |v| {
        v["message"] == "mode changed" && v["mode"] == "mock" && v["source"] == "state"
    });

    let (status_code, summary) = http_get(admin2, "/egress");
    assert_eq!(status_code, 200);
    assert!(summary.contains(&format!("127.0.0.1:{}", up_addr.port())));
    proc2.terminate();
    let _ = proc2.wait_exit(Duration::from_secs(5));

    // The two requests. The binary learns a destination only from a redirect of the kernel, so they go
    // through a listener of the test, which restores what the binary saved, as main.rs does.
    let mut metrics = Metrics::new("sidecar", "test");
    let config = ModeConfig {
        state_file: trust_dir.join("state/mode"),
        ..ModeConfig::default()
    };
    let snapshot = Snapshot::new(ModeState::start(&config, &mut metrics).await);
    snapshot
        .restore(
            &trust_dir.join("state/egress.json"),
            16 << 20,
            &EgressMetrics::default(),
        )
        .await;
    let mock = Mock::new(snapshot, 16, Redactor::default());
    mock.register(&mut metrics);
    let sidecar = common::fixture_configured(
        Direction::Outbound,
        move |_| Some(up_addr),
        |shared| shared.with_mock(mock),
    )
    .await;

    let recorded = get(sidecar.addr, "/hello", up_addr).await;
    assert!(recorded.starts_with("HTTP/1.1 200 "), "{recorded}");
    assert!(recorded.ends_with(r#"{"saved":true}"#), "{recorded}");
    let other = get(sidecar.addr, "/never-recorded", up_addr).await;
    assert!(other.starts_with("HTTP/1.1 599 "), "{other}");
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
}

/// One `GET` on a connection of its own; returns the whole answer.
async fn get(sidecar: SocketAddr, path: &str, host: SocketAddr) -> String {
    let mut stream = TcpStream::connect(sidecar).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut answer))
        .await
        .expect("an answer within 5 s")
        .unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

/// The wiring of `prepare_external_tls`: its client renews below 30 min remaining, not at half of
/// the lifetime as the client of a pod does (that one asks about once a second here).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_10_prepare_external_tls_renews_only_below_30m_remaining() {
    let _logs = capture_logs();
    let pki = Arc::new(make_fake_pki());
    // The first intermediate has 30 min + 6 s left, so its renewal is due about 6 s from now.
    let state = Arc::new(ControllerState {
        down: AtomicBool::new(false),
        intermediate_reqs: AtomicUsize::new(0),
        first_age_secs: AtomicU64::new(3600 - 1800 - 6),
        egress_body: Mutex::new(String::new()),
        egress_mode: Mutex::new(String::new()),
        egress_etag: Mutex::new(String::new()),
        refusal_mode: Mutex::new(None),
    });
    let (ctrl_addr, _stop) = start_vm_controller(pki.clone(), state.clone(), None).await;
    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm10-cred").unwrap();
    let target = mimic_sidecar::discovery::Target {
        url: format!("https://{ctrl_addr}"),
        ca: pki.ctrl_ca_pem.clone(),
        server_name: None,
        token_file: auth_file,
        workload: "pay".into(),
    };
    let ca =
        mimic_sidecar::tls::external::prepare_external_tls(dir.path(), &target, Default::default())
            .await
            .unwrap()
            .expect("a root at start");
    let asked = || state.intermediate_reqs.load(Ordering::SeqCst);
    let first = ca.validity().expect("intermediate at start");

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(asked(), 1, "asked while 30 min or more remain");

    let deadline = Instant::now() + Duration::from_secs(20);
    while ca.validity() == Some(first) {
        assert!(Instant::now() < deadline, "no renewal below 30 min");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(asked(), 2, "a new 1 h intermediate is not due");
}

#[test]
fn vm_10_external_renewal_at_30m_remaining_and_expiry_no_ca() {
    use mimic_core::proxy::tls::Validity;
    use mimic_runtime::metrics::Metrics;
    use mimic_sidecar::tls::ca::{
        CaMetrics, CaState, EXTERNAL_RENEW_BEFORE_SECS, external_fetch_due, external_until_renewal,
    };

    let issued: u64 = 1_700_000_000;
    let window = Validity {
        not_before: issued - 3600,
        not_after: issued + 3600,
    };

    // Exact 30-minute boundary on a 1 h intermediate: not due at >= 1800 s remaining, due at 1799 s.
    assert_eq!(EXTERNAL_RENEW_BEFORE_SECS, 1800);
    assert!(!external_fetch_due(Some(window), issued));
    assert!(!external_fetch_due(Some(window), issued + 1799));
    assert!(!external_fetch_due(Some(window), issued + 1800));
    assert!(external_fetch_due(Some(window), issued + 1801));
    assert_eq!(
        external_until_renewal(Some(window), issued),
        Duration::from_secs(1801)
    );
    assert_eq!(
        external_until_renewal(Some(window), issued + 1800),
        Duration::from_secs(1)
    );

    // When the intermediate expires without renewal, CaState::usable() becomes false (no_ca).
    let clock_val = Arc::new(AtomicU64::new(issued));
    let clock_read = clock_val.clone();
    let mut metrics = Metrics::new("sidecar", "test");
    let ca_metrics = CaMetrics::register(&mut metrics);
    let state = CaState::with_clock(
        ca_metrics,
        Arc::new(move || clock_read.load(Ordering::SeqCst)),
    )
    .unwrap();

    let mut root_params = CertificateParams::default();
    root_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let root_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let root_cert = root_params.self_signed(&root_kp).unwrap();
    let root_issuer = Issuer::new(root_params, root_kp);

    let int_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let int_pem = sign_short_intermediate(
        &root_issuer,
        &STANDARD.encode(int_kp.subject_public_key_info()),
        issued as i64,
    );
    state
        .install_intermediate(root_cert.der(), int_kp, &int_pem)
        .unwrap();

    assert!(state.usable());
    clock_val.store(issued + 1800, Ordering::SeqCst);
    assert!(state.usable());
    assert!(!external_fetch_due(
        state.validity(),
        clock_val.load(Ordering::SeqCst)
    ));
    clock_val.store(issued + 1801, Ordering::SeqCst);
    assert!(state.usable());
    assert!(external_fetch_due(
        state.validity(),
        clock_val.load(Ordering::SeqCst)
    ));
    clock_val.store(issued + 3600, Ordering::SeqCst);
    assert!(!state.usable(), "expired intermediate must drop to no_ca");
}

/// A controller that is down, and a VM whose root is saved and whose mode is not.
struct FirstStart {
    pki: Arc<FakePki>,
    state: Arc<ControllerState>,
    url: String,
    dir: tempfile::TempDir,
    notify: UnixDatagram,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl FirstStart {
    async fn new() -> FirstStart {
        let pki = Arc::new(make_fake_pki());
        let state = Arc::new(ControllerState {
            down: AtomicBool::new(true),
            intermediate_reqs: AtomicUsize::new(0),
            first_age_secs: AtomicU64::new(0),
            egress_body: Mutex::new(json!({"format": 2, "authorities": {}}).to_string()),
            egress_mode: Mutex::new("discovery".into()),
            egress_etag: Mutex::new("\"1-vm22\"".into()),
            refusal_mode: Mutex::new(None),
        });
        let (addr, stop) = start_vm_controller(pki.clone(), state.clone(), None).await;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("auth-cred"), "vm22-cred").unwrap();
        fs::create_dir_all(dir.path().join("trust_root/state")).unwrap();
        fs::write(dir.path().join("trust_root/state/root.pem"), &pki.root_pem).unwrap();
        let notify = UnixDatagram::bind(dir.path().join("notify.sock")).unwrap();
        notify.set_nonblocking(true).unwrap();
        FirstStart {
            pki,
            state,
            url: format!("https://{addr}"),
            dir,
            notify,
            _stop: stop,
        }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().to_string()
    }

    fn start(&self, extra: &[(&str, &str)]) -> (Process, SocketAddr) {
        let (auth, trust) = (self.path("auth-cred"), self.path("trust_root"));
        let notify = self.path("notify.sock");
        let mut env = external_env(&self.url, &self.pki.ctrl_ca_pem, &auth, &trust);
        env.push(("MIMIC_EGRESS_PULL_INTERVAL", "1s"));
        env.push(("NOTIFY_SOCKET", &notify));
        env.extend_from_slice(extra);
        let mut process = Process::spawn(BIN, &env);
        let admin = process.admin_addr();
        (process, admin)
    }

    /// Waits until the sidecar got a refusal.
    fn refused(&self, process: &mut Process) {
        process.wait_log(Duration::from_secs(10), |v| {
            v["message"] == "egress pull failed"
        });
    }

    fn saved_mode(&self) -> Option<serde_json::Value> {
        let text = fs::read_to_string(self.dir.path().join("trust_root/state/mode")).ok()?;
        Some(serde_json::from_str(&text).unwrap())
    }

    /// The messages that the notify socket holds now.
    fn notified(&self) -> Vec<String> {
        let mut buf = [0u8; 64];
        std::iter::from_fn(|| {
            let n = self.notify.recv(&mut buf).ok()?;
            Some(String::from_utf8_lossy(&buf[..n]).into_owned())
        })
        .collect()
    }
}

fn stop(mut process: Process) {
    process.terminate();
    assert!(process.wait_exit(Duration::from_secs(5)).success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_22_not_ready_until_an_answer_gives_the_mode_then_ready_at_each_start() {
    let _logs = capture_logs();
    let vm = FirstStart::new().await;
    let (mut first, admin) = vm.start(&[]);
    vm.refused(&mut first);
    assert_eq!(http_get(admin, "/readyz").0, 503);
    assert_eq!(http_get(admin, "/healthz").0, 200);
    assert_eq!(vm.notified(), [""; 0]);
    assert_eq!(vm.saved_mode(), None);
    first.wait_log(Duration::from_secs(1), |v| {
        v["message"] == "mode changed"
            && v["mode"] == "mock"
            && v["tcp"] == "refuse"
            && v["source"] == "start"
    });

    vm.state.down.store(false, Ordering::SeqCst);
    wait_status(admin, "/readyz", 200, Duration::from_secs(10));
    first.wait_log(Duration::from_secs(1), |v| {
        v["message"] == "mode changed" && v["mode"] == "discovery" && v["source"] == "pull"
    });
    assert_eq!(vm.saved_mode().unwrap()["mode"], "discovery");
    stop(first);
    assert_eq!(vm.notified(), ["READY=1", "STOPPING=1"]);

    vm.state.down.store(true, Ordering::SeqCst);
    let (second, admin) = vm.start(&[]);
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));
    stop(second);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_22_a_refusal_with_the_mode_makes_the_sidecar_ready() {
    let _logs = capture_logs();
    let vm = FirstStart::new().await;
    *vm.state.refusal_mode.lock().unwrap() = Some("mock".into());
    let (mut process, admin) = vm.start(&[]);
    wait_status(admin, "/readyz", 200, Duration::from_secs(10));
    process.wait_log(Duration::from_secs(1), |v| {
        v["message"] == "mode changed"
            && v["mode"] == "mock"
            && v["tcp"] == "relay"
            && v["source"] == "pull"
    });
    assert_eq!(
        vm.saved_mode(),
        Some(json!({"latency_factor": 1, "mode": "mock"}))
    );
    stop(process);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_22_the_first_answer_is_saved_also_when_it_changes_no_value() {
    let _logs = capture_logs();
    let vm = FirstStart::new().await;
    *vm.state.refusal_mode.lock().unwrap() = Some("mock".into());
    let (process, admin) = vm.start(&[("MIMIC_MOCK_TCP", "refuse")]);
    wait_status(admin, "/readyz", 200, Duration::from_secs(10));
    assert_eq!(
        vm.saved_mode(),
        Some(json!({"latency_factor": 1, "mode": "mock", "tcp": "refuse"}))
    );
    stop(process);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_22_the_variable_gives_the_mode_without_the_controller() {
    let _logs = capture_logs();
    let vm = FirstStart::new().await;
    let (mut process, admin) = vm.start(&[("MIMIC_MODE", "discovery")]);
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));
    process.wait_log(Duration::from_secs(1), |v| {
        v["message"] == "mode changed" && v["mode"] == "discovery" && v["source"] == "env"
    });
    stop(process);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_22_a_stop_before_the_first_answer_never_sends_ready() {
    let _logs = capture_logs();
    let vm = FirstStart::new().await;
    let (mut process, _) = vm.start(&[]);
    vm.refused(&mut process);
    stop(process);
    assert_eq!(vm.notified(), ["STOPPING=1"]);
}
