//! AIM-02 (#709): the checks of `PUT /v1/workloads/{namespace}/{deployment}/assets/{sha256}`
//! (spec §7.5), in their order. The deadline cases run on tokio's paused clock.
//!
//! The read API has no client of the API server: the gate reads the `MimicWorkload` cache only,
//! so no case can send a request to an API server.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Extension;
use bytes::Bytes;
use futures::channel::mpsc;
use mimic_core::asset::{AssetFile, Source};
use mimic_core::discovery::egress::{EgressSet, FORMAT};
use mimic_core::discovery::report::Via;
use mimic_core::discovery::scope::ScopeKey;
use mimic_core::mock::MockSettings;

use super::*;
use crate::resources::ResourceCache;
use crate::store::sha256_hex;
use crate::ui::asset_import::{IDLE, Import, total_deadline};
use crate::workloads::WorkloadCache;

/// `MIMIC_SIDECAR_API_MAX_EGRESS` of these tests: the body cap is 128 KiB.
const MAX_EGRESS: usize = 64 * 1024;
const CAP: usize = MAX_EGRESS + 64 * 1024;
/// A value under a name that `dev/pay` redacts and `prod/pay` does not.
const TENANT: &str = "acme-tenant-7781";
const REDACTED_NAME: &str = "x-pin-tenant";

fn store_with_cap(url: &str, max_assets: usize) -> Arc<Store> {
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

/// The router with import on or off, and its metrics.
fn import_app(store: &Arc<Store>, enabled: bool, max_egress: usize) -> (Router, Metrics) {
    let mut metrics = Metrics::new("controller", "test");
    let ui = UiMetrics::register(metrics.registry_mut());
    let app = router_full(
        store.clone(),
        ui,
        ResourceCache::new(),
        None,
        max_egress,
        None,
    )
    .layer(Extension(Import::new(enabled)));
    (app, metrics)
}

/// A synced cache with one `MimicWorkload` of `ns/pay` per entry: `Some(b)` sets
/// `spec.mock.assetImport: b`, `None` leaves it out. `redact` is the `spec.discovery.redact` of each.
fn gate(ns: &str, imports: &[Option<bool>], redact: &[&str]) -> Arc<WorkloadCache> {
    let names: Vec<String> = (0..imports.len()).map(|i| format!("w{i}")).collect();
    let items: Vec<crate::workloads::TestWorkload> = names
        .iter()
        .map(|name| (ns, name.as_str(), "pay", &[][..], redact))
        .collect();
    let cache = Arc::new(WorkloadCache::synced_with_settings(&items));
    for (name, import) in names.iter().zip(imports) {
        if let Some(on) = import {
            set_import(&cache, ns, name, *on);
        }
    }
    cache
}

fn set_import(cache: &WorkloadCache, ns: &str, name: &str, on: bool) {
    cache.set_mock(
        ns,
        name,
        MockSettings {
            discovery: true,
            asset_import: on,
            ..MockSettings::default()
        },
    );
}

/// The asset file that the export of `prod/pay` gives: the pinned set of one outbound
/// exchange, whose answer has a `x-pin-tenant` header when `tenant` is set.
fn exported(tenant: bool) -> (String, Vec<u8>) {
    let mut report = Report::new(Some("pay-1".to_string()));
    let headers: Vec<(&str, &str)> = if tenant {
        vec![(REDACTED_NAME, TENANT)]
    } else {
        Vec::new()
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
            path: "/v1/items",
            status: 200,
            head_ms: 3,
            host: None,
            grpc: false,
            observation: Observation {
                resp_headers: &headers,
                ..Default::default()
            },
        },
    );
    let set = EgressSet::project_as(&report, FORMAT).to_json().unwrap();
    let source = Source {
        deployment: "pay".to_string(),
        environment: Some("prod".to_string()),
        namespace: "prod".to_string(),
        pinned_at: "2026-12-09T10:00:00.000Z".to_string(),
    };
    (
        sha256_hex(set.as_bytes()),
        AssetFile::to_json(set.as_bytes(), &source),
    )
}

fn path(ns: &str, digest: &str) -> String {
    format!("/v1/workloads/{ns}/pay/assets/{digest}")
}

