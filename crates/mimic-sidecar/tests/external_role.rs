//! DCP-11, DCP-12, VM-08, VM-09, VM-11, VM-19: `mimic-sidecar` role `external` configuration validation,
//! `MIMIC_CONTROLLER_SERVER_NAME` TLS verification with per-request token reload and no token
//! logging, systemd `NOTIFY_SOCKET` readiness/shutdown signaling, and the sockets that systemd passes
//! (spec §7.11, §12.50).

mod common;

use std::fs;
use std::io::{ErrorKind, Read};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixDatagram, UnixListener};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::gateway_rig::run_bounded;
use common::{capture_logs, read_all};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use mimic_runtime::config::Env;
use mimic_runtime::metrics::Metrics;
use mimic_runtime::testing::{Process, http_get, run_within, wait_status};
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig, ShipConfig, Target};
use mimic_sidecar::listener::{Direction, Shared, TunnelMetrics, serve_waiting, spawn_listener};
use mimic_sidecar::tls::with_controller_ca_file;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, PKCS_ECDSA_P256_SHA256,
    SanType,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const BIN: &str = env!("CARGO_BIN_EXE_mimic-sidecar");
const TIMEOUT: Duration = Duration::from_secs(10);

struct ControllerCert {
    ca_pem: String,
    server_config: Arc<ServerConfig>,
}

/// Generates a self-signed CA and a leaf certificate whose ONLY SAN is `dns_san` (no IP SAN).
fn controller_cert_dns_only(dns_san: &str) -> ControllerCert {
    let _ = mimic_mesh_tls::ring_provider().install_default();

    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "vm-test-ca");
    let ca_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let ca_cert = ca_params.self_signed(&ca_kp).unwrap();
    let issuer = Issuer::from_params(&ca_params, &ca_kp);

    let mut leaf_params = CertificateParams::default();
    leaf_params.subject_alt_names = vec![SanType::DnsName(dns_san.try_into().unwrap())];
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, dns_san);
    let leaf_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_kp, &issuer).unwrap();

    let chain: Vec<CertificateDer<'static>> = vec![leaf_cert.der().clone()];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_kp.serialize_der()));
    let mut cfg = ServerConfig::builder_with_provider(Arc::new(mimic_mesh_tls::ring_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    ControllerCert {
        ca_pem: ca_cert.pem(),
        server_config: Arc::new(cfg),
    }
}

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    path: String,
    auth: String,
}

