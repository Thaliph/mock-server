//! GW-58 (stream idle timeout, in-flight cap, H2 heads cap), GW-60 (drain delay) and
//! GW-76/GW-77 (routing share of a connection, #765): gateway request-level bounds and graceful
//! drain (spec §7.10).

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::capture_logs;
use common::gateway_rig::free_port;
use futures::StreamExt;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::Frame;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mesh_api::mesh_api_live;
use mimic_core::gateway::view::{GatewayRouteView, GatewayView, ListenerView};
use mimic_core::mesh::policy::{Policy, defaults};
use mimic_core::mesh::route::{BackendView, MatchView, PathView, RuleView};
use mimic_core::mesh::view::{FORMAT, ServiceView};
use mimic_runtime::admin;
use mimic_runtime::metrics::Metrics;
use mimic_runtime::testing::{Process, wait_status};
use mimic_sidecar::gateway::config::{GatewayConfig, GatewayController};
use mimic_sidecar::gateway::follow::GatewayFollower;
use mimic_sidecar::gateway::serve::Gateway;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tower::ServiceExt;

const TIMEOUT: Duration = Duration::from_secs(5);
const BIN: &str = env!("CARGO_BIN_EXE_mimic-sidecar");

fn vip(last: u8) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 244, 3, last)), 80)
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
        "gateway": "default/bounds-gw",
        "generations": {},
        "listeners": map,
        "services": services,
    });
    GatewayView::from_json(&value.to_string()).expect("gateway view")
}

struct Rig {
    addr: SocketAddr,
    gw: Arc<Gateway>,
    metrics: Arc<Metrics>,
    _dir: tempfile::TempDir,
    _api_tx: tokio::sync::watch::Sender<(String, String)>,
}

impl Rig {
    async fn start(
        port: u16,
        view: GatewayView,
        redirect: BTreeMap<SocketAddr, SocketAddr>,
        tune: impl FnOnce(&mut GatewayConfig),
    ) -> Rig {
        let json_view = view.to_json();
        let (api, api_tx) = mesh_api_live((json_view, "\"1-bounds\"".into()), TIMEOUT).await;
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
                gateway_name: "bounds-gw".into(),
            }),
            avoid_failed_for: Duration::from_millis(20),
            refusal_delay: Duration::from_millis(5),
            seed: Some(7),
            redirect,
            ..GatewayConfig::default()
        };
        tune(&mut config);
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
            let status = router.clone().oneshot(req).await.unwrap().status().as_u16();
            if status == 200 {
                break;
            }
            assert!(Instant::now() < deadline, "gateway never became ready");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Rig {
            addr,
            gw,
            metrics,
            _dir: dir,
            _api_tx: api_tx,
        }
    }

    async fn shutdown(self) {
        self.gw.shutdown();
        self.gw.drain(Duration::from_secs(2)).await;
    }
}

