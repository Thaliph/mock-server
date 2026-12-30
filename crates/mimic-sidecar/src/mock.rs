//! Mock mode of the sidecar (spec §8): outbound HTTP/1, h2c and gRPC answered from the egress snapshot,
//! with the drawn latency, the pending cap, the miss log and the `mimic_mock_*` metrics. The
//! matching, the answer and the draw are pure and live in `mimic_core::mock`; this module
//! owns the sockets, the timers and the random numbers.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::error::Error;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::service::Service as HyperService;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use mimic_core::Mode;
use mimic_core::discovery::redact::{self, Redactor};
use mimic_core::discovery::scope::authority_key;
use mimic_core::mock::{
    self, MatchBreakdownTable, Miss, MissingCall, MissingCalls, MissingTable, PodMatchBreakdown,
    Random, SharedBody, TcpPolicy, Tier, breakdown_key,
};
use mimic_core::proxy::authority::{normalise_authority, target_authority};
use mimic_core::proxy::http1::CAPTURE_BODY_LIMIT;
use mimic_core::proxy::tls::Exclusions;
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;

use crate::access::{self, Outcome, truncate_path};
use crate::discovery::CaptureBudget;
use crate::discovery::decode::decode;
use crate::egress::Snapshot;
use crate::exchange::Ctx;
use crate::listener::Direction;
use crate::transport::Stream;

type BoxError = Box<dyn Error + Send + Sync>;
pub(crate) type MockBody = BoxBody<Bytes, Infallible>;

