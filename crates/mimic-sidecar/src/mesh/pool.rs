//! Pools of connections to pods (spec §7.9 "Load balancing", design §3.2): one pool per
//! (pod address, protocol). HTTP/1 connections carry one request at a time, up to the
//! `maxConnections` of the request's Service per pool; HTTP/2 connections are multiplexed and a new one is opened
//! when none has a free stream, up to [`MAX_H2_CONNECTIONS`]. A connection idle for the idle
//! timeout is closed; the pool of an endpoint that left the view is drained.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use hyper::client::conn::{http1, http2};
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{Notify, oneshot};

use super::replay::Attempt;
use crate::tls::intercept::Origin;
use crate::transport::Stream;

/// The `maxConnections` of a Service, read when a connection is wanted and when it comes back:
/// a new view changes it for the connections already out.
pub(crate) type Limit = Arc<AtomicU32>;
/// HTTP/2 connections per pod.
pub(crate) const MAX_H2_CONNECTIONS: usize = 16;
/// Pools per pod address: the TLS name of a pool is chosen by the app, so the pools of one pod
/// are bounded as its connections are.
pub(crate) const MAX_POOLS_PER_POD: usize = 8;
/// How long a connection just handed back may take to be ready for its next request.
const READY_WAIT: Duration = Duration::from_secs(1);
/// Larger initial HTTP/2 flow-control windows on outbound mesh client pools (trusted intra-mesh
/// peers, unlike the untrusted gateway listener) cut per-response `WINDOW_UPDATE` frames.
const H2_STREAM_WINDOW: u32 = 512 * 1024;
const H2_CONN_WINDOW: u32 = 1024 * 1024;
/// Bounded gateway backend tuning (§7.10, #745): 16 KiB socket buffers, 64 KiB H2 windows,
/// and 16 KiB backend response head cap.
const GATEWAY_BUF: usize = 16 * 1024;
const GATEWAY_H2_WINDOW: u32 = 65_535;

/// Role-scoped pool buffer, window, and response-head bounds (#745).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PoolTuning {
    pub h2_stream_window: u32,
    pub h2_conn_window: u32,
    pub h2_adaptive_window: Option<bool>,
    pub h2_max_send_buf_size: Option<usize>,
    pub h2_max_header_list_size: Option<u32>,
    pub h1_max_buf_size: Option<usize>,
    pub sock_buf: Option<usize>,
    /// A new HTTP/2 connection takes a request only after the `SETTINGS` of the pod: a client of
    /// the gateway can select HTTP/2 towards a pod that knows HTTP/1.1 only (spec §7.10, #816).
    pub h2_settings_first: bool,
}

impl PoolTuning {
    pub(crate) fn mesh() -> Self {
        PoolTuning {
            h2_stream_window: H2_STREAM_WINDOW,
            h2_conn_window: H2_CONN_WINDOW,
            h2_adaptive_window: None,
            h2_max_send_buf_size: None,
            h2_max_header_list_size: None,
            h1_max_buf_size: None,
            sock_buf: None,
            h2_settings_first: false,
        }
    }

    pub(crate) fn gateway() -> Self {
        PoolTuning {
            h2_stream_window: GATEWAY_H2_WINDOW,
            h2_conn_window: GATEWAY_H2_WINDOW,
            h2_adaptive_window: Some(false),
            h2_max_send_buf_size: Some(GATEWAY_BUF),
            h2_max_header_list_size: Some(GATEWAY_BUF as u32),
            h1_max_buf_size: Some(GATEWAY_BUF),
            sock_buf: Some(GATEWAY_BUF),
            h2_settings_first: true,
        }
    }
}

/// How long a pod that did not answer in HTTP/2 is not dialled again: the requests of one client
/// must not open a connection each (spec §7.10).
const NOT_HTTP2_FOR: Duration = Duration::from_secs(1);

/// The first bytes of a pod are not the `SETTINGS` of HTTP/2.
#[derive(Debug)]
struct NotHttp2;

impl std::fmt::Display for NotHttp2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the pod does not speak HTTP/2")
    }
}

impl std::error::Error for NotHttp2 {}

/// The connection was opened, and the pod does not speak HTTP/2.
pub(crate) fn is_not_http2(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|e| e.is::<NotHttp2>())
}

fn h2_builder(tuning: &PoolTuning) -> http2::Builder<TokioExecutor> {
    let mut builder = http2::Builder::new(TokioExecutor::new());
    builder
        .initial_stream_window_size(tuning.h2_stream_window)
        .initial_connection_window_size(tuning.h2_conn_window);
    if let Some(adaptive) = tuning.h2_adaptive_window {
        builder.adaptive_window(adaptive);
    }
    if let Some(send_buf) = tuning.h2_max_send_buf_size {
        builder.max_send_buf_size(send_buf);
    }
    if let Some(hdr_list) = tuning.h2_max_header_list_size {
        builder.max_header_list_size(hdr_list);
    }
    builder
}

fn h1_builder(tuning: &PoolTuning) -> http1::Builder {
    let mut builder = http1::Builder::new();
    builder
        .preserve_header_case(true)
        .allow_obsolete_multiline_headers_in_responses(true);
    if let Some(max_buf) = tuning.h1_max_buf_size {
        builder.max_buf_size(max_buf);
    }
    builder
}

/// The protocol of a client or of a connection to a pod: the pool never upgrades one to the
/// other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Protocol {
    Http1,
    Http2,
}

impl Protocol {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Protocol::Http1 => "http1",
            Protocol::Http2 => "h2",
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Connects to `addr` within `timeout` and sets the socket options of spec §4.1, plus bounded
/// kernel buffers when `sock_buf` is configured.
pub(crate) async fn dial_tuned(
    addr: SocketAddr,
    timeout: Duration,
    sock_buf: Option<usize>,
) -> io::Result<TcpStream> {
    let stream = match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
        Ok(connected) => connected?,
        Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timeout")),
    };
    if let Err(e) = crate::connection::configure_socket(&stream) {
        tracing::debug!(upstream = %addr, error = %e, "cannot configure socket");
    }
    if let Some(size) = sock_buf {
        let sock = SockRef::from(&stream);
        let _ = sock.set_recv_buffer_size(size);
        let _ = sock.set_send_buffer_size(size);
    }
    Ok(stream)
}

/// Connects to `addr` within `timeout` and sets the socket options of spec §4.1.
pub(crate) async fn dial(addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    dial_tuned(addr, timeout, None).await
}

/// A connection to a pod: plain TCP, or TLS when the app's TLS is re-originated (spec §7.9).
pub(crate) enum Wire {
    Plain(TcpStream),
    Tls(Stream),
}