async fn start_fake_controller(
    cert: &ControllerCert,
) -> (SocketAddr, Arc<Mutex<Vec<RecordedReq>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(cert.server_config.clone());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = seen.clone();

    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let seen = seen_bg.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = service_fn(move |req: Request<Incoming>| {
                    let seen = seen.clone();
                    async move {
                        let method = req.method().to_string();
                        let path = req.uri().path().to_string();
                        let auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        let is_report = req.method() == Method::POST && path.ends_with("/report");
                        let is_egress = req.method() == Method::GET && path.ends_with("/egress");
                        let _ = req.into_body().collect().await;
                        seen.lock()
                            .unwrap()
                            .push(RecordedReq { method, path, auth });

                        if is_report {
                            let body = json!({ "applied": true }).to_string();
                            Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        } else if is_egress {
                            let body = json!({
                                "format": 2,
                                "authorities": {},
                            })
                            .to_string();
                            Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .header("etag", "\"1-vm09\"")
                                .header("mimic-mode", "discovery")
                                .body(Full::new(Bytes::from(body)))
                                .unwrap())
                        } else {
                            Ok(Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Full::new(Bytes::new()))
                                .unwrap())
                        }
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

fn base_external_env<'a>(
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

#[test]
fn vm_08_invalid_external_variables_exit_2_naming_the_variable() {
    let cert = controller_cert_dns_only("mimic.mimic-system.svc");
    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm08-cred").unwrap();
    let url = "https://127.0.0.1:18445";
    let trust = dir.path().to_str().unwrap();
    let auth_str = auth_file.to_str().unwrap();

    let cases: Vec<(&str, Vec<(&str, &str)>)> = vec![
        ("MIMIC_WORKLOAD", vec![]),
        ("MIMIC_POD_NAMESPACE", vec![]),
        ("MIMIC_CONTROLLER_URL", vec![]),
        ("MIMIC_CONTROLLER_CA", vec![]),
        ("MIMIC_MESH", vec![("MIMIC_MESH", "on")]),
        ("MIMIC_LOAD_ENABLED", vec![("MIMIC_LOAD_ENABLED", "1")]),
        ("MIMIC_LOAD_ENABLED", vec![("MIMIC_LOAD_ENABLED", "0")]),
        (
            "MIMIC_CONTROLLER_SERVER_NAME",
            vec![("MIMIC_CONTROLLER_SERVER_NAME", "not a dns name")],
        ),
        (
            "MIMIC_CONTROLLER_SERVER_NAME",
            vec![("MIMIC_CONTROLLER_SERVER_NAME", "*.mimic.svc")],
        ),
        (
            "MIMIC_CONTROLLER_SERVER_NAME",
            vec![("MIMIC_CONTROLLER_SERVER_NAME", "127.0.0.1")],
        ),
    ];

    for (var, overrides) in cases {
        let mut env = base_external_env(url, &cert.ca_pem, auth_str, trust);
        if overrides.is_empty() {
            env.retain(|(k, _)| *k != var);
        } else {
            env.retain(|(k, _)| *k != var);
            env.extend(overrides);
        }
        let (code, _out, err) = run_bounded(&env);
        assert_eq!(code, Some(2), "{var}: expected exit 2, stderr={err}");
        assert!(
            err.contains(var),
            "{var}: stderr must name the variable, got: {err}"
        );
    }
}

/// The root and the mode of an earlier start: the sidecar is ready without the controller.
fn seed_saved_state(trust_dir: &Path, pem: &str) {
    let state = trust_dir.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(state.join("root.pem"), pem).unwrap();
    let mode = r#"{"latency_factor":1,"mode":"discovery"}"#;
    fs::write(state.join("mode"), mode).unwrap();
}

#[test]
fn vm_08_external_role_ignores_pod_name_and_invalid_tls_ca() {
    let _logs = capture_logs();
    let cert = controller_cert_dns_only("mimic.mimic-system.svc");
    let dir = tempfile::tempdir().unwrap();
    seed_saved_state(dir.path(), &cert.ca_pem);
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm08-cred").unwrap();
    let mut env = base_external_env(
        "https://127.0.0.1:18445",
        &cert.ca_pem,
        auth_file.to_str().unwrap(),
        dir.path().to_str().unwrap(),
    );
    // Explicitly omit MIMIC_POD_NAME and pass non-PEM text for MIMIC_TLS_CA.
    env.push(("MIMIC_TLS_CA", "definitely-not-a-pem"));
    env.push(("MIMIC_APP_PROBES", "not-json"));
    env.push(("MIMIC_POD_IP", "not-an-ip"));

    let mut sidecar = Process::spawn(BIN, &env);
    let admin = sidecar.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));
    sidecar.terminate();
    let _ = sidecar.wait_exit(Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_09_controller_server_name_verifies_san_rotates_token_and_never_logs_canary() {
    let _logs = capture_logs();
    let cert = controller_cert_dns_only("mimic.mimic-system.svc");
    let (ctrl_addr, seen) = start_fake_controller(&cert).await;
    let url = format!("https://{ctrl_addr}");
    let dir = tempfile::tempdir().unwrap();
    seed_saved_state(dir.path(), &cert.ca_pem);
    let auth_file = dir.path().join("auth-cred");
    let canary_a = "vm09-cred-canary-alpha-111111";
    let canary_b = "vm09-cred-canary-beta-222222";
    fs::write(&auth_file, canary_a).unwrap();

    // 1. With MIMIC_CONTROLLER_SERVER_NAME: binary egress pull succeeds and rotates auth file live.
    let mut env = base_external_env(
        &url,
        &cert.ca_pem,
        auth_file.to_str().unwrap(),
        dir.path().to_str().unwrap(),
    );
    env.push(("MIMIC_CONTROLLER_SERVER_NAME", "mimic.mimic-system.svc"));
    env.push(("MIMIC_EGRESS_PULL_INTERVAL", "1s"));
    env.push(("MIMIC_DISCOVERY_PUSH_INTERVAL", "1s"));

    let mut sidecar = Process::spawn(BIN, &env);
    let admin = sidecar.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));

    let deadline = Instant::now() + TIMEOUT;
    loop {
        let has_pull = seen
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.method == "GET" && r.path == "/v1/workloads/pay/egress");
        if has_pull {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected egress pull with MIMIC_CONTROLLER_SERVER_NAME"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let expected_a = format!("Bearer {canary_a}");
    let expected_b = format!("Bearer {canary_b}");
    let first_count = {
        let reqs = seen.lock().unwrap();
        assert!(
            reqs.iter().all(|r| r.auth == expected_a),
            "all initial requests must carry the first credential"
        );
        reqs.len()
    };

    // Rotate credential file in place without restart.
    fs::write(&auth_file, canary_b).unwrap();
    let rot_deadline = Instant::now() + TIMEOUT;
    loop {
        let rotated = {
            let reqs = seen.lock().unwrap();
            reqs.len() > first_count && reqs[first_count..].iter().any(|r| r.auth == expected_b)
        };
        if rotated {
            break;
        }
        assert!(
            Instant::now() < rot_deadline,
            "next request must carry rotated credential without restart"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    sidecar.terminate();
    let _ = sidecar.wait_exit(Duration::from_secs(5));
    for line in sidecar.lines() {
        assert!(!line.contains(canary_a), "log leaked initial credential");
        assert!(!line.contains(canary_b), "log leaked rotated credential");
    }

    // Also verify discovery report push uses MIMIC_CONTROLLER_SERVER_NAME via Shipper.
    record_and_push(ShipConfig {
        interval: Duration::from_secs(1),
        timeout: Duration::from_secs(5),
        target: Some(Target {
            url: url.clone(),
            ca: cert.ca_pem.clone(),
            server_name: Some("mimic.mimic-system.svc".into()),
            token_file: auth_file.clone(),
            workload: "pay".into(),
        }),
    })
    .await;
    assert!(
        seen.lock().unwrap().iter().any(|r| r.method == "POST"
            && r.path == "/v1/workloads/pay/report"
            && r.auth == expected_b),
        "expected report push with MIMIC_CONTROLLER_SERVER_NAME and rotated credential"
    );

    // 2. Without MIMIC_CONTROLLER_SERVER_NAME: fails TLS hostname verification and logs WARN.
    let mut env_no_sni = base_external_env(
        &url,
        &cert.ca_pem,
        auth_file.to_str().unwrap(),
        dir.path().to_str().unwrap(),
    );
    env_no_sni.push(("MIMIC_EGRESS_PULL_INTERVAL", "1s"));
    env_no_sni.push(("MIMIC_DISCOVERY_PUSH_INTERVAL", "1s"));
    let mut sidecar2 = Process::spawn(BIN, &env_no_sni);
    let admin2 = sidecar2.admin_addr();
    wait_status(admin2, "/readyz", 200, Duration::from_secs(5));
    let warn = sidecar2.wait_log(Duration::from_secs(8), |v| {
        v["level"] == "WARN"
            && (v["message"] == "egress pull failed" || v["message"] == "report push failed")
    });
    assert!(warn["message"].is_string());
    sidecar2.terminate();
    let _ = sidecar2.wait_exit(Duration::from_secs(5));
    for line in sidecar2.lines() {
        assert!(!line.contains(canary_b), "log leaked rotated credential");
    }
}

/// Records one inbound exchange in an in-process proxy and ships it with `config`.
async fn record_and_push(config: ShipConfig) {
    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = app_listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        }
    });
    let disc = Discovery::start(&DiscoveryConfig::default(), None).unwrap();
    let proxy = common::fixture_discovery(Direction::Inbound, &disc, move |_| Some(app_addr)).await;
    let mut client = tokio::net::TcpStream::connect(proxy.addr).await.unwrap();
    client
        .write_all(b"GET /items HTTP/1.1\r\nHost: app.local\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    let _ = client.read_to_end(&mut resp).await;

    let mut shipper = disc.shipper(config).unwrap().unwrap();
    shipper.flush(Duration::from_secs(5)).await;
}

const CA_FILE: &str = "MIMIC_CONTROLLER_CA_FILE";

/// [`base_external_env`] with the CA given as the file `ca_file` only.
fn file_env<'a>(
    url: &'a str,
    ca_file: &'a str,
    auth_file: &'a str,
    trust_dir: &'a str,
) -> Vec<(&'a str, &'a str)> {
    let mut env = base_external_env(url, "", auth_file, trust_dir);
    env.retain(|(k, _)| *k != "MIMIC_CONTROLLER_CA");
    env.push((CA_FILE, ca_file));
    env
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dcp_11_ca_file_alone_serves_push_and_pull_and_is_read_once() {
    let _logs = capture_logs();
    let cert = controller_cert_dns_only("localhost");
    let (ctrl_addr, seen) = start_fake_controller(&cert).await;
    let url = format!("https://localhost:{}", ctrl_addr.port());
    let dir = tempfile::tempdir().unwrap();
    seed_saved_state(dir.path(), &cert.ca_pem);
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "dcp11-cred").unwrap();
    let ca_file = dir.path().join("ca.pem");
    fs::write(&ca_file, &cert.ca_pem).unwrap();
    let mut env = file_env(
        &url,
        ca_file.to_str().unwrap(),
        auth_file.to_str().unwrap(),
        dir.path().to_str().unwrap(),
    );
    env.push(("MIMIC_EGRESS_PULL_INTERVAL", "1s"));
    env.push(("MIMIC_DISCOVERY_PUSH_INTERVAL", "1s"));

    let pulls = || {
        let seen = seen.lock().unwrap();
        seen.iter()
            .filter(|r| r.method == "GET" && r.path == "/v1/workloads/pay/egress")
            .count()
    };
    let wait_pulls = async |want: usize| {
        let deadline = Instant::now() + TIMEOUT;
        while pulls() < want {
            assert!(Instant::now() < deadline, "expected {want} egress pulls");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let mut sidecar = Process::spawn(BIN, &env);
    let admin = sidecar.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));
    wait_pulls(1).await;

    // The file now holds another CA: each new handshake still verifies with the one of the start.
    let other = controller_cert_dns_only("localhost");
    fs::write(&ca_file, &other.ca_pem).unwrap();
    wait_pulls(pulls() + 2).await;
    sidecar.terminate();
    let _ = sidecar.wait_exit(Duration::from_secs(5));
    fs::write(&ca_file, &cert.ca_pem).unwrap();

    // The push, with the configuration that the binary builds from the same variables.
    let env = Env::from_pairs(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let env = with_controller_ca_file(&env).unwrap();
    record_and_push(ShipConfig::from_env(&env).unwrap()).await;
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|r| r.method == "POST" && r.path == "/v1/workloads/pay/report"),
        "expected a report push with the CA of the file"
    );
}

