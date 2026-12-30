//! GW-53, GW-54, GW-55: gateway hostname/path routing, weighted P2C backends, error answers,
//! mesh retries, ClusterIP fallback, timeouts, mirrors, faults, circuit breaker, trusted refusals,
//! and stale view fallback (spec §7.10). TRC-04: the trace fields of the application (§4.2).

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::gateway_rig::free_port;
use common::trace::{
    Proto, REQUEST, Refusals, TracePod, assert_answered, call, fields, trace_fields,
};
use common::{capture_logs, closed_port, h2_client, until};
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mesh_api::mesh_api_live;
use mimic_core::gateway::view::{GatewayRouteView, GatewayView, ListenerView};
use mimic_core::mesh::policy::{Fault, FaultAbort, Policy, defaults};
use mimic_core::mesh::route::{BackendView, MatchView, PathView, RuleView, TimeoutsView};
use mimic_core::mesh::view::{FORMAT, ServiceView};
use mimic_core::proxy::H2_PREFACE;
use mimic_runtime::admin;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::gateway::config::{GatewayConfig, GatewayController};
use mimic_sidecar::gateway::follow::GatewayFollower;
use mimic_sidecar::gateway::serve::Gateway;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tower::ServiceExt;

struct DualPod {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    delay: Arc<std::sync::atomic::AtomicU64>,
}

impl DualPod {
    async fn start(name: &'static str, refuse_with_endpoint: Option<SocketAddr>) -> DualPod {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let delay = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (hits_in, delay_in) = (hits.clone(), delay.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = listener.accept().await else {
                    return;
                };
                let (hits, delay) = (hits_in.clone(), delay_in.clone());
                tokio::spawn(async move {
                    let mut prefix = Vec::with_capacity(H2_PREFACE.len());
                    let mut buf = [0u8; 24];
                    let h2 = loop {
                        let Ok(n) = tcp.read(&mut buf[..H2_PREFACE.len() - prefix.len()]).await
                        else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        prefix.extend_from_slice(&buf[..n]);
                        if !H2_PREFACE.starts_with(&prefix) {
                            break false;
                        }
                        if prefix.len() == H2_PREFACE.len() {
                            break true;
                        }
                    };
                    let stream = mimic_sidecar::transport::Stream::plain_with_prefix(tcp, prefix);
                    let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let (hits, delay) = (hits.clone(), delay.clone());
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            let host = req
                                .uri()
                                .authority()
                                .map(|a| a.as_str().to_string())
                                .or_else(|| {
                                    req.headers()
                                        .get(hyper::header::HOST)
                                        .and_then(|v| v.to_str().ok())
                                        .map(str::to_string)
                                })
                                .unwrap_or_default();
                            let _ = req.into_body().collect().await;
                            let ms = delay.load(Ordering::SeqCst);
                            if ms > 0 {
                                tokio::time::sleep(Duration::from_millis(ms)).await;
                            }
                            if let Some(ep) = refuse_with_endpoint {
                                return Ok::<_, std::convert::Infallible>(
                                    Response::builder()
                                        .status(503)
                                        .header("x-mimic-error", "overloaded")
                                        .header("x-mimic-endpoint", ep.to_string())
                                        .body(Full::new(Bytes::new()))
                                        .unwrap(),
                                );
                            }
                            Ok::<_, std::convert::Infallible>(
                                Response::builder()
                                    .status(200)
                                    .header("x-pod-name", name)
                                    .header("x-seen-host", host)
                                    .body(Full::new(Bytes::from(name)))
                                    .unwrap(),
                            )
                        }
                    });
                    if h2 {
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    } else {
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    }
                });
            }
        });
        DualPod { addr, hits, delay }
    }
}

fn vip(last: u8, port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 244, 1, last)), port)
}

fn cluster_vip(last: u8, port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 96, 0, last)), port)
}

fn svc_with_port(
    port: u16,
    ips: Vec<IpAddr>,
    endpoints: Vec<SocketAddr>,
    policy: Policy,
) -> ServiceView {
    let eps: Vec<_> = endpoints
        .into_iter()
        .map(|a| json!({"ip": a.ip(), "port": a.port(), "ready": true}))
        .collect();
    let ips_json: Vec<String> = ips.into_iter().map(|i| i.to_string()).collect();
    serde_json::from_value(json!({
        "endpoints": { port.to_string(): eps },
        "generations": {},
        "ips": ips_json,
        "policy": policy,
        "ports": { port.to_string(): { "name": "http", "targetPort": port } }
    }))
    .unwrap()
}

