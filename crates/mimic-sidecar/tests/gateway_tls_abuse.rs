//! GW-136 and GW-138: what an anonymous client of an `HTTPS` listener can do to the backends with
//! broken bodies, trailers, resets and a gRPC `content-type` (spec §7.10, §12.58, #816).

mod common;
#[path = "common/gateway_tls_rig.rs"]
mod gateway_tls_rig;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::{capture_logs, metric, until};
use gateway_tls_rig::{H2, H2Backend, RawBackend, Rig, TIMEOUT, listener, rule, service};
use hyper::{HeaderMap, Request};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const HOST: &str = "a.example.com";
const H2C: Option<&str> = Some("kubernetes.io/h2c");

fn pod(last: u8) -> SocketAddr {
    SocketAddr::from(([10, 244, 9, last], 80))
}

fn url(path: &str) -> String {
    format!("https://{HOST}{path}")
}

/// A gateway with one backend, whose pods are `backends`.
async fn start(app_protocol: Option<&str>, backends: &[SocketAddr]) -> Rig {
    start_with(app_protocol, 0, backends).await
}

async fn start_with(app_protocol: Option<&str>, retries: u32, backends: &[SocketAddr]) -> Rig {
    let rules = [rule("/", "shop/a")];
    let pods: Vec<_> = (1..).map(pod).take(backends.len()).collect();
    let redirect = BTreeMap::from_iter(pods.iter().copied().zip(backends.iter().copied()));
    Rig::start(
        &[HOST],
        (
            &[listener("tls", HOST, Some("web-tls"), &rules)],
            &[listener("plain", HOST, None, &rules)],
        ),
        json!({"shop/a": service(&pods, app_protocol, retries)}),
        redirect,
    )
    .await
}

fn ejections(rig: &Rig) -> f64 {
    let text = rig.metrics.encode();
    metric(&text, "mimic_mesh_ejections_total", &[])
}

/// Sends a chunked `POST` on the `HTTP` listener, its body as written; the first bytes answered.
async fn post_http1(rig: &Rig, body: &str) -> String {
    let mut tcp = TcpStream::connect(rig.http).await.unwrap();
    let request =
        format!("POST /x HTTP/1.1\r\nHost: {HOST}\r\nTransfer-Encoding: chunked\r\n\r\n{body}");
    tcp.write_all(request.as_bytes()).await.unwrap();
    let mut answer = vec![0; 512];
    let n = tokio::time::timeout(TIMEOUT, tcp.read(&mut answer))
        .await
        .expect("an answer in time")
        .unwrap_or(0);
    String::from_utf8_lossy(&answer[..n]).into_owned()
}

#[tokio::test]
async fn gw_138_a_broken_body_of_the_client_ejects_no_pod() {
    let _logs = capture_logs();
    let (one, two) = (H2Backend::start().await, H2Backend::start().await);
    let rig = start(H2C, &[one.addr, two.addr]).await;
    for _ in 0..20 {
        post_http1(&rig, "zz\r\n").await;
    }
    assert_eq!(ejections(&rig), 0.0);
    let answer = post_http1(&rig, "3\r\none\r\n0\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 200"));
}

#[tokio::test]
async fn gw_138_an_http1_pod_gets_nothing_of_a_grpc_request_and_is_not_ejected() {
    let _logs = capture_logs();
    let (one, two) = (
        RawBackend::start(pod(1)).await,
        RawBackend::start(pod(2)).await,
    );
    let rig = start(None, &[one.addr, two.addr]).await;
    let client = rig.h2(HOST).await;
    let inner = b"\r\n\r\nGET /inner HTTP/1.1\r\nHost: internal\r\n\r\n";
    for _ in 0..20 {
        let request = Request::post(url("/x"))
            .header("content-type", "application/grpc")
            .body(())
            .unwrap();
        let answer = client.call(request, Some(&[inner]), None).await.unwrap();
        assert_eq!(answer.status, 502);
        assert_eq!(answer.header("x-mimic-error"), Some("invalid-response"));
    }
    let seen = [one.requests(), two.requests()].concat();
    assert!(!seen.iter().any(|r| r.line().contains("/inner")));
    assert_eq!(ejections(&rig), 0.0);
    for _ in 0..4 {
        assert_eq!(client.get(&url("/next")).await.status, 200);
    }
}

/// Repeats `abuse` on one client connection, at most 400 times: the number of requests until the
/// gateway closes the connection.
async fn until_closed(client: &H2, abuse: impl AsyncFn(&H2) -> Result<(), h2::Error>) -> usize {
    let mut requests = 0;
    while requests < 400 && !client.connection.is_finished() {
        let done = tokio::time::timeout(TIMEOUT, abuse(client)).await;
        if done.expect("an end in time").is_err() && client.send.clone().ready().await.is_err() {
            break;
        }
        requests += 1;
    }
    requests
}

/// The budget is 100, and 10 more each second.
fn assert_budget(requests: usize) {
    assert!((100..400).contains(&requests), "{requests} requests");
}

