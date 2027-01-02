//! A mesh-routed connection (spec §7.9 "Load balancing", §4.1 "Mesh-routed HTTP"): the app's
//! connection is parsed by `hyper` and each request goes to a pod chosen by the balancer, over
//! a pooled connection. Observation is the same as on the byte relay: one access line, the RED
//! metrics and discovery's exchange per request, under the authority the app named. On HTTP/1
//! a head reader ([`super::gate`]) judges each request head before `hyper` sees it.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::http::Extensions;
use hyper::http::request::Parts;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, server};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::mesh::fault;
use mimic_core::mesh::head::{Stop, head_end, leaves};
use mimic_core::mesh::mirror::{self, Candidate};
use mimic_core::mesh::outlier::Outcome as Counted;
use mimic_core::mesh::reason::Reason;
use mimic_core::mesh::retry::{
    Decision, Failure, Outcome, Planner, Refusal, Verdict, classify, delay, trusted,
};
use mimic_core::mesh::route::{
    FieldList, FiltersView, MirrorView, ModifierView, Pick, RequestParts, RouteView, TimeoutsView,
    draw, split_target,
};
use mimic_core::mesh::timeout::{self, Deadline, Kind};
use mimic_core::proxy::authority::status_class;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{oneshot, watch};
use tokio::time::Sleep;

use super::dial::CLUSTER_CONNECT_TIMEOUT;
use super::framing;
use super::gate::{Gate, Progress};
use super::metrics::{Call, INVALID_BACKEND, NO_BACKEND, REDIRECT_BACKEND};
use super::pool::{self, Lease, Protocol, Sent};
use super::replay::{Attempt, Held, Source, Whole};
use super::router::{Backend, InFlight, Permit, Plan, Routed, Slot};
use super::{MeshEnv, MeshState};
use crate::discovery::Tap;
use crate::exchange::{self, Ctx, ReqBody, RespBody, Tracker};
use crate::gateway::serve::{head_bytes, head_memory};
use crate::mock::{self, Mock};
use crate::tls::intercept::{Origin, is_tls_error};
use crate::transport::Stream;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The answer to a head the reader refuses (spec §4.1 limit 1).
pub(crate) const REFUSED: &[u8] = b"HTTP/1.1 400 Bad Request\r\nx-mimic-error: invalid-request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
/// How long the sidecar reads and discards what the client still sends after a refusal, so
/// that closing the socket does not reset the connection before the client read the answer.
pub(crate) const REFUSAL_LINGER: Duration = Duration::from_millis(250);
const REFUSAL_DELAY: f64 = 0.025;
const DISCARD_LIMIT: usize = 64 * 1024;
const DISCARD_TIME: Duration = Duration::from_secs(2);

/// What a mesh-routed connection needs.
pub(crate) struct Serving {
    pub mesh: MeshState,
    pub backend: Arc<Backend>,
    pub ctx: Ctx,
    pub tap: Option<Tap>,
    /// How TLS is spoken to the pods when the app's TLS was intercepted (spec §7.9).
    pub origin: Option<Arc<Origin>>,
    /// The mock that answers each request while the mode is `mock`; none for a passthrough
    /// destination.
    mock: Option<Mock>,
    mocked: OnceLock<Arc<mock::Conn>>,
    /// The requests the head reader gave `hyper` and those answered.
    progress: Arc<Progress>,
}

impl Serving {
    pub(crate) fn new(
        mesh: MeshState,
        backend: Arc<Backend>,
        ctx: Ctx,
        tap: Option<Tap>,
        origin: Option<Arc<Origin>>,
        mock: Option<Mock>,
    ) -> Serving {
        Serving {
            mesh,
            backend,
            ctx,
            tap,
            origin,
            mock,
            mocked: OnceLock::new(),
            progress: Arc::default(),
        }
    }

    /// Whether an `Upgrade` or `CONNECT` head leaves `hyper` now: not while the mock answers.
    fn upgrades_leave(&self) -> bool {
        !self.mock.as_ref().is_some_and(Mock::active)
    }
}

/// The connection to the pod and the request counted in flight, released when the response
/// body ends or is dropped.
pub(crate) struct Hold {
    pub(crate) _in_flight: Option<InFlight>,
    pub(crate) lease: Lease,
    /// The slot of the Service's breaker, held to the response's last byte.
    pub(crate) _permit: Option<Permit>,
}

/// An upstream response body, either tracked (sidecar/gateway observability) or raw.
pub(crate) enum UpBody {
    Tracked(Box<RespBody>),
    Raw(Incoming),
}

impl Body for UpBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        match self.get_mut() {
            UpBody::Tracked(b) => Pin::new(b.as_mut()).poll_frame(cx),
            UpBody::Raw(b) => Pin::new(b).poll_frame(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            UpBody::Tracked(b) => b.is_end_stream(),
            UpBody::Raw(b) => b.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            UpBody::Tracked(b) => b.size_hint(),
            UpBody::Raw(b) => b.size_hint(),
        }
    }
}

/// A route deadline armed in the test hook's count while it lives.
struct Armed(Arc<AtomicUsize>);

impl Armed {
    fn new(count: &Arc<AtomicUsize>) -> Armed {
        count.fetch_add(1, Ordering::Relaxed);
        Armed(count.clone())
    }
}

impl Drop for Armed {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The deadline of a response that went on after its head (spec §7.9 "Timeouts").
pub(crate) struct Cutoff {
    sleep: Pin<Box<Sleep>>,
    kind: Kind,
    _armed: Armed,
}

/// The error that ends the app's HTTP/1 connection, or resets its HTTP/2 stream, when a route
/// timeout expires after the response head.
#[derive(Debug)]
struct Expired(Kind);

impl std::fmt::Display for Expired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "route timeout {} expired", self.0.label())
    }
}

impl std::error::Error for Expired {}

/// The body of a response: the pod's, or none for an answer of the sidecar.
pub(crate) struct MeshBody {
    pub(crate) upstream: Option<UpBody>,
    pub(crate) mocked: Option<UnsyncBoxBody<Bytes, hyper::Error>>,
    pub(crate) hold: Option<Hold>,
    /// The timeout that cuts a response that stalls after its head.
    pub(crate) cutoff: Option<Cutoff>,
    pub(crate) idle: Option<Arc<crate::gateway::idle::IdleWatch>>,
    pub(crate) idle_sleep: Option<Pin<Box<Sleep>>>,
    pub(crate) completed: bool,
    pub(crate) done: Option<Done>,
    pub(crate) on_drop: Option<crate::gateway::serve::PhaseGuard>,
}

impl MeshBody {
    pub(crate) fn empty() -> MeshBody {
        MeshBody {
            upstream: None,
            mocked: None,
            hold: None,
            cutoff: None,
            idle: None,
            idle_sleep: None,
            completed: true,
            done: None,
            on_drop: None,
        }
    }

    pub(crate) fn arm_idle(&mut self, idle: Arc<crate::gateway::idle::IdleWatch>) {
        if self.upstream.as_ref().is_some_and(|u| !u.is_end_stream()) {
            self.idle_sleep = Some(Box::pin(tokio::time::sleep_until(idle.deadline().into())));
            self.idle = Some(idle);
        }
    }

    /// Gateway: the response is over, and not because the client reset its request.
    fn settle(&mut self) {
        if let Some(guard) = self.on_drop.as_mut() {
            guard.settled();
        }
    }
}

impl Drop for MeshBody {
    fn drop(&mut self) {
        if !self.completed
            && let Some(hold) = self.hold.as_mut()
        {
            hold.lease.discard();
        }
        if self.completed {
            self.settle();
        }
    }
}

impl Body for MeshBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        if let (Some(body), Some(cutoff)) = (this.upstream.as_ref(), this.cutoff.as_mut())
            && !body.is_end_stream()
            && cutoff.sleep.as_mut().poll(cx).is_ready()
        {
            // The pod's connection is never reused (an HTTP/1 one closes, an HTTP/2 stream is
            // reset by dropping it), and the app's connection or stream ends in an error.
            let kind = cutoff.kind;
            this.cutoff = None;
            if let Some(UpBody::Tracked(mut body)) = this.upstream.take() {
                body.cut(kind);
            } else {
                this.upstream = None;
            }
            if let Some(hold) = this.hold.as_mut() {
                hold.lease.discard();
            }
            this.hold = None;
            this.idle_sleep = None;
            this.settle();
            return Poll::Ready(Some(Err(Box::new(Expired(kind)))));
        }
        if let (Some(body), Some(idle), Some(sleep)) = (
            this.upstream.as_ref(),
            this.idle.as_ref(),
            this.idle_sleep.as_mut(),
        ) && !body.is_end_stream()
        {
            loop {
                if sleep.as_mut().poll(cx).is_pending() {
                    break;
                }
                let due = idle.deadline();
                if Instant::now() >= due {
                    this.idle_sleep = None;
                    this.upstream = None;
                    if let Some(hold) = this.hold.as_mut() {
                        hold.lease.discard();
                    }
                    this.hold = None;
                    idle.log_timeout();
                    this.settle();
                    return Poll::Ready(Some(Err(Box::new(h2::Error::from(h2::Reason::CANCEL)))));
                }
                sleep.as_mut().reset(due.into());
            }
        }
        let mut polled = match (this.upstream.as_mut(), this.mocked.as_mut()) {
            (Some(body), _) => Pin::new(body).poll_frame(cx).map_err(BoxError::from),
            (None, Some(body)) => Pin::new(body).poll_frame(cx).map_err(BoxError::from),
            (None, None) => Poll::Ready(None),
        };
        match &mut polled {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(trailers) = frame.trailers_mut()
                    && this.idle.is_some()
                {
                    framing::trailers(trailers, mimic_core::gateway::edge::strip_response);
                    // The server does not poll again after them.
                    this.settle();
                }
                if let Some(data) = frame.data_ref()
                    && !data.is_empty()
                    && let Some(idle) = &this.idle
                {
                    idle.touch();
                    if let Some(sleep) = &mut this.idle_sleep {
                        sleep.as_mut().reset(idle.deadline().into());
                    }
                }
                if this.upstream.as_ref().is_some_and(Body::is_end_stream) {
                    this.completed = true;
                }
            }
            Poll::Ready(None) => {
                this.cutoff = None;
                this.idle_sleep = None;
                this.completed = true;
            }
            Poll::Ready(Some(Err(_))) => {
                this.cutoff = None;
                this.idle_sleep = None;
                this.settle();
            }
            _ => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        match (&self.upstream, &self.mocked) {
            (Some(body), _) => body.is_end_stream(),
            (None, Some(body)) => body.is_end_stream(),
            (None, None) => true,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match (&self.upstream, &self.mocked) {
            (Some(body), _) => body.size_hint(),
            (None, Some(body)) => body.size_hint(),
            (None, None) => SizeHint::with_exact(0),
        }
    }
}

