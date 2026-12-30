//! The listeners of the gateway role (spec §7.10): the bind, one accept loop per socket under a
//! single cap, the timers of each connection's phase, and the drain at `SIGTERM`. Every request
//! is answered `404` `x-mimic-error: no-route`, its body not read.

use std::fmt;
use std::future::{Future, pending};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use mimic_core::mesh::head::{Reader, Stop};
use mimic_core::mesh::reason::Reason;
use mimic_core::proxy::H2_PREFACE;
use mimic_core::proxy::http1::Reason as Http1Reason;
use mimic_runtime::admin::Readiness;
use prometheus_client::metrics::gauge::Gauge;
use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;

use super::config::GatewayConfig;
use super::idle::{ConnIdle, IdleReg};
use super::resets::ResetBudget;
use super::state::GatewayState;
use super::tls::{HandshakeErr, TlsState};
use crate::exchange::{self, Ctx, RequestCount};
use crate::listener::{self, Direction};
use crate::mesh::{Gate, Progress, Protocol, REFUSAL_LINGER, REFUSED};
use crate::transport::Stream;

const ACCEPT_RETRY: Duration = Duration::from_millis(100);
const ACCEPT_LOG_INTERVAL: Duration = Duration::from_secs(1);
/// Time given to the connections to close once the grace is over: dropping them is immediate.
const ABORT_WAIT: Duration = Duration::from_millis(200);
/// Most bytes of a request head (and of hyper's read buffer).
const MAX_HEAD: usize = 64 * 1024;
const HEAD_TOO_LARGE_REFUSED: &[u8] = b"HTTP/1.1 431 Request Header Fields Too Large\r\nx-mimic-error: invalid-request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
/// Streams of one HTTP/2 connection, so its share of the in-flight cap: the client keeps the
/// others, and no waiting stream holds the connection window (§7.10 "Routing reserve", #765).
const H2_STREAMS: u32 = 8;
/// Largest HTTP/2 head, less than [`MAX_HEAD`]: `h2` can hold one more head than the streams do,
/// while it reads it (`GW-152`).
const H2_HEADER_LIST: u32 = 48 * 1024;
/// The connection and stream windows: the protocol's initial 64 KiB, not hyper's 1 MiB, so that a
/// stream holds at most that much unread data (the memory budget, §7.10).
const H2_WINDOW: u32 = 65_535;
/// Most memory of the heads in progress on one HTTP/2 connection, as [`head_memory`] estimates it
/// (`GW-152`). [`MAX_HEAD`] is not enough: short field lines use several times their bytes. A head
/// that `h2` still reads is not in it: it has no request yet, and the budget keeps room for one.
const H2_HEADS_MEMORY: usize = 80 * 1024;
const H2_SEND_BUF: usize = 16 * 1024;
const H2_PENDING_ACCEPT_RESETS: usize = 20;
const H2_LOCAL_ERROR_RESETS: usize = 1024;
/// Kernel receive and send buffer targets set before `listen` (and defensively on accept) so
/// Linux locks autotuning off and bounds `sk_rcvbuf`/`sk_sndbuf` at ~32 KiB each (spec §7.10).
const SOCKET_RCVBUF: usize = 16 * 1024;
const SOCKET_SNDBUF: usize = 16 * 1024;

/// A port that could not be bound.
#[derive(Debug)]
pub struct BindError {
    pub port: u16,
    pub addr: SocketAddr,
    pub source: io::Error,
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bind gateway listener {}: {}", self.addr, self.source)
    }
}

impl std::error::Error for BindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Grace given to `MeshBody::poll_frame` on HTTP/2 before the connection driver aborts a
/// stalled stream whose client stopped reading (`GW-58`).
const H2_IDLE_GRACE: Duration = Duration::from_millis(50);

