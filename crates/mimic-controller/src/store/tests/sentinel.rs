//! HA-12: the controller follows the primary that the Sentinels name (#635, spec §7.3).
//!
//! The Sentinels and the failing primary are fake RESP servers. The "real Valkey" is the test
//! Valkey, behind a shim that swallows `AUTH` (the test Valkey has no password, the Sentinels
//! must still get the password).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::thread;

use mimic_runtime::config::Env;
use serde_json::Value;

use super::*;
use crate::valkey::{self, ValkeyMetrics};

/// A password that no log line or message may hold.
const CANARY: &str = "canary-valkey-pw-4c1e";

type Commands = Arc<Mutex<Vec<Vec<String>>>>;

/// A RESP server: `reply` answers each command, which is recorded.
struct Fake {
    addr: SocketAddr,
    commands: Commands,
}

impl Fake {
    fn start(reply: impl Fn(&[String]) -> Vec<u8> + Send + Sync + 'static) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fake = Fake {
            addr: listener.local_addr().unwrap(),
            commands: Commands::default(),
        };
        let (commands, reply) = (fake.commands.clone(), Arc::new(reply));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (commands, reply) = (commands.clone(), reply.clone());
                thread::spawn(move || {
                    let mut writer = stream.try_clone().unwrap();
                    let mut reader = BufReader::new(stream);
                    while let Some(command) = read_command(&mut reader) {
                        let answer = reply(&command);
                        commands.lock().unwrap().push(command);
                        if writer.write_all(&answer).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        fake
    }

    /// The `SENTINEL get-master-addr-by-name` commands received so far.
    fn asked(&self) -> usize {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.len() == 3 && c[0].eq_ignore_ascii_case("SENTINEL"))
            .count()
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

/// What a fake Sentinel answers to `get-master-addr-by-name`: set by the test.
type Primary = Arc<Mutex<(String, u16)>>;

fn sentinel(primary: &Primary) -> Fake {
    let primary = primary.clone();
    Fake::start(move |command| {
        if command[0].eq_ignore_ascii_case("SENTINEL") {
            let (host, port) = primary.lock().unwrap().clone();
            let port = port.to_string();
            format!(
                "*2\r\n${}\r\n{host}\r\n${}\r\n{port}\r\n",
                host.len(),
                port.len()
            )
            .into_bytes()
        } else {
            b"+OK\r\n".to_vec()
        }
    })
}

/// A primary that refuses each write: the fake of a node that became a replica.
fn read_only() -> Fake {
    Fake::start(|command| {
        let setup = ["AUTH", "HELLO", "CLIENT", "SELECT", "PING"];
        if setup.iter().any(|s| command[0].eq_ignore_ascii_case(s)) {
            b"+OK\r\n".to_vec()
        } else {
            b"-READONLY You can't write against a read only replica.\r\n".to_vec()
        }
    })
}

/// The test Valkey, behind a listener that answers the first `AUTH` itself and forwards the rest.
struct AuthShim {
    addr: SocketAddr,
    /// The connections of the controller to the shim.
    clients: Arc<Mutex<Vec<TcpStream>>>,
}

impl AuthShim {
    fn start() -> AuthShim {
        let url = valkey_url(None);
        let target = url.trim_start_matches("redis://").trim_end_matches('/');
        let target: SocketAddr = target.parse().expect("MIMIC_TEST_VALKEY_URL is host:port");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let shim = AuthShim {
            addr: listener.local_addr().unwrap(),
            clients: Arc::default(),
        };
        let clients = shim.clients.clone();
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let clients = clients.clone();
                thread::spawn(move || {
                    let server = TcpStream::connect(target).unwrap();
                    clients.lock().unwrap().push(client.try_clone().unwrap());
                    let mut reader = BufReader::new(client.try_clone().unwrap());
                    let mut to_client = client.try_clone().unwrap();
                    let mut to_server = server.try_clone().unwrap();
                    match read_command(&mut reader) {
                        Some(c) if c[0].eq_ignore_ascii_case("AUTH") => {
                            to_client.write_all(b"+OK\r\n").unwrap();
                        }
                        _ => return,
                    }
                    let mut from_server = server;
                    let down = thread::spawn(move || {
                        let _ = std::io::copy(&mut from_server, &mut to_client);
                        let _ = to_client.shutdown(Shutdown::Both);
                    });
                    let _ = std::io::copy(&mut reader, &mut to_server);
                    let _ = to_server.shutdown(Shutdown::Both);
                    let _ = down.join();
                });
            }
        });
        shim
    }

    /// Closes the connections of the controller (the test Valkey is shared with other tests, so
    /// no `CLIENT KILL TYPE normal`; the test Valkey runs in a container, so no `CLIENT KILL
    /// ADDR` either: the shim closes both ends).
    async fn kill(&self) {
        for client in std::mem::take(&mut *self.clients.lock().unwrap()) {
            let _ = client.shutdown(Shutdown::Both);
        }
    }
}

