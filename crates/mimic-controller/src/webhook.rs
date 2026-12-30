//! Mutating webhook (spec §7.1): three path-scoped endpoints answering `AdmissionReview` v1.
//!
//! Nothing of the pod spec is ever logged or put in a metric label: only the namespace, the
//! pod name, the deployment name, the result and the reason (INJ-09).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine;
use futures::StreamExt;
use k8s_openapi::api::core::v1::Pod;
use mimic_core::inject::{
    Decision, InjectConfig, JsonPatchOp, NamespaceMode, SkipReason, TlsWiring, Untouched, decide,
    deployment_of, has_mark, patch, uninjected_patch,
};
use mimic_core::mesh::tls::TlsMode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::{Registry, Unit};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tls::CertSlot;
use crate::tls_ca::{Seed, SeedSlot, derive_root};
use crate::workloads::WorkloadCache;

/// Largest `AdmissionReview` accepted (the API server's own limit is 3 MiB).
pub const MAX_BODY: usize = 4 * 1024 * 1024;

type Labels = Vec<(String, String)>;

/// Admissions are sub-5 ms: the buckets start at 1 ms.
const DURATION_BUCKETS: [f64; 13] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// `mimic_webhook_admissions_total{result,reason}` and
/// `mimic_webhook_admission_duration_seconds`.
#[derive(Clone)]
pub struct AdmissionMetrics {
    admissions: Family<Labels, Counter>,
    duration: Histogram,
}

impl AdmissionMetrics {
    pub fn register(registry: &mut Registry) -> AdmissionMetrics {
        let metrics = AdmissionMetrics {
            admissions: Family::default(),
            duration: Histogram::new(DURATION_BUCKETS),
        };
        registry.register(
            "webhook_admissions",
            "Admission reviews answered by the injection webhook",
            metrics.admissions.clone(),
        );
        registry.register_with_unit(
            "webhook_admission_duration",
            "Time to answer one admission request",
            Unit::Seconds,
            metrics.duration.clone(),
        );
        metrics
    }
}

/// Times a request to `/inject/*`, from the head read to the response handed to the codec.
async fn timed(
    State(metrics): State<AdmissionMetrics>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let response = next.run(request).await;
    metrics.duration.observe(start.elapsed().as_secs_f64());
    response
}

/// A root certificate (PEM) with the seed it was derived from.
type Root = (Arc<Seed>, Arc<str>);

/// Deployments whose root certificate is remembered. Past it the cache starts over.
const ROOTS_CAPACITY: usize = 4096;

/// Root certificates (PEM) by `(namespace, deployment)`. The signature of a root certificate
/// is randomized: the PEM is kept so that the pod specs of a deployment are identical. An entry
/// is only valid for the seed it was derived from.
#[derive(Default)]
pub struct RootCache {
    roots: Mutex<BTreeMap<(String, String), Root>>,
}

impl RootCache {
    fn get(&self, seed: &Arc<Seed>, namespace: &str, deployment: &str) -> Result<Arc<str>, String> {
        let key = (namespace.to_string(), deployment.to_string());
        let mut roots = self.roots.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((cached_seed, pem)) = roots.get(&key)
            && cached_seed.same(seed)
        {
            return Ok(pem.clone());
        }
        let pem: Arc<str> = Arc::from(derive_root(seed, namespace, deployment)?.certificate_pem());
        if roots.len() >= ROOTS_CAPACITY {
            roots.clear();
        }
        roots.insert(key, (seed.clone(), pem.clone()));
        Ok(pem)
    }
}

/// What the endpoints need.
pub struct Admission {
    pub controller_namespace: String,
    pub inject: InjectConfig,
    pub cache: Arc<WorkloadCache>,
    /// The TLS seed the deployments' roots derive from (spec §5).
    pub seed: Arc<SeedSlot>,
    /// Holds the webhook CA handed to sidecars.
    pub cert: Arc<CertSlot>,
    pub roots: RootCache,
    pub metrics: AdmissionMetrics,
    /// The mode of the cluster: the start value of `MIMIC_MESH_TLS` (spec §7.13 "Start").
    pub mesh_tls: TlsMode,
}

impl AdmissionMetrics {
    fn count(&self, result: &str, reason: &str) {
        self.admissions
            .get_or_create(&vec![
                ("result".to_string(), result.to_string()),
                ("reason".to_string(), reason.to_string()),
            ])
            .inc();
    }
}

pub fn router(admission: Arc<Admission>) -> Router {
    let endpoint = |mode: NamespaceMode| {
        post(
            move |State(admission): State<Arc<Admission>>, body: Body| async move {
                admission.handle(mode, body).await
            },
        )
    };
    Router::new()
        .route("/inject/namespace", endpoint(NamespaceMode::Enabled))
        .route("/inject/workload", endpoint(NamespaceMode::Selected))
        .route("/inject/pod", endpoint(NamespaceMode::Absent))
        .route_layer(middleware::from_fn_with_state(
            admission.metrics.clone(),
            timed,
        ))
        .with_state(admission)
}

#[derive(Deserialize)]
struct Review {
    #[serde(rename = "apiVersion")]
    api_version: String,
    kind: String,
    request: Option<Request>,
}

#[derive(Deserialize)]
struct Request {
    uid: String,
    #[serde(default)]
    namespace: String,
    object: Option<Value>,
}

/// What was done with an admitted pod, for the response, the log and the counter.
struct Outcome {
    patch: Vec<JsonPatchOp>,
    deployment: String,
    result: &'static str,
    reason: &'static str,
}

/// Why a review could not be answered with a decision.
struct Failure {
    reason: &'static str,
}