struct Answer {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn error(&self) -> Value {
        serde_json::from_slice::<Value>(&self.body).map_or(Value::Null, |v| v["error"].clone())
    }
}

const JSON: (&str, &str) = ("content-type", "application/json");

async fn request(
    app: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Body,
) -> Answer {
    let mut builder = Request::builder().method(method).uri(path);
    if !headers.iter().any(|(k, _)| *k == "host") {
        builder = builder.header("host", "127.0.0.1:8080");
    }
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let mut request = builder.body(body).unwrap();
    let peer: SocketAddr = "127.0.0.1:40000".parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    Answer {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn put(app: &Router, path: &str, headers: &[(&str, &str)], body: Body) -> Answer {
    request(app, Method::PUT, path, headers, body).await
}

/// A body of `chunks` that counts the bytes the controller pulls from it.
fn counted(chunks: Vec<Vec<u8>>) -> (Body, Arc<AtomicUsize>) {
    let read = Arc::new(AtomicUsize::new(0));
    let seen = read.clone();
    let stream = futures::stream::iter(chunks).map(move |chunk| {
        seen.fetch_add(chunk.len(), Ordering::SeqCst);
        Ok::<_, std::io::Error>(Bytes::from(chunk))
    });
    (Body::from_stream(stream), read)
}

/// A body that the test holds open: it ends when the sender is dropped. Counts the bytes pulled.
fn held() -> (mpsc::UnboundedSender<Vec<u8>>, Body, Arc<AtomicUsize>) {
    let (tx, rx) = mpsc::unbounded::<Vec<u8>>();
    let read = Arc::new(AtomicUsize::new(0));
    let seen = read.clone();
    let stream = rx.map(move |chunk| {
        seen.fetch_add(chunk.len(), Ordering::SeqCst);
        Ok::<_, std::io::Error>(Bytes::from(chunk))
    });
    (tx, Body::from_stream(stream), read)
}

/// The WARN lines `mock asset import refused` of `ns`, by reason.
fn warns(capture: &crate::webhook::tests::Capture, ns: &str) -> Vec<String> {
    lines(capture)
        .into_iter()
        .filter(|v| {
            v["level"] == "WARN"
                && v["message"] == "mock asset import refused"
                && v["namespace"] == ns
                && v["deployment"] == "pay"
        })
        .map(|v| v["reason"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn lines(capture: &crate::webhook::tests::Capture) -> Vec<Value> {
    String::from_utf8(capture.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

/// `mimic_asset_transfers_total{direction="import",result}`.
fn transfers(metrics: &Metrics, result: &str) -> u64 {
    let series =
        format!("mimic_asset_transfers_total{{direction=\"import\",result=\"{result}\"}} ");
    metrics
        .encode()
        .lines()
        .find_map(|l| l.strip_prefix(series.as_str()))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// The keys of `ns/pay` in Valkey, sorted (`KEYS` gives no stable order).
async fn keys_of(ns: &str) -> Vec<String> {
    let mut conn = connection().await;
    let mut keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("mimic:v1:{{{ns}/pay}}*"))
        .query_async(&mut conn)
        .await
        .unwrap();
    keys.sort();
    keys
}

/// Polls `done` until it holds, for at most 10 s.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..2000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{what}");
}

#[tokio::test]
async fn aim_02_host_and_method_refusals_are_counted_without_a_warn() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let ns = unique("aim02h");
    store.set_workloads(gate(&ns, &[Some(true)], &[]));
    let (app, metrics) = import_app(&store, true, MAX_EGRESS);
    let (digest, file) = exported(false);

    let evil = put(
        &app,
        &path(&ns, &digest),
        &[("host", "evil.example"), JSON],
        Body::from(file.clone()),
    )
    .await;
    assert_eq!(evil.status, 403);
    assert_eq!(transfers(&metrics, "host"), 1);

    let patch = request(
        &app,
        Method::PATCH,
        &path(&ns, &digest),
        &[JSON],
        Body::from(file),
    )
    .await;
    assert_eq!(patch.status, 405);
    assert_eq!(
        patch.headers.get(header::ALLOW).unwrap(),
        "GET, HEAD, PUT",
        "the Allow of the asset file route"
    );
    assert_eq!(transfers(&metrics, "method"), 1);
    assert!(
        warns(&capture, &ns).is_empty(),
        "a host or method refusal logs"
    );
    assert!(keys_of(&ns).await.is_empty());
}

#[tokio::test]
async fn aim_02_a_bad_name_or_digest_is_400_without_a_warn_or_a_count() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let ns = unique("aim02n");
    store.set_workloads(gate(&ns, &[Some(true)], &[]));
    let (app, metrics) = import_app(&store, true, MAX_EGRESS);
    let (digest, file) = exported(false);
    for target in [
        format!("/v1/workloads/{ns}/Pay/assets/{digest}"),
        path(&ns, &digest.to_uppercase()),
        path(&ns, &digest[..63]),
    ] {
        let answer = put(&app, &target, &[JSON], Body::from(file.clone())).await;
        assert_eq!(answer.status, 400, "{target}");
    }
    assert!(!metrics.encode().contains("mimic_asset_transfers_total{"));
    assert!(warns(&capture, &ns).is_empty());
}

#[tokio::test]
async fn aim_02_csrf_and_media_type_are_refused_before_the_body() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let ns = unique("aim02c");
    store.set_workloads(gate(&ns, &[Some(true)], &[]));
    let (app, metrics) = import_app(&store, true, MAX_EGRESS);
    let (digest, file) = exported(false);
    type Headers<'a> = &'a [(&'a str, &'a str)];
    let cases: [(Headers, u16, &str); 5] = [
        (&[JSON, ("origin", "https://evil.example")], 403, "csrf"),
        (&[JSON, ("sec-fetch-site", "cross-site")], 403, "csrf"),
        (&[], 415, "media_type"),
        (&[("content-type", "text/plain")], 415, "media_type"),
        (&[("content-type", "application/jsonx")], 415, "media_type"),
    ];
    for (i, (headers, status, reason)) in cases.into_iter().enumerate() {
        let (body, read) = counted(vec![file.clone()]);
        let answer = put(&app, &path(&ns, &digest), headers, body).await;
        assert_eq!(answer.status, status, "case {i}");
        if status == 403 {
            assert_eq!(answer.error(), reason, "case {i}");
        }
        assert_eq!(read.load(Ordering::SeqCst), 0, "case {i} read the body");
        assert_eq!(
            warns(&capture, &ns).last().map(String::as_str),
            Some(reason)
        );
    }
    assert_eq!(warns(&capture, &ns).len(), 5);
    assert_eq!(transfers(&metrics, "csrf"), 2);
    assert_eq!(transfers(&metrics, "media_type"), 3);
    assert!(keys_of(&ns).await.is_empty());
}

#[tokio::test]
async fn aim_02_import_off_is_refused_before_the_gate_and_the_body() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let ns = unique("aim02d");
    // The gate would refuse too: import off comes first.
    store.set_workloads(gate(&ns, &[Some(false)], &[]));
    let (app, metrics) = import_app(&store, false, MAX_EGRESS);
    let (digest, file) = exported(false);
    let over = (CAP + 1).to_string();
    for headers in [&[JSON][..], &[JSON, ("content-length", over.as_str())][..]] {
        let (body, read) = counted(vec![file.clone(), vec![b' '; CAP]]);
        let answer = put(&app, &path(&ns, &digest), headers, body).await;
        assert_eq!(answer.status, 403);
        assert_eq!(answer.error(), "import_disabled");
        assert_eq!(read.load(Ordering::SeqCst), 0, "the body was read");
    }
    assert_eq!(warns(&capture, &ns), ["import_disabled", "import_disabled"]);
    assert_eq!(transfers(&metrics, "import_disabled"), 2);
    // Without the switch layer, import is off too.
    let bare = router_full(
        store.clone(),
        UiMetrics::default(),
        ResourceCache::new(),
        None,
        MAX_EGRESS,
        None,
    );
    let answer = put(&bare, &path(&ns, &digest), &[JSON], Body::from(file)).await;
    assert_eq!(
        (answer.status, answer.error()),
        (403, "import_disabled".into())
    );
    assert!(keys_of(&ns).await.is_empty());
}

#[tokio::test]
async fn aim_02_the_workload_gate_is_read_from_the_cache_before_the_body() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let ns = unique("aim02g");
    let (digest, file) = exported(false);
    let cases: [(Arc<WorkloadCache>, u16, &str); 6] = [
        (Arc::new(WorkloadCache::new()), 503, "not_synced"),
        (
            Arc::new(WorkloadCache::synced_with(&[(&ns, "w0", "other")])),
            404,
            "workload",
        ),
        (gate(&ns, &[None], &[]), 403, "workload"),
        (gate(&ns, &[Some(false)], &[]), 403, "workload"),
        (gate(&ns, &[Some(true), None], &[]), 403, "workload"),
        (gate(&ns, &[None, Some(true)], &[]), 403, "workload"),
    ];
    let mut total = 0;
    for (i, (cache, status, error)) in cases.into_iter().enumerate() {
        let store = store_with_cap(&valkey_url(), 8);
        store.set_workloads(cache);
        let (app, metrics) = import_app(&store, true, MAX_EGRESS);
        // A body that is not JSON: the gate answers first, and reads no byte of it.
        let (body, read) = counted(vec![b"not json".to_vec(), file.clone()]);
        let answer = put(&app, &path(&ns, &digest), &[JSON], body).await;
        assert_eq!(answer.status, status, "case {i}");
        assert_eq!(answer.error(), error, "case {i}");
        assert_eq!(read.load(Ordering::SeqCst), 0, "case {i} read the body");
        assert_eq!(transfers(&metrics, error), 1, "case {i}");
        total += 1;
        assert_eq!(warns(&capture, &ns).len(), total, "case {i}");
        assert_eq!(warns(&capture, &ns).last().map(String::as_str), Some(error));
    }
    // A store without the cache is not synced: fail closed.
    let (app, _) = import_app(&store, true, MAX_EGRESS);
    let answer = put(&app, &path(&ns, &digest), &[JSON], Body::from(file)).await;
    assert_eq!((answer.status, answer.error()), (503, "not_synced".into()));
    assert!(keys_of(&ns).await.is_empty());
}

#[tokio::test]
async fn aim_02_a_body_over_the_cap_is_413_and_read_no_further() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let ns = unique("aim02l");
    store.set_workloads(gate(&ns, &[Some(true)], &[]));
    let (app, metrics) = import_app(&store, true, MAX_EGRESS);
    let (digest, _) = exported(false);

    // Content-Length over the cap: refused before the permit and the body.
    let over = (CAP + 1).to_string();
    let (body, read) = counted(vec![vec![b' '; CAP + 1]]);
    let answer = put(
        &app,
        &path(&ns, &digest),
        &[JSON, ("content-length", over.as_str())],
        body,
    )
    .await;
    assert_eq!(answer.status, 413);
    assert_eq!(read.load(Ordering::SeqCst), 0, "the body was read");

    // Content-Length at the cap is not refused by that check.
    let at = CAP.to_string();
    let (body, _) = counted(vec![vec![b' '; CAP]]);
    let answer = put(
        &app,
        &path(&ns, &digest),
        &[JSON, ("content-length", at.as_str())],
        body,
    )
    .await;
    assert_eq!((answer.status, answer.error()), (400, "invalid".into()));

    // A chunked body over the cap: the controller stops at the chunk that crosses it.
    const CHUNK: usize = 16 * 1024;
    let (body, read) = counted(vec![vec![b' '; CHUNK]; 20]);
    let answer = put(&app, &path(&ns, &digest), &[JSON], body).await;
    assert_eq!(answer.status, 413);
    let pulled = read.load(Ordering::SeqCst);
    assert!(pulled <= CAP + CHUNK, "read {pulled} bytes past the cap");
    assert!(pulled > CAP, "refused before the cap: {pulled}");

    assert_eq!(warns(&capture, &ns), ["too_large", "invalid", "too_large"]);
    assert_eq!(transfers(&metrics, "too_large"), 2);
    assert!(keys_of(&ns).await.is_empty());
}

