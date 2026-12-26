//! HTTPS listener of the webhook (spec §7.1): the serving certificate lives in a slot that can
//! be swapped without restarting the listener.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use hyper::server::conn::http1;
use hyper::service::{Service, service_fn};
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use rustls::ServerConfig;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::sync::PoisonError;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;

/// The serving certificate, empty until one is loaded.
#[derive(Debug)]
pub struct CertSlot {
    current: RwLock<Option<Arc<CertifiedKey>>>,
    /// The CA that signed the certificate, PEM: handed to sidecars (spec §7.1).
    ca: RwLock<Option<Arc<str>>>,
    ca_changes: watch::Sender<u64>,
}

impl Default for CertSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl CertSlot {
    pub fn new() -> CertSlot {
        CertSlot {
            current: RwLock::default(),
            ca: RwLock::default(),
            ca_changes: watch::channel(0).0,
        }
    }

    /// Loads (or replaces) the certificate chain and private key, both PEM.
    pub fn set_pem(&self, cert_pem: &[u8], key_pem: &[u8]) -> Result<(), String> {
        let chain = CertificateDer::pem_slice_iter(cert_pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("certificate: {e}"))?;
        if chain.is_empty() {
            return Err("certificate: no certificate found".into());
        }
        let key =
            PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| format!("private key: {e}"))?;
        let certified = CertifiedKey::from_der(chain, key, &provider())
            .map_err(|e| format!("certificate and key: {e}"))?;
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(certified));
        Ok(())
    }

    pub fn is_loaded(&self) -> bool {
        self.get().is_some()
    }

    /// Records the CA certificate (PEM) of the serving certificate.
    pub fn set_ca_pem(&self, ca_pem: &[u8]) {
        let next: Arc<str> = Arc::from(&*String::from_utf8_lossy(ca_pem));
        let changed = {
            let mut slot = self.ca.write().unwrap_or_else(PoisonError::into_inner);
            let changed = slot
                .as_ref()
                .is_none_or(|prev| prev.as_ref() != next.as_ref());
            if changed {
                *slot = Some(next);
            }
            changed
        };
        if changed {
            self.ca_changes.send_modify(|n| *n += 1);
        }
    }

    pub fn ca_pem(&self) -> Option<Arc<str>> {
        self.ca
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn ca_changes(&self) -> watch::Receiver<u64> {
        self.ca_changes.subscribe()
    }

    fn get(&self) -> Option<Arc<CertifiedKey>> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ResolvesServerCert for CertSlot {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.get()
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// How long a keep-alive connection may wait for its next request.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Bounds on what the listener lets clients hold (spec §7.1, INJ-19).
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Connections served at once.
    pub max_connections: usize,
    /// TLS handshake, then each request (headers and body).
    pub request_timeout: Duration,
    /// Keep-alive connection waiting for a next request.
    pub idle_timeout: Duration,
    /// At the stop, a kept-alive connection is not closed at once: it closes with its next answer
    /// (`connection: close`) or at its idle deadline (the webhook, HA-15).
    pub drain_kept_alive: bool,
}

/// Serves `router` over TLS on `listener` until `stop` resolves, then lets in-flight requests
/// finish for at most `grace`.
pub async fn serve(
    listener: TcpListener,
    slot: Arc<CertSlot>,
    router: Router,
    limits: Limits,
    grace: Duration,
    stop: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(std::io::Error::other)?
        .with_no_client_auth()
        .with_cert_resolver(slot);
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(config));

    let (stop_tx, stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        stop.await;
        tracing::info!(grace_ms = grace.as_millis() as u64, "shutdown started");
        let _ = stop_tx.send(true);
    });
    let mut connections = JoinSet::new();
    let mut stopped = stop_rx.clone();
    // A permit is taken before accepting: further clients wait in the accept backlog.
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    loop {
        let permit = tokio::select! {
            Ok(permit) = slots.clone().acquire_owned() => permit,
            _ = stopped.wait_for(|stop| *stop) => break,
        };
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = stopped.wait_for(|stop| *stop) => break,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                tracing::warn!(error = %e, "webhook accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        // Small writes must not wait for a delayed ACK (PRX-32).
        let _ = stream.set_nodelay(true);
        let (acceptor, router, stop) = (acceptor.clone(), router.clone(), stop_rx.clone());
        let slots = slots.clone();
        connections.spawn(async move {
            // The connection's slot: a held request can give it back (see [`Hold`]).
            let permit = Arc::new(Mutex::new(Some(permit)));
            connection(
                stream,
                peer.ip(),
                acceptor,
                router,
                limits,
                permit.clone(),
                slots,
                stop,
            )
            .await;
            drop(permit);
        });
    }
    drop(listener);
    let drained = tokio::time::timeout(grace, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!("grace period over, closing remaining webhook connections");
    }
    tracing::info!("shutdown complete");
    Ok(())
}

