//! GW-124, the TLS memory budget of the gateway role (spec §7.10, §12.51, #458): with the
//! configuration of the generated pod (`MIMIC_MAX_CONNECTIONS=512`, cgroup memory limit of
//! 256 MiB) and one `HTTPS` listener with an ECDSA P-256 certificate, a client holds 512
//! connections in the costliest TLS shapes:
//! - (a) a ClientHello whose handshake header gives 65 535 bytes, sent in TLS records up to its
//!   last 1 KiB (worst case of the `rustls` deframer);
//! - (b) a full TLS handshake, then a 63 KiB HTTP/1 head without its end;
//! - (c) a full TLS handshake, then pipelined HTTP/1 requests with no answer read until both
//!   kernel queues stall;
//! - (d) a full TLS handshake with ALPN `h2`, then one stream with 64 KiB of unread data and
//!   HTTP/2 requests with no answer read until both kernel queues stall (#816).
//!
//! Run in release mode with:
//! `cargo test --release -p mimic-sidecar --test gateway_tls_memory -- --nocapture`

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::net::TcpStream;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{capture_logs, h2_frames};
use common::gateway_rig::{
    BIN, client_ports, closed, connect, free_port, local, server_connections, server_holds,
    server_is_stalled, server_queues_by_peer, server_socket_queues, server_stalled,
};
use mesh_api::mesh_api_live;
use mimic_core::gateway::view::{GatewayView, ListenerView};
use mimic_core::mesh::view::FORMAT;
use mimic_runtime::testing::{Process, wait_status};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, PKCS_ECDSA_P256_SHA256,
};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore};
use serde_json::json;
use socket2::{Domain, SockRef, Socket, Type};

/// `gateway.maxConnections`, the cap of the generated pod.
const CAP: usize = 512;
/// `limits.memory` of the default `gateway.resources`.
const LIMIT: u64 = 256 << 20;
/// 75% target ceiling of `LIMIT` (192 MiB).
const TARGET_LIMIT: u64 = LIMIT / 4 * 3;
/// Per held connection budget of §7.10 (process + kernel socket buffers).
const PER_CONNECTION: u64 = 384 << 10;
/// Base process RSS budget of §7.10 (48 MiB).
const BASE: u64 = 48 << 20;
/// Maximum TLS plaintext record length (RFC 8446 §5.1).
const MAX_TLS_RECORD: usize = 16_384;
/// Declared ClientHello handshake payload length in run (a).
const MAX_CLIENT_HELLO: usize = 65_535;
/// Trailing bytes withheld from the ClientHello in run (a).
const WITHHELD_TAIL: usize = 1024;
/// Hostname served by the HTTPS listener.
const LISTENER_HOST: &str = "app.example";

#[derive(Debug, Clone, Copy)]
enum HeldTls {
    /// (a) ClientHello declaring 65 535 bytes, sent in TLS records up to its last 1 KiB.
    ClientHelloMax,
    /// (b) Full TLS 1.3 handshake, then a 63 KiB HTTP/1 head without `\r\n\r\n`.
    Head,
    /// (c) Full TLS 1.3 handshake, then pipelined HTTP/1 requests until both queues stall.
    Pipelined,
    /// (d) Full TLS 1.3 handshake with ALPN `h2`, 64 KiB of unread data, then HTTP/2 requests
    /// until both queues stall (#816).
    H2,
}

#[derive(Debug, Clone, Copy)]
struct CgroupMem {
    current: u64,
    peak: u64,
    sock: u64,
    anon: u64,
}

/// Cgroup v2 memory usage of `pid` from `/proc/<pid>/cgroup`.
fn cgroup_mem(pid: u32) -> CgroupMem {
    let cg = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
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
        fs::read_to_string(dir.join(name))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    let current = read_u64("memory.current").expect("cgroup memory.current");
    let peak = read_u64("memory.peak").unwrap_or(0).max(current);
    let stat = fs::read_to_string(dir.join("memory.stat")).expect("cgroup memory.stat");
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

/// `VmRSS` and `VmHWM` of `pid`, in bytes.
fn rss(pid: u32) -> (u64, u64) {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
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

fn user_manager_env() -> Vec<(&'static str, String)> {
    ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (k, v)))
        .collect()
}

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