/// State shared by the listeners and the connections of the role.
pub struct Gateway {
    config: GatewayConfig,
    state: GatewayState,
    tls: TlsState,
    /// Set once the last socket is bound.
    bound: AtomicBool,
    /// Set at [`Gateway::mark_stopping`] or [`Gateway::shutdown`].
    stopping: AtomicBool,
    /// One permit per connection served at once, over all listeners.
    slots: Arc<Semaphore>,
    /// Routing concurrency reserve across all listeners (`GW-58`, `MIMIC_MAX_CONNECTIONS`).
    in_flight: Arc<Semaphore>,
    active: watch::Sender<usize>,
    stop: watch::Sender<bool>,
    abort: watch::Sender<bool>,
    #[cfg(test)]
    sockets: std::sync::Mutex<Vec<crate::transport::Socket>>,
}

/// Counts a connection as active until dropped, and holds its slot under the cap.
struct Active {
    active: watch::Sender<usize>,
    gauge: Gauge,
    #[allow(dead_code)]
    slot: OwnedSemaphorePermit,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.active.send_modify(|n| *n -= 1);
        self.gauge.dec();
    }
}

impl Gateway {
    pub fn new(config: GatewayConfig) -> Arc<Gateway> {
        let state = GatewayState::new(&config);
        Arc::new(Gateway {
            slots: Arc::new(Semaphore::new(config.max_connections)),
            in_flight: Arc::new(Semaphore::new(config.max_connections)),
            state,
            tls: TlsState::new(),
            config,
            bound: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            active: watch::channel(0).0,
            stop: watch::channel(false).0,
            abort: watch::channel(false).0,
            #[cfg(test)]
            sockets: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub fn state(&self) -> &GatewayState {
        &self.state
    }

    #[doc(hidden)]
    pub fn set_cert_wrapper(&self, wrapper: super::tls::CertWrapper) {
        self.tls.set_cert_wrapper(wrapper);
    }

    #[doc(hidden)]
    pub fn handshake_peak_turns(&self) -> usize {
        self.tls.peak_turns()
    }

    pub(crate) fn in_flight(&self) -> &Arc<Semaphore> {
        &self.in_flight
    }

    pub(crate) fn stream_idle_timeout(&self) -> Duration {
        self.config.stream_idle_timeout
    }

    /// Marks the process unready (`/readyz` 503) at `SIGTERM` while listeners keep accepting for
    /// `MIMIC_GATEWAY_DRAIN_DELAY` (`GW-60`).
    pub fn mark_stopping(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    pub(crate) fn is_closed(&self) -> bool {
        *self.stop.borrow()
    }

    /// Binds `0.0.0.0:<port>`, then `[::]:<port>` when `ipv6`, for each port in order.
    pub fn bind(&self, ipv6: bool) -> Result<Vec<(TcpListener, SocketAddr)>, BindError> {
        let mut bound = Vec::new();
        for &port in &self.config.ports {
            let v4 = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port);
            let v6 = SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port);
            for addr in std::iter::once(v4).chain(ipv6.then_some(v6)) {
                let error = |source| BindError { port, addr, source };
                let listener = listener::bind_with_buffers(addr, SOCKET_RCVBUF, SOCKET_SNDBUF)
                    .map_err(error)?;
                let local = listener.local_addr().map_err(error)?;
                tracing::info!(addr = %local, "gateway listening");
                bound.push((listener, local));
            }
        }
        self.bound.store(true, Ordering::Release);
        Ok(bound)
    }

    /// `/readyz`: `Ok` once every socket is bound and (when following a controller) a view is
    /// held, until the shutdown.
    pub fn readiness(self: &Arc<Self>) -> Readiness {
        let gateway = self.clone();
        Readiness::new(move || {
            let ready = if gateway.stopping.load(Ordering::Acquire) {
                Err("shutting down".to_string())
            } else if !gateway.bound.load(Ordering::Acquire) {
                Err("listeners not bound".to_string())
            } else {
                gateway.state.ready()
            };
            async move { ready }
        })
    }

    /// Accepts connections on each listener until [`Gateway::shutdown`].
    pub fn spawn(self: &Arc<Self>, listeners: Vec<(TcpListener, SocketAddr)>) {
        for (listener, addr) in listeners {
            tokio::spawn(accept_loop(self.clone(), listener, addr));
        }
    }

    /// Starts the shutdown: readiness fails, the accept loops end and drop their listeners, the
    /// connections close once their requests are answered.
    pub fn shutdown(&self) {
        self.state.stop();
        self.stopping.store(true, Ordering::Release);
        self.stop.send_replace(true);
    }

    /// Waits at most `grace` for the connections to end, then drops the ones left.
    pub async fn drain(&self, grace: Duration) {
        let mut active = self.active.subscribe();
        if tokio::time::timeout(grace, active.wait_for(|n| *n == 0))
            .await
            .is_ok()
        {
            return;
        }
        let connections = *active.borrow();
        self.abort.send_replace(true);
        tracing::warn!(connections, "grace period over");
        let _ = tokio::time::timeout(ABORT_WAIT, active.wait_for(|n| *n == 0)).await;
    }

    fn track(&self, slot: OwnedSemaphorePermit) -> Active {
        self.active.send_modify(|n| *n += 1);
        let gauge = self.state.active_gauge();
        gauge.inc();
        Active {
            active: self.active.clone(),
            gauge,
            slot,
        }
    }
}

/// Accepts on `listener` until the shutdown, then drops it: a new connect is refused. A
/// connection with no slot left is closed at once.
async fn accept_loop(gateway: Arc<Gateway>, listener: TcpListener, addr: SocketAddr) {
    let mut stop = gateway.stop.subscribe();
    let mut last_logged: Option<Instant> = None;
    loop {
        let accepted = tokio::select! {
            _ = stop.wait_for(|stop| *stop) => return,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((stream, _)) => {
                let Ok(slot) = gateway.slots.clone().try_acquire_owned() else {
                    gateway.state.connection("refused");
                    drop(stream);
                    continue;
                };
                gateway.state.connection("accepted");
                let active = gateway.track(slot);
                tokio::spawn(connection(gateway.clone(), stream, addr, active));
            }
            Err(e) => {
                gateway.state.accept_error();
                if last_logged.is_none_or(|t| t.elapsed() >= ACCEPT_LOG_INTERVAL) {
                    last_logged = Some(Instant::now());
                    tracing::warn!(error = %e, "accept failed");
                }
                tokio::select! {
                    _ = stop.wait_for(|stop| *stop) => return,
                    () = tokio::time::sleep(ACCEPT_RETRY) => {}
                }
            }
        }
    }
}

/// Where a connection is, for its timers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Waiting for a request head since the instant (the accept, or the first HTTP/1 byte after
    /// an answer).
    Head(Instant),
    /// That many requests being answered.
    Busy(usize),
    /// Every request answered at the instant, no byte since (HTTP/1) or no new request (HTTP/2).
    Idle(Instant),
}

/// The instant the connection is closed at, in `phase`.
pub(crate) fn deadline(phase: &Phase, header: Duration, idle: Duration) -> Option<Instant> {
    match *phase {
        Phase::Head(since) => Some(since + header),
        Phase::Idle(since) => Some(since + idle),
        Phase::Busy(_) => None,
    }
}

/// What the HTTP/2 request heads in progress on one connection use.
#[derive(Default)]
struct HeadShare {
    bytes: AtomicUsize,
    memory: AtomicUsize,
}

/// Reserves an HTTP/2 request head against the caps of its connection: `MAX_HEAD` bytes (`GW-58`)
/// and `H2_HEADS_MEMORY` (`GW-152`).
pub(crate) struct HeadGuard {
    share: Arc<HeadShare>,
    bytes: usize,
    memory: usize,
}

impl HeadGuard {
    fn try_acquire(share: &Arc<HeadShare>, req: &Request<Incoming>) -> Option<HeadGuard> {
        let bytes = req_head_bytes(req);
        // The access line keeps a copy of the method and of the path.
        let copies = req.method().as_str().len() + req.uri().path().len();
        let memory = head_memory(req.headers(), bytes + copies);
        reserve(&share.bytes, bytes, MAX_HEAD)?;
        if reserve(&share.memory, memory, H2_HEADS_MEMORY).is_none() {
            share.bytes.fetch_sub(bytes, Ordering::AcqRel);
            return None;
        }
        Some(HeadGuard {
            share: share.clone(),
            bytes,
            memory,
        })
    }
}

/// Adds `n` to `used` if the sum is at most `max`.
fn reserve(used: &AtomicUsize, n: usize, max: usize) -> Option<()> {
    used.try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
        cur.checked_add(n).filter(|&next| next <= max)
    })
    .ok()
    .map(|_| ())
}