const PROTOCOL_H1: &str = "http1";
const PROTOCOL_H2: &str = "h2";
/// Head limits of the mocked server (spec §8 "Bounds"): 64 KiB and 256 lines, as the codec of
/// §4.1.
const MAX_HEAD: usize = 64 * 1024;
const MAX_HEAD_LINES: usize = 256;
/// Most bytes one read of an HTTP/1 mocked connection returns: under `hyper`'s initial read
/// buffer of 8 KiB, so that the buffer never grows.
const READ_CAP: usize = 4 * 1024;
/// `SETTINGS_MAX_CONCURRENT_STREAMS` of a mocked `h2` connection (spec §8 "Bounds").
const H2_STREAMS: u32 = 256;
/// Signatures written to the log per mode period (spec §8 "Miss").
const MISS_LOG_LIMIT: usize = 256;
/// How long an idle `h2` connection may take to finish after its `GOAWAY`.
const IDLE_GRACE: Duration = Duration::from_secs(1);
const HTTP_PORT: u16 = 80;
const HTTPS_PORT: u16 = 443;
/// Largest mocked body of a request kept for matching: the capture limit of spec §6.
/// The capture budget when the mock has none of discovery's.
const DEFAULT_BUDGET: usize = 8 * 1024 * 1024;
const MAX_MATCHED_BODY: usize = CAPTURE_BODY_LIMIT;

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ResultLabel {
    result: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ReasonLabel {
    reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct DecisionLabel {
    decision: &'static str,
}

/// The pending count and the overload state, under one lock.
#[derive(Default)]
struct Slots {
    pending: usize,
    overloaded: bool,
}

/// What the miss log has written in the current mode period.
#[derive(Default)]
struct MissLog {
    epoch: u64,
    seen: BTreeSet<(&'static str, String, String, String)>,
    limit_written: bool,
}

struct Inner {
    snapshot: Snapshot,
    redactor: Redactor,
    budget: CaptureBudget,
    max_pending: usize,
    slots: Mutex<Slots>,
    pending: Gauge,
    requests: Family<ResultLabel, Counter>,
    misses: Family<ReasonLabel, Counter>,
    connections: Family<DecisionLabel, Counter>,
    miss_log: Mutex<MissLog>,
    /// The calls that the recording does not have, for the controller (spec §8 "Missing calls").
    missing: Mutex<MissingTable>,
    /// Per-endpoint match tier breakdown for the controller (`MCK-27`, #988).
    breakdown: Mutex<MatchBreakdownTable>,
    /// Milliseconds a mocked connection may stay silent in the middle of a request.
    stall_ms: AtomicU64,
    /// `MIMIC_MOCK_PASSTHROUGH`.
    passthrough: OnceLock<Arc<Exclusions>>,
}

/// The mock of a sidecar: answers outbound requests from the snapshot while the mode is
/// `mock`. Cheap to clone.
#[derive(Clone)]
pub struct Mock(Arc<Inner>);

impl Mock {
    /// `max_pending` is `MIMIC_MOCK_MAX_PENDING`. The request bodies being matched are kept
    /// in a capture budget of their own, see [`Mock::with_budget`].
    pub fn new(snapshot: Snapshot, max_pending: usize, redactor: Redactor) -> Mock {
        let budget = CaptureBudget::new(DEFAULT_BUDGET);
        Mock::with_budget(snapshot, max_pending, redactor, budget)
    }

    /// Like [`Mock::new`], keeping the bodies being matched in `budget`
    /// (`MIMIC_DISCOVERY_CAPTURE_BUDGET`), shared with discovery.
    pub fn with_budget(
        snapshot: Snapshot,
        max_pending: usize,
        redactor: Redactor,
        budget: CaptureBudget,
    ) -> Mock {
        Mock(Arc::new(Inner {
            snapshot,
            redactor,
            budget,
            max_pending,
            slots: Mutex::default(),
            pending: Gauge::default(),
            requests: Family::default(),
            misses: Family::default(),
            connections: Family::default(),
            miss_log: Mutex::default(),
            missing: Mutex::default(),
            breakdown: Mutex::default(),
            stall_ms: AtomicU64::new(30_000),
            passthrough: OnceLock::new(),
        }))
    }

    /// How long a mocked connection may stay silent while a request head or body is being
    /// read (the stall of an incomplete prefix, spec §4.1).
    pub fn set_stall(&self, stall: Duration) {
        let ms = u64::try_from(stall.as_millis()).unwrap_or(u64::MAX).max(1);
        self.0.stall_ms.store(ms, Ordering::Relaxed);
    }

    /// The destinations handled as in discovery while in mock (`MIMIC_MOCK_PASSTHROUGH`);
    /// set once, at start.
    pub fn set_passthrough(&self, passthrough: Exclusions) {
        let _ = self.0.passthrough.set(Arc::new(passthrough));
    }

    /// The list of the variable, or the one that the controller made longer (#887).
    pub(crate) fn passthrough(&self) -> Arc<Exclusions> {
        let pulled = self.0.snapshot.mode().lists().passthrough;
        pulled.unwrap_or_else(|| self.0.passthrough.get_or_init(Arc::default).clone())
    }

    /// Exposes the `mimic_mock_*` metrics in `metrics`.
    pub fn register(&self, metrics: &mut Metrics) {
        let registry = metrics.registry_mut();
        registry.register(
            "mock_requests",
            "Outbound requests answered by the mock",
            self.0.requests.clone(),
        );
        registry.register(
            "mock_miss",
            "Mocked requests answered 599",
            self.0.misses.clone(),
        );
        registry.register(
            "mock_pending",
            "Mocked requests pending",
            self.0.pending.clone(),
        );
        registry.register(
            "mock_connections",
            "Outbound connections whose kind was decided in mock",
            self.0.connections.clone(),
        );
    }

    /// True while the sidecar answers outbound traffic itself.
    pub(crate) fn active(&self) -> bool {
        self.0.snapshot.mode().mode() == Mode::Mock
    }

    /// True while the mode is `none` (spec §3): no TLS is intercepted, nothing is recorded.
    pub(crate) fn silent(&self) -> bool {
        self.0.snapshot.mode().mode() == Mode::None
    }

    /// Resolves once the mode is `mock`, at once when it is.
    pub(crate) async fn entered(&self) {
        self.0.snapshot.mode().reaches(Mode::Mock).await;
    }

    /// Resolves once the mode is not `mock`, at once when it is not.
    pub(crate) async fn left(&self) {
        self.0.snapshot.mode().leaves(Mode::Mock).await;
    }

    /// The TCP policy held (spec §8 "Opaque TCP in mock").
    pub(crate) fn tcp(&self) -> TcpPolicy {
        self.0.snapshot.mode().tcp()
    }

    /// Resolves when an open non-HTTP cleartext tunnel to `dst` must close: once the mode is
    /// `mock` with `refuse`. Each entry into `mock` with `relay` counts it as a relayed
    /// connection, once per mode period; `counted` is the period it was counted in already
    /// (spec §8 "Relayed connections" and "Switching").
    pub(crate) async fn guard_tunnel(
        &self,
        dst: SocketAddr,
        traffic: &'static str,
        mut counted: Option<u64>,
    ) {
        let mode = self.0.snapshot.mode();
        loop {
            let Some(epoch) = mode.in_mock().await else {
                return;
            };
            if counted != Some(epoch) {
                mode.tcp_log().relayed(epoch, dst, traffic);
                counted = Some(epoch);
            }
            mode.leaves_relay().await;
        }
    }

    /// A relayed connection to `dst`: counted, kept and logged; returns its mode period.
    pub(crate) fn relayed(&self, dst: SocketAddr, traffic: &'static str) -> u64 {
        self.0.snapshot.mode().relayed(dst, traffic)
    }

    /// A connection that `refuse` closed: logged once per destination and mode period.
    pub(crate) fn refused(&self, dst: SocketAddr, traffic: &'static str) {
        let mode = self.0.snapshot.mode();
        mode.tcp_log().refused(mode.epoch(), dst, traffic);
    }

    pub(crate) fn connection(&self, decision: &'static str) {
        self.0
            .connections
            .get_or_create(&DecisionLabel { decision })
            .inc();
    }

    /// Takes a pending slot, or `None` over the cap (one warning per streak).
    fn admit(&self) -> Option<Pending> {
        let mut slots = self.0.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if slots.pending >= self.0.max_pending {
            if !std::mem::replace(&mut slots.overloaded, true) {
                tracing::warn!(target: "mock", limit = self.0.max_pending, "mock overload");
            }
            return None;
        }
        slots.pending += 1;
        self.0.pending.set(slots.pending as i64);
        Some(Pending(self.clone()))
    }

    /// The missing calls of the last period in `mock`. The list stays after the mode left `mock`,
    /// because it says what to record; a request in flight at the switch still adds its call.
    fn missing(&self) -> MutexGuard<'_, MissingTable> {
        let mut table = self
            .0
            .missing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mode = self.0.snapshot.mode();
        // The epoch first: with a switch between the two reads, the table keeps its calls.
        let epoch = mode.epoch();
        if mode.mode() == Mode::Mock {
            table.enter(epoch);
        }
        table
    }

    /// The missing calls, and the revision of the list.
    pub(crate) fn missing_calls(&self) -> (u64, MissingCalls) {
        self.missing().snapshot()
    }

    /// Epoch-scoped match tier breakdown table (`MCK-27`, #988).
    fn breakdown(&self) -> MutexGuard<'_, MatchBreakdownTable> {
        let mut table = self
            .0
            .breakdown
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mode = self.0.snapshot.mode();
        let epoch = mode.epoch();
        if mode.mode() == Mode::Mock {
            table.enter(epoch);
        }
        table
    }

    /// The match tier breakdown snapshot and its revision (`MCK-27`, #988).
    pub(crate) fn match_breakdown(&self) -> (u64, PodMatchBreakdown) {
        self.breakdown().snapshot()
    }

    /// One miss: counted, and logged once per signature and mode period.
    fn miss(&self, reason: Miss, authority: &str, method: &str, path: &str) {
        self.0
            .misses
            .get_or_create(&ReasonLabel {
                reason: reason.as_str(),
            })
            .inc();
        // The overload answer is logged as "mock overload".
        if reason == Miss::Overload {
            return;
        }
        let epoch = self.0.snapshot.mode().epoch();
        let mut log = self
            .0
            .miss_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if log.epoch != epoch {
            *log = MissLog {
                epoch,
                ..MissLog::default()
            };
        }
        let signature = (
            reason.as_str(),
            authority.to_string(),
            method.to_string(),
            path.to_string(),
        );
        if log.seen.contains(&signature) {
            return;
        }
        if log.seen.len() >= MISS_LOG_LIMIT {
            if !std::mem::replace(&mut log.limit_written, true) {
                tracing::warn!(target: "mock", "mock miss log limit reached");
            }
            return;
        }
        tracing::warn!(
            target: "mock",
            reason = reason.as_str(),
            authority,
            method,
            path,
            "mock miss"
        );
        log.seen.insert(signature);
    }
}

fn default_port(tls: bool) -> u16 {
    if tls { HTTPS_PORT } else { HTTP_PORT }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A pending slot, given back when dropped.
struct Pending(Mock);

impl Drop for Pending {
    fn drop(&mut self) {
        let inner = &self.0.0;
        let mut slots = inner.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.pending = slots.pending.saturating_sub(1);
        inner.pending.set(slots.pending as i64);
        // Back under 7/8 of the cap: the next overload is a new streak.
        if slots.overloaded && slots.pending * 8 < inner.max_pending * 7 {
            slots.overloaded = false;
            tracing::info!(target: "mock", "mock overload ended");
        }
    }
}

struct ThreadRandom;

impl Random for ThreadRandom {
    fn below(&mut self, bound: u64) -> u64 {
        rand::random_range(0..bound.max(1))
    }
}

/// When the first byte of the request being read arrived (the definition of `head_ms`, spec
/// §4.1), noted by the reads of the connection.
struct Clock {
    first: Mutex<Option<Instant>>,
    /// A request is being served: the reads are its body or the next request's lookahead.
    busy: AtomicBool,
    /// An answer was handed to hyper and not yet flushed to the client.
    owed: AtomicBool,
}

impl Clock {
    fn note(&self) {
        if !self.busy.load(Ordering::Acquire) {
            self.first
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(Instant::now);
        }
    }

    /// The first byte of the request that begins to be served.
    fn start(&self) -> Instant {
        self.busy.store(true, Ordering::Release);
        self.first
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_else(Instant::now)
    }

    /// Whether hyper may write now: an interim or final answer of ours is due. Anything else
    /// is hyper's own answer to a request it cannot parse, which spec §8 replaces by a close.
    fn may_write(&self) -> bool {
        self.busy.load(Ordering::Acquire) || self.owed.load(Ordering::Acquire)
    }

    fn release(&self) {
        self.busy.store(false, Ordering::Release);
    }
}

/// The client side of a mocked connection, noting when bytes arrive.
struct Timed {
    inner: Stream,
    clock: Arc<Clock>,
}

impl AsyncRead for Timed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // Short reads keep `hyper`'s adaptive read buffer at its initial size: the buffer of a
        // connection that waits for its answer is then 8 KiB, not the 64 KiB a flood of body
        // bytes would grow it to (spec §8 "Bounds").
        let want = buf.remaining().min(READ_CAP);
        let mut short = ReadBuf::new(buf.initialize_unfilled_to(want));
        let polled = Pin::new(&mut self.inner).poll_read(cx, &mut short);
        let read = short.filled().len();
        if matches!(polled, Poll::Ready(Ok(()))) && read > 0 {
            buf.advance(read);
            self.clock.note();
        }
        polled
    }
}

