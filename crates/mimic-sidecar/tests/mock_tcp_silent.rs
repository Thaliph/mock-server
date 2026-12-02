//! MTC-03, MTC-04 and the refuse part of MTC-08: silent clients under `refuse`, opaque traffic
//! to a passthrough IP entry, and the closes at a switch or a policy change (spec §8 "Opaque
//! TCP in mock" and "Switching", #608), in process.

mod common;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use common::mock_rig::{Dest, Options, Rig, rig_with, users_set};
use mimic_core::Mode;
use mimic_core::mock::TcpPolicy;
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig};
use mimic_sidecar::mode::Announced;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 0xd2, 0x16, 0x2f];
const GREETING: &[u8] = b"5.7.0-mysql\n";
const REQUEST: &str = "GET /users/1 HTTP/1.1\r\nhost: users.test:8080\r\n\r\n";

fn decision(rig: &Rig, decision: &str) -> u64 {
    rig.counter(&format!(
        "mimic_mock_connections_total{{decision=\"{decision}\"}}"
    ))
}

async fn tcp_rig(options: Options) -> Rig {
    rig_with(users_set(5), 100, 1024, None, options).await
}

/// When the client sees its connection end, at most `limit` after `from`.
async fn end_of(tcp: &mut TcpStream, from: Instant, limit: Duration) -> Option<Duration> {
    let mut buf = [0u8; 64];
    let left = limit.checked_sub(from.elapsed())?;
    match tokio::time::timeout(left, tcp.read(&mut buf)).await {
        Ok(Ok(0) | Err(_)) => Some(from.elapsed()),
        Ok(Ok(_)) | Err(_) => None,
    }
}

fn announced(mode: Mode, tcp: Option<&str>) -> Announced {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("mimic-mode", mode.as_str().parse().unwrap());
    if let Some(tcp) = tcp {
        headers.insert("mimic-mock-tcp", tcp.parse().unwrap());
    }
    Announced::from_headers(&headers)
}

// --- MTC-03 -------------------------------------------------------------------------------

#[tokio::test]
async fn mtc_03_refuse_never_connects_a_silent_client_and_closes_it_after_30_s() {
    let rig = tcp_rig(Options {
        tcp: Some(TcpPolicy::Refuse),
        dest: Dest::Hold {
            greeting: GREETING,
            reply: b"",
        },
        ..Options::default()
    })
    .await;
    let silent = async {
        let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
        let accepted = Instant::now();
        let mut end = Box::pin(end_of(&mut tcp, accepted, Duration::from_secs(32)));
        tokio::select! {
            _ = &mut end => panic!("closed before 5 s"),
            () = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
        assert_eq!(rig.accepted.load(Ordering::SeqCst), 0, "connected");
        end.await
    };
    let http = async {
        let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        tcp.write_all(REQUEST.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tokio::time::timeout(Duration::from_secs(5), tcp.read(&mut buf))
                .await
                .expect("answered in time")
                .unwrap();
            assert!(n > 0, "closed without an answer");
            head.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&head).to_string()
    };
    let other = async {
        let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
        let accepted = Instant::now();
        tokio::time::sleep(Duration::from_secs(2)).await;
        tcp.write_all(&SSL_REQUEST).await.unwrap();
        end_of(&mut tcp, accepted, Duration::from_secs(4)).await
    };
    let (silent, head, other) = tokio::join!(silent, http, other);
    let ended = silent.expect("the silent client was not closed within 32 s");
    assert!(
        ended >= Duration::from_secs(30) && ended <= Duration::from_secs(31),
        "closed outside 30 s to 31 s"
    );
    assert!(
        head.contains("x-mimic-match")
            || (head.starts_with("HTTP/1.1 599") && head.contains("x-mimic-miss: 1")),
        "not an answer of the mock"
    );
    assert!(other.is_some(), "non-HTTP bytes were not closed");
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
    let lines = rig.logs.messages("connection").await;
    let silent_closed = lines
        .iter()
        .filter(|l| l["result"] == "mock_closed" && l["traffic"] == "silent")
        .count();
    assert_eq!(silent_closed, 2, "the silent client and the non-HTTP one");
}

// --- MTC-04 -------------------------------------------------------------------------------

#[tokio::test]
async fn mtc_04_opaque_traffic_to_a_passthrough_ip_entry_is_live_with_either_policy() {
    for policy in [TcpPolicy::Relay, TcpPolicy::Refuse] {
        // Client-first.
        let discovery = Discovery::start(&DiscoveryConfig::default(), Some("pod".into())).unwrap();
        let rig = tcp_rig(Options {
            tcp: Some(policy),
            passthrough: "127.0.0.1",
            discovery: Some(discovery.tap()),
            dest: Dest::Hold {
                greeting: b"",
                reply: b"S",
            },
            ..Options::default()
        })
        .await;
        let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
        tcp.write_all(&SSL_REQUEST).await.unwrap();
        let mut answer = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut answer))
            .await
            .expect("relayed in time")
            .unwrap();
        assert_eq!(&answer, b"S");
        assert_eq!(*rig.received.lock().unwrap(), SSL_REQUEST);
        assert_eq!(
            (decision(&rig, "passthrough"), decision(&rig, "tunnel")),
            (1, 0)
        );
        let mut recorded = false;
        for _ in 0..250 {
            let json: serde_json::Value =
                serde_json::from_str(&discovery.report().to_json().unwrap()).unwrap();
            if json["scopes"]["outbound"]
                .as_object()
                .is_some_and(|scopes| scopes.values().any(|s| s["tunnels"]["tcp"] == 1))
            {
                recorded = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(recorded, "not recorded as a tcp tunnel");

        // Silent, to a server-first destination.
        let rig = tcp_rig(Options {
            tcp: Some(policy),
            passthrough: "127.0.0.1",
            dest: Dest::Hold {
                greeting: GREETING,
                reply: b"",
            },
            ..Options::default()
        })
        .await;
        let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
        let started = Instant::now();
        let mut greeting = [0u8; 12];
        tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut greeting))
            .await
            .expect("greeting in time")
            .unwrap();
        let waited = started.elapsed();
        assert_eq!(&greeting, GREETING);
        assert!(
            waited >= Duration::from_secs(1) && waited <= Duration::from_millis(1500),
            "connected outside 1 s to 1.5 s"
        );
        assert_eq!(
            (decision(&rig, "passthrough"), decision(&rig, "tunnel")),
            (1, 0)
        );
    }
}

