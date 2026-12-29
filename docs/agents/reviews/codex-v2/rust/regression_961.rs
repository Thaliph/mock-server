//! Proposed integration test in crates/mimic-core/tests. Expected to fail on 577b688.
#![forbid(unsafe_code)]
use mimic_core::mesh::input::{Service, ServicePort, Snapshot, TargetPort};
use mimic_core::ui::map::{Call, Limits, Source, build};
#[test]
fn one_host_two_original_destinations_preserve_logical_counts() {
    let service = |n: &str, ip: &str| Service {
        namespace: "shop".into(),
        name: n.into(),
        cluster_ips: vec![ip.into()],
        ports: vec![ServicePort {
            port: 80,
            name: None,
            target_port: TargetPort::Number(8080),
            app_protocol: None,
        }],
    };
    let mesh = Snapshot {
        services: vec![service("api", "10.96.0.7"), service("cart", "10.96.0.8")],
        deployments: vec![("shop".into(), "toto".into())],
        ..Default::default()
    };
    let src = Source {
        namespace: "shop".into(),
        deployment: "toto".into(),
        calls: vec![Call {
            authority: "localhost:8080".into(),
            exchanges: 100,
            errors: 7,
            dsts: vec!["10.96.0.7:80".into(), "10.96.0.8:80".into()],
        }],
    };
    let graph = build(&[src], Some(&mesh), &Limits::default());
    assert_eq!(graph.dropped.edges, 0);
    let actual = (
        graph.edges.iter().map(|e| e.exchanges).sum::<u64>(),
        graph.edges.iter().map(|e| e.errors).sum::<u64>(),
    );
    assert_eq!(
        actual,
        (100, 7),
        "preserve the total once in an ambiguous bucket without per-destination evidence"
    );
}
