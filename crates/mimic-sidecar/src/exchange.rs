//! Observation of HTTP exchanges (spec §4.1, §9). HTTP/1: an [`Http1Tracker`] fed with the
//! events of the codec writes the access line and the RED metrics of each exchange. HTTP/2:
//! body wrappers that count the bytes relayed and a [`Tracker`] that does the same; the
//! wrappers forward every frame, size hint and end-of-stream signal unchanged, so framing is
//! not altered.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{self, HeaderMap};
use hyper::{Request, Response, StatusCode};
use mimic_core::log_limit::{Line, LogLimit};
use mimic_core::mesh::admission::Refusal;
use mimic_core::mesh::fault;
use mimic_core::mesh::reason::Reason;
use mimic_core::mesh::timeout::Kind;
use mimic_core::proxy::authority::{normalise_authority, target_authority};
use mimic_core::proxy::http1::{CAPTURE_BODY_LIMIT, Captured, Event, RequestHead, Side};

use crate::access::{self, Outcome};
use crate::discovery::{Capture, Meta, Tap};
use crate::listener::Direction;
use crate::load::Watch;
use crate::red::ProxyMetrics;

/// Default port of a `Host` header on plain HTTP, removed by the authority normalisation.
const HTTP_PORT: u16 = 80;
/// The same over TLS (intercepted connections).
const HTTPS_PORT: u16 = 443;

const PROTOCOL_H2: &str = "h2";

/// What the observation of a connection needs to know about it.
#[derive(Clone)]
pub struct Ctx {
    pub direction: Direction,
    pub dst: SocketAddr,
    /// The exchanges are decrypted by interception (spec §5).
    pub tls: bool,
    /// The exchanges are decrypted by mesh mTLS (spec §7.13).
    pub mesh_tls: bool,
    /// Application identity of the mesh peer (`<namespace>/<application>`), when `mesh_tls`.
    pub peer: Option<String>,
    /// The normalised SNI of the connection, when there is one.
    pub sni: Option<String>,
    pub proxy: ProxyMetrics,
    /// True once the connections left at the end of the shutdown grace are being closed.
    pub aborted: tokio::sync::watch::Receiver<bool>,
    /// The limit of the refusal lines of the sidecar or gateway instance.
    pub refusals: Refusals,
    /// Outbound routing decision when relaying outside the mesh HTTP server (#969).
    pub decision: Option<access::RouteDecision>,
}

/// The limit of the access lines of refusals (spec §9 "Refusal lines"): one per sidecar or
/// gateway instance, with one window per pair of `direction` and `reason` (at most 10).
#[derive(Clone)]
pub struct Refusals {
    started: Instant,
    limit: Arc<Mutex<LogLimit<(&'static str, &'static str)>>>,
}

impl Default for Refusals {
    fn default() -> Refusals {
        Refusals {
            started: Instant::now(),
            limit: Arc::default(),
        }
    }
}

impl Refusals {
    /// Whether the access line of an answer with `reason` is written.
    fn line(&self, direction: Direction, reason: Option<Reason>) -> bool {
        match reason {
            Some(
                reason @ (Reason::NoRoute
                | Reason::InvalidRequest
                | Reason::Unsupported
                | Reason::Misdirected),
            ) => self.limited(direction, reason.as_str()),
            _ => true,
        }
    }

    /// Asks the limit of `reason`, which first writes the WARN line of a window with skipped
    /// lines. The client alone causes such an answer.
    fn limited(&self, direction: Direction, reason: &'static str) -> bool {
        let line = self
            .limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .refusal((direction.as_str(), reason), self.started.elapsed());
        match line {
            Line::Write => true,
            Line::Skip => false,
            Line::Warn { suppressed } => {
                tracing::warn!(
                    direction = direction.as_str(),
                    reason,
                    suppressed,
                    "refusal log limit reached"
                );
                true
            }
        }
    }
}

/// Request body bytes seen so far, and whether the client side of the body failed.
#[derive(Default)]
pub(crate) struct RequestCount {
    bytes: AtomicU64,
    failed: AtomicBool,
    /// The body ended.
    ended: AtomicBool,
    /// The length of the body, when the head tells it.
    length: Option<u64>,
    /// The request went to a pod.
    tried: AtomicBool,
    /// An HTTP/1.1 pod got bytes of the request.
    written_http1: AtomicBool,
}

impl RequestCount {
    /// The whole body was read. `hyper` does not read the end of one whose length is complete.
    fn whole(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
            || self
                .length
                .is_some_and(|length| self.bytes.load(Ordering::Relaxed) >= length)
    }

    /// Gateway: the client ended the request in a way that costs a pod its connection (spec §7.10
    /// "Routing reserve"). `answered`: the request ended, and not by a reset of the client.
    pub(crate) fn wasted(&self, answered: bool) -> bool {
        self.tried.load(Ordering::Relaxed)
            && (!answered
                || self.failed.load(Ordering::Relaxed)
                || self.written_http1.load(Ordering::Relaxed) && !self.whole())
    }
}

/// The request body, counted.
pub(crate) struct ReqBody {
    inner: Incoming,
    /// The request carried a `content-length`: only then is the length known to hand on.
    sized: bool,
    count: Arc<RequestCount>,
    /// Copies the body for discovery (spec §6).
    tee: Option<Tee>,
    /// Resets the gateway stream idle deadline when request body bytes arrive (`GW-58`).
    idle: Option<Arc<crate::gateway::idle::IdleWatch>>,
}

/// The exchange being captured, shared by the request side, the response side and the tracker.
type SharedCapture = Arc<Mutex<Option<Capture>>>;

