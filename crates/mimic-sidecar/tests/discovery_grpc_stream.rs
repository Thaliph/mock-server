//! GRP-42 (#464): a server-streaming gRPC call through the sidecar is relayed unchanged and
//! recorded as a sequence of redacted messages with bucketed delays, against a real `h2c`
//! gRPC server. Client and bidirectional streams stay recorded by their first message.

mod common;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use common::{capture_logs, counted, fixture_discovery};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::client::conn::http2::SendRequest;
use hyper::service::service_fn;
use hyper::{HeaderMap, Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::grpc::frame::encode_frame;
use mimic_core::grpc::wire::{Field, Message, Value};
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig};
use mimic_sidecar::listener::Direction;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};

const TIMEOUT: Duration = Duration::from_secs(10);
const GAP: Duration = Duration::from_millis(100);

fn framed(fields: Vec<Field>) -> Vec<u8> {
    let payload = Message { fields }.encode().expect("encodes");
    encode_frame(false, &payload).expect("frames")
}

fn message(n: u64) -> Vec<u8> {
    framed(vec![
        Field {
            number: 1,
            value: Value::Varint(n),
        },
        Field {
            number: 2,
            value: Value::Str(format!("ghp_CANARYPREFIXabcdefghijklmnopqrstuvwxyz{n}")),
        },
    ])
}

/// A response body fed by a task: frames as the server decides to send them.
struct Paced(mpsc::Receiver<Frame<Bytes>>);

impl Body for Paced {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0.poll_recv(cx).map(|f| f.map(Ok))
    }
}

/// A gRPC server: every call is answered with `count` messages `GAP` apart, then the trailers
/// `grpc-status: 0`, `x-trace-bin` and `x-request-id`; the messages are the same whatever the
/// request holds, and `size` bytes of padding go into each when it is not 0.
async fn server(count: u64, size: usize) -> SocketAddr {
    server_as(count, size, "application/grpc", None).await
}

/// As [`server`], with the `content-type` the server answers with. With `received`, a message
/// follows the one before it only after the client got that one (one permit), then `GAP`: a relay
/// that holds a message back never ends the call, however slow the machine is.
async fn server_as(
    count: u64,
    size: usize,
    content_type: &'static str,
    received: Option<Arc<Semaphore>>,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (s, _) = listener.accept().await.unwrap();
            let received = received.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| {
                    let received = received.clone();
                    async move {
                        let _ = req.into_body().collect().await;
                        let (tx, rx) = mpsc::channel(8);
                        tokio::spawn(async move {
                            for n in 1..=count {
                                let mut data = message(n);
                                if size > 0 {
                                    data = framed(vec![Field {
                                        number: 1,
                                        value: Value::Bytes(vec![0xff; size]),
                                    }]);
                                }
                                if tx.send(Frame::data(Bytes::from(data))).await.is_err() {
                                    return;
                                }
                                if n < count {
                                    if let Some(received) = &received {
                                        received.acquire().await.unwrap().forget();
                                    }
                                    tokio::time::sleep(GAP).await;
                                }
                            }
                            let mut trailers = HeaderMap::new();
                            trailers.insert("grpc-status", "0".parse().unwrap());
                            trailers.insert("x-trace-bin", "Q0FOQVJZVFJBQ0U".parse().unwrap());
                            trailers.insert("x-request-id", "r-1".parse().unwrap());
                            let _ = tx.send(Frame::trailers(trailers)).await;
                        });
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(200)
                                .header("content-type", content_type)
                                .body(Paced(rx))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .auto_date_header(false)
                    .serve_connection(TokioIo::new(s), service)
                    .await;
            });
        }
    });
    addr
}

