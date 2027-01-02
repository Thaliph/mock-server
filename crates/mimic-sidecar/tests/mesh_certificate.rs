//! The certificate client of the sidecar and `/readyz/mesh` (spec §7.13 "Identity and certificates"
//! and "Readiness", §9 "Mesh identity and mTLS"), on the real binary with a fake controller.

#[path = "common/certificate_api.rs"]
mod certificate_api;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{scope, sleep};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use certificate_api::{
    Answer, Authority, CertificateApi, IDENTITY, answer, at, certificate_api, leaf, unix_now, uri,
};
use mimic_runtime::testing::{Process, http_get, run, wait_status};
use rcgen::{CertificateParams, IsCa};
use serde_json::Value;
use tokio::runtime::Runtime;

const BIN: &str = env!("CARGO_BIN_EXE_mimic-sidecar");
const TOKEN: &str = "canary-token-5d21c8";
const LOADED: &str = "mesh certificate loaded";
const FAILED: &str = "mesh certificate request failed";
const EXPIRED: &str = "mesh certificate expired";
const HOUR: u64 = 3600;
/// The renewal of a certificate that ends in 6 s comes 1.4 s to 2 s after its receipt.
const SHORT: u64 = 6;

/// A sidecar with the mesh on. A later variable of the same name wins.
fn sidecar(api: &CertificateApi, dir: &Path, extra: &[(&str, &str)]) -> Process {
    let token = dir.join("token");
    std::fs::write(&token, TOKEN).unwrap();
    let url = format!("https://{}", api.addr);
    let mut env = vec![
        ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
        ("MIMIC_INBOUND_ADDRS", "127.0.0.1:0"),
        ("MIMIC_OUTBOUND_ADDRS", "127.0.0.1:0"),
        ("MIMIC_CONTROLLER_URL", &url),
        ("MIMIC_CONTROLLER_CA", &api.ca_pem),
        ("MIMIC_TLS_TOKEN_FILE", token.to_str().unwrap()),
        ("MIMIC_TRUST_DIR", dir.to_str().unwrap()),
        ("MIMIC_WORKLOAD", "pay"),
        ("MIMIC_MESH", "on"),
    ];
    env.extend_from_slice(extra);
    Process::spawn(BIN, &env)
}

/// The value of the series `name`, with its labels.
fn metric(admin: SocketAddr, name: &str) -> Option<f64> {
    let (_, metrics) = http_get(admin, "/metrics");
    let line = metrics.lines().find(|l| {
        l.strip_prefix(name)
            .is_some_and(|rest| rest.starts_with(' '))
    })?;
    line.rsplit(' ').next()?.parse().ok()
}

fn requests(admin: SocketAddr, result: &str) -> Option<f64> {
    let name = format!("mimic_mesh_certificate_requests_total{{result=\"{result}\"}}");
    metric(admin, &name)
}

fn expiry(admin: SocketAddr) -> Option<f64> {
    metric(admin, "mimic_mesh_certificate_expiry_timestamp_seconds")
}

/// The roots of `mimic_mesh_trust_root`, sorted.
fn roots(admin: SocketAddr) -> Vec<String> {
    let (_, metrics) = http_get(admin, "/metrics");
    let mut roots: Vec<String> = metrics
        .lines()
        .filter_map(|l| {
            l.strip_prefix("mimic_mesh_trust_root{root=\"")?
                .strip_suffix("\"} 1")
        })
        .map(str::to_string)
        .collect();
    roots.sort();
    roots
}

fn wait_for(what: &str, timeout: Duration, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + timeout;
    while !condition() {
        assert!(Instant::now() < deadline, "{what}: not after {timeout:?}");
        sleep(Duration::from_millis(50));
    }
}

fn lines(process: &mut Process, message: &str) -> Vec<Value> {
    process
        .logs()
        .into_iter()
        .filter(|v| v["message"] == message)
        .collect()
}

/// The names of the fields of a line that the logger does not add itself.
fn fields(line: &Value) -> Vec<&str> {
    let own = ["level", "message", "target", "timestamp"];
    let names = line.as_object().unwrap().keys().map(String::as_str);
    names.filter(|name| !own.contains(name)).collect()
}

fn secs(n: f64) -> Duration {
    Duration::from_secs_f64(n)
}

