//! GW-61 and GW-58 (access line for stream idle timeout): gateway access logs,
//! `direction="gateway"` RED/active/accept/mesh metrics, bounded `authority` labels, and
//! zero client secret leakage (spec §7.10).

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::capture_logs;
use common::gateway_rig::free_port;
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use mesh_api::mesh_api_live;
use mimic_core::gateway::view::{GatewayRouteView, GatewayView, ListenerView};
use mimic_core::mesh::policy::{Policy, defaults};
use mimic_core::mesh::route::{BackendView, MatchView, PathView, RuleView};
use mimic_core::mesh::view::{FORMAT, ServiceView};
use mimic_runtime::admin;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::gateway::config::{GatewayConfig, GatewayController};
use mimic_sidecar::gateway::follow::GatewayFollower;
use mimic_sidecar::gateway::serve::Gateway;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

const TIMEOUT: Duration = Duration::from_secs(5);

fn vip(last: u8) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 244, 4, last)), 80)
}

fn svc_view(pods: Vec<SocketAddr>, policy: Option<Policy>) -> ServiceView {
    let eps: Vec<_> = pods
        .into_iter()
        .map(|a| json!({"ip": a.ip(), "port": a.port(), "ready": true}))
        .collect();
    serde_json::from_value(json!({
        "endpoints": { "80": eps },
        "generations": {},
        "ips": [],
        "policy": policy.unwrap_or_else(defaults),
        "ports": { "80": { "name": "http", "targetPort": 80 } }
    }))
    .unwrap()
}

fn gw_view(
    port: u16,
    listeners: Vec<ListenerView>,
    services: BTreeMap<String, ServiceView>,
) -> GatewayView {
    let mut map = BTreeMap::new();
    map.insert(port, listeners);
    let value = json!({
        "format": FORMAT,
        "gateway": "shop/web-gw",
        "generations": {},
        "listeners": map,
        "services": services,
    });
    GatewayView::from_json(&value.to_string()).expect("gateway view")
}