impl Drop for HeadGuard {
    fn drop(&mut self) {
        self.share.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
        self.share.memory.fetch_sub(self.memory, Ordering::AcqRel);
    }
}

fn req_head_bytes(req: &Request<Incoming>) -> usize {
    let mut sum = req.method().as_str().len()
        + req.uri().authority().map_or(0, |a| a.as_str().len())
        + req.uri().path_and_query().map_or(0, |p| p.as_str().len());
    for (name, val) in req.headers() {
        sum = sum.saturating_add(name.as_str().len() + val.len());
    }
    sum
}

/// About what a head of `bytes` uses on the heap. A `HeaderMap` has 112 bytes for each place, and
/// doubles its places when it is full. The second and later values of a name are in a vector of
/// 72 bytes for each, which doubles too. A name and a value have their own allocations.
fn head_memory(fields: &hyper::HeaderMap, bytes: usize) -> usize {
    const PLACE: usize = 112;
    const REPEATED: usize = 72;
    const LINE: usize = 64;
    let repeated = match fields.len() - fields.keys_len() {
        0 => 0,
        n => n.next_power_of_two(),
    };
    fields.capacity() * PLACE + repeated * REPEATED + fields.len() * LINE + bytes
}

/// Holds a connection in `Phase::Busy` until the request and its response body end, and releases
/// the HTTP/1 `Gate` progress, H2 head-bytes reservation, `in_flight` permit, and idle registry.
pub(crate) struct PhaseGuard {
    phase: watch::Sender<Phase>,
    progress: Option<Arc<Progress>>,
    _head_guard: Option<HeadGuard>,
    permit: Option<OwnedSemaphorePermit>,
    idle_reg: Option<IdleReg>,
    /// HTTP/2: the budget of the connection.
    resets: Option<Arc<ResetBudget>>,
    request: Option<Arc<RequestCount>>,
    /// The request ended, and not by a reset of its client.
    answered: bool,
}

