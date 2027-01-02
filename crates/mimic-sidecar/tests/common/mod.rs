//! Helpers shared by the in-process tests of the connection layer.
#![allow(dead_code)]

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

pub mod admission;
pub mod faults;
pub mod gateway_certs;
pub mod gateway_rig;
pub mod h2_frames;
pub mod mesh_pods;
pub mod mock_rig;
pub mod prx_corpus;
pub mod tls_rig;
pub mod trace;

use http_body_util::Full;
use hyper::body::Bytes;
use mimic_core::mesh::tls::TlsMode;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::listener::{Direction, OriginalDst, Shared, TunnelMetrics, spawn_listener};
use mimic_sidecar::mesh::certificate::CertificateState;
use mimic_sidecar::red::ProxyMetrics;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// With this variable (`off`, `permissive`), each inbound listener of these helpers has the receiver
/// of the mesh in that mode, as the sidecar of an injected pod, and [`side`] is the inbound side. CI
/// runs the suites of the connection layer again in the two modes (MTL-17).
const RECEIVER_VAR: &str = "MIMIC_TEST_MESH_RECEIVER";

fn receiver_mode() -> Option<TlsMode> {
    let value = std::env::var(RECEIVER_VAR).ok()?;
    Some(value.parse().expect(RECEIVER_VAR))
}

/// [`Shared::new`], with the receiver when the variable asks for it.
pub fn shared(bound: Vec<SocketAddr>, metrics: TunnelMetrics, dst: OriginalDst) -> Shared {
    let shared = Shared::new(bound, metrics, dst);
    match receiver_mode() {
        Some(mode) => shared
            .with_mesh_certificate(CertificateState::new(mode))
            .with_mesh_tls(mode),
        None => shared,
    }
}

/// The side of a test that is the same on both: outbound, or inbound with the receiver.
pub fn side() -> Direction {
    match receiver_mode() {
        Some(_) => Direction::Inbound,
        None => Direction::Outbound,
    }
}

/// `line`, a metric of the outbound side, on [`side`].
pub fn on_side(line: &str) -> String {
    line.replace(
        r#"direction="outbound""#,
        &format!(r#"direction="{}""#, side().as_str()),
    )
}

pub struct Fixture {
    pub addr: SocketAddr,
    pub metrics: Arc<Metrics>,
    pub shared: Arc<Shared>,
}

pub async fn fixture(
    direction: Direction,
    dst: impl Fn(SocketAddr) -> Option<SocketAddr> + Send + Sync + 'static,
) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    fixture_with(listener, direction, dst).await
}

pub async fn fixture_with(
    listener: TcpListener,
    direction: Direction,
    dst: impl Fn(SocketAddr) -> Option<SocketAddr> + Send + Sync + 'static,
) -> Fixture {
    fixture_budget(listener, direction, 50, dst).await
}

/// Like [`fixture`], with `max_authorities` distinct `authority` labels per metric.
pub async fn fixture_budget(
    listener: TcpListener,
    direction: Direction,
    max_authorities: usize,
    dst: impl Fn(SocketAddr) -> Option<SocketAddr> + Send + Sync + 'static,
) -> Fixture {
    let addr = listener.local_addr().unwrap();
    let mut metrics = Metrics::new("sidecar", "test");
    let tunnel_metrics = TunnelMetrics::register(&mut metrics);
    let original_dst: OriginalDst =
        Arc::new(move |_| dst(addr).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound)));
    let proxy = ProxyMetrics::register(&mut metrics, max_authorities);
    let shared =
        Arc::new(shared(vec![addr], tunnel_metrics, original_dst).with_proxy_metrics(proxy));
    spawn_listener(listener, direction, shared.clone());
    Fixture {
        addr,
        shared,
        metrics: Arc::new(metrics),
    }
}

