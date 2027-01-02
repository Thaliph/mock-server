//! GW-52: gateway role view follower and configuration (spec §7.10, §10.3).

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::time::{Duration, Instant};

use common::capture_logs;
use common::gateway_rig::{BIN, connect, free_port, get, ports_value, run_bounded};
use mesh_api::{Reply, mesh_api};
use mimic_runtime::testing::{Process, http_get, wait_status};

const ADMIN: (&str, &str) = ("MIMIC_ADMIN_ADDR", "127.0.0.1:0");

fn gw_view_json(generation: i64, with_route: bool) -> String {
    let routes = if with_route {
        r#"[{"hostnames":["api.example.com"],"name":"shop/api","rules":[{"backends":[{"port":80,"service":"shop/store","weight":1}],"matches":[{"path":{"type":"PathPrefix","value":"/"}}]}]}]"#
    } else {
        "[]"
    };
    let services = if with_route {
        r#""shop/store":{"endpoints":{"80":[]},"generations":{},"ips":["127.0.0.10"],"policy":{"circuitBreaker":{"maxConnections":1024,"maxRequests":1024},"faults":[],"loadBalancer":{"slowStartSeconds":30},"outlierDetection":{"baseEjectionSeconds":30,"consecutive5xx":0,"consecutiveFailures":5,"maxEjectionPercent":50},"retries":3,"retryBudget":{"minPerSecond":10,"percent":20,"windowSeconds":10}},"ports":{"80":{"name":"http","targetPort":"http"}}}"#
    } else {
        ""
    };
    format!(
        r#"{{"format":1,"gateway":"shop/web","generations":{{"gateway/shop/web@uid-web":{generation}}},"listeners":{{"80":[{{"hostname":"*","name":"http","routes":{routes}}}]}},"services":{{{services}}}}}"#
    )
}

fn ca_pem() -> String {
    let mut params = rcgen::CertificateParams::default();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    params.self_signed(&key).unwrap().pem()
}

#[test]
fn gw_52_config_validates_controller_gateway_name_stream_idle_and_drain_delay() {
    let port = free_port().to_string();
    let pem = ca_pem();
    let cases: &[(&[(&str, &str)], &str)] = &[
        (
            &[("MIMIC_CONTROLLER_URL", "https://127.0.0.1:8443")],
            "MIMIC_CONTROLLER_CA",
        ),
        (
            &[
                ("MIMIC_CONTROLLER_URL", "http://127.0.0.1:8443"),
                ("MIMIC_CONTROLLER_CA", &pem),
                ("MIMIC_GATEWAY_NAME", "web"),
            ],
            "MIMIC_CONTROLLER_URL",
        ),
        (
            &[
                ("MIMIC_CONTROLLER_URL", "https://127.0.0.1:8443"),
                ("MIMIC_CONTROLLER_CA", &pem),
            ],
            "MIMIC_GATEWAY_NAME",
        ),
        (
            &[
                ("MIMIC_CONTROLLER_URL", "https://127.0.0.1:8443"),
                ("MIMIC_CONTROLLER_CA", &pem),
                ("MIMIC_GATEWAY_NAME", "Web_1"),
            ],
            "MIMIC_GATEWAY_NAME",
        ),
        (
            &[("MIMIC_GATEWAY_STREAM_IDLE_TIMEOUT", "0s")],
            "MIMIC_GATEWAY_STREAM_IDLE_TIMEOUT",
        ),
        (
            &[("MIMIC_GATEWAY_STREAM_IDLE_TIMEOUT", "2h")],
            "MIMIC_GATEWAY_STREAM_IDLE_TIMEOUT",
        ),
        (
            &[("MIMIC_GATEWAY_DRAIN_DELAY", "61s")],
            "MIMIC_GATEWAY_DRAIN_DELAY",
        ),
        (
            &[
                ("MIMIC_GATEWAY_DRAIN_DELAY", "10s"),
                ("MIMIC_SHUTDOWN_GRACE", "10s"),
            ],
            "MIMIC_GATEWAY_DRAIN_DELAY",
        ),
    ];

    for (extra, expected_var) in cases {
        let mut env = vec![
            ADMIN,
            ("MIMIC_ROLE", "gateway"),
            ("MIMIC_GATEWAY_PORTS", &port),
        ];
        env.extend_from_slice(extra);
        let (code, stdout, stderr) = run_bounded(&env);
        assert_eq!(code, Some(2), "{expected_var}: {stderr}");
        assert!(stderr.contains(expected_var), "{expected_var}: {stderr}");
        assert!(!stdout.contains("admin listening"), "{expected_var}");
    }
}