#[tokio::test]
async fn gw_58_stream_idle_timeout_covers_wait_for_head_slow_post_and_stalled_download_and_allows_trickle()
 {
    let _logs = capture_logs();
    let slow_post_failed = Arc::new(AtomicUsize::new(0));
    let slow_post_failed_in = slow_post_failed.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pod_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let slow_post_failed = slow_post_failed_in.clone();
            tokio::spawn(async move {
                let mut prefix = Vec::with_capacity(mimic_core::proxy::H2_PREFACE.len());
                let mut buf = [0u8; 24];
                let h2 = loop {
                    let Ok(n) = tcp
                        .read(&mut buf[..mimic_core::proxy::H2_PREFACE.len() - prefix.len()])
                        .await
                    else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    prefix.extend_from_slice(&buf[..n]);
                    if !mimic_core::proxy::H2_PREFACE.starts_with(&prefix) {
                        break false;
                    }
                    if prefix.len() == mimic_core::proxy::H2_PREFACE.len() {
                        break true;
                    }
                };
                let stream = mimic_sidecar::transport::Stream::plain_with_prefix(tcp, prefix);
                let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let slow_post_failed = slow_post_failed.clone();
                    async move {
                        let path = req.uri().path().to_string();
                        if path == "/slow-head" {
                            let _ = req.into_body().collect().await;
                            tokio::time::sleep(Duration::from_millis(800)).await;
                            return Ok::<_, hyper::Error>(Response::new(
                                Full::new(Bytes::from_static(b"late"))
                                    .map_err(|never| match never {})
                                    .boxed_unsync(),
                            ));
                        }
                        if path == "/slow-post" {
                            if req.into_body().collect().await.is_err() {
                                slow_post_failed.fetch_add(1, Ordering::SeqCst);
                            }
                            return Ok(Response::new(
                                Full::new(Bytes::from_static(b"ok"))
                                    .map_err(|never| match never {})
                                    .boxed_unsync(),
                            ));
                        }
                        if path == "/stalled-download" {
                            let _ = req.into_body().collect().await;
                            let big = vec![b'z'; 256 * 1024];
                            let s = futures::stream::repeat_with(move || {
                                Ok::<_, hyper::Error>(Frame::data(Bytes::from(big.clone())))
                            })
                            .take(40);
                            let mut resp = Response::new(StreamBody::new(s).boxed_unsync());
                            resp.headers_mut().insert(
                                hyper::header::CONTENT_LENGTH,
                                (10 * 1024 * 1024).to_string().parse().unwrap(),
                            );
                            return Ok(resp);
                        }
                        if path == "/trickle" {
                            let _ = req.into_body().collect().await;
                            let s = futures::stream::unfold(0u8, |i| async move {
                                if i >= 8 {
                                    return None;
                                }
                                tokio::time::sleep(Duration::from_millis(60)).await;
                                Some((
                                    Ok::<_, hyper::Error>(Frame::data(Bytes::from_static(b"a"))),
                                    i + 1,
                                ))
                            });
                            let mut resp = Response::new(StreamBody::new(s).boxed_unsync());
                            resp.headers_mut()
                                .insert(hyper::header::CONTENT_LENGTH, "8".parse().unwrap());
                            return Ok(resp);
                        }
                        Ok(Response::new(
                            Full::new(Bytes::from_static(b"ok"))
                                .map_err(|never| match never {})
                                .boxed_unsync(),
                        ))
                    }
                });
                if h2 {
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .auto_date_header(false)
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                } else {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .auto_date_header(false)
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                }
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
        "default/app".to_string(),
        svc_view(vec![pod_vip], Some(no_retry)),
    );
    let port = free_port();
    let view = gw_view(
        port,
        vec![ListenerView {
            certificates: None,
            hostname: "*".to_string(),
            name: "http".to_string(),
            routes: vec![GatewayRouteView {
                hostnames: vec!["app.example".to_string()],
                name: "default/app".to_string(),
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
                        service: Some("default/app".to_string()),
                        port: Some(80),
                        weight: 1,
                    }],
                }],
            }],
        }],
        services,
    );

    let rig = Rig::start(port, view, redirect, |c| {
        c.stream_idle_timeout = Duration::from_millis(200);
        c.header_timeout = Duration::from_secs(5);
        c.idle_timeout = Duration::from_secs(5);
    })
    .await;

    // 1a. Slow response head on H1 -> connection closes within ~200-700ms.
    let start = Instant::now();
    let mut h1 = TcpStream::connect(rig.addr).await.unwrap();
    h1.write_all(b"GET /slow-head HTTP/1.1\r\nHost: app.example\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    let n = tokio::time::timeout(Duration::from_secs(2), h1.read_to_end(&mut buf))
        .await
        .expect("slow-head h1 close")
        .unwrap();
    assert_eq!(n, 0, "slow-head H1 should close with empty read");
    assert!(start.elapsed() < Duration::from_millis(750));

    // 1b. Slow response head on H2 -> RST_STREAM(CANCEL) within ~200-700ms.
    let start = Instant::now();
    let tcp = TcpStream::connect(rig.addr).await.unwrap();
    let (mut h2_client, conn) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method("GET")
        .uri("http://app.example/slow-head")
        .body(())
        .unwrap();
    let (resp_fut, _) = h2_client.send_request(req, true).unwrap();
    let err = tokio::time::timeout(Duration::from_secs(2), resp_fut)
        .await
        .expect("slow-head h2 timeout")
        .expect_err("slow-head h2 expected stream reset");
    assert_eq!(err.reason(), Some(h2::Reason::CANCEL), "expected CANCEL");
    assert!(start.elapsed() < Duration::from_millis(750));

    // 2. Slow POST upload (sends 10/100 bytes, stalls) -> client closed + backend sees body error.
    let start = Instant::now();
    let mut post = TcpStream::connect(rig.addr).await.unwrap();
    post.write_all(
        b"POST /slow-post HTTP/1.1\r\nHost: app.example\r\nContent-Length: 100\r\n\r\n0123456789",
    )
    .await
    .unwrap();
    let mut buf = Vec::new();
    let n = tokio::time::timeout(Duration::from_secs(2), post.read_to_end(&mut buf))
        .await
        .expect("slow-post close timeout")
        .unwrap();
    assert_eq!(n, 0);
    assert!(start.elapsed() < Duration::from_millis(750));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        slow_post_failed.load(Ordering::SeqCst) >= 1,
        "backend did not see POST failure"
    );

    // 3. Stalled download: backend streams 10 MiB, client stops reading -> closed within ~200-750ms.
    let start = Instant::now();
    let mut dl = TcpStream::connect(rig.addr).await.unwrap();
    dl.write_all(b"GET /stalled-download HTTP/1.1\r\nHost: app.example\r\n\r\n")
        .await
        .unwrap();
    // Read just enough for the response head, then stop reading!
    let mut hdr = [0u8; 256];
    let _ = dl.read(&mut hdr).await.unwrap();
    // Wait past idle timeout, then verify connection was closed by the gateway.
    tokio::time::sleep(Duration::from_millis(450)).await;
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let mut sink = [0u8; 8192];
        match tokio::time::timeout(Duration::from_millis(200), dl.read(&mut sink)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(_)) => {
                assert!(
                    Instant::now() < deadline,
                    "stalled download kept sending after timeout"
                );
            }
            Ok(Err(_)) => break,
            Err(_) => panic!("stalled download did not close within bound"),
        }
    }
    assert!(start.elapsed() < Duration::from_secs(1));

    // 4. Trickle response (8 bytes over 480ms, > 200ms idle timeout) -> succeeds 200!
    let tcp = TcpStream::connect(rig.addr).await.unwrap();
    let (mut h2_client, conn) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method("GET")
        .uri("http://app.example/trickle")
        .body(())
        .unwrap();
    let (resp_fut, _) = h2_client.send_request(req, true).unwrap();
    let resp = tokio::time::timeout(Duration::from_secs(3), resp_fut)
        .await
        .expect("trickle head")
        .expect("trickle resp");
    assert_eq!(resp.status(), 200);
    let mut body_stream = resp.into_body();
    let mut body = Vec::new();
    while let Some(chunk) = body_stream.data().await {
        let c = chunk.expect("trickle chunk");
        let _ = body_stream.flow_control().release_capacity(c.len());
        body.extend_from_slice(&c);
    }
    assert_eq!(body, b"aaaaaaaa");

    // Step 11 will also assert the full access line with result: timeout, timeout: idle.
    rig.shutdown().await;
}

