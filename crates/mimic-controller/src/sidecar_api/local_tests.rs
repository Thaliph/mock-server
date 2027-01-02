//! DCP-07: the local listener (spec §7.12, §12.52), with real Valkey (`MIMIC_TEST_VALKEY_URL`).

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::http::Method;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mimic_core::discovery::report::Limits;
use mimic_runtime::metrics::Metrics;
use serde_json::Value;
use x509_parser::pem::parse_x509_pem;

use super::vm_tests::{
    LISTS, LogSink, intermediate_body, pulled, push_body, push_body_with, send, set_lists, unique,
    valkey_url,
};
use super::*;
use crate::store::{StoreConfig, StoreMetrics, keys};
use crate::tls_ca::Seed;
use crate::workloads::MockSettings;

struct Setup {
    router: Router,
    /// The deployment of the workloads file. Its store keys are new for each test.
    front: String,
    token: String,
    seed: Arc<SeedSlot>,
    metrics: Arc<Metrics>,
    workloads: Arc<WorkloadCache>,
    store: Arc<Store>,
}

fn setup(rate: u32) -> Setup {
    let front = unique("front");
    let token = URL_SAFE_NO_PAD.encode([7_u8; 32]);
    let seed = Arc::new(SeedSlot::new());
    seed.set(Seed::generate(SystemTime::now()));
    let mut metrics = Metrics::new("controller", "test");
    let api_metrics = ApiMetrics::register(metrics.registry_mut());
    let workloads = Arc::new(WorkloadCache::synced_with(&[
        ("local", "front-w", &front),
        // Not a namespace of local mode.
        ("other", "pay-w", "pay"),
    ]));
    let mock = MockSettings {
        mock: true,
        ..MockSettings::default()
    };
    workloads.set_mock("local", "front-w", mock);
    let store = Store::new(
        redis::Client::open(valkey_url().as_str()).expect("a valid URL"),
        StoreConfig {
            ttl: Duration::from_secs(600),
            limits: Limits {
                max_literals: 32,
                max_endpoints: 256,
                max_authorities: 64,
                sample_budget: 1 << 20,
            },
            max_deployments: 100_000,
            max_assets: 8,
        },
        StoreMetrics::register(metrics.registry_mut()),
    );
    store.set_workloads(workloads.clone());
    let api = Arc::new(SidecarApi {
        seed: seed.clone(),
        listener: Listener::Local(LocalToken::parse(token.as_bytes()).expect("a valid token")),
        egress: EgressCache::new(32 << 20, &api_metrics),
        metrics: api_metrics,
        limiter: ReviewLimiter::default(),
        rate: RateLimiter::new(rate),
        reviews: ReviewCache::default(),
        budget: BodyBudget::new(1 << 30),
        store: store.clone(),
        workloads: workloads.clone(),
        max_report: 1 << 20,
        max_push_endpoints: 256,
        max_egress: 4 << 20,
        egress_logged: EgressLogged::default(),
        load: None,
        mesh: None,
        gateway_enabled: false,
        certificates: None,
    });
    Setup {
        router: vm::router(api),
        front,
        token,
        seed,
        metrics: Arc::new(metrics),
        workloads,
        store,
    }
}

