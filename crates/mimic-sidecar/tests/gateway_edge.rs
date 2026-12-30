//! GW-56, GW-57, GW-58 (backend response head bound), GW-79: gateway edge checks,
//! request/response field stripping, trust boundary, and backend response head cap (spec §7.10).

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::capture_logs;
use common::gateway_rig::free_port;
use http_body_util::{BodyExt, Full};
use hyper::header::{HeaderName, HeaderValue};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mesh_api::mesh_api_live;
use mimic_core::gateway::view::{GatewayRouteView, GatewayView, ListenerView};
use mimic_core::mesh::policy::{Policy, defaults};
use mimic_core::mesh::route::{
    BackendView, FiltersView, MatchView, MirrorView, NameValue, PathView, RuleView,
};
use mimic_core::mesh::view::{FORMAT, ServiceView};
use mimic_runtime::admin;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::gateway::config::{GatewayConfig, GatewayController};
use mimic_sidecar::gateway::follow::GatewayFollower;
use mimic_sidecar::gateway::serve::Gateway;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tower::ServiceExt;

const TIMEOUT: Duration = Duration::from_secs(5);

fn vip(last: u8) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 244, 2, last)), 80)
}

fn svc_view(
    pods: Vec<SocketAddr>,
    ips: Vec<IpAddr>,
    port: u16,
    policy: Option<Policy>,
) -> ServiceView {
    let eps: Vec<_> = pods
        .into_iter()
        .map(|a| json!({"ip": a.ip(), "port": a.port(), "ready": true}))
        .collect();
    let ips_json: Vec<String> = ips.into_iter().map(|i| i.to_string()).collect();
    serde_json::from_value(json!({
        "endpoints": { port.to_string(): eps },
        "generations": {},
        "ips": ips_json,
        "policy": policy.unwrap_or_else(defaults),
        "ports": { port.to_string(): { "name": "http", "targetPort": port } }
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
        "gateway": "default/edge-gw",
        "generations": {},
        "listeners": map,
        "services": services,
    });
    GatewayView::from_json(&value.to_string()).expect("gateway view")
}

struct GatewayRig {
    addr: SocketAddr,
    gw: Arc<Gateway>,
    _dir: tempfile::TempDir,
    _api_tx: tokio::sync::watch::Sender<(String, String)>,
}

impl GatewayRig {
    async fn start(
        port: u16,
        view: GatewayView,
        redirect: BTreeMap<SocketAddr, SocketAddr>,
    ) -> GatewayRig {
        let json_view = view.to_json();
        let (api, api_tx) = mesh_api_live((json_view, "\"1-edge\"".into()), TIMEOUT).await;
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
                gateway_name: "edge-gw".into(),
            }),
            avoid_failed_for: Duration::from_millis(20),
            refusal_delay: Duration::from_millis(5),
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
        let router = admin::router(metrics, gw.readiness());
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
        GatewayRig {
            addr,
            gw,
            _dir: dir,
            _api_tx: api_tx,
        }
    }

    async fn shutdown(self) {
        self.gw.shutdown();
        self.gw.drain(Duration::from_secs(2)).await;
    }
}

async fn send_raw_h1(addr: SocketAddr, raw: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw).await.unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = tokio::time::timeout(TIMEOUT, stream.read(&mut tmp))
            .await
            .expect("h1 head timeout")
            .expect("h1 read");
        assert!(n > 0, "unexpected EOF before response head");
        buf.extend_from_slice(&tmp[..n]);
    };
    let head_text = String::from_utf8_lossy(&buf[..head_end - 4]);
    let mut lines = head_text.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let mut fields = Vec::new();
    let mut content_len: Option<usize> = None;
    for line in lines {
        if let Some((n, v)) = line.split_once(':') {
            let name = n.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if name == "content-length" {
                content_len = val.parse().ok();
            }
            fields.push((name, val));
        }
    }
    let mut body = buf[head_end..].to_vec();
    if let Some(len) = content_len {
        while body.len() < len {
            let n = tokio::time::timeout(TIMEOUT, stream.read(&mut tmp))
                .await
                .expect("h1 body timeout")
                .expect("h1 body read");
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(len);
    }
    (status, fields, body)
}

