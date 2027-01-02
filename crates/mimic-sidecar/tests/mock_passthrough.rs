//! MCK-14: non-HTTP traffic and passthrough in mock (spec §8), in process. The destination
//! is a listener that counts the connections it accepts and records what it receives. Every
//! wait has a deadline. VM-21: the workload lists that the egress pull of an external sidecar
//! carries (spec §7.11, #887). VM-22: an external sidecar that does not know its mode (#900).

mod common;
#[path = "common/egress_api.rs"]
mod egress_api;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use common::mock_rig::{Dest, Options, Rig, TlsSetup, rig_with, users_set};
use egress_api::{EgressApi, egress_api, start_puller};
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST: &str = "GET /users/1 HTTP/1.1\r\nhost: users.test:8080\r\n\r\n";
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 0xd2, 0x16, 0x2f];

async fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..250 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never: {what}");
}

fn decision(rig: &Rig, decision: &str) -> u64 {
    rig.counter(&format!(
        "mimic_mock_connections_total{{decision=\"{decision}\"}}"
    ))
}

/// Reads one response head and the body it announces.
async fn read_response(tcp: &mut TcpStream) -> String {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = tokio::time::timeout(TIMEOUT, tcp.read(&mut chunk))
            .await
            .expect("answered in time")
            .unwrap();
        assert!(n > 0, "closed: {}", String::from_utf8_lossy(&out));
        out.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&out).to_string();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .map(str::to_string)
                })
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if body.len() >= length {
                return text;
            }
        }
    }
}

fn discovery() -> Discovery {
    Discovery::start(&DiscoveryConfig::default(), Some("pod-a".into())).unwrap()
}

fn outbound_scopes(discovery: &Discovery) -> serde_json::Value {
    let json: serde_json::Value =
        serde_json::from_str(&discovery.report().to_json().unwrap()).unwrap();
    json["scopes"]["outbound"].clone()
}

#[tokio::test]
async fn mck_14_a_client_first_non_http_stream_reaches_its_destination_as_a_tcp_tunnel() {
    let discovery = discovery();
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        Options {
            dest: Dest::Hold {
                greeting: b"",
                reply: b"S",
            },
            discovery: Some(discovery.tap()),
            ..Options::default()
        },
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(&SSL_REQUEST).await.unwrap();
    let mut answer = [0u8; 1];
    tokio::time::timeout(TIMEOUT, tcp.read_exact(&mut answer))
        .await
        .expect("relayed in time")
        .unwrap();
    assert_eq!(&answer, b"S");
    assert_eq!(*rig.received.lock().unwrap(), SSL_REQUEST);
    assert_eq!(decision(&rig, "tunnel"), 1);
    assert_eq!(decision(&rig, "mocked"), 0);
    eventually("the tcp tunnel is recorded", || {
        outbound_scopes(&discovery)
            .as_object()
            .is_some_and(|scopes| scopes.values().any(|s| s["tunnels"]["tcp"] == 1))
    })
    .await;
}

#[tokio::test]
async fn mck_14_a_server_first_destination_is_connected_after_one_second_of_silence() {
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        Options {
            dest: Dest::Hold {
                greeting: b"5.7.0-mysql\n",
                reply: b"",
            },
            ..Options::default()
        },
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    let started = Instant::now();
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
    let mut greeting = [0u8; 12];
    tokio::time::timeout(TIMEOUT, tcp.read_exact(&mut greeting))
        .await
        .expect("greeting in time")
        .unwrap();
    let waited = started.elapsed();
    assert_eq!(&greeting, b"5.7.0-mysql\n");
    assert!(
        waited >= Duration::from_secs(1) && waited <= Duration::from_millis(1500),
        "{waited:?}"
    );
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1);
    assert_eq!(decision(&rig, "tunnel"), 1);
}

#[tokio::test]
async fn mck_14_an_http_request_after_one_second_to_a_silent_destination_is_mocked() {
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        Options {
            dest: Dest::Hold {
                greeting: b"",
                reply: b"",
            },
            ..Options::default()
        },
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1, "connected at 1 s");
    tcp.write_all(REQUEST.as_bytes()).await.unwrap();
    let answer = read_response(&mut tcp).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.to_ascii_lowercase().contains("x-mimic-match"));
    eventually("the destination sees its socket closed", || {
        rig.closed.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1);
    assert!(rig.received.lock().unwrap().is_empty(), "bytes reached it");
    assert_eq!(decision(&rig, "mocked"), 1);
    assert_eq!(decision(&rig, "tunnel"), 0);
}

