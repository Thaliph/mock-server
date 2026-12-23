//! GW-111, GW-112 (level I): certificate rotation, files that do not load and secrecy, on the
//! binary as a child process with a fake controller and the kubelet file layout (spec §12.51).

mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::capture_logs;
use common::gateway_rig::{
    BIN, connect, free_port, get, non_special_local_ip, ports_value, read_head,
};
use mesh_api::{MeshApi, mesh_api_live};
use mimic_core::mesh::policy::defaults;
use mimic_runtime::testing::{Process, http_get, wait_status};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::{Value, json};
use tokio::sync::watch::Sender;

const LOADED: &str = "gateway certificate loaded";
const NOT_LOADED: &str = "gateway certificate not loaded";
/// The poll period is 1 s; the criterion allows 3 s for a rotation.
const WITHIN: Duration = Duration::from_secs(3);

/// The test CA; every leaf of this file is for `*.example.com`.
struct Ca {
    der: CertificateDer<'static>,
    params: CertificateParams,
    key: KeyPair,
}

#[derive(Clone)]
struct Pair {
    crt: String,
    prv: String,
    der: CertificateDer<'static>,
}

impl Ca {
    fn new() -> Ca {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let der = params.self_signed(&key).unwrap().der().clone();
        Ca { der, params, key }
    }

    fn pair(&self) -> Pair {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = CertificateParams::new(vec!["*.example.com".to_string()])
            .unwrap()
            .signed_by(&key, &Issuer::from_params(&self.params, &self.key))
            .unwrap();
        Pair {
            crt: cert.pem(),
            prv: key.serialize_pem(),
            der: cert.der().clone(),
        }
    }

    /// No resumption: each handshake shows the certificate that the server holds now.
    fn client(&self) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots.add(self.der.clone()).unwrap();
        let mut config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        config.resumption = rustls::client::Resumption::disabled();
        Arc::new(config)
    }
}

/// One update of the Secret `name` as the kubelet does it: a new version directory, `..data`
/// replaced in one step, then the old version directory deleted.
fn publish(root: &Path, name: &str, crt: &str, prv: Option<&str>) {
    static VERSION: AtomicUsize = AtomicUsize::new(0);
    let slot = root.join(name);
    let version = format!("..v{}", VERSION.fetch_add(1, Ordering::Relaxed));
    let dir = slot.join(&version);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("tls.crt"), crt).unwrap();
    if let Some(prv) = prv {
        fs::write(dir.join("tls.key"), prv).unwrap();
    }
    let old = fs::read_link(slot.join("..data")).ok();
    symlink(&version, slot.join("..data_tmp")).unwrap();
    fs::rename(slot.join("..data_tmp"), slot.join("..data")).unwrap();
    for (file, present) in [("tls.crt", true), ("tls.key", prv.is_some())] {
        let link = slot.join(file);
        let _ = fs::remove_file(&link);
        if present {
            symlink(format!("..data/{file}"), &link).unwrap();
        }
    }
    if let Some(old) = old {
        fs::remove_dir_all(slot.join(old)).unwrap();
    }
}

/// A backend that answers `200` to each request of a kept connection. The view refuses a
/// loopback endpoint, so it listens on an address of this host.
fn backend() -> SocketAddr {
    let ip = non_special_local_ip().expect("GW-111 and GW-112 need a non-loopback address");
    let listener = TcpListener::bind((ip, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            thread::spawn(move || {
                let mut stream = stream;
                let mut seen = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n @ 1..) = stream.read(&mut chunk) {
                    seen.extend_from_slice(&chunk[..n]);
                    while let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                        seen.drain(..end + 4);
                        if stream
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            });
        }
    });
    addr
}

