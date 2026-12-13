//! #709 (`AEX-03`, `AEX-04`): `GET` and `HEAD` `/v1/workloads/{namespace}/{deployment}/assets/{sha256}`
//! export a pinned asset as a `mimic-asset/1` file.

use axum::http::header;
use mimic_core::asset::AssetFile;

use super::assets::{outbound_push, send, store_with_cap};
use super::*;
use crate::resources::ResourceCache;
use crate::workloads::WorkloadCache;

/// A cache that has listed the `MimicWorkload`s: export refuses before that (#727).
fn synced() -> Arc<WorkloadCache> {
    let cache = Arc::new(WorkloadCache::new());
    cache.replace(std::iter::empty());
    cache
}

/// A value that no answer and no log line may hold.
const CANARY: &str = "CANARY-EXPORT-TENANT";

fn app_env(store: &Arc<Store>, metrics: UiMetrics, environment: Option<&str>) -> Router {
    router_full(
        store.clone(),
        metrics,
        ResourceCache::new(),
        None,
        1 << 20,
        environment.map(str::to_string),
    )
}

fn app(store: &Arc<Store>) -> Router {
    app_env(store, UiMetrics::default(), None)
}

/// Pushes one outbound exchange whose response header `x-pin-tenant` holds the canary.
async fn push(store: &Arc<Store>, ns: &str, seq: u64) {
    store
        .push(
            ns,
            "pay",
            outbound_push("pay-1", seq, "/v1/items", Some(CANARY)),
        )
        .await
        .expect("outbound pushed");
}

async fn pin(app: &Router, ns: &str) -> String {
    let (status, _, body) = send(
        app,
        Method::POST,
        &format!("/v1/workloads/{ns}/pay/assets"),
        &[("content-type", "application/json")],
        Vec::new(),
    )
    .await;
    assert!(matches!(status, 200 | 201));
    serde_json::from_slice::<Value>(&body).unwrap()["asset"]
        .as_str()
        .expect("digest")
        .to_string()
}

fn export_path(ns: &str, digest: &str) -> String {
    format!("/v1/workloads/{ns}/pay/assets/{digest}")
}

async fn export(app: &Router, method: Method, ns: &str, digest: &str) -> (u16, HeaderMap, Vec<u8>) {
    send(app, method, &export_path(ns, digest), &[], Vec::new()).await
}

fn lines(capture: &crate::webhook::tests::Capture, message: &str, ns: &str) -> Vec<Value> {
    String::from_utf8(capture.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|l| l["message"] == message && l["namespace"] == ns)
        .collect()
}

#[tokio::test]
async fn aex_03_get_answers_the_asset_file_of_a_pinned_asset() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    store.set_workloads(synced());
    let app = app(&store);
    let ns = unique("aex03a");
    push(&store, &ns, 1).await;
    let digest = pin(&app, &ns).await;
    let stored = store
        .read_asset(&ns, "pay", &digest)
        .await
        .unwrap()
        .expect("asset stored");
    let pinned_ms = store.list_assets(&ns, "pay").await.unwrap()[0].pinned_at_ms;

    let (status, headers, body) = export(&app, Method::GET, &ns, &digest).await;
    assert_eq!(status, 200);
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        format!(
            "attachment; filename=\"pay-{}.mimic-asset.json\"",
            &digest[..12]
        )
        .as_str()
    );
    let text = String::from_utf8(body.clone()).unwrap();
    let file = AssetFile::from_json(&text, usize::MAX).expect("an asset file");
    assert_eq!(file.bytes.as_bytes(), stored.as_slice());
    assert_eq!(file.asset, digest);
    assert_eq!(file.source.namespace, ns);
    assert_eq!(file.source.deployment, "pay");
    assert_eq!(file.source.environment, None);
    // The score of `:assets`, in the UTC millisecond form that `from_json` writes.
    let raw: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(raw["source"]["pinned_at"], file.source.pinned_at.as_str());
    let at = time::OffsetDateTime::parse(
        &file.source.pinned_at,
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert_eq!(at.unix_timestamp_nanos() / 1_000_000, i128::from(pinned_ms));
    assert!(file.source.pinned_at.ends_with('Z') && file.source.pinned_at.len() == 24);
    // The bytes of the set are in the file as they are stored.
    assert!(text.contains(&format!("\"set\":{}", file.bytes)));
    assert!(!text.contains("environment"));

    let logged = lines(&capture, "mock asset exported", &ns);
    assert_eq!(logged.len(), 1, "{logged:#?}");
    assert_eq!(logged[0]["level"], "INFO");
    assert_eq!(logged[0]["deployment"], "pay");
    assert_eq!(logged[0]["asset"], digest.as_str());
    assert_eq!(logged[0]["bytes"], stored.len());
    assert!(!logged[0].to_string().contains("/v1/items"));
}

