//! SNP-01, SNP-02, SNP-03: persist the egress snapshot in `<MIMIC_TRUST_DIR>/state/egress.json`
//! and restore it at startup on the real `mimic-sidecar` binary (spec §7.7, §12).

mod common;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::capture_logs;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use mimic_core::discovery::egress::EgressSet;
use mimic_core::discovery::observed::Observation;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Direction, Exchange, Limits, Report, Via};
use mimic_core::discovery::scope::ScopeKey;
use mimic_runtime::metrics::Metrics;
use mimic_runtime::testing::{Process, http_get};
use mimic_sidecar::egress::{EgressMetrics, Snapshot};
use mimic_sidecar::listener::{
    Direction as ListenerDirection, Shared, TunnelMetrics, spawn_listener,
};
use mimic_sidecar::mock::Mock;
use mimic_sidecar::mode::{DEFAULT_MAX_PENDING, ModeConfig, ModeState};
use mimic_sidecar::red::ProxyMetrics;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const BIN: &str = env!("CARGO_BIN_EXE_mimic-sidecar");
const EMPTY: &str = r#"{"authorities":{},"format":2}"#;
const CANARY: &str = "canary-egress-state-91c7d4";

#[derive(Clone)]
enum Reply {
    Body {
        body: String,
        etag: &'static str,
        mode: Option<&'static str>,
    },
    NotModified {
        etag: &'static str,
        mode: Option<&'static str>,
    },
    Silent,
}

struct FakeApi {
    addr: SocketAddr,
    ca_pem: String,
    seen: Arc<Mutex<Vec<Option<String>>>>,
}

impl FakeApi {
    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn if_none_match(&self, idx: usize) -> Option<String> {
        self.seen.lock().unwrap()[idx].clone()
    }
}

async fn fake_api(script: Vec<Reply>, fallback: Reply) -> FakeApi {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "controller ca".to_string());
    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let ca_pem = params.self_signed(&ca_key).unwrap().pem();
    let ca = Issuer::new(params, ca_key);
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().unwrap())];
    let cert = params.signed_by(&key, &ca).unwrap();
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
    let script: Arc<Mutex<VecDeque<Reply>>> = Arc::new(Mutex::new(script.into()));
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let seen_in = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, script, seen, fallback) = (
                acceptor.clone(),
                script.clone(),
                seen_in.clone(),
                fallback.clone(),
            );
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = service_fn(move |req: Request<Incoming>| {
                    let (script, seen, fallback) = (script.clone(), seen.clone(), fallback.clone());
                    async move {
                        // The list of the missing calls (spec §7.2) is not a pull.
                        if req.uri().path().ends_with("/missing") {
                            let none = Full::new(Bytes::new()).map_err(|e| match e {}).boxed();
                            return Ok(Response::builder().status(404).body(none).unwrap());
                        }
                        let inm = req
                            .headers()
                            .get(hyper::header::IF_NONE_MATCH)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        seen.lock().unwrap().push(inm);
                        let reply = script.lock().unwrap().pop_front().unwrap_or(fallback);
                        let (status, body, etag, mode) = match reply {
                            Reply::Silent => {
                                tokio::time::sleep(Duration::from_secs(3600)).await;
                                return Err("silent");
                            }
                            Reply::Body { body, etag, mode } => (200, body, etag, mode),
                            Reply::NotModified { etag, mode } => (304, String::new(), etag, mode),
                        };
                        let mut response = Response::builder().status(status).header("etag", etag);
                        if let Some(mode) = mode {
                            response = response.header("mimic-mode", mode);
                        }
                        let body = Full::new(Bytes::from(body)).map_err(|e| match e {}).boxed();
                        Ok(response.body(body).unwrap())
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    FakeApi { addr, ca_pem, seen }
}

fn sample_egress_json(authority: &str, body_text: &str) -> String {
    let mut report = Report::new(None);
    let resp = [("content-type", "application/json")];
    report.record_at(
        ScopeKey::Authority(authority.into()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &Limits {
            max_literals: 32,
            max_endpoints: 64,
            max_authorities: 16,
            sample_budget: 1 << 20,
        },
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 8080,
            method: "GET",
            path: "/v1/ping",
            status: 200,
            head_ms: 3,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation {
                query: "",
                req_headers: &[],
                req_body: None,
                resp_headers: &resp,
                resp_body: Some(body_text.as_bytes()),
                resp_trailers: &[],
                resp_marks: &[],
            },
        },
    );
    EgressSet::project(&report).to_json().unwrap()
}

fn sidecar(api: &FakeApi, dir: &Path, interval: &str, extra: &[(&str, &str)]) -> Process {
    let token = dir.join("token");
    std::fs::write(&token, "token").unwrap();
    let url = format!("https://{}", api.addr);
    let trust = dir.join("mimic");
    std::fs::create_dir_all(&trust).unwrap();
    let mut env = vec![
        ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
        ("MIMIC_INBOUND_ADDRS", "127.0.0.1:0"),
        ("MIMIC_OUTBOUND_ADDRS", "127.0.0.1:0"),
        ("MIMIC_CONTROLLER_URL", &url),
        ("MIMIC_CONTROLLER_CA", &api.ca_pem),
        ("MIMIC_TLS_TOKEN_FILE", token.to_str().unwrap()),
        ("MIMIC_TRUST_DIR", trust.to_str().unwrap()),
        ("MIMIC_WORKLOAD", "pay"),
        ("MIMIC_EGRESS_PULL_INTERVAL", interval),
    ];
    env.extend_from_slice(extra);
    let mut process = Process::spawn(BIN, &env);
    let _ = process.admin_addr();
    process
}

fn state_path(dir: &Path) -> PathBuf {
    dir.join("mimic/state/egress.json")
}

fn tmp_path(dir: &Path) -> PathBuf {
    dir.join("mimic/state/egress.tmp")
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{what} not reached in 30s");
}

fn metric(admin: SocketAddr, prefix: &str) -> Option<f64> {
    let (status, text) = http_get(admin, "/metrics");
    assert_eq!(status, 200);
    text.lines()
        .find(|l| l.starts_with(prefix))
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse().ok())
}

fn egress_view(admin: SocketAddr) -> Value {
    let (status, body) = http_get(admin, "/egress");
    assert_eq!(status, 200);
    serde_json::from_str(&body).unwrap()
}

fn http1_outbound(addr: SocketAddr, host: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, body.to_string())
}