/// Like [`fixture`], with `configure` applied to the shared state before it is used.
pub async fn fixture_configured(
    direction: Direction,
    dst: impl Fn(SocketAddr) -> Option<SocketAddr> + Send + Sync + 'static,
    configure: impl FnOnce(Shared) -> Shared,
) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut metrics = Metrics::new("sidecar", "test");
    let tunnel_metrics = TunnelMetrics::register(&mut metrics);
    let original_dst: OriginalDst =
        Arc::new(move |_| dst(addr).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound)));
    let proxy = ProxyMetrics::register(&mut metrics, 50);
    let shared = Arc::new(configure(
        shared(vec![addr], tunnel_metrics, original_dst).with_proxy_metrics(proxy),
    ));
    spawn_listener(listener, direction, shared.clone());
    Fixture {
        addr,
        shared,
        metrics: Arc::new(metrics),
    }
}

/// Like [`fixture`] with the exchanges handed to `discovery` (spec §6).
pub async fn fixture_discovery(
    direction: Direction,
    discovery: &mimic_sidecar::discovery::Discovery,
    dst: impl Fn(SocketAddr) -> Option<SocketAddr> + Send + Sync + 'static,
) -> Fixture {
    let listener = mimic_sidecar::listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut metrics = Metrics::new("sidecar", "test");
    let tunnel_metrics = TunnelMetrics::register(&mut metrics);
    let original_dst: OriginalDst =
        Arc::new(move |_| dst(addr).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound)));
    let proxy = ProxyMetrics::register(&mut metrics, 50);
    discovery.register(&mut metrics);
    let shared = Arc::new(
        shared(vec![addr], tunnel_metrics, original_dst)
            .with_proxy_metrics(proxy)
            .with_discovery(discovery.tap()),
    );
    spawn_listener(listener, direction, shared.clone());
    Fixture {
        addr,
        shared,
        metrics: Arc::new(metrics),
    }
}

/// An outbound listener whose original destination is `dst`, with the mesh `state` (its
/// metrics registered) and, when given, discovery.
pub async fn fixture_mesh(
    dst: SocketAddr,
    state: &mimic_sidecar::mesh::MeshState,
    discovery: Option<&mimic_sidecar::discovery::Discovery>,
) -> Fixture {
    fixture_mesh_dst(Arc::new(move |_| Ok(dst)), state, discovery).await
}

/// Like [`fixture_mesh`], with the original destination of each connection given by `dst`.
pub async fn fixture_mesh_dst(
    original_dst: OriginalDst,
    state: &mimic_sidecar::mesh::MeshState,
    discovery: Option<&mimic_sidecar::discovery::Discovery>,
) -> Fixture {
    fixture_mesh_on(Direction::Outbound, original_dst, state, discovery, |s| s).await
}

/// Like [`fixture_mesh_dst`], on the side `direction`, with `configure` applied to the shared
/// state before the listener starts.
pub async fn fixture_mesh_on(
    direction: Direction,
    original_dst: OriginalDst,
    state: &mimic_sidecar::mesh::MeshState,
    discovery: Option<&mimic_sidecar::discovery::Discovery>,
    configure: impl FnOnce(Shared) -> Shared,
) -> Fixture {
    // The sidecar's own bind (backlog 1024): bursts of connections are not reset.
    let listener = mimic_sidecar::listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut metrics = Metrics::new("sidecar", "test");
    let tunnel_metrics = TunnelMetrics::register(&mut metrics);
    let proxy = ProxyMetrics::register(&mut metrics, 50);
    state.register(&mut metrics);
    let mut shared = shared(vec![addr], tunnel_metrics, original_dst)
        .with_proxy_metrics(proxy)
        .with_mesh(state.clone());
    if let Some(discovery) = discovery {
        discovery.register(&mut metrics);
        shared = shared.with_discovery(discovery.tap());
    }
    let shared = Arc::new(configure(shared));
    spawn_listener(listener, direction, shared.clone());
    Fixture {
        addr,
        shared,
        metrics: Arc::new(metrics),
    }
}

pub async fn echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    addr
}

