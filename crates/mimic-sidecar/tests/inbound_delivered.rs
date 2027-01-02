//! PRX-35: `mimic_inbound_delivered_total` counts the inbound HTTP requests written to the app,
//! and only those (spec §9 "Attempt, delivery and status").

#[path = "common/certificate_api.rs"]
mod certificate_api;
mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use certificate_api::{Authority, IDENTITY, leaf, uri};
use common::admission::{App, contract, full_queue, hold_slot, inbound, rig, spawn_call};
use common::mesh_pods::{H1Client, Svc, h2_call, mesh_state, meshed};
use common::{
    Fixture, capture_logs, closed_port, counted, fixture, fixture_configured, fixture_mesh,
    h2_client, h2_send, metric, until,
};
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::client::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::mesh::identity::Identity;
use mimic_core::mesh::tls::TlsMode;
use mimic_mesh_tls::{Credentials, MeshKey};
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::listener::Direction;
use mimic_sidecar::load::{LoadConfig, Marker};
use mimic_sidecar::mesh::certificate::CertificateState;
use mimic_sidecar::mode::{ModeConfig, ModeState};
use rustls::pki_types::ServerName;
use rustls::time_provider::DefaultTimeProvider;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

const NAME: &str = "mimic_inbound_delivered_total{";
const GET: &[u8] = b"GET /a HTTP/1.1\r\nHost: cart.shop.svc\r\n\r\n";

/// The four series: (`http1`, `h2`) without mutual TLS of the mesh, then with it.
fn delivered(f: &Fixture) -> [f64; 4] {
    let scrape = f.metrics.encode();
    let one = |protocol: &str, mesh_tls: &str| {
        let line = format!("{NAME}protocol=\"{protocol}\",mesh_tls=\"{mesh_tls}\"}}");
        assert!(scrape.contains(&line), "a series is missing");
        metric(&scrape, &line, &[])
    };
    [
        one("http1", "false"),
        one("h2", "false"),
        one("http1", "true"),
        one("h2", "true"),
    ]
}

#[tokio::test]
async fn prx_35_each_request_written_to_the_app_counts_once() {
    let _logs = capture_logs();
    let app = App::http1(0).await;
    let at = app.addr;
    let f = fixture(Direction::Inbound, move |_| Some(at)).await;
    assert_eq!(delivered(&f), [0.0; 4], "the series exist from the start");

    let mut client = H1Client::connect(f.addr).await;
    // Three requests in one write, then one in two writes.
    client.send(&GET.repeat(3)).await;
    for _ in 0..3 {
        client.read().await.expect("an answer");
    }
    let (start, end) = GET.split_at(20);
    client.send(start).await;
    until("the app has the start of the head", || {
        app.per_conn() == [3 * GET.len() + start.len()]
    })
    .await;
    assert_eq!(delivered(&f)[0], 3.0, "half a head is not a delivery");
    client.send(end).await;
    client.read().await.expect("an answer");
    assert_eq!(delivered(&f), [4.0, 0.0, 0.0, 0.0]);

    let app = App::h2c(0).await;
    let at = app.addr;
    let f = fixture(Direction::Inbound, move |_| Some(at)).await;
    for _ in 0..3 {
        let answer = h2_call(f.addr, "GET", Vec::new()).await.unwrap();
        assert_eq!(answer.status, 200);
    }
    assert_eq!(delivered(&f), [0.0, 3.0, 0.0, 0.0]);
}

#[tokio::test]
async fn prx_35_a_request_without_an_answer_counts_as_delivered() {
    let _logs = capture_logs();
    // `App::http1` holds the answer: the delivery is counted before it.
    let app = App::http1(60_000).await;
    let at = app.addr;
    let f = fixture(Direction::Inbound, move |_| Some(at)).await;
    let mut client = H1Client::connect(f.addr).await;
    client.send(GET).await;
    counted(
        &f.metrics,
        "mimic_inbound_delivered_total{protocol=\"http1\",mesh_tls=\"false\"} 1",
    )
    .await;
    assert_eq!(
        metric(&f.metrics.encode(), "mimic_http_requests_total{", &[]),
        0.0,
        "no status yet"
    );
}

#[tokio::test]
async fn prx_35_an_app_that_refuses_the_connection_gets_no_delivery() {
    let _logs = capture_logs();
    let closed = closed_port().await;
    let state = meshed(Some("cart-7d9f-x2k"), |_| {});
    let f = inbound(closed, &state, |s| s).await;
    let mut client = H1Client::connect(f.addr).await;
    client.send(GET).await;
    let (head, _) = client.read().await.expect("an answer");
    assert!(head.starts_with("HTTP/1.1 503"), "not a 503");
    let answer = h2_call(f.addr, "GET", Vec::new()).await.unwrap();
    assert_eq!(answer.status, 503);
    assert_eq!(delivered(&f), [0.0; 4]);

    // Without the mesh the connection is reset.
    let f = fixture(Direction::Inbound, move |_| Some(closed)).await;
    let mut client = H1Client::connect(f.addr).await;
    client.send(GET).await;
    let h2 = h2_call(f.addr, "GET", Vec::new()).await;
    assert!(client.read().await.is_none(), "an answer");
    assert!(h2.is_err(), "an answer on h2");
    assert_eq!(delivered(&f), [0.0; 4]);
}

