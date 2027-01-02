//! Mock mode (spec §8): the pure part. The request signature, the lookup in the egress
//! snapshot, the tiers, the answer and the latency draw. No I/O, no clock: the sidecar owns
//! the sockets and the timers, and hands the draw its random numbers.

mod applied;
pub mod breakdown;
mod convergence;
mod coverage;
mod effective;
mod index;
mod latency;
mod matching;
mod missing;
pub mod otlp;
mod relayed;
mod signature;
mod tcp;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_applied;
#[cfg(test)]
mod tests_convergence;
#[cfg(test)]
mod tests_match_headers;
#[cfg(test)]
mod tests_missing;
#[cfg(test)]
mod tests_otlp;
#[cfg(test)]
mod tests_tcp;

use std::net::SocketAddr;
use std::sync::Arc;

use crate::discovery::histogram::Histogram;

pub use applied::{Applied, Condition, ConditionStatus, ModeAppliedInput, mode_applied};
pub use breakdown::{
    MAX_BREAKDOWN_BYTES, MAX_BREAKDOWN_ENDPOINTS, MAX_BREAKDOWN_KEY_BYTES, MAX_PERMILLE,
    MatchBreakdownReport, MatchBreakdownTable, MatchSharesPermille, MatchThresholdError,
    MatchThresholds, MatchTierCounts, OTHER_ENDPOINT, PodMatchBreakdown, ThresholdViolation,
    evaluate_match_breakdown, merge_pod_breakdowns,
};
pub use convergence::{
    Convergence, MAX_PULL_UID_BYTES, MAX_SETS, RelayedStatus, SetsStatus, VM_PULL_PREFIX,
    convergence, parse_pull, relayed_status, sets_status,
};
pub use coverage::{Coverage, CoverageState, ExpectedPod, evaluate_coverage};
pub use effective::{
    DEFAULT_FACTOR, Effective, MockSettings, effective, missing_asset_etag, valid_asset_digest,
};
pub use index::Index;
pub use latency::{
    MAX_DELAY_MS, MAX_FACTOR, Random, draw, factor_number, format_factor, offsets, parse_factor,
    parse_factor_header, parse_mode_header, scale,
};
pub use matching::{
    MAX_MATCH_HEADER_BYTES, MAX_MATCH_HEADERS, MatchPolicy, format_match_headers_header,
    is_valid_match_header_name, parse_match_header, parse_match_headers_header,
    sanitize_match_headers,
};
pub use missing::{
    MAX_MISSING, MAX_MISSING_BYTES, Merged, Missing, MissingCall, MissingCalls, MissingTable,
    breakdown_key, merge as merge_missing,
};
pub use relayed::{Destination, MAX_RELAYED, MAX_RELAYED_BYTES, Relayed, relayed_header};
pub use signature::{Signature, is_grpc, signature, signature_with_headers};
pub use tcp::{Opaque, OpaqueAction, TcpPolicy, opaque, parse_tcp_header};

/// A request as a mocked connection reads it. Bodies are already content-decoded and cut to
/// the capture limit of spec §8.
#[derive(Debug, Clone)]
pub struct Request<'a> {
    pub method: &'a str,
    /// `Host`, or `:authority` for h2, as received.
    pub target: Option<&'a str>,
    /// An intercepted TLS connection (default port 443), else cleartext (80).
    pub tls: bool,
    pub sni: Option<&'a str>,
    /// The original destination.
    pub dst: SocketAddr,
    /// HTTP/2: a gRPC request needs it.
    pub h2: bool,
    /// Path without query, as received.
    pub path: &'a str,
    /// The raw query, without `?`.
    pub query: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    /// The request body when it is available for matching.
    pub body: Option<&'a [u8]>,
}

/// How an answer was chosen (spec §8 "Tiers").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Exact,
    Endpoint,
    Fallback,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Exact => "exact",
            Tier::Endpoint => "endpoint",
            Tier::Fallback => "fallback",
        }
    }
}

/// Why a request is not answered from the snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Miss {
    Authority,
    Endpoint,
    Connect,
    Upgrade,
    Overload,
    /// The request is not `exact` and the policy is `strict` (#607).
    NoMatch,
    /// An external sidecar that does not know its mode yet (spec §7.11, #900).
    ModeUnknown,
}