/// An address that refuses connections. The port stays bound (without `listen`) for the rest of
/// the test process: a dropped listener would free it for a parallel test to take.
pub async fn closed_port() -> SocketAddr {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = socket.local_addr().unwrap();
    std::mem::forget(socket);
    addr
}

pub async fn counted(metrics: &Metrics, line: &str) {
    for _ in 0..100 {
        if metrics.encode().contains(line) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("missing {line}:\n{}", metrics.encode());
}

pub async fn closed_by_peer(mut c: TcpStream) {
    let mut buf = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(5), c.read(&mut buf))
        .await
        .expect("closed in time")
        .unwrap_or(0);
    assert_eq!(n, 0);
}

/// Fails when a connection of this process polled a future again after its end: this panic ends the
/// task of the connection, and nothing else shows it. Call it once before the connections: the
/// result is the check.
pub fn no_poll_after_the_end() -> impl Fn() {
    static SEEN: std::sync::OnceLock<Arc<std::sync::Mutex<Vec<String>>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (hook, sink) = (std::panic::take_hook(), seen.clone());
        std::panic::set_hook(Box::new(move |info| {
            let what = info.to_string();
            if what.contains("resumed after completion") {
                sink.lock().unwrap().push(what);
            }
            hook(info);
        }));
        seen
    });
    || {
        // Not under the lock: the hook sees the panic of this assert too.
        let seen = seen.lock().unwrap().len();
        assert_eq!(seen, 0, "a finished future was polled again");
    }
}

/// Captures this thread's logs as the sidecar writes them (JSON lines). The test runtime is
/// single-threaded, so every task of the test logs here.
pub struct Logs {
    buf: Arc<std::sync::Mutex<Vec<u8>>>,
    _handle: mimic_runtime::logging::LogHandle,
    _guard: tracing::dispatcher::DefaultGuard,
}

struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);

