//! UAZ-04 & UAZ-05: per-namespace explorer authz, gated versioned mutation API boundary,
//! GitOps proposal, revision/expiry checks, redacted audit logging, and minimal RBAC (spec §7.5, #1003).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, Response};
use http_body_util::BodyExt;
use mimic_core::ui::authz::AuthzPolicy;
use mimic_runtime::config::Env;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{push_of, store, unique, valkey_url};
use crate::resources::{Resource, ResourceCache};
use crate::ui::UiMetrics;
use crate::ui::mutations::AuthzConfig;

const POLICY_JSON: &str = r#"[
    {"subject":"viewer","role":"read_only","token":"tok-ro-shop","namespaces":["shop"]},
    {"subject":"graf","role":"grafana","token":"tok-graf-shop","namespaces":["shop"]},
    {"subject":"op","role":"operator","token":"tok-op-shop","namespaces":["shop"]}
]"#;

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn mk_workload(namespace: &str, name: &str, generation: i64, argo: bool) -> Resource {
    let mut annotations = serde_json::Map::new();
    if argo {
        annotations.insert(
            "argocd.argoproj.io/instance".to_string(),
            Value::String("shop-gitops".to_string()),
        );
    }
    Resource {
        kind: "MimicWorkload".to_string(),
        namespace: namespace.to_string(),
        name: name.to_string(),
        deployment: name.to_string(),
        metadata: json!({
            "creationTimestamp": "2026-12-28T00:00:00Z",
            "generation": generation,
            "labels": {},
            "annotations": annotations,
        }),
        spec: json!({ "deployment": name, "mode": "discovery" }),
        conditions: Vec::new(),
        phase: None,
        status: None,
    }
}