impl PhaseGuard {
    pub(crate) fn enter(
        phase: watch::Sender<Phase>,
        progress: Option<Arc<Progress>>,
        head_guard: Option<HeadGuard>,
    ) -> PhaseGuard {
        phase.send_modify(|p| {
            *p = match *p {
                Phase::Busy(n) => Phase::Busy(n + 1),
                _ => Phase::Busy(1),
            }
        });
        PhaseGuard {
            phase,
            progress,
            _head_guard: head_guard,
            permit: None,
            idle_reg: None,
            resets: None,
            request: None,
            answered: false,
        }
    }

    /// Counts the request in the reset budget of its connection if its client wasted a backend
    /// connection.
    fn counted_in(mut self, resets: Option<Arc<ResetBudget>>) -> PhaseGuard {
        self.resets = resets;
        self
    }

    /// The request is over for another reason than a reset of the client.
    pub(crate) fn settled(&mut self) {
        self.answered = true;
    }

    pub(crate) fn set_request(&mut self, request: Arc<RequestCount>) {
        self.request = Some(request);
    }

    pub(crate) fn set_permit(&mut self, permit: OwnedSemaphorePermit) {
        self.permit = Some(permit);
    }

    pub(crate) fn set_idle(&mut self, reg: IdleReg) {
        self.idle_reg = Some(reg);
    }
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        self.phase.send_modify(|p| {
            *p = match *p {
                Phase::Busy(n) if n > 1 => Phase::Busy(n - 1),
                _ => Phase::Idle(Instant::now()),
            }
        });
        if let Some(progress) = &self.progress {
            progress.finish();
        }
        if let (Some(resets), Some(request)) = (&self.resets, &self.request)
            && request.wasted(self.answered)
        {
            resets.reset(std::time::Instant::now());
        }
    }
}

