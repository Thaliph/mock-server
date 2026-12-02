//! MTC-01 (I), MTC-02 and MTC-07: the TCP policy of the sidecar in mock (spec §7.7, §8 "Mode
//! state" and "Opaque TCP in mock", #608), in process, with a fake sidecar API over TLS.

mod common;
#[path = "common/egress_api.rs"]
mod egress_api;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use common::mock_rig::{Dest, Options, Rig, rig_with, users_set};
use egress_api::{egress_api, start_puller, target};
use mimic_core::Mode;
use mimic_core::mock::TcpPolicy;
use mimic_runtime::config::Env;
use mimic_runtime::metrics::Metrics;
use mimic_runtime::testing::run;
use mimic_sidecar::egress::Snapshot;
use mimic_sidecar::listener::OriginalDst;
use mimic_sidecar::mesh::{Follower, MeshConfig, MeshState};
use mimic_sidecar::mode::{Announced, ModeConfig, ModeState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const BIN: &str = env!("CARGO_BIN_EXE_mimic-sidecar");
/// A PostgreSQL `SSLRequest`: client-first, not HTTP, not TLS.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 0xd2, 0x16, 0x2f];
const ECHO: Dest = Dest::Hold {
    greeting: b"",
    reply: b"S",
};

// --- helpers ------------------------------------------------------------------------------

async fn refuse_rig(options: Options) -> Rig {
    rig_with(users_set(5), 100, 1024, None, options).await
}

/// Sends a client-first stream; whether the client saw the close within `within`, with no
/// byte back.
async fn closed_at_once(rig: &Rig, within: Duration) -> bool {
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(&SSL_REQUEST).await.unwrap();
    let mut buf = [0u8; 16];
    matches!(
        tokio::time::timeout(within, tcp.read(&mut buf)).await,
        Ok(Ok(0) | Err(_))
    )
}

/// Sends a client-first stream; whether the destination's reply came back.
async fn relayed(rig: &Rig) -> bool {
    let mut tcp = TcpStream::connect(rig.addr).await.unwrap();
    tcp.write_all(&SSL_REQUEST).await.unwrap();
    let mut buf = [0u8; 1];
    matches!(
        tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut buf)).await,
        Ok(Ok(_)) if buf == *b"S"
    )
}

/// A new original destination for each connection: 127.0.0.1, ports from 20000 up.
fn many_destinations() -> OriginalDst {
    let next = Arc::new(AtomicU16::new(20_000));
    Arc::new(move |_| {
        let port = next.fetch_add(1, Ordering::SeqCst);
        Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
    })
}