async fn call_app(
    app: &axum::Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (u16, axum::http::HeaderMap, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8080");
    if let Some(tok) = token {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    let req_body = match body {
        Some(v) => {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&v).expect("json body"))
        }
        None => Body::empty(),
    };
    let mut req = builder.body(req_body).expect("request");
    req.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:42000"
            .parse::<std::net::SocketAddr>()
            .expect("addr"),
    ));
    let resp: Response<Body> = app.clone().oneshot(req).await.expect("response");
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[tokio::test]
async fn uaz_04_policy_enforces_per_namespace_reads_filters_lists_and_denies_readonly_writes() {
    let store = store(&valkey_url());
    let shop_dep = unique("front");
    let bill_dep = unique("ledger");
    store
        .push("shop", &shop_dep, push_of("p1", 1, &[("/items", 200)]))
        .await
        .expect("push shop");
    store
        .push("billing", &bill_dep, push_of("p2", 1, &[("/charge", 200)]))
        .await
        .expect("push billing");

    let resources = ResourceCache::new();
    resources.apply(mk_workload("shop", &shop_dep, 1, false));
    resources.apply(mk_workload("billing", &bill_dep, 1, false));

    let policy = Arc::new(AuthzPolicy::from_json(POLICY_JSON).expect("policy"));
    let authz_cfg = Arc::new(AuthzConfig {
        policy: Some(policy),
        mutation_enabled: false,
        max_duration_secs: 3600,
    });
    let app = crate::ui::router_with(store.clone(), UiMetrics::default(), resources.clone())
        .layer(axum::Extension(authz_cfg));

    // Unauthenticated /v1/* is rejected.
    let (status, _, _) = call_app(&app, Method::GET, "/v1/workloads", None, None).await;
    assert_eq!(status, 401);

    // Direct cross-namespace reads are denied; allowed namespace reads succeed.
    for tok in ["tok-ro-shop", "tok-graf-shop"] {
        let (status, _, _) = call_app(
            &app,
            Method::GET,
            &format!("/v1/workloads/shop/{shop_dep}"),
            Some(tok),
            None,
        )
        .await;
        assert_eq!(status, 200, "allowed read failed for {tok}");

        let (status, _, body) = call_app(
            &app,
            Method::GET,
            &format!("/v1/workloads/billing/{bill_dep}"),
            Some(tok),
            None,
        )
        .await;
        assert_eq!(status, 403, "cross-ns read must be denied for {tok}");
        assert!(body.contains("forbidden_namespace"));
        let missing = format!("/v1/workloads/billing/{bill_dep}/missing");
        let (status, _, _) = call_app(&app, Method::GET, &missing, Some(tok), None).await;
        assert_eq!(status, 403, "the missing calls must be denied for {tok}");

        // List / resources / map strictly filter out billing.
        let (status, _, body) = call_app(&app, Method::GET, "/v1/workloads", Some(tok), None).await;
        assert_eq!(status, 200);
        assert!(body.contains(&shop_dep));
        assert!(!body.contains(&bill_dep));

        let (status, _, body) = call_app(&app, Method::GET, "/v1/resources", Some(tok), None).await;
        assert_eq!(status, 200);
        assert!(body.contains(&shop_dep));
        assert!(!body.contains(&bill_dep));

        let (status, _, body) = call_app(&app, Method::GET, "/v1/map", Some(tok), None).await;
        assert_eq!(status, 200);
        assert!(body.contains(&shop_dep));
        assert!(!body.contains(&bill_dep));

        // Read-only / Grafana identities cannot mutate assets or invoke mutation API.
        for (method, path) in [
            (
                Method::POST,
                format!("/v1/workloads/shop/{shop_dep}/assets"),
            ),
            (
                Method::PUT,
                format!("/v1/workloads/shop/{shop_dep}/assets/{DIGEST}"),
            ),
            (
                Method::POST,
                format!("/v1/mutations/v1/workloads/shop/{shop_dep}/delegations"),
            ),
        ] {
            let (status, headers, body) =
                call_app(&app, method, &path, Some(tok), Some(json!({}))).await;
            assert_eq!(status, 403, "write must be denied on {path} for {tok}");
            assert!(
                body.contains("read_only_identity"),
                "expected read_only_identity refusal"
            );
            assert!(
                headers.get("x-mimic-change-id").is_some(),
                "missing x-mimic-change-id on {path}"
            );
        }
    }

    // Without MIMIC_UI_AUTHZ_POLICY, default loopback explorer behavior stays unchanged.
    let unauth_app = crate::ui::router_with(store, UiMetrics::default(), resources);
    let (status, _, body) = call_app(&unauth_app, Method::GET, "/v1/workloads", None, None).await;
    assert_eq!(status, 200);
    assert!(body.contains(&shop_dep));
    assert!(body.contains(&bill_dep));
}

#[tokio::test]
async fn exp_27_map_namespace_filter_denies_unauthorized_namespace() {
    let store = store(&valkey_url());
    let policy = Arc::new(AuthzPolicy::from_json(POLICY_JSON).expect("policy"));
    let authz_cfg = Arc::new(AuthzConfig {
        policy: Some(policy),
        mutation_enabled: false,
        max_duration_secs: 3600,
    });
    let app = crate::ui::router_with(store, UiMetrics::default(), ResourceCache::new())
        .layer(axum::Extension(authz_cfg));
    let (status, _, _) = call_app(
        &app,
        Method::GET,
        "/v1/map?namespace=billing",
        Some("tok-ro-shop"),
        None,
    )
    .await;
    assert_eq!(
        status, 403,
        "unauthorized ?namespace= on /v1/map must return 403"
    );
}

