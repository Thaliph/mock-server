//! MSH-19 to MSH-21, MSH-23 to MSH-25: `GET /v1/workloads/<deployment>/mesh` (spec §7.2),
//! in-process, with a fake `TokenReview` and hand-fed objects.

use std::io::Read;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, Method, Request};
use http_body_util::BodyExt;
use mimic_core::Mode;
use mimic_core::mesh::view::{Limits, View, etag};
use mimic_core::mock::MockSettings;
use mimic_runtime::metrics::Metrics;
use rcgen::{KeyPair, PublicKeyData};
use serde_json::json;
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
    workloads: Arc<WorkloadCache>,
    reviews: Reviews,
    metrics: MeshMetrics,
}

struct Resp {
    status: u16,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    fn etag(&self) -> String {
        self.headers["etag"].to_str().unwrap().to_string()
    }
}

fn config(watch_timeout_ms: u64, max_watches: usize) -> MeshConfig {
    MeshConfig {
        watch_timeout: Duration::from_millis(watch_timeout_ms),
        debounce: Duration::from_millis(50),
        // The pacing of MSH-88 has tests of its own; the others change views right after one.
        min_view_interval: Duration::ZERO,
        max_watches,
        ..MeshConfig::default()
    }
}

/// `shop` has `cart` and `pay` with endpoints; `risk` has `scoring`; the watches are synced and
/// published; `run` is the debouncer.
fn setup_with(mesh: Option<MeshConfig>, rate: u32, run: bool) -> Setup {
    build(mesh, rate, run, true)
}

fn build(mesh: Option<MeshConfig>, rate: u32, run: bool, feed: bool) -> Setup {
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
        workloads: workloads.clone(),
        max_report: 1 << 20,
        max_push_endpoints: 256,
        max_egress: 4 << 20,
        egress: egress::Cache::new(32 << 20, &api_metrics),
        egress_logged: egress::Logged::default(),
        load: None,
        mesh: hub.clone(),
        gateway_enabled: false,
        certificates: None,
    });
    if let Some(hub) = hub.as_ref().filter(|_| feed) {
        synced(hub);
        put_service(hub, svc("shop", "cart", "10.96.0.1"));
        put_service(hub, svc("shop", "pay", "10.96.0.2"));
        put_slice(hub, slice("shop", "cart", "cart-a", &["10.244.0.1"]));
        put_service(hub, svc("risk", "scoring", "10.96.5.5"));
        put_slice(hub, slice("risk", "scoring", "scoring-a", &["10.244.7.7"]));
        put_deployment(hub, "shop", "cart");
        hub.publish_now();
        if run {
            tokio::spawn(hub.clone().run());
        }
    }
    Setup {
        router: router(api),
        hub: hub.unwrap_or_else(|| Hub::new(MeshConfig::default(), mesh_metrics.clone())),
        workloads,
        reviews,
        metrics: mesh_metrics,
    }
}

fn setup() -> Setup {
    setup_with(Some(config(400, 100)), 10_000, false)
}

fn token(ns: &str, deployment: &str) -> String {
    format!("ns|{ns}|{deployment}-7d9f8b6c4d-x2k9p|t")
}

async fn get_at(router: &Router, uri: &str, token: Option<&str>, headers: &[(&str, &str)]) -> Resp {
    let mut request = Request::builder().method(Method::GET).uri(uri);
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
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

async fn get(s: &Setup, deployment: &str, ns: &str, headers: &[(&str, &str)]) -> Resp {
    let uri = format!("/v1/workloads/{deployment}/mesh?format=1");
    get_at(&s.router, &uri, Some(&token(ns, deployment)), headers).await
}

fn view_of(r: &Resp) -> View {
    View::from_json(&r.text(), &Limits::default()).expect("a view")
}

#[tokio::test]
async fn msh_19_refusals_have_the_status_of_the_other_routes() {
    let s = setup();
    let uri = "/v1/workloads/cart/mesh?format=1";
    let good = token("shop", "cart");
    assert_eq!(get_at(&s.router, uri, None, &[]).await.status, 401);
    assert_eq!(get_at(&s.router, uri, Some("nope"), &[]).await.status, 401);
    assert_eq!(
        get_at(&s.router, uri, Some("wrong-audience"), &[])
            .await
            .status,
        401
    );
    // A pod of deployment `web` asks for the view of `cart`, or has no bound pod.
    assert_eq!(
        get_at(&s.router, uri, Some(&token("shop", "web")), &[])
            .await
            .status,
        403
    );
    assert_eq!(
        get_at(&s.router, uri, Some("no-claim"), &[]).await.status,
        403
    );
    for bad in [
        "/v1/workloads/Cart/mesh?format=1",
        "/v1/workloads/cart/mesh",
        "/v1/workloads/cart/mesh?format=3",
        "/v1/workloads/cart/mesh?format=abc",
    ] {
        assert_eq!(
            get_at(&s.router, bad, Some(&good), &[]).await.status,
            400,
            "{bad}"
        );
    }
    let mut post = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    post.extensions_mut()
        .insert(Peer("10.1.1.1".parse().unwrap()));
    let response = s.router.clone().oneshot(post).await.unwrap();
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers()["allow"], "GET");
    assert_eq!(get_at(&s.router, uri, Some(&good), &[]).await.status, 200);
}

