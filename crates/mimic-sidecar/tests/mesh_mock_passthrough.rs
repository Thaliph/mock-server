//! MSH-89, MSH-91 to MSH-94 and the HTTP and L4 cases of FLT-33 (spec §12.46, #549): a
//! cleartext, opaque or passed-through TLS passthrough connection accepted in mode `mock` is
//! mesh-routed as in `discovery`, and a connection that does not match passthrough never reaches
//! a pod. The mode is flipped the way
//! a pull does.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::faults::{absent, delay, lower, no_series, status};
use common::mesh_pods::{
    EchoPod, H1Client, Pod, RawPod, Svc, echoed, mesh_state, meshed, view_services, view_text,
};
use common::mock_rig::{Options, Rig, TlsSetup, rig_with};
use common::tls_rig::ca_state;
use common::{capture_logs, metric, until};
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::Mode;
use mimic_core::discovery::egress::EgressSet;
use mimic_core::discovery::report::Report;
use mimic_core::mock::TcpPolicy;
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig};
use mimic_sidecar::mesh::MeshState;
use mimic_sidecar::mode::Announced;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const AUTHORITY: &str = "users.test:8080";
const REQUEST: &[u8] = b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\n\r\n";
const TIMEOUT: Duration = Duration::from_secs(10);

/// An empty egress snapshot: a mocked request gets `599`.
fn empty() -> EgressSet {
    EgressSet::project(&Report::new(None))
}

async fn switch(rig: &Rig, mode: Mode) {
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

/// The sidecar of §12.46, started in `mode` with `MIMIC_MOCK_PASSTHROUGH=users.test`, holding
/// `state`: the original destination of each connection is `dst`, unless `configure` says else.
async fn sidecar(
    state: &MeshState,
    dst: SocketAddr,
    mode: Mode,
    configure: impl FnOnce(&mut Options),
) -> Rig {
    let mut options = Options {
        mode: Some(mode),
        dst: Some(dst),
        mesh: Some(state.clone()),
        passthrough: "users.test",
        ..Options::default()
    };
    configure(&mut options);
    rig_with(empty(), 100, 1024, None, options).await
}

/// A sidecar holding `services`, whose connections go to `cluster`, started in `mode`.
async fn listener(services: &[Svc], cluster: SocketAddr, mode: Mode) -> Rig {
    let state = mesh_state(services, |_| {});
    sidecar(&state, cluster, mode, |_| {}).await
}

/// Neither mocked nor missed by the mock.
fn unmocked(head: &str) -> bool {
    let head = lower(head);
    !head.contains("x-mimic-match") && !head.contains("x-mimic-miss")
}

fn addrs(pods: &[Pod]) -> Vec<SocketAddr> {
    pods.iter().map(|p| p.addr).collect()
}

type H2 = hyper::client::conn::http2::SendRequest<Full<Bytes>>;

async fn h2c(addr: SocketAddr) -> H2 {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (sender, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tcp))
            .await
            .unwrap();
    tokio::spawn(conn);
    sender
}

/// A client of one connection, HTTP/1 keep-alive or `h2c`.
enum Client {
    H1(H1Client),
    H2(H2),
}

impl Client {
    async fn connect(addr: SocketAddr, h2: bool) -> Client {
        if h2 {
            Client::H2(h2c(addr).await)
        } else {
            Client::H1(H1Client::connect(addr).await)
        }
    }

    /// `GET path` with the authority `users.test:8080`: the status, the head lower-cased, and the
    /// body.
    async fn get(&mut self, path: &str) -> (u16, String, Vec<u8>) {
        match self {
            Client::H1(client) => {
                client
                    .send(format!("GET {path} HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n").as_bytes())
                    .await;
                let (head, body) = client.read().await.expect("an answer");
                (status(&head), lower(&head), body)
            }
            Client::H2(sender) => {
                let request = Request::get(format!("http://{AUTHORITY}{path}"))
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let response = tokio::time::timeout(TIMEOUT, sender.send_request(request))
                    .await
                    .expect("answered in time")
                    .expect("an answer");
                let status = response.status().as_u16();
                let head: String = response
                    .headers()
                    .iter()
                    .map(|(n, v)| format!("{n}: {}\r\n", v.to_str().unwrap_or("")))
                    .collect();
                let body = response.into_body().collect().await.unwrap().to_bytes();
                (status, head, body.to_vec())
            }
        }
    }
}

/// `shop/users` on two ports of the ClusterIP `127.0.0.1`: one with three HTTP/1 pods, one with
/// three `h2c` pods. The fake ClusterIP of each port answers with its own name.
struct Users {
    h1: Pod,
    h2: Pod,
    h1_pods: Vec<Pod>,
    h2_pods: Vec<Pod>,
    /// The original destination of the next connection.
    dst: Arc<Mutex<SocketAddr>>,
}

impl Users {
    async fn start() -> Users {
        let h1 = Pod::http1("cluster", 0).await;
        let mut h1_pods = Vec::new();
        let mut h2_pods = Vec::new();
        for n in 0..3 {
            h1_pods.push(Pod::http1(&format!("h1-{n}"), 0).await);
            h2_pods.push(Pod::h2c(&format!("h2-{n}"), 0, None).await);
        }
        Users {
            dst: Arc::new(Mutex::new(h1.addr)),
            h1,
            h2: Pod::h2c("cluster", 0, None).await,
            h1_pods,
            h2_pods,
        }
    }