/// Resets each request once its pod has it. `whole`: the request has no body to wait for.
async fn flood_of_resets(whole: bool) {
    let raw = RawBackend::start(pod(1)).await;
    let rig = start(None, &[raw.addr]).await;
    let client = rig.h2(HOST).await;
    let resets = until_closed(&client, async |client: &H2| {
        let mut send = client.send.clone().ready().await?;
        let before = raw.connections.load(Ordering::SeqCst);
        let request = match whole {
            true => Request::get(url("/hold")),
            false => Request::post(url("/hold")),
        };
        let (response, mut body) = send.send_request(request.body(()).unwrap(), whole)?;
        let dispatched = async {
            while raw.connections.load(Ordering::SeqCst) == before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        // A connection that the gateway closed dispatches nothing.
        let _ = tokio::time::timeout(Duration::from_millis(500), dispatched).await;
        body.send_reset(h2::Reason::CANCEL);
        drop(response);
        Ok(())
    })
    .await;
    assert_budget(resets);
    until("the client connection closes", || {
        client.connection.is_finished()
    })
    .await;
    // Another connection has its own budget.
    let client = rig.h2(HOST).await;
    assert_eq!(client.get(&url("/next")).await.status, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gw_138_a_flood_of_resets_closes_the_client_connection() {
    let _logs = capture_logs();
    flood_of_resets(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gw_138_a_flood_of_resets_of_whole_requests_closes_the_client_connection() {
    let _logs = capture_logs();
    flood_of_resets(true).await;
}

#[tokio::test]
async fn gw_138_a_pod_that_refuses_connections_uses_no_reset_budget() {
    let _logs = capture_logs();
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    let rig = start(None, &[addr]).await;
    let client = rig.h2(HOST).await;
    for _ in 0..150 {
        let request = Request::post(url("/x")).body(()).unwrap();
        let answer = client.call(request, Some(&[b"body"]), None).await;
        assert_eq!(answer.unwrap().status, 503);
    }
    assert!(!client.connection.is_finished());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gw_138_answers_before_the_end_of_the_body_use_the_budget() {
    let _logs = capture_logs();
    let (addr, _) = recording("HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n").await;
    let rig = start(None, &[addr]).await;
    let client = rig.h2(HOST).await;
    let answers = until_closed(&client, async |client: &H2| {
        let mut send = client.send.clone().ready().await?;
        let request = Request::post(url("/x")).body(()).unwrap();
        let (response, mut body) = send.send_request(request, false)?;
        assert_eq!(response.await?.status(), 401);
        body.send_reset(h2::Reason::CANCEL);
        Ok(())
    })
    .await;
    assert_budget(answers);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn gw_138_bodies_that_break_their_length_use_the_budget() {
    let _logs = capture_logs();
    let raw = RawBackend::start(pod(1)).await;
    let rig = start(None, &[raw.addr]).await;
    let client = rig.h2(HOST).await;
    let broken = until_closed(&client, async |client: &H2| {
        let request = Request::post(url("/x"))
            .header("content-length", "10")
            .body(())
            .unwrap();
        client.call(request, Some(&[b"12345"]), None).await?;
        Ok(())
    })
    .await;
    assert_budget(broken);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gw_138_a_pod_without_http2_is_not_dialled_for_each_grpc_request() {
    let _logs = capture_logs();
    let raw = RawBackend::start(pod(1)).await;
    let rig = start(None, &[raw.addr]).await;
    let client = rig.h2(HOST).await;
    let started = std::time::Instant::now();
    for _ in 0..200 {
        let request = Request::post(url("/x"))
            .header("content-type", "application/grpc")
            .body(())
            .unwrap();
        let answer = client.call(request, None, None).await.unwrap();
        assert_eq!(answer.status, 502);
    }
    // One connection each second.
    let most = started.elapsed().as_secs() as usize + 1;
    assert!(raw.connections.load(Ordering::SeqCst) <= most);
}

#[tokio::test]
async fn gw_138_an_h2c_pod_without_http2_is_a_failed_connect() {
    let _logs = capture_logs();
    let raw = RawBackend::start(pod(1)).await;
    let grpc = H2Backend::start().await;
    let rig = start_with(H2C, 2, &[raw.addr, grpc.addr]).await;
    let client = rig.h2(HOST).await;
    for _ in 0..10 {
        assert_eq!(client.get(&url("/x")).await.status, 200);
    }
}

#[tokio::test]
async fn gw_138_whole_answers_use_no_reset_budget() {
    let _logs = capture_logs();
    let raw = RawBackend::start(pod(1)).await;
    let rig = start(None, &[raw.addr]).await;
    let client = rig.h2(HOST).await;
    for path in ["/next", "/trailers", "/204"] {
        for _ in 0..150 {
            assert!(client.get(&url(path)).await.status < 300);
        }
    }
    for length in [None, Some("4")] {
        for _ in 0..150 {
            let mut request = Request::post(url("/post"));
            if let Some(length) = length {
                request = request.header("content-length", length);
            }
            let request = request.body(()).unwrap();
            let answer = client.call(request, Some(&[b"body"]), None).await;
            assert_eq!(answer.unwrap().status, 200);
        }
    }
    let trailers = client.get(&url("/trailers")).await.trailers.unwrap();
    assert_eq!(trailers.len(), 1);
    assert_eq!(trailers["x-sum"], "1");

    let grpc = H2Backend::start().await;
    let rig = start(H2C, &[grpc.addr]).await;
    let client = rig.h2(HOST).await;
    for _ in 0..150 {
        let request = Request::post(url("/S/M"))
            .header("content-type", "application/grpc")
            .body(())
            .unwrap();
        let answer = client.call(request, Some(&[b"hi"]), None).await.unwrap();
        assert!(answer.trailers.is_some());
    }
}

#[tokio::test]
async fn gw_136_the_trailers_carry_no_field_of_a_connection_and_no_signal() {
    let _logs = capture_logs();
    let h2c = H2Backend::start().await;
    let rig = start(H2C, &[h2c.addr]).await;
    for trailer in ["connection: x", "te: gzip", "x-ok: 1"] {
        let answer = post_http1(&rig, &format!("3\r\none\r\n0\r\n{trailer}\r\n\r\n")).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{trailer}");
    }

    let (addr, seen) = recording("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
    let rig = start(None, &[addr]).await;
    let client = rig.h2(HOST).await;
    let mut trailers = HeaderMap::new();
    trailers.insert("x-mimic-error", "overloaded".parse().unwrap());
    trailers.insert("x-checksum", "abc".parse().unwrap());
    let request = Request::post(url("/x"))
        .header("trailer", "x-mimic-error, x-checksum")
        .body(())
        .unwrap();
    let answer = client.call(request, Some(&[b"one"]), Some(trailers)).await;
    assert_eq!(answer.unwrap().status, 200);
    let whole = || String::from_utf8_lossy(&seen.lock().unwrap()).into_owned();
    until("the trailers arrive", || {
        whole().contains("x-checksum: abc")
    })
    .await;
    assert!(!whole().contains("x-mimic-error: overloaded"));
}

#[tokio::test]
async fn gw_136_a_body_reaches_a_pod_that_answers_http10() {
    let _logs = capture_logs();
    let (addr, seen) =
        recording("HTTP/1.0 200 OK\r\nconnection: keep-alive\r\ncontent-length: 2\r\n\r\nok").await;
    let rig = start(None, &[addr]).await;
    let client = rig.h2(HOST).await;
    assert_eq!(client.get(&url("/one")).await.body, "ok");
    let request = Request::post(url("/two")).body(()).unwrap();
    let answer = client.call(request, Some(&[b"payload"]), None).await;
    assert_eq!(answer.unwrap().body, "ok");
    until("the body arrives", || {
        String::from_utf8_lossy(&seen.lock().unwrap()).contains("payload")
    })
    .await;
}

#[tokio::test]
async fn gw_136_a_mirror_that_answers_http10_gets_each_body() {
    let _logs = capture_logs();
    let raw = RawBackend::start(pod(1)).await;
    let (copies, seen) =
        recording("HTTP/1.0 200 OK\r\nconnection: keep-alive\r\ncontent-length: 0\r\n\r\n").await;
    let mut mirrored = rule("/", "shop/a");
    mirrored["filters"] = json!({"mirrors": [
        {"denominator": 1, "numerator": 1, "port": 80, "service": "shop/copy"}
    ]});
    let rig = Rig::start(
        &[HOST],
        (&[listener("tls", HOST, Some("web-tls"), &[mirrored])], &[]),
        json!({
            "shop/a": service(&[pod(1)], None, 0),
            "shop/copy": service(&[pod(2)], None, 0),
        }),
        BTreeMap::from([(pod(1), raw.addr), (pod(2), copies)]),
    )
    .await;
    let client = rig.h2(HOST).await;
    for n in 1..=4 {
        let body = format!("copy-{n}");
        let request = Request::post(url("/x")).body(()).unwrap();
        let answer = client.call(request, Some(&[body.as_bytes()]), None).await;
        assert_eq!(answer.unwrap().status, 200);
        until("the body of the copy arrives", || {
            String::from_utf8_lossy(&seen.lock().unwrap()).contains(&body)
        })
        .await;
    }
}

/// A backend that answers each head with `answer` and keeps every byte it reads.
async fn recording(
    answer: &'static str,
) -> (SocketAddr, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let kept = kept.clone();
            tokio::spawn(async move {
                let mut chunk = [0; 4096];
                while let Ok(n @ 1..) = tcp.read(&mut chunk).await {
                    kept.lock().unwrap().extend_from_slice(&chunk[..n]);
                    let head = chunk[..n]
                        .windows(9)
                        .any(|w| w == b" HTTP/1.1" || w == b" HTTP/1.0");
                    if head && tcp.write_all(answer.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (addr, seen)
}