fn exact_match(path: &str) -> MatchView {
    MatchView {
        path: Some(PathView {
            kind: "Exact".into(),
            value: path.into(),
        }),
        method: None,
        headers: Vec::new(),
        query_params: Vec::new(),
    }
}

fn prefix_match(path: &str) -> MatchView {
    MatchView {
        path: Some(PathView {
            kind: "PathPrefix".into(),
            value: path.into(),
        }),
        method: None,
        headers: Vec::new(),
        query_params: Vec::new(),
    }
}

fn backend_ref(service: &str, port: u16, weight: u32) -> BackendView {
    BackendView {
        service: Some(service.into()),
        port: Some(port),
        weight,
        invalid: None,
    }
}

fn invalid_backend_ref(weight: u32) -> BackendView {
    BackendView {
        service: None,
        port: None,
        weight,
        invalid: Some(true),
    }
}

fn rule(matches: Vec<MatchView>, backends: Vec<BackendView>) -> RuleView {
    RuleView {
        name: None,
        matches,
        backends,
        filters: None,
        timeouts: None,
    }
}

struct Rig {
    port: u16,
    gateway: Arc<Gateway>,
    metrics: Arc<Metrics>,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn start_on(
        port: u16,
        api: &mesh_api::MeshApi,
        redirect: BTreeMap<SocketAddr, SocketAddr>,
        tune: impl FnOnce(&mut GatewayConfig),
    ) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let auth_file = dir.path().join("auth-cred");
        std::fs::write(&auth_file, "gw-test-cred").unwrap();
        let mut config = GatewayConfig {
            ports: vec![port],
            controller: Some(GatewayController {
                url: format!("https://{}", api.addr),
                ca: api.ca_pem.clone(),
                server_name: None,
                token_file: auth_file,
                gateway_name: "web".into(),
            }),
            seed: Some(7),
            avoid_failed_for: Duration::from_secs(5),
            refusal_delay: Duration::from_millis(15),
            redirect,
            ..GatewayConfig::default()
        };
        tune(&mut config);
        let gateway = Gateway::new(config.clone());
        let follower = GatewayFollower::new(&config, gateway.state().clone())
            .unwrap()
            .unwrap();
        let listeners = gateway.bind(false).unwrap();
        gateway.spawn(listeners);
        let mut metrics = Metrics::new("gateway", "test");
        gateway.state().register(&mut metrics);
        let metrics = Arc::new(metrics);
        let router = admin::router(metrics.clone(), gateway.readiness());
        tokio::spawn(follower.run(std::future::pending()));
        tokio::spawn(gateway.state().clone().run_age(std::future::pending()));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let req = axum::http::Request::get("/readyz")
                .body(axum::body::Body::empty())
                .unwrap();
            let status = router.clone().oneshot(req).await.unwrap().status().as_u16();
            if status == 200 {
                break;
            }
            assert!(Instant::now() < deadline, "gateway never became ready");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Rig {
            port,
            gateway,
            metrics,
            _dir: dir,
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.gateway.shutdown();
    }
}

async fn http1_get(port: u16, host: &str, path: &str) -> (u16, hyper::HeaderMap, Bytes) {
    http1_get_with(port, host, path, 0).await
}

/// As `http1_get`, with one more field of `size` bytes.
async fn http1_get_with(
    port: u16,
    host: &str,
    path: &str,
    size: usize,
) -> (u16, hyper::HeaderMap, Bytes) {
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::get(path)
        .header(hyper::header::HOST, host)
        .header("x-pad", "a".repeat(size))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let res = sender.send_request(req).await.unwrap();
    let status = res.status().as_u16();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body)
}