#[tokio::test]
async fn gw_58_in_flight_cap_queues_fifth_h2_stream_and_heads_cap_returns_431() {
    let _logs = capture_logs();
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let reached_four = Arc::new(Notify::new());
    // A semaphore stores permits, so a release before the backend waits is never missed.
    let release = Arc::new(Semaphore::new(0));

    let (active_in, peak_in, reached_in, release_in) = (
        active.clone(),
        peak.clone(),
        reached_four.clone(),
        release.clone(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pod_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (active, peak, reached_four, release) = (
                active_in.clone(),
                peak_in.clone(),
                reached_in.clone(),
                release_in.clone(),
            );
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let (active, peak, reached_four, release) = (
                        active.clone(),
                        peak.clone(),
                        reached_four.clone(),
                        release.clone(),
                    );
                    async move {
                        let _ = req.into_body().collect().await;
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        if now == 4 {
                            reached_four.notify_one();
                        }
                        release.acquire().await.unwrap().forget();
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                    }
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .max_header_list_size(64 * 1024)
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });

    let pod_vip = vip(20);
    let mut redirect = BTreeMap::new();
    redirect.insert(pod_vip, pod_addr);
    let mut no_retry = defaults();
    no_retry.retries = 0;

    let mut services = BTreeMap::new();
    services.insert(
        "default/app".to_string(),
        svc_view(vec![pod_vip], Some(no_retry)),
    );
    let port = free_port();
    let view = gw_view(
        port,
        vec![ListenerView {
            certificates: None,
            hostname: "*".to_string(),
            name: "http".to_string(),
            routes: vec![GatewayRouteView {
                hostnames: vec!["app.example".to_string()],
                name: "default/app".to_string(),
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
                        service: Some("default/app".to_string()),
                        port: Some(80),
                        weight: 1,
                    }],
                }],
            }],
        }],
        services,
    );

    let rig = Rig::start(port, view, redirect, |c| {
        c.max_connections = 4;
        c.stream_idle_timeout = Duration::from_secs(10);
    })
    .await;

    // Part A: 5 concurrent H2 streams (across <= max_connections TCP conns) -> at most 4 active in
    // backend, 5th queues at the routing in-flight reserve!
    let mut clients = Vec::new();
    let mut responses = Vec::new();
    for c_idx in 0..2 {
        let tcp = TcpStream::connect(rig.addr).await.unwrap();
        let (mut c, conn) = h2::client::handshake(tcp).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let streams = if c_idx == 0 { 3 } else { 2 };
        for s_idx in 0..streams {
            let req = Request::builder()
                .method("GET")
                .uri(format!("http://app.example/hold/{c_idx}/{s_idx}"))
                .body(())
                .unwrap();
            let (fut, _) = c.send_request(req, true).unwrap();
            responses.push(fut);
        }
        clients.push(c);
    }
    tokio::time::timeout(Duration::from_secs(2), reached_four.notified())
        .await
        .expect("4 streams reached backend");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        peak.load(Ordering::SeqCst),
        4,
        "5th stream did not queue at in_flight cap"
    );
    release.add_permits(5);
    for fut in responses {
        let resp = tokio::time::timeout(Duration::from_secs(3), fut)
            .await
            .expect("queued stream finishes")
            .expect("stream resp");
        assert_eq!(resp.status(), 200);
    }
    drop(clients);

    // Part B: On ONE H2 connection, 2 streams with 20 KiB heads in progress; the 3rd gets 431!
    let tcp = TcpStream::connect(rig.addr).await.unwrap();
    let (mut h2_client, conn) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let val_20k = "h".repeat(20 * 1024);
    let mut held = Vec::new();
    for i in 0..2 {
        let req = Request::builder()
            .method("GET")
            .uri(format!("http://app.example/h/{i}"))
            .header("x-big", val_20k.as_str())
            .body(())
            .unwrap();
        let (fut, _) = h2_client.send_request(req, true).unwrap();
        held.push(fut);
    }
    // Wait until the 2 streams are active at backend.
    let deadline = Instant::now() + Duration::from_secs(2);
    while active.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(active.load(Ordering::SeqCst), 2);

    // The 3rd stream passes the memory of the heads in progress -> immediate 431!
    let req3 = Request::builder()
        .method("GET")
        .uri("http://app.example/h/2")
        .header("x-big", val_20k.as_str())
        .body(())
        .unwrap();
    let (fut3, _) = h2_client.send_request(req3, true).unwrap();
    let resp3 = tokio::time::timeout(Duration::from_secs(2), fut3)
        .await
        .expect("431 timeout")
        .expect("431 resp");
    assert_eq!(resp3.status(), StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE);

    // Release the 2 held streams; once they complete, drain response bodies so streams finish cleanly,
    // then send a new 20 KiB stream and release it too!
    release.add_permits(2);
    for fut in held {
        assert_eq!(fut.await.unwrap().status(), 200);
    }
    let req4 = Request::builder()
        .method("GET")
        .uri("http://app.example/h/3")
        .header("x-big", val_20k.as_str())
        .body(())
        .unwrap();
    let (fut4, _) = h2_client.send_request(req4, true).unwrap();
    release.add_permits(1);
    assert_eq!(fut4.await.unwrap().status(), 200);

    rig.shutdown().await;
}