fn counter_for(metrics: &str, name: &str, needles: &[&str]) -> f64 {
    metrics
        .lines()
        .filter(|l| l.starts_with(name) && needles.iter().all(|n| l.contains(n)))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

/// A backend that answers `200` `ok` to every request, `/slow-idle` after 700 ms.
async fn spawn_pod() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pod_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<hyper::body::Incoming>| async move {
                    let path = req.uri().path().to_string();
                    let _ = req.into_body().collect().await;
                    if path == "/slow-idle" {
                        tokio::time::sleep(Duration::from_millis(700)).await;
                    }
                    Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .auto_date_header(false)
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    pod_addr
}

/// A gateway on `port` that follows `view`, ready, with its metrics.
struct Rig {
    gw: Arc<Gateway>,
    addr: SocketAddr,
    metrics: Arc<Metrics>,
    _dir: tempfile::TempDir,
    _api_tx: tokio::sync::watch::Sender<(String, String)>,
}

impl Rig {
    async fn start(
        port: u16,
        view: GatewayView,
        redirect: BTreeMap<SocketAddr, SocketAddr>,
        stream_idle_timeout: Duration,
    ) -> Rig {
        let json_view = view.to_json();
        let (api, api_tx) = mesh_api_live((json_view, "\"1-gw61\"".into()), TIMEOUT).await;
        let dir = tempfile::tempdir().unwrap();
        let auth_file = dir.path().join("auth-cred");
        std::fs::write(&auth_file, "gw-test-cred").unwrap();
        let config = GatewayConfig {
            ports: vec![port],
            controller: Some(GatewayController {
                url: format!("https://{}", api.addr),
                ca: api.ca_pem.clone(),
                server_name: None,
                token_file: auth_file,
                gateway_name: "web-gw".into(),
            }),
            stream_idle_timeout,
            seed: Some(7),
            redirect,
            ..GatewayConfig::default()
        };
        let gw = Gateway::new(config.clone());
        let follower = GatewayFollower::new(&config, gw.state().clone())
            .unwrap()
            .unwrap();
        let listeners = gw.bind(false).expect("bind gateway");
        let addr = listeners[0].1;
        gw.spawn(listeners);
        let mut metrics = Metrics::new("gateway", "test");
        gw.state().register(&mut metrics);
        let metrics = Arc::new(metrics);
        let router = admin::router(metrics.clone(), gw.readiness());
        tokio::spawn(follower.run(std::future::pending()));
        tokio::spawn(gw.state().clone().run_age(std::future::pending()));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let req = axum::http::Request::get("/readyz")
                .body(axum::body::Body::empty())
                .unwrap();
            if router.clone().oneshot(req).await.unwrap().status().as_u16() == 200 {
                break;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Rig {
            gw,
            addr,
            metrics,
            _dir: dir,
            _api_tx: api_tx,
        }
    }
}

#[tokio::test]
async fn gw_61_access_lines_and_metrics_direction_gateway_bounded_authority_and_no_client_leak() {
    let logs = capture_logs();
    let pod_addr = spawn_pod().await;

    let pod_vip = vip(10);
    let mut redirect = BTreeMap::new();
    redirect.insert(pod_vip, pod_addr);
    let mut no_retry = defaults();
    no_retry.retries = 0;

    let mut services = BTreeMap::new();
    services.insert(
        "shop/orders".to_string(),
        svc_view(vec![pod_vip], Some(no_retry)),
    );
    let port = free_port();
    let view = gw_view(
        port,
        vec![ListenerView {
            certificates: None,
            hostname: "*.example.com".to_string(),
            name: "http".to_string(),
            routes: vec![GatewayRouteView {
                hostnames: vec!["*.example.com".to_string()],
                name: "shop/web".to_string(),
                rules: vec![RuleView {
                    name: None,
                    matches: vec![MatchView {
                        path: Some(PathView {
                            kind: "PathPrefix".to_string(),
                            value: "/".to_string(),
                        }),
                        ..MatchView::default()
                    }],
                    filters: None,
                    timeouts: None,
                    backends: vec![BackendView {
                        invalid: None,
                        service: Some("shop/orders".to_string()),
                        port: Some(80),
                        weight: 1,
                    }],
                }],
            }],
        }],
        services,
    );

    let rig = Rig::start(port, view, redirect, Duration::from_millis(200)).await;
    let (gw, addr, metrics) = (&rig.gw, rig.addr, &rig.metrics);

    // 1. Routed request: keep connection briefly open to verify active connections gauge.
    let mut client = TcpStream::connect(addr).await.unwrap();
    client
        .write_all(
            b"GET /items/42?secret=canary-query-val HTTP/1.1\r\n\
Host: x.example.com\r\n\
X-Client-Header: canary-header-val\r\n\
Cookie: sid=canary-cookie-val\r\n\r\n",
        )
        .await
        .unwrap();
    let mut resp_buf = [0u8; 512];
    let n = tokio::time::timeout(TIMEOUT, client.read(&mut resp_buf))
        .await
        .unwrap()
        .unwrap();
    let resp_text = String::from_utf8_lossy(&resp_buf[..n]);
    assert!(resp_text.starts_with("HTTP/1.1 200"));

    let encoded_open = metrics.encode();
    assert_eq!(
        counter_for(
            &encoded_open,
            "mimic_proxy_active_connections",
            &["direction=\"gateway\""],
        ),
        1.0,
        "active connections gauge must track open gateway connections"
    );
    assert_eq!(
        counter_for(
            &encoded_open,
            "mimic_build_info",
            &["component=\"gateway\""],
        ),
        1.0
    );
    drop(client);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 2. 200 unmatched hosts -> authority="(other)" only, zero client host/path cardinality.
    for i in 0..200 {
        let mut c = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /canary-path-val/{i} HTTP/1.1\r\nHost: rand-{i}.unmatched.invalid\r\nConnection: close\r\n\r\n"
        );
        c.write_all(req.as_bytes()).await.unwrap();
        let mut sink = Vec::new();
        let _ = c.read_to_end(&mut sink).await;
    }

    // 3. Stream idle timeout writes access line with result: timeout, timeout: idle.
    let mut slow = TcpStream::connect(addr).await.unwrap();
    slow.write_all(b"GET /slow-idle HTTP/1.1\r\nHost: x.example.com\r\n\r\n")
        .await
        .unwrap();
    let mut sink = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), slow.read_to_end(&mut sink)).await;

    logs.settled().await;
    let access_lines = logs.access();
    // The routed requests always write their line; the 200 `no-route` lines follow the limit
    // of the refusal lines (#762).
    let routed = access_lines
        .iter()
        .filter(|l| l["reason"].is_null())
        .count();
    assert_eq!(routed, 2, "the routed lines");
    let refused = access_lines
        .iter()
        .filter(|l| l["reason"] == "no-route")
        .count();
    assert!((10..=200).contains(&refused), "{refused} no-route lines");
    assert_eq!(routed + refused, access_lines.len());
    let first = &access_lines[0];
    assert_eq!(first["direction"], "gateway");
    assert_eq!(first["dst"], addr.to_string());
    assert_eq!(first["authority"], "*.example.com");
    assert_eq!(first["listener"], "http");
    assert_eq!(first["route"], "shop/web");
    assert_eq!(first["rule"], 0);
    assert_eq!(first["backend"], "shop/orders:80");
    assert_eq!(first["upstream"], pod_vip.to_string());
    assert_eq!(first["attempts"], 1);
    assert_eq!(first["status"], 200);
    assert!(first.get("src").is_none() && first.get("client").is_none());

    let last = access_lines.last().unwrap();
    assert_eq!(last["direction"], "gateway");
    assert_eq!(last["result"], "timeout");
    assert_eq!(last["timeout"], "idle");

    let all_logs = logs.text();
    for secret in [
        "canary-query-val",
        "canary-header-val",
        "canary-cookie-val",
        "rand-0.unmatched.invalid",
    ] {
        assert!(!all_logs.contains(secret), "client string leaked to logs");
    }

    let encoded = metrics.encode();
    assert_eq!(
        counter_for(
            &encoded,
            "mimic_proxy_active_connections",
            &["direction=\"gateway\""],
        ),
        0.0
    );
    assert_eq!(
        counter_for(
            &encoded,
            "mimic_http_requests_total",
            &[
                "direction=\"gateway\"",
                "authority=\"*.example.com\"",
                "status_class=\"2xx\"",
            ],
        ),
        1.0
    );
    assert_eq!(
        counter_for(
            &encoded,
            "mimic_http_requests_total",
            &[
                "direction=\"gateway\"",
                "authority=\"(other)\"",
                "status_class=\"4xx\"",
            ],
        ),
        200.0
    );
    assert!(
        counter_for(
            &encoded,
            "mimic_mesh_requests_total",
            &[
                "service=\"shop/web-gw\"",
                "route=\"shop/web\"",
                "backend=\"shop/orders:80\"",
            ],
        ) >= 1.0
    );
    for forbidden in [
        "x.example.com",
        "unmatched.invalid",
        "rand-",
        "canary-path-val",
        "canary-query-val",
        "canary-header-val",
        "canary-cookie-val",
    ] {
        assert!(
            !encoded.contains(forbidden),
            "client value leaked to /metrics"
        );
    }

    gw.shutdown();
    gw.drain(Duration::from_secs(2)).await;
}

