//! GW-133 to GW-138: HTTP/2 over TLS on the `HTTPS` listeners of the gateway, the protocol of
//! each backend and the re-framing between HTTP/2 and HTTP/1.1 (spec §7.10, §12.58, #816).

mod common;
#[path = "common/gateway_tls_rig.rs"]
mod gateway_tls_rig;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use common::{capture_logs, h2_frames, until};
use gateway_tls_rig::{H2, H2Backend, RawBackend, Rig, TIMEOUT, listener, rule, service};
use hyper::{HeaderMap, Request};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const HOST: &str = "a.example.com";
const H2C: Option<&str> = Some("kubernetes.io/h2c");

fn pod(last: u8) -> SocketAddr {
    SocketAddr::from(([10, 244, 9, last], 80))
}

fn url(path: &str) -> String {
    format!("https://{HOST}{path}")
}

/// `HTTPS` and `HTTP` listeners for [`HOST`], both with `rules`.
fn listeners(rules: &[Value]) -> (Vec<Value>, Vec<Value>) {
    (
        vec![listener("tls", HOST, Some("web-tls"), rules)],
        vec![listener("plain", HOST, None, rules)],
    )
}

async fn start(
    rules: &[Value],
    services: Value,
    redirect: impl IntoIterator<Item = (SocketAddr, SocketAddr)>,
) -> Rig {
    let (tls, plain) = listeners(rules);
    let redirect = BTreeMap::from_iter(redirect);
    Rig::start(&[HOST], (&tls, &plain), services, redirect).await
}

/// A gateway whose only backend is one raw HTTP/1.1 pod.
async fn start_raw() -> (Rig, RawBackend) {
    let raw = RawBackend::start(pod(1)).await;
    let rig = start(
        &[rule("/", "shop/a")],
        json!({"shop/a": service(&[pod(1)], None, 0)}),
        [(pod(1), raw.addr)],
    )
    .await;
    (rig, raw)
}

/// Sends the bytes of one HTTP/1 request that asks for `connection: close`; the whole answer.
async fn http1<T: AsyncReadExt + AsyncWriteExt + Unpin>(mut io: T, request: &str) -> String {
    io.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(TIMEOUT, io.read_to_end(&mut out))
        .await
        .expect("the connection closes");
    String::from_utf8_lossy(&out).into_owned()
}

fn get_close() -> String {
    format!("GET /h1 HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n")
}

#[tokio::test]
async fn gw_133_alpn_selects_the_protocol_with_the_limits_of_http2() {
    let logs = capture_logs();
    let (rig, raw) = start_raw().await;

    // The gateway's order wins, whatever the client's.
    for alpn in [&["h2"][..], &["h2", "http/1.1"], &["http/1.1", "h2"]] {
        let tls = rig.connect(HOST, alpn).await;
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
        let answer = H2::over(tls).await.get(&url("/x")).await;
        assert_eq!((answer.status, &answer.body[..]), (200, &b"/x"[..]));
    }
    logs.settled().await;
    let line = logs
        .access()
        .into_iter()
        .find(|l| l["direction"] == "gateway")
        .expect("an access line");
    assert_eq!(line["tls"], true);
    assert_eq!(line["protocol"], "h2");
    assert_eq!(line["sni"], HOST);

    for alpn in [&["http/1.1"][..], &[]] {
        let tls = rig.connect(HOST, alpn).await;
        assert_ne!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
        let answer = http1(tls, &get_close()).await;
        assert!(answer.starts_with("HTTP/1.1 200"));
    }

    // The SETTINGS are those of an `HTTP` listener.
    let mut settings = Vec::new();
    let mut tls = rig.connect(HOST, &["h2"]).await;
    let mut tcp = TcpStream::connect(rig.http).await.unwrap();
    tls.write_all(&h2_frames::client_start()).await.unwrap();
    tcp.write_all(&h2_frames::client_start()).await.unwrap();
    for io in [
        &mut tls as &mut (dyn tokio::io::AsyncRead + Unpin + Send),
        &mut tcp,
    ] {
        let mut head = [0u8; 9];
        io.read_exact(&mut head).await.unwrap();
        assert_eq!(head[3], h2_frames::SETTINGS);
        let mut payload = vec![0u8; usize::from(head[2])];
        io.read_exact(&mut payload).await.unwrap();
        let frame = h2_frames::Frame {
            kind: head[3],
            flags: head[4],
            stream: 0,
            payload,
        };
        settings.push(frame.settings());
    }
    assert_eq!(settings[0], settings[1]);
    assert!(settings[0].contains(&(h2_frames::SETTINGS_MAX_CONCURRENT_STREAMS, 8)));
    // The default of RFC 9113 (65 535 bytes) needs no field.
    let window = settings[0]
        .iter()
        .find(|(id, _)| *id == h2_frames::SETTINGS_INITIAL_WINDOW_SIZE);
    assert!(window.is_none_or(|(_, size)| *size <= 65_536));

    // `h2` was negotiated: HTTP/1.1 bytes are not a request.
    let before = raw.requests().len();
    let tls = rig.connect(HOST, &["h2"]).await;
    let answer = http1(tls, &get_close()).await;
    assert!(!answer.contains("200"));
    assert_eq!(raw.requests().len(), before);
}