impl Miss {
    pub fn as_str(self) -> &'static str {
        match self {
            Miss::Authority => "authority",
            Miss::Endpoint => "endpoint",
            Miss::Connect => "connect",
            Miss::Upgrade => "upgrade",
            Miss::Overload => "overload",
            Miss::NoMatch => "no_match",
            Miss::ModeUnknown => "mode_unknown",
        }
    }

    /// The `599` of spec §8 "Miss": the same for every reason, gRPC included.
    pub fn response(self) -> Response {
        Response {
            status: 599,
            headers: vec![
                ("x-mimic-miss".to_string(), "1".to_string()),
                ("content-length".to_string(), "0".to_string()),
            ],
            trailers: Vec::new(),
            body: None,
        }
    }
}

/// A sample's answer, serialised once: status, headers and body (spec §8 "Bounds").
#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    pub(crate) status: u16,
    /// The sample's headers in order, without the ones mimic sets itself.
    pub(crate) headers: Vec<(Box<str>, Box<str>)>,
    pub(crate) body: Box<[u8]>,
    pub(crate) grpc: bool,
    /// gRPC: the trailers, `grpc-status` first (spec §8, "Answer").
    pub(crate) trailers: Vec<(Box<str>, Box<str>)>,
    /// gRPC server streaming: the messages after the first, framed, with their recorded delay.
    pub(crate) steps: Vec<Step>,
    /// gRPC: the names of the recorded trailers that were not kept, as no transport can send
    /// them (spec §8, "Answer"). Never a value.
    pub(crate) invalid: Vec<Box<str>>,
}

/// A message of a streamed answer after the first: its frame, and the recorded delay since the
/// message before it (spec §8, "Answer").
#[derive(Debug, PartialEq, Eq)]
pub struct Step {
    pub delay_ms: u64,
    pub frame: Box<[u8]>,
}

impl Answer {
    pub fn status(&self) -> u16 {
        self.status
    }

    /// The size of the answer in memory, for the bound of PUL-18.
    pub fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.body.len()
            + self
                .steps
                .iter()
                .map(|s| std::mem::size_of::<Step>() + s.frame.len())
                .sum::<usize>()
            + self
                .headers
                .iter()
                .chain(&self.trailers)
                .map(|(n, v)| n.len() + v.len() + 2 * std::mem::size_of::<Box<str>>())
                .sum::<usize>()
    }
}

/// An answer chosen from the snapshot, with the histogram the delay is drawn from.
#[derive(Debug)]
pub struct Hit<'a> {
    pub tier: Tier,
    pub answer: Arc<Answer>,
    pub latency: &'a Histogram,
    /// The method and template of the endpoint the answer comes from.
    pub method: &'a str,
    pub template: &'a str,
}

/// What a mocked exchange sends: status, headers, trailers and a body shared with the index.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub trailers: Vec<(String, String)>,
    body: Option<Arc<Answer>>,
}

impl Response {
    pub fn body(&self) -> &[u8] {
        self.body.as_deref().map_or(&[], |a| &a.body)
    }

    /// The messages after the first of a streamed answer (none for any other).
    pub fn steps(&self) -> &[Step] {
        self.body.as_deref().map_or(&[], |a| &a.steps)
    }
}

/// The body of a response, shared with the index: it hands the bytes to a transport without
/// copying them.
#[derive(Debug, Clone)]
pub struct SharedBody(Arc<Answer>);

impl SharedBody {
    /// The messages after the first of a streamed answer.
    pub fn steps(&self) -> &[Step] {
        &self.0.steps
    }

    /// The frame of step `index`, as an owner of the shared answer: no copy.
    pub fn frame(&self, index: usize) -> Option<SharedFrame> {
        (index < self.0.steps.len()).then(|| SharedFrame(Arc::clone(&self.0), index))
    }
}

/// The frame of one step, handed to a transport without copying it.
#[derive(Debug, Clone)]
pub struct SharedFrame(Arc<Answer>, usize);

impl AsRef<[u8]> for SharedFrame {
    fn as_ref(&self) -> &[u8] {
        self.0.steps.get(self.1).map_or(&[], |s| &s.frame)
    }
}

impl AsRef<[u8]> for SharedBody {
    fn as_ref(&self) -> &[u8] {
        &self.0.body
    }
}

impl Response {
    /// The body as an owner of the shared answer; `None` when there is no body.
    pub fn shared_body(&self) -> Option<SharedBody> {
        self.body.as_ref().map(|a| SharedBody(Arc::clone(a)))
    }
}

impl Hit<'_> {
    /// The response to a request of `method`: `HEAD`, `204` and `304` have no body.
    pub fn response(&self, method: &str) -> Response {
        index::respond(&self.answer, self.tier, method)
    }
}