/// A view with an `HTTP` listener on `http` and, on `https`, one listener `<name>.example.com`
/// for each `(name, Secret)`.
fn view(http: u16, https: u16, app: SocketAddr, secrets: &[(&str, &str)]) -> String {
    let routes = |host: &str| {
        json!([{
            "hostnames": [host],
            "name": "shop/app",
            "rules": [{
                "backends": [{"port": 80, "service": "shop/app", "weight": 1}],
                "matches": [{"path": {"type": "PathPrefix", "value": "/"}}],
            }],
        }])
    };
    let tls: Vec<Value> = secrets
        .iter()
        .map(|(name, secret)| {
            let host = format!("{name}.example.com");
            json!({
                "certificates": [secret],
                "hostname": host,
                "name": name,
                "routes": routes(&host),
            })
        })
        .collect();
    json!({
        "format": 1,
        "gateway": "shop/web",
        "generations": {},
        "listeners": {
            http.to_string(): [{"hostname": "*", "name": "http", "routes": routes("*")}],
            https.to_string(): tls,
        },
        "services": {"shop/app": {
            "endpoints": {"80": [{"ip": app.ip(), "port": app.port(), "ready": true}]},
            "generations": {},
            "ips": [],
            "policy": defaults(),
            "ports": {"80": {"name": "http", "targetPort": 80}},
        }},
    })
    .to_string()
}

/// The gateway binary with `MIMIC_GATEWAY_CERT_POLL=1s`, ready.
struct Gateway {
    process: Process,
    admin: SocketAddr,
    http: u16,
    https: u16,
    app: SocketAddr,
    views: Sender<(String, String)>,
    _api: MeshApi,
    _rt: tokio::runtime::Runtime,
}

impl Gateway {
    fn start(dir: &Path, secrets: &[(&str, &str)]) -> Gateway {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (http, https, app) = (free_port(), free_port(), backend());
        let initial = (view(http, https, app, secrets), "\"1\"".to_string());
        let (api, views) = rt.block_on(mesh_api_live(initial, Duration::from_secs(30)));
        let auth_file = dir.join("auth-cred");
        fs::write(&auth_file, "gw-test-cred").unwrap();
        let ports = ports_value(&[http, https]);
        let https_value = https.to_string();
        let url = format!("https://{}", api.addr);
        let mut process = Process::spawn(
            BIN,
            &[
                ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
                ("MIMIC_ROLE", "gateway"),
                ("MIMIC_GATEWAY_PORTS", &ports),
                ("MIMIC_GATEWAY_HTTPS_PORTS", &https_value),
                ("MIMIC_GATEWAY_CERT_DIR", dir.to_str().unwrap()),
                ("MIMIC_GATEWAY_CERT_POLL", "1s"),
                ("MIMIC_CONTROLLER_URL", &url),
                ("MIMIC_CONTROLLER_CA", &api.ca_pem),
                ("MIMIC_GATEWAY_NAME", "web"),
                ("MIMIC_TLS_TOKEN_FILE", auth_file.to_str().unwrap()),
            ],
        );
        let admin = process.admin_addr();
        wait_status(admin, "/readyz", 200, Duration::from_secs(10));
        Gateway {
            process,
            admin,
            http,
            https,
            app,
            views,
            _api: api,
            _rt: rt,
        }
    }

    fn metrics(&self) -> String {
        http_get(self.admin, "/metrics").1
    }

    fn metric(&self, name: &str, label: &str) -> u64 {
        let text = self.metrics();
        text.lines()
            .find(|l| l.starts_with(name) && l.contains(label))
            .and_then(|l| l.rsplit(' ').next()?.parse().ok())
            .unwrap_or_else(|| panic!("no sample {name} {label}"))
    }

    /// `mimic_gateway_certificates` as `(loaded, stale, missing, invalid)`.
    fn states(&self) -> (u64, u64, u64, u64) {
        let state = |s: &str| self.metric("mimic_gateway_certificates{", &format!("state=\"{s}\""));
        (
            state("loaded"),
            state("stale"),
            state("missing"),
            state("invalid"),
        )
    }

    fn wait_states(&self, want: (u64, u64, u64, u64)) {
        wait_for("the certificate gauge", || self.states() == want);
    }

    /// The log lines with `message`.
    fn lines_of(&mut self, message: &str) -> Vec<Value> {
        let mut logs = self.process.logs();
        logs.retain(|v| v["message"] == message);
        logs
    }