/// A view on `port` whose only route sends `x.example.com` to the backend `pod_vip`.
fn x_example_view(port: u16, pod_vip: SocketAddr) -> GatewayView {
    let mut services = BTreeMap::new();
    services.insert("shop/orders".to_string(), svc_view(vec![pod_vip], None));
    gw_view(
        port,
        vec![ListenerView {
            certificates: None,
            hostname: "*".to_string(),
            name: "http".to_string(),
            routes: vec![GatewayRouteView {
                hostnames: vec!["x.example.com".to_string()],
                name: "shop/web".to_string(),
                rules: vec![RuleView {
                    name: None,
                    matches: vec![MatchView {
                        path: Some(PathView {
                            kind: "PathPrefix".to_string(),
                            value: "/".to_string(),
                        }),
                        ..MatchView::default()
                    }],
                    filters: None,
                    timeouts: None,
                    backends: vec![BackendView {
                        invalid: None,
                        service: Some("shop/orders".to_string()),
                        port: Some(80),
                        weight: 1,
                    }],
                }],
            }],
        }],
        services,
    )
}

/// A gateway with the route of [`x_example_view`] to a running backend.
async fn x_example_rig() -> Rig {
    let pod_vip = vip(20);
    let redirect = BTreeMap::from([(pod_vip, spawn_pod().await)]);
    let port = free_port();
    Rig::start(
        port,
        x_example_view(port, pod_vip),
        redirect,
        Duration::from_secs(5),
    )
    .await
}