#[tokio::test]
async fn aim_02_a_second_import_is_busy_at_once_while_one_reads_its_body() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let ns = unique("aim02b");
    store.set_workloads(gate(&ns, &[Some(true)], &[]));
    let (app, metrics) = import_app(&store, true, MAX_EGRESS);
    let (digest, file) = exported(false);

    let (tx, body, read) = held();
    tx.unbounded_send(file[..10].to_vec()).unwrap();
    let first = tokio::spawn({
        let (app, target) = (app.clone(), path(&ns, &digest));
        async move { put(&app, &target, &[JSON], body).await }
    });
    until("the first import reads its body", || {
        read.load(Ordering::SeqCst) == 10
    })
    .await;

    let second = tokio::time::timeout(
        Duration::from_secs(1),
        put(&app, &path(&ns, &digest), &[JSON], Body::from(file.clone())),
    )
    .await
    .expect("the busy answer comes at once");
    assert_eq!((second.status, second.error()), (503, "busy".into()));
    assert_eq!(second.headers.get(header::RETRY_AFTER).unwrap(), "1");
    assert_eq!(transfers(&metrics, "busy"), 1);

    tx.unbounded_send(file[10..].to_vec()).unwrap();
    drop(tx);
    assert_eq!(first.await.unwrap().status, 201);
    assert_eq!(warns(&capture, &ns), ["busy"]);
}

