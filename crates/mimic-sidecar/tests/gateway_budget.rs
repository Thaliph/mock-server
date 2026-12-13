//! GW-19, the memory budget of the gateway role (spec §7.10, #574): with the configuration of the
//! generated pod, a client holds the cap of connections in the three costliest shapes, and the
//! process stays inside the budget of `gateway.resources`. The criterion names the release build
//! (`cargo test --release -p mimic-sidecar --test gateway_budget -- --nocapture`); the debug
//! build of `cargo test` checks the same bounds.
//!
//! When `systemd-run --user` works, the process runs in a scope with the pod's memory limit, as
//! in the pod; elsewhere (a CI runner without a user manager) the RSS bounds alone apply.

mod common;

use std::io::{self, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use common::capture_logs;
use common::gateway_rig::{
    BIN, closed, connect, free_port, local, server_connections, server_holds, server_socket_queues,
    server_stalled,
};
use common::h2_frames::{self, DATA, END_HEADERS, END_STREAM, HEADERS};
use mimic_runtime::testing::{Process, wait_status};
use socket2::{Domain, SockRef, Socket, Type};

/// `gateway.maxConnections`, the cap of the generated pod.
const CAP: usize = 512;
/// `limits.memory` of the default `gateway.resources`.
const LIMIT: u64 = 256 << 20;
/// The budget of §7.10: per held connection (process + kernel socket buffers), and base.
const PER_CONNECTION: u64 = 384 << 10;
const BASE: u64 = 32 << 20;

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
            Held::Stream => {
                let mut out = h2_frames::client_start();
                out.extend(h2_frames::frame(
                    HEADERS,
                    END_HEADERS,
                    1,
                    h2_frames::GET_ROOT,
                ));
                let mut left = 65_535usize;
                while left > 0 {
                    let n = left.min(16_384);
                    out.extend(h2_frames::frame(DATA, 0, 1, &vec![b'x'; n]));
                    left -= n;
                }
                out
            }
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
    sock.connect_timeout(&local(port).into(), Duration::from_secs(2))
        .expect("connect");
    sock.set_nonblocking(true).expect("set_nonblocking");
    sock.into()
}

struct PumpState {
    stream: TcpStream,
    pending: Vec<u8>,
    pos: usize,
    next_stream: u32,
}

impl PumpState {
    fn new(port: u16, held: Held) -> Self {
        let initial = match held {
            Held::Pipelined => b"GET / HTTP/1.1\r\nHost: a\r\n\r\n".repeat(1024),
            Held::H2Stalled => Held::Stream.fixed_bytes(),
            _ => unreachable!(),
        };
        Self {
            stream: connect_stalled(port),
            pending: initial,
            pos: 0,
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
                for _ in 0..16 {
                    self.pending.extend(h2_frames::frame(
                        HEADERS,
                        END_HEADERS | END_STREAM,
                        self.next_stream,
                        h2_frames::GET_ROOT,
                    ));
                    self.next_stream += 2;
                }
            }
            _ => unreachable!(),
        }
    }
}

/// Pumps `CAP` non-blocking sockets in rounds until every socket stalls (`WouldBlock`) and both
/// kernel queues (`tx_queue > 0 && rx_queue > 0`) are non-empty on the server.
fn open_stalled(port: u16, held: Held) -> Vec<TcpStream> {
    let mut states: Vec<PumpState> = (0..CAP).map(|_| PumpState::new(port, held)).collect();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let mut wrote_any = false;
        let mut peer_closed = false;
        for state in &mut states {
            for _ in 0..1 {
                state.refill(held);
                match state.stream.write(&state.pending[state.pos..]) {
                    Ok(0) => {
                        peer_closed = true;
                        break;
                    }
                    Ok(n) => {
                        state.pos += n;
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
            std::thread::sleep(Duration::from_millis(15));
        }
        if !wrote_any {
            // Give hyper a moment to answer the latest batch so server tx_queue fills too.
            std::thread::sleep(Duration::from_millis(50));
            let (tx, rx) = server_socket_queues(port);
            if server_connections(port) == CAP && tx > 0 && rx > 0 {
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
            server_holds(port, CAP, Duration::from_secs(30));
            open
        }
    };
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        server_connections(port),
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