/// Serves one accepted connection: HTTP/2 when it starts with the preface, or on an `HTTPS`
/// listener when ALPN selected it, else HTTP/1.1.
async fn connection(gateway: Arc<Gateway>, mut tcp: TcpStream, addr: SocketAddr, _active: Active) {
    let _ = tcp.set_nodelay(true);
    let sock = SockRef::from(&tcp);
    let _ = sock.set_recv_buffer_size(SOCKET_RCVBUF);
    let _ = sock.set_send_buffer_size(SOCKET_SNDBUF);
    let (header, idle) = (gateway.config.header_timeout, gateway.config.idle_timeout);
    let accepted = Instant::now();
    let mut stop = gateway.stop.subscribe();
    let abort = gateway.abort.subscribe();
    let is_https = gateway.config.https_ports.contains(&addr.port());
    let (stream, h2, tls, sni, sni_listener) = if is_https {
        // In a box: its 22 KiB would else stay in the task until the connection closes (GW-152).
        match Box::pin(super::tls::accept(
            &gateway.tls,
            &gateway.state,
            addr.port(),
            tcp,
            accepted + header,
            stop.clone(),
        ))
        .await
        {
            Ok(hs) => {
                gateway.state.tls_handshake("ok");
                (
                    Stream::server_tls(hs.stream),
                    hs.h2,
                    true,
                    hs.sni,
                    Some(Arc::<str>::from(hs.listener_name)),
                )
            }
            Err(HandshakeErr::NoCertificate) => {
                gateway.state.tls_handshake("no_certificate");
                return;
            }
            Err(HandshakeErr::Failed) => {
                gateway.state.tls_handshake("failed");
                return;
            }
        }
    } else {
        let mut first = Vec::with_capacity(H2_PREFACE.len());
        let h2 = tokio::select! {
            detected = tokio::time::timeout_at(accepted + header, detect(&mut tcp, &mut first)) => {
                match detected {
                    Ok(Some(h2)) => h2,
                    // EOF, an error, or the header deadline.
                    _ => return,
                }
            }
            _ = stop.wait_for(|stop| *stop) => return,
        };
        (Stream::plain_with_prefix(tcp, first), h2, false, None, None)
    };
    let phase = watch::channel(Phase::Head(accepted)).0;
    #[cfg(test)]
    gateway
        .sockets
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(stream.socket());
    let protocol = if h2 { Protocol::Http2 } else { Protocol::Http1 };
    gateway
        .state
        .proxy()
        .connection(Direction::Gateway, protocol.label(), "(other)");
    let ctx = Arc::new(Ctx {
        direction: Direction::Gateway,
        dst: addr,
        tls,
        mesh_tls: false,
        peer: None,
        sni,
        proxy: gateway.state.proxy().clone(),
        aborted: abort.clone(),
        refusals: gateway.state.refusals().clone(),
        decision: None,
    });
    let progress = (!h2).then(|| Arc::new(Progress::default()));
    let heads = h2.then(|| Arc::new(HeadShare::default()));
    let resets = h2.then(|| Arc::new(ResetBudget::new(std::time::Instant::now())));
    let conn_idle = ConnIdle::new();
    let service = {
        let gateway = gateway.clone();
        let ctx = ctx.clone();
        let phase = phase.clone();
        let progress = progress.clone();
        let heads = heads.clone();
        let resets = resets.clone();
        let conn_idle = conn_idle.clone();
        let sni_listener = sni_listener.clone();
        service_fn(move |req: Request<Incoming>| {
            let (head_guard, fits) = match &heads {
                Some(share) => {
                    let guard = HeadGuard::try_acquire(share, &req);
                    let fits = guard.is_some();
                    (guard, fits)
                }
                None => (None, true),
            };
            let guard = PhaseGuard::enter(phase.clone(), progress.clone(), head_guard)
                .counted_in(resets.clone());
            let admitted = if fits {
                Ok((req, guard))
            } else {
                Err(super::route::refuse_head(
                    &gateway, &ctx, req, protocol, guard,
                ))
            };
            super::route::handle(
                gateway.clone(),
                ctx.clone(),
                conn_idle.clone(),
                admitted,
                protocol,
                addr,
                sni_listener.clone(),
            )
        })
    };
    let timers = Timers {
        resets,
        phase: phase.clone(),
        header,
        idle,
        conn_idle,
        idle_grace: if h2 { H2_IDLE_GRACE } else { Duration::ZERO },
        in_head: if h2 {
            None
        } else {
            Some(watch::channel(false).0)
        },
    };
    if h2 {
        // From the accept, the first request has the header timeout: a connection that sends
        // only the preface and SETTINGS is closed then (#574). The idle timeout starts at the
        // first answer.
        let guarded = WriteGated::new(stream);
        let served = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .timer(TokioTimer::new())
            .auto_date_header(false)
            .max_concurrent_streams(H2_STREAMS)
            .max_header_list_size(H2_HEADER_LIST)
            .initial_stream_window_size(H2_WINDOW)
            .initial_connection_window_size(H2_WINDOW)
            .adaptive_window(false)
            .max_send_buf_size(H2_SEND_BUF)
            .max_pending_accept_reset_streams(H2_PENDING_ACCEPT_RESETS)
            .max_local_error_reset_streams(H2_LOCAL_ERROR_RESETS)
            .serve_connection(TokioIo::new(guarded), service);
        let served = pin!(served);
        drive(served, |c| c.graceful_shutdown(), timers, stop, abort).await;
    } else {
        let watched = Watched {
            inner: stream,
            phase,
        };
        let in_head = timers.in_head.clone();
        let (gate, verdict) = Gate::new_with(
            watched,
            Reader::edge(),
            || false,
            progress.expect("http1 progress"),
            in_head,
        );
        let mut connection = hyper::server::conn::http1::Builder::new()
            .auto_date_header(false)
            .header_read_timeout(None)
            .max_buf_size(MAX_HEAD)
            .serve_connection(TokioIo::new(gate), service);
        if drive(
            Pin::new(&mut connection),
            |c| c.graceful_shutdown(),
            timers,
            stop,
            abort,
        )
        .await
        {
            let decided = verdict
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some((
                Stop::Refused {
                    reason, request, ..
                },
                _,
            )) = decided
            {
                let status = if reason == Http1Reason::HeadTooLarge {
                    StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                };
                exchange::refused_status(&ctx, request.as_ref(), status.as_u16());
                super::route::count_refusal(
                    &gateway,
                    status,
                    Reason::InvalidRequest,
                    std::time::Instant::now(),
                );
                let mut client = connection
                    .into_parts()
                    .io
                    .into_inner()
                    .into_inner()
                    .into_inner();
                let bytes = if reason == Http1Reason::HeadTooLarge {
                    HEAD_TOO_LARGE_REFUSED
                } else {
                    REFUSED
                };
                let _ = client.write_all(bytes).await;
                let _ = client.shutdown().await;
                let mut sink = [0u8; 4096];
                let _ = tokio::time::timeout(REFUSAL_LINGER, async {
                    while client.read(&mut sink).await.is_ok_and(|n| n > 0) {}
                })
                .await;
            }
        }
    }
}

