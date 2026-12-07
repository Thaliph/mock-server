//! Retries of the mesh (spec §7.9 "Retries", design §7): which failures are retried, when the
//! refusal of a pod can be trusted, and where the next try goes. Pure: the random draws are
//! passed in, there is no clock.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::time::Duration;

use super::lb::Endpoints;
use super::reason::Reason;
use super::refusal;

/// What one try came to; the `result` label of `mimic_mesh_attempts_total` and, for a retry,
/// the `reason` label of `mimic_mesh_retries_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A response head came back (and it is not a trusted refusal).
    Ok,
    ConnectFailed,
    RefusedStream,
    Reset,
    Overloaded,
    QueueTimeout,
    /// The callee's sidecar answered that its app refused the connection (#518).
    AppRefused,
    /// A route timeout expired before the response head (never retried).
    Timeout,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::ConnectFailed => "connect_failed",
            Outcome::RefusedStream => "refused_stream",
            Outcome::Reset => "reset",
            Outcome::Overloaded => "overloaded",
            Outcome::QueueTimeout => "queue_timeout",
            Outcome::AppRefused => "app_refused",
            Outcome::Timeout => "timeout",
        }
    }
}

/// A trusted refusal of a pod's own sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Overloaded,
    QueueTimeout,
    /// `connect-failed` written by the inbound sidecar of the pod (`x-mimic-origin`).
    AppRefused,
}

impl Refusal {
    /// The `x-mimic-error` of the refusal: an app refusal is a `connect-failed`.
    pub const fn reason(self) -> Reason {
        match self {
            Refusal::Overloaded => Reason::Overloaded,
            Refusal::QueueTimeout => Reason::QueueTimeout,
            Refusal::AppRefused => Reason::ConnectFailed,
        }
    }
}

/// A failure of one try, as the sidecar observed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Connect refused or timed out, failed handshake or verification: nothing was written.
    Connect,
    /// `RST_STREAM(REFUSED_STREAM)`, or a `GOAWAY` below the stream.
    RefusedStream,
    /// A response that [`trusted`] accepted.
    Refusal(Refusal),
    /// The connection closed or the stream reset (another code) before any response byte.
    Reset,
    /// A response that is not a trusted refusal.
    Response,
    /// A failure after the response head.
    AfterHead,
    /// A route timeout expired before the response head: the request may have been processed.
    Timeout,
}

/// Why a failure of a retried kind is not retried (`mimic_mesh_retries_skipped_total`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// A reset of a method that is not idempotent.
    Method,
    /// Something was written and the body is not held for replay.
    Buffer,
}

impl Skip {
    pub fn label(self) -> &'static str {
        match self {
            Skip::Method => "method",
            Skip::Buffer => "buffer",
        }
    }
}

/// The verdict of [`classify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    pub outcome: Outcome,
    pub retry: bool,
    /// Set when the failure is of a retried kind and was not retried for a reason of the
    /// request (the planner adds `exhausted`).
    pub skip: Option<Skip>,
}

/// Classifies a failure (spec §7.9 table). `body_held`: every body byte read from the app is
/// still held for replay; `written`: a byte of the request went on the wire.
pub fn classify(failure: Failure, method: &str, body_held: bool, written: bool) -> Verdict {
    let outcome = match failure {
        Failure::Connect => {
            return Verdict {
                outcome: Outcome::ConnectFailed,
                retry: true,
                skip: None,
            };
        }
        Failure::Timeout => {
            return Verdict {
                outcome: Outcome::Timeout,
                retry: false,
                skip: None,
            };
        }
        Failure::Response | Failure::AfterHead => {
            return Verdict {
                outcome: Outcome::Ok,
                retry: false,
                skip: None,
            };
        }
        Failure::RefusedStream => Outcome::RefusedStream,
        Failure::Refusal(Refusal::Overloaded) => Outcome::Overloaded,
        Failure::Refusal(Refusal::QueueTimeout) => Outcome::QueueTimeout,
        Failure::Refusal(Refusal::AppRefused) => Outcome::AppRefused,
        Failure::Reset => Outcome::Reset,
    };
    let skip = if failure == Failure::Reset && written && !IDEMPOTENT.contains(&method) {
        Some(Skip::Method)
    } else if written && !body_held {
        Some(Skip::Buffer)
    } else {
        None
    };
    Verdict {
        outcome,
        retry: skip.is_none(),
        skip,
    }
}