struct CertMaterial {
    ca_der: CertificateDer<'static>,
    leaf_pem: String,
    key_pem: String,
}

fn make_ecdsa_p256_bundle(host: &str) -> CertMaterial {
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "gw124-ca");
    let ca_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let ca_cert = ca_params.self_signed(&ca_kp).unwrap();
    let issuer = Issuer::from_params(&ca_params, &ca_kp);

    let leaf_params = CertificateParams::new(vec![host.to_string()]).unwrap();
    let leaf_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_kp, &issuer).unwrap();

    CertMaterial {
        ca_der: ca_cert.der().clone(),
        leaf_pem: leaf_cert.pem(),
        key_pem: leaf_kp.serialize_pem(),
    }
}

fn write_kubelet_cert(cert_root: &Path, dir_name: &str, crt_pem: &str, key_pem: &str) {
    let slot_dir = cert_root.join(dir_name);
    let ver_dir = slot_dir.join("..v1");
    fs::create_dir_all(&ver_dir).unwrap();
    fs::write(ver_dir.join("tls.crt"), crt_pem).unwrap();
    fs::write(ver_dir.join("tls.key"), key_pem).unwrap();
    symlink("..v1", slot_dir.join("..data")).unwrap();
    symlink("..data/tls.crt", slot_dir.join("tls.crt")).unwrap();
    symlink("..data/tls.key", slot_dir.join("tls.key")).unwrap();
}

fn client_tls_config(ca_der: CertificateDer<'static>, alpn: &[u8]) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(ca_der).unwrap();
    let mut cfg =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    cfg.alpn_protocols = vec![alpn.to_vec()];
    cfg.enable_sni = true;
    Arc::new(cfg)
}

/// Builds TLS handshake records carrying a ClientHello whose 24-bit handshake length is
/// `65_535`, omitting the final `1_024` bytes.
fn client_hello_65535_minus_1k() -> Vec<u8> {
    let sent_body = MAX_CLIENT_HELLO - WITHHELD_TAIL;
    let mut hs = Vec::with_capacity(4 + sent_body);
    hs.push(0x01); // HandshakeType::ClientHello
    hs.push(((MAX_CLIENT_HELLO >> 16) & 0xff) as u8);
    hs.push(((MAX_CLIENT_HELLO >> 8) & 0xff) as u8);
    hs.push((MAX_CLIENT_HELLO & 0xff) as u8);
    // Legacy version TLS 1.2 + 32-byte random + zero-padded extension space.
    hs.extend_from_slice(&[0x03, 0x03]);
    hs.resize(4 + sent_body, 0x00);

    let mut records = Vec::with_capacity(hs.len() + 25);
    for chunk in hs.chunks(MAX_TLS_RECORD) {
        records.push(0x16); // ContentType::Handshake
        records.extend_from_slice(&[0x03, 0x01]); // Legacy record version TLS 1.0
        records.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
        records.extend_from_slice(chunk);
    }
    records
}

fn new_client_conn(cfg: &Arc<ClientConfig>) -> ClientConnection {
    let name = ServerName::try_from(LISTENER_HOST.to_string()).unwrap();
    ClientConnection::new(cfg.clone(), name).unwrap()
}

fn complete_blocking_handshake(stream: &mut TcpStream, conn: &mut ClientConnection) {
    while conn.is_handshaking() {
        conn.complete_io(stream).expect("TLS handshake complete_io");
    }
    // Flush client Finished if still queued.
    while conn.wants_write() {
        conn.write_tls(stream).expect("TLS flush Finished");
    }
}

fn write_all_tls(stream: &mut TcpStream, conn: &mut ClientConnection, plain: &[u8]) {
    let mut off = 0;
    while off < plain.len() {
        let n = conn.writer().write(&plain[off..]).expect("TLS encrypt");
        off += n;
        while conn.wants_write() {
            conn.write_tls(stream).expect("TLS write_tls");
        }
    }
}

