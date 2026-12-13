//! GRP-58 to GRP-61 (#462): sidecar gRPC server reflection lookup, bounds, modes, and logs.

mod common;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{capture_logs, counted, fixture_discovery, until};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http2::SendRequest;
use hyper::service::service_fn;
use hyper::{HeaderMap, Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::Mode;
use mimic_core::grpc::frame::encode_frame;
use mimic_core::grpc::wire::{Field, Message, Value};
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig};
use mimic_sidecar::listener::{Direction, OriginalDst, Shared, TunnelMetrics, spawn_listener};
use mimic_sidecar::mode::{ModeConfig, ModeState};
use mimic_sidecar::red::ProxyMetrics;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

const TIMEOUT: Duration = Duration::from_secs(10);

fn varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

fn tag(number: u32, wire: u8) -> Vec<u8> {
    varint(u64::from(number) << 3 | u64::from(wire))
}

fn var(number: u32, v: u64) -> Vec<u8> {
    [tag(number, 0), varint(v)].concat()
}

fn len(number: u32, payload: &[u8]) -> Vec<u8> {
    [
        tag(number, 2),
        varint(payload.len() as u64),
        payload.to_vec(),
    ]
    .concat()
}

fn file_proto(name: &str, package: &str, messages: &[Vec<u8>], services: &[Vec<u8>]) -> Vec<u8> {
    let mut out = len(1, name.as_bytes());
    if !package.is_empty() {
        out.extend(len(2, package.as_bytes()));
    }
    for m in messages {
        out.extend(len(4, m));
    }
    for s in services {
        out.extend(len(6, s));
    }
    out
}

fn message_desc(name: &str, fields: &[Vec<u8>]) -> Vec<u8> {
    let mut out = len(1, name.as_bytes());
    for f in fields {
        out.extend(len(2, f));
    }
    out
}

fn field_desc(name: &str, number: u32, type_: Option<u64>, type_name: Option<&str>) -> Vec<u8> {
    let mut out = [len(1, name.as_bytes()), var(3, u64::from(number))].concat();
    if let Some(t) = type_ {
        out.extend(var(5, t));
    }
    if let Some(tn) = type_name {
        out.extend(len(6, tn.as_bytes()));
    }
    out
}

fn service_desc(name: &str, methods: &[Vec<u8>]) -> Vec<u8> {
    let mut out = len(1, name.as_bytes());
    for m in methods {
        out.extend(len(2, m));
    }
    out
}

fn method_desc(name: &str, input: &str, output: &str) -> Vec<u8> {
    [
        len(1, name.as_bytes()),
        len(2, input.as_bytes()),
        len(3, output.as_bytes()),
    ]
    .concat()
}

fn response_services(names: &[&str]) -> Vec<u8> {
    let services: Vec<u8> = names
        .iter()
        .flat_map(|name| len(1, &len(1, name.as_bytes())))
        .collect();
    encode_frame(false, &len(6, &services)).unwrap()
}

fn response_files(files: &[&[u8]]) -> Vec<u8> {
    let list: Vec<u8> = files.iter().flat_map(|file| len(1, file)).collect();
    encode_frame(false, &len(4, &list)).unwrap()
}

fn framed(fields: Vec<Field>) -> Vec<u8> {
    let payload = Message { fields }.encode().expect("encodes");
    encode_frame(false, &payload).expect("frames")
}

fn users_descriptor() -> Vec<u8> {
    let req = message_desc(
        "Req",
        &[
            field_desc("name", 1, Some(9), None),
            field_desc("password", 2, Some(9), None),
        ],
    );
    let resp = message_desc("Resp", &[field_desc("ok", 1, Some(8), None)]);
    let svc = service_desc(
        "Users",
        &[
            method_desc("Get", ".pkg.Req", ".pkg.Resp"),
            method_desc("List", ".pkg.Req", ".pkg.Resp"),
        ],
    );
    file_proto("users.proto", "pkg", &[req, resp], &[svc])
}

