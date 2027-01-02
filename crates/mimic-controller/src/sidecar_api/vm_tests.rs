//! VM-04 and VM-05: VM listener authorisation, 1 h intermediates, and `root` (spec §7.11,
//! §12.50). `VM-04` push/egress tests use real Valkey via `MIMIC_TEST_VALKEY_URL`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{Method, Request};
use base64::Engine;
use http_body_util::BodyExt;
use mimic_core::discovery::observed::Observation;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Direction, Exchange, Limits, Report};
use mimic_runtime::metrics::Metrics;
use rcgen::{KeyPair, PublicKeyData};
use serde_json::{Value, json};
use tower::ServiceExt;
use x509_parser::pem::parse_x509_pem;

use super::tests::Reviews;
use super::{
    AUDIENCE, ApiMetrics, BodyBudget, ENDPOINT, EgressCache, EgressLogged, KubeReviewer, Listener,
    Peer, RateLimiter, ReviewCache, ReviewLimiter, SidecarApi, vm,
};
use crate::store::{Store, StoreConfig, StoreMetrics, keys};
use crate::tls_ca::{Seed, SeedSlot, derive_root};
use crate::workloads::WorkloadCache;

const SESSION: &str = "0123456789abcdef0123456789abcdef";
const POD_NAME_CLAIM: &str = "authentication.kubernetes.io/pod-name";
const PEER: &str = "10.2.0.5";

pub(super) fn valkey_url() -> String {
    std::env::var("MIMIC_TEST_VALKEY_URL").unwrap_or_else(|_| {
        panic!(
            "MIMIC_TEST_VALKEY_URL is not set: start a Valkey >= 9.0 (image of \
             `scripts/pinned-image.sh valkey`) and set it, e.g. redis://127.0.0.1:6379"
        )
    })
}

pub(super) fn unique(prefix: &str) -> String {
    let mut bytes = [0u8; 6];
    rand::fill(&mut bytes[..]);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}-{hex}")
}

const MISSING: &str = "/v1/workloads/pay/missing";
const NO_CALL: &[u8] = br#"{"calls":[],"truncated":false}"#;

fn jwt_with_payload(payload_json: &[u8]) -> String {
    let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let hdr = enc.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let body = enc.encode(payload_json);
    format!("{hdr}.{body}.sig")
}

fn vm_cred(ns: &str, sa_name: &str, instance_name: &str) -> String {
    let payload = json!({
        "kubernetes.io": {
            "namespace": ns,
            "secret": {"name": instance_name, "uid": "uid-sec-1"},
            "serviceaccount": {"name": sa_name, "uid": "uid-sa-1"},
        }
    });
    jwt_with_payload(payload.to_string().as_bytes())
}

