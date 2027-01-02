//! Helpers of the gateway role tests (GW-18 to GW-20): free ports, the process, raw HTTP/1
//! answers and the kernel's view of the sockets.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use mimic_runtime::testing::{Process, run_within, wait_status};

pub const BIN: &str = env!("CARGO_BIN_EXE_mimic-sidecar");

/// A port that no socket holds, reserved for this test process.
///
/// It is below the ephemeral range (32768 and up), so no `:0` bind and no outgoing connection
/// takes it between this call and the bind of the gateway. The lock file keeps a parallel test
/// process off it until this one exits.
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(10_000);
    static HELD: Mutex<Vec<File>> = Mutex::new(Vec::new());
    loop {
        let port = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(port < 32_768, "no free test port");
        let path = std::env::temp_dir().join(format!("mimic-test-port-{port}"));
        let Ok(lock) = File::create(path) else {
            continue;
        };
        if lock.try_lock().is_ok() && TcpListener::bind(("0.0.0.0", port)).is_ok() {
            HELD.lock().unwrap().push(lock);
            return port;
        }
    }
}

/// An address of this host that a gateway view accepts as an endpoint (not loopback, not
/// link-local); IPv4 first.
pub fn non_special_local_ip() -> Option<IpAddr> {
    let addrs = nix::ifaddrs::getifaddrs().ok()?;
    let mut v6 = None;
    for ifa in addrs {
        let Some(sa) = ifa.address else {
            continue;
        };
        let ip = if let Some(s4) = sa.as_sockaddr_in() {
            IpAddr::V4(s4.ip())
        } else if let Some(s6) = sa.as_sockaddr_in6() {
            IpAddr::V6(s6.ip())
        } else {
            continue;
        };
        let special = match ip {
            IpAddr::V4(a) => {
                a.is_unspecified()
                    || a.is_loopback()
                    || a.is_link_local()
                    || a.is_broadcast()
                    || a.is_multicast()
            }
            IpAddr::V6(a) => {
                a.is_unspecified()
                    || a.is_loopback()
                    || a.is_unicast_link_local()
                    || a.is_multicast()
            }
        };
        if !special {
            if ip.is_ipv4() {
                return Some(ip);
            }
            v6.get_or_insert(ip);
        }
    }
    v6
}

/// The comma-separated value of `MIMIC_GATEWAY_PORTS` for `ports`.
pub fn ports_value(ports: &[u16]) -> String {
    ports
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// A gateway on `ports` with `extra`, ready (`/readyz` 200); returns it with its admin address.
pub fn gateway(ports: &[u16], extra: &[(&str, &str)]) -> (Process, SocketAddr) {
    let ports = ports_value(ports);
    let mut env = vec![
        ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
        ("MIMIC_ROLE", "gateway"),
        ("MIMIC_GATEWAY_PORTS", ports.as_str()),
    ];
    env.extend_from_slice(extra);
    let mut process = Process::spawn(BIN, &env);
    let admin = process.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));
    (process, admin)
}

/// Runs the binary with only `PATH` and `env`; kills it and fails after 10 s: a value wrongly
/// accepted starts a gateway that never exits.
pub fn run_bounded(env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let (status, out, err) = run_within(BIN, &[], env, Duration::from_secs(10));
    (status.code(), out, err)
}

pub fn local(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

pub fn connect(port: u16) -> TcpStream {
    let stream = TcpStream::connect_timeout(&local(port), Duration::from_secs(2)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
}

/// An HTTP/1 answer head as the client read it.
#[derive(Debug)]
pub struct Head {
    pub status: u16,
    /// Every field, the name in lower case, in the order received.
    pub fields: Vec<(String, String)>,
    /// Bytes read after the head.
    pub rest: Vec<u8>,
}

impl Head {
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Exactly `x-mimic-error: no-route` and `content-length: 0`, then nothing, plus `extra`.
    pub fn assert_no_route(&self, extra: &[(&str, &str)]) {
        assert_eq!(self.status, 404, "{self:?}");
        let mut fields = self.fields.clone();
        fields.sort();
        let mut want: Vec<(String, String)> =
            [("content-length", "0"), ("x-mimic-error", "no-route")]
                .iter()
                .chain(extra)
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect();
        want.sort();
        assert_eq!(fields, want, "{self:?}");
        assert!(self.rest.is_empty(), "{self:?}");
    }
}

/// Reads one answer head from `stream` (an error at EOF before it ends).
pub fn read_head(stream: &mut TcpStream) -> io::Result<Head> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .expect("status line");
    let fields = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Ok(Head {
        status,
        fields,
        rest: buf[end + 4..].to_vec(),
    })
}

/// Sends `GET path` (keep-alive) and reads the answer head.
pub fn get(stream: &mut TcpStream, path: &str) -> Head {
    write!(stream, "GET {path} HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    read_head(stream).expect("an answer")
}

/// True when the peer closed `stream` (a FIN or a reset); false at the read timeout.
pub fn closed(stream: &mut TcpStream) -> bool {
    let mut buf = [0u8; 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return false;
            }
            Err(_) => return true,
        }
    }
}