#[tokio::test]
async fn mck_14_passthrough_http_reaches_the_destination_and_is_recorded() {
    let discovery = discovery();
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        Options {
            passthrough: "users.test",
            dest: Dest::Hold {
                greeting: b"",
                reply:
                    b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\ncontent-type: text/plain\r\n\r\nok",
            },
            discovery: Some(discovery.tap()),
            ..Options::default()
        },
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(REQUEST.as_bytes()).await.unwrap();
    let answer = read_response(&mut tcp).await;
    assert!(answer.ends_with("\r\n\r\nok"), "{answer}");
    assert!(!answer.to_ascii_lowercase().contains("x-mimic-match"));
    assert_eq!(*rig.received.lock().unwrap(), REQUEST.as_bytes());
    assert_eq!(decision(&rig, "passthrough"), 1);
    assert_eq!(decision(&rig, "mocked"), 0);
    eventually("the exchange is recorded", || {
        outbound_scopes(&discovery).to_string().contains("/users/")
    })
    .await;
}

#[tokio::test]
async fn mck_14_other_authorities_stay_mocked_with_a_passthrough_list() {
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        Options {
            passthrough: "other.test",
            ..Options::default()
        },
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(REQUEST.as_bytes()).await.unwrap();
    let answer = read_response(&mut tcp).await;
    assert!(
        answer.to_ascii_lowercase().contains("x-mimic-match"),
        "{answer}"
    );
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
    assert_eq!(decision(&rig, "mocked"), 1);
    assert_eq!(decision(&rig, "passthrough"), 0);
}

/// A TLS ClientHello offering TLS 1.1 at most, with this SNI (the sidecar cannot intercept
/// it, so it is relayed untouched).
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
async fn mck_14_passthrough_tls_reaches_the_destination_and_is_recorded() {
    let discovery = discovery();
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        Options {
            tls: Some(TlsSetup {
                exclude: "",
                ca: None,
            }),
            passthrough: "users.test",
            dest: Dest::Hold {
                greeting: b"",
                reply: b"",
            },
            discovery: Some(discovery.tap()),
            ..Options::default()
        },
    )
    .await;
    let client_hello = hello("users.test");
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(&client_hello).await.unwrap();
    eventually("the destination receives the hello", || {
        *rig.received.lock().unwrap() == client_hello
    })
    .await;
    assert_eq!(decision(&rig, "passthrough"), 1);
    assert_eq!(decision(&rig, "closed"), 0);
    eventually("the tunnel is recorded", || {
        outbound_scopes(&discovery)
            .to_string()
            .contains("tls_no_ca")
    })
    .await;
}

#[tokio::test]
async fn mck_14_a_passthrough_ip_entry_matches_the_destination_of_an_h2c_connection() {
    // The destination is 127.0.0.1: an IP entry passes an h2c connection through, whose
    // authority is not read.
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        Options {
            passthrough: "127.0.0.1",
            dest: Dest::Hold {
                greeting: b"",
                reply: b"",
            },
            ..Options::default()
        },
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    let preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    tcp.write_all(preface).await.unwrap();
    // The relay speaks h2 to the destination itself, as in discovery.
    eventually("the destination receives a preface", || {
        rig.received.lock().unwrap().starts_with(preface)
    })
    .await;
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1);
    assert_eq!(decision(&rig, "passthrough"), 1);
}

const PASS_REPLY: &[u8] =
    b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\ncontent-type: text/plain\r\n\r\nok";

fn passthrough_options(stall: Option<Duration>) -> Options {
    Options {
        passthrough: "users.test",
        stall,
        dest: Dest::Hold {
            greeting: b"",
            reply: PASS_REPLY,
        },
        ..Options::default()
    }
}