fn h2_frame(kind: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut out = Vec::with_capacity(9 + len);
    out.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8, kind, flags]);
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn hpack_literal_block(headers: &[(&str, &str)]) -> Vec<u8> {
    let mut block = Vec::new();
    for &(name, val) in headers {
        block.push(0x00); // Literal Header Field without Indexing - New Name
        block.push(name.len() as u8);
        block.extend_from_slice(name.as_bytes());
        block.push(val.len() as u8);
        block.extend_from_slice(val.as_bytes());
    }
    block
}

/// Sends one raw HTTP/2 request header block by intercepting the first `HEADERS` frame from
/// `h2::client`, replacing its HPACK payload, and returning either the decoded response
/// (`status`, `x-mimic-error`) or an HTTP/2 stream error if `h2` itself rejects the RFC 9113
/// violation at the frame layer.
async fn send_raw_h2(
    addr: SocketAddr,
    headers: &[(&str, &str)],
) -> Result<(u16, Option<String>), h2::Error> {
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    let (client_io, relay_io) = tokio::io::duplex(64 * 1024);
    let custom_payload = hpack_literal_block(headers);

    let (mut client, conn) = h2::client::handshake(client_io).await.unwrap();
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    let dummy = Request::builder()
        .method("GET")
        .uri("http://dummy.example/")
        .body(())
        .unwrap();
    let (resp_fut, _send) = client.send_request(dummy, true).unwrap();

    let (mut tcp_r, mut tcp_w) = tcp.split();
    let (mut relay_r, mut relay_w) = tokio::io::split(relay_io);
    let c2s = async move {
        let mut preface = vec![0u8; mimic_core::proxy::H2_PREFACE.len()];
        relay_r.read_exact(&mut preface).await?;
        tcp_w.write_all(&preface).await?;
        let mut swapped = false;
        let mut hdr = [0u8; 9];
        while relay_r.read_exact(&mut hdr).await.is_ok() {
            let len = ((hdr[0] as usize) << 16) | ((hdr[1] as usize) << 8) | (hdr[2] as usize);
            let kind = hdr[3];
            let flags = hdr[4];
            let stream_id = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) & 0x7fff_ffff;
            let mut payload = vec![0u8; len];
            if len > 0 {
                relay_r.read_exact(&mut payload).await?;
            }
            if kind == 0x01 && !swapped {
                swapped = true;
                tcp_w
                    .write_all(&h2_frame(0x01, flags, stream_id, &custom_payload))
                    .await?;
            } else {
                tcp_w.write_all(&hdr).await?;
                tcp_w.write_all(&payload).await?;
            }
        }
        Ok::<_, std::io::Error>(())
    };
    let s2c = tokio::io::copy(&mut tcp_r, &mut relay_w);

    let res = tokio::select! {
        res = tokio::time::timeout(TIMEOUT, resp_fut) => {
            res.expect("raw h2 response timeout")
        }
        _ = c2s => panic!("c2s relay ended early"),
        _ = s2c => panic!("s2c relay ended early"),
    };
    drop(client);
    conn_task.abort();
    res.map(|resp| {
        let status = resp.status().as_u16();
        let err = resp
            .headers()
            .get("x-mimic-error")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        (status, err)
    })
}

async fn send_h2(addr: SocketAddr, req: Request<()>) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut client, conn) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let (resp_fut, _send_stream) = client.send_request(req, true).unwrap();
    let resp = tokio::time::timeout(TIMEOUT, resp_fut)
        .await
        .expect("h2 response timeout")
        .expect("h2 response");
    let status = resp.status().as_u16();
    let fields: Vec<(String, String)> = resp
        .headers()
        .iter()
        .map(|(n, v)| (n.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    let mut body_stream = resp.into_body();
    let mut body = Vec::new();
    while let Some(chunk) = body_stream.data().await {
        let chunk = chunk.expect("h2 body chunk");
        let _ = body_stream.flow_control().release_capacity(chunk.len());
        body.extend_from_slice(&chunk);
    }
    (status, fields, body)
}

fn header_vals<'a>(fields: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    fields
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
        .collect()
}