impl AsyncRead for Wire {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Wire::Plain(tcp) => Pin::new(tcp).poll_read(cx, buf),
            Wire::Tls(tls) => Pin::new(tls).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Wire {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Wire::Plain(tcp) => Pin::new(tcp).poll_write(cx, buf),
            Wire::Tls(tls) => Pin::new(tls).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Wire::Plain(tcp) => Pin::new(tcp).poll_flush(cx),
            Wire::Tls(tls) => Pin::new(tls).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Wire::Plain(tcp) => Pin::new(tcp).poll_shutdown(cx),
            Wire::Tls(tls) => Pin::new(tls).poll_shutdown(cx),
        }
    }
}

/// [`dial_tuned`], then the TLS handshake of `origin` (the same timeout) when there is one:
/// the certificate is verified against its name, and a failure is an error, never cleartext.
async fn dial_wire(
    addr: SocketAddr,
    timeout: Duration,
    origin: Option<&Origin>,
    sock_buf: Option<usize>,
) -> io::Result<Wire> {
    let tcp = dial_tuned(addr, timeout, sock_buf).await?;
    match origin {
        None => Ok(Wire::Plain(tcp)),
        Some(origin) => Ok(Wire::Tls(Stream::tls(
            origin.connect(tcp, timeout).await?.into(),
        ))),
    }
}

/// A connection taken from a pool for one request; handed back when dropped.
pub(crate) enum Lease {
    Http1 {
        sender: Option<http1::SendRequest<Attempt>>,
        /// Set when the connection is closed for being over `max`; read by its driver task.
        retired: Arc<AtomicBool>,
        pool: Arc<H1Pool>,
        /// The `maxConnections` of the request's Service: a connection is handed back to the
        /// pool only while the pool holds no more than that.
        max: Limit,
    },
    Http2 {
        sender: http2::SendRequest<Attempt>,
        active: Arc<AtomicUsize>,
        last_used: Arc<AtomicU64>,
        since: Instant,
        /// The last-stream-id of the `GOAWAY` the pod sent (`u32::MAX` while none came).
        goaway: Arc<AtomicU32>,
    },
}

impl Lease {
    /// The last-stream-id of a `GOAWAY` the pod sent on this connection (HTTP/2).
    pub(crate) fn goaway(&self) -> Option<u32> {
        match self {
            Lease::Http2 { goaway, .. } => {
                Some(goaway.load(Ordering::Acquire)).filter(|id| *id != u32::MAX)
            }
            Lease::Http1 { .. } => None,
        }
    }

    /// What tells this connection from another of its pool, for a stream sent again that must
    /// not take the one that failed (HTTP/2 only; 0 for HTTP/1, which opens a new one).
    pub(crate) fn id(&self) -> usize {
        match self {
            Lease::Http1 { .. } => 0,
            Lease::Http2 { active, .. } => Arc::as_ptr(active) as usize,
        }
    }

    /// Sends the request. A failed or cancelled HTTP/1 connection is not handed back.
    pub(crate) async fn send(&mut self, req: Request<Attempt>) -> Sent {
        let sent = match self {
            Lease::Http1 { sender, .. } => {
                // Take `sender` out across `.await` so dropping this future mid-send never
                // returns a half-written connection to the idle pool in `Lease::drop`.
                let Some(mut live) = sender.take() else {
                    unreachable!("a lease sends once");
                };
                let res = live.try_send_request(req).await;
                // `hyper` writes the next request of a connection that answered in HTTP/1.0 in that
                // version, which has no `chunked`: its body would be lost.
                if let Ok(response) = &res
                    && response.version() != hyper::Version::HTTP_10
                {
                    *sender = Some(live);
                }
                res
            }
            Lease::Http2 { sender, .. } => sender.try_send_request(req).await,
        };
        match sent {
            Ok(response) => Sent::Response(response),
            Err(mut failed) => {
                self.discard();
                match failed.take_message() {
                    Some(req) => Sent::Unsent(Box::new(req)),
                    None => Sent::Failed(failed.into_error()),
                }
            }
        }
    }

    /// The connection is not handed back to the pool (it failed, or became a tunnel).
    pub(crate) fn discard(&mut self) {
        if let Lease::Http1 { sender, .. } = self {
            sender.take();
        }
    }
}

/// How a request that was written failed before any response head (spec §7.9 "Retries"): a
/// stream the pod refused (`REFUSED_STREAM`, or a `GOAWAY` that left it unprocessed), a head
/// that does not parse (the pod did answer), or a reset.
///
/// `goaway` is the last-stream-id of a `GOAWAY` the pod sent on the connection, when it did. `h2`
/// gives a remote `GOAWAY` error to the streams above that id and also to every stream when the
/// connection later fails, and the error does not say which; only an id of 0 leaves no doubt (no
/// stream was processed), any other is a reset, retried by the rule of idempotent methods.
pub(crate) fn failure(e: &hyper::Error, goaway: Option<u32>) -> mimic_core::mesh::retry::Failure {
    use mimic_core::mesh::retry::Failure;
    if e.is_parse() || e.is_parse_status() || e.is_parse_too_large() {
        return Failure::Response;
    }
    let mut cause = std::error::Error::source(e);
    while let Some(err) = cause {
        if let Some(h2) = err.downcast_ref::<h2::Error>() {
            if !h2.is_remote() && !h2.is_io() {
                return Failure::Response;
            }
            let refused = h2.reason() == Some(h2::Reason::REFUSED_STREAM)
                && h2.is_remote()
                && !h2.is_go_away()
                || h2.is_go_away() && h2.is_remote() && goaway == Some(0);
            return if refused {
                Failure::RefusedStream
            } else {
                Failure::Reset
            };
        }
        cause = err.source();
    }
    Failure::Reset
}

/// What came of sending a request.
pub(crate) enum Sent {
    Response(Response<hyper::body::Incoming>),
    /// Nothing of the request was written; the unsent request is returned for reuse.
    Unsent(Box<Request<Attempt>>),
    /// The request was written (or partly) and no response came.
    Failed(hyper::Error),
}

impl Drop for Lease {
    fn drop(&mut self) {
        match self {
            Lease::Http1 {
                sender,
                retired,
                pool,
                max,
            } => {
                if let Some(sender) = sender.take() {
                    pool.give_back(sender, retired, max.load(Ordering::Acquire) as usize);
                }
            }
            Lease::Http2 {
                active,
                last_used,
                since,
                ..
            } => {
                active.fetch_sub(1, Ordering::AcqRel);
                last_used.store(
                    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX),
                    Ordering::Release,
                );
            }
        }
    }
}