#[tokio::test]
async fn mck_14_a_trickling_client_is_closed_at_one_deadline_from_its_first_byte() {
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        passthrough_options(Some(Duration::from_millis(500))),
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    let started = Instant::now();
    let head = b"GET /users/1 HTTP/1.1\r\nhost: users.test:8080\r\nx-slow: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let mut closed = false;
    // The request line at once, then the rest a byte at a time, each under the stall.
    tcp.write_all(&head[..24]).await.unwrap();
    for byte in &head[24..] {
        if tcp.write_all(&[*byte]).await.is_err() {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut probe = [0u8; 1];
        if matches!(
            tokio::time::timeout(Duration::from_millis(1), tcp.read(&mut probe)).await,
            Ok(Ok(0) | Err(_))
        ) {
            closed = true;
            break;
        }
    }
    assert!(closed, "still open after {:?}", started.elapsed());
    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "{:?}",
        started.elapsed()
    );
    assert!(rig.received.lock().unwrap().is_empty());
}

#[tokio::test]
async fn mck_14_a_head_split_after_the_silence_matches_a_passthrough_host() {
    let rig = rig_with(users_set(5), 100, 1024, None, passthrough_options(None)).await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1);
    for part in [
        "GET /users/1 HTT",
        "P/1.1\r\nhost: user",
        "s.test:8080\r\n\r\n",
    ] {
        tcp.write_all(part.as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let answer = read_response(&mut tcp).await;
    assert!(answer.ends_with("\r\n\r\nok"), "{answer}");
    assert!(!answer.to_ascii_lowercase().contains("x-mimic-match"));
    assert_eq!(*rig.received.lock().unwrap(), REQUEST.as_bytes());
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1);
    assert_eq!(decision(&rig, "passthrough"), 1);
    assert_eq!(decision(&rig, "mocked"), 0);
}

/// A whole head that comes in one write after the silence is answered at once, not after the
/// stall of `hold_head` (PRX-34 review).
#[tokio::test]
async fn mck_14_a_whole_head_in_one_write_is_answered_without_waiting_for_the_stall() {
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        passthrough_options(Some(Duration::from_secs(10))),
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1);
    let started = Instant::now();
    tcp.write_all(REQUEST.as_bytes()).await.unwrap();
    let answer = read_response(&mut tcp).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(answer.ends_with("\r\n\r\nok"), "{answer}");
    assert_eq!(*rig.received.lock().unwrap(), REQUEST.as_bytes());
    assert_eq!(decision(&rig, "passthrough"), 1);
}

#[tokio::test]
async fn mck_14_a_head_that_stalls_after_the_silence_falls_back_to_the_mock() {
    let rig = rig_with(
        users_set(5),
        100,
        1024,
        None,
        passthrough_options(Some(Duration::from_millis(400))),
    )
    .await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    tcp.write_all(b"GET /users/1 HTTP/1.1\r\nhost: users.te")
        .await
        .unwrap();
    let mut out = Vec::new();
    let r = tokio::time::timeout(TIMEOUT, tcp.read_to_end(&mut out)).await;
    r.expect("closed in time").ok();
    assert!(!String::from_utf8_lossy(&out).contains("ok"));
    eventually("the destination sees its socket closed", || {
        rig.closed.load(Ordering::SeqCst) == 1
    })
    .await;
    assert!(rig.received.lock().unwrap().is_empty());
    assert_eq!(decision(&rig, "mocked"), 1);
    assert_eq!(decision(&rig, "passthrough"), 0);
}

#[tokio::test]
async fn mck_14_the_end_of_the_grace_closes_a_client_that_stopped_inside_a_head() {
    let check = common::no_poll_after_the_end();
    let rig = rig_with(users_set(5), 100, 1024, None, passthrough_options(None)).await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1, "connected at 1 s");
    tcp.write_all(b"GET /users/1 HTTP/1.1\r\nhost: users.te")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.shared.shutdown();
    let left = rig.shared.drain(Duration::from_millis(100)).await;
    assert_eq!(left, 1, "the client waited until the end of the grace");
    let end = tokio::time::timeout(TIMEOUT, tcp.read_to_end(&mut Vec::new())).await;
    let _ = end.expect("closed at the end of the grace");
    check();
    assert_eq!(decision(&rig, "mocked"), 0, "no request to answer");
}

const OK: Dest = Dest::Hold {
    greeting: b"",
    reply: b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\ncontent-type: text/plain\r\n\r\nok",
};
const PASSTHROUGH: &str = "mimic-mock-passthrough";
const EXCLUDE: &str = "mimic-tls-exclude";
const REDACT: &str = "mimic-discovery-redact";
const PATHS: &str = "mimic-discovery-paths";

