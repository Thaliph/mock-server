//! Access log lines (spec §4.1): one per HTTP exchange and one per opaque or TLS connection,
//! written when it ends. Only the fields of the spec table are logged: never a header value,
//! a query string or a body.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use mimic_core::discovery::redact;
use mimic_core::mesh::reason::Reason;

use crate::listener::Direction;

/// Longest path logged, in bytes.
const MAX_PATH: usize = 1024;

/// How an exchange or connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    UpstreamReset,
    ClientAbort,
    /// A route timeout expired (spec §7.9 "Timeouts").
    Timeout,
    /// An HTTP/2 connection broken by the client at connection level.
    Rejected,
    /// An HTTP/1 message the codec cannot frame: the rest of the connection is a tunnel.
    Unframed,
    /// Closed at the end of the shutdown grace.
    Shutdown,
    /// A connection the mock closed instead of connecting it (spec §5, §8).
    MockClosed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::UpstreamReset => "upstream_reset",
            Outcome::ClientAbort => "client_abort",
            Outcome::Timeout => "timeout",
            Outcome::Rejected => "rejected",
            Outcome::Unframed => "unframed",
            Outcome::Shutdown => "shutdown",
            Outcome::MockClosed => "mock_closed",
        }
    }
}

/// Outbound routing decision logged on HTTP exchanges (spec §4.1, #969).
#[derive(Debug, Clone, Default)]
pub struct RouteDecision {
    pub path_kind: Option<&'static str>,
    pub decision_reason: Option<&'static str>,
    pub view_etag: Option<Arc<str>>,
    pub view_age_ms: Option<u64>,
}

/// One finished HTTP exchange.
pub struct Exchange {
    pub direction: Direction,
    pub protocol: &'static str,
    pub dst: SocketAddr,
    pub authority: String,
    pub method: Option<String>,
    /// Path without the query string.
    pub path: Option<String>,
    pub status: Option<u16>,
    pub grpc_status: Option<u64>,
    pub upgrade: bool,
    /// Decrypted by interception or gateway TLS termination.
    pub tls: bool,
    /// Decrypted by mesh mTLS (§7.13).
    pub mesh_tls: bool,
    /// Application identity of the mesh peer (`<namespace>/<application>`), when `mesh_tls`.
    pub peer: Option<String>,
    /// Normalised SNI of a gateway HTTPS connection, absent without SNI (`GW-108`).
    pub sni: Option<String>,
    pub outcome: Outcome,
    /// `None` for an exchange rejected before any request is read.
    pub duration: Option<Duration>,
    pub head: Option<Duration>,
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// Answered by the mock (spec §8): the tier, or `miss`.
    pub mock: Option<&'static str>,
    /// Why a mocked request was a miss.
    pub mock_miss: Option<&'static str>,
    /// Unquoted `ETag` of the mock snapshot that decided the request (#610).
    pub mock_set: Option<Arc<str>>,
    /// The uid of the load test run that sent the request (spec §7.8).
    pub load_run: Option<String>,
    /// Mesh-routed requests only (spec §7.9): `<namespace>/<name>:<port>` of the Service port.
    pub backend: Option<String>,
    /// Mesh-routed requests only: the pod the request went to.
    pub upstream: Option<SocketAddr>,
    /// Mesh-routed requests only: the number of tries (spec §7.9 "Retries").
    pub attempts: Option<u32>,
    /// Routed requests only (spec §7.9 "Routing"): the route that matched, `<namespace>/<name>`,
    /// and the index of its rule; gateway requests also record the winning `listener` name.
    pub listener: Option<String>,
    pub route: Option<Arc<str>>,
    pub rule: Option<usize>,
    /// With `result: timeout`: the route timeout that expired, `request` or `backendRequest`.
    pub timeout: Option<&'static str>,
    /// Routed requests only (spec §7.9 "Mirrors"): a copy was sent to a mirror.
    pub mirrored: bool,
    /// Mesh-routed requests the sidecar answered itself (spec §4.1): the `x-mimic-error` it wrote.
    pub reason: Option<Reason>,
    /// Mesh-routed requests a fault of the drawn backend's policy was injected into (spec §7.9
    /// "Fault injection"): `abort` or `delay`, and the delay of a `delay`.
    pub fault: Option<&'static str>,
    pub fault_delay_ms: Option<u64>,
    /// Outbound HTTP routing decision (spec §4.1, #969).
    pub decision: Option<RouteDecision>,
}