#[tokio::test]
async fn aex_03_head_answers_the_headers_of_get_with_no_body_and_no_log_line() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    store.set_workloads(synced());
    let app = app(&store);
    let ns = unique("aex03h");
    push(&store, &ns, 1).await;
    let digest = pin(&app, &ns).await;

    let (status, headers, body) = export(&app, Method::GET, &ns, &digest).await;
    let (head_status, head_headers, head_body) = export(&app, Method::HEAD, &ns, &digest).await;
    assert_eq!((status, head_status), (200, 200));
    assert!(!body.is_empty() && head_body.is_empty());
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_DISPOSITION,
        header::CONTENT_LENGTH,
    ] {
        assert_eq!(headers[&name], head_headers[&name]);
    }
    assert_eq!(lines(&capture, "mock asset exported", &ns).len(), 1);
}

#[tokio::test]
async fn aex_03_the_source_has_the_environment_of_the_controller() {
    let store = store_with_cap(&valkey_url(), 8);
    store.set_workloads(synced());
    let ns = unique("aex03e");
    push(&store, &ns, 1).await;
    let app = app_env(&store, UiMetrics::default(), Some("prod"));
    let digest = pin(&app, &ns).await;
    let (_, _, body) = export(&app, Method::GET, &ns, &digest).await;
    let raw: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(raw["source"]["environment"], "prod");
    let file = AssetFile::from_json(std::str::from_utf8(&body).unwrap(), usize::MAX).unwrap();
    assert_eq!(file.source.environment.as_deref(), Some("prod"));
}

