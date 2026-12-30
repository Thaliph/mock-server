//! MSH-90 and the intercepted TLS case of FLT-33 (spec §12.46, #549): in mode `mock`, TLS that
//! §5 intercepts on a passthrough connection is decrypted and re-originated to the pods, and the
//! SNI alone decides the passthrough match, also on a connection accepted in `discovery`
//! (MSH-62). The mode is flipped the way a pull does.

mod common;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::capture_logs;
use common::faults::{delay, lower};
use common::mesh_pods::{Pod, RawPod, Svc, mesh_state, view_services};
use common::mock_rig::{Options, Rig, TlsSetup, rig_with};
use common::tls_rig::{authority, ca_state, http_tls_pod, pem, tls_to};
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::Mode;
use mimic_core::discovery::egress::EgressSet;
use mimic_core::discovery::report::Report;
use mimic_sidecar::mesh::MeshState;
use mimic_sidecar::mode::Announced;
use tokio_rustls::rustls::pki_types::CertificateDer;

const AUTHORITY: &str = "users.test:8080";
const OTHER: &str = "other.test:8080";
const TIMEOUT: Duration = Duration::from_secs(10);
/// `abort` 100 % with `503` on every request.
const ABORT: &str = r#"[{"abort":{"percent":100,"status":503}}]"#;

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

/// The answer of the fake ClusterIP: it must receive no byte.
fn canned(_head: &[u8]) -> Vec<u8> {
    b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\ncluster".to_vec()
}

/// The sidecar of §12.46 with §5 interception: `shop/users` has three TLS pods whose certificate
/// names `users.test` and `other.test` and that the sidecar trusts (as MSH-74).
struct Users {
    rig: Rig,
    state: MeshState,
    /// The root of the sidecar's leaves, which the app trusts.
    root: CertificateDer<'static>,
    pods: Vec<Pod>,
    cluster: RawPod,
    _trust: tempfile::TempDir,
}

impl Users {
    async fn start(mode: Mode, passthrough: &'static str, faults: Option<&str>) -> Users {
        let (pod_ca, pod_root) = authority("pods");
        let mut pods = Vec::new();
        for n in 0..3 {
            pods.push(
                http_tls_pod(&format!("pod-{n}"), &pod_ca, &["users.test", "other.test"]).await,
            );
        }
        let cluster = RawPod::start(canned).await;
        let trust = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(trust.path().join("trust/0")).unwrap();
        std::fs::write(trust.path().join("trust/0/image-ca.pem"), pem(&pod_root)).unwrap();
        let (ca, root) = ca_state();
        let addrs: Vec<SocketAddr> = pods.iter().map(|p| p.addr).collect();
        let mut svc = Svc::new("shop/users", "127.0.0.1", cluster.addr.port(), &addrs);
        if let Some(faults) = faults {
            svc = svc.faults(faults);
        }
        let state = mesh_state(&[svc], |_| {});
        let options = Options {
            mode: Some(mode),
            dst: Some(cluster.addr),
            mesh: Some(state.clone()),
            passthrough,
            tls: Some(TlsSetup {
                exclude: "",
                ca: Some(ca),
            }),
            trust: Some(trust.path().to_path_buf()),
            ..Options::default()
        };
        let empty = EgressSet::project(&Report::new(None));
        Users {
            rig: rig_with(empty, 100, 1024, None, options).await,
            state,
            root,
            pods,
            cluster,
            _trust: trust,
        }
    }

    /// The service of the view, with `faults`.
    fn svc(&self, faults: &str) -> Svc {
        let addrs: Vec<SocketAddr> = self.pods.iter().map(|p| p.addr).collect();
        Svc::new("shop/users", "127.0.0.1", self.cluster.addr.port(), &addrs).faults(faults)
    }

    fn requests(&self) -> usize {
        self.pods.iter().map(|p| p.counts.requests()).sum()
    }

    fn accepted(&self) -> usize {
        self.pods.iter().map(|p| p.counts.accepted()).sum::<usize>()
            + self.cluster.counts.accepted()
    }

    /// A TLS connection of the app with this SNI, offering only `h2` or only `http/1.1`.
    async fn connect(&self, sni: &str, h2: bool) -> Client {
        let alpn: &[u8] = if h2 { b"h2" } else { b"http/1.1" };
        let tls = tls_to(self.rig.addr, &self.root, sni, alpn).await;
        if h2 {
            let (sender, conn) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                    .await
                    .unwrap();
            tokio::spawn(conn);
            Client::H2(sender)
        } else {
            let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
                .await
                .unwrap();
            tokio::spawn(conn);
            Client::H1(sender)
        }
    }

    fn passthrough(&self) -> u64 {
        self.rig
            .counter("mimic_mock_connections_total{decision=\"passthrough\"}")
    }
}

/// One decrypted connection of the app, HTTP/1 keep-alive or HTTP/2.
enum Client {
    H1(hyper::client::conn::http1::SendRequest<Full<Bytes>>),
    H2(hyper::client::conn::http2::SendRequest<Full<Bytes>>),
}