impl AsyncWrite for Timed {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.clock.may_write() {
            return Poll::Ready(Ok(buf.len()));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let polled = Pin::new(&mut self.inner).poll_flush(cx);
        if matches!(polled, Poll::Ready(Ok(()))) && !self.clock.busy.load(Ordering::Acquire) {
            self.clock.owed.store(false, Ordering::Release);
        }
        polled
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// The service of a mocked connection: one future per request.
struct Service(Arc<Conn>);

impl HyperService<Request<Incoming>> for Service {
    type Response = Response<MockBody>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn call(&self, request: Request<Incoming>) -> Self::Future {
        let conn = self.0.clone();
        Box::pin(async move { conn.serve(request).await })
    }
}

/// The streams of a mocked `h2` connection, for its idle timeout: how many are open, and when
/// the last one began or ended.
struct Streams {
    open: AtomicUsize,
    active: Mutex<tokio::time::Instant>,
}

impl Streams {
    fn new() -> Streams {
        Streams {
            open: AtomicUsize::new(0),
            active: Mutex::new(tokio::time::Instant::now()),
        }
    }

    fn touch(&self) {
        *self.active.lock().unwrap_or_else(PoisonError::into_inner) = tokio::time::Instant::now();
    }

    fn last_active(&self) -> tokio::time::Instant {
        *self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// An open stream, counted until the service future ends (answered or dropped).
struct Open<'a>(&'a Streams);

impl<'a> Open<'a> {
    fn new(streams: &'a Streams) -> Open<'a> {
        streams.open.fetch_add(1, Ordering::AcqRel);
        streams.touch();
        Open(streams)
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::AcqRel);
        self.0.touch();
    }
}

/// One mocked connection.
pub(crate) struct Conn {
    streams: Streams,
    mock: Mock,
    ctx: Ctx,
    /// Notes the first byte of each request of an HTTP/1 connection; an `h2` stream starts
    /// when its head is delivered.
    clock: Option<Arc<Clock>>,
    protocol: &'static str,
}

/// An exchange being served. Dropped before it was answered, it is a client abort: the
/// service future is dropped when the client closes the connection.
struct Flight {
    conn: Arc<Conn>,
    authority: String,
    method: String,
    path: String,
    started: Instant,
    /// When the request was handed over, and the time spent waiting for the simulated latency:
    /// the sidecar's own time (spec §9) is the difference.
    entered: Instant,
    slept: Duration,
    answered: bool,
    /// Snapshot `mock_set` captured at lookup time (#610).
    mock_set: Option<Arc<str>>,
    /// Held until the answer is returned.
    slot: Option<Pending>,
}

impl Flight {
    /// Counts the miss, and logs it with the path as the access line writes it.
    fn miss(&self, reason: Miss) {
        let path = truncate_path(&redact::path(&self.path)).to_string();
        self.conn
            .mock
            .miss(reason, &self.authority, &self.method, &path);
    }

