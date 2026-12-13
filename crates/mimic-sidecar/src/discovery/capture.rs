//! The capture tap of the HTTP/1 relay (spec §6): heads and body prefixes of an exchange are
//! copied into a [`Capture`] within a global byte budget, then handed to the recorder thread
//! through a bounded queue. Nothing here waits: what does not fit is dropped and counted.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;

use mimic_core::discovery::report::Direction;
use mimic_core::grpc::record::Mark;
use mimic_core::proxy::http1::Captured;

use super::metrics::DiscoveryMetrics;

/// Bytes captured in flight and queued, against `MIMIC_DISCOVERY_CAPTURE_BUDGET`.
pub(super) struct Budget {
    used: AtomicUsize,
    limit: usize,
}

impl Budget {
    pub(super) fn new(limit: usize) -> Budget {
        Budget {
            used: AtomicUsize::new(0),
            limit,
        }
    }

    /// Nothing is captured or queued: the recorder has seen every exchange handed to it.
    pub(super) fn idle(&self) -> bool {
        self.used.load(Ordering::Acquire) == 0
    }

    fn try_add(&self, n: usize) -> bool {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(n).filter(|total| *total <= self.limit)
            })
            .is_ok()
    }

    fn sub(&self, n: usize) {
        self.used.fetch_sub(n, Ordering::AcqRel);
    }
}

/// The capture budget (`MIMIC_DISCOVERY_CAPTURE_BUDGET`), shared with the mock, which keeps
/// the request body it matches in it until matching ends (spec §8 "Bounds").
#[derive(Clone)]
pub struct CaptureBudget(Arc<Budget>);

impl CaptureBudget {
    pub fn new(limit: usize) -> CaptureBudget {
        CaptureBudget(Arc::new(Budget::new(limit)))
    }

    /// Bytes held now.
    pub fn used(&self) -> usize {
        self.0.used.load(Ordering::Acquire)
    }

    /// The budget, `MIMIC_DISCOVERY_CAPTURE_BUDGET`.
    pub fn limit(&self) -> usize {
        self.0.limit
    }

    pub(crate) fn reservation(&self) -> Reservation {
        Reservation {
            budget: self.0.clone(),
            held: 0,
        }
    }
}

/// Bytes taken from the budget, given back when dropped (the record was processed, dropped
/// or abandoned).
pub(crate) struct Reservation {
    budget: Arc<Budget>,
    held: usize,
}

impl Reservation {
    pub(crate) fn grow(&mut self, n: usize) -> bool {
        let ok = self.budget.try_add(n);
        if ok {
            self.held += n;
        }
        ok
    }

    pub(crate) fn shrink(&mut self, n: usize) {
        self.budget.sub(n);
        self.held -= n;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.sub(self.held);
    }
}

/// What the tap kept of one body.
#[derive(Debug)]
pub(super) enum Part {
    /// The body did not complete (the exchange was cut): not counted.
    Absent,
    /// No body bytes.
    Empty,
    /// The whole body, at most 256 KiB.
    Data(Vec<u8>),
    /// More than 256 KiB.
    TooLarge,
    /// The capture budget was full.
    Budget,
}

fn part(total: Option<u64>, skipped: bool, body: Vec<u8>) -> Part {
    match total {
        None => Part::Absent,
        Some(0) => Part::Empty,
        Some(_) if skipped => Part::Budget,
        Some(n) if n > body.len() as u64 => Part::TooLarge,
        Some(_) => Part::Data(body),
    }
}

/// One exchange, ready for the recorder.
pub(super) struct Record {
    pub(super) direction: Direction,
    pub(super) port: u16,
    /// The original destination and whether the exchange was decrypted: where an outbound
    /// exchange went (spec §6.1).
    pub(super) dst: SocketAddr,
    pub(super) h2: bool,
    pub(super) tls: bool,
    pub(super) sni: Option<String>,
    /// The normalised authority (spec §4.1), when the request named one.
    pub(super) authority: Option<String>,
    pub(super) status: u16,
    pub(super) head_ms: u64,
    pub(super) request_head: Vec<u8>,
    pub(super) response_head: Vec<u8>,
    pub(super) request: Part,
    pub(super) response: Part,
    /// The response trailers as header lines (gRPC, spec §6.4).
    pub(super) response_trailers: Vec<u8>,
    /// When the bytes of a gRPC response arrived (spec §6.4).
    pub(super) response_marks: Vec<Mark>,
    _reservation: Reservation,
}

