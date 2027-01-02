//! EXP-23 and EXP-24: the Map tab's route and script (spec §7.5, §12.17). The route tests need
//! a Valkey >= 9.0 (`MIMIC_TEST_VALKEY_URL`), except the one with Valkey stopped.

use mimic_core::discovery::report::Via;
use mimic_core::discovery::scope::ScopeKey;

use super::*;
use crate::mesh::tests as mesh;

/// The one stored authority that holds markup characters: a redacted host (spec §6.1).
const REDACTED: &str = "<redacted>:443";

/// A namespace that sorts before the others of the shared Valkey: the map keeps the first 1000
/// deployments by name.
fn first(prefix: &str) -> String {
    format!("0{}", unique(prefix))
}

/// Exchanges that win a place among the other nodes of a shared Valkey (the map keeps the
/// heaviest 200).
const HEAVY: usize = 1000;

/// One v2 push of `dep`: an inbound `/a` and, per `(authority, status, times)`, that many
/// outbound exchanges.
async fn seed_calls(store: &Arc<Store>, ns: &str, dep: &str, calls: &[(&str, u16, usize)]) {
    let mut push = push_of("front-1", 1, &[("/a", 200)]);
    let mut report = Report::from_json(&push.json).expect("reads");
    for (authority, status, times) in calls {
        for _ in 0..*times {
            report.record_at(
                ScopeKey::Authority((*authority).to_string()),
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
                    path: "/x",
                    status: *status,
                    head_ms: 3,
                    host: None,
                    grpc: false,
                    grpc_schema: None,
                    observation: Observation::default(),
                },
            );
        }
    }
    let today = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / DAY);
    report.stamp(today);
    push.json = report.to_json().expect("serialises");
    store.push(ns, dep, push).await.expect("push applied");
}

/// A hub that has listed everything, with the given Services and configs.
fn hub_with(
    services: Vec<mimic_core::mesh::input::Service>,
    configs: Vec<mimic_core::mesh::input::Config>,
) -> Arc<crate::mesh::Hub> {
    let hub = mesh::hub(crate::mesh::MeshConfig::default());
    mesh::synced(&hub);
    services
        .into_iter()
        .for_each(|s| mesh::put_service(&hub, s));
    configs.into_iter().for_each(|c| mesh::put_config(&hub, c));
    hub.publish_now();
    hub
}

fn app_with(store: &Arc<Store>, hub: Option<Arc<crate::mesh::Hub>>) -> (Router, Metrics) {
    let mut metrics = Metrics::new("controller", "test");
    let ui = UiMetrics::register(metrics.registry_mut());
    (
        router_mesh(store.clone(), ui, ResourceCache::new(), hub),
        metrics,
    )
}

fn json_of(answer: &Full) -> Value {
    serde_json::from_slice(&answer.body).expect("a JSON body")
}

fn node<'a>(body: &'a Value, id: &str) -> Option<&'a Value> {
    body["nodes"].as_array()?.iter().find(|n| n["id"] == id)
}