#[tokio::test]
async fn prx_35_a_refused_admission_is_not_a_delivery() {
    let _logs = capture_logs();
    let app = App::http1(600).await;
    let state = meshed(Some("cart-7d9f-x2k"), |_| {});
    state.hold(contract(1, 1000), "\"1-a\"");
    let f = inbound(app.addr, &state, |s| s).await;
    let (mut held, mut filler) = full_queue(&f, &app, &state).await;
    let mut refused = H1Client::connect(f.addr).await;
    refused.send(GET).await;
    let (head, _) = refused.read().await.expect("an answer");
    assert!(head.starts_with("HTTP/1.1 503"), "not refused");
    let (head, _) = filler.read().await.expect("an answer");
    assert!(head.starts_with("HTTP/1.1 503"), "the filler waited");
    held.read().await.expect("an answer");
    assert_eq!(delivered(&f), [1.0, 0.0, 0.0, 0.0], "only the held one");
}

#[tokio::test]
async fn prx_35_a_refused_admission_on_h2c_is_not_a_delivery() {
    let _logs = capture_logs();
    let (app, state, f) = rig(contract(1, 1000), 1000).await;
    let mut client = h2_client(f.addr).await;
    let held = hold_slot(&app, &client).await;
    let queued = spawn_call(&client, "/");
    until("the second stream is queued", || {
        state.admission_counts_for_test().depth == 1
    })
    .await;
    let refused = h2_send(&mut client, "GET", "/", &[], Vec::new()).await;
    assert_eq!(refused.unwrap().status, 503);
    assert_eq!(queued.await.unwrap().status, 503);
    assert_eq!(held.await.unwrap().status, 200);
    assert_eq!(delivered(&f), [0.0, 1.0, 0.0, 0.0], "only the held one");
}

#[tokio::test]
async fn prx_35_a_request_that_the_load_marker_refuses_is_not_a_delivery() {
    let _logs = capture_logs();
    for h2 in [false, true] {
        let app = if h2 {
            App::h2c(0).await.addr
        } else {
            App::http1(0).await.addr
        };
        // Without the root of the deployment, each ticket is refused.
        let config = LoadConfig {
            namespace: "shop".into(),
            deployment: "cart".into(),
            pod: "cart-7d9f-x2k".into(),
            root_der: None,
        };
        let mode =
            ModeState::start(&ModeConfig::default(), &mut Metrics::new("load", "test")).await;
        let marker = Marker::new(config, mode, &mut Metrics::new("load", "test"));
        let f = fixture_configured(
            Direction::Inbound,
            move |_| Some(app),
            |shared| shared.with_load(marker),
        )
        .await;
        if h2 {
            let mut client = h2_client(f.addr).await;
            let ticket = [("mimic-load-run", "x")];
            let answer = h2_send(&mut client, "GET", "/", &ticket, Vec::new()).await;
            assert_eq!(answer.unwrap().status, 599);
            assert_eq!(delivered(&f), [0.0; 4]);
            let answer = h2_send(&mut client, "GET", "/", &[], Vec::new()).await;
            assert_eq!(answer.unwrap().status, 200);
            assert_eq!(delivered(&f), [0.0, 1.0, 0.0, 0.0]);
        } else {
            let mut client = H1Client::connect(f.addr).await;
            client.send(GET).await;
            client.read().await.expect("an answer");
            client
                .send(b"GET /a HTTP/1.1\r\nHost: cart.shop.svc\r\nmimic-load-run: x\r\n\r\n")
                .await;
            let (head, _) = client.read().await.expect("an answer");
            assert!(head.starts_with("HTTP/1.1 599"), "not refused");
            assert_eq!(delivered(&f), [1.0, 0.0, 0.0, 0.0]);
        }
    }
}

#[tokio::test]
async fn prx_35_outbound_requests_do_not_count() {
    let _logs = capture_logs();
    let app = App::http1(0).await;
    let at = app.addr;
    let f = fixture(Direction::Outbound, move |_| Some(at)).await;
    let mut client = H1Client::connect(f.addr).await;
    client.send(GET).await;
    client.read().await.expect("an answer");
    let app = App::h2c(0).await;
    let at = app.addr;
    let h2 = fixture(Direction::Outbound, move |_| Some(at)).await;
    h2_call(h2.addr, "GET", Vec::new()).await.unwrap();
    assert_eq!(delivered(&f), [0.0; 4]);
    assert_eq!(delivered(&h2), [0.0; 4]);
}