/// One finished opaque or TLS connection.
pub struct Connection {
    pub direction: Direction,
    pub protocol: &'static str,
    pub dst: SocketAddr,
    pub sni: Option<String>,
    /// Decrypted by mesh mTLS (§7.13).
    pub mesh_tls: bool,
    /// Application identity of the mesh peer (`<namespace>/<application>`), when `mesh_tls`.
    pub peer: Option<String>,
    /// Outbound TLS only: why the connection was not intercepted.
    pub interception: Option<&'static str>,
    pub outcome: Outcome,
    pub duration: Duration,
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// A connection balanced per connection (spec §7.9 "L4 balancing"): the Service port and
    /// the pod, or the original destination after a fallback.
    pub backend: Option<String>,
    pub upstream: Option<SocketAddr>,
    /// The connects it took (spec §7.9 "Retries").
    pub attempts: Option<u32>,
    /// A connection that the TCP policy closed in mock (spec §8, #608): `tcp` or `silent`.
    pub traffic: Option<&'static str>,
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// `path` cut to [`MAX_PATH`] bytes on a character boundary.
pub fn truncate_path(path: &str) -> &str {
    let mut end = path.len().min(MAX_PATH);
    while !path.is_char_boundary(end) {
        end -= 1;
    }
    &path[..end]
}

/// Spec §6: the path goes through the value detectors before it is cut and logged.
pub fn exchange(e: &Exchange) {
    tracing::info!(
        target: "access",
        direction = e.direction.as_str(),
        protocol = e.protocol,
        dst = %e.dst,
        authority = e.authority.as_str(),
        method = e.method.as_deref(),
        path = e.path
            .as_deref()
            .map(redact::path)
            .as_deref()
            .map(truncate_path),
        status = e.status,
        grpc_status = e.grpc_status,
        upgrade = e.upgrade,
        tls = e.tls.then_some(true),
        mesh_tls = e.mesh_tls.then_some(true),
        peer = e.peer.as_deref(),
        sni = e.sni.as_deref(),
        result = e.outcome.as_str(),
        duration_ms = e.duration.map(millis),
        head_ms = e.head.map(millis),
        bytes_in = e.bytes_in,
        bytes_out = e.bytes_out,
        mock = e.mock,
        mock_miss = e.mock_miss,
        mock_set = e.mock_set.as_deref(),
        load_run = e.load_run.as_deref(),
        backend = e.backend.as_deref(),
        upstream = e.upstream.map(|a| a.to_string()).as_deref(),
        attempts = e.attempts,
        listener = e.listener.as_deref(),
        route = e.route.as_deref(),
        rule = e.rule,
        timeout = e.timeout,
        mirrored = e.mirrored.then_some(true),
        reason = e.reason.map(Reason::as_str),
        fault = e.fault,
        fault_delay_ms = e.fault_delay_ms,
        path_kind = e.decision.as_ref().and_then(|d| d.path_kind),
        decision_reason = e.decision.as_ref().and_then(|d| d.decision_reason),
        view_etag = e.decision.as_ref().and_then(|d| d.view_etag.as_deref()),
        view_age_ms = e.decision.as_ref().and_then(|d| d.view_age_ms),
        "http exchange"
    );
}

pub fn connection(c: &Connection) {
    tracing::info!(
        target: "access",
        direction = c.direction.as_str(),
        protocol = c.protocol,
        dst = %c.dst,
        sni = c.sni.as_deref(),
        mesh_tls = c.mesh_tls.then_some(true),
        peer = c.peer.as_deref(),
        interception = c.interception,
        result = c.outcome.as_str(),
        duration_ms = millis(c.duration),
        bytes_in = c.bytes_in,
        bytes_out = c.bytes_out,
        backend = c.backend.as_deref(),
        upstream = c.upstream.map(|a| a.to_string()).as_deref(),
        attempts = c.attempts,
        traffic = c.traffic,
        "connection"
    );
}
