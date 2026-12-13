//! #611 (`MAP-02`): POST / GET `/v1/workloads/{namespace}/{deployment}/assets`, CSRF guards,
//! re-redaction before pinning, immutability across later pushes, and bounds.

use axum::http::header;
use mimic_core::discovery::egress::{EgressSet, FORMAT};
use mimic_core::discovery::report::Via;
use mimic_core::discovery::scope::ScopeKey;

use super::*;
use crate::resources::ResourceCache;
use crate::store::sha256_hex;
use crate::workloads::WorkloadCache;

pub(super) fn store_with_cap(url: &str, max_assets: usize) -> Arc<Store> {
    let mut metrics = Metrics::new("controller", "test");
    Store::new(
        redis::Client::open(url).expect("a valid URL"),
        StoreConfig {
            ttl: Duration::from_secs(30 * DAY),
            limits: LIMITS,
            max_deployments: 50,
            max_assets,
        },
        StoreMetrics::register(metrics.registry_mut()),
    )
}

/// A store whose `MimicWorkload` cache has listed (no workload), as in a running controller.
fn synced_store(url: &str, max_assets: usize) -> Arc<Store> {
    let store = store_with_cap(url, max_assets);
    store.set_workloads(Arc::new(WorkloadCache::synced_with(&[])));
    store
}

fn app_with(store: &Arc<Store>, max_egress: usize) -> Router {
    router_full(
        store.clone(),
        UiMetrics::default(),
        ResourceCache::new(),
        None,
        max_egress,
        None,
    )
}

pub(super) async fn send(
    app: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> (u16, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:8080");
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let mut request = builder.body(Body::from(body)).unwrap();
    let peer: SocketAddr = "127.0.0.1:40000".parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let resp_headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, resp_headers, bytes)
}

pub(super) fn outbound_push(pod: &str, seq: u64, path: &str, secret_header: Option<&str>) -> Push {
    let mut report = Report::new(Some(pod.to_string()));
    let headers: Vec<(&str, &str)> = secret_header
        .map(|secret| vec![("x-pin-tenant", secret)])
        .unwrap_or_default();
    let obs = Observation {
        resp_headers: &headers,
        ..Default::default()
    };
    report.record_at(
        ScopeKey::Authority("api.example.com:80".to_string()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 80,
            method: "GET",
            path,
            status: 200,
            head_ms: 3,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: obs,
        },
    );
    let today = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / DAY);
    report.stamp(today);
    Push {
        pod: pod.to_string(),
        seq: Some(SeqId::parse(SESSION, seq).expect("valid seq")),
        json: report.to_json().expect("serialises"),
        is_final: false,
    }
}