/// Where a connection is in its request cycle, for the deadlines of [`Limits`].
#[derive(Clone, Copy)]
enum Phase {
    /// Waiting for the first byte of a request since this instant.
    Idle(Instant),
    /// A request started (first byte read) at this instant and is not answered yet.
    Request(Instant),
    /// A request that is held on purpose (a long-poll): no deadline until it is answered.
    Held,
}

#[derive(Default)]
struct Cycle {
    phase: Mutex<Option<Phase>>,
    changed: Notify,
}

impl Cycle {
    fn set(&self, phase: Phase) {
        *self.phase.lock().unwrap_or_else(PoisonError::into_inner) = Some(phase);
        self.changed.notify_one();
    }

    fn get(&self) -> Option<Phase> {
        *self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Resolves when the connection overstays the deadline of its phase.
    async fn expired(&self, limits: Limits) {
        loop {
            let Some(phase) = self.get() else {
                return std::future::pending().await;
            };
            let deadline = match phase {
                Phase::Idle(since) => since + limits.idle_timeout,
                Phase::Request(since) => since + limits.request_timeout,
                Phase::Held => {
                    self.changed.notified().await;
                    continue;
                }
            };
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {
                    // The phase may have changed while sleeping: only the same one expires.
                    let unchanged = match (phase, self.get()) {
                        (Phase::Idle(a), Some(Phase::Idle(b))) => a == b,
                        (Phase::Request(a), Some(Phase::Request(b))) => a == b,
                        _ => false,
                    };
                    if unchanged {
                        return;
                    }
                }
                () = self.changed.notified() => {}
            }
        }
    }
}