impl Client {
    /// `GET /users/1` with the authority `host`: the status, the head lower-cased, and the body.
    async fn get(&mut self, host: &str) -> (u16, String, Vec<u8>) {
        let sent = match self {
            Client::H1(sender) => {
                sender.ready().await.expect("a connection");
                let request = Request::get("/users/1")
                    .header("host", host)
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                tokio::time::timeout(TIMEOUT, sender.send_request(request)).await
            }
            Client::H2(sender) => {
                let request = Request::get(format!("https://{host}/users/1"))
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                tokio::time::timeout(TIMEOUT, sender.send_request(request)).await
            }
        };
        let response = sent.expect("answered in time").expect("an answer");
        let status = response.status().as_u16();
        let head: String = response
            .headers()
            .iter()
            .map(|(n, v)| format!("{n}: {}\r\n", v.to_str().unwrap_or("")))
            .collect();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, lower(&head), body.to_vec())
    }

    /// `n` requests with the authority `host`: each one reaches a pod, never the mock.
    async fn reach_a_pod(&mut self, what: &str, host: &str, n: usize) {
        for i in 0..n {
            let (status, head, body) = self.get(host).await;
            assert!(
                status == 200
                    && body.starts_with(b"pod-")
                    && !head.contains("x-mimic-match")
                    && !head.contains("x-mimic-miss"),
                "{what}, request {i} reaches a pod: {status} {head}"
            );
        }
    }

    /// One request with the authority `host` that the mock misses: `599`, `x-mimic-miss: 1`.
    async fn missed(&mut self, what: &str, host: &str) {
        let (status, head, _) = self.get(host).await;
        assert_eq!(status, 599, "{what}: {head}");
        assert!(head.contains("x-mimic-miss: 1"), "{what}: {head}");
    }
}

#[tokio::test]
async fn msh_90_intercepted_tls_accepted_in_mock_is_re_originated_and_the_sni_decides() {
    let _logs = capture_logs();
    let users = Users::start(Mode::Mock, "users.test", None).await;
    for h2 in [true, false] {
        let mut client = users.connect("users.test", h2).await;
        client.reach_a_pod(&format!("h2 {h2}"), AUTHORITY, 20).await;
    }
    assert_eq!(users.requests(), 40);
    // The SNI decides, not the `Host` of the decrypted request.
    let mut client = users.connect("users.test", false).await;
    client
        .reach_a_pod("SNI users.test, Host other.test", OTHER, 3)
        .await;
    assert_eq!(users.requests(), 43);
    let mut client = users.connect("other.test", false).await;
    client.missed("SNI other.test", AUTHORITY).await;
    assert_eq!(users.requests(), 43, "no pod receives a byte of it");
    assert_eq!(users.cluster.counts.accepted(), 0, "the fake ClusterIP");
    assert_eq!(users.passthrough(), 3);
    assert_eq!(
        users
            .rig
            .counter("mimic_mock_connections_total{decision=\"mocked\"}"),
        1
    );
}

#[tokio::test]
async fn msh_90_intercepted_tls_accepted_in_discovery_keeps_the_sni_decision_after_the_switch() {
    let _logs = capture_logs();
    let users = Users::start(Mode::Discovery, "users.test", None).await;
    let mut h2 = users.connect("users.test", true).await;
    let mut named = users.connect("other.test", false).await;
    let mut hosted = users.connect("users.test", false).await;
    h2.reach_a_pod("SNI users.test, h2, in discovery", AUTHORITY, 1)
        .await;
    named
        .reach_a_pod(
            "SNI other.test, Host users.test, in discovery",
            AUTHORITY,
            1,
        )
        .await;
    hosted
        .reach_a_pod("SNI users.test, Host other.test, in discovery", OTHER, 1)
        .await;
    switch(&users.rig, Mode::Mock).await;
    h2.reach_a_pod("SNI users.test, h2, in mock", AUTHORITY, 1)
        .await;
    hosted
        .reach_a_pod("SNI users.test, Host other.test, in mock", OTHER, 1)
        .await;
    let before = users.requests();
    named
        .missed("SNI other.test, Host users.test, in mock", AUTHORITY)
        .await;
    assert_eq!(users.requests(), before, "no pod receives a byte of it");
    assert_eq!(users.cluster.counts.accepted(), 0, "the fake ClusterIP");
    // A connection accepted in `discovery` is not counted `passthrough`. (The one that the mock
    // answers after the switch counts `mocked`, as MCK-16 does for a switched connection.)
    assert_eq!(users.passthrough(), 0);
}

/// The last arrival of a request at a pod.
fn last_arrival(pods: &[Pod]) -> Instant {
    pods.iter()
        .flat_map(|p| p.counts.arrivals())
        .max()
        .expect("a pod received a request")
}

#[tokio::test]
async fn flt_33_intercepted_tls_passthrough_accepted_in_mock_is_faulted() {
    let _logs = capture_logs();
    let users = Users::start(Mode::Mock, "users.test,127.0.0.1", Some(ABORT)).await;
    for h2 in [false, true] {
        let mut client = users.connect("users.test", h2).await;
        for _ in 0..3 {
            let (status, head, _) = client.get(AUTHORITY).await;
            assert_eq!(status, 503, "{head}");
            assert_eq!(head.matches("x-mimic-error").count(), 1, "{head}");
            assert!(head.contains("x-mimic-error: fault-injected"), "{head}");
        }
    }
    assert_eq!(users.accepted(), 0, "no pod and no ClusterIP");
    let faults = common::metric(
        &users.rig.metrics.encode(),
        "mimic_mesh_faults_total{",
        &["service=\"shop/users\"", "kind=\"abort\""],
    );
    assert_eq!(faults, 6.0);

    // A delay instead: each request reaches a pod 200 ms after the client wrote its head.
    users
        .state
        .hold(view_services(&[users.svc(&delay(100, 200))]), "\"1-b\"");
    for h2 in [false, true] {
        let mut client = users.connect("users.test", h2).await;
        for _ in 0..3 {
            let sent = Instant::now();
            let (status, head, _) = client.get(AUTHORITY).await;
            assert_eq!(status, 200, "{head}");
            let waited = last_arrival(&users.pods) - sent;
            assert!(waited >= Duration::from_millis(200), "{waited:?}");
        }
    }
    assert_eq!(users.cluster.counts.accepted(), 0);
}