/// Copies the body frames that pass into the [`Capture`] of the exchange, up to the capture
/// limit; the frames themselves are forwarded unchanged.
struct Tee {
    capture: SharedCapture,
    request: bool,
    kept: usize,
    ended: bool,
    /// A gRPC response: when each chunk arrived, from the response head (spec §6.4).
    clock: Option<Instant>,
}

impl Tee {
    fn new(capture: &SharedCapture, request: bool) -> Tee {
        Tee {
            capture: capture.clone(),
            request,
            kept: 0,
            ended: false,
            clock: None,
        }
    }

    /// Notes when the chunks of the body arrive.
    fn timed(mut self) -> Self {
        self.clock = Some(Instant::now());
        self
    }

    fn with(&self, f: impl FnOnce(&mut Capture)) {
        let mut capture = self.capture.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(capture) = capture.as_mut() {
            f(capture);
        }
    }

    fn data(&mut self, data: &[u8]) {
        let take = data.len().min(CAPTURE_BODY_LIMIT - self.kept);
        if take == 0 {
            return;
        }
        self.kept += take;
        let bytes = data[..take].to_vec();
        let captured = if self.request {
            Captured::RequestBody(bytes)
        } else {
            Captured::ResponseBody(bytes)
        };
        let end = self.kept;
        let ms = self
            .clock
            .map(|clock| u64::try_from(clock.elapsed().as_millis()).unwrap_or(u64::MAX));
        self.with(|capture| {
            capture.push(captured);
            if let Some(ms) = ms {
                capture.mark(end, ms);
            }
        });
    }

    /// The response trailers, as header lines (spec §6.4).
    fn trailers(&self, trailers: &HeaderMap) {
        let mut lines = Vec::new();
        for (name, value) in trailers {
            lines.extend_from_slice(name.as_str().as_bytes());
            lines.extend_from_slice(b": ");
            lines.extend_from_slice(value.as_bytes());
            lines.extend_from_slice(b"\r\n");
        }
        self.with(|capture| capture.trailers(lines));
    }

    /// The body is complete: `total` payload bytes went through.
    fn end(&mut self, total: u64) {
        if self.ended {
            return;
        }
        self.ended = true;
        let request = self.request;
        self.with(|capture| {
            if request {
                capture.request_end(total);
            } else {
                capture.response_end(total);
            }
        });
    }
}

impl ReqBody {
    /// A body over `inner` with no observation.
    #[cfg(test)]
    pub(crate) fn plain(inner: Incoming) -> ReqBody {
        ReqBody {
            inner,
            sized: false,
            count: Arc::default(),
            tee: None,
            idle: None,
        }
    }

    /// Attaches the gateway stream idle watchdog (`GW-58`).
    pub(crate) fn set_idle(&mut self, idle: Arc<crate::gateway::idle::IdleWatch>) {
        self.idle = Some(idle);
    }
}

impl Body for ReqBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let this = &mut *self;
        let mut polled = Pin::new(&mut this.inner).poll_frame(cx);
        match &mut polled {
            Poll::Ready(Some(Ok(frame))) => {
                if this.idle.is_some()
                    && let Some(trailers) = frame.trailers_mut()
                {
                    crate::mesh::framing::trailers(
                        trailers,
                        mimic_core::gateway::edge::strip_request,
                    );
                }
                if let Some(data) = frame.data_ref() {
                    if !data.is_empty()
                        && let Some(idle) = &this.idle
                    {
                        idle.touch();
                    }
                    this.count
                        .bytes
                        .fetch_add(data.len() as u64, Ordering::Relaxed);
                    if let Some(tee) = this.tee.as_mut() {
                        tee.data(data);
                    }
                }
                // The server may not poll again once it knows the body is complete.
                if this.inner.is_end_stream() {
                    this.count.ended.store(true, Ordering::Relaxed);
                    if let Some(tee) = this.tee.as_mut() {
                        tee.end(this.count.bytes.load(Ordering::Relaxed));
                    }
                }
            }
            Poll::Ready(None) => {
                this.count.ended.store(true, Ordering::Relaxed);
                if let Some(tee) = this.tee.as_mut() {
                    tee.end(this.count.bytes.load(Ordering::Relaxed));
                }
            }
            Poll::Ready(Some(Err(_))) => this.count.failed.store(true, Ordering::Relaxed),
            _ => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        // `hyper` reports an exact zero for a body-less HTTP/2 request, and its client turns
        // that into a `content-length: 0` the client never sent.
        if self.sized {
            self.inner.size_hint()
        } else {
            SizeHint::default()
        }
    }
}

/// One exchange being relayed. It writes its access line and counts its bytes when it ends.
pub(crate) struct Tracker {
    ctx: Ctx,
    protocol: &'static str,
    started: Instant,
    authority: String,
    method: String,
    path: String,
    request: Arc<RequestCount>,
    status: Option<u16>,
    head: Option<Duration>,
    grpc_status: Option<u64>,
    /// The request was counted in the RED metrics.
    counted: bool,
    /// The access line was written.
    ended: bool,
    /// The bytes discovery captures (spec §6), when it is on for this connection.
    capture: Option<SharedCapture>,
    tap: Option<Tap>,
    /// The authority the request named, normalised.
    named_authority: Option<String>,
    /// The load test run of a request carrying the load marker (spec §7.8).
    load_run: Option<String>,
    /// Mesh-routed: the backend and the pod the request went to (spec §7.9).
    backend: Option<Arc<str>>,
    upstream: Option<SocketAddr>,
    /// Mesh-routed: the number of tries.
    attempts: Option<u32>,
    /// Gateway: the listener that accepted the request (`GW-61`), if any.
    listener: Option<Arc<str>>,
    /// Mesh-routed: the route and the rule that matched (spec §7.9 "Routing").
    route: Option<Arc<str>>,
    rule: Option<usize>,
    /// Gateway: stream idle watchdog (`GW-58`, `GW-61`).
    idle: Option<Arc<crate::gateway::idle::IdleWatch>>,
    /// Mesh-routed: the route timeout that expired (spec §7.9 "Timeouts").
    timeout: Option<&'static str>,
    /// Mesh-routed: a copy of the request was sent to a mirror (spec §7.9 "Mirrors").
    /// Set by the request when a copy has its body and is sent (spec §4.1 `mirrored`).
    mirrored: Arc<AtomicBool>,
    /// Mesh-routed: the `x-mimic-error` of an answer of the sidecar (spec §4.1 `reason`).
    reason: Option<Reason>,
    /// Gateway: the answer is a redirect of the rule (spec §7.10 "Redirects").
    redirected: bool,
    /// Mesh-routed: the fault injected (spec §4.1 `fault`) and the delay of a `delay`.
    fault: Option<&'static str>,
    fault_delay_ms: Option<u64>,
    /// Outbound HTTP routing decision (spec §4.1, #969).
    decision: Option<access::RouteDecision>,
}