async fn client(proxy: SocketAddr) -> SendRequest<Full<Bytes>> {
    let tcp = TcpStream::connect(proxy).await.unwrap();
    let (sender, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(conn);
    sender
}

/// One call; the number of chunks of the response, the body and the trailers. Each chunk adds a
/// permit to `received`.
async fn call(
    sender: &mut SendRequest<Full<Bytes>>,
    body: Vec<u8>,
    received: Option<&Semaphore>,
) -> (usize, Vec<u8>, HeaderMap) {
    let req = Request::post("http://svc.ns:50051/pkg.Users/Watch")
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(Full::new(Bytes::from(body)))
        .unwrap();
    let response = tokio::time::timeout(TIMEOUT, sender.send_request(req))
        .await
        .expect("answered")
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let (mut chunks, mut all, mut trailers) = (0, Vec::new(), HeaderMap::new());
    while let Some(frame) = tokio::time::timeout(TIMEOUT, body.frame())
        .await
        .expect("a frame")
    {
        let frame = frame.unwrap();
        match frame.into_data() {
            Ok(data) => {
                chunks += 1;
                all.extend_from_slice(&data);
                if let Some(received) = received {
                    received.add_permits(1);
                }
            }
            Err(frame) => {
                if let Ok(t) = frame.into_trailers() {
                    trailers = t;
                }
            }
        }
    }
    (chunks, all, trailers)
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

fn sum(text: &str, labels: &[&str]) -> u64 {
    text.lines()
        .filter(|l| {
            l.starts_with("mimic_discovery_bodies_total") && labels.iter().all(|x| l.contains(x))
        })
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .map(|v| v as u64)
        .sum()
}

async fn recorded(
    app: SocketAddr,
    requests: Vec<Vec<u8>>,
) -> (Vec<serde_json::Value>, Discovery, String) {
    let discovery = Discovery::start(&DiscoveryConfig::default(), Some("pod-a".into())).unwrap();
    let f = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app)).await;
    let mut sender = client(f.addr).await;
    let total = requests.len();
    for request in requests {
        call(&mut sender, request, None).await;
    }
    counted(
        &f.metrics,
        &format!(
            "mimic_discovery_exchanges_total{{direction=\"inbound\",result=\"recorded\"}} {total}"
        ),
    )
    .await;
    let json = discovery.report().to_json().unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let samples = find_samples(&value).into_iter().cloned().collect();
    (samples, discovery, f.metrics.encode())
}

#[tokio::test]
async fn grp_42_a_server_stream_is_relayed_unchanged_and_recorded_as_steps() {
    let logs = capture_logs();
    let received = Arc::new(Semaphore::new(0));
    let app = server_as(5, 0, "application/grpc", Some(received.clone())).await;
    let discovery = Discovery::start(&DiscoveryConfig::default(), Some("pod-a".into())).unwrap();
    let f = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app)).await;
    let mut sender = client(f.addr).await;
    // Each message reaches the client before the server sends the next one.
    let (chunks, body, trailers) = call(&mut sender, message(0), Some(&received)).await;
    // What the server sent, in order, with its trailers.
    let want: Vec<u8> = (1..=5).flat_map(message).collect();
    assert_eq!(body, want);
    assert_eq!(trailers.get("grpc-status").unwrap(), "0");
    assert_eq!(trailers.get("x-trace-bin").unwrap(), "Q0FOQVJZVFJBQ0U");
    assert_eq!(chunks, 5);
    counted(
        &f.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"} 1",
    )
    .await;

    let report = discovery.report();
    assert_eq!(report.version(), 3);
    let json = report.to_json().unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let samples = find_samples(&value);
    assert_eq!(samples.len(), 1);
    let response = &samples[0]["response"];
    assert_eq!(response["body"]["value"]["1"], 1);
    assert_eq!(response["body"]["value"]["2"], "mimic-token");
    let stream = response["stream"].as_array().expect("a stream");
    assert_eq!(stream.len(), 4);
    let mut total = 0;
    for (i, step) in stream.iter().enumerate() {
        assert_eq!(step["message"]["1"], i as u64 + 2);
        assert_eq!(step["message"]["2"], "mimic-token");
        // A bucket bound, never the exact time.
        let delay = step["delay_ms"].as_u64().unwrap();
        assert_eq!(delay, mimic_core::grpc::record::bucketed(delay));
        total += delay;
    }
    // The pace of the stream: 4 gaps of at least 100 ms, with room for a busy machine.
    assert!((400..=2000).contains(&total), "{total}");
    assert_eq!(
        response["trailers"][0],
        serde_json::json!(["grpc-status", "0"])
    );
    assert_eq!(
        response["trailers"][1],
        serde_json::json!(["x-trace-bin", "mimic-secret"])
    );
    assert!(!json.contains("CANARYPREFIX") && !json.contains("Q0FOQVJZ"));
    logs.settled().await;
    assert!(!logs.text().contains("CANARYPREFIX"));
    assert_eq!(
        sum(
            &f.metrics.encode(),
            &["part=\"response\"", "result=\"parsed\""]
        ),
        1
    );
}

