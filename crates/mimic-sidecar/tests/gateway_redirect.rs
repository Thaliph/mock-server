//! GW-145 to GW-147: the `RequestRedirect` filter in the gateway role (spec §7.10 "Redirects",
//! §12.58).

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
use gateway_tls_rig::{H2, RawBackend, Rig, TIMEOUT, listener, rule, service};
use hyper::Request;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

const HOST: &str = "a.example.com";
const TO: &str = "https://a.example.com/a?b=c";

fn pod() -> SocketAddr {
    SocketAddr::from(([10, 244, 9, 1], 80))
}

/// A rule for the paths under `prefix` with `filters` and no backend.
fn answered(prefix: &str, filters: Value) -> Value {
    json!({
        "backends": [], "filters": filters,
        "matches": [{"path": {"type": "PathPrefix", "value": prefix}}],
    })
}

/// Both listeners redirect to `https`, but for the paths under `/app`.
async fn start() -> (Rig, RawBackend) {
    let raw = RawBackend::start(pod()).await;
    let redirect = json!({
        "redirect": {"scheme": "https", "status": 301},
        "responseHeaders": {
            "add": [{"name": "x-added", "value": "1"}],
            "set": [{"name": "location", "value": "https://other.test/"}],
        },
    });
    let rules = [answered("/", redirect), rule("/app", "shop/a")];
    let rig = Rig::start(
        &[HOST],
        (
            &[listener("tls", HOST, Some("web-tls"), &rules)],
            &[listener("plain", HOST, None, &rules)],
        ),
        json!({"shop/a": service(&[pod()], None, 0)}),
        BTreeMap::from([(pod(), raw.addr)]),
    )
    .await;
    (rig, raw)
}

/// The next answer head of `io`, whose body is empty: its lines, in lower case but for values.
async fn head<T: AsyncRead + Unpin>(io: &mut T) -> Vec<String> {
    let mut out = Vec::new();
    while !out.ends_with(b"\r\n\r\n") {
        let byte = tokio::time::timeout(TIMEOUT, io.read_u8())
            .await
            .expect("an answer in time")
            .expect("a whole head");
        out.push(byte);
    }
    let text = String::from_utf8(out).unwrap();
    text.trim_end().split("\r\n").map(String::from).collect()
}

fn fields<'a>(head: &'a [String], name: &str) -> Vec<&'a str> {
    head.iter()
        .skip(1)
        .filter_map(|l| l.split_once(": "))
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
        .collect()
}

async fn ask<T: AsyncRead + AsyncWrite + Unpin>(io: &mut T, request: &str) -> Vec<String> {
    io.write_all(request.as_bytes()).await.unwrap();
    head(io).await
}

fn assert_redirect(head: &[String]) {
    assert!(head[0].starts_with("HTTP/1.1 301"));
    assert_eq!(fields(head, "location"), [TO]);
    assert_eq!(fields(head, "content-length"), ["0"]);
    assert_eq!(fields(head, "x-added"), ["1"]);
    assert!(fields(head, "x-mimic-error").is_empty());
}

