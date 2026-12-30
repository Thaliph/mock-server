//! GW-19, the memory budget of the gateway role (spec §7.10, #574): with the configuration of the
//! generated pod, a client holds the cap of connections in the three costliest shapes, and the
//! process stays inside the budget of `gateway.resources`. The criterion names the release build
//! (`cargo test --release -p mimic-sidecar --test gateway_budget -- --nocapture`); the debug
//! build of `cargo test` checks the same bounds.
//!
//! When `systemd-run --user` works, the process runs in a scope with the pod's memory limit, as
//! in the pod; elsewhere (a CI runner without a user manager) the RSS bounds alone apply.

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::capture_logs;
use common::gateway_certs::{bundle, client_config, write_kubelet_cert};
use common::gateway_rig::{
    BIN, client_ports, client_socket_queues, closed, connect, free_port, local,
    non_special_local_ip, server_connections, server_holds, server_is_stalled,
    server_queues_by_peer, server_socket_queues_for, server_stalled,
};
use common::h2_frames::{
    self, CONTINUATION, DATA, END_HEADERS, END_STREAM, HEADERS, PING, SETTINGS, WINDOW_UPDATE,
    hpack_line, hpack_lines,
};
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mesh_api::mesh_api_live;
use mimic_core::gateway::view::{GatewayRouteView, GatewayView, ListenerView};
use mimic_core::mesh::policy::defaults;
use mimic_core::mesh::route::{
    BackendView, FiltersView, MatchView, MirrorView, PathView, RuleView,
};
use mimic_core::mesh::view::{FORMAT, ServiceView};
use mimic_runtime::testing::{Process, wait_status};
use rustls::ClientConnection;
use serde_json::json;
use socket2::{Domain, SockRef, Socket, Type};
use tokio::net::TcpListener;
use tokio::sync::Notify;

/// `gateway.maxConnections`, the cap of the generated pod.
const CAP: usize = 512;
/// `limits.memory` of the default `gateway.resources`.
const LIMIT: u64 = 448 << 20;
/// What the shapes of GW-19 and GW-59 stay below.
const TARGET: u64 = 192 << 20;
/// Hard ceiling from GW-59 (512 * 768 KiB + 48 MiB).
const HARD_LIMIT: u64 = 432 << 20;
/// The budget of §7.10: per held connection (process + kernel socket buffers), and base (#457).
const PER_CONNECTION: u64 = 768 << 10;
/// The most that the two kernel queues of one connection hold: about 40 KiB to send and 32 KiB
/// received. GW-59 measures with empty queues, so it adds this (`GW-152`).
const SOCKETS: u64 = 72 << 10;
/// The write buffer of `h2`, and the one of TLS. They fill only when the queues are full, so GW-59
/// adds them too.
const WRITE_BUFFER: u64 = 16 << 10;
const BASE: u64 = 48 << 20;

/// What each held connection has sent.
#[derive(Debug, Clone, Copy)]
enum Held {
    /// A 63 KiB HTTP/1 head without its end.
    Head,
    /// The HTTP/2 preface and `SETTINGS`, no `HEADERS`.
    Preface,
    /// One HTTP/2 stream with 64 KiB of data the server does not read (the client's whole
    /// initial window).
    Stream,
    /// Pipelined HTTP/1 requests with no answer read until both kernel queues stall.
    Pipelined,
    /// HTTP/2 requests and 64 KiB of unread data with no answer read until both queues stall.
    H2Stalled,
}