/// Pulls from a fake sidecar API that answers with `mode`, and with no list yet.
async fn pulling(rig: &Rig, dir: &tempfile::TempDir, mode: &'static str) -> EgressApi {
    let api = egress_api(vec![], (mode, None)).await;
    let interval = Duration::from_millis(20);
    start_puller(&api, dir.path(), rig.snapshot.clone(), interval);
    api.answer_with(vec![]).await;
    api
}

/// The status of a request for `target` on a new connection.
async fn status(rig: &Rig, host: &str, target: &str) -> String {
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    let request = format!("GET {target} HTTP/1.1\r\nhost: {host}:8080\r\n\r\n");
    tcp.write_all(request.as_bytes()).await.unwrap();
    let answer = read_response(&mut tcp).await;
    answer.split(' ').nth(1).unwrap().to_string()
}

fn logged(rig: &Rig, message: &str) -> Vec<serde_json::Value> {
    let mut lines = rig.logs.json();
    lines.retain(|l| l["message"] == message);
    lines
}

/// A host of 253 bytes, the maximum.
fn longest(i: usize) -> String {
    let label = "a".repeat(63);
    format!("{i:03}{}.{label}.{label}.{}", &label[3..], &label[2..])
}

#[tokio::test]
async fn vm_21_a_passthrough_of_the_controller_applies_and_stops_without_a_restart() {
    let options = Options {
        external: true,
        dest: OK,
        ..Options::default()
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    let dir = tempfile::tempdir().unwrap();
    let api = pulling(&rig, &dir, "mock").await;
    // Never a real call before the list, nor after its end.
    assert_eq!(status(&rig, "users.test", "/none").await, "599");
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
    api.answer_with(vec![(PASSTHROUGH, "users.test".into())])
        .await;
    assert_eq!(status(&rig, "users.test", "/none").await, "200");
    assert_eq!(status(&rig, "other.test", "/none").await, "599");
    api.answer_with(vec![(PASSTHROUGH, String::new())]).await;
    assert_eq!(status(&rig, "users.test", "/none").await, "599");
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1);
    let entries: Vec<_> = logged(&rig, "workload list changed")
        .iter()
        .map(|l| (l["header"].clone(), l["entries"].clone()))
        .collect();
    assert_eq!(
        entries,
        [
            (PASSTHROUGH.into(), 1.into()),
            (PASSTHROUGH.into(), 0.into())
        ]
    );
}