/// Reads until the bytes differ from the HTTP/2 preface (`Some(false)`) or hold all of it
/// (`Some(true)`); `None` at EOF or on an error. Never reads past the preface.
async fn detect(tcp: &mut TcpStream, first: &mut Vec<u8>) -> Option<bool> {
    let mut buf = [0u8; H2_PREFACE.len()];
    loop {
        let n = tcp
            .read(&mut buf[..H2_PREFACE.len() - first.len()])
            .await
            .ok()?;
        if n == 0 {
            return None;
        }
        first.extend_from_slice(&buf[..n]);
        if !H2_PREFACE.starts_with(first) {
            return Some(false);
        }
        if first.len() == H2_PREFACE.len() {
            return Some(true);
        }
    }
}

/// The phase of a connection and the timeouts its deadline follows.
struct Timers {
    resets: Option<Arc<ResetBudget>>,
    phase: watch::Sender<Phase>,
    header: Duration,
    idle: Duration,
    conn_idle: Arc<ConnIdle>,
    idle_grace: Duration,
    in_head: Option<watch::Sender<bool>>,
}

/// Drives `served` until it ends, the deadline of its phase passes (dropped), an active stream's
/// idle timeout expires, its reset budget is spent, the abort (dropped) or the end of the grace; at the stop it is shut down
/// gracefully, once. Returns `true` when `served` ran to completion (so the caller can recover
/// the stream).
async fn drive<F: Future>(
    mut served: Pin<&mut F>,
    graceful: impl FnOnce(Pin<&mut F>),
    timers: Timers,
    mut stop: watch::Receiver<bool>,
    mut abort: watch::Receiver<bool>,
) -> bool {
    let mut graceful = Some(graceful);
    let mut want_graceful = false;
    let mut phase = timers.phase.subscribe();
    let mut in_head = timers.in_head.as_ref().map(watch::Sender::subscribe);
    let idle_notify = timers.conn_idle.notify_handle();
    loop {
        let due = deadline(&phase.borrow_and_update(), timers.header, timers.idle);
        let expired = async move {
            match due {
                Some(due) => tokio::time::sleep_until(due).await,
                None => pending().await,
            }
        };
        let stream_due = timers
            .conn_idle
            .earliest()
            .map(|(d, _)| d + timers.idle_grace);
        let stream_expired = async move {
            match stream_due {
                Some(due) => tokio::time::sleep_until(due.into()).await,
                None => pending().await,
            }
        };
        let head_finished = async {
            match &mut in_head {
                Some(rx) => {
                    let _ = rx.wait_for(|busy| !*busy).await;
                }
                None => pending().await,
            }
        };
        let idle_changed = idle_notify.notified();
        let resets_spent = async {
            match &timers.resets {
                Some(resets) => resets.spent().await,
                None => pending().await,
            }
        };
        tokio::select! {
            _ = served.as_mut() => return true,
            // The phase moved: a new deadline.
            _ = phase.changed() => {}
            () = idle_changed => {}
            () = resets_spent => {
                tracing::info!("the client reset or did not end too many requests: its connection is closed");
                return false;
            }
            () = expired => {
                let now = deadline(&phase.borrow(), timers.header, timers.idle);
                if now.is_some_and(|due| due <= Instant::now()) {
                    return false;
                }
            }
            () = stream_expired => {
                if let Some((due, watch)) = timers.conn_idle.earliest()
                    && Instant::from_std(due + timers.idle_grace) <= Instant::now()
                {
                    watch.log_timeout();
                    return false;
                }
            }
            _ = stop.wait_for(|stop| *stop), if graceful.is_some() && !want_graceful => {
                let busy = in_head.as_mut().is_some_and(|rx| *rx.borrow_and_update());
                if busy {
                    want_graceful = true;
                } else if let Some(graceful) = graceful.take() {
                    graceful(served.as_mut());
                }
            }
            () = head_finished, if graceful.is_some() && want_graceful => {
                if let Some(graceful) = graceful.take() {
                    graceful(served.as_mut());
                }
            }
            _ = abort.wait_for(|abort| *abort) => return false,
        }
    }
}