#[derive(Clone)]
enum ReflectBehavior {
    V1 { gate: Option<Arc<Notify>> },
    V1AlphaOnly { canary_msg: &'static str },
    Unimplemented { canary_msg: &'static str },
    AbruptClose,
    TooLargeBytes,
    TooLargeMessages,
    InvalidDescriptor,
    Stall,
    JsonAppAnswer,
}

struct FakeApp {
    addr: SocketAddr,
    reflection_conns: Arc<AtomicUsize>,
    reflection_closed: Arc<AtomicUsize>,
    reflection_started: Arc<AtomicBool>,
}

type BoxBody = http_body_util::combinators::BoxBody<Bytes, Infallible>;

fn grpc_box(body: Vec<u8>, status: &str, msg: Option<&str>) -> Response<BoxBody> {
    let mut trailers = HeaderMap::new();
    trailers.insert("grpc-status", status.parse().unwrap());
    if let Some(msg) = msg {
        trailers.insert("grpc-message", msg.parse().unwrap());
    }
    let body = Full::new(Bytes::from(body))
        .with_trailers(std::future::ready(Some(Ok::<_, Infallible>(trailers))))
        .boxed();
    Response::builder()
        .status(200)
        .header("content-type", "application/grpc")
        .body(body)
        .unwrap()
}

fn parse_reflection_req(body: &[u8]) -> Vec<Message> {
    let mut out = Vec::new();
    let mut rest = body;
    while rest.len() >= 5 {
        let len = u32::from_be_bytes(rest[1..5].try_into().unwrap()) as usize;
        rest = &rest[5..];
        if rest.len() < len {
            break;
        }
        if let Ok(m) = Message::decode(&rest[..len]) {
            out.push(m);
        }
        rest = &rest[len..];
    }
    out
}

async fn start_app(behavior: ReflectBehavior) -> FakeApp {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let reflection_conns = Arc::new(AtomicUsize::new(0));
    let reflection_closed = Arc::new(AtomicUsize::new(0));
    let reflection_started = Arc::new(AtomicBool::new(false));
    let conns = reflection_conns.clone();
    let closed = reflection_closed.clone();
    let started = reflection_started.clone();

    tokio::spawn(async move {
        let descriptor = users_descriptor();
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let behavior = behavior.clone();
            let conns = conns.clone();
            let closed = closed.clone();
            let started = started.clone();
            let descriptor = descriptor.clone();
            tokio::spawn(async move {
                let is_reflection = Arc::new(AtomicBool::new(false));
                let conn_counted = Arc::new(AtomicBool::new(false));
                let close_now = Arc::new(Notify::new());
                let is_ref_flag = is_reflection.clone();
                let close_trigger = close_now.clone();

                let service = service_fn(move |req: Request<Incoming>| {
                    let path = req.uri().path().to_string();
                    let behavior = behavior.clone();
                    let conns = conns.clone();
                    let started = started.clone();
                    let descriptor = descriptor.clone();
                    let is_reflection = is_reflection.clone();
                    let conn_counted = conn_counted.clone();
                    let close_now = close_now.clone();
                    async move {
                        let req_bytes = req
                            .into_body()
                            .collect()
                            .await
                            .map(|c| c.to_bytes().to_vec())
                            .unwrap_or_default();
                        let v1 =
                            path == "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo";
                        let v1a = path
                            == "/grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo";
                        if !v1 && !v1a {
                            if matches!(behavior, ReflectBehavior::JsonAppAnswer) {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(200)
                                        .header("content-type", "application/json")
                                        .body(
                                            Full::new(Bytes::from_static(b"{\"ok\":true}")).boxed(),
                                        )
                                        .unwrap(),
                                );
                            }
                            let resp = framed(vec![Field {
                                number: 1,
                                value: Value::Varint(1),
                            }]);
                            return Ok(grpc_box(resp, "0", None));
                        }

                        is_reflection.store(true, Ordering::SeqCst);
                        if !conn_counted.swap(true, Ordering::SeqCst) {
                            conns.fetch_add(1, Ordering::SeqCst);
                        }
                        started.store(true, Ordering::SeqCst);

                        match behavior {
                            ReflectBehavior::V1 { gate } => {
                                if !v1 {
                                    return Ok(grpc_box(Vec::new(), "12", None));
                                }
                                let reqs = parse_reflection_req(&req_bytes);
                                if let Some(gate) = gate
                                    && reqs.iter().any(|m| m.fields.iter().any(|f| f.number == 7))
                                {
                                    gate.notified().await;
                                }
                                let mut reply = Vec::new();
                                for msg in reqs {
                                    if msg.fields.iter().any(|f| f.number == 7) {
                                        reply.extend(response_services(&["pkg.Users"]));
                                    } else {
                                        reply.extend(response_files(&[&descriptor]));
                                    }
                                }
                                Ok(grpc_box(reply, "0", None))
                            }
                            ReflectBehavior::V1AlphaOnly { canary_msg } => {
                                if v1 {
                                    return Ok(grpc_box(Vec::new(), "12", Some(canary_msg)));
                                }
                                let mut reply = Vec::new();
                                for msg in parse_reflection_req(&req_bytes) {
                                    if msg.fields.iter().any(|f| f.number == 7) {
                                        reply.extend(response_services(&["pkg.Users"]));
                                    } else {
                                        reply.extend(response_files(&[&descriptor]));
                                    }
                                }
                                Ok(grpc_box(reply, "0", None))
                            }
                            ReflectBehavior::Unimplemented { canary_msg } => {
                                Ok(grpc_box(Vec::new(), "12", Some(canary_msg)))
                            }
                            ReflectBehavior::AbruptClose => {
                                close_now.notify_one();
                                std::future::pending::<()>().await;
                                unreachable!()
                            }
                            ReflectBehavior::TooLargeBytes => {
                                let mut reply = Vec::new();
                                for msg in parse_reflection_req(&req_bytes) {
                                    if msg.fields.iter().any(|f| f.number == 7) {
                                        reply.extend(response_services(&["pkg.Users"]));
                                    } else {
                                        let chunk = vec![b'a'; 220 * 1024];
                                        for _ in 0..5 {
                                            reply.extend(response_files(&[&chunk]));
                                        }
                                    }
                                }
                                Ok(grpc_box(reply, "0", None))
                            }
                            ReflectBehavior::TooLargeMessages => {
                                let mut reply = Vec::new();
                                for msg in parse_reflection_req(&req_bytes) {
                                    if msg.fields.iter().any(|f| f.number == 7) {
                                        reply.extend(response_services(&["pkg.Users"]));
                                    } else {
                                        let msgs: Vec<Vec<u8>> = (0..2049)
                                            .map(|i| message_desc(&format!("M{i}"), &[]))
                                            .collect();
                                        let huge = file_proto("huge.proto", "pkg", &msgs, &[]);
                                        reply.extend(response_files(&[&huge]));
                                    }
                                }
                                Ok(grpc_box(reply, "0", None))
                            }
                            ReflectBehavior::InvalidDescriptor => {
                                let mut reply = Vec::new();
                                for msg in parse_reflection_req(&req_bytes) {
                                    if msg.fields.iter().any(|f| f.number == 7) {
                                        reply.extend(response_services(&["pkg.Users"]));
                                    } else {
                                        reply.extend(response_files(&[&[0xff, 0xff]]));
                                    }
                                }
                                Ok(grpc_box(reply, "0", None))
                            }
                            ReflectBehavior::Stall => {
                                std::future::pending::<()>().await;
                                unreachable!()
                            }
                            ReflectBehavior::JsonAppAnswer => Ok(grpc_box(Vec::new(), "12", None)),
                        }
                    }
                });

                let conn = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .auto_date_header(false)
                    .serve_connection(TokioIo::new(stream), service);
                tokio::select! {
                    _ = conn => {}
                    _ = close_trigger.notified() => {}
                }
                if is_ref_flag.load(Ordering::SeqCst) {
                    closed.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });

    FakeApp {
        addr,
        reflection_conns,
        reflection_closed,
        reflection_started,
    }
}

async fn h2_client(addr: SocketAddr) -> SendRequest<Full<Bytes>> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (sender, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(conn);
    sender
}

async fn grpc_call(
    sender: &mut SendRequest<Full<Bytes>>,
    authority: &str,
    path: &str,
    name: &str,
    password: &str,
) -> (Vec<u8>, String) {
    let req_bytes = framed(vec![
        Field {
            number: 1,
            value: Value::Str(name.into()),
        },
        Field {
            number: 2,
            value: Value::Str(password.into()),
        },
    ]);
    let req = Request::post(format!("http://{authority}{path}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(Full::new(Bytes::from(req_bytes)))
        .unwrap();
    let resp = tokio::time::timeout(TIMEOUT, sender.send_request(req))
        .await
        .expect("answered")
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let body = resp.collect().await.unwrap().to_bytes().to_vec();
    (body, ct)
}

fn find_samples(v: &serde_json::Value) -> Vec<&serde_json::Value> {
    let mut out = Vec::new();
    fn walk<'a>(v: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
        match v {
            serde_json::Value::Object(map) => {
                if let Some(serde_json::Value::Object(samples)) = map.get("samples") {
                    out.extend(samples.values());
                }
                map.values().for_each(|v| walk(v, out));
            }
            serde_json::Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    walk(v, &mut out);
    out
}

#[tokio::test]
async fn grp_58_v1_lookup_loads_schema_redacts_by_name_and_runs_once() {
    let logs = capture_logs();
    let gate = Arc::new(Notify::new());
    let app1 = start_app(ReflectBehavior::V1 {
        gate: Some(gate.clone()),
    })
    .await;
    let app2 = start_app(ReflectBehavior::V1 { gate: None }).await;

    let discovery = Discovery::start(&DiscoveryConfig::default(), Some("pod-a".into())).unwrap();
    let f1 = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app1.addr)).await;
    discovery.enable_reflection(vec![f1.addr], std::future::pending());

    let mut sender1 = h2_client(f1.addr).await;

    // Call 1 starts the lookup and is relayed unchanged as `reflection_pending`.
    let (body1, ct1) = grpc_call(
        &mut sender1,
        "svc.ns:50051",
        "/pkg.Users/Get",
        "ann",
        "CANARY_PW_ONE",
    )
    .await;
    assert_eq!(ct1, "application/grpc");
    assert!(!body1.is_empty());
    counted(
        &f1.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"reflection_pending\"} 1",
    )
    .await;
    until("reflection started", || {
        app1.reflection_started.load(Ordering::SeqCst)
    })
    .await;

    // Call 2 while lookup runs is also relayed unchanged and counted `reflection_pending`.
    let (body2, _) = grpc_call(
        &mut sender1,
        "svc.ns:50051",
        "/pkg.Users/Get",
        "bob",
        "CANARY_PW_TWO",
    )
    .await;
    assert_eq!(body2, body1);
    counted(
        &f1.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"reflection_pending\"} 2",
    )
    .await;

    // Finish lookup.
    gate.notify_waiters();
    counted(
        &f1.metrics,
        "mimic_grpc_reflection_total{result=\"loaded\"} 1",
    )
    .await;
    assert_eq!(app1.reflection_conns.load(Ordering::SeqCst), 1);

    // Call 3 after loaded records `fields` and redacts `password`.
    grpc_call(
        &mut sender1,
        "svc.ns:50051",
        "/pkg.Users/Get",
        "ann",
        "hunter2",
    )
    .await;
    counted(
        &f1.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"} 1",
    )
    .await;

    // 100 more calls across two methods start no other lookup.
    for i in 0..100 {
        let path = if i % 2 == 0 {
            "/pkg.Users/Get"
        } else {
            "/pkg.Users/List"
        };
        grpc_call(&mut sender1, "svc.ns:50051", path, "ann", "hunter2").await;
    }
    counted(
        &f1.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"} 101",
    )
    .await;
    assert_eq!(app1.reflection_conns.load(Ordering::SeqCst), 1);
    counted(
        &f1.metrics,
        "mimic_grpc_reflection_total{result=\"loaded\"} 1",
    )
    .await;

    let report_json = discovery.report().to_json().unwrap();
    assert!(!report_json.contains("grpc.reflection"));
    assert!(!report_json.contains("hunter2"));
    assert!(!report_json.contains("CANARY_PW_ONE"));
    assert!(!report_json.contains("CANARY_PW_TWO"));
    let report_val: serde_json::Value = serde_json::from_str(&report_json).unwrap();
    let samples = find_samples(&report_val);
    assert!(!samples.is_empty());
    assert_eq!(
        samples[0]["request"]["fields"],
        serde_json::json!({"1": "name", "2": "password"})
    );
    assert_eq!(
        samples[0]["request"]["body"]["value"]["2"],
        serde_json::json!("mimic-password")
    );

    // HTTP RED metrics and access log cover only the 103 app calls, never reflection.
    let scrape = f1.metrics.encode();
    let http_reqs = common::metric(
        &scrape,
        "mimic_http_requests_total",
        &["direction=\"inbound\""],
    );
    assert_eq!(http_reqs, 103.0);

    let loaded_logs = logs.messages("grpc reflection loaded").await;
    assert_eq!(loaded_logs.len(), 1);
    assert_eq!(loaded_logs[0]["target"], "discovery");
    assert_eq!(loaded_logs[0]["port"], app1.addr.port());
    assert_eq!(loaded_logs[0]["version"], "v1");
    assert_eq!(loaded_logs[0]["services"], 1);
    assert_eq!(loaded_logs[0]["messages"], 2);
    assert_eq!(loaded_logs[0]["fields"], 3);
    let access_lines = logs.access();
    assert_eq!(access_lines.len(), 103);
    assert!(
        !access_lines
            .iter()
            .any(|l| l["path"].as_str().is_some_and(|p| p.contains("reflection")))
    );
    let loaded_line = loaded_logs[0].to_string();
    for forbidden_name in ["password", "Users", "Req", "Resp", "users.proto"] {
        assert!(!loaded_line.contains(forbidden_name));
    }

    // Second gRPC port gets its own lookup.
    let f2 = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app2.addr)).await;
    let mut sender2 = h2_client(f2.addr).await;
    grpc_call(
        &mut sender2,
        "svc.ns:50052",
        "/pkg.Users/Get",
        "ann",
        "hunter2",
    )
    .await;
    counted(
        &f2.metrics,
        "mimic_grpc_reflection_total{result=\"loaded\"} 2",
    )
    .await;
    assert_eq!(app2.reflection_conns.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn grp_59_v1alpha_fallback_and_unavailable_cases() {
    let logs = capture_logs();
    let app_v1a = start_app(ReflectBehavior::V1AlphaOnly {
        canary_msg: "CANARY-UNIMPL-V1",
    })
    .await;
    let app_unimpl = start_app(ReflectBehavior::Unimplemented {
        canary_msg: "CANARY-NO-REFLECT",
    })
    .await;
    let app_close = start_app(ReflectBehavior::AbruptClose).await;

    let discovery = Discovery::start(&DiscoveryConfig::default(), Some("pod-b".into())).unwrap();
    let f1 = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app_v1a.addr)).await;
    let f2 = fixture_discovery(Direction::Inbound, &discovery, move |_| {
        Some(app_unimpl.addr)
    })
    .await;
    let f3 = fixture_discovery(Direction::Inbound, &discovery, move |_| {
        Some(app_close.addr)
    })
    .await;
    discovery.enable_reflection(vec![f1.addr, f2.addr, f3.addr], std::future::pending());

    // v1alpha fallback loads.
    let mut s1 = h2_client(f1.addr).await;
    grpc_call(&mut s1, "svc:50051", "/pkg.Users/Get", "ann", "hunter2").await;
    counted(
        &f1.metrics,
        "mimic_grpc_reflection_total{result=\"loaded\"} 1",
    )
    .await;
    grpc_call(&mut s1, "svc:50051", "/pkg.Users/Get", "ann", "hunter2").await;
    counted(
        &f1.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"} 1",
    )
    .await;

    // Both v1 and v1alpha unimplemented -> unavailable once, later calls recorded without fields.
    let mut s2 = h2_client(f2.addr).await;
    grpc_call(&mut s2, "svc:50052", "/pkg.Users/Get", "ann", "plainval").await;
    counted(
        &f2.metrics,
        "mimic_grpc_reflection_total{result=\"unavailable\"} 1",
    )
    .await;
    grpc_call(&mut s2, "svc:50052", "/pkg.Users/Get", "ann", "plainval").await;
    counted(
        &f2.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"} 2",
    )
    .await;
    assert_eq!(app_unimpl.reflection_conns.load(Ordering::SeqCst), 1);

    // Abrupt TCP close -> unavailable.
    let mut s3 = h2_client(f3.addr).await;
    grpc_call(&mut s3, "svc:50053", "/pkg.Users/Get", "ann", "plainval").await;
    counted(
        &f3.metrics,
        "mimic_grpc_reflection_total{result=\"unavailable\"} 2",
    )
    .await;

    let loaded_logs = logs.messages("grpc reflection loaded").await;
    assert_eq!(loaded_logs.len(), 1);
    assert_eq!(loaded_logs[0]["version"], "v1alpha");
    let unavail_logs = logs.messages("grpc reflection unavailable").await;
    assert_eq!(unavail_logs.len(), 2);
    assert_eq!(unavail_logs[0]["port"], app_unimpl.addr.port());
    assert_eq!(unavail_logs[0]["result"], "unavailable");
    assert!(!logs.text().contains("CANARY-UNIMPL-V1"));
    assert!(!logs.text().contains("CANARY-NO-REFLECT"));

    // Report holds no fields for the failed ports.
    let json = discovery.report().to_json().unwrap();
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let samples = find_samples(&v);
    assert!(samples.iter().any(|s| s["request"].get("fields").is_some()));
    assert!(samples.iter().any(|s| s["request"].get("fields").is_none()));
}

/// Fake app that answers app requests with gRPC 200 and reflection Round 1 (`list_services`)
/// with `200 OK` + `grpc-status: 0`, then immediately sends HTTP/2 `GOAWAY(NO_ERROR)` + TCP `FIN`
/// so the client's `Connection` resolves `Ok(())` cleanly before Round 2.
async fn start_goaway_after_round1_app() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let Ok(mut conn) = h2::server::handshake(stream).await else {
                    return;
                };
                while let Some(Ok((req, mut respond))) = conn.accept().await {
                    let path = req.uri().path().to_string();
                    let mut body = req.into_body();
                    while let Some(Ok(chunk)) = body.data().await {
                        let _ = body.flow_control().release_capacity(chunk.len());
                    }
                    let resp = Response::builder()
                        .status(200)
                        .header("content-type", "application/grpc")
                        .body(())
                        .unwrap();
                    let Ok(mut stream) = respond.send_response(resp, false) else {
                        return;
                    };
                    let is_ref =
                        path == "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo";
                    let payload = if is_ref {
                        response_services(&["pkg.Users"])
                    } else {
                        framed(vec![Field {
                            number: 1,
                            value: Value::Varint(1),
                        }])
                    };
                    let _ = stream.send_data(Bytes::from(payload), false);
                    let mut trailers = HeaderMap::new();
                    trailers.insert("grpc-status", "0".parse().unwrap());
                    let _ = stream.send_trailers(trailers);
                    if is_ref {
                        // Clean GOAWAY(NO_ERROR) + flush + TCP FIN right after Round 1.
                        conn.graceful_shutdown();
                        let _ = tokio::time::timeout(
                            Duration::from_millis(10),
                            std::future::poll_fn(|cx| conn.poll_closed(cx)),
                        )
                        .await;
                        return;
                    }
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn grp_59_goaway_after_round1_is_unavailable_without_panic() {
    let _logs = capture_logs();
    let app_goaway = start_goaway_after_round1_app().await;
    let app_v1 = start_app(ReflectBehavior::V1 { gate: None }).await;

    let discovery =
        Discovery::start(&DiscoveryConfig::default(), Some("pod-goaway".into())).unwrap();
    let f1 = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app_goaway)).await;
    let f2 = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app_v1.addr)).await;
    discovery.enable_reflection(vec![f1.addr, f2.addr], std::future::pending());