    fn svc(&self) -> Svc {
        let mut svc = Svc::new(
            "shop/users",
            "127.0.0.1",
            self.h1.addr.port(),
            &addrs(&self.h1_pods),
        );
        svc.ports.push((self.h2.addr.port(), addrs(&self.h2_pods)));
        svc
    }

    async fn sidecar(
        &self,
        state: &MeshState,
        mode: Mode,
        configure: impl FnOnce(&mut Options),
    ) -> Rig {
        let dst = self.dst.clone();
        sidecar(state, self.h1.addr, mode, |o| {
            o.original = Some(Arc::new(move |_: &_| Ok(*dst.lock().unwrap())));
            configure(o);
        })
        .await
    }

    /// The fake ClusterIP and the pods of the HTTP/1 port, or of the `h2c` port; the next
    /// connections go to that port.
    fn to(&self, h2: bool) -> (&Pod, &[Pod], &'static str) {
        let (cluster, pods, name) = if h2 {
            (&self.h2, &self.h2_pods[..], "h2-")
        } else {
            (&self.h1, &self.h1_pods[..], "h1-")
        };
        *self.dst.lock().unwrap() = cluster.addr;
        (cluster, pods, name)
    }

    fn pods_accepted(&self) -> usize {
        self.h1_pods
            .iter()
            .chain(&self.h2_pods)
            .map(|p| p.counts.accepted())
            .sum()
    }

    fn cluster_accepted(&self) -> usize {
        self.h1.counts.accepted() + self.h2.counts.accepted()
    }
}

/// The last arrival of a request at a pod of `pods`.
fn last_arrival(pods: &[Pod]) -> Instant {
    pods.iter()
        .flat_map(|p| p.counts.arrivals())
        .max()
        .expect("a pod received a request")
}

/// `h2c` carries no name: only an IP entry of the ClusterIP makes it passthrough (spec §8).
fn passthrough_of(h2: bool) -> &'static str {
    if h2 {
        "users.test,127.0.0.1"
    } else {
        "users.test"
    }
}

fn discovery() -> Discovery {
    Discovery::start(&DiscoveryConfig::default(), Some("pod-a".into())).unwrap()
}

/// Whether discovery holds an endpoint under `authority` whose template starts with `path`.
fn recorded(discovery: &Discovery, authority: &str, path: &str) -> bool {
    discovery
        .report()
        .endpoints()
        .iter()
        .any(|e| e.authority == Some(authority) && e.template.starts_with(path))
}

#[tokio::test]
async fn msh_89_cleartext_http_accepted_in_mock_is_balanced_over_the_pods() {
    let _logs = capture_logs();
    // One sidecar per passthrough list (it is set at the start): 1 + 1 connections and 30 + 30
    // requests.
    for h2 in [false, true] {
        let users = Users::start().await;
        let state = mesh_state(&[users.svc()], |_| {});
        let discovery = discovery();
        let rig = users
            .sidecar(&state, Mode::Mock, |o| {
                o.discovery = Some(discovery.tap());
                o.passthrough = passthrough_of(h2);
            })
            .await;
        let (cluster, pods, name) = users.to(h2);
        let mut client = Client::connect(rig.addr, h2).await;
        for n in 0..30 {
            let (status, head, body) = client.get("/users/1").await;
            assert!(
                status == 200 && unmocked(&head) && body.starts_with(name.as_bytes()),
                "h2 {h2}, request {n} reaches a pod: {status} {head}"
            );
        }
        if !h2 {
            for pod in pods {
                assert!(pod.counts.requests() >= 1, "each pod receives a request");
            }
        }
        assert_eq!(users.cluster_accepted(), 0, "the fake ClusterIP");

        let scrape = rig.metrics.encode();
        assert_eq!(
            rig.counter("mimic_mock_connections_total{decision=\"passthrough\"}"),
            1
        );
        assert_eq!(metric(&scrape, "mimic_mesh_requests_total{", &[]), 30.0);
        assert!(no_series(&scrape, "mimic_mock_requests_total"), "{scrape}");

        let backend = format!("shop/users:{}", cluster.addr.port());
        for entry in rig.logs.access_exactly(30).await {
            assert_eq!(entry["backend"], backend.as_str(), "{entry}");
            assert_eq!(entry["dst"], cluster.addr.to_string(), "{entry}");
            let upstream = entry["upstream"].as_str().unwrap_or_default();
            assert!(
                pods.iter().any(|p| p.addr.to_string() == upstream),
                "a pod address: {entry}"
            );
            assert!(absent(&entry, "mock"), "{entry}");
        }
        until("discovery records the exchanges", || {
            recorded(&discovery, AUTHORITY, "/users")
        })
        .await;
    }
}

/// The answer of the fake ClusterIP of MSH-92: it keeps the bytes it receives (MSH-51).
fn canned(_head: &[u8]) -> Vec<u8> {
    b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\ncluster".to_vec()
}