/// The access lines with `reason` plus the `suppressed` of the WARN lines of that reason; each
/// WARN line has `direction: gateway` and is not an access line.
fn refusals_logged(lines: &[serde_json::Value], reason: &str) -> u64 {
    let access = lines
        .iter()
        .filter(|l| l["target"] == "access" && l["reason"] == reason)
        .count() as u64;
    let warned: u64 = lines
        .iter()
        .filter(|l| l["message"] == "refusal log limit reached" && l["reason"] == reason)
        .map(|l| {
            assert_eq!(l["direction"], "gateway", "the direction of the warning");
            assert_eq!(l["level"], "WARN", "the level of the warning");
            assert_ne!(l["target"], "access", "the warning is not an access line");
            l["suppressed"].as_u64().expect("suppressed")
        })
        .sum();
    access + warned
}

fn requests_total(rig: &Rig, class: &str) -> f64 {
    counter_for(
        &rig.metrics.encode(),
        "mimic_http_requests_total",
        &[
            "direction=\"gateway\"",
            &format!("status_class=\"{class}\""),
        ],
    )
}

/// A path segment the value detectors of the access line replace (a token), and a field value.
const PATH_CANARY: &str = "glpat-canarypath762";
const FIELD_CANARY: &str = "canary-field-762";

/// `GET http://host/path` on `sender`: the status and the `x-mimic-error` of the answer.
async fn h2_get(mut sender: common::H2Sender, host: &str, path: String) -> (u16, String) {
    let req = Request::get(format!("http://{host}{path}"))
        .header("x-canary", FIELD_CANARY)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let res = tokio::time::timeout(TIMEOUT, sender.send_request(req))
        .await
        .expect("an answer in time")
        .expect("an answer");
    let status = res.status().as_u16();
    let error = res
        .headers()
        .get("x-mimic-error")
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .unwrap_or_default();
    let _ = res.into_body().collect().await;
    (status, error)
}

