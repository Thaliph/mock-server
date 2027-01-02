//! FND-01, FND-04, FND-05, FND-06, FND-07, HA-02 on the real `mimic-controller` binary.
//!
//! Valkey is replaced by a minimal RESP server that answers `PING` with `PONG` and anything
//! else with `OK`, and records the commands it receives.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use mimic_runtime::testing::{Process, http_get, run, wait_status};

const BIN: &str = env!("CARGO_BIN_EXE_mimic-controller");
const ADMIN: (&str, &str) = ("MIMIC_ADMIN_ADDR", "127.0.0.1:0");
/// The read API listens on a free loopback port, not on 8080 (several controllers run at once).
const UI: (&str, &str) = ("MIMIC_UI_ADDR", "127.0.0.1:0");
/// Required by the webhook (spec §10.2); the listener takes any free port.
const WEBHOOK: [(&str, &str); 10] = [
    ("MIMIC_SIDECAR_API_ADDR", "127.0.0.1:0"),
    ("MIMIC_WEBHOOK_ADDR", "127.0.0.1:0"),
    ("MIMIC_NAMESPACE", "mimic-system"),
    ("MIMIC_WEBHOOK_SERVICE", "mimic"),
    ("MIMIC_WEBHOOK_SECRET", "mimic-webhook-tls"),
    ("MIMIC_WEBHOOK_CONFIGURATION", "mimic-injector"),
    ("MIMIC_TLS_CA_SECRET", "mimic-tls-ca"),
    ("MIMIC_MESH_CA_SECRET", "mimic-mesh-ca"),
    ("MIMIC_INJECT_SIDECAR_IMAGE", "mimic-sidecar:test"),
    ("MIMIC_INJECT_INIT_IMAGE", "mimic-init:test"),
];

/// The admin address, the webhook settings and `extra`.
fn env<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    [&[ADMIN, UI][..], &WEBHOOK, extra].concat()
}

struct FakeValkey {
    addr: SocketAddr,
    commands: Arc<Mutex<Vec<Vec<String>>>>,
    stop: Arc<AtomicBool>,
    clients: Arc<Mutex<Vec<TcpStream>>>,
}

impl FakeValkey {
    fn start(addr: SocketAddr) -> FakeValkey {
        let listener = TcpListener::bind(addr).unwrap();
        listener.set_nonblocking(true).unwrap();
        let fake = FakeValkey {
            addr: listener.local_addr().unwrap(),
            commands: Arc::default(),
            stop: Arc::default(),
            clients: Arc::default(),
        };
        let (commands, stop, clients) = (
            fake.commands.clone(),
            fake.stop.clone(),
            fake.clients.clone(),
        );
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        clients.lock().unwrap().push(stream.try_clone().unwrap());
                        let commands = commands.clone();
                        thread::spawn(move || serve(stream, commands));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        fake
    }

    fn stop(self) -> SocketAddr {
        self.stop.store(true, Ordering::SeqCst);
        for client in self.clients.lock().unwrap().iter() {
            let _ = client.shutdown(Shutdown::Both);
        }
        // Let the accept loop notice the flag and drop the listener.
        thread::sleep(Duration::from_millis(100));
        self.addr
    }
}

fn serve(stream: TcpStream, commands: Arc<Mutex<Vec<Vec<String>>>>) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    while let Some(command) = read_command(&mut reader) {
        let reply: &[u8] = if command
            .first()
            .is_some_and(|c| c.eq_ignore_ascii_case("PING"))
        {
            b"+PONG\r\n"
        } else {
            b"+OK\r\n"
        };
        commands.lock().unwrap().push(command);
        if writer.write_all(reply).is_err() {
            return;
        }
    }
}

fn read_command(reader: &mut BufReader<TcpStream>) -> Option<Vec<String>> {
    let mut line = String::new();
    reader.read_line(&mut line).ok().filter(|n| *n > 0)?;
    let count: usize = line.trim().strip_prefix('*')?.parse().ok()?;
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        reader.read_line(&mut line).ok()?;
        let len: usize = line.trim().strip_prefix('$')?.parse().ok()?;
        let mut buf = vec![0; len + 2];
        reader.read_exact(&mut buf).ok()?;
        buf.truncate(len);
        args.push(String::from_utf8_lossy(&buf).into_owned());
    }
    Some(args)
}

fn free_addr() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

#[test]
fn fnd_01_missing_valkey_url_exits_2() {
    let (status, _, stderr) = run(BIN, &[], &env(&[]));
    assert_eq!(status.code(), Some(2));
    assert!(stderr.contains("MIMIC_VALKEY_URL"), "{stderr}");
}

#[test]
fn fnd_01_invalid_valkey_url_exits_2() {
    let (status, _, stderr) = run(BIN, &[], &env(&[("MIMIC_VALKEY_URL", "http://nope")]));
    assert_eq!(status.code(), Some(2));
    assert!(
        stderr.contains("MIMIC_VALKEY_URL") && stderr.contains("http://nope"),
        "{stderr}"
    );
}

#[test]
fn fnd_01_credentials_in_the_url_are_refused() {
    let (status, _, stderr) = run(
        BIN,
        &[],
        &env(&[("MIMIC_VALKEY_URL", "redis://:hunter2@127.0.0.1:6379")]),
    );
    assert_eq!(status.code(), Some(2));
    assert!(stderr.contains("MIMIC_VALKEY_PASSWORD"), "{stderr}");
    assert!(!stderr.contains("hunter2"), "{stderr}");
}

#[test]
fn ha_11_the_valkey_variables_are_checked_before_the_controller_listens() {
    const CANARY: &str = "canary-valkey-pw-4c1e";
    let nine = (1..=9)
        .map(|i| format!("s{i}:26379"))
        .collect::<Vec<_>>()
        .join(",");
    let long = "m".repeat(65);
    let url = ("MIMIC_VALKEY_URL", "redis://127.0.0.1:1");
    fn sentinels(value: &str) -> (&'static str, &str) {
        ("MIMIC_VALKEY_SENTINELS", value)
    }
    fn master(value: &str) -> (&'static str, &str) {
        ("MIMIC_VALKEY_SENTINEL_MASTER", value)
    }
    let one = sentinels("s1:26379");
    let cases: Vec<(&str, Vec<(&str, &str)>)> = vec![
        ("MIMIC_VALKEY_SENTINELS", vec![url, one]),
        ("MIMIC_VALKEY_URL", vec![]),
        ("MIMIC_VALKEY_SENTINELS", vec![sentinels(",")]),
        ("MIMIC_VALKEY_SENTINELS", vec![sentinels(&nine)]),
        ("MIMIC_VALKEY_SENTINELS", vec![sentinels("s1")]),
        ("MIMIC_VALKEY_SENTINELS", vec![sentinels("s1:0")]),
        ("MIMIC_VALKEY_SENTINELS", vec![sentinels("s1:65536")]),
        ("MIMIC_VALKEY_SENTINELS", vec![sentinels("s1:26379,s2:x")]),
        (
            "MIMIC_VALKEY_SENTINELS",
            vec![sentinels("user:pw@s1:26379")],
        ),
        ("MIMIC_VALKEY_SENTINEL_MASTER", vec![one, master(&long)]),
        ("MIMIC_VALKEY_SENTINEL_MASTER", vec![one, master("a b")]),
        ("MIMIC_VALKEY_SENTINEL_MASTER", vec![one, master("a/b")]),
    ];
    for (i, (var, extra)) in cases.into_iter().enumerate() {
        let mut vars = extra;
        vars.push(("MIMIC_VALKEY_PASSWORD", CANARY));
        let (status, _, stderr) = run(BIN, &[], &env(&vars));
        assert_eq!(status.code(), Some(2), "case {i}");
        assert!(stderr.contains(var), "case {i}: the message names {var}");
        assert!(
            !stderr.contains(CANARY),
            "case {i}: the password is in the message"
        );
        assert!(
            !stderr.contains("pw@"),
            "case {i}: credentials are in the message"
        );
    }
    // The accepted settings: 8 entries, a master name of 64 characters.
    let eight = (1..=8)
        .map(|i| format!("s{i}.mimic-valkey:26379"))
        .collect::<Vec<_>>()
        .join(",");
    let sixty_four = "m".repeat(64);
    let kube = FakeKube::start("ha11");
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            sentinels(&eight),
            master(&sixty_four),
            ("KUBECONFIG", &kube.kubeconfig),
        ]),
    );
    controller.admin_addr();
    // An empty master name is the default, as for every variable.
    let mut defaulted = Process::spawn(
        BIN,
        &env(&[
            sentinels("s1.mimic-valkey:26379"),
            master(""),
            ("KUBECONFIG", &kube.kubeconfig),
        ]),
    );
    defaulted.admin_addr();
}

#[test]
fn fnd_06_valkey_down_does_not_exit_nor_unready_and_each_transition_is_logged_once() {
    let kube = FakeKube::start("fnd06a");
    let valkey_addr = free_addr();
    let url = format!("redis://{valkey_addr}");
    let mut controller = Process::spawn(
        BIN,
        &env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]),
    );
    let addr = controller.admin_addr();

    // Valkey down at start: alive, ready, and still running.
    assert_eq!(http_get(addr, "/healthz").0, 200);
    wait_status(addr, "/readyz", 200, Duration::from_secs(15));
    controller.wait_log(Duration::from_secs(5), |v| {
        v["level"] == "WARN" && v["message"] == "valkey unreachable"
    });

    let valkey = FakeValkey::start(valkey_addr);
    controller.wait_log(Duration::from_secs(10), |v| {
        v["level"] == "INFO" && v["message"] == "valkey reachable"
    });
    assert_eq!(http_get(addr, "/readyz").0, 200);

    let valkey_addr = valkey.stop();
    wait_gauge(addr, "mimic_valkey_up", 0, Duration::from_secs(10));
    assert_eq!(http_get(addr, "/healthz").0, 200);
    assert_eq!(http_get(addr, "/readyz").0, 200);

    let _valkey = FakeValkey::start(valkey_addr);
    wait_gauge(addr, "mimic_valkey_up", 1, Duration::from_secs(10));

    // One line for each transition: down, up, down, up.
    let count = |controller: &mut Process, message: &str| {
        controller
            .logs()
            .iter()
            .filter(|v| v["message"] == message)
            .count()
    };
    assert_eq!(count(&mut controller, "valkey unreachable"), 2);
    assert_eq!(count(&mut controller, "valkey reachable"), 2);
}

/// The value of the gauge `name` in the `/metrics` of `addr`, `None` when it is not exposed.
fn gauge(addr: SocketAddr, name: &str) -> Option<i64> {
    let (_, metrics) = http_get(addr, "/metrics");
    metrics
        .lines()
        .find(|l| l.split_whitespace().next() == Some(name))
        .and_then(|l| l.split_whitespace().last())
        .and_then(|v| v.parse().ok())
}

fn wait_gauge(addr: SocketAddr, name: &str, want: i64, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while gauge(addr, name) != Some(want) {
        assert!(
            std::time::Instant::now() < deadline,
            "{name} is not {want} within {timeout:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

type Tls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

/// A TLS client for the serving certificate of the controller (SAN `mimic.mimic-system.svc`).
/// `ca_pem` is the CA that signed it. The handshake runs with the first write or read.
fn tls_client(addr: SocketAddr, ca_pem: &[u8]) -> Tls {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};

    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(ca_pem) {
        roots.add(cert.unwrap()).unwrap();
    }
    let provider = Arc::new(mimic_mesh_tls::ring_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from("mimic.mimic-system.svc").unwrap();
    let connection = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    rustls::StreamOwned::new(connection, tcp)
}

/// The `AdmissionReview` of a pod of an enabled namespace.
fn review_body() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "apiVersion": "admission.k8s.io/v1", "kind": "AdmissionReview",
        "request": {"uid": "ha-02", "namespace": "shop", "operation": "CREATE", "object": {
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"generateName": "shop-5d9c-", "labels": {"pod-template-hash": "5d9c"},
                "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet",
                    "name": "shop-5d9c", "uid": "u", "controller": true}]},
            "spec": {"containers": [{"name": "app", "image": "app:1"}]}}},
    }))
    .unwrap()
}