#[test]
fn dcp_11_wrong_ca_source_exits_2_before_a_listener_binds() {
    let cert = controller_cert_dns_only("localhost");
    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "dcp11-cred").unwrap();
    let good = dir.path().join("ca.pem");
    fs::write(&good, &cert.ca_pem).unwrap();
    // A file that holds no certificate: plain text, and a PEM block of another kind.
    let text = dir.path().join("text.pem");
    fs::write(&text, "dcp11-file-content").unwrap();
    let key = dir.path().join("key.pem");
    fs::write(
        &key,
        "-----BEGIN PRIVATE KEY-----\ndcp11filecontent\n-----END PRIVATE KEY-----\n",
    )
    .unwrap();
    let absent = dir.path().join("absent.pem");
    // A FIFO with no writer blocks an `open`.
    let fifo = dir.path().join("fifo.pem");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success(), "mkfifo");
    // A good certificate, so that only the size refuses it.
    let large = dir.path().join("large.pem");
    fs::write(&large, cert.ca_pem.clone() + &"\n".repeat(1 << 20)).unwrap();
    let (url, auth, trust) = (
        "https://127.0.0.1:18445",
        auth_file.to_str().unwrap(),
        dir.path().to_str().unwrap(),
    );

    let mut both = file_env(url, good.to_str().unwrap(), auth, trust);
    both.push(("MIMIC_CONTROLLER_CA", &cert.ca_pem));
    let mut neither = base_external_env(url, "", auth, trust);
    neither.retain(|(k, _)| *k != "MIMIC_CONTROLLER_CA");
    let cases = [
        ("both set", both),
        ("neither set", neither),
        (
            "absent file",
            file_env(url, absent.to_str().unwrap(), auth, trust),
        ),
        (
            "text file",
            file_env(url, text.to_str().unwrap(), auth, trust),
        ),
        (
            "key file",
            file_env(url, key.to_str().unwrap(), auth, trust),
        ),
        ("fifo", file_env(url, fifo.to_str().unwrap(), auth, trust)),
        (
            "too large",
            file_env(url, large.to_str().unwrap(), auth, trust),
        ),
    ];
    for (case, env) in cases {
        let (code, out, err) = run_bounded(&env);
        assert_eq!(code, Some(2), "{case}");
        assert!(
            err.contains(CA_FILE),
            "{case}: the message names the variable"
        );
        assert!(
            !err.contains("dcp11-file-content")
                && !err.contains("dcp11filecontent")
                && !err.contains("BEGIN"),
            "{case}: the message holds content of the file"
        );
        // A bound listener writes a log line.
        assert_eq!(out, "", "{case}: no listener");
    }
}