/// Each file below `dir`.
fn files(dir: &Path) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else if path.file_name().unwrap() != "token" {
            found.push(std::fs::read(&path).unwrap());
        }
    }
    found
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The time between the first pull of the view and the first certificate request: a sidecar starts
/// the two together.
fn first_request(api: &CertificateApi) -> Duration {
    let first = api.wait(1, Duration::from_secs(10))[0].at;
    let pull = || {
        api.seen()
            .into_iter()
            .find(|seen| seen.line == "GET /v1/workloads/pay/mesh")
    };
    wait_for("a pull", Duration::from_secs(10), || pull().is_some());
    let view = pull().unwrap().at;
    first
        .saturating_duration_since(view)
        .max(view.saturating_duration_since(first))
}

#[test]
fn mtl_07_the_first_request_comes_at_start_and_each_one_has_a_new_key() {
    let runtime = Runtime::new().unwrap();
    for mode in ["off", "permissive"] {
        let api = runtime.block_on(certificate_api(|_, _| Answer::Status(503, None)));
        let dir = tempfile::tempdir().unwrap();
        let mut process = sidecar(&api, dir.path(), &[("MIMIC_MESH_TLS", mode)]);
        let requests = api.wait(2, Duration::from_secs(10));
        for request in &requests {
            assert_eq!(request.authorization, format!("Bearer {TOKEN}"));
            let sent: Value = serde_json::from_str(&request.body).unwrap();
            let names: Vec<&String> = sent.as_object().unwrap().keys().collect();
            assert_eq!(names, ["public_key"]);
            // The DER of a P-256 `SubjectPublicKeyInfo` has 91 bytes.
            assert_eq!(request.key().len(), 91);
        }
        assert_ne!(requests[0].key(), requests[1].key(), "{mode}");
        process.terminate();
        assert!(process.wait_exit(Duration::from_secs(10)).success());

        // A random delay is 0.5 s or more at each start. A slow machine is slow only sometimes.
        let fast = (0..5).any(|_| {
            let api = runtime.block_on(certificate_api(|_, _| Answer::Hold));
            let dir = tempfile::tempdir().unwrap();
            let _process = sidecar(&api, dir.path(), &[("MIMIC_MESH_TLS", mode)]);
            first_request(&api) < Duration::from_millis(350)
        });
        assert!(fast, "{mode}: no first request at the start");
    }
}

/// MTL-09 in one `mode`: one renewal, then `503` until the certificate expired, then a new one.
fn renewals(runtime: &Runtime, mode: &str) {
    let authority = Authority::new();
    let root = authority.root.clone();
    let end = AtomicU64::new(0);
    let api = runtime.block_on(certificate_api(move |n, spki| {
        if n <= 1 {
            // The second certificate is shorter: its renewal fails, and the test waits for its end.
            let lifetime = [24, 11][n];
            end.store(unix_now() + lifetime, Ordering::Relaxed);
            return authority.answer(&leaf(IDENTITY, lifetime), spki);
        }
        if unix_now() <= end.load(Ordering::Relaxed) + 1 {
            return Answer::Status(503, None);
        }
        authority.answer(&leaf(IDENTITY, 24 * HOUR), spki)
    }));
    let dir = tempfile::tempdir().unwrap();
    let mut process = sidecar(&api, dir.path(), &[("MIMIC_MESH_TLS", mode)]);
    let admin = process.admin_addr();
    let seen = api.wait(3, Duration::from_secs(40));
    let gap = seen[1].at - seen[0].at;
    assert!(
        (secs(6.5)..=secs(8.5)).contains(&gap),
        "{mode}: the renewal came after {gap:?}"
    );
    let warned = process.wait_log(Duration::from_secs(5), |v| v["message"] == FAILED);
    assert_eq!(warned["level"], "WARN");
    assert_eq!(fields(&warned), ["error"]);
    assert_eq!(warned["error"], "status 503 Service Unavailable");
    let held = expiry(admin).unwrap();
    wait_for("two errors", Duration::from_secs(10), || {
        requests(admin, "error").unwrap() >= 2.0
    });
    assert_eq!(requests(admin, "ok"), Some(2.0));
    assert_eq!(expiry(admin), Some(held), "{mode}: the certificate stays");
    assert!(unix_now() < held as u64, "{mode}: the test is late");
    assert_eq!(lines(&mut process, EXPIRED).len(), 0, "{mode}: too early");

    let expired = process.wait_log(Duration::from_secs(20), |v| v["message"] == EXPIRED);
    assert!(unix_now() >= held as u64);
    assert_eq!(expired["level"], "ERROR");
    assert_eq!(fields(&expired), Vec::<&str>::new());
    // The line comes at the end of the certificate, not at the next request.
    assert!(
        unix_now() <= held as u64 + 2,
        "{mode}: the line came {} s after the end",
        unix_now() - held as u64
    );

    // No restart: the next answer is loaded.
    wait_for("a new certificate", Duration::from_secs(40), || {
        requests(admin, "ok") == Some(3.0)
    });
    assert!(expiry(admin).unwrap() as u64 > unix_now() + 23 * HOUR);
    let loaded = lines(&mut process, LOADED);
    assert_eq!(loaded.len(), 3, "{mode}");
    let last = loaded.last().unwrap();
    assert_eq!(last["level"], "INFO");
    assert_eq!(fields(last), ["identity", "not_after", "root"]);
    assert_eq!(last["identity"], IDENTITY);
    assert_eq!(last["not_after"].as_f64(), expiry(admin));
    assert_eq!(last["root"], root);
    assert_eq!(lines(&mut process, FAILED).len(), 1, "{mode}: one streak");
    assert_eq!(lines(&mut process, EXPIRED).len(), 1, "{mode}");
}