#[test]
fn aim_02_the_deadlines_follow_the_spec() {
    assert_eq!(IDLE, Duration::from_secs(30));
    // At least 60 s; else the cap at 256 KiB/s, rounded up to the next second.
    assert_eq!(
        total_deadline(4 * 1024 * 1024 + 64 * 1024),
        Duration::from_secs(60)
    );
    assert_eq!(total_deadline(CAP), Duration::from_secs(60));
    assert_eq!(
        total_deadline(1024 * 1024 * 1024 + 64 * 1024),
        Duration::from_secs(4097)
    );
    assert_eq!(total_deadline(256 * 1024 * 61), Duration::from_secs(61));
    assert_eq!(total_deadline(256 * 1024 * 61 + 1), Duration::from_secs(62));
}

#[tokio::test(start_paused = true)]
async fn aim_02_a_body_idle_for_30_s_is_408_and_frees_the_permit() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    // Valkey is never reached: every answer comes before the write.
    let store = store_with_cap("redis://127.0.0.1:1", 8);
    let ns = unique("aim02i");
    store.set_workloads(gate(&ns, &[Some(true)], &[]));
    let (app, metrics) = import_app(&store, true, MAX_EGRESS);
    let (digest, file) = exported(false);

    let (tx, body, _) = held();
    tx.unbounded_send(file[..10].to_vec()).unwrap();
    let started = tokio::time::Instant::now();
    let answer = put(&app, &path(&ns, &digest), &[JSON], body).await;
    assert_eq!(answer.status, 408);
    assert_eq!(started.elapsed(), Duration::from_secs(30));
    drop(tx);
    assert_eq!(transfers(&metrics, "timeout"), 1);

    // The permit is free: the next import reads its body.
    let answer = put(&app, &path(&ns, &digest), &[JSON], Body::from("[]")).await;
    assert_eq!((answer.status, answer.error()), (400, "invalid".into()));
    assert_eq!(warns(&capture, &ns), ["timeout", "invalid"]);
}