/// A failed connect to `upstream`: a handshake that did not verify (spec §7.9 "Intercepted TLS")
/// is a warning with the TLS error, any other failure is routine. `warned` is the request's:
/// only its first verification failure is a warning, the tries after it log at `debug`.
pub(super) fn connect_failed_log(upstream: &SocketAddr, e: &io::Error, warned: &AtomicBool) {
    if is_tls_error(e) && !warned.swap(true, Ordering::Relaxed) {
        tracing::warn!(%upstream, tls_error = %e, "tls verification failed");
    } else {
        tracing::debug!(%upstream, error = %e, "connect to the pod failed");
    }
}

/// How a mesh-routed connection ended.
pub(crate) enum Ended {
    Closed,
    /// An `Upgrade` or `CONNECT` request left `hyper` (spec §4.1 limit 8): the app's stream and
    /// the bytes read from the head of that request on.
    Leave {
        client: Stream,
        head: Vec<u8>,
    },
}

/// Serves `client` until it closes, `stop` completes (graceful) or `abort` completes.
pub(crate) async fn serve(
    serving: Serving,
    client: Stream,
    h2: bool,
    stop: impl Future<Output = ()> + Send,
    abort: impl Future<Output = ()> + Send,
) -> Result<Ended, hyper::Error> {
    let serving = Arc::new(serving);
    let protocol = if h2 { Protocol::Http2 } else { Protocol::Http1 };
    let service = {
        let serving = serving.clone();
        service_fn(move |req| forward(serving.clone(), req, protocol))
    };
    let mut stop = pin!(stop);
    let mut abort = pin!(abort);
    let mut stopping = false;
    if h2 {
        let connection = server::conn::http2::Builder::new(TokioExecutor::new())
            .auto_date_header(false)
            .serve_connection(TokioIo::new(client), service);
        let mut connection = pin!(connection);
        return loop {
            tokio::select! {
                served = connection.as_mut() => break served.map(|()| Ended::Closed),
                () = &mut stop, if !stopping => {
                    stopping = true;
                    connection.as_mut().graceful_shutdown();
                }
                () = &mut abort => return Ok(Ended::Closed),
            }
        };
    }
    let (gate, verdict) = Gate::new(
        client,
        {
            let serving = serving.clone();
            move || serving.upgrades_leave()
        },
        serving.progress.clone(),
    );
    let mut connection = server::conn::http1::Builder::new()
        .preserve_header_case(true)
        .auto_date_header(false)
        .serve_connection(TokioIo::new(gate), service);
    let served = loop {
        tokio::select! {
            served = &mut connection => break served,
            () = &mut stop, if !stopping => {
                stopping = true;
                Pin::new(&mut connection).graceful_shutdown();
            }
            () = &mut abort => return Ok(Ended::Closed),
        }
    };
    let decided = verdict
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let Some((stop, held)) = decided else {
        return served.map(|()| Ended::Closed);
    };
    // `hyper` answered the requests before the one the reader stopped at; the socket is ours.
    let mut client = connection.into_parts().io.into_inner().into_stream();
    match stop {
        Stop::Upgrade => Ok(Ended::Leave { client, head: held }),
        Stop::Refused { request, .. } => {
            serving.refused(request.as_ref());
            let _ = client.write_all(REFUSED).await;
            let _ = client.shutdown().await;
            let mut sink = [0u8; 4096];
            let _ = tokio::time::timeout(REFUSAL_LINGER, async {
                while client.read(&mut sink).await.is_ok_and(|n| n > 0) {}
            })
            .await;
            Ok(Ended::Closed)
        }
    }
}

async fn forward(
    serving: Arc<Serving>,
    req: Request<hyper::body::Incoming>,
    protocol: Protocol,
) -> Result<Response<MeshBody>, BoxError> {
    // The request is answered when `hyper` drops the response body; an error ends the connection.
    let done = Done(serving.progress.clone());
    serving.call(req, protocol).await.map(|response| {
        response.map(|mut body| {
            body.done = Some(done);
            body
        })
    })
}

/// Marks a request answered when dropped.
pub(crate) struct Done(Arc<Progress>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// What the routes of a Service port decide for a request.
enum Selected<'a> {
    /// A rule matched and a backend was drawn.
    Rule {
        view: &'a RouteView,
        rule: usize,
        backend: Arc<Backend>,
    },
    /// The sidecar answers; `view` is the route that matched, if one did.
    Answer {
        view: Option<&'a RouteView>,
        rule: usize,
        status: StatusCode,
        reason: Reason,
        backend: &'static str,
    },
}

/// The field lines of a head as [`FieldList`] for a route's header modifier.
struct Fields<'a>(&'a mut HeaderMap);

impl FieldList for Fields<'_> {
    fn remove_all(&mut self, name: &str) {
        if let Ok(name) = HeaderName::from_bytes(name.as_bytes()) {
            self.0.remove(name);
        }
    }

    fn append(&mut self, name: &str, value: &str) {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            self.0.append(name, value);
        }
    }
}

/// A connection for one try: the pod it goes to (counted in flight) or the original
/// destination (`pick` none).
struct Conn {
    pick: Option<InFlight>,
    lease: Lease,
}

/// How a try ended.
enum Tried {
    /// A response head came back.
    Answer {
        response: Box<Response<hyper::body::Incoming>>,
        conn: Conn,
        /// The deadline the response is read under, until its last byte.
        deadline: Option<Deadline>,
    },
    /// No response head. `error` is the failure of a request that was written.
    Failed {
        failure: Failure,
        error: Option<hyper::Error>,
        pick: Option<InFlight>,
        written: bool,
    },
    /// A route timeout expired before the response head (spec §7.9 "Timeouts").
    Timeout {
        kind: Kind,
        pick: Option<InFlight>,
        written: bool,
    },
}

/// The timeouts of the rule a request matched, and when the request began.
#[derive(Clone, Copy)]
struct Bounds<'a> {
    timeouts: Option<&'a TimeoutsView>,
    began: Instant,
    /// The deadlines armed now (test hook).
    timers: &'a Arc<AtomicUsize>,
}

impl Bounds<'_> {
    /// The milliseconds since the request began.
    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// When `deadline` falls: a deadline too far to be an `Instant` is none.
    fn at(&self, deadline: Option<Deadline>) -> Option<(Instant, Kind)> {
        let d = deadline?;
        Some((
            self.began.checked_add(Duration::from_millis(d.at_ms))?,
            d.kind,
        ))
    }

    /// Runs `fut` until `deadline`: the timeout that expired when it does.
    async fn within<T>(
        &self,
        fut: impl Future<Output = T>,
        deadline: Option<Deadline>,
    ) -> Result<T, Kind> {
        match self.at(deadline) {
            None => Ok(fut.await),
            Some((at, kind)) => {
                let _armed = Armed::new(self.timers);
                tokio::time::timeout_at(at.into(), fut)
                    .await
                    .map_err(|_| kind)
            }
        }
    }

    /// The deadline of a response read after its head.
    fn cutoff(&self, deadline: Option<Deadline>) -> Option<Cutoff> {
        let (at, kind) = self.at(deadline)?;
        Some(Cutoff {
            sleep: Box::pin(tokio::time::sleep_until(at.into())),
            kind,
            _armed: Armed::new(self.timers),
        })
    }
}

impl Tried {
    /// The pod got bytes of the request on a connection.
    fn written(&self) -> bool {
        match self {
            Tried::Answer { .. } => true,
            Tried::Failed { written, .. } | Tried::Timeout { written, .. } => *written,
        }
    }

    /// The connect failed, or the request could not be written: nothing is on the wire.
    fn unwritten(pick: Option<InFlight>) -> Tried {
        Tried::Failed {
            failure: Failure::Connect,
            error: None,
            pick,
            written: false,
        }
    }
}