type RecordedHeaders = Arc<Mutex<Vec<Vec<(String, String)>>>>;

struct RecordingPod {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    /// Connections accepted: zero means the pod received no byte.
    conns: Arc<AtomicUsize>,
    seen_headers: RecordedHeaders,
    seen_paths: Arc<Mutex<Vec<String>>>,
}

impl RecordingPod {
    async fn start(reply_headers: Vec<(&'static str, &'static str)>, status: StatusCode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let conns = Arc::new(AtomicUsize::new(0));
        let seen_headers = Arc::new(Mutex::new(Vec::new()));
        let seen_paths = Arc::new(Mutex::new(Vec::new()));
        let (hits_in, conns_in, seen_in, paths_in) = (
            hits.clone(),
            conns.clone(),
            seen_headers.clone(),
            seen_paths.clone(),
        );
        tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = listener.accept().await else {
                    return;
                };
                conns_in.fetch_add(1, Ordering::SeqCst);
                let (hits, seen_headers, seen_paths) =
                    (hits_in.clone(), seen_in.clone(), paths_in.clone());
                let reply_headers = reply_headers.clone();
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
                        let (hits, seen_headers, seen_paths) =
                            (hits.clone(), seen_headers.clone(), seen_paths.clone());
                        let reply_headers = reply_headers.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            let collected: Vec<(String, String)> = req
                                .headers()
                                .iter()
                                .map(|(n, v)| {
                                    (n.as_str().to_string(), v.to_str().unwrap_or("").to_string())
                                })
                                .collect();
                            seen_headers.lock().await.push(collected);
                            seen_paths.lock().await.push(
                                req.uri()
                                    .path_and_query()
                                    .map_or_else(String::new, |p| p.as_str().to_string()),
                            );
                            let _ = req.into_body().collect().await;
                            let mut resp = Response::new(Full::new(Bytes::from_static(b"ok")));
                            *resp.status_mut() = status;
                            for (k, v) in reply_headers {
                                resp.headers_mut().append(
                                    HeaderName::from_bytes(k.as_bytes()).unwrap(),
                                    HeaderValue::from_str(v).unwrap(),
                                );
                            }
                            Ok::<_, hyper::Error>(resp)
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
        Self {
            addr,
            hits,
            conns,
            seen_headers,
            seen_paths,
        }
    }
}