/// One `AdmissionReview` for a pod of an enabled namespace, over HTTPS, as the API server sends
/// it. `ca_pem` is the CA that signed the serving certificate. Returns the parsed answer.
fn admit_over_https(addr: SocketAddr, ca_pem: &[u8]) -> serde_json::Value {
    let mut tls = tls_client(addr, ca_pem);
    let body = review_body();
    write!(
        tls,
        "POST /inject/namespace HTTP/1.1\r\nHost: mimic\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    tls.write_all(&body).unwrap();
    let mut response = Vec::new();
    // The server closes the connection without a close_notify: the data is read all the same.
    let _ = tls.read_to_end(&mut response);
    let response = String::from_utf8(response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    serde_json::from_str(body).unwrap()
}

/// Sends one request on a keep-alive connection and reads the answer by its `content-length`.
fn keep_alive_request(tls: &mut Tls, request: &str, body: &[u8]) -> Option<String> {
    write!(
        tls,
        "{request} HTTP/1.1\r\nHost: mimic\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .ok()?;
    tls.write_all(body).ok()?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        tls.read_exact(&mut byte).ok()?;
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let length = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut answer = vec![0; length];
    tls.read_exact(&mut answer).ok()?;
    Some(head)
}

/// Whether the server closes `tls` within `within` (nothing is sent meanwhile).
fn tls_closed_within(tls: &mut Tls, within: Duration) -> bool {
    tls.sock.set_read_timeout(Some(within)).unwrap();
    let mut buf = [0u8; 16];
    match tls.read(&mut buf) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => !matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
    }
}

#[test]
fn inj_19_an_idle_webhook_connection_is_closed_after_the_request_timeout_and_frees_its_slot() {
    use base64::Engine;
    const TIMEOUT: Duration = Duration::from_secs(1);
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("inj19idle");
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("KUBECONFIG", &kube.kubeconfig),
            ("MIMIC_WEBHOOK_MAX_CONNECTIONS", "2"),
            ("MIMIC_WEBHOOK_REQUEST_TIMEOUT", "1s"),
        ]),
    );
    let admin = controller.admin_addr();
    let mut addr_of = |message: &str| -> SocketAddr {
        let line = controller.wait_log(Duration::from_secs(10), |v| v["message"] == message);
        line["addr"].as_str().expect("addr field").parse().unwrap()
    };
    let webhook = addr_of("webhook listening");
    let api = addr_of("sidecar api listening");
    wait_status(admin, "/readyz", 200, Duration::from_secs(15));
    let ca = base64::engine::general_purpose::STANDARD
        .decode(kube.secret()["ca.crt"].as_str().unwrap())
        .unwrap();

    // The sidecar API keeps its idle time of 60 s: an idle connection is still open after 3 timeouts.
    let mut api_conn = tls_client(api, &ca);
    assert!(keep_alive_request(&mut api_conn, "GET /nothing", b"").is_some());

    // Two idle keep-alive connections fill the 2 slots of the webhook.
    let mut idle = Vec::new();
    for _ in 0..2 {
        let mut conn = tls_client(webhook, &ca);
        let head = keep_alive_request(&mut conn, "POST /inject/namespace", &review_body());
        assert!(
            head.is_some_and(|h| h.starts_with("HTTP/1.1 200")),
            "the review was not answered"
        );
        idle.push(conn);
    }
    // A third review waits for a slot: it is answered once an idle connection closes, within the
    // idle time (the request timeout) + 1 s. With an idle time of 60 s it is not answered in time.
    let started = std::time::Instant::now();
    let mut third = tls_client(webhook, &ca);
    let head = keep_alive_request(&mut third, "POST /inject/namespace", &review_body());
    assert!(
        head.is_some_and(|h| h.starts_with("HTTP/1.1 200")),
        "the third review was not answered within 5 s"
    );
    assert!(
        started.elapsed() < TIMEOUT * 2,
        "the third review waited for a slot past the idle time"
    );
    // The idle connections were closed by the server.
    for conn in &mut idle {
        assert!(tls_closed_within(conn, TIMEOUT + Duration::from_secs(1)));
    }
    assert!(
        !tls_closed_within(&mut api_conn, Duration::from_millis(500)),
        "the sidecar API closed an idle connection early"
    );
}

#[test]
fn ha_15_after_sigterm_a_kept_alive_webhook_connection_is_answered_and_closed() {
    use base64::Engine;
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("ha15");
    let mut controller = Process::spawn(
        BIN,
        &env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]),
    );
    let admin = controller.admin_addr();
    let mut addr_of = |message: &str| -> SocketAddr {
        let line = controller.wait_log(Duration::from_secs(10), |v| v["message"] == message);
        line["addr"].as_str().expect("addr field").parse().unwrap()
    };
    let webhook = addr_of("webhook listening");
    let api = addr_of("sidecar api listening");
    wait_status(admin, "/readyz", 200, Duration::from_secs(15));
    let ca = base64::engine::general_purpose::STANDARD
        .decode(kube.secret()["ca.crt"].as_str().unwrap())
        .unwrap();
    let mut api_conn = tls_client(api, &ca);
    assert!(keep_alive_request(&mut api_conn, "GET /nothing", b"").is_some());
    let mut conn = tls_client(webhook, &ca);
    assert!(keep_alive_request(&mut conn, "POST /inject/namespace", &review_body()).is_some());

    controller.terminate();
    // The sidecar API closes at the stop: the signal has arrived. The webhook does not.
    assert!(tls_closed_within(&mut api_conn, Duration::from_secs(2)));
    thread::sleep(Duration::from_millis(200));
    let head = keep_alive_request(&mut conn, "POST /inject/namespace", &review_body())
        .expect("the review sent after SIGTERM was not answered")
        .to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("connection: close"), "{head}");
    assert!(controller.wait_exit(Duration::from_secs(10)).success());
}

#[test]
fn ha_02_the_controller_is_ready_and_injects_while_valkey_is_down() {
    use base64::Engine;
    let kube = FakeKube::start("ha02");
    let valkey_addr = free_addr();
    let url = format!("redis://{valkey_addr}");
    let mut controller = Process::spawn(
        BIN,
        &env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]),
    );
    let admin = controller.admin_addr();
    let webhook: SocketAddr = controller.wait_log(Duration::from_secs(10), |v| {
        v["message"] == "webhook listening"
    })["addr"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let lines = |controller: &mut Process, message: &str| {
        controller
            .logs()
            .iter()
            .filter(|v| v["message"] == message)
            .map(|v| v["level"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
    };

    // 1. Valkey stopped: ready within 5 s, `mimic_valkey_up` is 0.
    wait_status(admin, "/readyz", 200, Duration::from_secs(5));
    wait_gauge(admin, "mimic_valkey_up", 0, Duration::from_secs(3));
    let ca = base64::engine::general_purpose::STANDARD
        .decode(kube.secret()["ca.crt"].as_str().unwrap())
        .unwrap();
    let down = admit_over_https(webhook, &ca);

    // 2. Valkey starts: up within 3 s, one INFO line.
    let valkey = FakeValkey::start(valkey_addr);
    wait_gauge(admin, "mimic_valkey_up", 1, Duration::from_secs(3));
    assert_eq!(lines(&mut controller, "valkey reachable"), ["INFO"]);
    let up = admit_over_https(webhook, &ca);

    // 3. Valkey stops: down within 3 s, one WARN line more, ready at each request.
    let before = lines(&mut controller, "valkey unreachable").len();
    valkey.stop();
    wait_gauge(admin, "mimic_valkey_up", 0, Duration::from_secs(3));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        assert_eq!(http_get(admin, "/readyz").0, 200);
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        lines(&mut controller, "valkey unreachable")[before..],
        ["WARN"]
    );
    assert_eq!(lines(&mut controller, "valkey reachable"), ["INFO"]);

    // 4. Injected the same while Valkey is down and up.
    let stopped = admit_over_https(webhook, &ca);
    for review in [&down, &up, &stopped] {
        assert_eq!(review["response"]["uid"], "ha-02");
        assert_eq!(review["response"]["allowed"], true);
        assert_eq!(review["response"]["patchType"], "JSONPatch");
        let patch = base64::engine::general_purpose::STANDARD
            .decode(review["response"]["patch"].as_str().unwrap())
            .unwrap();
        let patch: serde_json::Value = serde_json::from_slice(&patch).unwrap();
        assert!(
            patch
                .as_array()
                .unwrap()
                .iter()
                .any(|op| op["path"] == "/spec/initContainers"),
            "no init container in the patch"
        );
    }
    assert_eq!(down["response"]["patch"], up["response"]["patch"]);
    assert_eq!(stopped["response"]["patch"], up["response"]["patch"]);
}

#[test]
fn fnd_06_the_password_is_sent_and_never_logged() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("fnd06b");
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("MIMIC_VALKEY_PASSWORD", "hunter2"),
            ("KUBECONFIG", &kube.kubeconfig),
            ("MIMIC_LOG", "trace"),
        ]),
    );
    let addr = controller.admin_addr();
    wait_status(addr, "/readyz", 200, Duration::from_secs(10));

    let commands = valkey.commands.lock().unwrap().clone();
    assert!(
        commands.iter().any(
            |c| c.first().is_some_and(|n| n.eq_ignore_ascii_case("AUTH"))
                && c.last().is_some_and(|p| p == "hunter2")
        ),
        "{commands:?}"
    );
    controller.terminate();
    controller.wait_exit(Duration::from_secs(10));
    assert!(controller.lines().iter().all(|l| !l.contains("hunter2")));
}

#[test]
fn fnd_05_sigterm_exits_0() {
    let kube = FakeKube::start("fnd05");
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("MIMIC_SHUTDOWN_GRACE", "2s"),
            ("KUBECONFIG", &kube.kubeconfig),
        ]),
    );
    let addr = controller.admin_addr();
    wait_status(addr, "/readyz", 200, Duration::from_secs(10));
    controller.terminate();
    assert!(controller.wait_exit(Duration::from_secs(3)).success());
    controller.wait_log(Duration::from_secs(1), |v| {
        v["message"] == "shutdown complete"
    });
}

#[test]
fn fnd_04_controller_logs_are_json() {
    let mut controller = Process::spawn(BIN, &env(&[("MIMIC_VALKEY_URL", "redis://127.0.0.1:1")]));
    controller.admin_addr();
    controller.terminate();
    controller.wait_exit(Duration::from_secs(10));
    for line in controller.lines() {
        let v: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
        assert!(
            v.get("timestamp").is_some() && v.get("message").is_some(),
            "{line}"
        );
    }
}

#[test]
fn fnd_07_version_flag_prints_the_crate_version() {
    let (status, stdout, _) = run(BIN, &["--version"], &[]);
    assert!(status.success());
    assert_eq!(
        stdout.trim(),
        format!("mimic-controller {}", env!("CARGO_PKG_VERSION"))
    );
}

/// A minimal Kubernetes API: the webhook Secret and configuration, and an empty list of
/// `MimicWorkload`s. Requests it does not know are answered 404 and recorded.
struct FakeKube {
    kubeconfig: String,
    state: Arc<Mutex<KubeState>>,
}