    fn wait_lines(&mut self, message: &str, count: usize) -> Vec<Value> {
        let deadline = Instant::now() + WITHIN;
        loop {
            let lines = self.lines_of(message);
            if lines.len() >= count {
                return lines;
            }
            assert!(Instant::now() < deadline, "no {count} lines {message:?}");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + WITHIN;
    while !cond() {
        assert!(Instant::now() < deadline, "never within 3 s: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

type Tls = StreamOwned<ClientConnection, std::net::TcpStream>;

fn handshake(port: u16, client: &Arc<ClientConfig>, sni: &str) -> io::Result<Tls> {
    let name = ServerName::try_from(sni.to_string()).unwrap();
    let conn = ClientConnection::new(client.clone(), name).unwrap();
    let mut tls = StreamOwned::new(conn, connect(port));
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock)?;
    }
    Ok(tls)
}

fn leaf(tls: &Tls) -> CertificateDer<'static> {
    tls.conn.peer_certificates().unwrap()[0].clone()
}

/// The leaf that a new handshake verifies.
fn served(port: u16, client: &Arc<ClientConfig>) -> CertificateDer<'static> {
    leaf(&handshake(port, client, "a.example.com").expect("handshake"))
}

/// One `GET /` on a kept connection; the status.
fn request(tls: &mut Tls) -> u16 {
    tls.write_all(b"GET / HTTP/1.1\r\nHost: a.example.com\r\n\r\n")
        .unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = tls.read(&mut chunk).expect("an answer");
        assert_ne!(n, 0, "closed before the answer");
        buf.extend_from_slice(&chunk[..n]);
    }
    std::str::from_utf8(&buf[9..12]).unwrap().parse().unwrap()
}

#[test]
fn gw_111_rotation_over_the_listener_keeps_connections_and_serves_the_last_good_pair() {
    let _logs = capture_logs();
    let ca = Ca::new();
    let client = ca.client();
    let (a1, a2, a3) = (ca.pair(), ca.pair(), ca.pair());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    publish(root, "a-tls", &a1.crt, Some(&a1.prv));
    let mut gw = Gateway::start(root, &[("a", "a-tls")]);
    let port = gw.https;
    gw.wait_states((1, 0, 0, 0));
    let pid = gw.process.pid();

    let mut open = handshake(port, &client, "a.example.com").unwrap();
    assert_eq!(request(&mut open), 200);
    assert!(leaf(&open) == a1.der, "the first pair");

    // Swap to A2.
    publish(root, "a-tls", &a2.crt, Some(&a2.prv));
    wait_for("A2 served", || served(port, &client) == a2.der);
    for _ in 0..10 {
        assert!(served(port, &client) == a2.der, "each new handshake");
    }
    assert_eq!(request(&mut open), 200, "the old connection stays usable");
    assert!(leaf(&open) == a1.der);
    let loaded = gw.wait_lines(LOADED, 2);
    assert_eq!(loaded.len(), 2, "one line for A1, one for A2");
    assert_eq!(loaded[1]["level"], "INFO");
    assert_eq!(loaded[1]["secret"], "a-tls");
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(!stat.contains(") Z "), "the process still runs");

    // A key that does not match: A2 stays, one WARN for the streak.
    publish(root, "a-tls", &a3.crt, Some(&a1.prv));
    let warns = gw.wait_lines(NOT_LOADED, 1);
    assert_eq!(warns[0]["level"], "WARN");
    assert_eq!(warns[0]["secret"], "a-tls");
    assert_eq!(warns[0]["reason"], "key_mismatch");
    gw.wait_states((0, 1, 0, 0));
    thread::sleep(Duration::from_millis(2_200));
    assert!(served(port, &client) == a2.der, "the last loaded pair");
    assert_eq!(gw.lines_of(NOT_LOADED).len(), 1);

    publish(root, "a-tls", &a3.crt, Some(&a3.prv));
    wait_for("A3 served", || served(port, &client) == a3.der);
    gw.wait_states((1, 0, 0, 0));

    // 50 swaps between two valid pairs, 10 ms apart, with handshakes and gauge reads in a loop.
    gw.wait_lines(LOADED, 3);
    // A poll has just read A3: the next one falls among the swaps.
    thread::sleep(Duration::from_millis(700));
    let stop = Arc::new(AtomicBool::new(false));
    let clients = {
        let (stop, client, a2, a3) = (stop.clone(), client.clone(), a2.der.clone(), a3.der.clone());
        thread::spawn(move || {
            let mut count = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let got = served(port, &client);
                assert!(got == a2 || got == a3, "one of the two pairs");
                count += 1;
            }
            count
        })
    };
    let healthy = |gw: &Gateway| {
        let (_, _, missing, invalid) = gw.states();
        assert_eq!((missing, invalid), (0, 0));
    };
    for i in 0..50 {
        // Ends on A2, not the pair loaded before: at least one rotation lands under the loop.
        let pair = if i % 2 == 0 { &a3 } else { &a2 };
        publish(root, "a-tls", &pair.crt, Some(&pair.prv));
        healthy(&gw);
        thread::sleep(Duration::from_millis(10));
    }
    // The handshake loop still runs when the last swap is loaded.
    wait_for("the last swap served", || {
        healthy(&gw);
        served(port, &client) == a2.der
    });
    stop.store(true, Ordering::Relaxed);
    assert!(clients.join().expect("each handshake verified") > 10);
    assert_eq!(gw.lines_of(NOT_LOADED).len(), 1, "no new WARN");
    publish(root, "a-tls", &a3.crt, Some(&a3.prv));
    wait_for("A3 served", || served(port, &client) == a3.der);
    gw.wait_states((1, 0, 0, 0));

    // The directory goes away: A3 stays, `stale`.
    fs::remove_dir_all(root.join("a-tls")).unwrap();
    gw.wait_states((0, 1, 0, 0));
    assert!(served(port, &client) == a3.der);

    // A name that the next view no longer holds leaves the gauge.
    publish(root, "b-tls", &a1.crt, Some(&a1.prv));
    let next = view(gw.http, port, gw.app, &[("a", "b-tls")]);
    gw.views.send((next, "\"2\"".to_string())).unwrap();
    gw.wait_states((1, 0, 0, 0));
    assert!(served(port, &client) == a1.der);
}