#[tokio::test]
async fn gw_56_edge_checks_h1_raw_and_h2_refuse_smuggling_and_never_reach_backend() {
    let _logs = capture_logs();
    let pod = RecordingPod::start(vec![], StatusCode::OK).await;
    let pod_vip = vip(10);
    let mut redirect = BTreeMap::new();
    redirect.insert(pod_vip, pod.addr);

    let mut services = BTreeMap::new();
    services.insert(
        "default/app".to_string(),
        svc_view(vec![pod_vip], vec![], 80, None),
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
    let rig = GatewayRig::start(port, view, redirect).await;

    // Baseline H1 and H2 reach backend.
    let (st, _, body) =
        send_raw_h1(rig.addr, b"GET /ok HTTP/1.1\r\nHost: app.example\r\n\r\n").await;
    assert_eq!((st, body.as_slice()), (200, b"ok".as_slice()));
    let req_ok = Request::builder()
        .method("GET")
        .uri("http://app.example/ok")
        .body(())
        .unwrap();
    let (st, _, body) = send_h2(rig.addr, req_ok).await;
    assert_eq!((st, body.as_slice()), (200, b"ok".as_slice()));
    assert_eq!(pod.hits.load(Ordering::SeqCst), 2);

    // HTTP/1 raw smuggling / malformed / ambiguous / oversized heads -> 400 invalid-request.
    let huge_val = "a".repeat(65 * 1024);
    let huge_head = format!("GET / HTTP/1.1\r\nHost: app.example\r\nX-Big: {huge_val}\r\n\r\n");
    let long_method = "M".repeat(65);
    let long_line = format!("{long_method} / HTTP/1.1\r\nHost: app.example\r\n\r\n");
    let h1_400: [&[u8]; 12] = [
        long_line.as_bytes(),
        b"POST / HTTP/1.1\r\nHost: app.example\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n0\r\n\r\n",
        b"POST / HTTP/1.1\r\nHost: app.example\r\nContent-Length: 4\r\nContent-Length: 4\r\n\r\nbody",
        b"POST / HTTP/1.1\r\nHost: app.example\r\nTransfer-Encoding: gzip\r\n\r\n",
        b"POST / HTTP/1.0\r\nHost: app.example\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        b"GET / HTTP/1.1\r\n\r\n",
        b"GET / HTTP/1.1\r\nHost: app.example\r\nHost: app.example\r\n\r\n",
        b"GET http://other.example/ HTTP/1.1\r\nHost: app.example\r\n\r\n",
        b"GET /a/../b HTTP/1.1\r\nHost: app.example\r\n\r\n",
        b"GET /a/%2e%2e/b HTTP/1.1\r\nHost: app.example\r\n\r\n",
        b"GET /a%5cb HTTP/1.1\r\nHost: app.example\r\n\r\n",
        b"GET /a#frag HTTP/1.1\r\nHost: app.example\r\n\r\n",
    ];
    for (idx, raw) in h1_400.iter().enumerate() {
        let (st, fields, _) = send_raw_h1(rig.addr, raw).await;
        assert_eq!(st, 400, "h1 case {idx} expected 400");
        assert_eq!(
            header_vals(&fields, "x-mimic-error"),
            vec!["invalid-request"],
            "h1 case {idx} expected invalid-request"
        );
    }
    let (st, fields, _) = send_raw_h1(rig.addr, huge_head.as_bytes()).await;
    assert_eq!(st, 431, "h1 huge head expected 431");
    assert_eq!(
        header_vals(&fields, "x-mimic-error"),
        vec!["invalid-request"]
    );

    // HTTP/1 Upgrade and CONNECT -> 501 unsupported.
    let h1_501: [&[u8]; 2] = [
        b"GET /ws HTTP/1.1\r\nHost: app.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
        b"CONNECT app.example:443 HTTP/1.1\r\nHost: app.example:443\r\n\r\n",
    ];
    for (idx, raw) in h1_501.iter().enumerate() {
        let (st, fields, _) = send_raw_h1(rig.addr, raw).await;
        assert_eq!(st, 501, "h1 501 case {idx}");
        assert_eq!(
            header_vals(&fields, "x-mimic-error"),
            vec!["unsupported"],
            "h1 501 case {idx} expected unsupported"
        );
    }

    // HTTP/2 bad paths / authorities / duplicate host -> 400 invalid-request.
    let h2_400 = [
        Request::builder()
            .method(long_method.as_str())
            .uri("http://app.example/")
            .body(())
            .unwrap(),
        Request::builder()
            .method("GET")
            .uri("http://app.example/a/../b")
            .body(())
            .unwrap(),
        Request::builder()
            .method("GET")
            .uri("http://app.example/a/%2e%2e/b")
            .body(())
            .unwrap(),
        Request::builder()
            .method("GET")
            .uri("http://app.example/a%5cb")
            .body(())
            .unwrap(),
        Request::builder()
            .method("GET")
            .uri("http://other.example/")
            .header("host", "app.example")
            .body(())
            .unwrap(),
        Request::builder()
            .method("GET")
            .uri("http://app.example/")
            .header("host", "app.example")
            .header("host", "app.example")
            .body(())
            .unwrap(),
    ];
    for (idx, req) in h2_400.into_iter().enumerate() {
        let (st, fields, _) = send_h2(rig.addr, req).await;
        assert_eq!(st, 400, "h2 case {idx} expected 400");
        assert_eq!(
            header_vals(&fields, "x-mimic-error"),
            vec!["invalid-request"],
            "h2 case {idx} expected invalid-request"
        );
    }

    // Raw HTTP/2 frames for cases hyper/h2 client normalises or blocks client-side.
    assert_eq!(
        send_raw_h2(
            rig.addr,
            &[
                (":method", "GET"),
                (":scheme", "http"),
                (":path", "/no-authority"),
            ],
        )
        .await
        .expect("no-authority H2 response"),
        (400, Some("invalid-request".to_string()))
    );
    // RFC 9113-invalid `:path` and connection-specific `upgrade` header are refused either by
    // the H2 frame parser (`RST_STREAM`) or our edge check (`400`/`501`), never reaching backends.
    assert!(matches!(
        send_raw_h2(
            rig.addr,
            &[
                (":method", "GET"),
                (":scheme", "http"),
                (":authority", "app.example"),
                (":path", "no-leading-slash"),
            ],
        )
        .await,
        Err(_) | Ok((400, _))
    ));
    assert!(matches!(
        send_raw_h2(
            rig.addr,
            &[
                (":method", "GET"),
                (":scheme", "http"),
                (":authority", "app.example"),
                (":path", "/ws"),
                ("upgrade", "websocket"),
            ],
        )
        .await,
        Err(_) | Ok((501, _))
    ));
    let req_connect = Request::builder()
        .method("CONNECT")
        .uri("app.example:443")
        .body(())
        .unwrap();
    let (st, fields, _) = send_h2(rig.addr, req_connect).await;
    assert_eq!(st, 501, "h2 CONNECT expected 501");
    assert_eq!(
        header_vals(&fields, "x-mimic-error"),
        vec!["unsupported"],
        "h2 CONNECT expected unsupported"
    );

    assert_eq!(
        pod.hits.load(Ordering::SeqCst),
        2,
        "no edge-refused request may reach a backend"
    );
    rig.shutdown().await;
}

#[tokio::test]
async fn gw_57_strips_x_mimic_and_load_run_preserves_forwarded_and_no_server_date_via() {
    let _logs = capture_logs();
    let app_pod = RecordingPod::start(
        vec![
            ("x-mimic-error", "spoofed"),
            ("X-Mimic-Origin", "spoof/svc:80"),
            ("x-mimic-extra", "leak"),
            ("x-backend", "keep"),
        ],
        StatusCode::OK,
    )
    .await;
    let mirror_pod = RecordingPod::start(vec![], StatusCode::NO_CONTENT).await;
    let trap_pod = RecordingPod::start(vec![], StatusCode::INTERNAL_SERVER_ERROR).await;
    let refuse_vip = vip(23);
    let refuse_pod = RecordingPod::start(
        vec![
            ("x-mimic-error", "overloaded"),
            ("x-mimic-endpoint", "10.244.2.23:80"),
            ("x-mimic-origin", "default/refuse:80"),
            ("x-mimic-extra", "leak"),
        ],
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;

    let app_vip = vip(20);
    let mirror_vip = vip(21);
    let trap_vip = vip(22);

    let mut redirect = BTreeMap::new();
    redirect.insert(app_vip, app_pod.addr);
    redirect.insert(mirror_vip, mirror_pod.addr);
    redirect.insert(trap_vip, trap_pod.addr);
    redirect.insert(refuse_vip, refuse_pod.addr);

    let mut zero_retry = defaults();
    zero_retry.retries = 0;

    let mut services = BTreeMap::new();
    services.insert(
        "default/app".to_string(),
        svc_view(vec![app_vip], vec![], 80, Some(zero_retry.clone())),
    );
    services.insert(
        "default/mirror".to_string(),
        svc_view(vec![mirror_vip], vec![], 80, Some(zero_retry.clone())),
    );
    services.insert(
        "default/trap".to_string(),
        svc_view(vec![trap_vip], vec![], 80, Some(zero_retry.clone())),
    );
    services.insert(
        "default/refuse".to_string(),
        svc_view(vec![refuse_vip], vec![], 80, Some(zero_retry)),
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
                rules: vec![
                    // If x-mimic-trap wasn't stripped BEFORE match, this rule would win!
                    RuleView {
                        name: None,
                        matches: vec![MatchView {
                            headers: vec![NameValue {
                                name: "x-mimic-trap".to_string(),
                                value: "1".to_string(),
                            }],
                            ..MatchView::default()
                        }],
                        filters: None,
                        timeouts: None,
                        backends: vec![BackendView {
                            invalid: None,
                            service: Some("default/trap".to_string()),
                            port: Some(80),
                            weight: 1,
                        }],
                    },
                    RuleView {
                        name: None,
                        matches: vec![MatchView {
                            path: Some(PathView {
                                kind: "PathPrefix".to_string(),
                                value: "/ok".to_string(),
                            }),
                            ..MatchView::default()
                        }],
                        filters: Some(FiltersView {
                            redirect: None,
                            mirrors: vec![MirrorView {
                                before_modifier: false,
                                denominator: 1,
                                label: String::new(),
                                numerator: 1,
                                port: 80,
                                service: "default/mirror".to_string(),
                            }],
                            request_headers: None,
                            response_headers: None,
                        }),
                        timeouts: None,
                        backends: vec![BackendView {
                            invalid: None,
                            service: Some("default/app".to_string()),
                            port: Some(80),
                            weight: 1,
                        }],
                    },
                    RuleView {
                        name: None,
                        matches: vec![MatchView {
                            path: Some(PathView {
                                kind: "PathPrefix".to_string(),
                                value: "/refuse".to_string(),
                            }),
                            ..MatchView::default()
                        }],
                        filters: None,
                        timeouts: None,
                        backends: vec![BackendView {
                            invalid: None,
                            service: Some("default/refuse".to_string()),
                            port: Some(80),
                            weight: 1,
                        }],
                    },
                ],
            }],
        }],
        services,
    );
    let rig = GatewayRig::start(port, view, redirect).await;

    // HTTP/1: spoofed x-mimic-* & mimic-load-run stripped, forwarded* preserved, backend x-mimic-* stripped.
    let h1_raw = b"GET /ok HTTP/1.1\r\n\
Host: app.example\r\n\
X-Mimic-Trap: 1\r\n\
x-mimic-error: client-spoof\r\n\
MiMiC-LoAd-RuN: load-123\r\n\
X-Forwarded-For: 203.0.113.5\r\n\
X-Forwarded-Proto: https\r\n\
Forwarded: for=203.0.113.5;proto=https\r\n\r\n";
    let (st, fields, _) = send_raw_h1(rig.addr, h1_raw).await;
    assert_eq!(st, 200);
    assert_eq!(header_vals(&fields, "x-backend"), vec!["keep"]);
    for (n, _) in &fields {
        assert!(!n.starts_with("x-mimic-"), "response leaked x-mimic header");
        assert!(!matches!(n.as_str(), "server" | "date" | "via"));
    }

    // HTTP/2: same guarantees.
    let req = Request::builder()
        .method("GET")
        .uri("http://app.example/ok")
        .header("x-mimic-trap", "1")
        .header("x-mimic-fake", "bad")
        .header("mimic-load-run", "load-999")
        .header("x-forwarded-for", "203.0.113.5")
        .header("x-forwarded-proto", "https")
        .header("forwarded", "for=203.0.113.5;proto=https")
        .body(())
        .unwrap();
    let (st, fields, _) = send_h2(rig.addr, req).await;
    assert_eq!(st, 200);
    assert_eq!(header_vals(&fields, "x-backend"), vec!["keep"]);
    for (n, _) in &fields {
        assert!(
            !n.starts_with("x-mimic-"),
            "h2 response leaked x-mimic header"
        );
        assert!(!matches!(n.as_str(), "server" | "date" | "via"));
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while mirror_pod.hits.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        trap_pod.hits.load(Ordering::SeqCst),
        0,
        "x-mimic-trap matched!"
    );
    assert_eq!(app_pod.hits.load(Ordering::SeqCst), 2);
    assert_eq!(mirror_pod.hits.load(Ordering::SeqCst), 2);

    for captured in [
        app_pod.seen_headers.lock().await,
        mirror_pod.seen_headers.lock().await,
    ] {
        assert_eq!(captured.len(), 2);
        for req_hdrs in captured.iter() {
            for (n, _) in req_hdrs {
                assert!(
                    !n.starts_with("x-mimic-"),
                    "upstream received x-mimic header"
                );
                assert_ne!(n, "mimic-load-run", "upstream received mimic-load-run");
            }
            assert_eq!(
                header_vals(req_hdrs, "x-forwarded-for"),
                vec!["203.0.113.5"]
            );
            assert_eq!(header_vals(req_hdrs, "x-forwarded-proto"), vec!["https"]);
            assert_eq!(
                header_vals(req_hdrs, "forwarded"),
                vec!["for=203.0.113.5;proto=https"]
            );
        }
    }

    // Final trusted refusal: backend x-mimic-* stripped except single x-mimic-error.
    let (st, fields, _) = send_raw_h1(
        rig.addr,
        b"GET /refuse HTTP/1.1\r\nHost: app.example\r\n\r\n",
    )
    .await;
    assert_eq!(st, 503);
    let mimic_hdrs: Vec<&(String, String)> = fields
        .iter()
        .filter(|(n, _)| n.starts_with("x-mimic-"))
        .collect();
    assert_eq!(
        mimic_hdrs.len(),
        1,
        "only single x-mimic-error allowed on final trusted refusal"
    );
    assert_eq!(header_vals(&fields, "x-mimic-error"), vec!["overloaded"]);

    rig.shutdown().await;
}