#[tokio::test]
async fn map_02_post_and_get_assets_pin_list_cap_reredact_and_csrf() {
    let store = store_with_cap(&valkey_url(), 2);
    let workloads = Arc::new(WorkloadCache::synced_with(&[]));
    store.set_workloads(workloads.clone());
    let app = app_with(&store, 1 << 20);
    let ns = unique("map02u");

    // Empty / invalid names / inbound-only return 400 or 404.
    let (bad, _, _) = send(
        &app,
        Method::POST,
        &format!("/v1/workloads/{ns}/Bad/assets"),
        &[("content-type", "application/json")],
        Vec::new(),
    )
    .await;
    assert_eq!(bad, 400);

    let (empty_list, _, body) = send(
        &app,
        Method::GET,
        &format!("/v1/workloads/{ns}/pay/assets"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(empty_list, 200);
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed, serde_json::json!({ "assets": [] }));

    // Inbound-only deployment has no outbound data -> 404 on POST.
    seed(&store, &ns, "inbound-only", &["p1"]).await;
    let (missing, _, _) = send(
        &app,
        Method::POST,
        &format!("/v1/workloads/{ns}/inbound-only/assets"),
        &[("content-type", "application/json")],
        Vec::new(),
    )
    .await;
    assert_eq!(missing, 404);

    // Push outbound with custom header, then configure redact rule after push.
    store
        .push(
            &ns,
            "pay",
            outbound_push("pay-1", 1, "/v1/items", Some("CANARY-PIN-TENANT")),
        )
        .await
        .expect("outbound pushed");
    workloads.apply(&ns, "w1", "pay", vec![], vec!["x-pin-tenant".to_string()]);

    let route = format!("/v1/workloads/{ns}/pay/assets");

    // 415 without application/json.
    let (s415, _, _) = send(&app, Method::POST, &route, &[], Vec::new()).await;
    assert_eq!(s415, 415);
    let (s415_txt, _, _) = send(
        &app,
        Method::POST,
        &route,
        &[("content-type", "text/plain")],
        Vec::new(),
    )
    .await;
    assert_eq!(s415_txt, 415);

    // 403 on bad Origin or Sec-Fetch-Site.
    let (bad_origin, _, _) = send(
        &app,
        Method::POST,
        &route,
        &[
            ("content-type", "application/json"),
            ("origin", "https://evil.example"),
        ],
        Vec::new(),
    )
    .await;
    assert_eq!(bad_origin, 403);
    let (bad_fetch, _, _) = send(
        &app,
        Method::POST,
        &route,
        &[
            ("content-type", "application/json"),
            ("sec-fetch-site", "cross-site"),
        ],
        Vec::new(),
    )
    .await;
    assert_eq!(bad_fetch, 403);

    // 413 on > 1 KiB body; 400 on malformed JSON or non-empty JSON object.
    let (s413, _, _) = send(
        &app,
        Method::POST,
        &route,
        &[("content-type", "application/json")],
        vec![b' '; 1025],
    )
    .await;
    assert_eq!(s413, 413);
    let (s400_bad, _, _) = send(
        &app,
        Method::POST,
        &route,
        &[("content-type", "application/json")],
        b"{\"extra\":1}".to_vec(),
    )
    .await;
    assert_eq!(s400_bad, 400);

    // 405 preserves Allow: GET, HEAD, POST.
    let (s405, hdr405, _) = send(&app, Method::DELETE, &route, &[], Vec::new()).await;
    assert_eq!(s405, 405);
    let allow = hdr405
        .get(header::ALLOW)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(allow.contains("GET") && allow.contains("POST"));

    // Valid POST creates pinned asset (201) and applies re-redaction.
    let (s201, _, b201) = send(
        &app,
        Method::POST,
        &route,
        &[
            ("content-type", "application/json; charset=utf-8"),
            ("origin", "http://127.0.0.1:8080"),
            ("sec-fetch-site", "same-origin"),
        ],
        b"{}".to_vec(),
    )
    .await;
    assert_eq!(s201, 201);
    let created: Value = serde_json::from_slice(&b201).unwrap();
    let digest_1 = created["asset"].as_str().expect("digest").to_string();
    assert_eq!(digest_1.len(), 64);
    assert!(created["pinned_at"].as_str().is_some());
    let stored_1 = store
        .read_asset(&ns, "pay", &digest_1)
        .await
        .expect("read ok")
        .expect("asset stored");
    let stored_str = String::from_utf8(stored_1.clone()).unwrap();
    // Outbound request headers are all redacted at record time, so the canary rides a response
    // header: the default rules keep `x-pin-tenant`, only the rule added after the push redacts it.
    assert!(!stored_str.contains("CANARY-PIN-TENANT"));
    assert!(stored_str.contains(r#"["x-pin-tenant","mimic-secret"]"#));
    let parsed_set = EgressSet::from_json(&stored_str).expect("valid egress set");
    assert_eq!(parsed_set.format, FORMAT);
    assert_eq!(sha256_hex(&stored_1), digest_1);

    // Idempotent POST returns 200.
    let (s200, _, b200) = send(
        &app,
        Method::POST,
        &route,
        &[("content-type", "application/json")],
        Vec::new(),
    )
    .await;
    assert_eq!(s200, 200);
    let same: Value = serde_json::from_slice(&b200).unwrap();
    assert_eq!(same["asset"], created["asset"]);

    // Later push modifies :outbound, pinned asset 1 stays byte-identical.
    store
        .push(&ns, "pay", outbound_push("pay-1", 2, "/v2/other", None))
        .await
        .expect("second push");
    assert_eq!(
        store.read_asset(&ns, "pay", &digest_1).await,
        Ok(Some(stored_1.clone()))
    );

    // Second pin creates asset 2 (201); third push + pin hits cap 2 -> 507.
    let (s201_2, _, _) = send(
        &app,
        Method::POST,
        &route,
        &[("content-type", "application/json")],
        Vec::new(),
    )
    .await;
    assert_eq!(s201_2, 201);
    store
        .push(&ns, "pay", outbound_push("pay-1", 3, "/v3/more", None))
        .await
        .expect("third push");
    let (s507, _, _) = send(
        &app,
        Method::POST,
        &route,
        &[("content-type", "application/json")],
        Vec::new(),
    )
    .await;
    assert_eq!(s507, 507);

    // GET lists both live pinned assets.
    let (g200, _, gbody) = send(&app, Method::GET, &route, &[], Vec::new()).await;
    assert_eq!(g200, 200);
    let listed: Value = serde_json::from_slice(&gbody).unwrap();
    assert_eq!(listed["assets"].as_array().unwrap().len(), 2);

    // Tiny max_egress cap returns 507 on POST.
    let tight = app_with(&store, 8);
    let (s507_size, _, _) = send(
        &tight,
        Method::POST,
        &route,
        &[("content-type", "application/json")],
        Vec::new(),
    )
    .await;
    assert_eq!(s507_size, 507);
}

#[tokio::test]
async fn map_02_post_assets_acquires_render_slot_before_read_and_serialization() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let store = synced_store(&valkey_url(), 8);
    let ns = unique("map02sem");
    store
        .push(&ns, "pay", outbound_push("pay-1", 1, "/v1/items", None))
        .await
        .expect("outbound pushed");

    let entered = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(AtomicBool::new(true));
    let (entered_h, gate_h) = (entered.clone(), gate.clone());
    let hook: Hook = Arc::new(move || {
        entered_h.fetch_add(1, Ordering::SeqCst);
        while gate_h.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let app = router_with_hook(store.clone(), UiMetrics::default(), hook);

    // Fill both render slots (MAX_RENDERS = 2).
    let t1 = tokio::spawn({
        let (app, ns) = (app.clone(), ns.clone());
        async move {
            send(
                &app,
                Method::POST,
                &format!("/v1/workloads/{ns}/pay/assets"),
                &[("content-type", "application/json")],
                Vec::new(),
            )
            .await
            .0
        }
    });
    let t2 = tokio::spawn({
        let (app, ns) = (app.clone(), ns.clone());
        async move {
            send(
                &app,
                Method::POST,
                &format!("/v1/workloads/{ns}/pay/assets"),
                &[("content-type", "application/json")],
                Vec::new(),
            )
            .await
            .0
        }
    });
    while entered.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // 3rd POST for a different missing deployment cannot enter before a slot is free,
    // proving the semaphore is acquired BEFORE `stored_report` / `spawn_blocking`.
    let t3 = tokio::spawn({
        let (app, ns) = (app.clone(), ns.clone());
        async move {
            send(
                &app,
                Method::POST,
                &format!("/v1/workloads/{ns}/absent/assets"),
                &[("content-type", "application/json")],
                Vec::new(),
            )
            .await
            .0
        }
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!t3.is_finished());

    gate.store(false, Ordering::SeqCst);
    let r1 = t1.await.unwrap();
    let r2 = t2.await.unwrap();
    let r3 = t3.await.unwrap();
    assert!(matches!(r1, 200 | 201));
    assert!(matches!(r2, 200 | 201));
    assert_eq!(r3, 404);
}

#[tokio::test]
async fn map_02_post_on_an_already_pinned_asset_returns_the_stored_pin_time() {
    let store = synced_store(&valkey_url(), 2);
    let app = app_with(&store, 1 << 20);
    let ns = unique("map02t");
    store
        .push(&ns, "pay", outbound_push("pay-1", 1, "/v1/items", None))
        .await
        .expect("outbound pushed");
    let route = format!("/v1/workloads/{ns}/pay/assets");
    let post = || {
        send(
            &app,
            Method::POST,
            &route,
            &[("content-type", "application/json")],
            Vec::new(),
        )
    };

    let (created, _, body) = post().await;
    assert_eq!(created, 201);
    let digest = serde_json::from_slice::<Value>(&body).unwrap()["asset"]
        .as_str()
        .expect("digest")
        .to_string();

    // Move the pin time into the past: only the stored score can answer with it.
    let k = keys(&ns, "pay").expect("valid keys");
    let _: i64 = redis::cmd("ZADD")
        .arg(&k.assets)
        .arg(1500)
        .arg(&digest)
        .query_async(&mut connection().await)
        .await
        .unwrap();

    let (again, _, body) = post().await;
    assert_eq!(again, 200);
    let again: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(again["asset"], digest);
    assert_eq!(again["pinned_at"], "1970-01-01T00:00:01.5Z");
    let (_, _, listed) = send(&app, Method::GET, &route, &[], Vec::new()).await;
    let listed: Value = serde_json::from_slice(&listed).unwrap();
    assert_eq!(listed["assets"][0]["pinned_at"], again["pinned_at"]);
}

#[tokio::test]
async fn map_02_post_assets_writes_one_info_audit_line_per_pin() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = synced_store(&valkey_url(), 2);
    let app = app_with(&store, 1 << 20);
    let ns = unique("map02a");
    store
        .push(&ns, "pay", outbound_push("pay-1", 1, "/v1/items", None))
        .await
        .expect("outbound pushed");
    let route = format!("/v1/workloads/{ns}/pay/assets");
    let mut digest = String::new();
    for want in [201, 200] {
        let (status, _, body) = send(
            &app,
            Method::POST,
            &route,
            &[("content-type", "application/json")],
            Vec::new(),
        )
        .await;
        assert_eq!(status, want);
        digest = serde_json::from_slice::<Value>(&body).unwrap()["asset"]
            .as_str()
            .expect("digest")
            .to_string();
    }

    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let audit: Vec<Value> = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|l| l["message"] == "mock asset pinned" && l["namespace"] == ns.as_str())
        .collect();
    assert_eq!(audit.len(), 2, "{audit:#?}");
    for (line, outcome) in audit.iter().zip(["created", "exists"]) {
        assert_eq!(line["level"], "INFO");
        assert_eq!(line["deployment"], "pay");
        assert_eq!(line["asset"], digest.as_str());
        assert_eq!(line["outcome"], outcome);
        assert!(!line.to_string().contains("/v1/items"), "no asset content");
    }
}

#[tokio::test]
async fn map_02_post_assets_with_an_unreadable_outbound_is_a_500_with_one_error_line() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = synced_store(&valkey_url(), 2);
    let app = app_with(&store, 1 << 20);
    let ns = unique("map02u");
    store
        .push(&ns, "pay", outbound_push("pay-1", 1, "/v1/items", None))
        .await
        .expect("outbound pushed");
    let k = keys(&ns, "pay").expect("valid keys");
    let _: () = redis::cmd("SET")
        .arg(&k.outbound)
        .arg("{\"version\":2,\"bogus\":1}")
        .query_async(&mut connection().await)
        .await
        .unwrap();

    let (status, _, _) = send(
        &app,
        Method::POST,
        &format!("/v1/workloads/{ns}/pay/assets"),
        &[("content-type", "application/json")],
        Vec::new(),
    )
    .await;
    assert_eq!(status, 500);

    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let errors: Vec<Value> = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|l| l["level"] == "ERROR" && l["namespace"] == ns.as_str())
        .collect();
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0]["message"], "stored report unreadable");
    assert_eq!(errors[0]["key"], "outbound");
    assert_eq!(errors[0]["deployment"], "pay");
    assert!(store.list_assets(&ns, "pay").await.unwrap().is_empty());
}