fn fields(capture: &crate::webhook::tests::Capture, message: &str) -> Vec<Value> {
    String::from_utf8(capture.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["message"] == message)
        .collect()
}

async fn push_n(store: &Arc<Store>, ns: &str, seq: u64) -> Result<Outcome, StoreError> {
    store
        .push(ns, "front", push_of("p", Some(seq), &[("/a", 200)]))
        .await
}

/// Pushes until one is applied (a dead connection fails the push that finds it out).
async fn push_until_applied(store: &Arc<Store>, ns: &str, seq: &mut u64) {
    for _ in 0..4 {
        *seq += 1;
        if push_n(store, ns, *seq).await == Ok(Outcome::Applied) {
            return;
        }
    }
    panic!("no push was applied after four tries");
}

async fn wait_gauge(metrics: &Metrics, want: &str) {
    for _ in 0..60 {
        if metrics
            .encode()
            .lines()
            .any(|l| l == format!("mimic_valkey_up {want}"))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("mimic_valkey_up is not {want}");
}

#[tokio::test]
async fn ha_12_the_controller_follows_the_primary_that_the_sentinels_name() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let shim = AuthShim::start();
    let primary: Primary = Arc::new(Mutex::new(("127.0.0.1".into(), shim.addr.port())));
    let (first, second) = (sentinel(&primary), sentinel(&primary));
    let env = Env::from_pairs([
        (
            "MIMIC_VALKEY_SENTINELS".to_string(),
            format!(
                "127.0.0.1:{},localhost:{}",
                first.addr.port(),
                second.addr.port()
            ),
        ),
        ("MIMIC_VALKEY_PASSWORD".to_string(), CANARY.to_string()),
    ]);
    let connector = valkey::connector_from_env(&env).expect("a valid configuration");
    let mut metrics = Metrics::new("controller", "test");
    let store_metrics = StoreMetrics::register(metrics.registry_mut());
    let store = Store::new(
        connector.clone(),
        config(Duration::from_secs(3600)),
        store_metrics,
    );
    valkey::spawn_health(connector, ValkeyMetrics::register(metrics.registry_mut()));
    let ns = unique("ha12");
    let mut seq = 0;

    // 1. Both name the Valkey: a push is applied, and the Sentinel saw AUTH first.
    push_until_applied(&store, &ns, &mut seq).await;
    let received = first.commands.lock().unwrap().clone();
    assert!(
        received[0][0].eq_ignore_ascii_case("AUTH") && received[0].last().unwrap() == CANARY,
        "the first command to the Sentinel is not AUTH with the password"
    );
    assert!(first.asked() >= 1);
    wait_gauge(&metrics, "1").await;

    // 2. The name changes to `localhost` and the connections close: it asks again.
    *primary.lock().unwrap() = ("localhost".into(), shim.addr.port());
    let before = first.asked();
    shim.kill().await;
    push_until_applied(&store, &ns, &mut seq).await;
    assert!(first.asked() > before, "the Sentinel was not asked again");

    // 3. A host that is not a Sentinel host is refused and never connected to.
    *primary.lock().unwrap() = ("192.0.2.1".into(), shim.addr.port());
    shim.kill().await;
    let started = std::time::Instant::now();
    for _ in 0..4 {
        seq += 1;
        assert_eq!(push_n(&store, &ns, seq).await, Err(StoreError::Unavailable));
    }
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "a connect to the refused host was tried"
    );
    let refused = fields(&capture, "valkey primary refused");
    assert_eq!(refused.len(), 1, "one WARN for the streak");
    assert_eq!(refused[0]["level"], "WARN");
    assert_eq!(refused[0]["host"], "192.0.2.1");
    assert_eq!(fields(&capture, "valkey connection failed").len(), 0);
    wait_gauge(&metrics, "0").await;

    // 4. A primary that answers `-READONLY`: the connection is dropped, the Sentinels are asked
    // again, and the next push is applied where they point.
    let readonly = read_only();
    *primary.lock().unwrap() = ("127.0.0.1".into(), readonly.addr.port());
    seq += 1;
    assert_eq!(push_n(&store, &ns, seq).await, Err(StoreError::Unavailable));
    assert!(
        store.connection.lock().await.is_none(),
        "a READONLY reply kept the connection"
    );
    *primary.lock().unwrap() = ("127.0.0.1".into(), shim.addr.port());
    let before = first.asked();
    push_until_applied(&store, &ns, &mut seq).await;
    assert!(first.asked() > before, "the Sentinels were not asked again");
    wait_gauge(&metrics, "1").await;

    // The password is in no log line.
    let lines = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(!lines.contains(CANARY), "the password is in a log line");
}