#[tokio::test]
async fn gw_53_hostname_routing_h1_and_h2_preserves_host_and_hot_reloads_view() {
    let _logs = capture_logs();
    let exact = DualPod::start("exact", None).await;
    let wild = DualPod::start("wild", None).await;
    let any = DualPod::start("any", None).await;

    let (ep_exact, ep_wild, ep_any) = (vip(1, 8080), vip(2, 8080), vip(3, 8080));
    let redirect = BTreeMap::from([
        (ep_exact, exact.addr),
        (ep_wild, wild.addr),
        (ep_any, any.addr),
    ]);

    let port = free_port();
    let build_view = |gen_n: i64, exact_target: &str, p: u16| {
        let services = BTreeMap::from([
            (
                "shop/exact".into(),
                svc_with_port(80, vec![], vec![ep_exact], defaults()),
            ),
            (
                "shop/wild".into(),
                svc_with_port(80, vec![], vec![ep_wild], defaults()),
            ),
            (
                "shop/any".into(),
                svc_with_port(80, vec![], vec![ep_any], defaults()),
            ),
        ]);
        let listeners = BTreeMap::from([(
            p,
            vec![
                ListenerView {
                    certificates: None,
                    hostname: "api.example.com".into(),
                    name: "api".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["api.example.com".into()],
                        name: "shop/exact".into(),
                        rules: vec![rule(
                            vec![exact_match("/")],
                            vec![backend_ref(exact_target, 80, 1)],
                        )],
                    }],
                },
                ListenerView {
                    certificates: None,
                    hostname: "*.example.com".into(),
                    name: "wild".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["*.example.com".into()],
                        name: "shop/wild".into(),
                        rules: vec![rule(
                            vec![prefix_match("/")],
                            vec![backend_ref("shop/wild", 80, 1)],
                        )],
                    }],
                },
                ListenerView {
                    certificates: None,
                    hostname: "*".into(),
                    name: "any".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["*".into()],
                        name: "shop/any".into(),
                        rules: vec![rule(
                            vec![prefix_match("/")],
                            vec![backend_ref("shop/any", 80, 1)],
                        )],
                    }],
                },
            ],
        )]);
        GatewayView {
            format: FORMAT,
            gateway: "shop/web".into(),
            generations: BTreeMap::from([("gateway/shop/web@u1".into(), gen_n)]),
            identities: None,
            listeners,
            pending: None,
            services,
            tls: None,
        }
        .to_json()
    };

    let (api, tx) = mesh_api_live(
        (build_view(1, "shop/exact", port), "\"v1\"".into()),
        Duration::from_secs(30),
    )
    .await;
    let rig = Rig::start_on(port, &api, redirect, |_| {}).await;

    let mut h2 = h2_client(SocketAddr::from(([127, 0, 0, 1], rig.port))).await;
    for (host, want_pod) in [
        ("api.example.com", "exact"),
        ("API.example.com.", "exact"),
        ("api.example.com:80", "exact"),
        ("x.example.com", "wild"),
        ("a.b.example.com", "wild"),
        ("other.org", "any"),
        ("10.0.0.1", "any"),
    ] {
        let (st1, hdr1, body1) = http1_get(rig.port, host, "/").await;
        assert_eq!(st1, 200, "h1 {host}");
        assert_eq!(body1, want_pod, "h1 {host}");
        assert_eq!(hdr1["x-seen-host"].to_str().unwrap(), host);

        let req = Request::get("/")
            .uri(format!("http://{host}/"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        let res = h2.send_request(req).await.unwrap();
        assert_eq!(res.status().as_u16(), 200, "h2 {host}");
        let hdr2 = res
            .headers()
            .get("x-seen-host")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let body2 = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body2, want_pod, "h2 {host}");
        assert_eq!(hdr2, host);
    }

    // Exact `/` on `api.example.com` listener does not fall back to `*.example.com` on `/x`.
    let (st404, hdr404, body404) = http1_get(rig.port, "api.example.com", "/x").await;
    assert_eq!(st404, 404);
    assert_eq!(hdr404["x-mimic-error"], "no-route");
    assert!(body404.is_empty());

    // Hot-reload view so `api.example.com` points to `shop/wild`.
    tx.send((build_view(3, "shop/wild", rig.port), "\"v3\"".into()))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (st, _, body) = http1_get(rig.port, "api.example.com", "/").await;
        assert_eq!(st, 200);
        if body == "wild" {
            break;
        }
        assert!(Instant::now() < deadline, "hot reload did not apply");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn gw_54_weights_p2c_distribution_and_error_answers_no_endpoint_no_backend_invalid_backend() {
    let _logs = capture_logs();
    let (a1, a2, a3, b1) = (
        DualPod::start("a1", None).await,
        DualPod::start("a2", None).await,
        DualPod::start("a3", None).await,
        DualPod::start("b1", None).await,
    );
    let (va1, va2, va3, vb1) = (vip(11, 8080), vip(12, 8080), vip(13, 8080), vip(14, 8080));
    let redirect = BTreeMap::from([
        (va1, a1.addr),
        (va2, a2.addr),
        (va3, a3.addr),
        (vb1, b1.addr),
    ]);

    let make_view = |p: u16| {
        GatewayView {
            format: FORMAT,
            gateway: "shop/web".into(),
            generations: BTreeMap::from([("gateway/shop/web@u1".into(), 2)]),
            identities: None,
            listeners: BTreeMap::from([(
                p,
                vec![ListenerView {
                    certificates: None,
                    hostname: "*".into(),
                    name: "http".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["*".into()],
                        name: "shop/weighted".into(),
                        rules: vec![
                            rule(
                                vec![exact_match("/weight")],
                                vec![backend_ref("shop/a", 80, 90), backend_ref("shop/b", 80, 10)],
                            ),
                            rule(
                                vec![exact_match("/empty")],
                                vec![backend_ref("shop/empty", 80, 1)],
                            ),
                            rule(
                                vec![exact_match("/zero")],
                                vec![backend_ref("shop/a", 80, 0)],
                            ),
                            rule(vec![exact_match("/invalid")], vec![invalid_backend_ref(1)]),
                        ],
                    }],
                }],
            )]),
            pending: None,
            services: BTreeMap::from([
                (
                    "shop/a".into(),
                    svc_with_port(80, vec![], vec![va1, va2, va3], defaults()),
                ),
                (
                    "shop/b".into(),
                    svc_with_port(80, vec![], vec![vb1], defaults()),
                ),
                (
                    "shop/empty".into(),
                    svc_with_port(
                        80,
                        vec![IpAddr::V4(Ipv4Addr::new(10, 96, 0, 20))],
                        vec![],
                        defaults(),
                    ),
                ),
            ]),
            tls: None,
        }
        .to_json()
    };

    let port = free_port();
    let (api, _tx) =
        mesh_api_live((make_view(port), "\"v1\"".into()), Duration::from_secs(30)).await;
    let rig = Rig::start_on(port, &api, redirect, |_| {}).await;

    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", rig.port))
        .await
        .unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    for _ in 0..2000 {
        let req = Request::get("/weight")
            .header(hyper::header::HOST, "a.example.com")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let res = sender.send_request(req).await.unwrap();
        assert_eq!(res.status().as_u16(), 200);
        let _ = res.into_body().collect().await;
    }
    let b_hits = b1.hits.load(Ordering::SeqCst);
    assert!(
        (140..=260).contains(&b_hits),
        "expected b hits in 7..=13% of 2000, got {b_hits}"
    );
    assert!(a1.hits.load(Ordering::SeqCst) > 0);
    assert!(a2.hits.load(Ordering::SeqCst) > 0);
    assert!(a3.hits.load(Ordering::SeqCst) > 0);

    for (path, want_status, want_err) in [
        ("/empty", 503u16, "no-endpoint"),
        ("/zero", 500u16, "no-backend"),
        ("/invalid", 500u16, "invalid-backend"),
    ] {
        let (st, hdr, body) = http1_get(rig.port, "a.example.com", path).await;
        assert_eq!(st, want_status, "{path}");
        assert_eq!(hdr["x-mimic-error"], want_err, "{path}");
        assert_eq!(hdr["content-length"], "0", "{path}");
        assert!(body.is_empty(), "{path}");
    }

    let metrics = rig.metrics.encode();
    for pod in [va1, va2, va3] {
        let needle = format!(
            "mimic_mesh_endpoint_requests_total{{backend=\"shop/a:80\",endpoint=\"{pod}\",status_class=\"2xx\"}}"
        );
        assert!(metrics.contains(&needle), "missing {needle}");
    }
    for (backend, reason) in [("none", "no-backend"), ("invalid", "invalid-backend")] {
        let labels = format!("backend=\"{backend}\",status_class=\"5xx\",reason=\"{reason}\"");
        assert!(metrics.contains(&labels), "missing {labels}");
    }
}