impl Admission {
    async fn handle(&self, mode: NamespaceMode, body: Body) -> Response {
        let bytes = match read_body(body).await {
            Ok(bytes) => bytes,
            Err(status) => {
                let reason = if status == StatusCode::PAYLOAD_TOO_LARGE {
                    "too-large"
                } else {
                    "unreadable"
                };
                self.record("", "", "", "error", reason);
                return status.into_response();
            }
        };
        // Parse errors quote the offending value: they are never logged or returned.
        let Some((uid, namespace, pod)) = parse(&bytes) else {
            self.record("", "", "", "error", "malformed");
            return StatusCode::BAD_REQUEST.into_response();
        };
        match self.answer(&uid, &namespace, &pod, self.admit(mode, &namespace, &pod)) {
            Some(json) => Json(json).into_response(),
            None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }

    /// The review for `outcome`. A pod that cannot be decided is admitted with the `unavailable`
    /// annotation only (fail-open, #635, HA-03, HA-04).
    fn answer(
        &self,
        uid: &str,
        namespace: &str,
        pod: &Pod,
        outcome: Result<Outcome, Failure>,
    ) -> Option<Value> {
        let name = pod
            .metadata
            .name
            .as_deref()
            .or(pod.metadata.generate_name.as_deref())
            .unwrap_or_default();
        match outcome {
            Ok(outcome) => {
                self.record(
                    namespace,
                    name,
                    &outcome.deployment,
                    outcome.result,
                    outcome.reason,
                );
                allowed(uid, &outcome.patch)
            }
            Err(failure) => {
                self.record(namespace, name, "", "fallback", failure.reason);
                let skipped = Some(SkipReason::Unavailable);
                allowed(uid, &uninjected_patch(pod, skipped, self.inject.mesh))
            }
        }
    }

    fn admit(&self, mode: NamespaceMode, namespace: &str, pod: &Pod) -> Result<Outcome, Failure> {
        // Read before the decision, which can else use a cache that is not synced yet.
        let synced = self.cache.is_synced();
        let decision = decide(
            pod,
            namespace,
            &self.controller_namespace,
            mode,
            |deployment| self.cache.has(namespace, deployment),
        );
        let disabled = decision == Decision::Untouched(Untouched::PodDisabled);
        if mode == NamespaceMode::Selected && !synced && !disabled {
            return Err(Failure {
                reason: "cache-not-synced",
            });
        }
        Ok(match decision {
            Decision::Inject { deployment } => {
                let tls = self.wiring(namespace, &deployment)?;
                let patch = patch(pod, &deployment, &self.inject, &tls)
                    .map_err(|_| Failure { reason: "patch" })?;
                Outcome {
                    patch,
                    deployment,
                    result: "injected",
                    reason: "ok",
                }
            }
            Decision::Skip { reason, deployment } => Outcome {
                patch: uninjected_patch(pod, Some(reason), self.inject.mesh),
                deployment: deployment.unwrap_or_default(),
                result: "skipped",
                reason: reason.as_str(),
            },
            Decision::Untouched(reason) => Outcome {
                patch: match reason {
                    Untouched::ExcludedNamespace | Untouched::PodDisabled => Vec::new(),
                    Untouched::NotSelected if !has_mark(pod) => Vec::new(),
                    Untouched::NotSelected | Untouched::AlreadyInjected => {
                        uninjected_patch(pod, None, self.inject.mesh)
                    }
                },
                deployment: deployment_of(pod).unwrap_or_default(),
                result: "skipped",
                reason: reason.as_str(),
            },
        })
    }

    /// What the sidecar of `deployment` needs for TLS interception; fails while the seed or the
    /// webhook CA is not loaded, or the root cannot be derived (the pod is then admitted with the fallback patch).
    fn wiring(&self, namespace: &str, deployment: &str) -> Result<TlsWiring, Failure> {
        let seed = self.seed.get().ok_or(Failure {
            reason: "seed-not-loaded",
        })?;
        let controller_ca = self.cert.ca_pem().ok_or(Failure {
            reason: "ca-not-loaded",
        })?;
        let root = self
            .roots
            .get(&seed, namespace, deployment)
            .map_err(|_| Failure { reason: "root" })?;
        let (effective, discovery_until) =
            self.cache.effective_with_deadline(namespace, deployment);
        Ok(TlsWiring {
            root_pem: root.to_string(),
            exclude: self.cache.exclude(namespace, deployment),
            redact: self.cache.redact_of_pod(namespace, deployment),
            paths: self.cache.paths_of_pod(namespace, deployment),
            controller_ca: controller_ca.to_string(),
            mode: effective.mode().to_string(),
            latency_factor: effective.factor_text(),
            mock_passthrough: effective.passthrough,
            mock_tcp: effective.tcp,
            mesh_tls: self.mesh_tls,
            discovery_until,
        })
    }

    fn record(&self, namespace: &str, pod: &str, deployment: &str, result: &str, reason: &str) {
        self.metrics.count(result, reason);
        if result == "fallback" {
            tracing::warn!(
                target: "webhook",
                namespace,
                pod,
                deployment,
                result,
                reason,
                "admission"
            );
            return;
        }
        tracing::info!(
            target: "webhook",
            namespace,
            pod,
            deployment,
            result,
            reason,
            "admission"
        );
    }
}

/// Reads the body, refusing more than [`MAX_BODY`] bytes.
async fn read_body(body: Body) -> Result<Vec<u8>, StatusCode> {
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        if bytes.len() + chunk.len() > MAX_BODY {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// `(uid, namespace, pod)` of an `AdmissionReview` v1, `None` when malformed.
fn parse(bytes: &[u8]) -> Option<(String, String, Pod)> {
    let review: Review = serde_json::from_slice(bytes).ok()?;
    if review.api_version != "admission.k8s.io/v1" || review.kind != "AdmissionReview" {
        return None;
    }
    let request = review.request?;
    let pod = serde_json::from_value(request.object?).ok()?;
    Some((request.uid, request.namespace, pod))
}

/// The pod is admitted with `patch` (nothing when empty).
fn allowed(uid: &str, patch: &[JsonPatchOp]) -> Option<Value> {
    let mut response = json!({"uid": uid, "allowed": true});
    if !patch.is_empty() {
        let raw = serde_json::to_vec(patch).ok()?;
        response["patchType"] = json!("JSONPatch");
        response["patch"] = json!(base64::engine::general_purpose::STANDARD.encode(raw));
    }
    Some(review_of(response))
}

fn review_of(response: Value) -> Value {
    json!({"apiVersion": "admission.k8s.io/v1", "kind": "AdmissionReview", "response": response})
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use base64::Engine;
    use http_body_util::BodyExt;
    use k8s_openapi::api::core::v1::ResourceRequirements;
    use mimic_runtime::metrics::Metrics;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::sync::Mutex;
    use tower::ServiceExt;

    use crate::tls::CertSlot;
    use crate::tls_ca::{Seed, SeedSlot, derive_root};

    const CANARY: &str = "canary-s3cret-7f3a";

    fn setup(synced: bool, workloads: &[(&str, &str, &str)]) -> (Router, Arc<Metrics>) {
        let workloads: Vec<_> = workloads
            .iter()
            .map(|(a, b, c)| (*a, *b, *c, &[][..]))
            .collect();
        let (router, metrics, _) = setup_tls(synced, &workloads, true);
        (router, metrics)
    }

    type WorkloadSetup<'a> = (&'a str, &'a str, &'a str, &'a [&'a str]);

    /// Like [`setup`], with the TLS exclusions of each workload and the seed loaded or not.
    fn setup_tls(
        synced: bool,
        workloads: &[WorkloadSetup],
        seeded: bool,
    ) -> (Router, Arc<Metrics>, Arc<SeedSlot>) {
        let workloads: Vec<_> = workloads
            .iter()
            .map(|(a, b, c, e)| (*a, *b, *c, *e, &[][..]))
            .collect();
        setup_settings(synced, &workloads, seeded)
    }

    type RedactSetup<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], &'a [&'a str]);

    /// Like [`setup_tls`], with the discovery redactions too; synced and seeded.
    fn setup_tls_redact(
        workloads: &[RedactSetup],
        seeded: bool,
    ) -> (Router, Arc<Metrics>, Arc<SeedSlot>) {
        setup_settings(true, workloads, seeded)
    }

    fn setup_settings(
        synced: bool,
        workloads: &[RedactSetup],
        seeded: bool,
    ) -> (Router, Arc<Metrics>, Arc<SeedSlot>) {
        let cache = if synced {
            WorkloadCache::synced_with_settings(workloads)
        } else {
            WorkloadCache::new()
        };
        setup_cache(cache, seeded)
    }

    fn setup_cache(cache: WorkloadCache, seeded: bool) -> (Router, Arc<Metrics>, Arc<SeedSlot>) {
        let (admission, metrics, seed) = admission_of(cache, seeded, true);
        (router(admission), metrics, seed)
    }

    /// An admission with the webhook CA loaded or not.
    fn admission_of(
        cache: WorkloadCache,
        seeded: bool,
        with_ca: bool,
    ) -> (Arc<Admission>, Arc<Metrics>, Arc<SeedSlot>) {
        admission_with(cache, seeded, with_ca, false)
    }

    /// Like [`admission_of`], with the mesh on or off.
    fn admission_with(
        cache: WorkloadCache,
        seeded: bool,
        with_ca: bool,
        mesh: bool,
    ) -> (Arc<Admission>, Arc<Metrics>, Arc<SeedSlot>) {
        let mut metrics = Metrics::new("controller", "test");
        let seed = Arc::new(SeedSlot::new());
        if seeded {
            seed.set(Seed::generate(std::time::SystemTime::now()));
        }
        let cert = Arc::new(CertSlot::new());
        if with_ca {
            cert.set_ca_pem(
                b"-----BEGIN CERTIFICATE-----\nWEBHOOK-CA\n-----END CERTIFICATE-----\n",
            );
        }
        let admission = Arc::new(Admission {
            controller_namespace: "mimic-system".into(),
            inject: InjectConfig {
                version: "0.1.0".into(),
                sidecar_image: "mimic-sidecar:test".into(),
                init_image: "mimic-init:test".into(),
                sidecar_resources: ResourceRequirements::default(),
                init_resources: ResourceRequirements::default(),
                sidecar_log: "info".into(),
                controller_url: "https://mimic.mimic-system.svc:8444".into(),
                load_enabled: false,
                mesh_env: vec![("MIMIC_MESH".into(), if mesh { "on" } else { "off" }.into())],
                mesh,
            },
            cache: Arc::new(cache),
            seed: seed.clone(),
            cert,
            roots: RootCache::default(),
            metrics: AdmissionMetrics::register(metrics.registry_mut()),
            // Not the default: a value that the webhook does not pass on would not be seen.
            mesh_tls: TlsMode::Permissive,
        });
        (admission, Arc::new(metrics), seed)
    }

    fn pod() -> Value {
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {
                "generateName": "shop-5d9c-",
                "labels": {"pod-template-hash": "5d9c"},
                "ownerReferences": [{
                    "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "shop-5d9c",
                    "uid": "u", "controller": true,
                }],
            },
            "spec": {"containers": [{
                "name": "app", "image": "app:1",
                "env": [{"name": "TOKEN", "value": CANARY}],
            }]},
        })
    }

    fn review(uid: &str, namespace: &str, pod: &Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "apiVersion": "admission.k8s.io/v1", "kind": "AdmissionReview",
            "request": {"uid": uid, "namespace": namespace, "operation": "CREATE", "object": pod},
        }))
        .unwrap()
    }

    async fn call(router: &Router, method: Method, path: &str, body: Vec<u8>) -> (u16, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    async fn admit(router: &Router, path: &str, body: Vec<u8>) -> Value {
        let (status, bytes) = call(router, Method::POST, path, body).await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        serde_json::from_slice(&bytes).unwrap()
    }

    fn patch_of(response: &Value) -> Vec<Value> {
        let encoded = response["response"]["patch"].as_str().expect("patch");
        let raw = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        serde_json::from_slice(&raw).unwrap()
    }

    #[tokio::test]
    async fn inj_08_three_paths_answer_with_the_uid_and_a_base64_json_patch() {
        let (router, _) = setup(true, &[("shop", "w", "shop")]);
        for (path, namespace) in [
            ("/inject/namespace", "shop"),
            ("/inject/workload", "shop"),
            ("/inject/pod", "shop"),
        ] {
            let mut object = pod();
            if path == "/inject/pod" {
                object["metadata"]["labels"][mimic_core::inject::INJECT_LABEL] = json!("enabled");
            }
            let out = admit(&router, path, review("uid-1", namespace, &object)).await;
            assert_eq!(out["apiVersion"], "admission.k8s.io/v1", "{path}");
            assert_eq!(out["kind"], "AdmissionReview", "{path}");
            assert_eq!(out["response"]["uid"], "uid-1", "{path}");
            assert_eq!(out["response"]["allowed"], true, "{path}");
            assert_eq!(out["response"]["patchType"], "JSONPatch", "{path}");
            let patch = patch_of(&out);
            assert!(
                patch.iter().any(|op| op["path"] == "/spec/initContainers"),
                "{path}: {patch:?}"
            );
        }
    }

    #[tokio::test]
    async fn inj_08_unselected_pod_is_allowed_without_a_patch() {
        let (router, _) = setup(true, &[]);
        let out = admit(&router, "/inject/workload", review("u2", "shop", &pod())).await;
        assert_eq!(out["response"]["uid"], "u2");
        assert_eq!(out["response"]["allowed"], true);
        assert!(out["response"].get("patch").is_none());
        assert!(out["response"].get("patchType").is_none());
    }

    #[tokio::test]
    async fn inj_08_skipped_pod_only_gets_the_skipped_annotation() {
        let (router, _) = setup(true, &[]);
        let mut object = pod();
        object["spec"]["hostNetwork"] = json!(true);
        let out = admit(&router, "/inject/namespace", review("u3", "shop", &object)).await;
        assert_eq!(
            patch_of(&out),
            vec![json!({
                "op": "add", "path": "/metadata/annotations",
                "value": {"mimic.platform.io/skipped": "host-network"},
            })]
        );
        object["metadata"]["annotations"] = json!({"a": "b"});
        let out = admit(&router, "/inject/namespace", review("u4", "shop", &object)).await;
        assert_eq!(
            patch_of(&out),
            vec![json!({
                "op": "add", "path": "/metadata/annotations/mimic.platform.io~1skipped",
                "value": "host-network",
            })]
        );
    }

    #[tokio::test]
    async fn inj_08_malformed_bodies_get_400() {
        let (router, _) = setup(true, &[]);
        let bad_kind = serde_json::to_vec(&json!({
            "apiVersion": "admission.k8s.io/v1", "kind": "Pod", "request": {"uid": "x"},
        }))
        .unwrap();
        let no_request = serde_json::to_vec(&json!({
            "apiVersion": "admission.k8s.io/v1", "kind": "AdmissionReview",
        }))
        .unwrap();
        let old_version = serde_json::to_vec(&json!({
            "apiVersion": "admission.k8s.io/v1beta1", "kind": "AdmissionReview",
            "request": {"uid": "x", "namespace": "shop", "object": pod()},
        }))
        .unwrap();
        for body in [
            b"not json".to_vec(),
            Vec::new(),
            bad_kind,
            no_request,
            old_version,
        ] {
            let (status, _) = call(&router, Method::POST, "/inject/pod", body).await;
            assert_eq!(status, 400);
        }
    }

    #[tokio::test]
    async fn inj_08_body_over_4_mib_gets_413() {
        let (router, _) = setup(true, &[]);
        let (status, _) = call(
            &router,
            Method::POST,
            "/inject/pod",
            vec![b' '; MAX_BODY + 1],
        )
        .await;
        assert_eq!(status, 413);
        let (status, _) = call(&router, Method::POST, "/inject/pod", vec![b' '; MAX_BODY]).await;
        assert_eq!(
            status, 400,
            "exactly the limit is read, then rejected as malformed"
        );
    }

    #[tokio::test]
    async fn inj_08_other_methods_get_405_and_unknown_paths_404() {
        let (router, _) = setup(true, &[]);
        for method in [Method::GET, Method::PUT, Method::DELETE] {
            for path in ["/inject/namespace", "/inject/pod", "/inject/workload"] {
                let (status, _) = call(&router, method.clone(), path, Vec::new()).await;
                assert_eq!(status, 405, "{method} {path}");
            }
        }
        let (status, _) = call(&router, Method::POST, "/inject", Vec::new()).await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn inj_08_internal_error_is_admitted_with_the_fallback_patch() {
        // The workload endpoint cannot tell whether a MimicWorkload exists before the cache
        // is synced: fail open (#635, HA-03).
        let (router, _) = setup(false, &[]);
        let out = admit(&router, "/inject/workload", review("u5", "shop", &pod())).await;
        assert_eq!(out["response"]["uid"], "u5");
        assert_eq!(out["response"]["allowed"], true);
        assert!(out["response"].get("status").is_none());
        assert_eq!(patch_of(&out), vec![unavailable_op()]);
        // The other endpoints do not read the cache.
        let out = admit(&router, "/inject/namespace", review("u6", "shop", &pod())).await;
        assert_eq!(out["response"]["allowed"], true);
        assert!(
            patch_of(&out)
                .iter()
                .any(|op| op["path"] == "/spec/initContainers")
        );
    }

    /// The only operation of the fallback patch for a pod without annotations (HA-03).
    fn unavailable_op() -> Value {
        json!({
            "op": "add", "path": "/metadata/annotations",
            "value": {"mimic.platform.io/skipped": "unavailable"},
        })
    }

    #[tokio::test]
    async fn inj_08_answers_only_https() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_rustls::TlsConnector;
        use tokio_rustls::rustls::pki_types::ServerName;
        use tokio_rustls::rustls::{ClientConfig, RootCertStore};

        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let slot = Arc::new(crate::tls::CertSlot::new());
        assert!(!slot.is_loaded());
        slot.set_pem(
            cert.pem().as_bytes(),
            signing_key.serialize_pem().as_bytes(),
        )
        .unwrap();
        assert!(slot.is_loaded());

        let (router, _) = setup(true, &[]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(crate::tls::serve(
            listener,
            slot,
            router,
            crate::tls::Limits {
                max_connections: 256,
                request_timeout: std::time::Duration::from_secs(5),
                idle_timeout: crate::tls::IDLE_TIMEOUT,
                drain_kept_alive: false,
            },
            std::time::Duration::from_secs(2),
            async move {
                let _ = stop_rx.await;
            },
        ));

        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client));

        let body = review("tls-1", "shop", &pod());
        let request = format!(
            "POST /inject/namespace HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        tls.write_all(request.as_bytes()).await.unwrap();
        tls.write_all(&body).await.unwrap();
        let mut response = String::new();
        let _ = tls.read_to_string(&mut response).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("\"uid\":\"tls-1\""), "{response}");

        // Plain HTTP gets no HTTP answer.
        let mut plain = tokio::net::TcpStream::connect(addr).await.unwrap();
        plain
            .write_all(b"GET /inject/pod HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        let _ = plain.read_to_end(&mut answer).await;
        assert!(!answer.starts_with(b"HTTP/"), "{answer:?}");

        stop_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("server stops")
            .unwrap()
            .unwrap();
    }

    #[derive(Clone, Default)]
    pub(crate) struct Capture(pub(crate) Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    thread_local! {
        static CURRENT: std::cell::RefCell<Option<Capture>> = const { std::cell::RefCell::new(None) };
    }

    /// Writes to the capture of the current thread's test, if any.
    struct Routed;

    impl Write for Routed {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            CURRENT.with(|c| match c.borrow_mut().as_mut() {
                Some(capture) => capture.write(buf),
                None => Ok(buf.len()),
            })
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Clears the current thread's capture when the test ends.
    pub(crate) struct CaptureGuard;

    impl Drop for CaptureGuard {
        fn drop(&mut self) {
            CURRENT.with(|c| c.borrow_mut().take());
        }
    }

    /// One global subscriber for the test binary: a thread-local `set_default` races with the
    /// callsite interest cache when other tests log from threads without a subscriber.
    pub(crate) fn capture_logs() -> (Capture, CaptureGuard) {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .json()
                .flatten_event(true)
                .with_writer(|| Routed)
                .finish();
            tracing::subscriber::set_global_default(subscriber)
                .expect("no other global subscriber");
        });
        let capture = Capture::default();
        CURRENT.with(|c| *c.borrow_mut() = Some(capture.clone()));
        (capture, CaptureGuard)
    }

    fn webhook_logs(capture: &Capture) -> Vec<Value> {
        String::from_utf8(capture.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["target"] == "webhook")
            .collect()
    }

    #[tokio::test]
    async fn inj_09_one_log_line_and_one_counter_per_admission() {
        let (capture, _guard) = capture_logs();
        let (router, metrics) = setup(true, &[]);
        let mut object = pod();
        object["metadata"]["annotations"] = json!({"note": CANARY});
        // injected
        admit(&router, "/inject/namespace", review("a", "shop", &object)).await;
        // skipped by decision
        let mut host = object.clone();
        host["spec"]["hostNetwork"] = json!(true);
        admit(&router, "/inject/namespace", review("b", "shop", &host)).await;
        // untouched
        admit(&router, "/inject/workload", review("c", "shop", &object)).await;
        // fallback
        let (router_unsynced, _) = setup(false, &[]);
        admit(
            &router_unsynced,
            "/inject/workload",
            review("d", "shop", &object),
        )
        .await;

        let logs = webhook_logs(&capture);
        assert_eq!(logs.len(), 4, "{logs:?}");
        let fields = |v: &Value| {
            (
                v["namespace"].as_str().unwrap_or_default().to_string(),
                v["pod"].as_str().unwrap_or_default().to_string(),
                v["deployment"].as_str().unwrap_or_default().to_string(),
                v["result"].as_str().unwrap_or_default().to_string(),
                v["reason"].as_str().unwrap_or_default().to_string(),
            )
        };
        let s = |a: &str, b: &str, c: &str, d: &str, e: &str| {
            (
                a.to_string(),
                b.to_string(),
                c.to_string(),
                d.to_string(),
                e.to_string(),
            )
        };
        assert_eq!(
            fields(&logs[0]),
            s("shop", "shop-5d9c-", "shop", "injected", "ok")
        );
        assert_eq!(
            fields(&logs[1]),
            s("shop", "shop-5d9c-", "shop", "skipped", "host-network")
        );
        assert_eq!(
            fields(&logs[2]),
            s("shop", "shop-5d9c-", "shop", "skipped", "not-selected")
        );
        assert_eq!(logs[3]["result"], "fallback");
        assert_eq!(logs[3]["level"], "WARN");
        assert_eq!(logs[3]["reason"], "cache-not-synced");

        let text = metrics.encode();
        for line in [
            r#"mimic_webhook_admissions_total{result="injected",reason="ok"} 1"#,
            r#"mimic_webhook_admissions_total{result="skipped",reason="host-network"} 1"#,
            r#"mimic_webhook_admissions_total{result="skipped",reason="not-selected"} 1"#,
        ] {
            assert!(text.contains(line), "{line}\n{text}");
        }
    }

    #[tokio::test]
    async fn mon_05_every_request_to_inject_is_timed_without_label() {
        let (router, metrics) = setup(true, &[]);
        let object = pod();
        // injected, skipped, untouched
        admit(&router, "/inject/namespace", review("a", "shop", &object)).await;
        let mut host = object.clone();
        host["spec"]["hostNetwork"] = json!(true);
        admit(&router, "/inject/namespace", review("b", "shop", &host)).await;
        admit(&router, "/inject/workload", review("c", "shop", &object)).await;
        // 400, 413, 405
        let (status, _) = call(&router, Method::POST, "/inject/pod", b"nope".to_vec()).await;
        assert_eq!(status, 400);
        let (status, _) = call(
            &router,
            Method::POST,
            "/inject/pod",
            vec![b' '; MAX_BODY + 1],
        )
        .await;
        assert_eq!(status, 413);
        let (status, _) = call(&router, Method::GET, "/inject/pod", Vec::new()).await;
        assert_eq!(status, 405);
        // Not a request to /inject/*: not timed.
        let (status, _) = call(&router, Method::POST, "/inject", Vec::new()).await;
        assert_eq!(status, 404);

        let text = metrics.encode();
        assert!(
            text.contains("# TYPE mimic_webhook_admission_duration_seconds histogram"),
            "{text}"
        );
        assert!(
            text.contains("\nmimic_webhook_admission_duration_seconds_count 6\n"),
            "{text}"
        );
        let bounds: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("mimic_webhook_admission_duration_seconds_bucket{le=\""))
            .filter_map(|l| l.split('"').next())
            .collect();
        assert_eq!(
            bounds,
            [
                "0.001", "0.0025", "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1.0",
                "2.5", "5.0", "10.0", "+Inf"
            ]
        );
    }

    /// The quoted string after each `marker` in the production code of this file.
    fn after<'a>(source: &'a str, marker: &str) -> Vec<&'a str> {
        source
            .split(marker)
            .skip(1)
            .filter_map(|rest| rest.strip_prefix('"')?.split('"').next())
            .collect()
    }

    #[test]
    fn mon_05_the_reasons_of_the_webhook_are_the_spec_list() {
        use mimic_core::inject::{SkipReason, Untouched};
        let spec = include_str!("../../../docs/SPEC.md");
        let row = spec
            .lines()
            .find(|l| {
                l.trim_start()
                    .starts_with("| `mimic_webhook_admissions_total`")
            })
            .expect("the §9 row");
        let listed: std::collections::BTreeSet<&str> = row
            .split("`reason`:")
            .nth(1)
            .expect("the reason list")
            .split('`')
            .skip(1)
            .step_by(2)
            .filter(|t| !["injected", "skipped", "error", "fallback"].contains(t))
            .collect();
        let mut code: std::collections::BTreeSet<&str> = ["ok"].into();
        code.extend(
            [
                SkipReason::HostNetwork,
                SkipReason::UnsupportedOwner,
                SkipReason::PortConflict,
                SkipReason::UidConflict,
                SkipReason::NameConflict,
            ]
            .map(SkipReason::as_str),
        );
        code.extend(
            [
                Untouched::ExcludedNamespace,
                Untouched::PodDisabled,
                Untouched::NotSelected,
                Untouched::AlreadyInjected,
            ]
            .map(Untouched::as_str),
        );
        let source = include_str!("webhook.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        code.extend(after(production, "reason: "));
        code.extend(after(production, "\"error\", "));
        // `read_body` failures pick between these two.
        code.extend(["too-large", "unreadable"]);
        assert_eq!(listed, code);
    }

    #[tokio::test]
    async fn inj_09_error_before_the_pod_is_known_is_logged_and_counted() {
        let (capture, _guard) = capture_logs();
        let (router, metrics) = setup(true, &[]);
        let (status, _) = call(&router, Method::POST, "/inject/pod", b"nope".to_vec()).await;
        assert_eq!(status, 400);
        let text = metrics.encode();
        assert!(
            text.contains(r#"mimic_webhook_admissions_total{result="error",reason="malformed"} 1"#),
            "{text}"
        );
        let logs = webhook_logs(&capture);
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert_eq!(logs[0]["result"], "error");
    }

    #[tokio::test]
    async fn inj_09_nothing_of_the_pod_spec_leaks_into_logs_or_metrics() {
        let (capture, _guard) = capture_logs();
        let (router, metrics) = setup(true, &[("shop", "w", "shop")]);
        let mut object = pod();
        object["metadata"]["annotations"] = json!({"note": CANARY});
        object["metadata"]["labels"]["secret-label"] = json!(CANARY);
        let mut host = object.clone();
        host["spec"]["hostNetwork"] = json!(true);
        // A body that is JSON but whose pod has a wrongly typed field holding the canary.
        let mut broken = object.clone();
        broken["spec"]["containers"][0]["name"] = json!({"x": CANARY});
        for path in ["/inject/namespace", "/inject/workload", "/inject/pod"] {
            for obj in [&object, &host, &broken] {
                let _ = call(&router, Method::POST, path, review("z", "shop", obj)).await;
            }
        }
        let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(!logs.is_empty());
        assert!(!logs.contains(CANARY), "log leak:\n{logs}");
        assert!(!metrics.encode().contains(CANARY));
    }

    fn sidecar_env(response: &Value) -> BTreeMap<String, String> {
        let patch = patch_of(response);
        let init = patch
            .iter()
            .find(|op| op["path"] == "/spec/initContainers")
            .expect("init containers");
        init["value"][1]["env"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| {
                Some((
                    e["name"].as_str()?.to_string(),
                    e["value"].as_str()?.to_string(),
                ))
            })
            .collect()
    }

    fn spki_of(pem: &str) -> Vec<u8> {
        let der = x509_parser::pem::parse_x509_pem(pem.as_bytes())
            .unwrap()
            .1
            .contents;
        let (_, cert) = x509_parser::parse_x509_certificate(&der).unwrap();
        cert.public_key().raw.to_vec()
    }

    #[tokio::test]
    async fn tls_12_sidecar_gets_the_root_the_webhook_ca_and_the_sorted_union_of_exclusions() {
        let (router, _, seed) = setup_tls(
            true,
            &[
                ("shop", "w1", "shop", &["b.example.com", "*.corp.example"]),
                ("shop", "w2", "shop", &["b.example.com", "a.example.com"]),
                ("shop", "w3", "other", &["not-mine.example.com"]),
                ("elsewhere", "w4", "shop", &["not-mine-either.example.com"]),
            ],
            true,
        );
        let first = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        let env = sidecar_env(&first);
        assert_eq!(
            env["MIMIC_TLS_EXCLUDE"],
            "*.corp.example,a.example.com,b.example.com"
        );
        assert_eq!(
            env["MIMIC_CONTROLLER_URL"],
            "https://mimic.mimic-system.svc:8444"
        );
        assert!(env["MIMIC_CONTROLLER_CA"].contains("WEBHOOK-CA"));
        // The root is the one derived from the seed for `<namespace>/<deployment>`.
        let expected = derive_root(&seed.get().unwrap(), "shop", "shop").unwrap();
        assert_eq!(spki_of(&env["MIMIC_TLS_CA"]), expected.public_key_der());
        // Its signature is randomized: the same PEM is served again, so pod specs stay stable.
        let second = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        assert_eq!(patch_of(&first), patch_of(&second));
    }

    #[tokio::test]
    async fn dsc_20_sidecar_gets_the_sorted_union_of_discovery_redactions() {
        let (router, _, _) = setup_tls_redact(
            &[
                ("shop", "w1", "shop", &[], &["x-tenant-key", "pin"]),
                ("shop", "w2", "shop", &[], &["pin", "badge"]),
                ("shop", "w3", "other", &[], &["not-mine"]),
                ("elsewhere", "w4", "shop", &[], &["not-mine-either"]),
            ],
            true,
        );
        let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        assert_eq!(
            sidecar_env(&out)["MIMIC_DISCOVERY_REDACT_NAMES"],
            "badge,pin,x-tenant-key"
        );
    }

    #[tokio::test]
    async fn pth_06_a_pod_gets_the_declared_paths_of_its_deployment() {
        let cache = WorkloadCache::synced_with_settings(&[
            ("shop", "w1", "shop", &[], &[]),
            ("shop", "w2", "other", &[], &[]),
        ]);
        cache.set_paths("shop", "w1", vec!["/search".into(), "/p/{sku}".into()]);
        cache.set_paths("shop", "w2", vec!["/not-mine".into()]);
        let (router, _, _) = setup_cache(cache, true);
        let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        assert_eq!(
            sidecar_env(&out)["MIMIC_DISCOVERY_PATHS"],
            "/p/{sku},/search"
        );
    }

    #[tokio::test]
    async fn dsc_24_a_pod_gets_the_union_of_more_than_64_names() {
        let names: Vec<String> = (0..64).map(|i| format!("name-{i:02}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let (router, _, _) = setup_tls_redact(
            &[
                ("shop", "w1", "shop", &[], &names),
                ("shop", "w2", "shop", &[], &["other"]),
            ],
            true,
        );
        let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        assert_eq!(
            sidecar_env(&out)["MIMIC_DISCOVERY_REDACT_NAMES"],
            format!("{},other", names.join(","))
        );
    }

    #[tokio::test]
    async fn dsc_24_a_pod_gets_at_most_1024_names() {
        let names: Vec<String> = (0..1025).map(|i| format!("n{i:04}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let (router, _, _) = setup_tls_redact(&[("shop", "w1", "shop", &[], &names)], true);
        let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        assert_eq!(
            sidecar_env(&out)["MIMIC_DISCOVERY_REDACT_NAMES"],
            names[..1024].join(",")
        );
    }

    #[tokio::test]
    async fn mck_01_sidecar_gets_the_effective_mode_of_its_own_deployment() {
        use crate::workloads::MockSettings;
        let cache = WorkloadCache::synced_with_settings(&[
            ("shop", "w1", "shop", &[], &[]),
            ("shop", "w2", "shop", &[], &[]),
            ("shop", "w3", "other", &[], &[]),
            ("elsewhere", "w4", "shop", &[], &[]),
        ]);
        let mock = |factor, passthrough: &[&str]| MockSettings {
            mock: true,
            discovery: false,
            factor,
            passthrough: passthrough.iter().map(|p| p.to_string()).collect(),
            tcp: crate::workloads::TcpPolicy::Relay,
            matching: mimic_core::mock::MatchPolicy::Strict,
            asset: None,
            asset_import: false,
        };
        cache.set_mock("shop", "w2", mock(50, &["db.test", "a.test"]));
        cache.set_mock("shop", "w3", mock(300, &["not-mine.test"]));
        cache.set_mock("elsewhere", "w4", mock(700, &["not-mine-either.test"]));
        let (router, _, _) = setup_cache(cache, true);
        let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        let env = sidecar_env(&out);
        assert_eq!(env["MIMIC_MODE"], "mock");
        assert_eq!(env["MIMIC_MOCK_LATENCY_FACTOR"], "0.5");
        assert_eq!(env["MIMIC_MOCK_PASSTHROUGH"], "a.test,db.test");
    }

    #[tokio::test]
    async fn mtc_01_the_sidecar_gets_mimic_mock_tcp_only_for_refuse() {
        use crate::workloads::{MockSettings, TcpPolicy};
        let settings = |mock, tcp| MockSettings {
            mock,
            discovery: !mock,
            tcp,
            ..MockSettings::default()
        };
        // `w1` (mock, relay) and `w3` (another deployment, refuse); `w2` (discovery) as given.
        let env = |w2: Option<TcpPolicy>| {
            let cache = WorkloadCache::synced_with_settings(&[
                ("shop", "w1", "shop", &[], &[]),
                ("shop", "w2", "shop", &[], &[]),
                ("shop", "w3", "other", &[], &[]),
            ]);
            cache.set_mock("shop", "w1", settings(true, TcpPolicy::Relay));
            cache.set_mock("shop", "w3", settings(true, TcpPolicy::Refuse));
            if let Some(tcp) = w2 {
                cache.set_mock("shop", "w2", settings(false, tcp));
            }
            async move {
                let (router, _, _) = setup_cache(cache, true);
                sidecar_env(&admit(&router, "/inject/namespace", review("u", "shop", &pod())).await)
            }
        };
        let found = env(None).await;
        assert_eq!(found["MIMIC_MODE"], "mock");
        // `w3` names another deployment: its `refuse` does not apply.
        assert!(!found.contains_key("MIMIC_MOCK_TCP"));
        let found = env(Some(TcpPolicy::Relay)).await;
        assert!(!found.contains_key("MIMIC_MOCK_TCP"));
        // A second workload of the deployment, in `discovery`, says `refuse`: it wins.
        let found = env(Some(TcpPolicy::Refuse)).await;
        assert_eq!(found["MIMIC_MODE"], "mock");
        assert_eq!(found["MIMIC_MOCK_TCP"], "refuse");
    }

    #[tokio::test]
    async fn non_06_a_deployment_without_a_mode_gets_none_and_nothing_else() {
        let (router, _, _) = setup_tls(true, &[("shop", "w1", "shop", &[])], true);
        let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        let env = sidecar_env(&out);
        assert_eq!(env["MIMIC_MODE"], "none");
        assert!(!env.contains_key("MIMIC_MOCK_LATENCY_FACTOR"));
        assert!(!env.contains_key("MIMIC_MOCK_PASSTHROUGH"));
    }

    #[tokio::test]
    async fn non_06_a_deployment_in_discovery_gets_the_mode_and_nothing_else() {
        use crate::workloads::MockSettings;
        let cache = WorkloadCache::synced_with_settings(&[("shop", "w1", "shop", &[], &[])]);
        cache.set_mock(
            "shop",
            "w1",
            MockSettings {
                discovery: true,
                ..MockSettings::default()
            },
        );
        let (router, _, _) = setup_cache(cache, true);
        let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        let env = sidecar_env(&out);
        assert_eq!(env["MIMIC_MODE"], "discovery");
        assert!(!env.contains_key("MIMIC_MOCK_LATENCY_FACTOR"));
        assert!(!env.contains_key("MIMIC_MOCK_PASSTHROUGH"));
    }

    #[tokio::test]
    async fn msx_05_the_injection_patch_is_the_same_for_both_policies() {
        use crate::workloads::MockSettings;
        use mimic_core::mock::MatchPolicy;
        // The root certificate differs between two routers (each has its own seed): the rest is the same.
        let patch_for = |policy| async move {
            let cache = WorkloadCache::synced_with_settings(&[("shop", "w1", "shop", &[], &[])]);
            cache.set_mock(
                "shop",
                "w1",
                MockSettings {
                    mock: true,
                    matching: policy,
                    ..MockSettings::default()
                },
            );
            let (router, _, _) = setup_cache(cache, true);
            let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
            let mut env = sidecar_env(&out);
            env.remove("MIMIC_TLS_CA");
            let ops: Vec<(Value, Value)> = patch_of(&out)
                .into_iter()
                .map(|op| (op["op"].clone(), op["path"].clone()))
                .collect();
            (env, ops)
        };
        let (strict, lenient) = (
            patch_for(MatchPolicy::Strict).await,
            patch_for(MatchPolicy::Lenient).await,
        );
        assert_eq!(strict.0["MIMIC_MODE"], "mock");
        assert_eq!(strict, lenient);
        assert!(
            !strict
                .0
                .keys()
                .any(|name| name.to_ascii_lowercase().contains("match"))
        );
    }

    #[tokio::test]
    async fn dsc_20_no_redaction_means_no_variable() {
        let (router, _, _) = setup_tls(true, &[("shop", "w1", "shop", &[])], true);
        let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        assert!(!sidecar_env(&out).contains_key("MIMIC_DISCOVERY_REDACT_NAMES"));
    }

    #[tokio::test]
    async fn tls_12_no_exclusion_means_no_variable() {
        let (router, _, _) = setup_tls(true, &[("shop", "w1", "shop", &[])], true);
        let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        assert!(!sidecar_env(&out).contains_key("MIMIC_TLS_EXCLUDE"));
    }

    #[tokio::test]
    async fn tls_12_admission_without_a_seed_gets_the_fallback_patch() {
        let (router, metrics, _) = setup_tls(true, &[], false);
        let out = admit(&router, "/inject/namespace", review("u", "shop", &pod())).await;
        assert_eq!(out["response"]["uid"], "u");
        assert_eq!(out["response"]["allowed"], true);
        assert_eq!(patch_of(&out), vec![unavailable_op()]);
        let text = metrics.encode();
        assert!(text.contains(
            r#"mimic_webhook_admissions_total{result="fallback",reason="seed-not-loaded"} 1"#
        ));
        assert!(!text.contains(r#"result="error",reason="seed-not-loaded""#));
        // A pod that is not injected does not need the seed.
        let mut host = pod();
        host["spec"]["hostNetwork"] = json!(true);
        let out = admit(&router, "/inject/namespace", review("u", "shop", &host)).await;
        assert_eq!(out["response"]["allowed"], true);
        assert_eq!(
            patch_of(&out)[0]["value"]["mimic.platform.io/skipped"],
            "host-network"
        );
    }

    #[tokio::test]
    async fn ha_03_the_fallback_patch_is_one_add_for_each_shape_of_annotations() {
        let (router, _, _) = setup_tls(true, &[], false);
        let object = pod();
        let first = admit(&router, "/inject/namespace", review("a", "shop", &object)).await;
        let again = admit(&router, "/inject/namespace", review("b", "shop", &object)).await;
        assert_eq!(first["response"]["patch"], again["response"]["patch"]);
        assert_eq!(patch_of(&first), vec![unavailable_op()]);
        let mut annotated = pod();
        annotated["metadata"]["annotations"] = json!({"a": "b"});
        let out = admit(
            &router,
            "/inject/namespace",
            review("c", "shop", &annotated),
        )
        .await;
        assert_eq!(
            patch_of(&out),
            vec![json!({
                "op": "add", "path": "/metadata/annotations/mimic.platform.io~1skipped",
                "value": "unavailable",
            })]
        );
        // The pod has the annotation: there is nothing to change.
        annotated["metadata"]["annotations"]["mimic.platform.io/skipped"] = json!("unavailable");
        let body = review("d", "shop", &annotated);
        let out = admit(&router, "/inject/namespace", body).await;
        assert_eq!(out["response"], json!({"uid": "d", "allowed": true}));
    }

    /// One admission that cannot be answered with a decision: the answer, the line and the
    /// counter of HA-04.
    async fn assert_fallback(cause: &str, path: &str, router_and_metrics: (Router, Arc<Metrics>)) {
        let (capture, _guard) = capture_logs();
        let (router, metrics) = router_and_metrics;
        let out = admit(&router, path, review("ha-04", "shop", &pod())).await;
        assert_eq!(out["response"]["uid"], "ha-04", "{cause}");
        assert_eq!(out["response"]["allowed"], true, "{cause}");
        assert!(out["response"].get("status").is_none(), "{cause}");
        assert_eq!(patch_of(&out), vec![unavailable_op()], "{cause}");
        let logs = webhook_logs(&capture);
        assert_eq!(logs.len(), 1, "{cause}: {logs:?}");
        assert_eq!(logs[0]["level"], "WARN", "{cause}");
        assert_eq!(logs[0]["result"], "fallback", "{cause}");
        assert_eq!(logs[0]["reason"], cause);
        let text = metrics.encode();
        let counter =
            format!(r#"mimic_webhook_admissions_total{{result="fallback",reason="{cause}"}} 1"#);
        assert!(text.contains(&counter), "{cause}");
        assert!(
            !text.contains(&format!(r#"result="error",reason="{cause}""#)),
            "{cause}"
        );
        // INJ-09: nothing of the pod spec.
        let lines = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(!lines.contains(CANARY), "{cause}: canary in a log line");
        assert!(!text.contains(CANARY), "{cause}: canary in a metric");
    }

    #[tokio::test]
    async fn ha_04_cache_not_synced_is_admitted_with_the_fallback_patch() {
        let (router, metrics) = setup(false, &[]);
        assert_fallback("cache-not-synced", "/inject/workload", (router, metrics)).await;
    }

    #[tokio::test]
    async fn ha_04_seed_not_loaded_is_admitted_with_the_fallback_patch() {
        let (router, metrics, _) = setup_tls(true, &[], false);
        assert_fallback("seed-not-loaded", "/inject/namespace", (router, metrics)).await;
    }

    #[tokio::test]
    async fn ha_04_ca_not_loaded_is_admitted_with_the_fallback_patch() {
        let (admission, metrics, _) =
            admission_of(WorkloadCache::synced_with_settings(&[]), true, false);
        assert_fallback(
            "ca-not-loaded",
            "/inject/namespace",
            (router(admission), metrics),
        )
        .await;
    }

    #[tokio::test]
    async fn ha_04_the_causes_root_and_patch_give_the_same_answer_line_and_counter() {
        for reason in ["root", "patch"] {
            let (capture, _guard) = capture_logs();
            let (admission, metrics, _) =
                admission_of(WorkloadCache::synced_with_settings(&[]), true, true);
            let object: Pod = serde_json::from_value(pod()).unwrap();
            let answer = admission
                .answer("ha-04", "shop", &object, Err(Failure { reason }))
                .unwrap();
            assert_eq!(answer["response"]["allowed"], true, "{reason}");
            assert!(answer["response"].get("status").is_none(), "{reason}");
            assert_eq!(patch_of(&answer), vec![unavailable_op()], "{reason}");
            let logs = webhook_logs(&capture);
            assert_eq!(logs.len(), 1, "{reason}: {logs:?}");
            assert_eq!(logs[0]["level"], "WARN", "{reason}");
            assert_eq!(logs[0]["result"], "fallback", "{reason}");
            assert_eq!(logs[0]["reason"], reason);
            let text = metrics.encode();
            let counter = format!(
                r#"mimic_webhook_admissions_total{{result="fallback",reason="{reason}"}} 1"#
            );
            assert!(text.contains(&counter), "{reason}");
            assert!(!text.contains(r#"result="error""#), "{reason}");
        }
    }

    #[tokio::test]
    async fn ha_04_a_malformed_body_still_gets_400_and_a_large_one_413() {
        let (router, _) = setup(false, &[]);
        let (status, _) = call(&router, Method::POST, "/inject/pod", b"nope".to_vec()).await;
        assert_eq!(status, 400);
        let (status, _) = call(
            &router,
            Method::POST,
            "/inject/pod",
            vec![b' '; MAX_BODY + 1],
        )
        .await;
        assert_eq!(status, 413);
    }

    #[tokio::test]
    async fn inj_02_volume_mount_name_conflict_is_skipped_without_injection() {
        for (target, init) in [
            ("mimic-trust", false),
            ("mimic-token", false),
            ("mimic-trust", true),
            ("mimic-token", true),
        ] {
            let (capture, _guard) = capture_logs();
            let (router, metrics) = setup(true, &[]);
            let mut object = pod();
            if init {
                object["spec"]["initContainers"] = json!([{
                    "name": "migrate",
                    "image": "busybox:1",
                    "volumeMounts": [{"name": target, "mountPath": "/data"}],
                }]);
            } else {
                object["spec"]["containers"][0]["volumeMounts"] =
                    json!([{"name": target, "mountPath": "/data"}]);
            }
            let out = admit(&router, "/inject/namespace", review("u", "shop", &object)).await;
            assert_eq!(out["response"]["allowed"], true);
            assert_eq!(
                patch_of(&out),
                vec![json!({
                    "op": "add",
                    "path": "/metadata/annotations",
                    "value": {"mimic.platform.io/skipped": "name-conflict"},
                })]
            );
            let logs = webhook_logs(&capture);
            assert_eq!(logs.len(), 1);
            assert_eq!(logs[0]["result"], "skipped");
            assert_eq!(logs[0]["reason"], "name-conflict");
            let text = metrics.encode();
            assert!(
                text.contains(
                    r#"mimic_webhook_admissions_total{result="skipped",reason="name-conflict"} 1"#
                ),
                "missing skipped name-conflict counter"
            );
            assert!(
                !String::from_utf8(capture.0.lock().unwrap().clone())
                    .unwrap()
                    .contains(CANARY)
            );
            assert!(!text.contains(CANARY));
        }
    }

    // ---- marks (spec §7.13 "Marks", MTL-56) ----

    const MARK: &str = "mimic.platform.io/mesh-application";
    const RECEIVER: &str = "mimic.platform.io/mesh-tls";
    const SKIPPED: &str = "mimic.platform.io/mesh-skipped";

    /// The answer for `object`, with the mesh on or off and the seed loaded or not: the patch
    /// (empty when there is none) and the pod after it.
    async fn marks_of(path: &str, object: &Value, mesh: bool, seeded: bool) -> (Value, Value) {
        let cache = WorkloadCache::synced_with_settings(&[]);
        marks_with(cache, path, object, mesh, seeded).await
    }

    async fn marks_with(
        cache: WorkloadCache,
        path: &str,
        object: &Value,
        mesh: bool,
        seeded: bool,
    ) -> (Value, Value) {
        let (admission, _, _) = admission_with(cache, seeded, true, mesh);
        let out = admit(&router(admission), path, review("marks", "shop", object)).await;
        assert_eq!(out["response"]["allowed"], true);
        let ops = match out["response"].get("patch") {
            Some(_) => json!(patch_of(&out)),
            None => json!([]),
        };
        let mut patched = object.clone();
        let patch: json_patch::Patch = serde_json::from_value(ops.clone()).unwrap();
        json_patch::patch(&mut patched, &patch).unwrap();
        (ops, patched)
    }

    /// `object` with the two marks, as a user can write them.
    fn with_marks(mut object: Value) -> Value {
        object["metadata"]["labels"][RECEIVER] = json!("1");
        object["metadata"]["annotations"][MARK] = json!("pay");
        object
    }

    #[tokio::test]
    async fn mtl_56_the_webhook_writes_the_mark_and_a_second_call_changes_nothing() {
        let path = "/inject/namespace";
        let (_, first) = marks_of(path, &with_marks(pod()), true, true).await;
        assert_eq!(
            first["metadata"]["annotations"][MARK], "shop",
            "webhook writes application mark"
        );
        assert_eq!(
            first["metadata"]["labels"][RECEIVER], "1",
            "webhook writes receiver mark"
        );
        assert_eq!(
            marks_of(path, &first, true, true).await.0,
            json!([]),
            "second call changes nothing"
        );
        // Another webhook changes the label after the first call.
        let mut changed = first.clone();
        changed["metadata"]["labels"]["mimic.platform.io/application"] = json!("pay");
        let (ops, second) = marks_of(path, &changed, true, true).await;
        assert_eq!(
            ops.as_array().unwrap().len(),
            1,
            "only the application mark changes"
        );
        assert_eq!(
            second["metadata"]["annotations"][MARK], "pay",
            "updated application mark"
        );
        assert_eq!(
            second["metadata"]["labels"][RECEIVER], "1",
            "receiver mark stays 1"
        );
        changed["metadata"]["annotations"][MARK] = json!("pay");
        assert_eq!(second, changed, "rest of pod stays identical");
    }

    #[tokio::test]
    async fn mtl_56_a_pod_that_gets_no_sidecar_loses_the_marks_of_the_user() {
        // Skipped, and the fallback while the seed is not loaded.
        for (seeded, reason) in [(true, "host-network"), (false, "unavailable")] {
            let mut object = pod();
            if seeded {
                object["spec"]["hostNetwork"] = json!(true);
            }
            let mut want = object.clone();
            want["metadata"]["annotations"] = json!({"mimic.platform.io/skipped": reason});
            let (_, patched) =
                marks_of("/inject/namespace", &with_marks(object), true, seeded).await;
            assert_eq!(patched, want, "{reason}");
        }
    }

    #[tokio::test]
    async fn mtl_56_ha_03_the_fallback_keeps_its_reason_and_the_mark_of_a_pod_without_annotations()
    {
        // Two operations that each add the whole map would lose the reason.
        let mut object = pod();
        object["spec"]["initContainers"] = json!([{"name": "mimic-sidecar", "env": [
            {"name": "MIMIC_MESH", "value": "on"}, {"name": "MIMIC_MESH_TLS", "value": "off"},
        ]}]);
        let cache = WorkloadCache::new();
        let (ops, _) = marks_with(cache, "/inject/workload", &object, true, true).await;
        assert_eq!(
            ops,
            json!([
                {
                    "op": "add",
                    "path": "/metadata/annotations",
                    "value": {
                        "mimic.platform.io/mesh-application": "shop",
                        "mimic.platform.io/skipped": "unavailable",
                    },
                },
                {
                    "op": "add",
                    "path": "/metadata/labels/mimic.platform.io~1mesh-tls",
                    "value": "1",
                },
            ]),
            "fallback adds both annotations and receiver mark"
        );
    }

    #[tokio::test]
    async fn mtl_56_a_second_call_keeps_mesh_skipped_and_the_mark_in_agreement() {
        let path = "/inject/namespace";
        let (_, valid) = marks_of(path, &pod(), true, true).await;
        // Another webhook writes a wrong label, then a right one.
        let mut changed = valid.clone();
        changed["metadata"]["labels"]["mimic.platform.io/application"] = json!("Pay");
        let (_, wrong) = marks_of(path, &changed, true, true).await;
        assert_eq!(
            wrong["metadata"]["annotations"][SKIPPED], "invalid-application",
            "invalid label sets mesh-skipped"
        );
        assert_eq!(
            wrong["metadata"]["annotations"].get(MARK),
            None,
            "invalid label removes application mark"
        );
        assert_eq!(
            wrong["metadata"]["labels"].get(RECEIVER),
            None,
            "invalid label removes receiver mark"
        );
        assert_eq!(
            marks_of(path, &wrong, true, true).await.0,
            json!([]),
            "second call on invalid label is empty"
        );
        let mut changed = wrong.clone();
        changed["metadata"]["labels"]["mimic.platform.io/application"] = json!("pay");
        let (_, right) = marks_of(path, &changed, true, true).await;
        assert_eq!(
            right["metadata"]["annotations"][MARK], "pay",
            "valid label restores application mark"
        );
        assert_eq!(
            right["metadata"]["labels"][RECEIVER], "1",
            "valid label restores receiver mark"
        );
        assert_eq!(
            right["metadata"]["annotations"].get(SKIPPED),
            None,
            "valid label removes mesh-skipped"
        );
    }

    #[tokio::test]
    async fn mtl_35_webhook_sets_receiver_mark_env_readiness_probe_and_plain_probes() {
        let mut object = pod();
        object["spec"]["containers"][0]["readinessProbe"] = json!({
            "tcpSocket": {"port": "missing"}
        });
        object["spec"]["containers"][0]["lifecycle"] = json!({
            "postStart": {"httpGet": {"port": 8080, "path": "/ok"}}
        });
        let (_, patched) = marks_of("/inject/namespace", &object, true, true).await;
        assert_eq!(
            patched["metadata"]["annotations"][MARK], "shop",
            "application mark present"
        );
        assert_eq!(
            patched["metadata"]["labels"][RECEIVER], "1",
            "receiver mark present"
        );
        assert_eq!(
            patched["metadata"]["annotations"]["mimic.platform.io/plain-probes"],
            "app/postStart,app/readiness",
            "plain-probes lists unresolved probe and hook"
        );
        let sidecar = &patched["spec"]["initContainers"][1];
        assert!(
            sidecar["env"]
                .as_array()
                .unwrap()
                .contains(&json!({"name": "MIMIC_MESH_TLS", "value": "permissive"})),
            "the start value is the mode of the controller"
        );
        assert_eq!(
            sidecar["readinessProbe"],
            json!({
                "httpGet": {"path": "/readyz/mesh", "port": 15100},
                "periodSeconds": 2,
            }),
            "sidecar gets /readyz/mesh readinessProbe"
        );
    }

    #[tokio::test]
    async fn mtl_56_a_pod_that_is_not_selected_keeps_no_false_mark() {
        // No MimicWorkload names the Deployment. The policy would refuse the pod with its marks.
        let path = "/inject/workload";
        assert_eq!(marks_of(path, &pod(), true, true).await.0, json!([]));
        let mut want = pod();
        want["metadata"]["annotations"] = json!({});
        assert_eq!(marks_of(path, &with_marks(pod()), true, true).await.1, want);
        for (map, key) in [("annotations", MARK), ("labels", RECEIVER)] {
            let mut one = pod();
            one["metadata"][map][key] = json!("1");
            let (_, patched) = marks_of(path, &one, true, true).await;
            assert_eq!(patched["metadata"][map].get(key), None, "{key}");
        }
        // A copy that kept its sidecar gets both marks of its own application.
        let mut copy = with_marks(pod());
        copy["spec"]["initContainers"] = json!([{"name": "mimic-sidecar", "env": [
            {"name": "MIMIC_MESH", "value": "on"}, {"name": "MIMIC_MESH_TLS", "value": "off"},
        ]}]);
        let (_, patched) = marks_of(path, &copy, true, true).await;
        assert_eq!(
            patched["metadata"]["annotations"][MARK], "shop",
            "copy gets its application mark"
        );
        assert_eq!(
            patched["metadata"]["labels"][RECEIVER], "1",
            "copy keeps receiver mark 1"
        );
        // A copy with a sidecar that cannot read mesh connections has the application mark only.
        copy["spec"]["initContainers"] = json!([{"name": "mimic-sidecar"}]);
        let (_, patched) = marks_of(path, &copy, true, true).await;
        assert_eq!(patched["metadata"]["annotations"][MARK], "shop");
        assert_eq!(patched["metadata"]["labels"].get(RECEIVER), None);
        // Without a mark, the webhook does not write one: the pod is out of scope.
        let mut unmarked = pod();
        unmarked["spec"]["initContainers"] = json!([{"name": "mimic-sidecar"}]);
        assert_eq!(marks_of(path, &unmarked, true, true).await.0, json!([]));
    }

    #[tokio::test]
    async fn mtl_56_the_webhook_leaves_the_marks_of_a_disabled_pod() {
        let mut disabled = with_marks(pod());
        disabled["metadata"]["labels"]["mimic.platform.io/inject"] = json!("disabled");
        for path in ["/inject/namespace", "/inject/workload"] {
            let (ops, _) = marks_of(path, &disabled, true, true).await;
            assert_eq!(ops, json!([]), "{path}");
        }
    }

    #[tokio::test]
    async fn mtl_56_ha_04_a_disabled_pod_gets_no_patch_before_the_sync_of_the_cache() {
        let mut disabled = with_marks(pod());
        disabled["metadata"]["labels"]["mimic.platform.io/inject"] = json!("disabled");
        let (router, metrics) = setup(false, &[]);
        let body = review("d", "shop", &disabled);
        let out = admit(&router, "/inject/workload", body).await;
        assert_eq!(
            out["response"],
            json!({"uid": "d", "allowed": true}),
            "the label decides, the cache is not necessary"
        );
        let text = metrics.encode();
        let skipped = r#"{result="skipped",reason="pod-disabled"} 1"#;
        assert!(text.contains(skipped));
        assert!(!text.contains(r#"result="fallback""#));
    }

    #[tokio::test]
    async fn mtl_56_with_the_mesh_off_the_webhook_changes_no_mark() {
        let mut host = with_marks(pod());
        host["spec"]["hostNetwork"] = json!(true);
        let mut injected = with_marks(pod());
        injected["spec"]["initContainers"] = json!([{"name": "mimic-sidecar"}]);
        for (case, object, seeded) in [
            ("injected now", with_marks(pod()), true),
            ("skipped", host, true),
            ("already injected", injected, true),
            ("fallback", with_marks(pod()), false),
            ("not selected", with_marks(pod()), true),
        ] {
            let path = match case {
                "not selected" => "/inject/workload",
                _ => "/inject/namespace",
            };
            let (_, patched) = marks_of(path, &object, false, seeded).await;
            assert_eq!(patched["metadata"]["annotations"][MARK], "pay", "{case}");
            assert_eq!(patched["metadata"]["labels"][RECEIVER], "1", "{case}");
        }
    }
}