    /// Notes the call for the list of the missing calls, with the scope key and the path that a
    /// recording of it would have. `target` is the authority as received: the detectors need it.
    fn missing(&self, reason: Miss, target: Option<&str>, headers: &HeaderMap) {
        let ctx = &self.conn.ctx;
        let content_types = headers
            .get_all(header::CONTENT_TYPE)
            .iter()
            .filter_map(|value| value.to_str().ok());
        let call = MissingCall::new(
            reason,
            authority_key(target, default_port(ctx.tls), ctx.sni.as_deref(), ctx.dst),
            &self.method,
            &self.path,
            mock::is_grpc(self.conn.clock.is_none(), content_types),
        );
        if let Some(call) = call {
            self.conn.mock.missing().record(call, unix_now());
        }
    }

    fn record_breakdown(
        &self,
        target: Option<&str>,
        headers: &HeaderMap,
        outcome: Result<Tier, ()>,
    ) {
        let ctx = &self.conn.ctx;
        let content_types = headers
            .get_all(header::CONTENT_TYPE)
            .iter()
            .filter_map(|value| value.to_str().ok());
        let auth = authority_key(target, default_port(ctx.tls), ctx.sni.as_deref(), ctx.dst);
        let key = breakdown_key(
            &auth,
            &self.method,
            &self.path,
            mock::is_grpc(self.conn.clock.is_none(), content_types),
        );
        let mut table = self.conn.mock.breakdown();
        match outcome {
            Ok(tier) => table.record_tier(&key, tier),
            Err(()) => table.record_miss(&key),
        }
    }