#[tokio::test]
async fn gw_133_the_shutdown_ends_the_open_request_with_goaway() {
    let _logs = capture_logs();
    let (rig, raw) = start_raw().await;
    let client = rig.h2(HOST).await;
    let mut send = client.send.clone().ready().await.unwrap();
    let request = Request::post(url("/late")).body(()).unwrap();
    let (response, mut body) = send.send_request(request, false).unwrap();
    until("the request is at the backend", || {
        raw.connections.load(Ordering::SeqCst) == 1
    })
    .await;
    rig.gateway.shutdown();
    tokio::time::sleep(Duration::from_millis(100)).await;
    body.send_data(Bytes::from_static(b"end"), true).unwrap();
    let response = tokio::time::timeout(TIMEOUT, response).await.unwrap();
    assert_eq!(response.expect("the open request ends").status(), 200);
    drop((send, body));
    // GOAWAY, then the end of the connection.
    let ended = tokio::time::timeout(TIMEOUT, client.connection).await;
    assert!(ended.expect("the connection ends").is_ok());
}

#[tokio::test]
async fn gw_134_an_http2_request_arrives_as_one_valid_http1_request() {
    let _logs = capture_logs();
    let (rig, raw) = start_raw().await;
    let client = rig.h2(HOST).await;

    let request = Request::get(url("/a?b=c"))
        .header("cookie", "a=1")
        .header("cookie", "b=2")
        .header("te", "trailers")
        .header("x-kept", "yes")
        .body(())
        .unwrap();
    let answer = client.call(request, None, None).await.unwrap();
    assert_eq!(answer.status, 200);
    let seen = raw.last();
    assert_eq!(seen.line(), "GET /a?b=c HTTP/1.1");
    assert_eq!(seen.fields("host"), [HOST]);
    assert_eq!(seen.fields("cookie"), ["a=1; b=2"]);
    assert_eq!(seen.fields("x-kept"), ["yes"]);
    assert!(seen.fields("te").is_empty());
    assert!(seen.fields("transfer-encoding").is_empty());
    assert!(seen.fields("content-length").is_empty());
    assert!(!seen.head.contains("\r\n:"));

    // The body keeps its length, or gets chunks: also for the methods that rarely have one.
    let sized = Request::post(url("/sized"))
        .header("content-length", "6")
        .body(())
        .unwrap();
    client
        .call(sized, Some(&[b"one", b"two"]), None)
        .await
        .unwrap();
    let seen = raw.last();
    assert_eq!(seen.fields("content-length"), ["6"]);
    assert!(seen.fields("transfer-encoding").is_empty());
    assert_eq!(seen.body, b"onetwo");
    for method in ["POST", "GET", "DELETE"] {
        let request = Request::builder()
            .method(method)
            .uri(url("/unsized"))
            .body(())
            .unwrap();
        client
            .call(request, Some(&[b"one", b"two"]), None)
            .await
            .unwrap();
        let seen = raw.last();
        assert!(seen.line().starts_with(method));
        assert_eq!(seen.fields("transfer-encoding"), ["chunked"], "{method}");
        assert!(seen.fields("content-length").is_empty(), "{method}");
        assert_eq!(seen.body, b"onetwo", "{method}");
    }

    // The trailers of the client end the chunked body: the next request stays aligned.
    let mut trailers = HeaderMap::new();
    trailers.insert("x-sum", "1".parse().unwrap());
    let request = Request::post(url("/trailers")).body(()).unwrap();
    client
        .call(request, Some(&[b"one", b"two"]), Some(trailers))
        .await
        .unwrap();
    assert_eq!(raw.last().line(), "POST /trailers HTTP/1.1");
    assert_eq!(raw.last().body, b"onetwo");

    let options = Request::options(url("/o")).body(()).unwrap();
    client.call(options, None, None).await.unwrap();
    assert_eq!(raw.last().line(), "OPTIONS /o HTTP/1.1");
}