#[tokio::test]
async fn aex_03_refuses_a_bad_digest_and_an_absent_asset() {
    let store = store_with_cap(&valkey_url(), 8);
    store.set_workloads(synced());
    let app = app(&store);
    let ns = unique("aex03b");
    push(&store, &ns, 1).await;
    let digest = pin(&app, &ns).await;
    for bad in [
        "abc".to_string(),
        digest.to_uppercase(),
        format!("{digest}0"),
        "g".repeat(64),
    ] {
        let (status, _, _) = export(&app, Method::GET, &ns, &bad).await;
        assert_eq!(status, 400, "{bad}");
    }
    let (status, _, _) = send(
        &app,
        Method::GET,
        &format!("/v1/workloads/{ns}/Bad/assets/{digest}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(status, 400);
    // Well formed, not a member of `:assets`.
    let other = "0".repeat(64);
    let (status, _, body) = export(&app, Method::GET, &ns, &other).await;
    assert_eq!(status, 404);
    assert!(body.is_empty());
    // A member of `:assets` whose key is missing.
    let k = keys(&ns, "pay").unwrap();
    let _: () = redis::cmd("ZADD")
        .arg(&k.assets)
        .arg(1)
        .arg(&other)
        .query_async(&mut connection().await)
        .await
        .unwrap();
    let (status, _, _) = export(&app, Method::GET, &ns, &other).await;
    assert_eq!(status, 404);
    // A key that `:assets` does not list.
    let _: () = redis::cmd("DEL")
        .arg(&k.assets)
        .query_async(&mut connection().await)
        .await
        .unwrap();
    let (status, _, _) = export(&app, Method::GET, &ns, &digest).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn aex_03_changed_stored_bytes_are_a_500_with_one_error_line_and_no_asset_byte() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    store.set_workloads(synced());
    let app = app(&store);
    let ns = unique("aex03t");
    push(&store, &ns, 1).await;
    let digest = pin(&app, &ns).await;
    let k = keys(&ns, "pay").unwrap();
    let _: () = redis::cmd("SET")
        .arg(k.asset(&digest))
        .arg("{\"authorities\":{},\"format\":2}")
        .query_async(&mut connection().await)
        .await
        .unwrap();
    for method in [Method::GET, Method::HEAD] {
        let (status, _, body) = export(&app, method, &ns, &digest).await;
        assert_eq!(status, 500);
        assert!(body.is_empty());
    }
    let errors = lines(&capture, "pinned mock asset unreadable", &ns);
    assert_eq!(errors.len(), 2, "{errors:#?}");
    assert_eq!(errors[0]["level"], "ERROR");
    assert_eq!(errors[0]["deployment"], "pay");
    assert_eq!(errors[0]["asset"], digest.as_str());
    assert!(lines(&capture, "mock asset exported", &ns).is_empty());
}

#[tokio::test]
async fn aex_03_valkey_stopped_is_a_503() {
    let store = store_with_cap("redis://127.0.0.1:1", 8);
    store.set_workloads(synced());
    let app = app(&store);
    let (status, _, body) = export(&app, Method::GET, "shop", &"a".repeat(64)).await;
    assert_eq!(status, 503);
    // Not the refusal of an unsynced cache.
    assert!(body.is_empty());
}

#[tokio::test]
async fn aex_03_a_name_added_after_the_pin_is_a_422_with_one_warn_line_and_no_value() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let workloads = synced();
    store.set_workloads(workloads.clone());
    let app = app(&store);
    let ns = unique("aex03r");
    push(&store, &ns, 1).await;
    let digest = pin(&app, &ns).await;
    let (status, _, _) = export(&app, Method::GET, &ns, &digest).await;
    assert_eq!(status, 200);

    workloads.apply(&ns, "w1", "pay", vec![], vec!["x-pin-tenant".to_string()]);
    for method in [Method::GET, Method::HEAD] {
        let (status, _, body) = export(&app, method.clone(), &ns, &digest).await;
        assert_eq!(status, 422);
        if method == Method::GET {
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                serde_json::json!({"error": "redaction", "class": "sample"})
            );
        }
        assert!(!String::from_utf8_lossy(&body).contains(CANARY));
    }
    let warns = lines(&capture, "mock asset export refused", &ns);
    assert_eq!(warns.len(), 2, "{warns:#?}");
    assert_eq!(warns[0]["level"], "WARN");
    assert_eq!(warns[0]["deployment"], "pay");
    assert_eq!(warns[0]["asset"], digest.as_str());
    assert_eq!(warns[0]["reason"], "redaction");
    assert_eq!(warns[0]["class"], "sample");
    let all = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(!all.contains(CANARY));
    assert_eq!(lines(&capture, "mock asset exported", &ns).len(), 1);

    // A new pin applies the current redaction: its export answers 200.
    push(&store, &ns, 2).await;
    let fresh = pin(&app, &ns).await;
    assert_ne!(fresh, digest);
    let (status, _, body) = export(&app, Method::GET, &ns, &fresh).await;
    assert_eq!(status, 200);
    assert!(!String::from_utf8_lossy(&body).contains(CANARY));
}