#[test]
fn gw_60_drain_delay_keeps_accepting_after_sigterm_while_readyz_503_then_drains() {
    let _logs = capture_logs();
    assert_eq!(GatewayConfig::default().drain_delay, Duration::from_secs(5));

    let port = free_port();
    let port_str = port.to_string();
    let mut process = Process::spawn(
        BIN,
        &[
            ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
            ("MIMIC_ROLE", "gateway"),
            ("MIMIC_GATEWAY_PORTS", port_str.as_str()),
            ("MIMIC_GATEWAY_DRAIN_DELAY", "2s"),
            ("MIMIC_SHUTDOWN_GRACE", "6s"),
        ],
    );
    let admin = process.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));

    process.terminate();
    let signalled = Instant::now();
    wait_status(admin, "/readyz", 503, Duration::from_millis(500));
    assert!(
        signalled.elapsed() < Duration::from_millis(250),
        "readyz did not switch to 503 quickly"
    );

    // 0.8s after SIGTERM (< 2s drain_delay): new connections MUST still be accepted and served!
    std::thread::sleep(Duration::from_millis(800));
    let mut mid = std::net::TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(500),
    )
    .expect("gateway closed listeners before drain_delay elapsed");
    mid.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    std::io::Write::write_all(&mut mid, b"GET / HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    common::gateway_rig::read_head(&mut mid)
        .expect("response during drain_delay")
        .assert_no_route(&[]);

    // Keep an incomplete in-flight request open past drain_delay (2s) -> completes at 2.6s!
    let mut inflight = std::net::TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(500),
    )
    .unwrap();
    inflight
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    std::io::Write::write_all(&mut inflight, b"GET / HTTP/1.1\r\nHost: a\r\n").unwrap();
    common::gateway_rig::server_read_all(port, &inflight);

    // Wait until after 2s drain_delay (~2.3s from SIGTERM): new connections MUST now be refused.
    let wait_close = Duration::from_millis(2300).saturating_sub(signalled.elapsed());
    std::thread::sleep(wait_close);
    let refused = loop {
        match std::net::TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_millis(150),
        ) {
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => break true,
            _ if signalled.elapsed() > Duration::from_millis(3200) => break false,
            _ => std::thread::sleep(Duration::from_millis(30)),
        }
    };
    assert!(refused, "listeners still accepting after drain_delay");

    // Finish the in-flight request while draining, then verify clean exit 0.
    std::io::Write::write_all(&mut inflight, b"\r\n").unwrap();
    common::gateway_rig::read_head(&mut inflight)
        .expect("inflight request completes after drain_delay")
        .assert_no_route(&[("connection", "close")]);

    let status = process.wait_exit(Duration::from_secs(6).saturating_sub(signalled.elapsed()));
    assert_eq!(status.code(), Some(0));
}