    fn answer(
        mut self,
        response: &mock::Response,
        mock: &'static str,
        miss: Option<Miss>,
        bytes_in: u64,
    ) {
        self.answered = true;
        let head = self.started.elapsed();
        let ctx = &self.conn.ctx;
        ctx.proxy.overhead(
            ctx.direction,
            self.entered.elapsed().saturating_sub(self.slept),
        );
        let protocol = self.conn.protocol;
        let bytes_out = response.body().len() as u64;
        ctx.proxy.request(
            ctx.direction,
            protocol,
            &self.authority,
            Some(response.status),
            head,
        );
        ctx.proxy
            .bytes(ctx.direction, protocol, bytes_in, bytes_out);
        self.conn
            .mock
            .0
            .requests
            .get_or_create(&ResultLabel { result: mock })
            .inc();
        let grpc_status = response
            .trailers
            .iter()
            .find(|(name, _)| name == "grpc-status")
            .and_then(|(_, value)| value.parse().ok());
        access::exchange(&access::Exchange {
            direction: ctx.direction,
            protocol,
            dst: ctx.dst,
            authority: std::mem::take(&mut self.authority),
            method: Some(std::mem::take(&mut self.method)),
            path: Some(std::mem::take(&mut self.path)).filter(|p| !p.is_empty()),
            status: Some(response.status),
            grpc_status,
            upgrade: false,
            tls: ctx.tls,
            mesh_tls: false,
            peer: None,
            sni: None,
            outcome: Outcome::Ok,
            duration: Some(head),
            head: Some(head),
            bytes_in,
            bytes_out,
            mock: Some(mock),
            mock_miss: miss.map(Miss::as_str),
            mock_set: self.mock_set.take(),
            load_run: None,
            backend: None,
            upstream: None,
            attempts: None,
            listener: None,
            route: None,
            rule: None,
            timeout: None,
            mirrored: false,
            reason: None,
            fault: None,
            fault_delay_ms: None,
            decision: (ctx.direction == Direction::Outbound).then_some(access::RouteDecision {
                path_kind: Some("mock"),
                decision_reason: Some("mock_mode"),
                view_etag: None,
                view_age_ms: None,
            }),
        });
        if let Some(clock) = &self.conn.clock {
            clock.owed.store(true, Ordering::Release);
            clock.release();
        }
        // The slot goes with the flight, at the return of the answer.
        drop(self.slot.take());
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        let ctx = &self.conn.ctx;
        let protocol = self.conn.protocol;
        ctx.proxy
            .request_unobserved(ctx.direction, protocol, &self.authority);
        access::exchange(&access::Exchange {
            direction: ctx.direction,
            protocol,
            dst: ctx.dst,
            authority: std::mem::take(&mut self.authority),
            method: Some(std::mem::take(&mut self.method)),
            path: Some(std::mem::take(&mut self.path)).filter(|p| !p.is_empty()),
            status: None,
            grpc_status: None,
            upgrade: false,
            tls: ctx.tls,
            mesh_tls: false,
            peer: None,
            sni: None,
            outcome: Outcome::ClientAbort,
            duration: Some(self.started.elapsed()),
            head: None,
            bytes_in: 0,
            bytes_out: 0,
            mock: None,
            mock_miss: None,
            mock_set: None,
            load_run: None,
            backend: None,
            upstream: None,
            attempts: None,
            listener: None,
            route: None,
            rule: None,
            timeout: None,
            mirrored: false,
            reason: None,
            fault: None,
            fault_delay_ms: None,
            decision: (ctx.direction == Direction::Outbound).then_some(access::RouteDecision {
                path_kind: Some("mock"),
                decision_reason: Some("mock_mode"),
                view_etag: None,
                view_age_ms: None,
            }),
        });
        if let Some(clock) = &self.conn.clock {
            clock.release();
        }
    }
}

/// The hyper response of a mocked answer. The body is the index's own bytes, not a copy.
fn http_response(response: &mock::Response, close: bool) -> Response<MockBody> {
    let body = response
        .shared_body()
        .filter(|b| !b.as_ref().is_empty())
        .map_or_else(Bytes::new, Bytes::from_owner);
    let body = Full::new(body);
    let body: MockBody = if response.trailers.is_empty() {
        body.boxed()
    } else {
        body.with_trailers(std::future::ready(Some(Ok(trailer_map(response)))))
            .boxed()
    };
    let mut out = Response::new(body);
    *out.status_mut() = StatusCode::from_u16(response.status).unwrap_or(StatusCode::BAD_GATEWAY);
    for (name, value) in &response.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            out.headers_mut().append(name, value);
        }
    }
    if close {
        out.headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    out
}

/// The body of a replayed gRPC stream (spec §8, "Answer"): the first message, then each step
/// at its due time after the head, then the trailers. It holds the shared answer, one timer
/// and the pending slot of the request; dropping it (the stream ended, the client reset it or
/// closed the connection, the connection was torn down) releases all three.
struct Replay {
    conn: Arc<Conn>,
    body: SharedBody,
    /// When each step is due, in milliseconds after `head`.
    offsets: Vec<u64>,
    head: tokio::time::Instant,
    first_sent: bool,
    next: usize,
    timer: Option<Pin<Box<Sleep>>>,
    trailers: Option<HeaderMap>,
    /// Bytes of the steps written, added to the byte counters when the stream is over.
    written: u64,
    _slot: Option<Pending>,
}

impl Body for Replay {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let this = &mut *self;
        if !this.first_sent {
            this.first_sent = true;
            let first = Bytes::from_owner(this.body.clone());
            return Poll::Ready(Some(Ok(Frame::data(first))));
        }
        if let Some(offset) = this.offsets.get(this.next) {
            let due = this.head + Duration::from_millis(*offset);
            let timer = this
                .timer
                .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(due)));
            if timer.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            this.timer = None;
            let frame = this.body.frame(this.next);
            this.next += 1;
            if let Some(frame) = frame {
                this.written += AsRef::<[u8]>::as_ref(&frame).len() as u64;
                return Poll::Ready(Some(Ok(Frame::data(Bytes::from_owner(frame)))));
            }
        }
        Poll::Ready(this.trailers.take().map(|t| Ok(Frame::trailers(t))))
    }

    fn is_end_stream(&self) -> bool {
        self.first_sent && self.next >= self.offsets.len() && self.trailers.is_none()
    }

    // The default (no length known) on purpose: a replay does not announce its length (spec §8),
    // as its later messages and its end depend on the clock and on the client.
    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        let ctx = &self.conn.ctx;
        ctx.proxy
            .bytes(ctx.direction, self.conn.protocol, 0, self.written);
    }
}

/// The trailers of a mocked answer, as hyper sends them.
fn trailer_map(response: &mock::Response) -> HeaderMap {
    let mut trailers = HeaderMap::new();
    for (name, value) in &response.trailers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            trailers.append(name, value);
        }
    }
    trailers
}

