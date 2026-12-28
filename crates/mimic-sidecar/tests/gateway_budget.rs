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
use common::gateway_rig::{
    BIN, client_ports, closed, connect, free_port, local, non_special_local_ip, server_connections,
    server_holds, server_is_stalled, server_queues_by_peer, server_socket_queues, server_stalled,
};
use common::h2_frames::{self, DATA, END_HEADERS, END_STREAM, HEADERS};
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
use serde_json::json;
use socket2::{Domain, SockRef, Socket, Type};
use tokio::net::TcpListener;
use tokio::sync::Notify;

/// `gateway.maxConnections`, the cap of the generated pod.
const CAP: usize = 512;
/// `limits.memory` of the default `gateway.resources`.
const LIMIT: u64 = 256 << 20;
/// Hard ceiling from GW-59 (512 * 384 KiB + 48 MiB).
const HARD_LIMIT: u64 = 240 << 20;
/// The budget of §7.10: per held connection (process + kernel socket buffers), and base (#457).
const PER_CONNECTION: u64 = 384 << 10;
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
fn open_stalled(port: u16, held: Held) -> Vec<TcpStream> {
    let mut states: Vec<PumpState> = (0..CAP).map(|_| PumpState::new(port, held)).collect();
    // Each 404 runs PR 3's edge checks, Tracker, metrics and access line: CI stalls in ~20 s, a
    // 2-CPU machine needs ~50 s.
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        let queues = matches!(held, Held::H2Stalled).then(|| server_queues_by_peer(port));
        let mut wrote_any = false;
        let mut peer_closed = false;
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
                        peer_closed = true;
                        break;
                    }
                    Ok(n) => {
                        state.pos += n;
                        state.total_sent += n;
                        wrote_any = true;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        peer_closed = true;
                        break;
                    }
                }
            }
            if peer_closed {
                break;
            }
        }
        if peer_closed {
            return states.into_iter().map(|s| s.stream).collect();
        }
        if matches!(held, Held::H2Stalled) && wrote_any {
            std::thread::sleep(Duration::from_millis(25));
        }
        if !wrote_any {
            // Give hyper a moment to answer the latest batch so server tx_queue fills too.
            std::thread::sleep(Duration::from_millis(50));
            // Each socket, not the sum: on 2 CPUs some pipelined sockets fill their queues seconds
            // after the others.
            if server_is_stalled(port, CAP) {
                break;
            }
        }
    }
    server_stalled(port, CAP, Duration::from_secs(10));
    states.into_iter().map(|s| s.stream).collect()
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

/// One run: the cap of connections held as `held`; returns the base RSS and the memory per held
/// connection (cgroup `memory.current` when scoped, else RSS + kernel socket queues).
fn run(held: Held) -> (u64, u64) {
    let port = free_port();
    let (gateway, scoped) = pod_gateway(port);
    // The allocator and the runtime settle after the first `/readyz`.
    std::thread::sleep(Duration::from_millis(300));
    let (base, _) = rss(gateway.pid());
    let base_cg = scoped.then(|| cgroup_mem(gateway.pid()));

    let open = match held {
        Held::Pipelined | Held::H2Stalled => open_stalled(port, held),
        Held::Head | Held::Preface | Held::Stream => {
            let bytes = held.fixed_bytes();
            let mut open: Vec<TcpStream> = Vec::with_capacity(CAP);
            for _ in 0..CAP {
                let mut c = connect(port);
                c.write_all(&bytes).expect("the bytes are sent");
                open.push(c);
            }
            server_holds(port, &client_ports(&open), Duration::from_secs(30));
            open
        }
    };
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        server_connections(port, &client_ports(&open)),
        CAP,
        "{held:?}: a connection closed (gateway OOM-killed?)"
    );
    let (now, peak) = rss(gateway.pid());
    let now_cg = scoped.then(|| cgroup_mem(gateway.pid()));
    let (sum_tx, sum_rx) = server_socket_queues(port);

    let mut over = connect(port);
    over.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert!(
        closed(&mut over),
        "{held:?}: the connection over the cap is open"
    );

    let (budget_peak, per) = if let (Some(base_cg), Some(now_cg)) = (base_cg, now_cg) {
        let per = now_cg.current.saturating_sub(base_cg.current) / CAP as u64;
        println!(
            "gw_19 budget {held:?} (scoped: true): base RSS {} KiB, RSS {} KiB, peak RSS {} KiB, \
             cg base {} KiB, cg now {} KiB, cg peak {} KiB, cg sock {} KiB, cg anon {} KiB, \
             queues tx={} KiB rx={} KiB, {} B/conn",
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
            per
        );
        assert!(
            now_cg.current < LIMIT / 4 * 3 && now_cg.peak < LIMIT / 4 * 3,
            "{held:?}: cgroup memory now={} KiB peak={} KiB over 75% of the limit",
            now_cg.current >> 10,
            now_cg.peak >> 10
        );
        (now_cg.peak, per)
    } else {
        let with_queues = now + sum_tx + sum_rx;
        let peak_with_queues = peak + sum_tx + sum_rx;
        let per = with_queues.saturating_sub(base) / CAP as u64;
        println!(
            "gw_19 budget {held:?} (scoped: false): base RSS {} KiB, RSS {} KiB, peak RSS {} KiB, \
             queues tx={} KiB rx={} KiB, {} B/conn",
            base >> 10,
            now >> 10,
            peak >> 10,
            sum_tx >> 10,
            sum_rx >> 10,
            per
        );
        (peak_with_queues, per)
    };
    assert!(
        budget_peak < LIMIT / 4 * 3,
        "{held:?}: peak memory {} KiB over 75% of the limit",
        budget_peak >> 10
    );
    drop(open);
    (base, per)
}

