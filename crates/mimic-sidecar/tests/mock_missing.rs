//! MIS-04 and MIS-05 (I): the list of the calls that the recording does not have, from the mocked
//! request to the request of the sidecar to the controller (spec §7.2, §8 "Missing calls", #1027).

mod common;
#[path = "common/egress_api.rs"]
mod egress_api;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::mock_rig::{AUTHORITY, Options, Rig, TlsSetup, rig_with, users_set};
use common::tls_rig;
use egress_api::{target, tls_config};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::Mode;
use mimic_core::mock::MissingCalls;
use mimic_runtime::testing::Process;
use mimic_sidecar::discovery::ShipConfig;
use mimic_sidecar::missing::MissingClient;
use mimic_sidecar::mode::Announced;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const BIN: &str = env!("CARGO_BIN_EXE_mimic-sidecar");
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
                        // The other requests of the sidecar process.
                        if !line.ends_with("/missing") {
                            return Response::builder()
                                .status(503)
                                .body(Full::new(Bytes::new()));
                        }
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
    /// The authorities of the last list.
    fn authorities(&self) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        let last = seen.last().expect("a list");
        last.list
            .calls
            .iter()
            .map(|c| c.authority.clone())
            .collect()
    }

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
            match_headers: None,
            discovery_until: None,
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

#[tokio::test]
async fn mis_04_a_secret_in_the_host_is_found_before_the_case_is_lost() {
    let rig = rig_with(users_set(0), 0, 64, None, Options::default()).await;
    let api = api(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut client = client(&rig, &api, dir.path(), Duration::from_secs(3600));
    // An access key: the detector needs its upper case.
    let key = format!("AKIA{}", "Q7".repeat(8));
    assert_eq!(get(&rig, &format!("{key}.test"), "/a").await, "599");
    assert_eq!(get(&rig, &key, "/b").await, "599");
    client.flush(WAIT).await;
    let lower = key.to_ascii_lowercase();
    let held = api.authorities();
    assert_eq!(held.len(), 2);
    assert!(
        held.iter().any(|a| a == "<redacted>:80")
            && !held.iter().any(|a| *a == format!("{lower}:80")),
        "the key is in the list"
    );
}

#[tokio::test]
async fn mis_04_a_call_without_a_host_has_the_name_of_its_tls_connection() {
    let (ca, root) = tls_rig::ca_state();
    let options = Options {
        tls: Some(TlsSetup {
            exclude: "",
            ca: Some(ca),
        }),
        ..Options::default()
    };
    let rig = rig_with(users_set(0), 0, 64, None, options).await;
    let api = api(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut client = client(&rig, &api, dir.path(), Duration::from_secs(3600));
    let mut roots = RootCertStore::empty();
    roots.add(root).unwrap();
    let config = ClientConfig::builder_with_provider(tls_rig::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = TcpStream::connect(rig.addr).await.unwrap();
    let mut tls = TlsConnector::from(Arc::new(config))
        .connect("api.test".try_into().unwrap(), tcp)
        .await
        .unwrap();
    tls.write_all(b"GET /a HTTP/1.0\r\n\r\n").await.unwrap();
    let mut answer = Vec::new();
    let _ = tls.read_to_end(&mut answer).await;
    assert_eq!(&answer[9..12], b"599");
    client.flush(WAIT).await;
    assert_eq!(api.authorities(), [format!("api.test:{}", rig.dst.port())]);
}

#[tokio::test]
async fn mis_04_a_grpc_method_keeps_its_name() {
    const METHOD: &str = "/shop.orders.v1.OrderService/Get";
    let rig = rig_with(users_set(0), 0, 64, None, Options::default()).await;
    let api = api(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut client = client(&rig, &api, dir.path(), Duration::from_secs(3600));
    let tcp = TcpStream::connect(rig.addr).await.unwrap();
    let (mut send, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tcp))
            .await
            .unwrap();
    tokio::spawn(connection);
    for media in ["application/grpc+proto", "application/json"] {
        let request = Request::post(format!("http://{AUTHORITY}{METHOD}"))
            .header("content-type", media)
            .body(Full::new(Bytes::from_static(&[0; 5])))
            .unwrap();
        assert_eq!(send.send_request(request).await.unwrap().status(), 599);
    }
    client.flush(WAIT).await;
    api.reaches(&[(METHOD, 1), ("/{param1}/Get", 1)]).await;
}

#[tokio::test]
async fn mis_04_a_request_in_flight_at_the_switch_adds_to_the_list() {
    let rig = rig_with(users_set(0), 0, 64, None, Options::default()).await;
    let api = api(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut client = client(&rig, &api, dir.path(), Duration::from_secs(3600));
    assert_eq!(get(&rig, "users.test:8080", "/orders/41").await, "599");
    let mut late = TcpStream::connect(rig.addr).await.unwrap();
    late.write_all(
        b"POST /late HTTP/1.1\r\nhost: users.test:8080\r\nconnection: close\r\ncontent-length: 2\r\nexpect: 100-continue\r\n\r\n",
    )
    .await
    .unwrap();
    // The interim answer says that the mock reads the body: the request is in flight.
    let mut interim = [0; 25];
    late.read_exact(&mut interim).await.unwrap();
    assert!(interim.starts_with(b"HTTP/1.1 100"));
    announce(&rig, Mode::Discovery).await;
    late.write_all(b"{}").await.unwrap();
    let mut answer = Vec::new();
    late.read_to_end(&mut answer).await.unwrap();
    assert_eq!(&answer[9..12], b"599");
    client.flush(WAIT).await;
    api.reaches(&[("/late", 1), ("/orders/{orders_id}", 1)])
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mis_05_the_process_starts_the_client() {
    let _logs = common::capture_logs();
    let api = api(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "token").unwrap();
    let url = format!("https://{}", api.addr);
    let _process = Process::spawn(
        BIN,
        &[
            ("MIMIC_MODE", "mock"),
            ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
            ("MIMIC_INBOUND_ADDRS", "127.0.0.1:0"),
            ("MIMIC_OUTBOUND_ADDRS", "127.0.0.1:0"),
            ("MIMIC_CONTROLLER_URL", &url),
            ("MIMIC_CONTROLLER_CA", &api.ca),
            ("MIMIC_TLS_TOKEN_FILE", token.to_str().unwrap()),
            ("MIMIC_WORKLOAD", "pay"),
            ("MIMIC_DISCOVERY_PUSH_INTERVAL", "1s"),
        ],
    );
    // The first list is empty: it replaces the one of an older process.
    api.reaches(&[]).await;
    let seen = api.seen.lock().unwrap();
    assert_eq!(seen[0].line, "POST /v1/workloads/pay/missing");
}