#[test]
fn dcp_11_role_sidecar_does_not_read_the_ca_file() {
    let _logs = capture_logs();
    let cert = controller_cert_dns_only("localhost");
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("ca.pem");
    fs::write(&good, &cert.ca_pem).unwrap();
    let base = [
        ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
        ("MIMIC_INBOUND_ADDRS", "127.0.0.1:0"),
        ("MIMIC_OUTBOUND_ADDRS", "127.0.0.1:0"),
        ("MIMIC_SHUTDOWN_GRACE", "2s"),
        ("MIMIC_WORKLOAD", "pay"),
    ];

    // A path that does not exist changes nothing.
    let mut env = base.to_vec();
    env.push((CA_FILE, "/nonexistent/ca.pem"));
    let mut sidecar = Process::spawn(BIN, &env);
    let admin = sidecar.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));
    sidecar.terminate();
    let _ = sidecar.wait_exit(Duration::from_secs(5));

    // A good file does not stand in for MIMIC_CONTROLLER_CA.
    let mut env = base.to_vec();
    env.push(("MIMIC_CONTROLLER_URL", "https://127.0.0.1:18445"));
    env.push((CA_FILE, good.to_str().unwrap()));
    let (code, _out, err) = run_bounded(&env);
    assert_eq!(code, Some(2));
    assert!(
        err.contains("MIMIC_CONTROLLER_CA is required"),
        "stderr={err}"
    );
}