/// A fake backend on `127.0.0.1` that serves HTTP/2 or HTTP/1 (by the preface) with `answer`.
async fn backend<F, Fut>(answer: F) -> SocketAddr
where
    F: Fn(Request<hyper::body::Incoming>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response<Full<Bytes>>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let answer = answer.clone();
            tokio::spawn(async move {
                let preface = mimic_core::proxy::H2_PREFACE;
                let mut prefix = Vec::with_capacity(preface.len());
                let mut buf = [0u8; 24];
                let h2 = loop {
                    let Ok(n) = tcp.read(&mut buf[..preface.len() - prefix.len()]).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    prefix.extend_from_slice(&buf[..n]);
                    if !preface.starts_with(&prefix) {
                        break false;
                    }
                    if prefix.len() == preface.len() {
                        break true;
                    }
                };
                let stream = mimic_sidecar::transport::Stream::plain_with_prefix(tcp, prefix);
                let service = service_fn(move |req| {
                    let answer = answer.clone();
                    async move { Ok::<_, hyper::Error>(answer(req).await) }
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
    addr
}

/// A gateway with the route `app.example` `/` to the backend at `pod_addr`, no retry.
async fn share_rig(pod_addr: SocketAddr, stream_idle: Duration, max_connections: usize) -> Rig {
    let pod_vip = vip(30);
    let mut redirect = BTreeMap::new();
    redirect.insert(pod_vip, pod_addr);
    let mut no_retry = defaults();
    no_retry.retries = 0;
    let mut services = BTreeMap::new();
    services.insert(
        "default/app".to_string(),
        svc_view(vec![pod_vip], Some(no_retry)),
    );
    let port = free_port();
    let view = gw_view(
        port,
        vec![ListenerView {
            certificates: None,
            hostname: "*".to_string(),
            name: "http".to_string(),
            routes: vec![GatewayRouteView {
                hostnames: vec!["app.example".to_string()],
                name: "default/app".to_string(),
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
                        service: Some("default/app".to_string()),
                        port: Some(80),
                        weight: 1,
                    }],
                }],
            }],
        }],
        services,
    );
    Rig::start(port, view, redirect, |c| {
        c.max_connections = max_connections;
        c.stream_idle_timeout = stream_idle;
    })
    .await
}

/// An HTTP/2 client that has read the `SETTINGS` of the gateway: the `PING` answer comes after
/// them.
async fn h2_client(addr: SocketAddr) -> h2::client::SendRequest<Bytes> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (client, mut conn) = h2::client::handshake(tcp).await.unwrap();
    let mut ping = conn.ping_pong().expect("ping");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    ping.ping(h2::Ping::opaque()).await.expect("pong");
    client
}

/// Opens a stream as a client that obeys `SETTINGS_MAX_CONCURRENT_STREAMS`: over the limit, the
/// stream stays in the client until a stream closes, and the next call waits.
async fn open(
    client: &mut h2::client::SendRequest<Bytes>,
    req: Request<()>,
    end: bool,
) -> (h2::client::ResponseFuture, h2::SendStream<Bytes>) {
    *client = client.clone().ready().await.expect("connection ready");
    client.send_request(req, end).expect("stream")
}

async fn h2_get(client: &mut h2::client::SendRequest<Bytes>, path: &str) -> StatusCode {
    let req = Request::get(format!("http://app.example{path}"))
        .body(())
        .unwrap();
    let (fut, _) = open(client, req, true).await;
    fut.await.expect("h2 answer").status()
}