/// Waits for `stream` to be closed by the peer; the time since `start`. Panics after 5 s.
pub fn closed_after(stream: &mut TcpStream, start: Instant) -> Duration {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    assert!(closed(stream), "still open after 5 s");
    start.elapsed()
}

/// The sockets of `/proc/net/tcp` (IPv4) as `(local port, remote port, state, tx_queue, rx_queue)`.
/// The kernel lists a table in several reads, so a socket made or closed meanwhile (a parallel
/// test) can show twice: one row for each pair of addresses.
fn tcp_sockets() -> Vec<(u16, u16, u8, u32, u32)> {
    let table = std::fs::read_to_string("/proc/net/tcp").unwrap();
    let mut seen = std::collections::HashSet::new();
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut cols = line.split_whitespace().skip(1);
            let (local_addr, remote_addr) = (cols.next()?, cols.next()?);
            let port = |addr: &str| u16::from_str_radix(addr.rsplit(':').next()?, 16).ok();
            let (local, remote) = (port(local_addr)?, port(remote_addr)?);
            let state = u8::from_str_radix(cols.next()?, 16).ok()?;
            let mut queues = cols.next()?.split(':');
            let tx = u32::from_str_radix(queues.next()?, 16).ok()?;
            let rx = u32::from_str_radix(queues.next()?, 16).ok()?;
            if !seen.insert((local_addr, remote_addr)) {
                return None;
            }
            Some((local, remote, state, tx, rx))
        })
        .collect()
}

const LISTEN: u8 = 0x0a;

/// Waits (at most 5 s) until no connection waits in the accept queue of the IPv4 listener on
/// `port`: the `rx_queue` of a listening socket is its accept backlog.
pub fn accept_queue_empty(port: u16) {
    wait_kernel(&format!("the accept queue of {port} drained"), || {
        tcp_sockets()
            .iter()
            .any(|&(l, _, state, _, rx)| l == port && state == LISTEN && rx == 0)
    });
}

/// Waits (at most 5 s) until the server side of `client` (connected to `port`) has read every
/// byte the client sent.
pub fn server_read_all(port: u16, client: &TcpStream) {
    let peer = client.local_addr().unwrap().port();
    wait_kernel(&format!("the server read {peer}"), || {
        tcp_sockets()
            .iter()
            .any(|&(l, r, state, _, rx)| l == port && r == peer && state != LISTEN && rx == 0)
    });
}

const ESTABLISHED: u8 = 0x01;

/// The local ports of `clients`: the key of the server sockets that are theirs.
pub fn client_ports(clients: &[TcpStream]) -> Vec<u16> {
    clients
        .iter()
        .map(|c| c.local_addr().unwrap().port())
        .collect()
}

/// Waits (at most `within`) until `n` connections to the IPv4 listener on `port` are accepted
/// and open, and the server has read every byte their clients sent. `peers` are the client
/// ports of the caller: a parallel test that shares the port space does not count.
pub fn server_holds(port: u16, peers: &[u16], within: Duration) {
    let n = peers.len();
    wait_kernel_within(&format!("{n} connections held on {port}"), within, || {
        let sockets = tcp_sockets();
        let listening = sockets
            .iter()
            .any(|&(l, _, state, _, rx)| l == port && state == LISTEN && rx == 0);
        let held: Vec<_> = sockets
            .iter()
            .filter(|&&(l, r, state, _, _)| l == port && state == ESTABLISHED && peers.contains(&r))
            .collect();
        listening && held.len() == n && held.iter().all(|&&(_, _, _, _, rx)| rx == 0)
    });
}

/// Kernel queue and accept-backlog snapshot for one listener port and client peer set.
#[derive(Debug, Clone, Copy)]
pub struct StallSnapshot {
    pub listening: bool,
    pub accept_backlog: u32,
    pub established: usize,
    pub tx_stalled: usize,
    pub rx_stalled: usize,
    pub both_stalled: usize,
    pub sum_tx: u64,
    pub sum_rx: u64,
}

impl StallSnapshot {
    pub fn is_stalled(self, n: usize) -> bool {
        self.listening
            && self.accept_backlog == 0
            && self.established == n
            && self.both_stalled == n
    }
}