/// The inputs needed to execute one routed/mesh request through faults, breaker, modifiers,
/// mirrors, P2C + retries, and response streaming. Shared by the sidecar mesh and the gateway role.
pub(crate) struct RouteExec<'a> {
    pub env: &'a MeshEnv,
    /// The protocol of the client.
    pub protocol: Protocol,
    /// The protocol of a try to a port without `appProtocol`.
    pub upstream: Protocol,
    pub origin: Option<&'a Arc<Origin>>,
    pub tracker: Option<Tracker>,
    /// `service` label for `mimic_mesh_*` metrics (`<namespace>/<name>` of Service or Gateway).
    pub service_label: &'a str,
    pub route: &'a str,
    pub backend: Arc<Backend>,
    /// Fallback destination (ClusterIP:port or original dst); `None` for headless backends.
    pub original: Option<SocketAddr>,
    /// Fallback address for timeout debug log when `original` is `None`.
    pub fallback_dst: SocketAddr,
    pub skip_faults_and_breaker: bool,
    pub stale_cluster_only: bool,
    /// Why a fallback to the original destination is taken (`stale_view`, `mesh_off`, etc.).
    pub fallback_reason: Option<&'static str>,
    pub allow_trusted_refusal: bool,
    pub strip_response_mimic: bool,
    pub filters: Option<&'a FiltersView>,
    pub timeouts: Option<&'a TimeoutsView>,
    pub head: Parts,
    pub body: ReqBody,
    pub began: Instant,
}

pub(crate) async fn execute_route(mut exec: RouteExec<'_>) -> Result<Response<MeshBody>, BoxError> {
    let router = exec.env.router();
    let http1 = exec.protocol == Protocol::Http1;
    let upstream_protocol = exec.backend.protocol(exec.upstream);
    let reframed = upstream_protocol != exec.protocol;
    let ended = exec.body.is_end_stream();
    let body_state = body_state(&exec.head.headers, ended);
    let source = Source::new(exec.body, exec.env.replay());
    let close = || http1 && !source.complete();

    let mut permit: Option<Permit> = None;
    let mut delay_ms = None;
    if !exec.skip_faults_and_breaker {
        let decided = if exec.backend.retry.has_faults() {
            let fields = field_list(&exec.head);
            let parts = request_parts(&exec.head, &fields);
            fault_decision(router, &exec.backend, &parts)
        } else {
            Ok(None)
        };
        match decided {
            Ok(ms) => delay_ms = ms,
            Err(status) => {
                return Ok(aborted_answer(
                    exec.env,
                    exec.tracker,
                    exec.service_label,
                    exec.route,
                    &exec.backend,
                    status,
                    close(),
                    exec.began,
                ));
            }
        }
        match exec.backend.admit(router) {
            Ok(taken) => permit = Some(taken),
            Err(()) => {
                return Ok(open_answer(
                    exec.env,
                    exec.tracker,
                    exec.service_label,
                    exec.route,
                    &exec.backend,
                    exec.began,
                ));
            }
        }
    }

    let mut response_modifier = None;
    let mut gate = None;
    if let Some(filters) = exec.filters {
        let mirrors = &filters.mirrors[..];
        let as_sent = mirrors
            .iter()
            .any(|m| m.before_modifier)
            .then(|| exec.head.headers.clone());
        if let Some(modifier) = filters.request_headers.as_ref() {
            modifier.apply(&mut Fields(&mut exec.head.headers));
        }
        let mirrored = exec
            .tracker
            .as_ref()
            .map_or_else(Arc::default, Tracker::mirrored);
        gate = start_mirrors(
            exec.env,
            exec.origin,
            mirrors,
            (&exec.head, as_sent.as_ref()),
            (body_state, &source),
            (exec.timeouts, exec.began),
            (exec.upstream, &mirrored),
        );
        response_modifier = filters.response_headers.as_ref();
    }

    let drawn = &exec.backend;
    let backend = &drawn.label;
    if framing::request(&mut exec.head, upstream_protocol, ended).is_none() {
        if let Some(t) = exec.tracker.as_mut() {
            t.decision("mesh_local", "sidecar_answer");
        }
        return Ok(own_answer(
            router,
            exec.tracker,
            exec.service_label,
            (exec.route, backend),
            (StatusCode::BAD_REQUEST, Reason::InvalidRequest),
            close(),
            exec.began,
        ));
    }
    let bounds = Bounds {
        timeouts: exec.timeouts,
        began: exec.began,
        timers: &router.timers,
    };
    if let Some(ms) = delay_ms {
        if !drawn.has_endpoints() {
            return Ok(no_endpoint_answer(
                exec.env,
                exec.tracker,
                exec.service_label,
                exec.route,
                backend,
                exec.began,
            ));
        }
        router.metrics.fault(&drawn.service, backend, "delay");
        if let Some(t) = exec.tracker.as_mut() {
            t.backend(backend);
            t.fault(fault::Kind::Delay { ms });
        }
        if let Err(kind) = delay_call(ms, bounds).await {
            let upstream = exec.original.unwrap_or(exec.fallback_dst);
            return Ok(cut_answer(
                exec.env,
                exec.tracker,
                &source,
                (exec.service_label, exec.route, backend, upstream),
                (kind, exec.protocol),
                exec.began,
            ));
        }
    }

    let mut planner = Planner::new(drawn.retry.retries());
    drawn.retry.deposit(router.now());
    let warned = AtomicBool::new(false);
    let mut tries = 0;
    let mut again: Option<Outcome> = None;
    let mut next = plan_try(
        router,
        drawn,
        exec.original,
        exec.stale_cluster_only,
        tries,
        &mut planner,
    );
    loop {
        let pick = match next {
            Plan::Pod(pick) => Some(pick),
            Plan::Original => None,
            Plan::AllEjected => {
                drawn.opened(router, "all_ejected", 0);
                if let Some(t) = exec.tracker.as_mut() {
                    t.decision("mesh_local", "sidecar_answer");
                }
                return Ok(open_answer(
                    exec.env,
                    exec.tracker,
                    exec.service_label,
                    exec.route,
                    drawn,
                    exec.began,
                ));
            }
            Plan::Stop => {
                if let Some(t) = exec.tracker.as_mut() {
                    t.decision("mesh_local", "sidecar_answer");
                }
                return Ok(no_endpoint_answer(
                    exec.env,
                    exec.tracker,
                    exec.service_label,
                    exec.route,
                    backend,
                    exec.began,
                ));
            }
        };
        tries += 1;
        if let Some(reason) = again.take() {
            router.metrics.retry(backend, reason);
        }
        if pick.is_none() {
            router.metrics.fallback(backend);
        }
        let dst = exec.original.unwrap_or(exec.fallback_dst);
        let upstream = pick.as_ref().map_or(dst, |p| p.endpoint().addr);
        if let Some(t) = exec.tracker.as_mut() {
            t.route(backend, upstream, tries);
            if pick.is_some() {
                t.decision("mesh_endpoint", "endpoint_selected");
            } else {
                t.decision(
                    "mesh_fallback",
                    exec.fallback_reason.unwrap_or("endpoints_unavailable"),
                );
            }
            t.tried();
        }
        let tried = try_once(
            router,
            (exec.origin, upstream_protocol, reframed),
            pick,
            (drawn, dst),
            (&source, &exec.head),
            &warned,
            bounds,
        )
        .await;
        if upstream_protocol == Protocol::Http1
            && tried.written()
            && let Some(t) = &exec.tracker
        {
            t.written_http1();
        }
        match tried {
            Tried::Answer {
                mut response,
                mut conn,
                deadline,
            } => {
                let status = response.status();
                let refusal =
                    refusal_of(&response, conn.pick.as_ref(), !exec.allow_trusted_refusal);
                let failure = refusal.map_or(Failure::Response, Failure::Refusal);
                let verdict = classify(failure, exec.head.method.as_str(), source.held(), true);
                router.metrics.attempt(backend, verdict.outcome);
                if let Some(pick) = &conn.pick {
                    let counted = match refusal {
                        Some(Refusal::Overloaded) => Counted::Overloaded,
                        Some(Refusal::QueueTimeout) => Counted::QueueTimeout,
                        Some(Refusal::AppRefused) => Counted::AppRefused,
                        None => Counted::Head(status.as_u16()),
                    };
                    drawn.record(router, pick.endpoint().addr, counted);
                    let class = status_class(status.as_u16());
                    router
                        .metrics
                        .endpoint_try(backend, &pick.endpoint().label, class);
                }
                planner.failed(verdict.outcome);
                match decide_try(router, drawn, exec.stale_cluster_only, verdict, &planner) {
                    Decision::Retry => {
                        match plan_try(
                            router,
                            drawn,
                            exec.original,
                            exec.stale_cluster_only,
                            tries,
                            &mut planner,
                        ) {
                            Plan::Stop | Plan::AllEjected => {
                                router.metrics.skipped(backend, "exhausted");
                            }
                            retry if source.detach() => {
                                let call = timeout::call_deadline(exec.timeouts);
                                let drained = bounds
                                    .within(discard_body(*response, &mut conn.lease), call)
                                    .await;
                                if let Err(kind) = drained {
                                    conn.lease.discard();
                                    drop(conn);
                                    return Ok(cut_answer(
                                        exec.env,
                                        exec.tracker,
                                        &source,
                                        (exec.service_label, exec.route, backend, upstream),
                                        (kind, exec.protocol),
                                        exec.began,
                                    ));
                                }
                                drop(conn);
                                if let Err(kind) = bounds
                                    .within(pause_try(router, verdict.outcome), call)
                                    .await
                                {
                                    return Ok(cut_answer(
                                        exec.env,
                                        exec.tracker,
                                        &source,
                                        (exec.service_label, exec.route, backend, upstream),
                                        (kind, exec.protocol),
                                        exec.began,
                                    ));
                                }
                                again = Some(verdict.outcome);
                                next = retry;
                                continue;
                            }
                            _ => router.metrics.skipped(backend, "buffer"),
                        }
                    }
                    other => not_retried(router, drawn, other),
                }
                source.release();
                let Conn { pick, lease } = conn;
                if exec.strip_response_mimic {
                    strip_headers(
                        response.headers_mut(),
                        mimic_core::gateway::edge::strip_response,
                    );
                    if let Some(r) = refusal {
                        response.headers_mut().insert(
                            "x-mimic-error",
                            HeaderValue::from_static(r.reason().as_str()),
                        );
                    }
                }
                if let Some(modifier) = response_modifier {
                    modifier.apply(&mut Fields(response.headers_mut()));
                }
                let mut answered = match (exec.tracker, refusal) {
                    (Some(tracker), Some(_)) => tracker
                        .answered_unrecorded(*response)
                        .map(|b| UpBody::Tracked(Box::new(b))),
                    (Some(tracker), None) => tracker
                        .answered(*response)
                        .map(|b| UpBody::Tracked(Box::new(b))),
                    (None, _) => (*response).map(UpBody::Raw),
                };
                if reframed {
                    framing::response(&mut answered, exec.protocol);
                } else if http1 {
                    strip_hop_by_hop(answered.headers_mut(), false);
                }
                let reason = refusal.map(Refusal::reason);
                count_request(
                    router,
                    exec.service_label,
                    exec.route,
                    backend,
                    answered.status(),
                    reason,
                    exec.began,
                );
                drop(gate.take());
                return Ok(answered.map(|body| {
                    let completed = body.is_end_stream();
                    let mut taken = permit.take();
                    if !completed && let Some(p) = taken.as_mut() {
                        p.mark_streaming(&drawn.retry);
                    }
                    MeshBody {
                        upstream: Some(body),
                        mocked: None,
                        hold: Some(Hold {
                            _in_flight: pick,
                            lease,
                            _permit: taken,
                        }),
                        cutoff: bounds.cutoff(deadline),
                        idle: None,
                        idle_sleep: None,
                        completed,
                        done: None,
                        on_drop: None,
                    }
                }));
            }
            Tried::Timeout {
                kind,
                pick,
                written,
            } => {
                router.metrics.attempt(backend, Outcome::Timeout);
                if let (true, Some(pick)) = (written, &pick) {
                    let label = &pick.endpoint().label;
                    router.metrics.endpoint_try(backend, label, "none");
                }
                drop(pick);
                return Ok(cut_answer(
                    exec.env,
                    exec.tracker,
                    &source,
                    (exec.service_label, exec.route, backend, upstream),
                    (kind, exec.protocol),
                    exec.began,
                ));
            }
            Tried::Failed {
                failure,
                error,
                pick,
                written,
            } => {
                let verdict = classify(failure, exec.head.method.as_str(), source.held(), written);
                router.metrics.attempt(backend, verdict.outcome);
                if let Some(pick) = &pick {
                    let counted = match failure {
                        Failure::Connect => Counted::ConnectFailed,
                        Failure::RefusedStream => Counted::RefusedStream,
                        // The pod does not speak the protocol that the client chose.
                        Failure::Response if !written => Counted::AppLeft,
                        Failure::Response => Counted::InvalidResponse,
                        Failure::Reset if source.failed() => Counted::AppLeft,
                        Failure::Reset => Counted::Reset,
                        Failure::Refusal(_) | Failure::AfterHead | Failure::Timeout => {
                            Counted::AfterHead
                        }
                    };
                    drawn.record(router, pick.endpoint().addr, counted);
                }
                if let (true, Some(pick)) = (written, &pick) {
                    let label = &pick.endpoint().label;
                    router.metrics.endpoint_try(backend, label, "none");
                }
                planner.failed(verdict.outcome);
                match decide_try(router, drawn, exec.stale_cluster_only, verdict, &planner) {
                    Decision::Retry => {
                        match plan_try(
                            router,
                            drawn,
                            exec.original,
                            exec.stale_cluster_only,
                            tries,
                            &mut planner,
                        ) {
                            Plan::Stop | Plan::AllEjected => {
                                router.metrics.skipped(backend, "exhausted");
                            }
                            retry if source.detach() => {
                                drop(pick);
                                again = Some(verdict.outcome);
                                next = retry;
                                continue;
                            }
                            _ => router.metrics.skipped(backend, "buffer"),
                        }
                    }
                    other => not_retried(router, drawn, other),
                }
                return failed_answer(
                    router,
                    exec.tracker,
                    exec.service_label,
                    (exec.route, backend),
                    failure,
                    error,
                    upstream,
                    exec.began,
                );
            }
        }
    }
}