struct KubeState {
    /// The three Secrets of the chart by path, with no data at first.
    secrets: BTreeMap<&'static str, KubeSecret>,
    ca_bundles: Vec<String>,
    config_version: u64,
    unknown: Vec<String>,
    /// The paths of every request, to see what the mesh does not ask (MIMIC_MESH=off).
    seen: Vec<String>,
    /// The ClusterRole has no rule on pods.
    pods_refused: bool,
    /// The answer to a list, by path. The others are empty lists.
    lists: BTreeMap<&'static str, serde_json::Value>,
    /// Count of `TokenReview` POST requests received by the fake API server.
    token_reviews: u64,
}

#[derive(Clone)]
struct KubeSecret {
    data: serde_json::Value,
    annotations: serde_json::Value,
    version: u64,
}

const SECRET_PATH: &str = "/api/v1/namespaces/mimic-system/secrets/mimic-webhook-tls";
const PODS_PATH: &str = "/api/v1/pods";
const SERVICES_PATH: &str = "/api/v1/services";
const WORKLOADS_PATH: &str = "/apis/mimic.platform.io/v1alpha1/mimicworkloads";
/// What the mesh reflectors list and watch (MIMIC_MESH defaults to on).
const MESH_PATHS: [&str; 5] = [
    PODS_PATH,
    SERVICES_PATH,
    "/apis/discovery.k8s.io/v1/endpointslices",
    "/apis/apps/v1/deployments",
    "/apis/mimic.platform.io/v1alpha1/mimicconfigs",
];
const SEED_PATH: &str = "/api/v1/namespaces/mimic-system/secrets/mimic-tls-ca";
const MESH_CA_PATH: &str = "/api/v1/namespaces/mimic-system/secrets/mimic-mesh-ca";
const CONFIGS_PATH: &str = "/apis/admissionregistration.k8s.io/v1/mutatingwebhookconfigurations";
const CONFIG_PATH: &str =
    "/apis/admissionregistration.k8s.io/v1/mutatingwebhookconfigurations/mimic-injector";

impl FakeKube {
    /// The list of pods gives the injected pod of the token `pod-pay-cred`.
    fn add_the_pod(&self) {
        self.add_pods(&[serde_json::json!({
            "namespace": "shop", "name": "pay-7d9f8b6c4d-x2k9p", "uid": "uid-1",
            "annotations": {"mimic.platform.io/mesh-application": "pay"},
        })]);
    }

    fn add_pods(&self, pods: &[serde_json::Value]) {
        let item = |meta| {
            serde_json::json!({"apiVersion": "meta.k8s.io/v1", "kind": "PartialObjectMetadata",
                               "metadata": meta})
        };
        let list = serde_json::json!({"apiVersion": "meta.k8s.io/v1",
            "kind": "PartialObjectMetadataList", "metadata": {"resourceVersion": "1"},
            "items": pods.iter().map(item).collect::<Vec<_>>()});
        self.state.lock().unwrap().lists.insert(PODS_PATH, list);
    }

    fn start(name: &str) -> FakeKube {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let dir =
            std::env::temp_dir().join(format!("mimic-fake-kube-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let kubeconfig = dir.join("config");
        std::fs::write(
            &kubeconfig,
            format!(
                "apiVersion: v1\nkind: Config\nclusters:\n- name: fake\n  cluster:\n    server: http://{addr}\n\
                 users:\n- name: fake\n  user:\n    token: fake\ncontexts:\n- name: fake\n  context:\n    cluster: fake\n    user: fake\n\
                 current-context: fake\n"
            ),
        )
        .unwrap();
        let state = Arc::new(Mutex::new(KubeState {
            secrets: [SECRET_PATH, SEED_PATH, MESH_CA_PATH]
                .map(|path| {
                    let empty = KubeSecret {
                        data: serde_json::json!({}),
                        annotations: serde_json::json!({}),
                        version: 1,
                    };
                    (path, empty)
                })
                .into(),
            ca_bundles: vec![String::new(); 3],
            config_version: 1,
            unknown: Vec::new(),
            seen: Vec::new(),
            pods_refused: false,
            lists: BTreeMap::new(),
            token_reviews: 0,
        }));
        let shared = state.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = shared.clone();
                thread::spawn(move || kube_connection(stream, state));
            }
        });
        FakeKube {
            kubeconfig: kubeconfig.to_string_lossy().into_owned(),
            state,
        }
    }

    fn stored(&self, path: &str) -> KubeSecret {
        self.state.lock().unwrap().secrets[path].clone()
    }

    fn secret(&self) -> serde_json::Value {
        self.stored(SECRET_PATH).data
    }

    fn seed(&self) -> serde_json::Value {
        self.stored(SEED_PATH).data
    }

    fn ca_bundles(&self) -> Vec<String> {
        self.state.lock().unwrap().ca_bundles.clone()
    }

    /// Another client changing the `caBundle` of webhook `index`.
    fn set_ca_bundle(&self, index: usize, value: &str) {
        let mut state = self.state.lock().unwrap();
        state.ca_bundles[index] = value.to_string();
        state.config_version += 1;
    }
}

fn kube_connection(stream: TcpStream, state: Arc<Mutex<KubeState>>) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let mut request = String::new();
        if reader.read_line(&mut request).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = request.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();
        let mut length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            if header.trim().is_empty() {
                break;
            }
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let shared = state.clone();
        let mut state = state.lock().unwrap();
        state.seen.push(path.to_string());
        let (status, reply) = match (method.as_str(), path) {
            ("GET", path) if state.secrets.contains_key(path) => {
                (200, secret_json(path, &state.secrets[path]))
            }
            ("PUT", path) if state.secrets.contains_key(path) => {
                let secret = state.secrets.get_mut(path).unwrap();
                let version = body["metadata"]["resourceVersion"].as_str().unwrap_or("");
                if version == secret.version.to_string() {
                    secret.data = body["data"].clone();
                    secret.annotations = body["metadata"]["annotations"].clone();
                    secret.version += 1;
                    (200, secret_json(path, secret))
                } else {
                    let conflict = serde_json::json!({"apiVersion": "v1", "kind": "Status",
                        "status": "Failure", "reason": "Conflict", "code": 409,
                        "message": "the object has been modified"});
                    (409, conflict)
                }
            }
            ("GET", CONFIG_PATH) => (200, config_json(&state)),
            ("PATCH", CONFIG_PATH) => {
                for op in body.as_array().cloned().unwrap_or_default() {
                    let path = op["path"].as_str().unwrap_or("");
                    if let Some(index) = path
                        .strip_prefix("/webhooks/")
                        .and_then(|p| p.strip_suffix("/clientConfig/caBundle"))
                        .and_then(|i| i.parse::<usize>().ok())
                    {
                        state.ca_bundles[index] = op["value"].as_str().unwrap_or("").to_string();
                    } else {
                        state.unknown.push(format!("patch {path}"));
                    }
                }
                state.config_version += 1;
                (200, config_json(&state))
            }
            ("GET", CONFIGS_PATH)
                if !query.contains("fieldSelector=metadata.name%3Dmimic-injector") =>
            {
                // RBAC only allows list and watch by resourceNames (spec §11).
                state
                    .unknown
                    .push(format!("unscoped list or watch: {query}"));
                (
                    403,
                    serde_json::json!({"apiVersion": "v1", "kind": "Status",
                    "status": "Failure", "reason": "Forbidden", "code": 403, "message": "no"}),
                )
            }
            ("GET", CONFIGS_PATH) => {
                if query.contains("watch=true") {
                    drop(state);
                    watch_configuration(&mut writer, &shared);
                    return;
                }
                let list = serde_json::json!({
                    "apiVersion": "admissionregistration.k8s.io/v1",
                    "kind": "MutatingWebhookConfigurationList",
                    "metadata": {"resourceVersion": state.config_version.to_string()},
                    "items": [config_json(&state)]});
                (200, list)
            }
            ("POST", "/apis/authentication.k8s.io/v1/tokenreviews") => {
                state.token_reviews += 1;
                let value = body["spec"]["token"].as_str().unwrap_or_default();
                let pod = match value {
                    "pod-pay-cred" => Some(("shop", "pay-7d9f8b6c4d-x2k9p", "uid-1")),
                    "pod-own-cred" => Some(("mimic-system", "own", "uid-2")),
                    _ => None,
                };
                let status = match pod {
                    Some((namespace, name, uid)) => serde_json::json!({
                        "authenticated": true,
                        "audiences": ["mimic.platform.io"],
                        "user": {
                            "username": format!("system:serviceaccount:{namespace}:default"),
                            "extra": {"authentication.kubernetes.io/pod-name": [name],
                                      "authentication.kubernetes.io/pod-uid": [uid]},
                        }
                    }),
                    None => serde_json::json!({"authenticated": false, "error": "invalid"}),
                };
                (
                    200,
                    serde_json::json!({
                        "apiVersion": "authentication.k8s.io/v1",
                        "kind": "TokenReview",
                        "metadata": {},
                        "spec": {},
                        "status": status,
                    }),
                )
            }
            ("GET", WORKLOADS_PATH) => {
                if query.contains("watch=true") {
                    drop(state);
                    let _ =
                        writer.write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n");
                    thread::sleep(Duration::from_secs(120));
                    return;
                }
                let empty = serde_json::json!({"apiVersion": "mimic.platform.io/v1alpha1",
                    "kind": "MimicWorkloadList", "metadata": {"resourceVersion": "1"}, "items": []});
                (200, state.lists.get(path).cloned().unwrap_or(empty))
            }
            // The mesh watches (#441): nothing in the cluster, and no `ReferenceGrant` CRD.
            ("GET", "/apis/gateway.networking.k8s.io/v1beta1/referencegrants")
            | ("GET", "/apis/gateway.networking.k8s.io/v1/httproutes") => (
                404,
                serde_json::json!({"apiVersion": "v1", "kind": "Status",
                "status": "Failure", "reason": "NotFound", "code": 404, "message": "no"}),
            ),
            ("GET", PODS_PATH) if state.pods_refused => (
                403,
                serde_json::json!({"apiVersion": "v1", "kind": "Status", "status": "Failure",
                    "reason": "Forbidden", "code": 403, "message": "pods is forbidden"}),
            ),
            ("GET", path) if MESH_PATHS.contains(&path) => {
                if query.contains("watch=true") {
                    drop(state);
                    let _ =
                        writer.write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n");
                    thread::sleep(Duration::from_secs(120));
                    return;
                }
                let empty = serde_json::json!({"apiVersion": "v1", "kind": "List",
                    "metadata": {"resourceVersion": "1"}, "items": []});
                (200, state.lists.get(path).cloned().unwrap_or(empty))
            }
            _ => {
                state.unknown.push(format!("{method} {target}"));
                (
                    404,
                    serde_json::json!({"apiVersion": "v1", "kind": "Status",
                    "status": "Failure", "reason": "NotFound", "code": 404, "message": "no"}),
                )
            }
        };
        let reply = reply.to_string();
        let head = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            reply.len()
        );
        if writer.write_all(head.as_bytes()).is_err() || writer.write_all(reply.as_bytes()).is_err()
        {
            return;
        }
    }
}

/// Streams a `MODIFIED` event each time the configuration changes, until the client leaves.
fn watch_configuration(writer: &mut TcpStream, state: &Mutex<KubeState>) {
    if writer
        .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n")
        .is_err()
    {
        return;
    }
    let mut sent = state.lock().unwrap().config_version;
    loop {
        thread::sleep(Duration::from_millis(100));
        let event = {
            let state = state.lock().unwrap();
            (state.config_version > sent).then(|| {
                sent = state.config_version;
                // The API server writes `type` before `object`.
                let object = config_json(&state);
                format!("{{\"type\":\"MODIFIED\",\"object\":{object}}}\n")
            })
        };
        if let Some(line) = event
            && write!(writer, "{:x}\r\n{line}\r\n", line.len()).is_err()
        {
            return;
        }
    }
}