#[test]
fn vm_11_notify_socket_sends_ready_and_stopping_only_in_external_role() {
    let _logs = capture_logs();
    let cert = controller_cert_dns_only("mimic.mimic-system.svc");
    let dir = tempfile::tempdir().unwrap();
    seed_saved_state(dir.path(), &cert.ca_pem);
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm11-cred").unwrap();

    // 1. Role external with NOTIFY_SOCKET receives READY=1 once and STOPPING=1 at SIGTERM.
    let sock_path = dir.path().join("notify-ext.sock");
    let sock = UnixDatagram::bind(&sock_path).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

    let mut env = base_external_env(
        "https://127.0.0.1:18445",
        &cert.ca_pem,
        auth_file.to_str().unwrap(),
        dir.path().to_str().unwrap(),
    );
    env.push(("NOTIFY_SOCKET", sock_path.to_str().unwrap()));
    let mut ext = Process::spawn(BIN, &env);
    let admin = ext.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));

    let mut buf = [0u8; 64];
    let n = sock.recv(&mut buf).expect("expected READY=1 datagram");
    assert_eq!(&buf[..n], b"READY=1");

    ext.terminate();
    let n2 = sock.recv(&mut buf).expect("expected STOPPING=1 datagram");
    assert_eq!(&buf[..n2], b"STOPPING=1");
    let _ = ext.wait_exit(Duration::from_secs(5));

    sock.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert!(
        sock.recv(&mut buf).is_err(),
        "READY=1 must be sent only once"
    );

    // 2. Role external without NOTIFY_SOCKET starts and stops cleanly.
    let env_no_notify = base_external_env(
        "https://127.0.0.1:18445",
        &cert.ca_pem,
        auth_file.to_str().unwrap(),
        dir.path().to_str().unwrap(),
    );
    let mut ext2 = Process::spawn(BIN, &env_no_notify);
    let admin2 = ext2.admin_addr();
    wait_status(admin2, "/readyz", 200, Duration::from_secs(5));
    ext2.terminate();
    let _ = ext2.wait_exit(Duration::from_secs(5));

    // 3. Role sidecar with NOTIFY_SOCKET sends nothing.
    let side_sock_path = dir.path().join("notify-side.sock");
    let side_sock = UnixDatagram::bind(&side_sock_path).unwrap();
    side_sock
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let mut side = Process::spawn(
        BIN,
        &[
            ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
            ("MIMIC_INBOUND_ADDRS", "127.0.0.1:0"),
            ("MIMIC_OUTBOUND_ADDRS", "127.0.0.1:0"),
            ("MIMIC_SHUTDOWN_GRACE", "2s"),
            ("NOTIFY_SOCKET", side_sock_path.to_str().unwrap()),
        ],
    );
    let side_admin = side.admin_addr();
    wait_status(side_admin, "/readyz", 200, Duration::from_secs(5));
    side.terminate();
    let _ = side.wait_exit(Duration::from_secs(5));
    assert!(
        side_sock.recv(&mut buf).is_err(),
        "sidecar role must send nothing to NOTIFY_SOCKET"
    );
}