/// A Sentinel that announces a bulk string of a billion bytes and streams until the controller
/// closes the connection. Returns its address and the bytes it wrote.
fn streaming_sentinel() -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let written = Arc::new(AtomicUsize::new(0));
    let sent = written.clone();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let sent = sent.clone();
            thread::spawn(move || {
                let mut header = BufReader::new(stream.try_clone().unwrap());
                let _ = read_command(&mut header);
                if stream.write_all(b"*2\r\n$1000000000\r\n").is_err() {
                    return;
                }
                let chunk = [b'x'; 16 * 1024];
                while stream.write_all(&chunk).is_ok() {
                    sent.fetch_add(chunk.len(), Ordering::Relaxed);
                }
            });
        }
    });
    (addr, written)
}

/// The connector of two Sentinels on `127.0.0.1` and `localhost`.
fn connector_of(first: SocketAddr, second: SocketAddr) -> valkey::Connector {
    let env = Env::from_pairs([(
        "MIMIC_VALKEY_SENTINELS".to_string(),
        format!("127.0.0.1:{},localhost:{}", first.port(), second.port()),
    )]);
    valkey::connector_from_env(&env).expect("a valid configuration")
}

#[tokio::test]
async fn ha_12_a_sentinel_that_streams_a_huge_reply_fails_within_a_byte_budget() {
    let primary = read_only();
    let named: Primary = Arc::new(Mutex::new(("127.0.0.1".into(), primary.addr.port())));
    let good = sentinel(&named);
    let (hostile, written) = streaming_sentinel();
    let connector = connector_of(hostile, good.addr);

    let started = std::time::Instant::now();
    let config = redis::AsyncConnectionConfig::new();
    assert!(
        connector.connect(&config).await.is_ok(),
        "the second Sentinel was not used"
    );
    // The unbounded reader waits for the 700 ms timeout of the Sentinel.
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the reply of the first Sentinel was read past its budget"
    );
    assert_eq!(good.asked(), 1);
    // The controller closed the connection, so the stream ends (each write fails).
    thread::sleep(Duration::from_millis(300));
    let before = written.load(std::sync::atomic::Ordering::Relaxed);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(before, written.load(std::sync::atomic::Ordering::Relaxed));
}

#[tokio::test]
async fn ha_12_a_complete_sentinel_reply_over_1_kib_is_a_failure_of_that_sentinel() {
    let primary = read_only();
    let named: Primary = Arc::new(Mutex::new(("127.0.0.1".into(), primary.addr.port())));
    let good = sentinel(&named);
    // A well-formed answer whose host is 2000 bytes long.
    let long = "h".repeat(2000);
    let big: Primary = Arc::new(Mutex::new((long, primary.addr.port())));
    let big = sentinel(&big);
    let connector = connector_of(big.addr, good.addr);
    let config = redis::AsyncConnectionConfig::new();
    assert!(
        connector.connect(&config).await.is_ok(),
        "the oversized reply was not a failure of its Sentinel"
    );
    assert_eq!(big.asked(), 1);
    assert_eq!(good.asked(), 1);
}

#[tokio::test]
async fn ha_12_the_health_check_goes_to_the_primary_and_a_replica_or_a_readonly_reply_is_down() {
    // What `ROLE` answers: 0 a primary, 1 a replica, 2 a `-READONLY` error.
    let role = Arc::new(std::sync::atomic::AtomicU8::new(1));
    let mode = role.clone();
    let node = Fake::start(move |command| {
        if command[0].eq_ignore_ascii_case("PING") {
            b"+PONG\r\n".to_vec()
        } else if command[0].eq_ignore_ascii_case("ROLE") {
            match mode.load(std::sync::atomic::Ordering::Relaxed) {
                0 => b"*3\r\n$6\r\nmaster\r\n:0\r\n*0\r\n".to_vec(),
                1 => b"*5\r\n$5\r\nslave\r\n$9\r\n127.0.0.1\r\n:6379\r\n$9\r\nconnected\r\n:0\r\n"
                    .to_vec(),
                _ => b"-READONLY You can't write against a read only replica.\r\n".to_vec(),
            }
        } else {
            b"+OK\r\n".to_vec()
        }
    });
    let named: Primary = Arc::new(Mutex::new(("127.0.0.1".into(), node.addr.port())));
    let sentinel = sentinel(&named);
    let env = Env::from_pairs([(
        "MIMIC_VALKEY_SENTINELS".to_string(),
        format!("127.0.0.1:{}", sentinel.addr.port()),
    )]);
    let mut metrics = Metrics::new("controller", "test");
    valkey::spawn_health(
        valkey::connector_from_env(&env).expect("a valid configuration"),
        ValkeyMetrics::register(metrics.registry_mut()),
    );
    // The node answers `PING`, but the Sentinels named a replica: down.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    wait_gauge(&metrics, "0").await;
    assert!(
        sentinel.asked() >= 1,
        "the health check did not ask the Sentinels"
    );
    role.store(2, std::sync::atomic::Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    wait_gauge(&metrics, "0").await;
    // The node became the primary: up within 3 s.
    role.store(0, std::sync::atomic::Ordering::Relaxed);
    wait_gauge(&metrics, "1").await;
    // And a replica again: down.
    role.store(1, std::sync::atomic::Ordering::Relaxed);
    wait_gauge(&metrics, "0").await;
}