fn secret_json(path: &str, secret: &KubeSecret) -> serde_json::Value {
    let name = path.rsplit('/').next();
    serde_json::json!({"apiVersion": "v1", "kind": "Secret",
        "metadata": {"name": name, "namespace": "mimic-system",
            "annotations": secret.annotations,
            "resourceVersion": secret.version.to_string()},
        "data": secret.data})
}

fn config_json(state: &KubeState) -> serde_json::Value {
    let webhooks: Vec<_> = state
        .ca_bundles
        .iter()
        .enumerate()
        .map(|(i, bundle)| {
            serde_json::json!({"name": format!("w{i}.mimic.platform.io"),
                "clientConfig": {"caBundle": bundle}})
        })
        .collect();
    serde_json::json!({"apiVersion": "admissionregistration.k8s.io/v1",
        "kind": "MutatingWebhookConfiguration",
        "metadata": {"name": "mimic-injector",
            "resourceVersion": state.config_version.to_string()}, "webhooks": webhooks})
}

#[test]
fn inj_11_unready_until_the_certificate_is_loaded_and_the_cache_synced() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);

    // No cluster: Valkey is fine, the controller stays alive but unready. KUBECONFIG names a file
    // that does not exist, so a developer's own kubeconfig cannot provide one.
    let mut lonely = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("KUBECONFIG", "/nonexistent/mimic-test-kubeconfig"),
        ]),
    );
    let addr = lonely.admin_addr();
    thread::sleep(Duration::from_millis(1500));
    let (status, body) = http_get(addr, "/readyz");
    assert_eq!(status, 503);
    assert!(body.contains("certificate"), "{body}");
    assert_eq!(http_get(addr, "/healthz").0, 200);

    let kube = FakeKube::start("ready");
    let mut controller = Process::spawn(
        BIN,
        &env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]),
    );
    let addr = controller.admin_addr();
    wait_status(addr, "/readyz", 200, Duration::from_secs(15));
    assert!(kube.state.lock().unwrap().unknown.is_empty());
}

#[test]
fn inj_11_certificates_are_stored_and_ca_bundle_patched_once_for_all_replicas() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("replicas");
    let vars = env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]);
    let mut first = Process::spawn(BIN, &vars);
    let mut second = Process::spawn(BIN, &vars);
    let (a, b) = (first.admin_addr(), second.admin_addr());
    wait_status(a, "/readyz", 200, Duration::from_secs(15));
    wait_status(b, "/readyz", 200, Duration::from_secs(15));

    let data = kube.secret();
    for key in ["ca.crt", "ca.key", "tls.crt", "tls.key"] {
        assert!(data[key].as_str().is_some_and(|v| !v.is_empty()), "{key}");
    }
    let bundles = kube.ca_bundles();
    assert_eq!(bundles.len(), 3);
    assert!(
        bundles
            .iter()
            .all(|b| *b == data["ca.crt"].as_str().unwrap())
    );
    for admin in [a, b] {
        let (_, metrics) = http_get(admin, "/metrics");
        let line = metrics
            .lines()
            .find(|l| l.starts_with("mimic_webhook_certificate_expiry_timestamp_seconds"))
            .unwrap_or_else(|| panic!("{metrics}"));
        let expiry: f64 = line.split_whitespace().last().unwrap().parse().unwrap();
        assert!(expiry > 1.7e9, "{line}");
    }

    // A restart keeps what is stored.
    first.terminate();
    first.wait_exit(Duration::from_secs(10));
    let mut restarted = Process::spawn(BIN, &vars);
    wait_status(
        restarted.admin_addr(),
        "/readyz",
        200,
        Duration::from_secs(15),
    );
    assert_eq!(kube.secret(), data);
    assert_eq!(kube.ca_bundles(), bundles);
}

#[test]
fn tls_08_the_seed_is_written_once_gates_readiness_and_is_never_logged() {
    use base64::Engine;
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("seed");
    assert_eq!(kube.seed(), serde_json::json!({}));
    let vars = env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]);
    let mut first = Process::spawn(BIN, &vars);
    let mut second = Process::spawn(BIN, &vars);
    let (a, b) = (first.admin_addr(), second.admin_addr());
    wait_status(a, "/readyz", 200, Duration::from_secs(15));
    wait_status(b, "/readyz", 200, Duration::from_secs(15));

    // One seed for both replicas: 32 bytes and its creation time.
    let data = kube.seed();
    let seed = base64::engine::general_purpose::STANDARD
        .decode(data["seed"].as_str().unwrap())
        .unwrap();
    assert_eq!(seed.len(), 32);
    let created = base64::engine::general_purpose::STANDARD
        .decode(data["created"].as_str().unwrap())
        .unwrap();
    assert!(String::from_utf8(created).unwrap().parse::<u64>().unwrap() > 1_700_000_000);
    for admin in [a, b] {
        let (_, metrics) = http_get(admin, "/metrics");
        let line = metrics
            .lines()
            .find(|l| l.starts_with("mimic_tls_seed_loaded"));
        assert_eq!(
            line.map(|l| l.split_whitespace().last().unwrap()),
            Some("1")
        );
    }

    // A restart keeps it.
    first.terminate();
    first.wait_exit(Duration::from_secs(10));
    let mut restarted = Process::spawn(BIN, &vars);
    wait_status(
        restarted.admin_addr(),
        "/readyz",
        200,
        Duration::from_secs(15),
    );
    assert_eq!(kube.seed(), data);

    // The value, in either encoding, is in no log line.
    let encoded = data["seed"].as_str().unwrap().to_string();
    let hex: String = seed.iter().map(|byte| format!("{byte:02x}")).collect();
    for process in [&mut second, &mut restarted] {
        for line in process.lines() {
            assert!(!line.contains(&encoded) && !line.contains(&hex), "{line}");
        }
    }
    assert!(kube.state.lock().unwrap().unknown.is_empty());
}

#[test]
fn tls_08_missing_seed_secret_name_exits_2() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("noseed");
    let mut vars = env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]);
    vars.retain(|(k, _)| *k != "MIMIC_TLS_CA_SECRET");
    let (status, _, stderr) = run(BIN, &[], &vars);
    assert_eq!(status.code(), Some(2));
    assert!(stderr.contains("MIMIC_TLS_CA_SECRET"), "{stderr}");
}

/// The value `key` of the Secret at `path`, decoded.
fn secret_text(kube: &FakeKube, path: &str, key: &str) -> String {
    use base64::Engine;
    let data = kube.stored(path).data;
    let value = data[key]
        .as_str()
        .unwrap_or_else(|| panic!("no {key} in {path}"));
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value)
        .unwrap();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn mtl_05_two_controllers_share_the_authority_and_a_restart_keeps_it() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("mtl05");
    kube.add_the_pod();
    let vars = env(&[
        ("MIMIC_VALKEY_URL", &url),
        ("KUBECONFIG", &kube.kubeconfig),
        ("MIMIC_MESH_TLS", "off"),
    ]);
    let loaded = |process: &mut Process| {
        let line = process.wait_log(Duration::from_secs(10), |v| {
            v["message"] == "mesh authority loaded"
        });
        line["root"].as_str().unwrap().to_string()
    };
    let mut first = Process::spawn(BIN, &vars);
    let mut second = Process::spawn(BIN, &vars);
    let apis = [&mut first, &mut second].map(|process| process.addr_of("sidecar api listening"));
    let root = loaded(&mut first);
    assert_eq!(loaded(&mut second), root);
    let (ca, record) = (
        kube.stored(MESH_CA_PATH).data,
        kube.stored(SEED_PATH).annotations,
    );
    assert_eq!(
        record["mimic.platform.io/mesh-roots"].as_str().unwrap()[..16],
        root
    );
    let admin = second.admin_addr();
    assert_eq!(gauge(admin, "mimic_mesh_ca_ready"), Some(1));
    // The certificates of the two replicas have one root.
    for (process, api) in [&mut first, &mut second].into_iter().zip(apis) {
        let pods = r#"mimic_mesh_objects{kind="pod"}"#;
        wait_gauge(process.admin_addr(), pods, 1, Duration::from_secs(10));
        let key = mimic_mesh_tls::MeshKey::generate().unwrap();
        let (status, answer) = certificate(&kube, api, &key);
        assert_eq!(status, 200);
        let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(answer["roots"], secret_text(&kube, MESH_CA_PATH, "ca.crt"));
    }
    let expiry = gauge(admin, "mimic_mesh_ca_expiry_timestamp_seconds").unwrap();
    let ten_years = 10 * 365 * 24 * 3600;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!((now + ten_years - 60..=now + ten_years).contains(&expiry));

    first.terminate();
    first.wait_exit(Duration::from_secs(10));
    let mut restarted = Process::spawn(BIN, &vars);
    assert_eq!(loaded(&mut restarted), root);
    assert_eq!(kube.stored(MESH_CA_PATH).data, ca);
    // The seed is there too: the two writers use one Secret.
    wait_status(
        restarted.admin_addr(),
        "/readyz",
        200,
        Duration::from_secs(15),
    );
    assert!(kube.seed()["seed"].is_string());
    assert_eq!(kube.stored(SEED_PATH).annotations, record);

    // The key is in no line and in no metric.
    let key = secret_text(&kube, MESH_CA_PATH, "ca.key");
    let secret = key.lines().nth(1).unwrap();
    let encoded = ca["ca.key"].as_str().unwrap();
    let (_, metrics) = http_get(admin, "/metrics");
    let texts = [&mut second, &mut restarted]
        .into_iter()
        .flat_map(|process| process.lines().to_vec())
        .chain([metrics]);
    for text in texts {
        assert!(
            !text.contains(secret) && !text.contains(encoded),
            "the key of the authority is in a line or a metric"
        );
    }
    assert!(kube.state.lock().unwrap().unknown.is_empty());
}

#[test]
fn mtl_06_without_an_authority_the_controller_is_ready_and_injects() {
    use base64::Engine;
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("mtl06");
    kube.add_the_pod();
    // The record of an authority that the Secret lost.
    let record = serde_json::json!({"mimic.platform.io/mesh-roots": "0a".repeat(32)});
    let set = |path: &str, change: &dyn Fn(&mut KubeSecret)| {
        let mut state = kube.state.lock().unwrap();
        let secret = state.secrets.get_mut(path).unwrap();
        change(secret);
        secret.version += 1;
    };
    set(SEED_PATH, &|secret| secret.annotations = record.clone());
    let mut controller = Process::spawn(
        BIN,
        &env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]),
    );
    let line = controller.wait_log(Duration::from_secs(10), |v| {
        v["message"] == "mesh authority not ready"
    });
    assert_eq!(
        (&line["level"], &line["reason"]),
        (&"ERROR".into(), &"missing".into())
    );
    let admin = controller.admin_addr();
    let webhook = controller.wait_log(Duration::from_secs(10), |v| {
        v["message"] == "webhook listening"
    });
    wait_status(admin, "/readyz", 200, Duration::from_secs(15));
    assert_eq!(gauge(admin, "mimic_mesh_ca_ready"), Some(0));
    let pods = r#"mimic_mesh_objects{kind="pod"}"#;
    wait_gauge(admin, pods, 1, Duration::from_secs(10));
    let key = mimic_mesh_tls::MeshKey::generate().unwrap();
    let api = controller.addr_of("sidecar api listening");
    assert_eq!(certificate(&kube, api, &key).0, 503);
    assert_eq!(
        gauge(admin, "mimic_mesh_ca_expiry_timestamp_seconds"),
        Some(0)
    );
    let ca = base64::engine::general_purpose::STANDARD
        .decode(kube.secret()["ca.crt"].as_str().unwrap())
        .unwrap();
    let addr = webhook["addr"].as_str().unwrap().parse().unwrap();
    let review = admit_over_https(addr, &ca);
    assert_eq!(review["response"]["patchType"], "JSONPatch");
    assert_eq!(kube.stored(MESH_CA_PATH).data, serde_json::json!({}));
    assert_eq!(kube.stored(SEED_PATH).annotations, record);
}