#[test]
fn mtl_09_the_sidecar_renews_and_survives_a_controller_that_refuses() {
    let runtime = Runtime::new().unwrap();
    scope(|s| {
        for mode in ["off", "permissive"] {
            let runtime = &runtime;
            s.spawn(move || renewals(runtime, mode));
        }
    });
}

/// How a bad answer of MTL-10 differs from the good one.
type Bad = Box<dyn Fn(&Authority, &[u8]) -> Answer + Send + Sync>;

fn bad_leaf(change: impl Fn(&mut CertificateParams) + Send + Sync + 'static) -> Bad {
    Box::new(move |authority, spki| {
        let mut params = leaf(IDENTITY, HOUR);
        change(&mut params);
        authority.answer(&params, spki)
    })
}

/// A valid leaf, with the PEM of the `roots` that this function makes from the authority.
fn bad_roots(roots: impl Fn(&Authority) -> String + Send + Sync + 'static) -> Bad {
    Box::new(move |authority, spki| {
        answer(
            &authority.sign(&leaf(IDENTITY, HOUR), spki),
            &roots(authority),
        )
    })
}

/// The answer of a root with one change, that signs a valid leaf.
fn bad_root(change: impl Fn(&mut CertificateParams) + Send + Sync + 'static) -> Bad {
    Box::new(move |_, spki| Authority::with(&change).answer(&leaf(IDENTITY, HOUR), spki))
}