#[tokio::test]
async fn gw_134_an_http1_response_arrives_as_http2() {
    let _logs = capture_logs();
    let (rig, raw) = start_raw().await;
    let client = rig.h2(HOST).await;

    let answer = client.get(&url("/chunked")).await;
    assert_eq!((answer.status, &answer.body[..]), (200, &b"onetwo"[..]));
    for name in ["transfer-encoding", "connection", "keep-alive", "x-hop"] {
        assert_eq!(answer.header(name), None, "{name}");
    }
    let head = Request::head(url("/head")).body(()).unwrap();
    let answer = client.call(head, None, None).await.unwrap();
    assert_eq!(answer.header("content-length"), Some("5"));
    assert!(answer.body.is_empty());
    for (path, status) in [("/204", 204), ("/304", 304)] {
        let answer = client.get(&url(path)).await;
        assert_eq!(answer.status, status);
        assert!(answer.body.is_empty());
    }
    // The connection to the backend stays aligned.
    let answer = client.get(&url("/after")).await;
    assert_eq!(&answer.body[..], b"/after");
    assert_eq!(raw.connections.load(Ordering::SeqCst), 1);

    let paths: Vec<String> = (0..8).map(|i| url(&format!("/many/{i}"))).collect();
    let answers = futures::future::join_all(paths.iter().map(|p| client.get(p))).await;
    for (i, answer) in answers.iter().enumerate() {
        assert_eq!(answer.body, format!("/many/{i}"));
    }
}

/// `/grpc` goes to an `h2c` port, `/plain` to an HTTP/2 backend without `appProtocol`, `/raw`
/// to an HTTP/1.1 one.
struct Mixed {
    rig: Rig,
    grpc: H2Backend,
    plain: H2Backend,
    raw: RawBackend,
}

fn mixed_services(raw_protocol: Option<&str>) -> Value {
    json!({
        "shop/grpc": service(&[pod(1)], H2C, 0),
        "shop/plain": service(&[pod(2)], None, 0),
        "shop/raw": service(&[pod(3)], raw_protocol, 0),
    })
}

fn mixed_rules() -> Vec<Value> {
    let mut mirrored = rule("/mirrored", "shop/raw");
    mirrored["filters"] = json!({"mirrors": [
        {"denominator": 100, "numerator": 100, "port": 80, "service": "shop/grpc"}
    ]});
    vec![
        mirrored,
        rule("/grpc", "shop/grpc"),
        rule("/plain", "shop/plain"),
        rule("/raw", "shop/raw"),
    ]
}

async fn start_mixed() -> Mixed {
    let (grpc, plain) = (H2Backend::start().await, H2Backend::start().await);
    let raw = RawBackend::start(pod(3)).await;
    let rig = start(
        &mixed_rules(),
        mixed_services(None),
        [
            (pod(1), grpc.addr),
            (pod(2), plain.addr),
            (pod(3), raw.addr),
        ],
    )
    .await;
    Mixed {
        rig,
        grpc,
        plain,
        raw,
    }
}