impl Mock {
    /// Serves the HTTP/1 connection `stream` (the bytes read to detect it are its prefix),
    /// whose first byte arrived at `first`, until it ends. Nothing is sent to the destination.
    pub(crate) async fn serve_http1(
        &self,
        ctx: Ctx,
        stream: Stream,
        first: Instant,
        stopped: impl Future<Output = ()>,
        mut abort: Pin<&mut (impl Future<Output = ()> + Send)>,
    ) {
        let clock = Arc::new(Clock {
            first: Mutex::new(Some(first)),
            busy: AtomicBool::new(false),
            owed: AtomicBool::new(false),
        });
        let conn = Arc::new(Conn {
            streams: Streams::new(),
            mock: self.clone(),
            ctx,
            clock: Some(clock.clone()),
            protocol: PROTOCOL_H1,
        });
        let ctx = conn.ctx.clone();
        let service = Service(conn);
        let io = TokioIo::new(Timed {
            inner: stream,
            clock,
        });
        let stall = Duration::from_millis(self.0.stall_ms.load(Ordering::Relaxed));
        let served = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(stall)
            .max_buf_size(MAX_HEAD)
            .max_headers(MAX_HEAD_LINES)
            .serve_connection(io, service);
        let mut served = std::pin::pin!(served);
        // The end of the grace, or a switch back to discovery (spec §8 "Switching").
        let stopped = async {
            tokio::select! {
                () = stopped => {}
                () = self.left() => {}
            }
        };
        let ended = tokio::select! {
            r = served.as_mut() => Some(r),
            () = stopped => {
                // The requests read are answered, then the connection closes.
                served.as_mut().graceful_shutdown();
                tokio::select! {
                    r = served.as_mut() => Some(r),
                    () = abort.as_mut() => None,
                }
            }
            () = abort.as_mut() => None,
        };
        if let Some(Err(e)) = ended {
            if e.is_parse() || e.is_parse_too_large() || e.is_parse_status() {
                self.unframed(&ctx);
            }
            tracing::debug!(target: "mock", error = %e, "mocked connection ended");
        }
    }
}

impl Mock {
    /// Serves the HTTP/2 connection `stream` (the bytes read to detect it, the preface, are
    /// its prefix) until it ends: each stream is answered on its own, `gRPC` included.
    /// Nothing is sent to the destination.
    pub(crate) async fn serve_h2(
        &self,
        ctx: Ctx,
        stream: Stream,
        stopped: impl Future<Output = ()>,
        mut abort: Pin<&mut (impl Future<Output = ()> + Send)>,
    ) {
        let conn = Arc::new(Conn {
            streams: Streams::new(),
            mock: self.clone(),
            ctx,
            clock: None,
            protocol: PROTOCOL_H2,
        });
        let dst = conn.ctx.dst;
        let idle = Duration::from_millis(self.0.stall_ms.load(Ordering::Relaxed));
        let served = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .timer(TokioTimer::new())
            .max_concurrent_streams(H2_STREAMS)
            .max_header_list_size(MAX_HEAD as u32)
            .serve_connection(TokioIo::new(stream), Service(conn.clone()));
        let mut served = std::pin::pin!(served);
        let stopped = async {
            tokio::select! {
                () = stopped => {}
                () = self.left() => {}
            }
        };
        let mut stopped = std::pin::pin!(stopped);
        // A connection with no stream open for `idle` gets `GOAWAY`, as the header-read
        // timeout of an HTTP/1 mocked connection closes it (spec §8): one deadline, moved
        // by the activity of the streams.
        let deadline = tokio::time::sleep_until(conn.streams.last_active() + idle);
        let mut deadline = std::pin::pin!(deadline);
        let ended = loop {
            tokio::select! {
                r = served.as_mut() => break Some(r),
                () = stopped.as_mut() => {
                    // The streams open are answered, then the connection closes (`GOAWAY`).
                    served.as_mut().graceful_shutdown();
                    break tokio::select! {
                        r = served.as_mut() => Some(r),
                        () = abort.as_mut() => None,
                    };
                }
                () = abort.as_mut() => break None,
                () = deadline.as_mut() => {
                    let due = conn.streams.last_active() + idle;
                    if conn.streams.open.load(Ordering::Acquire) > 0 || due > tokio::time::Instant::now() {
                        // Busy, or active since the deadline was set: wait for the next one.
                        let next = if conn.streams.open.load(Ordering::Acquire) > 0 {
                            tokio::time::Instant::now() + idle
                        } else {
                            due
                        };
                        deadline.as_mut().reset(next);
                        continue;
                    }
                    tracing::debug!(target: "mock", %dst, "mocked h2 connection idle");
                    served.as_mut().graceful_shutdown();
                    break tokio::select! {
                        r = served.as_mut() => Some(r),
                        () = tokio::time::sleep(IDLE_GRACE) => None,
                        () = abort.as_mut() => None,
                    };
                }
            }
        };
        if let Some(Err(e)) = ended {
            tracing::debug!(target: "mock", %dst, error = %e, "mocked h2 connection ended");
        }
    }

