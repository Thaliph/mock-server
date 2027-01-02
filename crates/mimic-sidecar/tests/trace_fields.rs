//! TRC-01 to TRC-03 and TRC-05: the trace fields of the application cross the sidecar without a
//! change, and a mock does not depend on them (spec §4.2, §12.62). TRC-04, the gateway, is in
//! `gateway_route.rs`.

mod common;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use common::mesh_pods::{Svc, cluster_ip, mesh_state};
use common::mock_rig::{AUTHORITY, Options, limits, rig_with};
use common::tls_rig::{authority, ca_state, pem, provider, tls_to};
use common::trace::{
    GRPC_MESSAGE, Proto, REQUEST, Refusals, TRACE_ID, TracePod, assert_answered, call, fields,
    trace_fields,
};
use common::{
    capture_logs, fixture, fixture_configured, fixture_discovery, fixture_mesh, fixture_mesh_on,
    until,
};
use mimic_core::discovery::egress::EgressSet;
use mimic_core::discovery::observed::Observation;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Direction as CoreDirection, Exchange, Report, Via};
use mimic_core::discovery::scope::ScopeKey;
use mimic_core::proxy::tls::Exclusions;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig};
use mimic_sidecar::listener::Direction;
use mimic_sidecar::tls::intercept::{Interception, TlsMetrics};
use rcgen::{CertificateParams, KeyPair, SanType};
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

const CART: (&str, &str) = ("cart.shop.svc", "/pkg.Cart/Get");

/// Sends one request with the trace fields and one without them to `addr`: `pod` gets the first
/// one unchanged, and the second one with no trace field.
async fn crosses(addr: SocketAddr, pod: &TracePod, proto: Proto, what: &str) {
    let what = format!("{what}, {proto:?}");
    let before = pod.seen().len();
    for sent in [&REQUEST[..], &[]] {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let got = call(tcp, proto, CART, sent).await;
        assert_answered(&got, proto, &what);
    }
    let seen: Vec<_> = pod.seen()[before..].iter().map(trace_fields).collect();
    assert_eq!(seen, [fields(&REQUEST), fields(&[])], "{what}");
}

#[tokio::test]
async fn trc_01_trace_fields_cross_the_sidecar_in_none_and_discovery_on_both_sides() {
    let logs = capture_logs();
    for proto in Proto::ALL {
        for direction in [Direction::Inbound, Direction::Outbound] {
            let pod = TracePod::start(proto).await;
            let dst = pod.addr;
            let none = fixture(direction, move |_| Some(dst)).await;
            crosses(none.addr, &pod, proto, &format!("none, {direction:?}")).await;

            let recorder =
                Discovery::start(&DiscoveryConfig::default(), Some("pod-a".into())).unwrap();
            let discovery = fixture_discovery(direction, &recorder, move |_| Some(dst)).await;
            let what = format!("discovery, {direction:?}");
            crosses(discovery.addr, &pod, proto, &what).await;
        }
    }
    logs.access_exactly(24).await;
    assert!(!logs.text().contains(TRACE_ID), "a log line has a trace id");
}

#[tokio::test]
async fn trc_02_trace_fields_cross_an_intercepted_tls_connection() {
    let _logs = capture_logs();
    for proto in Proto::ALL {
        let alpn: &[u8] = if proto.h2() { b"h2" } else { b"http/1.1" };
        let (pod_ca, pod_root) = authority("pods");
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::DnsName(CART.0.try_into().unwrap())];
        let cert = params.signed_by(&key, &pod_ca).unwrap();
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        config.alpn_protocols = vec![alpn.to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let pod = TracePod::start_with(proto, Refusals::default(), Some(acceptor)).await;

        let trust = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(trust.path().join("trust/0")).unwrap();
        std::fs::write(trust.path().join("trust/0/image-ca.pem"), pem(&pod_root)).unwrap();
        let (ca, root) = ca_state();
        let interception = Interception::new(
            Exclusions::parse("").unwrap(),
            Some(ca),
            Vec::<PathBuf>::new(),
            trust.path().to_path_buf(),
            TlsMetrics::register(&mut Metrics::new("sidecar", "test")),
        );
        let dst = pod.addr;
        let sidecar = fixture_configured(
            Direction::Outbound,
            move |_| Some(dst),
            |shared| shared.with_tls(interception),
        )
        .await;
        // The client trusts the authority of mimic only: the sidecar decrypts the connection.
        let tls = tls_to(sidecar.addr, &root, CART.0, alpn).await;
        let got = call(tls, proto, CART, &REQUEST).await;
        assert_answered(&got, proto, &format!("tls, {proto:?}"));
        let seen: Vec<_> = pod.seen().iter().map(trace_fields).collect();
        assert_eq!(seen, [fields(&REQUEST)], "{proto:?}");
    }
}

/// One route of `shop/cart`: a header change and a mirror of each request.
const ROUTE: &str = r#"{"name":"shop/trace","rules":[{"backends":[{"port":80,"service":"shop/cart-v1","weight":1}],"filters":{"mirrors":[{"denominator":100,"numerator":100,"port":80,"service":"shop/cart-copy"}],"requestHeaders":{"remove":["x-debug"],"set":[{"name":"x-env","value":"prod"}]}},"matches":[{"path":{"type":"PathPrefix","value":"/"}}]}]}"#;

