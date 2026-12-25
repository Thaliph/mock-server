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
use gateway_tls_rig::{H2Backend, RawBackend, Rig, TIMEOUT, listener, rule, service};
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
    let rules = [rule("/", "shop/a")];
    let pods: Vec<_> = (1..).map(pod).take(backends.len()).collect();
    let redirect = BTreeMap::from_iter(pods.iter().copied().zip(backends.iter().copied()));
    Rig::start(
        &[HOST],
        (
            &[listener("tls", HOST, Some("web-tls"), &rules)],
            &[listener("plain", HOST, None, &rules)],
        ),
        json!({"shop/a": service(&pods, app_protocol, 0)}),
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

#[tokio::test]
async fn gw_138_a_flood_of_resets_closes_the_client_connection() {
    let _logs = capture_logs();
    let raw = RawBackend::start(pod(1)).await;
    let rig = start(None, &[raw.addr]).await;
    let client = rig.h2(HOST).await;
    let mut resets = 0;
    while resets < 400 && !client.connection.is_finished() {
        let Ok(mut send) = client.send.clone().ready().await else {
            break;
        };
        let before = raw.connections.load(Ordering::SeqCst);
        let request = Request::post(url("/hold")).body(()).unwrap();
        let Ok((response, mut body)) = send.send_request(request, false) else {
            break;
        };
        let dispatched = async {
            while raw.connections.load(Ordering::SeqCst) == before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        // A connection that the gateway closed dispatches nothing.
        let _ = tokio::time::timeout(Duration::from_millis(500), dispatched).await;
        body.send_reset(h2::Reason::CANCEL);
        drop(response);
        resets += 1;
    }
    // The budget is 100, and 10 more each second.
    assert!((100..400).contains(&resets), "{resets} resets");
    until("the client connection closes", || {
        client.connection.is_finished()
    })
    .await;
    // Another connection has its own budget, and whole answers use none of it.
    let client = rig.h2(HOST).await;
    for _ in 0..150 {
        assert_eq!(client.get(&url("/next")).await.status, 200);
    }
}

#[tokio::test]
async fn gw_138_grpc_answers_use_no_reset_budget() {
    let _logs = capture_logs();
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