#[tokio::test]
async fn exp_23_the_map_route_answers_the_graph() {
    let store = store(&valkey_url());
    let ns = first("exp23");
    seed_calls(
        &store,
        &ns,
        "front",
        &[
            (&format!("users.{ns}.svc:8080"), 200, 3 * HEAVY),
            (&format!("users.{ns}.svc:8080"), 500, HEAVY),
            ("api.example.com:443", 200, HEAVY),
        ],
    )
    .await;
    seed(&store, &ns, "users", &["users-1"]).await;
    let hub = hub_with(vec![mesh::svc(&ns, "users", "10.96.0.7")], vec![]);
    let (app, _) = app_with(&store, Some(hub));
    let answer = fetch(&app, "/v1/map").await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.headers["content-type"], "application/json");
    assert_eq!(answer.headers["x-content-type-options"], "nosniff");
    let body = json_of(&answer);
    let (front, users) = (format!("dep:{ns}/front"), format!("svc:{ns}/users"));
    assert!(node(&body, &front).is_some(), "no node for front");
    assert!(node(&body, &users).is_some());
    assert!(node(&body, &format!("dep:{ns}/users")).is_some());
    assert_eq!(
        node(&body, &front).unwrap()["href"],
        format!("/ui/workloads/{ns}/front")
    );
    assert!(node(&body, "ext:api.example.com:443").is_some());
    let edge = body["edges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["from"] == front.as_str() && e["to"] == users.as_str())
        .expect("the edge");
    assert_eq!(edge["exchanges"], 4 * HEAVY);
    assert_eq!(edge["errors"], HEAVY);
    assert_eq!(edge["error_permille"], 250);
    assert_eq!(edge["declared"], true);
    assert_eq!(edge["resolution"], "confirmed");
    assert_eq!(
        edge["href"],
        format!("/ui/endpoints?deployment={ns}%2Ffront&authority=users.{ns}.svc%3A8080")
    );
    assert!(body["dropped"].is_object() && body["width"].is_number());

    let svg = fetch(&app, "/v1/map?format=svg").await;
    assert_eq!(svg.status, 200);
    assert_eq!(svg.headers["content-type"], "image/svg+xml");
    let text = String::from_utf8(svg.body).unwrap();
    assert!(
        text.starts_with("<svg ") && text.contains("api.example.com:443"),
        "the SVG does not start as an svg element"
    );
    assert!(text.contains(&format!("{ns}/front")));
}

#[tokio::test]
async fn exp_23_a_redacted_host_is_escaped_in_the_svg_and_unchanged_in_the_json() {
    let store = store(&valkey_url());
    let ns = first("exp23h");
    seed_calls(&store, &ns, "front", &[(REDACTED, 200, HEAVY)]).await;
    let (app, _) = app_with(&store, None);
    let svg = String::from_utf8(fetch(&app, "/v1/map?format=svg").await.body).unwrap();
    assert!(!svg.contains("<redacted"), "an unescaped name");
    assert!(svg.contains("&lt;redacted&gt;:443"));
    let body = json_of(&fetch(&app, "/v1/map").await);
    assert!(node(&body, &format!("ext:{REDACTED}")).is_some());
}