fn credentials(authority: &Authority, id: &str) -> Credentials {
    let key = MeshKey::generate().unwrap();
    let mut params = leaf(24 * 3600);
    params.subject_alt_names = vec![uri(id)];
    let cert = authority.sign(&params, key.public_key());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    Credentials::accept(&key, &cert, &authority.pem, now.as_secs()).unwrap()
}

/// An inbound sidecar with the mutual TLS of the mesh in front of `app`.
async fn mesh_tls_fixture(authority: &Authority, app: SocketAddr) -> Fixture {
    let certificate = CertificateState::new(TlsMode::Permissive);
    certificate.install_for_test(credentials(authority, IDENTITY));
    fixture_configured(
        Direction::Inbound,
        move |_| Some(app),
        |shared| {
            shared
                .with_mesh_certificate(certificate)
                .with_mesh_tls(TlsMode::Permissive)
        },
    )
    .await
}

/// A connection of a caller with a certificate of the mesh.
async fn mesh_tls_connect(authority: &Authority, to: SocketAddr) -> TlsStream<TcpStream> {
    let caller = credentials(authority, "spiffe://cluster.local/ns/shop/app/cart");
    let expected = BTreeSet::from([Identity::parse(IDENTITY).unwrap().application]);
    let config = caller
        .caller(expected, Arc::new(DefaultTimeProvider))
        .unwrap();
    let tcp = TcpStream::connect(to).await.unwrap();
    let name = ServerName::try_from("mimic.invalid").unwrap();
    TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .unwrap()
}

#[tokio::test]
async fn prx_35_mutual_tls_of_the_mesh_has_its_own_series() {
    let _logs = capture_logs();
    let authority = Authority::new();
    let app = App::h2c(0).await;
    let f = mesh_tls_fixture(&authority, app.addr).await;
    let tls = mesh_tls_connect(&authority, f.addr).await;
    let (mut sender, connection) =
        http2::handshake::<_, _, Full<Bytes>>(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    tokio::spawn(connection);
    let answer = h2_send(&mut sender, "GET", "/", &[], Vec::new()).await;
    assert_eq!(answer.unwrap().status, 200);
    assert_eq!(delivered(&f), [0.0, 0.0, 0.0, 1.0]);

    let app = App::http1(0).await;
    let f = mesh_tls_fixture(&authority, app.addr).await;
    let mut tls = mesh_tls_connect(&authority, f.addr).await;
    tls.write_all(GET).await.unwrap();
    let mut answer = [0u8; 12];
    tokio::time::timeout(Duration::from_secs(10), tls.read_exact(&mut answer))
        .await
        .expect("an answer in time")
        .unwrap();
    assert_eq!(&answer, b"HTTP/1.1 200");

    let mut plain = H1Client::connect(f.addr).await;
    plain.send(GET).await;
    plain.read().await.expect("an answer");
    assert_eq!(delivered(&f), [1.0, 0.0, 1.0, 0.0]);
}

/// The acceptance check of #977: a caller's sidecar, a pod that is not there, a pod whose app is
/// not there and a good pod.
#[tokio::test]
async fn prx_35_attempts_deliveries_and_statuses_are_three_counts() {
    let _logs = capture_logs();
    const REQUESTS: usize = 40;
    let gone: SocketAddr = closed_port().await;
    let no_app = closed_port().await;
    let broken = inbound(no_app, &meshed(Some("cart-b"), |_| {}), |s| s).await;
    let app = App::http1(0).await;
    let good = inbound(app.addr, &meshed(Some("cart-g"), |_| {}), |s| s).await;
    let service = Svc::new(
        "shop/cart",
        "127.0.0.77",
        80,
        &[gone, broken.addr, good.addr],
    );
    let state = mesh_state(&[service], |_| {});
    let caller = fixture_mesh("127.0.0.77:80".parse().unwrap(), &state, None).await;

    let mut answered = 0;
    for _ in 0..REQUESTS {
        let mut client = H1Client::connect(caller.addr).await;
        client.send(GET).await;
        let (head, _) = client.read().await.expect("an answer");
        answered += usize::from(head.starts_with("HTTP/1.1 200"));
    }
    let scrape = caller.metrics.encode();
    let attempts = |labels: &[&str]| metric(&scrape, "mimic_mesh_attempts_total{", labels);
    let failed = attempts(&["result=\"connect_failed\""]);
    assert!(failed >= 1.0, "no failed connection");
    assert!(attempts(&[]) > REQUESTS as f64, "no second try");
    assert_eq!(
        metric(&scrape, "mimic_mesh_requests_total{", &[]),
        REQUESTS as f64,
        "one status for each request"
    );
    assert!(answered < REQUESTS, "the pod without its app was not tried");
    assert_eq!(delivered(&broken), [0.0; 4], "nothing reached the app");
    assert_eq!(delivered(&good), [answered as f64, 0.0, 0.0, 0.0]);
    assert_eq!(app.counts.requests(), answered);
}
