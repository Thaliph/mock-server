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

#[tokio::test]
async fn gw_61_access_lines_and_metrics_direction_gateway_bounded_authority_and_no_client_leak() {
    let logs = capture_logs();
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

    let json_view = view.to_json();
    let (api, _api_tx) = mesh_api_live((json_view, "\"1-gw61\"".into()), TIMEOUT).await;
    let dir = tempfile::tempdir().unwrap();
    let auth_file = dir.path().join("auth-cred");
    std::fs::write(&auth_file, "gw-test-cred").unwrap();
    let config = GatewayConfig {
        ports: vec![port],
        controller: Some(GatewayController {
            url: format!("https://{}", api.addr),
            ca: api.ca_pem.clone(),
            token_file: auth_file,
            gateway_name: "web-gw".into(),
        }),
        stream_idle_timeout: Duration::from_millis(200),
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
    assert_eq!(access_lines.len(), 202, "expected 202 access lines");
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

    let last = &access_lines[201];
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