#[test]
fn mtl_06_with_the_mesh_off_the_controller_does_not_touch_the_authority() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("mtl06-off");
    // `MIMIC_MESH_CA_SECRET` is not required.
    let mut vars = env(&[
        ("MIMIC_VALKEY_URL", &url),
        ("KUBECONFIG", &kube.kubeconfig),
        ("MIMIC_MESH", "off"),
    ]);
    vars.retain(|(k, _)| *k != "MIMIC_MESH_CA_SECRET");
    let mut controller = Process::spawn(BIN, &vars);
    let api = controller.addr_of("sidecar api listening");
    let admin = controller.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(15));
    // No certificate route, and no `TokenReview` for it.
    let (status, _) = certificate(&kube, api, &mimic_mesh_tls::MeshKey::generate().unwrap());
    assert_eq!(status, 404);
    assert_eq!(kube.state.lock().unwrap().token_reviews, 0);
    thread::sleep(Duration::from_secs(1));
    assert!(
        !kube
            .state
            .lock()
            .unwrap()
            .seen
            .contains(&MESH_CA_PATH.into())
    );
    // The seed was written, with no record.
    assert_eq!(kube.stored(SEED_PATH).version, 2);
    let annotations = kube.stored(SEED_PATH).annotations;
    assert!(annotations["mimic.platform.io/mesh-roots"].is_null());
    let (_, metrics) = http_get(admin, "/metrics");
    for name in ["mimic_mesh_ca", "mimic_mesh_certificates"] {
        assert!(!metrics.contains(name), "{metrics}");
    }
}

/// The answer of `POST /v1/mesh/certificate` at `api` to the token of the pod
/// `shop/pay-7d9f8b6c4d-x2k9p` with the UID `uid-1`.
fn certificate(kube: &FakeKube, api: SocketAddr, key: &mimic_mesh_tls::MeshKey) -> (u16, Vec<u8>) {
    certificate_for("pod-pay-cred", kube, api, key)
}

fn certificate_for(
    cred: &str,
    kube: &FakeKube,
    api: SocketAddr,
    key: &mimic_mesh_tls::MeshKey,
) -> (u16, Vec<u8>) {
    use base64::Engine;
    let base64 = base64::engine::general_purpose::STANDARD;
    let ca = base64
        .decode(kube.secret()["ca.crt"].as_str().unwrap())
        .unwrap();
    let body = serde_json::json!({"public_key": base64.encode(key.public_key())}).to_string();
    https_request(
        &mut tls_client(api, &ca),
        "POST",
        "/v1/mesh/certificate",
        Some(cred),
        body.as_bytes(),
    )
}

#[test]
fn mtl_57_the_controller_knows_its_namespace_and_those_of_the_gateways() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    // The pod of a Gateway, and a pod with a mark in the namespace of the controller.
    let pods = [
        serde_json::json!({
            "namespace": "shop", "name": "pay-7d9f8b6c4d-x2k9p", "uid": "uid-1",
            "labels": {"mimic.platform.io/gateway": "web", "pod-template-hash": "7d9f"},
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet", "uid": "r",
                                 "name": "web-mimic-7d9f", "controller": true}],
        }),
        serde_json::json!({
            "namespace": "mimic-system", "name": "own", "uid": "uid-2",
            "annotations": {"mimic.platform.io/mesh-application": "pay"},
        }),
    ];
    for (namespaces, status) in [("shop", 200), ("risk", 403)] {
        let kube = FakeKube::start(&format!("mtl57-{namespaces}"));
        kube.add_pods(&pods);
        let mut controller = Process::spawn(
            BIN,
            &env(&[
                ("MIMIC_VALKEY_URL", &url),
                ("KUBECONFIG", &kube.kubeconfig),
                ("MIMIC_GATEWAY_NAMESPACES", namespaces),
            ]),
        );
        let api = controller.addr_of("sidecar api listening");
        let admin = controller.admin_addr();
        wait_status(admin, "/readyz", 200, Duration::from_secs(15));
        wait_gauge(admin, "mimic_mesh_ca_ready", 1, Duration::from_secs(10));
        let count = r#"mimic_mesh_objects{kind="pod"}"#;
        wait_gauge(admin, count, 2, Duration::from_secs(10));
        let key = mimic_mesh_tls::MeshKey::generate().unwrap();
        let (gateway, answer) = certificate(&kube, api, &key);
        assert_eq!(gateway, status, "{namespaces}");
        if status == 200 {
            let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap();
            let der =
                mimic_mesh_tls::certificates(answer["certificate"].as_str().unwrap(), 1).unwrap();
            let identity = mimic_mesh_tls::leaf_identity(&der[0]).unwrap().to_string();
            assert_eq!(identity, "spiffe://cluster.local/ns/shop/app/web-mimic");
        }
        let (own, _) = certificate_for("pod-own-cred", &kube, api, &key);
        assert_eq!(own, 403, "a pod of the namespace of the controller");
    }
}

#[test]
fn mtl_02_the_controller_signs_for_a_pod_that_it_watches() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("mtl02");
    kube.add_the_pod();
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("KUBECONFIG", &kube.kubeconfig),
            ("MIMIC_MESH_TRUST_DOMAIN", "mesh.example"),
        ]),
    );
    let api = controller.addr_of("sidecar api listening");
    let admin = controller.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(15));
    wait_gauge(admin, "mimic_mesh_ca_ready", 1, Duration::from_secs(10));
    let pods = r#"mimic_mesh_objects{kind="pod"}"#;
    wait_gauge(admin, pods, 1, Duration::from_secs(10));

    let key = mimic_mesh_tls::MeshKey::generate().unwrap();
    let (status, answer) = certificate(&kube, api, &key);
    assert_eq!(status, 200);
    let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap();
    let text = |name: &str| answer[name].as_str().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let own = mimic_mesh_tls::Credentials::accept(
        &key,
        text("certificate"),
        text("roots"),
        now.as_secs(),
    )
    .unwrap_or_else(|refusal| panic!("{refusal}"));
    let identity = own.identity().to_string();
    assert_eq!(identity, "spiffe://mesh.example/ns/shop/app/pay");
    assert_eq!(text("roots"), secret_text(&kube, MESH_CA_PATH, "roots.pem"));
    let answers = r#"mimic_mesh_certificates_total{result="ok"}"#;
    assert_eq!(gauge(admin, answers), Some(1));
}

/// The client of the sidecar against the route of the controller: the two sides of one contract.
#[test]
fn mtl_07_the_client_of_the_sidecar_gets_its_certificate_from_the_controller() {
    use base64::Engine;
    use mimic_core::mesh::tls::TlsMode;
    use mimic_sidecar::discovery::Target;
    use mimic_sidecar::mesh::MeshConfig;
    use mimic_sidecar::mesh::certificate::{CertificateClient, CertificateState};
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("mtl07");
    let mut controller = Process::spawn(
        BIN,
        &env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]),
    );
    let api = controller.addr_of("sidecar api listening");
    let admin = controller.admin_addr();
    wait_status(admin, "/readyz", 200, Duration::from_secs(15));
    wait_gauge(admin, "mimic_mesh_ca_ready", 1, Duration::from_secs(10));

    let ca = base64::engine::general_purpose::STANDARD
        .decode(kube.secret()["ca.crt"].as_str().unwrap())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, "not-valid").unwrap();
    let config = MeshConfig {
        enabled: true,
        target: Some(Target {
            url: format!("https://{api}"),
            ca: String::from_utf8(ca).unwrap(),
            // The certificate of the controller names its Service, not this address.
            server_name: Some("mimic.mimic-system.svc".to_string()),
            token_file: token_file.clone(),
            workload: "pay".to_string(),
        }),
        ..MeshConfig::default()
    };
    let state = CertificateState::new(TlsMode::Permissive);
    let client = CertificateClient::new(&config, state.clone())
        .unwrap()
        .unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.spawn(client.run(std::future::pending()));

    // A refused token, then a pod that the controller does not know, then the pod: no restart.
    let answers = |result| format!("mimic_mesh_certificates_total{{result=\"{result}\"}}");
    let refused = |result| {
        wait_until(|| gauge(admin, &answers(result)).unwrap() >= 1);
        assert!(!state.ready() && state.current().is_none());
    };
    refused("unauthorized");
    std::fs::write(&token_file, "pod-pay-cred\n").unwrap();
    refused("unavailable");
    drop(controller);
    kube.add_the_pod();
    let port = api.to_string();
    let _controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("KUBECONFIG", &kube.kubeconfig),
            ("MIMIC_SIDECAR_API_ADDR", &port),
        ]),
    );
    // The next try comes at most 16 s after the last one.
    wait_within(Duration::from_secs(40), || state.ready());
    let held = state.current().unwrap();
    let identity = held.identity().to_string();
    assert_eq!(identity, "spiffe://cluster.local/ns/shop/app/pay");
    let record = kube.stored(SEED_PATH).annotations;
    let root = &record["mimic.platform.io/mesh-roots"].as_str().unwrap()[..16];
    assert_eq!((held.root(), held.roots()), (root, &[root.to_string()][..]));
}

#[test]
fn mtl_58_without_the_permission_on_pods_the_controller_injects_and_serves_the_views() {
    use base64::Engine;
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let mut answers = Vec::new();
    for refused in [false, true] {
        let kube = FakeKube::start(&format!("mtl58-{refused}"));
        kube.state.lock().unwrap().pods_refused = refused;
        let mut controller = Process::spawn(
            BIN,
            &env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]),
        );
        let mut addr_of = |message: &str| -> SocketAddr {
            let line = controller.wait_log(Duration::from_secs(10), |v| v["message"] == message);
            line["addr"].as_str().unwrap().parse().unwrap()
        };
        let api = addr_of("sidecar api listening");
        let webhook = addr_of("webhook listening");
        let admin = controller.admin_addr();
        wait_status(admin, "/readyz", 200, Duration::from_secs(15));
        let pods = r#"mimic_mesh_objects{kind="pod"}"#;
        if refused {
            let line = controller.wait_log(Duration::from_secs(10), |v| {
                v["message"] == "mesh watch error"
            });
            assert_eq!(line["level"], "WARN");
            let error = line["error"].as_str().unwrap();
            assert!(error.contains("pods is forbidden"), "{error}");
            assert_eq!(gauge(admin, pods), None);
        } else {
            wait_gauge(admin, pods, 0, Duration::from_secs(10));
        }
        let ca = base64::engine::general_purpose::STANDARD
            .decode(kube.secret()["ca.crt"].as_str().unwrap())
            .unwrap();
        let review = admit_over_https(webhook, &ca);
        let encoded = review["response"]["patch"].as_str().unwrap();
        let patch = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        let patch = String::from_utf8(patch).unwrap();
        assert!(patch.contains("mimic-sidecar"), "no sidecar in the patch");
        // The view, and the mode and the mocks of the egress pull.
        let answer = |path: &str| {
            let mut tls = tls_client(api, &ca);
            let (status, body) = https_request(&mut tls, "GET", path, Some("pod-pay-cred"), &[]);
            (path.to_string(), status, String::from_utf8(body).unwrap())
        };
        let view = "/v1/workloads/pay/mesh?format=1";
        let view2 = "/v1/workloads/pay/mesh?format=2";
        if refused {
            assert_eq!(answer(view).1, 503);
            assert_eq!(answer(view2).1, 503);
            answers.push(answer("/v1/workloads/pay/egress"));
        } else {
            wait_until(|| answer(view).1 == 200);
            assert_eq!(answer(view2).1, 200);
            answers.push(answer("/v1/workloads/pay/egress"));
        }
        assert_eq!(http_get(admin, "/readyz").0, 200);
        assert!(kube.state.lock().unwrap().unknown.is_empty());
    }
    assert_eq!(answers[0], answers[1]);
}