/// Sends `request` on a new connection and reads the answer of `cluster`: the connection is on
/// the byte relay, the bytes reach `cluster` unchanged, no pod receives a byte, the access line
/// has no `backend`, and `passthrough` counts the connection.
async fn assert_relayed(what: &str, rig: &Rig, cluster: &RawPod, pod: &Pod, request: &[u8]) {
    let before = cluster.received().len();
    let mut client = TcpStream::connect(rig.addr).await.unwrap();
    client.write_all(request).await.unwrap();
    let mut got = vec![0u8; canned(b"").len()];
    tokio::time::timeout(TIMEOUT, client.read_exact(&mut got))
        .await
        .expect("answered in time")
        .unwrap();
    assert_eq!(got, canned(b""), "{what}: the answer of the ClusterIP");
    assert_eq!(cluster.received()[before..], *request, "{what}: the bytes");
    assert_eq!(pod.counts.accepted(), 0, "{what}: no pod");
    drop(client);
    until("the access line", || !rig.logs.access().is_empty()).await;
    rig.logs.settled().await;
    for entry in rig.logs.access() {
        assert!(absent(&entry, "backend"), "{what}: {entry}");
    }
    assert_eq!(
        rig.counter("mimic_mock_connections_total{decision=\"passthrough\"}"),
        1,
        "{what}"
    );
}

#[tokio::test]
async fn msh_92_out_of_view_stale_mesh_off_and_a_first_upgrade_keep_the_byte_relay() {
    let _logs = capture_logs();
    let pod = Pod::http1("pod", 0).await;
    let users =
        |cluster: &RawPod| Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &[pod.addr]);
    {
        // A destination outside the view: the view holds another port.
        let (cluster, other) = (RawPod::start(canned).await, RawPod::start(canned).await);
        let rig = listener(&[users(&other)], cluster.addr, Mode::Mock).await;
        assert_relayed("outside the view", &rig, &cluster, &pod, REQUEST).await;
    }
    {
        let cluster = RawPod::start(canned).await;
        let state = mesh_state(&[users(&cluster)], |c| {
            c.stale_after = Duration::from_millis(200);
        });
        let rig = sidecar(&state, cluster.addr, Mode::Mock, |_| {}).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        state.tick();
        assert_relayed("a stale view", &rig, &cluster, &pod, REQUEST).await;
    }
    {
        let cluster = RawPod::start(canned).await;
        let state = meshed(None, |_| {});
        state.hold(view_text(&[pod.addr], 0, false), "\"1-a\"");
        let rig = sidecar(&state, cluster.addr, Mode::Mock, |_| {}).await;
        assert_relayed("\"mesh\": false", &rig, &cluster, &pod, REQUEST).await;
    }
    {
        let cluster = RawPod::start(canned).await;
        let state = mesh_state(&[users(&cluster)], |_| {});
        let rig = sidecar(&state, cluster.addr, Mode::Mock, |o| o.mesh = None).await;
        assert_relayed("MIMIC_MESH=off", &rig, &cluster, &pod, REQUEST).await;
    }
    let upgrade: &[u8] = b"GET /ws HTTP/1.1\r\nHost: users.test:8080\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n";
    let connect: &[u8] = b"CONNECT users.test:443 HTTP/1.1\r\nHost: users.test:443\r\n\r\n";
    for (what, request) in [("a first Upgrade", upgrade), ("a first CONNECT", connect)] {
        let cluster = RawPod::start(canned).await;
        let rig = listener(&[users(&cluster)], cluster.addr, Mode::Mock).await;
        assert_relayed(what, &rig, &cluster, &pod, request).await;
    }
}

#[tokio::test]
async fn msh_92_a_connection_that_does_not_match_passthrough_never_reaches_a_pod() {
    let _logs = capture_logs();
    let (pod, cluster) = (Pod::http1("pod", 0).await, Pod::http1("cluster", 0).await);
    let svc = Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &[pod.addr]);
    let rig = listener(&[svc], cluster.addr, Mode::Mock).await;
    let mut client = H1Client::connect(rig.addr).await;
    client
        .send(b"GET /users/1 HTTP/1.1\r\nHost: other.test:8080\r\n\r\n")
        .await;
    let (head, _) = client.read().await.expect("an answer");
    assert_eq!(status(&head), 599, "{head}");
    assert!(lower(&head).contains("x-mimic-miss: 1"), "{head}");
    assert_eq!(pod.counts.accepted() + cluster.counts.accepted(), 0);
    assert_eq!(
        rig.counter("mimic_mock_connections_total{decision=\"passthrough\"}"),
        0
    );
}

#[tokio::test]
async fn msh_92_an_opaque_connection_that_does_not_match_passthrough_is_relayed_not_balanced() {
    let _logs = capture_logs();
    let (pod, cluster) = (EchoPod::start().await, EchoPod::start().await);
    let svc = Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &[pod.addr]);
    let state = mesh_state(&[svc], |_| {});
    // Only a host entry: client-first bytes carry no name, so `relay` relays them (spec §8).
    let rig = sidecar(&state, cluster.addr, Mode::Mock, |o| {
        o.tcp = Some(TcpPolicy::Relay);
    })
    .await;
    assert_eq!(echoed(rig.addr, OPAQUE).await, OPAQUE);
    assert_eq!(cluster.accepted(), 1, "the ClusterIP");
    assert_eq!(pod.accepted(), 0, "no pod");
    assert_eq!(
        rig.counter("mimic_mock_connections_total{decision=\"tunnel\"}"),
        1
    );
}