#[tokio::test]
async fn gw_135_grpc_over_tls_stays_on_http2_with_its_trailers() {
    let _logs = capture_logs();
    let m = start_mixed().await;
    let client = m.rig.h2(HOST).await;
    for (path, backend) in [("/grpc/S/M", &m.grpc), ("/plain/S/M", &m.plain)] {
        let request = Request::post(url(path))
            .header("content-type", "application/grpc+proto")
            .header("te", "trailers")
            .body(())
            .unwrap();
        let answer = client
            .call(request, Some(&[b"\0\0\0\0\x02hi"]), None)
            .await
            .unwrap();
        assert_eq!(answer.status, 200);
        let trailers = answer.trailers.expect("trailers");
        assert_eq!(trailers["grpc-status"], "0");
        let (head, body) = backend.requests().pop().expect("a call");
        assert_eq!(head.version, hyper::Version::HTTP_2);
        assert_eq!(head.uri.authority().unwrap().as_str(), HOST);
        assert_eq!(head.headers["te"], "trailers");
        assert_eq!(&body[..], b"\0\0\0\0\x02hi");
    }
}

#[tokio::test]
async fn gw_135_an_http1_client_reaches_an_h2c_backend() {
    let _logs = capture_logs();
    let m = start_mixed().await;
    let request = format!(
        "POST /grpc/x?q=1 HTTP/1.1\r\nHost: {HOST}\r\nConnection: close, x-hop\r\nx-hop: 1\r\n\
         Transfer-Encoding: chunked\r\n\r\n3\r\none\r\n3\r\ntwo\r\n0\r\n\r\n"
    );
    let plain = TcpStream::connect(m.rig.http).await.unwrap();
    let tls = m.rig.connect(HOST, &["http/1.1"]).await;
    let answers = [http1(plain, &request).await, http1(tls, &request).await];
    for answer in &answers {
        assert!(answer.starts_with("HTTP/1.1 200"));
        assert!(answer.contains("onetwo"));
    }
    let seen = m.grpc.requests();
    assert_eq!(seen.len(), 2);
    for (head, body) in &seen {
        assert_eq!(head.uri.authority().unwrap().as_str(), HOST);
        assert_eq!(head.uri.scheme_str(), Some("http"));
        assert_eq!(head.uri.path_and_query().unwrap().as_str(), "/grpc/x?q=1");
        for name in ["host", "transfer-encoding", "connection", "x-hop"] {
            assert!(!head.headers.contains_key(name), "{name}");
        }
        assert_eq!(&body[..], b"onetwo");
    }
}