/// A list of two objects `odd` and `plain`. `ObjectMeta` refuses the `managedFields` of `odd`.
fn list_with_an_odd_object(api_version: &str, kind: &str) -> serde_json::Value {
    let item = |name: &str, managed_fields: serde_json::Value| {
        serde_json::json!({
            "apiVersion": api_version, "kind": kind,
            "metadata": {"namespace": "shop", "name": name, "uid": name, "resourceVersion": "1",
                "managedFields": managed_fields},
            "spec": {"deployment": name},
        })
    };
    let items = [
        item("odd", serde_json::json!("refused-value")),
        item("plain", serde_json::json!([])),
    ];
    serde_json::json!({"apiVersion": api_version, "kind": format!("{kind}List"),
                       "metadata": {"resourceVersion": "1"}, "items": items})
}

#[test]
fn ha_16_the_watches_do_not_read_managed_fields() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("ha16");
    kube.state.lock().unwrap().lists = BTreeMap::from([
        (
            PODS_PATH,
            list_with_an_odd_object("meta.k8s.io/v1", "PartialObjectMetadata"),
        ),
        (SERVICES_PATH, list_with_an_odd_object("v1", "Service")),
        (
            WORKLOADS_PATH,
            list_with_an_odd_object("mimic.platform.io/v1alpha1", "MimicWorkload"),
        ),
    ]);
    let mut controller = Process::spawn(
        BIN,
        &env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]),
    );
    let admin = controller.admin_addr();
    // It waits for the list of the `MimicWorkload`s.
    wait_status(admin, "/readyz", 200, Duration::from_secs(15));
    for kind in ["pod", "service"] {
        let objects = format!("mimic_mesh_objects{{kind=\"{kind}\"}}");
        wait_gauge(admin, &objects, 2, Duration::from_secs(10));
    }
    let mut messages = controller.logs().into_iter().map(|v| v["message"].clone());
    assert!(!messages.any(|m| m.as_str().unwrap().ends_with("watch error")));
}

#[test]
fn fnd_04_a_list_that_does_not_parse_never_reaches_the_log() {
    const CANARY: &str = "canary-9b41c7d2";
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("fnd04-list");
    let mut list = list_with_an_odd_object("v1", "Service");
    list["items"][0]["metadata"]["annotations"] = serde_json::json!({"note": CANARY});
    list["metadata"]["resourceVersion"] = serde_json::json!(1);
    kube.state.lock().unwrap().lists = BTreeMap::from([(SERVICES_PATH, list)]);
    for filter in ["info", "trace", "info,kube_client::client=trace"] {
        let mut controller = Process::spawn(
            BIN,
            &env(&[
                ("MIMIC_VALKEY_URL", &url),
                ("KUBECONFIG", &kube.kubeconfig),
                ("MIMIC_LOG", filter),
            ]),
        );
        let failed = |v: &serde_json::Value| v["message"] == "mesh watch error";
        let line = controller.wait_log(Duration::from_secs(10), failed);
        assert_eq!(line["level"], "WARN");
        let error = line["error"].as_str().unwrap();
        assert!(error.contains("initial object list"), "{error}");
        let held = controller.lines().iter().any(|l| l.contains(CANARY));
        assert!(!held, "MIMIC_LOG={filter} shows the content of the list");
    }
}

#[test]
fn mtl_49_a_mesh_without_its_secret_name_or_with_a_refused_mode_exits_2() {
    let url = ("MIMIC_VALKEY_URL", "redis://127.0.0.1:1");
    let mut vars = env(&[url]);
    vars.retain(|(k, _)| *k != "MIMIC_MESH_CA_SECRET");
    let (status, _, stderr) = run(BIN, &[], &vars);
    assert_eq!(status.code(), Some(2));
    assert!(
        stderr.contains("MIMIC_MESH_CA_SECRET is required"),
        "{stderr}"
    );
    for (value, message) in [
        ("permissive", "not delivered yet, expected off"),
        ("strict", "not delivered yet, expected off"),
        ("on", "expected off"),
    ] {
        for mesh in ["on", "off"] {
            let vars = env(&[url, ("MIMIC_MESH", mesh), ("MIMIC_MESH_TLS", value)]);
            let (status, _, stderr) = run(BIN, &[], &vars);
            assert_eq!(status.code(), Some(2), "{value}");
            let expected = format!("MIMIC_MESH_TLS={value:?}: {message}");
            assert!(stderr.contains(&expected), "{value}: {stderr}");
        }
    }
}

#[test]
fn ctl_14_invalid_push_api_and_store_settings_exit_2_before_listening() {
    for (var, value) in [
        ("MIMIC_SIDECAR_API_RATE", "0"),
        ("MIMIC_SIDECAR_API_MAX_REPORT", "32Mb"),
        ("MIMIC_SIDECAR_API_BODY_BUDGET", "1Mi"),
        ("MIMIC_STORE_TTL", "30w"),
        ("MIMIC_STORE_TTL", "9s"),
        ("MIMIC_STORE_MAX_ENDPOINTS", "10001"),
        ("MIMIC_STORE_MAX_PUSH_ENDPOINTS", "513"),
        ("MIMIC_STORE_MAX_LITERALS", "1"),
        ("MIMIC_STORE_SAMPLE_BUDGET", "1Ki"),
        ("MIMIC_STORE_MAX_DEPLOYMENTS", "0"),
        ("MIMIC_STATUS_INTERVAL", "2h"),
        ("MIMIC_STATUS_POD_WINDOW", "25h"),
        ("MIMIC_UI_ADDR", "localhost"),
    ] {
        let (status, _, stderr) = run(
            BIN,
            &[],
            &env(&[("MIMIC_VALKEY_URL", "redis://127.0.0.1:1"), (var, value)]),
        );
        assert_eq!(status.code(), Some(2), "{var}={value}");
        assert!(stderr.contains(var), "{var}: {stderr}");
    }
}

#[test]
fn map_06_a_store_ttl_below_three_status_intervals_exits_2_before_listening() {
    let (status, _, stderr) = run(
        BIN,
        &[],
        &env(&[
            ("MIMIC_VALKEY_URL", "redis://127.0.0.1:1"),
            ("MIMIC_STORE_TTL", "20s"),
        ]),
    );
    assert_eq!(status.code(), Some(2));
    assert!(
        stderr.contains("MIMIC_STORE_TTL") && stderr.contains("MIMIC_STATUS_INTERVAL"),
        "{stderr}"
    );
    assert!(!stderr.contains("20s"), "{stderr}");
}

#[test]
fn shr_11_an_invalid_max_authorities_exits_2_before_listening() {
    for value in ["0", "10001", "many", "-1"] {
        let (status, _, stderr) = run(
            BIN,
            &[],
            &env(&[
                ("MIMIC_VALKEY_URL", "redis://127.0.0.1:1"),
                ("MIMIC_STORE_MAX_AUTHORITIES", value),
            ]),
        );
        assert_eq!(
            status.code(),
            Some(2),
            "MIMIC_STORE_MAX_AUTHORITIES={value:?}"
        );
        assert!(
            stderr.contains("MIMIC_STORE_MAX_AUTHORITIES"),
            "{value:?}: {stderr}"
        );
    }
}

#[test]
fn msh_18_an_invalid_mesh_setting_exits_2_before_listening() {
    for (var, value) in [
        ("MIMIC_MESH", "maybe"),
        ("MIMIC_CLUSTER_NAME", "Prod"),
        ("MIMIC_MESH_WATCH_TIMEOUT", "50ms"),
        ("MIMIC_MESH_DEBOUNCE", "2s"),
        ("MIMIC_MESH_VIEW_CACHE_BYTES", "1Mi"),
        ("MIMIC_SIDECAR_API_MAX_WATCHES", "0"),
        ("MIMIC_MESH_MAX_SERVICES", "0"),
        ("MIMIC_MESH_TRUST_DOMAIN", "Mesh.example"),
    ] {
        let (status, _, stderr) = run(
            BIN,
            &[],
            &env(&[("MIMIC_VALKEY_URL", "redis://127.0.0.1:1"), (var, value)]),
        );
        assert_eq!(status.code(), Some(2), "{var}={value:?}");
        assert!(stderr.contains(var), "{var}={value:?}: {stderr}");
    }
}

#[test]
fn gw_16_invalid_gateway_variables_exit_2_naming_the_variable() {
    let many = (0..257)
        .map(|i| format!("ns-{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let shop = ("MIMIC_GATEWAY_NAMESPACES", "shop");
    let cases: Vec<Vec<(&str, &str)>> = vec![
        vec![("MIMIC_GATEWAY_NAMESPACES", "Shop")],
        vec![("MIMIC_GATEWAY_NAMESPACES", "shop,shop")],
        vec![("MIMIC_GATEWAY_NAMESPACES", &many)],
        vec![shop, ("MIMIC_MESH", "off")],
        vec![shop, ("MIMIC_GATEWAY_SERVICE_TYPE", "ExternalName")],
        vec![shop, ("MIMIC_GATEWAY_MAX_REPLICAS", "0")],
        vec![shop, ("MIMIC_GATEWAY_MAX_REPLICAS", "101")],
        vec![shop, ("MIMIC_GATEWAY_RESOURCES", "[]")],
        vec![
            shop,
            ("MIMIC_GATEWAY_RESOURCES", r#"{"limits":{"cpu":"x"}}"#),
        ],
        vec![shop, ("MIMIC_GATEWAY_MAX_CONNECTIONS", "0")],
        // 2000 × 768 KiB + 48 MiB is more than the default 448 MiB limit.
        vec![shop, ("MIMIC_GATEWAY_MAX_CONNECTIONS", "2000")],
        vec![
            shop,
            (
                "MIMIC_GATEWAY_RESOURCES",
                r#"{"requests":{"memory":"128Mi"}}"#,
            ),
        ],
    ];
    for extra in cases {
        let (var, value) = *extra.last().unwrap();
        let var = if var == "MIMIC_MESH" {
            "MIMIC_GATEWAY_NAMESPACES"
        } else {
            var
        };
        let mut pairs = vec![("MIMIC_VALKEY_URL", "redis://127.0.0.1:1")];
        pairs.extend(extra.iter().copied());
        let (status, stdout, stderr) = run(BIN, &[], &env(&pairs));
        assert_eq!(status.code(), Some(2), "{var}={value:.40}");
        assert!(stderr.contains(var), "{var}={value:.40}: {stderr}");
        assert!(
            !stdout.contains("admin listening"),
            "{var}: checked before the start"
        );
    }
}

#[test]
fn aim_01_an_invalid_asset_import_switch_exits_2_before_listening() {
    for value in ["yes", "1", "TRUE", "on"] {
        let (status, _, stderr) = run(
            BIN,
            &[],
            &env(&[
                ("MIMIC_VALKEY_URL", "redis://127.0.0.1:1"),
                ("MIMIC_ASSET_IMPORT", value),
            ]),
        );
        assert_eq!(status.code(), Some(2), "MIMIC_ASSET_IMPORT={value:?}");
        assert!(stderr.contains("MIMIC_ASSET_IMPORT"), "{value:?}: {stderr}");
    }
}

#[test]
fn gw_16_the_defaults_start() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("MIMIC_GATEWAY_NAMESPACES", "shop"),
        ]),
    );
    controller.wait_log(Duration::from_secs(10), |v| {
        v["message"] == "controller starting"
    });
    let addr = controller.admin_addr();
    thread::sleep(Duration::from_secs(2));
    assert_eq!(http_get(addr, "/healthz").0, 200, "still running");
}