/// The first bytes of a client silent for longer than the 1 s of §8, sent to a sidecar with
/// `policy`: the connection keeps the byte relay to the ClusterIP, as before #549.
async fn silent_then(policy: TcpPolicy, first: &[u8], pod: &Pod) -> Vec<u8> {
    let cluster = RawPod::start(canned).await;
    let svc = Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &[pod.addr]);
    let state = mesh_state(&[svc], |_| {});
    let rig = sidecar(&state, cluster.addr, Mode::Mock, |o| o.tcp = Some(policy)).await;
    let mut client = TcpStream::connect(rig.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1300)).await;
    client.write_all(first).await.unwrap();
    until("the ClusterIP receives the bytes", || {
        cluster.received().len() >= first.len()
    })
    .await;
    assert_eq!(pod.counts.accepted(), 0, "no pod");
    cluster.received()
}

#[tokio::test]
async fn msh_92_a_client_silent_for_one_second_keeps_the_byte_relay() {
    let _logs = capture_logs();
    let pod = Pod::http1("pod", 0).await;
    // `refuse`: never connected until the first bytes, which match passthrough.
    assert_eq!(silent_then(TcpPolicy::Refuse, REQUEST, &pod).await, REQUEST);
    // `relay`: connected after the 1 s, then a ClientHello that matches passthrough.
    let hello = hello("users.test");
    assert_eq!(silent_then(TcpPolicy::Relay, &hello, &pod).await, hello);
}

/// A TLS ClientHello offering TLS 1.1 at most, with this SNI.
fn hello(sni: &str) -> Vec<u8> {
    let mut ext = Vec::new();
    let host = sni.as_bytes();
    let mut list = vec![0u8];
    list.extend_from_slice(&(host.len() as u16).to_be_bytes());
    list.extend_from_slice(host);
    let mut data = (list.len() as u16).to_be_bytes().to_vec();
    data.extend_from_slice(&list);
    ext.extend_from_slice(&[0, 0]);
    ext.extend_from_slice(&(data.len() as u16).to_be_bytes());
    ext.extend_from_slice(&data);
    let mut body = vec![0x03, 0x02];
    body.extend_from_slice(&[7u8; 32]);
    body.push(0);
    body.extend_from_slice(&[0, 2, 0x00, 0x2f]);
    body.extend_from_slice(&[1, 0]);
    body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
    body.extend_from_slice(&ext);
    let mut handshake = vec![1, 0];
    handshake.extend_from_slice(&(body.len() as u16).to_be_bytes());
    handshake.extend_from_slice(&body);
    let mut record = vec![0x16, 0x03, 0x01];
    record.extend_from_slice(&(handshake.len() as u16).to_be_bytes());
    record.extend_from_slice(&handshake);
    record
}

#[tokio::test]
async fn msh_93_a_passthrough_connection_accepted_in_mock_follows_the_mode_switches() {
    let _logs = capture_logs();
    for h2 in [false, true] {
        let users = Users::start().await;
        let state = mesh_state(&[users.svc()], |_| {});
        let discovery = discovery();
        let rig = users
            .sidecar(&state, Mode::Mock, |o| {
                o.discovery = Some(discovery.tap());
                o.passthrough = passthrough_of(h2);
            })
            .await;
        let (_, _, name) = users.to(h2);
        let mut client = Client::connect(rig.addr, h2).await;
        for (n, path, then) in [
            (1, "/users/1", Some(Mode::Discovery)),
            (2, "/orders/2", Some(Mode::Mock)),
            (3, "/users/3", None),
        ] {
            let (status, head, body) = client.get(path).await;
            assert!(
                status == 200 && unmocked(&head) && body.starts_with(name.as_bytes()),
                "h2 {h2}, request {n} reaches a pod: {status} {head}"
            );
            if n == 2 {
                until("discovery records request 2", || {
                    recorded(&discovery, AUTHORITY, "/orders")
                })
                .await;
            }
            if let Some(mode) = then {
                switch(&rig, mode).await;
            }
        }
        let scrape = rig.metrics.encode();
        assert!(no_series(&scrape, "mimic_mock_requests_total"), "{scrape}");
        assert_eq!(users.cluster_accepted(), 0);
    }
}

const MIXED: &[u8] = b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\nX-Mixed-Case: yes\r\n\r\n";

#[tokio::test]
async fn msh_93_a_head_in_three_reads_reaches_the_pod_once_as_in_discovery() {
    let _logs = capture_logs();
    let mut seen = Vec::new();
    for mode in [Mode::Discovery, Mode::Mock] {
        let cluster = Pod::http1("cluster", 0).await;
        let pod = RawPod::start(canned).await;
        let svc = Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &[pod.addr]);
        let rig = listener(&[svc], cluster.addr, mode).await;
        let mut client = TcpStream::connect(rig.addr).await.unwrap();
        for chunk in [&MIXED[..10], &MIXED[10..30], &MIXED[30..]] {
            client.write_all(chunk).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let mut got = vec![0u8; canned(b"").len()];
        tokio::time::timeout(TIMEOUT, client.read_exact(&mut got))
            .await
            .expect("answered in time")
            .unwrap();
        assert_eq!(pod.counts.requests(), 1, "{mode:?}: the head once");
        assert_eq!(cluster.counts.accepted(), 0, "{mode:?}: not the ClusterIP");
        seen.push(pod.received());
    }
    assert!(seen[0].starts_with(b"GET /users/1 HTTP/1.1\r\n"));
    assert_eq!(
        String::from_utf8_lossy(&seen[1]),
        String::from_utf8_lossy(&seen[0]),
        "the bytes of the pod in mock and in discovery"
    );
}