/// The TLS stream, noting when the first byte of a request arrives.
struct Watched<S> {
    inner: S,
    cycle: Arc<Cycle>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        let started = matches!(polled, Poll::Ready(Ok(()))) && buf.filled().len() > before;
        if started && matches!(self.cycle.get(), Some(Phase::Idle(_))) {
            self.cycle.set(Phase::Request(Instant::now()));
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Handed to every request in its extensions. A handler that holds a request on purpose calls
/// [`Hold::start`] once the caller is authenticated and its own budget for held requests has
/// granted a share (the mesh long-poll, `MIMIC_SIDECAR_API_MAX_WATCHES`): until the request is
/// answered the connection counts neither against `Limits::max_connections` nor against the
/// request timeout. When the answer is ready the connection takes a slot again before it serves
/// another request, or is closed if the cap is full: a keep-alive connection never lives outside
/// the cap.
#[derive(Clone)]
pub struct Hold {
    cycle: Arc<Cycle>,
    permit: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
    released: Arc<std::sync::atomic::AtomicBool>,
}

impl Hold {
    pub fn start(&self) {
        self.cycle.set(Phase::Held);
        self.released
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Frees the slot of the connection for the next client.
        drop(
            self.permit
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }

    /// Tests: a hold on no connection.
    #[cfg(test)]
    pub fn detached() -> Hold {
        Hold {
            cycle: Arc::new(Cycle::default()),
            permit: Arc::new(Mutex::new(None)),
            released: Arc::default(),
        }
    }

    /// Tests: whether [`Hold::start`] ran.
    #[cfg(test)]
    pub fn started(&self) -> bool {
        self.released.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[allow(clippy::too_many_arguments)]
async fn connection(
    stream: TcpStream,
    peer: std::net::IpAddr,
    acceptor: TlsAcceptor,
    router: Router,
    limits: Limits,
    permit: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
    slots: Arc<Semaphore>,
    mut stop: watch::Receiver<bool>,
) {
    let handshake = tokio::time::timeout(limits.request_timeout, acceptor.accept(stream));
    let tls = match handshake.await {
        Ok(Ok(tls)) => tls,
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "webhook TLS handshake failed");
            return;
        }
        Err(_) => return,
    };
    let cycle = Arc::new(Cycle::default());
    // The first request is bounded by the request timeout; the idle timeout starts after a reply.
    cycle.set(Phase::Request(Instant::now()));
    let inner = TowerToHyperService::new(router);
    let service = service_fn({
        let cycle = cycle.clone();
        let stopping = stop.clone();
        move |mut request: hyper::Request<hyper::body::Incoming>| {
            let hold = Hold {
                cycle: cycle.clone(),
                permit: permit.clone(),
                released: Arc::default(),
            };
            request.extensions_mut().insert(hold.clone());
            let (permit, slots) = (permit.clone(), slots.clone());
            let stopping = stopping.clone();
            // The sidecar API limits by source; the other routes ignore it.
            request
                .extensions_mut()
                .insert(crate::sidecar_api::Peer(peer));
            let (answer, cycle) = (inner.call(request), cycle.clone());
            async move {
                let mut response = answer.await;
                cycle.set(Phase::Idle(Instant::now()));
                if limits.drain_kept_alive
                    && *stopping.borrow()
                    && let Ok(r) = &mut response
                {
                    r.headers_mut().insert(
                        hyper::header::CONNECTION,
                        hyper::header::HeaderValue::from_static("close"),
                    );
                }
                if hold.released.load(std::sync::atomic::Ordering::SeqCst) {
                    match slots.try_acquire_owned() {
                        Ok(slot) => {
                            *permit.lock().unwrap_or_else(PoisonError::into_inner) = Some(slot);
                        }
                        // The cap is full: this connection ends with its answer.
                        Err(_) => {
                            return response.map(|mut r| {
                                r.headers_mut().insert(
                                    hyper::header::CONNECTION,
                                    hyper::header::HeaderValue::from_static("close"),
                                );
                                r
                            });
                        }
                    }
                }
                response
            }
        }
    });
    let io = Watched {
        inner: tls,
        cycle: cycle.clone(),
    };
    let connection = http1::Builder::new().serve_connection(TokioIo::new(io), service);
    let mut connection = std::pin::pin!(connection);
    tokio::select! {
        result = connection.as_mut() => {
            if let Err(e) = result {
                tracing::debug!(error = %e, "webhook connection error");
            }
        }
        () = cycle.expired(limits) => {
            tracing::debug!("webhook connection closed: deadline passed");
        }
        () = async { let _ = stop.wait_for(|stop| *stop).await; } => {
            if limits.drain_kept_alive {
                // Closing now would lose a request that is on its way: the next answer says
                // `connection: close`, and an idle connection ends at its idle deadline (HA-15).
                tokio::select! {
                    _ = connection.as_mut() => {}
                    () = cycle.expired(limits) => {}
                }
            } else {
                connection.as_mut().graceful_shutdown();
                let _ = connection.await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::certs::{self, Decision, Stored};
    use axum::routing::get;
    use std::time::{Instant, SystemTime};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::TlsConnector;
    use tokio_rustls::client::TlsStream;

    const TIMEOUT: Duration = Duration::from_millis(500);
    const NAME: &str = "mimic.mimic-system.svc";

    struct Listener {
        addr: std::net::SocketAddr,
        connector: TlsConnector,
    }

    async fn start(max_connections: usize, idle_timeout: Duration) -> Listener {
        let router = Router::new().route("/ok", get(|| async { "ok" }));
        start_with(router, max_connections, idle_timeout).await
    }

    async fn start_with(
        router: Router,
        max_connections: usize,
        idle_timeout: Duration,
    ) -> Listener {
        let stored =
            certs::issue(&Stored::default(), Decision::NewCa, NAME, SystemTime::now()).unwrap();
        let slot = Arc::new(CertSlot::new());
        slot.set_pem(&stored.tls_crt, &stored.tls_key).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        for ca in CertificateDer::pem_slice_iter(&stored.ca_crt) {
            roots.add(ca.unwrap()).unwrap();
        }
        let client = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let limits = Limits {
            max_connections,
            request_timeout: TIMEOUT,
            idle_timeout,
            drain_kept_alive: false,
        };
        tokio::spawn(serve(
            listener,
            slot,
            router,
            limits,
            Duration::from_secs(1),
            std::future::pending(),
        ));
        Listener {
            addr,
            connector: TlsConnector::from(Arc::new(client)),
        }
    }

    type Server = tokio::task::JoinHandle<std::io::Result<()>>;

    /// A listener that stops when the sender is used, with a grace of 5 s.
    async fn start_stoppable(
        idle_timeout: Duration,
        drain_kept_alive: bool,
    ) -> (Listener, tokio::sync::oneshot::Sender<()>, Server) {
        let stored =
            certs::issue(&Stored::default(), Decision::NewCa, NAME, SystemTime::now()).unwrap();
        let slot = Arc::new(CertSlot::new());
        slot.set_pem(&stored.tls_crt, &stored.tls_key).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        for ca in CertificateDer::pem_slice_iter(&stored.ca_crt) {
            roots.add(ca.unwrap()).unwrap();
        }
        let client = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let limits = Limits {
            max_connections: 16,
            request_timeout: Duration::from_secs(5),
            idle_timeout,
            drain_kept_alive,
        };
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve(
            listener,
            slot,
            Router::new().route("/ok", get(|| async { "ok" })),
            limits,
            Duration::from_secs(5),
            async move {
                let _ = stopped.await;
            },
        ));
        let listener = Listener {
            addr,
            connector: TlsConnector::from(Arc::new(client)),
        };
        (listener, stop, server)
    }

    /// One request on a kept-alive connection; `None` when the connection gives no answer.
    async fn exchange(stream: &mut TlsStream<TcpStream>) -> Option<String> {
        stream
            .write_all(b"GET /ok HTTP/1.1\r\nhost: x\r\n\r\n")
            .await
            .ok()?;
        let mut buffer = [0; 512];
        let n = stream.read(&mut buffer).await.ok().filter(|n| *n > 0)?;
        Some(String::from_utf8_lossy(&buffer[..n]).to_ascii_lowercase())
    }

    #[tokio::test]
    async fn ha_15_no_request_of_a_kept_alive_connection_is_lost_at_the_stop() {
        let (server, stop, serving) = start_stoppable(Duration::from_secs(3), true).await;
        let mut clients = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let mut tls = server.tls().await;
            assert!(exchange(&mut tls).await.is_some());
            // Requests with short pauses, until an answer closes the connection. True: none lost.
            clients.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    match exchange(&mut tls).await {
                        Some(a) if a.contains("connection: close") => return true,
                        Some(a) if a.starts_with("http/1.1 200") => {}
                        _ => return false,
                    }
                }
            });
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.send(()).unwrap();
        let answered = tokio::time::timeout(Duration::from_secs(10), clients.join_all())
            .await
            .expect("every connection ends with its answer");
        let lost = answered.iter().filter(|ok| !**ok).count();
        assert_eq!(lost, 0, "requests lost at the stop");
        serving.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn ha_15_an_idle_connection_is_closed_at_its_idle_deadline_not_at_the_stop() {
        let idle = Duration::from_millis(1500);
        let (server, stop, serving) = start_stoppable(idle, true).await;
        let mut tls = server.tls().await;
        assert!(exchange(&mut tls).await.is_some());
        stop.send(()).unwrap();
        assert!(!closed_within(&mut tls, Duration::from_millis(600)).await);
        // No new connection is accepted (FND-05).
        assert!(TcpStream::connect(server.addr).await.is_err());
        assert!(closed_within(&mut tls, idle).await);
        // The listener ends with its last connection, well inside its grace of 5 s.
        let ended = tokio::time::timeout(Duration::from_secs(1), serving).await;
        assert!(ended.is_ok(), "the listener waited for the grace");
    }

    #[tokio::test]
    async fn ha_15_a_listener_without_the_drain_closes_an_idle_connection_at_the_stop() {
        let (server, stop, _serving) = start_stoppable(Duration::from_secs(60), false).await;
        let mut tls = server.tls().await;
        assert!(exchange(&mut tls).await.is_some());
        stop.send(()).unwrap();
        assert!(closed_within(&mut tls, MARGIN).await);
    }

    impl Listener {
        async fn tls(&self) -> TlsStream<TcpStream> {
            let tcp = TcpStream::connect(self.addr).await.unwrap();
            let name = NAME.to_string().try_into().unwrap();
            self.connector.connect(name, tcp).await.unwrap()
        }
    }

    /// True once the peer closes the connection (EOF or reset) within `within`.
    async fn closed_within(stream: &mut (impl AsyncReadExt + Unpin), within: Duration) -> bool {
        let mut buffer = [0; 256];
        let end = Instant::now() + within;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, stream.read(&mut buffer)).await {
                Err(_) => return false,
                Ok(Ok(0) | Err(_)) => return true,
                Ok(Ok(_)) => {}
            }
        }
    }

    const MARGIN: Duration = Duration::from_secs(1);

    async fn get_ok(stream: &mut TlsStream<TcpStream>) -> String {
        stream
            .write_all(b"GET /ok HTTP/1.1\r\nhost: x\r\n\r\n")
            .await
            .unwrap();
        let mut buffer = [0; 512];
        let n = stream.read(&mut buffer).await.unwrap();
        String::from_utf8_lossy(&buffer[..n]).into_owned()
    }

    #[tokio::test]
    async fn inj_19_a_client_that_never_starts_tls_is_closed_within_the_timeout() {
        let server = start(4, Duration::from_secs(60)).await;
        let mut tcp = TcpStream::connect(server.addr).await.unwrap();
        assert!(closed_within(&mut tcp, TIMEOUT + MARGIN).await);
    }

    #[tokio::test]
    async fn inj_19_tls_then_silence_is_closed_within_the_request_timeout() {
        let server = start(4, Duration::from_secs(60)).await;
        let mut tls = server.tls().await;
        let started = Instant::now();
        assert!(closed_within(&mut tls, TIMEOUT + MARGIN).await);
        assert!(started.elapsed() >= TIMEOUT - Duration::from_millis(100));
    }

    #[tokio::test]
    async fn inj_19_headers_sent_byte_by_byte_are_closed_within_the_timeout() {
        let server = start(4, Duration::from_secs(60)).await;
        let mut tls = server.tls().await;
        let started = Instant::now();
        for byte in b"GET /ok HTTP/1.1\r\nhost: x\r\nx-slow: ".iter().cycle() {
            if tls.write_all(&[*byte]).await.is_err() || started.elapsed() > TIMEOUT + MARGIN {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(closed_within(&mut tls, Duration::from_millis(200)).await);
        assert!(
            started.elapsed() < TIMEOUT + MARGIN,
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn inj_19_a_review_waits_for_a_free_slot_and_is_answered_within_twice_the_timeout() {
        let server = start(4, Duration::from_secs(60)).await;
        let mut stalled = Vec::new();
        for _ in 0..4 {
            stalled.push(TcpStream::connect(server.addr).await.unwrap());
        }
        let started = Instant::now();
        let mut tls = server.tls().await;
        assert!(get_ok(&mut tls).await.starts_with("HTTP/1.1 200"));
        assert!(started.elapsed() >= TIMEOUT / 2, "{:?}", started.elapsed());
        assert!(started.elapsed() < 2 * TIMEOUT + Duration::from_millis(500));
    }

    #[tokio::test]
    async fn inj_19_an_idle_keep_alive_connection_is_closed_after_the_idle_duration() {
        let idle = Duration::from_millis(1200);
        let server = start(4, idle).await;
        let mut tls = server.tls().await;
        assert!(get_ok(&mut tls).await.starts_with("HTTP/1.1 200"));
        let started = Instant::now();
        // Longer than the request timeout, shorter than the idle duration.
        assert!(!closed_within(&mut tls, TIMEOUT + Duration::from_millis(300)).await);
        assert!(closed_within(&mut tls, idle).await);
        assert!(started.elapsed() >= idle - Duration::from_millis(100));
    }

    #[tokio::test]
    async fn msh_23_a_held_request_counts_neither_against_the_cap_nor_the_request_timeout() {
        let router = Router::new().route("/ok", get(|| async { "ok" })).route(
            "/hold",
            get(|request: axum::extract::Request| async move {
                let hold = request.extensions().get::<Hold>().cloned().expect("a hold");
                hold.start();
                // Four times the request timeout.
                tokio::time::sleep(TIMEOUT * 3).await;
                "held"
            }),
        );
        let server = start_with(router, 1, Duration::from_secs(60)).await;
        let mut held = server.tls().await;
        held.write_all(b"GET /hold HTTP/1.1\r\nhost: x\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The only slot is free while it is held: a second connection is served at once.
        let started = Instant::now();
        let mut other = server.tls().await;
        assert!(get_ok(&mut other).await.starts_with("HTTP/1.1 200"));
        assert!(started.elapsed() < TIMEOUT, "{:?}", started.elapsed());
        drop(other);
        // The server sees the close, and the slot is free before the held request ends.
        tokio::time::sleep(Duration::from_millis(600)).await;
        // The held request outlives the request timeout and is answered.
        let mut buffer = [0; 512];
        let n = tokio::time::timeout(TIMEOUT * 6, held.read(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        let answer = String::from_utf8_lossy(&buffer[..n]).into_owned();
        assert!(
            answer.starts_with("HTTP/1.1 200") && answer.ends_with("held"),
            "{answer}"
        );
        // Answered with the cap full (the slot went to the next client the listener waits for):
        // the connection ends with its answer instead of living outside the cap.
        assert!(
            answer.to_ascii_lowercase().contains("connection: close"),
            "the answer does not close the connection"
        );
        assert!(closed_within(&mut held, MARGIN).await);
    }
}