#[test]
fn inj_19_invalid_listener_limits_exit_2() {
    for (var, value) in [
        ("MIMIC_WEBHOOK_MAX_CONNECTIONS", "0"),
        ("MIMIC_WEBHOOK_MAX_CONNECTIONS", "65536"),
        ("MIMIC_WEBHOOK_MAX_CONNECTIONS", "many"),
        ("MIMIC_WEBHOOK_REQUEST_TIMEOUT", "0s"),
        ("MIMIC_WEBHOOK_REQUEST_TIMEOUT", "fast"),
    ] {
        let (status, _, stderr) = run(
            BIN,
            &[],
            &env(&[("MIMIC_VALKEY_URL", "redis://127.0.0.1:1"), (var, value)]),
        );
        assert_eq!(status.code(), Some(2), "{var}={value}");
        assert!(stderr.contains(var), "{var}: {stderr}");
    }
}

/// Whether the server closes `stream` within `within`, the client having sent nothing.
fn closed_within(stream: &mut TcpStream, within: Duration) -> bool {
    stream.set_read_timeout(Some(within)).unwrap();
    let mut buf = [0u8; 16];
    match stream.read(&mut buf) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => !matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
    }
}

#[test]
fn tls_09_the_sidecar_api_listener_applies_the_inj_19_limits_with_its_own_budget() {
    const TIMEOUT: Duration = Duration::from_secs(1);
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("tls09");
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("KUBECONFIG", &kube.kubeconfig),
            ("MIMIC_WEBHOOK_MAX_CONNECTIONS", "2"),
            ("MIMIC_WEBHOOK_REQUEST_TIMEOUT", "1s"),
        ]),
    );
    let mut addr_of = |message: &str| -> SocketAddr {
        let line = controller.wait_log(Duration::from_secs(10), |v| v["message"] == message);
        line["addr"].as_str().expect("addr field").parse().unwrap()
    };
    let api = addr_of("sidecar api listening");
    let webhook = addr_of("webhook listening");
    assert_ne!(api, webhook);

    // Two clients that never start TLS fill the sidecar API budget; a third waits for a slot.
    let started = std::time::Instant::now();
    let mut first = TcpStream::connect(api).unwrap();
    let mut second = TcpStream::connect(api).unwrap();
    thread::sleep(Duration::from_millis(100));
    let mut third = TcpStream::connect(api).unwrap();
    // The webhook has a budget of its own: its client is served, hence closed at the timeout.
    let mut other = TcpStream::connect(webhook).unwrap();
    assert!(closed_within(&mut other, TIMEOUT + Duration::from_secs(1)));
    assert!(started.elapsed() < TIMEOUT * 2, "the webhook was blocked");
    // The request timeout closes the two holders ...
    assert!(closed_within(&mut first, TIMEOUT + Duration::from_secs(1)));
    assert!(closed_within(&mut second, TIMEOUT + Duration::from_secs(1)));
    // ... and only then is the third one served, and closed in turn at its own timeout.
    assert!(
        closed_within(&mut third, TIMEOUT * 2 + Duration::from_secs(1)),
        "the third client was never served"
    );
    assert!(
        started.elapsed() >= TIMEOUT * 2 - Duration::from_millis(200),
        "the third client was served before a slot was free: {:?}",
        started.elapsed()
    );

    // And the other way round: the full webhook does not refuse the sidecar API.
    let mut held = [
        TcpStream::connect(webhook).unwrap(),
        TcpStream::connect(webhook).unwrap(),
    ];
    thread::sleep(Duration::from_millis(100));
    let at = std::time::Instant::now();
    let mut probe = TcpStream::connect(api).unwrap();
    assert!(closed_within(&mut probe, TIMEOUT + Duration::from_secs(1)));
    assert!(at.elapsed() < TIMEOUT * 2, "the sidecar API was blocked");
    for stream in &mut held {
        assert!(closed_within(stream, TIMEOUT + Duration::from_secs(1)));
    }
}

#[test]
fn inj_20_a_changed_or_emptied_ca_bundle_is_restored_within_10s() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("restore");
    let mut controller = Process::spawn(
        BIN,
        &env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &kube.kubeconfig)]),
    );
    wait_status(
        controller.admin_addr(),
        "/readyz",
        200,
        Duration::from_secs(15),
    );
    let data = kube.secret();
    // The Secret holds base64 already, as does the `caBundle`.
    let encoded = data["ca.crt"].as_str().unwrap().to_string();
    wait_until(|| kube.ca_bundles().iter().all(|b| *b == encoded));

    kube.set_ca_bundle(0, "");
    kube.set_ca_bundle(2, "Zm9vYmFy");
    wait_until(|| kube.ca_bundles().iter().all(|b| *b == encoded));
    assert_eq!(kube.secret(), data, "no new certificate");
    assert!(kube.state.lock().unwrap().unknown.is_empty());
}

#[test]
fn rte_19_mtl_58_with_the_mesh_off_no_request_reaches_httproutes_and_pods() {
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let asked = |kube: &FakeKube| {
        let state = kube.state.lock().unwrap();
        let seen = |end: &str| state.seen.iter().any(|p| p.ends_with(end));
        let watched = ["/httproutes", "/services", "/pods"].map(seen);
        (watched, state.unknown.clone())
    };

    let off = FakeKube::start("rte19-off");
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("KUBECONFIG", &off.kubeconfig),
            ("MIMIC_MESH", "off"),
        ]),
    );
    wait_status(
        controller.admin_addr(),
        "/readyz",
        200,
        Duration::from_secs(15),
    );
    thread::sleep(Duration::from_secs(2));
    assert_eq!(asked(&off), ([false; 3], vec![]));
    drop(controller);

    let on = FakeKube::start("rte19-on");
    let mut controller = Process::spawn(
        BIN,
        &env(&[("MIMIC_VALKEY_URL", &url), ("KUBECONFIG", &on.kubeconfig)]),
    );
    wait_status(
        controller.admin_addr(),
        "/readyz",
        200,
        Duration::from_secs(15),
    );
    wait_until(|| asked(&on).0 == [true; 3]);
    assert_eq!(asked(&on).1, Vec::<String>::new());
}

/// A non-loopback address of the host: the one it would use to reach a remote peer.
fn host_address() -> std::net::IpAddr {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    // A UDP connect sends nothing: it only selects the route.
    socket
        .connect("192.0.2.1:9")
        .expect("the host has a route to a non-loopback address");
    socket.local_addr().unwrap().ip()
}

#[test]
fn ctl_13_the_read_api_refuses_a_non_loopback_peer_and_stops_on_sigterm() {
    let kube = FakeKube::start("ctl13");
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let ui = format!("0.0.0.0:{}", free_addr().port());
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("MIMIC_UI_ADDR", &ui),
            ("MIMIC_SHUTDOWN_GRACE", "2s"),
            ("KUBECONFIG", &kube.kubeconfig),
        ]),
    );
    let line = controller.wait_log(Duration::from_secs(10), |v| {
        v["message"] == "read api listening"
    });
    let bound: SocketAddr = line["addr"].as_str().unwrap().parse().unwrap();
    let host = SocketAddr::new(host_address(), bound.port());
    assert!(!host.ip().is_loopback(), "{host}");
    assert_eq!(http_get(host, "/v1/workloads").0, 403);
    assert_eq!(http_get(host, "/v1/workloads/shop/front/report").0, 403);
    // A loopback peer is past the check: an unsupported method is a 405, not a 403.
    let mut stream = TcpStream::connect(("127.0.0.1", bound.port())).unwrap();
    stream
        .write_all(b"DELETE /v1/workloads HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 405"), "{answer}");
    controller.terminate();
    assert!(controller.wait_exit(Duration::from_secs(3)).success());
}

fn wait_until(condition: impl Fn() -> bool) {
    wait_within(Duration::from_secs(10), condition);
}

fn wait_within(timeout: Duration, condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "not in {timeout:?}");
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn aex_04_an_invalid_environment_exits_2_before_listening_and_repeats_no_value() {
    for value in ["Prod_1", "a_b", "-a", "a-", &"a".repeat(64), "a.b"] {
        let (status, _, stderr) = run(
            BIN,
            &[],
            &env(&[
                ("MIMIC_VALKEY_URL", "redis://127.0.0.1:1"),
                ("MIMIC_ENVIRONMENT", value),
            ]),
        );
        assert_eq!(status.code(), Some(2), "MIMIC_ENVIRONMENT={value:?}");
        assert!(stderr.contains("MIMIC_ENVIRONMENT"), "{value:?}: {stderr}");
        // The reason names `a-z`, so `-a` and `a-` can only be checked in the quoted form of
        // `ConfigError::Invalid`; the other values must not appear at all.
        assert!(
            !stderr.contains(&format!("{value:?}")),
            "{value:?}: {stderr}"
        );
        if !matches!(value, "-a" | "a-") {
            assert!(!stderr.contains(value), "{value:?}: {stderr}");
        }
    }
}

/// The `source` of the file that a controller exports for a seeded asset.
fn exported_source(environment: Option<&str>) -> serde_json::Value {
    use sha2::{Digest, Sha256};

    let url = std::env::var("MIMIC_TEST_VALKEY_URL").expect("MIMIC_TEST_VALKEY_URL is set");
    let set = r#"{"authorities":{},"format":2}"#;
    let digest: String = Sha256::digest(set.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let ns = format!("aex04-{}", free_addr().port());
    let base = format!("mimic:v1:{{{ns}/pay}}");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut conn = redis::Client::open(url.as_str())
                .unwrap()
                .get_multiplexed_async_connection()
                .await
                .unwrap();
            let _: () = redis::cmd("SET")
                .arg(format!("{base}:asset:{digest}"))
                .arg(set)
                .query_async(&mut conn)
                .await
                .unwrap();
            let _: () = redis::cmd("ZADD")
                .arg(format!("{base}:assets"))
                .arg(1_765_274_400_123_u64)
                .arg(&digest)
                .query_async(&mut conn)
                .await
                .unwrap();
        });
    let kube = FakeKube::start("aex04");
    let mut vars = vec![
        ("MIMIC_VALKEY_URL", url.as_str()),
        ("KUBECONFIG", &kube.kubeconfig),
    ];
    vars.extend(environment.map(|e| ("MIMIC_ENVIRONMENT", e)));
    let mut controller = Process::spawn(BIN, &env(&vars));
    let line = controller.wait_log(Duration::from_secs(10), |v| {
        v["message"] == "read api listening"
    });
    let addr: SocketAddr = line["addr"].as_str().unwrap().parse().unwrap();
    // Ready: the `MimicWorkload` cache has listed, so the export is not refused (#727).
    wait_status(
        controller.admin_addr(),
        "/readyz",
        200,
        Duration::from_secs(15),
    );
    let (status, body) = http_get(addr, &format!("/v1/workloads/{ns}/pay/assets/{digest}"));
    assert_eq!(status, 200);
    serde_json::from_str::<serde_json::Value>(&body).unwrap()["source"].clone()
}