#[tokio::test]
async fn msh_19_over_the_rate_is_429_with_no_token_review() {
    let s = setup_with(Some(config(400, 100)), 1, false);
    let uri = "/v1/workloads/cart/mesh?format=1";
    let good = token("shop", "cart");
    let mut statuses = Vec::new();
    for _ in 0..6 {
        statuses.push(get_at(&s.router, uri, Some(&good), &[]).await.status);
    }
    assert_eq!(
        statuses.iter().filter(|c| **c == 429).count(),
        4,
        "{statuses:?}"
    );
    // One review for the token: the refused requests cost none.
    assert_eq!(s.reviews.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn msh_19_until_the_watches_are_synced_the_answer_is_503_with_retry_after() {
    let s = build(Some(config(400, 100)), 10_000, false, false);
    let r = get(&s, "cart", "shop", &[]).await;
    assert_eq!(r.status, 503);
    assert_eq!(r.headers["retry-after"], "1");
    // A relist in progress does not make a synced hub unsynced.
    let s = setup();
    s.hub.feed_services(Event::Init);
    assert_eq!(get(&s, "cart", "shop", &[]).await.status, 200);
}

#[tokio::test]
async fn msh_19_the_view_is_the_one_of_the_tokens_namespace_whatever_the_path_says() {
    let s = setup();
    // `cart` of `shop` sees `shop` and nothing of `risk` (no grant, no declaration).
    let view = view_of(&get(&s, "cart", "shop", &[]).await);
    assert_eq!(
        view.services.keys().collect::<Vec<_>>(),
        ["shop/cart", "shop/pay"]
    );
    // `pay` exists only as a name here: a pod of namespace `risk` naming it gets `risk`'s view.
    let other = get(&s, "pay", "risk", &[]).await;
    assert_eq!(other.status, 200);
    assert_eq!(
        view_of(&other).services.keys().collect::<Vec<_>>(),
        ["risk/scoring"]
    );
    assert!(!other.text().contains("10.244.0.1") && !other.text().contains("shop/"));
    assert!(
        !get(&s, "cart", "shop", &[])
            .await
            .text()
            .contains("10.244.7.7")
    );
}

#[tokio::test]
async fn msh_19_a_deployment_with_another_winning_config_gets_other_bytes() {
    let s = setup();
    let plain = get(&s, "pay", "shop", &[]).await;
    put_config(
        &s.hub,
        crate::mesh::tests::config("shop", "pay-cfg", "pay", &[]),
    );
    s.hub.publish_now();
    let configured = get(&s, "pay", "shop", &[]).await;
    assert_ne!(plain.etag(), configured.etag());
    assert!(configured.text().contains("mimicconfig/shop/pay-cfg"));
    // `cart` has no config: its view is not changed by the config of `pay`.
    assert!(
        !get(&s, "cart", "shop", &[])
            .await
            .text()
            .contains("pay-cfg")
    );
}

#[tokio::test]
async fn msh_20_the_answer_is_the_built_view_with_its_etag_and_gzip_on_request() {
    let s = setup();
    let plain = get(&s, "cart", "shop", &[]).await;
    assert_eq!(plain.status, 200);
    assert_eq!(plain.headers["content-type"], "application/json");
    assert_eq!(plain.headers["cache-control"], "no-store");
    assert!(!plain.headers.contains_key("content-encoding"));
    assert_eq!(plain.etag(), etag(&plain.text()));
    let expected = mimic_core::mesh::view::build(
        &s.hub.published().snapshot,
        "shop",
        "cart",
        Mode::None,
        &Limits::default(),
    );
    assert_eq!(plain.text(), expected.json);
    assert_eq!(view_of(&plain).mode, "none");

    let zipped = get(&s, "cart", "shop", &[("accept-encoding", "br, gzip;q=0.8")]).await;
    assert_eq!(zipped.headers["content-encoding"], "gzip");
    assert_eq!(zipped.etag(), plain.etag());
    let mut inflated = String::new();
    flate2::read::GzDecoder::new(&zipped.bytes[..])
        .read_to_string(&mut inflated)
        .unwrap();
    assert_eq!(inflated, plain.text());
    let refused = get(&s, "cart", "shop", &[("accept-encoding", "gzip;q=0")]).await;
    assert!(!refused.headers.contains_key("content-encoding"));
}

#[tokio::test]
async fn msh_20_a_change_of_mode_is_served_at_once_with_the_new_etag() {
    let s = setup();
    let before = get(&s, "cart", "shop", &[]).await;
    s.workloads.set_mock(
        "shop",
        "w",
        MockSettings {
            mock: true,
            ..MockSettings::default()
        },
    );
    let held = [("if-none-match", before.etag())];
    let after = get(&s, "cart", "shop", &[("if-none-match", &held[0].1)]).await;
    assert_eq!(after.status, 200);
    assert!(after.text().contains(r#""mode":"mock""#));
    assert_ne!(after.etag(), before.etag());
}

#[tokio::test]
async fn msh_21_a_stale_etag_gets_the_view_at_once_and_the_current_one_is_held_until_304() {
    let s = setup();
    let first = get(&s, "cart", "shop", &[]).await;
    let started = Instant::now();
    let stale = get(&s, "cart", "shop", &[("if-none-match", "\"1-stale\"")]).await;
    assert_eq!(stale.status, 200);
    assert!(started.elapsed() < Duration::from_millis(200));

    let started = Instant::now();
    let held = get(&s, "cart", "shop", &[("if-none-match", &first.etag())]).await;
    assert_eq!(held.status, 304);
    assert_eq!(held.etag(), first.etag());
    assert!(held.bytes.is_empty());
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(390) && waited < Duration::from_millis(900),
        "{waited:?}"
    );
    // A list holds; a weak validator never matches (as for the egress pull).
    let list = format!("\"1-other\", {}", first.etag());
    let started = Instant::now();
    assert_eq!(
        get(&s, "cart", "shop", &[("if-none-match", &list)])
            .await
            .status,
        304
    );
    assert!(started.elapsed() >= Duration::from_millis(390));
    let weak = format!("W/{}", first.etag());
    assert_eq!(
        get(&s, "cart", "shop", &[("if-none-match", &weak)])
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn msh_21_a_change_wakes_a_held_request_within_the_debounce_plus_500_ms() {
    let s = setup_with(Some(config(5_000, 100)), 10_000, true);
    let first = get(&s, "cart", "shop", &[]).await;
    let held = tokio::spawn({
        let (router, etag) = (s.router.clone(), first.etag());
        async move {
            get_at(
                &router,
                "/v1/workloads/cart/mesh?format=1",
                Some(&token("shop", "cart")),
                &[("if-none-match", &etag)],
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(s.metrics.watches.get(), 1);
    let changed = Instant::now();
    put_slice(
        &s.hub,
        slice("shop", "cart", "cart-a", &["10.244.0.1", "10.244.0.99"]),
    );
    let answer = held.await.unwrap();
    assert_eq!(answer.status, 200);
    assert!(
        changed.elapsed() < Duration::from_millis(550),
        "{:?}",
        changed.elapsed()
    );
    assert!(answer.text().contains("10.244.0.99"));
    assert_eq!(s.metrics.watches.get(), 0);
}

#[tokio::test]
async fn msh_21_a_change_of_another_namespace_does_not_wake_a_held_request() {
    let s = setup_with(Some(config(600, 100)), 10_000, true);
    let first = get(&s, "cart", "shop", &[]).await;
    let held = tokio::spawn({
        let (router, etag) = (s.router.clone(), first.etag());
        async move {
            get_at(
                &router,
                "/v1/workloads/cart/mesh?format=1",
                Some(&token("shop", "cart")),
                &[("if-none-match", &etag)],
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = Instant::now();
    put_slice(
        &s.hub,
        slice(
            "risk",
            "scoring",
            "scoring-a",
            &["10.244.7.7", "10.244.7.8"],
        ),
    );
    put_service(&s.hub, svc("other", "x", "10.96.9.9"));
    let answer = held.await.unwrap();
    assert_eq!(answer.status, 304);
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn msh_23_a_full_watch_budget_answers_503_and_pushes_and_certificates_are_still_served() {
    let s = setup_with(Some(config(700, 2)), 10_000, false);
    let first = get(&s, "cart", "shop", &[]).await;
    let hold = |s: &Setup| {
        let (router, etag) = (s.router.clone(), first.etag());
        tokio::spawn(async move {
            get_at(
                &router,
                "/v1/workloads/cart/mesh?format=1",
                Some(&token("shop", "cart")),
                &[("if-none-match", &etag)],
            )
            .await
        })
    };
    let (a, b) = (hold(&s), hold(&s));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(s.metrics.watches.get(), 2);

    let third = get(&s, "cart", "shop", &[("if-none-match", &first.etag())]).await;
    assert_eq!(third.status, 503);
    assert_eq!(third.headers["retry-after"], "1");
    // An answer that is not held takes no share.
    assert_eq!(
        get(&s, "cart", "shop", &[("if-none-match", "\"1-stale\"")])
            .await
            .status,
        200
    );
    // A certificate request goes through while the budget is full.
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let body = serde_json::to_vec(&json!({
        "deployment": "cart",
        "public_key": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, key.subject_public_key_info()),
    }))
    .unwrap();
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/v1/tls/intermediate")
        .header("authorization", format!("Bearer {}", token("shop", "cart")))
        .body(Body::from(body))
        .unwrap();
    request
        .extensions_mut()
        .insert(Peer("10.1.1.2".parse().unwrap()));
    assert_eq!(
        s.router.clone().oneshot(request).await.unwrap().status(),
        200
    );

    assert_eq!(
        (a.await.unwrap().status, b.await.unwrap().status),
        (304, 304)
    );
    assert_eq!(s.metrics.watches.get(), 0);
    // The share is free again.
    assert_eq!(
        get(&s, "cart", "shop", &[("if-none-match", &first.etag())])
            .await
            .status,
        304
    );
}

#[tokio::test]
async fn msh_24_with_the_mesh_off_the_route_answers_404_without_a_token_review() {
    let s = setup_with(None, 10_000, false);
    for token in [Some(token("shop", "cart")), Some("nope".to_string()), None] {
        let r = get_at(
            &s.router,
            "/v1/workloads/cart/mesh?format=1",
            token.as_deref(),
            &[],
        )
        .await;
        assert_eq!(r.status, 404);
    }
    assert!(s.reviews.lock().unwrap().is_empty());
}

#[tokio::test]
async fn msh_25_a_grant_wakes_a_held_request_with_the_destination_and_its_deletion_removes_it() {
    let s = setup_with(Some(config(5_000, 100)), 10_000, true);
    put_config(
        &s.hub,
        crate::mesh::tests::config("shop", "c", "cart", &[("risk", "scoring")]),
    );
    s.hub.publish_now();
    let first = get(&s, "cart", "shop", &[]).await;
    assert!(!first.text().contains("10.244.7.7"));
    let wait = |etag: String| {
        let router = s.router.clone();
        tokio::spawn(async move {
            get_at(
                &router,
                "/v1/workloads/cart/mesh?format=1",
                Some(&token("shop", "cart")),
                &[("if-none-match", &etag)],
            )
            .await
        })
    };
    let held = wait(first.etag());
    tokio::time::sleep(Duration::from_millis(100)).await;
    put_grant(&s.hub, "g", grant("risk", "shop"));
    let granted = held.await.unwrap();
    assert_eq!(granted.status, 200);
    assert!(granted.text().contains("10.244.7.7"));

    let held = wait(granted.etag());
    tokio::time::sleep(Duration::from_millis(100)).await;
    s.hub.feed_grants(Event::Delete(key("risk", "g")));
    let revoked = held.await.unwrap();
    assert_eq!(revoked.status, 200);
    assert!(!revoked.text().contains("10.244.7.7") && !revoked.text().contains("risk/"));
}

/// A view request whose connection is `hold`.
async fn get_with(router: &Router, hold: &crate::tls::Hold, headers: &[(&str, &str)]) -> Resp {
    let mut request = Request::builder()
        .method(Method::GET)
        .uri("/v1/workloads/cart/mesh?format=1")
        .header("authorization", format!("Bearer {}", token("shop", "cart")));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(Peer("10.1.1.1".parse().unwrap()));
    request.extensions_mut().insert(hold.clone());
    let response = router.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    Resp {
        status: parts.status.as_u16(),
        headers: parts.headers,
        bytes: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

#[tokio::test]
async fn msh_23_only_a_request_that_is_held_leaves_the_connection_cap() {
    let s = setup_with(Some(config(300, 1)), 10_000, false);
    let first = get(&s, "cart", "shop", &[]).await;
    let current = first.etag();
    // A plain answer, a stale `If-None-Match`: the slot stays.
    for headers in [vec![], vec![("if-none-match", "\"1-stale\"")]] {
        let hold = crate::tls::Hold::detached();
        assert_eq!(get_with(&s.router, &hold, &headers).await.status, 200);
        assert!(!hold.started());
    }
    // The watch budget is spent: `503`, and the slot stays.
    let holder = tokio::spawn({
        let (router, current) = (s.router.clone(), current.clone());
        async move {
            get_with(
                &router,
                &crate::tls::Hold::detached(),
                &[("if-none-match", &current)],
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let busy = crate::tls::Hold::detached();
    assert_eq!(
        get_with(&s.router, &busy, &[("if-none-match", &current)])
            .await
            .status,
        503
    );
    assert!(!busy.started());
    assert_eq!(holder.await.unwrap().status, 304);
    // Held: the connection leaves the cap.
    let held = crate::tls::Hold::detached();
    assert_eq!(
        get_with(&s.router, &held, &[("if-none-match", &current)])
            .await
            .status,
        304
    );
    assert!(held.started());
    // Not synced: the slot stays.
    let unsynced = build(Some(config(300, 1)), 10_000, false, false);
    let hold = crate::tls::Hold::detached();
    assert_eq!(
        get_with(&unsynced.router, &hold, &[("if-none-match", &current)])
            .await
            .status,
        503
    );
    assert!(!hold.started());
}

fn config_isolated(max_watches: usize, per_pod: usize) -> MeshConfig {
    MeshConfig {
        max_watches_per_pod: per_pod,
        ..config(700, max_watches)
    }
}

/// A held request of the pod `pod` of `deployment` in `namespace`, started in the background.
fn hold_as(s: &Setup, namespace: &str, pod: &str, etag: &str) -> tokio::task::JoinHandle<Resp> {
    let (router, etag) = (s.router.clone(), etag.to_string());
    let token = format!("ns|{namespace}|{pod}|t");
    tokio::spawn(async move {
        get_at(
            &router,
            "/v1/workloads/cart/mesh?format=1",
            Some(&token),
            &[("if-none-match", &etag)],
        )
        .await
    })
}

async fn held_now(s: &Setup, n: i64) {
    for _ in 0..100 {
        if s.metrics.watches.get() == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("mimic_mesh_watches is {}, not {n}", s.metrics.watches.get());
}

#[tokio::test]
async fn msh_80_a_pod_holds_at_most_two_requests_and_the_others_are_not_affected() {
    let s = setup_with(Some(config_isolated(100, 2)), 10_000, false);
    let etag = get(&s, "cart", "shop", &[]).await.etag();
    let (a, b) = (
        hold_as(&s, "shop", "cart-7d9f8b6c4d-x2k9p", &etag),
        hold_as(&s, "shop", "cart-7d9f8b6c4d-x2k9p", &etag),
    );
    held_now(&s, 2).await;
    let third = hold_as(&s, "shop", "cart-7d9f8b6c4d-x2k9p", &etag)
        .await
        .unwrap();
    assert_eq!(third.status, 503);
    assert_eq!(third.headers["retry-after"], "1");
    assert_eq!(s.metrics.watches.get(), 2);
    // Another pod of the deployment, and a pod of another namespace, are held.
    let other = hold_as(&s, "shop", "cart-7d9f8b6c4d-zzzzz", &etag);
    let risk_etag = get(&s, "cart", "risk", &[]).await.etag();
    let risk = hold_as(&s, "risk", "cart-7d9f8b6c4d-x2k9p", &risk_etag);
    held_now(&s, 4).await;
    assert_eq!(
        (a.await.unwrap().status, b.await.unwrap().status),
        (304, 304)
    );
    assert_eq!(other.await.unwrap().status, 304);
    assert_eq!(risk.await.unwrap().status, 304);
    // What ended is free again.
    let again = hold_as(&s, "shop", "cart-7d9f8b6c4d-x2k9p", &etag);
    held_now(&s, 1).await;
    assert_eq!(again.await.unwrap().status, 304);
    assert_eq!(s.metrics.watches.get(), 0);
}

#[tokio::test]
async fn msh_81_a_namespace_holds_at_most_its_share_of_the_budget() {
    let s = setup_with(Some(config_isolated(8, 1)), 10_000, false);
    let etag = get(&s, "cart", "shop", &[]).await.etag();
    let one = hold_as(&s, "shop", "cart-7d9f8b6c4d-bbbbb", &etag);
    let two = hold_as(&s, "shop", "cart-7d9f8b6c4d-ddddd", &etag);
    held_now(&s, 2).await;
    let third = hold_as(&s, "shop", "cart-7d9f8b6c4d-ccccc", &etag)
        .await
        .unwrap();
    assert_eq!(third.status, 503);
    assert_eq!(third.headers["retry-after"], "1");
    let risk_etag = get(&s, "cart", "risk", &[]).await.etag();
    let risk = hold_as(&s, "risk", "cart-7d9f8b6c4d-bbbbb", &risk_etag);
    held_now(&s, 3).await;
    // A push-side route is served meanwhile: a certificate request.
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let body = serde_json::to_vec(&json!({
        "deployment": "cart",
        "public_key": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, key.subject_public_key_info()),
    }))
    .unwrap();
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/v1/tls/intermediate")
        .header("authorization", format!("Bearer {}", token("shop", "cart")))
        .body(Body::from(body))
        .unwrap();
    request
        .extensions_mut()
        .insert(Peer("10.1.1.2".parse().unwrap()));
    assert_eq!(
        s.router.clone().oneshot(request).await.unwrap().status(),
        200
    );
    for h in [one, two, risk] {
        assert_eq!(h.await.unwrap().status, 304);
    }
}

#[tokio::test]
async fn msh_82_a_request_dropped_while_held_releases_every_count() {
    let s = setup_with(Some(config_isolated(8, 2)), 10_000, false);
    let etag = get(&s, "cart", "shop", &[]).await.etag();
    let pod = "cart-7d9f8b6c4d-x2k9p";
    let (a, b) = (
        hold_as(&s, "shop", pod, &etag),
        hold_as(&s, "shop", pod, &etag),
    );
    held_now(&s, 2).await;
    a.abort();
    b.abort();
    held_now(&s, 0).await;
    let (c, d) = (
        hold_as(&s, "shop", pod, &etag),
        hold_as(&s, "shop", pod, &etag),
    );
    held_now(&s, 2).await;
    assert_eq!(
        (c.await.unwrap().status, d.await.unwrap().status),
        (304, 304)
    );
}

fn paced() -> Setup {
    setup_with(
        Some(MeshConfig {
            min_view_interval: Duration::from_secs(1),
            ..config(5_000, 100)
        }),
        10_000,
        true,
    )
}

fn cart_a(extra: &[&str]) -> mimic_core::mesh::input::EndpointSlice {
    let mut ips = vec!["10.244.0.1"];
    ips.extend_from_slice(extra);
    slice("shop", "cart", "cart-a", &ips)
}

#[tokio::test]
async fn msh_88_a_held_request_is_not_answered_with_a_changed_view_within_a_second_of_the_last_view()
 {
    let s = paced();
    let started = Instant::now();
    let first = get(&s, "cart", "shop", &[]).await;
    assert_eq!(first.status, 200);
    // A pull without If-None-Match, or with another ETag, is answered at once, also right after.
    assert_eq!(
        get(&s, "cart", "shop", &[("if-none-match", "\"other\"")])
            .await
            .status,
        200
    );
    let held = hold_as(&s, "shop", "cart-7d9f8b6c4d-x2k9p", &first.etag());
    // Another pod is not delayed by the first pod's answer.
    let other_first = get_at(
        &s.router,
        "/v1/workloads/cart/mesh?format=1",
        Some("ns|shop|cart-7d9f8b6c4d-zzzzz|t"),
        &[],
    )
    .await;
    assert_eq!(other_first.status, 200);
    tokio::time::sleep(Duration::from_millis(100)).await;
    put_slice(&s.hub, cart_a(&["10.244.0.50"]));
    tokio::time::sleep(Duration::from_millis(300)).await;
    put_slice(&s.hub, cart_a(&["10.244.0.50", "10.244.0.51"]));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!held.is_finished(), "answered inside the interval");
    let answer = held.await.unwrap();
    assert_eq!(answer.status, 200);
    assert!(
        started.elapsed() >= Duration::from_millis(990),
        "{:?}",
        started.elapsed()
    );
    assert!(started.elapsed() < Duration::from_millis(1_500));
    let body = answer.text();
    assert!(
        body.contains("10.244.0.50") && body.contains("10.244.0.51"),
        "the coalesced view lacks an endpoint"
    );
}

#[tokio::test]
async fn msh_88_a_pod_answered_over_a_second_ago_and_another_pod_are_woken_within_the_debounce() {
    let s = paced();
    let first = get(&s, "cart", "shop", &[]).await;
    tokio::time::sleep(Duration::from_millis(1_050)).await;
    let held = hold_as(&s, "shop", "cart-7d9f8b6c4d-x2k9p", &first.etag());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let changed = Instant::now();
    put_slice(&s.hub, cart_a(&["10.244.0.50"]));
    assert_eq!(held.await.unwrap().status, 200);
    assert!(
        changed.elapsed() < Duration::from_millis(550),
        "{:?}",
        changed.elapsed()
    );
}

#[tokio::test]
async fn msh_88_the_not_modified_on_the_timeout_is_not_delayed() {
    let s = setup_with(
        Some(MeshConfig {
            min_view_interval: Duration::from_secs(1),
            ..config(300, 100)
        }),
        10_000,
        true,
    );
    let first = get(&s, "cart", "shop", &[]).await;
    let started = Instant::now();
    let again = get(&s, "cart", "shop", &[("if-none-match", &first.etag())]).await;
    assert_eq!(again.status, 304);
    assert!(
        started.elapsed() < Duration::from_millis(700),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn msh_20_mesh_view_logs_info_only_when_etag_changes() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let s = setup();
    let secret = token("shop", "cart");

    let first = get(&s, "cart", "shop", &[]).await;
    assert_eq!(first.status, 200);
    // Repeated cached 200 and 304 Not Modified must not emit extra INFO view-change logs.
    assert_eq!(get(&s, "cart", "shop", &[]).await.status, 200);
    assert_eq!(
        get(&s, "cart", "shop", &[("if-none-match", &first.etag())])
            .await
            .status,
        304
    );

    // Unrelated namespace update bumps epoch without changing shop's ETag: no extra INFO log.
    put_slice(&s.hub, slice("risk", "fraud", "fraud-a", &["10.244.9.1"]));
    s.hub.publish_now();
    let unchanged = get(&s, "cart", "shop", &[]).await;
    assert_eq!(unchanged.status, 200);
    assert_eq!(unchanged.etag(), first.etag());

    // Changing shop's endpoints produces a new ETag and logs once across pods.
    put_slice(&s.hub, cart_a(&["10.244.0.99"]));
    s.hub.publish_now();
    let updated = get(&s, "cart", "shop", &[]).await;
    assert_eq!(updated.status, 200);
    assert_ne!(updated.etag(), first.etag());
    let second_pod = get_at(
        &s.router,
        "/v1/workloads/cart/mesh?format=1",
        Some("ns|shop|cart-7d9f8b6c4d-zzzzz|t"),
        &[],
    )
    .await;
    assert_eq!(second_pod.status, 200);
    assert_eq!(second_pod.etag(), updated.etag());

    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(!raw.contains(&secret), "no bearer token secret in logs");
    let info_etags: Vec<String> = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| {
            v["level"] == "INFO" && v["message"] == "mesh view changed" && v["namespace"] == "shop"
        })
        .map(|v| v["etag"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(info_etags, vec![first.etag(), updated.etag()]);
}

#[tokio::test]
async fn mtl_39_format_1_matches_golden_format_2_etag_and_format_3_400() {
    let s = setup();
    put_config(
        &s.hub,
        crate::mesh::tests::config("shop", "cart-cfg", "cart", &[]),
    );
    s.hub.feed_pods(Event::Init);
    s.hub.feed_pods(Event::InitApply(
        ("shop".into(), "cart-7d9f8b6c4d-x2k9p".into()),
        crate::mesh::Pod::of(json!({
            "namespace": "shop",
            "name": "cart-7d9f8b6c4d-x2k9p",
            "uid": "u-1",
            "creationTimestamp": "2026-12-27T00:00:00Z",
            "annotations": {"mimic.platform.io/mesh-application": "cart"},
            "labels": {"mimic.platform.io/mesh-tls": "1"}
        })),
    ));
    s.hub.feed_pods(Event::InitDone);
    let mut sl = slice("shop", "cart", "cart-a", &["10.244.0.1"]);
    sl.endpoints[0].pod = Some(mimic_core::mesh::input::EndpointPod {
        name: "cart-7d9f8b6c4d-x2k9p".into(),
        uid: "u-1".into(),
    });
    put_slice(&s.hub, sl);
    s.hub.publish_now();

    let v1 = get(&s, "cart", "shop", &[]).await;
    assert_eq!(v1.status, 200);
    assert!(v1.etag().starts_with("\"1-"), "{}", v1.etag());
    assert_eq!(v1.text(), include_str!("fixtures/mesh_view_v1.json"));

    let good = token("shop", "cart");
    let v2 = get_at(
        &s.router,
        "/v1/workloads/cart/mesh?format=2",
        Some(&good),
        &[],
    )
    .await;
    assert_eq!(v2.status, 200);
    assert!(v2.etag().starts_with("\"2-"), "{}", v2.etag());
    let parsed = view_of(&v2);
    assert_eq!(parsed.format, 2);
    assert_eq!(
        parsed.identities.as_ref().unwrap()["shop"][&"10.244.0.1".parse().unwrap()],
        "cart"
    );
    assert!(parsed.pending.as_ref().unwrap().is_empty());
    assert_eq!(parsed.tls.as_ref().unwrap().mode, "off");

    let v3 = get_at(
        &s.router,
        "/v1/workloads/cart/mesh?format=3",
        Some(&good),
        &[],
    )
    .await;
    assert_eq!(v3.status, 400);
}

#[tokio::test]
async fn mtl_39_both_formats_return_503_until_pods_synced() {
    let s = build(Some(config(400, 100)), 10_000, false, false);
    // Sync every watch EXCEPT pods.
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
    s.hub.publish_now();

    let good = token("shop", "cart");
    for fmt in [1, 2] {
        let r = get_at(
            &s.router,
            &format!("/v1/workloads/cart/mesh?format={fmt}"),
            Some(&good),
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
        let r = get_at(
            &s.router,
            &format!("/v1/workloads/cart/mesh?format={fmt}"),
            Some(&good),
            &[],
        )
        .await;
        assert_eq!(r.status, 200, "format={fmt}");
    }
}

#[tokio::test]
async fn mtl_39_views_and_certificate_route_share_one_pod_watch() {
    let s = setup();
    let pod = crate::mesh::Pod::of(json!({
        "namespace": "shop",
        "name": "cart-7d9f8b6c4d-x2k9p",
        "uid": "u-shared",
        "creationTimestamp": "2026-12-27T00:00:00Z",
        "annotations": {"mimic.platform.io/mesh-application": "cart"},
        "labels": {"mimic.platform.io/mesh-tls": "1"}
    }));
    s.hub.feed_pods(Event::Init);
    s.hub.feed_pods(Event::InitApply(
        ("shop".into(), "cart-7d9f8b6c4d-x2k9p".into()),
        pod,
    ));
    s.hub.feed_pods(Event::InitDone);
    let mut sl = slice("shop", "cart", "cart-a", &["10.244.0.1"]);
    sl.endpoints[0].pod = Some(mimic_core::mesh::input::EndpointPod {
        name: "cart-7d9f8b6c4d-x2k9p".into(),
        uid: "u-shared".into(),
    });
    put_slice(&s.hub, sl);
    s.hub.publish_now();

    assert!(
        s.hub
            .pod("shop", "cart-7d9f8b6c4d-x2k9p", "u-shared")
            .is_some()
    );
    let v2 = get_at(
        &s.router,
        "/v1/workloads/cart/mesh?format=2",
        Some(&token("shop", "cart")),
        &[],
    )
    .await;
    assert_eq!(v2.status, 200);
    assert_eq!(
        view_of(&v2).identities.as_ref().unwrap()["shop"][&"10.244.0.1".parse().unwrap()],
        "cart"
    );
}