/// A slot of `maxConnections` taken for a connection being opened; given back when
/// dropped, unless the driver task of the connection took it over (then it is forgotten).
struct Slot<'a>(&'a H1Pool);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::AcqRel);
        self.0.freed.notify_one();
    }
}

struct Idle {
    sender: http1::SendRequest<Attempt>,
    retired: Arc<AtomicBool>,
    since: Instant,
}

pub(crate) struct H1Pool {
    /// Where the pod is dialled: its address, or its test redirect (`MeshConfig.redirect`).
    dial: SocketAddr,
    origin: Option<Arc<Origin>>,
    idle_timeout: Duration,
    connect_timeout: Duration,
    tuning: PoolTuning,
    idle: Mutex<Vec<Idle>>,
    /// Connections open, idle or not.
    open: AtomicUsize,
    /// Connections closed because the pool held more than `maxConnections`, whose driver has
    /// not ended yet (they are still in `open`).
    closing: AtomicUsize,
    freed: Notify,
    draining: AtomicBool,
}

impl H1Pool {
    fn new(
        dial: SocketAddr,
        origin: Option<Arc<Origin>>,
        idle_timeout: Duration,
        connect_timeout: Duration,
        tuning: PoolTuning,
    ) -> H1Pool {
        H1Pool {
            dial,
            origin,
            idle_timeout,
            connect_timeout,
            tuning,
            idle: Mutex::new(Vec::new()),
            open: AtomicUsize::new(0),
            closing: AtomicUsize::new(0),
            freed: Notify::new(),
            draining: AtomicBool::new(false),
        }
    }

    /// A connection comes back from its request. Over `max` (a lowered `maxConnections`) it is
    /// closed instead: nothing busy is ever cut, the connections go as they go idle.
    fn give_back(
        &self,
        sender: http1::SendRequest<Attempt>,
        retired: &Arc<AtomicBool>,
        max: usize,
    ) {
        if self.draining.load(Ordering::Acquire) || sender.is_closed() {
            return;
        }
        let over = self
            .closing
            .try_update(Ordering::AcqRel, Ordering::Acquire, |closing| {
                (self.open.load(Ordering::Acquire).saturating_sub(closing) > max)
                    .then_some(closing + 1)
            });
        if over.is_ok() {
            // Only the driver of this very connection gives the count back.
            retired.store(true, Ordering::Release);
            return;
        }
        lock(&self.idle).push(Idle {
            sender,
            retired: retired.clone(),
            since: Instant::now(),
        });
        self.freed.notify_one();
    }

    fn take_idle(&self) -> Option<(http1::SendRequest<Attempt>, Arc<AtomicBool>)> {
        let mut idle = lock(&self.idle);
        // The most recently used first: the others age out.
        while let Some(entry) = idle.pop() {
            if !entry.sender.is_closed() && entry.since.elapsed() < self.idle_timeout {
                return Some((entry.sender, entry.retired));
            }
        }
        None
    }

    async fn checkout(self: &Arc<Self>, fresh: bool, limit: &Limit) -> io::Result<Lease> {
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            // A reconnect (`fresh`) leaves the healthy idle connections alone.
            while !fresh && let Some((mut sender, retired)) = self.take_idle() {
                if let Ok(Ok(())) = tokio::time::timeout(READY_WAIT, sender.ready()).await {
                    return Ok(self.lease(sender, retired, limit));
                }
            }
            if self.open.fetch_add(1, Ordering::AcqRel) < limit.load(Ordering::Acquire) as usize {
                // Dropped with the checkout (cancelled while connecting) or on an error, the
                // guard gives the slot back; the driver task owns it once there is one.
                let slot = Slot(self);
                let (sender, retired) = self.connect(slot).await?;
                return Ok(self.lease(sender, retired, limit));
            }
            self.open.fetch_sub(1, Ordering::AcqRel);
            freed.await;
        }
    }

    /// A lease on a connection whose driver is gone (test hook).
    async fn closed_lease(self: &Arc<Self>, max: &Limit) -> io::Result<Lease> {
        let stream = dial_wire(
            self.dial,
            self.connect_timeout,
            self.origin.as_deref(),
            self.tuning.sock_buf,
        )
        .await?;
        let (sender, connection) = h1_builder(&self.tuning)
            .handshake(TokioIo::new(stream))
            .await
            .map_err(io::Error::other)?;
        drop(connection);
        Ok(self.lease(sender, Arc::new(AtomicBool::new(false)), max))
    }

    fn lease(
        self: &Arc<Self>,
        sender: http1::SendRequest<Attempt>,
        retired: Arc<AtomicBool>,
        max: &Limit,
    ) -> Lease {
        Lease::Http1 {
            sender: Some(sender),
            retired,
            pool: self.clone(),
            max: max.clone(),
        }
    }

    async fn connect(
        self: &Arc<Self>,
        slot: Slot<'_>,
    ) -> io::Result<(http1::SendRequest<Attempt>, Arc<AtomicBool>)> {
        let stream = dial_wire(
            self.dial,
            self.connect_timeout,
            self.origin.as_deref(),
            self.tuning.sock_buf,
        )
        .await?;
        let (sender, connection) = h1_builder(&self.tuning)
            .handshake(TokioIo::new(stream))
            .await
            .map_err(io::Error::other)?;
        let pool = self.clone();
        let retired = Arc::new(AtomicBool::new(false));
        let flag = retired.clone();
        std::mem::forget(slot);
        tokio::spawn(async move {
            let _ = connection.with_upgrades().await;
            pool.ended(flag.load(Ordering::Acquire));
        });
        Ok((sender, retired))
    }

    /// The driver of a connection ended; `retired` when it was closed for being over the limit.
    fn ended(&self, retired: bool) {
        self.open.fetch_sub(1, Ordering::AcqRel);
        if retired {
            self.closing.fetch_sub(1, Ordering::AcqRel);
        }
        self.freed.notify_one();
    }

    fn sweep(&self) {
        lock(&self.idle).retain(|e| !e.sender.is_closed() && e.since.elapsed() < self.idle_timeout);
    }

    fn drain(&self) {
        self.draining.store(true, Ordering::Release);
        lock(&self.idle).clear();
    }

    /// Closes the idle connections; the pool stays in use.
    fn close_idle(&self) {
        lock(&self.idle).clear();
    }
}