/// The methods whose request a server may see twice (RFC 9110 §9.2.2, compared exactly).
const IDEMPOTENT: [&str; 6] = ["GET", "HEAD", "OPTIONS", "TRACE", "PUT", "DELETE"];

/// Whether an answer is a trusted refusal of the pod of this try: `503`, exactly one
/// `x-mimic-error` (`overloaded` or `queue-timeout`) and exactly one `x-mimic-endpoint` equal
/// to `pod`; `connect-failed` also needs exactly one valid `x-mimic-origin` (see
/// [`refusal::origin`]). Field names are compared without case; `pod` is `None` on the original
/// destination.
pub fn trusted(status: u16, fields: &[(&[u8], &[u8])], pod: Option<SocketAddr>) -> Option<Refusal> {
    let pod = pod?;
    let head = refusal::refusal_head(status, fields.iter().copied())?;
    // The parsed address is enough here (spec §7.9: "parses as ... and equals the pod
    // address"): a non-canonical form of the pod's own address names that pod, and a refusal
    // only turns into another try. `load::answer` also asks the printed form; keep the two apart.
    if head.endpoint != pod {
        return None;
    }
    match head.reason {
        Reason::Overloaded => Some(Refusal::Overloaded),
        Reason::QueueTimeout => Some(Refusal::QueueTimeout),
        Reason::ConnectFailed => head
            .origin
            .one()
            .and_then(refusal::origin)
            .map(|_| Refusal::AppRefused),
        _ => None,
    }
}

/// The delay before the next try: none after a connect failure, a refused stream or a reset,
/// 25 ms ± 50 % after a refusal; `unit` is a draw in `[0, 1]`.
pub fn delay(outcome: Outcome, unit: f64) -> Duration {
    match outcome {
        Outcome::Overloaded | Outcome::QueueTimeout => {
            let unit = if unit.is_nan() {
                0.5
            } else {
                unit.clamp(0.0, 1.0)
            };
            Duration::from_secs_f64(0.0125 + 0.025 * unit)
        }
        _ => Duration::ZERO,
    }
}

/// Where the next try goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Pod(SocketAddr),
    /// The original destination (the ClusterIP); it ends the tries.
    Original,
    Stop,
}

/// The tries of one request.
#[derive(Debug, Clone)]
pub struct Planner {
    retries: u32,
    tries: u32,
    tried: BTreeSet<SocketAddr>,
    only_connect: bool,
    original: bool,
}

impl Planner {
    pub fn new(retries: u32) -> Planner {
        Planner {
            retries,
            tries: 0,
            tried: BTreeSet::new(),
            only_connect: true,
            original: false,
        }
    }

    pub fn tries(&self) -> u32 {
        self.tries
    }

    /// Whether a further try is allowed: the planner is neither out of tries nor past the
    /// original destination.
    pub fn has_try(&self) -> bool {
        !self.original && self.tries <= self.retries
    }

    /// The next try over the current `endpoints`: a pod not tried yet (P2C among them), else
    /// any pod. When every failure so far was a connect failure and either no untried pod is
    /// left or this is the last try, the original destination, once, which ends the tries.
    /// With no endpoint at the first try: [`Next::Stop`] (the caller answers `no-endpoint`).
    pub fn next(
        &mut self,
        endpoints: &Endpoints,
        now: Duration,
        in_flight: impl Fn(usize) -> u32,
        draw: &mut impl FnMut(usize) -> usize,
    ) -> Next {
        self.next_unejected(endpoints, now, in_flight, draw, |_| false)
    }