/// Connects to `port` with small socket buffers so the server send queue stalls once the client
/// stops reading responses.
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
    sock.into()
}

struct TlsPump {
    stream: TcpStream,
    conn: ClientConnection,
}

impl TlsPump {
    fn handshake(port: u16, cfg: &Arc<ClientConfig>) -> Self {
        let mut stream = connect_stalled(port);
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut conn = new_client_conn(cfg);
        complete_blocking_handshake(&mut stream, &mut conn);
        stream.set_nonblocking(true).expect("set_nonblocking");
        Self { stream, conn }
    }

    /// Writes pipelined HTTP/1 requests until the non-blocking socket blocks (`WouldBlock`).
    fn pump(&mut self, batch: &[u8]) -> (bool, bool) {
        let mut wrote_any = false;
        let mut closed = false;
        for _ in 0..4 {
            while self.conn.wants_write() {
                match self.conn.write_tls(&mut self.stream) {
                    Ok(0) => return (wrote_any, true),
                    Ok(_) => wrote_any = true,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return (wrote_any, false),
                    Err(_) => return (wrote_any, true),
                }
            }
            if let Ok(n) = self.conn.writer().write(batch) {
                if n == 0 {
                    break;
                }
                while self.conn.wants_write() {
                    match self.conn.write_tls(&mut self.stream) {
                        Ok(0) => {
                            closed = true;
                            break;
                        }
                        Ok(_) => wrote_any = true,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            return (wrote_any, false);
                        }
                        Err(_) => {
                            closed = true;
                            break;
                        }
                    }
                }
            }
            if closed {
                break;
            }
        }
        (wrote_any, closed)
    }
}

fn open_stalled_tls(port: u16, cfg: &Arc<ClientConfig>) -> Vec<TlsPump> {
    let mut pumps: Vec<TlsPump> = (0..CAP).map(|_| TlsPump::handshake(port, cfg)).collect();
    let batch = b"GET / HTTP/1.1\r\nHost: app.example\r\n\r\n".repeat(64);
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        let mut wrote_any = false;
        let mut peer_closed = false;
        for pump in &mut pumps {
            let (wrote, closed) = pump.pump(&batch);
            wrote_any |= wrote;
            if closed {
                peer_closed = true;
                break;
            }
        }
        if peer_closed {
            return pumps;
        }
        if !wrote_any {
            std::thread::sleep(Duration::from_millis(50));
            if server_is_stalled(port, CAP) {
                break;
            }
        }
    }
    server_stalled(port, CAP, Duration::from_secs(10));
    pumps
}