#[tokio::test]
async fn gw_135_each_backend_has_its_own_protocol_and_the_view_changes_it() {
    let _logs = capture_logs();
    let m = start_mixed().await;
    let client = m.rig.h2(HOST).await;

    // The primary is HTTP/1.1, the mirror is `h2c`.
    let request = Request::post(url("/mirrored")).body(()).unwrap();
    let answer = client.call(request, Some(&[b"body"]), None).await.unwrap();
    assert_eq!(answer.status, 200);
    assert_eq!(m.raw.last().body, b"body");
    until("the copy arrives", || !m.grpc.requests().is_empty()).await;
    let (copy, body) = m.grpc.requests().pop().unwrap();
    assert_eq!(copy.uri.path(), "/mirrored");
    assert_eq!(&body[..], b"body");

    // HTTP/2 with prior knowledge on the `HTTP` listener keeps HTTP/2 (as from #457).
    let tcp = TcpStream::connect(m.rig.http).await.unwrap();
    let cleartext = H2::over(tcp).await;
    let answer = cleartext.get(&format!("http://{HOST}/plain")).await;
    assert_eq!(answer.status, 200);
    assert_eq!(m.plain.requests().len(), 1);

    // A new view gives the port `h2c`: the raw HTTP/1.1 pod now gets the HTTP/2 preface.
    assert_eq!(client.get(&url("/raw")).await.status, 200);
    let before = m.raw.requests().len();
    let (tls, plain) = listeners(&mixed_rules());
    m.rig.publish(&tls, &plain, &mixed_services(H2C));
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let request = Request::get(url("/raw")).body(()).unwrap();
        let _ = client.call(request, None, None).await;
        let now = m.raw.requests();
        if now[before..].iter().any(|r| r.line() == "PRI * HTTP/2.0") {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "still HTTP/1.1");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn gw_136_a_body_that_contradicts_its_length_never_desynchronises_a_backend() {
    let _logs = capture_logs();
    let (rig, raw) = start_raw().await;
    let client = rig.h2(HOST).await;
    let post = |path: &str| {
        Request::post(url(path))
            .header("content-length", "10")
            .body(())
            .unwrap()
    };

    // END_STREAM on the head: nothing reaches a backend.
    match client.call(post("/none"), None, None).await {
        Ok(answer) => assert_eq!(answer.status, 400),
        Err(e) => assert!(e.is_reset() || e.is_remote()),
    }
    assert_eq!(raw.connections.load(Ordering::SeqCst), 0);

    let bodies: [&[&[u8]]; 3] = [&[b"12345678901234567890"], &[b"12345"], &[]];
    for body in bodies {
        let client = rig.h2(HOST).await;
        if let Ok(answer) = client.call(post("/lies"), Some(body), None).await {
            assert_ne!(answer.status, 200);
        }
        let answer = rig.h2(HOST).await.get(&url("/valid")).await;
        assert_eq!(&answer.body[..], b"/valid");
    }
    // The connection of each cut request closed: no later request shared it.
    let seen = raw.requests();
    for cut in seen.iter().filter(|r| r.line().contains("/lies")) {
        assert!(!cut.complete);
        let shared = seen.iter().rfind(|r| r.conn == cut.conn).unwrap();
        assert!(shared.line().contains("/lies"));
    }

    // A whole HTTP/1.1 request inside a body is only a body.
    let inner = format!("GET /inner HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    let chunk_end = format!("0\r\n\r\n{inner}");
    for hidden in [&inner, &chunk_end] {
        let request = Request::post(url("/outer")).body(()).unwrap();
        let answer = client
            .call(request, Some(&[hidden.as_bytes()]), None)
            .await
            .unwrap();
        assert_eq!(&answer.body[..], b"/outer");
        assert_eq!(raw.last().body, hidden.as_bytes());
        assert_eq!(client.get(&url("/next")).await.body, "/next");
    }
    assert!(!raw.requests().iter().any(|r| r.line().contains("/inner")));
}

#[tokio::test]
async fn gw_136_the_edge_checks_apply_to_http2_over_tls() {
    let _logs = capture_logs();
    let (rig, raw) = start_raw().await;
    let client = rig.h2(HOST).await;
    for path in ["/a/../b", "/a/%2e%2E/b", "/a%5cb"] {
        let answer = client.get(&url(path)).await;
        assert_eq!(answer.status, 400, "{path}");
        assert_eq!(answer.header("x-mimic-error"), Some("invalid-request"));
        assert_eq!(answer.header("connection"), None);
    }
    let request = Request::get(url("/"))
        .header("host", "b.example.com")
        .body(())
        .unwrap();
    let answer = client.call(request, None, None).await.unwrap();
    assert_eq!(answer.status, 400);
    assert_eq!(raw.connections.load(Ordering::SeqCst), 0);
    assert_eq!(client.get(&url("/ok")).await.status, 200);
}

#[tokio::test]
async fn gw_137_a_misdirected_stream_leaves_its_connection_open() {
    let _logs = capture_logs();
    let raw = RawBackend::start(pod(1)).await;
    let other = RawBackend::start(pod(2)).await;
    let tls = [
        listener("own", HOST, Some("web-tls"), &[rule("/", "shop/a")]),
        listener(
            "wild",
            "*.example.com",
            Some("web-tls"),
            &[rule("/", "shop/b")],
        ),
    ];
    let services = json!({
        "shop/a": service(&[pod(1)], None, 0),
        "shop/b": service(&[pod(2)], None, 0),
    });
    let redirect = BTreeMap::from([(pod(1), raw.addr), (pod(2), other.addr)]);
    let rig = Rig::start(&[HOST, "*.example.com"], (&tls, &[]), services, redirect).await;
    let client = rig.h2(HOST).await;
    let answer = client.get("https://b.example.com/").await;
    assert_eq!(answer.status, 421);
    assert_eq!(answer.header("x-mimic-error"), Some("misdirected"));
    assert_eq!(answer.header("connection"), None);
    assert!(answer.body.is_empty());
    assert_eq!(other.connections.load(Ordering::SeqCst), 0);
    assert_eq!(client.get(&url("/mine")).await.body, "/mine");
}

#[tokio::test]
async fn gw_137_a_switching_backend_is_an_invalid_response() {
    let _logs = capture_logs();
    let (rig, raw) = start_raw().await;
    let client = rig.h2(HOST).await;
    let answer = client.get(&url("/switch")).await;
    assert_eq!(answer.status, 502);
    assert_eq!(answer.header("x-mimic-error"), Some("invalid-response"));
    assert_eq!(client.get(&url("/next")).await.body, "/next");
    let conns: Vec<usize> = raw.requests().iter().map(|r| r.conn).collect();
    assert_eq!(conns, [0, 1]);
}

#[tokio::test]
async fn gw_138_the_mesh_client_applies_between_the_protocols() {
    let _logs = capture_logs();
    let raw = RawBackend::start(pod(1)).await;
    let dead = common::closed_port().await;
    let mut modified = rule("/modified", "shop/a");
    modified["filters"] = json!({"requestHeaders": {"set": [{"name": "cookie", "value": "c=3"}]}});
    let rig = start(
        &[modified, rule("/flaky", "shop/flaky"), rule("/", "shop/a")],
        json!({
            "shop/a": service(&[pod(1)], None, 2),
            "shop/flaky": service(&[pod(1), pod(2)], None, 2),
        }),
        [(pod(1), raw.addr), (pod(2), dead)],
    )
    .await;
    let client = rig.h2(HOST).await;

    // A pod that refuses connections is tried, then the other one answers.
    for _ in 0..10 {
        assert_eq!(client.get(&url("/flaky")).await.status, 200);
    }

    // The buffered body goes again, whole, after a trusted refusal.
    let request = Request::post(url("/refuse-once"))
        .header("content-length", "4")
        .body(())
        .unwrap();
    let answer = client.call(request, Some(&[b"body"]), None).await.unwrap();
    assert_eq!(answer.status, 200);
    let sent: Vec<_> = raw
        .requests()
        .into_iter()
        .filter(|r| r.line().contains("/refuse-once"))
        .collect();
    assert_eq!(sent.len(), 2);
    assert!(sent.iter().all(|r| r.complete && r.body == b"body"));

    // The modifiers of the route come before the re-framing.
    let request = Request::get(url("/modified"))
        .header("cookie", "a=1")
        .header("cookie", "b=2")
        .body(())
        .unwrap();
    client.call(request, None, None).await.unwrap();
    assert_eq!(raw.last().fields("cookie"), ["c=3"]);
    assert_eq!(raw.last().fields("host"), [HOST]);
}

#[tokio::test]
async fn gw_138_a_reset_of_the_client_closes_the_backend_connection() {
    let _logs = capture_logs();
    let (rig, raw) = start_raw().await;
    let client = rig.h2(HOST).await;
    let mut send = client.send.clone().ready().await.unwrap();
    let request = Request::post(url("/hold")).body(()).unwrap();
    let (response, mut body) = send.send_request(request, false).unwrap();
    body.send_data(Bytes::from_static(b"part"), false).unwrap();
    until("the request is at the backend", || {
        raw.connections.load(Ordering::SeqCst) == 1
    })
    .await;
    body.send_reset(h2::Reason::CANCEL);
    drop(response);
    until("the backend connection closes", || {
        raw.closed.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(client.get(&url("/next")).await.body, "/next");
    assert_eq!(raw.connections.load(Ordering::SeqCst), 2);
}