/// Starts the sidecar as systemd does: `fds` become the descriptors 3 and up, and `LISTEN_PID=self`
/// becomes the process ID.
const PASS_FDS: &str = r#"
high=()
for fd in $FDS; do exec {n}<&"$fd"; high+=("$n"); done
i=3
for n in "${high[@]}"; do eval "exec $i<&$n $n<&-"; i=$((i + 1)); done
[ "$LISTEN_PID" != self ] || export LISTEN_PID=$$
exec "$0"
"#;

fn listen_env(fds: &[&OwnedFd]) -> String {
    fds.iter()
        .map(|fd| {
            // Inherited by the child: Rust opens each descriptor with O_CLOEXEC.
            socket2::SockRef::from(*fd).set_cloexec(false).unwrap();
            fd.as_raw_fd().to_string()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn listening_socket() -> (OwnedFd, SocketAddr) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    (listener.into(), addr)
}

/// The value of `mimic_tcp_connections_total` for `direction`, all results together.
fn handled(admin: SocketAddr, direction: &str) -> u64 {
    let text = http_get(admin, "/metrics").1;
    text.lines()
        .filter(|l| {
            l.starts_with("mimic_tcp_connections_total")
                && l.contains(&format!("direction=\"{direction}\""))
        })
        .filter_map(|l| l.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

fn client(addr: SocketAddr) -> std::net::TcpStream {
    std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("not refused")
}

/// Waits until the sidecar closes `client`: a test has no original destination to send it to.
fn wait_closed(mut client: std::net::TcpStream) {
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    match client.read(&mut [0u8; 16]) {
        Ok(0) => {}
        Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
        other => panic!("the sidecar did not handle the connection: {other:?}"),
    }
}

#[test]
fn vm_19_sidecar_serves_the_sockets_of_systemd_and_connections_wait_while_it_is_stopped() {
    let _logs = capture_logs();
    let cert = controller_cert_dns_only("mimic.mimic-system.svc");
    let dir = tempfile::tempdir().unwrap();
    seed_saved_state(dir.path(), &cert.ca_pem);
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm19-cred").unwrap();
    let (inbound, inbound_addr) = listening_socket();
    let (outbound, outbound_addr) = listening_socket();
    let (inbound_env, outbound_env) = (inbound_addr.to_string(), outbound_addr.to_string());
    // The order of the sockets is not the order of the variables.
    let fds = listen_env(&[&outbound, &inbound]);
    let mut env = base_external_env(
        "https://127.0.0.1:18445",
        &cert.ca_pem,
        auth_file.to_str().unwrap(),
        dir.path().to_str().unwrap(),
    );
    env.retain(|(k, _)| !matches!(*k, "MIMIC_INBOUND_ADDRS" | "MIMIC_OUTBOUND_ADDRS"));
    env.extend([
        ("MIMIC_INBOUND_ADDRS", inbound_env.as_str()),
        ("MIMIC_OUTBOUND_ADDRS", outbound_env.as_str()),
        ("FDS", fds.as_str()),
        ("LISTEN_PID", "self"),
        ("LISTEN_FDS", "2"),
        (
            "LISTEN_FDNAMES",
            "mimic-sidecar.socket:mimic-sidecar.socket",
        ),
    ]);

    // Two starts with the same sockets: the first exit must not close them.
    for start in 1..=2 {
        let waiting = client(inbound_addr);
        waiting
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let kind = (&waiting).read(&mut [0u8; 16]).unwrap_err().kind();
        assert_eq!(kind, ErrorKind::WouldBlock, "start {start}: does not wait");

        // Its client left before the start: closed, and never handled.
        drop(client(inbound_addr));

        let mut sidecar = Process::spawn_args("bash", &["-c", PASS_FDS, BIN], &env);
        let admin = sidecar.admin_addr();
        wait_status(admin, "/readyz", 200, Duration::from_secs(5));
        wait_closed(waiting);
        assert_eq!(handled(admin, "inbound"), 1, "start {start}");
        assert_eq!(handled(admin, "outbound"), 0, "start {start}");
        wait_closed(client(outbound_addr));
        assert_eq!(handled(admin, "outbound"), 1, "start {start}");

        sidecar.terminate();
        assert!(sidecar.wait_exit(TIMEOUT).success(), "start {start}");
    }
}

/// A destination that answers `200` to each request and records its path.
async fn recording_destination() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let seen = paths.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = seen.clone();
            let service = service_fn(move |req: Request<Incoming>| {
                seen.lock().unwrap().push(req.uri().path().to_string());
                async { Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from("ok")))) }
            });
            tokio::spawn(
                hyper::server::conn::http1::Builder::new()
                    .half_close(true)
                    .serve_connection(TokioIo::new(stream), service),
            );
        }
    });
    (addr, paths)
}