    /// [`Planner::next`] with the endpoints `ejected` accepts out of the choice (spec §7.9
    /// "Outlier detection"): an ejected pod is never planned and is no untried pod, also one
    /// that this request's own tries ejected, so the original destination follows the same
    /// rule as without ejection. With every pod ejected at the first try: [`Next::Stop`]
    /// (the caller tells it from `no-endpoint` by the endpoints it holds).
    pub fn next_unejected(
        &mut self,
        endpoints: &Endpoints,
        now: Duration,
        in_flight: impl Fn(usize) -> u32,
        draw: &mut impl FnMut(usize) -> usize,
        ejected: impl Fn(SocketAddr) -> bool,
    ) -> Next {
        self.next_unejected_with(
            endpoints,
            |e, d| e.pick_unejected(now, &in_flight, d, &ejected),
            |_, a| !ejected(a),
            now,
            &in_flight,
            draw,
        )
    }

    /// Like [`Planner::next_unejected`], reading ejection from a parallel bitset (#551).
    pub fn next_unejected_bits(
        &mut self,
        endpoints: &Endpoints,
        now: Duration,
        in_flight: impl Fn(usize) -> u32,
        draw: &mut impl FnMut(usize) -> usize,
        ejected_bits: &[u64],
    ) -> Next {
        self.next_unejected_with(
            endpoints,
            |e, d| e.pick_unejected_bits(now, &in_flight, d, ejected_bits),
            |i, _| !super::lb::bit_set(ejected_bits, i),
            now,
            &in_flight,
            draw,
        )
    }

    fn next_unejected_with<D: FnMut(usize) -> usize + ?Sized>(
        &mut self,
        endpoints: &Endpoints,
        pick_all: impl FnOnce(&Endpoints, &mut D) -> Option<usize>,
        is_live: impl Fn(usize, SocketAddr) -> bool,
        now: Duration,
        in_flight: &impl Fn(usize) -> u32,
        draw: &mut D,
    ) -> Next {
        if self.original || self.tries > self.retries {
            return Next::Stop;
        }
        // First try: nothing tried yet, so the O(1) pick over the whole set (MSH-46).
        let untried = if self.tried.is_empty() {
            endpoints.len()
        } else {
            endpoints.count_where_indexed(|i, a| !self.tried.contains(&a) && is_live(i, a))
        };
        let last = self.tries == self.retries;
        if self.tries > 0 && self.only_connect && (untried == 0 || last) {
            self.original = true;
            self.tries += 1;
            return Next::Original;
        }
        let picked = if self.tried.is_empty() {
            pick_all(endpoints, draw)
        } else if untried > 0 {
            endpoints.pick_where_indexed(now, in_flight, draw, |i, a| {
                !self.tried.contains(&a) && is_live(i, a)
            })
        } else {
            pick_all(endpoints, draw)
        };
        match picked.and_then(|i| endpoints.addr(i)) {
            Some(pod) => {
                self.tried.insert(pod);
                self.tries += 1;
                Next::Pod(pod)
            }
            None => Next::Stop,
        }
    }

    /// The outcome of the try [`Planner::next`] returned.
    pub fn failed(&mut self, outcome: Outcome) {
        self.only_connect &= outcome == Outcome::ConnectFailed;
    }
}

/// The slots of a [`Budget`]'s ring.
pub const BUDGET_SLOTS: usize = 10;

/// The retry budget of one Service (spec §7.9 "Retry budget"): the requests and the retries
/// granted over the last `window`, in [`BUDGET_SLOTS`] slots of `window / 10`. An event counts
/// until the end of the tenth slot after its own. The clock is passed in; a clock that goes
/// back counts in the latest slot and frees nothing.
#[derive(Debug, Clone)]
pub struct Budget {
    percent: u64,
    min_per_second: u64,
    window_secs: u64,
    slot_ms: u128,
    /// Index (time / slot) of the latest slot seen.
    latest: u64,
    requests: [u32; BUDGET_SLOTS],
    retries: [u32; BUDGET_SLOTS],
}