/// An Ed448 PKCS#8 key (RFC 8410): `ring` does not support it.
fn ed448_pem() -> String {
    use base64::Engine;
    let mut der = vec![
        0x30, 0x47, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x71, 0x04, 0x3b, 0x04,
        0x39,
    ];
    der.extend_from_slice(&[0x42; 57]);
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    format!("-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----\n")
}

#[test]
fn gw_112_bad_files_warn_once_fail_only_their_handshakes_and_leak_nothing() {
    let _logs = capture_logs();
    const CANARY: &str = "GW112CANARY7f3a9c";
    let ca = Ca::new();
    let client = ca.client();
    let pair = ca.pair();
    let note = |prv: &str| format!("{prv}# {CANARY}\n");
    // A block whose body is not base64.
    let damaged =
        |label: &str| format!("-----BEGIN {label}-----\n{CANARY}!!\n-----END {label}-----\n");
    let encrypted = damaged("ENCRYPTED PRIVATE KEY");
    let too_large = format!("{}{}", pair.crt, "#".repeat(65 * 1024 - pair.crt.len()));

    // (listener, `tls.crt`, `tls.key`, reason).
    let files: Vec<(&str, String, Option<String>, &str)> = vec![
        ("large", too_large, Some(note(&pair.prv)), "too_large"),
        (
            "nocert",
            "no certificate\n".to_string(),
            Some(damaged("PRIVATE KEY")),
            "invalid",
        ),
        (
            "twokeys",
            pair.crt.clone(),
            Some(note(&format!("{}{}", pair.prv, pair.prv))),
            "invalid",
        ),
        ("encrypted", pair.crt.clone(), Some(encrypted), "invalid"),
        (
            "unsupported",
            pair.crt.clone(),
            Some(note(&ed448_pem())),
            "unsupported_key",
        ),
        ("nokey", pair.crt.clone(), None, "missing"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (name, crt, prv, _) in &files {
        publish(root, &format!("{name}-tls"), crt, prv.as_deref());
    }
    fs::create_dir(root.join("empty-tls")).unwrap();
    let mut reasons: Vec<(&str, &str)> = files.iter().map(|f| (f.0, f.3)).collect();
    reasons.extend([("absent", "missing"), ("empty", "missing")]);
    let secrets: Vec<String> = reasons.iter().map(|(n, _)| format!("{n}-tls")).collect();
    let listeners: Vec<(&str, &str)> = reasons
        .iter()
        .zip(&secrets)
        .map(|((n, _), s)| (*n, s.as_str()))
        .collect();

    let mut gw = Gateway::start(root, &listeners);
    let port = gw.https;
    let warns = gw.wait_lines(NOT_LOADED, reasons.len());
    for ((name, reason), secret) in reasons.iter().zip(&secrets) {
        let of: Vec<_> = warns
            .iter()
            .filter(|w| w["secret"] == secret.as_str())
            .collect();
        assert_eq!(of.len(), 1, "one WARN for {name}");
        assert_eq!(of[0]["level"], "WARN", "{name}");
        assert_eq!(of[0]["reason"], *reason, "{name}");
    }
    gw.wait_states((0, 0, 3, 5));

    let refused = |gw: &Gateway, name: &str| {
        let count = || {
            gw.metric(
                "mimic_gateway_tls_handshakes_total{",
                "result=\"no_certificate\"",
            )
        };
        let before = count();
        let sni = format!("{name}.example.com");
        assert!(handshake(port, &client, &sni).is_err(), "{name}");
        wait_for("no_certificate", || count() == before + 1);
    };
    for (name, _) in &reasons {
        refused(&gw, name);
    }

    // `invalid` to `missing` in one streak: a second WARN. Other bytes, same reason: no line.
    publish(root, "twokeys-tls", &pair.crt, None);
    publish(
        root,
        "nocert-tls",
        "still none\n",
        Some(&damaged("PRIVATE KEY")),
    );
    let warns = gw.wait_lines(NOT_LOADED, reasons.len() + 1);
    let last = warns.last().unwrap();
    assert_eq!(last["secret"], "twokeys-tls");
    assert_eq!(last["reason"], "missing");
    gw.wait_states((0, 0, 4, 4));
    refused(&gw, "twokeys");
    thread::sleep(Duration::from_millis(2_200));
    assert_eq!(gw.lines_of(NOT_LOADED).len(), reasons.len() + 1);

    // The `HTTP` listener routes and the pod is ready.
    let mut plain = connect(gw.http);
    assert_eq!(get(&mut plain, "/").status, 200);
    plain
        .write_all(b"GET /2 HTTP/1.1\r\nHost: a\r\n\r\n")
        .unwrap();
    assert_eq!(read_head(&mut plain).unwrap().status, 200);
    assert_eq!(http_get(gw.admin, "/readyz").0, 200);

    // Secrecy: the canary, the base64 lines of each file, and nothing but the two fields.
    let mut needles = vec![CANARY.to_string()];
    let texts = files
        .iter()
        .flat_map(|f| [Some(f.1.as_str()), f.2.as_deref()])
        .flatten();
    for text in texts {
        needles.extend(
            text.lines()
                .filter(|l| l.len() >= 16 && !l.starts_with(['-', '#']))
                .map(str::to_string),
        );
    }
    let metrics = gw.metrics();
    let output = gw.process.lines().join("\n");
    let leaked = needles
        .iter()
        .any(|n| output.contains(n.as_str()) || metrics.contains(n.as_str()));
    assert!(!leaked, "a log line or a metric holds a part of a file");
    // A parse error text would be one more field, or one more line of the certificate store.
    for warn in gw.lines_of(NOT_LOADED) {
        let mut keys: Vec<&str> = warn
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "level",
                "message",
                "reason",
                "secret",
                "target",
                "timestamp"
            ]
        );
    }
    let from_certs = gw
        .process
        .logs()
        .iter()
        .filter(|v| v["target"] == "mimic_sidecar::gateway::certs")
        .count();
    assert_eq!(from_certs, reasons.len() + 1);
}