#[tokio::test(start_paused = true)]
async fn aim_02_a_trickling_body_is_408_at_the_total_deadline_and_frees_the_permit() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap("redis://127.0.0.1:1", 8);
    let ns = unique("aim02t");
    store.set_workloads(gate(&ns, &[Some(true)], &[]));
    // The default cap: the total deadline is 60 s.
    let (app, metrics) = import_app(&store, true, 4 * 1024 * 1024);
    let (digest, file) = exported(false);

    let (tx, body, read) = held();
    let trickle = tokio::spawn(async move {
        for byte in file.into_iter().take(100) {
            if tx.unbounded_send(vec![byte]).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
    });
    let started = tokio::time::Instant::now();
    let answer = put(&app, &path(&ns, &digest), &[JSON], body).await;
    assert_eq!(answer.status, 408);
    assert_eq!(started.elapsed(), Duration::from_secs(60));
    // Bytes at 0, 20 and 40 s; the one of 60 s comes at the deadline.
    assert!(matches!(read.load(Ordering::SeqCst), 3 | 4));
    trickle.abort();
    assert_eq!(transfers(&metrics, "timeout"), 1);

    let answer = put(&app, &path(&ns, &digest), &[JSON], Body::from("[]")).await;
    assert_eq!((answer.status, answer.error()), (400, "invalid".into()));
    assert_eq!(warns(&capture, &ns), ["timeout", "invalid"]);
}