#[tokio::test]
async fn msh_93_an_h2c_preface_and_its_first_headers_in_two_reads_reach_a_pod() {
    let _logs = capture_logs();
    let (pod, cluster) = (
        Pod::h2c("pod", 0, None).await,
        Pod::h2c("cluster", 0, None).await,
    );
    let svc = Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &[pod.addr]);
    let state = mesh_state(&[svc], |_| {});
    let rig = sidecar(&state, cluster.addr, Mode::Mock, |o| {
        o.passthrough = "users.test,127.0.0.1";
    })
    .await;
    let mut client = TcpStream::connect(rig.addr).await.unwrap();
    // The preface and an empty SETTINGS frame.
    let mut first = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    first.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 0, 0]);
    client.write_all(&first).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // HEADERS of stream 1, END_STREAM and END_HEADERS: GET, http, `/`, and `:authority`.
    let mut block = vec![0x82, 0x86, 0x84, 0x01, AUTHORITY.len() as u8];
    block.extend_from_slice(AUTHORITY.as_bytes());
    let mut headers = vec![0, 0, block.len() as u8, 1, 0x05, 0, 0, 0, 1];
    headers.extend_from_slice(&block);
    client.write_all(&headers).await.unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    while !got.windows(3).any(|w| w == b"pod") {
        let n = tokio::time::timeout(TIMEOUT, client.read(&mut buf))
            .await
            .expect("an answer in time")
            .unwrap();
        assert!(n > 0, "closed before the answer");
        got.extend_from_slice(&buf[..n]);
    }
    assert_eq!(pod.counts.requests(), 1);
    assert_eq!(cluster.counts.accepted(), 0);
}

/// Waits until `cluster` accepts a connection, and returns the time from `since`.
async fn decided(cluster: &RawPod, since: Instant) -> Duration {
    until("the ClusterIP accepts the connection", || {
        cluster.counts.accepted() == 1
    })
    .await;
    since.elapsed()
}

#[tokio::test]
async fn msh_93_a_partial_head_in_mock_waits_one_stall_from_its_first_byte() {
    let _logs = capture_logs();
    let stall = Duration::from_secs(1);
    // The IP entry decides once the request line is whole, 0.8 s after the first byte; the name
    // entry decides at the stall, from a head that holds its `Host` line.
    let pieces: [(&str, &[&[u8]]); 2] = [
        ("users.test,127.0.0.1", &[b"G", b"ET /users/1 HTTP/1.1\r\n"]),
        (
            "users.test",
            &[b"GET /users/1 HTTP/1.1\r\nHost: users.test:8080\r\n"],
        ),
    ];
    for (passthrough, pieces) in pieces {
        let (pod, cluster) = (Pod::http1("pod", 0).await, RawPod::start(canned).await);
        let svc = Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &[pod.addr]);
        let state = mesh_state(&[svc], |_| {});
        let rig = sidecar(&state, cluster.addr, Mode::Mock, |o| {
            o.passthrough = passthrough;
            o.stall = Some(stall);
        })
        .await;
        let mut client = TcpStream::connect(rig.addr).await.unwrap();
        let first = Instant::now();
        for (n, piece) in pieces.iter().enumerate() {
            if n > 0 {
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
            client.write_all(piece).await.unwrap();
        }
        // The rest of the head never comes: the byte relay takes the partial head at the stall
        // after the first byte, not one stall after the decision of §8.
        let waited = decided(&cluster, first).await;
        assert!(
            waited >= stall && waited < stall + Duration::from_millis(600),
            "{passthrough}: decided after {waited:?}"
        );
        assert_eq!(pod.counts.accepted(), 0, "{passthrough}: no pod");
    }
}

/// Client-first bytes that are neither HTTP nor TLS.
const OPAQUE: &[u8] = b"QZ7-opaque-payload\n";

/// The sidecar of MSH-91 with `policy`: `shop/users` on `cluster` has three echo pods,
/// `users.test` and the ClusterIP are passthrough, and §5 passes `users.test` through.
async fn l4(
    policy: TcpPolicy,
    cluster: SocketAddr,
    faults: Option<&str>,
    configure: impl FnOnce(&mut mimic_sidecar::mesh::MeshConfig),
) -> (Rig, Vec<EchoPod>) {
    let mut pods = Vec::new();
    for _ in 0..3 {
        pods.push(EchoPod::start().await);
    }
    let addrs: Vec<SocketAddr> = pods.iter().map(|p| p.addr).collect();
    let mut svc = Svc::new("shop/users", "127.0.0.1", cluster.port(), &addrs);
    if let Some(faults) = faults {
        svc = svc.faults(faults);
    }
    let state = mesh_state(&[svc], configure);
    let (ca, _) = ca_state();
    let rig = sidecar(&state, cluster, Mode::Mock, |o| {
        o.passthrough = "users.test,127.0.0.1";
        o.tcp = Some(policy);
        o.tls = Some(TlsSetup {
            exclude: "users.test",
            ca: Some(ca),
        });
    })
    .await;
    (rig, pods)
}

fn accepted(pods: &[EchoPod]) -> usize {
    pods.iter().map(EchoPod::accepted).sum()
}