#[tokio::test]
async fn aex_03_a_canary_in_a_sample_is_in_no_log_line() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    store.set_workloads(synced());
    let app = app(&store);
    let ns = unique("aex03c");
    push(&store, &ns, 1).await;
    let digest = pin(&app, &ns).await;
    let (status, _, body) = export(&app, Method::GET, &ns, &digest).await;
    assert_eq!(status, 200);
    // The canary rides a response header that the default rules keep, so the file holds it.
    assert!(String::from_utf8_lossy(&body).contains(CANARY));
    let all = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(!all.contains(CANARY));
}

#[tokio::test]
async fn aex_03_a_foreign_host_is_a_403_and_patch_a_405_with_the_allow_header() {
    let store = store_with_cap(&valkey_url(), 8);
    store.set_workloads(synced());
    let app = app(&store);
    let ns = unique("aex03m");
    push(&store, &ns, 1).await;
    let digest = pin(&app, &ns).await;
    let mut request = Request::builder()
        .uri(export_path(&ns, &digest))
        .header("host", "evil.example")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:40000".parse::<SocketAddr>().unwrap(),
    ));
    let status = app
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(status, 403);
    let (status, headers, _) = export(&app, Method::PATCH, &ns, &digest).await;
    assert_eq!(status, 405);
    assert_eq!(headers[header::ALLOW], "GET, HEAD, PUT");
}

#[tokio::test]
async fn aex_03_the_transfers_counter_counts_each_answer_by_result() {
    let store = store_with_cap(&valkey_url(), 8);
    let workloads = synced();
    store.set_workloads(workloads.clone());
    let mut metrics = Metrics::new("controller", "test");
    let ui = UiMetrics::register(metrics.registry_mut());
    let app = app_env(&store, ui.clone(), None);
    let ns = unique("aex03n");
    push(&store, &ns, 1).await;
    let digest = pin(&app, &ns).await;
    let k = keys(&ns, "pay").unwrap();
    export(&app, Method::GET, &ns, &digest).await;
    export(&app, Method::HEAD, &ns, &digest).await;
    export(&app, Method::GET, &ns, &"0".repeat(64)).await;
    // A bad digest is not counted.
    export(&app, Method::GET, &ns, "bad").await;
    workloads.apply(&ns, "w1", "pay", vec![], vec!["x-pin-tenant".to_string()]);
    export(&app, Method::GET, &ns, &digest).await;
    workloads.apply(&ns, "w1", "pay", vec![], vec![]);
    let _: () = redis::cmd("SET")
        .arg(k.asset(&digest))
        .arg("x")
        .query_async(&mut connection().await)
        .await
        .unwrap();
    export(&app, Method::GET, &ns, &digest).await;
    let down = store_with_cap("redis://127.0.0.1:1", 8);
    down.set_workloads(synced());
    let dead = app_env(&down, ui, None);
    export(&dead, Method::GET, &ns, &digest).await;
    let text = metrics.encode();
    let count = |result: &str| {
        let series =
            format!("mimic_asset_transfers_total{{direction=\"export\",result=\"{result}\"}} ");
        text.lines()
            .find_map(|l| l.strip_prefix(series.as_str()))
            .map(str::to_string)
    };
    // The bad digest adds no series: the five counts below are all of them.
    assert_eq!(
        text.lines()
            .filter(|l| l.starts_with("mimic_asset_transfers_total{"))
            .count(),
        5
    );
    for (result, want) in [
        ("ok", "2"),
        ("not_found", "1"),
        ("redaction", "1"),
        ("unreadable", "1"),
        ("unavailable", "1"),
    ] {
        assert_eq!(count(result).as_deref(), Some(want), "{result}");
    }
}

