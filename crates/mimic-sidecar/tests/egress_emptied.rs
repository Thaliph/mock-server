//! MRT-02: a `200` in mock that empties the snapshot is an *emptied* pull (spec §7.7), against a
//! fake sidecar API served over TLS in the test process and a mock-mode sidecar in process.

mod common;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::mock_rig::{Dest, Ex, Options, Rig, record, rig_with};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use mimic_core::Mode;
use mimic_core::discovery::egress::EgressSet;
use mimic_core::discovery::report::Report;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::discovery::Target;
use mimic_sidecar::egress::{EgressConfig, EgressMetrics, Puller};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const EMPTY: &str = r#"{"authorities":{},"format":1}"#;
const REQUEST: &str = "GET /a HTTP/1.1\r\nhost: users.test:8080\r\n\r\n";
const INTERVAL: Duration = Duration::from_millis(200);

/// What the fake API does with one pull.
#[derive(Clone)]
enum Reply {
    /// `200` with the empty set and this `Mimic-Mode`.
    Empty(&'static str),
    /// `304` with this `Mimic-Mode`.
    NotModified(&'static str),
    /// `200` with a set of 2 endpoints and this `Mimic-Mode`.
    Set(&'static str),
}

struct FakeApi {
    addr: SocketAddr,
    ca_pem: String,
    seen: Arc<Mutex<usize>>,
}

async fn fake_api(script: Vec<Reply>, fallback: Reply) -> FakeApi {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "controller ca".to_string());
    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let ca_pem = params.self_signed(&ca_key).unwrap().pem();
    let ca = Issuer::new(params, ca_key);
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().unwrap())];
    let cert = params.signed_by(&key, &ca).unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(mimic_mesh_tls::ring_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.der().to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let script: Arc<Mutex<VecDeque<Reply>>> = Arc::new(Mutex::new(script.into()));
    let seen: Arc<Mutex<usize>> = Arc::default();
    let seen_in = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, script, seen, fallback) = (
                acceptor.clone(),
                script.clone(),
                seen_in.clone(),
                fallback.clone(),
            );
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = service_fn(move |_: Request<Incoming>| {
                    let (script, seen, fallback) = (script.clone(), seen.clone(), fallback.clone());
                    async move {
                        *seen.lock().unwrap() += 1;
                        let reply = script.lock().unwrap().pop_front().unwrap_or(fallback);
                        let (status, body, mode, etag) = match reply {
                            Reply::Empty(mode) => (200, EMPTY.to_string(), mode, "\"2-empty\""),
                            Reply::NotModified(mode) => (304, String::new(), mode, "\"2-empty\""),
                            Reply::Set(mode) => (
                                200,
                                set_of(&["/x", "/y"]).to_json().unwrap(),
                                mode,
                                "\"2-set\"",
                            ),
                        };
                        let response = Response::builder()
                            .status(status)
                            .header("etag", etag)
                            .header("mimic-mode", mode);
                        let body = Full::new(Bytes::from(body)).map_err(|e| match e {}).boxed();
                        Ok::<_, &str>(response.body(body).unwrap())
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    FakeApi { addr, ca_pem, seen }
}

/// A set of `paths` (one GET endpoint each).
fn set_of(paths: &[&str]) -> EgressSet {
    let mut report = Report::new(None);
    for path in paths {
        record(
            &mut report,
            &Ex {
                method: "GET",
                path,
                status: 200,
                head_ms: 1,
                grpc: false,
                resp_body: Some("{\"id\":1}"),
            },
        );
    }
    EgressSet::project(&report)
}

struct Run {
    rig: Rig,
    metrics: Metrics,
    requests: usize,
}

impl Run {
    fn pulls(&self, result: &str) -> u64 {
        let line = format!("mimic_egress_pulls_total{{result=\"{result}\"}} ");
        self.metrics
            .encode()
            .lines()
            .find_map(|l| l.strip_prefix(line.as_str()))
            .and_then(|v| v.parse().ok())
            .expect("the series exists from the start")
    }
}

/// A mock rig that holds `set` in `mode`, and a puller that follows `script`; returns once
/// `answers` pulls are counted, with the puller stopped.
async fn run(mode: Mode, set: EgressSet, script: Vec<Reply>, fallback: Reply, answers: u64) -> Run {
    let api = fake_api(script, fallback).await;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "token").unwrap();
    let rig = rig_with(
        set,
        100,
        1024,
        None,
        Options {
            mode: Some(mode),
            dest: Dest::Drop,
            ..Options::default()
        },
    )
    .await;
    let config = EgressConfig {
        interval: INTERVAL,
        max_bytes: 4 << 20,
        timeout: Duration::from_secs(30),
        target: Some(Target {
            url: format!("https://{}", api.addr),
            ca: api.ca_pem.clone(),
            server_name: None,
            token_file: token,
            workload: "pay".to_string(),
        }),
        state_file: Default::default(),
    };
    let egress_metrics = EgressMetrics::default();
    let mut metrics = Metrics::new("sidecar", "test");
    egress_metrics.register(&mut metrics);
    let puller = Puller::new(config, egress_metrics, rig.snapshot.clone())
        .unwrap()
        .expect("a target");
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move {
        puller
            .run(async move {
                let _ = stopped.wait_for(|s| *s).await;
            })
            .await;
    });
    let counted = |metrics: &Metrics| {
        ["ok", "not_modified", "emptied"]
            .iter()
            .map(|result| {
                let line = format!("mimic_egress_pulls_total{{result=\"{result}\"}} ");
                metrics
                    .encode()
                    .lines()
                    .find_map(|l| l.strip_prefix(line.as_str()).and_then(|v| v.parse().ok()))
                    .unwrap_or(0u64)
            })
            .sum::<u64>()
    };
    for _ in 0..1500 {
        if counted(&metrics) >= answers {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = stop.send(true);
    task.await.unwrap();
    let requests = *api.seen.lock().unwrap();
    assert!(counted(&metrics) >= answers, "the pulls were not counted");
    Run {
        rig,
        metrics,
        requests,
    }
}

async fn answer(rig: &Rig) -> String {
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(REQUEST.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(5), tcp.read(&mut chunk))
            .await
            .expect("answered in time")
            .unwrap();
        out.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&out).to_string();
        if n == 0 || text.contains("\r\n\r\n") {
            return text;
        }
    }
}

#[tokio::test]
async fn mrt_02_a_200_that_empties_a_mock_snapshot_is_one_warn_and_the_next_calls_get_599() {
    let set = set_of(&["/a", "/b", "/c"]);
    let script = vec![Reply::Empty("mock"), Reply::NotModified("mock")];
    let held = run(Mode::Mock, set, script, Reply::NotModified("mock"), 3).await;
    assert_eq!(held.rig.snapshot.endpoints(), 0);
    let lines = held.rig.logs.messages("mock set emptied").await;
    assert_eq!(lines.len(), 1, "one WARN per emptied set");
    assert_eq!(lines[0]["level"], "WARN");
    assert_eq!(lines[0]["target"], "egress");
    assert_eq!(lines[0]["endpoints"], 3);
    // No snapshot content: the line holds the usual fields and the count.
    let mut fields: Vec<&str> = lines[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        ["endpoints", "level", "message", "target", "timestamp"]
    );
    assert_eq!(held.pulls("emptied"), 1);
    assert_eq!(held.pulls("ok"), 0);
    assert!(held.pulls("not_modified") >= 1);
    assert!(held.requests > 1);
    let miss = answer(&held.rig).await;
    assert!(
        miss.starts_with("HTTP/1.1 599"),
        "a mocked call gets 599 after the set is emptied"
    );
}

#[tokio::test]
async fn mrt_02_the_call_before_the_emptied_pull_is_mocked() {
    // The guard of the case above: with a `304` only, the 3 endpoints stay and `/a` is mocked.
    let held = run(
        Mode::Mock,
        set_of(&["/a", "/b", "/c"]),
        vec![],
        Reply::NotModified("mock"),
        2,
    )
    .await;
    assert_eq!(held.rig.snapshot.endpoints(), 3);
    let hit = answer(&held.rig).await.to_ascii_lowercase();
    assert!(
        hit.starts_with("http/1.1 200") && hit.contains("x-mimic-match"),
        "a mocked call is answered while the set is held"
    );
    assert_eq!(held.rig.logs.messages("mock set emptied").await.len(), 0);
    assert_eq!(held.pulls("emptied"), 0);
    assert_eq!(held.pulls("ok"), 0);
}

async fn plain_ok(mode: Mode, set: EgressSet, announced: &'static str) {
    let held = run(
        mode,
        set,
        vec![Reply::Empty(announced)],
        Reply::NotModified(announced),
        2,
    )
    .await;
    assert_eq!(
        held.rig.logs.messages("mock set emptied").await.len(),
        0,
        "no WARN for a pull that is not emptied"
    );
    assert_eq!(held.pulls("ok"), 1);
    assert_eq!(held.pulls("emptied"), 0);
}

#[tokio::test]
async fn mrt_02_a_sidecar_in_discovery_counts_ok_and_writes_no_warn() {
    plain_ok(Mode::Discovery, set_of(&["/a", "/b", "/c"]), "mock").await;
}

#[tokio::test]
async fn mrt_02_a_sidecar_in_mock_with_an_empty_snapshot_counts_ok_and_writes_no_warn() {
    plain_ok(Mode::Mock, set_of(&[]), "mock").await;
}

#[tokio::test]
async fn mrt_02_a_200_that_announces_discovery_counts_ok_and_writes_no_warn() {
    plain_ok(Mode::Mock, set_of(&["/a", "/b", "/c"]), "discovery").await;
}

#[tokio::test]
async fn mrt_02_a_non_empty_200_in_mock_counts_ok_and_writes_no_warn() {
    // The sidecar holds 3 endpoints in mock and the controller says `mock` with 2 others.
    let held = run(
        Mode::Mock,
        set_of(&["/a", "/b", "/c"]),
        vec![Reply::Set("mock")],
        Reply::NotModified("mock"),
        2,
    )
    .await;
    assert_eq!(held.rig.snapshot.endpoints(), 2, "the set was replaced");
    assert_eq!(
        held.rig.logs.messages("mock set emptied").await.len(),
        0,
        "no WARN for a set that is not empty"
    );
    assert_eq!(held.pulls("ok"), 1);
    assert_eq!(held.pulls("emptied"), 0);
}