struct Conn {
    sender: http2::SendRequest<Attempt>,
    /// Requests in flight on it.
    active: Arc<AtomicUsize>,
    /// Milliseconds since the pool was created, at the last request that ended.
    last_used: Arc<AtomicU64>,
    /// The peer's `MAX_CONCURRENT_STREAMS`, as it announced it (`u32::MAX` until it does).
    max_streams: Arc<AtomicU32>,
    /// The last-stream-id of the peer's `GOAWAY` (`u32::MAX` until one comes).
    goaway: Arc<AtomicU32>,
}

pub(crate) struct H2Pool {
    /// Where the pod is dialled: its address, or its test redirect (`MeshConfig.redirect`).
    dial: SocketAddr,
    origin: Option<Arc<Origin>>,
    idle_timeout: Duration,
    connect_timeout: Duration,
    tuning: PoolTuning,
    started: Instant,
    conns: Mutex<Vec<Conn>>,
    /// When the pod last did not answer in HTTP/2.
    not_http2: Mutex<Option<Instant>>,
    /// One connection is opened at a time, so that streams opened together share it.
    connecting: tokio::sync::Mutex<()>,
    /// Checkouts waiting for or performing a connect; keeps `sweep()` from dropping the pool.
    pending: AtomicUsize,
    draining: AtomicBool,
}

/// Keeps `H2Pool::pending` above 0 across a checkout until it opens a connection or ends.
struct H2Pending(Arc<H2Pool>);

impl H2Pending {
    fn new(pool: &Arc<H2Pool>) -> H2Pending {
        pool.pending.fetch_add(1, Ordering::AcqRel);
        H2Pending(pool.clone())
    }
}

impl Drop for H2Pending {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::AcqRel);
    }
}

impl H2Pool {
    fn new(
        dial: SocketAddr,
        origin: Option<Arc<Origin>>,
        idle_timeout: Duration,
        connect_timeout: Duration,
        tuning: PoolTuning,
    ) -> H2Pool {
        H2Pool {
            dial,
            origin,
            idle_timeout,
            connect_timeout,
            tuning,
            started: Instant::now(),
            conns: Mutex::new(Vec::new()),
            not_http2: Mutex::new(None),
            connecting: tokio::sync::Mutex::new(()),
            pending: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
        }
    }

    /// The pod did not answer in HTTP/2 a short time ago.
    fn known_not_http2(&self) -> bool {
        lock(&self.not_http2).is_some_and(|at| at.elapsed() < NOT_HTTP2_FOR)
    }

    /// A lease on a connection whose driver is gone (test hook).
    async fn closed_lease(&self) -> io::Result<Lease> {
        let stream = dial_wire(
            self.dial,
            self.connect_timeout,
            self.origin.as_deref(),
            self.tuning.sock_buf,
        )
        .await?;
        let (sender, connection) = h2_builder(&self.tuning)
            .handshake(TokioIo::new(stream))
            .await
            .map_err(io::Error::other)?;
        drop(connection);
        Ok(Lease::Http2 {
            sender,
            active: Arc::new(AtomicUsize::new(1)),
            last_used: Arc::new(AtomicU64::new(0)),
            since: self.started,
            goaway: Arc::new(AtomicU32::new(u32::MAX)),
        })
    }

    fn lease(&self, conn: &Conn) -> Lease {
        conn.active.fetch_add(1, Ordering::AcqRel);
        Lease::Http2 {
            sender: conn.sender.clone(),
            active: conn.active.clone(),
            last_used: conn.last_used.clone(),
            since: self.started,
            goaway: conn.goaway.clone(),
        }
    }

    /// A connection with a free stream.
    fn free(&self) -> Option<Lease> {
        let mut conns = lock(&self.conns);
        conns.retain(|c| !c.sender.is_closed());
        conns
            .iter()
            .find(|c| {
                c.active.load(Ordering::Acquire) < c.max_streams.load(Ordering::Acquire) as usize
            })
            .map(|c| self.lease(c))
    }

    /// A connection with a free stream; with `again` (the id of the connection that failed) a
    /// new one, or at the bound the least busy open one that is not the failed one.
    async fn checkout(&self, again: Option<usize>) -> io::Result<Lease> {
        let fresh = again.is_some();
        if let Some(lease) = self.free().filter(|_| !fresh) {
            return Ok(lease);
        }
        let _opening = self.connecting.lock().await;
        if let Some(lease) = self.free().filter(|_| !fresh) {
            return Ok(lease);
        }
        if self.known_not_http2() {
            return Err(io::Error::other(NotHttp2));
        }
        if lock(&self.conns).len() < MAX_H2_CONNECTIONS {
            let stream = dial_wire(
                self.dial,
                self.connect_timeout,
                self.origin.as_deref(),
                self.tuning.sock_buf,
            )
            .await?;
            let max_streams = Arc::new(AtomicU32::new(u32::MAX));
            let goaway = Arc::new(AtomicU32::new(u32::MAX));
            let (first, settings) = oneshot::channel();
            let snoop = Snoop::new(stream, max_streams.clone())
                .with_goaway(goaway.clone())
                .with_first(first);
            let (sender, connection) = h2_builder(&self.tuning)
                .handshake(TokioIo::new(snoop))
                .await
                .map_err(io::Error::other)?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            // Dropped without a value: the connection ended, or began with something else.
            if self.tuning.h2_settings_first
                && !matches!(
                    tokio::time::timeout(self.connect_timeout, settings).await,
                    Ok(Ok(()))
                )
            {
                *lock(&self.not_http2) = Some(Instant::now());
                return Err(io::Error::other(NotHttp2));
            }
            let conn = Conn {
                sender,
                active: Arc::new(AtomicUsize::new(0)),
                last_used: Arc::new(AtomicU64::new(0)),
                max_streams,
                goaway,
            };
            let lease = self.lease(&conn);
            lock(&self.conns).push(conn);
            return Ok(lease);
        }
        // Every connection is full and the pod is at its bound: the stream waits for a slot
        // on the least busy connection (never the one that failed).
        let conns = lock(&self.conns);
        let view: Vec<(usize, usize, bool)> = conns
            .iter()
            .map(|c| {
                (
                    Arc::as_ptr(&c.active) as usize,
                    c.active.load(Ordering::Acquire),
                    c.sender.is_closed(),
                )
            })
            .collect();
        least_busy(&view, again)
            .map(|i| self.lease(&conns[i]))
            .ok_or_else(|| io::Error::other("no connection"))
    }

    fn sweep(&self) {
        let now = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let idle = u64::try_from(self.idle_timeout.as_millis()).unwrap_or(u64::MAX);
        lock(&self.conns).retain(|c| {
            !c.sender.is_closed()
                && (c.active.load(Ordering::Acquire) > 0
                    || now.saturating_sub(c.last_used.load(Ordering::Acquire)) < idle)
        });
    }