/// An outbound connection that carries no plaintext HTTP (spec §6.1, "Unrecordable traffic").
pub(super) struct Tunnel {
    pub(super) kind: &'static str,
    pub(super) dst: SocketAddr,
    pub(super) tls: bool,
    pub(super) sni: Option<String>,
    /// The normalised target authority of a `CONNECT`.
    pub(super) target: Option<String>,
}

/// What goes through the queue.
pub(super) enum Item {
    Exchange(Record),
    Tunnel(Tunnel),
}

/// What the relay knows of an exchange that the capture does not.
pub(crate) struct Meta {
    /// The exchange was sent by the app, not served by it.
    pub(crate) outbound: bool,
    pub(crate) dst: SocketAddr,
    pub(crate) h2: bool,
    pub(crate) tls: bool,
    pub(crate) sni: Option<String>,
    pub(crate) port: u16,
    pub(crate) authority: Option<String>,
    pub(crate) status: u16,
    pub(crate) head_ms: u64,
    /// The exchange became a tunnel (`101`): no bodies.
    pub(crate) tunnel: bool,
}

/// The bytes of one exchange being relayed.
pub(crate) struct Capture {
    reservation: Reservation,
    request_head: Vec<u8>,
    response_head: Vec<u8>,
    request_body: Vec<u8>,
    response_body: Vec<u8>,
    request_skipped: bool,
    response_skipped: bool,
    /// A head did not fit in the budget: the exchange is dropped.
    head_lost: bool,
    request_total: Option<u64>,
    response_total: Option<u64>,
    response_trailers: Vec<u8>,
    response_marks: Vec<Mark>,
}

/// Most bytes of response trailers kept (spec §6.4).
const MAX_TRAILERS: usize = 16 * 1024;
/// Most arrival marks kept for one streamed response (spec §6.4).
const MAX_MARKS: usize = 256;

impl Capture {
    /// `end` bytes of the response body have arrived `ms` milliseconds after its head. Marks
    /// of one millisecond are one; past the limit, or the budget, the last mark grows to cover
    /// what arrives, so the pace of the rest is lost and never its order.
    pub(crate) fn mark(&mut self, end: usize, ms: u64) {
        let full = self.response_marks.len() >= MAX_MARKS
            || self.response_marks.last().is_some_and(|m| m.ms == ms);
        if let Some(last) = self.response_marks.last_mut().filter(|_| full) {
            last.end = end;
        } else if self.reservation.grow(std::mem::size_of::<Mark>()) {
            self.response_marks.push(Mark { end, ms });
        }
    }

    /// The response trailers as `name: value` lines; dropped when over the limit or the budget.
    pub(crate) fn trailers(&mut self, lines: Vec<u8>) {
        if lines.len() <= MAX_TRAILERS && self.reservation.grow(lines.len()) {
            self.response_trailers = lines;
        }
    }

    pub(crate) fn push(&mut self, captured: Captured) {
        match captured {
            Captured::RequestHead(bytes) => {
                if self.reservation.grow(bytes.len()) {
                    self.request_head = bytes;
                } else {
                    self.head_lost = true;
                }
            }
            Captured::ResponseHead(bytes) => {
                if self.reservation.grow(bytes.len()) {
                    self.response_head = bytes;
                } else {
                    self.head_lost = true;
                }
            }
            Captured::RequestBody(bytes) => {
                body(
                    &mut self.reservation,
                    &mut self.request_body,
                    &mut self.request_skipped,
                    &bytes,
                );
            }
            Captured::ResponseBody(bytes) => {
                body(
                    &mut self.reservation,
                    &mut self.response_body,
                    &mut self.response_skipped,
                    &bytes,
                );
            }
        }
    }

    pub(crate) fn request_end(&mut self, total: u64) {
        self.request_total = Some(total);
    }

    pub(crate) fn response_end(&mut self, total: u64) {
        self.response_total = Some(total);
    }
}

/// Appends `bytes` to `body` while the budget allows; the first refusal frees the body.
fn body(reservation: &mut Reservation, body: &mut Vec<u8>, skipped: &mut bool, bytes: &[u8]) {
    if *skipped {
        return;
    }
    if reservation.grow(bytes.len()) {
        body.extend_from_slice(bytes);
    } else {
        *skipped = true;
        reservation.shrink(body.len());
        *body = Vec::new();
    }
}