#[tokio::test]
async fn gw_71_a_no_route_flood_on_http2_writes_at_most_10_lines_a_second() {
    let logs = capture_logs();
    let rig = x_example_rig().await;
    let before = requests_total(&rig, "4xx");
    let sender = common::h2_client(rig.addr).await;
    let no_route = (404, "no-route".to_string());
    let flood = |i: usize| {
        h2_get(
            sender.clone(),
            "nothing.invalid",
            format!("/r/{i}/{PATH_CANARY}"),
        )
    };

    let start = Instant::now();
    for i in 0..10 {
        assert_eq!(flood(i).await, no_route, "request {i}");
    }
    let mut tasks = tokio::task::JoinSet::new();
    let mut routed = 0;
    for i in 10..500 {
        while tasks.len() >= 32 {
            let (want, got) = tasks.join_next().await.unwrap().unwrap();
            assert_eq!(got, want);
        }
        if i % 49 == 0 {
            // HTTP/1: the backend speaks only HTTP/1.
            let ok = format!(
                "GET /ok/{routed} HTTP/1.1\r\nHost: x.example.com\r\nConnection: close\r\n\r\n"
            );
            let addr = rig.addr;
            tasks
                .spawn(async move { ((200, String::new()), h1_answer(addr, ok.as_bytes()).await) });
            routed += 1;
        }
        let refused = flood(i);
        let want = no_route.clone();
        tasks.spawn(async move { (want, refused.await) });
    }
    while let Some(joined) = tasks.join_next().await {
        let (want, got) = joined.unwrap();
        assert_eq!(got, want);
    }
    let elapsed = start.elapsed();
    assert_eq!(routed, 10);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(flood(500).await, no_route);

    logs.settled().await;
    let lines = logs.json();
    let access: Vec<_> = lines.iter().filter(|l| l["target"] == "access").collect();
    let refused: Vec<_> = access
        .iter()
        .filter(|l| l["reason"] == "no-route")
        .collect();
    for (i, line) in refused.iter().take(10).enumerate() {
        assert_eq!(line["direction"], "gateway");
        let path = line["path"].as_str().unwrap_or_default();
        assert!(path.starts_with(&format!("/r/{i}/")), "line {i} has {path}");
    }
    let most = 10 * (elapsed.as_secs_f64().ceil() as usize + 1) + 1;
    assert!(
        refused.len() <= most,
        "{} lines over {elapsed:?}",
        refused.len()
    );
    assert!(
        lines
            .iter()
            .any(|l| l["message"] == "refusal log limit reached"
                && l["direction"] == "gateway"
                && l["reason"] == "no-route"
                && l["suppressed"].as_u64().is_some_and(|n| n > 0))
    );
    assert_eq!(refusals_logged(&lines, "no-route"), 501);
    assert_eq!(requests_total(&rig, "4xx") - before, 501.0);
    let ok: Vec<_> = access.iter().filter(|l| l["status"] == 200).collect();
    assert_eq!(ok.len(), 10, "the routed lines");
    let text = logs.text();
    assert!(
        !text.contains("canarypath762"),
        "the path canary was logged"
    );
    assert!(!text.contains(FIELD_CANARY), "the field canary was logged");

    rig.gw.shutdown();
    rig.gw.drain(Duration::from_secs(2)).await;
}