#[test]
fn gw_19_the_cap_of_held_connections_fits_the_memory_budget() {
    let _logs = capture_logs();
    for held in [
        Held::Head,
        Held::Preface,
        Held::Stream,
        Held::Pipelined,
        Held::H2Stalled,
    ] {
        let (base, per) = run(held);
        assert!(base <= BASE, "{held:?}: base RSS {} KiB", base >> 10);
        assert!(
            per <= PER_CONNECTION,
            "{held:?}: {per} B per held connection"
        );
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
    let accepted = scrape_metric(&body, "mimic_gateway_connections_total", "result=\"accepted\"")
        .expect("phase=metrics: missing mimic_gateway_connections_total{result=\"accepted\"}");
    let refused = scrape_metric(&body, "mimic_gateway_connections_total", "result=\"refused\"")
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
    panic!("phase=cap: expected active=512 accepted=512 refused=1, got active={active} accepted={accepted} refused={refused}");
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

/// Literal HPACK header block of ~14.5 KiB (`4 * 14.5 KiB = 58 KiB <= 64 KiB`, `< 16 KiB` HPACK list size).
fn h2_head_15k(content_length: Option<&str>) -> Vec<u8> {
    let mut block = Vec::with_capacity(16 * 1024);
    for (n, v) in [
        (":method", "POST"),
        (":scheme", "http"),
        (":authority", "app.example"),
        (":path", "/route"),
    ] {
        block.push(0x00);
        block.push(n.len() as u8);
        block.extend_from_slice(n.as_bytes());
        block.push(v.len() as u8);
        block.extend_from_slice(v.as_bytes());
    }
    if let Some(len) = content_length {
        block.push(0x00);
        block.push("content-length".len() as u8);
        block.extend_from_slice(b"content-length");
        block.push(len.len() as u8);
        block.extend_from_slice(len.as_bytes());
    }
    let val = [b'h'; 900];
    for i in 0..15 {
        let name = format!("x-pad-{i:02}");
        block.push(0x00);
        block.push(name.len() as u8);
        block.extend_from_slice(name.as_bytes());
        // Value length 900 encoded as HPACK integer (prefix 7): 0x7f, then 900 - 127 = 773 -> 0x85, 0x06.
        block.push(0x7f);
        block.push(0x85);
        block.push(0x06);
        block.extend_from_slice(&val);
    }
    block
}

#[test]
fn gw_59_routing_reserve_stays_within_256mi_cgroup() {
    let _logs = capture_logs();
    let Some(host_ip) = non_special_local_ip() else {
        eprintln!("gw_59 skipped: no non-special local IP on host");
        return;
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let backend_seen = Arc::new(AtomicUsize::new(0));
    let mirror_seen = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());

    let port = free_port();
    let (api_addr, api_ca, _api_tx) = rt.block_on(async {
        let spawn_non_answering = |counter: Arc<AtomicUsize>, release: Arc<Notify>| async move {
            let listener = TcpListener::bind(SocketAddr::new(host_ip, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let (counter, release) = (counter.clone(), release.clone());
                    tokio::spawn(async move {
                        let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                            let (counter, release) = (counter.clone(), release.clone());
                            async move {
                                let _ = req.into_body().collect().await;
                                counter.fetch_add(1, Ordering::SeqCst);
                                release.notified().await;
                                Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::new())))
                            }
                        });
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

        let app_addr = spawn_non_answering(backend_seen.clone(), release.clone()).await;
        let mir_addr = spawn_non_answering(mirror_seen.clone(), release.clone()).await;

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
                certificates: None,
                hostname: "*".into(),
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
        (api.addr, api.ca_pem, tx)
    });

    let dir = tempfile::tempdir().unwrap();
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

    let (base_rss, _) = rss(gateway.pid());
    let base_cg = scoped.then(|| cgroup_mem(gateway.pid()));
    assert!(
        base_rss <= BASE,
        "gw_59 base RSS {} KiB > 48 MiB",
        base_rss >> 10
    );

    // Open 512 H2 connections first to measure the connection share before routing streams.
    let mut conns: Vec<TcpStream> = Vec::with_capacity(CAP);
    for _ in 0..CAP {
        let mut c = connect(port);
        c.write_all(&h2_frames::client_start()).unwrap();
        conns.push(c);
    }
    server_holds(port, &client_ports(&conns), Duration::from_secs(20));
    let mut extra = connect(port);
    assert!(
        closed(&mut extra),
        "gw_59: 513th connection was not closed at accept"
    );

    std::thread::sleep(Duration::from_millis(200));
    let (conn_rss, _) = rss(gateway.pid());
    let conn_cg = scoped.then(|| cgroup_mem(gateway.pid()));

    // Send 4 concurrent streams (~14.5 KiB head each = 58 KiB/conn <= 64 KiB) + 64,000-byte body
    // strictly within the 65,535-byte H2 initial stream/conn window (`H2_WINDOW`).
    let sized_head = h2_head_15k(Some("64000"));
    let head = h2_head_15k(None);
    let body = vec![b'b'; 16_000];
    let mut template = Vec::with_capacity(head.len() * 4 + 65_000 + 128);
    template.extend(h2_frames::frame(HEADERS, END_HEADERS, 1, &sized_head));
    for _ in 0..4 {
        template.extend(h2_frames::frame(DATA, 0, 1, &body));
    }
    template.extend(h2_frames::frame(DATA, END_STREAM, 1, &[]));
    for id in [3u32, 5, 7] {
        template.extend(h2_frames::frame(
            HEADERS,
            END_HEADERS | END_STREAM,
            id,
            &head,
        ));
    }
    for c in &mut conns {
        c.set_nonblocking(true).unwrap();
        let mut off = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut sink = [0u8; 4096];
        while off < template.len() && Instant::now() < deadline {
            let _ = io::Read::read(c, &mut sink);
            match c.write(&template[off..]) {
                Ok(0) => break,
                Ok(n) => off += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
        let _ = io::Read::read(c, &mut sink);
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    while backend_seen.load(Ordering::SeqCst) < CAP && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        backend_seen.load(Ordering::SeqCst),
        CAP,
        "gw_59 expected 512 in-flight routed requests at backend"
    );
    assert_eq!(
        server_connections(port, &client_ports(&conns)),
        CAP,
        "gw_59 connections dropped"
    );

    let (now_rss, peak_rss) = rss(gateway.pid());
    let now_cg = scoped.then(|| cgroup_mem(gateway.pid()));
    if let (Some(base_c), Some(conn_c), Some(now_c)) = (base_cg, conn_cg, now_cg) {
        let routing_delta = now_c.current.saturating_sub(conn_c.current);
        let per_conn_total = now_c.current.saturating_sub(BASE) / CAP as u64;
        println!(
            "gw_59 budget (scoped: true): cg_base={} MiB, cg_conn={} MiB, cg_now={} MiB, \
             cg_peak={} MiB, cg_anon={} MiB, rss={} MiB, peak_rss={} MiB, \
             routing_delta={} KiB, per_conn_over_48m={} KiB, mirrors={}",
            base_c.current >> 20,
            conn_c.current >> 20,
            now_c.current >> 20,
            now_c.peak >> 20,
            now_c.anon >> 20,
            now_rss >> 20,
            peak_rss >> 20,
            routing_delta >> 10,
            per_conn_total >> 10,
            mirror_seen.load(Ordering::SeqCst),
        );
        assert!(
            now_c.current < HARD_LIMIT && now_c.peak < HARD_LIMIT,
            "gw_59 cgroup memory now={} MiB peak={} MiB >= 240 MiB",
            now_c.current >> 20,
            now_c.peak >> 20
        );
        assert!(
            now_c.current < LIMIT / 4 * 3,
            "gw_59 cgroup memory now={} MiB >= 192 MiB target",
            now_c.current >> 20
        );
        assert!(
            per_conn_total <= PER_CONNECTION,
            "gw_59 per-connection over 48 MiB base {} KiB > 384 KiB",
            per_conn_total >> 10
        );
    } else {
        let routing_delta = now_rss.saturating_sub(conn_rss);
        let per_conn_total = now_rss.saturating_sub(BASE) / CAP as u64;
        println!(
            "gw_59 budget (scoped: false): base_rss={} MiB, conn_rss={} MiB, now_rss={} MiB, \
             peak_rss={} MiB, routing_delta={} KiB, per_conn_over_48m={} KiB, mirrors={}",
            base_rss >> 20,
            conn_rss >> 20,
            now_rss >> 20,
            peak_rss >> 20,
            routing_delta >> 10,
            per_conn_total >> 10,
            mirror_seen.load(Ordering::SeqCst),
        );
        assert!(peak_rss < HARD_LIMIT);
        assert!(per_conn_total <= PER_CONNECTION);
    }

    release.notify_waiters();
    drop(conns);
    drop(gateway);
    drop(rt);
}