#[tokio::test(start_paused = true)]
async fn aim_02_a_file_in_three_parts_20_s_apart_is_imported() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let ns = unique("aim02p");
    store.set_workloads(gate(&ns, &[Some(true)], &[]));
    let (app, metrics) = import_app(&store, true, MAX_EGRESS);
    let (digest, file) = exported(false);

    let (tx, body, _) = held();
    let third = file.len() / 3;
    let parts = [
        file[..third].to_vec(),
        file[third..2 * third].to_vec(),
        file[2 * third..].to_vec(),
    ];
    let sender = tokio::spawn(async move {
        let [a, b, c] = parts;
        tx.unbounded_send(a).unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        tx.unbounded_send(b).unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        tx.unbounded_send(c).unwrap();
        // Valkey answers in real time: the paused clock would fire its timeouts at once.
        tokio::time::resume();
    });
    let started = tokio::time::Instant::now();
    let answer = put(&app, &path(&ns, &digest), &[JSON], body).await;
    assert!(started.elapsed() >= Duration::from_secs(40));
    sender.await.unwrap();
    assert_eq!(answer.status, 201);
    let json: Value = serde_json::from_slice(&answer.body).unwrap();
    assert_eq!(json["asset"], digest);
    assert_eq!(transfers(&metrics, "ok"), 1);
    assert!(warns(&capture, &ns).is_empty());
    assert!(!keys_of(&ns).await.is_empty());
}

#[tokio::test]
async fn aim_02_the_gate_is_read_again_after_the_body() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let ns = unique("aim02r");
    let cache = gate(&ns, &[Some(true)], &[]);
    store.set_workloads(cache.clone());
    let (app, metrics) = import_app(&store, true, MAX_EGRESS);
    let (digest, file) = exported(false);

    let (tx, body, read) = held();
    tx.unbounded_send(file[..10].to_vec()).unwrap();
    let import = tokio::spawn({
        let (app, target) = (app.clone(), path(&ns, &digest));
        async move { put(&app, &target, &[JSON], body).await }
    });
    until("the import reads its body", || {
        read.load(Ordering::SeqCst) == 10
    })
    .await;
    set_import(&cache, &ns, "w0", false);
    tx.unbounded_send(file[10..].to_vec()).unwrap();
    drop(tx);
    let answer = import.await.unwrap();
    assert_eq!((answer.status, answer.error()), (403, "workload".into()));
    assert_eq!(warns(&capture, &ns), ["workload"]);
    assert_eq!(transfers(&metrics, "workload"), 1);
    assert!(keys_of(&ns).await.is_empty());
}