impl io::Write for Sink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A dispatcher that lives as long as the process and writes nowhere (#1043). While `tracing`
/// knows one dispatcher at most, a callsite takes its state from the thread that uses it first.
/// A thread without a capture then disables it for all the tests. With this second dispatcher,
/// `tracing` asks all the dispatchers, thus a parallel test without a capture cannot take the
/// lines of another test.
fn keep_callsites() {
    static KEPT: std::sync::OnceLock<(tracing::Dispatch, mimic_runtime::logging::LogHandle)> =
        std::sync::OnceLock::new();
    KEPT.get_or_init(|| mimic_runtime::logging::build("info", io::sink()));
}

/// The lines of this thread from now on, until the value is dropped. A test that does not read
/// the lines does not need it.
pub fn capture_logs() -> Logs {
    keep_callsites();
    let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (dispatch, handle) = mimic_runtime::logging::build("info", Sink(buf.clone()));
    Logs {
        buf,
        _handle: handle,
        _guard: tracing::dispatcher::set_default(&dispatch),
    }
}

impl Logs {
    /// Waits until the log worker has written every line emitted so far. The worker thread
    /// drains its queue asynchronously and a loaded machine can starve it for a long time, so
    /// no sleep is long enough: a marker line is emitted and awaited, and the queue is in
    /// order. Fails if a line was dropped.
    pub async fn settled(&self) {
        static MARKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = format!(
            "log-sync-{}",
            MARKERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        tracing::info!(target: "sync", marker = %id, "log sync");
        for _ in 0..1000 {
            if self.text().contains(&id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(self.text().contains(&id), "the log worker did not catch up");
        assert_eq!(self._handle.dropped_lines(), 0, "log lines were dropped");
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned()
    }

    /// The lines so far that are JSON, parsed.
    pub fn json(&self) -> Vec<serde_json::Value> {
        self.text()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .collect()
    }

    /// The lines of `message`, once the log queue wrote them all ([`Logs::settled`]).
    pub async fn messages(&self, message: &str) -> Vec<serde_json::Value> {
        self.settled().await;
        self.json()
            .into_iter()
            .filter(|v| v["message"] == message)
            .collect()
    }

    /// The access lines so far, parsed.
    pub fn access(&self) -> Vec<serde_json::Value> {
        self.text()
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("every line is JSON"))
            .filter(|v| v["target"] == "access")
            .collect()
    }

    /// Waits for `n` access lines, lets stragglers arrive, and checks there are exactly `n`. A
    /// loaded CI runner can starve the log worker for seconds, so the wait is long, and
    /// `settled` (a marker line, written in order) replaces a fixed pause for stragglers.
    pub async fn access_exactly(&self, n: usize) -> Vec<serde_json::Value> {
        for _ in 0..500 {
            if self.access().len() >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.settled().await;
        let lines = self.access();
        assert_eq!(lines.len(), n, "access lines:\n{}", self.text());
        lines
    }
}

/// The sum of the samples of `name` whose line holds every one of `labels`.
pub fn metric(scrape: &str, name: &str, labels: &[&str]) -> f64 {
    scrape
        .lines()
        .filter(|l| l.starts_with(name) && labels.iter().all(|f| l.contains(f)))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

/// Waits (at most 5 s) until `cond` holds.
pub async fn until(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..500 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}");
}

/// Resident set size of `pid` (`VmRSS`), in bytes.
pub fn rss(pid: u32) -> u64 {
    status_bytes(pid, "VmRSS:")
}

/// Peak resident set size of `pid` (`VmHWM`), in bytes.
pub fn peak_rss(pid: u32) -> u64 {
    status_bytes(pid, "VmHWM:")
}

fn status_bytes(pid: u32, field: &str) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let kb: u64 = status
        .lines()
        .find_map(|l| l.strip_prefix(field))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .expect("a memory field of the status");
    kb * 1024
}

pub fn median(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    values[values.len() / 2]
}

pub type H2Sender = hyper::client::conn::http2::SendRequest<Full<Bytes>>;

/// An `h2c` client over one connection.
pub async fn h2_client(addr: SocketAddr) -> H2Sender {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (sender, connection) =
        hyper::client::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
            .handshake::<_, Full<Bytes>>(hyper_util::rt::TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(connection);
    sender
}

/// One answer as the client saw it.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    /// Every field, sorted.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// From just before the request was sent to the end of the body.
    pub elapsed: Duration,
}

impl Answer {
    /// The first value of the field `name`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn error(&self) -> Option<&str> {
        self.header("x-mimic-error")
    }
}

/// Sends `method path` (on `cart.shop.svc`) with `headers` and `body` on `sender` and reads the
/// whole answer, or the error; at most 10 s.
pub async fn h2_send(
    sender: &mut H2Sender,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Result<Answer, String> {
    use http_body_util::BodyExt;
    let mut request = hyper::Request::builder()
        .method(method)
        .uri(format!("http://cart.shop.svc{path}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Full::new(Bytes::from(body))).unwrap();
    let start = std::time::Instant::now();
    let (head, body) = tokio::time::timeout(Duration::from_secs(10), async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|e| format!("{e:?}"))?;
        let (head, body) = response.into_parts();
        let body = body.collect().await.map_err(|e| format!("{e:?}"))?;
        Ok::<_, String>((head, body.to_bytes().to_vec()))
    })
    .await
    .map_err(|_| "no answer in time".to_string())??;
    let mut headers: Vec<(String, String)> = head
        .headers
        .iter()
        .map(|(n, v)| {
            (
                n.to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    headers.sort();
    Ok(Answer {
        status: head.status.as_u16(),
        headers,
        body,
        elapsed: start.elapsed(),
    })
}

/// Reads to the end of the connection (at most 10 s): a reset is an error, a FIN gives the
/// bytes.
pub async fn read_all(c: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), c.read_to_end(&mut out))
        .await
        .expect("the end of the connection in time")?;
    Ok(out)
}

/// Closes `s` with a reset.
pub fn reset(s: TcpStream) {
    socket2::SockRef::from(&s)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
}