/// Fake Kubernetes `TokenReview` server: accepts VM creds (no pod claim) and pod creds (with pod claim).
fn fake_api(ns: String, vm_sa: String, pod_cred: String) -> (kube::Client, Reviews) {
    let reviews = Reviews::default();
    let seen = reviews.clone();
    let service = tower::service_fn(move |request: Request<kube::client::Body>| {
        let seen = seen.clone();
        let ns = ns.clone();
        let vm_sa = vm_sa.clone();
        let pod_cred = pod_cred.clone();
        async move {
            let bytes = request.into_body().collect_bytes().await.unwrap();
            let review: Value = serde_json::from_slice(&bytes).unwrap();
            seen.lock().unwrap().push(review.clone());
            let cred = review["spec"]["token"].as_str().unwrap_or_default();
            let status = if cred == pod_cred {
                json!({
                    "authenticated": true,
                    "audiences": [AUDIENCE],
                    "user": {
                        "username": format!("system:serviceaccount:{ns}:{vm_sa}"),
                        "extra": {POD_NAME_CLAIM: ["pay-7d9f8b6c4d-x2k9p"]},
                    }
                })
            } else if cred == "other-sa" || cred.contains("other-sa-marker") {
                json!({
                    "authenticated": true,
                    "audiences": [AUDIENCE],
                    "user": {"username": format!("system:serviceaccount:{ns}:other")}
                })
            } else if cred == "wrong-aud" {
                json!({
                    "authenticated": true,
                    "audiences": ["https://kubernetes.default.svc"],
                    "user": {"username": format!("system:serviceaccount:{ns}:{vm_sa}")}
                })
            } else if cred.contains('.') {
                let sa = if let Some(rest) = cred.strip_prefix("sa:") {
                    rest.split('.').next().unwrap_or(vm_sa.as_str())
                } else {
                    vm_sa.as_str()
                };
                json!({
                    "authenticated": true,
                    "audiences": [AUDIENCE],
                    "user": {"username": format!("system:serviceaccount:{ns}:{sa}")}
                })
            } else {
                json!({"authenticated": false, "error": "invalid"})
            };
            let body = json!({
                "apiVersion": "authentication.k8s.io/v1",
                "kind": "TokenReview",
                "metadata": {},
                "spec": {},
                "status": status,
            });
            Ok::<_, std::convert::Infallible>(
                axum::http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(kube::client::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
        }
    });
    (kube::Client::new(service, "default"), reviews)
}

#[derive(Clone, Default)]
pub(super) struct LogSink(Arc<Mutex<Vec<u8>>>);

impl LogSink {
    pub(super) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

pub(super) struct SinkWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SinkWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
    type Writer = SinkWriter;
    fn make_writer(&'a self) -> SinkWriter {
        SinkWriter(self.0.clone())
    }
}

struct Harness {
    ns: String,
    vm_router: axum::Router,
    cluster_router: axum::Router,
    workloads: Arc<WorkloadCache>,
    store: Arc<Store>,
    metrics: Arc<Metrics>,
    reviews: Reviews,
    seed: Arc<SeedSlot>,
    pod_cred: String,
}

fn harness(use_real_valkey: bool) -> Harness {
    let ns = unique("shop");
    // Passes steps 4 and 5 by itself: only step 3 (the pod claim of its review) can refuse it.
    let pod_cred = vm_cred(&ns, "vm-pay", "vm-pod");
    let (client, reviews) = fake_api(ns.clone(), "vm-pay".into(), pod_cred.clone());
    let reviewer = Arc::new(KubeReviewer::new(Arc::new(
        tokio::sync::OnceCell::new_with(Some(client)),
    )));
    let seed = Arc::new(SeedSlot::new());
    seed.set(Seed::generate(SystemTime::now()));

    let mut metrics = Metrics::new("mimic", "test");
    let limits = Limits {
        max_literals: 32,
        max_endpoints: 256,
        max_authorities: 64,
        sample_budget: 1 << 20,
    };
    let url = if use_real_valkey {
        valkey_url()
    } else {
        "redis://127.0.0.1:1".to_string()
    };
    let store = Store::new(
        redis::Client::open(url.as_str()).expect("valid valkey url"),
        StoreConfig {
            ttl: Duration::from_secs(86_400),
            limits,
            max_deployments: 50,
            max_assets: 8,
        },
        StoreMetrics::register(metrics.registry_mut()),
    );
    // The second namespace has the same deployment and service account names (step 5).
    let workloads = Arc::new(WorkloadCache::synced_with(&[
        (&ns, "pay-w", "pay"),
        ("other-ns", "pay-w", "pay"),
    ]));
    workloads.set_vm(&ns, "pay-w", Some("vm-pay".into()));
    workloads.set_vm("other-ns", "pay-w", Some("vm-pay".into()));
    store.set_workloads(workloads.clone());

    let cluster_metrics = ApiMetrics::register(metrics.registry_mut());
    let vm_metrics = ApiMetrics::register_vm(metrics.registry_mut(), &cluster_metrics);
    let egress = EgressCache::new(32 << 20, &cluster_metrics);
    let egress_logged = EgressLogged::default();
    let budget = BodyBudget::new(1 << 30);

    let cluster_api = Arc::new(SidecarApi {
        seed: seed.clone(),
        listener: Listener::Pod(reviewer.clone()),
        metrics: cluster_metrics,
        limiter: ReviewLimiter::default(),
        rate: RateLimiter::new(10_000),
        reviews: ReviewCache::default(),
        budget: budget.clone(),
        store: store.clone(),
        workloads: workloads.clone(),
        max_report: 1 << 20,
        max_push_endpoints: 256,
        max_egress: 4 << 20,
        egress: egress.clone(),
        egress_logged: egress_logged.clone(),
        load: None,
        mesh: None,
        gateway_enabled: false,
        certificates: None,
    });
    let vm_api = Arc::new(SidecarApi {
        seed: seed.clone(),
        listener: Listener::Vm(reviewer),
        metrics: vm_metrics,
        limiter: ReviewLimiter::default(),
        rate: RateLimiter::new(10_000),
        reviews: ReviewCache::default(),
        budget,
        store: store.clone(),
        workloads: workloads.clone(),
        max_report: 1 << 20,
        max_push_endpoints: 256,
        max_egress: 4 << 20,
        egress,
        egress_logged,
        load: None,
        mesh: None,
        gateway_enabled: false,
        certificates: None,
    });
    Harness {
        ns,
        vm_router: vm::router(vm_api),
        cluster_router: super::router(cluster_api),
        workloads,
        store,
        metrics: Arc::new(metrics),
        reviews,
        seed,
        pod_cred,
    }
}

pub(super) async fn send(
    router: &axum::Router,
    method: Method,
    path: &str,
    bearer_val: Option<&str>,
    body: Vec<u8>,
) -> (u16, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(val) = bearer_val {
        builder = builder.header("authorization", format!("Bearer {val}"));
    }
    if !body.is_empty() {
        builder = builder.header("content-length", body.len().to_string());
    }
    let mut req = builder.body(Body::from(body)).unwrap();
    req.extensions_mut().insert(Peer(PEER.parse().unwrap()));
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}

/// The values of the header `name` of an egress pull, in the order of the answer.
pub(super) async fn pulled(
    router: &axum::Router,
    deployment: &str,
    cred: &str,
    name: &str,
) -> Vec<String> {
    let mut req = Request::builder()
        .uri(format!("/v1/workloads/{deployment}/egress?format=1"))
        .header("authorization", format!("Bearer {cred}"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(Peer(PEER.parse().unwrap()));
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let values = resp.headers().get_all(name).iter();
    values.map(|v| v.to_str().unwrap().to_string()).collect()
}

/// The keys that only the webhook gives to a sidecar, on the workload `name` (#887).
pub(super) fn set_lists(workloads: &WorkloadCache, ns: &str, name: &str, deployment: &str) {
    let list = |entries: &[&str]| entries.iter().map(|e| e.to_string()).collect::<Vec<_>>();
    workloads.apply(
        ns,
        name,
        deployment,
        list(&["*.pinned.test", "10.0.0.9"]),
        list(&["X-Badge"]),
    );
    let mock = crate::workloads::MockSettings {
        mock: true,
        passthrough: list(&["db.test", "auth.test"]),
        ..Default::default()
    };
    workloads.set_mock(ns, name, mock);
    workloads.set_paths(
        ns,
        name,
        list(&["/search", "/products/{sku}", "not a path"]),
    );
}

/// Each header of an external pull that carries such a key, and its value for `set_lists`.
pub(super) const LISTS: [(&str, &str); 4] = [
    ("mimic-mock-passthrough", "auth.test,db.test"),
    ("mimic-tls-exclude", "*.pinned.test,10.0.0.9"),
    ("mimic-discovery-redact", "x-badge"),
    ("mimic-discovery-paths", "/products/{sku},/search"),
];

pub(super) fn push_body() -> Vec<u8> {
    push_body_with(&[])
}

pub(super) fn push_body_with(req_headers: &[(&str, &str)]) -> Vec<u8> {
    let limits = Limits {
        max_literals: 32,
        max_endpoints: 256,
        max_authorities: 64,
        sample_budget: 1 << 20,
    };
    let mut report = Report::new(Some("vm-1".into()));
    report.record(
        &limits,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Inbound,
            port: 8080,
            method: "GET",
            path: "/v1/items",
            status: 200,
            head_ms: 3,
            host: Some("pay"),
            grpc: false,
            grpc_schema: None,
            observation: Observation {
                req_headers,
                ..Observation::default()
            },
        },
    );
    serde_json::to_vec(&json!({
        "session": SESSION,
        "sequence": 1,
        "report": serde_json::from_str::<Value>(&report.to_json().unwrap()).unwrap(),
    }))
    .unwrap()
}

pub(super) fn intermediate_body(deployment: &str) -> Vec<u8> {
    let kp = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    serde_json::to_vec(&json!({
        "deployment": deployment,
        "public_key": base64::engine::general_purpose::STANDARD
            .encode(kp.subject_public_key_info()),
    }))
    .unwrap()
}

#[tokio::test]
async fn vm_04_authorisation_push_egress_claims_routes_and_observability() {
    // Ensure global subscriber init completes before scoped set_default overrides interest.
    drop(crate::webhook::tests::capture_logs());
    let sink = LogSink::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(sink.clone())
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let h = harness(true);
    let cred = vm_cred(&h.ns, "vm-pay", "vm-1");

    // Accepted push to `pay` -> 200, applied: true, `:pods` holds `vm-1`.
    let (status, body) = send(
        &h.vm_router,
        Method::POST,
        "/v1/workloads/pay/report",
        Some(&cred),
        push_body(),
    )
    .await;
    assert_eq!(status, 200);
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["applied"], json!(true));

    let pods_key = keys(&h.ns, "pay").unwrap().pods;
    let mut conn = redis::Client::open(valkey_url().as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let members: Vec<String> = redis::cmd("HKEYS")
        .arg(&pods_key)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(members.contains(&"vm-1".to_string()), "pods: {members:?}");

    // Egress pull succeeds and records `vm:vm-1` (not `vm-1`) in `:pulls` (VM-17).
    let (status, _) = send(
        &h.vm_router,
        Method::GET,
        "/v1/workloads/pay/egress?format=1",
        Some(&cred),
        vec![],
    )
    .await;
    assert_eq!(status, 200);
    let pulls_key = keys(&h.ns, "pay").unwrap().pulls;
    let mut pulled_keys = Vec::new();
    for _ in 0..100 {
        pulled_keys = redis::cmd("HKEYS")
            .arg(&pulls_key)
            .query_async(&mut conn)
            .await
            .unwrap();
        if !pulled_keys.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        pulled_keys.contains(&"vm:vm-1".to_string()) && !pulled_keys.contains(&"vm-1".to_string()),
        "pulls: {pulled_keys:?}"
    );

    // Push to `cart` -> 403 before reading body (oversize body still gives 403, not 413).
    let (status, _) = send(
        &h.vm_router,
        Method::POST,
        "/v1/workloads/cart/report",
        Some(&cred),
        vec![b'x'; 2 * 1024 * 1024],
    )
    .await;
    assert_eq!(status, 403);

    // Wrong service account -> 403.
    let wrong_sa = format!("sa:other.{}", cred.split_once('.').unwrap().1);
    let (status, _) = send(
        &h.vm_router,
        Method::POST,
        "/v1/workloads/pay/report",
        Some(&wrong_sa),
        push_body(),
    )
    .await;
    assert_eq!(status, 403);

    // Removing spec.vm denies the next request even while the review stays cached. `other-ns/pay`
    // still names `vm-pay`, and that opens nothing in this namespace.
    h.workloads.set_vm(&h.ns, "pay-w", None);
    let reviews_before = h.reviews.lock().unwrap().len();
    for (method, path, body) in [
        (Method::POST, ENDPOINT, intermediate_body("pay")),
        (Method::POST, "/v1/workloads/pay/report", push_body()),
        (Method::POST, MISSING, NO_CALL.to_vec()),
        (Method::GET, "/v1/workloads/pay/egress?format=1", vec![]),
    ] {
        let (status, _) = send(&h.vm_router, method, path, Some(&cred), body).await;
        assert_eq!(status, 403, "{path}");
    }
    assert_eq!(h.reviews.lock().unwrap().len(), reviews_before);
    h.workloads.set_vm(&h.ns, "pay-w", Some("vm-pay".into()));

    // Pod-bound token on VM listener -> 403.
    let (status, _) = send(
        &h.vm_router,
        Method::POST,
        "/v1/workloads/pay/report",
        Some(&h.pod_cred),
        push_body(),
    )
    .await;
    assert_eq!(status, 403);

    // Invalid JWT payloads -> 403.
    let bad_payloads = [
        json!({"kubernetes.io": {"namespace": h.ns}}).to_string(),
        json!({"kubernetes.io": {"secret": {}}}).to_string(),
        json!({"kubernetes.io.secret.name": "vm-1"}).to_string(),
        "not-json".to_string(),
        json!({"kubernetes.io": {"secret": {"name": "vm-1"}}, "pad": "a".repeat(9000)}).to_string(),
    ];
    for payload in bad_payloads {
        let bad_cred = jwt_with_payload(payload.as_bytes());
        let (status, _) = send(
            &h.vm_router,
            Method::POST,
            "/v1/workloads/pay/report",
            Some(&bad_cred),
            push_body(),
        )
        .await;
        assert_eq!(status, 403, "payload len {}", payload.len());
    }

    // The list of the missing calls (#1027).
    let (status, _) = send(
        &h.vm_router,
        Method::POST,
        MISSING,
        Some(&cred),
        NO_CALL.to_vec(),
    )
    .await;
    assert_eq!(status, 200);

    // Disallowed routes answer 404 with no TokenReview call.
    let reviews_before_404 = h.reviews.lock().unwrap().len();
    for path in [
        "/v1/workloads/pay/mesh",
        "/v1/gateways/g/view",
        "/v1/load/test/uid/route",
    ] {
        let (status, _) = send(&h.vm_router, Method::GET, path, Some(&cred), vec![]).await;
        assert_eq!(status, 404, "path {path}");
    }
    assert_eq!(h.reviews.lock().unwrap().len(), reviews_before_404);

    // Logs & metrics: target sidecar_api, listener vm, pod vm-1, metric counts, no bearer leaked.
    let logs = sink.text();
    assert!(
        !logs.contains(&cred),
        "bearer value must never appear in logs"
    );
    assert!(logs.contains(r#""target":"sidecar_api""#));
    assert!(logs.contains(r#""listener":"vm""#));
    assert!(logs.contains(r#""pod":"vm-1""#));
    let encoded = h.metrics.encode();
    assert!(encoded.contains("mimic_vm_api_requests_total"));
    let _ = h.store.limits();
}

#[tokio::test]
async fn vm_05_short_intermediate_root_and_in_cluster_isolation() {
    let h = harness(false);
    let cred = vm_cred(&h.ns, "vm-pay", "vm-1");
    let before = SystemTime::now();

    // VM listener returns certificate (now - 1h .. now + 1h) and root PEM matching derive_root.
    let (status, body) = send(
        &h.vm_router,
        Method::POST,
        ENDPOINT,
        Some(&cred),
        intermediate_body("pay"),
    )
    .await;
    assert_eq!(status, 200);
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    let cert_pem = parsed["certificate"].as_str().expect("certificate");
    let root_pem = parsed["root"].as_str().expect("root on VM listener");
    let expected_root = derive_root(&h.seed.get().unwrap(), &h.ns, "pay").unwrap();
    let (_, parsed_cert) = parse_x509_pem(cert_pem.as_bytes()).unwrap();
    let x509 = parsed_cert.parse_x509().unwrap();
    let (_, parsed_root) = parse_x509_pem(root_pem.as_bytes()).unwrap();
    let root_x509 = parsed_root.parse_x509().unwrap();
    let expected_pem = expected_root.certificate_pem();
    let (_, parsed_expected) = parse_x509_pem(expected_pem.as_bytes()).unwrap();
    let expected_x509 = parsed_expected.parse_x509().unwrap();
    // ECDSA P-256 uses a random nonce per self-sign, so compare TBS bytes and public key SPKI
    // and verify the returned root's signature under the derived root key.
    assert_eq!(
        root_x509.public_key().raw,
        expected_root.public_key_der().as_slice()
    );
    assert_eq!(
        root_x509.tbs_certificate.as_ref(),
        expected_x509.tbs_certificate.as_ref()
    );
    root_x509
        .verify_signature(Some(expected_x509.public_key()))
        .expect("returned root is signed by derived root key");
    x509.verify_signature(Some(root_x509.public_key()))
        .expect("intermediate chains to root");
    let validity_secs =
        x509.validity().not_after.timestamp() - x509.validity().not_before.timestamp();
    // 1 h skew before + 1 h lifetime after = 7200 s (TLS-07 is 26 h = 93600 s).
    assert_eq!(validity_secs, 7200);
    let now_ts = before
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!((x509.validity().not_after.timestamp() - (now_ts + 3600)).abs() <= 10);

    // In-cluster listener refuses VM credential on all four routes with 403.
    for (method, path, body) in [
        (Method::POST, ENDPOINT, intermediate_body("pay")),
        (Method::POST, "/v1/workloads/pay/report", push_body()),
        (Method::POST, MISSING, NO_CALL.to_vec()),
        (Method::GET, "/v1/workloads/pay/egress?format=1", vec![]),
    ] {
        let (status, _) = send(&h.cluster_router, method, path, Some(&cred), body).await;
        assert_eq!(status, 403, "in-cluster must reject VM cred on {path}");
    }

    // In-cluster listener answer to a pod has NO `root` key and keeps 25 h (+ 1 h skew = 26 h).
    let (status, body) = send(
        &h.cluster_router,
        Method::POST,
        ENDPOINT,
        Some(&h.pod_cred),
        intermediate_body("pay"),
    )
    .await;
    assert_eq!(status, 200);
    let pod_resp: Value = serde_json::from_slice(&body).unwrap();
    assert!(pod_resp.get("root").is_none(), "in-cluster must omit root");
    let pod_cert_pem = pod_resp["certificate"].as_str().unwrap();
    let (_, pod_parsed) = parse_x509_pem(pod_cert_pem.as_bytes()).unwrap();
    let pod_x509 = pod_parsed.parse_x509().unwrap();
    let pod_validity =
        pod_x509.validity().not_after.timestamp() - pod_x509.validity().not_before.timestamp();
    assert_eq!(pod_validity, 26 * 3600);
}

#[tokio::test]
async fn vm_21_a_pull_carries_the_keys_that_the_webhook_gives_to_a_pod() {
    let h = harness(true);
    set_lists(&h.workloads, &h.ns, "pay-w", "pay");
    let cred = vm_cred(&h.ns, "vm-pay", "vm-1");
    for (name, value) in LISTS {
        assert_eq!(pulled(&h.vm_router, "pay", &cred, name).await, [value]);
        // The sidecar of a pod has them in its environment.
        let pod = pulled(&h.cluster_router, "pay", &h.pod_cred, name).await;
        assert!(pod.is_empty(), "{name} on the in-cluster listener");
    }
}

#[tokio::test]
async fn vm_21_a_list_with_too_many_entries_is_refused_and_not_cut() {
    drop(crate::webhook::tests::capture_logs());
    let sink = LogSink::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(sink.clone())
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let h = harness(true);
    let cred = vm_cred(&h.ns, "vm-pay", "vm-1");
    let hosts: Vec<String> = (0..256).map(|i| format!("h{i:03}.test")).collect();
    set_lists(&h.workloads, &h.ns, "pay-w", "pay");
    let set = |name: &str, passthrough: &[String]| {
        let mock = crate::workloads::MockSettings {
            mock: true,
            passthrough: passthrough.to_vec(),
            ..Default::default()
        };
        h.workloads.set_mock(&h.ns, name, mock);
    };
    set("pay-w", &hosts);
    h.workloads
        .apply(&h.ns, "pay-x", "pay", Vec::new(), Vec::new());
    set("pay-x", &["one.more.test".to_string()]);
    let refused = || sink.text().matches("workload list refused").count();
    for _ in 0..2 {
        let lists = pulled(&h.vm_router, "pay", &cred, LISTS[0].0).await;
        assert!(lists.is_empty(), "{} entries", lists.len());
    }
    for (name, value) in &LISTS[1..] {
        assert_eq!(pulled(&h.vm_router, "pay", &cred, name).await, [*value]);
    }
    let log = sink.text();
    assert_eq!(refused(), 1);
    assert!(log.contains(r#""header":"mimic-mock-passthrough","entries":257,"max":256"#));

    // At the limit the list is complete, and a new excess is a new streak.
    set("pay-x", &[]);
    let full = pulled(&h.vm_router, "pay", &cred, LISTS[0].0).await;
    assert_eq!(full, [hosts.join(",")]);
    set("pay-x", &["one.more.test".to_string()]);
    pulled(&h.vm_router, "pay", &cred, LISTS[0].0).await;
    assert_eq!(refused(), 2);
}

#[tokio::test]
async fn pth_06_a_pull_carries_the_first_64_paths_and_logs_the_cut_once() {
    drop(crate::webhook::tests::capture_logs());
    let sink = LogSink::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(sink.clone())
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let h = harness(true);
    let cred = vm_cred(&h.ns, "vm-pay", "vm-1");
    let header = LISTS[3].0;
    let paths: Vec<String> = (0..66).map(|i| format!("/p{i:02}")).collect();
    set_lists(&h.workloads, &h.ns, "pay-w", "pay");
    h.workloads
        .apply(&h.ns, "pay-x", "pay", Vec::new(), Vec::new());
    h.workloads.set_paths(&h.ns, "pay-w", paths[..33].to_vec());
    h.workloads.set_paths(&h.ns, "pay-x", paths[33..].to_vec());
    let cut = || sink.text().matches("discovery paths truncated").count();
    for _ in 0..2 {
        let list = pulled(&h.vm_router, "pay", &cred, header).await;
        assert_eq!(list, [paths[..64].join(",")]);
    }
    assert_eq!(cut(), 1);
    assert!(sink.text().contains(r#""entries":66,"kept":64"#));
    // A complete list ends the streak.
    h.workloads.set_paths(&h.ns, "pay-x", Vec::new());
    pulled(&h.vm_router, "pay", &cred, header).await;
    h.workloads.set_paths(&h.ns, "pay-x", paths[33..].to_vec());
    pulled(&h.vm_router, "pay", &cred, header).await;
    assert_eq!(cut(), 2);
    // An entry that is not valid is counted, once for each list: `set_lists` has one too.
    for _ in 0..2 {
        h.workloads.set_paths(&h.ns, "pay-x", vec!["secret".into()]);
    }
    let log = sink.text();
    assert_eq!(log.matches("discovery path refused").count(), 2);
    assert!(!log.contains("secret"));
}