    /// A request the server cannot parse: the connection was closed without an answer, and
    /// the exchange counts with `status_class="none"` (spec §8, PRX-21).
    fn unframed(&self, ctx: &Ctx) {
        let authority = ctx.dst.to_string();
        ctx.proxy
            .request_unobserved(ctx.direction, PROTOCOL_H1, &authority);
        access::exchange(&access::Exchange {
            direction: ctx.direction,
            protocol: PROTOCOL_H1,
            dst: ctx.dst,
            authority,
            method: None,
            path: None,
            status: None,
            grpc_status: None,
            upgrade: false,
            tls: ctx.tls,
            mesh_tls: false,
            peer: None,
            sni: None,
            outcome: Outcome::Unframed,
            duration: None,
            head: None,
            bytes_in: 0,
            bytes_out: 0,
            mock: None,
            mock_miss: None,
            mock_set: None,
            load_run: None,
            backend: None,
            upstream: None,
            attempts: None,
            listener: None,
            route: None,
            rule: None,
            timeout: None,
            mirrored: false,
            reason: None,
            fault: None,
            fault_delay_ms: None,
            decision: (ctx.direction == Direction::Outbound).then_some(access::RouteDecision {
                path_kind: Some("mock"),
                decision_reason: Some("mock_mode"),
                view_etag: None,
                view_age_ms: None,
            }),
        });
    }
}

impl Mock {
    /// The mocked side of a forwarded `h2` connection that switched to mock: its next streams
    /// are answered by [`Conn::serve`].
    pub(crate) fn switched_h2(&self, ctx: Ctx) -> Arc<Conn> {
        self.connection("mocked");
        Arc::new(Conn {
            streams: Streams::new(),
            mock: self.clone(),
            ctx,
            clock: None,
            protocol: PROTOCOL_H2,
        })
    }

    /// The mocked side of a mesh-routed connection (spec §7.9): each of its requests, HTTP/1 or
    /// `h2`, is answered by [`Conn::serve`] while the mode is `mock`.
    pub(crate) fn switched_mesh(&self, ctx: Ctx, h2: bool) -> Arc<Conn> {
        self.connection("mocked");
        Arc::new(Conn {
            streams: Streams::new(),
            mock: self.clone(),
            ctx,
            clock: None,
            protocol: if h2 { PROTOCOL_H2 } else { PROTOCOL_H1 },
        })
    }
}

impl Conn {
    pub(crate) async fn serve(
        self: &Arc<Conn>,
        request: Request<Incoming>,
    ) -> Result<Response<MockBody>, BoxError> {
        let _open = Open::new(&self.streams);
        let entered = Instant::now();
        let started = self
            .clock
            .as_ref()
            .map_or_else(Instant::now, |clock| clock.start());
        let (parts, body) = request.into_parts();
        let target = target_authority(
            parts.uri.authority().map(|a| a.as_str()),
            parts
                .headers
                .get(header::HOST)
                .and_then(|h| h.to_str().ok()),
        );
        let ctx = &self.ctx;
        let authority = target.map_or_else(
            || ctx.dst.to_string(),
            |raw| normalise_authority(raw, default_port(ctx.tls)),
        );
        let mut flight = Flight {
            conn: self.clone(),
            authority,
            method: parts.method.as_str().to_string(),
            path: parts.uri.path().to_string(),
            started,
            entered,
            slept: Duration::ZERO,
            answered: false,
            mock_set: None,
            slot: None,
        };
        // The cap comes first: an overloaded sidecar reads nothing more of the request.
        let Some(slot) = self.mock.admit() else {
            flight.miss(Miss::Overload);
            flight.record_breakdown(target, &parts.headers, Err(()));
            let response = Miss::Overload.response();
            // An HTTP/1 connection is closed (the unread body cannot be skipped); an h2
            // stream is reset by `h2` with `NO_ERROR` once this answer ends, its body being
            // dropped unread.
            let out = http_response(&response, self.clock.is_some());
            flight.answer(&response, "miss", Some(Miss::Overload), 0);
            return Ok(out);
        };
        flight.slot = Some(slot);

        let refused = if parts.method == Method::CONNECT {
            Some(Miss::Connect)
        } else if parts.headers.contains_key(header::UPGRADE) {
            Some(Miss::Upgrade)
        } else {
            None
        };
        if let Some(reason) = refused {
            flight.miss(reason);
            flight.missing(reason, target, &parts.headers);
            flight.record_breakdown(target, &parts.headers, Err(()));
            let response = reason.response();
            let out = http_response(&response, false);
            flight.answer(&response, "miss", Some(reason), 0);
            return Ok(out);
        }

        let (matched, reservation, bytes_in) = read_body(&self.mock, body).await?;
        let Decision {
            response,
            label,
            tier,
            miss,
            delay,
            offsets,
            mock_set,
        } = self.decide(&parts, target, matched.as_deref());
        flight.mock_set = mock_set;
        if let Some(reason) = miss {
            flight.miss(reason);
            flight.missing(reason, target, &parts.headers);
            flight.record_breakdown(target, &parts.headers, Err(()));
        } else if let Some(tier) = tier {
            flight.record_breakdown(target, &parts.headers, Ok(tier));
        }
        // From here the answer is all that is held: the body and the index are let go before
        // the wait (spec §8 "Bounds").
        drop((matched, reservation, parts));
        if delay > 0 {
            let due = tokio::time::Instant::from_std(started) + Duration::from_millis(delay);
            let sleeping = Instant::now();
            tokio::time::sleep_until(due).await;
            flight.slept = sleeping.elapsed();
        }
        let mut out = http_response(&response, false);
        if let Some(body) = response.shared_body().filter(|b| !b.steps().is_empty()) {
            // A stream: the slot goes with the body, to the end of the replay.
            *out.body_mut() = Replay {
                conn: self.clone(),
                body,
                offsets,
                head: tokio::time::Instant::now(),
                first_sent: false,
                next: 0,
                timer: None,
                trailers: Some(trailer_map(&response)),
                written: 0,
                _slot: flight.slot.take(),
            }
            .boxed();
        }
        flight.answer(&response, label, miss, bytes_in);
        Ok(out)
    }
}