fn announced(mode: Mode, tcp: Option<&str>) -> Announced {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("mimic-mode", mode.as_str().parse().unwrap());
    if let Some(tcp) = tcp {
        headers.insert("mimic-mock-tcp", tcp.parse().unwrap());
    }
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

// --- MTC-01 (I) ---------------------------------------------------------------------------

#[test]
fn mtc_01_an_invalid_mimic_mock_tcp_exits_2_before_listening() {
    for value in ["drop", "RELAY"] {
        let (status, stdout, stderr) = run(BIN, &[], &[("MIMIC_MOCK_TCP", value)]);
        assert_eq!(status.code(), Some(2));
        assert!(stderr.contains("MIMIC_MOCK_TCP"), "the variable is named");
        assert!(!stdout.contains("admin listening"), "it listened");
    }
}

#[test]
fn mtc_01_without_the_variable_the_policy_is_relay() {
    let dir = tempfile::tempdir().unwrap();
    let read = |pairs: &[(&str, &str)]| {
        let env = Env::from_pairs(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        ModeConfig::from_env(&env, dir.path()).map(|c| c.tcp)
    };
    assert_eq!(read(&[]).unwrap(), TcpPolicy::Relay);
    assert_eq!(
        read(&[("MIMIC_MOCK_TCP", "relay")]).unwrap(),
        TcpPolicy::Relay
    );
    assert_eq!(
        read(&[("MIMIC_MOCK_TCP", "refuse")]).unwrap(),
        TcpPolicy::Refuse
    );
    assert!(read(&[("MIMIC_MOCK_TCP", "drop")]).is_err());
}

// --- MTC-02 -------------------------------------------------------------------------------

#[tokio::test]
async fn mtc_02_refuse_closes_a_client_first_stream_without_connecting() {
    let rig = refuse_rig(Options {
        tcp: Some(TcpPolicy::Refuse),
        dest: ECHO,
        ..Options::default()
    })
    .await;
    let started = Instant::now();
    assert!(
        closed_at_once(&rig, Duration::from_secs(1)).await,
        "not closed within 1 s"
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    let lines = rig.logs.messages("connection").await;
    let closed: Vec<_> = lines
        .iter()
        .filter(|l| l["result"] == "mock_closed")
        .collect();
    assert_eq!(closed.len(), 1, "one mock_closed line");
    assert_eq!(closed[0]["traffic"], "tcp");
    assert_eq!(
        rig.counter("mimic_mock_connections_total{decision=\"closed\"}"),
        1
    );
    assert!(
        !rig.metrics.encode().contains("mimic_mock_relayed_total{"),
        "a relayed series"
    );
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);

    // Ten more to the same destination: still one INFO line, naming it.
    for _ in 0..10 {
        assert!(closed_at_once(&rig, Duration::from_secs(1)).await);
    }
    let refused = rig.logs.messages("tcp refused in mock").await;
    assert_eq!(refused.len(), 1, "logged once per destination");
    assert_eq!(refused[0]["level"], "INFO");
    assert_eq!(refused[0]["destination"], rig.dst.to_string().as_str());
    assert_eq!(refused[0]["traffic"], "tcp");
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn mtc_02_refused_destinations_are_logged_256_times_then_one_warning() {
    let rig = refuse_rig(Options {
        tcp: Some(TcpPolicy::Refuse),
        original: Some(many_destinations()),
        ..Options::default()
    })
    .await;
    for _ in 0..300 {
        assert!(closed_at_once(&rig, Duration::from_secs(2)).await);
    }
    assert_eq!(rig.logs.messages("tcp refused in mock").await.len(), 256);
    let limit = rig.logs.messages("tcp refuse log limit reached").await;
    assert_eq!(limit.len(), 1);
    assert_eq!(limit[0]["level"], "WARN");
    assert_eq!(
        rig.counter("mimic_mock_connections_total{decision=\"closed\"}"),
        300
    );
}

// --- MTC-07 -------------------------------------------------------------------------------

#[tokio::test]
async fn mtc_07_a_pull_answer_with_refuse_applies_at_once_and_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state").join("mode");
    let rig = refuse_rig(Options {
        dest: ECHO,
        state_file: Some(state.clone()),
        ..Options::default()
    })
    .await;
    assert_eq!(rig.mode.tcp(), TcpPolicy::Relay);
    assert!(relayed(&rig).await, "relay by default");
    rig.mode
        .observe(announced(Mode::Mock, Some("refuse")))
        .await;
    assert_eq!(rig.mode.tcp(), TcpPolicy::Refuse);
    let before = rig.accepted.load(Ordering::SeqCst);
    assert!(closed_at_once(&rig, Duration::from_secs(1)).await);
    assert_eq!(rig.accepted.load(Ordering::SeqCst), before);
    let changed: Vec<_> = rig
        .logs
        .messages("mode changed")
        .await
        .into_iter()
        .filter(|l| l["tcp"] == "refuse")
        .collect();
    assert_eq!(changed.len(), 1, "one mode changed line with tcp refuse");
    assert_eq!(changed[0]["source"], "pull");
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    assert_eq!(saved["tcp"], "refuse");
    assert_eq!(saved["mode"], "mock");
}

#[tokio::test]
async fn mtc_07_no_header_keeps_refuse_and_an_invalid_one_warns_once_per_streak() {
    let rig = refuse_rig(Options::default()).await;
    rig.mode
        .observe(announced(Mode::Mock, Some("refuse")))
        .await;
    rig.mode.observe(announced(Mode::Mock, None)).await;
    assert_eq!(rig.mode.tcp(), TcpPolicy::Refuse);
    rig.mode.observe(announced(Mode::Mock, Some("drop"))).await;
    rig.mode.observe(announced(Mode::Mock, Some("drop"))).await;
    assert_eq!(rig.mode.tcp(), TcpPolicy::Refuse);
    let warned = rig.logs.messages("mock tcp unknown").await;
    assert_eq!(warned.len(), 1, "one warning per streak");
    assert_eq!(warned[0]["level"], "WARN");
    assert_eq!(warned[0]["value"], "drop");
    // A valid value ends the streak; the next invalid one warns again.
    rig.mode
        .observe(announced(Mode::Mock, Some("refuse")))
        .await;
    rig.mode
        .observe(announced(Mode::Mock, Some(&"x".repeat(40))))
        .await;
    let warned = rig.logs.messages("mock tcp unknown").await;
    assert_eq!(warned.len(), 2);
    assert_eq!(warned[1]["value"], "x".repeat(32).as_str());
    // Outside mock the header is not read: `relay` there changes nothing.
    rig.mode
        .observe(announced(Mode::Discovery, Some("relay")))
        .await;
    assert_eq!(rig.mode.tcp(), TcpPolicy::Refuse);
}

#[tokio::test]
async fn mtc_07_a_restart_with_the_state_file_refuses_from_the_first_connection() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state").join("mode");
    {
        let rig = refuse_rig(Options {
            state_file: Some(state.clone()),
            ..Options::default()
        })
        .await;
        rig.mode
            .observe(announced(Mode::Mock, Some("refuse")))
            .await;
    }
    // The same `/mimic`, no `MIMIC_MOCK_TCP`, no controller.
    let rig = refuse_rig(Options {
        dest: ECHO,
        state_file: Some(state),
        ..Options::default()
    })
    .await;
    assert!(closed_at_once(&rig, Duration::from_secs(1)).await);
    assert_eq!(rig.accepted.load(Ordering::SeqCst), 0);
    let changed = rig.logs.messages("mode changed").await;
    let started = changed.last().expect("a mode changed line");
    assert_eq!(
        (started["source"].as_str(), started["tcp"].as_str()),
        (Some("state"), Some("refuse"))
    );
}

#[tokio::test]
async fn mtc_07_a_state_file_without_tcp_takes_the_variable() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state").join("mode");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    std::fs::write(&state, r#"{"latency_factor":1,"mode":"mock"}"#).unwrap();
    let rig = refuse_rig(Options {
        dest: ECHO,
        mode: Some(Mode::Discovery),
        tcp: Some(TcpPolicy::Refuse),
        state_file: Some(state),
        ..Options::default()
    })
    .await;
    assert_eq!(rig.mode.mode(), Mode::Mock, "the file gives the mode");
    assert_eq!(rig.mode.tcp(), TcpPolicy::Refuse);
    assert!(closed_at_once(&rig, Duration::from_secs(1)).await);
}