async fn hkeys(key: &str) -> Vec<String> {
    let mut conn = redis::Client::open(valkey_url().as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    redis::cmd("HKEYS")
        .arg(key)
        .query_async(&mut conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn dcp_07_the_intermediate_is_short_and_comes_with_the_root_of_the_workload() {
    let s = setup(10_000);
    let body = intermediate_body(&s.front);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let now = now.as_secs() as i64;
    let (status, answer) = send(&s.router, Method::POST, ENDPOINT, Some(&s.token), body).await;
    assert_eq!(status, 200);
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    let der = |name: &str| {
        let pem = answer[name].as_str().expect("a certificate").to_string();
        parse_x509_pem(pem.as_bytes()).unwrap().1.contents
    };
    let (certificate, root) = (der("certificate"), der("root"));
    let (_, certificate) = x509_parser::parse_x509_certificate(&certificate).unwrap();
    let (_, root) = x509_parser::parse_x509_certificate(&root).unwrap();
    let expected = derive_root(&s.seed.get().unwrap(), "local", &s.front).unwrap();
    assert_eq!(root.public_key().raw, expected.public_key_der());
    certificate
        .verify_signature(Some(root.public_key()))
        .expect("the intermediate chains to the root");
    let validity = certificate.validity();
    assert!((validity.not_before.timestamp() - (now - 3600)).abs() <= 10);
    assert!((validity.not_after.timestamp() - (now + 3600)).abs() <= 10);
}

#[tokio::test]
async fn dcp_07_a_report_and_a_pull_are_those_of_the_instance_of_the_workload() {
    let s = setup(10_000);
    let base = format!("/v1/workloads/{}", s.front);
    let report = format!("{base}/report");
    let (status, answer) = send(
        &s.router,
        Method::POST,
        &report,
        Some(&s.token),
        push_body(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&answer).unwrap()["applied"],
        true
    );
    let keys = keys("local", &s.front).unwrap();
    assert_eq!(hkeys(&keys.pods).await, [s.front.as_str()]);

    let mut request = axum::http::Request::get(format!("{base}/egress?format=1"))
        .header("authorization", format!("Bearer {}", s.token))
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(Peer("10.2.0.5".parse().unwrap()));
    let response = tower::ServiceExt::oneshot(s.router.clone(), request)
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["mimic-mode"], "mock");
    // The status of local mode counts instances (§7.4, §7.11): the pull is not one of a pod.
    let mut pulls = Vec::new();
    for _ in 0..200 {
        pulls = hkeys(&keys.pulls).await;
        if !pulls.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(pulls, [format!("vm:{}", s.front)]);
}

#[tokio::test]
async fn mis_06_the_local_listener_takes_the_missing_calls_of_a_service() {
    let s = setup(10_000);
    let path = format!("/v1/workloads/{}/missing", s.front);
    let body = br#"{"calls":[{"authority":"users.test:80","count":1,"last_seen":1,"method":"GET","reason":"endpoint","template":"/a"}],"truncated":false}"#;
    let (status, _) = send(
        &s.router,
        Method::POST,
        &path,
        Some(&s.token),
        body.to_vec(),
    )
    .await;
    assert_eq!(status, 200);
    let keys = keys("local", &s.front).unwrap();
    assert_eq!(hkeys(&keys.missing).await, [s.front.as_str()]);
}

#[tokio::test]
async fn dcp_07_other_tokens_workloads_and_routes_are_refused() {
    let s = setup(10_000);
    let path = |deployment: &str, route: &str| format!("/v1/workloads/{deployment}/{route}");
    let requests = |deployment: &str| {
        [
            (
                Method::POST,
                ENDPOINT.to_string(),
                intermediate_body(deployment),
            ),
            (Method::POST, path(deployment, "report"), push_body()),
            (Method::POST, path(deployment, "missing"), b"{}".to_vec()),
            (Method::GET, path(deployment, "egress?format=1"), vec![]),
        ]
    };
    let other = URL_SAFE_NO_PAD.encode([8_u8; 32]);
    let prefix = &s.token[..42];
    let longer = format!("{}A", s.token);
    // More refusals than the `TokenReview` budget of one source: that budget does not apply.
    for _ in 0..3 {
        for given in [None, Some(&*other), Some(prefix), Some(&*longer)] {
            for (method, path, body) in requests(&s.front) {
                let (status, _) = send(&s.router, method, &path, given, body).await;
                assert_eq!(status, 401, "{path}");
            }
        }
    }
    // `pay` is a workload of another namespace, and `front-w` the name of an item only.
    for deployment in ["pay", "front-w"] {
        for (method, path, body) in requests(deployment) {
            let (status, _) = send(&s.router, method, &path, Some(&s.token), body).await;
            assert_eq!(status, 403, "{path}");
        }
    }
    // The workload is checked before the body: 403, not 413.
    let large = vec![b'x'; 2 << 20];
    let report = path("pay", "report");
    let (status, _) = send(&s.router, Method::POST, &report, Some(&s.token), large).await;
    assert_eq!(status, 403);
    for path in [
        path(&s.front, "mesh"),
        "/v1/gateways/g/view".to_string(),
        "/v1/load/test/uid/route".to_string(),
    ] {
        let (status, _) = send(&s.router, Method::GET, &path, Some(&s.token), vec![]).await;
        assert_eq!(status, 404, "{path}");
    }
}

#[tokio::test]
async fn dcp_07_each_request_writes_one_line_with_no_token() {
    drop(crate::webhook::tests::capture_logs());
    let sink = LogSink::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(sink.clone())
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let s = setup(10_000);
    let other = URL_SAFE_NO_PAD.encode([8_u8; 32]);
    let report = format!("/v1/workloads/{}/report", s.front);
    for (path, given, body) in [
        (ENDPOINT, &s.token, intermediate_body(&s.front)),
        (&*report, &s.token, push_body()),
        (ENDPOINT, &s.token, intermediate_body("pay")),
        (ENDPOINT, &other, intermediate_body(&s.front)),
    ] {
        send(&s.router, Method::POST, path, Some(given), body).await;
    }
    let text = sink.text();
    assert!(!text.contains(&s.token) && !text.contains(&other));
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["target"] == "sidecar_api")
        .map(|line| line["fields"].clone())
        .collect();
    let front = s.front.as_str();
    let want = [
        (ENDPOINT, "local", front, "ok"),
        (REPORT_ENDPOINT, "local", front, "ok"),
        (ENDPOINT, "local", "pay", "forbidden"),
        (ENDPOINT, "", "", "unauthenticated"),
    ];
    assert_eq!(lines.len(), want.len());
    for (line, (endpoint, namespace, pod, result)) in lines.iter().zip(want) {
        assert_eq!(line["listener"], "local");
        assert_eq!(line["endpoint"], endpoint);
        assert_eq!(line["namespace"], namespace);
        assert_eq!(line["pod"], pod);
        assert_eq!(line["result"], result);
    }
    let encoded = s.metrics.encode();
    let series = format!(
        "mimic_sidecar_api_requests_total{{endpoint=\"{ENDPOINT}\",result=\"unauthenticated\"}} 1"
    );
    assert!(encoded.contains(&series), "{encoded}");
}

#[tokio::test]
async fn dcp_07_the_rate_limit_comes_before_the_token() {
    let s = setup(1);
    let mut answers = Vec::new();
    for given in [Some(&*s.token), None, None] {
        let body = intermediate_body(&s.front);
        answers.push(send(&s.router, Method::POST, ENDPOINT, given, body).await.0);
    }
    // One request a second, with a burst of two.
    assert_eq!(answers, [200, 401, 429]);
}

#[test]
fn dcp_07_a_token_is_32_bytes_of_base64url() {
    let token = URL_SAFE_NO_PAD.encode([0xff_u8; 32]);
    assert!(LocalToken::parse(token.as_bytes()).is_some());
    for refused in [
        "",
        &token[..42],
        &format!("{token}A"),
        &format!("{token}\n"),
        &format!("{token}="),
        &token.replace('_', "/"),
    ] {
        assert!(
            LocalToken::parse(refused.as_bytes()).is_none(),
            "{refused:?}"
        );
    }
}

#[tokio::test]
async fn dcp_23_a_pull_carries_the_keys_that_the_webhook_gives_to_a_pod() {
    let s = setup(10_000);
    // Without the keys, an empty value: a removed list stops at the next pull.
    for (name, _) in LISTS {
        assert_eq!(pulled(&s.router, &s.front, &s.token, name).await, [""]);
    }
    set_lists(&s.workloads, "local", "front-w", &s.front);
    for (name, value) in LISTS {
        assert_eq!(pulled(&s.router, &s.front, &s.token, name).await, [value]);
    }
}

/// Before its first pull, a sidecar does not know the names of `spec.discovery.redact`.
#[tokio::test]
async fn dcp_23_a_push_of_a_sidecar_without_the_names_is_stored_redacted() {
    const VALUE: &str = "blue";
    let s = setup(10_000);
    let path = format!("/v1/workloads/{}/report", s.front);
    let body = push_body_with(&[("x-badge", VALUE)]);
    assert!(String::from_utf8_lossy(&body).contains(VALUE));
    set_lists(&s.workloads, "local", "front-w", &s.front);
    let (status, _) = send(&s.router, Method::POST, &path, Some(&s.token), body).await;
    assert_eq!(status, 200);
    let stored = s.store.report("local", &s.front).await.unwrap();
    let stored = String::from_utf8(stored).unwrap();
    assert!(stored.contains("x-badge"));
    assert!(!stored.contains(VALUE));
}

/// The `(workload, items, total)` of each WARN of a name that no item names (#891).
fn unknown_lines(sink: &LogSink) -> Vec<(String, String, u64)> {
    sink.text()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| {
            line["level"] == "WARN"
                && line["fields"]["message"]
                    == "sidecar workload is in no item of the workloads file"
        })
        .map(|line| {
            let fields = &line["fields"];
            (
                fields["workload"].as_str().unwrap().to_string(),
                fields["items"].as_str().unwrap().to_string(),
                fields["total"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn warn_sink() -> (LogSink, tracing::subscriber::DefaultGuard) {
    drop(crate::webhook::tests::capture_logs());
    let sink = LogSink::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(sink.clone())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (sink, guard)
}

async fn pull(s: &Setup, deployment: &str) -> u16 {
    let path = format!("/v1/workloads/{deployment}/egress?format=1");
    let (status, _) = send(&s.router, Method::GET, &path, Some(&s.token), vec![]).await;
    status
}

#[tokio::test]
async fn dcp_24_a_name_of_no_item_writes_one_warn_for_each_streak() {
    let (sink, _guard) = warn_sink();
    let s = setup(10_000);
    let line = ("frnot".to_string(), s.front.clone(), 1);
    assert_eq!(
        [pull(&s, "frnot").await, pull(&s, "frnot").await],
        [403, 403]
    );
    assert_eq!(unknown_lines(&sink), std::slice::from_ref(&line));
    // The user corrects the file, then breaks it again.
    s.workloads
        .apply("local", "typo-w", "frnot", vec![], vec![]);
    assert_eq!(pull(&s, "frnot").await, 200);
    s.workloads.remove("local", "typo-w");
    assert_eq!(
        [pull(&s, "frnot").await, pull(&s, "frnot").await],
        [403, 403]
    );
    assert_eq!(unknown_lines(&sink), [line.clone(), line]);
}

#[tokio::test]
async fn dcp_24_the_names_in_memory_and_in_the_line_are_bounded() {
    let (sink, _guard) = warn_sink();
    let s = setup(10_000);
    for i in 0..11 {
        let name = format!("a-{i:02}");
        s.workloads.apply("local", &name, &name, vec![], vec![]);
    }
    for i in 0..70 {
        assert_eq!(pull(&s, &format!("typo-{i}")).await, 403);
    }
    let lines = unknown_lines(&sink);
    assert_eq!(lines.len(), 64);
    let ten = "a-00, a-01, a-02, a-03, a-04, a-05, a-06, a-07, a-08, a-09";
    assert_eq!(lines[0], ("typo-0".to_string(), ten.to_string(), 12));
    // A name over the limit never writes; a name that is held does not write again.
    assert_eq!(
        [pull(&s, "typo-69").await, pull(&s, "typo-0").await],
        [403, 403]
    );
    assert_eq!(unknown_lines(&sink).len(), 64);
}