#[tokio::test]
async fn vm_19_a_request_whose_client_left_before_the_start_is_not_sent() {
    let logs = capture_logs();
    let (destination, paths) = recording_destination().await;
    let listener = mimic_sidecar::listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = listener.local_addr().unwrap();
    let post = async |path: &str| {
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        let head = format!("POST {path} HTTP/1.1\r\nHost: partner.test\r\n");
        c.write_all(format!("{head}Connection: close\r\nContent-Length: 2\r\n\r\n{{}}").as_bytes())
            .await
            .unwrap();
        c
    };
    for i in 0..5 {
        drop(post(&format!("/left-{i}")).await);
    }
    let mut waits = post("/waits").await;

    let mut metrics = Metrics::new("sidecar", "test");
    let tunnel = TunnelMetrics::register(&mut metrics);
    let shared = Arc::new(Shared::new(
        vec![addr],
        tunnel,
        Arc::new(move |_| Ok(destination)),
    ));
    serve_waiting(&listener, Direction::Outbound, &shared).unwrap();
    spawn_listener(listener, Direction::Outbound, shared);

    let answer = read_all(&mut waits).await.unwrap();
    assert!(answer.starts_with(b"HTTP/1.1 200"), "the client that waits");
    // After the start, a client that closes only its sending side is served.
    let mut half = post("/half-closed").await;
    half.shutdown().await.unwrap();
    let answer = read_all(&mut half).await.unwrap();
    assert!(answer.starts_with(b"HTTP/1.1 200"), "the half-closed one");

    // The other requests had the time to arrive.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*paths.lock().unwrap(), ["/waits", "/half-closed"]);
    let lines = logs.messages("connections waited for the sidecar").await;
    let counts = lines
        .iter()
        .find(|l| l["waited"] == 6)
        .map(|l| (&l["direction"], &l["left"]));
    assert_eq!(counts, Some((&json!("outbound"), &json!(5))));
}