#[tokio::test]
async fn exp_23_not_declared_needs_a_ready_hub() {
    let store = store(&valkey_url());
    let ns = first("exp23n");
    let other = unique("exp23o");
    let authority = format!("scoring.{other}.svc:80");
    seed_calls(&store, &ns, "front", &[(&authority, 200, HEAVY)]).await;
    let to = format!("svc:{other}/scoring");
    let declared = |body: &Value| {
        body["edges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["from"] == format!("dep:{ns}/front").as_str() && e["to"] == to.as_str())
            .map(|e| e["declared"].clone())
    };
    let hub = hub_with(vec![mesh::svc(&other, "scoring", "10.96.0.9")], vec![]);
    let (app, _) = app_with(&store, Some(hub));
    assert_eq!(
        declared(&json_of(&fetch(&app, "/v1/map").await)),
        Some(json!(false))
    );
    let (app, _) = app_with(&store, None);
    assert_eq!(
        declared(&json_of(&fetch(&app, "/v1/map").await)),
        Some(json!(true))
    );
    // A hub whose lists are not complete flags nothing either.
    let unlisted = mesh::hub(crate::mesh::MeshConfig::default());
    unlisted.publish_now();
    let (app, _) = app_with(&store, Some(unlisted));
    assert_eq!(
        declared(&json_of(&fetch(&app, "/v1/map").await)),
        Some(json!(true))
    );
}

#[tokio::test]
async fn exp_23_a_deployment_without_outbound_data_is_a_node_without_edge() {
    let store = store(&valkey_url());
    let ns = first("exp23i");
    seed(&store, &ns, "quiet", &["quiet-1"]).await;
    let (app, _) = app_with(&store, None);
    let body = json_of(&fetch(&app, "/v1/map").await);
    assert!(node(&body, &format!("dep:{ns}/quiet")).is_some());
    assert!(
        body["edges"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["from"] != format!("dep:{ns}/quiet").as_str())
    );
}

#[tokio::test]
async fn exp_23_a_query_other_than_format_svg_is_400() {
    let (app, _) = app_with(&store("redis://127.0.0.1:1"), None);
    for path in [
        "/v1/map?format=png",
        "/v1/map?format=json",
        "/v1/map?format=",
        "/v1/map?x=1",
        "/v1/map?format=svg&format=json",
    ] {
        assert_eq!(fetch(&app, path).await.status, 400, "{path}");
    }
}

#[tokio::test]
async fn exp_23_only_the_first_deployments_by_name_are_read() {
    let store = store(&valkey_url());
    let ns = first("exp23c");
    for dep in ["d", "a", "c", "b"] {
        seed_calls(&store, &ns, dep, &[("x.example.com:443", 200, 1)]).await;
    }
    let mut metrics = Metrics::new("controller", "test");
    let ui = Ui {
        store: store.clone(),
        metrics: UiMetrics::register(metrics.registry_mut()),
        renders: Arc::new(Semaphore::new(MAX_RENDERS)),
        hook: None,
        resources: ResourceCache::new(),
        mesh: None,
        max_egress: DEFAULT_MAX_EGRESS,
        map_limits: MapLimits::default(),
        environment: None,
    };
    let (summaries, _) = store.list().await.expect("lists");
    let ours: Vec<_> = summaries
        .into_iter()
        .filter(|s| s.namespace == ns)
        .collect();
    assert_eq!(ours.len(), 4);
    let read = read_sources(&ui, ours, 2).await.expect("reads");
    let names: Vec<&str> = read.iter().map(|s| s.deployment.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(read[0].calls.len(), 1);
}

#[tokio::test]
async fn exp_23_the_map_is_503_with_valkey_stopped() {
    let (app, _) = app_with(&store("redis://127.0.0.1:1"), None);
    for path in ["/v1/map", "/v1/map?format=svg"] {
        assert_eq!(fetch(&app, path).await.status, 503, "{path}");
    }
}

#[tokio::test]
async fn exp_23_head_405_403_and_the_headers_hold_and_the_route_counts_by_pattern() {
    let store = store("redis://127.0.0.1:1");
    let (app, metrics) = app_with(&store, None);
    for method in [Method::POST, Method::DELETE] {
        let answer = send(&app, method, "/v1/map", "127.0.0.1", Some("localhost:8080")).await;
        assert_eq!(answer.status, 405);
        assert_eq!(answer.headers["allow"], "GET, HEAD");
    }
    let head = send(
        &app,
        Method::HEAD,
        "/ui/map",
        "127.0.0.1",
        Some("localhost"),
    )
    .await;
    assert_eq!((head.status, head.body.len()), (200, 0));
    for (peer, host) in [
        ("10.1.2.3", Some("localhost:8080")),
        ("127.0.0.1", Some("evil.example")),
        ("127.0.0.1", None),
    ] {
        let answer = send(&app, Method::GET, "/v1/map", peer, host).await;
        assert_eq!(answer.status, 403, "{peer} {host:?}");
        assert!(answer.headers.contains_key("content-security-policy"));
    }
    let answer = fetch(&app, "/v1/map").await;
    assert_eq!(answer.status, 503);
    assert!(answer.headers.contains_key("content-security-policy"));
    assert_eq!(answer.headers["cache-control"], "no-store");
    assert_eq!(fetch(&app, "/ui/map").await.status, 200);
    assert_eq!(requests(&metrics, "/v1/map", 503), Some(1));
    assert_eq!(requests(&metrics, "/v1/map", 405), Some(2));
    assert_eq!(requests(&metrics, "/ui/map", 200), Some(2));
    let text = metrics.encode();
    assert!(
        !text
            .lines()
            .any(|l| l.starts_with("mimic_ui_") && l.contains("format"))
    );
}

fn mimic_js() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/mimic.js")).unwrap()
}

#[test]
fn exp_24_the_map_tab_reads_the_svg_and_copies_an_allowlist() {
    let js = mimic_js();
    assert!(
        !js.contains("not available yet"),
        "the placeholder is still there"
    );
    for needle in [
        "/v1/map?format=svg",
        "DOMParser",
        "image/svg+xml",
        "No calls recorded",
        "createElementNS",
        "\"/ui/\"",
    ] {
        assert!(js.contains(needle), "mimic.js lacks {needle}");
    }
    for rule in [
        "\\\\",
        "\"..\"",
        "decodeURIComponent",
        "indexOf(\"//\")",
        "namespaceURI",
        "SVG_NAMESPACE",
    ] {
        assert!(js.contains(rule), "mimic.js lacks the rule {rule}");
    }
    for banned in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "Function(",
        "http://",
        "https://",
    ] {
        assert!(!js.contains(banned), "mimic.js holds {banned}");
    }
    let copy_start = js
        .find("function copySvg(")
        .expect("mimic.js defines copySvg");
    let copy_end = js[copy_start..]
        .find("\n  function ")
        .expect("copySvg ends before the next function");
    let copy_svg = &js[copy_start..copy_start + copy_end];
    let safe_href_call = copy_svg
        .find("safeHref(")
        .expect("copySvg must call safeHref");
    let set_attribute = copy_svg
        .find("setAttribute(")
        .expect("copySvg sets attributes");
    assert!(
        safe_href_call < set_attribute,
        "copySvg must check safeHref before calling setAttribute"
    );
    assert!(
        copy_svg[safe_href_call..set_attribute].contains("return;"),
        "copySvg must return early when safeHref rejects an href"
    );
    let map_start = js
        .find("function mapPage(")
        .expect("mimic.js defines mapPage");
    assert!(
        js[map_start..].contains("copySvg("),
        "mapPage must copy the SVG through copySvg"
    );
}