#[tokio::test]
async fn gw_55_mesh_client_retries_clusterip_fallback_timeout_mirror_fault_breaker_refusal_and_stale_view()
 {
    let _logs = capture_logs();
    let v_refuse = vip(35, 8080);
    let (live, slow, mirror, refusing, cluster_pod, headless_pod) = (
        DualPod::start("live", None).await,
        DualPod::start("slow", None).await,
        DualPod::start("mirror", None).await,
        DualPod::start("refuse", Some(v_refuse)).await,
        DualPod::start("cluster", None).await,
        DualPod::start("headless", None).await,
    );
    slow.delay.store(1000, Ordering::SeqCst);

    let (dead1, dead2) = (closed_port().await, closed_port().await);
    let (v_dead1, v_dead2, v_live, v_slow, v_mirror, v_headless) = (
        vip(31, 8080),
        vip(32, 8080),
        vip(33, 8080),
        vip(34, 8080),
        vip(36, 8080),
        vip(37, 8080),
    );
    let (cip_live, cip_dead) = (cluster_vip(10, 80), cluster_vip(11, 80));

    let redirect = BTreeMap::from([
        (v_dead1, dead1),
        (v_dead2, dead2),
        (v_live, live.addr),
        (v_slow, slow.addr),
        (v_refuse, refusing.addr),
        (v_mirror, mirror.addr),
        (v_headless, headless_pod.addr),
        (cip_live, cluster_pod.addr),
        (cip_dead, dead1),
    ]);

    let mut abort_policy = defaults();
    abort_policy.faults = vec![Fault {
        abort: Some(FaultAbort {
            percent: 100,
            status: 503,
        }),
        delay: None,
        r#match: None,
    }];
    let mut breaker_policy = defaults();
    breaker_policy.circuit_breaker.max_requests = 1;

    let services = BTreeMap::from([
        (
            "shop/retry".into(),
            svc_with_port(80, vec![], vec![v_dead1, v_live], defaults()),
        ),
        (
            "shop/cluster".into(),
            svc_with_port(80, vec![cip_live.ip()], vec![v_dead1, v_dead2], defaults()),
        ),
        (
            "shop/alldead".into(),
            svc_with_port(80, vec![cip_dead.ip()], vec![v_dead1, v_dead2], defaults()),
        ),
        (
            "shop/slow".into(),
            svc_with_port(80, vec![], vec![v_slow], defaults()),
        ),
        (
            "shop/mirror".into(),
            svc_with_port(80, vec![], vec![v_mirror], defaults()),
        ),
        (
            "shop/abort".into(),
            svc_with_port(80, vec![], vec![v_live], abort_policy),
        ),
        (
            "shop/breaker".into(),
            svc_with_port(80, vec![], vec![v_slow], breaker_policy),
        ),
        (
            "shop/refusal".into(),
            svc_with_port(80, vec![], vec![v_refuse, v_live], defaults()),
        ),
        (
            "shop/headless".into(),
            svc_with_port(80, vec![], vec![v_headless], defaults()),
        ),
    ]);

    let rules = vec![
        rule(
            vec![exact_match("/retry")],
            vec![backend_ref("shop/retry", 80, 1)],
        ),
        rule(
            vec![exact_match("/cluster")],
            vec![backend_ref("shop/cluster", 80, 1)],
        ),
        rule(
            vec![exact_match("/alldead")],
            vec![backend_ref("shop/alldead", 80, 1)],
        ),
        RuleView {
            name: None,
            matches: vec![exact_match("/timeout")],
            backends: vec![backend_ref("shop/slow", 80, 1)],
            filters: None,
            timeouts: Some(TimeoutsView {
                request_ms: Some(200),
                backend_request_ms: None,
            }),
        },
        RuleView {
            name: None,
            matches: vec![exact_match("/mirror")],
            backends: vec![backend_ref("shop/retry", 80, 1)],
            filters: Some(
                serde_json::from_value(json!({
                    "mirrors": [{
                        "beforeModifier": false,
                        "denominator": 100,
                        "numerator": 100,
                        "port": 80,
                        "service": "shop/mirror"
                    }]
                }))
                .unwrap(),
            ),
            timeouts: None,
        },
        rule(
            vec![exact_match("/abort")],
            vec![backend_ref("shop/abort", 80, 1)],
        ),
        rule(
            vec![exact_match("/breaker")],
            vec![backend_ref("shop/breaker", 80, 1)],
        ),
        rule(
            vec![exact_match("/refusal")],
            vec![backend_ref("shop/refusal", 80, 1)],
        ),
        rule(
            vec![exact_match("/headless")],
            vec![backend_ref("shop/headless", 80, 1)],
        ),
    ];

    let make_view = |p: u16, gen_n: i64| {
        GatewayView {
            format: FORMAT,
            gateway: "shop/web".into(),
            generations: BTreeMap::from([("gateway/shop/web@u1".into(), gen_n)]),
            identities: None,
            listeners: BTreeMap::from([(
                p,
                vec![ListenerView {
                    certificates: None,
                    hostname: "*".into(),
                    name: "http".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["*".into()],
                        name: "shop/gw55".into(),
                        rules: rules.clone(),
                    }],
                }],
            )]),
            pending: None,
            services: services.clone(),
            tls: None,
        }
        .to_json()
    };

    let port = free_port();
    let (api, _tx) = mesh_api_live(
        (make_view(port, 1), "\"v1\"".into()),
        Duration::from_secs(30),
    )
    .await;
    let rig = Rig::start_on(port, &api, redirect, |c| {
        c.stale_after = Duration::from_millis(800);
    })
    .await;

    // Retry connect failure to live pod -> 200.
    let (st, _, body) = http1_get(rig.port, "a.example.com", "/retry").await;
    assert_eq!(st, 200);
    assert_eq!(body, "live");

    // All pods refuse -> falls back to ClusterIP -> 200.
    let (st, _, body) = http1_get(rig.port, "a.example.com", "/cluster").await;
    assert_eq!(st, 200);
    assert_eq!(body, "cluster");

    // All pods and ClusterIP refuse -> 503 connect-failed.
    let (st, hdr, _) = http1_get(rig.port, "a.example.com", "/alldead").await;
    assert_eq!(st, 503);
    assert_eq!(hdr["x-mimic-error"], "connect-failed");

    // Timeout 200ms vs 1s backend -> 504 timeout.
    let (st, hdr, _) = http1_get(rig.port, "a.example.com", "/timeout").await;
    assert_eq!(st, 504);
    assert_eq!(hdr["x-mimic-error"], "timeout");

    // 100% mirror -> client gets primary, mirror gets copy.
    let before_mirror = mirror.hits.load(Ordering::SeqCst);
    let (st, _, body) = http1_get(rig.port, "a.example.com", "/mirror").await;
    assert_eq!(st, 200);
    assert_eq!(body, "live");
    let wait_m = Instant::now() + Duration::from_secs(2);
    while mirror.hits.load(Ordering::SeqCst) <= before_mirror {
        assert!(Instant::now() < wait_m, "mirror did not fire");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The gateway does not send a copy of a very large head (its memory budget).
    let copies = mirror.hits.load(Ordering::SeqCst);
    let (st, _, body) = http1_get_with(rig.port, "a.example.com", "/mirror", 17 * 1024).await;
    assert_eq!((st, &body[..]), (200, &b"live"[..]));
    assert!(rig.metrics.encode().contains(
        "mimic_mesh_mirrored_total{backend=\"shop/mirror:80\",result=\"skipped_limit\"} 1"
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mirror.hits.load(Ordering::SeqCst), copies);

    // 100% abort fault -> 503 fault-injected.
    let (st, hdr, _) = http1_get(rig.port, "a.example.com", "/abort").await;
    assert_eq!(st, 503);
    assert_eq!(hdr["x-mimic-error"], "fault-injected");

    // Circuit breaker maxRequests=1 -> second concurrent -> 503 breaker-open.
    let slow_before = slow.hits.load(Ordering::SeqCst);
    let first = tokio::spawn(http1_get(rig.port, "a.example.com", "/breaker"));
    let wait_b = Instant::now() + Duration::from_secs(2);
    while slow.hits.load(Ordering::SeqCst) <= slow_before {
        assert!(Instant::now() < wait_b);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (st2, hdr2, _) = http1_get(rig.port, "a.example.com", "/breaker").await;
    assert_eq!(st2, 503);
    assert_eq!(hdr2["x-mimic-error"], "breaker-open");
    let (st1, _, _) = first.await.unwrap();
    assert_eq!(st1, 200);

    // Trusted refusal `overloaded` retried on second pod.
    let (st, _, body) = http1_get(rig.port, "a.example.com", "/refusal").await;
    assert_eq!(st, 200);
    assert_eq!(body, "live");
    assert!(refusing.hits.load(Ordering::SeqCst) >= 1);

    // Stale view (> 800ms): non-headless dials ClusterIP directly, headless keeps using its pods.
    tokio::time::sleep(Duration::from_millis(950)).await;
    let cluster_before = cluster_pod.hits.load(Ordering::SeqCst);
    let (st, _, body) = http1_get(rig.port, "a.example.com", "/cluster").await;
    assert_eq!(st, 200);
    assert_eq!(body, "cluster");
    assert_eq!(cluster_pod.hits.load(Ordering::SeqCst), cluster_before + 1);

    let headless_before = headless_pod.hits.load(Ordering::SeqCst);
    let (st, _, body) = http1_get(rig.port, "a.example.com", "/headless").await;
    assert_eq!(st, 200);
    assert_eq!(body, "headless");
    assert_eq!(
        headless_pod.hits.load(Ordering::SeqCst),
        headless_before + 1
    );

    let metrics = rig.metrics.encode();
    assert!(metrics.contains("mimic_mesh_fallbacks_total"), "{metrics}");
    assert!(
        metrics.contains(
            "mimic_mesh_retries_total{backend=\"shop/retry:80\",reason=\"connect_failed\"} 1"
        ),
        "{metrics}"
    );
}

#[tokio::test]
async fn trc_04_trace_fields_cross_the_gateway_with_a_retry_a_header_change_and_a_mirror() {
    let _logs = capture_logs();
    for proto in Proto::ALL {
        let refusals = Refusals::default();
        let pods = [
            TracePod::start_with(proto, refusals.clone(), None).await,
            TracePod::start_with(proto, refusals.clone(), None).await,
        ];
        let copy = TracePod::start(proto).await;
        let (a, b, c) = (vip(1, 8080), vip(2, 8080), vip(3, 8080));
        let redirect = BTreeMap::from([(a, pods[0].addr), (b, pods[1].addr), (c, copy.addr)]);
        let mut traced = rule(
            vec![prefix_match("/")],
            vec![backend_ref("shop/cart", 80, 1)],
        );
        traced.filters = Some(
            serde_json::from_value(json!({
                "mirrors": [{"denominator": 1, "numerator": 1, "port": 80, "service": "shop/copy"}],
                "requestHeaders": {"remove": ["x-debug"], "set": [{"name": "x-env", "value": "prod"}]}
            }))
            .unwrap(),
        );
        let port = free_port();
        let view = GatewayView {
            format: FORMAT,
            gateway: "shop/web".into(),
            generations: BTreeMap::from([("gateway/shop/web@u1".into(), 1)]),
            identities: None,
            listeners: BTreeMap::from([(
                port,
                vec![ListenerView {
                    certificates: None,
                    hostname: "*".into(),
                    name: "http".into(),
                    routes: vec![GatewayRouteView {
                        hostnames: vec!["*".into()],
                        name: "shop/trace".into(),
                        rules: vec![traced],
                    }],
                }],
            )]),
            pending: None,
            services: BTreeMap::from([
                (
                    "shop/cart".into(),
                    svc_with_port(80, vec![], vec![a, b], defaults()),
                ),
                (
                    "shop/copy".into(),
                    svc_with_port(80, vec![], vec![c], defaults()),
                ),
            ]),
            tls: None,
        }
        .to_json();
        let (api, _tx) = mesh_api_live((view, "\"v1\"".into()), Duration::from_secs(30)).await;
        let rig = Rig::start_on(port, &api, redirect, |_| {}).await;

        refusals.refuse_next(&BTreeMap::from([(pods[0].addr, a), (pods[1].addr, b)]));
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", rig.port))
            .await
            .unwrap();
        let got = call(tcp, proto, ("api.example.com", "/pkg.Cart/Get"), &REQUEST).await;
        assert_answered(&got, proto, &format!("gateway, {proto:?}"));

        for (n, pod) in pods.iter().enumerate() {
            let seen = pod.seen();
            assert_eq!(seen.len(), 1, "{proto:?}: the tries on pod {n}");
            assert_eq!(trace_fields(&seen[0]), fields(&REQUEST), "{proto:?}: {n}");
            assert_eq!(seen[0]["x-env"], "prod", "{proto:?}: the route changed it");
            assert!(!seen[0].contains_key("x-debug"), "{proto:?}: removed");
        }
        until("the copy", || copy.seen().len() == 1).await;
        let copied = trace_fields(&copy.seen()[0]);
        assert_eq!(copied, fields(&REQUEST), "{proto:?}: the copy");
    }
}