    fn drain(&self) {
        self.draining.store(true, Ordering::Release);
        lock(&self.conns).clear();
    }
}

/// The index of the open connection with the fewest requests in flight, never the one `avoid`
/// names (a resent stream must not take the connection that just failed). Each entry is
/// `(id, in flight, closed)`.
fn least_busy(conns: &[(usize, usize, bool)], avoid: Option<usize>) -> Option<usize> {
    conns
        .iter()
        .enumerate()
        .filter(|(_, (id, _, closed))| !closed && Some(*id) != avoid)
        .min_by_key(|(_, (_, active, _))| *active)
        .map(|(i, _)| i)
}

/// The largest SETTINGS payload read for `MAX_CONCURRENT_STREAMS`.
const MAX_SETTINGS_PAYLOAD: usize = 4096;
const SETTINGS_MAX_CONCURRENT_STREAMS: u16 = 0x3;

/// A client socket that reads the SETTINGS frames of the server to learn its
/// `MAX_CONCURRENT_STREAMS`, which `hyper` does not expose. The bytes pass unchanged.
struct Snoop {
    inner: Wire,
    max_streams: Arc<AtomicU32>,
    head: [u8; 9],
    head_len: usize,
    remaining: usize,
    /// The frame in progress is a SETTINGS frame (not an acknowledgement) of a readable size.
    settings: bool,
    /// The frame in progress is a GOAWAY frame.
    goaway_frame: bool,
    /// Where the last-stream-id of a GOAWAY goes.
    goaway: Arc<AtomicU32>,
    /// Told when the first frame is a SETTINGS frame, dropped when it is not.
    first: Option<oneshot::Sender<()>>,
    payload: Vec<u8>,
}

impl Snoop {
    /// Also reads the last-stream-id of the GOAWAY frames into `goaway`.
    fn with_goaway(mut self, goaway: Arc<AtomicU32>) -> Snoop {
        self.goaway = goaway;
        self
    }

    /// Also tells `first` that the server began with its SETTINGS frame.
    fn with_first(mut self, first: oneshot::Sender<()>) -> Snoop {
        self.first = Some(first);
        self
    }

    fn new(inner: Wire, max_streams: Arc<AtomicU32>) -> Snoop {
        Snoop {
            inner,
            max_streams,
            head: [0; 9],
            head_len: 0,
            remaining: 0,
            settings: false,
            goaway_frame: false,
            goaway: Arc::new(AtomicU32::new(u32::MAX)),
            first: None,
            payload: Vec::new(),
        }
    }

    fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.head_len < self.head.len() {
                let n = (self.head.len() - self.head_len).min(data.len());
                self.head[self.head_len..self.head_len + n].copy_from_slice(&data[..n]);
                self.head_len += n;
                data = &data[n..];
                if self.head_len < self.head.len() {
                    return;
                }
                self.remaining = usize::from(self.head[0]) << 16
                    | usize::from(self.head[1]) << 8
                    | usize::from(self.head[2]);
                if let Some(first) = self.first.take()
                    && self.head[3] == 0x4
                    && self.head[4] & 0x1 == 0
                {
                    let _ = first.send(());
                }
                self.settings = self.head[3] == 0x4
                    && self.head[4] & 0x1 == 0
                    && self.remaining <= MAX_SETTINGS_PAYLOAD;
                self.goaway_frame = self.head[3] == 0x7 && self.remaining >= 4;
                self.payload.clear();
            } else {
                let n = self.remaining.min(data.len());
                if self.settings || self.goaway_frame && self.payload.len() < 4 {
                    let take = if self.settings {
                        n
                    } else {
                        n.min(4 - self.payload.len())
                    };
                    self.payload.extend_from_slice(&data[..take]);
                }
                self.remaining -= n;
                data = &data[n..];
            }
            if self.head_len == self.head.len() && self.remaining == 0 {
                if self.settings {
                    for setting in self.payload.as_chunks::<6>().0 {
                        let id = u16::from_be_bytes([setting[0], setting[1]]);
                        if id == SETTINGS_MAX_CONCURRENT_STREAMS {
                            let value = u32::from_be_bytes([
                                setting[2], setting[3], setting[4], setting[5],
                            ]);
                            self.max_streams.store(value, Ordering::Release);
                        }
                    }
                }
                if self.goaway_frame
                    && let Some(id) = self.payload.first_chunk::<4>()
                {
                    let id = u32::from_be_bytes(*id) & 0x7fff_ffff;
                    self.goaway.fetch_min(id, Ordering::AcqRel);
                }
                self.head_len = 0;
                self.settings = false;
                self.goaway_frame = false;
            }
        }
    }
}

impl AsyncRead for Snoop {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let before = buf.filled().len();
        let polled = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &polled {
            this.feed(&buf.filled()[before..]);
        }
        polled
    }
}

impl AsyncWrite for Snoop {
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

enum Pool {
    Http1(Arc<H1Pool>),
    Http2(Arc<H2Pool>),
}

impl Pool {
    fn sweep(&self) {
        match self {
            Pool::Http1(pool) => pool.sweep(),
            Pool::Http2(pool) => pool.sweep(),
        }
    }

    /// No connection, open or being opened.
    fn is_empty(&self) -> bool {
        match self {
            Pool::Http1(pool) => pool.open.load(Ordering::Acquire) == 0,
            Pool::Http2(pool) => {
                // Read `pending` (`Acquire`) before locking `conns` so a finished checkout that
                // pushed its connection before dropping `H2Pending` (`AcqRel`) is never missed.
                pool.pending.load(Ordering::Acquire) == 0
                    && lock(&pool.conns).is_empty()
                    && !pool.known_not_http2()
            }
        }
    }

    fn drain(&self) {
        match self {
            Pool::Http1(pool) => pool.drain(),
            Pool::Http2(pool) => pool.drain(),
        }
    }
}

/// The pools of the sidecar.
/// A pool is per pod address, protocol and, for re-originated TLS, the name verified.
type PoolKey = (SocketAddr, Protocol, Option<Arc<str>>);

/// Tests only (ADM-29, `MeshConfig.redirect`): pods dialled at another address, as the callee
/// pod's own redirection to its sidecar does in a cluster. Only the connect reads it: the choice,
/// the labels, the binding of refusals and the access line keep the pod's address.
#[derive(Clone, Default)]
pub(crate) struct Redirect(Arc<BTreeMap<SocketAddr, SocketAddr>>);

impl Redirect {
    pub(crate) fn new(redirect: BTreeMap<SocketAddr, SocketAddr>) -> Redirect {
        Redirect(Arc::new(redirect))
    }

