//! Run as a mimic-sidecar integration test in a disposable checkout, with --nocapture.
#![forbid(unsafe_code)]
mod common;
use common::mesh_pods::{H1Client, Pod, view_on};
use mimic_sidecar::{
    discovery::{Discovery, DiscoveryConfig},
    listener::Direction,
    mesh::{MeshConfig, MeshState},
};
use std::time::Instant;

#[tokio::test]
async fn compare_local_paths() {
    let pod = Pod::http1("ok", 0).await;
    let original = Pod::http1("unexpected", 0).await;
    let dst = pod.addr;
    let plain = common::fixture(Direction::Outbound, move |_| Some(dst)).await;
    let discovery = Discovery::start(&DiscoveryConfig::default(), None).unwrap();
    let capture =
        common::fixture_discovery(Direction::Outbound, &discovery, move |_| Some(dst)).await;
    let state = MeshState::new(&MeshConfig {
        enabled: true,
        seed: Some(9),
        ..MeshConfig::default()
    });
    state.hold(view_on(original.addr, &[dst], 0, true), "\"1-a\"");
    let routed = common::fixture_mesh(original.addr, &state, None).await;
    let cases = [
        ("direct", dst),
        ("proxy", plain.addr),
        ("discovery", capture.addr),
        ("mesh", routed.addr),
    ];
    for round in 0..4 {
        for i in 0..4 {
            let (name, addr) = cases[(i + round) % 4];
            let mut client = H1Client::connect(addr).await;
            let mut lat = Vec::with_capacity(400);
            for j in 0..440 {
                let a = Instant::now();
                let (head, body) = client.get("/panier/42").await;
                let us = a.elapsed().as_micros();
                assert!(head.starts_with("HTTP/1.1 200"));
                assert_eq!(body, "ok");
                if j >= 40 {
                    lat.push(us);
                }
            }
            lat.sort_unstable();
            println!(
                "MEASURE,{round},{name},400,{},{},{}",
                lat[199], lat[379], lat[395]
            );
        }
    }
    assert_eq!(original.counts.requests(), 0);
    assert_eq!(pod.counts.requests(), 4 * 4 * 440);
    println!(
        "OBSERVED {} {}",
        pod.counts.requests(),
        original.counts.requests()
    );
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    println!(
        "CAPTURE {:?}",
        capture
            .metrics
            .encode()
            .lines()
            .filter(|l| l.starts_with("mimic_discovery_exchanges_total"))
            .collect::<Vec<_>>()
    );
}