#[test]
fn mtl_10_a_bad_answer_is_refused_and_the_certificate_stays() {
    let cases: Vec<(&str, Bad)> = vec![
        (
            "answer refused: the certificate is for another key",
            Box::new(|authority, _| {
                let other = mimic_mesh_tls::MeshKey::generate().unwrap();
                authority.answer(&leaf(IDENTITY, HOUR), other.public_key())
            }),
        ),
        (
            "answer refused: untrusted",
            bad_roots(|_| Authority::new().pem),
        ),
        (
            "answer refused: expired",
            bad_leaf(|p| p.not_after = at(unix_now() - 1)),
        ),
        (
            "answer refused: the SAN is not one critical SPIFFE ID",
            bad_leaf(|p| p.subject_alt_names.push(uri(IDENTITY))),
        ),
        (
            "answer refused: the basic constraints are not CA:FALSE",
            bad_leaf(|p| p.is_ca = IsCa::Ca(rcgen::BasicConstraints::Constrained(0))),
        ),
        (
            "answer refused: the lifetime is longer than 25 h",
            bad_leaf(|p| p.not_after = at(unix_now() + 24 * HOUR + 60)),
        ),
        (
            "answer refused: the answer does not hold 1 to 4 roots",
            bad_roots(|_| String::new()),
        ),
        (
            "answer refused: the answer does not hold 1 to 4 roots",
            bad_roots(|authority| authority.pem.repeat(5)),
        ),
        (
            "answer refused: a root is not a CA",
            bad_root(|p| p.is_ca = IsCa::ExplicitNoCa),
        ),
        (
            "answer refused: each root expired",
            bad_root(|p| p.not_after = at(unix_now() - 1)),
        ),
        (
            "answer refused: over 65536 bytes",
            Box::new(|authority, spki| {
                // A good answer but for its size.
                let Answer::Body(good) = authority.answer(&leaf(IDENTITY, HOUR), spki) else {
                    unreachable!()
                };
                Answer::Body(format!("{good}{}", " ".repeat(64 * 1024)))
            }),
        ),
        (
            "answer refused: not the JSON of a certificate",
            Box::new(|_, _| Answer::Body(r#"{"certificate":1}"#.into())),
        ),
    ];
    let runtime = Runtime::new().unwrap();
    scope(|s| {
        for (error, bad) in cases {
            let runtime = &runtime;
            s.spawn(move || {
                let authority = Authority::new();
                let root = authority.root.clone();
                let api = runtime.block_on(certificate_api(move |n, spki| match n {
                    0 => authority.answer(&leaf(IDENTITY, SHORT), spki),
                    _ => bad(&authority, spki),
                }));
                let dir = tempfile::tempdir().unwrap();
                let mut process = sidecar(&api, dir.path(), &[]);
                let admin = process.admin_addr();
                let loaded = process.wait_log(Duration::from_secs(10), |v| v["message"] == LOADED);
                let warned = process.wait_log(Duration::from_secs(15), |v| v["message"] == FAILED);
                assert_eq!(warned["error"], error);
                assert_eq!(fields(&warned), ["error"]);
                assert!(requests(admin, "invalid").unwrap() >= 1.0, "{error}");
                assert_eq!(requests(admin, "error"), Some(0.0), "{error}");
                assert_eq!(requests(admin, "ok"), Some(1.0), "{error}");
                // The first certificate and its root stay.
                assert_eq!(expiry(admin), loaded["not_after"].as_f64(), "{error}");
                assert_eq!(roots(admin), [root], "{error}");
            });
        }
    });
}

#[test]
fn mtl_10_an_expired_root_beside_the_valid_one_is_not_held() {
    let runtime = Runtime::new().unwrap();
    let old = Authority::new();
    let new = Authority::new();
    let expired = Authority::with(|p| p.not_after = at(unix_now() - 1));
    let first = old.root.clone();
    let mut both = vec![old.root.clone(), new.root.clone()];
    both.sort();
    let api = runtime.block_on(certificate_api(move |n, spki| match n {
        // The old root alone, then the change of the authority, with an expired root.
        0 => answer(
            &old.sign(&leaf(IDENTITY, SHORT), spki),
            &format!("{}{}", expired.pem, old.pem),
        ),
        _ => answer(
            &new.sign(&leaf(IDENTITY, HOUR), spki),
            &format!("{}{}{}", old.pem, expired.pem, new.pem),
        ),
    }));
    let dir = tempfile::tempdir().unwrap();
    let mut process = sidecar(&api, dir.path(), &[]);
    let admin = process.admin_addr();
    let line = process.wait_log(Duration::from_secs(10), |v| v["message"] == LOADED);
    assert_eq!(line["root"], first);
    assert_eq!(roots(admin), std::slice::from_ref(&first));
    let line = process.wait_log(Duration::from_secs(10), |v| {
        v["message"] == LOADED && v["root"] != first
    });
    assert!(both.contains(&line["root"].as_str().unwrap().to_string()));
    wait_for("the two roots", Duration::from_secs(2), || {
        roots(admin) == both
    });
}

#[test]
fn mtl_11_the_mesh_readiness_waits_for_the_first_certificate_only() {
    let runtime = Runtime::new().unwrap();
    for mode in ["permissive", "strict"] {
        let authority = Authority::new();
        let (open, gate) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        let api = runtime.block_on(certificate_api(move |n, spki| {
            if n == 0 {
                // Silent until the test opens the gate.
                gate.lock().unwrap().recv().unwrap();
                return authority.answer(&leaf(IDENTITY, 3), spki);
            }
            Answer::Status(503, Some(60))
        }));
        let dir = tempfile::tempdir().unwrap();
        let mut process = sidecar(&api, dir.path(), &[("MIMIC_MESH_TLS", mode)]);
        let admin = process.admin_addr();
        // The silent controller: ready as before, after the startup wait of the view.
        wait_status(admin, "/readyz", 200, Duration::from_secs(10));
        api.wait(1, Duration::from_secs(5));
        let (status, body) = http_get(admin, "/readyz/mesh");
        assert_eq!(status, 503, "{mode}");
        assert_eq!(body, "not ready: waiting for the mesh certificate\n");
        assert_eq!((expiry(admin), roots(admin).len()), (Some(0.0), 0));

        open.send(()).unwrap();
        wait_status(admin, "/readyz/mesh", 200, Duration::from_secs(5));
        assert_eq!(http_get(admin, "/readyz/mesh").1, "ready\n");
        process.wait_log(Duration::from_secs(10), |v| v["message"] == EXPIRED);
        assert_eq!(http_get(admin, "/readyz/mesh").0, 200, "{mode}: expired");
        assert_eq!(http_get(admin, "/readyz").0, 200, "{mode}");
    }
}

#[test]
fn mtl_11_with_the_mode_or_the_mesh_off_the_mesh_readiness_is_200_at_once() {
    let runtime = Runtime::new().unwrap();
    for (extra, asks) in [
        (&[("MIMIC_MESH_TLS", "off")][..], true),
        // A pod of an older webhook has no `MIMIC_MESH_TLS`.
        (&[], true),
        (
            &[("MIMIC_MESH", "off"), ("MIMIC_MESH_TLS", "strict")],
            false,
        ),
    ] {
        let api = runtime.block_on(certificate_api(|_, _| Answer::Hold));
        let dir = tempfile::tempdir().unwrap();
        let mut process = sidecar(&api, dir.path(), extra);
        let admin = process.admin_addr();
        let (status, body) = http_get(admin, "/readyz/mesh");
        assert_eq!((status, body.as_str()), (200, "ready\n"), "{extra:?}");
        wait_status(admin, "/readyz", 200, Duration::from_secs(10));
        if asks {
            api.wait(1, Duration::from_secs(5));
        } else {
            sleep(Duration::from_millis(500));
            // Only the pulls that do not depend on the mesh.
            assert!(!api.seen().iter().any(|seen| seen.line.contains("/mesh")));
            let (_, metrics) = http_get(admin, "/metrics");
            for name in ["mimic_mesh_certificate", "mimic_mesh_trust_root"] {
                assert!(!metrics.contains(name), "{name} with the mesh off");
            }
        }
    }
}

#[tokio::test]
async fn mtl_11_off_sidecar_receiving_permissive_view_stays_ready_without_certificate() {
    use mimic_core::mesh::tls::TlsMode;
    use mimic_core::mesh::view::View;
    use mimic_sidecar::mesh::certificate::CertificateState;
    use mimic_sidecar::mesh::{MeshConfig, MeshState};

    let cert = CertificateState::new(TlsMode::Off);
    assert!(cert.ready(), "off sidecar starts ready without certificate");

    let cfg = MeshConfig {
        enabled: true,
        tls: TlsMode::Off,
        ..MeshConfig::default()
    };
    let state = MeshState::new(&cfg);
    state.set_certificate(cert.clone());
    let view_json = serde_json::json!({
        "cluster": "local",
        "format": 2,
        "generations": {},
        "identities": {"shop": {"10.1.0.7": "cart"}},
        "mesh": true,
        "mode": "discovery",
        "pending": {},
        "services": {},
        "tls": {"mode": "permissive"}
    })
    .to_string();
    let view = View::from_json(&view_json, &cfg.limits).expect("valid v2 view");
    state.hold(view, "\"2-perm\"");

    assert_eq!(
        state.current_tls_mode(),
        TlsMode::Permissive,
        "view mode must become permissive"
    );
    assert!(
        cert.ready(),
        "off sidecar without certificate must stay ready on /readyz/mesh after permissive view"
    );
    let app = mimic_sidecar::mesh::certificate::router(Some(cert));
    let req = axum::http::Request::builder()
        .uri("/readyz/mesh")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = tower::ServiceExt::oneshot(app, req).await.unwrap();
    assert_eq!(
        resp.status(),
        axum::http::StatusCode::OK,
        "/readyz/mesh must return 200"
    );
}

#[test]
fn mtl_11_an_unknown_mode_exits_2() {
    for value in ["on", "Off", "mutual"] {
        let (status, _, stderr) = run(BIN, &[], &[("MIMIC_MESH_TLS", value)]);
        assert_eq!(status.code(), Some(2), "{value}");
        assert!(
            stderr.contains(&format!(
                "MIMIC_MESH_TLS={value:?}: expected off, permissive or strict"
            )),
            "{stderr}"
        );
    }
}

#[test]
fn mtl_09_a_controller_that_refuses_gets_few_requests() {
    let runtime = Runtime::new().unwrap();
    // The answers: an old controller, a pod with no application, too many requests, no authority.
    let cases = [
        (404, None),
        (403, None),
        (429, Some(1)),
        (503, Some(4)),
        // Not in the form of seconds.
        (503, None),
    ];
    scope(|s| {
        for (status, after) in cases {
            let runtime = &runtime;
            s.spawn(move || {
                let api =
                    runtime.block_on(certificate_api(move |_, _| Answer::Status(status, after)));
                let dir = tempfile::tempdir().unwrap();
                let mut process = sidecar(&api, dir.path(), &[]);
                let admin = process.admin_addr();
                let seen = api.wait(3, Duration::from_secs(20));
                let gaps = [seen[1].at - seen[0].at, seen[2].at - seen[1].at];
                // 1 s and 2 s, each times 0.5 to 1. A longer `Retry-After` replaces the delay.
                for (gap, base) in gaps.into_iter().zip([1.0, 2.0]) {
                    let floor = f64::max(base / 2.0, f64::from(after.unwrap_or(0)));
                    let ceiling = f64::max(base, f64::from(after.unwrap_or(0)));
                    assert!(
                        (secs(floor)..secs(ceiling + 1.0)).contains(&gap),
                        "{status} {after:?}: {gap:?}"
                    );
                }
                // The pod starts and stays ready, with one line for the streak.
                wait_status(admin, "/readyz", 200, Duration::from_secs(10));
                assert_eq!(http_get(admin, "/readyz/mesh").0, 200);
                wait_for("three errors", Duration::from_secs(2), || {
                    requests(admin, "error") == Some(3.0)
                });
                assert_eq!(lines(&mut process, FAILED).len(), 1, "{status}");
            });
        }
    });
}

#[test]
fn mtl_46_a_request_with_no_answer_has_one_of_three_causes() {
    let runtime = Runtime::new().unwrap();
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr();
    let closed = format!("https://{}", closed.unwrap());
    let (_, other_ca) = mesh_api::acceptor();
    let cases = [
        (
            &[("MIMIC_CONTROLLER_CA", other_ca.as_str())][..],
            "the certificate of the controller is not trusted",
        ),
        // The certificate of the fake controller names its address only.
        (
            &[("MIMIC_CONTROLLER_SERVER_NAME", "controller.example")],
            "the certificate of the controller is not trusted",
        ),
        (
            &[("MIMIC_CONTROLLER_URL", closed.as_str())],
            "no connection to the controller",
        ),
        (&[], "no answer in 10 s"),
    ];
    scope(|s| {
        for (extra, error) in cases {
            let runtime = &runtime;
            s.spawn(move || {
                let api = runtime.block_on(certificate_api(|_, _| Answer::Hold));
                let dir = tempfile::tempdir().unwrap();
                let mut process = sidecar(&api, dir.path(), extra);
                let warned = process.wait_log(Duration::from_secs(20), |v| v["message"] == FAILED);
                assert_eq!(warned["error"], error);
                assert_eq!(fields(&warned), ["error"]);
            });
        }
    });
}

#[test]
fn mtl_52_no_output_of_the_sidecar_holds_the_token_the_key_or_a_certificate() {
    let runtime = Runtime::new().unwrap();
    let authority = Authority::new();
    let api = runtime.block_on(certificate_api(move |n, spki| match n {
        0 => authority.answer(&leaf(IDENTITY, SHORT), spki),
        // An answer that is refused, then a good one.
        1 => answer(
            &authority.sign(&leaf(IDENTITY, HOUR), spki),
            &Authority::new().pem.repeat(5),
        ),
        _ => authority.answer(&leaf(IDENTITY, HOUR), spki),
    }));
    let dir = tempfile::tempdir().unwrap();
    let mut process = sidecar(&api, dir.path(), &[("MIMIC_LOG", "trace")]);
    let admin = process.admin_addr();
    wait_for("the third answer", Duration::from_secs(20), || {
        requests(admin, "ok") == Some(2.0) && requests(admin, "invalid") == Some(1.0)
    });
    let mut outputs: Vec<Vec<u8>> = [
        "/metrics",
        "/readyz",
        "/readyz/mesh",
        "/discovery",
        "/egress",
    ]
    .iter()
    .map(|path| http_get(admin, path).1.into_bytes())
    .collect();
    process.terminate();
    process.wait_exit(Duration::from_secs(10));
    assert_eq!(lines(&mut process, LOADED).len(), 2);
    outputs.extend(process.lines().iter().map(|l| l.clone().into_bytes()));
    outputs.extend(files(dir.path()));

    // PKCS#8 holds the public point beside the private key, so a file or a line with the private key
    // has this point too, as bytes or as one of these texts.
    let mut canaries: Vec<(&str, Vec<u8>)> = vec![
        ("the token", TOKEN.into()),
        ("a PEM block", b"-----BEGIN".to_vec()),
        ("the base64 of a certificate", b"MIIB".to_vec()),
        (
            "the start of a P-256 PKCS#8 key",
            b"MIGHAgEAMBMGByqGSM49".to_vec(),
        ),
    ];
    for request in api.requests() {
        let point = request.key()[27..].to_vec();
        canaries.push(("a key as hex", {
            let hex: String = point.iter().map(|b| format!("{b:02x}")).collect();
            hex.into_bytes()
        }));
        canaries.push(("a key as base64", STANDARD.encode(&point[..63]).into()));
        canaries.push(("a key as a list", format!("{:?}", &point[..8]).into()));
        canaries.push(("a public key", STANDARD.encode(request.key()).into()));
        canaries.push(("a key as bytes", point));
    }
    for output in &outputs {
        for (name, canary) in &canaries {
            assert!(!contains(output, canary), "{name} is in an output");
        }
    }
}

#[test]
fn mtl_10_an_answer_with_one_more_field_is_accepted() {
    let runtime = Runtime::new().unwrap();
    let authority = Authority::new();
    let api = runtime.block_on(certificate_api(move |_, spki| {
        let body = serde_json::json!({
            "certificate": authority.sign(&leaf(IDENTITY, HOUR), spki),
            "roots": authority.pem,
            "extra": "of a newer controller",
        });
        Answer::Body(body.to_string())
    }));
    let dir = tempfile::tempdir().unwrap();
    let mut process = sidecar(&api, dir.path(), &[]);
    let admin = process.admin_addr();
    let loaded = process.wait_log(Duration::from_secs(10), |v| v["message"] == LOADED);
    assert_eq!(loaded["identity"], IDENTITY);
    assert_eq!(requests(admin, "invalid"), Some(0.0));
}

#[test]
fn mtl_07_oversized_token_file_is_refused() {
    let runtime = Runtime::new().unwrap();
    let api = runtime.block_on(certificate_api(|_, _| Answer::Status(503, None)));
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "a".repeat(64 * 1024 + 1)).unwrap();
    let url = format!("https://{}", api.addr);
    let mut process = Process::spawn(
        BIN,
        &[
            ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
            ("MIMIC_INBOUND_ADDRS", "127.0.0.1:0"),
            ("MIMIC_OUTBOUND_ADDRS", "127.0.0.1:0"),
            ("MIMIC_CONTROLLER_URL", &url),
            ("MIMIC_CONTROLLER_CA", &api.ca_pem),
            ("MIMIC_TLS_TOKEN_FILE", token.to_str().unwrap()),
            ("MIMIC_TRUST_DIR", dir.path().to_str().unwrap()),
            ("MIMIC_WORKLOAD", "pay"),
            ("MIMIC_MESH", "on"),
        ],
    );
    let admin = process.admin_addr();
    let warned = process.wait_log(Duration::from_secs(10), |v| v["message"] == FAILED);
    assert_eq!(warned["error"], "token file: too large");
    assert!(requests(admin, "error").unwrap() >= 1.0);
    assert!(
        api.requests().is_empty(),
        "oversized token must not be sent"
    );
}
