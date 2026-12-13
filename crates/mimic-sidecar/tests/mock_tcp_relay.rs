//! MTC-05, the relay part of MTC-08, and what MTC-04 says passthrough adds: relayed connections
//! in mock are counted by port, logged once per destination and mode period, and sent in
//! `Mimic-Relayed` (spec §7.7, §8 "Relayed connections", #608), in process.

mod common;
#[path = "common/egress_api.rs"]
mod egress_api;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::mock_rig::{Dest, Options, Rig, rig_with, users_set};
use egress_api::{egress_api, start_puller};
use mimic_core::Mode;
use mimic_core::mock::TcpPolicy;
use mimic_sidecar::listener::OriginalDst;
use mimic_sidecar::mode::Announced;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Client-first bytes that are neither HTTP nor TLS, and must never reach a log line.
const CLIENT_BYTES: &[u8] = b"QZ7-relay-payload-91f3\n";
const GREETING: &[u8] = b"5.7.0-mysql\n";

/// A destination at `127.0.0.1:<port>` that writes `greeting` first, then echoes.
async fn destination(greeting: &'static [u8]) -> SocketAddr {
    destination_on("127.0.0.1:0", greeting).await
}

/// The same, listening on `bind`.
async fn destination_on(bind: &str, greeting: &'static [u8]) -> SocketAddr {
    let listener = TcpListener::bind(bind).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                if !greeting.is_empty() && s.write_all(greeting).await.is_err() {
                    return;
                }
                let mut buf = [0u8; 1024];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

/// The original destination of the n-th connection is `targets[n]` (the last one after).
fn in_order(targets: Vec<SocketAddr>) -> OriginalDst {
    let next = Arc::new(AtomicUsize::new(0));
    Arc::new(move |_| {
        let n = next.fetch_add(1, Ordering::SeqCst).min(targets.len() - 1);
        Ok(targets[n])
    })
}

async fn relay_rig(original: OriginalDst) -> Rig {
    rig_with(
        users_set(5),
        100,
        1024,
        None,
        Options {
            tcp: Some(TcpPolicy::Relay),
            original: Some(original),
            ..Options::default()
        },
    )
    .await
}

/// A client-first stream that echoes, kept open.
async fn client_first(rig: &Rig) -> TcpStream {
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(CLIENT_BYTES).await.unwrap();
    let mut back = vec![0u8; CLIENT_BYTES.len()];
    tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut back))
        .await
        .expect("echoed in time")
        .unwrap();
    tcp
}

/// A silent client of a server-first destination, kept open once the greeting came.
async fn silent(rig: &Rig) -> TcpStream {
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    let mut greeting = vec![0u8; GREETING.len()];
    tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut greeting))
        .await
        .expect("greeting in time")
        .unwrap();
    tcp
}

fn relayed_on(rig: &Rig, port: &str) -> u64 {
    rig.counter(&format!("mimic_mock_relayed_total{{port=\"{port}\"}}"))
}

fn port_series(rig: &Rig) -> usize {
    rig.metrics
        .encode()
        .lines()
        .filter(|l| l.starts_with("mimic_mock_relayed_total{"))
        .count()
}

fn announced(mode: Mode, tcp: &str) -> Announced {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("mimic-mode", mode.as_str().parse().unwrap());
    headers.insert("mimic-mock-tcp", tcp.parse().unwrap());
    Announced::from_headers(&headers)
}

async fn wait(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..500 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timeout: {what}");
}

// --- MTC-05 -------------------------------------------------------------------------------