#[tokio::test]
async fn aex_03_the_redaction_check_runs_on_a_blocking_thread_with_a_render_permit() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let store = store_with_cap(&valkey_url(), 8);
    store.set_workloads(synced());
    let ns = unique("aex03p");
    push(&store, &ns, 1).await;
    let digest = pin(&app(&store), &ns).await;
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
    let held: Vec<_> = [Method::HEAD, Method::HEAD]
        .into_iter()
        .map(|method| {
            let (app, ns, digest) = (app.clone(), ns.clone(), digest.clone());
            tokio::spawn(async move { export(&app, method, &ns, &digest).await.0 })
        })
        .collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while entered.load(Ordering::SeqCst) < 2 {
        assert!(std::time::Instant::now() < deadline, "two renders not held");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Both permits are held: a third export waits for one.
    let third = tokio::spawn({
        let (app, ns, digest) = (app.clone(), ns.clone(), digest.clone());
        async move { export(&app, Method::GET, &ns, &digest).await.0 }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!third.is_finished());
    assert_eq!(entered.load(Ordering::SeqCst), 2);
    gate.store(false, Ordering::SeqCst);
    for task in held {
        assert_eq!(task.await.unwrap(), 200);
    }
    assert_eq!(third.await.unwrap(), 200);
}

#[tokio::test]
async fn aex_03_an_unsynced_cache_refuses_the_export_with_503() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let workloads = Arc::new(WorkloadCache::new());
    store.set_workloads(workloads.clone());
    let mut metrics = Metrics::new("controller", "test");
    let app = app_env(&store, UiMetrics::register(metrics.registry_mut()), None);
    let ns = unique("aex03s");
    push(&store, &ns, 1).await;
    // The pin refuses while the cache is unsynced (#731): pin through a store whose cache has listed.
    let pinner = store_with_cap(&valkey_url(), 8);
    pinner.set_workloads(Arc::new(WorkloadCache::synced_with(&[])));
    let digest = pin(&app_env(&pinner, UiMetrics::default(), None), &ns).await;
    workloads.apply(&ns, "w1", "pay", vec![], vec!["x-pin-tenant".to_string()]);
    assert!(!workloads.is_synced());
    for method in [Method::GET, Method::HEAD] {
        let (status, _, body) = export(&app, method.clone(), &ns, &digest).await;
        assert_eq!(status, 503);
        if method == Method::GET {
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                serde_json::json!({"error": "not_synced"})
            );
        }
    }
    let warns = lines(&capture, "mock asset export refused", &ns);
    assert_eq!(warns.len(), 2, "{warns:#?}");
    assert_eq!(warns[0]["level"], "WARN");
    assert_eq!(warns[0]["deployment"], "pay");
    assert_eq!(warns[0]["asset"], digest.as_str());
    assert_eq!(warns[0]["reason"], "not_synced");
    assert!(lines(&capture, "mock asset exported", &ns).is_empty());
    let text = metrics.encode();
    assert!(
        text.contains("mimic_asset_transfers_total{direction=\"export\",result=\"not_synced\"} 2")
    );
    // Once the cache has listed, the same export answers 422: the name is now known.
    workloads.replace([(
        ns.clone(),
        "w1".to_string(),
        "pay".to_string(),
        vec![],
        vec!["x-pin-tenant".to_string()],
    )]);
    let (status, _, _) = export(&app, Method::GET, &ns, &digest).await;
    assert_eq!(status, 422);
}

#[tokio::test]
async fn aex_03_a_panic_in_the_check_is_a_500_with_one_error_line_and_no_value() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    store.set_workloads(synced());
    let ns = unique("aex03x");
    push(&store, &ns, 1).await;
    let digest = pin(&app(&store), &ns).await;
    let hook: Hook = Arc::new(|| panic!("hook"));
    let app = router_with_hook(store.clone(), UiMetrics::default(), hook);
    let (status, _, body) = export(&app, Method::GET, &ns, &digest).await;
    assert_eq!(status, 500);
    assert!(body.is_empty());
    let errors = lines(&capture, "mock asset export failed", &ns);
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0]["level"], "ERROR");
    assert_eq!(errors[0]["asset"], digest.as_str());
}