struct Decision {
    response: mock::Response,
    label: &'static str,
    tier: Option<Tier>,
    miss: Option<Miss>,
    delay: u64,
    offsets: Vec<u64>,
    mock_set: Option<Arc<str>>,
}

impl Conn {
    /// The answer to a request, the label of its tier or `miss`, the miss, and the delay in
    /// milliseconds. Holds the snapshot only for the time of the call.
    fn decide(
        &self,
        parts: &hyper::http::request::Parts,
        target: Option<&str>,
        body: Option<&[u8]>,
    ) -> Decision {
        let ctx = &self.ctx;
        let decoded = body.and_then(|data| {
            let encoding = parts
                .headers
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok());
            decode(data, encoding).ok()
        });
        let headers: Vec<(&str, &str)> = parts
            .headers
            .iter()
            .filter_map(|(n, v)| Some((n.as_str(), v.to_str().ok()?)))
            .collect();
        let request = mock::Request {
            method: parts.method.as_str(),
            target,
            tls: ctx.tls,
            sni: ctx.sni.as_deref(),
            dst: ctx.dst,
            h2: self.clock.is_none(),
            path: parts.uri.path(),
            query: parts.uri.query().unwrap_or_default(),
            headers: &headers,
            body: decoded.as_deref(),
        };
        let inner = &self.mock.0;
        let without_a_set = |reason: Miss| Decision {
            response: reason.response(),
            label: "miss",
            tier: None,
            miss: Some(reason),
            delay: 0,
            offsets: Vec::new(),
            mock_set: None,
        };
        if !inner.snapshot.mode().known() {
            return without_a_set(Miss::ModeUnknown);
        }
        let Some((index, mock_set)) = inner.snapshot.current() else {
            return without_a_set(Miss::Authority);
        };
        let mode = inner.snapshot.mode();
        let policy = mode.matching();
        let match_headers = mode.match_headers();
        let redactor = mode
            .lists()
            .redactor
            .unwrap_or_else(|| inner.redactor.clone());
        match index.lookup_with_headers(&redactor, &request, policy, &match_headers) {
            Ok(hit) => {
                let factor = inner.snapshot.mode().factor();
                let delay = mock::draw(hit.latency, factor, &mut ThreadRandom);
                let response = hit.response(parts.method.as_str());
                let delays: Vec<u64> = response.steps().iter().map(|s| s.delay_ms).collect();
                Decision {
                    response,
                    label: hit.tier.as_str(),
                    tier: Some(hit.tier),
                    miss: None,
                    delay,
                    offsets: mock::offsets(&delays, factor),
                    mock_set,
                }
            }
            Err(reason) => Decision {
                response: reason.response(),
                label: "miss",
                tier: None,
                miss: Some(reason),
                delay: 0,
                offsets: Vec::new(),
                mock_set,
            },
        }
    }
}

/// Reads the body of a request: its first 256 KiB are kept for matching when the capture
/// budget allows (else the body is matched as absent), the rest is read and dropped.
async fn read_body(
    mock: &Mock,
    mut body: Incoming,
) -> Result<(Option<Vec<u8>>, crate::discovery::Reservation, u64), BoxError> {
    let mut reservation = mock.0.budget.reservation();
    let mut kept: Vec<u8> = Vec::new();
    let mut absent = false;
    let mut total = 0u64;
    // A declared length is reserved at once and in full: a body that does not fit the budget
    // is absent from the first byte, and the buffer is exact, with no growth slack.
    let mut upfront = 0usize;
    if let Some(declared) = body.size_hint().exact() {
        match usize::try_from(declared) {
            Ok(n) if n <= MAX_MATCHED_BODY && reservation.grow(n) => {
                upfront = n;
                kept.reserve_exact(n);
            }
            _ => absent = true,
        }
    }
    let stall = Duration::from_millis(mock.0.stall_ms.load(Ordering::Relaxed));
    loop {
        // A client that stops sending does not hold a pending slot for ever.
        let frame = match tokio::time::timeout(stall, body.frame()).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(_) => {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "request body stalled",
                )));
            }
        };
        let Ok(data) = frame.map_err(BoxError::from)?.into_data() else {
            continue;
        };
        total += data.len() as u64;
        if absent {
            continue;
        }
        if kept.len() + data.len() > MAX_MATCHED_BODY
            || (upfront == 0 && !reservation.grow(data.len()))
        {
            absent = true;
            reservation.shrink(if upfront > 0 { upfront } else { kept.len() });
            kept = Vec::new();
            continue;
        }
        kept.extend_from_slice(&data);
    }
    let kept = (!absent && !kept.is_empty()).then_some(kept);
    Ok((kept, reservation, total))
}