/// Waits up to `within` for `count` to reach `n`.
async fn reaches(count: &AtomicUsize, n: usize, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while count.load(Ordering::SeqCst) < n {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

#[tokio::test]
async fn gw_76_one_h2_connection_holds_at_most_eight_routed_requests() {
    let _logs = capture_logs();
    let held = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (held_in, release_in) = (held.clone(), release.clone());
    // `/hold/*` keeps its answer until the test releases it; any other path reads its body.
    let pod_addr = backend(move |req| {
        let (held, release) = (held_in.clone(), release_in.clone());
        async move {
            if req.uri().path().starts_with("/hold/") {
                held.fetch_add(1, Ordering::SeqCst);
                release.acquire().await.unwrap().forget();
            } else {
                let _ = req.into_body().collect().await;
            }
            Response::new(Full::new(Bytes::from_static(b"ok")))
        }
    })
    .await;
    let rig = share_rig(pod_addr, Duration::from_secs(30), 64).await;

    let mut first = h2_client(rig.addr).await;
    let opener = tokio::spawn(async move {
        let mut answers = Vec::new();
        for i in 0..12 {
            let req = Request::get(format!("http://app.example/hold/{i}"))
                .body(())
                .unwrap();
            answers.push(tokio::spawn(open(&mut first, req, true).await.0));
        }
        answers
    });
    assert!(
        reaches(&held, 8, Duration::from_secs(1)).await,
        "the backend did not get 8 requests within 1 s"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        held.load(Ordering::SeqCst),
        8,
        "one connection has more than its share in flight"
    );

    let mut second = h2_client(rig.addr).await;
    let status = tokio::time::timeout(Duration::from_secs(1), h2_get(&mut second, "/free"))
        .await
        .expect("the second connection waits behind the share of the first");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        second.current_max_send_streams(),
        8,
        "SETTINGS_MAX_CONCURRENT_STREAMS of the gateway"
    );

    release.add_permits(1);
    assert!(
        reaches(&held, 9, Duration::from_secs(1)).await,
        "a freed slot of the share does not let a waiting stream go"
    );
    release.add_permits(12);
    let answers = tokio::time::timeout(TIMEOUT, opener)
        .await
        .expect("the client opens its 12 streams")
        .unwrap();
    for answer in answers {
        let res = tokio::time::timeout(TIMEOUT, answer)
            .await
            .expect("each stream ends")
            .unwrap()
            .expect("each stream gets an answer");
        assert_eq!(res.status(), StatusCode::OK);
    }
    assert_eq!(held.load(Ordering::SeqCst), 12);

    // The scenario of the review of #782: a ninth stream with a full window of body bytes must not
    // stop the eight streams before it.
    let mut third = h2_client(rig.addr).await;
    let mut posts = Vec::new();
    for i in 1..=9 {
        let req = Request::post(format!("http://app.example/post/{i}"))
            .body(())
            .unwrap();
        posts.push(open(&mut third, req, false).await);
    }
    let (ninth, mut ninth_body) = posts.pop().unwrap();
    ninth_body
        .send_data(Bytes::from(vec![b'n'; 65_535]), false)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut eight = Vec::new();
    for (answer, mut body) in posts {
        body.send_data(Bytes::from(vec![b'e'; 1_000]), true)
            .unwrap();
        eight.push(answer);
    }
    let sent = Instant::now();
    for (i, answer) in eight.into_iter().enumerate() {
        let left = Duration::from_secs(1).saturating_sub(sent.elapsed());
        let res = tokio::time::timeout(left, answer)
            .await
            .unwrap_or_else(|_| panic!("stream {} got no answer within 1 s", i + 1))
            .expect("stream answer");
        assert_eq!(res.status(), StatusCode::OK);
    }
    ninth_body.send_data(Bytes::new(), true).unwrap();
    let res = tokio::time::timeout(Duration::from_secs(1), ninth)
        .await
        .expect("stream 9 got no answer within 1 s")
        .expect("stream 9 answer");
    assert_eq!(res.status(), StatusCode::OK);
    rig.shutdown().await;
}

/// The scenario of #765: 16 slow connections cannot hold the default in-flight cap of 512.
#[tokio::test]
async fn gw_77_sixteen_slow_connections_hold_only_their_share_of_the_cap() {
    let logs = capture_logs();
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let seen_in = seen.clone();
    let pod_addr = backend(move |req| {
        let seen = seen_in.clone();
        async move {
            if req.uri().path().starts_with("/slow/") {
                seen.lock().unwrap().insert(req.uri().path().to_string());
            }
            let _ = req.into_body().collect().await;
            Response::new(Full::new(Bytes::from_static(b"ok")))
        }
    })
    .await;
    let rig = share_rig(pod_addr, Duration::from_secs(3), 512).await;
    let idle_lines = || {
        logs.access()
            .iter()
            .filter(|l| l["result"] == "timeout" && l["timeout"] == "idle")
            .count()
    };

    let start = Instant::now();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let streams = Arc::new(Mutex::new(BTreeMap::new()));
    let mut openers = Vec::new();
    let mut tickers = Vec::new();
    for c in 0..16 {
        let mut client = h2_client(rig.addr).await;
        let sends = Arc::new(Mutex::new(Vec::new()));
        let (streams_in, sends_in) = (streams.clone(), sends.clone());
        openers.push(tokio::spawn(async move {
            for i in 0..32 {
                let path = format!("/slow/{c}/{i}");
                let req = Request::post(format!("http://app.example{path}"))
                    .body(())
                    .unwrap();
                let (answer, send) = open(&mut client, req, false).await;
                let ended =
                    tokio::spawn(async move { answer.await.err().and_then(|e| e.reason()) });
                streams_in.lock().unwrap().insert(path, ended);
                sends_in.lock().unwrap().push(send);
            }
        }));
        let stop = stop.clone();
        tickers.push(tokio::spawn(async move {
            let mut at = start + Duration::from_millis(500);
            loop {
                tokio::time::sleep_until(at.into()).await;
                if stop.load(Ordering::SeqCst) {
                    // Kept open, without END_STREAM: the client only stops the bytes.
                    return sends;
                }
                for send in sends.lock().unwrap().iter_mut() {
                    let _ = send.send_data(Bytes::from_static(b"x"), false);
                }
                at += Duration::from_secs(1);
            }
        }));
    }

    let addr = rig.addr;
    let prober = tokio::spawn(async move {
        let mut took = Vec::new();
        for k in 0..6u32 {
            tokio::time::sleep_until((start + Duration::from_secs(k.into())).into()).await;
            let sent = Instant::now();
            let ok = tokio::time::timeout(Duration::from_secs(1), async {
                if k % 2 == 0 {
                    let mut tcp = TcpStream::connect(addr).await.unwrap();
                    tcp.write_all(
                        b"GET /probe HTTP/1.1\r\nHost: app.example\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                    let mut buf = Vec::new();
                    let _ = tcp.read_to_end(&mut buf).await;
                    buf.starts_with(b"HTTP/1.1 200")
                } else {
                    h2_get(&mut h2_client(addr).await, "/probe").await == StatusCode::OK
                }
            })
            .await
            .unwrap_or(false);
            took.push((k, ok, sent.elapsed()));
        }
        took
    });

    tokio::time::sleep_until((start + Duration::from_secs(6)).into()).await;
    let routed = seen.lock().unwrap().clone();
    assert_eq!(routed.len(), 128, "the slow requests at the backend");
    for c in 0..16 {
        let mine = routed
            .iter()
            .filter(|p| p.starts_with(&format!("/slow/{c}/")))
            .count();
        assert!(
            mine <= 8,
            "connection {c} has {mine} requests at the backend"
        );
    }
    for (k, ok, took) in prober.await.unwrap() {
        assert!(ok, "GET {k} got no 200 within 1 s");
        assert!(took < Duration::from_secs(1), "GET {k} took {took:?}");
    }
    for path in &routed {
        assert!(
            !streams.lock().unwrap()[path].is_finished(),
            "{path} ended while its bytes moved"
        );
    }

    stop.store(true, Ordering::SeqCst);
    let stopped = Instant::now();
    let mut kept = Vec::new();
    for ticker in tickers {
        kept.push(ticker.await.unwrap());
    }
    for path in &routed {
        let ended = streams.lock().unwrap().remove(path).unwrap();
        let left = Duration::from_secs(4).saturating_sub(stopped.elapsed());
        let reason = tokio::time::timeout(left, ended)
            .await
            .unwrap_or_else(|_| panic!("{path} still open 4 s after the bytes stopped"))
            .unwrap();
        assert_eq!(reason, Some(h2::Reason::CANCEL), "{path}");
    }
    // The streams that the client kept open now and send no byte: they time out only 3 s later.
    logs.settled().await;
    assert_eq!(
        idle_lines(),
        128,
        "the idle access lines of the routed streams"
    );
    for opener in openers {
        opener.abort();
    }
    drop(kept);
    rig.shutdown().await;
}

#[tokio::test]
async fn gw_152_the_heads_in_progress_of_one_connection_have_a_memory_limit() {
    let _logs = capture_logs();
    let held = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (held_in, release_in) = (held.clone(), release.clone());
    let pod_addr = backend(move |_| {
        let (held, release) = (held_in.clone(), release_in.clone());
        async move {
            held.fetch_add(1, Ordering::SeqCst);
            release.acquire().await.unwrap().forget();
            Response::new(Full::new(Bytes::from_static(b"ok")))
        }
    })
    .await;
    let rig = share_rig(pod_addr, Duration::from_secs(30), 64).await;
    let with_fields = |n: usize, value: usize| {
        let mut req = Request::get("http://app.example/hold");
        for i in 0..n {
            req = req.header(format!("x{i}"), "a".repeat(value));
        }
        req.body(()).unwrap()
    };

    let mut client = h2_client(rig.addr).await;
    let mut answers = Vec::new();
    for _ in 0..3 {
        answers.push(open(&mut client, with_fields(128, 0), true).await.0);
    }
    assert!(reaches(&held, 3, TIMEOUT).await, "3 heads of 128 fields");
    let (refused, _) = open(&mut client, with_fields(128, 0), true).await;
    let refused = tokio::time::timeout(Duration::from_secs(2), refused)
        .await
        .expect("the head over the limit is held")
        .expect("an answer");
    assert_eq!(
        refused.status(),
        StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE
    );
    assert_eq!(refused.headers()["x-mimic-error"], "invalid-request");
    assert_eq!(held.load(Ordering::SeqCst), 3);
    // The refusal counts as the other refusals do (GW-156).
    let scrape = rig.metrics.encode();
    let counted: Vec<&str> = scrape
        .lines()
        .filter(|l| l.starts_with("mimic_mesh_requests_total{"))
        .collect();
    assert_eq!(counted.len(), 1);
    assert!(counted[0].contains("reason=\"invalid-request\"") && counted[0].ends_with(" 1"));

    // Another connection has its own share, and the share comes back with the answers.
    let mut other = h2_client(rig.addr).await;
    answers.push(open(&mut other, with_fields(128, 0), true).await.0);
    assert!(reaches(&held, 4, TIMEOUT).await, "another connection");
    release.add_permits(4);
    for answer in answers {
        let res = tokio::time::timeout(TIMEOUT, answer).await.expect("ends");
        assert_eq!(res.expect("an answer").status(), StatusCode::OK);
    }
    // Eight heads of 48 short field lines fit together, and eight of 40 lines and 2 KiB.
    let mut held_before = 4;
    for (lines, value) in [(48, 0), (40, 47)] {
        let mut answers = Vec::new();
        for _ in 0..8 {
            answers.push(open(&mut client, with_fields(lines, value), true).await.0);
        }
        assert!(reaches(&held, held_before + 8, TIMEOUT).await, "8 heads");
        held_before += 8;
        release.add_permits(8);
        for answer in answers {
            let res = tokio::time::timeout(TIMEOUT, answer).await.expect("ends");
            assert_eq!(res.expect("an answer").status(), StatusCode::OK);
        }
    }
    rig.shutdown().await;
}

fn trailers(lines: usize, value: usize) -> hyper::HeaderMap {
    (0..lines)
        .map(|i| {
            let name = hyper::header::HeaderName::try_from(format!("x{i}")).unwrap();
            (name, "a".repeat(value).try_into().unwrap())
        })
        .collect()
}

#[tokio::test]
async fn gw_155_request_trailers_over_the_limit_reset_the_stream() {
    let _logs = capture_logs();
    let pod_addr = backend(|req: Request<hyper::body::Incoming>| async move {
        let sent = req.into_body().collect().await.ok();
        let lines = sent.and_then(|b| b.trailers().map(|t| t.len()));
        Response::new(Full::new(Bytes::from(format!("{lines:?}"))))
    })
    .await;
    let rig = share_rig(pod_addr, Duration::from_secs(30), 64).await;
    let mut client = h2_client(rig.addr).await;
    for (lines, value, fits) in [(8, 90, true), (9, 0, false), (1, 1024, false)] {
        let req = Request::post("http://app.example/t").body(()).unwrap();
        let (answer, mut body) = open(&mut client, req, false).await;
        body.send_trailers(trailers(lines, value)).unwrap();
        let answer = tokio::time::timeout(TIMEOUT, answer).await.expect("ends");
        if fits {
            let mut answer = answer.expect("an answer").into_body();
            let seen = answer.data().await.expect("a body").expect("a body");
            assert_eq!(seen, format!("Some({lines})"));
        } else {
            let error = answer.expect_err("the trailers pass the limit");
            assert_eq!(error.reason(), Some(h2::Reason::PROTOCOL_ERROR));
        }
    }
    // The connection stays open.
    assert_eq!(h2_get(&mut client, "/t").await, StatusCode::OK);
    rig.shutdown().await;
}

#[tokio::test]
async fn gw_155_response_trailers_over_the_limit_are_never_cut() {
    let _logs = capture_logs();
    let pod_addr = trailers_backend().await;
    let rig = share_rig(pod_addr, Duration::from_secs(30), 64).await;
    let mut client = h2_client(rig.addr).await;
    for (lines, fits) in [(128, true), (129, false)] {
        let req = Request::get(format!("http://app.example/{lines}"))
            .body(())
            .unwrap();
        let (answer, _) = open(&mut client, req, true).await;
        let answer = tokio::time::timeout(TIMEOUT, answer).await.expect("ends");
        let seen = async {
            let mut body = answer?.into_body();
            while let Some(part) = body.data().await {
                let _ = body.flow_control().release_capacity(part?.len());
            }
            body.trailers().await
        };
        let seen = tokio::time::timeout(TIMEOUT, seen).await.expect("ends");
        if fits {
            assert_eq!(
                seen.expect("a whole response").expect("trailers").len(),
                lines
            );
        } else {
            assert!(seen.is_err(), "a cut response looks whole");
        }
    }
    rig.shutdown().await;
}

/// An HTTP/2 pod that answers `GET /<n>` with `n` trailers.
async fn trailers_backend() -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let service = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    let lines = req.uri().path()[1..].parse().unwrap();
                    let frames = [
                        Frame::data(Bytes::from_static(b"ok")),
                        Frame::trailers(trailers(lines, 0)),
                    ];
                    let frames = frames.map(Ok::<_, std::io::Error>);
                    Ok::<_, std::io::Error>(Response::new(StreamBody::new(futures::stream::iter(
                        frames,
                    ))))
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    addr
}

/// A head that is over the size limit fails alone: the other requests on the same connection, of
/// the client and to the pod, get their answers.
#[tokio::test]
async fn gw_151_a_head_over_the_size_does_not_end_the_other_requests() {
    let _logs = capture_logs();
    let held = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (held_in, release_in) = (held.clone(), release.clone());
    let pod = backend(move |req| {
        let (held, release) = (held_in.clone(), release_in.clone());
        async move {
            let mut res = Response::new(Full::new(Bytes::from_static(b"ok")));
            if let Some(n) = req.uri().path().strip_prefix("/big/") {
                let value = "a".repeat(n.parse().unwrap());
                res.headers_mut().insert("x-big", value.try_into().unwrap());
            } else {
                held.fetch_add(1, Ordering::SeqCst);
                release.acquire().await.unwrap().forget();
            }
            res
        }
    })
    .await;
    let rig = share_rig(pod, Duration::from_secs(30), 64).await;
    let hold = || Request::get("http://app.example/hold").body(()).unwrap();

    // Of a pod: both clients share the connection of the gateway to it.
    for n in [20_000, 40_000] {
        let mut other = h2_client(rig.addr).await;
        let (waits, _) = open(&mut other, hold(), true).await;
        assert!(reaches(&held, 1, TIMEOUT).await);
        let mut client = h2_client(rig.addr).await;
        let big = h2_get(&mut client, &format!("/big/{n}")).await;
        assert_eq!(big, StatusCode::BAD_GATEWAY, "a response field of {n}");
        release.add_permits(1);
        let waited = waits.await.expect("the other answer").status();
        assert_eq!(waited, StatusCode::OK, "beside a response field of {n}");
        held.store(0, Ordering::SeqCst);
    }

    // Of a client: both requests are on its connection.
    let mut client = h2_client(rig.addr).await;
    let (waits, _) = open(&mut client, hold(), true).await;
    assert!(reaches(&held, 1, TIMEOUT).await);
    let mut big = hold();
    let value = "a".repeat(60_000).try_into().unwrap();
    big.headers_mut().insert("x-big", value);
    let (refused, _) = open(&mut client, big, true).await;
    let refused = refused.await.expect("431").status();
    assert_eq!(refused, StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE);
    release.add_permits(1);
    assert_eq!(waits.await.expect("an answer").status(), StatusCode::OK);
    rig.shutdown().await;
}