impl Budget {
    pub fn new(percent: u32, min_per_second: u32, window: Duration) -> Budget {
        Budget {
            percent: u64::from(percent),
            min_per_second: u64::from(min_per_second),
            window_secs: window.as_secs(),
            slot_ms: (window.as_millis() / BUDGET_SLOTS as u128).max(1),
            latest: 0,
            requests: [0; BUDGET_SLOTS],
            retries: [0; BUDGET_SLOTS],
        }
    }

    /// Applies a new `percent` and `minPerSecond` to the counts held (the window stays).
    pub fn set_rates(&mut self, percent: u32, min_per_second: u32) {
        self.percent = u64::from(percent);
        self.min_per_second = u64::from(min_per_second);
    }

    /// A request (the first try of one, or a mesh-balanced L4 connection).
    pub fn deposit(&mut self, now: Duration) {
        self.deposit_many(now, 1);
    }

    fn deposit_many(&mut self, now: Duration, n: u32) {
        let slot = self.advance(now);
        self.requests[slot] = self.requests[slot].saturating_add(n);
    }

    #[cfg(test)]
    pub(super) fn deposit_many_for_test(&mut self, now: Duration, n: u32) {
        self.deposit_many(now, n);
    }

    /// Asks for a retry: granted when `100 × (retries + 1) ≤ percent × requests + 100 ×
    /// minPerSecond × window seconds` over the window (integers); a grant counts at once, a
    /// refusal counts nothing.
    pub fn withdraw(&mut self, now: Duration) -> bool {
        let slot = self.advance(now);
        let (requests, retries) = self.sums();
        let allowed = self.percent * requests + 100 * self.min_per_second * self.window_secs;
        if 100 * (retries + 1) <= allowed {
            self.retries[slot] = self.retries[slot].saturating_add(1);
            true
        } else {
            false
        }
    }

    /// The requests and retries held at `now`.
    pub fn counts(&mut self, now: Duration) -> (u64, u64) {
        self.advance(now);
        self.sums()
    }

    fn sums(&self) -> (u64, u64) {
        let sum = |a: &[u32; BUDGET_SLOTS]| a.iter().map(|n| u64::from(*n)).sum();
        (sum(&self.requests), sum(&self.retries))
    }

    /// Moves the ring to `now` (clearing the slots it leaves, all of them in one step after
    /// a silence of a window or more) and returns the index of the slot to count in.
    fn advance(&mut self, now: Duration) -> usize {
        let index = u64::try_from(now.as_millis() / self.slot_ms).unwrap_or(u64::MAX);
        if index > self.latest {
            let gap = index - self.latest;
            if gap >= BUDGET_SLOTS as u64 {
                self.requests = [0; BUDGET_SLOTS];
                self.retries = [0; BUDGET_SLOTS];
            } else {
                for step in 1..=gap {
                    let slot = ((self.latest + step) % BUDGET_SLOTS as u64) as usize;
                    self.requests[slot] = 0;
                    self.retries[slot] = 0;
                }
            }
            self.latest = index;
        }
        (self.latest % BUDGET_SLOTS as u64) as usize
    }
}

/// What to do with a failed try (spec §7.9 "Tries", "Retry budget").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Not a failure of a retried kind: the result stands.
    Done,
    /// Of a retried kind, not retried for a reason of the request.
    Skipped(Skip),
    /// Of a retried kind, no try left.
    Exhausted,
    /// Of a retried kind, a try left, the budget refused: the tries end, the failure stands.
    Budget,
    /// The next try may go.
    Retry,
}

/// Decides after a failed try; the budget is asked (and a grant counted) only for a failure
/// that `verdict` retries and for which `planner` has a try left.
pub fn decide(verdict: Verdict, planner: &Planner, budget: &mut Budget, now: Duration) -> Decision {
    if !verdict.retry {
        return verdict.skip.map_or(Decision::Done, Decision::Skipped);
    }
    if !planner.has_try() {
        Decision::Exhausted
    } else if budget.withdraw(now) {
        Decision::Retry
    } else {
        Decision::Budget
    }
}