#[tokio::test]
async fn msh_91_tls_passed_through_and_opaque_tcp_accepted_in_mock_are_balanced_per_connection() {
    let _logs = capture_logs();
    let hello = hello("users.test");
    for policy in [TcpPolicy::Relay, TcpPolicy::Refuse] {
        let cluster = EchoPod::start().await;
        let (rig, pods) = l4(policy, cluster.addr, None, |_| {}).await;
        for (what, first) in [("opaque TCP", OPAQUE), ("TLS passed through", &hello[..])] {
            let before: Vec<usize> = pods.iter().map(EchoPod::accepted).collect();
            for n in 0..30 {
                assert_eq!(
                    echoed(rig.addr, first).await,
                    first,
                    "{policy:?} {what} {n}"
                );
            }
            for (pod, before) in pods.iter().zip(before) {
                assert!(pod.accepted() > before, "{policy:?} {what}: each pod");
            }
        }
        assert!(
            pods.iter()
                .any(|p| p.received().windows(hello.len()).any(|w| w == hello)),
            "{policy:?}: a pod receives the ClientHello byte for byte"
        );
        assert_eq!(cluster.accepted(), 0, "{policy:?}: the ClusterIP");
        let backend = format!("shop/users:{}", cluster.addr.port());
        for entry in rig.logs.access_exactly(60).await {
            assert_eq!(entry["backend"], backend.as_str(), "{entry}");
            let upstream = entry["upstream"].as_str().unwrap_or_default();
            assert!(
                pods.iter().any(|p| p.addr.to_string() == upstream),
                "a pod address: {entry}"
            );
        }
        assert_eq!(
            rig.counter("mimic_mock_connections_total{decision=\"passthrough\"}"),
            60
        );
        let scrape = rig.metrics.encode();
        assert!(
            !scrape.contains("decision=\"tunnel\""),
            "{policy:?}: {scrape}"
        );
        assert!(no_series(&scrape, "mimic_mock_relayed_total"), "{scrape}");
    }
}

#[tokio::test]
async fn msh_91_a_first_byte_after_300_ms_is_balanced_not_relayed() {
    let _logs = capture_logs();
    for policy in [TcpPolicy::Relay, TcpPolicy::Refuse] {
        let cluster = EchoPod::start().await;
        let (rig, pods) = l4(policy, cluster.addr, None, |_| {}).await;
        let mut client = TcpStream::connect(rig.addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        client.write_all(OPAQUE).await.unwrap();
        let mut got = vec![0u8; OPAQUE.len()];
        tokio::time::timeout(TIMEOUT, client.read_exact(&mut got))
            .await
            .expect("an echo in time")
            .unwrap();
        assert_eq!(got, OPAQUE, "{policy:?}");
        assert_eq!(accepted(&pods), 1, "{policy:?}: a pod");
        assert_eq!(cluster.accepted(), 0, "{policy:?}: not the ClusterIP");
    }
}

#[tokio::test]
async fn msh_91_a_silent_client_and_an_opaque_port_keep_the_cluster_ip() {
    let _logs = capture_logs();
    const GREETING: &[u8] = b"220 server first\r\n";
    for policy in [TcpPolicy::Relay, TcpPolicy::Refuse] {
        // A server-first fake ClusterIP: it greets each connection and keeps when it accepted.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cluster = listener.local_addr().unwrap();
        let accepted_at = Arc::new(Mutex::new(Vec::new()));
        let at = accepted_at.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                at.lock().unwrap().push(Instant::now());
                tokio::spawn(async move {
                    let _ = s.write_all(GREETING).await;
                    let mut buf = [0u8; 64];
                    while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
                });
            }
        });
        let (rig, pods) = l4(policy, cluster, None, |_| {}).await;
        let since = Instant::now();
        let mut client = TcpStream::connect(rig.addr).await.unwrap();
        let mut got = vec![0u8; GREETING.len()];
        tokio::time::timeout(TIMEOUT, client.read_exact(&mut got))
            .await
            .expect("the greeting in time")
            .unwrap();
        assert_eq!(got, GREETING, "{policy:?}");
        let connected = accepted_at.lock().unwrap()[0] - since;
        assert!(
            connected >= Duration::from_secs(1) && connected < Duration::from_millis(1500),
            "{policy:?}: connected after {connected:?}"
        );
        assert_eq!(accepted(&pods), 0, "{policy:?}: no pod");

        // A client-first connection to an opaque port.
        let cluster = EchoPod::start().await;
        let port = cluster.addr.port();
        let (rig, pods) = l4(policy, cluster.addr, None, |c| {
            c.opaque_ports = std::collections::BTreeSet::from([port]);
        })
        .await;
        assert_eq!(echoed(rig.addr, OPAQUE).await, OPAQUE, "{policy:?}");
        assert_eq!(cluster.accepted(), 1, "{policy:?}: the ClusterIP");
        assert_eq!(accepted(&pods), 0, "{policy:?}: no pod");
    }
}

const MODES: [Mode; 2] = [Mode::Discovery, Mode::Mock];

/// The route `shop/r` of `shop/users`: one rule to `service:port` for every path, with `extra`.
fn rule(service: &str, port: u16, extra: &str) -> String {
    format!(
        r#"{{"name":"shop/r","rules":[{{"backends":[{{"port":{port},"service":"{service}","weight":1}}],"matches":[{{"path":{{"type":"PathPrefix","value":"/"}}}}]{extra}}}]}}"#
    )
}