/// A head as the HTTP/1 text the recorder parses: the HTTP/2 message has none.
fn head_text(first_line: &str, headers: &HeaderMap) -> Vec<u8> {
    let mut out = Vec::with_capacity(first_line.len() + 64 * headers.len());
    out.extend_from_slice(first_line.as_bytes());
    out.extend_from_slice(b"\r\n");
    for (name, value) in headers {
        out.extend_from_slice(name.as_str().as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out
}

fn grpc_status(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("grpc-status")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

impl Ctx {
    /// The default port of an authority on this connection.
    fn default_port(&self) -> u16 {
        if self.tls { HTTPS_PORT } else { HTTP_PORT }
    }
}

/// The authority a request names, by its target or its `Host`, normalised; `None` when it names
/// none (the metrics then use the destination).
fn authority_of(ctx: &Ctx, uri_authority: Option<&str>, host: Option<&str>) -> Option<String> {
    target_authority(uri_authority, host).map(|raw| normalise_authority(raw, ctx.default_port()))
}

impl Tracker {
    /// Starts the observation of `req` and wraps its body.
    pub(crate) fn start(
        ctx: &Ctx,
        protocol: &'static str,
        tap: Option<&Tap>,
        req: Request<Incoming>,
    ) -> (Tracker, Request<ReqBody>) {
        let host = req
            .headers()
            .get(header::HOST)
            .map(|host| host.to_str().unwrap_or(""));
        // Gateway (`GW-61`): never expose the raw client Host or URI authority in metrics or
        // logs before route matching binds it to a configured hostname.
        let (named_authority, authority) = if ctx.direction == Direction::Gateway {
            (None, "(other)".to_string())
        } else {
            let named = authority_of(ctx, req.uri().authority().map(|a| a.as_str()), host);
            let authority = named.clone().unwrap_or_else(|| ctx.dst.to_string());
            (named, authority)
        };
        let request = Arc::new(RequestCount {
            length: req.body().size_hint().exact(),
            ..RequestCount::default()
        });
        // An extended `CONNECT` is a tunnel, not an exchange.
        let capture = tap
            .filter(|tap| tap.active() && req.method() != hyper::Method::CONNECT)
            .map(|tap| {
                let mut capture = tap.capture();
                let target = req
                    .uri()
                    .path_and_query()
                    .map_or("/", |p| p.as_str())
                    .to_string();
                capture.push(Captured::RequestHead(head_text(
                    &format!("{} {target} HTTP/1.1", req.method()),
                    req.headers(),
                )));
                Arc::new(Mutex::new(Some(capture)))
            });
        let tracker = Tracker {
            ctx: ctx.clone(),
            protocol,
            started: Instant::now(),
            authority,
            method: req.method().to_string(),
            path: req.uri().path().to_string(),
            request: request.clone(),
            status: None,
            head: None,
            grpc_status: None,
            counted: false,
            ended: false,
            capture: capture.clone(),
            tap: tap.cloned(),
            named_authority,
            load_run: None,
            backend: None,
            upstream: None,
            attempts: None,
            listener: None,
            route: None,
            rule: None,
            idle: None,
            timeout: None,
            mirrored: Arc::new(AtomicBool::new(false)),
            reason: None,
            redirected: false,
            fault: None,
            fault_delay_ms: None,
            decision: None,
        };
        let (parts, inner) = req.into_parts();
        let mut tee = capture.as_ref().map(|c| Tee::new(c, true));
        if let Some(tee) = tee.as_mut()
            && inner.is_end_stream()
        {
            tee.end(0);
        }
        let body = ReqBody {
            inner,
            sized: parts.headers.contains_key(header::CONTENT_LENGTH),
            count: request,
            tee,
            idle: None,
        };
        (tracker, Request::from_parts(parts, body))
    }

    /// The request is a load test's: its access line says which run.
    pub(crate) fn load_run(&mut self, uid: String) {
        self.load_run = Some(uid);
    }

    /// The request was balanced to `upstream` of `backend` (spec §7.9): the access line says so.
    /// `attempts` is the number of tries so far, this one included.
    pub(crate) fn route(&mut self, backend: &Arc<str>, upstream: SocketAddr, attempts: u32) {
        self.backend = Some(backend.clone());
        self.upstream = Some(upstream);
        self.attempts = Some(attempts);
    }

    /// Records the mesh view snapshot used for an outbound routing decision (#969).
    pub(crate) fn view(&mut self, etag: Option<Arc<str>>, age_ms: Option<u64>) {
        if self.ctx.direction != Direction::Outbound {
            return;
        }
        let d = self.decision.get_or_insert_with(Default::default);
        d.view_etag = etag;
        d.view_age_ms = age_ms;
    }

    /// Records the outbound routing decision while preserving any view snapshot (#969).
    pub(crate) fn decision(&mut self, path_kind: &'static str, decision_reason: &'static str) {
        if self.ctx.direction != Direction::Outbound {
            return;
        }
        let d = self.decision.get_or_insert_with(Default::default);
        d.path_kind = Some(path_kind);
        d.decision_reason = Some(decision_reason);
    }

    /// The request goes to a pod now.
    pub(crate) fn tried(&self) {
        self.request.tried.store(true, Ordering::Relaxed);
    }

    /// An HTTP/1.1 pod got bytes of the request: it loses its connection if the body has no end.
    pub(crate) fn written_http1(&self) {
        self.request.written_http1.store(true, Ordering::Relaxed);
    }

    pub(crate) fn request_count(&self) -> Arc<RequestCount> {
        self.request.clone()
    }

    /// The request was answered before any try, for `backend` (spec §7.9 "Circuit breaker"): the
    /// access line names the backend but no pod and no tries.
    pub(crate) fn backend(&mut self, backend: &Arc<str>) {
        self.backend = Some(backend.clone());
    }

    /// The request was accepted on gateway `listener` (`GW-61`).
    pub(crate) fn set_listener(&mut self, listener: &str) {
        self.listener = Some(Arc::from(listener));
    }

    /// Sets the bounded authority label (spec `GW-61`: configured hostname or `"(other)"`).
    pub(crate) fn set_authority(&mut self, authority: &str) {
        self.authority = authority.to_string();
    }

    /// Attaches the gateway stream idle watchdog (`GW-58`, `GW-61`).
    pub(crate) fn set_idle(&mut self, idle: Arc<crate::gateway::idle::IdleWatch>) {
        self.idle = Some(idle);
    }

    /// The request matched rule `rule` of `route` (spec §7.9 "Routing").
    pub(crate) fn matched(&mut self, route: &str, rule: usize) {
        self.route = Some(Arc::from(route));
        self.rule = Some(rule);
    }

    /// A fault of the drawn backend's policy was injected (spec §4.1 `fault`).
    pub(crate) fn fault(&mut self, kind: fault::Kind) {
        (self.fault, self.fault_delay_ms) = match kind {
            fault::Kind::Abort { .. } => (Some("abort"), None),
            fault::Kind::Delay { ms } => (Some("delay"), Some(ms)),
        };
    }

    /// The flag a copy of the request sets when it is sent to a mirror (spec §7.9 "Mirrors"): the
    /// access line says so when it is written.
    pub(crate) fn mirrored(&self) -> Arc<AtomicBool> {
        self.mirrored.clone()
    }

    /// The sidecar answered itself with `status` (spec §4.1 "Mesh-routed HTTP"): counted and
    /// logged like a response, and never handed to discovery; `reason` is the `x-mimic-error`
    /// it carries.
    pub(crate) fn synthetic(mut self, status: u16, reason: Reason) {
        self.reason = Some(reason);
        self.answered_by_sidecar(status, Outcome::Ok);
    }

    /// The gateway answered with a redirect of the rule (spec §7.10 "Redirects"): like
    /// [`Tracker::synthetic`], but the answer has no `x-mimic-error`.
    pub(crate) fn redirected(mut self, status: u16) {
        self.redirected = true;
        self.answered_by_sidecar(status, Outcome::Ok);
    }

    /// A route timeout expired before the response head (spec §7.9 "Timeouts"): the sidecar's
    /// `504`, logged with `result: timeout` and the timeout that expired.
    pub(crate) fn timed_out(mut self, kind: Kind) {
        self.timeout = Some(kind.label());
        self.reason = Some(Reason::Timeout);
        self.answered_by_sidecar(StatusCode::GATEWAY_TIMEOUT.as_u16(), Outcome::Timeout);
    }

    fn answered_by_sidecar(mut self, status: u16, outcome: Outcome) {
        let head = self.started.elapsed();
        self.status = Some(status);
        self.head = Some(head);
        self.counted = true;
        self.capture = None;
        if let Some(tap) = self.tap.as_ref().filter(|tap| tap.active()) {
            tap.synthetic_exchange(self.ctx.direction == Direction::Outbound);
        }
        self.ctx.proxy.request(
            self.ctx.direction,
            self.protocol,
            &self.authority,
            Some(status),
            head,
        );
        self.finish(outcome, 0);
    }

    /// A refusal of a pod passed on as received (spec §7.9 "Retries"): like an answer of the
    /// sidecar it is counted as synthetic and never handed to discovery.
    pub(crate) fn answered_unrecorded(
        mut self,
        response: Response<Incoming>,
    ) -> Response<RespBody> {
        self.capture = None;
        if let Some(tap) = self.tap.as_ref().filter(|tap| tap.active()) {
            tap.synthetic_exchange(self.ctx.direction == Direction::Outbound);
        }
        self.answered(response)
    }

    /// The destination did not answer: the exchange ends here.
    pub(crate) fn failed(mut self) {
        self.count_unanswered();
        self.finish(Outcome::UpstreamReset, 0);
    }

    /// Counts a request that got no response (`status_class="none"`).
    fn count_unanswered(&mut self) {
        self.counted = true;
        self.ctx.proxy.request(
            self.ctx.direction,
            self.protocol,
            &self.authority,
            None,
            self.started.elapsed(),
        );
    }

    /// The response head arrived: counts the request and wraps the response body, which ends
    /// the exchange.
    pub(crate) fn answered(mut self, response: Response<Incoming>) -> Response<RespBody> {
        let head = self.started.elapsed();
        let status = response.status().as_u16();
        self.status = Some(status);
        self.head = Some(head);
        self.grpc_status = grpc_status(response.headers());
        self.counted = true;
        self.ctx.proxy.request(
            self.ctx.direction,
            self.protocol,
            &self.authority,
            Some(status),
            head,
        );
        let (parts, inner) = response.into_parts();
        let grpc = parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(mimic_core::grpc::record::is_grpc_content_type);
        let mut tee = self.capture.as_ref().map(|c| {
            let tee = Tee::new(c, false);
            if grpc { tee.timed() } else { tee }
        });
        if let (Some(tee), Some(capture)) = (tee.as_mut(), self.capture.as_ref()) {
            let line = format!("HTTP/1.1 {status}");
            if let Some(capture) = capture
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
            {
                capture.push(Captured::ResponseHead(head_text(&line, &parts.headers)));
            }
            if inner.is_end_stream() {
                tee.end(0);
            }
        }
        let body = RespBody {
            inner,
            tracker: Some(self),
            bytes_out: 0,
            trailers_seen: false,
            tee,
        };
        Response::from_parts(parts, body)
    }

    /// Hands an exchange that got a response head to discovery.
    fn discover(&mut self) {
        let (Some(capture), Some(tap), Some(status), Some(head)) = (
            self.capture
                .take()
                .and_then(|c| c.lock().unwrap_or_else(PoisonError::into_inner).take()),
            self.tap.as_ref(),
            self.status,
            self.head,
        ) else {
            return;
        };
        tap.submit(
            capture,
            Meta {
                outbound: self.ctx.direction == Direction::Outbound,
                dst: self.ctx.dst,
                h2: self.protocol == PROTOCOL_H2,
                tls: self.ctx.tls,
                sni: self.ctx.sni.clone(),
                port: self.ctx.dst.port(),
                authority: self.named_authority.take(),
                status,
                // The destination's latency: an injected delay is the sidecar's (spec §7.9
                // "Discovery"); the access line keeps the latency the app saw.
                head_ms: head
                    .saturating_sub(Duration::from_millis(self.fault_delay_ms.unwrap_or(0)))
                    .as_millis() as u64,
                tunnel: false,
            },
        );
    }

    fn finish(&mut self, outcome: Outcome, bytes_out: u64) {
        self.ended = true;
        self.discover();
        let failed = self.request.failed.load(Ordering::Relaxed);
        let outcome = if self.idle.as_ref().is_some_and(|w| w.is_timed_out()) {
            self.timeout = Some("idle");
            Outcome::Timeout
        } else if matches!(outcome, Outcome::Ok | Outcome::Timeout) {
            outcome
        } else if *self.ctx.aborted.borrow() {
            Outcome::Shutdown
        } else if failed {
            Outcome::ClientAbort
        } else {
            outcome
        };
        let bytes_in = self.request.bytes.load(Ordering::Relaxed);
        self.ctx
            .proxy
            .bytes(self.ctx.direction, self.protocol, bytes_in, bytes_out);
        let refusals = &self.ctx.refusals;
        let written = if self.redirected {
            refusals.limited(self.ctx.direction, "redirect")
        } else {
            refusals.line(self.ctx.direction, self.reason)
        };
        if !written {
            return;
        }
        access::exchange(&access::Exchange {
            direction: self.ctx.direction,
            protocol: self.protocol,
            dst: self.ctx.dst,
            authority: std::mem::take(&mut self.authority),
            method: Some(std::mem::take(&mut self.method)),
            path: Some(std::mem::take(&mut self.path)),
            status: self.status,
            grpc_status: self.grpc_status,
            upgrade: false,
            tls: self.ctx.tls,
            mesh_tls: self.ctx.mesh_tls,
            peer: self.ctx.peer.clone(),
            sni: (self.ctx.direction == Direction::Gateway)
                .then(|| self.ctx.sni.clone())
                .flatten(),
            outcome,
            duration: Some(self.started.elapsed()),
            head: self.head,
            bytes_in,
            bytes_out,
            mock: None,
            mock_miss: None,
            mock_set: None,
            load_run: self.load_run.take(),
            backend: self.backend.take().map(|b| b.to_string()),
            upstream: self.upstream,
            attempts: self.attempts,
            listener: self.listener.take().map(|l| l.to_string()),
            route: self.route.take(),
            rule: self.rule,
            timeout: self.timeout,
            mirrored: self.mirrored.load(Ordering::SeqCst),
            reason: self.reason,
            fault: self.fault,
            fault_delay_ms: self.fault_delay_ms,
            decision: self.decision.clone().or_else(|| self.ctx.decision.clone()),
        });
    }
}

impl Drop for Tracker {
    /// The service future was dropped before the exchange ended (the client left, or the
    /// connection was torn down): the client aborted.
    fn drop(&mut self) {
        if !self.ended {
            if !self.counted {
                self.count_unanswered();
            }
            self.finish(Outcome::ClientAbort, 0);
        }
    }
}

/// The response body, counted. Reaching its end, failing or being dropped ends the exchange.
pub(crate) struct RespBody {
    inner: Incoming,
    tracker: Option<Tracker>,
    bytes_out: u64,
    /// The trailers, the last frame, were handed over: the server may not poll for the end.
    trailers_seen: bool,
    /// Copies the body for discovery (spec §6).
    tee: Option<Tee>,
}

impl RespBody {
    /// A route timeout expired after the head: the exchange ends here, logged with
    /// `result: timeout` and the timeout, and handed to discovery as a response cut short.
    pub(crate) fn cut(&mut self, kind: Kind) {
        if let Some(tracker) = self.tracker.as_mut() {
            tracker.timeout = Some(kind.label());
        }
        self.end(Outcome::Timeout);
    }

    fn end(&mut self, outcome: Outcome) {
        if self.inner.is_end_stream()
            && let Some(tee) = self.tee.as_mut()
        {
            tee.end(self.bytes_out);
        }
        if let Some(mut tracker) = self.tracker.take() {
            tracker.finish(outcome, self.bytes_out);
        }
    }
}

impl Body for RespBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_frame(cx);
        match &polled {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.bytes_out += data.len() as u64;
                    if let Some(tee) = this.tee.as_mut() {
                        tee.data(data);
                    }
                } else if let Some(trailers) = frame.trailers_ref() {
                    this.trailers_seen = true;
                    if let Some(tee) = this.tee.as_ref() {
                        tee.trailers(trailers);
                    }
                    if let (Some(tracker), Some(status)) =
                        (this.tracker.as_mut(), grpc_status(trailers))
                    {
                        tracker.grpc_status = Some(status);
                    }
                }
            }
            Poll::Ready(None) => {
                if let Some(tee) = this.tee.as_mut() {
                    tee.end(this.bytes_out);
                }
                this.end(Outcome::Ok);
            }
            Poll::Ready(Some(Err(_))) => this.end(Outcome::UpstreamReset),
            Poll::Pending => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for RespBody {
    fn drop(&mut self) {
        // The server stops polling a body whose length it knows once it has read it all.
        let outcome = if self.trailers_seen || self.inner.is_end_stream() {
            Outcome::Ok
        } else {
            Outcome::ClientAbort
        };
        self.end(outcome);
    }
}

/// An HTTP/2 client connection broken at connection level (the sidecar sent `GOAWAY`): no
/// request is known, no response head was read, so nothing is timed.
pub(crate) fn rejected(ctx: &Ctx) {
    let authority = ctx.dst.to_string();
    ctx.proxy
        .request_unobserved(ctx.direction, PROTOCOL_H2, &authority);
    access::exchange(&access::Exchange {
        direction: ctx.direction,
        protocol: PROTOCOL_H2,
        dst: ctx.dst,
        authority,
        method: None,
        path: None,
        status: None,
        grpc_status: None,
        upgrade: false,
        tls: ctx.tls,
        mesh_tls: ctx.mesh_tls,
        peer: ctx.peer.clone(),
        sni: (ctx.direction == Direction::Gateway)
            .then(|| ctx.sni.clone())
            .flatten(),
        outcome: Outcome::Rejected,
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
        decision: ctx.decision.clone(),
    });
}

const PROTOCOL_H1: &str = "http1";

/// A request head the mesh refused and answered `400` itself (spec §4.1 limit 1): counted and
/// logged like an exchange the codec could not frame, with what is known of the request line.
pub(crate) fn refused(ctx: &Ctx, request: Option<&RequestHead>) {
    refused_status(ctx, request, 400);
}

/// Like `refused`, with an explicit HTTP status (`400` or `431`).
pub(crate) fn refused_status(ctx: &Ctx, request: Option<&RequestHead>, status: u16) {
    let authority = if ctx.direction == Direction::Gateway {
        "(other)".to_string()
    } else {
        ctx.dst.to_string()
    };
    ctx.proxy.request(
        ctx.direction,
        PROTOCOL_H1,
        &authority,
        Some(status),
        Duration::ZERO,
    );
    if !ctx
        .refusals
        .line(ctx.direction, Some(Reason::InvalidRequest))
    {
        return;
    }
    access::exchange(&access::Exchange {
        direction: ctx.direction,
        protocol: PROTOCOL_H1,
        dst: ctx.dst,
        authority,
        method: request.map(|r| r.method.clone()),
        path: request.map(|r| r.path.clone()),
        status: Some(status),
        grpc_status: None,
        upgrade: false,
        tls: ctx.tls,
        mesh_tls: ctx.mesh_tls,
        peer: ctx.peer.clone(),
        sni: (ctx.direction == Direction::Gateway)
            .then(|| ctx.sni.clone())
            .flatten(),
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
        reason: Some(Reason::InvalidRequest),
        fault: None,
        fault_delay_ms: None,
        decision: ctx.decision.clone(),
    });
}

/// What a refusal line may say of its request: no header value, query or body.
pub struct RefusedRequest<'a> {
    pub method: Option<&'a str>,
    pub path: Option<&'a str>,
    pub uri_authority: Option<&'a str>,
    pub host: Option<&'a str>,
}

impl<'a> RefusedRequest<'a> {
    /// What an HTTP/1 head read by the codec says, if one was read.
    pub(crate) fn http1(head: Option<&'a RequestHead>) -> RefusedRequest<'a> {
        RefusedRequest {
            method: head.map(|h| h.method.as_str()),
            path: head.map(|h| h.path.as_str()),
            uri_authority: head.and_then(|h| h.uri_authority.as_deref()),
            host: head.and_then(|h| h.host.as_deref()),
        }
    }
}

/// A request the inbound admission refused (spec §4.1 "Observability"): counted in the RED
/// metrics with its `503`, counted as synthetic by discovery when the tap is active, and one
/// access line with the reason. Nothing of it is captured.
pub(crate) fn admission_refused(
    ctx: &Ctx,
    protocol: &'static str,
    tap: Option<&Tap>,
    request: &RefusedRequest<'_>,
    reason: Refusal,
    duration: Duration,
) {
    const STATUS: u16 = 503;
    let authority = authority_of(ctx, request.uri_authority, request.host)
        .unwrap_or_else(|| ctx.dst.to_string());
    if let Some(tap) = tap.filter(|tap| tap.active()) {
        tap.synthetic_exchange(ctx.direction == Direction::Outbound);
    }
    ctx.proxy
        .request(ctx.direction, protocol, &authority, Some(STATUS), duration);
    access::exchange(&access::Exchange {
        direction: ctx.direction,
        protocol,
        dst: ctx.dst,
        authority,
        method: request.method.map(str::to_string),
        path: request.path.map(str::to_string),
        status: Some(STATUS),
        grpc_status: None,
        upgrade: false,
        tls: ctx.tls,
        mesh_tls: ctx.mesh_tls,
        peer: ctx.peer.clone(),
        sni: (ctx.direction == Direction::Gateway)
            .then(|| ctx.sni.clone())
            .flatten(),
        outcome: Outcome::Ok,
        duration: Some(duration),
        head: Some(duration),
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
        reason: Some(reason.reason()),
        fault: None,
        fault_delay_ms: None,
        decision: ctx.decision.clone(),
    });
}

/// The observation of the admission refusals of one inbound HTTP/1 connection.
#[derive(Clone)]
pub struct RefusalLog {
    ctx: Ctx,
    tap: Option<Tap>,
}

impl RefusalLog {
    pub(crate) fn new(ctx: Ctx, tap: Option<Tap>) -> RefusalLog {
        RefusalLog { ctx, tap }
    }

    /// The original destination: the endpoint a refusal names.
    pub(crate) fn dst(&self) -> SocketAddr {
        self.ctx.dst
    }

    pub(crate) fn refused(
        &self,
        request: &RefusedRequest<'_>,
        reason: Refusal,
        duration: Duration,
    ) {
        admission_refused(
            &self.ctx,
            PROTOCOL_H1,
            self.tap.as_ref(),
            request,
            reason,
            duration,
        );
    }
}

/// An HTTP/1 exchange seen by the codec and not written yet.
struct Open {
    started: Instant,
    /// `None` for a response that came while no request was pending.
    request: Option<RequestHead>,
    request_done: bool,
    bytes_in: u64,
    /// Status of the final response, once its head is read.
    status: Option<u16>,
    head: Option<Duration>,
    bytes_out: u64,
    response_done: bool,
    /// The exchange became a tunnel (`101`, `CONNECT` accepted).
    tunnel: bool,
    /// The request was counted in the RED metrics (with its status).
    counted: bool,
    /// The bytes discovery captures (spec §6), when it is on for this connection.
    capture: Option<Capture>,
    /// The load test run that sent the request (spec §7.8).
    load_run: Option<String>,
}

impl Open {
    fn new(request: Option<RequestHead>) -> Open {
        Open {
            started: Instant::now(),
            request_done: request.is_none(),
            request,
            bytes_in: 0,
            status: None,
            head: None,
            bytes_out: 0,
            response_done: false,
            tunnel: false,
            counted: false,
            capture: None,
            load_run: None,
        }
    }
}

/// Observation of the HTTP/1 exchanges of one connection, fed with the events of the codec.
/// Every exchange writes its access line and its RED metrics when it ends: the response is
/// complete, the codec gave up (`unframed`) or the relay ended.
pub(crate) struct Http1Tracker {
    ctx: Ctx,
    open: VecDeque<Open>,
    /// Where the exchanges go for discovery.
    tap: Option<Tap>,
    /// Inbound with load testing on: which requests are a load test's (spec §7.8).
    watch: Option<Watch>,
}

impl Http1Tracker {
    pub(crate) fn new(ctx: Ctx) -> Http1Tracker {
        Http1Tracker {
            ctx,
            open: VecDeque::new(),
            tap: None,
            watch: None,
        }
    }

    /// Takes the load runs of the requests from `watch`: those exchanges are not discovered
    /// and their access line says the run.
    pub(crate) fn with_watch(mut self, watch: Option<Watch>) -> Http1Tracker {
        self.watch = watch;
        self
    }

    /// Hands the exchanges to discovery as well.
    pub(crate) fn with_tap(mut self, tap: Option<Tap>) -> Http1Tracker {
        self.tap = tap;
        self
    }

    fn authority(&self, request: Option<&RequestHead>) -> String {
        request
            .and_then(|r| authority_of(&self.ctx, r.uri_authority.as_deref(), r.host.as_deref()))
            .unwrap_or_else(|| self.ctx.dst.to_string())
    }

    pub(crate) fn event(&mut self, event: Event) {
        match event {
            Event::Request(head) => {
                let run = self.watch.as_ref().and_then(Watch::next_request);
                let capture = self
                    .tap
                    .as_ref()
                    .filter(|tap| tap.active() && !head.connect && run.is_none())
                    .map(Tap::capture);
                let mut open = Open::new(Some(head));
                open.capture = capture;
                open.load_run = run;
                self.open.push_back(open);
            }
            Event::Captured(captured) => self.captured(captured),
            Event::RequestEnd { body_bytes } => {
                if let Some(open) = self.open.iter_mut().rev().find(|o| !o.request_done) {
                    open.request_done = true;
                    open.bytes_in = body_bytes;
                    if let Some(capture) = open.capture.as_mut() {
                        capture.request_end(body_bytes);
                    }
                }
                self.reap();
            }
            Event::Interim(_) => {}
            Event::Response(head) => {
                let index = match self.open.iter().position(|o| o.status.is_none()) {
                    Some(index) => index,
                    None => {
                        self.open.push_back(Open::new(None));
                        self.open.len() - 1
                    }
                };
                let authority = self.authority(self.open[index].request.as_ref());
                let open = &mut self.open[index];
                let elapsed = open.started.elapsed();
                open.status = Some(head.status);
                open.head = Some(elapsed);
                open.counted = true;
                self.ctx.proxy.request(
                    self.ctx.direction,
                    PROTOCOL_H1,
                    &authority,
                    Some(head.status),
                    elapsed,
                );
            }
            Event::ResponseEnd { body_bytes } => {
                if let Some(open) = self
                    .open
                    .iter_mut()
                    .find(|o| o.status.is_some() && !o.response_done)
                {
                    open.response_done = true;
                    open.bytes_out = body_bytes;
                    if let Some(capture) = open.capture.as_mut() {
                        capture.response_end(body_bytes);
                    }
                }
                self.reap();
            }
            Event::Tunnel => {
                // The exchange ends with its response head: the rest is not HTTP.
                if let Some(open) = self
                    .open
                    .iter_mut()
                    .find(|o| o.status.is_some() && !o.response_done)
                {
                    open.tunnel = true;
                    open.response_done = true;
                }
                self.reap();
            }
            Event::Unframed(unframed) => {
                let in_queue = match unframed.side {
                    Side::Client => self.open.back().is_some_and(|o| !o.request_done),
                    Side::Server => !self.open.is_empty(),
                };
                if !in_queue {
                    self.open.push_back(Open::new(unframed.request));
                }
                // The codec is silent from here: whatever is open ends now.
                while let Some(open) = self.open.pop_front() {
                    self.write(open, Outcome::Unframed);
                }
            }
        }
    }

    /// Routes captured bytes to the exchange they belong to.
    fn captured(&mut self, captured: Captured) {
        let open = match captured {
            Captured::RequestHead(_) | Captured::RequestBody(_) => {
                self.open.iter_mut().rev().find(|o| !o.request_done)
            }
            Captured::ResponseHead(_) | Captured::ResponseBody(_) => self
                .open
                .iter_mut()
                .find(|o| o.status.is_some() && !o.response_done),
        };
        if let Some(capture) = open.and_then(|o| o.capture.as_mut()) {
            capture.push(captured);
        }
    }

    /// Writes the exchanges whose request and response are complete.
    fn reap(&mut self) {
        while self
            .open
            .front()
            .is_some_and(|o| o.request_done && o.response_done)
        {
            if let Some(open) = self.open.pop_front() {
                self.write(open, Outcome::Ok);
            }
        }
    }

    /// The relay ended with `ended`: the exchanges still open end with it. `partial_body` are
    /// the payload bytes read of the request body and of the response body left incomplete.
    pub(crate) fn finish(&mut self, ended: Outcome, partial_body: (u64, u64)) {
        if let Some(open) = self.open.iter_mut().rev().find(|o| !o.request_done) {
            open.bytes_in = partial_body.0;
        }
        if let Some(open) = self
            .open
            .iter_mut()
            .find(|o| o.status.is_some() && !o.response_done)
        {
            open.bytes_out = partial_body.1;
        }
        while let Some(open) = self.open.pop_front() {
            let outcome = match ended {
                Outcome::Ok if open.request_done && open.response_done => Outcome::Ok,
                // A request without its response ends the relay as `UpstreamReset` or
                // `ClientAbort` (`http1::relay` decides); `Ok` here is a half-read request.
                Outcome::Ok => Outcome::ClientAbort,
                other => other,
            };
            self.write(open, outcome);
        }
    }

    /// Hands an exchange that got a response head to discovery.
    fn discover(&self, open: &mut Open, outcome: Outcome) {
        // A `CONNECT` answered `2xx` carries no HTTP any more: it is a tunnel of its target
        // (spec §6.1), never an exchange.
        if let (Some(tap), Some(request), Some(status)) = (&self.tap, &open.request, open.status)
            && request.connect
        {
            if self.ctx.direction == Direction::Outbound
                && (200..300).contains(&status)
                && outcome != Outcome::Unframed
            {
                let target =
                    target_authority(request.uri_authority.as_deref(), request.host.as_deref())
                        .map(|raw| normalise_authority(raw, self.ctx.default_port()));
                let (dst, tls, sni) = (self.ctx.dst, self.ctx.tls, self.ctx.sni.clone());
                tap.tunnel("connect", dst, tls, sni, target);
            }
            return;
        }
        let (Some(tap), Some(capture)) = (&self.tap, open.capture.take()) else {
            return;
        };
        let (Some(request), Some(status)) = (&open.request, open.status) else {
            return;
        };
        if outcome == Outcome::Unframed {
            return;
        }
        let authority = target_authority(request.uri_authority.as_deref(), request.host.as_deref())
            .map(|raw| normalise_authority(raw, self.ctx.default_port()));
        tap.submit(
            capture,
            Meta {
                outbound: self.ctx.direction == Direction::Outbound,
                dst: self.ctx.dst,
                h2: false,
                tls: self.ctx.tls,
                sni: self.ctx.sni.clone(),
                port: self.ctx.dst.port(),
                authority,
                status,
                head_ms: open.head.map_or(0, |h| h.as_millis() as u64),
                tunnel: open.tunnel,
            },
        );
    }

    fn write(&self, mut open: Open, outcome: Outcome) {
        self.discover(&mut open, outcome);
        let authority = self.authority(open.request.as_ref());
        if !open.counted {
            self.ctx
                .proxy
                .request_unobserved(self.ctx.direction, PROTOCOL_H1, &authority);
        }
        self.ctx.proxy.bytes(
            self.ctx.direction,
            PROTOCOL_H1,
            open.bytes_in,
            open.bytes_out,
        );
        // Neither duration is meaningful when the codec gave up.
        let timed = outcome != Outcome::Unframed;
        access::exchange(&access::Exchange {
            direction: self.ctx.direction,
            protocol: PROTOCOL_H1,
            dst: self.ctx.dst,
            authority,
            method: open.request.as_ref().map(|r| r.method.clone()),
            path: open
                .request
                .as_ref()
                .filter(|r| !r.path.is_empty())
                .map(|r| r.path.clone()),
            status: open.status,
            grpc_status: None,
            upgrade: open.tunnel,
            tls: self.ctx.tls,
            mesh_tls: self.ctx.mesh_tls,
            peer: self.ctx.peer.clone(),
            sni: None,
            outcome,
            duration: timed.then(|| open.started.elapsed()),
            head: open.head.filter(|_| timed),
            bytes_in: open.bytes_in,
            bytes_out: open.bytes_out,
            mock: None,
            mock_miss: None,
            mock_set: None,
            load_run: open.load_run.take(),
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
            decision: self.ctx.decision.clone(),
        });
    }
}