    /// Where `pod` is dialled: its own address unless it is redirected.
    pub(crate) fn dialled(&self, pod: SocketAddr) -> SocketAddr {
        self.0.get(&pod).copied().unwrap_or(pod)
    }
}

pub(crate) struct Pools {
    idle_timeout: Duration,
    redirect: Redirect,
    tuning: PoolTuning,
    pools: Mutex<HashMap<PoolKey, Arc<Pool>>>,
    sweeping: AtomicBool,
    /// Checkouts left that hand out a closed connection (test hook).
    poison: AtomicUsize,
    /// Fresh checkouts left that are refused (test hook).
    refuse: AtomicUsize,
}

impl Pools {
    #[cfg(test)]
    pub(crate) fn new(idle_timeout: Duration, redirect: Redirect) -> Arc<Pools> {
        Pools::new_with(idle_timeout, redirect, PoolTuning::mesh())
    }

    pub(crate) fn new_with(
        idle_timeout: Duration,
        redirect: Redirect,
        tuning: PoolTuning,
    ) -> Arc<Pools> {
        Arc::new(Pools {
            idle_timeout,
            redirect,
            tuning,
            pools: Mutex::new(HashMap::new()),
            sweeping: AtomicBool::new(false),
            poison: AtomicUsize::new(0),
            refuse: AtomicUsize::new(0),
        })
    }

    /// A connection to `addr` for one request, from its pool or a new one. `again` is the lease
    /// of the connection a request could not be written to: a new connection, never that one.
    /// The pool of an address is created with `connect_timeout`; `max_connections` is the bound
    /// of HTTP/1 connections of the request's Service (HTTP/2 keeps its own).
    pub(crate) async fn checkout(
        self: &Arc<Self>,
        addr: SocketAddr,
        protocol: Protocol,
        origin: Option<&Arc<Origin>>,
        again: Option<&Lease>,
        (connect_timeout, max_connections): (Duration, &Limit),
    ) -> io::Result<Lease> {
        let fresh = again.is_some();
        let again = again.map(Lease::id);
        self.ensure_sweeper();
        let key = (addr, protocol, origin.map(|o| o.key().clone()));
        let (pool, _h2_pending) = {
            let mut pools = lock(&self.pools);
            let pool = if let Some(pool) = pools.get(&key) {
                pool.clone()
            } else {
                if pools.keys().filter(|(at, ..)| *at == addr).count() >= MAX_POOLS_PER_POD {
                    return Err(io::Error::other("too many pools for the pod"));
                }
                let origin = origin.cloned();
                // Resolved once: the pool still names, labels and binds `addr`.
                let dial = self.redirect.dialled(addr);
                let pool = Arc::new(match protocol {
                    Protocol::Http1 => Pool::Http1(Arc::new(H1Pool::new(
                        dial,
                        origin,
                        self.idle_timeout,
                        connect_timeout,
                        self.tuning,
                    ))),
                    Protocol::Http2 => Pool::Http2(Arc::new(H2Pool::new(
                        dial,
                        origin,
                        self.idle_timeout,
                        connect_timeout,
                        self.tuning,
                    ))),
                });
                pools.insert(key, pool.clone());
                pool
            };
            let pending = match &*pool {
                Pool::Http1(_) => None,
                Pool::Http2(h2) => Some(H2Pending::new(h2)),
            };
            (pool, pending)
        };
        if fresh
            && self
                .refuse
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_ok()
        {
            return Err(io::Error::from(io::ErrorKind::ConnectionRefused));
        }
        let poisoned = !fresh
            && self
                .poison
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_ok();
        if poisoned {
            return match &*pool {
                Pool::Http1(pool) => pool.closed_lease(max_connections).await,
                Pool::Http2(pool) => pool.closed_lease().await,
            };
        }
        match &*pool {
            Pool::Http1(pool) => pool.checkout(fresh, max_connections).await,
            Pool::Http2(pool) => pool.checkout(again).await,
        }
    }

    /// The next fresh checkout fails as a refused connection would (test hook).
    pub(crate) fn refuse_next_fresh(&self) {
        self.refuse.fetch_add(1, Ordering::AcqRel);
    }

    /// The next checkout hands out a connection that is already closed.
    pub(crate) fn poison_next(&self) {
        self.poison.fetch_add(1, Ordering::AcqRel);
    }

    /// Drains the pools of the endpoints that are not in `live`: their requests in flight
    /// finish, their idle connections close.
    pub(crate) fn retain(&self, live: &HashSet<SocketAddr>) {
        let mut pools = lock(&self.pools);
        pools.retain(|(addr, ..), pool| {
            let keep = live.contains(addr);
            if !keep {
                pool.drain();
            }
            keep
        });
    }

    /// Closes the idle HTTP/1 connections to `addr` (a connection of the app left `hyper` for
    /// it, spec §4.1 limit 8).
    pub(crate) fn close_idle(&self, addr: SocketAddr) {
        for ((at, protocol, _), pool) in lock(&self.pools).iter() {
            if *at == addr
                && *protocol == Protocol::Http1
                && let Pool::Http1(pool) = &**pool
            {
                pool.close_idle();
            }
        }
    }

    /// Closes the connections idle for too long and drops the pools left with none.
    pub(crate) fn sweep(&self) {
        let pools: Vec<Arc<Pool>> = lock(&self.pools).values().cloned().collect();
        for pool in pools {
            pool.sweep();
        }
        lock(&self.pools).retain(|_, pool| {
            let empty = pool.is_empty();
            if empty {
                pool.drain();
            }
            !empty
        });
    }