#[tokio::test]
async fn gw_145_every_protocol_gets_the_redirect_and_no_backend_is_called() {
    capture_logs();
    let (rig, raw) = start().await;

    let mut plain = TcpStream::connect(rig.http).await.unwrap();
    // The listener has another port than 443, but the scheme of the rule has its own.
    let mut tls = rig.connect(HOST, &["http/1.1"]).await;
    for method in ["GET", "HEAD"] {
        let request = format!("{method} /a?b=c HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
        assert_redirect(&ask(&mut plain, &request).await);
        assert_redirect(&ask(&mut tls, &request).await);
    }
    let odd = "GET /a?b=c HTTP/1.1\r\nHost: A.Example.COM:8080\r\n\r\n";
    assert_redirect(&ask(&mut plain, odd).await);

    let clear = H2::over(TcpStream::connect(rig.http).await.unwrap()).await;
    let secure = rig.h2(HOST).await;
    for (client, scheme) in [(&clear, "http"), (&secure, "https")] {
        let answer = client.get(&format!("{scheme}://{HOST}/a?b=c")).await;
        assert_eq!(answer.status, 301);
        assert_eq!(answer.headers.get_all("location").iter().count(), 1);
        assert_eq!(answer.header("location"), Some(TO));
        assert_eq!(answer.header("content-length"), Some("0"));
        assert_eq!(answer.header("x-mimic-error"), None);
        assert_eq!(answer.header("connection"), None);
        assert!(answer.body.is_empty());
    }
    assert_eq!(raw.connections.load(Ordering::SeqCst), 0);

    // The more specific rule has a backend.
    let answer = secure.get(&format!("https://{HOST}/app/x")).await;
    assert_eq!((answer.status, &answer.body[..]), (200, &b"/app/x"[..]));

    let two = format!("GET / HTTP/1.1\r\nHost: {HOST}\r\nHost: other.test\r\n\r\n");
    let refused = ask(&mut TcpStream::connect(rig.http).await.unwrap(), &two).await;
    assert!(refused[0].starts_with("HTTP/1.1 400"));
}

#[tokio::test]
async fn gw_145_the_view_decides_the_location() {
    capture_logs();
    let (rig, _raw) = start().await;
    let port = rig.http.port();
    let services = json!({"shop/a": service(&[pod()], None, 0)});
    let mut client = TcpStream::connect(rig.http).await.unwrap();
    for (redirect, target, expected) in [
        (
            json!({"status": 302}),
            "/old/x",
            format!("http://{HOST}:{port}/old/x"),
        ),
        (
            json!({"hostname": "b.example.com", "port": 80, "status": 307,
                   "path": {"type": "ReplacePrefixMatch", "value": "/new/"}}),
            "/old/x?q",
            "http://b.example.com/new/x?q".into(),
        ),
        (
            json!({"scheme": "https", "port": 8443, "status": 308,
                   "path": {"type": "ReplaceFullPath", "value": "/all"}}),
            "/old/x",
            format!("https://{HOST}:8443/all"),
        ),
    ] {
        let status = redirect["status"].to_string();
        let rules = [answered("/old", json!({"redirect": redirect}))];
        rig.publish(
            &[listener("tls", HOST, Some("web-tls"), &rules)],
            &[listener("plain", HOST, None, &rules)],
            &services,
        );
        let request = format!("GET {target} HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
        let mut last = Vec::new();
        for _ in 0..100 {
            last = ask(&mut client, &request).await;
            if fields(&last, "location") == [expected.as_str()] {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(fields(&last, "location"), [expected.as_str()]);
        assert!(last[0].starts_with(&format!("HTTP/1.1 {status}")));
        if status == "302" {
            // Without a scheme, the redirect keeps the one of the listener, and its port.
            let mut tls = rig.connect(HOST, &["http/1.1"]).await;
            let secure = format!("https://{HOST}:{}{target}", rig.https.port());
            assert_eq!(fields(&ask(&mut tls, &request).await, "location"), [secure]);
        }
    }
}

#[tokio::test]
async fn gw_146_connections_stay_aligned_and_a_redirect_needs_no_slot() {
    capture_logs();
    let (rig, raw) = start().await;

    let get = format!("GET /a?b=c HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    let mut client = TcpStream::connect(rig.http).await.unwrap();
    for _ in 0..20 {
        assert_redirect(&ask(&mut client, &get).await);
    }

    // The unread body holds a whole request: it is never read as one.
    let post = format!(
        "POST /a?b=c HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: 4000\r\n\r\n\
         GET /app/hidden HTTP/1.1\r\nHost: {HOST}\r\n\r\n"
    );
    let answer = ask(&mut client, &post).await;
    assert_redirect(&answer);
    assert_eq!(fields(&answer, "connection"), ["close"]);
    let mut rest = Vec::new();
    let _ = tokio::time::timeout(TIMEOUT, client.read_to_end(&mut rest))
        .await
        .expect("the connection closes");
    assert!(rest.is_empty());
    assert_eq!(raw.connections.load(Ordering::SeqCst), 0);

    let secure = rig.h2(HOST).await;
    let post = Request::post(format!("https://{HOST}/a?b=c"))
        .body(())
        .unwrap();
    let answer = secure.call(post, Some(&[b"some", b"body"]), None).await;
    assert_eq!(answer.expect("an answer").status, 301);
    assert_eq!(
        secure.get(&format!("https://{HOST}/app/y")).await.status,
        200
    );

    // Requests that the backend holds take the 512 slots of the routing reserve.
    let mut held = Vec::new();
    let mut clients = Vec::new();
    for _ in 0..64 {
        let client = rig.h2(HOST).await;
        for _ in 0..8 {
            let request = Request::get(format!("https://{HOST}/app/hold"))
                .body(())
                .unwrap();
            let mut send = client.send.clone().ready().await.unwrap();
            held.push(send.send_request(request, true).unwrap().0);
        }
        clients.push(client);
    }
    until("the slots are taken", || {
        metric(
            &rig.metrics.encode(),
            "mimic_mesh_endpoint_in_flight",
            &["backend=\"shop/a:80\""],
        ) >= 512.0
    })
    .await;
    let mut client = TcpStream::connect(rig.http).await.unwrap();
    assert_redirect(&ask(&mut client, &get).await);
}

#[tokio::test]
async fn gw_147_one_access_line_and_one_count_without_the_location() {
    let logs = capture_logs();
    let (rig, _raw) = start().await;
    let request = format!("GET /a?b=canary-query HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    let mut client = TcpStream::connect(rig.http).await.unwrap();
    ask(&mut client, &request).await;

    logs.settled().await;
    let lines: Vec<Value> = logs
        .access()
        .into_iter()
        .filter(|l| l["direction"] == "gateway")
        .collect();
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    assert_eq!(line["listener"], "plain");
    assert_eq!(line["route"], "shop/plain");
    assert_eq!(line["rule"], 0);
    assert_eq!(line["status"], 301);
    assert_eq!(line["authority"], HOST);
    for absent in ["backend", "upstream", "attempts", "reason"] {
        assert!(line[absent].is_null(), "{absent}");
    }

    let scrape = rig.metrics.encode();
    let labels = [
        "service=\"shop/web-gw\"",
        "route=\"shop/plain\"",
        "backend=\"redirect\"",
        "status_class=\"3xx\"",
        "reason=\"none\"",
    ];
    assert_eq!(metric(&scrape, "mimic_mesh_requests_total", &labels), 1.0);
    assert!(!scrape.contains("canary-query"));
    assert!(!lines[0].to_string().contains("canary-query"));
}

#[tokio::test]
async fn gw_147_a_flood_of_redirects_writes_ten_lines_each_second() {
    let logs = capture_logs();
    let (rig, _raw) = start().await;
    let get = format!("GET /a?b=c HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    let mut client = TcpStream::connect(rig.http).await.unwrap();
    let started = std::time::Instant::now();
    for _ in 0..200 {
        assert_redirect(&ask(&mut client, &get).await);
    }
    let windows = started.elapsed().as_secs() as usize + 1;
    // The redirects have their own window: the first refusal still writes its line.
    let none = "GET /a HTTP/1.1\r\nHost: other.test\r\n\r\n";
    let answer = ask(&mut client, none).await;
    assert_eq!(fields(&answer, "x-mimic-error"), ["no-route"]);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_redirect(&ask(&mut TcpStream::connect(rig.http).await.unwrap(), &get).await);
    let limited = logs.messages("refusal log limit reached").await;
    assert!(limited.iter().any(|l| l["reason"] == "redirect"));
    logs.settled().await;
    let lines = logs.access();
    let of = |status: u16| lines.iter().filter(|l| l["status"] == status).count();
    assert_eq!(of(404), 1);
    let lines = of(301);
    // The last redirect is in a window of its own.
    assert!((11..=10 * windows + 1).contains(&lines), "{lines} lines");
    let scrape = rig.metrics.encode();
    let labels = ["backend=\"redirect\""];
    assert_eq!(metric(&scrape, "mimic_mesh_requests_total", &labels), 201.0);
}

#[tokio::test]
async fn gw_145_a_location_over_16_kib_gets_414() {
    let _logs = capture_logs();
    let (rig, _raw) = start().await;
    let long = "a".repeat(17_000);
    let mut client = TcpStream::connect(rig.http).await.unwrap();
    let get = format!("GET /a?{long} HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    let answer = ask(&mut client, &get).await;
    assert!(answer[0].starts_with("HTTP/1.1 414"));
    assert_eq!(fields(&answer, "x-mimic-error"), ["invalid-request"]);
    assert!(fields(&answer, "location").is_empty());
    // The body is not read, so its connection ends.
    let post = format!("POST /a?{long} HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: 4\r\n\r\n");
    let answer = ask(&mut TcpStream::connect(rig.http).await.unwrap(), &post).await;
    assert!(answer[0].starts_with("HTTP/1.1 414"));
    let labels = [
        "service=\"shop/web-gw\"",
        "route=\"shop/plain\"",
        "backend=\"redirect\"",
        "status_class=\"4xx\"",
        "reason=\"invalid-request\"",
    ];
    let scrape = rig.metrics.encode();
    assert_eq!(metric(&scrape, "mimic_mesh_requests_total", &labels), 2.0);
    assert_eq!(fields(&answer, "connection"), ["close"]);
    let get = format!("GET /a?b=c HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    assert_redirect(&ask(&mut client, &get).await);
}
