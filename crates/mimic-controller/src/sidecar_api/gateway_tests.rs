//! GW-49: `GET /v1/gateways/{gateway}/view?format=1` endpoint tests.

use std::io::Read;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, Method, Request};
use http_body_util::BodyExt;
use mimic_core::gateway::objects;
use mimic_core::gateway::view::GatewayView;
use mimic_core::mesh::input::{
    BackendRef, GATEWAY_GROUP, ParentGateway, ParentListener, ParentRef, Route, RouteNamespaces,
    RouteRule,
};
use mimic_runtime::metrics::Metrics;
use serde_json::Value;
use tower::ServiceExt;

use super::tests::{Reviews, api_server};
use super::*;
use crate::mesh::tests::*;
use crate::mesh::{Event, Hub, MeshConfig, MeshMetrics};
use crate::store::{StoreConfig, StoreMetrics};
use crate::tls_ca::{Seed, SeedSlot};

struct Setup {
    router: Router,
    hub: Arc<Hub>,
    reviews: Reviews,
    metrics: MeshMetrics,
}

struct Resp {
    status: u16,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Resp {
    fn body_str(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    fn etag(&self) -> String {
        self.headers["etag"].to_str().unwrap().to_string()
    }
}

fn gw_config(watch_timeout_ms: u64, max_watches: usize, min_view_interval_ms: u64) -> MeshConfig {
    MeshConfig {
        watch_timeout: Duration::from_millis(watch_timeout_ms),
        debounce: Duration::from_millis(50),
        min_view_interval: Duration::from_millis(min_view_interval_ms),
        max_watches,
        ..MeshConfig::default()
    }
}

fn parent_gw(ns: &str, name: &str, accepted: bool, hostname: Option<&str>) -> ParentGateway {
    ParentGateway {
        namespace: ns.into(),
        name: name.into(),
        uid: format!("uid-{name}"),
        generation: 1,
        accepted,
        listeners: if accepted {
            vec![ParentListener {
                name: "http".into(),
                port: 80,
                hostname: hostname.map(Into::into),
                namespaces: RouteNamespaces::Same,
                http_route: true,
                certificates: vec![],
            }]
        } else {
            vec![]
        },
    }
}

fn build_setup(mesh: Option<MeshConfig>, gateway_enabled: bool, rate: u32, feed: bool) -> Setup {
    let (client, reviews) = api_server();
    let mut metrics = Metrics::new("controller", "test");
    let api_metrics = ApiMetrics::register(metrics.registry_mut());
    let mesh_metrics = MeshMetrics::default();
    let hub = mesh.map(|c| Hub::new(c, mesh_metrics.clone()));
    let workloads = Arc::new(WorkloadCache::synced_with(&[("shop", "w", "cart")]));
    let seed = SeedSlot::new();
    seed.set(Seed::generate(SystemTime::now()));
    let api = Arc::new(SidecarApi {
        seed: Arc::new(seed),
        listener: Listener::Pod(Arc::new(KubeReviewer::new(Arc::new(OnceCell::new_with(
            Some(client),
        ))))),
        metrics: api_metrics.clone(),
        limiter: ReviewLimiter::default(),
        rate: RateLimiter::new(rate),
        reviews: ReviewCache::default(),
        budget: BodyBudget::new(1 << 30),
        store: Store::new(
            redis::Client::open("redis://127.0.0.1:1").expect("a valid URL"),
            StoreConfig {
                ttl: Duration::from_secs(86_400),
                limits: mimic_core::discovery::report::Limits {
                    max_literals: 32,
                    max_endpoints: 256,
                    max_authorities: 64,
                    sample_budget: 1 << 20,
                },
                max_deployments: 50,
                max_assets: 8,
            },
            StoreMetrics::register(metrics.registry_mut()),
        ),
        workloads,
        max_report: 1 << 20,
        max_push_endpoints: 256,
        max_egress: 4 << 20,
        egress: egress::Cache::new(32 << 20, &api_metrics),
        egress_logged: egress::Logged::default(),
        load: None,
        mesh: hub.clone(),
        gateway_enabled,
        certificates: None,
    });
    if let Some(hub) = hub.as_ref().filter(|_| feed) {
        synced(hub);
        put_service(hub, svc("shop", "api", "10.96.0.1"));
        put_slice(hub, slice("shop", "api", "api-a", &["10.244.0.1"]));
        put_service(hub, svc("shop", "cart", "10.96.0.2"));
        put_slice(hub, slice("shop", "cart", "cart-a", &["10.244.0.2"]));
        hub.set_gateways(vec![
            parent_gw("shop", "web", true, Some("app.example")),
            parent_gw("shop", "bad", false, None),
            parent_gw("shop", "web.prod.example", true, None),
        ]);
        hub.publish_now();
    }
    Setup {
        router: router(api),
        hub: hub.unwrap_or_else(|| Hub::new(MeshConfig::default(), mesh_metrics.clone())),
        reviews,
        metrics: mesh_metrics,
    }
}

fn setup() -> Setup {
    build_setup(Some(gw_config(400, 100, 0)), true, 10_000, true)
}

fn gw_bearer(ns: &str, gw_name: &str) -> String {
    let dep = objects::name(gw_name);
    format!("ns|{ns}|{dep}-7d9f8b6c4d-x2k9p|t")
}

async fn send_req(
    router: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    headers: &[(&str, &str)],
) -> Resp {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(auth_val) = bearer {
        request = request.header("authorization", format!("Bearer {auth_val}"));
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(Peer("10.1.1.1".parse().unwrap()));
    let response = router.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    Resp {
        status: parts.status.as_u16(),
        headers: parts.headers,
        bytes: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

fn route_for(ns: &str, name: &str, gw_name: &str, backend: &str) -> Route {
    Route {
        namespace: ns.into(),
        name: name.into(),
        uid: format!("uid-{name}"),
        generation: 1,
        created: 100,
        parents: vec![ParentRef {
            group: GATEWAY_GROUP.into(),
            kind: "Gateway".into(),
            namespace: None,
            name: gw_name.into(),
            section_name: None,
            port: None,
        }],
        hostnames: vec![],
        rules: vec![RouteRule {
            backend_refs: vec![BackendRef {
                group: String::new(),
                kind: "Service".into(),
                namespace: None,
                name: backend.into(),
                port: Some(80),
                weight: None,
                has_filters: false,
            }],
            ..RouteRule::default()
        }],
        unknown_fields: vec![],
        oversize: false,
    }
}

#[tokio::test]
async fn gw_49_disabled_returns_404_without_token_review() {
    let off = build_setup(Some(gw_config(400, 100, 0)), false, 10_000, true);
    let r = send_req(
        &off.router,
        Method::GET,
        "/v1/gateways/web/view?format=1",
        Some(&gw_bearer("shop", "web")),
        &[],
    )
    .await;
    assert_eq!(r.status, 404);
    assert!(off.reviews.lock().unwrap().is_empty());

    let no_mesh = build_setup(None, true, 10_000, false);
    let r2 = send_req(
        &no_mesh.router,
        Method::GET,
        "/v1/gateways/web/view?format=1",
        Some(&gw_bearer("shop", "web")),
        &[],
    )
    .await;
    assert_eq!(r2.status, 404);
    assert!(no_mesh.reviews.lock().unwrap().is_empty());
}

#[tokio::test]
async fn gw_49_method_not_allowed_returns_405_allow_get_and_bad_format_returns_400_before_auth() {
    let s = setup();
    let uri = "/v1/gateways/web/view?format=1";
    for method in [Method::POST, Method::HEAD, Method::PUT] {
        let r = send_req(&s.router, method.clone(), uri, None, &[]).await;
        assert_eq!(r.status, 405, "{method}");
        assert_eq!(r.headers["allow"], "GET");
    }
    for bad in [
        "/v1/gateways/web/view",
        "/v1/gateways/web/view?format=3",
        "/v1/gateways/web/view?format=abc",
    ] {
        let r = send_req(&s.router, Method::GET, bad, None, &[]).await;
        assert_eq!(r.status, 400, "{bad}");
    }
    assert!(
        s.reviews.lock().unwrap().is_empty(),
        "405 and 400 format checks must run before TokenReview"
    );

    // Invalid gateway name returns 400 after auth.
    let bad_name = send_req(
        &s.router,
        Method::GET,
        "/v1/gateways/Web/view?format=1",
        Some(&gw_bearer("shop", "web")),
        &[],
    )
    .await;
    assert_eq!(bad_name.status, 400);
}

#[tokio::test]
async fn gw_49_rate_limit_429_and_auth_401_missing_invalid_wrong_audience() {
    let limited = build_setup(Some(gw_config(400, 100, 0)), true, 1, true);
    let uri = "/v1/gateways/web/view?format=1";
    let ok_auth = gw_bearer("shop", "web");
    let mut statuses = Vec::new();
    for _ in 0..6 {
        statuses.push(
            send_req(&limited.router, Method::GET, uri, Some(&ok_auth), &[])
                .await
                .status,
        );
    }
    assert_eq!(statuses.iter().filter(|c| **c == 429).count(), 4);
    assert_eq!(limited.reviews.lock().unwrap().len(), 1);

    let s = setup();
    for bad_auth in [None, Some("nope"), Some("wrong-audience")] {
        let r = send_req(&s.router, Method::GET, uri, bad_auth, &[]).await;
        assert_eq!(r.status, 401);
    }
    let non_sa = send_req(&s.router, Method::GET, uri, Some("no-claim"), &[]).await;
    assert_eq!(non_sa.status, 403);
}

#[tokio::test]
async fn gw_49_wrong_pod_returns_403_before_gateway_lookup_no_existence_oracle() {
    let s = setup();
    let other_pod = "ns|shop|other-mimic-7d9f8b6c4d-x2k9p|t";
    // Both existing and nonexistent Gateways answer 403 for another Deployment's pod.
    assert_eq!(
        send_req(
            &s.router,
            Method::GET,
            "/v1/gateways/web/view?format=1",
            Some(other_pod),
            &[],
        )
        .await
        .status,
        403
    );
    assert_eq!(
        send_req(
            &s.router,
            Method::GET,
            "/v1/gateways/does-not-exist/view?format=1",
            Some(other_pod),
            &[],
        )
        .await
        .status,
        403
    );

    // Long dotted Gateway name uses hashed Deployment name `web-prod-example-f17b22d722-mimic`.
    let hashed_ok = gw_bearer("shop", "web.prod.example");
    let r = send_req(
        &s.router,
        Method::GET,
        "/v1/gateways/web.prod.example/view?format=1",
        Some(&hashed_ok),
        &[],
    )
    .await;
    assert_eq!(r.status, 200);
    // A pod of `web-mimic` must get 403 on `web.prod.example`.
    assert_eq!(
        send_req(
            &s.router,
            Method::GET,
            "/v1/gateways/web.prod.example/view?format=1",
            Some(&gw_bearer("shop", "web")),
            &[],
        )
        .await
        .status,
        403
    );
}

#[tokio::test]
async fn gw_49_cross_namespace_or_unaccepted_or_missing_gateway_returns_404() {
    let s = setup();
    // Same gateway name `web`, caller pod is in namespace `other` -> 404.
    assert_eq!(
        send_req(
            &s.router,
            Method::GET,
            "/v1/gateways/web/view?format=1",
            Some(&gw_bearer("other", "web")),
            &[],
        )
        .await
        .status,
        404
    );
    // Unaccepted Gateway `bad` in `shop` -> 404.
    assert_eq!(
        send_req(
            &s.router,
            Method::GET,
            "/v1/gateways/bad/view?format=1",
            Some(&gw_bearer("shop", "bad")),
            &[],
        )
        .await
        .status,
        404
    );
    // Missing Gateway `missing` -> 404.
    assert_eq!(
        send_req(
            &s.router,
            Method::GET,
            "/v1/gateways/missing/view?format=1",
            Some(&gw_bearer("shop", "missing")),
            &[],
        )
        .await
        .status,
        404
    );
}

#[tokio::test]
async fn gw_49_unsynced_watches_return_503_retry_after_1() {
    let unsynced = build_setup(Some(gw_config(400, 100, 0)), true, 10_000, false);
    let r = send_req(
        &unsynced.router,
        Method::GET,
        "/v1/gateways/web/view?format=1",
        Some(&gw_bearer("shop", "web")),
        &[],
    )
    .await;
    assert_eq!(r.status, 503);
    assert_eq!(r.headers["retry-after"], "1");
}

#[tokio::test]
async fn gw_49_long_poll_etag_304_change_wakeup_pacing_gzip_and_shared_watch_budget() {
    let s = build_setup(Some(gw_config(350, 2, 180)), true, 10_000, true);
    let uri = "/v1/gateways/web/view?format=1";
    let auth_gw = gw_bearer("shop", "web");

    let first = send_req(&s.router, Method::GET, uri, Some(&auth_gw), &[]).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.headers["content-type"], "application/json");
    assert_eq!(first.headers["cache-control"], "no-store");
    assert_eq!(first.headers["vary"], "Accept-Encoding");
    let view = GatewayView::from_json(&first.body_str()).expect("gateway view");
    assert_eq!(view.gateway, "shop/web");
    let etag1 = first.etag();

    // Gzip compression returns identical JSON and charges cache_bytes.
    let zipped = send_req(
        &s.router,
        Method::GET,
        uri,
        Some(&auth_gw),
        &[("accept-encoding", "gzip")],
    )
    .await;
    assert_eq!(zipped.status, 200);
    assert_eq!(zipped.headers["content-encoding"], "gzip");
    let mut decoder = flate2::read::GzDecoder::new(&zipped.bytes[..]);
    let mut unzipped = String::new();
    decoder.read_to_string(&mut unzipped).unwrap();
    assert_eq!(unzipped, first.body_str());

    // Holding current ETag shares the 2-watch cap across mesh and gateway endpoints.
    let r1 = s.router.clone();
    let tag_gw = etag1.clone();
    let auth_copy = auth_gw.clone();
    let hold_gw = tokio::spawn(async move {
        send_req(
            &r1,
            Method::GET,
            "/v1/gateways/web/view?format=1",
            Some(&auth_copy),
            &[("if-none-match", &tag_gw)],
        )
        .await
    });
    let mesh_first = send_req(
        &s.router,
        Method::GET,
        "/v1/workloads/cart/mesh?format=1",
        Some("ns|shop|cart-7d9f8b6c4d-x2k9p|t"),
        &[],
    )
    .await;
    assert_eq!(mesh_first.status, 200);
    let mesh_tag = mesh_first.etag();
    let r2 = s.router.clone();
    let hold_mesh = tokio::spawn(async move {
        send_req(
            &r2,
            Method::GET,
            "/v1/workloads/cart/mesh?format=1",
            Some("ns|shop|cart-7d9f8b6c4d-x2k9p|t"),
            &[("if-none-match", &mesh_tag)],
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(s.metrics.watches.get(), 2);

    // Third watch hits shared max_watches=2 -> 503 watch_limit with Retry-After: 1.
    let busy = send_req(
        &s.router,
        Method::GET,
        uri,
        Some(&auth_gw),
        &[("if-none-match", &etag1)],
    )
    .await;
    assert_eq!(busy.status, 503);
    assert_eq!(busy.headers["retry-after"], "1");
    assert_eq!(hold_gw.await.unwrap().status, 304);
    assert_eq!(hold_mesh.await.unwrap().status, 304);

    // Pacing + change wakeup: fresh 200 updates note_view, then route change wakes after interval.
    let fresh = send_req(&s.router, Method::GET, uri, Some(&auth_gw), &[]).await;
    assert_eq!(fresh.status, 200);
    let started = Instant::now();
    let r3 = s.router.clone();
    let tag2 = fresh.etag();
    let tag2_held = tag2.clone();
    let auth3 = auth_gw.clone();
    let held_change = tokio::spawn(async move {
        send_req(
            &r3,
            Method::GET,
            "/v1/gateways/web/view?format=1",
            Some(&auth3),
            &[("if-none-match", &tag2_held)],
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    s.hub.feed_routes(Event::Apply(
        key("shop", "r1"),
        route_for("shop", "r1", "web", "api"),
    ));
    s.hub.publish_now();
    let changed_resp = held_change.await.unwrap();
    assert_eq!(changed_resp.status, 200);
    assert!(started.elapsed() >= Duration::from_millis(160));
    assert_ne!(changed_resp.etag(), tag2);

    // Deleting the Gateway while held wakes with 404.
    let tag3 = changed_resp.etag();
    let r4 = s.router.clone();
    let auth4 = auth_gw.clone();
    let held_del = tokio::spawn(async move {
        send_req(
            &r4,
            Method::GET,
            "/v1/gateways/web/view?format=1",
            Some(&auth4),
            &[("if-none-match", &tag3)],
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    s.hub.set_gateways(vec![]);
    s.hub.publish_now();
    assert_eq!(held_del.await.unwrap().status, 404);
}

#[tokio::test]
async fn gw_49_logs_gateway_field_not_deployment_and_never_logs_credential_or_hostname() {
    // Ensure global subscriber init completes before scoped set_default overrides interest.
    drop(crate::webhook::tests::capture_logs());
    let lines = Lines::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(lines.clone())
        .json()
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let s = build_setup(Some(gw_config(400, 100, 0)), true, 10_000, false);
    synced(&s.hub);
    put_service(&s.hub, svc("shop", "api", "10.96.0.1"));
    s.hub.set_gateways(vec![parent_gw(
        "shop",
        "web",
        true,
        Some("secret-host.internal"),
    )]);
    s.hub.publish_now();

    let bearer_val = gw_bearer("shop", "web");
    let first = send_req(
        &s.router,
        Method::GET,
        "/v1/gateways/web/view?format=1",
        Some(&bearer_val),
        &[],
    )
    .await;
    assert_eq!(first.status, 200);
    let _ = send_req(
        &s.router,
        Method::GET,
        "/v1/gateways/missing/view?format=1",
        Some(&gw_bearer("shop", "missing")),
        &[],
    )
    .await;

    let logged = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let api_lines: Vec<Value> = logged
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["fields"]["message"] == "sidecar api request")
        .collect();
    assert!(api_lines.len() >= 2, "expected api request log lines");
    let ok_line = api_lines
        .iter()
        .find(|v| v["fields"]["result"] == "ok")
        .unwrap();
    assert_eq!(ok_line["level"], "DEBUG");
    assert_eq!(ok_line["fields"]["endpoint"], "/v1/gateways/{gateway}/view");
    assert_eq!(ok_line["fields"]["gateway"], "web");
    assert!(ok_line["fields"].get("deployment").is_none());

    let missing_line = api_lines
        .iter()
        .find(|v| v["fields"]["result"] == "not_found")
        .unwrap();
    assert_eq!(missing_line["level"], "INFO");
    assert_eq!(missing_line["fields"]["gateway"], "missing");

    assert!(!logged.contains(&bearer_val));
    assert!(!logged.contains("secret-host.internal"));
}

#[tokio::test]
async fn mtl_39_gateway_format_1_golden_format_2_etag_and_format_3_400() {
    let s = setup();
    put_route(&s.hub, route_for("shop", "web-route", "web", "api"));
    s.hub.feed_pods(Event::Init);
    s.hub.feed_pods(Event::InitApply(
        ("shop".into(), "api-7d9f8b6c4d-x2k9p".into()),
        crate::mesh::Pod::of(serde_json::json!({
            "namespace": "shop",
            "name": "api-7d9f8b6c4d-x2k9p",
            "uid": "u-api",
            "creationTimestamp": "2026-12-27T00:00:00Z",
            "annotations": {"mimic.platform.io/mesh-application": "api"},
            "labels": {"mimic.platform.io/mesh-tls": "1"}
        })),
    ));
    s.hub.feed_pods(Event::InitDone);
    let mut sl = slice("shop", "api", "api-a", &["10.244.0.1"]);
    sl.endpoints[0].pod = Some(mimic_core::mesh::input::EndpointPod {
        name: "api-7d9f8b6c4d-x2k9p".into(),
        uid: "u-api".into(),
    });
    put_slice(&s.hub, sl);
    s.hub.publish_now();

    let bearer = gw_bearer("shop", "web");
    let v1 = send_req(
        &s.router,
        Method::GET,
        "/v1/gateways/web/view?format=1",
        Some(&bearer),
        &[],
    )
    .await;
    assert_eq!(v1.status, 200);
    assert!(v1.etag().starts_with("\"1-"), "{}", v1.etag());
    assert_eq!(v1.body_str(), include_str!("fixtures/gateway_view_v1.json"));

    let v2 = send_req(
        &s.router,
        Method::GET,
        "/v1/gateways/web/view?format=2",
        Some(&bearer),
        &[],
    )
    .await;
    assert_eq!(v2.status, 200);
    assert!(v2.etag().starts_with("\"2-"), "{}", v2.etag());
    let parsed = GatewayView::from_json(&v2.body_str()).expect("valid gateway format 2 view");
    assert_eq!(parsed.format, 2);
    assert_eq!(
        parsed.identities.as_ref().unwrap()["shop"][&"10.244.0.1".parse().unwrap()],
        "api"
    );
    assert_eq!(parsed.tls.as_ref().unwrap().mode, "off");

    let v3 = send_req(
        &s.router,
        Method::GET,
        "/v1/gateways/web/view?format=3",
        Some(&bearer),
        &[],
    )
    .await;
    assert_eq!(v3.status, 400);
}

#[tokio::test]
async fn mtl_39_gateway_both_formats_return_503_until_pods_synced() {
    let s = build_setup(Some(gw_config(400, 100, 0)), true, 10_000, false);
    s.hub.feed_services(Event::Init);
    s.hub.feed_services(Event::InitDone);
    s.hub.feed_slices(Event::Init);
    s.hub.feed_slices(Event::InitDone);
    s.hub.feed_configs(Event::Init);
    s.hub.feed_configs(Event::InitDone);
    s.hub.feed_deployments(Event::Init);
    s.hub.feed_deployments(Event::InitDone);
    s.hub.feed_grants(Event::Init);
    s.hub.feed_grants(Event::InitDone);
    s.hub.feed_routes(Event::Init);
    s.hub.feed_routes(Event::InitDone);
    s.hub
        .set_gateways(vec![parent_gw("shop", "web", true, None)]);
    s.hub.publish_now();

    let bearer = gw_bearer("shop", "web");
    for fmt in [1, 2] {
        let r = send_req(
            &s.router,
            Method::GET,
            &format!("/v1/gateways/web/view?format={fmt}"),
            Some(&bearer),
            &[],
        )
        .await;
        assert_eq!(r.status, 503, "format={fmt}");
        assert_eq!(r.headers["retry-after"], "1");
    }
    s.hub.feed_pods(Event::Init);
    s.hub.feed_pods(Event::InitDone);
    s.hub.publish_now();
    for fmt in [1, 2] {
        let r = send_req(
            &s.router,
            Method::GET,
            &format!("/v1/gateways/web/view?format={fmt}"),
            Some(&bearer),
            &[],
        )
        .await;
        assert_eq!(r.status, 200, "format={fmt}");
    }
}