    /// Starts the task that sweeps idle connections, once, on the first pool.
    fn ensure_sweeper(self: &Arc<Self>) {
        if self.sweeping.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let period =
            (self.idle_timeout / 4).clamp(Duration::from_millis(50), Duration::from_secs(10));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(period).await;
                let Some(pools) = weak.upgrade() else {
                    return;
                };
                pools.sweep();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use std::future::Future;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use super::{Lease, Pool, PoolTuning, Pools, Protocol, Snoop, Wire, least_busy};
    use crate::tls::intercept::Origin;

    const TIMEOUT: Duration = Duration::from_secs(2);

    /// A listener that accepts connections, holds them, and counts them; with `close` it closes
    /// them at once.
    async fn pod(close: bool) -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::AcqRel);
                if !close {
                    held.push(stream);
                }
            }
        });
        (addr, accepted)
    }

    fn open_of(pools: &Pools) -> usize {
        pools
            .pools
            .lock()
            .unwrap()
            .values()
            .map(|p| match &**p {
                Pool::Http1(pool) => pool.open.load(Ordering::Acquire),
                Pool::Http2(_) => 0,
            })
            .sum()
    }

    #[tokio::test]
    async fn msh_76_a_checkout_cancelled_while_connecting_gives_its_slot_back() {
        let (addr, _) = pod(false).await;
        let pools = Pools::new(Duration::from_secs(60), super::Redirect::default());
        let mut cancelled = 0;
        let limit = Arc::new(AtomicU32::new(1024));
        for _ in 0..50 {
            let before = open_of(&pools);
            let mut checkout =
                Box::pin(pools.checkout(addr, Protocol::Http1, None, None, (TIMEOUT, &limit)));
            // One poll starts the connect; a connect still pending is then cancelled.
            let pending = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(checkout.as_mut().poll(cx).is_pending())
            })
            .await;
            if pending {
                drop(checkout);
                cancelled += 1;
                assert_eq!(open_of(&pools), before, "a cancelled checkout holds a slot");
            }
        }
        assert!(cancelled > 0, "no checkout was cancelled while connecting");
        assert!(
            pools
                .checkout(
                    addr,
                    Protocol::Http1,
                    None,
                    None,
                    (TIMEOUT, &Arc::new(AtomicU32::new(1024)))
                )
                .await
                .is_ok(),
            "the next checkout"
        );
    }

    #[tokio::test]
    async fn gw_138_a_sweep_does_not_forget_a_pod_without_http2() {
        let (addr, accepted) = pod(true).await;
        let pools = Pools::new_with(
            Duration::from_secs(60),
            super::Redirect::default(),
            PoolTuning::gateway(),
        );
        let limit = Arc::new(AtomicU32::new(1024));
        for _ in 0..2 {
            let lease = pools
                .checkout(addr, Protocol::Http2, None, None, (TIMEOUT, &limit))
                .await;
            assert!(lease.err().is_some_and(|e| super::is_not_http2(&e)));
            pools.sweep();
        }
        assert_eq!(accepted.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn msh_77_a_pod_has_at_most_8_pools_and_empty_ones_are_swept() {
        let (addr, _) = pod(true).await;
        let pools = Pools::new(Duration::from_secs(60), super::Redirect::default());
        let mut last = None;
        for n in 0..9 {
            let origin = Arc::new(Origin::for_test(&format!("n{n}.shop.svc")));
            last = Some(
                pools
                    .checkout(
                        addr,
                        Protocol::Http1,
                        Some(&origin),
                        None,
                        (TIMEOUT, &Arc::new(AtomicU32::new(1024))),
                    )
                    .await
                    .err()
                    .expect("the pod closes every handshake"),
            );
        }
        assert_eq!(pools.pools.lock().unwrap().len(), 8, "pools of the pod");
        let ninth = last.unwrap().to_string();
        assert!(ninth.contains("too many pools"), "{ninth}");
        // A pool with a connection stays, the empty ones go and their names can be used again.
        let (plain, _) = pod(false).await;
        let lease = pools
            .checkout(
                plain,
                Protocol::Http1,
                None,
                None,
                (TIMEOUT, &Arc::new(AtomicU32::new(1024))),
            )
            .await
            .unwrap();
        drop(lease);
        pools.sweep();
        assert_eq!(pools.pools.lock().unwrap().len(), 1, "after the sweep");
        let origin = Arc::new(Origin::for_test("n8.shop.svc"));
        let again = pools
            .checkout(
                addr,
                Protocol::Http1,
                Some(&origin),
                None,
                (TIMEOUT, &Arc::new(AtomicU32::new(1024))),
            )
            .await
            .err()
            .expect("the pod closes every handshake")
            .to_string();
        assert!(!again.contains("too many pools"), "{again}");
    }

    async fn get(pools: &Arc<Pools>, addr: SocketAddr, again: Option<&Lease>) -> Lease {
        pools
            .checkout(
                addr,
                Protocol::Http1,
                None,
                again,
                (TIMEOUT, &Arc::new(AtomicU32::new(1024))),
            )
            .await
            .unwrap()
    }

    /// An unrelated close (the pod closed a connection) while a connection closed for being over
    /// the limit has not ended yet leaves the next give-back keeping what the limit allows.
    #[tokio::test]
    async fn cbr_31_an_unrelated_close_does_not_make_the_pool_close_one_more() {
        let (addr, _) = pod(false).await;
        let pools = Pools::new(Duration::from_secs(60), super::Redirect::default());
        let limit = Arc::new(AtomicU32::new(4));
        let lease = async || {
            pools
                .checkout(addr, Protocol::Http1, None, None, (TIMEOUT, &limit))
                .await
                .unwrap()
        };
        let (a, b, c, d) = (lease().await, lease().await, lease().await, lease().await);
        limit.store(2, Ordering::Release);
        let pool = match &**pools.pools.lock().unwrap().values().next().unwrap() {
            Pool::Http1(pool) => pool.clone(),
            Pool::Http2(_) => unreachable!("an HTTP/1 pool"),
        };
        // Nothing yields here: the driver of `a` has not ended when `d` ends.
        drop(a);
        assert_eq!(pool.closing.load(Ordering::Acquire), 1, "a is closed");
        std::mem::forget(d);
        pool.ended(false);
        drop(b);
        drop(c);
        assert_eq!(
            pool.idle.lock().unwrap().len(),
            2,
            "b and c are the two the limit allows"
        );
    }

    #[tokio::test]
    async fn msh_78_a_fresh_checkout_keeps_a_healthy_idle_connection() {
        let (addr, accepted) = pod(false).await;
        let pools = Pools::new(Duration::from_secs(60), super::Redirect::default());
        let mut failed = get(&pools, addr, None).await;
        let idle = get(&pools, addr, None).await;
        drop(idle);
        // The reconnect after the failed one opens a third connection and leaves the idle one.
        failed.discard();
        let fresh = get(&pools, addr, Some(&failed)).await;
        drop(fresh);
        drop(failed);
        let (_a, _b) = (get(&pools, addr, None).await, get(&pools, addr, None).await);
        // The pod counts a connection when it accepts it.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(accepted.load(Ordering::Acquire), 3, "connections accepted");
    }

    #[test]
    fn msh_69_at_the_h2_bound_a_resent_stream_never_takes_the_failed_connection() {
        // (id, requests in flight, closed)
        let conns = [(1usize, 0usize, false), (2, 3, false), (3, 1, true)];
        // No connection to avoid: the least busy one that is open.
        assert_eq!(least_busy(&conns, None), Some(0));
        // The least busy one failed: the next, never the failed one, never a closed one.
        assert_eq!(least_busy(&conns, Some(1)), Some(1));
        // Only the failed connection is left.
        assert_eq!(least_busy(&conns[..1], Some(1)), None);
        assert_eq!(least_busy(&[], None), None);
    }

    async fn snoop(max: &Arc<AtomicU32>) -> Snoop {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        Snoop::new(Wire::Plain(stream), max.clone())
    }

    fn settings(values: &[(u16, u32)], flags: u8) -> Vec<u8> {
        let len = values.len() * 6;
        let mut frame = vec![
            (len >> 16) as u8,
            (len >> 8) as u8,
            len as u8,
            0x4,
            flags,
            0,
            0,
            0,
            0,
        ];
        for (id, value) in values {
            frame.extend_from_slice(&id.to_be_bytes());
            frame.extend_from_slice(&value.to_be_bytes());
        }
        frame
    }

    #[tokio::test]
    async fn msh_50_the_max_concurrent_streams_is_read_from_settings_frames_however_they_are_cut() {
        let max = Arc::new(AtomicU32::new(u32::MAX));
        let mut stream = snoop(&max).await;
        // A frame of another type first, then SETTINGS with other settings around the one.
        let mut bytes = vec![0, 0, 3, 0x6, 0, 0, 0, 0, 0, 1, 2, 3];
        bytes.extend(settings(&[(1, 4096), (3, 7), (4, 65535)], 0));
        for chunk in bytes.chunks(1) {
            stream.feed(chunk);
        }
        assert_eq!(max.load(Ordering::Acquire), 7);
        // An acknowledgement carries none, and a later SETTINGS changes it.
        stream.feed(&settings(&[], 0x1));
        assert_eq!(max.load(Ordering::Acquire), 7);
        stream.feed(&settings(&[(3, 100)], 0));
        assert_eq!(max.load(Ordering::Acquire), 100);
        // Several frames in one read.
        let mut two = settings(&[(3, 5)], 0);
        two.extend(settings(&[(3, 6)], 0));
        stream.feed(&two);
        assert_eq!(max.load(Ordering::Acquire), 6);
    }

    #[tokio::test]
    async fn msh_69_sweep_keeps_h2_pool_while_connect_is_in_flight() {
        let (addr, accepted) = pod(false).await;
        let pools = Pools::new(Duration::from_secs(60), super::Redirect::default());
        let pools_task = pools.clone();
        let origin = Arc::new(Origin::for_test("cart.shop.svc"));
        let handle = tokio::spawn(async move {
            let limit = Arc::new(AtomicU32::new(1024));
            // `Some(&origin)` triggers a TLS handshake against the silent TCP listener so
            // checkout stays in flight with `conns` empty until aborted.
            pools_task
                .checkout(
                    addr,
                    Protocol::Http2,
                    Some(&origin),
                    None,
                    (TIMEOUT, &limit),
                )
                .await
        });
        while accepted.load(Ordering::Acquire) == 0 {
            tokio::task::yield_now().await;
        }
        {
            let map = pools.pools.lock().unwrap();
            assert_eq!(map.len(), 1);
            match &**map.values().next().unwrap() {
                Pool::Http2(h2) => {
                    assert_eq!(h2.conns.lock().unwrap().len(), 0);
                    assert_eq!(h2.pending.load(Ordering::Acquire), 1);
                }
                Pool::Http1(_) => unreachable!("an HTTP/2 pool"),
            }
        }
        pools.sweep();
        assert_eq!(
            pools.pools.lock().unwrap().len(),
            1,
            "sweep must keep an H2 pool while a connect is in flight"
        );
        handle.abort();
        let _ = handle.await;
        pools.sweep();
        assert_eq!(
            pools.pools.lock().unwrap().len(),
            0,
            "sweep drops the empty H2 pool once the pending checkout ends"
        );
    }

    #[tokio::test]
    async fn msh_50_unsent_returns_the_request_with_its_parts() {
        let (addr, _accepted) = pod(false).await;
        let pools = Pools::new(Duration::from_secs(60), super::Redirect::default());
        pools.poison_next();
        let limit = Arc::new(AtomicU32::new(1024));
        let mut lease = pools
            .checkout(addr, Protocol::Http1, None, None, (TIMEOUT, &limit))
            .await
            .unwrap();
        let req = hyper::Request::builder()
            .method(hyper::Method::POST)
            .uri("/cart/items")
            .header("x-test", "one")
            .body(super::Attempt::bodiless())
            .unwrap();
        match lease.send(req).await {
            super::Sent::Unsent(returned) => {
                assert_eq!(returned.method(), hyper::Method::POST);
                assert_eq!(returned.uri(), "/cart/items");
                assert_eq!(returned.headers().get("x-test").unwrap(), "one");
            }
            _ => panic!("expected Sent::Unsent(Request)"),
        }
    }

    #[tokio::test]
    async fn gw_58_gateway_backend_pool_locks_16k_sockbufs_and_64k_h2_windows() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mesh_t = PoolTuning::mesh();
        assert_eq!(mesh_t.h2_stream_window, 512 * 1024);
        assert_eq!(mesh_t.h2_conn_window, 1024 * 1024);
        assert_eq!(mesh_t.sock_buf, None);

        let gw_t = PoolTuning::gateway();
        assert_eq!(gw_t.h2_stream_window, 65_535);
        assert_eq!(gw_t.h2_conn_window, 65_535);
        assert_eq!(gw_t.h2_adaptive_window, Some(false));
        assert_eq!(gw_t.h2_max_send_buf_size, Some(16 * 1024));
        assert_eq!(gw_t.h1_max_buf_size, Some(16 * 1024));
        assert_eq!(gw_t.h2_max_header_list_size, Some(16 * 1024));
        assert_eq!(gw_t.sock_buf, Some(16 * 1024));

        // Dial with gateway sock_buf and pump > 2 MiB to confirm Linux autotuning stays locked.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            while s.read(&mut buf).await.unwrap_or(0) > 0 {}
        });
        let mut client = super::dial_tuned(addr, TIMEOUT, gw_t.sock_buf)
            .await
            .unwrap();
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..33 {
            client.write_all(&chunk).await.unwrap();
        }
        client.shutdown().await.unwrap();
        server.await.unwrap();
        let sock = super::SockRef::from(&client);
        const MAX_KERNEL_BUF: usize = 2 * 16 * 1024;
        assert!(sock.recv_buffer_size().unwrap() <= MAX_KERNEL_BUF);
        assert!(sock.send_buffer_size().unwrap() <= MAX_KERNEL_BUF);
    }
}