/// As [`open_stalled_tls`], on HTTP/2: a batch goes only once the server has read the one before,
/// so the streams stay under its limits.
fn open_stalled_h2(port: u16, cfg: &Arc<ClientConfig>) -> Vec<TlsPump> {
    let mut pumps: Vec<(TlsPump, u32)> = (0..CAP)
        .map(|_| {
            let mut pump = TlsPump::handshake(port, cfg);
            pump.stream.set_nonblocking(false).unwrap();
            write_all_tls(
                &mut pump.stream,
                &mut pump.conn,
                &h2_frames::unread_stream(),
            );
            pump.stream.set_nonblocking(true).unwrap();
            (pump, 3)
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline && !server_is_stalled(port, CAP) {
        let queues = server_queues_by_peer(port);
        for (pump, next) in &mut pumps {
            let peer = pump.stream.local_addr().unwrap().port();
            if queues.get(&peer).is_some_and(|&(_, rx)| rx > 0) {
                continue;
            }
            if !pump.conn.wants_write() {
                let batch = h2_frames::requests(6, next);
                pump.conn.writer().write_all(&batch).unwrap();
            }
            while pump.conn.wants_write() {
                match pump.conn.write_tls(&mut pump.stream) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => panic!("the gateway closed an HTTP/2 connection"),
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    server_stalled(port, CAP, Duration::from_secs(10));
    pumps.into_iter().map(|(pump, _)| pump).collect()
}

/// Starts the release `mimic-sidecar` gateway configured like the generated pod with one HTTPS
/// listener serving the ECDSA P-256 certificate `web-tls`.
fn pod_tls_gateway(
    port: u16,
    cert_dir: &Path,
    api_addr: std::net::SocketAddr,
    api_ca: &str,
    auth_file: &Path,
) -> (Process, bool) {
    let port_str = port.to_string();
    let controller_url = format!("https://{api_addr}");
    let cert_dir_str = cert_dir.to_str().unwrap().to_string();
    let auth_str = auth_file.to_str().unwrap().to_string();
    let manager = user_manager_env();

    let mut env: Vec<(&str, &str)> = vec![
        ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
        ("MIMIC_ROLE", "gateway"),
        ("MIMIC_GATEWAY_PORTS", port_str.as_str()),
        ("MIMIC_GATEWAY_HTTPS_PORTS", port_str.as_str()),
        ("MIMIC_GATEWAY_CERT_DIR", cert_dir_str.as_str()),
        ("MIMIC_GATEWAY_CERT_POLL", "1s"),
        ("MIMIC_MAX_CONNECTIONS", "512"),
        ("MIMIC_GATEWAY_HEADER_TIMEOUT", "60s"),
        ("MIMIC_GATEWAY_IDLE_TIMEOUT", "60s"),
        ("MIMIC_GATEWAY_STREAM_IDLE_TIMEOUT", "60s"),
        ("MIMIC_CONTROLLER_URL", controller_url.as_str()),
        ("MIMIC_CONTROLLER_CA", api_ca),
        ("MIMIC_TLS_TOKEN_FILE", auth_str.as_str()),
        ("MIMIC_GATEWAY_NAME", "tls-budget-gw"),
    ];
    let (mut process, scoped) = match scope_args() {
        Some(scope) => {
            env.extend(manager.iter().map(|(k, v)| (*k, v.as_str())));
            let mut args: Vec<&str> = scope.iter().map(String::as_str).collect();
            args.push(BIN);
            (Process::spawn_args("systemd-run", &args, &env), true)
        }
        None => (Process::spawn(BIN, &env), false),
    };
    let admin = process.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(10));
    process.wait_log(Duration::from_secs(10), |v| {
        v["message"] == "gateway certificate loaded"
    });
    (process, scoped)
}

fn run_shape(
    held: HeldTls,
    cert_dir: &Path,
    ca_der: &CertificateDer<'static>,
    api_addr: std::net::SocketAddr,
    api_ca: &str,
    auth_file: &Path,
    port: u16,
) -> (u64, u64) {
    let (gateway, scoped) = pod_tls_gateway(port, cert_dir, api_addr, api_ca, auth_file);
    std::thread::sleep(Duration::from_millis(300));
    let (base, _) = rss(gateway.pid());
    let base_cg = scoped.then(|| cgroup_mem(gateway.pid()));
    let alpn: &[u8] = match held {
        HeldTls::H2 => b"h2",
        _ => b"http/1.1",
    };
    let tls_cfg = client_tls_config(ca_der.clone(), alpn);

    let (streams, _pumps): (Vec<TcpStream>, Vec<TlsPump>) = match held {
        HeldTls::ClientHelloMax => {
            let bytes = client_hello_65535_minus_1k();
            let mut open = Vec::with_capacity(CAP);
            for _ in 0..CAP {
                let mut c = connect(port);
                c.write_all(&bytes).expect("ClientHello bytes sent");
                open.push(c);
            }
            server_holds(port, &client_ports(&open), Duration::from_secs(30));
            (open, Vec::new())
        }
        HeldTls::Head => {
            let mut head =
                format!("GET / HTTP/1.1\r\nHost: {LISTENER_HOST}\r\nx-big: ").into_bytes();
            head.resize(63 * 1024, b'a');
            let mut open = Vec::with_capacity(CAP);
            for _ in 0..CAP {
                let mut c = connect(port);
                let mut conn = new_client_conn(&tls_cfg);
                complete_blocking_handshake(&mut c, &mut conn);
                write_all_tls(&mut c, &mut conn, &head);
                open.push(c);
            }
            server_holds(port, &client_ports(&open), Duration::from_secs(30));
            (open, Vec::new())
        }
        HeldTls::Pipelined => {
            let pumps = open_stalled_tls(port, &tls_cfg);
            (Vec::new(), pumps)
        }
        HeldTls::H2 => (Vec::new(), open_stalled_h2(port, &tls_cfg)),
    };

    std::thread::sleep(Duration::from_millis(300));
    let peer_ports: Vec<u16> = if !streams.is_empty() {
        client_ports(&streams)
    } else {
        _pumps
            .iter()
            .map(|p| p.stream.local_addr().unwrap().port())
            .collect()
    };
    assert_eq!(
        server_connections(port, &peer_ports),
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
        "{held:?}: 513th connection was not closed at accept"
    );

    let (budget_peak, per) = if let (Some(base_cg), Some(now_cg)) = (base_cg, now_cg) {
        let per = now_cg.current.saturating_sub(base_cg.current) / CAP as u64;
        println!(
            "gw_124 budget {held:?} (scoped: true): base RSS {} KiB, RSS {} KiB, peak RSS {} KiB, \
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
            now_cg.current < TARGET_LIMIT && now_cg.peak < TARGET_LIMIT,
            "{held:?}: cgroup memory now={} KiB peak={} KiB >= 192 MiB",
            now_cg.current >> 10,
            now_cg.peak >> 10
        );
        (now_cg.peak, per)
    } else {
        let with_queues = now + sum_tx + sum_rx;
        let peak_with_queues = peak + sum_tx + sum_rx;
        let per = with_queues.saturating_sub(base) / CAP as u64;
        println!(
            "gw_124 budget {held:?} (scoped: false): base RSS {} KiB, RSS {} KiB, peak RSS {} KiB, \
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
        budget_peak < TARGET_LIMIT,
        "{held:?}: peak memory {} KiB >= 192 MiB",
        budget_peak >> 10
    );

    drop(streams);
    drop(_pumps);
    drop(gateway);
    (base, per)
}

#[test]
fn gw_124_tls_connections_fit_the_memory_budget() {
    let _logs = capture_logs();
    let dir = tempfile::tempdir().unwrap();
    let cert_dir = dir.path().join("certs");
    let cert = make_ecdsa_p256_bundle(LISTENER_HOST);
    write_kubelet_cert(&cert_dir, "web-tls", &cert.leaf_pem, &cert.key_pem);
    let auth_file = dir.path().join("auth-cred");
    fs::write(&auth_file, "gw124-test-cred").unwrap();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    for held in [
        HeldTls::ClientHelloMax,
        HeldTls::Head,
        HeldTls::Pipelined,
        HeldTls::H2,
    ] {
        let port = free_port();
        let (api_addr, api_ca, _api_tx) = rt.block_on(async {
            let listeners = BTreeMap::from([(
                port,
                vec![ListenerView {
                    certificates: Some(vec!["web-tls".into()]),
                    hostname: LISTENER_HOST.into(),
                    name: "https".into(),
                    routes: vec![],
                }],
            )]);
            let view = GatewayView::from_json(
                &json!({
                    "format": FORMAT,
                    "gateway": "default/tls-budget-gw",
                    "generations": {},
                    "listeners": listeners,
                    "services": {},
                })
                .to_string(),
            )
            .unwrap();
            let (api, tx) = mesh_api_live(
                (view.to_json(), "\"1-gw124\"".into()),
                Duration::from_secs(30),
            )
            .await;
            (api.addr, api.ca_pem, tx)
        });

        let (base, per) = run_shape(
            held,
            &cert_dir,
            &cert.ca_der,
            api_addr,
            &api_ca,
            &auth_file,
            port,
        );
        assert!(
            base <= BASE,
            "{held:?}: base RSS {} KiB > 48 MiB",
            base >> 10
        );
        assert!(
            per <= PER_CONNECTION,
            "{held:?}: {per} B per held connection > 384 KiB"
        );
    }
    drop(rt);
}