async fn try_once(
    router: &super::Router,
    (origin, protocol, reframed): (Option<&Arc<Origin>>, Protocol, bool),
    pick: Option<InFlight>,
    (backend, original): (&Backend, SocketAddr),
    (source, head): (&Source, &Parts),
    warned: &AtomicBool,
    bounds: Bounds<'_>,
) -> Tried {
    let upstream = pick.as_ref().map_or(original, |p| p.endpoint().addr);
    let timeout = if pick.is_some() {
        router.connect_timeout
    } else {
        CLUSTER_CONNECT_TIMEOUT
    };
    let connected = bounds
        .within(
            router.pools.checkout(
                upstream,
                protocol,
                origin,
                None,
                (timeout, &backend.retry.max_connections()),
            ),
            timeout::call_deadline(bounds.timeouts),
        )
        .await;
    let connected = match connected {
        Ok(connected) => connected,
        Err(kind) => {
            return Tried::Timeout {
                kind,
                pick,
                written: false,
            };
        }
    };
    let mut lease = match connected {
        Ok(lease) => {
            if let Some(pick) = &pick {
                router.succeeded(pick);
            }
            lease
        }
        Err(e) => {
            connect_failed_log(&upstream, &e, warned);
            return not_connected(router, backend, &e, pick);
        }
    };
    let deadline = timeout::try_deadline(bounds.timeouts, bounds.elapsed_ms());
    let sent = bounds
        .within(lease.send(source.request(head)), deadline)
        .await;
    let mut sent = match sent {
        Ok(sent) => sent,
        Err(kind) => return timed_out(lease, pick, kind, true),
    };
    if let Sent::Unsent(req) = sent {
        if !source.intact() {
            return Tried::Failed {
                failure: Failure::Reset,
                error: None,
                pick,
                written: true,
            };
        }
        router.metrics.reconnect(&backend.label);
        let again = bounds
            .within(
                router.pools.checkout(
                    upstream,
                    protocol,
                    origin,
                    Some(&lease),
                    (timeout, &backend.retry.max_connections()),
                ),
                deadline,
            )
            .await;
        let again = match again {
            Ok(again) => again,
            Err(kind) => return timed_out(lease, pick, kind, false),
        };
        match again {
            Ok(new) => lease = new,
            Err(e) => {
                connect_failed_log(&upstream, &e, warned);
                return not_connected(router, backend, &e, pick);
            }
        }
        let resent = bounds.within(lease.send(*req), deadline).await;
        sent = match resent {
            Ok(resent) => resent,
            Err(kind) => return timed_out(lease, pick, kind, true),
        };
    }
    match sent {
        // `101` has no meaning in the other protocol (RFC 9113 §8.6).
        Sent::Response(response)
            if reframed && response.status() == StatusCode::SWITCHING_PROTOCOLS =>
        {
            lease.discard();
            Tried::Failed {
                failure: Failure::Response,
                error: None,
                pick,
                written: true,
            }
        }
        Sent::Response(response) => Tried::Answer {
            response: Box::new(response),
            conn: Conn { pick, lease },
            deadline,
        },
        Sent::Failed(e) => Tried::Failed {
            // The error of a body that the client broke says nothing of the pod, whatever its
            // form: towards HTTP/2, `hyper` resets the stream itself.
            failure: if source.failed() {
                Failure::Reset
            } else {
                pool::failure(&e, lease.goaway())
            },
            error: Some(e),
            pick,
            written: true,
        },
        Sent::Unsent(_) => {
            tracing::debug!(%upstream, "the request could not be written twice");
            Tried::unwritten(pick)
        }
    }
}

/// A try whose connection could not be had. A pod that knows only HTTP/1.1 is not a pod that
/// refuses connections, and it got nothing of the request.
fn not_connected(
    router: &super::Router,
    backend: &Backend,
    e: &io::Error,
    pick: Option<InFlight>,
) -> Tried {
    if backend.guessed_http2(e) {
        return Tried::Failed {
            failure: Failure::Response,
            error: None,
            pick,
            written: false,
        };
    }
    if let Some(pick) = &pick {
        router.failed(pick);
    }
    Tried::unwritten(pick)
}

fn timed_out(mut lease: Lease, pick: Option<InFlight>, kind: Kind, written: bool) -> Tried {
    lease.discard();
    Tried::Timeout {
        kind,
        pick,
        written,
    }
}

fn plan_try(
    router: &super::Router,
    backend: &Backend,
    original: Option<SocketAddr>,
    direct: bool,
    tries: u32,
    planner: &mut Planner,
) -> Plan {
    if direct {
        return if tries == 0 {
            Plan::Original
        } else {
            Plan::Stop
        };
    }
    match backend.plan(router, planner) {
        Plan::Original if original.is_none() => Plan::Stop,
        plan => plan,
    }
}

fn decide_try(
    router: &super::Router,
    backend: &Backend,
    direct: bool,
    verdict: Verdict,
    planner: &Planner,
) -> Decision {
    if direct && verdict.retry {
        return Decision::Exhausted;
    }
    backend.retry.decide(verdict, planner, router.now())
}

fn not_retried(router: &super::Router, backend: &Backend, decision: Decision) {
    let label = &backend.label;
    match decision {
        Decision::Skipped(skip) => router.metrics.skipped(label, skip.label()),
        Decision::Exhausted => router.metrics.skipped(label, "exhausted"),
        Decision::Budget => backend.exhausted(router),
        Decision::Done | Decision::Retry => {}
    }
}