#[tokio::test]
async fn aim_02_invalid_digest_and_redaction_refusals_store_nothing() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let store = store_with_cap(&valkey_url(), 8);
    let ns = unique("aim02v");
    store.set_workloads(gate(&ns, &[Some(true)], &[REDACTED_NAME]));
    let (app, metrics) = import_app(&store, true, MAX_EGRESS);
    let (digest, file) = exported(false);
    let text = String::from_utf8(file.clone()).unwrap();
    let mut file_value: Value = serde_json::from_slice(&file).unwrap();
    file_value["extra"] = Value::Bool(true);
    let extra = serde_json::to_vec(&file_value).unwrap();
    // The `set` changed after the export: a status the export did not hold.
    let changed = text.replacen("\"200\"", "\"201\"", 1);
    assert_ne!(changed, text, "the set holds a status 200");
    let other = "0".repeat(64);
    let cases: Vec<(String, Vec<u8>, u16, &str)> = vec![
        (digest.clone(), b"not json".to_vec(), 400, "invalid"),
        (digest.clone(), vec![0xff, 0xfe], 400, "invalid"),
        (digest.clone(), extra, 400, "invalid"),
        (other, file.clone(), 422, "digest"),
        (digest.clone(), changed.into_bytes(), 422, "digest"),
    ];
    for (i, (target, body, status, error)) in cases.into_iter().enumerate() {
        let answer = put(&app, &path(&ns, &target), &[JSON], Body::from(body)).await;
        assert_eq!(
            (answer.status, answer.error()),
            (status, error.into()),
            "case {i}"
        );
        assert!(keys_of(&ns).await.is_empty(), "case {i}");
    }

    let (tenant_digest, tenant_file) = exported(true);
    let answer = put(
        &app,
        &path(&ns, &tenant_digest),
        &[JSON],
        Body::from(tenant_file),
    )
    .await;
    assert_eq!(answer.status, 422);
    assert_eq!(
        serde_json::from_slice::<Value>(&answer.body).unwrap(),
        serde_json::json!({"error": "redaction", "class": "sample"})
    );
    let leaked = String::from_utf8_lossy(&answer.body).contains(TENANT)
        || String::from_utf8(capture.0.lock().unwrap().clone())
            .unwrap()
            .contains(TENANT);
    assert!(!leaked, "an answer or a log line holds the redacted value");
    assert!(keys_of(&ns).await.is_empty());

    assert_eq!(
        warns(&capture, &ns),
        [
            "invalid",
            "invalid",
            "invalid",
            "digest",
            "digest",
            "redaction"
        ]
    );
    assert_eq!(transfers(&metrics, "invalid"), 3);
    assert_eq!(transfers(&metrics, "digest"), 2);
    assert_eq!(transfers(&metrics, "redaction"), 1);
}

#[tokio::test]
async fn aim_02_limit_and_unavailable_store_nothing() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let ns = unique("aim02s");
    let (digest, file) = exported(false);

    // A set larger than `MIMIC_SIDECAR_API_MAX_EGRESS`.
    let store = store_with_cap(&valkey_url(), 8);
    store.set_workloads(gate(&ns, &[Some(true)], &[]));
    let (app, metrics) = import_app(&store, true, 64);
    let answer = put(&app, &path(&ns, &digest), &[JSON], Body::from(file.clone())).await;
    assert_eq!(answer.status, 507);
    assert_eq!(transfers(&metrics, "limit"), 1);
    assert!(keys_of(&ns).await.is_empty());

    // `MIMIC_STORE_MAX_ASSETS_PER_DEPLOYMENT` live assets, none of them this one.
    let store = store_with_cap(&valkey_url(), 1);
    store.set_workloads(gate(&ns, &[Some(true)], &[]));
    let other = b"{\"other\":1}";
    store
        .pin_asset(&ns, "pay", &sha256_hex(other), other, 1)
        .await
        .expect("pinned");
    let before = keys_of(&ns).await;
    let (app, metrics) = import_app(&store, true, MAX_EGRESS);
    let answer = put(&app, &path(&ns, &digest), &[JSON], Body::from(file.clone())).await;
    assert_eq!(answer.status, 507);
    assert_eq!(transfers(&metrics, "limit"), 1);
    assert_eq!(keys_of(&ns).await, before);

    // Valkey stopped.
    let stopped = store_with_cap("redis://127.0.0.1:1", 8);
    let other_ns = unique("aim02u");
    stopped.set_workloads(gate(&other_ns, &[Some(true)], &[]));
    let (app, metrics) = import_app(&stopped, true, MAX_EGRESS);
    let answer = put(&app, &path(&other_ns, &digest), &[JSON], Body::from(file)).await;
    assert_eq!(answer.status, 503);
    assert_eq!(transfers(&metrics, "unavailable"), 1);
    assert!(keys_of(&other_ns).await.is_empty());

    assert_eq!(warns(&capture, &ns), ["limit", "limit"]);
    assert_eq!(warns(&capture, &other_ns), ["unavailable"]);
}