fn db_url(db: u8) -> String {
    let base = valkey_url();
    let trimmed = base.trim_end_matches('/');
    let root = match trimmed.rsplit_once('/') {
        Some((prefix, tail))
            if !prefix.ends_with(":/") && tail.chars().all(|c| c.is_ascii_digit()) =>
        {
            prefix
        }
        _ => trimmed,
    };
    format!("{root}/{db}")
}

async fn flush_db(url: &str) {
    let mut conn = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let _: () = redis::cmd("FLUSHDB").query_async(&mut conn).await.unwrap();
}

#[tokio::test]
async fn exp_23_map_route_passes_max_deployments_and_counts_unread_in_dropped_nodes() {
    let url = db_url(13);
    flush_db(&url).await;
    let store = store(&url);
    let ns = unique("exp23cap");
    seed_calls(
        &store,
        &ns,
        "alpha",
        &[(&format!("bravo.{ns}.svc:80"), 200, 1)],
    )
    .await;
    seed_calls(&store, &ns, "bravo", &[("ext-b.example.com:443", 200, 1)]).await;
    seed_calls(&store, &ns, "charlie", &[("ext-c.example.com:443", 200, 1)]).await;
    seed_calls(&store, &ns, "delta", &[("ext-d.example.com:443", 200, 1)]).await;

    // Corrupt charlie's outbound half: if read_sources ignores limits.max_deployments,
    // parsing charlie emits an ERROR ("stored report unreadable") log.
    let mut conn = redis::Client::open(url.as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let _: () = redis::cmd("SET")
        .arg(&keys(&ns, "charlie").unwrap().outbound)
        .arg("{not json")
        .query_async(&mut conn)
        .await
        .unwrap();

    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let limits = mimic_core::ui::map::Limits {
        max_deployments: 2,
        ..mimic_core::ui::map::Limits::default()
    };
    let app = router_map_limits(store, UiMetrics::default(), limits);

    let json_resp = fetch(&app, "/v1/map").await;
    assert_eq!(json_resp.status, 200);
    let body = json_of(&json_resp);
    assert!(node(&body, &format!("dep:{ns}/alpha")).is_some());
    assert!(node(&body, &format!("dep:{ns}/bravo")).is_some());
    assert!(node(&body, &format!("dep:{ns}/charlie")).is_none());
    assert!(node(&body, &format!("dep:{ns}/delta")).is_none());
    assert_eq!(
        body["dropped"],
        serde_json::json!({ "nodes": 2, "edges": 0 })
    );
    assert_eq!(
        body["truncated"], true,
        "map marks truncation when deployments are dropped"
    );

    let svg_resp = fetch(&app, "/v1/map?format=svg").await;
    assert_eq!(svg_resp.status, 200);
    let svg = String::from_utf8(svg_resp.body).unwrap();
    assert!(
        svg.contains("2 nodes and 0 edges left out"),
        "SVG footer reports the unread deployments"
    );

    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let unexpected_reads = logs
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| {
            (v["message"] == "stored outbound calls not read"
                || v["message"] == "stored report unreadable")
                && v["namespace"] == ns.as_str()
        })
        .count();
    assert_eq!(
        unexpected_reads, 0,
        "deployments past max_deployments must not be read"
    );
}