/// Sends `raw` on a new connection: the status and the `x-mimic-error` of the answer, once the
/// gateway closed the connection (an answer without `x-mimic-error` gives an empty one).
async fn h1_answer(addr: SocketAddr, raw: &[u8]) -> (u16, String) {
    let mut c = TcpStream::connect(addr).await.unwrap();
    c.write_all(raw).await.unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match tokio::time::timeout(TIMEOUT, c.read(&mut chunk))
            .await
            .expect("the connection closes")
        {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let text = String::from_utf8_lossy(&buf).to_lowercase();
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let error = text
        .lines()
        .find_map(|l| l.strip_prefix("x-mimic-error: "))
        .unwrap_or_default()
        .trim()
        .to_string();
    (status, error)
}

#[tokio::test]
async fn gw_72_http1_refusals_are_limited_per_reason_and_all_counted() {
    let logs = capture_logs();
    let rig = x_example_rig().await;
    let (before_4xx, before_5xx) = (requests_total(&rig, "4xx"), requests_total(&rig, "5xx"));
    let big = format!(
        "GET / HTTP/1.1\r\nHost: x.example.com\r\nX-Big: {}\r\n\r\n",
        "a".repeat(65 * 1024)
    );
    let kinds: [(&[u8], u16, &str); 4] = [
        (
            b"GET / HTTP/1.1\r\nHost: x.example.com\r\nX: a\r\n  folded\r\n\r\n",
            400,
            "invalid-request",
        ),
        (big.as_bytes(), 431, "invalid-request"),
        (
            b"POST / HTTP/1.1\r\nHost: x.example.com\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n",
            400,
            "invalid-request",
        ),
        (
            b"GET /ws HTTP/1.1\r\nHost: x.example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            501,
            "unsupported",
        ),
    ];
    let start = Instant::now();
    for (k, (raw, status, error)) in kinds.iter().enumerate() {
        for _ in 0..30 {
            assert_eq!(
                h1_answer(rig.addr, raw).await,
                (*status, error.to_string()),
                "kind {k}"
            );
        }
    }
    tokio::time::sleep(Duration::from_millis(1100)).await;
    for (k, (raw, status, error)) in kinds.iter().enumerate() {
        assert_eq!(
            h1_answer(rig.addr, raw).await,
            (*status, error.to_string()),
            "kind {k}"
        );
    }
    let elapsed = start.elapsed();

    logs.settled().await;
    let lines = logs.json();
    // Like GW-71: 10 lines for each window of one second, and the window of the last refusal.
    let most = 10 * (elapsed.as_secs_f64().ceil() as usize + 1) + 1;
    for reason in ["invalid-request", "unsupported"] {
        let written = lines
            .iter()
            .filter(|l| l["target"] == "access" && l["reason"] == reason)
            .count();
        assert!(
            written <= most,
            "{written} access lines for {reason} over {elapsed:?}"
        );
    }
    for line in lines.iter().filter(|l| l["target"] == "access") {
        let want = match line["status"].as_u64() {
            Some(400 | 431) => "invalid-request",
            Some(501) => "unsupported",
            other => panic!("an access line with status {other:?}"),
        };
        assert_eq!(line["reason"], want, "the reason of a refusal");
        assert_eq!(line["direction"], "gateway");
    }
    for reason in ["invalid-request", "unsupported"] {
        let warned = lines
            .iter()
            .any(|l| l["message"] == "refusal log limit reached" && l["reason"] == reason);
        assert!(warned, "no warning for {reason}");
    }
    assert_eq!(refusals_logged(&lines, "invalid-request"), 93);
    assert_eq!(requests_total(&rig, "4xx") - before_4xx, 93.0);
    assert_eq!(refusals_logged(&lines, "unsupported"), 31);
    assert_eq!(requests_total(&rig, "5xx") - before_5xx, 31.0);

    rig.gw.shutdown();
    rig.gw.drain(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn gw_156_the_refusals_count_in_the_mesh_metrics() {
    let _logs = capture_logs();
    let port = free_port();
    let view = x_example_view(port, vip(10));
    let rig = Rig::start(port, view, BTreeMap::new(), TIMEOUT).await;
    // The head reader refuses the first request, the edge check the second one.
    for (head, count) in [
        (
            "GET / HTTP/1.1\r\nHost: a.example.com\r\nHost: b.example.com\r\n",
            1,
        ),
        ("GET /a/../b HTTP/1.1\r\nHost: x.example.com\r\n", 1),
        ("GET / HTTP/1.1\r\nHost: other.test\r\n", 20),
    ] {
        for _ in 0..count {
            let mut client = TcpStream::connect(rig.addr).await.unwrap();
            let head = format!("{head}Connection: close\r\n\r\n");
            client.write_all(head.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            tokio::time::timeout(TIMEOUT, client.read_to_end(&mut answer))
                .await
                .expect("the connection closes")
                .unwrap();
            assert!(answer.starts_with(b"HTTP/1.1 40"));
        }
    }
    let encoded = rig.metrics.encode();
    for (reason, count) in [("invalid-request", 2.0), ("no-route", 20.0)] {
        let reason = format!("reason=\"{reason}\"");
        let labels = [
            "service=\"shop/web-gw\"",
            "route=\"none\"",
            "backend=\"none\"",
            "status_class=\"4xx\"",
            reason.as_str(),
        ];
        assert_eq!(
            counter_for(&encoded, "mimic_mesh_requests_total", &labels),
            count,
            "{reason}"
        );
    }
    rig.gw.shutdown();
    rig.gw.drain(Duration::from_secs(2)).await;
}