async fn discard_body(response: Response<hyper::body::Incoming>, lease: &mut Lease) {
    let mut body = response.into_body();
    let mut seen = 0;
    let drained = tokio::time::timeout(DISCARD_TIME, async {
        loop {
            match body.frame().await {
                None => return true,
                Some(Err(_)) => return false,
                Some(Ok(frame)) => {
                    seen += frame.data_ref().map_or(0, Bytes::len);
                    if seen > DISCARD_LIMIT {
                        return false;
                    }
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    if !drained {
        lease.discard();
    }
}

fn fault_decision(
    router: &super::Router,
    drawn: &Backend,
    parts: &RequestParts<'_>,
) -> Result<Option<u64>, u16> {
    let faults = drawn.retry.faults();
    if faults.is_empty() {
        return Ok(None);
    }
    match faults
        .decide(parts, router.random(), router.random())
        .map(|d| d.kind)
    {
        Some(fault::Kind::Abort { status }) => Err(status),
        Some(fault::Kind::Delay { ms }) => Ok(Some(ms)),
        None => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn open_answer(
    env: &MeshEnv,
    mut tracker: Option<Tracker>,
    service: &str,
    route: &str,
    backend: &Backend,
    began: Instant,
) -> Response<MeshBody> {
    if let Some(t) = tracker.as_mut() {
        t.backend(&backend.label);
        t.decision("mesh_local", "sidecar_answer");
    }
    own_answer(
        env.router(),
        tracker,
        service,
        (route, &backend.label),
        (StatusCode::SERVICE_UNAVAILABLE, Reason::BreakerOpen),
        false,
        began,
    )
}

#[allow(clippy::too_many_arguments)]
fn aborted_answer(
    env: &MeshEnv,
    mut tracker: Option<Tracker>,
    service: &str,
    route: &str,
    backend: &Backend,
    status: u16,
    close: bool,
    began: Instant,
) -> Response<MeshBody> {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    env.router()
        .metrics
        .fault(&backend.service, &backend.label, "abort");
    if let Some(t) = tracker.as_mut() {
        t.backend(&backend.label);
        t.fault(fault::Kind::Abort {
            status: status.as_u16(),
        });
        t.decision("mesh_local", "sidecar_answer");
    }
    own_answer(
        env.router(),
        tracker,
        service,
        (route, &backend.label),
        (status, Reason::FaultInjected),
        close,
        began,
    )
}

async fn delay_call(ms: u64, bounds: Bounds<'_>) -> Result<(), Kind> {
    let wait = async {
        let _armed = Armed::new(bounds.timers);
        tokio::time::sleep(Duration::from_millis(ms)).await;
    };
    bounds
        .within(wait, timeout::call_deadline(bounds.timeouts))
        .await
}

fn no_endpoint_answer(
    env: &MeshEnv,
    mut tracker: Option<Tracker>,
    service: &str,
    route: &str,
    backend: &str,
    began: Instant,
) -> Response<MeshBody> {
    if let Some(t) = tracker.as_mut() {
        t.decision("mesh_local", "sidecar_answer");
    }
    own_answer(
        env.router(),
        tracker,
        service,
        (route, backend),
        (StatusCode::SERVICE_UNAVAILABLE, Reason::NoEndpoint),
        false,
        began,
    )
}

fn cut_answer(
    _env: &MeshEnv,
    tracker: Option<Tracker>,
    source: &Source,
    (service, route, backend, upstream): (&str, &str, &str, SocketAddr),
    (kind, protocol): (Kind, Protocol),
    began: Instant,
) -> Response<MeshBody> {
    let http1 = protocol == Protocol::Http1;
    let close = http1 && !source.complete();
    source.cancel();
    tracing::debug!(%upstream, timeout = kind.label(), "the call timed out");
    count_request(
        _env.router(),
        service,
        route,
        backend,
        StatusCode::GATEWAY_TIMEOUT,
        Some(Reason::Timeout),
        began,
    );
    if let Some(t) = tracker {
        t.timed_out(kind);
    }
    answer(StatusCode::GATEWAY_TIMEOUT, Reason::Timeout, close)
}

#[allow(clippy::too_many_arguments)]
fn failed_answer(
    router: &super::Router,
    tracker: Option<Tracker>,
    service: &str,
    (route, backend): (&str, &str),
    failure: Failure,
    error: Option<hyper::Error>,
    upstream: SocketAddr,
    began: Instant,
) -> Result<Response<MeshBody>, BoxError> {
    match failure {
        Failure::Connect => {
            tracing::debug!(%upstream, "connect failed");
            Ok(own_answer(
                router,
                tracker,
                service,
                (route, backend),
                (StatusCode::SERVICE_UNAVAILABLE, Reason::ConnectFailed),
                false,
                began,
            ))
        }
        Failure::Response => {
            tracing::debug!(%upstream, "the pod's response head was refused");
            Ok(own_answer(
                router,
                tracker,
                service,
                (route, backend),
                (StatusCode::BAD_GATEWAY, Reason::InvalidResponse),
                false,
                began,
            ))
        }
        _ => {
            tracing::debug!(%upstream, "the pod did not answer");
            count_none(router, service, route, backend, began);
            if let Some(t) = tracker {
                t.failed();
            }
            if failure == Failure::RefusedStream {
                return Err(h2::Error::from(h2::Reason::REFUSED_STREAM).into());
            }
            Err(error.map_or_else(|| "connection closed".into(), Into::into))
        }
    }
}

pub(crate) fn own_answer(
    router: &super::Router,
    tracker: Option<Tracker>,
    service: &str,
    (route, backend): (&str, &str),
    (status, reason): (StatusCode, Reason),
    close: bool,
    began: Instant,
) -> Response<MeshBody> {
    count_request(router, service, route, backend, status, Some(reason), began);
    if let Some(t) = tracker {
        t.synthetic(status.as_u16(), reason);
    }
    answer(status, reason, close)
}

/// The answer of a rule with a redirect (spec §7.10 "Redirects"): the modifier of the rule does
/// not change `Location`.
pub(crate) fn redirect_answer(
    router: &super::Router,
    tracker: Tracker,
    (service, route): (&str, &str),
    (status, location): (StatusCode, HeaderValue),
    modifier: Option<&ModifierView>,
    close: bool,
    began: Instant,
) -> Response<MeshBody> {
    count_request(
        router,
        service,
        route,
        REDIRECT_BACKEND,
        status,
        None,
        began,
    );
    tracker.redirected(status.as_u16());
    let mut response = empty(status, close);
    let headers = response.headers_mut();
    if let Some(modifier) = modifier {
        modifier.apply(&mut Fields(headers));
    }
    headers.insert(header::LOCATION, location);
    response
}

pub(crate) fn count_request(
    router: &super::Router,
    service: &str,
    route: &str,
    backend: &str,
    status: StatusCode,
    reason: Option<Reason>,
    began: Instant,
) {
    router.metrics.request(
        &Call {
            service,
            route,
            backend,
            status_class: status_class(status.as_u16()),
            reason,
        },
        began.elapsed(),
    );
}

fn count_none(router: &super::Router, service: &str, route: &str, backend: &str, began: Instant) {
    router.metrics.request(
        &Call {
            service,
            route,
            backend,
            status_class: "none",
            reason: None,
        },
        began.elapsed(),
    );
}

async fn pause_try(router: &super::Router, outcome: Outcome) {
    let pause =
        delay(outcome, router.unit()).mul_f64(router.refusal_delay.as_secs_f64() / REFUSAL_DELAY);
    if !pause.is_zero() {
        tokio::time::sleep(pause).await;
    }
}

fn start_mirrors(
    env: &MeshEnv,
    origin: Option<&Arc<Origin>>,
    mirrors: &[MirrorView],
    (head, as_sent): (&Parts, Option<&HeaderMap>),
    (body, source): (mirror::Body, &Source),
    (timeouts, began): (Option<&TimeoutsView>, Instant),
    (upstream, sent): (Protocol, &Arc<AtomicBool>),
) -> Option<MirrorGate> {
    if mirrors.is_empty() || env.stopping() {
        return None;
    }
    let router = env.router();
    let share = u64::try_from(env.replay_share()).unwrap_or(u64::MAX);
    let timeout = u64::try_from(router.mirror_timeout.as_millis()).unwrap_or(u64::MAX);
    let ms = mirror::deadline_ms(timeout, timeouts);
    let deadline = began
        .checked_add(Duration::from_millis(ms))
        .unwrap_or_else(|| Instant::now() + router.mirror_timeout);
    let mut open: Option<(watch::Sender<()>, watch::Receiver<()>)> = None;
    let mut deferred = Vec::new();
    let mut awaiting = false;
    let mut schedule = |m: &MirrorView, decision: mirror::Decision, slot: Option<Slot>| {
        let headers = as_sent
            .filter(|_| m.before_modifier)
            .unwrap_or(&head.headers);
        let head_fits = router
            .mirror_max_head
            .is_none_or(|max| head_memory(headers, 2 * head_bytes(&head.uri, headers)) <= max);
        let result = match (decision, slot) {
            _ if !head_fits => "skipped_limit",
            (decision @ (mirror::Decision::Send | mirror::Decision::AwaitBody), Some(slot)) => {
                let Some(backend) = router.backend(&m.service, m.port) else {
                    router.metrics.mirrored(&m.label, "error");
                    sent.store(true, Ordering::SeqCst);
                    return;
                };
                let protocol = backend.protocol(upstream);
                let copy_head = CopyHead::of(head, headers);
                if decision == mirror::Decision::AwaitBody {
                    let (_, go) = open.get_or_insert_with(|| watch::channel(()));
                    awaiting = true;
                    let copy = Copy {
                        body: Some(source.defer()),
                        go: Some(go.clone()),
                        sent: sent.clone(),
                        env: env.clone(),
                        backend,
                        protocol,
                        origin: origin.cloned(),
                        head: copy_head,
                        deadline,
                        _slot: slot,
                    };
                    tokio::spawn(copy.run());
                } else {
                    deferred.push(Copy {
                        body: None,
                        go: None,
                        sent: sent.clone(),
                        env: env.clone(),
                        backend,
                        protocol,
                        origin: origin.cloned(),
                        head: copy_head,
                        deadline,
                        _slot: slot,
                    });
                }
                return;
            }
            (mirror::Decision::SkipLimit, _) => "skipped_limit",
            _ => "skipped_body",
        };
        router.metrics.mirrored(&m.label, result);
    };
    if let [m] = mirrors {
        if !mirror::drawn(m.numerator, m.denominator, router.random()) {
            return None;
        }
        let (decision, slot) = router.mirror_decide_one(&m.label, body, share);
        schedule(m, decision, slot);
    } else {
        let candidates: Vec<Candidate<'_>> = mirrors
            .iter()
            .map(|m| Candidate {
                port: &m.label,
                drawn: mirror::drawn(m.numerator, m.denominator, router.random()),
            })
            .collect();
        if !candidates.iter().any(|c| c.drawn) {
            return None;
        }
        let decided = router.mirror_decide(&candidates, body, share);
        for (m, decision) in mirrors.iter().zip(decided) {
            if let Some((decision, slot)) = decision {
                schedule(m, decision, slot);
            }
        }
    }
    let bodiless = !deferred.is_empty();
    if !bodiless && !awaiting {
        return None;
    }
    Some(MirrorGate {
        env: env.clone(),
        open: open.map(|(tx, _)| tx),
        sent: sent.clone(),
        bodiless,
        deferred,
        body: awaiting.then(|| source.whole()),
        deadline,
    })
}

impl Serving {
    /// A head the reader refused: the access line and the count (the `400` itself is written
    /// by the caller).
    fn refused(&self, request: Option<&mimic_core::proxy::http1::RequestHead>) {
        exchange::refused(&self.ctx, request);
        count_request(
            self.mesh.router(),
            &self.backend.service,
            "none",
            &self.backend.label,
            StatusCode::BAD_REQUEST,
            Some(Reason::InvalidRequest),
            Instant::now(),
        );
    }

    async fn call(
        &self,
        req: Request<hyper::body::Incoming>,
        protocol: Protocol,
    ) -> Result<Response<MeshBody>, BoxError> {
        let http1 = protocol == Protocol::Http1;
        let label = if http1 { "http1" } else { "h2" };
        if let Some(mock) = self.mock.as_ref().filter(|m| m.active()) {
            let conn = self
                .mocked
                .get_or_init(|| mock.switched_mesh(self.ctx.clone(), !http1));
            let answered = conn.serve(req).await?;
            return Ok(answered.map(|body| MeshBody {
                upstream: None,
                mocked: Some(body.map_err(|never| match never {}).boxed_unsync()),
                hold: None,
                cutoff: None,
                idle: None,
                idle_sleep: None,
                completed: true,
                done: None,
                on_drop: None,
            }));
        }
        let began = Instant::now();
        if req.method() == Method::CONNECT || (http1 && req.headers().contains_key(header::UPGRADE))
        {
            let (mut tracker, _) = Tracker::start(&self.ctx, label, self.tap.as_ref(), req);
            let (view_etag, view_age_ms) = self.mesh.view_snapshot();
            tracker.view(view_etag, view_age_ms);
            tracker.decision("mesh_local", "sidecar_answer");
            return Ok(own_answer(
                self.mesh.router(),
                Some(tracker),
                &self.backend.service,
                ("none", &self.backend.label),
                (StatusCode::NOT_IMPLEMENTED, Reason::Unsupported),
                http1,
                began,
            ));
        }
        let mut req = req;
        if http1 {
            strip_hop_by_hop(req.headers_mut(), true);
        }
        let (mut tracker, req) = Tracker::start(&self.ctx, label, self.tap.as_ref(), req);
        let (view_etag, view_age_ms) = self.mesh.view_snapshot();
        tracker.view(view_etag, view_age_ms);
        let (head, body) = req.into_parts();
        let stale = self.mesh.stale();
        let off = self.mesh.off();
        let direct = stale || off;
        let fallback_reason = if off {
            Some("mesh_off")
        } else if stale {
            Some("stale_view")
        } else {
            None
        };
        let routed = if direct { None } else { self.backend.routed() };
        let fields = (!direct && (routed.is_some() || self.backend.retry.has_faults()))
            .then(|| field_list(&head));
        let parts = fields.as_deref().map(|fields| request_parts(&head, fields));
        if let (Some(routed), Some(parts)) = (&routed, &parts) {
            match self.select(routed, parts) {
                Selected::Rule {
                    view,
                    rule,
                    backend,
                } => {
                    let route = &view.name;
                    tracker.matched(route, rule);
                    let original = if !Arc::ptr_eq(&backend, &self.backend) {
                        backend.original()
                    } else {
                        Some(self.ctx.dst)
                    };
                    return execute_route(RouteExec {
                        env: self.mesh.env(),
                        protocol,
                        upstream: protocol,
                        origin: self.origin.as_ref(),
                        tracker: Some(tracker),
                        service_label: &self.backend.service,
                        route,
                        backend,
                        original,
                        fallback_dst: self.ctx.dst,
                        skip_faults_and_breaker: false,
                        stale_cluster_only: false,
                        fallback_reason: None,
                        allow_trusted_refusal: self.origin.is_none(),
                        strip_response_mimic: false,
                        filters: view.rules[rule].filters.as_ref(),
                        timeouts: view.rules[rule].timeouts.as_ref(),
                        head,
                        body,
                        began,
                    })
                    .await;
                }
                Selected::Answer {
                    view,
                    rule,
                    status,
                    reason,
                    backend,
                } => {
                    let mut route = "none";
                    if let Some(view) = view {
                        route = &view.name;
                        tracker.matched(route, rule);
                    }
                    tracker.decision("mesh_local", "sidecar_answer");
                    return Ok(own_answer(
                        self.mesh.router(),
                        Some(tracker),
                        &self.backend.service,
                        (route, backend),
                        (status, reason),
                        false,
                        began,
                    ));
                }
            }
        }
        execute_route(RouteExec {
            env: self.mesh.env(),
            protocol,
            upstream: protocol,
            origin: self.origin.as_ref(),
            tracker: Some(tracker),
            service_label: &self.backend.service,
            route: "none",
            backend: self.backend.clone(),
            original: Some(self.ctx.dst),
            fallback_dst: self.ctx.dst,
            skip_faults_and_breaker: direct,
            stale_cluster_only: direct,
            fallback_reason,
            allow_trusted_refusal: self.origin.is_none(),
            strip_response_mimic: false,
            filters: None,
            timeouts: None,
            head,
            body,
            began,
        })
        .await
    }

    /// The rule of `routed` that matches the request and its drawn backend, or the answer of
    /// the sidecar (spec §7.9 "Routing").
    fn select<'a>(&self, routed: &'a Routed, parts: &RequestParts<'_>) -> Selected<'a> {
        let Some((route, rule)) = routed.table.select(parts) else {
            return Selected::Answer {
                view: None,
                rule: 0,
                status: StatusCode::NOT_FOUND,
                reason: Reason::NoRoute,
                backend: NO_BACKEND,
            };
        };
        let view = &routed.routes[route];
        let backends = &view.rules[rule].backends;
        let invalid = |reason, backend| Selected::Answer {
            view: Some(view),
            rule,
            status: StatusCode::INTERNAL_SERVER_ERROR,
            reason,
            backend,
        };
        match draw(backends, self.mesh.router().random()) {
            Pick::NoBackend => invalid(Reason::NoBackend, NO_BACKEND),
            Pick::Invalid => invalid(Reason::InvalidBackend, INVALID_BACKEND),
            Pick::Backend(i) => {
                let b = &backends[i];
                let found = b
                    .service
                    .as_deref()
                    .zip(b.port)
                    .and_then(|(service, port)| self.mesh.router().backend(service, port));
                match found {
                    Some(backend) => Selected::Rule {
                        view,
                        rule,
                        backend,
                    },
                    // A backend the view does not hold is as invalid as one it names so.
                    None => invalid(Reason::InvalidBackend, INVALID_BACKEND),
                }
            }
        }
    }
}

/// The body of a request as its head tells it (spec §7.9 "Mirrors").
fn body_state(headers: &HeaderMap, ended: bool) -> mirror::Body {
    if ended {
        return mirror::Body::None;
    }
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(mirror::Body::Unknown, mirror::Body::Declared)
}

/// The head of a copy: what the primary's first try sends, or what the app sent.
struct CopyHead {
    method: Method,
    uri: hyper::Uri,
    version: hyper::Version,
    headers: HeaderMap,
    extensions: Extensions,
}

impl CopyHead {
    fn of(head: &Parts, headers: &HeaderMap) -> CopyHead {
        CopyHead {
            method: head.method.clone(),
            uri: head.uri.clone(),
            version: head.version,
            headers: headers.clone(),
            extensions: head.extensions.clone(),
        }
    }

    fn into_request(self, body: Option<&Held>) -> Request<Attempt> {
        let mut request = Request::new(body.map_or_else(Attempt::bodiless, Held::attempt));
        *request.method_mut() = self.method;
        *request.uri_mut() = self.uri;
        *request.version_mut() = self.version;
        *request.headers_mut() = self.headers;
        *request.extensions_mut() = self.extensions;
        request
    }
}

/// What holds the copies of a request back until the primary's response head arrived or the call
/// ended without one (spec §7.9 "Mirrors", "Start"): dropping it, when the call ends or its
/// future is dropped (the client left), opens it as well.
struct MirrorGate {
    env: MeshEnv,
    open: Option<watch::Sender<()>>,
    /// Set when it opens before the deadline and a copy without a body, or one that already has
    /// its body, is then sent (or fails).
    sent: Arc<AtomicBool>,
    bodiless: bool,
    deferred: Vec<Copy>,
    body: Option<Whole>,
    deadline: Instant,
}

impl Drop for MirrorGate {
    fn drop(&mut self) {
        let ready = self.bodiless
            || !self.deferred.is_empty()
            || self.body.as_ref().is_some_and(Whole::given);
        let now = Instant::now();
        if claim_at(&self.sent, &self.env, ready, self.deadline, now) {
            let router = self.env.router();
            for copy in self.deferred.drain(..) {
                if now < copy.deadline {
                    tokio::spawn(copy.run());
                } else {
                    router.metrics.mirrored(&copy.backend.label, "error");
                }
            }
        }
        self.open.take();
    }
}

/// The one place that sets `sent`, for the gate and the copy: a copy that is `ready` and is before
/// its deadline is claimed as sent, and none is claimed after `SIGTERM`. Returns `false` once the
/// mesh stops: no copy starts then.
fn claim(sent: &AtomicBool, env: &MeshEnv, ready: bool, deadline: Instant) -> bool {
    claim_at(sent, env, ready, deadline, Instant::now())
}

fn claim_at(
    sent: &AtomicBool,
    env: &MeshEnv,
    ready: bool,
    deadline: Instant,
    now: Instant,
) -> bool {
    if env.stopping() {
        return false;
    }
    if ready && now < deadline {
        sent.store(true, Ordering::SeqCst);
    }
    true
}

/// A copy of a request on its way to a pod of a mirror (spec §7.9 "Mirrors"): one try, in its
/// own task and on pools of its own, never awaited by the request. It holds its slot until it
/// ends.
struct Copy {
    env: MeshEnv,
    backend: Arc<Backend>,
    /// The protocol of `backend`.
    protocol: Protocol,
    origin: Option<Arc<Origin>>,
    head: CopyHead,
    /// The body, when the request has one: it comes once its end was read from the app, whole,
    /// or never (`None`).
    body: Option<oneshot::Receiver<Option<Held>>>,
    /// Opens at the primary's response head, or at its end without one; `None` when spawned
    /// directly by [`MirrorGate::drop`].
    go: Option<watch::Receiver<()>>,
    /// Set once a copy with a body has it and the primary's head is there.
    sent: Arc<AtomicBool>,
    /// When the copy is given up, wherever it is.
    deadline: Instant,
    _slot: Slot,
}

impl Copy {
    async fn run(mut self) {
        let router = self.env.router();
        let _armed = Armed::new(&router.timers);
        let at = tokio::time::Instant::from(self.deadline);
        let held = match self.body.take() {
            None => None,
            Some(rx) => match tokio::time::timeout_at(at, rx).await {
                Ok(Ok(Some(held))) => Some(held),
                // Too large, cut, gone or not ended at the deadline.
                _ => {
                    if !self.env.stopping() {
                        router.metrics.mirrored(&self.backend.label, "skipped_body");
                    }
                    return;
                }
            },
        };
        // Not before the primary's head; the sender is dropped when the call ends.
        if let Some(go) = self.go.as_mut()
            && tokio::time::timeout_at(at, go.changed()).await.is_err()
        {
            if !self.env.stopping() {
                router.metrics.mirrored(&self.backend.label, "error");
            }
            return;
        }
        // No copy starts after `SIGTERM`; those in flight are dropped with the process.
        if !claim(&self.sent, &self.env, held.is_some(), self.deadline) {
            return;
        }
        let result = attempt_copy(
            &self.env,
            &self.backend,
            self.protocol,
            self.origin.as_ref(),
            self.deadline,
            self.head,
            held.as_ref(),
        )
        .await;
        router.metrics.mirrored(&self.backend.label, result);
    }
}

/// `sent` when a response head came back, else `error`.
async fn attempt_copy(
    env: &MeshEnv,
    backend: &Backend,
    protocol: Protocol,
    origin: Option<&Arc<Origin>>,
    deadline: Instant,
    head: CopyHead,
    held: Option<&Held>,
) -> &'static str {
    let router = env.router();
    let at = tokio::time::Instant::from(deadline);
    let Plan::Pod(pick) = backend.plan(router, &mut Planner::new(0)) else {
        return "error";
    };
    let upstream = pick.endpoint().addr;
    let mut lease: Option<Lease> = None;
    let (mut parts, body) = head.into_request(held).into_parts();
    if framing::request(&mut parts, protocol, held.is_none()).is_none() {
        return "error";
    }
    let mut req = Request::from_parts(parts, body);
    // An unwritten request, because the pod had closed the connection, goes once more on a
    // new one: the same try.
    let response = loop {
        let connected = tokio::time::timeout_at(
            at,
            router.mirror_pools.checkout(
                upstream,
                protocol,
                origin,
                lease.as_ref(),
                (router.connect_timeout, &backend.retry.max_connections()),
            ),
        )
        .await;
        let mut connected = match connected {
            Ok(Ok(connected)) => {
                router.succeeded(&pick);
                connected
            }
            Ok(Err(e)) => {
                tracing::debug!(%upstream, error = %e, "connect to the mirror's pod failed");
                if !backend.guessed_http2(&e) {
                    router.failed(&pick);
                    backend.record(router, upstream, Counted::ConnectFailed);
                }
                return "error";
            }
            Err(_) => return "error",
        };
        let sent = tokio::time::timeout_at(at, connected.send(req)).await;
        match sent {
            Err(_) => {
                connected.discard();
                return "error";
            }
            Ok(Sent::Response(response)) => {
                // A copy's status is never read: a head says the pod answers.
                backend.record(router, upstream, Counted::Head(200));
                lease = Some(connected);
                break response;
            }
            Ok(Sent::Unsent(unsent)) if lease.is_none() => {
                req = *unsent;
                lease = Some(connected);
            }
            Ok(Sent::Unsent(_)) => {
                backend.record(router, upstream, Counted::ConnectFailed);
                return "error";
            }
            Ok(Sent::Failed(e)) => {
                let counted = match pool::failure(&e, connected.goaway()) {
                    Failure::RefusedStream => Counted::RefusedStream,
                    Failure::Response => Counted::InvalidResponse,
                    _ => Counted::Reset,
                };
                backend.record(router, upstream, counted);
                return "error";
            }
        }
    };
    // The answer is read and dropped as it comes; one that is not over at the deadline
    // costs the connection.
    let mut body = response.into_body();
    let drained = tokio::time::timeout_at(at, async {
        while let Some(frame) = body.frame().await {
            if frame.is_err() {
                return false;
            }
        }
        true
    })
    .await;
    if !matches!(drained, Ok(true))
        && let Some(lease) = lease.as_mut()
    {
        lease.discard();
    }
    "sent"
}

/// Whether the answer is a trusted refusal of the pod the try went to (spec §7.9 "Retries").
fn refusal_of(
    response: &Response<hyper::body::Incoming>,
    pick: Option<&InFlight>,
    tls: bool,
) -> Option<Refusal> {
    // Over intercepted TLS the callee's sidecar cannot strip the fields (spec §7.9 "Retries").
    if tls {
        return None;
    }
    let pod = pick?.endpoint().addr;
    if response.status() != StatusCode::SERVICE_UNAVAILABLE {
        return None;
    }
    let headers = response.headers();
    let fields: Vec<(&[u8], &[u8])> = headers
        .get_all("x-mimic-error")
        .iter()
        .map(|v| (&b"x-mimic-error"[..], v.as_bytes()))
        .chain(
            headers
                .get_all("x-mimic-endpoint")
                .iter()
                .map(|v| (&b"x-mimic-endpoint"[..], v.as_bytes())),
        )
        .chain(
            headers
                .get_all("x-mimic-origin")
                .iter()
                .map(|v| (&b"x-mimic-origin"[..], v.as_bytes())),
        )
        .collect();
    trusted(response.status().as_u16(), &fields, Some(pod))
}

/// The fields of a request head, in the order received, for the route match and the fault
/// decision.
pub(crate) fn field_list(head: &Parts) -> Vec<(&str, &[u8])> {
    head.headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect()
}

/// What the route match and the fault decision see of a request: its method, target and
/// `fields`.
pub(crate) fn request_parts<'a>(
    head: &'a Parts,
    fields: &'a [(&'a str, &'a [u8])],
) -> RequestParts<'a> {
    let (path, query) = split_target(head.uri.path_and_query().map_or("", |p| p.as_str()));
    RequestParts {
        method: head.method.as_str(),
        path,
        query,
        headers: fields,
    }
}

/// An answer of the sidecar: `x-mimic-error` and no body. With `close` the connection ends.
pub(crate) fn answer(status: StatusCode, reason: Reason, close: bool) -> Response<MeshBody> {
    let mut response = empty(status, close);
    let reason = HeaderValue::from_static(reason.as_str());
    response.headers_mut().insert("x-mimic-error", reason);
    response
}

/// An answer of mimic without a body.
fn empty(status: StatusCode, close: bool) -> Response<MeshBody> {
    let mut response = Response::new(MeshBody::empty());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    // A `204` or a `304` has no content and no `content-length` (RFC 9110 §8.6).
    if status != StatusCode::NO_CONTENT && status != StatusCode::NOT_MODIFIED {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    }
    if close {
        headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

/// Removes the fields that concern one hop (RFC 9110 §7.6.1): `Connection` and the fields it
/// names, `Keep-Alive`, `Proxy-Connection`, and `TE` but for `trailers` on a request. The
/// fields that frame or address the message are never removed by a `Connection` naming them.
pub(crate) fn strip_headers(headers: &mut HeaderMap, pred: fn(&str) -> bool) {
    let drop_names: Vec<HeaderName> = headers
        .keys()
        .filter(|name| pred(name.as_str()))
        .cloned()
        .collect();
    for name in drop_names {
        headers.remove(name);
    }
}

pub(crate) fn strip_hop_by_hop(headers: &mut HeaderMap, request: bool) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|token| HeaderName::from_bytes(token.trim().as_bytes()).ok())
        .collect();
    for name in named {
        if ![
            header::CONTENT_LENGTH,
            header::TRANSFER_ENCODING,
            header::HOST,
        ]
        .contains(&name)
        {
            headers.remove(name);
        }
    }
    headers.remove(header::CONNECTION);
    headers.remove("keep-alive");
    headers.remove("proxy-connection");
    let trailers = request
        && headers
            .get_all(header::TE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("trailers"));
    headers.remove(header::TE);
    if trailers {
        headers.insert(header::TE, HeaderValue::from_static("trailers"));
    }
}

/// What the first request head of a connection says about its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Head {
    /// The head is not whole yet.
    Partial,
    /// An `Upgrade` or a `CONNECT`: the connection stays on the byte relay.
    Relay,
    /// An ordinary request: the connection is balanced.
    Routed,
}

/// Looks at the first request head of a connection in `buf` (spec §7.9): a `CONNECT` or a
/// request with an `Upgrade` field keeps the byte relay. `from` is as for [`head_end`]: the
/// length of `buf` at the last call minus 3 (MSH-97).
pub(crate) fn head_kind(buf: &[u8], from: usize) -> Head {
    #[cfg(test)]
    count_examined(buf.len().saturating_sub(from));
    match head_end(buf, from) {
        None => Head::Partial,
        Some(end) if leaves(&buf[..end]) => Head::Relay,
        Some(_) => Head::Routed,
    }
}

#[cfg(test)]
thread_local! {
    static EXAMINED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Test counter of the bytes `head_kind` gives `head_end` to examine, from `from` to the end
/// (MSH-97): the most `head_end` can examine.
#[cfg(test)]
fn count_examined(n: usize) {
    EXAMINED.with(|e| e.set(e.get() + n as u64));
}

/// The bytes examined on this thread since the last call.
#[cfg(test)]
pub(crate) fn take_examined() -> u64 {
    EXAMINED.with(|e| e.replace(0))
}

#[cfg(test)]
mod tests {
    use super::{Arc, AtomicBool, Duration, Instant, MeshState, MirrorGate, Ordering};
    use super::{REFUSED, Reason};

    fn gate(mesh: &MeshState, sent: &Arc<AtomicBool>) -> MirrorGate {
        MirrorGate {
            env: mesh.env().clone(),
            open: None,
            sent: sent.clone(),
            bodiless: true,
            deferred: Vec::new(),
            body: None,
            deadline: Instant::now() + Duration::from_secs(10),
        }
    }

    // The shutdown race itself (`SIGTERM` between the check and the store) cannot be timed
    // without a sleep: this checks the guard, the state at the moment the gate opens.
    #[test]
    fn rte_84_a_gate_that_opens_while_the_mesh_stops_does_not_claim_a_copy_as_sent() {
        let mesh = MeshState::default();
        let sent = Arc::new(AtomicBool::new(false));
        drop(gate(&mesh, &sent));
        assert!(sent.load(Ordering::SeqCst), "a copy that is sure to go");
        mesh.stop();
        let sent = Arc::new(AtomicBool::new(false));
        drop(gate(&mesh, &sent));
        assert!(!sent.load(Ordering::SeqCst), "no copy starts after SIGTERM");
    }

    #[test]
    fn rte_84_claim_is_made_only_when_ready_before_the_deadline_and_not_stopped() {
        let mesh = MeshState::default();
        let ahead = Instant::now() + Duration::from_secs(10);
        let claimed = |mesh: &MeshState, ready: bool, deadline: Instant| {
            let sent = AtomicBool::new(false);
            let go = super::claim(&sent, mesh.env(), ready, deadline);
            (go, sent.load(Ordering::SeqCst))
        };
        assert_eq!(claimed(&mesh, true, ahead), (true, true), "ready copy");
        assert_eq!(claimed(&mesh, false, ahead), (true, false), "no body yet");
        assert_eq!(
            claimed(&mesh, true, Instant::now()),
            (true, false),
            "at deadline"
        );
        mesh.stop();
        assert_eq!(claimed(&mesh, true, ahead), (false, false), "after SIGTERM");
    }

    #[test]
    fn adm_51_the_refused_head_answer_carries_the_invalid_request_reason() {
        let field = format!("\r\nx-mimic-error: {}\r\n", Reason::InvalidRequest.as_str());
        assert!(
            REFUSED.windows(field.len()).any(|w| w == field.as_bytes()),
            "REFUSED does not write Reason::InvalidRequest"
        );
    }

    #[tokio::test]
    async fn rte_84_a_deferred_bodiless_copy_only_spawns_when_gate_drops_before_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_task = accepted.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepted_task.fetch_add(1, Ordering::AcqRel);
                let _ = tokio::io::AsyncWriteExt::write_all(
                    &mut stream,
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
            }
        });
        let json = format!(
            r#"{{"cluster":"local","format":1,"generations":{{}},"mesh":true,"mode":"none","services":{{"shop/cart-shadow":{{"endpoints":{{"80":[{{"ip":"{}","port":{},"ready":true}}]}},"generations":{{}},"ips":[],"policy":{{"circuitBreaker":{{"maxConnections":1024,"maxRequests":1024}},"faults":[],"loadBalancer":{{"slowStartSeconds":0}},"outlierDetection":{{"baseEjectionSeconds":30,"consecutive5xx":0,"consecutiveFailures":5,"maxEjectionPercent":50}},"retries":3,"retryBudget":{{"minPerSecond":10,"percent":20,"windowSeconds":10}}}},"ports":{{"80":{{"targetPort":8080}}}}}}}}}}"#,
            addr.ip(),
            addr.port()
        );
        let view = mimic_core::mesh::view::View::from_json(&json, &Default::default()).unwrap();
        let mesh = MeshState::default();
        let router = mesh.router();
        router.apply(&view);
        let backend = router.backend("shop/cart-shadow", 80).unwrap();
        let req = hyper::Request::get("/x").body(()).unwrap();
        let (parts, _) = req.into_parts();

        // 1) Before deadline and not stopping: nothing spawns while gate lives; spawns on drop.
        let sent = Arc::new(AtomicBool::new(false));
        let (_, slot) = router.mirror_decide_one(
            "shop/cart-shadow:80",
            mimic_core::mesh::mirror::Body::None,
            0,
        );
        let copy = super::Copy {
            env: mesh.env().clone(),
            backend: backend.clone(),
            protocol: super::Protocol::Http1,
            origin: None,
            head: super::CopyHead::of(&parts, &parts.headers),
            body: None,
            go: None,
            sent: sent.clone(),
            deadline: Instant::now() + Duration::from_secs(5),
            _slot: slot.unwrap(),
        };
        let gate = MirrorGate {
            env: mesh.env().clone(),
            open: None,
            sent: sent.clone(),
            bodiless: true,
            deferred: vec![copy],
            body: None,
            deadline: Instant::now() + Duration::from_secs(5),
        };
        tokio::task::yield_now().await;
        assert_eq!(mesh.armed_timers_for_test(), 0);
        assert_eq!(accepted.load(Ordering::Acquire), 0);
        assert!(!sent.load(Ordering::SeqCst));
        drop(gate);
        assert!(sent.load(Ordering::SeqCst));
        while accepted.load(Ordering::Acquire) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // 2) Past deadline and not stopping: no spawn on drop; counted as error.
        let sent = Arc::new(AtomicBool::new(false));
        let (_, slot) = router.mirror_decide_one(
            "shop/cart-shadow:80",
            mimic_core::mesh::mirror::Body::None,
            0,
        );
        let past = Instant::now() - Duration::from_millis(1);
        let copy = super::Copy {
            env: mesh.env().clone(),
            backend,
            protocol: super::Protocol::Http1,
            origin: None,
            head: super::CopyHead::of(&parts, &parts.headers),
            body: None,
            go: None,
            sent: sent.clone(),
            deadline: past,
            _slot: slot.unwrap(),
        };
        let gate = MirrorGate {
            env: mesh.env().clone(),
            open: None,
            sent: sent.clone(),
            bodiless: true,
            deferred: vec![copy],
            body: None,
            deadline: past,
        };
        drop(gate);
        tokio::task::yield_now().await;
        assert!(!sent.load(Ordering::SeqCst));
        assert_eq!(accepted.load(Ordering::Acquire), 1);

        let mut reg = prometheus_client::registry::Registry::default();
        router.metrics.register(&mut reg);
        let mut out = String::new();
        prometheus_client::encoding::text::encode(&mut out, &reg).unwrap();
        assert!(
            out.contains(r#"mesh_mirrored_total{backend="shop/cart-shadow:80",result="error"} 1"#)
        );
    }
}