// --- MTC-07: a view that changes the mode starts an egress pull ----------------------------

#[tokio::test]
async fn mtc_07_a_view_that_changes_the_mode_starts_an_egress_pull_at_once() {
    let _logs = common::capture_logs();
    let dir = tempfile::tempdir().unwrap();
    let mut metrics = Metrics::new("sidecar", "test");
    let mode = ModeState::start(
        &ModeConfig {
            mode: Mode::Discovery,
            ..ModeConfig::default()
        },
        &mut metrics,
    )
    .await;
    let egress = egress_api(vec![("discovery", None)], ("mock", Some("refuse"))).await;
    start_puller(
        &egress,
        dir.path(),
        Snapshot::new(mode.clone()),
        Duration::from_secs(3600),
    );
    wait("the first egress pull", || egress.count() == 1).await;

    let view = mesh_api::view_json(&[], "mock", true, &[]);
    let mesh = mesh_api::mesh_api(
        vec![mesh_api::Reply::View(view, "\"1\"")],
        mesh_api::Reply::Hold,
    )
    .await;
    let env = Env::from_pairs([("MIMIC_MESH".to_string(), "on".to_string())]);
    let mut config = MeshConfig::from_env(&env, dir.path()).unwrap();
    config.target = Some(target(mesh.addr, &mesh.ca_pem, dir.path()));
    let state = MeshState::new(&config);
    state.register(&mut metrics);
    let follower = Follower::new(config, state, mode.clone())
        .unwrap()
        .expect("a target");
    tokio::spawn(follower.run(std::future::pending()));
    wait("the view applies mock", || mode.mode() == Mode::Mock).await;
    let applied = Instant::now();
    wait("an egress pull after the view", || egress.count() == 2).await;
    let at = egress.seen.lock().unwrap()[1].0;
    assert!(
        at.saturating_duration_since(applied) < Duration::from_secs(1),
        "the pull came late"
    );
    wait("the policy of the pull", || mode.tcp() == TcpPolicy::Refuse).await;
}
