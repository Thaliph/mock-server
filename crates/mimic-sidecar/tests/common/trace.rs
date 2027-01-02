//! The trace fields of an application (spec §4.2, §12.62 TRC): what a client sends, a pod that
//! keeps the fields that it receives, and the client for HTTP/1, HTTP/2 and gRPC.
#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{HeaderMap, Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// The trace id of [`REQUEST`]. No log line of mimic holds it.
pub const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// The trace fields of a request, in the order sent. `tracestate` and `baggage` have two field
/// lines, and the values hold characters that a proxy could rewrite.
pub const REQUEST: [(&str, &str); 14] = [
    (
        "traceparent",
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
    ),
    ("tracestate", "rojo=00f067aa0ba902b7,congo=t61rcWkgMzE"),
    (
        "baggage",
        "userId=Am%C3%A9lie,serverNode=DF%2028;ttl=30;private",
    ),
    (
        "tracestate",
        "ab12cd34-5678@dt=fw4;0;1a2b3c4d;5;1;0;0;0;abcd;2h01",
    ),
    ("baggage", "isProduction=false , empty="),
    ("b3", "80f198ee56343ba864fe8b2a57d3eff7-e457b5a2e4d86bd1-1"),
    ("x-b3-traceid", "80f198ee56343ba864fe8b2a57d3eff7"),
    ("x-b3-spanid", "e457b5a2e4d86bd1"),
    ("x-b3-parentspanid", "05e3ac9a4f6e3b90"),
    ("x-b3-sampled", "1"),
    ("x-b3-flags", "1"),
    (
        "x-dynatrace",
        "FW4;1234567890;12;-1234567890;42;0;98765432;1;abcd;2h01;3h1a2b;4h2a",
    ),
    ("uber-trace-id", "4bf92f3577b34da6:a3ce929d0e0e4736:0:1"),
    ("x-request-id", "Req-0001"),
];

/// The trace fields that a [`TracePod`] writes in each `200` answer.
pub const RESPONSE: [(&str, &str); 3] = [
    (
        "traceresponse",
        "00-4bf92f3577b34da6a3ce929d0e0e4736-b7ad6b7169203331-01",
    ),
    ("server-timing", "dtRpid;desc=\"-1234567\""),
    ("server-timing", "dtSInfo;desc=\"0\""),
];

/// A gRPC frame that holds one message: field 1, the number 7.
pub const GRPC_MESSAGE: &[u8] = &[0, 0, 0, 0, 2, 8, 7];

/// The values of each trace field, in their order.
pub type Fields = BTreeMap<String, Vec<String>>;

pub fn fields(list: &[(&str, &str)]) -> Fields {
    let mut out = Fields::new();
    for (name, value) in list {
        out.entry((*name).to_string())
            .or_default()
            .push((*value).to_string());
    }
    out
}

/// The trace fields of `headers`: these of [`REQUEST`] and [`RESPONSE`].
pub fn trace_fields(headers: &HeaderMap) -> Fields {
    let mut out = Fields::new();
    for (name, value) in headers {
        if REQUEST
            .iter()
            .chain(&RESPONSE)
            .any(|(known, _)| name == known)
        {
            let value = value.to_str().expect("an ASCII value").to_string();
            out.entry(name.to_string()).or_default().push(value);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proto {
    Http1,
    Http2,
    Grpc,
}

impl Proto {
    pub const ALL: [Proto; 3] = [Proto::Http1, Proto::Http2, Proto::Grpc];

    pub fn h2(self) -> bool {
        self != Proto::Http1
    }
}

/// A pod that keeps the head of each request. It answers `200` with [`RESPONSE`], and with
/// `grpc-status: 0` in the trailers of a gRPC answer.
pub struct TracePod {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<HeaderMap>>>,
}

/// The next requests of a group of pods to refuse. The value is the endpoint that the refusal
/// names, by pod address: the caller trusts a refusal only from the pod that it called.
#[derive(Clone, Default)]
pub struct Refusals(Arc<Mutex<VecDeque<BTreeMap<SocketAddr, SocketAddr>>>>);

impl Refusals {
    /// Refuses one more request; `endpoints` maps a pod to the address that its caller knows.
    pub fn refuse_next(&self, endpoints: &BTreeMap<SocketAddr, SocketAddr>) {
        self.0.lock().unwrap().push_back(endpoints.clone());
    }
}

impl TracePod {
    pub async fn start(proto: Proto) -> TracePod {
        TracePod::start_with(proto, Refusals::default(), None).await
    }

    pub async fn start_with(
        proto: Proto,
        refusals: Refusals,
        tls: Option<TlsAcceptor>,
    ) -> TracePod {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<HeaderMap>>> = Arc::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    return;
                };
                let (log, refusals, tls) = (log.clone(), refusals.clone(), tls.clone());
                tokio::spawn(async move {
                    match tls {
                        None => serve(tcp, proto, addr, log, refusals).await,
                        Some(tls) => {
                            if let Ok(stream) = tls.accept(tcp).await {
                                serve(stream, proto, addr, log, refusals).await;
                            }
                        }
                    }
                });
            }
        });
        TracePod { addr, seen }
    }

    /// The heads received, in their order.
    pub fn seen(&self) -> Vec<HeaderMap> {
        self.seen.lock().unwrap().clone()
    }
}