#[tokio::test]
async fn vm_21_the_variable_adds_up_and_a_bad_or_absent_header_keeps_the_list() {
    let options = Options {
        external: true,
        dest: OK,
        passthrough: "variable.test",
        ..Options::default()
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    let dir = tempfile::tempdir().unwrap();
    let api = pulling(&rig, &dir, "mock").await;
    assert_eq!(status(&rig, "variable.test", "/none").await, "200");
    for (headers, warnings) in [
        (vec![(PASSTHROUGH, "users.test".to_string())], 0),
        (vec![], 0),
        (vec![(PASSTHROUGH, "not a host".to_string())], 1),
    ] {
        api.answer_with(headers).await;
        assert_eq!(status(&rig, "variable.test", "/none").await, "200");
        assert_eq!(status(&rig, "users.test", "/none").await, "200");
        assert_eq!(logged(&rig, "workload list invalid").len(), warnings);
    }
    api.answer_with(vec![(PASSTHROUGH, String::new())]).await;
    assert_eq!(status(&rig, "variable.test", "/none").await, "200");
    assert_eq!(status(&rig, "users.test", "/none").await, "599");
}

#[tokio::test]
async fn vm_21_a_tls_exclusion_of_the_controller_adds_to_the_variable() {
    let options = Options {
        external: true,
        tls: Some(TlsSetup {
            exclude: "variable.test",
            ca: None,
        }),
        mode: Some(mimic_core::Mode::Discovery),
        dest: Dest::Hold {
            greeting: b"",
            reply: b"",
        },
        ..Options::default()
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    let dir = tempfile::tempdir().unwrap();
    let api = pulling(&rig, &dir, "discovery").await;
    let decided = |decision: &str| {
        rig.counter(&format!(
            "mimic_tls_connections_total{{interception=\"{decision}\"}}"
        ))
    };
    let connect = async |host: &str| {
        let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
        tcp.write_all(&hello(host)).await.unwrap();
        tcp
    };
    let _before = connect("users.test").await;
    eventually("not excluded", || decided("no_ca") == 1).await;
    api.answer_with(vec![(EXCLUDE, "users.test".into())]).await;
    let _list = connect("users.test").await;
    eventually("excluded by the list", || decided("excluded") == 1).await;
    let _variable = connect("variable.test").await;
    eventually("excluded by the variable", || decided("excluded") == 2).await;
}

#[tokio::test]
async fn vm_21_the_recorder_redacts_with_the_names_of_the_controller() {
    let discovery = discovery();
    let options = Options {
        external: true,
        dest: OK,
        mode: Some(mimic_core::Mode::Discovery),
        redact: Some("pin"),
        discovery: Some(discovery.tap()),
        ..Options::default()
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    discovery.follow(rig.mode.clone());
    let dir = tempfile::tempdir().unwrap();
    let api = pulling(&rig, &dir, "discovery").await;
    api.answer_with(vec![(REDACT, String::new())]).await;
    let recorded = |text: &str| outbound_scopes(&discovery).to_string().contains(text);
    status(&rig, "users.test", "/before?badge=red").await;
    eventually("recorded as it is", || recorded("red")).await;
    api.answer_with(vec![(REDACT, "badge".into())]).await;
    status(&rig, "users.test", "/after?badge=blue&pin=green").await;
    eventually("recorded", || recorded("/after")).await;
    assert!(!recorded("blue"), "a name of the list");
    assert!(!recorded("green"), "a name of the variable");
}

/// Audit of #585: a refusal of the controller never makes a list longer.
#[tokio::test]
async fn vm_21_an_answer_that_is_not_200_or_304_gives_no_list() {
    let options = Options {
        external: true,
        dest: OK,
        ..Options::default()
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    let dir = tempfile::tempdir().unwrap();
    let api = pulling(&rig, &dir, "mock").await;
    for refusal in [403, 404, 503] {
        api.status.store(refusal, Ordering::SeqCst);
        api.answer_with(vec![(PASSTHROUGH, "users.test".into())])
            .await;
        assert_eq!(status(&rig, "users.test", "/none").await, "599");
    }
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn vm_21_an_external_sidecar_records_and_decrypts_nothing_before_its_lists() {
    let discovery = discovery();
    let options = Options {
        external: true,
        tls: Some(TlsSetup {
            exclude: "",
            ca: Some(common::tls_rig::ca_state().0),
        }),
        mode: Some(mimic_core::Mode::Discovery),
        dest: OK,
        discovery: Some(discovery.tap()),
        ..Options::default()
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    discovery.follow(rig.mode.clone());
    let dir = tempfile::tempdir().unwrap();
    // The mode comes without the lists.
    let api = pulling(&rig, &dir, "discovery").await;
    assert_eq!(logged(&rig, "workload list missing").len(), 4);
    let no_ca = || rig.counter("mimic_tls_connections_total{interception=\"no_ca\"}");
    let mut first = TcpStream::connect(rig.addr).await.unwrap();
    first.write_all(&hello("users.test")).await.unwrap();
    eventually("not intercepted", || no_ca() == 1).await;
    status(&rig, "users.test", "/before").await;

    api.answer_with(vec![(EXCLUDE, "users.test".into()), (REDACT, "".into())])
        .await;
    status(&rig, "users.test", "/after").await;
    let recorded = |text: &str| outbound_scopes(&discovery).to_string().contains(text);
    eventually("recorded with the names", || recorded("/after")).await;
    assert!(!recorded("/before"));
    let mut other = TcpStream::connect(rig.addr).await.unwrap();
    other.write_all(&hello("other.test")).await.unwrap();
    // The destination speaks no TLS: the sidecar tried the handshake of an interception.
    let _ = tokio::time::timeout(TIMEOUT, other.read(&mut [0; 64])).await;
    assert_eq!(no_ca(), 1);
    assert_eq!(logged(&rig, "workload list missing").len(), 4);
}

#[tokio::test]
async fn vm_21_the_lists_of_the_maximum_size_arrive_complete() {
    let options = Options {
        external: true,
        dest: OK,
        ..Options::default()
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    let dir = tempfile::tempdir().unwrap();
    let api = pulling(&rig, &dir, "mock").await;
    let hosts: Vec<_> = (0..256).map(longest).collect();
    let names: Vec<_> = (0..64)
        .map(|i| format!("{i:02}{}", "n".repeat(62)))
        .collect();
    let paths: Vec<_> = (0..64)
        .map(|i| format!("/{i:02}{}", "p".repeat(253)))
        .collect();
    let lists = vec![
        (PASSTHROUGH, hosts.join(",")),
        (EXCLUDE, hosts.join(",")),
        (REDACT, names.join(",")),
        (PATHS, paths.join(",")),
    ];
    // The bound of spec §7.7.
    assert_eq!(lists.iter().map(|(_, v)| v.len()).sum::<usize>(), 150_652);
    api.answer_with(lists).await;
    assert_eq!(status(&rig, &longest(255), "/none").await, "200");
    let entries: Vec<_> = logged(&rig, "workload list changed")
        .iter()
        .map(|l| l["entries"].as_u64().unwrap())
        .collect();
    assert_eq!(entries, [256, 256, 64, 64]);
}

#[tokio::test]
async fn pth_06_an_external_sidecar_follows_the_paths_of_the_pull() {
    let discovery = discovery();
    let options = Options {
        external: true,
        paths: Some("users.test:8080/own/{id}"),
        mode: Some(mimic_core::Mode::Discovery),
        dest: OK,
        discovery: Some(discovery.tap()),
        ..Options::default()
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    discovery.follow(rig.mode.clone());
    let dir = tempfile::tempdir().unwrap();
    let api = pulling(&rig, &dir, "discovery").await;
    let templates = || -> Vec<String> {
        let report = discovery.report();
        let endpoints = report.endpoints().into_iter();
        endpoints.map(|e| e.template).collect()
    };
    api.answer_with(vec![(EXCLUDE, "".into()), (REDACT, "".into())])
        .await;
    status(&rig, "users.test", "/items/ab").await;
    eventually("recorded as a literal", || templates() == ["/items/ab"]).await;

    let scopes = outbound_scopes(&discovery);
    let authority = scopes.as_object().unwrap().keys().next().unwrap().clone();
    api.answer_with(vec![(PATHS, format!("{authority}/items/{{sku}}"))])
        .await;
    status(&rig, "users.test", "/items/cd").await;
    // The new path takes the literal that was there too.
    eventually("one endpoint", || templates() == ["/items/{items_id}"]).await;

    // An entry of the variable applies with the list of the pull.
    status(&rig, "users.test", "/own/ab").await;
    eventually("the variable applies too", || {
        templates() == ["/items/{items_id}", "/own/{own_id}"]
    })
    .await;

    // A list that is not valid changes nothing.
    api.answer_with(vec![(PATHS, "items".into())]).await;
    assert_eq!(logged(&rig, "workload list invalid").len(), 1);
    status(&rig, "users.test", "/items/ef").await;
    let total = || -> u64 {
        let report = discovery.report();
        report
            .endpoints()
            .iter()
            .map(|e| e.stats.statuses.values().sum::<u64>())
            .sum()
    };
    eventually("four calls", || total() == 4).await;
    assert_eq!(templates(), ["/items/{items_id}", "/own/{own_id}"]);
}

#[tokio::test]
async fn vm_21_in_cluster_sidecar_ignores_workload_list_headers() {
    let options = Options {
        external: false,
        dest: OK,
        ..Options::default()
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    let dir = tempfile::tempdir().unwrap();
    let api = pulling(&rig, &dir, "mock").await;
    api.answer_with(vec![
        (PASSTHROUGH, "users.test".into()),
        (EXCLUDE, "users.test".into()),
        (REDACT, "badge".into()),
        (PATHS, "/badge".into()),
    ])
    .await;
    assert_eq!(status(&rig, "users.test", "/none").await, "599");
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
    let lists = rig.mode.lists();
    assert!(
        lists.passthrough.is_none(),
        "in-cluster passthrough ignored"
    );
    assert!(lists.exclusions.is_none(), "in-cluster exclusions ignored");
    assert!(lists.redactor.is_none(), "in-cluster redactor ignored");
    assert!(lists.paths.is_none(), "in-cluster paths ignored");
    assert!(logged(&rig, "workload list changed").is_empty());
}

#[tokio::test]
async fn vm_21_lists_apply_before_mode_in_same_answer() {
    let options = Options {
        external: true,
        mode_unset: true,
        dest: OK,
        ..Options::default()
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    assert_eq!(status(&rig, "users.test", "/none").await, "599");
    assert_eq!(
        rig.counter("mimic_mock_miss_total{reason=\"mode_unknown\"}"),
        1
    );
    let dir = tempfile::tempdir().unwrap();
    let api = egress_api(vec![], ("mock", None)).await;
    start_puller(
        &api,
        dir.path(),
        rig.snapshot.clone(),
        Duration::from_millis(20),
    );
    api.answer_with(vec![
        (PASSTHROUGH, "users.test".into()),
        (EXCLUDE, String::new()),
        (REDACT, String::new()),
    ])
    .await;
    assert_eq!(status(&rig, "users.test", "/none").await, "200");
    assert_eq!(
        rig.counter("mimic_mock_miss_total{reason=\"mode_unknown\"}"),
        1,
        "lists applied before mode flipped out of unknown"
    );
    assert_eq!(
        rig.counter("mimic_mock_miss_total{reason=\"unmatched\"}"),
        0,
        "no request missed between mode change and passthrough list"
    );
}

fn mode_unset(dest: Dest) -> Options {
    Options {
        mode_unset: true,
        dest,
        passthrough: "variable.test",
        ..Options::default()
    }
}

#[tokio::test]
async fn vm_22_no_http_call_is_real_until_the_first_answer_gives_the_mode() {
    let dir = tempfile::tempdir().unwrap();
    for (mode, recorded, other) in [("mock", "200", "599"), ("discovery", "200", "200")] {
        // The snapshot holds `/users/1`, as a restored one can.
        let rig = rig_with(users_set(5), 100, 1024, None, mode_unset(OK)).await;
        assert_eq!(status(&rig, "users.test", "/users/1").await, "599");
        assert_eq!(
            rig.counter("mimic_mock_miss_total{reason=\"mode_unknown\"}"),
            1,
            "{mode}"
        );
        assert_eq!(rig.accepted.load(Ordering::SeqCst), 0, "{mode}");
        // Only the operator makes a destination real.
        assert_eq!(status(&rig, "variable.test", "/users/1").await, "200");
        assert_eq!(rig.accepted.load(Ordering::SeqCst), 1, "{mode}");

        let period = rig.mode.epoch();
        let _api = pulling(&rig, &dir, mode).await;
        assert_eq!(rig.mode.epoch(), period + 1, "{mode}: one new period");
        assert_eq!(status(&rig, "users.test", "/users/1").await, recorded);
        assert_eq!(status(&rig, "users.test", "/none").await, other);
        let real = if mode == "mock" { 1 } else { 3 };
        assert_eq!(rig.accepted.load(Ordering::SeqCst), real, "{mode}");
    }
}

#[tokio::test]
async fn vm_22_no_tls_and_no_opaque_tcp_is_relayed_until_the_first_answer() {
    let dest = Dest::Hold {
        greeting: b"",
        reply: b"S",
    };
    let options = Options {
        tls: Some(TlsSetup {
            exclude: "",
            ca: None,
        }),
        ..mode_unset(dest)
    };
    let rig = rig_with(users_set(5), 100, 1024, None, options).await;
    for first in [SSL_REQUEST.to_vec(), hello("users.test")] {
        let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
        tcp.write_all(&first).await.unwrap();
        let read = tokio::time::timeout(TIMEOUT, tcp.read(&mut [0; 16])).await;
        assert!(
            matches!(read.expect("closed in time"), Ok(0) | Err(_)),
            "not closed"
        );
    }
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);

    // The policy of the first answer: the default `relay`, not the one of the start.
    let dir = tempfile::tempdir().unwrap();
    let _api = pulling(&rig, &dir, "mock").await;
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(&SSL_REQUEST).await.unwrap();
    let mut answer = [0u8; 1];
    tokio::time::timeout(TIMEOUT, tcp.read_exact(&mut answer))
        .await
        .expect("relayed in time")
        .unwrap();
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 1);
}