/// `n` requests on one connection: the status and the body of each.
async fn gets(rig: &Rig, n: usize) -> Vec<(u16, Vec<u8>)> {
    let mut client = H1Client::connect(rig.addr).await;
    let mut out = Vec::new();
    for _ in 0..n {
        client.send(REQUEST).await;
        let (head, body) = client.read().await.expect("an answer");
        out.push((status(&head), body));
    }
    out
}

#[tokio::test]
async fn msh_94_an_httproute_sends_each_request_to_its_backend_in_both_modes() {
    let _logs = capture_logs();
    let mut results = Vec::new();
    for mode in MODES {
        let (cluster, pod, v2) = (
            Pod::http1("cluster", 0).await,
            Pod::http1("pod", 0).await,
            Pod::http1("v2", 0).await,
        );
        let users = Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &[pod.addr])
            .routes(&rule("shop/users-v2", 80, ""));
        let users_v2 = Svc::new("shop/users-v2", "127.0.0.2", 80, &[v2.addr]).headless();
        let rig = listener(&[users, users_v2], cluster.addr, mode).await;
        let got = gets(&rig, 5).await;
        assert_eq!(got, vec![(200, b"v2".to_vec()); 5], "{mode:?}");
        assert_eq!(pod.counts.requests() + cluster.counts.requests(), 0);
        results.push(got);
    }
    assert_eq!(results[0], results[1]);
}

#[tokio::test]
async fn msh_94_retries_reach_the_pod_that_answers_in_both_modes() {
    let _logs = capture_logs();
    let mut results = Vec::new();
    for mode in MODES {
        let (cluster, ok) = (Pod::http1("cluster", 0).await, Pod::http1("ok", 0).await);
        let mut refusing = Vec::new();
        for _ in 0..2 {
            let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            refusing.push(gone.local_addr().unwrap());
        }
        let pods = [refusing[0], refusing[1], ok.addr];
        let users = Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &pods);
        let rig = listener(&[users], cluster.addr, mode).await;
        let got = gets(&rig, 10).await;
        assert_eq!(got, vec![(200, b"ok".to_vec()); 10], "{mode:?}");
        let attempts = metric(&rig.metrics.encode(), "mimic_mesh_attempts_total{", &[]);
        assert!(attempts > 10.0, "{mode:?}: {attempts} tries");
        assert_eq!(cluster.counts.requests(), 0);
        results.push(got);
    }
    assert_eq!(results[0], results[1]);
}

#[tokio::test]
async fn msh_94_a_mirror_gets_a_copy_of_each_request_in_both_modes() {
    let _logs = capture_logs();
    for mode in MODES {
        let (cluster, pod, shadow) = (
            Pod::http1("cluster", 0).await,
            Pod::http1("pod", 0).await,
            Pod::http1("shadow", 0).await,
        );
        let port = cluster.addr.port();
        let mirror = r#","filters":{"mirrors":[{"denominator":100,"numerator":100,"port":80,"service":"shop/users-shadow"}]}"#;
        let users = Svc::new("shop/users", "127.0.0.1", port, &[pod.addr]).routes(&rule(
            "shop/users",
            port,
            mirror,
        ));
        let users_shadow =
            Svc::new("shop/users-shadow", "127.0.0.2", 80, &[shadow.addr]).headless();
        let rig = listener(&[users, users_shadow], cluster.addr, mode).await;
        assert_eq!(
            gets(&rig, 5).await,
            vec![(200, b"pod".to_vec()); 5],
            "{mode:?}"
        );
        until("every copy", || shadow.counts.requests() == 5).await;
        let scrape = rig.metrics.encode();
        assert_eq!(
            metric(&scrape, "mimic_mesh_mirrored_total{", &[]),
            5.0,
            "{mode:?}: {scrape}"
        );
    }
}

#[tokio::test]
async fn msh_94_the_breaker_answers_breaker_open_in_both_modes() {
    let _logs = capture_logs();
    for mode in MODES {
        let (cluster, pod) = (
            Pod::http1("cluster", 0).await,
            Pod::http1("pod", 1500).await,
        );
        let users =
            Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &[pod.addr]).breaker(1, 1024);
        let rig = listener(&[users], cluster.addr, mode).await;
        let addr = rig.addr;
        let held = tokio::spawn(async move {
            let mut client = H1Client::connect(addr).await;
            client.send(REQUEST).await;
            client.read().await.expect("an answer")
        });
        until("the slot is held", || {
            pod.counts.in_flight.load(Ordering::SeqCst) == 1
        })
        .await;
        let mut client = H1Client::connect(rig.addr).await;
        client.send(REQUEST).await;
        let (head, _) = client.read().await.expect("an answer");
        assert_eq!(status(&head), 503, "{mode:?}: {head}");
        assert!(
            lower(&head).contains("x-mimic-error: breaker-open"),
            "{mode:?}: {head}"
        );
        let (head, body) = held.await.unwrap();
        assert!(head.starts_with("HTTP/1.1 200") && body == b"pod", "{head}");
    }
}