async fn serve<S>(
    stream: S,
    proto: Proto,
    addr: SocketAddr,
    log: Arc<Mutex<Vec<HeaderMap>>>,
    refusals: Refusals,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |req: Request<Incoming>| {
        let (log, refusals) = (log.clone(), refusals.clone());
        async move {
            let (head, body) = req.into_parts();
            let _ = body.collect().await;
            log.lock().unwrap().push(head.headers);
            let refused = refusals.0.lock().unwrap().pop_front();
            Ok::<_, Infallible>(answer(proto, refused.map(|by_pod| by_pod[&addr])))
        }
    });
    let io = TokioIo::new(stream);
    if proto.h2() {
        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(io, service)
            .await;
    } else {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(io, service)
            .await;
    }
}

fn answer(proto: Proto, refused: Option<SocketAddr>) -> Response<BoxBody<Bytes, Infallible>> {
    if let Some(endpoint) = refused {
        return Response::builder()
            .status(503)
            .header("x-mimic-error", "overloaded")
            .header("x-mimic-endpoint", endpoint.to_string())
            .body(Full::default().boxed())
            .unwrap();
    }
    let mut response = Response::builder();
    for (name, value) in RESPONSE {
        response = response.header(name, value);
    }
    if proto != Proto::Grpc {
        let body = Full::new(Bytes::from_static(b"ok")).boxed();
        return response.body(body).unwrap();
    }
    let mut trailers = HeaderMap::new();
    trailers.insert("grpc-status", "0".parse().unwrap());
    response
        .header("content-type", "application/grpc")
        .body(
            Full::new(Bytes::from_static(GRPC_MESSAGE))
                .with_trailers(std::future::ready(Some(Ok(trailers))))
                .boxed(),
        )
        .unwrap()
}

/// An answer as the client got it.
#[derive(Debug)]
pub struct Got {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub trailers: HeaderMap,
}

/// Sends one request with `trace` on `stream` (a new connection), and reads the answer. The
/// HTTP/1 names are in title case, as many clients write them. A gRPC call is a `POST`.
pub async fn call<S>(
    stream: S,
    proto: Proto,
    (host, path): (&str, &str),
    trace: &[(&str, &str)],
) -> Got
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let mut request = Request::builder().header("x-debug", "1");
    for (name, value) in trace {
        request = request.header(*name, *value);
    }
    request = match proto {
        Proto::Http1 => request.uri(path).header("host", host),
        Proto::Http2 => request.uri(format!("http://{host}{path}")),
        Proto::Grpc => request
            .method("POST")
            .uri(format!("http://{host}{path}"))
            .header("content-type", "application/grpc")
            .header("te", "trailers"),
    };
    let body = match proto {
        Proto::Grpc => Bytes::from_static(GRPC_MESSAGE),
        _ => Bytes::new(),
    };
    let request = request.body(Full::new(body)).unwrap();
    let exchange = async {
        // The sender lives until the body is read: without it the connection can end first.
        let (head, body) = if proto.h2() {
            let (mut sender, connection) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
                    .await
                    .unwrap();
            tokio::spawn(connection);
            let (head, body) = sender.send_request(request).await.unwrap().into_parts();
            (head, body.collect().await.unwrap())
        } else {
            let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
                .title_case_headers(true)
                .handshake(io)
                .await
                .unwrap();
            tokio::spawn(connection);
            let (head, body) = sender.send_request(request).await.unwrap().into_parts();
            (head, body.collect().await.unwrap())
        };
        Got {
            status: head.status.as_u16(),
            headers: head.headers,
            trailers: body.trailers().cloned().unwrap_or_default(),
            body: body.to_bytes(),
        }
    };
    tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .expect("an answer in time")
}

/// The answer of a [`TracePod`] reached the client with its trace fields.
pub fn assert_answered(got: &Got, proto: Proto, what: &str) {
    assert_eq!(got.status, 200, "{what}: the status");
    assert_eq!(
        trace_fields(&got.headers),
        fields(&RESPONSE),
        "{what}: the trace fields of the answer"
    );
    if proto == Proto::Grpc {
        assert_eq!(got.trailers["grpc-status"], "0", "{what}: the trailers");
    }
}