#[tokio::test]
async fn map_02_an_unsynced_cache_refuses_the_pin_with_503() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 2);
    let workloads = Arc::new(WorkloadCache::new());
    store.set_workloads(workloads.clone());
    let app = app_with(&store, 1 << 20);
    let ns = unique("map02n");
    store
        .push(
            &ns,
            "pay",
            outbound_push("pay-1", 1, "/v1/items", Some("CANARY-PIN-TENANT")),
        )
        .await
        .expect("outbound pushed");
    workloads.apply(&ns, "w1", "pay", vec![], vec!["x-pin-tenant".to_string()]);
    assert!(!workloads.is_synced());
    let route = format!("/v1/workloads/{ns}/pay/assets");
    let pin = || {
        send(
            &app,
            Method::POST,
            &route,
            &[("content-type", "application/json")],
            Vec::new(),
        )
    };
    let (status, _, body) = pin().await;
    assert_eq!(status, 503);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        serde_json::json!({"error": "not_synced"})
    );
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let lines = |message: &str| -> Vec<Value> {
        raw.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|l| l["message"] == message && l["namespace"] == ns.as_str())
            .collect()
    };
    let warns = lines("mock asset pin refused");
    assert_eq!(warns.len(), 1, "{warns:#?}");
    assert_eq!(warns[0]["level"], "WARN");
    assert_eq!(warns[0]["deployment"], "pay");
    assert_eq!(warns[0]["reason"], "not_synced");
    assert!(lines("mock asset pinned").is_empty());
    // No pin was written.
    let k = keys(&ns, "pay").expect("valid keys");
    let count: i64 = redis::cmd("ZCARD")
        .arg(&k.assets)
        .query_async(&mut connection().await)
        .await
        .unwrap();
    assert_eq!(count, 0);
    // Once the cache has listed, the same pin works, with the name redacted.
    workloads.replace([(
        ns.clone(),
        "w1".to_string(),
        "pay".to_string(),
        vec![],
        vec!["x-pin-tenant".to_string()],
    )]);
    let (status, _, _) = pin().await;
    assert_eq!(status, 201);
}