#[tokio::test]
async fn msh_94_a_route_timeout_answers_504_in_both_modes() {
    let _logs = capture_logs();
    for mode in MODES {
        let (cluster, pod) = (Pod::http1("cluster", 0).await, Pod::http1("pod", 500).await);
        let port = cluster.addr.port();
        let users = Svc::new("shop/users", "127.0.0.1", port, &[pod.addr]).routes(&rule(
            "shop/users",
            port,
            r#","timeouts":{"requestMs":100}"#,
        ));
        let rig = listener(&[users], cluster.addr, mode).await;
        let mut client = H1Client::connect(rig.addr).await;
        client.send(REQUEST).await;
        let (head, _) = client.read().await.expect("an answer");
        assert_eq!(status(&head), 504, "{mode:?}: {head}");
        assert!(
            lower(&head).contains("x-mimic-error: timeout"),
            "{mode:?}: {head}"
        );
    }
}

fn unavailable(_head: &[u8]) -> Vec<u8> {
    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec()
}

#[tokio::test]
async fn msh_94_outlier_detection_ejects_a_pod_in_both_modes() {
    let _logs = capture_logs();
    for mode in MODES {
        let (cluster, ok) = (Pod::http1("cluster", 0).await, Pod::http1("ok", 0).await);
        let five = RawPod::start(unavailable).await;
        let users = Svc::new(
            "shop/users",
            "127.0.0.1",
            cluster.addr.port(),
            &[ok.addr, five.addr],
        )
        .outlier(30, 1, 5, 50);
        let rig = listener(&[users], cluster.addr, mode).await;
        gets(&rig, 20).await;
        assert_eq!(five.counts.requests(), 1, "{mode:?}: one 503, then none");
        let scrape = rig.metrics.encode();
        assert_eq!(
            metric(&scrape, "mimic_mesh_ejections_total{", &[]),
            1.0,
            "{mode:?}: {scrape}"
        );
    }
}

/// `abort` 100 % with `503` on every request.
const ABORT: &str = r#"[{"abort":{"percent":100,"status":503}}]"#;

fn faults(rig: &Rig, kind: &str) -> f64 {
    metric(
        &rig.metrics.encode(),
        "mimic_mesh_faults_total{",
        &["service=\"shop/users\"", &format!("kind=\"{kind}\"")],
    )
}

#[tokio::test]
async fn flt_33_cleartext_passthrough_connections_accepted_in_mock_are_faulted() {
    let _logs = capture_logs();
    let users = Users::start().await;
    let state = mesh_state(&[users.svc().faults(ABORT)], |_| {});
    let rig = users
        .sidecar(&state, Mode::Mock, |o| o.passthrough = passthrough_of(true))
        .await;
    for h2 in [false, true] {
        users.to(h2);
        let mut client = Client::connect(rig.addr, h2).await;
        for _ in 0..3 {
            let (status, head, _) = client.get("/users/1").await;
            assert_eq!(status, 503, "{head}");
            assert_eq!(head.matches("x-mimic-error").count(), 1, "{head}");
            assert!(head.contains("x-mimic-error: fault-injected"), "{head}");
        }
    }
    assert_eq!(users.pods_accepted() + users.cluster_accepted(), 0);
    assert_eq!(faults(&rig, "abort"), 6.0);

    // A delay instead: each request reaches a pod 200 ms after its head was written.
    state.hold(
        view_services(&[users.svc().faults(&delay(100, 200))]),
        "\"1-b\"",
    );
    for h2 in [false, true] {
        let (_, pods, _) = users.to(h2);
        let mut client = Client::connect(rig.addr, h2).await;
        for _ in 0..3 {
            let sent = Instant::now();
            let (status, head, _) = client.get("/users/1").await;
            assert_eq!(status, 200, "{head}");
            let waited = last_arrival(pods) - sent;
            assert!(waited >= Duration::from_millis(200), "{waited:?}");
        }
    }
    assert_eq!(users.cluster_accepted(), 0);
}

#[tokio::test]
async fn flt_33_a_connection_that_does_not_match_passthrough_is_mocked_not_faulted() {
    let _logs = capture_logs();
    let users = Users::start().await;
    let state = mesh_state(&[users.svc().faults(ABORT)], |_| {});
    let rig = users.sidecar(&state, Mode::Mock, |_| {}).await;
    users.to(false);
    let mut client = H1Client::connect(rig.addr).await;
    client
        .send(b"GET /users/1 HTTP/1.1\r\nHost: other.test:8080\r\n\r\n")
        .await;
    let (head, _) = client.read().await.expect("an answer");
    assert_eq!(status(&head), 599, "{head}");
    assert!(lower(&head).contains("x-mimic-miss: 1"), "{head}");
    assert!(no_series(&rig.metrics.encode(), "mimic_mesh_faults_total"));
    assert_eq!(users.pods_accepted() + users.cluster_accepted(), 0);
}

#[tokio::test]
async fn flt_33_tls_passed_through_and_opaque_tcp_passthrough_in_mock_reach_a_pod_unfaulted() {
    let _logs = capture_logs();
    let hello = hello("users.test");
    let cluster = EchoPod::start().await;
    let (rig, pods) = l4(TcpPolicy::Relay, cluster.addr, Some(ABORT), |_| {}).await;
    for first in [&hello[..], OPAQUE] {
        assert_eq!(echoed(rig.addr, first).await, first);
    }
    assert_eq!(accepted(&pods), 2, "a pod for each");
    assert_eq!(cluster.accepted(), 0);
    assert!(no_series(&rig.metrics.encode(), "mimic_mesh_faults_total"));
}