#[tokio::test]
async fn exp_23_map_source_warns_once_on_non_unavailable_read_error() {
    let url = db_url(14);
    flush_db(&url).await;
    let store = store(&url);
    let ns = unique("exp23warn");

    // Inbound-only deployment has :meta and :report, no :outbound -> ReadError::NotFound.
    seed(&store, &ns, "inbound", &["p1"]).await;
    // Corrupt :meta version -> stored_report(..., Half::Outbound) returns ReadError::Unreadable.
    seed_calls(&store, &ns, "corrupt", &[("api.example.com:443", 200, 1)]).await;
    let mut conn = redis::Client::open(url.as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let _: () = redis::cmd("HSET")
        .arg(&keys(&ns, "corrupt").unwrap().meta)
        .arg("version")
        .arg("not-a-number")
        .query_async(&mut conn)
        .await
        .unwrap();

    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let (app, _) = app_with(&store, None);
    let resp = fetch(&app, "/v1/map").await;
    assert_eq!(resp.status, 200);
    let body = json_of(&resp);
    assert!(node(&body, &format!("dep:{ns}/inbound")).is_some());
    assert!(node(&body, &format!("dep:{ns}/corrupt")).is_some());
    assert_eq!(body["edges"].as_array().unwrap().len(), 0);
    assert_eq!(
        body["unreadable"], 1,
        "unreadable count reflects corrupt report"
    );
    assert_eq!(
        body["truncated"], false,
        "untruncated map reports truncated=false"
    );
    assert_eq!(
        node(&body, &format!("dep:{ns}/inbound")).unwrap()["report_status"],
        "empty",
        "inbound-only deployment reports empty status"
    );
    assert_eq!(
        node(&body, &format!("dep:{ns}/corrupt")).unwrap()["report_status"],
        "unreadable",
        "corrupt deployment reports unreadable status"
    );

    let mut metrics = Metrics::new("controller", "test");
    let down_ui = Ui {
        store: self::store("redis://127.0.0.1:1"),
        metrics: UiMetrics::register(metrics.registry_mut()),
        renders: Arc::new(Semaphore::new(MAX_RENDERS)),
        hook: None,
        resources: ResourceCache::new(),
        mesh: None,
        max_egress: DEFAULT_MAX_EGRESS,
        map_limits: MapLimits::default(),
        environment: None,
    };
    let down = map_source(
        &down_ui,
        &crate::store::Summary {
            namespace: ns.clone(),
            deployment: "down".to_string(),
            endpoints: 1,
            exchanges: 1,
            sample_bytes: 0,
            last_push_ms: 0,
        },
    )
    .await;
    assert_eq!(down.unwrap_err(), ReadError::Unavailable);

    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let mut warns: Vec<(String, String)> = logs
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| {
            v["level"] == "WARN"
                && v["message"] == "stored outbound calls not read"
                && v["namespace"] == ns.as_str()
        })
        .map(|v| {
            (
                v["deployment"].as_str().unwrap().to_string(),
                v["error"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    warns.sort();
    assert_eq!(
        warns,
        vec![
            ("corrupt".to_string(), "Unreadable".to_string()),
            ("inbound".to_string(), "NotFound".to_string()),
        ]
    );
}

#[tokio::test]
async fn exp_23_grpc_trailer_error_on_http_200_counts_as_map_error() {
    let store = store(&valkey_url());
    let ns = first("exp23grpc");
    let authority = format!("orders.{ns}.svc:50051");
    let mut push = push_of("front-1", 1, &[("/a", 200)]);
    let mut report = Report::from_json(&push.json).expect("reads");
    let trailers = [("grpc-status", "13")];
    report.record_at(
        ScopeKey::Authority(authority.clone()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 50051,
            method: "POST",
            path: "/orders.Service/Create",
            status: 200,
            head_ms: 5,
            host: Some(&authority),
            grpc: true,
            grpc_schema: None,
            observation: Observation {
                resp_trailers: &trailers,
                ..Observation::default()
            },
        },
    );
    let ep = report
        .endpoints()
        .into_iter()
        .find(|e| e.direction == Direction::Outbound && e.grpc)
        .expect("grpc endpoint");
    assert_eq!(
        ep.stats.grpc_statuses.get(&13).copied(),
        Some(1),
        "gRPC trailer status 13 must be recorded on the outbound endpoint stats"
    );
    let today = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / DAY);
    report.stamp(today);
    push.json = report.to_json().expect("serialises");
    store.push(&ns, "front", push).await.expect("push applied");
    let hub = hub_with(vec![mesh::svc(&ns, "orders", "10.96.0.9")], vec![]);
    let (app, _) = app_with(&store, Some(hub));
    let body = json_of(&fetch(&app, "/v1/map").await);
    let edge = body["edges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| {
            e["from"] == format!("dep:{ns}/front").as_str()
                && e["to"] == format!("svc:{ns}/orders").as_str()
        })
        .expect("grpc edge");
    assert_eq!(edge["exchanges"], 1, "gRPC edge must record 1 exchange");
    assert_eq!(
        edge["errors"], 1,
        "gRPC trailer error on HTTP 200 must count as 1 map error"
    );
    assert_eq!(
        edge["error_permille"], 1000,
        "gRPC edge with 1 error of 1 exchange must have 1000 error_permille"
    );
}

#[tokio::test]
async fn exp_27_map_query_validation_rejects_bad_params() {
    let (app, _) = app_with(&store("redis://127.0.0.1:1"), None);
    for path in [
        "/v1/map?window=10m",
        "/v1/map?window=",
        "/v1/map?namespace=INVALID",
        "/v1/map?namespace=",
        "/v1/map?namespace=a&namespace=b",
        "/v1/map?window=5m&window=1h",
        "/v1/map?format=svg&unknown=1",
    ] {
        assert_eq!(fetch(&app, path).await.status, 400, "{path}");
    }
}

#[tokio::test]
async fn exp_27_map_namespace_filter_and_window_exclude_old_calls() {
    let store = store(&valkey_url());
    let ns_a = first("exp27a");
    let ns_b = first("exp27b");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let twenty_min_ago = now_ms.saturating_sub(20 * 60 * 1000);
    let one_min_ago = now_ms.saturating_sub(60 * 1000);

    // Build 10 old outbound calls in ns_a (20m ago) and 2 recent calls (1m ago).
    let make_push = |pod: &str, seq: u64, auth: &str, count: usize| {
        let mut push = push_of(pod, seq, &[("/in", 200)]);
        let mut report = Report::from_json(&push.json).expect("reads");
        for _ in 0..count {
            report.record_at(
                ScopeKey::Authority(auth.to_string()),
                &Via {
                    tls: false,
                    sni: None,
                    dst: None,
                },
                &LIMITS,
                &Redactor::default(),
                &Exchange {
                    direction: Direction::Outbound,
                    port: 8080,
                    method: "GET",
                    path: "/items",
                    status: 200,
                    head_ms: 4,
                    host: None,
                    grpc: false,
                    grpc_schema: None,
                    observation: Observation::default(),
                },
            );
        }
        report.stamp(now_ms / 1000 / DAY);
        push.json = report.to_json().expect("serialises");
        push
    };

    let old_auth = format!("oldsvc.{ns_a}.svc:8080");
    let new_auth = format!("newsvc.{ns_a}.svc:8080");
    store
        .push_at(
            &ns_a,
            "front",
            make_push("front-1", 1, &old_auth, 10),
            twenty_min_ago,
        )
        .await
        .expect("old push applied");
    store
        .push_at(
            &ns_a,
            "front",
            make_push("front-1", 2, &new_auth, 2),
            one_min_ago,
        )
        .await
        .expect("new push applied");
    seed_calls(&store, &ns_b, "other", &[("ext-b.example.com:443", 200, 5)]).await;

    let (app, _) = app_with(&store, None);

    // Cumulative mode returns all 12 calls with valkey_reports data source.
    let cum = json_of(&fetch(&app, &format!("/v1/map?namespace={ns_a}")).await);
    assert_eq!(cum["window"], "cumulative");
    assert_eq!(cum["data_source"], "valkey_reports");
    assert_eq!(cum["namespace"], ns_a.as_str());
    assert!(cum["freshness"]["generated_at"].is_string());
    assert!(cum["freshness"]["latest_push_at"].is_string());
    assert!(cum["freshness"]["age_seconds"].is_number());
    assert_eq!(cum["freshness"]["mesh_synced"], false);
    assert!(
        cum["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n["id"] != format!("dep:{ns_b}/other").as_str()),
        "namespace filter must exclude deployments from other namespaces"
    );
    assert!(
        cum["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["to"] == format!("svc:{ns_a}/oldsvc").as_str() && e["exchanges"] == 10),
        "cumulative view must include the 10 old calls"
    );

    // 5m window excludes the 10 old calls (20m ago) and keeps only the 2 recent calls.
    let win5 = json_of(&fetch(&app, &format!("/v1/map?namespace={ns_a}&window=5m")).await);
    assert_eq!(win5["window"], "5m");
    assert_eq!(win5["data_source"], "valkey_windowed_buckets");
    assert_eq!(win5["namespace"], ns_a.as_str());
    assert!(
        win5["edges"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["to"] != format!("svc:{ns_a}/oldsvc").as_str()),
        "5m window must exclude calls recorded 20 minutes ago"
    );
    assert!(
        win5["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["to"] == format!("svc:{ns_a}/newsvc").as_str() && e["exchanges"] == 2),
        "5m window must include the 2 recent calls"
    );

    // 1h window includes both old and recent calls.
    let win1h = json_of(&fetch(&app, &format!("/v1/map?namespace={ns_a}&window=1h")).await);
    assert_eq!(win1h["window"], "1h");
    assert_eq!(win1h["data_source"], "valkey_windowed_buckets");
    assert!(
        win1h["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["to"] == format!("svc:{ns_a}/oldsvc").as_str() && e["exchanges"] == 10),
        "1h window must include the 10 calls from 20 minutes ago"
    );
}

#[tokio::test]
async fn exp_28_ui_saved_filters_retention_keyboard_and_non_color_cues() {
    let s = store(&valkey_url());
    let (app, _) = app_with(&s, None);
    let body = json_of(&fetch(&app, "/v1/map?window=5m").await);
    assert_eq!(body["retention"]["windowed_hours"], 24);
    assert!(body["retention"]["report_retention_seconds"].is_number());
    assert!(body["retention"]["out_of_retention"].is_boolean());
    assert!(
        body["retention"]["boundary_reason"].is_null()
            || body["retention"]["boundary_reason"].is_string()
    );

    let js = mimic_js();
    let css =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/mimic.css")).unwrap();
    let html = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/pages/page.html"))
        .unwrap();

    for needle in [
        "mimic.ui.filters.v1",
        "mimic.ui.reducedMotion",
        "map-retention",
        "reset-filters",
        "copy-filter-link",
        "toggle-reduced-motion",
        "aria-pressed",
        "role",
        "aria-live",
        "keydown",
        "kbd-help",
        "tabindex",
        "statusBadge",
        "[ERR]",
        "[WARN]",
        "[MOCK]",
        "[OK]",
        "[RUN]",
        "not declared",
    ] {
        assert!(js.contains(needle), "mimic.js lacks {needle}");
    }
    for needle in [
        ".skip-link",
        ":focus-visible",
        ".controls-bar",
        ".kbd-help",
        ".badge",
        ".badge-err",
        ".badge-warn",
        ".badge-ok",
        ".badge-mock",
        ".badge-info",
        "prefers-reduced-motion: reduce",
        "body.reduced-motion",
    ] {
        assert!(css.contains(needle), "mimic.css lacks {needle}");
    }
    assert!(html.contains("skip-link"), "page.html lacks skip-link");
    assert!(
        html.contains("href=\"#app\""),
        "page.html skip link must target #app"
    );
    assert!(
        html.contains("id=\"app\" tabindex=\"-1\""),
        "page.html main must have tabindex=\"-1\""
    );
}