/// Pauses reads on an HTTP/2 stream while the kernel write path is backpressured
/// (`Poll::Pending`), so a client that stops reading cannot push frames past `sk_sndbuf` into
/// unbounded `h2` userspace stream queues (spec §7.10, #745).
struct WriteGated {
    inner: Stream,
    write_blocked: bool,
    read_waker: Option<std::task::Waker>,
}

impl WriteGated {
    fn new(inner: Stream) -> Self {
        Self {
            inner,
            write_blocked: false,
            read_waker: None,
        }
    }
}

impl AsyncRead for WriteGated {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.write_blocked {
            match &mut self.read_waker {
                Some(w) if w.will_wake(cx.waker()) => {}
                slot => *slot = Some(cx.waker().clone()),
            }
            return Poll::Pending;
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for WriteGated {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.inner).poll_write(cx, buf);
        match written {
            Poll::Pending => {
                self.write_blocked = true;
            }
            Poll::Ready(_) if self.write_blocked => {
                self.write_blocked = false;
                if let Some(w) = self.read_waker.take() {
                    w.wake();
                }
            }
            Poll::Ready(_) => {}
        }
        written
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// The HTTP/1 stream of a connection: a read that returns bytes while it is idle starts the
/// time allowed for the next head.
struct Watched {
    inner: Stream,
    phase: watch::Sender<Phase>,
}

impl Watched {
    fn into_inner(self) -> Stream {
        self.inner
    }
}

impl AsyncRead for Watched {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(read, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.phase.send_if_modified(|p| match p {
                Phase::Idle(_) => {
                    *p = Phase::Head(Instant::now());
                    true
                }
                _ => false,
            });
        }
        read
    }
}

impl AsyncWrite for Watched {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gw_19_deadlines_follow_the_connection_phase() {
        let t = Instant::now();
        let (header, idle) = (Duration::from_secs(1), Duration::from_secs(2));
        assert_eq!(deadline(&Phase::Head(t), header, idle), Some(t + header));
        assert_eq!(deadline(&Phase::Idle(t), header, idle), Some(t + idle));
        assert_eq!(deadline(&Phase::Busy(2), header, idle), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gw_19_gateway_socket_buffers_are_bounded_and_locked() {
        use std::io::{Read, Write};

        use socket2::SockRef;

        const MAX_KERNEL_BUF: usize = 2 * 16 * 1024;
        let gateway = Gateway::new(GatewayConfig {
            ports: vec![0],
            max_connections: 8,
            header_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(5),
            ..GatewayConfig::default()
        });
        let listeners = gateway.bind(false).unwrap();
        let (listener, addr) = (&listeners[0].0, listeners[0].1);
        let listen_sock = SockRef::from(listener);
        let listen_rcv = listen_sock.recv_buffer_size().unwrap();
        let listen_snd = listen_sock.send_buffer_size().unwrap();
        assert!(
            listen_rcv <= MAX_KERNEL_BUF && listen_snd <= MAX_KERNEL_BUF,
            "listener buffers exceeded {MAX_KERNEL_BUF} B: rcv={listen_rcv}, snd={listen_snd}"
        );
        gateway.spawn(listeners);

        let accepted = tokio::task::spawn_blocking(move || {
            let mut client = std::net::TcpStream::connect(addr).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            // Transfer > 2 MiB across the connection so kernel TCP autotuning runs if unlocked.
            let mut req = b"GET / HTTP/1.1\r\nHost: a\r\nx-pad: ".to_vec();
            req.resize(55 * 1024, b'a');
            req.extend_from_slice(b"\r\n\r\n");
            let count = (2 * 1024 * 1024) / req.len() + 1;
            let mut writer = client.try_clone().unwrap();
            let send = std::thread::spawn(move || {
                for _ in 0..count {
                    writer.write_all(&req).unwrap();
                }
                let _ = writer.shutdown(std::net::Shutdown::Write);
            });
            let mut total = 0usize;
            let mut buf = [0u8; 8192];
            while let Ok(n) = client.read(&mut buf) {
                if n == 0 {
                    break;
                }
                total += n;
            }
            send.join().unwrap();
            assert!(
                total > count * 40,
                "expected {count} answers, got {total} B"
            );
        })
        .await;
        accepted.unwrap();

        {
            let sockets = gateway.sockets.lock().unwrap();
            assert_eq!(sockets.len(), 1);
            let sock = SockRef::from(sockets[0].tcp());
            let rcv = sock.recv_buffer_size().unwrap();
            let snd = sock.send_buffer_size().unwrap();
            assert!(
                rcv <= MAX_KERNEL_BUF && snd <= MAX_KERNEL_BUF,
                "accepted buffers exceeded {MAX_KERNEL_BUF} B after 2 MiB: rcv={rcv}, snd={snd}"
            );
        }
        gateway.shutdown();
        gateway.drain(Duration::from_secs(1)).await;
    }
}