#[test]
fn aex_04_the_exported_source_has_the_environment_only_when_it_is_set() {
    let prod = exported_source(Some("prod"));
    assert_eq!(prod["environment"], "prod");
    assert_eq!(prod["pinned_at"], "2025-12-09T10:00:00.123Z");
    let none = exported_source(None);
    assert!(none.get("environment").is_none(), "{none}");
}

fn https_request(
    tls: &mut Tls,
    method: &str,
    path: &str,
    bearer_val: Option<&str>,
    body: &[u8],
) -> (u16, Vec<u8>) {
    let auth_line = bearer_val
        .map(|v| format!("Authorization: Bearer {v}\r\n"))
        .unwrap_or_default();
    write!(
        tls,
        "{method} {path} HTTP/1.1\r\nHost: mimic\r\nContent-Type: application/json\r\n{auth_line}Content-Length: {}\r\n\r\n",
        body.len()
    )
    .unwrap();
    tls.write_all(body).unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        tls.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let length = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut answer = vec![0; length];
    tls.read_exact(&mut answer).unwrap();
    (status, answer)
}

fn intermediate_payload(deployment: &str) -> Vec<u8> {
    use base64::Engine;
    use rcgen::PublicKeyData;
    let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    serde_json::to_vec(&serde_json::json!({
        "deployment": deployment,
        "public_key": base64::engine::general_purpose::STANDARD
            .encode(kp.subject_public_key_info()),
    }))
    .unwrap()
}

#[test]
fn vm_06_without_addr_binds_no_vm_listener_and_invalid_exits_2() {
    let (status, _, stderr) = run(
        BIN,
        &[],
        &env(&[
            ("MIMIC_VALKEY_URL", "redis://127.0.0.1:6379"),
            ("MIMIC_VM_API_ADDR", "nonsense"),
        ]),
    );
    assert_eq!(status.code(), Some(2));
    assert!(
        stderr.contains("MIMIC_VM_API_ADDR") && stderr.contains("nonsense"),
        "{stderr}"
    );

    for extra in [vec![], vec![("MIMIC_VM_API_ADDR", "")]] {
        let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
        let url = format!("redis://{}", valkey.addr);
        let kube = FakeKube::start("vm06none");
        let mut vars = vec![
            ("MIMIC_VALKEY_URL", url.as_str()),
            ("KUBECONFIG", &kube.kubeconfig),
        ];
        vars.extend(extra);
        let mut controller = Process::spawn(BIN, &env(&vars));
        let admin = controller.admin_addr();
        controller.wait_log(Duration::from_secs(10), |v| {
            v["message"] == "sidecar api listening"
        });
        wait_status(admin, "/readyz", 200, Duration::from_secs(15));
        assert!(
            controller
                .logs()
                .iter()
                .all(|v| v["message"] != "vm api listening"),
            "must not bind VM listener when MIMIC_VM_API_ADDR is unset/empty"
        );
        let (code, metrics) = http_get(admin, "/metrics");
        assert_eq!(code, 200);
        assert!(
            !metrics.contains("mimic_vm_api_requests_total"),
            "must not expose mimic_vm_api_requests_total without VM listener"
        );
    }
}

#[test]
fn vm_06_vm_listener_budgets_are_isolated_from_in_cluster_listener() {
    use base64::Engine;
    // 1. TokenReview budget isolation: 300 bad requests with rate=300 exhaust VM's per-source
    // TokenReview budget (401 -> 503) without affecting the in-cluster listener (200).
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("vm06review");
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("KUBECONFIG", &kube.kubeconfig),
            ("MIMIC_VM_API_ADDR", "127.0.0.1:0"),
            ("MIMIC_SIDECAR_API_RATE", "300"),
        ]),
    );
    let admin = controller.admin_addr();
    let mut addr_of = |message: &str| -> SocketAddr {
        let line = controller.wait_log(Duration::from_secs(10), |v| v["message"] == message);
        line["addr"].as_str().expect("addr field").parse().unwrap()
    };
    let api = addr_of("sidecar api listening");
    let vm_api = addr_of("vm api listening");
    assert_ne!(api, vm_api);
    wait_status(admin, "/readyz", 200, Duration::from_secs(15));
    let ca = base64::engine::general_purpose::STANDARD
        .decode(kube.secret()["ca.crt"].as_str().unwrap())
        .unwrap();

    let mut vm_conn = tls_client(vm_api, &ca);
    let (mut unauth, mut unavail) = (0usize, 0usize);
    for i in 0..300 {
        let bad = format!("no-such-cred-{i}");
        let (status, _) = https_request(
            &mut vm_conn,
            "POST",
            "/v1/tls/intermediate",
            Some(&bad),
            &[],
        );
        match status {
            401 => unauth += 1,
            503 => unavail += 1,
            other => panic!("unexpected VM status {other} at request {i}"),
        }
    }
    // SOURCE_BURST=10 plus SOURCE_PER_SECOND=2 refills over the duration of the 300 requests.
    assert!(unauth >= 10, "unauth={unauth}");
    assert!(unavail >= 1, "unavail={unavail}");
    let reviews_after_vm = kube.state.lock().unwrap().token_reviews;
    assert_eq!(reviews_after_vm, unauth as u64);

    // In-cluster listener still runs a TokenReview and answers 200 with no `root`.
    let mut api_conn = tls_client(api, &ca);
    let (status, body) = https_request(
        &mut api_conn,
        "POST",
        "/v1/tls/intermediate",
        Some("pod-pay-cred"),
        &intermediate_payload("pay"),
    );
    assert_eq!(status, 200);
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(parsed.get("certificate").is_some());
    assert!(parsed.get("root").is_none());
    assert_eq!(
        kube.state.lock().unwrap().token_reviews,
        reviews_after_vm + 1
    );

    let (code, metrics) = http_get(admin, "/metrics");
    assert_eq!(code, 200);
    assert!(metrics.contains("mimic_vm_api_requests_total"));
    assert!(metrics.contains(r#"endpoint="/v1/tls/intermediate",result="unauthenticated""#));
    assert!(metrics.contains(r#"endpoint="/v1/tls/intermediate",result="unavailable""#));
    assert!(
        !metrics.lines().any(|l| {
            l.starts_with("mimic_sidecar_api_requests_total{")
                && (l.contains(r#"result="unauthenticated""#)
                    || l.contains(r#"result="unavailable""#)
                    || l.contains(r#"result="rate_limited""#))
        }),
        "in-cluster counters must not change:\n{metrics}"
    );
    drop(controller);

    // 2. Rate-limit isolation: rate=2 triggers 429 on VM listener without touching in-cluster.
    let valkey2 = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url2 = format!("redis://{}", valkey2.addr);
    let kube2 = FakeKube::start("vm06rate");
    let mut controller2 = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url2),
            ("KUBECONFIG", &kube2.kubeconfig),
            ("MIMIC_VM_API_ADDR", "127.0.0.1:0"),
            ("MIMIC_SIDECAR_API_RATE", "2"),
        ]),
    );
    let admin2 = controller2.admin_addr();
    let mut addr_of2 = |message: &str| -> SocketAddr {
        let line = controller2.wait_log(Duration::from_secs(10), |v| v["message"] == message);
        line["addr"].as_str().expect("addr field").parse().unwrap()
    };
    let api2 = addr_of2("sidecar api listening");
    let vm_api2 = addr_of2("vm api listening");
    wait_status(admin2, "/readyz", 200, Duration::from_secs(15));
    let ca2 = base64::engine::general_purpose::STANDARD
        .decode(kube2.secret()["ca.crt"].as_str().unwrap())
        .unwrap();

    let mut vm_conn2 = tls_client(vm_api2, &ca2);
    let mut saw_429 = false;
    for i in 0..8 {
        let bad = format!("no-such-cred-rate-{i}");
        let (status, _) = https_request(
            &mut vm_conn2,
            "POST",
            "/v1/tls/intermediate",
            Some(&bad),
            &[],
        );
        if status == 429 {
            saw_429 = true;
        }
    }
    assert!(saw_429, "VM listener must return 429 when rate limit spent");

    let mut api_conn2 = tls_client(api2, &ca2);
    let (status, _) = https_request(
        &mut api_conn2,
        "POST",
        "/v1/tls/intermediate",
        Some("pod-pay-cred"),
        &intermediate_payload("pay"),
    );
    assert_eq!(status, 200);
    let (code, metrics2) = http_get(admin2, "/metrics");
    assert_eq!(code, 200);
    assert!(
        metrics2.lines().any(|l| {
            l.starts_with("mimic_vm_api_requests_total{") && l.contains(r#"result="rate_limited""#)
        }),
        "VM metrics must record rate_limited:\n{metrics2}"
    );
    assert!(
        !metrics2.lines().any(|l| {
            l.starts_with("mimic_sidecar_api_requests_total{")
                && l.contains(r#"result="rate_limited""#)
        }),
        "in-cluster metrics must not record rate_limited:\n{metrics2}"
    );
}

#[test]
fn vm_06_connection_cap_is_separate_from_in_cluster_listener() {
    const TIMEOUT: Duration = Duration::from_secs(1);
    let valkey = FakeValkey::start("127.0.0.1:0".parse().unwrap());
    let url = format!("redis://{}", valkey.addr);
    let kube = FakeKube::start("vm06conn");
    let mut controller = Process::spawn(
        BIN,
        &env(&[
            ("MIMIC_VALKEY_URL", &url),
            ("KUBECONFIG", &kube.kubeconfig),
            ("MIMIC_VM_API_ADDR", "127.0.0.1:0"),
            ("MIMIC_WEBHOOK_MAX_CONNECTIONS", "2"),
            ("MIMIC_WEBHOOK_REQUEST_TIMEOUT", "1s"),
        ]),
    );
    let mut addr_of = |message: &str| -> SocketAddr {
        let line = controller.wait_log(Duration::from_secs(10), |v| v["message"] == message);
        line["addr"].as_str().expect("addr field").parse().unwrap()
    };
    let api = addr_of("sidecar api listening");
    let vm_api = addr_of("vm api listening");
    assert_ne!(api, vm_api);

    // Fill VM listener's 2 connection slots; in-cluster listener must not be blocked.
    let started = std::time::Instant::now();
    let mut held = [
        TcpStream::connect(vm_api).unwrap(),
        TcpStream::connect(vm_api).unwrap(),
    ];
    thread::sleep(Duration::from_millis(100));
    let mut probe = TcpStream::connect(api).unwrap();
    assert!(closed_within(&mut probe, TIMEOUT + Duration::from_secs(1)));
    assert!(
        started.elapsed() < TIMEOUT * 2,
        "in-cluster listener was blocked by VM listener"
    );
    for stream in &mut held {
        assert!(closed_within(stream, TIMEOUT + Duration::from_secs(1)));
    }

    // And the other way round: full in-cluster listener must not block VM listener.
    let mut held_api = [
        TcpStream::connect(api).unwrap(),
        TcpStream::connect(api).unwrap(),
    ];
    thread::sleep(Duration::from_millis(100));
    let at = std::time::Instant::now();
    let mut vm_probe = TcpStream::connect(vm_api).unwrap();
    assert!(closed_within(
        &mut vm_probe,
        TIMEOUT + Duration::from_secs(1)
    ));
    assert!(
        at.elapsed() < TIMEOUT * 2,
        "VM listener was blocked by in-cluster listener"
    );
    for stream in &mut held_api {
        assert!(closed_within(stream, TIMEOUT + Duration::from_secs(1)));
    }
}

#[test]
fn dcp_12_ready_flag_probes_the_admin_listener() {
    mimic_runtime::testing::check_ready_flag(BIN);
}