    let mut s1 = h2_client(f1.addr).await;
    grpc_call(&mut s1, "svc:50051", "/pkg.Users/Get", "ann", "plain").await;
    counted(
        &f1.metrics,
        "mimic_grpc_reflection_total{result=\"unavailable\"} 1",
    )
    .await;

    // Worker survived cleanly and can still load a subsequent port.
    let mut s2 = h2_client(f2.addr).await;
    grpc_call(&mut s2, "svc:50052", "/pkg.Users/Get", "ann", "hunter2").await;
    counted(
        &f2.metrics,
        "mimic_grpc_reflection_total{result=\"loaded\"} 1",
    )
    .await;
}

#[tokio::test]
async fn grp_60_budget_too_large_timeout_invalid_port_limit_and_sigterm() {
    let _logs = capture_logs();
    let app_bytes = start_app(ReflectBehavior::TooLargeBytes).await;
    let app_msgs = start_app(ReflectBehavior::TooLargeMessages).await;
    let app_invalid = start_app(ReflectBehavior::InvalidDescriptor).await;
    let app_stall = start_app(ReflectBehavior::Stall).await;

    let discovery = Discovery::start(&DiscoveryConfig::default(), Some("pod-c".into())).unwrap();
    let fb = fixture_discovery(Direction::Inbound, &discovery, move |_| {
        Some(app_bytes.addr)
    })
    .await;
    let fm = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app_msgs.addr)).await;
    let fi = fixture_discovery(Direction::Inbound, &discovery, move |_| {
        Some(app_invalid.addr)
    })
    .await;
    let fs = fixture_discovery(Direction::Inbound, &discovery, move |_| {
        Some(app_stall.addr)
    })
    .await;

    let app_5th = start_app(ReflectBehavior::V1 { gate: None }).await;
    let f5 = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app_5th.addr)).await;

    discovery.enable_reflection(
        vec![fb.addr, fm.addr, fi.addr, fs.addr, f5.addr],
        std::future::pending(),
    );

    // 1 MiB + 1 byte -> too_large.
    let mut sb = h2_client(fb.addr).await;
    grpc_call(&mut sb, "svc:1", "/pkg.Users/Get", "ann", "plain").await;
    counted(
        &fb.metrics,
        "mimic_grpc_reflection_total{result=\"too_large\"} 1",
    )
    .await;

    // 2049 messages -> too_large.
    let mut sm = h2_client(fm.addr).await;
    grpc_call(&mut sm, "svc:2", "/pkg.Users/Get", "ann", "plain").await;
    counted(
        &fm.metrics,
        "mimic_grpc_reflection_total{result=\"too_large\"} 2",
    )
    .await;

    // Invalid descriptor bytes -> invalid.
    let mut si = h2_client(fi.addr).await;
    grpc_call(&mut si, "svc:3", "/pkg.Users/Get", "ann", "plain").await;
    counted(
        &fi.metrics,
        "mimic_grpc_reflection_total{result=\"invalid\"} 1",
    )
    .await;

    // Stall -> timeout within 2.2s and connection closed on the server side.
    let mut ss = h2_client(fs.addr).await;
    let t0 = Instant::now();
    grpc_call(&mut ss, "svc:4", "/pkg.Users/Get", "ann", "plain").await;
    counted(
        &fs.metrics,
        "mimic_grpc_reflection_total{result=\"timeout\"} 1",
    )
    .await;
    assert!(t0.elapsed() < Duration::from_millis(2400));
    until("stalled reflection connection closed", || {
        app_stall.reflection_closed.load(Ordering::SeqCst) == 1
    })
    .await;

    // After failures, calls record without fields and relay unchanged.
    for (client, expected_recorded) in [(&mut sb, 1), (&mut sm, 2), (&mut si, 3), (&mut ss, 4)] {
        let (body, _) = grpc_call(client, "svc:x", "/pkg.Users/Get", "ann", "plain").await;
        assert!(!body.is_empty());
        counted(
            &fb.metrics,
            &format!(
                "mimic_discovery_exchanges_total{{direction=\"inbound\",result=\"recorded\"}} {expected_recorded}"
            ),
        )
        .await;
    }

    // 5th port -> limit, 0 reflection connections, recorded immediately without fields.
    let mut s5 = h2_client(f5.addr).await;
    grpc_call(&mut s5, "svc:5", "/pkg.Users/Get", "ann", "plain").await;
    counted(
        &f5.metrics,
        "mimic_grpc_reflection_total{result=\"limit\"} 1",
    )
    .await;
    counted(
        &f5.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"} 5",
    )
    .await;
    assert_eq!(app_5th.reflection_conns.load(Ordering::SeqCst), 0);
    let report_val: serde_json::Value =
        serde_json::from_str(&discovery.report().to_json().unwrap()).unwrap();
    let samples = find_samples(&report_val);
    assert_eq!(samples.len(), 5);
    assert!(
        samples
            .iter()
            .all(|s| s["request"].get("fields").is_none() && s["response"].get("fields").is_none())
    );

    // SIGTERM during a stalled lookup exits < 500 ms without waiting 2 s.
    let app_term = start_app(ReflectBehavior::Stall).await;
    let d_term = Discovery::start(&DiscoveryConfig::default(), Some("pod-term".into())).unwrap();
    let f_term = fixture_discovery(Direction::Inbound, &d_term, move |_| Some(app_term.addr)).await;
    let shutdown = Arc::new(Notify::new());
    let stop = shutdown.clone();
    d_term.enable_reflection(vec![f_term.addr], async move {
        stop.notified().await;
    });

    let mut st = h2_client(f_term.addr).await;
    grpc_call(&mut st, "svc:term", "/pkg.Users/Get", "ann", "plain").await;
    until("stalled reflection started", || {
        app_term.reflection_started.load(Ordering::SeqCst)
    })
    .await;

    let sig_t0 = Instant::now();
    shutdown.notify_waiters();
    until("stalled lookup aborted on shutdown", || {
        app_term.reflection_closed.load(Ordering::SeqCst) == 1
    })
    .await;
    assert!(sig_t0.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn grp_61_outbound_authority_non_grpc_and_modes() {
    let _logs = capture_logs();
    let app_out = start_app(ReflectBehavior::V1 { gate: None }).await;
    let app_in = start_app(ReflectBehavior::V1 { gate: None }).await;
    let app_json = start_app(ReflectBehavior::JsonAppAnswer).await;

    // 1. Outbound gRPC never starts reflection and keeps `mimic_grpc_reflection_total` absent.
    let d_out = Discovery::start(&DiscoveryConfig::default(), Some("pod-out".into())).unwrap();
    let f_out = fixture_discovery(Direction::Outbound, &d_out, move |_| Some(app_out.addr)).await;
    d_out.enable_reflection(vec![f_out.addr], std::future::pending());
    let mut s_out = h2_client(f_out.addr).await;
    grpc_call(
        &mut s_out,
        "upstream.svc:50051",
        "/pkg.Users/Get",
        "ann",
        "hunter2",
    )
    .await;
    counted(
        &f_out.metrics,
        "mimic_discovery_exchanges_total{direction=\"outbound\",result=\"recorded\"} 1",
    )
    .await;
    assert_eq!(app_out.reflection_conns.load(Ordering::SeqCst), 0);
    assert!(
        !f_out
            .metrics
            .encode()
            .contains("mimic_grpc_reflection_total")
    );

    // 2. Forged `:authority` pointing at another listener connects only to `original_dst`.
    let canary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let canary_addr = canary_listener.local_addr().unwrap();
    let canary_conns = Arc::new(AtomicUsize::new(0));
    let canary_seen = canary_conns.clone();
    tokio::spawn(async move {
        while canary_listener.accept().await.is_ok() {
            canary_seen.fetch_add(1, Ordering::SeqCst);
        }
    });
    let d_in = Discovery::start(&DiscoveryConfig::default(), Some("pod-in".into())).unwrap();
    let f_in = fixture_discovery(Direction::Inbound, &d_in, move |_| Some(app_in.addr)).await;
    d_in.enable_reflection(vec![f_in.addr], std::future::pending());
    let mut s_in = h2_client(f_in.addr).await;
    grpc_call(
        &mut s_in,
        &canary_addr.to_string(),
        "/pkg.Users/Get",
        "ann",
        "hunter2",
    )
    .await;
    counted(
        &f_in.metrics,
        "mimic_grpc_reflection_total{result=\"loaded\"} 1",
    )
    .await;
    assert_eq!(canary_conns.load(Ordering::SeqCst), 0);
    assert_eq!(app_in.reflection_conns.load(Ordering::SeqCst), 1);

    // 3. App answers `content-type: application/json` -> no reflection lookup.
    let d_json = Discovery::start(&DiscoveryConfig::default(), Some("pod-json".into())).unwrap();
    let f_json = fixture_discovery(Direction::Inbound, &d_json, move |_| Some(app_json.addr)).await;
    d_json.enable_reflection(vec![f_json.addr], std::future::pending());
    let mut s_json = h2_client(f_json.addr).await;
    let (_, ct) = grpc_call(&mut s_json, "svc:50051", "/pkg.Users/Get", "ann", "hunter2").await;
    assert_eq!(ct, "application/json");
    counted(
        &f_json.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"} 1",
    )
    .await;
    assert_eq!(app_json.reflection_conns.load(Ordering::SeqCst), 0);
    assert!(
        !f_json
            .metrics
            .encode()
            .contains("mimic_grpc_reflection_total")
    );

    // 4. Mode `none` starts no lookup; mode `mock` starts one.
    for (mode, expected_conns) in [(Mode::None, 0usize), (Mode::Mock, 1usize)] {
        let app_mode = start_app(ReflectBehavior::V1 { gate: None }).await;
        let d_mode =
            Discovery::start(&DiscoveryConfig::default(), Some("pod-mode".into())).unwrap();
        let listener = mimic_sidecar::listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut metrics = Metrics::new("sidecar", "test");
        let mode_state = ModeState::start(
            &ModeConfig {
                mode,
                ..ModeConfig::default()
            },
            &mut metrics,
        )
        .await;
        let tunnel_metrics = TunnelMetrics::register(&mut metrics);
        let proxy = ProxyMetrics::register(&mut metrics, 50);
        d_mode.register(&mut metrics);
        d_mode.enable_reflection(vec![addr], std::future::pending());
        let dst_addr = app_mode.addr;
        let original_dst: OriginalDst = Arc::new(move |_| Ok(dst_addr));
        let shared = Arc::new(
            Shared::new(vec![addr], tunnel_metrics, original_dst)
                .with_proxy_metrics(proxy)
                .with_discovery(d_mode.tap().gated(mode_state.recording())),
        );
        spawn_listener(listener, Direction::Inbound, shared);

        let mut s_mode = h2_client(addr).await;
        grpc_call(&mut s_mode, "svc:50051", "/pkg.Users/Get", "ann", "hunter2").await;
        if expected_conns == 1 {
            counted(&metrics, "mimic_grpc_reflection_total{result=\"loaded\"} 1").await;
            assert_eq!(app_mode.reflection_conns.load(Ordering::SeqCst), 1);
        } else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(app_mode.reflection_conns.load(Ordering::SeqCst), 0);
            assert!(!metrics.encode().contains("mimic_grpc_reflection_total"));
        }
    }
}