#[test]
fn snp_01_valid_200_persists_egress_json_0600_empty_overwrites_and_invalid_keeps_previous() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let valid = sample_egress_json("api.example.com:8080", r#"{"saved":"yes"}"#);
    let pad = "a".repeat(70 * 1024);
    let too_large = format!(r#"{{"authorities":{{}},"format":2,"pad":"{pad}"}}"#);
    let dir = tempfile::tempdir().unwrap();
    let api = rt.block_on(fake_api(
        vec![
            Reply::Body {
                body: valid.clone(),
                etag: "\"2-aa\"",
                mode: Some("discovery"),
            },
            Reply::NotModified {
                etag: "\"2-aa\"",
                mode: Some("discovery"),
            },
            Reply::Body {
                body: "{broken".to_string(),
                etag: "\"2-bb\"",
                mode: Some("discovery"),
            },
            Reply::Body {
                body: too_large,
                etag: "\"2-cc\"",
                mode: Some("discovery"),
            },
            Reply::Body {
                body: EMPTY.to_string(),
                etag: "\"2-dd\"",
                mode: Some("discovery"),
            },
        ],
        Reply::NotModified {
            etag: "\"2-dd\"",
            mode: Some("discovery"),
        },
    ));
    let mut process = sidecar(
        &api,
        dir.path(),
        "1s",
        &[("MIMIC_EGRESS_MAX_BYTES", "64Ki")],
    );

    // Pull 1: valid 200 writes egress.json (0600) with no leftover egress.tmp.
    wait_for("first pull persisted", || state_path(dir.path()).exists());
    assert!(!tmp_path(dir.path()).exists());
    assert_eq!(
        std::fs::read_to_string(state_path(dir.path())).unwrap(),
        valid
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(state_path(dir.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Pulls 2..4 (304, invalid 200, oversized 200) must leave previous file untouched.
    wait_for("fourth pull handled", || api.count() >= 4);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        std::fs::read_to_string(state_path(dir.path())).unwrap(),
        valid
    );

    // Pull 5: valid empty 200 overwrites the file.
    wait_for("fifth pull emptied", || {
        std::fs::read_to_string(state_path(dir.path()))
            .ok()
            .as_deref()
            == Some(EMPTY)
    });
    assert!(!tmp_path(dir.path()).exists());

    process.terminate();
    let status = process.wait_exit(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
fn snp_02_restarted_mock_sidecar_answers_first_request_from_saved_snapshot_without_controller() {
    let logs = capture_logs();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let valid = sample_egress_json("api.example.com:8080", r#"{"cached":"yes"}"#);
    let dir = tempfile::tempdir().unwrap();

    // Start once in mock against a controller serving the snapshot.
    let api_live = rt.block_on(fake_api(
        vec![Reply::Body {
            body: valid.clone(),
            etag: "\"2-aa\"",
            mode: Some("mock"),
        }],
        Reply::NotModified {
            etag: "\"2-aa\"",
            mode: Some("mock"),
        },
    ));
    let mut first = sidecar(&api_live, dir.path(), "60s", &[]);
    wait_for("mode and egress persisted", || {
        state_path(dir.path()).exists() && dir.path().join("mimic/state/mode").exists()
    });
    first.terminate();
    assert!(first.wait_exit(Duration::from_secs(5)).success());

    // Restart against a silent controller: binary restores snapshot and exposes it before live pull.
    let api_silent = rt.block_on(fake_api(vec![], Reply::Silent));
    let mut second = sidecar(&api_silent, dir.path(), "60s", &[]);
    let admin = second.admin_addr();

    let view = egress_view(admin);
    assert!(
        view["authorities"].get("api.example.com:8080").is_some(),
        "restored authority absent in /egress"
    );
    assert_eq!(view["etag"], Value::Null);
    assert!(view["pulled"].is_string());

    assert_eq!(metric(admin, "mimic_egress_endpoints "), Some(1.0));
    assert_eq!(
        metric(admin, "mimic_egress_bytes "),
        Some(valid.len() as f64)
    );
    assert_eq!(
        metric(admin, "mimic_egress_last_pull_timestamp_seconds "),
        Some(0.0)
    );

    second.wait_log(Duration::from_secs(5), |v| {
        v["message"] == "egress snapshot restored"
            && v["level"] == "INFO"
            && v["endpoints"] == 1
            && v["bytes"] == valid.len()
    });
    // First pull after restore sends no If-None-Match header.
    wait_for("first silent pull issued", || api_silent.count() >= 1);
    assert_eq!(api_silent.if_none_match(0), None);

    second.terminate();
    assert!(second.wait_exit(Duration::from_secs(5)).success());

    // Restarted proxy using persisted `state/mode` and `state/egress.json` answers the first
    // outbound request from the saved snapshot without connecting to the upstream target.
    rt.block_on(async {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let dialed = Arc::new(AtomicBool::new(false));
        let dialed_in = dialed.clone();
        tokio::spawn(async move {
            if upstream.accept().await.is_ok() {
                dialed_in.store(true, Ordering::SeqCst);
            }
        });

        let mut metrics = Metrics::new("sidecar", "test");
        let mode_cfg = ModeConfig {
            state_file: dir.path().join("mimic/state/mode"),
            ..ModeConfig::default()
        };
        let mode = ModeState::start(&mode_cfg, &mut metrics).await;
        let snapshot = Snapshot::new(mode.clone());
        let egress_metrics = EgressMetrics::default();
        egress_metrics.register(&mut metrics);
        snapshot
            .restore(&state_path(dir.path()), 4 << 20, &egress_metrics)
            .await;
        logs.settled().await;
        assert!(logs.text().contains("egress snapshot restored"));

        let mock = Mock::new(snapshot, DEFAULT_MAX_PENDING, Redactor::default());
        mock.register(&mut metrics);
        let tunnel = TunnelMetrics::register(&mut metrics);
        let proxy = ProxyMetrics::register(&mut metrics, 50);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let shared = Arc::new(
            Shared::new(
                vec![proxy_addr],
                tunnel,
                Arc::new(move |_| Ok(upstream_addr)),
            )
            .with_proxy_metrics(proxy)
            .with_mock(mock),
        );
        spawn_listener(listener, ListenerDirection::Outbound, shared);

        let (status, body) = tokio::task::spawn_blocking(move || {
            http1_outbound(proxy_addr, "api.example.com:8080", "/v1/ping")
        })
        .await
        .unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, r#"{"cached":"yes"}"#);
        assert!(!dialed.load(Ordering::SeqCst));
    });

    // Third start against a controller answering 200 updates last_pull_timestamp_seconds.
    let api_recover = rt.block_on(fake_api(
        vec![Reply::Body {
            body: valid,
            etag: "\"2-bb\"",
            mode: Some("mock"),
        }],
        Reply::NotModified {
            etag: "\"2-bb\"",
            mode: Some("mock"),
        },
    ));
    let mut third = sidecar(&api_recover, dir.path(), "60s", &[]);
    let admin3 = third.admin_addr();
    wait_for("live pull timestamp updated", || {
        metric(admin3, "mimic_egress_last_pull_timestamp_seconds ").is_some_and(|v| v > 0.0)
    });
    third.terminate();
    assert!(third.wait_exit(Duration::from_secs(5)).success());
}

#[test]
fn snp_03_invalid_oversized_or_non_regular_egress_state_is_ignored_with_one_warn() {
    let rt = tokio::runtime::Runtime::new().unwrap();

    // Case 1: non-regular file (directory at state/egress.json).
    {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(state_path(dir.path())).unwrap();
        let api = rt.block_on(fake_api(vec![], Reply::Silent));
        let mut p = sidecar(&api, dir.path(), "60s", &[]);
        let admin = p.admin_addr();
        p.wait_log(Duration::from_secs(5), |v| {
            v["message"] == "egress state ignored"
                && v["level"] == "WARN"
                && v["target"] == "egress"
        });
        assert_eq!(metric(admin, "mimic_egress_endpoints "), Some(0.0));
        assert_eq!(metric(admin, "mimic_egress_bytes "), Some(0.0));
        assert_eq!(
            egress_view(admin)["authorities"].as_object().unwrap().len(),
            0
        );
        p.terminate();
        assert!(p.wait_exit(Duration::from_secs(5)).success());
    }

    // Case 1b: a FIFO at state/egress.json: an open for read would block the start (needs the regular-file guard).
    {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(state_path(dir.path()).parent().unwrap()).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(state_path(dir.path()))
            .status()
            .unwrap();
        assert!(made.success());
        let api = rt.block_on(fake_api(vec![], Reply::Silent));
        let mut p = sidecar(&api, dir.path(), "60s", &[]);
        let admin = p.admin_addr();
        p.wait_log(Duration::from_secs(5), |v| {
            v["message"] == "egress state ignored"
                && v["level"] == "WARN"
                && v["target"] == "egress"
        });
        assert_eq!(metric(admin, "mimic_egress_endpoints "), Some(0.0));
        p.terminate();
        assert!(p.wait_exit(Duration::from_secs(5)).success());
    }

    // Case 2: invalid JSON containing canary content -> logged once, no canary in logs.
    {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(state_path(dir.path()).parent().unwrap()).unwrap();
        std::fs::write(state_path(dir.path()), format!("{{corrupt:{CANARY}")).unwrap();
        let api = rt.block_on(fake_api(vec![], Reply::Silent));
        let mut p = sidecar(&api, dir.path(), "60s", &[]);
        let admin = p.admin_addr();
        p.wait_log(Duration::from_secs(5), |v| {
            v["message"] == "egress state ignored"
                && v["level"] == "WARN"
                && v["target"] == "egress"
        });
        assert_eq!(metric(admin, "mimic_egress_endpoints "), Some(0.0));
        assert_eq!(metric(admin, "mimic_egress_bytes "), Some(0.0));
        p.terminate();
        assert!(p.wait_exit(Duration::from_secs(5)).success());
        let ignored: Vec<_> = p
            .logs()
            .into_iter()
            .filter(|v| v["message"] == "egress state ignored")
            .collect();
        assert_eq!(ignored.len(), 1);
        for line in p.lines() {
            assert!(!line.contains(CANARY), "canary leaked into sidecar logs");
        }
    }

    // Case 3: oversized file (> MIMIC_EGRESS_MAX_BYTES=64Ki).
    {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(state_path(dir.path()).parent().unwrap()).unwrap();
        let pad = "x".repeat(70 * 1024);
        std::fs::write(
            state_path(dir.path()),
            format!(r#"{{"authorities":{{}},"format":2,"pad":"{pad}"}}"#),
        )
        .unwrap();
        let api = rt.block_on(fake_api(vec![], Reply::Silent));
        let mut p = sidecar(
            &api,
            dir.path(),
            "60s",
            &[("MIMIC_EGRESS_MAX_BYTES", "64Ki")],
        );
        let admin = p.admin_addr();
        p.wait_log(Duration::from_secs(5), |v| {
            v["message"] == "egress state ignored"
                && v["level"] == "WARN"
                && v["target"] == "egress"
        });
        assert_eq!(metric(admin, "mimic_egress_endpoints "), Some(0.0));
        assert_eq!(metric(admin, "mimic_egress_bytes "), Some(0.0));
        p.terminate();
        assert!(p.wait_exit(Duration::from_secs(5)).success());
    }
}

#[test]
fn snp_01_write_failure_logs_one_warn_per_streak_and_applies_in_memory() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let valid = sample_egress_json("api.example.com:8080", r#"{"mem":"yes"}"#);
    let dir = tempfile::tempdir().unwrap();
    // Place a regular file at `mimic/state` so `create_dir_all` fails cleanly on every save.
    std::fs::create_dir_all(dir.path().join("mimic")).unwrap();
    std::fs::write(dir.path().join("mimic/state"), "blocker").unwrap();

    let api = rt.block_on(fake_api(
        vec![
            Reply::Body {
                body: valid.clone(),
                etag: "\"2-aa\"",
                mode: Some("discovery"),
            },
            Reply::Body {
                body: valid,
                etag: "\"2-bb\"",
                mode: Some("discovery"),
            },
        ],
        Reply::NotModified {
            etag: "\"2-bb\"",
            mode: Some("discovery"),
        },
    ));
    let mut process = sidecar(&api, dir.path(), "1s", &[]);
    let admin = process.admin_addr();
    wait_for("two pulls handled despite save failure", || {
        api.count() >= 2
    });
    std::thread::sleep(Duration::from_millis(150));

    // In-memory snapshot still applied even though writing to disk failed.
    let view = egress_view(admin);
    assert!(view["authorities"].get("api.example.com:8080").is_some());
    assert_eq!(metric(admin, "mimic_egress_endpoints "), Some(1.0));

    process.terminate();
    assert!(process.wait_exit(Duration::from_secs(5)).success());
    let unsaved: Vec<_> = process
        .logs()
        .into_iter()
        .filter(|v| v["message"] == "egress state not saved")
        .collect();
    assert_eq!(unsaved.len(), 1);
    assert_eq!(unsaved[0]["level"], "WARN");
    assert_eq!(unsaved[0]["target"], "egress");
}

#[test]
fn snp_01_a_good_save_ends_the_write_failure_streak() {
    let _logs = capture_logs();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let valid = sample_egress_json("api.example.com:8080", r#"{"streak":"yes"}"#);
    let dir = tempfile::tempdir().unwrap();
    // A regular file at `mimic/state` makes every save fail until the test removes it.
    let state_dir = dir.path().join("mimic/state");
    std::fs::create_dir_all(dir.path().join("mimic")).unwrap();
    std::fs::write(&state_dir, "blocker").unwrap();

    let api = rt.block_on(fake_api(
        vec![],
        Reply::Body {
            body: valid,
            etag: "\"2-aa\"",
            mode: Some("discovery"),
        },
    ));
    let mut process = sidecar(&api, dir.path(), "1s", &[]);
    let unsaved = |process: &mut Process| {
        process
            .logs()
            .into_iter()
            .filter(|v| v["message"] == "egress state not saved")
            .count()
    };

    // First streak: one WARN for the failing saves.
    wait_for("first failing save", || api.count() >= 2);
    wait_for("first WARN", || unsaved(&mut process) == 1);

    // A good save: the state directory can be made.
    std::fs::remove_file(&state_dir).unwrap();
    wait_for("good save", || state_path(dir.path()).is_file());

    // Second streak: a directory at the state file fails the rename again.
    // A save may land between the two calls: retry until the directory stands.
    wait_for("a directory at the state file", || {
        let _ = std::fs::remove_file(state_path(dir.path()));
        std::fs::create_dir(state_path(dir.path())).is_ok()
    });
    wait_for("second WARN", || unsaved(&mut process) == 2);
    // The streak holds: more failing saves add no WARN.
    let seen = api.count();
    wait_for("more failing saves", || api.count() >= seen + 3);
    assert_eq!(unsaved(&mut process), 2);
    assert!(!tmp_path(dir.path()).exists());

    process.terminate();
    assert!(process.wait_exit(Duration::from_secs(5)).success());
}