#[test]
fn vm_19_wrong_sockets_exit_2_before_a_listener_serves() {
    let cert = controller_cert_dns_only("mimic.mimic-system.svc");
    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "vm19-cred").unwrap();
    let (inbound, inbound_addr) = listening_socket();
    let (outbound, outbound_addr) = listening_socket();
    let (other, _) = listening_socket();
    let file: OwnedFd = fs::File::open(&auth_file).unwrap().into();
    let udp: OwnedFd = std::net::UdpSocket::bind(outbound_addr).unwrap().into();
    let unix: OwnedFd = UnixListener::bind(dir.path().join("listen.sock"))
        .unwrap()
        .into();
    let silent: OwnedFd = {
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None);
        let socket = socket.unwrap();
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        socket.bind(&any.into()).unwrap();
        socket.into()
    };
    let (inbound_env, outbound_env) = (inbound_addr.to_string(), outbound_addr.to_string());
    let good = [&inbound, &outbound];
    let name = "mimic-sidecar.socket";
    let two = format!("{name}:{name}");
    let three = format!("{two}:{name}");
    let seventeen = vec![name; 17].join(":");
    let absent = ["LISTEN_FDS", "no socket for", &outbound_env];

    // (LISTEN_PID, LISTEN_FDS, LISTEN_FDNAMES, descriptors, the words of the message)
    type Case<'a> = (&'a str, &'a str, &'a str, Vec<&'a OwnedFd>, &'a [&'a str]);
    let cases: Vec<Case> = vec![
        ("1", "2", &two, good.to_vec(), &["LISTEN_PID"]),
        ("", "2", &two, good.to_vec(), &["LISTEN_PID"]),
        ("self", "0", &two, good.to_vec(), &["LISTEN_FDS"]),
        ("self", "two", &two, good.to_vec(), &["LISTEN_FDS"]),
        (
            "self",
            "17",
            &seventeen,
            good.to_vec(),
            &["LISTEN_FDS=\"17\""],
        ),
        ("self", "1", &two, good.to_vec(), &["LISTEN_FDNAMES"]),
        ("self", "2", "", good.to_vec(), &["LISTEN_FDNAMES"]),
        (
            "self",
            "2",
            "mimic-sidecar.socket:other",
            good.to_vec(),
            &["LISTEN_FDNAMES"],
        ),
        (
            "self",
            "3",
            &three,
            good.to_vec(),
            &["LISTEN_FDS", "descriptor 5"],
        ),
        (
            "self",
            "2",
            &two,
            vec![&inbound, &file],
            &[
                "LISTEN_FDS",
                "descriptor 4",
                "not a TCP socket that listens",
            ],
        ),
        (
            "self",
            "2",
            &two,
            vec![&inbound, &udp],
            &[
                "LISTEN_FDS",
                "descriptor 4",
                "not a TCP socket that listens",
            ],
        ),
        (
            "self",
            "2",
            &two,
            vec![&unix, &outbound],
            &[
                "LISTEN_FDS",
                "descriptor 3",
                "not a TCP socket that listens",
            ],
        ),
        (
            "self",
            "2",
            &two,
            vec![&inbound, &silent],
            &[
                "LISTEN_FDS",
                "descriptor 4",
                "not a TCP socket that listens",
            ],
        ),
        (
            "self",
            "3",
            &three,
            vec![&inbound, &outbound, &other],
            &["LISTEN_FDS", "descriptor 5", "not in"],
        ),
        (
            "self",
            "3",
            &three,
            vec![&inbound, &outbound, &inbound],
            &["LISTEN_FDS", "descriptor 5", "two times"],
        ),
        ("self", "1", name, vec![&inbound], &absent),
    ];
    for (pid, count, names, sockets, words) in cases {
        let fds = listen_env(&sockets);
        let mut env = base_external_env(
            "https://127.0.0.1:18445",
            &cert.ca_pem,
            auth_file.to_str().unwrap(),
            dir.path().to_str().unwrap(),
        );
        env.retain(|(k, _)| !matches!(*k, "MIMIC_INBOUND_ADDRS" | "MIMIC_OUTBOUND_ADDRS"));
        env.extend([
            ("MIMIC_INBOUND_ADDRS", inbound_env.as_str()),
            ("MIMIC_OUTBOUND_ADDRS", outbound_env.as_str()),
            ("FDS", fds.as_str()),
            ("LISTEN_PID", pid),
            ("LISTEN_FDS", count),
            ("LISTEN_FDNAMES", names),
        ]);
        let case = format!("pid {pid:?}, count {count:?}, names {names:?}, want {words:?}");
        let (status, out, err) = run_within("bash", &["-c", PASS_FDS, BIN], &env, TIMEOUT);
        assert_eq!(status.code(), Some(2), "{case}: {err}");
        for word in words {
            assert!(err.contains(word), "{case}: {err}");
        }
        assert!(!out.contains("listening"), "{case}: {out}");
    }
}

#[test]
fn vm_19_role_sidecar_ignores_the_variables_of_systemd() {
    let _logs = capture_logs();
    let mut side = Process::spawn(
        BIN,
        &[
            ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
            ("MIMIC_INBOUND_ADDRS", "127.0.0.1:0"),
            ("MIMIC_OUTBOUND_ADDRS", "127.0.0.1:0"),
            ("MIMIC_SHUTDOWN_GRACE", "2s"),
            ("LISTEN_PID", "1"),
            ("LISTEN_FDS", "two"),
        ],
    );
    let admin = side.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));
}

#[test]
fn dcp_12_ready_flag_probes_the_admin_listener() {
    mimic_runtime::testing::check_ready_flag(BIN);
}
