//! MIS-04 and MIS-05 (I): the list of the calls that the recording does not have, from the mocked
//! request to the request of the sidecar to the controller (spec §7.2, §8 "Missing calls", #1027).

mod common;
#[path = "common/egress_api.rs"]
mod egress_api;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::mock_rig::{Options, Rig, rig_with, users_set};
use egress_api::{target, tls_config};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use mimic_core::Mode;
use mimic_core::mock::MissingCalls;
use mimic_sidecar::discovery::ShipConfig;
use mimic_sidecar::missing::MissingClient;
use mimic_sidecar::mode::Announced;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

const WAIT: Duration = Duration::from_secs(5);

struct Seen {
    line: String,
    authorization: String,
    list: MissingCalls,
}

struct Api {
    addr: SocketAddr,
    ca: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// Answers each request with the next status of `script`, then `200`. A `0` gets no answer.
async fn api(script: &[u16]) -> Api {
    let (config, ca) = tls_config();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let script: Arc<Mutex<VecDeque<u16>>> = Arc::new(Mutex::new(script.iter().copied().collect()));
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let seen_in = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, script, seen) = (acceptor.clone(), script.clone(), seen_in.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = service_fn(move |request: Request<Incoming>| {
                    let (script, seen) = (script.clone(), seen.clone());
                    async move {
                        let line = format!("{} {}", request.method(), request.uri().path());
                        let authorization = request.headers()["authorization"]
                            .to_str()
                            .unwrap()
                            .to_string();
                        let body = request.into_body().collect().await.unwrap().to_bytes();
                        seen.lock().unwrap().push(Seen {
                            line,
                            authorization,
                            list: MissingCalls::parse(&body, u64::MAX).expect("a valid list"),
                        });
                        let status = script.lock().unwrap().pop_front().unwrap_or(200);
                        if status == 0 {
                            std::future::pending::<()>().await;
                        }
                        Response::builder()
                            .status(status)
                            .body(Full::new(Bytes::from("{}")))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    Api { addr, ca, seen }
}

impl Api {
    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// `(template, count)` of the last list.
    fn last(&self) -> Vec<(String, u64)> {
        let seen = self.seen.lock().unwrap();
        let mut calls: Vec<_> = seen.last().map_or_else(Vec::new, |s| {
            s.list
                .calls
                .iter()
                .map(|c| (c.template.clone(), c.count))
                .collect()
        });
        calls.sort();
        calls
    }

    async fn reaches(&self, want: &[(&str, u64)]) {
        let want: Vec<_> = want.iter().map(|(t, n)| (t.to_string(), *n)).collect();
        let waited = tokio::time::timeout(WAIT, async {
            while self.count() == 0 || self.last() != want {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        assert!(waited.await.is_ok(), "the last list is {:?}", self.last());
    }
}

fn client(rig: &Rig, api: &Api, dir: &std::path::Path, interval: Duration) -> MissingClient {
    let config = ShipConfig {
        interval,
        timeout: WAIT,
        target: Some(target(api.addr, &api.ca, dir)),
    };
    MissingClient::new(config, rig.mock.clone())
        .unwrap()
        .expect("a controller")
}

/// The status of one `GET` through the sidecar.
async fn get(rig: &Rig, host: &str, path: &str) -> String {
    let mut stream = TcpStream::connect(rig.addr).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    String::from_utf8_lossy(&answer[9..12]).into_owned()
}

async fn announce(rig: &Rig, mode: Mode) {
    rig.mode
        .observe(Announced {
            mode: Ok(mode),
            factor: None,
            tcp: None,
            matching: None,
        })
        .await;
}

#[tokio::test]
async fn mis_04_a_call_with_no_recording_reaches_the_controller() {
    let rig = rig_with(users_set(0), 0, 64, None, Options::default()).await;
    let api = api(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut client = client(&rig, &api, dir.path(), Duration::from_millis(20));
    tokio::spawn(async move { client.run(std::future::pending()).await });

    // The list is empty at the entry into `mock`: it replaces the one of an older process.
    api.reaches(&[]).await;
    let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    assert_eq!(
        get(&rig, "users.test:8080", "/orders/41?token=CANARY-1").await,
        "599"
    );
    assert_eq!(get(&rig, "users.test:8080", "/orders/42").await, "599");
    assert_eq!(get(&rig, "Other.test", "/a").await, "599");
    api.reaches(&[("/a", 1), ("/orders/{orders_id}", 2)]).await;
    {
        let seen = api.seen.lock().unwrap();
        let last = seen.last().unwrap();
        assert_eq!(last.line, "POST /v1/workloads/pay/missing");
        assert_eq!(last.authorization, "Bearer token");
        assert!(!last.list.truncated);
        let call = |template: &str| {
            let mut calls = last.list.calls.iter();
            calls.find(|c| c.template == template).unwrap().clone()
        };
        let orders = call("/orders/{orders_id}");
        assert_eq!(orders.authority, "users.test:8080");
        assert_eq!((&*orders.method, &*orders.reason), ("GET", "endpoint"));
        assert!(orders.last_seen >= before.as_secs());
        // The key of a recording: the port is there.
        let other = call("/a");
        assert_eq!(other.authority, "other.test:80");
        assert_eq!(other.reason, "authority");
    }

    // An answer of the recording is not in the list, and a list that did not change is not sent.
    let sent = api.count();
    assert_eq!(get(&rig, "users.test:8080", "/users/1").await, "200");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(api.count(), sent);
}

#[tokio::test]
async fn mis_04_the_list_stays_after_mock_and_empties_at_the_next_entry() {
    let rig = rig_with(users_set(0), 0, 64, None, Options::default()).await;
    let api = api(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut client = client(&rig, &api, dir.path(), Duration::from_secs(3600));
    assert_eq!(get(&rig, "users.test:8080", "/orders/41").await, "599");
    announce(&rig, Mode::Discovery).await;
    client.flush(WAIT).await;
    api.reaches(&[("/orders/{orders_id}", 1)]).await;
    announce(&rig, Mode::Mock).await;
    client.flush(WAIT).await;
    api.reaches(&[]).await;
    assert_eq!(api.count(), 2);
}

#[tokio::test]
async fn mis_05_a_failure_is_tried_again_and_logged_once() {
    let rig = rig_with(users_set(0), 0, 64, None, Options::default()).await;
    let api = api(&[503, 401]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut client = client(&rig, &api, dir.path(), Duration::from_secs(3600));
    assert_eq!(get(&rig, "users.test:8080", "/orders/41").await, "599");
    for sent in [1, 2, 3, 3] {
        client.flush(WAIT).await;
        assert_eq!(api.count(), sent);
    }
    let lines = rig.logs.messages("missing calls not sent").await;
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["status"], 503);
}

#[tokio::test]
async fn mis_05_a_controller_without_the_route_gets_one_request_for_each_change() {
    let rig = rig_with(users_set(0), 0, 64, None, Options::default()).await;
    let api = api(&[404, 404]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut client = client(&rig, &api, dir.path(), Duration::from_secs(3600));
    assert_eq!(get(&rig, "users.test:8080", "/orders/41").await, "599");
    for sent in [1, 1] {
        client.flush(WAIT).await;
        assert_eq!(api.count(), sent);
    }
    assert_eq!(get(&rig, "users.test:8080", "/orders/42").await, "599");
    client.flush(WAIT).await;
    assert_eq!(api.count(), 2);
    assert!(rig.logs.messages("missing calls not sent").await.is_empty());
}

#[tokio::test]
async fn mis_05_the_list_does_not_hold_the_stop_of_the_process() {
    let rig = rig_with(users_set(0), 0, 64, None, Options::default()).await;
    let api = api(&[0]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut client = client(&rig, &api, dir.path(), Duration::from_secs(3600));
    client.drain(WAIT).await;
    assert_eq!(api.count(), 0);
    assert_eq!(get(&rig, "users.test:8080", "/orders/41").await, "599");
    let begun = std::time::Instant::now();
    client.drain(Duration::from_secs(60)).await;
    let waited = begun.elapsed();
    assert_eq!(api.count(), 1);
    assert!(waited < Duration::from_secs(4), "{waited:?}");
}