#[tokio::test]
async fn mtc_05_relays_are_counted_by_port_logged_once_and_sent_in_the_next_pull() {
    let a = destination(b"").await;
    let b = destination(GREETING).await;
    let rig = relay_rig(in_order(vec![a, a, a, b])).await;
    let mut open = Vec::new();
    for _ in 0..3 {
        open.push(client_first(&rig).await);
    }
    open.push(silent(&rig).await);
    assert_eq!(relayed_on(&rig, &a.port().to_string()), 3);
    assert_eq!(relayed_on(&rig, &b.port().to_string()), 1);
    assert_eq!(
        rig.counter("mimic_mock_connections_total{decision=\"tunnel\"}"),
        4
    );
    let lines = rig.logs.messages("tcp relayed in mock").await;
    assert_eq!(lines.len(), 2, "one INFO per destination");
    let by_destination: Vec<(String, String)> = lines
        .iter()
        .map(|l| {
            assert_eq!(l["level"], "INFO");
            (
                l["destination"].as_str().unwrap().to_string(),
                l["traffic"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert!(by_destination.contains(&(a.to_string(), "tcp".into())));
    assert!(by_destination.contains(&(b.to_string(), "silent".into())));

    // The next pull sends both, in address order.
    let (low, high) = if a.port() < b.port() { (a, b) } else { (b, a) };
    let dir = tempfile::tempdir().unwrap();
    let api = egress_api(vec![], ("mock", Some("relay"))).await;
    start_puller(
        &api,
        dir.path(),
        rig.snapshot.clone(),
        Duration::from_secs(3600),
    );
    wait("a pull", || api.count() >= 1).await;
    assert_eq!(api.relayed()[0], vec![format!("{low},{high}")]);

    rig.logs.settled().await;
    let canary = String::from_utf8_lossy(CLIENT_BYTES).trim().to_string();
    assert!(
        !rig.logs.text().contains(&canary),
        "a log line holds client bytes"
    );
    drop(open);
}

#[tokio::test]
async fn mtc_05_ports_past_32_count_as_other_and_the_header_ends_with_more() {
    let mut targets = Vec::new();
    for _ in 0..40 {
        targets.push(destination(b"").await);
    }
    let rig = relay_rig(in_order(targets.clone())).await;
    for _ in 0..40 {
        drop(client_first(&rig).await);
    }
    assert_eq!(port_series(&rig), 33, "32 ports and other");
    assert_eq!(relayed_on(&rig, "other"), 8);
    let header = rig.mode.relayed_header().expect("a header");
    let tokens: Vec<&str> = header.split(',').collect();
    assert_eq!(tokens.len(), 9);
    assert_eq!(tokens[8], "more");
    let mut sorted = targets.clone();
    sorted.sort();
    let first: Vec<String> = sorted.iter().take(8).map(ToString::to_string).collect();
    assert_eq!(
        tokens[..8],
        first.iter().map(String::as_str).collect::<Vec<_>>()[..]
    );
}

#[tokio::test]
async fn mtc_05_three_hundred_destinations_write_256_lines_then_one_warning() {
    // One destination listener on every local address: 300 original destinations differ by
    // address in 127.0.0.0/8.
    let echo = destination_on("0.0.0.0:0", b"").await;
    let next = Arc::new(AtomicUsize::new(0));
    let original: OriginalDst = Arc::new(move |_| {
        let n = next.fetch_add(1, Ordering::SeqCst);
        let ip = Ipv4Addr::new(127, 0, 1 + (n / 200) as u8, 1 + (n % 200) as u8);
        Ok(SocketAddr::new(IpAddr::V4(ip), echo.port()))
    });
    let rig = relay_rig(original).await;
    for _ in 0..300 {
        drop(client_first(&rig).await);
    }
    assert_eq!(rig.logs.messages("tcp relayed in mock").await.len(), 256);
    let limit = rig.logs.messages("tcp relay log limit reached").await;
    assert_eq!(limit.len(), 1);
    assert_eq!(limit[0]["level"], "WARN");
    assert!(
        rig.mode
            .relayed_header()
            .expect("a header")
            .ends_with(",more"),
        "a full set sends more"
    );
}

#[tokio::test]
async fn mtc_05_out_of_mock_nothing_is_sent_and_a_new_period_starts_empty() {
    let a = destination(b"").await;
    let rig = relay_rig(in_order(vec![a])).await;
    drop(client_first(&rig).await);
    assert_eq!(rig.mode.relayed_header(), Some(a.to_string()));
    rig.mode.observe(announced(Mode::Discovery, "relay")).await;
    assert_eq!(rig.mode.relayed_header(), None);
    rig.mode.observe(announced(Mode::Mock, "relay")).await;
    assert_eq!(rig.mode.relayed_header(), None, "the set is emptied");
    drop(client_first(&rig).await);
    assert_eq!(rig.mode.relayed_header(), Some(a.to_string()));
    assert_eq!(rig.logs.messages("tcp relayed in mock").await.len(), 2);
}

// --- MTC-04: passthrough is not relayed ---------------------------------------------------

#[tokio::test]
async fn mtc_04_passthrough_connections_are_not_relayed() {
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        Options {
            passthrough: "127.0.0.1",
            dest: Dest::Hold {
                greeting: b"",
                reply: b"S",
            },
            ..Options::default()
        },
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(CLIENT_BYTES).await.unwrap();
    let mut answer = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut answer))
        .await
        .expect("relayed in time")
        .unwrap();
    assert_eq!(port_series(&rig), 0);
    assert!(rig.logs.messages("tcp relayed in mock").await.is_empty());
    assert_eq!(rig.mode.relayed_header(), None);
}

// --- MTC-08, relay ------------------------------------------------------------------------

#[tokio::test]
async fn mtc_08_a_tunnel_open_at_a_switch_to_mock_with_relay_is_a_relayed_connection() {
    let a = destination(b"").await;
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        Options {
            mode: Some(Mode::Discovery),
            original: Some(in_order(vec![a])),
            ..Options::default()
        },
    )
    .await;
    let mut tunnel = client_first(&rig).await;
    rig.mode.observe(announced(Mode::Mock, "relay")).await;
    wait("A counted", || relayed_on(&rig, &a.port().to_string()) == 1).await;
    tunnel.write_all(CLIENT_BYTES).await.unwrap();
    let mut back = vec![0u8; CLIENT_BYTES.len()];
    tokio::time::timeout(Duration::from_secs(5), tunnel.read_exact(&mut back))
        .await
        .expect("A still echoes")
        .unwrap();
    let lines = rig.logs.messages("tcp relayed in mock").await;
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["destination"], a.to_string().as_str());
    assert_eq!(rig.mode.relayed_header(), Some(a.to_string()));
    // Counted once for the period, whatever else changes.
    rig.mode.observe(announced(Mode::Mock, "relay")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(relayed_on(&rig, &a.port().to_string()), 1);
}