#[tokio::test]
async fn gw_58_backend_response_head_over_16kib_gives_502_invalid_response() {
    let _logs = capture_logs();

    // H1 backend sending >16 KiB response head.
    let h1_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let h1_addr = h1_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let big = "a".repeat(18 * 1024);
        let resp = format!("HTTP/1.1 200 OK\r\nX-Huge: {big}\r\nContent-Length: 2\r\n\r\nok");
        while let Ok((mut s, _)) = h1_listener.accept().await {
            let resp = resp.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    // H2 backend sending >16 KiB response header list.
    let h2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let h2_addr = h2_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = h2_listener.accept().await {
            tokio::spawn(async move {
                let mut conn = h2::server::handshake(tcp).await.unwrap();
                while let Some(Ok((_, mut respond))) = conn.accept().await {
                    let mut resp = Response::builder().status(StatusCode::OK);
                    for i in 0..20 {
                        let val = format!("{:01024}", i);
                        resp = resp.header(format!("x-pad-{i}"), val);
                    }
                    let _ = respond.send_response(resp.body(()).unwrap(), true);
                }
            });
        }
    });

    let h1_vip = vip(30);
    let h2_vip = vip(31);
    let mut redirect = BTreeMap::new();
    redirect.insert(h1_vip, h1_addr);
    redirect.insert(h2_vip, h2_addr);

    let mut zero_retry = defaults();
    zero_retry.retries = 0;

    let mut services = BTreeMap::new();
    services.insert(
        "default/h1".to_string(),
        svc_view(vec![h1_vip], vec![], 80, Some(zero_retry.clone())),
    );
    services.insert(
        "default/h2".to_string(),
        svc_view(vec![h2_vip], vec![], 80, Some(zero_retry)),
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
                rules: vec![
                    RuleView {
                        name: None,
                        matches: vec![MatchView {
                            path: Some(PathView {
                                kind: "PathPrefix".to_string(),
                                value: "/h1".to_string(),
                            }),
                            ..MatchView::default()
                        }],
                        filters: None,
                        timeouts: None,
                        backends: vec![BackendView {
                            invalid: None,
                            service: Some("default/h1".to_string()),
                            port: Some(80),
                            weight: 1,
                        }],
                    },
                    RuleView {
                        name: None,
                        matches: vec![MatchView {
                            path: Some(PathView {
                                kind: "PathPrefix".to_string(),
                                value: "/h2".to_string(),
                            }),
                            ..MatchView::default()
                        }],
                        filters: None,
                        timeouts: None,
                        backends: vec![BackendView {
                            invalid: None,
                            service: Some("default/h2".to_string()),
                            port: Some(80),
                            weight: 1,
                        }],
                    },
                ],
            }],
        }],
        services,
    );
    let rig = GatewayRig::start(port, view, redirect).await;

    let (st, fields, _) =
        send_raw_h1(rig.addr, b"GET /h1 HTTP/1.1\r\nHost: app.example\r\n\r\n").await;
    assert_eq!(st, 502, "H1 oversized response head expected 502");
    assert_eq!(
        header_vals(&fields, "x-mimic-error"),
        vec!["invalid-response"]
    );

    let req = Request::builder()
        .method("GET")
        .uri("http://app.example/h2")
        .body(())
        .unwrap();
    let (st, fields, _) = send_h2(rig.addr, req).await;
    assert_eq!(st, 502, "H2 oversized response head expected 502");
    assert_eq!(
        header_vals(&fields, "x-mimic-error"),
        vec!["invalid-response"]
    );

    rig.shutdown().await;
}