impl Held {
    fn fixed_bytes(self) -> Vec<u8> {
        match self {
            Held::Head => {
                let mut head = b"GET / HTTP/1.1\r\nHost: a\r\nx-big: ".to_vec();
                head.resize(63 * 1024, b'a');
                head
            }
            Held::Preface => h2_frames::client_start(),
            Held::Stream => h2_frames::unread_stream(),
            Held::Pipelined | Held::H2Stalled => unreachable!("stalled shapes pump iteratively"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CgroupMem {
    current: u64,
    peak: u64,
    sock: u64,
    anon: u64,
}

/// Cgroup v2 memory usage of `pid` from `/proc/<pid>/cgroup` (`memory.current`, `memory.peak`,
/// and `memory.stat`'s `sock` and `anon`), when running in a cgroup v2 unit.
fn cgroup_mem(pid: u32) -> CgroupMem {
    let cg = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    let rel = cg
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .expect("cgroup v2 entry in /proc/<pid>/cgroup")
        .trim();
    let dir = if rel == "/" {
        std::path::PathBuf::from("/sys/fs/cgroup")
    } else {
        std::path::PathBuf::from("/sys/fs/cgroup").join(rel.trim_start_matches('/'))
    };
    let read_u64 = |name: &str| -> Option<u64> {
        std::fs::read_to_string(dir.join(name))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    let (current, peak) = (
        read_u64("memory.current").expect("cgroup memory.current"),
        read_u64("memory.peak").unwrap_or(0),
    );
    let peak = peak.max(current);
    let stat = std::fs::read_to_string(dir.join("memory.stat")).expect("cgroup memory.stat");
    let stat_field = |key: &str| -> u64 {
        stat.lines()
            .find_map(|l| l.strip_prefix(key)?.trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    CgroupMem {
        current,
        peak,
        sock: stat_field("sock "),
        anon: stat_field("anon "),
    }
}

/// Connects to `port` with a 4 KiB `SO_RCVBUF` (disabling client receive autotuning) and
/// non-blocking mode so the client never drains answers and forces the server send queue to stall.
fn connect_stalled(port: u16) -> TcpStream {
    let sock = Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
    SockRef::from(&sock)
        .set_recv_buffer_size(4096)
        .expect("set client SO_RCVBUF");
    SockRef::from(&sock)
        .set_send_buffer_size(16_384)
        .expect("set client SO_SNDBUF");
    sock.connect_timeout(&local(port).into(), Duration::from_secs(2))
        .expect("connect");
    sock.set_nonblocking(true).expect("set_nonblocking");
    sock.into()
}

struct PumpState {
    stream: TcpStream,
    peer_port: u16,
    pending: Vec<u8>,
    pos: usize,
    total_sent: usize,
    init_len: usize,
    next_stream: u32,
}

impl PumpState {
    fn new(port: u16, held: Held) -> Self {
        let initial = match held {
            Held::Pipelined => b"GET / HTTP/1.1\r\nHost: a\r\n\r\n".repeat(1024),
            Held::H2Stalled => Held::Stream.fixed_bytes(),
            _ => unreachable!(),
        };
        let init_len = match held {
            Held::Pipelined => 0,
            Held::H2Stalled => initial.len(),
            _ => unreachable!(),
        };
        let stream = connect_stalled(port);
        let peer_port = stream.local_addr().unwrap().port();
        Self {
            stream,
            peer_port,
            pending: initial,
            pos: 0,
            total_sent: 0,
            init_len,
            next_stream: 3,
        }
    }

    fn refill(&mut self, held: Held) {
        if self.pos < self.pending.len() {
            return;
        }
        self.pending.clear();
        self.pos = 0;
        match held {
            Held::Pipelined => {
                // Repeat complete requests so every write keeps valid pipelined HTTP/1 boundaries.
                let chunk = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n";
                for _ in 0..512 {
                    self.pending.extend_from_slice(chunk);
                }
            }
            Held::H2Stalled => {
                // Fewer than H2_STREAMS (8) frames per batch so even multi-round scheduling lag on
                // 2-CPU runners stays below H2_STREAMS + H2_PENDING_ACCEPT_RESETS (8 + 20).
                self.pending
                    .extend(h2_frames::requests(6, &mut self.next_stream));
            }
            _ => unreachable!(),
        }
    }
}

/// Pumps `CAP` non-blocking sockets in rounds until every socket stalls (`WouldBlock` or
/// `WriteGated`-paused) and both kernel queues (`tx_queue > 0 && rx_queue > 0`) are non-empty.
/// Returns `(streams, peer_closed_count, elapsed)`.
fn open_stalled(port: u16, held: Held) -> (Vec<TcpStream>, usize, Duration) {
    let start = Instant::now();
    let states: Vec<PumpState> = (0..CAP).map(|_| PumpState::new(port, held)).collect();
    let peers: Vec<u16> = states.iter().map(|s| s.peer_port).collect();
    let mut states = states;
    let mut peer_closed = 0usize;
    let mut last_check = Instant::now();
    // Each 404 runs PR 3's edge checks, Tracker, metrics and access line: CI stalls in ~20 s, a
    // 2-CPU machine needs ~50 s.
    let deadline = start + Duration::from_secs(90);
    while Instant::now() < deadline {
        let queues = matches!(held, Held::H2Stalled).then(|| server_queues_by_peer(port));
        let mut wrote_any = false;
        let rounds = match held {
            Held::Pipelined => 4,
            Held::H2Stalled => 1,
            _ => unreachable!(),
        };
        for state in &mut states {
            if let Some(ref queues) = queues
                && state.total_sent >= state.init_len
                && queues.get(&state.peer_port).is_some_and(|&(_, rx)| rx > 0)
            {
                // Wait until the server drained this socket's previous batch (or WriteGated stalled).
                continue;
            }
            for _ in 0..rounds {
                state.refill(held);
                match state.stream.write(&state.pending[state.pos..]) {
                    Ok(0) => {
                        peer_closed += 1;
                        break;
                    }
                    Ok(n) => {
                        state.pos += n;
                        state.total_sent += n;
                        wrote_any = true;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        peer_closed += 1;
                        break;
                    }
                }
            }
        }
        if peer_closed > 0 {
            return (
                states.into_iter().map(|s| s.stream).collect(),
                peer_closed,
                start.elapsed(),
            );
        }
        if matches!(held, Held::H2Stalled) && wrote_any {
            std::thread::sleep(Duration::from_millis(25));
        }
        if !wrote_any || last_check.elapsed() >= Duration::from_millis(250) {
            if !wrote_any {
                // Give hyper a moment to answer the latest batch so server tx_queue fills too.
                std::thread::sleep(Duration::from_millis(50));
            }
            last_check = Instant::now();
            if server_is_stalled(port, &peers) {
                break;
            }
        }
    }
    (
        states.into_iter().map(|s| s.stream).collect(),
        peer_closed,
        start.elapsed(),
    )
}

/// `VmRSS` and `VmHWM` of `pid`, in bytes.
fn rss(pid: u32) -> (u64, u64) {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let field = |name: &str| -> u64 {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .expect("a status field")
            * 1024
    };
    (field("VmRSS:"), field("VmHWM:"))
}

/// The environment `systemd-run --user` needs to reach the user manager.
fn user_manager_env() -> Vec<(&'static str, String)> {
    ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (k, v)))
        .collect()
}

/// The arguments that run a command in a scope with the pod's memory limit, when this host can.
fn scope_args() -> Option<Vec<String>> {
    let args: Vec<String> = [
        "--user",
        "--scope",
        "--quiet",
        "-p",
        &format!("MemoryMax={LIMIT}"),
        "-p",
        "MemorySwapMax=0",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut probe = std::process::Command::new("systemd-run");
    probe
        .args(&args)
        .arg("true")
        .env_clear()
        .envs(user_manager_env())
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    probe.status().ok().filter(|s| s.success()).map(|_| args)
}

/// The gateway of the generated pod on `port`: `MIMIC_MAX_CONNECTIONS` at the cap, and timeouts
/// long enough that no connection closes during the measure.
fn pod_gateway(port: u16) -> (Process, bool) {
    let port = port.to_string();
    let manager = user_manager_env();
    let mut env: Vec<(&str, &str)> = vec![
        ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
        ("MIMIC_ROLE", "gateway"),
        ("MIMIC_GATEWAY_PORTS", port.as_str()),
        ("MIMIC_MAX_CONNECTIONS", "512"),
        ("MIMIC_GATEWAY_HEADER_TIMEOUT", "60s"),
        ("MIMIC_GATEWAY_IDLE_TIMEOUT", "60s"),
    ];
    let mut process = match scope_args() {
        Some(scope) => {
            env.extend(manager.iter().map(|(k, v)| (*k, v.as_str())));
            let mut args: Vec<&str> = scope.iter().map(String::as_str).collect();
            args.push(BIN);
            (Process::spawn_args("systemd-run", &args, &env), true)
        }
        None => (Process::spawn(BIN, &env), false),
    };
    let admin = process.0.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(10));
    process
}

/// Total user + kernel CPU time of `pid` in milliseconds from `/proc/<pid>/stat`.
fn cpu_time_ms(pid: u32) -> u64 {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return 0;
    };
    let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
        return 0;
    };
    let mut fields = after_comm.split_whitespace();
    // After `)` the fields start at index 3 (`state`), so utime is 14 (skip 11) and stime is 15.
    let utime: u64 = fields.nth(11).and_then(|v| v.parse().ok()).unwrap_or(0);
    let stime: u64 = fields.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    static CLK_TCK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let hz = *CLK_TCK.get_or_init(|| {
        std::process::Command::new("getconf")
            .arg("CLK_TCK")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(100)
    });
    utime.saturating_add(stime).saturating_mul(1000) / hz
}

/// Prints a structured repetition line and appends it to `$MIMIC_GW_BUDGET_LOG_DIR/<tag>-rep-<rep>.log`
/// when set, preserving failure logs across reruns.
fn record_rep_log(tag: &str, rep: usize, line: &str) {
    println!("{line}");
    if let Ok(dir) = std::env::var("MIMIC_GW_BUDGET_LOG_DIR")
        && !dir.is_empty()
    {
        let path = std::path::Path::new(&dir).join(format!("{tag}-rep-{rep}.log"));
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

fn budget_reps() -> usize {
    std::env::var("MIMIC_GW_BUDGET_REPS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(1)
}

/// One run split into four explicit phases (`setup`, `cap`, `memory`, `close_deadline`).
/// Returns `(base_rss, per_connection_bytes)`.
fn run(held: Held, rep: usize) -> (u64, u64) {
    let tag = format!("gw_19_{held:?}").to_lowercase();
    let port = free_port();
    let (mut gateway, scoped) = pod_gateway(port);
    let admin = gateway.admin_addr();
    // The allocator and the runtime settle after the first `/readyz`.
    std::thread::sleep(Duration::from_millis(300));
    let (base, _) = rss(gateway.pid());
    let base_cg = scoped.then(|| cgroup_mem(gateway.pid()));
    let cpu_before = cpu_time_ms(gateway.pid());

    // Phase 1: setup (confirm 512 active connections in kernel and /metrics, and stalls if stalled).
    let (open, peer_closed, setup_elapsed) = match held {
        Held::Pipelined | Held::H2Stalled => open_stalled(port, held),
        Held::Head | Held::Preface | Held::Stream => {
            let start = Instant::now();
            let bytes = held.fixed_bytes();
            let mut open: Vec<TcpStream> = Vec::with_capacity(CAP);
            for _ in 0..CAP {
                let mut c = connect(port);
                c.write_all(&bytes).expect("phase=setup: bytes sent");
                open.push(c);
            }
            server_holds(port, &client_ports(&open), Duration::from_secs(30));
            (open, 0, start.elapsed())
        }
    };
    let peers = client_ports(&open);
    if matches!(held, Held::Pipelined | Held::H2Stalled)
        && let Err(snap) = server_stalled(port, &peers, Duration::from_secs(10))
    {
        let (active, accepted, refused) = gateway_conn_metrics(admin);
        let (now, peak) = rss(gateway.pid());
        let cpu_ms = cpu_time_ms(gateway.pid()).saturating_sub(cpu_before);
        let msg = format!(
            "phase=setup FAILED {held:?} rep={rep}: elapsed={:.2}s peer_closed={peer_closed} \
             snap={snap:?} active={active} accepted={accepted} refused={refused} \
             rss_kib={} peak_kib={} cpu_ms={cpu_ms}",
            setup_elapsed.as_secs_f64(),
            now >> 10,
            peak >> 10,
        );
        record_rep_log(&tag, rep, &msg);
        panic!("{msg}");
    }
    std::thread::sleep(Duration::from_millis(300));
    let kernel_open = server_connections(port, &peers);
    let (active, accepted, refused) = gateway_conn_metrics(admin);
    if kernel_open != CAP || active != CAP as u64 || accepted != CAP as u64 || refused != 0 {
        let msg = format!(
            "phase=setup FAILED {held:?} rep={rep}: expected 512 active/accepted and 0 refused, \
             got kernel={kernel_open} active={active} accepted={accepted} refused={refused} \
             peer_closed={peer_closed}"
        );
        record_rep_log(&tag, rep, &msg);
        panic!("{msg}");
    }

    // Phase 2: cap enforcement (513th connection closed at accept, refused counter increments).
    let mut over = connect(port);
    over.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert!(
        closed(&mut over),
        "phase=cap {held:?} rep={rep}: 513th connection remained open"
    );
    let cap_deadline = Instant::now() + Duration::from_secs(2);
    let mut cap_metrics = gateway_conn_metrics(admin);
    while Instant::now() < cap_deadline {
        cap_metrics = gateway_conn_metrics(admin);
        if cap_metrics.2 == 1 && cap_metrics.0 == CAP as u64 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if cap_metrics.0 != CAP as u64 || cap_metrics.2 != 1 {
        let msg = format!(
            "phase=cap FAILED {held:?} rep={rep}: expected active=512 refused=1, \
             got active={} accepted={} refused={}",
            cap_metrics.0, cap_metrics.1, cap_metrics.2
        );
        record_rep_log(&tag, rep, &msg);
        panic!("{msg}");
    }

    // Phase 3: memory accounting + structured diagnostic log.
    let (now, peak) = rss(gateway.pid());
    let now_cg = scoped.then(|| cgroup_mem(gateway.pid()));
    let (sum_tx, sum_rx) = server_socket_queues_for(port, &peers);
    let cpu_ms = cpu_time_ms(gateway.pid()).saturating_sub(cpu_before);

    let (budget_peak, per) = if let (Some(base_cg), Some(now_cg)) = (base_cg, now_cg) {
        let per = now_cg.current.saturating_sub(base_cg.current) / CAP as u64;
        let line = format!(
            "gw_19 budget {held:?} rep={rep} (scoped: true): setup={:.2}s base_rss={} KiB, \
             rss={} KiB, peak_rss={} KiB, cg_base={} KiB, cg_now={} KiB, cg_peak={} KiB, \
             cg_sock={} KiB, cg_anon={} KiB, queues_tx={} KiB, queues_rx={} KiB, \
             per_conn={} B, cpu_ms={cpu_ms}, active={}, accepted={}, refused={}",
            setup_elapsed.as_secs_f64(),
            base >> 10,
            now >> 10,
            peak >> 10,
            base_cg.current >> 10,
            now_cg.current >> 10,
            now_cg.peak >> 10,
            now_cg.sock >> 10,
            now_cg.anon >> 10,
            sum_tx >> 10,
            sum_rx >> 10,
            per,
            cap_metrics.0,
            cap_metrics.1,
            cap_metrics.2,
        );
        record_rep_log(&tag, rep, &line);
        assert!(
            now_cg.current < TARGET && now_cg.peak < TARGET,
            "phase=memory {held:?} rep={rep}: cgroup memory now={} KiB peak={} KiB over 192 MiB",
            now_cg.current >> 10,
            now_cg.peak >> 10
        );
        (now_cg.peak, per)
    } else {
        let with_queues = now + sum_tx + sum_rx;
        let peak_with_queues = peak + sum_tx + sum_rx;
        let per = with_queues.saturating_sub(base) / CAP as u64;
        let line = format!(
            "gw_19 budget {held:?} rep={rep} (scoped: false): setup={:.2}s base_rss={} KiB, \
             rss={} KiB, peak_rss={} KiB, queues_tx={} KiB, queues_rx={} KiB, \
             per_conn={} B, cpu_ms={cpu_ms}, active={}, accepted={}, refused={}",
            setup_elapsed.as_secs_f64(),
            base >> 10,
            now >> 10,
            peak >> 10,
            sum_tx >> 10,
            sum_rx >> 10,
            per,
            cap_metrics.0,
            cap_metrics.1,
            cap_metrics.2,
        );
        record_rep_log(&tag, rep, &line);
        (peak_with_queues, per)
    };
    assert!(
        budget_peak < TARGET,
        "phase=memory {held:?} rep={rep}: peak memory {} KiB over 192 MiB",
        budget_peak >> 10
    );

    // Phase 4: close deadline (all held connections drain to 0 within 5 s).
    drop(open);
    let close_deadline = Instant::now() + Duration::from_secs(5);
    let mut drained = false;
    while Instant::now() < close_deadline {
        let (a, _, _) = gateway_conn_metrics(admin);
        if server_connections(port, &peers) == 0 && a == 0 {
            drained = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !drained {
        let (a, acc, refu) = gateway_conn_metrics(admin);
        let msg = format!(
            "phase=close_deadline FAILED {held:?} rep={rep}: kernel={} active={a} \
             accepted={acc} refused={refu}",
            server_connections(port, &peers)
        );
        record_rep_log(&tag, rep, &msg);
        panic!("{msg}");
    }
    (base, per)
}

#[test]
fn gw_19_the_cap_of_held_connections_fits_the_memory_budget() {
    let _logs = capture_logs();
    let reps = budget_reps();
    for held in [
        Held::Head,
        Held::Preface,
        Held::Stream,
        Held::Pipelined,
        Held::H2Stalled,
    ] {
        for rep in 1..=reps {
            let (base, per) = run(held, rep);
            assert!(
                base <= BASE,
                "phase=memory {held:?} rep={rep}: base RSS {} KiB",
                base >> 10
            );
            assert!(
                per <= 384 << 10,
                "phase=memory {held:?} rep={rep}: {per} B per held connection"
            );
        }
    }
}

fn scrape_metric(body: &str, name: &str, label_filter: &str) -> Option<u64> {
    body.lines().find_map(|line| {
        if !line.starts_with(name) {
            return None;
        }
        let rest = &line[name.len()..];
        if !rest.starts_with('{') || !rest.contains(label_filter) {
            return None;
        }
        rest.rsplit(' ').next()?.trim().parse::<u64>().ok()
    })
}

/// Reads `(active, accepted, refused)` from `/metrics` on the gateway admin port.
fn gateway_conn_metrics(admin: SocketAddr) -> (u64, u64, u64) {
    let (status, body) = mimic_runtime::testing::http_get(admin, "/metrics");
    assert_eq!(status, 200, "phase=metrics: /metrics returned {status}");
    let active = scrape_metric(
        &body,
        "mimic_proxy_active_connections",
        "direction=\"gateway\"",
    )
    .expect("phase=metrics: missing mimic_proxy_active_connections{direction=\"gateway\"}");
    let accepted = scrape_metric(
        &body,
        "mimic_gateway_connections_total",
        "result=\"accepted\"",
    )
    .expect("phase=metrics: missing mimic_gateway_connections_total{result=\"accepted\"}");
    let refused = scrape_metric(
        &body,
        "mimic_gateway_connections_total",
        "result=\"refused\"",
    )
    .expect("phase=metrics: missing mimic_gateway_connections_total{result=\"refused\"}");
    (active, accepted, refused)
}

#[test]
fn gw_19_cap_enforcement_confirms_512_active_before_refusing_513th() {
    let _logs = capture_logs();
    let port = free_port();
    let (mut gateway, _scoped) = pod_gateway(port);
    let admin = gateway.admin_addr();
    let open: Vec<TcpStream> = (0..CAP).map(|_| connect(port)).collect();
    let peers = client_ports(&open);
    server_holds(port, &peers, Duration::from_secs(20));

    let (active, accepted, refused) = gateway_conn_metrics(admin);
    assert_eq!(active, CAP as u64, "phase=setup: active gauge must be 512");
    assert_eq!(
        accepted, CAP as u64,
        "phase=setup: accepted counter must be 512"
    );
    assert_eq!(refused, 0, "phase=setup: refused counter must be 0");

    let mut over = connect(port);
    over.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert!(
        closed(&mut over),
        "phase=cap: 513th connection must be closed at accept"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let (active, _, refused) = gateway_conn_metrics(admin);
        if refused == 1 && active == CAP as u64 {
            drop(open);
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (active, accepted, refused) = gateway_conn_metrics(admin);
    panic!(
        "phase=cap: expected active=512 accepted=512 refused=1, got active={active} accepted={accepted} refused={refused}"
    );
}

#[test]
fn gw_19_close_deadline_drains_held_connections_to_zero() {
    let _logs = capture_logs();
    let port = free_port();
    let (mut gateway, _scoped) = pod_gateway(port);
    let admin = gateway.admin_addr();
    let open: Vec<TcpStream> = (0..CAP).map(|_| connect(port)).collect();
    let peers = client_ports(&open);
    server_holds(port, &peers, Duration::from_secs(20));

    let (active, _, _) = gateway_conn_metrics(admin);
    assert_eq!(active, CAP as u64, "phase=setup: active gauge must be 512");

    drop(open);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let (active, _, _) = gateway_conn_metrics(admin);
        if server_connections(port, &peers) == 0 && active == 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let (active, _, _) = gateway_conn_metrics(admin);
    panic!(
        "phase=close_deadline: connections did not drain within 5s: kernel={} active={active}",
        server_connections(port, &peers)
    );
}

/// `POST /route` with literal field lines, then `content-length` if it is given.
fn h2_post(content_length: Option<&str>) -> Vec<u8> {
    let mut block = Vec::with_capacity(16 * 1024);
    for (name, value) in [
        (":method", "POST"),
        (":scheme", "http"),
        (":authority", "app.example"),
        (":path", "/route"),
    ] {
        hpack_line(&mut block, name, value.as_bytes());
    }
    if let Some(len) = content_length {
        hpack_line(&mut block, "content-length", len.as_bytes());
    }
    block
}

/// The head of a request that a pod answers at once. Its mirror copy is near the 32 KiB that the
/// gateway keeps for each.
fn mirrored_head() -> Vec<u8> {
    let mut block = Vec::new();
    for (name, value) in [
        (":method", "POST"),
        (":scheme", "http"),
        (":authority", "app.example"),
        (":path", "/mirrored"),
    ] {
        hpack_line(&mut block, name, value.as_bytes());
    }
    block.extend(hpack_lines(8, 1_900));
    block
}

/// Literal HPACK header block of ~14.5 KiB (`< 16 KiB` HPACK list size).
fn h2_head_15k(content_length: Option<&str>) -> Vec<u8> {
    let mut block = h2_post(content_length);
    for i in 0..15 {
        hpack_line(&mut block, &format!("x-pad-{i:02}"), &[b'h'; 900]);
    }
    block
}

/// The heads of GW-59: three of ~14.5 KiB, the first for a body of 64,000 bytes.
fn large_heads() -> Vec<Vec<u8>> {
    vec![
        h2_head_15k(Some("64000")),
        h2_head_15k(None),
        h2_head_15k(None),
    ]
}

/// `heads` heads of `lines` field lines with values of `value` bytes, the first for a body of
/// 64,000 bytes. Each use below is just under the memory of the heads of one connection (GW-152).
fn many_fields_heads(heads: usize, lines: usize, value: usize) -> Vec<Vec<u8>> {
    (0..heads)
        .map(|i| {
            let mut block = h2_post((i == 0).then_some("64000"));
            block.extend(hpack_lines(lines - 1, value));
            block
        })
        .collect()
}

/// Eight heads with 34 lines of one name: 33 repeated values, just over a power of two.
fn repeated_name_heads() -> Vec<Vec<u8>> {
    (0..8)
        .map(|i| {
            let mut block = h2_post((i == 0).then_some("64000"));
            for _ in 0..34 {
                hpack_line(&mut block, "x", &[b'a'; 66]);
            }
            block
        })
        .collect()
}

/// Eight heads with an almost full map, with a map that is half full, and with a repeated name, then
/// two and three with the most field lines.
fn many_fields() -> Vec<Vec<Vec<u8>>> {
    vec![
        many_fields_heads(8, 48, 32),
        many_fields_heads(8, 25, 105),
        repeated_name_heads(),
        many_fields_heads(2, 128, 70),
        many_fields_heads(3, 128, 5),
    ]
}

/// Seven heads with a path of this size, which the access line copies. The first is for a body of
/// 64,000 bytes if `body`.
fn long_path_heads(path: usize, body: bool) -> Vec<Vec<u8>> {
    (0..7)
        .map(|i| {
            let mut block = Vec::new();
            hpack_line(&mut block, ":method", b"POST");
            hpack_line(&mut block, ":scheme", b"http");
            hpack_line(&mut block, ":authority", b"app.example");
            hpack_line(&mut block, ":path", format!("/{:a>path$}", "").as_bytes());
            if i == 0 && body {
                hpack_line(&mut block, "content-length", b"64000");
            }
            block.extend(hpack_lines(8, 0));
            block
        })
        .collect()
}

/// A head without its end: bytes of its path, bytes of the value of each of its 126 field lines (0:
/// no line), and bytes of one more field.
#[derive(Clone, Copy)]
struct OpenHead {
    path: usize,
    value: usize,
    rest: usize,
}

/// Many decoded lines, lines and a long rest that is not decoded, only a rest, and a long path with
/// a rest.
const OPEN_HEADS: [OpenHead; 4] = [
    OpenHead {
        path: 1,
        value: 350,
        rest: 0,
    },
    OpenHead {
        path: 1,
        value: 200,
        rest: 17_000,
    },
    OpenHead {
        path: 1,
        value: 0,
        rest: 64_500,
    },
    OpenHead {
        path: 33_000,
        value: 0,
        rest: 64_300,
    },
];

/// The frames of a head without its end, then a frame without its last byte: the connection holds
/// both as it reads them.
fn open_head(stream: u32, OpenHead { path, value, rest }: OpenHead) -> Vec<u8> {
    let mut block = Vec::new();
    hpack_line(&mut block, ":method", b"POST");
    hpack_line(&mut block, ":path", &vec![b'/'; path]);
    if value > 0 {
        block.extend(hpack_lines(126, value));
    }
    let mut field = Vec::new();
    hpack_line(&mut field, "x-rest", &[b'a'; 90_000]);
    block.extend(&field[..rest]);
    let frames = block.chunks(16_384).enumerate().map(|(i, part)| {
        let kind = if i == 0 { HEADERS } else { CONTINUATION };
        h2_frames::frame(kind, 0, stream, part)
    });
    let mut out: Vec<u8> = frames.flatten().collect();
    out.extend(h2_frames::frame(CONTINUATION, 0, stream, &[0; 16_384]));
    out.pop();
    out
}

/// Encrypts `plain` for the connection, in whole records.
fn encrypt(tls: &mut ClientConnection, plain: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(plain.len() + 4096);
    tls.writer().write_all(plain).expect("TLS encrypt");
    while tls.wants_write() {
        tls.write_tls(&mut out).expect("TLS records");
    }
    out
}

/// What each connection of GW-59 sends. The first head starts a request with a body of 64,000 bytes.
#[derive(Default)]
struct Load<'a> {
    heads: &'a [Vec<u8>],
    /// Each request ends with them.
    trailers: Option<&'a [u8]>,
    /// One more head has no end.
    open: Option<OpenHead>,
    /// The listener is `HTTPS`.
    tls: bool,
    /// The head of one more request, which gets an answer of 1 MiB that the client does not read.
    unread: Option<&'a [u8]>,
    /// In place of the body, one more request, which waits, gets this number of `DATA` frames of this
    /// size, each before a large frame that is ignored (not with `unread`: it would take too long).
    small: Option<(usize, usize)>,
    /// With `unread`: the pod does not read the body of the request with the answer, and the mirror
    /// has as many copies as the gateway sends at once. One of the connections sends only the
    /// requests of these copies. Before that, each connection fills its HPACK table, and sends
    /// `REFUSED` requests that are reset.
    busy: bool,
}

/// Bytes of the body that a pod does not read, in a `busy` load.
const UPLOAD: usize = 60_000;
/// Requests that the gateway refuses before a `busy` load, for each connection: `h2` keeps the memory
/// of their streams. The later streams have an identifier over `REFUSED_IDS`.
const REFUSED: u32 = 60;
const REFUSED_IDS: u32 = 1_000;
/// Mirror copies in flight in one gateway.
const MIRROR_COPIES: usize = 256;

#[test]
fn gw_59_routing_reserve_stays_within_the_cgroup() {
    routing_reserve(&Load {
        heads: &large_heads(),
        ..Load::default()
    });
}

#[test]
fn gw_152_the_routing_reserve_holds_with_the_most_field_lines() {
    for heads in many_fields() {
        routing_reserve(&Load {
            heads: &heads,
            open: Some(OPEN_HEADS[0]),
            ..Load::default()
        });
    }
}

/// The 8 requests of each connection end with the largest trailers that the gateway takes.
#[test]
fn gw_155_the_routing_reserve_holds_with_the_largest_trailers() {
    let trailers = hpack_lines(8, 90);
    let mut large = large_heads();
    large.extend((0..4).map(|_| h2_post(None)));
    for heads in [vec![large], many_fields()].concat() {
        routing_reserve(&Load {
            heads: &heads,
            trailers: Some(&trailers),
            open: Some(OPEN_HEADS[0]),
            ..Load::default()
        });
    }
}

/// TLS adds its buffers: here also a record without its last byte.
#[test]
fn gw_152_the_routing_reserve_holds_over_tls() {
    for open in OPEN_HEADS {
        routing_reserve(&Load {
            heads: &many_fields_heads(8, 48, 32),
            trailers: Some(&hpack_lines(8, 90)),
            open: Some(open),
            tls: true,
            ..Load::default()
        });
    }
}

/// As the runs above over TLS, but one request of each connection has its answer, of 1 MiB, and the
/// client does not read it. Here the queues to the client and to the pods are full, so nothing is
/// added to the measured values. Only over TLS: each request to a pod has its own HTTP/1 connection,
/// so each answer waits.
#[test]
fn gw_152_unread_answers_stay_in_the_budget() {
    for heads in [many_fields_heads(7, 48, 32), long_path_heads(3_950, true)] {
        routing_reserve(&Load {
            heads: &heads,
            trailers: Some(&hpack_lines(8, 90)),
            open: Some(OPEN_HEADS[3]),
            tls: true,
            unread: Some(&h2_post(None)),
            ..Load::default()
        });
    }
}

/// As the run above, but the request with the answer has a head near the limit, the other heads fill
/// the rest of the 96 KiB, and small body frames wait too. In the last runs, the pod does not read the
/// body of that request, and mirror copies wait.
#[test]
fn gw_152_unread_answers_to_large_heads_stay_in_the_budget() {
    let small = vec![h2_post(None); 6];
    let path = |n| long_path_heads(n, false).swap_remove(1);
    let lines = |lines, value| many_fields_heads(1, lines, value).swap_remove(0);
    let long = |n, count, value| [path(n), hpack_lines(count, value)].concat();
    let loads = [
        (path(31_900), small.clone()),
        (path(20_000), long_path_heads(1_300, false)[1..].to_vec()),
        (h2_post(None), long_path_heads(4_700, false)[1..].to_vec()),
        (
            [h2_post(None), hpack_lines(8, 5_900)].concat(),
            small.clone(),
        ),
        (
            [h2_post(None), hpack_lines(1, 46_000)].concat(),
            small.clone(),
        ),
        (
            [h2_post(None), hpack_lines(120, 280)].concat(),
            small.clone(),
        ),
        (h2_post(None), vec![lines(48, 70); 6]),
    ];
    let busy = [
        (path(31_900), small.clone()),
        (long(20_000, 8, 2_000), small.clone()),
        (long(15_000, 24, 900), small.clone()),
        ([h2_post(None), hpack_lines(1, 46_000)].concat(), small),
    ];
    let loads = loads.into_iter().map(|load| (load, false));
    for ((first, heads), busy) in loads.chain(busy.map(|load| (load, true))) {
        routing_reserve(&Load {
            heads: &heads,
            trailers: Some(&hpack_lines(8, 90)),
            open: Some(OPEN_HEADS[2]),
            tls: true,
            unread: Some(&first),
            small: Some(if busy { (350, 184) } else { (255, 256) }),
            busy,
        });
    }
}

/// A small `DATA` payload that waits does not keep the buffer in which it arrived. The largest of
/// these is the largest that `h2` copies.
#[test]
fn gw_152_small_body_frames_stay_in_the_budget() {
    for (count, size) in [(100, 1), (250, 256), (60, 1024), (3, 16_383)] {
        routing_reserve(&Load {
            heads: &many_fields_heads(7, 48, 32),
            trailers: Some(&hpack_lines(8, 90)),
            open: Some(OPEN_HEADS[2]),
            tls: true,
            small: Some((count, size)),
            ..Load::default()
        });
    }
}

/// What GW-59 adds for the kernel queues is not less than what a client can fill.
#[test]
fn gw_152_full_socket_queues_stay_within_their_share() {
    let _logs = capture_logs();
    let port = free_port();
    let (_gateway, _) = pod_gateway(port);
    let mut conns: Vec<TcpStream> = (0..32).map(|_| connect_stalled(port)).collect();
    let peers = client_ports(&conns);
    // `PING` frames: each needs an answer, which the client does not read.
    let mut bytes = h2_frames::client_start();
    let start = bytes.len();
    bytes.extend(h2_frames::frame(PING, 0, 0, &[0; 8]).repeat(256));
    let mut sent = vec![0; conns.len()];
    let deadline = Instant::now() + Duration::from_secs(20);
    while !server_is_stalled(port, &peers) && Instant::now() < deadline {
        for (c, sent) in conns.iter_mut().zip(&mut sent) {
            while let Ok(n) = c.write(&bytes[*sent..]) {
                *sent += n;
                if *sent == bytes.len() {
                    *sent = start;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let snap = server_stalled(port, &peers, Duration::from_secs(1));
    assert!(
        snap.is_ok(),
        "phase=setup: the queues are not full: {snap:?}"
    );
    for (tx, rx) in server_queues_by_peer(port).into_values() {
        assert!(
            u64::from(tx) + u64::from(rx) <= SOCKETS,
            "phase=memory: queues of one connection: tx={tx} rx={rx}"
        );
    }
}

/// Waits until the pods have `n` requests.
fn in_flight(seen: &AtomicUsize, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while seen.load(Ordering::SeqCst) < n {
        assert!(
            Instant::now() < deadline,
            "phase=setup: {} of {n} requests in flight",
            seen.load(Ordering::SeqCst)
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The frames of a request without a body.
fn head_frames(stream: u32, block: &[u8]) -> Vec<u8> {
    let last = block.chunks(16_384).count() - 1;
    let frames = block.chunks(16_384).enumerate().map(|(i, part)| {
        let end = if i == last { END_HEADERS } else { 0 };
        match i {
            0 => h2_frames::frame(HEADERS, END_STREAM | end, stream, part),
            _ => h2_frames::frame(CONTINUATION, end, stream, part),
        }
    });
    frames.flatten().collect()
}

/// In round 0, a request that fills the HPACK table with its field lines. In each other round, four
/// requests with more trailers than the limit. No pod gets them.
fn refused_requests(round: u32) -> Vec<u8> {
    let mut head = Vec::new();
    for (name, value) in [
        (":method", "POST"),
        (":scheme", "http"),
        (":authority", "app.example"),
        (":path", "/a/../b"),
    ] {
        hpack_line(&mut head, name, value.as_bytes());
    }
    if round == 0 {
        // The table has 4096 bytes. An entry with a name of one byte uses 33.
        for i in 0..124 {
            head.extend([0x40, 1, b'a' + i % 26, 0]);
        }
        return h2_frames::frame(HEADERS, END_HEADERS | END_STREAM, 1, &head);
    }
    hpack_line(&mut head, "content-length", b"5");
    (0..4)
        .flat_map(|i| {
            let id = 8 * round + 2 * i + 1;
            let mut request = h2_frames::frame(HEADERS, END_HEADERS, id, &head);
            let trailers = hpack_lines(9, 0);
            request.extend(h2_frames::frame(
                HEADERS,
                END_HEADERS | END_STREAM,
                id,
                &trailers,
            ));
            request
        })
        .collect()
}

/// Writes all of `bytes`, and gives what the gateway sends meanwhile.
fn send(c: &mut TcpStream, bytes: &[u8]) -> Vec<u8> {
    c.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut part = [0u8; 4096];
    let mut read = Vec::new();
    let mut off = 0;
    while off < bytes.len() {
        assert!(
            Instant::now() < deadline,
            "phase=setup: the gateway does not read"
        );
        if let Ok(n) = io::Read::read(c, &mut part) {
            read.extend(&part[..n]);
        }
        match c.write(&bytes[off..]) {
            Ok(n) => off += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("phase=setup: write: {:?}", e.kind()),
        }
    }
    while let Ok(n @ 1..) = io::Read::read(c, &mut part) {
        read.extend(&part[..n]);
    }
    read
}

/// Decrypts what a connection received, and adds the updates of its connection window.
fn window_updates(tls: &mut ClientConnection, mut received: &[u8]) -> usize {
    let mut plain = Vec::new();
    while !received.is_empty() {
        tls.read_tls(&mut received).expect("TLS records");
        tls.process_new_packets().expect("TLS decrypt");
        // `WouldBlock` once the plaintext ends.
        let _ = io::Read::read_to_end(&mut tls.reader(), &mut plain);
    }
    let mut frames = &plain[..];
    let mut sum = 0;
    while let Some((head, rest)) = frames.split_first_chunk::<9>() {
        let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
        let Some((payload, rest)) = rest.split_at_checked(len) else {
            break;
        };
        if head[3] == WINDOW_UPDATE && head[5..] == [0; 4] {
            sum += u32::from_be_bytes(payload.try_into().unwrap()) as usize;
        }
        frames = rest;
    }
    sum
}

/// GW-59 with this load on each connection.
fn routing_reserve(load: &Load) {
    let _logs = capture_logs();
    let Some(host_ip) = non_special_local_ip() else {
        eprintln!("gw_59 skipped: no non-special local IP on host");
        return;
    };
    let reps = budget_reps();
    for rep in 1..=reps {
        run_gw59(host_ip, rep, load);
    }
}

fn run_gw59(host_ip: std::net::IpAddr, rep: usize, load: &Load) {
    let &Load {
        heads,
        trailers,
        open,
        tls,
        unread,
        small,
        busy,
    } = load;
    const LAST: u8 = END_HEADERS | END_STREAM;
    let tag = "gw_59";
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let backend_seen = Arc::new(AtomicUsize::new(0));
    let mirror_seen = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let answer = Bytes::from(vec![b'z'; if unread.is_some() { 1 << 20 } else { 0 }]);

    let port = free_port();
    let (api_addr, api_ca, _api_tx, pod_ports) = rt.block_on(async {
        let spawn_non_answering = |counter: Arc<AtomicUsize>, release: Arc<Notify>, answer: Bytes, mirror: bool| async move {
            let listener = TcpListener::bind(SocketAddr::new(host_ip, 0)).await.unwrap();
            if busy {
                SockRef::from(&listener).set_recv_buffer_size(4096).unwrap();
            }
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let (counter, release) = (counter.clone(), release.clone());
                    let answer = answer.clone();
                    tokio::spawn(async move {
                        let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                            let (counter, release) = (counter.clone(), release.clone());
                            let answer = answer.clone();
                            async move {
                                if !mirror && req.uri().path() == "/mirrored" {
                                    return Ok(Response::new(Full::default()));
                                }
                                if busy && !mirror {
                                    // Keeps the body, unread, also after the answer.
                                    tokio::spawn(async move {
                                        std::future::pending::<()>().await;
                                        drop(req);
                                    });
                                } else {
                                    let _ = req.into_body().collect().await;
                                }
                                counter.fetch_add(1, Ordering::SeqCst);
                                if busy && mirror {
                                    std::future::pending::<()>().await;
                                }
                                release.notified().await;
                                Ok::<_, hyper::Error>(Response::new(Full::new(answer.clone())))
                            }
                        });
                        // The client of an `HTTPS` listener reaches the pods over HTTP/1.
                        if tls {
                            let _ = hyper::server::conn::http1::Builder::new()
                                .max_buf_size(64 * 1024)
                                .max_headers(256)
                                .serve_connection(TokioIo::new(tcp), service)
                                .await;
                            return;
                        }
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .max_concurrent_streams(1024)
                            .max_header_list_size(64 * 1024)
                            .serve_connection(TokioIo::new(tcp), service)
                            .await;
                    });
                }
            });
            addr
        };

        let app_addr = spawn_non_answering(backend_seen.clone(), release.clone(), answer.clone(), false).await;
        let mir_addr = spawn_non_answering(mirror_seen.clone(), release.clone(), answer, true).await;

        let mut services: BTreeMap<String, ServiceView> = BTreeMap::new();
        let make_svc = |ep: SocketAddr| -> ServiceView {
            serde_json::from_value(json!({
                "endpoints": { ep.port().to_string(): [{"ip": ep.ip(), "port": ep.port(), "ready": true}] },
                "generations": {},
                "ips": [],
                "policy": defaults(),
                "ports": { ep.port().to_string(): { "name": "http", "targetPort": ep.port() } }
            }))
            .unwrap()
        };
        services.insert("default/app".into(), make_svc(app_addr));
        services.insert("default/mirror".into(), make_svc(mir_addr));

        let mut listeners = BTreeMap::new();
        listeners.insert(
            port,
            vec![ListenerView {
                certificates: tls.then(|| vec!["web-tls".into()]),
                hostname: if tls { "app.example" } else { "*" }.into(),
                name: "http".into(),
                routes: vec![GatewayRouteView {
                    hostnames: vec!["app.example".into()],
                    name: "default/app".into(),
                    rules: vec![RuleView {
                        name: None,
                        matches: vec![MatchView {
                            path: Some(PathView {
                                kind: "PathPrefix".into(),
                                value: "/".into(),
                            }),
                            ..MatchView::default()
                        }],
                        filters: Some(FiltersView {
                            redirect: None,
                            mirrors: vec![MirrorView {
                                before_modifier: false,
                                denominator: 1,
                                label: String::new(),
                                numerator: 1,
                                port: mir_addr.port(),
                                service: "default/mirror".into(),
                            }],
                            request_headers: None,
                            response_headers: None,
                        }),
                        timeouts: None,
                        backends: vec![BackendView {
                            invalid: None,
                            service: Some("default/app".into()),
                            port: Some(app_addr.port()),
                            weight: 1,
                        }],
                    }],
                }],
            }],
        );
        let view = GatewayView::from_json(
            &json!({
                "format": FORMAT,
                "gateway": "default/budget-gw",
                "generations": {},
                "listeners": listeners,
                "services": services,
            })
            .to_string(),
        )
        .unwrap();
        let (api, tx) = mesh_api_live((view.to_json(), "\"1-gw59\"".into()), Duration::from_secs(30)).await;
        (
            api.addr,
            api.ca_pem,
            tx,
            [app_addr.port(), mir_addr.port()],
        )
    });

    let dir = tempfile::tempdir().unwrap();
    let cert = bundle("gw152-ca", &["app.example"]);
    let cert_dir = dir.path().join("certs");
    write_kubelet_cert(&cert_dir, "web-tls", &cert);
    let cert_dir = cert_dir.to_str().unwrap();
    let client_tls = Arc::new(client_config(
        cert.ca_der.clone(),
        &[&rustls::version::TLS13],
        vec![b"h2".to_vec()],
    ));
    let token_path = dir.path().join("token");
    std::fs::write(&token_path, "budget-token").unwrap();
    let controller_url = format!("https://{api_addr}");
    let port_str = port.to_string();
    let token_str = token_path.to_str().unwrap().to_string();
    let manager = user_manager_env();

    let mut env: Vec<(&str, &str)> = vec![
        ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
        ("MIMIC_ROLE", "gateway"),
        ("MIMIC_GATEWAY_PORTS", port_str.as_str()),
        ("MIMIC_MAX_CONNECTIONS", "512"),
        ("MIMIC_GATEWAY_HEADER_TIMEOUT", "60s"),
        ("MIMIC_GATEWAY_IDLE_TIMEOUT", "60s"),
        ("MIMIC_GATEWAY_STREAM_IDLE_TIMEOUT", "60s"),
        ("MIMIC_CONTROLLER_URL", controller_url.as_str()),
        ("MIMIC_CONTROLLER_CA", api_ca.as_str()),
        ("MIMIC_TLS_TOKEN_FILE", token_str.as_str()),
        ("MIMIC_GATEWAY_NAME", "budget-gw"),
    ];
    if tls {
        env.push(("MIMIC_GATEWAY_HTTPS_PORTS", port_str.as_str()));
        env.push(("MIMIC_GATEWAY_CERT_DIR", cert_dir));
        env.push(("MIMIC_GATEWAY_CERT_POLL", "1s"));
    }
    let (mut gateway, scoped) = match scope_args() {
        Some(scope) => {
            env.extend(manager.iter().map(|(k, v)| (*k, v.as_str())));
            let mut args: Vec<&str> = scope.iter().map(String::as_str).collect();
            args.push(BIN);
            (Process::spawn_args("systemd-run", &args, &env), true)
        }
        None => (Process::spawn(BIN, &env), false),
    };
    let admin = gateway.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(10));
    if tls {
        gateway.wait_log(Duration::from_secs(10), |v| {
            v["message"] == "gateway certificate loaded"
        });
    }

    let (base_rss, _) = rss(gateway.pid());
    let base_cg = scoped.then(|| cgroup_mem(gateway.pid()));
    let cpu_before = cpu_time_ms(gateway.pid());
    assert!(
        base_rss <= BASE,
        "phase=memory gw_59 rep={rep}: base RSS {} KiB > 48 MiB",
        base_rss >> 10
    );

    // Phase 1: setup (open 512 H2 connections and confirm in kernel and /metrics).
    let mut conns: Vec<TcpStream> = Vec::with_capacity(CAP);
    let mut sessions: Vec<ClientConnection> = Vec::new();
    for _ in 0..CAP {
        let mut c = if unread.is_some() {
            connect_stalled(port)
        } else {
            connect(port)
        };
        c.set_nonblocking(false).unwrap();
        let mut start = h2_frames::client_start();
        if unread.is_some() {
            // The windows of the client do not hold the answer back: only its socket does.
            start = h2_frames::H2_PREFACE.to_vec();
            start.extend(h2_frames::frame(
                SETTINGS,
                0,
                0,
                &[0, 4, 0, 0x7f, 0xff, 0xff],
            ));
            start.extend(h2_frames::frame(WINDOW_UPDATE, 0, 0, &[0x3f, 0xff, 0, 0]));
        }
        if tls {
            let name = "app.example".try_into().unwrap();
            let mut session = ClientConnection::new(client_tls.clone(), name).unwrap();
            session.set_buffer_limit(None);
            while session.is_handshaking() {
                session.complete_io(&mut c).expect("TLS handshake");
            }
            start = encrypt(&mut session, &start);
            sessions.push(session);
        }
        c.write_all(&start).unwrap();
        conns.push(c);
    }
    let peers = client_ports(&conns);
    server_holds(port, &peers, Duration::from_secs(20));
    let (active, accepted, refused) = gateway_conn_metrics(admin);
    if active != CAP as u64 || accepted != CAP as u64 || refused != 0 {
        let msg = format!(
            "phase=setup FAILED gw_59 rep={rep}: expected active=512 accepted=512 refused=0, \
             got active={active} accepted={accepted} refused={refused}"
        );
        record_rep_log(tag, rep, &msg);
        panic!("{msg}");
    }

    // Phase 2: cap enforcement (513th connection closed at accept, refused counter increments).
    let mut extra = connect(port);
    extra
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert!(
        closed(&mut extra),
        "phase=cap gw_59 rep={rep}: 513th connection was not closed at accept"
    );
    let cap_deadline = Instant::now() + Duration::from_secs(2);
    let mut cap_metrics = gateway_conn_metrics(admin);
    while Instant::now() < cap_deadline {
        cap_metrics = gateway_conn_metrics(admin);
        if cap_metrics.2 == 1 && cap_metrics.0 == CAP as u64 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if cap_metrics.0 != CAP as u64 || cap_metrics.2 != 1 {
        let msg = format!(
            "phase=cap FAILED gw_59 rep={rep}: expected active=512 refused=1, \
             got active={} accepted={} refused={}",
            cap_metrics.0, cap_metrics.1, cap_metrics.2
        );
        record_rep_log(tag, rep, &msg);
        panic!("{msg}");
    }

    std::thread::sleep(Duration::from_millis(200));
    let (conn_rss, _) = rss(gateway.pid());
    let conn_cg = scoped.then(|| cgroup_mem(gateway.pid()));

    let mut received = vec![Vec::new(); conns.len()];
    let base = if busy { REFUSED_IDS } else { 0 };
    if busy {
        for round in 0..=REFUSED / 4 {
            let requests = refused_requests(round);
            for (i, (c, session)) in conns.iter_mut().zip(&mut sessions).enumerate() {
                received[i].extend(send(c, &encrypt(session, &requests)));
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            server_connections(port, &peers),
            CAP,
            "phase=setup: a refused request ended its connection"
        );
    }
    let mut mirrored = busy.then(|| (conns.pop().unwrap(), sessions.pop().unwrap()));
    if let Some(head) = unread {
        // The request that gets the answer is alone on its connection until a pod has it.
        let mut request = head_frames(base + 1, head);
        if busy {
            request[4] &= !END_STREAM;
        }
        for (i, c) in conns.iter_mut().enumerate() {
            received[i].extend(match sessions.get_mut(i) {
                Some(session) => send(c, &encrypt(session, &request)),
                None => send(c, &request),
            });
        }
        in_flight(&backend_seen, conns.len());
        if busy {
            let part = h2_frames::frame(DATA, 0, base + 1, &[b'u'; UPLOAD / 6]);
            for _ in 0..6 {
                for (i, (c, session)) in conns.iter_mut().zip(&mut sessions).enumerate() {
                    received[i].extend(send(c, &encrypt(session, &part)));
                }
                std::thread::sleep(Duration::from_millis(400));
            }
        }
    }
    if let Some((c, session)) = &mut mirrored {
        // Each copy waits 10 s for its pod.
        let block = mirrored_head();
        for i in 0..MIRROR_COPIES {
            let id = base + 1 + 2 * u32::try_from(i).unwrap();
            send(c, &encrypt(session, &head_frames(id, &block)));
            in_flight(&mirror_seen, i + 1);
        }
    }
    if let Some((count, size)) = small.filter(|_| busy) {
        // The small frames take what is left of the connection window, which the gateway can open again.
        let head = h2_frames::frame(HEADERS, END_HEADERS, base + 3, &h2_post(None));
        let frame = h2_frames::frame(DATA, 0, base + 3, &vec![b'd'; size]);
        let mut opened = vec![65_535 - UPLOAD; conns.len()];
        let mut sent = 0;
        for round in 0..4 {
            let mut window = usize::MAX;
            for (i, (c, session)) in conns.iter_mut().zip(&mut sessions).enumerate() {
                let start = if round == 0 { &head[..] } else { &[] };
                received[i].extend(send(c, &encrypt(session, start)));
                opened[i] += window_updates(session, &std::mem::take(&mut received[i]));
                window = window.min(opened[i] - sent * size);
            }
            let more = (count - sent).min(window / size);
            for (i, (c, session)) in conns.iter_mut().zip(&mut sessions).enumerate() {
                received[i].extend(send(c, &encrypt(session, &frame.repeat(more))));
            }
            sent += more;
            std::thread::sleep(Duration::from_millis(200));
        }
        println!("gw_152 busy: {sent} of {count} small frames");
    }

    // The body is strictly within the 65,535-byte H2 initial stream/conn window (`H2_WINDOW`).
    let body = vec![b'b'; 16_000];
    let first_id = match (unread, busy) {
        (_, true) => base + 5,
        (Some(_), _) => 3,
        _ => 1,
    };
    let ids = (first_id..).step_by(2);
    let mut bytes = Vec::with_capacity(256 * 1024);
    for (id, head) in ids.clone().zip(heads) {
        let with_body = id == first_id && small.is_none();
        let last = if trailers.is_some() || with_body {
            END_HEADERS
        } else {
            LAST
        };
        bytes.extend(h2_frames::frame(HEADERS, last, id, head));
        if with_body {
            for _ in 0..4 {
                bytes.extend(h2_frames::frame(DATA, 0, id, &body));
            }
        }
    }
    match trailers {
        None if small.is_none() => bytes.extend(h2_frames::frame(DATA, END_STREAM, first_id, &[])),
        None => {}
        // A large head that is refused before each trailers does not make them larger.
        Some(trailers) => {
            let mut refused = h2_post(None);
            refused.extend(hpack_lines(120, 0));
            for (id, _) in ids.zip(heads) {
                if unread.is_none() && small.is_none() {
                    bytes.extend(h2_frames::frame(HEADERS, LAST, id + 100, &refused));
                }
                bytes.extend(h2_frames::frame(HEADERS, LAST, id, trailers));
            }
        }
    }
    if let Some((count, size)) = small.filter(|_| !busy) {
        const UNKNOWN: u8 = 0x42;
        bytes.extend(h2_frames::frame(HEADERS, END_HEADERS, 301, &h2_post(None)));
        for _ in 0..count {
            bytes.extend(h2_frames::frame(DATA, 0, 301, &vec![b'd'; size]));
            if unread.is_none() {
                bytes.extend(h2_frames::frame(UNKNOWN, 0, 0, &[0; 16_384]));
            }
        }
    }
    if let Some(open) = open {
        bytes.extend(open_head(base + 401, open));
    }
    for (i, c) in conns.iter_mut().enumerate() {
        match sessions.get_mut(i) {
            Some(session) => {
                let mut records = encrypt(session, &bytes);
                records.extend(encrypt(session, &[0; 16_384]));
                records.pop();
                send(c, &records)
            }
            None => send(c, &bytes),
        };
    }
    // The request with the small frames has no end: it can hold a place, but no pod counts it.
    in_flight(&backend_seen, if small.is_some() { 1 } else { conns.len() });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        server_connections(port, &peers),
        CAP,
        "phase=setup gw_59 rep={rep}: connections dropped"
    );

    if unread.is_some() {
        release.notify_waiters();
        std::thread::sleep(Duration::from_secs(2));
        // The gateway does not read now, so any bytes fill its receive queue.
        for _ in 0..20 {
            for c in &mut conns {
                while c.write(&[0; 700]).is_ok() {}
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let snap = server_stalled(port, &client_ports(&conns), Duration::from_secs(5));
        assert!(snap.is_ok(), "phase=setup: queues not full: {snap:?}");
    }

    // Phase 3: memory accounting + structured diagnostic log.
    let unsent = match (unread.is_some(), tls) {
        // A cgroup counts the sockets itself.
        (true, _) if scoped => 0,
        (true, _) => {
            let (tx, rx) = server_socket_queues_for(port, &peers);
            let (pod_tx, pod_rx) = client_socket_queues(&pod_ports);
            println!("gw_152 unread: queues to the pods tx={pod_tx} rx={pod_rx}");
            (tx + rx + pod_tx + pod_rx) / CAP as u64
        }
        (false, false) => SOCKETS + WRITE_BUFFER,
        (false, true) => SOCKETS + 2 * WRITE_BUFFER,
    };
    let (now_rss, peak_rss) = rss(gateway.pid());
    let now_cg = scoped.then(|| cgroup_mem(gateway.pid()));
    let (sum_tx, sum_rx) = server_socket_queues_for(port, &peers);
    let cpu_ms = cpu_time_ms(gateway.pid()).saturating_sub(cpu_before);
    if let (Some(base_c), Some(conn_c), Some(now_c)) = (base_cg, conn_cg, now_cg) {
        let routing_delta = now_c.current.saturating_sub(conn_c.current);
        let per_conn_total = now_c.current.saturating_sub(BASE) / CAP as u64 + unsent;
        let line = format!(
            "gw_59 budget rep={rep} (scoped: true): cg_base={} MiB, cg_conn={} MiB, cg_now={} MiB, \
             cg_peak={} MiB, cg_anon={} MiB, rss={} MiB, peak_rss={} MiB, \
             queues_tx={} KiB, queues_rx={} KiB, routing_delta={} KiB, per_conn_over_48m={} KiB, \
             mirrors={}, cpu_ms={cpu_ms}, active={}, accepted={}, refused={}",
            base_c.current >> 20,
            conn_c.current >> 20,
            now_c.current >> 20,
            now_c.peak >> 20,
            now_c.anon >> 20,
            now_rss >> 20,
            peak_rss >> 20,
            sum_tx >> 10,
            sum_rx >> 10,
            routing_delta >> 10,
            per_conn_total >> 10,
            mirror_seen.load(Ordering::SeqCst),
            cap_metrics.0,
            cap_metrics.1,
            cap_metrics.2,
        );
        record_rep_log(tag, rep, &line);
        assert!(
            now_c.current < HARD_LIMIT && now_c.peak < HARD_LIMIT,
            "phase=memory gw_59 rep={rep}: cgroup memory now={} MiB peak={} MiB >= 432 MiB",
            now_c.current >> 20,
            now_c.peak >> 20
        );
        assert!(
            open.is_some() || now_c.current < TARGET,
            "phase=memory gw_59 rep={rep}: cgroup memory now={} MiB >= 192 MiB target",
            now_c.current >> 20
        );
        assert!(
            per_conn_total <= PER_CONNECTION,
            "phase=memory gw_59 rep={rep}: per-connection over 48 MiB base {} KiB > 768 KiB",
            per_conn_total >> 10
        );
    } else {
        let routing_delta = now_rss.saturating_sub(conn_rss);
        let per_conn_total = now_rss.saturating_sub(BASE) / CAP as u64 + unsent;
        let line = format!(
            "gw_59 budget rep={rep} (scoped: false): base_rss={} MiB, conn_rss={} MiB, now_rss={} MiB, \
             peak_rss={} MiB, queues_tx={} KiB, queues_rx={} KiB, routing_delta={} KiB, \
             per_conn_over_48m={} KiB, mirrors={}, cpu_ms={cpu_ms}, active={}, accepted={}, refused={}",
            base_rss >> 20,
            conn_rss >> 20,
            now_rss >> 20,
            peak_rss >> 20,
            sum_tx >> 10,
            sum_rx >> 10,
            routing_delta >> 10,
            per_conn_total >> 10,
            mirror_seen.load(Ordering::SeqCst),
            cap_metrics.0,
            cap_metrics.1,
            cap_metrics.2,
        );
        record_rep_log(tag, rep, &line);
        assert!(
            peak_rss < HARD_LIMIT,
            "phase=memory gw_59 rep={rep}: peak_rss={} MiB >= 432 MiB",
            peak_rss >> 20
        );
        assert!(
            per_conn_total <= PER_CONNECTION,
            "phase=memory gw_59 rep={rep}: per-connection over 48 MiB base {} KiB > 768 KiB",
            per_conn_total >> 10
        );
    }

    // Phase 4: close deadline (all held connections drain to 0 within 5 s).
    release.notify_waiters();
    drop(conns);
    drop(mirrored);
    let close_deadline = Instant::now() + Duration::from_secs(5);
    let mut drained = false;
    while Instant::now() < close_deadline {
        let (a, _, _) = gateway_conn_metrics(admin);
        if server_connections(port, &peers) == 0 && a == 0 {
            drained = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !drained {
        let (a, acc, refu) = gateway_conn_metrics(admin);
        let msg = format!(
            "phase=close_deadline FAILED gw_59 rep={rep}: kernel={} active={a} \
             accepted={acc} refused={refu}",
            server_connections(port, &peers)
        );
        record_rep_log(tag, rep, &msg);
        panic!("{msg}");
    }
    drop(gateway);
    drop(rt);
}