/// Captures a peer-filtered snapshot of kernel queues on `port` for `peers`.
pub fn server_stall_snapshot(port: u16, peers: &[u16]) -> StallSnapshot {
    let sockets = tcp_sockets();
    let listener = sockets
        .iter()
        .find(|&&(l, _, state, _, _)| l == port && state == LISTEN);
    let (listening, accept_backlog) = match listener {
        Some(&(_, _, _, _, rx)) => (true, rx),
        None => (false, 0),
    };
    let mut snap = StallSnapshot {
        listening,
        accept_backlog,
        established: 0,
        tx_stalled: 0,
        rx_stalled: 0,
        both_stalled: 0,
        sum_tx: 0,
        sum_rx: 0,
    };
    for &(_, _, _, tx, rx) in sockets
        .iter()
        .filter(|&&(l, r, state, _, _)| l == port && state == ESTABLISHED && peers.contains(&r))
    {
        snap.established += 1;
        if tx > 0 {
            snap.tx_stalled += 1;
        }
        if rx > 0 {
            snap.rx_stalled += 1;
        }
        if tx > 0 && rx > 0 {
            snap.both_stalled += 1;
        }
        snap.sum_tx += u64::from(tx);
        snap.sum_rx += u64::from(rx);
    }
    snap
}

/// Waits (at most `within`) until all `peers` on `port` are `ESTABLISHED` with both
/// send (`tx_queue > 0`) and receive (`rx_queue > 0`) kernel queues stalled and an empty backlog.
pub fn server_stalled(
    port: u16,
    peers: &[u16],
    within: Duration,
) -> Result<StallSnapshot, StallSnapshot> {
    let deadline = Instant::now() + within;
    loop {
        let snap = server_stall_snapshot(port, peers);
        if snap.is_stalled(peers.len()) {
            return Ok(snap);
        }
        if Instant::now() >= deadline {
            return Err(snap);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Returns `(sum_tx, sum_rx)` kernel queue bytes across all `ESTABLISHED` server sockets on
/// `port`.
#[allow(dead_code)]
pub fn server_socket_queues(port: u16) -> (u64, u64) {
    tcp_sockets()
        .iter()
        .filter(|&&(l, _, state, _, _)| l == port && state == ESTABLISHED)
        .fold((0u64, 0u64), |(tx_sum, rx_sum), &(_, _, _, tx, rx)| {
            (tx_sum + u64::from(tx), rx_sum + u64::from(rx))
        })
}

/// Returns `(sum_tx, sum_rx)` kernel queue bytes across `ESTABLISHED` sockets for `peers`.
pub fn server_socket_queues_for(port: u16, peers: &[u16]) -> (u64, u64) {
    let snap = server_stall_snapshot(port, peers);
    (snap.sum_tx, snap.sum_rx)
}

/// Returns `(sum_tx, sum_rx)` kernel queue bytes across the `ESTABLISHED` sockets that this host
/// opened to `ports`.
#[allow(dead_code)]
pub fn client_socket_queues(ports: &[u16]) -> (u64, u64) {
    tcp_sockets()
        .iter()
        .filter(|&&(_, r, state, _, _)| state == ESTABLISHED && ports.contains(&r))
        .fold((0u64, 0u64), |(tx_sum, rx_sum), &(_, _, _, tx, rx)| {
            (tx_sum + u64::from(tx), rx_sum + u64::from(rx))
        })
}

/// Returns a map from client ephemeral port to `(tx_queue, rx_queue)` for all `ESTABLISHED`
/// server sockets on `port`.
pub fn server_queues_by_peer(port: u16) -> std::collections::HashMap<u16, (u32, u32)> {
    tcp_sockets()
        .iter()
        .filter(|&&(l, _, state, _, _)| l == port && state == ESTABLISHED)
        .map(|&(_, r, _, tx, rx)| (r, (tx, rx)))
        .collect()
}

/// True when all `peers` on `port` are `ESTABLISHED` with `tx_queue > 0 && rx_queue > 0` and
/// an empty listener accept queue.
pub fn server_is_stalled(port: u16, peers: &[u16]) -> bool {
    server_stall_snapshot(port, peers).is_stalled(peers.len())
}

/// The connections from `peers` (client ports) to `port` that the server holds open now.
pub fn server_connections(port: u16, peers: &[u16]) -> usize {
    tcp_sockets()
        .iter()
        .filter(|&&(l, r, state, _, _)| l == port && state == ESTABLISHED && peers.contains(&r))
        .count()
}

/// Waits up to `within` until `server_connections(port, peers)` reaches 0.
#[allow(dead_code)]
pub fn wait_connections_drained(port: u16, peers: &[u16], within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if server_connections(port, peers) == 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    server_connections(port, peers) == 0
}

fn wait_kernel(what: &str, cond: impl FnMut() -> bool) {
    wait_kernel_within(what, Duration::from_secs(5), cond);
}

fn wait_kernel_within(what: &str, within: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("never: {what}");
}