#[tokio::test]
async fn uaz_05_mutation_api_enforces_gate_gitops_revision_expiry_audit_and_minimal_rbac() {
    // Config guardrails: fail-closed when MIMIC_MUTATION_API=true without policy, and bounds checks.
    let env_of = |k: &str, v: &str| Env::from_pairs([(k.to_string(), v.to_string())]);
    assert!(AuthzConfig::from_env(&env_of("MIMIC_MUTATION_API", "true")).is_err());
    assert!(AuthzConfig::from_env(&env_of("MIMIC_MUTATION_MAX_DURATION", "0")).is_err());
    assert!(AuthzConfig::from_env(&env_of("MIMIC_MUTATION_MAX_DURATION", "86401")).is_err());

    let store = store(&valkey_url());
    let resources = ResourceCache::new();
    let unmanaged = unique("unmanaged");
    let managed = unique("gitops");
    resources.apply(mk_workload("shop", &unmanaged, 4, false));
    resources.apply(mk_workload("shop", &managed, 7, true));

    let policy = Arc::new(AuthzPolicy::from_json(POLICY_JSON).expect("policy"));

    // Disabled by default -> 403 mutation_disabled with change_id header.
    let disabled_app =
        crate::ui::router_with(store.clone(), UiMetrics::default(), resources.clone()).layer(
            axum::Extension(Arc::new(AuthzConfig {
                policy: Some(policy.clone()),
                mutation_enabled: false,
                max_duration_secs: 3600,
            })),
        );
    let (status, headers, body) = call_app(
        &disabled_app,
        Method::POST,
        &format!("/v1/mutations/v1/workloads/shop/{unmanaged}/delegations"),
        Some("tok-op-shop"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 403);
    assert!(body.contains("mutation_disabled"));
    assert!(headers.get("x-mimic-change-id").is_some());

    // Wrong HTTP method -> 405 Allow: POST.
    let (status, headers, _) = call_app(
        &disabled_app,
        Method::GET,
        &format!("/v1/mutations/v1/workloads/shop/{unmanaged}/delegations"),
        Some("tok-op-shop"),
        None,
    )
    .await;
    assert_eq!(status, 405);
    assert_eq!(
        headers.get("allow").and_then(|v| v.to_str().ok()),
        Some("POST")
    );

    // Enabled mutation API checks.
    let enabled_app = crate::ui::router_with(store, UiMetrics::default(), resources).layer(
        axum::Extension(Arc::new(AuthzConfig {
            policy: Some(policy),
            mutation_enabled: true,
            max_duration_secs: 600,
        })),
    );
    let url = format!("/v1/mutations/v1/workloads/shop/{unmanaged}/delegations");

    // Missing bearer token -> 401.
    let (status, _, body) = call_app(&enabled_app, Method::POST, &url, None, Some(json!({}))).await;
    assert_eq!(status, 401);
    assert!(body.contains("unauthorized"));

    // Cross-namespace nonexistent workload -> 403 forbidden_namespace (no existence oracle).
    let (status, _, body) = call_app(
        &enabled_app,
        Method::POST,
        "/v1/mutations/v1/workloads/billing/ghost/delegations",
        Some("tok-op-shop"),
        Some(json!({
            "action": "capture_window",
            "duration_seconds": 60,
            "expected_generation": 1,
            "change_id": "chg-cross-ns"
        })),
    )
    .await;
    assert_eq!(status, 403);
    assert!(body.contains("forbidden_namespace"));

    // GitOps-managed workload -> 409 gitops_managed with deterministic YAML proposal and change ID.
    let sample_reason = format!(
        "Bearer tok-op-shop {}=canary-key-000",
        concat!("api_", "key")
    );
    let (status, headers, body) = call_app(
        &enabled_app,
        Method::POST,
        &format!("/v1/mutations/v1/workloads/shop/{managed}/delegations"),
        Some("tok-op-shop"),
        Some(json!({
            "action": "mode_override",
            "mode": "discovery",
            "duration_seconds": 300,
            "expected_generation": 7,
            "change_id": "chg-gitops-1",
            "reason": sample_reason
        })),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(
        headers
            .get("x-mimic-change-id")
            .and_then(|v| v.to_str().ok()),
        Some("chg-gitops-1")
    );
    let json_body: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(json_body["error"], "gitops_managed");
    assert_eq!(json_body["change_id"], "chg-gitops-1");
    assert!(
        json_body["proposal"].as_str().is_some_and(
            |p| p.contains("mimic.platform.io/change-id") && p.contains("chg-gitops-1")
        )
    );
    assert!(!body.contains("tok-op-shop"));
    assert!(!body.contains("canary-key-000"));

    // Stale generation -> 409 stale_revision.
    let (status, _, body) = call_app(
        &enabled_app,
        Method::POST,
        &url,
        Some("tok-op-shop"),
        Some(json!({
            "action": "capture_window",
            "duration_seconds": 60,
            "expected_generation": 3
        })),
    )
    .await;
    assert_eq!(status, 409);
    assert!(body.contains("stale_revision"));

    // Expired delegation -> 410 delegation_expired.
    let (status, _, body) = call_app(
        &enabled_app,
        Method::POST,
        &url,
        Some("tok-op-shop"),
        Some(json!({
            "action": "capture_window",
            "duration_seconds": 60,
            "expires_at_ms": now_ms().saturating_sub(1_000),
            "expected_generation": 4
        })),
    )
    .await;
    assert_eq!(status, 410);
    assert!(body.contains("delegation_expired"));

    // Duration exceeding configured max (600s) -> 400 invalid_duration.
    let (status, _, body) = call_app(
        &enabled_app,
        Method::POST,
        &url,
        Some("tok-op-shop"),
        Some(json!({
            "action": "capture_window",
            "duration_seconds": 601,
            "expected_generation": 4
        })),
    )
    .await;
    assert_eq!(status, 400);
    assert!(body.contains("invalid_duration"));

    // Valid unmanaged proposal -> 200 proposed with expires_at, change_id, and proposal YAML.
    let (status, headers, body) = call_app(
        &enabled_app,
        Method::POST,
        &url,
        Some("tok-op-shop"),
        Some(json!({
            "action": "capture_window",
            "duration_seconds": 120,
            "expected_generation": 4,
            "change_id": "chg-ok-1"
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers
            .get("x-mimic-change-id")
            .and_then(|v| v.to_str().ok()),
        Some("chg-ok-1")
    );
    let ok: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(ok["status"], "proposed");
    assert_eq!(ok["change_id"], "chg-ok-1");
    assert!(ok["expires_at"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(
        ok["proposal"]
            .as_str()
            .is_some_and(|s| s.contains("chg-ok-1"))
    );

    // Controller ClusterRole retains no write verb on mimicworkloads.
    let rbac_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../deploy/helm/mimic/templates/rbac.yaml");
    let rbac = std::fs::read_to_string(rbac_path).expect("read rbac.yaml");
    let block = rbac
        .split("resources: [mimicworkloads]")
        .nth(1)
        .expect("mimicworkloads rule");
    let verbs_line = block
        .lines()
        .find(|line| line.trim_start().starts_with("verbs:"))
        .expect("verbs line");
    assert_eq!(verbs_line.trim(), "verbs: [get, list, watch]");
}

#[tokio::test]
async fn mck_23_otlp_preflight_endpoint_checks_authz_validation_and_strict_isolation() {
    let store = store(&valkey_url());
    let shop_dep = unique("otlp");
    let resources = ResourceCache::new();
    let mut wl = mk_workload("shop", &shop_dep, 1, false);
    wl.spec = json!({
        "deployment": shop_dep,
        "mode": "mock",
        "mock": {
            "passthrough": ["10.96.0.42", "otel.obs.svc"]
        }
    });
    resources.apply(wl);

    let policy = Arc::new(AuthzPolicy::from_json(POLICY_JSON).expect("policy"));
    let authz_cfg = Arc::new(AuthzConfig {
        policy: Some(policy),
        mutation_enabled: false,
        max_duration_secs: 3600,
    });
    let app = crate::ui::router_with(store, UiMetrics::default(), resources)
        .layer(axum::Extension(authz_cfg));

    // Unauthorized namespace -> 403.
    let (status, _, _) = call_app(
        &app,
        Method::GET,
        &format!("/v1/workloads/billing/{shop_dep}/otlp-preflight?protocol=grpc&ip=10.96.0.42"),
        Some("tok-ro-shop"),
        None,
    )
    .await;
    assert_eq!(status, 403, "unauthorized namespace must be denied");

    // Invalid protocol or ip -> 400.
    let (status, _, _) = call_app(
        &app,
        Method::GET,
        &format!("/v1/workloads/shop/{shop_dep}/otlp-preflight?protocol=ftp&ip=10.96.0.42"),
        Some("tok-ro-shop"),
        None,
    )
    .await;
    assert_eq!(status, 400, "invalid protocol must return 400");

    let (status, _, _) = call_app(
        &app,
        Method::GET,
        &format!("/v1/workloads/shop/{shop_dep}/otlp-preflight?protocol=grpc&ip=not-an-ip"),
        Some("tok-ro-shop"),
        None,
    )
    .await;
    assert_eq!(status, 400, "invalid ip must return 400");

    // Cleartext gRPC matching ClusterIP -> 200 allowed.
    let (status, _, body) = call_app(
        &app,
        Method::GET,
        &format!("/v1/workloads/shop/{shop_dep}/otlp-preflight?protocol=grpc&ip=10.96.0.42"),
        Some("tok-ro-shop"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let ok: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(ok["status"], "allowed");
    assert_eq!(ok["matched_entry"], "10.96.0.42");

    // Strict isolation missing allowedPassthrough entry -> 200 blocked_by_strict_isolation.
    let (status, _, body) = call_app(
        &app,
        Method::GET,
        &format!(
            "/v1/workloads/shop/{shop_dep}/otlp-preflight?protocol=http&host=otel.obs.svc&strict=true"
        ),
        Some("tok-ro-shop"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let blocked: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(blocked["status"], "blocked_by_strict_isolation");
    assert_eq!(blocked["required_entry"], "otel.obs.svc");
}

#[tokio::test]
async fn gw_157_gateway_routes_endpoint_reports_distinct_reasons_authz_and_traffic() {
    use crate::mesh::{Event, Hub, MeshConfig, MeshMetrics};
    use mimic_core::mesh::input::{
        BackendRef, GATEWAY_GROUP, ParentGateway, ParentListener, ParentRef, Route, RouteMatch,
        RouteNamespaces, RouteRule, Service, ServicePort, TargetPort,
    };

    let store = store(&valkey_url());
    let dep = unique("orders");
    store
        .push("shop", &dep, push_of("p1", 1, &[("/items", 200)]))
        .await
        .expect("push shop");

    let cfg = MeshConfig {
        enabled: true,
        ..MeshConfig::default()
    };
    let hub = Hub::new(cfg, MeshMetrics::default());
    hub.set_gateways(vec![ParentGateway {
        namespace: "edge".to_string(),
        name: "public".to_string(),
        uid: "gw-1".to_string(),
        generation: 1,
        accepted: true,
        listeners: vec![ParentListener {
            name: "http".to_string(),
            port: 80,
            hostname: Some("api.example.com".to_string()),
            namespaces: RouteNamespaces::All,
            http_route: true,
            certificates: vec![],
        }],
    }]);
    hub.feed_services(Event::Init);
    hub.feed_services(Event::InitApply(
        ("shop".to_string(), dep.clone()),
        Service {
            namespace: "shop".to_string(),
            name: dep.clone(),
            cluster_ips: vec![],
            ports: vec![ServicePort {
                port: 8080,
                name: None,
                target_port: TargetPort::Number(8080),
                app_protocol: None,
            }],
        },
    ));
    hub.feed_services(Event::InitDone);
    hub.feed_routes(Event::Init);
    hub.feed_routes(Event::InitApply(
        ("shop".to_string(), "shop-route".to_string()),
        Route {
            namespace: "shop".to_string(),
            name: "shop-route".to_string(),
            uid: "r-1".to_string(),
            generation: 1,
            created: 1,
            parents: vec![
                ParentRef {
                    group: GATEWAY_GROUP.to_string(),
                    kind: "Gateway".to_string(),
                    namespace: Some("edge".to_string()),
                    name: "public".to_string(),
                    section_name: Some("http".to_string()),
                    port: None,
                },
                ParentRef {
                    group: String::new(),
                    kind: "Service".to_string(),
                    namespace: Some("shop".to_string()),
                    name: dep.clone(),
                    section_name: None,
                    port: Some(8080),
                },
            ],
            hostnames: vec!["api.example.com".to_string()],
            rules: vec![RouteRule {
                name: None,
                matches: vec![RouteMatch::default()],
                backend_refs: vec![BackendRef {
                    group: String::new(),
                    kind: "Service".to_string(),
                    namespace: None,
                    name: dep.clone(),
                    port: Some(8080),
                    weight: Some(1),
                    has_filters: false,
                }],
                filters: vec![],
                request_timeout: None,
                backend_request_timeout: None,
                has_retry: false,
            }],
            unknown_fields: vec![],
            oversize: false,
        },
    ));
    hub.feed_routes(Event::InitApply(
        ("billing".to_string(), "secret-route".to_string()),
        Route {
            namespace: "billing".to_string(),
            name: "secret-route".to_string(),
            uid: "r-2".to_string(),
            generation: 1,
            created: 2,
            parents: vec![ParentRef {
                group: GATEWAY_GROUP.to_string(),
                kind: "Gateway".to_string(),
                namespace: Some("edge".to_string()),
                name: "public".to_string(),
                section_name: Some("http".to_string()),
                port: None,
            }],
            hostnames: vec!["billing.example.com".to_string()],
            rules: vec![],
            unknown_fields: vec![],
            oversize: false,
        },
    ));
    hub.feed_routes(Event::InitDone);
    hub.publish_now();

    let policy = Arc::new(AuthzPolicy::from_json(POLICY_JSON).expect("policy"));
    let authz_cfg = Arc::new(AuthzConfig {
        policy: Some(policy),
        mutation_enabled: false,
        max_duration_secs: 3600,
    });
    let app = crate::ui::router_full(
        store,
        UiMetrics::default(),
        ResourceCache::new(),
        Some(hub),
        4 * 1024 * 1024,
        None,
    )
    .layer(axum::Extension(authz_cfg));

    // Invalid namespace -> 400.
    let (status, _, _) = call_app(
        &app,
        Method::GET,
        "/v1/gateway/routes?namespace=BAD_NS",
        Some("tok-ro-shop"),
        None,
    )
    .await;
    assert_eq!(status, 400, "invalid namespace must return 400");

    // Unauthorized namespace -> 403.
    let (status, _, _) = call_app(
        &app,
        Method::GET,
        "/v1/gateway/routes?namespace=billing",
        Some("tok-ro-shop"),
        None,
    )
    .await;
    assert_eq!(status, 403, "unauthorized namespace must return 403");

    // Filtered list returns only authorized namespace, separating Gateway and GAMMA mesh parents.
    let (status, _, body) = call_app(
        &app,
        Method::GET,
        "/v1/gateway/routes",
        Some("tok-ro-shop"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let json: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(json["gateway_enabled"], true);
    assert_eq!(json["traffic_available"], true);
    let gw_routes = json["gateway_routes"].as_array().expect("gateway_routes");
    assert_eq!(gw_routes.len(), 1, "billing route must be filtered out");
    assert_eq!(gw_routes[0]["route_name"], "shop-route");
    assert_eq!(gw_routes[0]["programmed"]["status"], true);
    assert_eq!(gw_routes[0]["programmed"]["reason"], "Programmed");
    assert_eq!(gw_routes[0]["backends"][0]["status"], "resolved");
    assert_eq!(
        gw_routes[0]["backends"][0]["traffic"]["observed_requests"],
        1
    );
    let gamma = json["gamma_mesh_routes"]
        .as_array()
        .expect("gamma_mesh_routes");
    assert_eq!(gamma.len(), 1);
    assert_eq!(gamma[0]["service_name"], dep);
}