fn unsynced_app(store: &Arc<Store>, hook: Option<Hook>) -> Router {
    store.set_workloads(Arc::new(WorkloadCache::new()));
    match hook {
        Some(hook) => router_with_hook(store.clone(), UiMetrics::default(), hook),
        None => app_with(store, 1 << 20),
    }
}

#[tokio::test]
async fn map_02_an_unsynced_pin_checks_content_type_and_body_before_the_gate() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 2);
    let app = unsynced_app(&store, None);
    let ns = unique("map02o");
    let route = format!("/v1/workloads/{ns}/pay/assets");
    let (media, _, _) = send(
        &app,
        Method::POST,
        &route,
        &[("content-type", "text/plain")],
        Vec::new(),
    )
    .await;
    assert_eq!(media, 415);
    let (large, _, _) = send(
        &app,
        Method::POST,
        &route,
        &[("content-type", "application/json")],
        vec![b' '; 2048],
    )
    .await;
    assert_eq!(large, 413);
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let refused = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|l| l["message"] == "mock asset pin refused" && l["namespace"] == ns.as_str())
        .count();
    assert_eq!(refused, 0, "the gate comes after the request checks");
}

#[tokio::test]
async fn map_02_an_unsynced_pin_is_refused_while_both_render_slots_are_held() {
    use std::sync::atomic::Ordering;
    let store = store_with_cap(&valkey_url(), 2);
    let (hook, entered, release) = gate();
    let app = unsynced_app(&store, Some(hook));
    let ns = unique("map02h");
    seed(&store, &ns, "front", &["front-1"]).await;
    // Two GET renders hold both slots (MAX_RENDERS = 2); they do not need the cache.
    let path = format!("/v1/workloads/{ns}/front/openapi/inbound-80");
    let held: Vec<_> = (0..2)
        .map(|_| {
            let (app, path) = (app.clone(), path.clone());
            tokio::spawn(async move { fetch(&app, &path).await.status })
        })
        .collect();
    until("two renders", || entered.load(Ordering::SeqCst) == 2).await;
    let pin = tokio::time::timeout(
        Duration::from_secs(3),
        send(
            &app,
            Method::POST,
            &format!("/v1/workloads/{ns}/pay/assets"),
            &[("content-type", "application/json")],
            Vec::new(),
        ),
    )
    .await;
    // Free the slots before any assertion, so a failure cannot leave a render blocked.
    release();
    release();
    for task in held {
        assert_eq!(task.await.unwrap(), 200);
    }
    let (status, _, body) = pin.expect("the pin is refused without waiting for a render slot");
    assert_eq!(status, 503);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        serde_json::json!({"error": "not_synced"})
    );
}