/// The relay's side of discovery: cheap to clone, never blocks.
#[derive(Clone)]
pub struct Tap {
    queue: SyncSender<Item>,
    budget: Arc<Budget>,
    metrics: DiscoveryMetrics,
    /// False in mode `none` (spec §3): the relay captures and records nothing. Absent: always on.
    recording: Option<Arc<AtomicBool>>,
}

impl Tap {
    pub(super) fn new(
        queue: SyncSender<Item>,
        budget: Arc<Budget>,
        metrics: DiscoveryMetrics,
    ) -> Tap {
        Tap {
            queue,
            budget,
            metrics,
            recording: None,
        }
    }

    /// The same tap, on while `recording` is true (the mode of the sidecar is not `none`).
    pub fn gated(mut self, recording: Arc<AtomicBool>) -> Tap {
        self.recording = Some(recording);
        self
    }

    /// False in mode `none`: the relay starts no capture, and `submit` and `tunnel` do nothing.
    pub(crate) fn active(&self) -> bool {
        self.recording
            .as_ref()
            .is_none_or(|recording| recording.load(Ordering::Acquire))
    }

    /// Counts an inbound load test request: forwarded, and not recorded (spec §7.8).
    pub(crate) fn load_exchange(&self) {
        self.metrics.exchange("inbound", "load");
    }

    /// Counts an answer the sidecar generated itself (a mesh `no-endpoint`, `connect-failed`…):
    /// never recorded (spec §4.1 "Mesh-routed HTTP").
    pub(crate) fn synthetic_exchange(&self, outbound: bool) {
        self.metrics
            .exchange(if outbound { "outbound" } else { "inbound" }, "synthetic");
    }

    /// The budget the captures are taken from.
    pub fn budget(&self) -> CaptureBudget {
        CaptureBudget(self.budget.clone())
    }

    /// Starts the capture of an exchange.
    pub(crate) fn capture(&self) -> Capture {
        Capture {
            reservation: Reservation {
                budget: self.budget.clone(),
                held: 0,
            },
            request_head: Vec::new(),
            response_head: Vec::new(),
            request_body: Vec::new(),
            response_body: Vec::new(),
            request_skipped: false,
            response_skipped: false,
            head_lost: false,
            request_total: None,
            response_total: None,
            response_trailers: Vec::new(),
            response_marks: Vec::new(),
        }
    }

    /// Queues the exchange for the recorder; a full queue or a lost head drops it, counted.
    pub(crate) fn submit(&self, capture: Capture, meta: Meta) {
        // Switched to `none` while the exchange was under way: it is not recorded.
        if !self.active() {
            return;
        }
        let (direction, label) = if meta.outbound {
            (Direction::Outbound, "outbound")
        } else {
            (Direction::Inbound, "inbound")
        };
        if capture.head_lost {
            self.metrics.exchange(label, "dropped");
            return;
        }
        let bodies = !meta.tunnel;
        let record = Record {
            direction,
            port: meta.port,
            dst: meta.dst,
            h2: meta.h2,
            tls: meta.tls,
            sni: meta.sni,
            authority: meta.authority,
            status: meta.status,
            head_ms: meta.head_ms,
            request_head: capture.request_head,
            response_head: capture.response_head,
            request: if bodies {
                part(
                    capture.request_total,
                    capture.request_skipped,
                    capture.request_body,
                )
            } else {
                Part::Absent
            },
            response: if bodies {
                part(
                    capture.response_total,
                    capture.response_skipped,
                    capture.response_body,
                )
            } else {
                Part::Absent
            },
            response_trailers: capture.response_trailers,
            response_marks: capture.response_marks,
            _reservation: capture.reservation,
        };
        if self.queue.try_send(Item::Exchange(record)).is_err() {
            self.metrics.exchange(label, "dropped");
        }
    }

    /// Queues an outbound connection of `kind` (one of `TUNNEL_KINDS`) for the recorder; a full
    /// queue drops it, counted.
    pub(crate) fn tunnel(
        &self,
        kind: &'static str,
        dst: SocketAddr,
        tls: bool,
        sni: Option<String>,
        target: Option<String>,
    ) {
        if !self.active() {
            return;
        }
        let tunnel = Tunnel {
            kind,
            dst,
            tls,
            sni,
            target,
        };
        if self.queue.try_send(Item::Tunnel(tunnel)).is_err() {
            self.metrics.tunnel(kind, "dropped");
        }
    }
}