/// Sends `raw` and reads until the gateway closes the connection: `(status, x-mimic-error)`.
async fn send_raw_h1_until_close(addr: SocketAddr, raw: &[u8]) -> (u16, Vec<String>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw).await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(TIMEOUT, stream.read_to_end(&mut buf))
        .await
        .expect("the gateway closes the connection after the answer")
        .expect("h1 read");
    let text = String::from_utf8_lossy(&buf);
    let (head, _) = text.split_once("\r\n\r\n").expect("response head");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .expect("status code");
    let errors = lines
        .filter_map(|l| l.split_once(':'))
        .filter(|(n, _)| n.trim().eq_ignore_ascii_case("x-mimic-error"))
        .map(|(_, v)| v.trim().to_string())
        .collect();
    (status, errors)
}

#[tokio::test]
async fn gw_79_dot_segments_with_a_parameter_are_refused_before_the_backend() {
    let logs = capture_logs();
    let pod = RecordingPod::start(vec![], StatusCode::OK).await;
    let pod_vip = vip(10);
    let mut redirect = BTreeMap::new();
    redirect.insert(pod_vip, pod.addr);
    let mut services = BTreeMap::new();
    services.insert(
        "default/app".to_string(),
        svc_view(vec![pod_vip], vec![], 80, None),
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
                            value: "/public".to_string(),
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
    let rig = GatewayRig::start(port, view, redirect).await;

    let targets = ["/public/..;/internal", "/public/%2e%2e;/internal"];
    for target in targets {
        let raw = format!("GET {target} HTTP/1.1\r\nHost: app.example\r\n\r\n");
        let (st, errors) = send_raw_h1_until_close(rig.addr, raw.as_bytes()).await;
        assert_eq!(st, 400, "h1 {target:?}");
        assert_eq!(errors, vec!["invalid-request"], "h1 {target:?}");

        let req = Request::builder()
            .method("GET")
            .uri(format!("http://app.example{target}"))
            .body(())
            .unwrap();
        let (st, fields, _) = send_h2(rig.addr, req).await;
        assert_eq!(st, 400, "h2 {target:?}");
        assert_eq!(
            header_vals(&fields, "x-mimic-error"),
            vec!["invalid-request"],
            "h2 {target:?}"
        );
    }
    let lines = logs.access_exactly(4).await;
    for line in &lines {
        assert_eq!(line["status"], 400, "access line status");
    }
    assert_eq!(
        pod.conns.load(Ordering::SeqCst),
        0,
        "a refused request may not reach the backend"
    );

    let (st, _, body) = send_raw_h1(
        rig.addr,
        b"GET /public/a;v=1 HTTP/1.1\r\nHost: app.example\r\n\r\n",
    )
    .await;
    assert_eq!((st, body.as_slice()), (200, b"ok".as_slice()));
    assert_eq!(*pod.seen_paths.lock().await, vec!["/public/a;v=1"]);
    rig.shutdown().await;
}