#[tokio::test]
async fn trc_03_trace_fields_cross_the_mesh_with_a_retry_a_header_change_and_a_mirror() {
    let _logs = capture_logs();
    for proto in Proto::ALL {
        let refusals = Refusals::default();
        let pods = [
            TracePod::start_with(proto, refusals.clone(), None).await,
            TracePod::start_with(proto, refusals.clone(), None).await,
        ];
        let copy = TracePod::start(proto).await;
        let addrs = pods.each_ref().map(|p| p.addr);
        let state = mesh_state(
            &[
                Svc::new("shop/cart", "127.0.0.1", 80, &[]).routes(ROUTE),
                Svc::new("shop/cart-v1", "", 80, &addrs).headless(),
                Svc::new("shop/cart-copy", "", 80, &[copy.addr]).headless(),
            ],
            |_| {},
        );
        let sidecar = fixture_mesh(cluster_ip(), &state, None).await;
        refusals.refuse_next(&addrs.map(|a| (a, a)).into());
        let tcp = TcpStream::connect(sidecar.addr).await.unwrap();
        let got = call(tcp, proto, CART, &REQUEST).await;
        assert_answered(&got, proto, &format!("mesh, {proto:?}"));

        for (n, pod) in pods.iter().enumerate() {
            let seen = pod.seen();
            assert_eq!(seen.len(), 1, "{proto:?}: the tries on pod {n}");
            assert_eq!(trace_fields(&seen[0]), fields(&REQUEST), "{proto:?}: {n}");
            assert_eq!(seen[0]["x-env"], "prod", "{proto:?}: the route changed it");
            assert!(!seen[0].contains_key("x-debug"), "{proto:?}: removed");
        }
        until("the copy", || copy.seen().len() == 1).await;
        let copied = trace_fields(&copy.seen()[0]);
        assert_eq!(copied, fields(&REQUEST), "{proto:?}: the copy");
    }
}

#[tokio::test]
async fn trc_03_trace_fields_cross_the_inbound_side_of_the_mesh() {
    let _logs = capture_logs();
    for proto in Proto::ALL {
        let app = TracePod::start(proto).await;
        let dst = app.addr;
        let state = mesh_state(&[], |_| {});
        let sidecar = fixture_mesh_on(
            Direction::Inbound,
            Arc::new(move |_| Ok(dst)),
            &state,
            None,
            |shared| shared,
        )
        .await;
        crosses(sidecar.addr, &app, proto, "mesh, inbound").await;
    }
}

/// One call of `path`, recorded with the trace fields of the application in its request.
fn recorded(report: &mut Report, path: &str, grpc: bool) {
    let (media, body): (_, &[u8]) = if grpc {
        ("application/grpc", GRPC_MESSAGE)
    } else {
        ("application/json", br#"{"id":1}"#)
    };
    let trailers: &[(&str, &str)] = if grpc { &[("grpc-status", "0")] } else { &[] };
    let mut request = REQUEST.to_vec();
    if grpc {
        request.push(("content-type", media));
    }
    report.record_at(
        ScopeKey::Authority(AUTHORITY.into()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &limits(),
        &Redactor::default(),
        &Exchange {
            direction: CoreDirection::Outbound,
            port: 8080,
            method: if grpc { "POST" } else { "GET" },
            path,
            status: 200,
            head_ms: 1,
            host: None,
            grpc,
            grpc_schema: None,
            observation: Observation {
                query: "",
                req_headers: &request,
                req_body: grpc.then_some(GRPC_MESSAGE),
                resp_headers: &[("content-type", media)],
                resp_body: Some(body),
                resp_trailers: trailers,
                resp_marks: &[],
            },
        },
    );
}

#[tokio::test]
async fn trc_05_a_mock_does_not_depend_on_the_trace_and_adds_no_trace_field() {
    let mut report = Report::new(None);
    recorded(&mut report, "/users/1", false);
    recorded(&mut report, "/pkg.Greeter/Hello", true);
    let rig = rig_with(
        EgressSet::project(&report),
        0,
        1024,
        None,
        Options::default(),
    )
    .await;
    let other = [(
        "traceparent",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00",
    )];
    for (proto, path, status) in [
        (Proto::Http1, "/users/1", 200),
        (Proto::Http2, "/users/1", 200),
        (Proto::Grpc, "/pkg.Greeter/Hello", 200),
        (Proto::Http1, "/unknown", 599),
        (Proto::Http2, "/unknown", 599),
        (Proto::Grpc, "/pkg.Greeter/Unknown", 599),
    ] {
        let mut answers = BTreeMap::new();
        for (n, trace) in [&REQUEST[..], &other[..], &[]].into_iter().enumerate() {
            let tcp = TcpStream::connect(rig.addr).await.unwrap();
            let got = call(tcp, proto, (AUTHORITY, path), trace).await;
            assert_eq!(got.status, status, "{proto:?} {path}, trace {n}");
            assert_eq!(trace_fields(&got.headers), fields(&[]), "{proto:?} {path}");
            let tier = got.headers.get("x-mimic-match").cloned();
            answers.insert(n, (tier, got.body, got.trailers));
        }
        assert!(
            answers.values().all(|a| *a == answers[&0]),
            "{proto:?} {path}: the same answer for each trace"
        );
    }
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0, "no onward call");
    rig.logs.access_exactly(18).await;
    assert!(
        !rig.logs.text().contains(TRACE_ID),
        "a log line has a trace id"
    );
}