#[test]
fn gw_52_follower_polls_rereads_bearer_readiness_invalid_older_and_no_disk_write() {
    let _logs = capture_logs();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    let state_dir = dir.path().join("no-disk");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(&auth_file, "cred-first-7a1").unwrap();

    let mut invalid = gw_view_json(1, false);
    invalid.pop();
    invalid.push_str(r#","extra":1}"#);
    let v1 = gw_view_json(2, false);
    let older = gw_view_json(1, false);

    let api = rt.block_on(mesh_api(
        vec![
            Reply::RetryAfter(503, 1),
            Reply::View(invalid, "\"bad\""),
            Reply::Gzip(v1, "\"gw-v1\""),
            Reply::View(older, "\"gw-old\""),
            Reply::NotModified,
        ],
        Reply::Hold,
    ));

    let port = free_port();
    let ports = ports_value(&[port]);
    let url = format!("https://{}", api.addr);
    let mut process = Process::spawn(
        BIN,
        &[
            ADMIN,
            ("MIMIC_ROLE", "gateway"),
            ("MIMIC_GATEWAY_PORTS", &ports),
            ("MIMIC_CONTROLLER_URL", &url),
            ("MIMIC_CONTROLLER_CA", &api.ca_pem),
            ("MIMIC_GATEWAY_NAME", "web"),
            ("MIMIC_TLS_TOKEN_FILE", auth_file.to_str().unwrap()),
            ("MIMIC_TRUST_DIR", state_dir.to_str().unwrap()),
        ],
    );
    let admin = process.admin_addr();

    // Wait for first poll attempt while Retry-After: 1 keeps the gateway pre-view.
    let start = Instant::now();
    while api.count() < 1 {
        assert!(start.elapsed() < Duration::from_secs(5), "no first pull");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(http_get(admin, "/readyz").0, 503);
    get(&mut connect(port), "/").assert_no_route(&[]);

    // Rotate the auth file before the next poll fires.
    std::fs::write(&auth_file, "cred-rotated-9c4").unwrap();

    // Wait for invalid (count 2) and valid gzip v1 (count 3) so /readyz flips to 200.
    wait_status(admin, "/readyz", 200, Duration::from_secs(10));

    // Wait for older (count 4) and not_modified (count 5).
    let wait_all = Instant::now();
    while api.count() < 5 {
        assert!(
            wait_all.elapsed() < Duration::from_secs(10),
            "only {} pulls",
            api.count()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    // Give the gateway state a beat to process the 304.
    std::thread::sleep(Duration::from_millis(100));

    assert_eq!(api.target(0), "/v1/gateways/web/view?format=1");
    assert_eq!(api.authorization(0), "Bearer cred-first-7a1");
    assert_eq!(api.authorization(1), "Bearer cred-rotated-9c4");
    assert_eq!(api.authorization(4), "Bearer cred-rotated-9c4");
    assert_eq!(api.accept_encoding(0).as_deref(), Some("gzip"));
    assert_eq!(api.if_none_match(3).as_deref(), Some("\"gw-v1\""));
    assert_eq!(api.if_none_match(4).as_deref(), Some("\"gw-v1\""));

    let (status, metrics) = http_get(admin, "/metrics");
    assert_eq!(status, 200);
    for expected in [
        "mimic_mesh_view_pulls_total{result=\"ok\"} 1",
        "mimic_mesh_view_pulls_total{result=\"invalid\"} 1",
        "mimic_mesh_view_pulls_total{result=\"older\"} 1",
        "mimic_mesh_view_pulls_total{result=\"not_modified\"} 1",
        "mimic_mesh_view_pulls_total{result=\"error\"} 1",
    ] {
        assert!(metrics.contains(expected), "missing {expected} in metrics");
    }

    process.wait_log(Duration::from_secs(5), |v| {
        v["message"] == "gateway starting" && v["gateway"] == "web"
    });
    process.wait_log(Duration::from_secs(5), |v| {
        v["level"] == "WARN" && v["message"] == "mesh view rejected"
    });
    process.wait_log(Duration::from_secs(5), |v| {
        v["level"] == "WARN" && v["message"].as_str().unwrap_or("").contains("older")
    });
    process.wait_log(Duration::from_secs(5), |v| {
        v["message"] == "mesh view applied"
    });

    let written: Vec<_> = std::fs::read_dir(&state_dir).unwrap().collect();
    assert!(written.is_empty(), "{written:?}");
}
