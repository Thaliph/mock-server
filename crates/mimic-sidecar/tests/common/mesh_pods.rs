//! Fake pods and a view for the load balancing tests (MSH-48 and after): local listeners that
//! stand for the pods of a Service, and a view that lists them.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::mesh::view::{Limits, View};
use mimic_sidecar::mesh::{MeshConfig, MeshState};

use super::{Answer, h2_client, h2_send};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What a fake pod counts.
#[derive(Clone, Default)]
pub struct Counts {
    pub requests: Arc<AtomicUsize>,
    pub accepted: Arc<AtomicUsize>,
    /// Connections open now.
    pub open: Arc<AtomicUsize>,
    /// Requests being served now.
    pub in_flight: Arc<AtomicUsize>,
    /// The most requests served at once.
    pub max_in_flight: Arc<AtomicUsize>,
    /// How long each request is held before it is answered, in milliseconds.
    pub delay_ms: Arc<AtomicU64>,
    /// When each request arrived, in order.
    pub arrivals: Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
    /// Every request the pod answered: its method and its whole body, in arrival order.
    pub seen: Arc<std::sync::Mutex<Vec<Seen>>>,
}

/// A request as a fake pod read it: its method and its whole body.
pub type Seen = (String, Vec<u8>);

/// A request being served: counted in `in_flight`, and in `max_in_flight`, until dropped.
pub struct InFlight(Arc<AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Counts {
    /// A request starts being served.
    pub fn enter(&self) -> InFlight {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        InFlight(self.in_flight.clone())
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    pub fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }

    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    pub fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    pub fn arrivals(&self) -> Vec<std::time::Instant> {
        self.arrivals.lock().unwrap().clone()
    }
}

pub struct Pod {
    pub addr: SocketAddr,
    pub counts: Counts,
}

struct OpenGuard(Arc<AtomicUsize>);

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn answer(
    name: String,
    counts: Counts,
    req: Request<hyper::body::Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    counts
        .arrivals
        .lock()
        .unwrap()
        .push(std::time::Instant::now());
    counts.requests.fetch_add(1, Ordering::SeqCst);
    let in_flight = counts.enter();
    let (parts, body) = req.into_parts();
    let body = body
        .collect()
        .await
        .map(|whole| whole.to_bytes().to_vec())
        .unwrap_or_default();
    counts
        .seen
        .lock()
        .unwrap()
        .push((parts.method.to_string(), body));
    let delay = counts.delay_ms.load(Ordering::SeqCst);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    drop(in_flight);
    Ok(Response::builder()
        .header("x-pod", name.as_str())
        .body(Full::new(Bytes::from(name)))
        .unwrap())
}

impl Pod {
    /// An HTTP/1 server answering with its own name.
    pub async fn http1(name: &str, delay_ms: u64) -> Pod {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counts = Counts::default();
        counts.delay_ms.store(delay_ms, Ordering::SeqCst);
        let (name, shared) = (name.to_string(), counts.clone());
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (name, counts) = (name.clone(), shared.clone());
                counts.accepted.fetch_add(1, Ordering::SeqCst);
                counts.open.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let _open = OpenGuard(counts.open.clone());
                    let service = service_fn(move |req| answer(name.clone(), counts.clone(), req));
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Pod { addr, counts }
    }

    /// An `h2c` server answering with its own name; `max_streams` is its
    /// `MAX_CONCURRENT_STREAMS`.
    pub async fn h2c(name: &str, delay_ms: u64, max_streams: Option<u32>) -> Pod {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counts = Counts::default();
        counts.delay_ms.store(delay_ms, Ordering::SeqCst);
        let (name, shared) = (name.to_string(), counts.clone());
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (name, counts) = (name.clone(), shared.clone());
                counts.accepted.fetch_add(1, Ordering::SeqCst);
                counts.open.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let _open = OpenGuard(counts.open.clone());
                    let service = service_fn(move |req| answer(name.clone(), counts.clone(), req));
                    let mut builder =
                        hyper::server::conn::http2::Builder::new(TokioExecutor::new());
                    builder.max_concurrent_streams(max_streams);
                    let _ = builder
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Pod { addr, counts }
    }
}

/// A server that reads request heads off the wire and answers each with `reply(head)`; the
/// bytes it received are kept as they came.
pub struct RawPod {
    pub addr: SocketAddr,
    pub received: Arc<std::sync::Mutex<Vec<u8>>>,
    pub counts: Counts,
}

impl RawPod {
    pub async fn start(reply: impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static) -> RawPod {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let counts = Counts::default();
        let reply = Arc::new(reply);
        let (log, shared) = (received.clone(), counts.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (log, counts, reply) = (log.clone(), shared.clone(), reply.clone());
                counts.accepted.fetch_add(1, Ordering::SeqCst);
                counts.open.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let _open = OpenGuard(counts.open.clone());
                    let mut pending = Vec::new();
                    let mut buf = [0u8; 8192];
                    loop {
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        log.lock().unwrap().extend_from_slice(&buf[..n]);
                        pending.extend_from_slice(&buf[..n]);
                        while let Some(p) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head: Vec<u8> = pending.drain(..p + 4).collect();
                            counts.requests.fetch_add(1, Ordering::SeqCst);
                            let answer = reply(&head);
                            if answer.is_empty() {
                                return;
                            }
                            if stream.write_all(&answer).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        RawPod {
            addr,
            received,
            counts,
        }
    }

    pub fn received(&self) -> Vec<u8> {
        self.received.lock().unwrap().clone()
    }
}

/// The ClusterIP and port the app dials in these tests: no one listens there, the
/// original destination is faked.
pub fn cluster_ip() -> SocketAddr {
    "127.0.0.1:80".parse().unwrap()
}

/// A view with the Service `shop/cart` on `cluster_ip()`, whose pods are `pods`.
pub fn view(pods: &[SocketAddr], slow_start_seconds: u32) -> View {
    view_text(pods, slow_start_seconds, true)
}

pub fn view_text(pods: &[SocketAddr], slow_start_seconds: u32, mesh: bool) -> View {
    view_on(cluster_ip(), pods, slow_start_seconds, mesh)
}

/// Like [`view`], with the Service on `cluster`.
pub fn view_on(
    cluster: SocketAddr,
    pods: &[SocketAddr],
    slow_start_seconds: u32,
    mesh: bool,
) -> View {
    let (ip, port) = (cluster.ip(), cluster.port());
    let endpoints: Vec<String> = pods
        .iter()
        .map(|p| format!(r#"{{"ip":"{}","port":{},"ready":true}}"#, p.ip(), p.port()))
        .collect();
    let services = if mesh {
        format!(
            r#""shop/cart":{{"endpoints":{{"{port}":[{}]}},"generations":{{}},"ips":["{ip}"],"policy":{{"circuitBreaker":{{"maxConnections":1024,"maxRequests":1024}},"faults":[],"loadBalancer":{{"slowStartSeconds":{slow_start_seconds}}},"outlierDetection":{{"baseEjectionSeconds":30,"consecutive5xx":0,"consecutiveFailures":5,"maxEjectionPercent":50}},"retries":3,"retryBudget":{{"minPerSecond":10,"percent":20,"windowSeconds":10}}}},"ports":{{"{port}":{{"targetPort":8080}}}}}}"#,
            endpoints.join(",")
        )
    } else {
        String::new()
    };
    let text = format!(
        r#"{{"cluster":"local","format":1,"generations":{{}},"mesh":{mesh},"mode":"none","services":{{{services}}}}}"#
    );
    View::from_json(&text, &Limits::default()).unwrap()
}

/// One Service of a view with its own policy (#446): `ports` are (Service port, pods).
pub struct Svc {
    pub key: &'static str,
    pub ip: &'static str,
    pub ports: Vec<(u16, Vec<SocketAddr>)>,
    pub retries: u32,
    pub percent: u32,
    pub min_per_second: u32,
    pub window: u32,
    /// The `faults` of the policy, a JSON array.
    pub faults: String,
    /// `maxRequests`, `maxConnections`.
    pub breaker: (u32, u32),
    /// `baseEjectionSeconds`, `consecutive5xx`, `consecutiveFailures`, `maxEjectionPercent`.
    pub outlier: (u32, u32, u32, u32),
    /// The routes of the Service, JSON objects separated by commas; none when empty.
    pub routes: String,
    /// No ClusterIP: `ips` is empty.
    pub headless: bool,
}

impl Svc {
    /// A Service of one port with the default policy (3 retries, 20 %, 10 per second, 10 s).
    pub fn new(key: &'static str, ip: &'static str, port: u16, pods: &[SocketAddr]) -> Svc {
        Svc {
            key,
            ip,
            ports: vec![(port, pods.to_vec())],
            retries: 3,
            percent: 20,
            min_per_second: 10,
            window: 10,
            faults: "[]".to_string(),
            breaker: (1024, 1024),
            outlier: (30, 0, 5, 50),
            routes: String::new(),
            headless: false,
        }
    }

    pub fn faults(mut self, faults: &str) -> Svc {
        self.faults = faults.to_string();
        self
    }

    pub fn breaker(mut self, max_requests: u32, max_connections: u32) -> Svc {
        self.breaker = (max_requests, max_connections);
        self
    }

    pub fn outlier(mut self, base: u32, fives: u32, failures: u32, percent: u32) -> Svc {
        self.outlier = (base, fives, failures, percent);
        self
    }

    /// `routes`: route objects, as the view writes them, separated by commas.
    pub fn routes(mut self, routes: &str) -> Svc {
        self.routes = routes.to_string();
        self
    }

    pub fn headless(mut self) -> Svc {
        self.headless = true;
        self
    }

    pub fn budget(mut self, percent: u32, min_per_second: u32, window: u32) -> Svc {
        (self.percent, self.min_per_second, self.window) = (percent, min_per_second, window);
        self
    }

    pub fn retries(mut self, retries: u32) -> Svc {
        self.retries = retries;
        self
    }

    /// Where the app dials a port of this Service.
    pub fn dst(&self, port: u16) -> SocketAddr {
        SocketAddr::new(self.ip.parse().unwrap(), port)
    }
}

/// A view of these Services, each with its policy.
pub fn view_services(services: &[Svc]) -> View {
    let mut entries = Vec::new();
    for s in services {
        let endpoints: Vec<String> = s
            .ports
            .iter()
            .map(|(port, pods)| {
                let list: Vec<String> = pods
                    .iter()
                    .map(|p| format!(r#"{{"ip":"{}","port":{},"ready":true}}"#, p.ip(), p.port()))
                    .collect();
                format!(r#""{port}":[{}]"#, list.join(","))
            })
            .collect();
        let ports: Vec<String> = s
            .ports
            .iter()
            .map(|(port, _)| format!(r#""{port}":{{"targetPort":8080}}"#))
            .collect();
        let ips = if s.headless {
            String::new()
        } else {
            format!("\"{}\"", s.ip)
        };
        let routes = if s.routes.is_empty() {
            String::new()
        } else {
            format!(r#","routes":[{}]"#, s.routes)
        };
        let (requests, connections) = s.breaker;
        let (base, fives, failures, percent) = s.outlier;
        entries.push(format!(
            r#""{}":{{"endpoints":{{{}}},"generations":{{}},"ips":[{ips}],"policy":{{"circuitBreaker":{{"maxConnections":{connections},"maxRequests":{requests}}},"faults":{},"loadBalancer":{{"slowStartSeconds":0}},"outlierDetection":{{"baseEjectionSeconds":{base},"consecutive5xx":{fives},"consecutiveFailures":{failures},"maxEjectionPercent":{percent}}},"retries":{},"retryBudget":{{"minPerSecond":{},"percent":{},"windowSeconds":{}}}}},"ports":{{{}}}{routes}}}"#,
            s.key,
            endpoints.join(","),
            s.faults,
            s.retries,
            s.min_per_second,
            s.percent,
            s.window,
            ports.join(",")
        ));
    }
    let text = format!(
        r#"{{"cluster":"local","format":1,"generations":{{}},"mesh":true,"mode":"none","services":{{{}}}}}"#,
        entries.join(",")
    );
    View::from_json(&text, &Limits::default()).unwrap()
}

/// A meshed state (`MIMIC_MESH=on`, seed 21) of the pod `pod`, holding no view, with
/// `configure` applied to its config first: the one builder of the tests' mesh states.
pub fn meshed(pod: Option<&str>, configure: impl FnOnce(&mut MeshConfig)) -> MeshState {
    let mut config = MeshConfig {
        enabled: true,
        seed: Some(21),
        pod: pod.map(str::to_string),
        ..MeshConfig::default()
    };
    configure(&mut config);
    MeshState::new(&config)
}

/// [`meshed`], holding the view of `services` (etag `"1-a"`).
pub fn mesh_state(services: &[Svc], configure: impl FnOnce(&mut MeshConfig)) -> MeshState {
    let state = meshed(None, configure);
    state.hold(view_services(services), "\"1-a\"");
    state
}

/// `stale_after` of a test whose first request needs a fresh view. The age runs from `hold`, so it
/// covers the set-up and that request: with 100 ms a busy runner found the view already stale at
/// the accept, relayed the connection as bytes, and the refusing `ClusterIP` closed it.
pub const STALE_AFTER: Duration = Duration::from_secs(1);
/// A sleep after which a view held under [`STALE_AFTER`] is stale.
pub const PAST_STALE: Duration = Duration::from_millis(1200);

/// A keep-alive HTTP/1 client over one connection.
pub struct H1Client {
    stream: tokio::net::TcpStream,
    pending: Vec<u8>,
}

impl H1Client {
    pub async fn connect(addr: SocketAddr) -> H1Client {
        H1Client {
            stream: tokio::net::TcpStream::connect(addr).await.unwrap(),
            pending: Vec::new(),
        }
    }

    pub async fn send(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
    }

    /// Reads one response: its head and its `content-length` body; `None` when the
    /// connection ends first.
    pub async fn read(&mut self) -> Option<(String, Vec<u8>)> {
        loop {
            if let Some(p) = self.pending.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.pending[..p]).into_owned();
                let length = head
                    .lines()
                    .find_map(|l| {
                        let (n, v) = l.split_once(':')?;
                        n.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if self.pending.len() >= p + 4 + length {
                    let body = self.pending[p + 4..p + 4 + length].to_vec();
                    self.pending.drain(..p + 4 + length);
                    return Some((head, body));
                }
            }
            let mut buf = vec![0u8; 16 * 1024];
            let read = tokio::time::timeout(Duration::from_secs(10), self.stream.read(&mut buf))
                .await
                .expect("a response in time");
            match read {
                Ok(n) if n > 0 => self.pending.extend_from_slice(&buf[..n]),
                _ => return None,
            }
        }
    }

    /// `GET path` and the body of the answer.
    pub async fn get(&mut self, path: &str) -> (String, String) {
        self.send(format!("GET {path} HTTP/1.1\r\nHost: cart.shop.svc:80\r\n\r\n").as_bytes())
            .await;
        let (head, body) = self.read().await.expect("an answer");
        (head, String::from_utf8_lossy(&body).into_owned())
    }
}

/// Sends `requests` `h2c` requests over one connection, `parallel` at a time, and returns the
/// body of each answer.
pub async fn h2c_calls(addr: SocketAddr, requests: usize, parallel: usize) -> Vec<String> {
    use http_body_util::BodyExt;
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (sender, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .handshake::<_, Full<Bytes>>(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let gate = Arc::new(tokio::sync::Semaphore::new(parallel));
    let mut tasks = Vec::new();
    for _ in 0..requests {
        let permit = gate.clone().acquire_owned().await.unwrap();
        let mut sender = sender.clone();
        tasks.push(tokio::spawn(async move {
            let request = Request::get("http://cart.shop.svc/")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let response = sender.send_request(request).await.expect("an answer");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            drop(permit);
            String::from_utf8_lossy(&body).into_owned()
        }));
    }
    let mut out = Vec::new();
    for t in tasks {
        out.push(t.await.unwrap());
    }
    out
}

impl H1Client {
    /// Reads `n` raw bytes (a tunnel's), after what the head reader already holds.
    pub async fn read_raw(&mut self, n: usize) -> Vec<u8> {
        while self.pending.len() < n {
            let mut buf = vec![0u8; 4096];
            let read = tokio::time::timeout(Duration::from_secs(10), self.stream.read(&mut buf))
                .await
                .expect("bytes in time")
                .unwrap();
            assert!(read > 0, "the connection ended");
            self.pending.extend_from_slice(&buf[..read]);
        }
        self.pending.drain(..n).collect()
    }
}

/// A TCP server that echoes what it reads and counts the connections it accepts.
pub struct EchoPod {
    pub addr: SocketAddr,
    pub accepted: Arc<AtomicUsize>,
    /// Everything read, in the order it came.
    pub received: Arc<std::sync::Mutex<Vec<u8>>>,
    /// Connections open now.
    pub open: Arc<AtomicUsize>,
}

impl EchoPod {
    pub async fn start() -> EchoPod {
        EchoPod::on(TcpListener::bind("127.0.0.1:0").await.unwrap(), false)
    }

    /// Reads what comes, then closes without answering.
    pub async fn closer() -> EchoPod {
        EchoPod::on(TcpListener::bind("127.0.0.1:0").await.unwrap(), true)
    }

    /// Serves on a listener that already exists (a revived pod).
    pub fn on(listener: TcpListener, close_after_read: bool) -> EchoPod {
        let addr = listener.local_addr().unwrap();
        let pod = EchoPod {
            addr,
            accepted: Arc::default(),
            received: Arc::default(),
            open: Arc::default(),
        };
        let (accepted, received, open) =
            (pod.accepted.clone(), pod.received.clone(), pod.open.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                accepted.fetch_add(1, Ordering::SeqCst);
                open.fetch_add(1, Ordering::SeqCst);
                let (received, open) = (received.clone(), open.clone());
                tokio::spawn(async move {
                    let _open = OpenGuard(open);
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        received.lock().unwrap().extend_from_slice(&buf[..n]);
                        if close_after_read || stream.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        pod
    }

    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    pub fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    pub fn received(&self) -> Vec<u8> {
        self.received.lock().unwrap().clone()
    }
}

/// An address whose accept queue is full, so that connecting to it hangs (neither accepted nor
/// refused). `revive` serves on it.
pub struct Blackhole {
    pub addr: SocketAddr,
    listener: TcpListener,
    _fill: Vec<tokio::net::TcpStream>,
}

impl Blackhole {
    pub async fn new() -> Blackhole {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut fill = Vec::new();
        for _ in 0..8 {
            match tokio::time::timeout(
                Duration::from_millis(150),
                tokio::net::TcpStream::connect(addr),
            )
            .await
            {
                Ok(Ok(stream)) => fill.push(stream),
                _ => break,
            }
        }
        Blackhole {
            addr,
            listener,
            _fill: fill,
        }
    }

    /// Starts accepting (what queued is served too).
    pub fn revive(self) -> EchoPod {
        EchoPod::on(self.listener, false)
    }
}

impl Blackhole {
    /// Starts answering HTTP requests with `name` (what queued is served too).
    pub fn revive_http(self, name: &'static str) -> Counts {
        let counts = Counts::default();
        let shared = counts.clone();
        let listener = self.listener;
        tokio::spawn(async move {
            let _keep = self._fill;
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let counts = shared.clone();
                counts.accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut pending = Vec::new();
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            return;
                        }
                        pending.extend_from_slice(&buf[..n]);
                        while let Some(p) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                            pending.drain(..p + 4);
                            counts.requests.fetch_add(1, Ordering::SeqCst);
                            let body = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{name}",
                                name.len()
                            );
                            if stream.write_all(body.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        counts
    }
}

/// An `h2c` request `method /p` with `body` through the sidecar, on a new connection: the
/// answer, or the error.
pub async fn h2_call(addr: SocketAddr, method: &str, body: Vec<u8>) -> Result<Answer, String> {
    h2_send(&mut h2_client(addr).await, method, "/p", &[], body).await
}

/// `method /p` with `body` on `client`: the head and the body of the answer.
pub async fn h1_request(client: &mut H1Client, method: &str, body: &[u8]) -> (String, Vec<u8>) {
    let mut request = format!(
        "{method} /p HTTP/1.1\r\nHost: cart.shop.svc\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(body);
    client.send(&request).await;
    client.read().await.expect("an answer")
}

/// `n` bytes that are not all alike.
pub fn payload(n: usize) -> Vec<u8> {
    (0..n).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

/// `mimic_mesh_retries_total` of `reason`, every backend.
pub fn retries(metrics: &str, reason: &str) -> f64 {
    super::metric(
        metrics,
        "mimic_mesh_retries_total{",
        &[&format!("reason=\"{reason}\"")],
    )
}

/// Not HTTP, not TLS, not the HTTP/2 preface; includes `NUL` bytes.
pub const BINARY: &[u8] = b"\x00\x01binary\xff\x00protocol-bytes";

/// Sends `bytes` on a new connection to `addr` and reads them back.
pub async fn echoed(addr: SocketAddr, bytes: &[u8]) -> Vec<u8> {
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    c.write_all(bytes).await.unwrap();
    let mut got = vec![0u8; bytes.len()];
    tokio::time::timeout(Duration::from_secs(5), c.read_exact(&mut got))
        .await
        .expect("an echo in time")
        .expect("an echo");
    got
}