#[tokio::test]
async fn mtc_04_a_host_entry_does_not_match_opaque_traffic() {
    let rig = tcp_rig(Options {
        tcp: Some(TcpPolicy::Refuse),
        passthrough: "users.test",
        dest: Dest::Hold {
            greeting: b"",
            reply: b"S",
        },
        ..Options::default()
    })
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(&SSL_REQUEST).await.unwrap();
    let ended = end_of(&mut tcp, Instant::now(), Duration::from_secs(1)).await;
    assert!(ended.is_some(), "not closed within 1 s");
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
    assert_eq!(decision(&rig, "closed"), 1);
}

// --- MTC-08, refuse ----------------------------------------------------------------------

/// Opens a client-first tunnel and checks that it echoes.
async fn echoing(rig: &Rig) -> TcpStream {
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(&SSL_REQUEST).await.unwrap();
    let mut answer = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut answer))
        .await
        .expect("relayed in time")
        .unwrap();
    tcp
}

/// Whether a tunnel still carries bytes to the destination.
async fn still_open(rig: &Rig, tcp: &mut TcpStream) -> bool {
    let before = rig.received.lock().unwrap().len();
    if tcp.write_all(b"more").await.is_err() {
        return false;
    }
    for _ in 0..100 {
        if rig.received.lock().unwrap().len() >= before + 4 {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn mtc_08_a_switch_to_mock_with_refuse_closes_tunnels_except_passthrough_ones() {
    // Tunnel A: no passthrough entry. Tunnel P: the destination is a passthrough IP entry.
    // P first: the logs of the last rig made are the ones captured.
    let p = tcp_rig(Options {
        mode: Some(Mode::Discovery),
        passthrough: "127.0.0.1",
        dest: Dest::Hold {
            greeting: b"",
            reply: b"S",
        },
        ..Options::default()
    })
    .await;
    let a = tcp_rig(Options {
        mode: Some(Mode::Discovery),
        dest: Dest::Hold {
            greeting: b"",
            reply: b"S",
        },
        ..Options::default()
    })
    .await;
    let mut tunnel_a = echoing(&a).await;
    let mut tunnel_p = echoing(&p).await;
    for rig in [&a, &p] {
        rig.mode
            .observe(announced(Mode::Mock, Some("refuse")))
            .await;
    }
    let ended = end_of(&mut tunnel_a, Instant::now(), Duration::from_secs(1)).await;
    assert!(ended.is_some(), "A not closed within 1 s");
    let closed: Vec<_> = a
        .logs
        .messages("connection")
        .await
        .into_iter()
        .filter(|l| l["result"] == "mock_closed")
        .collect();
    assert_eq!(closed.len(), 1, "one mock_closed line for A");
    assert!(still_open(&p, &mut tunnel_p).await, "P was closed");
}

#[tokio::test]
async fn mtc_08_a_change_to_refuse_in_mock_closes_relayed_tunnels_and_back_to_relay_closes_none() {
    let rig = tcp_rig(Options {
        dest: Dest::Hold {
            greeting: b"",
            reply: b"S",
        },
        ..Options::default()
    })
    .await;
    let mut relayed = echoing(&rig).await;
    rig.mode
        .observe(announced(Mode::Mock, Some("refuse")))
        .await;
    let ended = end_of(&mut relayed, Instant::now(), Duration::from_secs(1)).await;
    assert!(
        ended.is_some(),
        "the relayed tunnel was not closed within 1 s"
    );

    // Back to relay: nothing is closed, and the next stream is relayed.
    rig.mode.observe(announced(Mode::Mock, Some("relay"))).await;
    let mut next = echoing(&rig).await;
    rig.mode.observe(announced(Mode::Mock, Some("relay"))).await;
    assert!(still_open(&rig, &mut next).await, "closed by relay");
}

#[tokio::test]
async fn mtc_08_a_passthrough_tunnel_stays_open_when_the_policy_turns_refuse() {
    let rig = tcp_rig(Options {
        passthrough: "127.0.0.1",
        dest: Dest::Hold {
            greeting: b"",
            reply: b"S",
        },
        ..Options::default()
    })
    .await;
    let mut tunnel = echoing(&rig).await;
    rig.mode
        .observe(announced(Mode::Mock, Some("refuse")))
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        still_open(&rig, &mut tunnel).await,
        "the passthrough tunnel was closed"
    );
}

#[tokio::test]
async fn mtc_08_a_connection_still_in_detection_at_the_switch_to_refuse_sends_no_byte() {
    let rig = tcp_rig(Options {
        mode: Some(Mode::Discovery),
        dest: Dest::Hold {
            greeting: b"",
            reply: b"S",
        },
        ..Options::default()
    })
    .await;
    // Accepted and connected in discovery; the client has not spoken yet.
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    for _ in 0..500 {
        if rig.accepted.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1, "not connected");
    rig.mode
        .observe(announced(Mode::Mock, Some("refuse")))
        .await;
    tcp.write_all(&SSL_REQUEST).await.unwrap();
    let ended = end_of(&mut tcp, Instant::now(), Duration::from_secs(1)).await;
    assert!(ended.is_some(), "not closed within 1 s");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        rig.received.lock().unwrap().is_empty(),
        "bytes reached the destination after the switch"
    );
}

#[tokio::test]
async fn mtc_03_a_refused_silent_client_that_closes_or_stalls_in_the_wait_is_written_and_counted() {
    let rig = tcp_rig(Options {
        tcp: Some(TcpPolicy::Refuse),
        stall: Some(Duration::from_secs(2)),
        ..Options::default()
    })
    .await;
    // Closes during the wait.
    let tcp = TcpStream::connect(rig.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    drop(tcp);
    // Sends an incomplete prefix during the wait, then stalls.
    let mut stalled = TcpStream::connect(rig.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    stalled.write_all(b"GE").await.unwrap();
    let ended = end_of(&mut stalled, Instant::now(), Duration::from_secs(4)).await;
    assert!(ended.is_some(), "the stalled client was not closed");
    let mut lines = Vec::new();
    for _ in 0..100 {
        lines = rig
            .logs
            .messages("connection")
            .await
            .into_iter()
            .filter(|l| l["result"] == "mock_closed" && l["traffic"] == "silent")
            .collect();
        if lines.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(lines.len(), 2, "one line for each client");
    assert_eq!(decision(&rig, "closed"), 2);
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
}