#[tokio::test]
async fn grp_42_client_and_bidirectional_streams_are_recorded_by_their_first_message() {
    let _logs = capture_logs();
    let app = server(2, 0).await;
    // Three request messages (client streaming), two (bidirectional): one response each.
    let three: Vec<u8> = (1..=3).flat_map(message).collect();
    let two: Vec<u8> = (1..=2).flat_map(message).collect();
    let (samples, _, _) = recorded(app, vec![three, two]).await;
    assert!(!samples.is_empty());
    for sample in &samples {
        assert_eq!(sample["response"]["body"]["value"]["1"], 1);
        assert!(sample["response"].get("stream").is_none());
    }
}

#[tokio::test]
async fn grp_42_a_stream_over_256_kib_is_relayed_whole_and_recorded_without_messages() {
    let _logs = capture_logs();
    // 5 messages of 60 000 bytes: 300 000 bytes.
    let app = server(5, 60_000).await;
    let discovery = Discovery::start(&DiscoveryConfig::default(), Some("pod-a".into())).unwrap();
    let f = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app)).await;
    let mut sender = client(f.addr).await;
    let (_, body, trailers) = call(&mut sender, message(0), None).await;
    assert_eq!(body.len(), 5 * 60_009);
    assert_eq!(trailers.get("grpc-status").unwrap(), "0");
    counted(
        &f.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"} 1",
    )
    .await;
    let json = discovery.report().to_json().unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let samples = find_samples(&value);
    assert!(samples[0]["response"].get("stream").is_none());
    assert!(samples[0]["response"]["body"].is_null());
    assert_eq!(
        sum(
            &f.metrics.encode(),
            &["part=\"response\"", "result=\"too_large\""]
        ),
        1
    );
}

#[tokio::test]
async fn grp_70_a_mixed_case_content_type_is_a_grpc_stream_too() {
    let _logs = capture_logs();
    let received = Arc::new(Semaphore::new(0));
    let app = server_as(5, 0, "Application/GRPC", Some(received.clone())).await;
    let discovery = Discovery::start(&DiscoveryConfig::default(), Some("pod-a".into())).unwrap();
    let f = fixture_discovery(Direction::Inbound, &discovery, move |_| Some(app)).await;
    let mut sender = client(f.addr).await;
    let (_, body, _) = call(&mut sender, message(0), Some(&received)).await;
    assert_eq!(body, (1..=5).flat_map(message).collect::<Vec<u8>>());
    counted(
        &f.metrics,
        "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"recorded\"} 1",
    )
    .await;
    let json = discovery.report().to_json().unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let samples = find_samples(&value);
    assert_eq!(samples.len(), 1);
    let stream = samples[0]["response"]["stream"]
        .as_array()
        .expect("a stream");
    assert_eq!(stream.len(), 4);
    // The marks hold the pace of the stream: 4 gaps of at least 100 ms.
    let total: u64 = stream.iter().map(|s| s["delay_ms"].as_u64().unwrap()).sum();
    assert!((400..=2000).contains(&total), "{total}");
}
