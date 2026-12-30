//! The HTTP/1 byte relay (spec §4.1): every byte read from one side is written to the other
//! unchanged and in order, as soon as it is read. The [`Codec`] only finds message boundaries;
//! it paces the client direction (at most `READ_AHEAD` requests ahead of their responses, no
//! client bytes behind an upgrade request until its response) and reports [`Event`]s. After
//! `Tunnel` or `Unframed` the codec is silent and the two pumps are a plain opaque relay.
//! A FIN reaches the other side as a FIN once every byte read before it was written; a reset
//! (or any socket failure) reaches it as a reset, also after a FIN. Each side is a plain TCP
//! or a TLS [`Stream`]: over TLS the bytes are the decrypted ones and a FIN is `close_notify`
//! then FIN. On `stop` (shutdown) the
//! connection is closed, nothing added, as soon as the codec is between two messages: a FIN on
//! both sides, after what the peers still sent was read and dropped (no reset).

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::pin::pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mimic_core::load::answer::{OK as LOAD_OK, REFUSED as LOAD_REFUSED};
use mimic_core::mesh::admission::Refusal as AdmissionRefusal;
use mimic_core::mesh::strip::strip;
use mimic_core::proxy::http1::{
    Codec, Event, HEAD_LIMIT, HeadState, HeldRequest, HeldScan, READ_AHEAD, RequestBody,
    Side as FrameSide, Version,
};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::histogram::Histogram;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;

use crate::access::Outcome;
use crate::exchange::{RefusalLog, RefusedRequest};
use crate::listener::DETECT_STALL;
use crate::load::{MARKER_HEADER, Passed, REQUEST_HEADER, Refusal, Watch};
use crate::mesh::{Admitter, MeshState, Slot};
use crate::mock::Mock;
use crate::opaque::{Side, abort, failed};
use crate::refuse;
use crate::transport::Stream;

const CHUNK: usize = 16 * 1024;
/// Body bytes a refused request may declare and still keep its connection (spec §4.1).
const KEEP_BODY: u64 = 65_536;
/// How long the body of a refused request on a kept connection may take, from its answer.
const KEEP_DRAIN: Duration = Duration::from_secs(1);
/// Values of [`Relay::closed_first`].
const NONE: u8 = 0;
const CLIENT: u8 = 1;
const SERVER: u8 = 2;

/// How a relay ended.
pub struct Relayed {
    pub outcome: Outcome,
    /// The socket failure that ended the relay, if any.
    pub error: Option<io::Error>,
    /// Bytes read from the client, including `first`.
    pub to_upstream: u64,
    /// Bytes read from the destination.
    pub to_client: u64,
    /// Requests read and never answered by a final response.
    pub unanswered: usize,
    /// Payload bytes of the request body left incomplete, and of the response body.
    pub partial_body: (u64, u64),
    /// The mode switched to `mock` between two requests: the client bytes read and not
    /// forwarded, and when the first of them arrived. The destination connection is closed;
    /// the client side is left as it is, for the mock to continue.
    pub handover: Option<(Vec<u8>, Instant)>,
    /// A request was refused before any byte of it was forwarded, once the earlier answers were
    /// written; the caller writes [`Refused::answer`] and closes (`refuse::close_with`).
    pub refused: Option<Refused>,
}

/// Why the relay ended before a request head it read (nothing of it was forwarded).
pub enum Refused {
    /// The load marker refused it (spec §7.8): answered `599`.
    Load(Refusal),
    /// The admission refused it (spec §4.1 "Admission contract"): its answer, with
    /// `connection: close`.
    Admission(String),
}

impl Refused {
    /// The answer this side writes before it closes the connection.
    pub fn answer(&self) -> String {
        match self {
            Refused::Load(refusal) => format!(
                "HTTP/1.1 599 Refused\r\n{MARKER_HEADER}: {LOAD_REFUSED}{}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                refusal.as_str()
            ),
            Refused::Admission(answer) => answer.clone(),
        }
    }
}

/// What the inbound relay of a meshed sidecar has (spec §4.1): the mesh state, whose view says
/// whether the app's `x-mimic-*` fields are removed and which names the pod in a refusal; the
/// pod's admission; and the observation of the refusals.
#[derive(Clone)]
pub struct Inbound {
    mesh: MeshState,
    admit: Admitter,
    log: RefusalLog,
}

impl Inbound {
    pub(crate) fn new(mesh: MeshState, log: RefusalLog) -> Inbound {
        Inbound {
            admit: mesh.admitter().clone(),
            mesh,
            log,
        }
    }
}

type Failure = (Side, io::Error);

struct State<F> {
    codec: Codec,
    on_event: F,
    overhead: Option<Overhead>,
    /// Events of bytes that were fed to the codec and are not yet written to their side: they
    /// are observed once the write is done (`with_deferred`, `flush`), in order, before any
    /// later event.
    deferred: Vec<Event>,
    /// The time the codec took on the bytes behind `deferred`.
    carried: Duration,
}

/// `mimic_proxy_overhead_seconds` of the connection: the time the sidecar spent on the request
/// head of each exchange (the codec and the observation of its events), kept until the
/// response head comes, and then observed with the time spent on that one. Waits (for the
/// upstream, for the pacing of the pipeline) and socket writes are not in it.
struct Overhead {
    histogram: Histogram,
    requests: VecDeque<Duration>,
}

impl Overhead {
    fn exchanges(&mut self, spent: Duration, requests: usize, responses: usize) {
        for _ in 0..requests {
            self.requests.push_back(spent);
        }
        for _ in 0..responses {
            let request = self.requests.pop_front().unwrap_or_default();
            self.histogram.observe((request + spent).as_secs_f64());
        }
    }
}

struct Relay<F> {
    state: Mutex<State<F>>,
    /// A response completed, or the codec went silent: the client pump may use more bytes.
    /// `notify_one` stores a permit when the pump is not waiting yet, so a response that
    /// completes between the pump's refusal (`used == 0`) and its `notified().await` is not
    /// lost; the pump then retries once and, if still gated, waits again.
    unblocked: Notify,
    /// The shutdown started: close at the next idle point.
    stopping: AtomicBool,
    /// The connection is idle while stopping: the relay can end.
    closing: Notify,
    /// The client pump has written the bytes it was given (`first`): until then the codec has
    /// not seen them and looks idle.
    primed: AtomicBool,
    /// The destination sent its FIN: a gated client pump has nowhere to forward to.
    server_closed: AtomicBool,
    /// Which side sent its FIN first: `NONE`, `CLIENT` or `SERVER`.
    closed_first: AtomicU8,
    to_upstream: AtomicU64,
    to_client: AtomicU64,
    /// Outbound discovery connections: the mock that takes the connection when the mode
    /// switches to `mock` (spec §8 "Switching").
    mock: Option<Mock>,
    /// The client pump stopped before the first byte of a request read after the switch.
    handover: Mutex<Option<(Vec<u8>, Instant)>>,
    handed: Notify,
    /// The connection became a tunnel (or unframed) after the switch: mock does not keep it.
    mock_close: Notify,
    /// Inbound connections with load testing on: every request head is read whole before any
    /// byte of it is forwarded, and the marker is judged and removed there (spec §4.1).
    watch: Option<Watch>,
    /// Per request read, whether it carried an admitted marker: its final response is marked.
    answers: Mutex<VecDeque<bool>>,
    /// A request was refused.
    refused: Mutex<Option<Refused>>,
    /// Inbound connections of a meshed sidecar: every final response head is held whole and
    /// loses its `x-mimic-*` fields, unless the view says `"mesh": false`; the pod's admission
    /// applies (spec §4.1 "Admission contract").
    inbound: Option<Inbound>,
    /// How long a held head may stay silent.
    stall: Duration,
    /// One entry per request started on this connection, in codec order: its slot, or `None`.
    /// Popped once its final response was written to its last byte (or its tunnel began).
    slots: Mutex<VecDeque<Option<Slot>>>,
    /// The slots of admitted heads that could not be judged: kept until the relay ends.
    pinned: Mutex<Vec<Slot>>,
    /// The answer to a refused request on a kept connection: written by the server pump before
    /// any later byte of the app, then cleared.
    answer: Mutex<Option<Vec<u8>>>,
    /// `answer` was set (a permit is stored).
    inject: Notify,
    /// Inbound connections: counts the request heads written to the app (spec §9).
    delivered: Option<Counter>,
}

/// What the bytes held of a request head say.
#[derive(Debug, PartialEq, Eq)]
enum HeldHead {
    /// Not whole, under 64 KiB, every line valid so far.
    Open,
    /// Whole: its end (leading blank lines included), and whether it carries `mimic-load-run`.
    Whole { end: usize, marked: bool },
    /// A line the codec rejects, or 64 KiB without its end.
    Unjudged,
}

/// What the bytes held say of the request head at their start, read by the codec's own scanner
/// (`scan`, which reads only the bytes added since its last read, spec ADM-35). A head with a
/// byte the codec rejects cannot be judged, nor one of 64 KiB without its end (the codec skips
/// blank lines before a head without bound), nor a whole head with a folded line, which is left
/// as it is (`edited`, spec §4.1).
fn held_head(scan: &mut HeldScan, held: &[u8]) -> HeldHead {
    match scan.feed(held) {
        HeadState::Whole(end) if !folded(&held[..end]) => HeldHead::Whole {
            end,
            marked: !values(&held[..end], REQUEST_HEADER).is_empty(),
        },
        HeadState::Open if held.len() < HEAD_LIMIT => HeldHead::Open,
        _ => HeldHead::Unjudged,
    }
}

/// Whether a line of `head` after its first one is an `obs-fold` continuation.
fn folded(head: &[u8]) -> bool {
    head.split(|&b| b == b'\n')
        .skip(1)
        .any(|line| matches!(line.first(), Some(b' ' | b'\t')))
}

/// Body bytes to drop when the connection is kept after a refusal; `None`: `connection: close`.
fn kept(request: &HeldRequest) -> Option<u64> {
    let framing = request.framing.as_ref()?;
    let head = request.head.as_ref()?;
    if head.version != Version::Http11 || framing.close || framing.expect {
        return None;
    }
    match framing.body {
        RequestBody::None => Some(0),
        RequestBody::Length(n) if n <= KEEP_BODY => Some(n),
        RequestBody::Length(_) | RequestBody::Chunked => None,
    }
}

/// The final responses to requests that `events` complete: a `Response` that answers a request
/// starts one, its `ResponseEnd` or `Tunnel` completes it. Unsolicited responses and interim
/// ones count nothing.
fn completed(answering: &mut bool, events: &[Event]) -> usize {
    let mut n = 0;
    for event in events {
        match event {
            Event::Response(head) if head.request.is_some() => *answering = true,
            Event::ResponseEnd { .. } | Event::Tunnel if *answering => {
                *answering = false;
                n += 1;
            }
            _ => {}
        }
    }
    n
}

/// The value of every line of `head` named `name`, outer whitespace removed.
fn values<'a>(head: &'a [u8], name: &str) -> Vec<&'a [u8]> {
    head.split(|&b| b == b'\n')
        .skip(1)
        .filter_map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let colon = line.iter().position(|&b| b == b':')?;
            line[..colon]
                .eq_ignore_ascii_case(name.as_bytes())
                .then(|| line[colon + 1..].trim_ascii())
        })
        .collect()
}

/// `head` without its lines named `name` (and the folded lines that follow them), and with
/// `add` (a complete line) before the blank line that ends it. `None` for a head with a folded
/// line: it is left as it is.
fn edited(head: &[u8], name: &str, add: Option<&[u8]>) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(head.len() + add.map_or(0, <[u8]>::len));
    let lines: Vec<&[u8]> = head.split_inclusive(|&b| b == b'\n').collect();
    let (last, lines) = lines.split_last()?;
    for (index, line) in lines.iter().enumerate() {
        if index > 0 && matches!(line.first(), Some(b' ' | b'\t')) {
            return None;
        }
        let colon = line.iter().position(|&b| b == b':');
        let named = index > 0
            && colon.is_some_and(|colon| line[..colon].eq_ignore_ascii_case(name.as_bytes()));
        if !named {
            out.extend_from_slice(line);
        }
    }
    if let Some(add) = add {
        out.extend_from_slice(add);
    }
    out.extend_from_slice(last);
    Some(out)
}

/// What the bytes held say of the response head at their start.
#[derive(Debug, PartialEq, Eq)]
enum Head {
    /// The head is not complete.
    Open,
    /// The status line is not one the codec frames: the codec stops following the connection.
    Bad,
    /// The head is complete (its end, blank lines before it included) and has this status.
    Done(usize, u16),
}

/// Bytes of blank lines (`CRLF` or `LF`) at the start of `held`: the codec skips them and
/// counts them in no head.
fn leading_blanks(held: &[u8]) -> usize {
    let mut at = 0;
    loop {
        match &held[at..] {
            [b'\n', ..] => at += 1,
            [b'\r', b'\n', ..] => at += 2,
            _ => return at,
        }
    }
}

/// The response head at the start of the bytes held, read as the codec reads it: blank lines
/// before the status line are skipped, a reason phrase is any bytes. Each [`ResponseScan::feed`]
/// reads only the bytes added since the one before (spec ADM-35). One scan reads one head.
#[derive(Debug, Default)]
struct ResponseScan {
    /// Start of the line not read whole yet.
    line: usize,
    /// Bytes searched for a line end.
    searched: usize,
    status: Option<u16>,
    /// Bytes of the blank lines before the status line.
    blanks: usize,
    /// Bytes read, for the work bound of ADM-35.
    read: usize,
}

impl ResponseScan {
    /// Reads the bytes of `held` after those of the earlier calls, which must be its start.
    fn feed(&mut self, held: &[u8]) -> Head {
        while let Some(n) = held
            .get(self.searched..)
            .and_then(|rest| rest.iter().position(|&b| b == b'\n'))
        {
            let end = self.searched + n;
            self.read += n + 1;
            let line = &held[self.line..end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            self.searched = end + 1;
            self.line = end + 1;
            if line.is_empty() {
                match self.status {
                    None => {
                        self.blanks = self.line;
                        continue;
                    }
                    Some(status) => return Head::Done(self.line, status),
                }
            }
            if self.status.is_none() {
                self.read += line.len();
                let code = line
                    .split(|&b| b == b' ')
                    .nth(1)
                    .and_then(|code| std::str::from_utf8(code).ok())
                    .and_then(|code| code.parse().ok());
                match code {
                    Some(code) => self.status = Some(code),
                    None => return Head::Bad,
                }
            }
        }
        self.read += held.len().saturating_sub(self.searched);
        self.searched = held.len();
        Head::Open
    }

    /// Bytes of the blank lines before the head, while it is open: the codec skips them and
    /// counts them in no head.
    fn blanks(&self) -> usize {
        self.blanks
    }
}

impl<F: FnMut(Event)> Relay<F> {
    fn with<T>(&self, f: impl FnOnce(&mut Codec) -> (T, Vec<Event>)) -> T {
        self.run(f, false)
    }

    /// Like [`Relay::with`], but the events are only kept: the caller writes the bytes first
    /// and then calls [`Relay::flush`], so that the observation of an exchange (access line,
    /// metrics, discovery) never delays the bytes it describes (spec §4.1, PRX-33).
    fn with_deferred<T>(&self, f: impl FnOnce(&mut Codec) -> (T, Vec<Event>)) -> T {
        self.run(f, true)
    }

    /// Observes the deferred events.
    fn flush(&self) {
        self.run(|_| ((), Vec::new()), false);
    }

    fn run<T>(&self, f: impl FnOnce(&mut Codec) -> (T, Vec<Event>), defer: bool) -> T {
        let began = Instant::now();
        // A poisoned lock means the sink panicked: the relay task is gone anyway.
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = &mut *guard;
        let (out, events) = f(&mut state.codec);
        state.deferred.extend(events);
        if defer {
            state.carried += began.elapsed();
            return out;
        }
        let (mut requests, mut responses) = (0, 0);
        for event in state.deferred.drain(..) {
            match event {
                Event::Request(_) => requests += 1,
                Event::Response(_) => responses += 1,
                _ => {}
            }
            (state.on_event)(event);
        }
        let carried = std::mem::take(&mut state.carried);
        if requests + responses > 0
            && let Some(overhead) = state.overhead.as_mut()
        {
            overhead.exchanges(carried + began.elapsed(), requests, responses);
        }
        let opaque = state.codec.is_opaque();
        drop(guard);
        if opaque {
            self.close_if_mock();
        }
        out
    }

    /// An opaque connection (a tunnel, or unframed) is closed once the mode is `mock`.
    fn close_if_mock(&self) {
        if self.mock.as_ref().is_some_and(Mock::active) {
            self.mock_close.notify_one();
        }
    }

    /// Whether the mode is `mock` and the next client byte starts a request.
    fn switching(&self) -> bool {
        self.mock.as_ref().is_some_and(Mock::active)
            && self.with(|codec| (codec.between_requests(), Vec::new()))
    }

    /// While stopping, ends the relay once nothing is pending and nothing is half-read.
    fn close_if_idle(&self) {
        if self.stopping.load(Ordering::Relaxed)
            && self.primed.load(Ordering::Acquire)
            && lock(&self.answer).is_none()
            && self.with(|codec| (codec.idle(), Vec::new()))
        {
            self.closing.notify_one();
        }
    }

    fn first_to_close(&self, side: u8) {
        let _ =
            self.closed_first
                .compare_exchange(NONE, side, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Client to destination.
    async fn client_pump(
        &self,
        client: &mut (impl AsyncRead + Unpin),
        upstream: &mut (impl AsyncWrite + Unpin),
        first: Vec<u8>,
    ) -> Result<(), Failure> {
        let mut buf = vec![0u8; CHUNK];
        let mut held = first;
        let mut read_at = Instant::now();
        // The client ended in the middle of a head: what was held goes on its way.
        let mut ended = false;
        // The request start at the front of `held` was judged; a head whose bytes went on is
        // done with.
        let mut judged = false;
        self.to_upstream
            .fetch_add(held.len() as u64, Ordering::Relaxed);
        loop {
            if held.is_empty() {
                // Everything handed over has been through the codec: it may now be idle.
                self.primed.store(true, Ordering::Release);
                self.close_if_idle();
                let n = client.read(&mut buf).await.map_err(|e| (Side::Client, e))?;
                if n == 0 {
                    self.first_to_close(CLIENT);
                    return fin(upstream, Side::Upstream).await;
                }
                self.to_upstream.fetch_add(n as u64, Ordering::Relaxed);
                read_at = Instant::now();
                held.extend_from_slice(&buf[..n]);
            }
            // The mode is read when a request's first byte is read: after a switch to mock
            // the request is not forwarded. The earlier ones are answered first.
            if self.switching() {
                while self.with(|codec| (codec.pending() > 0, Vec::new()))
                    && !self.server_closed.load(Ordering::Acquire)
                {
                    self.unblocked.notified().await;
                }
                self.to_upstream
                    .fetch_sub(held.len() as u64, Ordering::Relaxed);
                *self
                    .handover
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((held, read_at));
                self.handed.notify_one();
                return Ok(());
            }
            if (self.watch.is_some() || self.inbound.is_some())
                && !judged
                && self.with(|codec| (codec.between_requests(), Vec::new()))
            {
                // A head waits for room first, so that it is judged once.
                if self.with(|codec| (codec.pending() >= READ_AHEAD, Vec::new()))
                    && !self.server_closed.load(Ordering::Acquire)
                {
                    self.unblocked.notified().await;
                    continue;
                }
                // Read once, at the start of the head: a contract that comes later counts
                // only the next heads.
                let hold = self.watch.is_some()
                    || self
                        .inbound
                        .as_ref()
                        .is_some_and(|inbound| inbound.admit.contract().is_some());
                if !hold {
                    // Not held (spec §4.1): the bytes go on as they are read.
                    if leading_blanks(&held) < held.len() {
                        self.slots_push(None, None);
                        judged = true;
                    }
                } else {
                    // Held, not forwarded: the connection is not between two messages, and
                    // the idle close of a shutdown never cuts it.
                    self.primed.store(false, Ordering::Release);
                    let mut scan = HeldScan::new();
                    let verdict = loop {
                        match held_head(&mut scan, &held) {
                            HeldHead::Open if !ended => {
                                match tokio::time::timeout(self.stall, client.read(&mut buf)).await
                                {
                                    // Nothing came for the stall.
                                    Err(_) => break HeldHead::Unjudged,
                                    Ok(read) => {
                                        let n = read.map_err(|e| (Side::Client, e))?;
                                        if n == 0 {
                                            ended = true;
                                        } else {
                                            self.to_upstream.fetch_add(n as u64, Ordering::Relaxed);
                                            held.extend_from_slice(&buf[..n]);
                                        }
                                    }
                                }
                            }
                            // Cut by the client's FIN.
                            HeldHead::Open => break HeldHead::Unjudged,
                            verdict => break verdict,
                        }
                    };
                    let request = scan.request();
                    // Its copy of the head is not kept while the head waits for its turn.
                    drop(scan);
                    let (whole, unjudged) = match verdict {
                        HeldHead::Whole { end, marked } => (Some((end, marked)), false),
                        _ => (None, true),
                    };
                    // The load marker first: a refused ticket takes no place (spec §4.1).
                    let mut run = None;
                    if let (Some(watch), Some((end, true))) = (self.watch.as_ref(), whole) {
                        match watch
                            .marker
                            .admit_values(&values(&held[..end], REQUEST_HEADER))
                        {
                            Err(refusal) => {
                                // The earlier responses and any queued refusal answer are written to
                                // their last byte first, so this refusal never cuts off an earlier body.
                                self.wait_for_earlier_answers().await;
                                self.refuse(Refused::Load(refusal));
                                return Ok(());
                            }
                            Ok(admitted) => run = Some(admitted),
                        }
                    }
                    let slot = match self.inbound.as_ref() {
                        Some(inbound) => {
                            // The decision point a refusal line is timed from.
                            let offered = Instant::now();
                            match inbound.admit.admit().await {
                                Ok(slot) => Some(slot),
                                Err(refusal) => {
                                    if let (Some(watch), Some(_)) = (self.watch.as_ref(), &run) {
                                        watch.marker.passed(Passed::RefusedAdmission);
                                    }
                                    let refused = Refusing {
                                        refusal,
                                        request,
                                        offered,
                                        unjudged,
                                        ended,
                                    };
                                    if self
                                        .refused_head(
                                            inbound, client, upstream, &mut held, &mut buf, refused,
                                        )
                                        .await?
                                    {
                                        judged = false;
                                        continue;
                                    }
                                    return Ok(());
                                }
                            }
                        }
                        None => None,
                    };
                    if let Some(watch) = self.watch.as_ref() {
                        match (run, whole) {
                            (Some(run), Some((end, _))) => {
                                watch.marker.passed(Passed::Forwarded);
                                if let Some(tap) = &watch.tap {
                                    tap.load_exchange();
                                }
                                if let Some(head) = edited(&held[..end], REQUEST_HEADER, None) {
                                    self.to_upstream
                                        .fetch_sub((end - head.len()) as u64, Ordering::Relaxed);
                                    held.splice(..end, head);
                                }
                                self.answered(true);
                                watch.pushed(Some(run));
                            }
                            _ => {
                                self.answered(false);
                                watch.pushed(None);
                            }
                        }
                    }
                    // Before the first byte of the head is written: a fast answer pops it.
                    if unjudged {
                        self.slots_push(None, slot);
                    } else {
                        self.slots_push(slot, None);
                    }
                    judged = true;
                }
            }
            let mut heads = 0;
            let used = self.with_deferred(|codec| {
                let (used, events) = codec.client_bytes_limited(&held);
                heads = events
                    .iter()
                    .filter(|event| matches!(event, Event::Request(_)))
                    .count();
                (used, events)
            });
            if used == 0 {
                // The destination is gone: what is held has nowhere to go (an upgrade or
                // read-ahead gate would never open). The relay ends, both sockets close.
                if self.server_closed.load(Ordering::Acquire) {
                    return Ok(());
                }
                // Back-pressure: the unused bytes stay here and the socket stays unread. A
                // reset of the client is still seen by the error watch in `relay`.
                self.unblocked.notified().await;
                continue;
            }
            send(upstream, &held[..used])
                .await
                .map_err(|e| (Side::Upstream, e))?;
            // After the write: a request that did not reach the app is not a delivery.
            if let Some(delivered) = self.delivered.as_ref().filter(|_| heads > 0) {
                delivered.inc_by(heads as u64);
            }
            self.flush();
            held.drain(..used);
            judged = false;
        }
    }

    /// A head the admission refused (spec §4.1): answered once the earlier responses and any
    /// earlier answer are written, on a kept connection when the head allows it (its body is
    /// then read and dropped). `Ok(true)`: the pump goes on with the next head; `Ok(false)`: it
    /// ends (the caller answers a closed one, see [`Relayed::refused`]).
    async fn refused_head(
        &self,
        inbound: &Inbound,
        client: &mut (impl AsyncRead + Unpin),
        upstream: &mut (impl AsyncWrite + Unpin),
        held: &mut Vec<u8>,
        buf: &mut [u8],
        refused: Refusing,
    ) -> Result<bool, Failure> {
        let Refusing {
            refusal,
            request,
            offered,
            unjudged,
            ended,
        } = refused;
        // At most one answer waits per connection, and the wire order is the request order.
        self.wait_for_earlier_answers().await;
        // Read with the codec's rules: only what it frames is kept, so that no byte the client
        // sent as a body is ever read as the next request.
        let observed = RefusedRequest::http1(request.head.as_ref());
        let (dst, origin) = (inbound.log.dst(), inbound.mesh.origin());
        let keep = if unjudged || self.server_closed.load(Ordering::Acquire) {
            None
        } else {
            kept(&request)
        };
        let (Some(body), Some(framing)) = (keep, request.framing.as_ref()) else {
            inbound.log.refused(&observed, refusal, offered.elapsed());
            let answer = refuse::http1_head(refusal.reason(), dst, &origin, true);
            self.refuse(Refused::Admission(answer));
            return Ok(false);
        };
        let answer = refuse::http1_head(refusal.reason(), dst, &origin, false);
        // Set before the permit, so that the server pump finds it.
        *lock(&self.answer) = Some(answer.into_bytes());
        self.inject.notify_one();
        inbound.log.refused(&observed, refusal, offered.elapsed());
        // The head, then the body, at most 1 s from the answer: the bytes after it are the
        // next request.
        let deadline = tokio::time::Instant::now() + KEEP_DRAIN;
        held.drain(..framing.end);
        let mut left = body;
        let from_held = held.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        held.drain(..from_held);
        left -= from_held as u64;
        while left > 0 {
            let n = if ended {
                0
            } else {
                match tokio::time::timeout_at(deadline, client.read(buf)).await {
                    // The body did not come: a FIN on both sides (`close_idle`).
                    Err(_) => {
                        self.closing.notify_one();
                        return Ok(false);
                    }
                    Ok(read) => read.map_err(|e| (Side::Client, e))?,
                }
            };
            if n == 0 {
                self.first_to_close(CLIENT);
                fin(upstream, Side::Upstream).await?;
                return Ok(false);
            }
            self.to_upstream.fetch_add(n as u64, Ordering::Relaxed);
            let dropped = n.min(usize::try_from(left).unwrap_or(usize::MAX));
            left -= dropped as u64;
            held.extend_from_slice(&buf[dropped..n]);
        }
        Ok(true)
    }

    /// Destination to client.
    async fn server_pump(
        &self,
        upstream: &mut (impl AsyncRead + Unpin),
        client: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), Failure> {
        if self.watch.is_some() || self.inbound.is_some() {
            return self.server_pump_marked(upstream, client).await;
        }
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = upstream
                .read(&mut buf)
                .await
                .map_err(|e| (Side::Upstream, e))?;
            if n == 0 {
                self.first_to_close(SERVER);
                self.with(|codec| ((), codec.server_eof()));
                self.server_closed.store(true, Ordering::Release);
                self.unblocked.notify_one();
                return fin(client, Side::Client).await;
            }
            self.to_client.fetch_add(n as u64, Ordering::Relaxed);
            let answered = self.with_deferred(|codec| {
                let before = codec.pending();
                let events = codec.server_bytes(&buf[..n]);
                (codec.pending() < before || !events.is_empty(), events)
            });
            send(client, &buf[..n])
                .await
                .map_err(|e| (Side::Client, e))?;
            self.flush();
            if answered {
                self.unblocked.notify_one();
            }
            self.close_if_idle();
        }
    }

    /// Waits until every earlier forwarded response and any queued refusal answer have been
    /// written to their last byte, or the destination closes.
    async fn wait_for_earlier_answers(&self) {
        while (!self.slots_empty() || lock(&self.answer).is_some())
            && !self.server_closed.load(Ordering::Acquire)
        {
            self.unblocked.notified().await;
        }
    }

    /// A request started: its slot (`None` when it is not metered), or the slot of a head that
    /// could not be judged, kept until the relay ends.
    fn slots_push(&self, slot: Option<Slot>, pinned: Option<Slot>) {
        if self.inbound.is_none() && self.watch.is_none() {
            return;
        }
        lock(&self.slots).push_back(slot);
        if let Some(pinned) = pinned {
            lock(&self.pinned).push(pinned);
        }
    }

    fn slots_empty(&self) -> bool {
        lock(&self.slots).is_empty()
    }

    /// `n` final responses were written to their last byte: their slots are released (after
    /// the lock), and a refusal that waits for them may go.
    fn release(&self, n: usize) {
        if n == 0 || (self.inbound.is_none() && self.watch.is_none()) {
            return;
        }
        let released: Vec<Option<Slot>> = {
            let mut slots = lock(&self.slots);
            let n = n.min(slots.len());
            slots.drain(..n).collect()
        };
        drop(released);
        self.unblocked.notify_one();
    }

    /// The app closed: no answer comes any more, every slot of the connection is released.
    fn release_all(&self) {
        let released = std::mem::take(&mut *lock(&self.slots));
        drop(released);
    }

    /// Ends the client pump on a refused head: the caller answers it.
    fn refuse(&self, refused: Refused) {
        *lock(&self.refused) = Some(refused);
        self.handed.notify_one();
    }

    /// A request head was passed on: whether its final response is a load request's.
    fn answered(&self, load: bool) {
        self.answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(load);
    }

    /// The app sent a response the codec cannot frame while the fields are removed: counted and
    /// logged (no byte of the app), and the error that ends the relay and closes both sockets.
    fn unframed_close(&self) -> Failure {
        if let Some(inbound) = &self.inbound {
            inbound.mesh.unframed_close();
        }
        tracing::warn!(
            target: "mesh",
            "response of the app the codec cannot frame: connection closed"
        );
        (
            Side::Upstream,
            io::Error::other("response the codec cannot frame"),
        )
    }

    /// Destination to client when load testing is on or the mesh strips (spec §4.1): the head
    /// of a final response is held whole to lose its `x-mimic-*` lines (meshed) and, for a load
    /// request, to lose its `x-mimic-load` lines and gain one `ok`; every other byte goes
    /// through as in [`Relay::server_pump`].
    async fn server_pump_marked(
        &self,
        upstream: &mut (impl AsyncRead + Unpin),
        client: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), Failure> {
        let mut buf = vec![0u8; CHUNK];
        let mut held: Vec<u8> = Vec::new();
        let mut release = false;
        // A final response to a request is being written: its slot goes at its end.
        let mut answering = false;
        // The scan of the response head held, kept from one read to the next while it is open.
        let mut response = ResponseScan::default();
        loop {
            if held.is_empty() {
                release = false;
                // The answer to a refused request, before any later byte of the app; it goes
                // through neither the strip nor the codec. Cleared once written.
                let answer = lock(&self.answer).clone();
                if let Some(answer) = answer {
                    send(client, &answer).await.map_err(|e| (Side::Client, e))?;
                    *lock(&self.answer) = None;
                    self.unblocked.notify_one();
                    self.close_if_idle();
                    continue;
                }
                let n = tokio::select! {
                    biased;
                    () = self.inject.notified() => continue,
                    read = upstream.read(&mut buf) => read.map_err(|e| (Side::Upstream, e))?,
                };
                if n == 0 {
                    self.first_to_close(SERVER);
                    let done = self.with(|codec| {
                        let events = codec.server_eof();
                        (completed(&mut answering, &events), events)
                    });
                    self.server_closed.store(true, Ordering::Release);
                    // A close-delimited body ends here, and the requests still open are
                    // never answered: every slot goes.
                    self.release(done);
                    self.release_all();
                    self.unblocked.notify_one();
                    return fin(client, Side::Client).await;
                }
                self.to_client.fetch_add(n as u64, Ordering::Relaxed);
                held.extend_from_slice(&buf[..n]);
            }
            let load = self
                .answers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .front()
                .copied()
                .unwrap_or(false);
            // An interim head is taken alone, so that the final head that may follow it is held
            // in its turn.
            let mut interim = None;
            let stripping = self
                .inbound
                .as_ref()
                .is_some_and(|inbound| inbound.mesh.strips());
            if (load || stripping)
                && !release
                && self.with(|codec| (codec.between_responses(), Vec::new()))
            {
                let head = response.feed(&held);
                let blanks = response.blanks();
                match head {
                    Head::Open
                        if stripping
                            && (blanks >= HEAD_LIMIT || held.len() - blanks >= HEAD_LIMIT) =>
                    {
                        // A head of 64 KiB that is not complete cannot be completed within the
                        // limit, and the codec skips blank lines without end: either way the
                        // head cannot be judged, so nothing of it is relayed.
                        return Err(self.unframed_close());
                    }
                    // Blank lines count in the 64 KiB: the codec skips them without end.
                    Head::Open if blanks < HEAD_LIMIT && held.len() - blanks < HEAD_LIMIT => {
                        // A head that stalls is released after the stall when only a load
                        // marker is at stake; a stripped one is never written in part.
                        let stall = self
                            .watch
                            .as_ref()
                            .filter(|_| !stripping)
                            .map(|watch| watch.stall);
                        let read = match stall {
                            Some(stall) => tokio::time::timeout(stall, upstream.read(&mut buf))
                                .await
                                .unwrap_or(Ok(0)),
                            None => upstream.read(&mut buf).await,
                        };
                        match read {
                            Ok(0) => release = true,
                            Ok(n) => {
                                self.to_client.fetch_add(n as u64, Ordering::Relaxed);
                                held.extend_from_slice(&buf[..n]);
                            }
                            Err(e) => return Err((Side::Upstream, e)),
                        }
                        continue;
                    }
                    // An interim response is not the answer.
                    Head::Done(end, status) if status >= 200 || status == 101 => {
                        let mut end = end;
                        let end_before = end;
                        if stripping {
                            let (head, removed) = strip(&held[..end]);
                            if removed > 0 {
                                let head = head.into_owned();
                                if let Some(inbound) = &self.inbound {
                                    inbound.mesh.stripped(removed);
                                }
                                end = head.len();
                                held.splice(..end_before, head);
                            }
                        }
                        if load {
                            let ok = format!("{MARKER_HEADER}: {LOAD_OK}\r\n");
                            if let Some(head) =
                                edited(&held[..end], MARKER_HEADER, Some(ok.as_bytes()))
                            {
                                held.splice(..end, head);
                            }
                        }
                    }
                    Head::Done(end, _) => interim = Some(end),
                    _ => {}
                }
            }
            // The head is decided, or not held: the next one is read from its start.
            response = ResponseScan::default();
            let limit = interim.unwrap_or(held.len());
            let ((used, popped, seen, unframed, done), ()) = {
                let out = self.with(|codec| {
                    let before = codec.pending();
                    let (used, events) = codec.server_bytes_limited(&held[..limit]);
                    let unframed = events.iter().any(
                        |event| matches!(event, Event::Unframed(u) if u.side == FrameSide::Server),
                    );
                    (
                        (
                            used,
                            before.saturating_sub(codec.pending()),
                            !events.is_empty(),
                            unframed,
                            completed(&mut answering, &events),
                        ),
                        events,
                    )
                });
                (out, ())
            };
            if stripping && unframed {
                // The codec stops following this connection: what the app says next could not
                // be held and stripped, so nothing of it is relayed (spec §4.1).
                return Err(self.unframed_close());
            }
            {
                let mut answers = self
                    .answers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for _ in 0..popped {
                    answers.pop_front();
                }
            }
            send(client, &held[..used])
                .await
                .map_err(|e| (Side::Client, e))?;
            held.drain(..used);
            // After the last byte of each completed response was written.
            self.release(done);
            if popped > 0 || seen {
                self.unblocked.notify_one();
            }
            self.close_if_idle();
        }
    }
}

/// A refusal of the admission, as the client pump saw it.
struct Refusing {
    refusal: AdmissionRefusal,
    /// The head, as the codec reads it.
    request: HeldRequest,
    /// When the head became whole and was offered.
    offered: Instant,
    /// The head could not be judged: never kept.
    unjudged: bool,
    /// The client sent its FIN.
    ended: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Writes `data` and pushes it out (a TLS stream buffers until flushed).
async fn send(to: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> io::Result<()> {
    to.write_all(data).await?;
    to.flush().await
}

/// Passes a FIN on.
async fn fin(to: &mut (impl AsyncWrite + Unpin), side: Side) -> Result<(), Failure> {
    to.shutdown().await.map_err(|e| (side, e))
}

/// Most time the idle close waits for the peers to read the FIN and close.
const IDLE_DRAIN: Duration = Duration::from_millis(250);

/// A FIN, then what the peer still sends is read and dropped until it closes.
async fn fin_and_drain(stream: &mut Stream) {
    let _ = stream.shutdown().await;
    let mut buf = vec![0u8; CHUNK];
    while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {}
}

/// Sends a FIN on both streams, then reads and drops what the peers still send until they
/// close (or [`IDLE_DRAIN`] passes).
async fn close_idle(client: &mut Stream, upstream: &mut Stream) {
    let _ = tokio::time::timeout(IDLE_DRAIN, async {
        tokio::join!(fin_and_drain(client), fin_and_drain(upstream));
    })
    .await;
}

/// Closes the destination side with a FIN once every answer was read, then reads and drops
/// what it still sends until it closes (or [`IDLE_DRAIN`] passes): no reset.
pub(crate) async fn close_upstream(upstream: &mut Stream) {
    let _ = tokio::time::timeout(IDLE_DRAIN, fin_and_drain(upstream)).await;
}

/// Relays one HTTP/1 connection until both sides are done, a side fails (the other one gets a
/// reset), `stop` resolves and the connection is idle (no byte added: both sides see a FIN),
/// or `abort_signal` resolves. `first` are the client bytes already read (by protocol
/// detection); `on_event` receives the codec's events in order.
pub async fn relay(
    client: &mut Stream,
    upstream: &mut Stream,
    first: Vec<u8>,
    on_event: impl FnMut(Event) + Send,
    stop: impl Future<Output = ()> + Send,
    abort_signal: impl Future<Output = ()> + Send,
) -> Relayed {
    relay_with(
        client,
        upstream,
        first,
        false,
        None,
        None,
        None,
        DETECT_STALL,
        None,
        None,
        on_event,
        stop,
        abort_signal,
    )
    .await
}

/// [`relay`], with a codec that also reports [`Event::Captured`] when `capture` is set (the
/// discovery tap, spec §6). With a `mock`, the relay ends when the mode switches to `mock`:
/// before the first byte of the next request (see [`Relayed::handover`]), or at once for a
/// connection that became a tunnel (outcome `MockClosed`). With a `watch` (inbound, load
/// testing on) each request head is held whole and judged for `mimic-load-run`, rewritten in
/// place when admitted, and the relay ends before any byte of a refused one
/// ([`Relayed::refused`]). With an `inbound` (mesh on) each final response head is held
/// whole and loses its `x-mimic-*` fields (spec §4.1), and the pod's admission applies: under a
/// contract each request head is held whole (at most `stall` silent), then admitted, queued or
/// refused, and its slot is kept until its response is written to its last byte. A refused one
/// is answered once the earlier answers are written (spec §4.1 "Admission contract"): on the
/// kept connection when its head allows it, else it ends the relay (the caller answers it).
/// Each refusal writes its access line. `delivered` counts each request head written whole to
/// the destination.
#[allow(clippy::too_many_arguments)]
pub async fn relay_with(
    client: &mut Stream,
    upstream: &mut Stream,
    first: Vec<u8>,
    capture: bool,
    mock: Option<Mock>,
    watch: Option<Watch>,
    inbound: Option<Inbound>,
    stall: Duration,
    overhead: Option<Histogram>,
    delivered: Option<Counter>,
    on_event: impl FnMut(Event) + Send,
    stop: impl Future<Output = ()> + Send,
    abort_signal: impl Future<Output = ()> + Send,
) -> Relayed {
    let (client_socket, upstream_socket) = (client.socket(), upstream.socket());
    let relay = Relay {
        state: Mutex::new(State {
            codec: {
                let codec = if capture {
                    Codec::with_capture()
                } else {
                    Codec::new()
                };
                if watch.is_some() || inbound.is_some() {
                    codec.one_request_at_a_time()
                } else {
                    codec
                }
            },
            on_event,
            overhead: overhead.map(|histogram| Overhead {
                histogram,
                requests: VecDeque::new(),
            }),
            deferred: Vec::new(),
            carried: Duration::ZERO,
        }),
        unblocked: Notify::new(),
        stopping: AtomicBool::new(false),
        closing: Notify::new(),
        primed: AtomicBool::new(false),
        server_closed: AtomicBool::new(false),
        closed_first: AtomicU8::new(NONE),
        to_upstream: AtomicU64::new(0),
        to_client: AtomicU64::new(0),
        mock,
        handover: Mutex::new(None),
        handed: Notify::new(),
        mock_close: Notify::new(),
        watch,
        answers: Mutex::new(VecDeque::new()),
        refused: Mutex::new(None),
        inbound,
        stall,
        slots: Mutex::new(VecDeque::new()),
        pinned: Mutex::new(Vec::new()),
        answer: Mutex::new(None),
        inject: Notify::new(),
        delivered,
    };
    let mut mock_closed = false;
    let mut handed = false;
    let ended = {
        let mut abort_signal = pin!(abort_signal);
        let mut stop = pin!(stop);
        let mut stopping = false;
        let mut idle_close = false;
        let mut entered = pin!(async {
            match &relay.mock {
                Some(mock) => mock.entered().await,
                None => std::future::pending().await,
            }
        });
        let mut entered_seen = false;
        let (mut client_read, mut client_write) = tokio::io::split(&mut *client);
        let (mut upstream_read, mut upstream_write) = tokio::io::split(&mut *upstream);
        let mut pumps = pin!(async {
            tokio::try_join!(
                relay.client_pump(&mut client_read, &mut upstream_write, first),
                relay.server_pump(&mut upstream_read, &mut client_write),
            )
        });
        loop {
            tokio::select! {
                r = &mut pumps => break r.map(|_| ()).map_err(Some),
                (side, e) = failed(client_socket.tcp(), Side::Client) => break Err(Some((side, e))),
                (side, e) = failed(upstream_socket.tcp(), Side::Upstream) => break Err(Some((side, e))),
                () = &mut abort_signal => break Err(None),
                () = &mut stop, if !stopping => {
                    stopping = true;
                    relay.stopping.store(true, Ordering::Relaxed);
                    relay.close_if_idle();
                }
                () = relay.closing.notified() => {
                    idle_close = true;
                    break Ok(());
                }
                () = &mut entered, if !entered_seen => {
                    entered_seen = true;
                    // A tunnel is not kept by the mock (a request is handed over when it is read).
                    if relay.with(|codec| (codec.is_opaque(), Vec::new())) {
                        relay.close_if_mock();
                    }
                }
                () = relay.mock_close.notified() => {
                    mock_closed = true;
                    break Ok(());
                }
                () = relay.handed.notified() => {
                    handed = true;
                    break Ok(());
                }
            }
        }
        .map(|()| idle_close)
    };
    // Closing a socket that holds unread bytes sends a reset: the idle close is a FIN on both
    // sides, and what the client sent meanwhile is read and dropped before the caller closes.
    if matches!(ended, Ok(true)) {
        close_idle(client, upstream).await;
    }
    // A refused request closes the app side with its answer (`refuse::close_with`).
    let refused = lock(&relay.refused).is_some();
    if handed && !refused {
        close_upstream(upstream).await;
    }
    let ended = ended.map(|_| ());
    let unanswered = relay.with(|codec| (codec.pending(), Vec::new()));
    let partial_body = relay.with(|codec| {
        (
            (codec.request_body_bytes(), codec.response_body_bytes()),
            Vec::new(),
        )
    });
    let (outcome, error) = match ended {
        Ok(()) if mock_closed => (Outcome::MockClosed, None),
        Ok(()) if unanswered > 0 && relay.closed_first.load(Ordering::Relaxed) == CLIENT => {
            (Outcome::ClientAbort, None)
        }
        // The only place that names unanswered requests (`Http1Tracker::finish` takes it as is).
        Ok(()) if unanswered > 0 => (Outcome::UpstreamReset, None),
        Ok(()) => (Outcome::Ok, None),
        Err(None) => (Outcome::Shutdown, None),
        Err(Some((Side::Upstream, e))) => {
            // The client sees what the destination did: a reset.
            abort(client_socket.tcp());
            (Outcome::UpstreamReset, Some(e))
        }
        Err(Some((Side::Client, e))) => {
            abort(upstream_socket.tcp());
            (Outcome::ClientAbort, Some(e))
        }
    };
    Relayed {
        outcome,
        error,
        to_upstream: relay.to_upstream.load(Ordering::Relaxed),
        to_client: relay.to_client.load(Ordering::Relaxed),
        unanswered,
        partial_body,
        handover: relay
            .handover
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(),
        refused: lock(&relay.refused).take(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    use super::*;

    /// A connected pair: (the test's end, the relay's end).
    async fn pair() -> (TcpStream, Stream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (far, _) = listener.accept().await.unwrap();
        (near, Stream::plain(far))
    }

    const REQUEST: &[u8] = b"GET /a HTTP/1.1\r\nHost: a\r\n\r\n";

    #[tokio::test]
    async fn prx_13_detection_bytes_survive_a_shutdown_already_started() {
        for round in 0..40 {
            let ((client, mut relay_client), (mut dest, mut relay_dest)) =
                (pair().await, pair().await);
            let (abort_tx, abort_rx) = tokio::sync::oneshot::channel::<()>();
            let relayed = tokio::spawn(async move {
                relay(
                    &mut relay_client,
                    &mut relay_dest,
                    REQUEST.to_vec(),
                    |_| {},
                    std::future::ready(()),
                    async {
                        let _ = abort_rx.await;
                    },
                )
                .await
                .outcome
            });
            let mut got = vec![0u8; REQUEST.len()];
            timeout(Duration::from_secs(2), dest.read_exact(&mut got))
                .await
                .unwrap_or_else(|_| panic!("round {round}: the detection bytes were dropped"))
                .unwrap();
            assert_eq!(got, REQUEST);
            drop(abort_tx);
            let _ = relayed.await;
            drop(client);
        }
    }

    /// Reads to the end: `Ok` when the peer closed with a FIN, the error when it reset.
    async fn end_of(s: &mut TcpStream) -> io::Result<()> {
        let mut buf = [0u8; 64];
        timeout(Duration::from_secs(3), async {
            loop {
                if s.read(&mut buf).await? == 0 {
                    return Ok(());
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err(io::Error::other("the connection stayed open")))
    }

    #[tokio::test]
    async fn prx_13_idle_close_with_unread_client_bytes_is_a_fin() {
        for round in 0..20 {
            let ((mut client, mut relay_client), (mut dest, mut relay_dest)) =
                (pair().await, pair().await);
            // Bytes that reached the socket after the connection was found idle.
            client.write_all(b"GET /late HTT").await.unwrap();
            dest.write_all(b"late too").await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            let closing = tokio::spawn(async move {
                close_idle(&mut relay_client, &mut relay_dest).await;
                drop((relay_client, relay_dest));
            });
            // The peers see the FIN (not a reset), then close.
            end_of(&mut client)
                .await
                .unwrap_or_else(|e| panic!("round {round}: {e}"));
            end_of(&mut dest)
                .await
                .unwrap_or_else(|e| panic!("round {round}: {e}"));
            drop((client, dest));
            closing.await.unwrap();
        }
    }

    #[tokio::test]
    async fn prx_13_idle_relay_closes_both_sides_with_a_fin() {
        let ((mut client, mut relay_client), (mut dest, mut relay_dest)) =
            (pair().await, pair().await);
        let stop = Arc::new(Notify::new());
        let stopper = Arc::clone(&stop);
        let relayed = tokio::spawn(async move {
            let outcome = relay(
                &mut relay_client,
                &mut relay_dest,
                Vec::new(),
                |_| {},
                async move { stopper.notified().await },
                std::future::pending(),
            )
            .await
            .outcome;
            drop((relay_client, relay_dest));
            outcome
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.notify_one();
        end_of(&mut client).await.expect("a FIN to the client");
        end_of(&mut dest).await.expect("a FIN to the destination");
        assert_eq!(relayed.await.unwrap(), Outcome::Ok);
    }

    /// The verdict of a scan that reads `held` in one read.
    fn verdict(held: &[u8]) -> HeldHead {
        held_head(&mut HeldScan::new(), held)
    }

    /// A head of 250 lines and exactly `HEAD_LIMIT` bytes, its blank line included, after
    /// `start` (a request or a status line).
    fn head_of_64_kib(start: &str) -> Vec<u8> {
        let mut head = format!("{start}\r\n").into_bytes();
        for i in 0..248 {
            head.extend_from_slice(format!("x-pad-{i:03}: {}\r\n", "a".repeat(250)).as_bytes());
        }
        let room = HEAD_LIMIT - head.len() - "x-last: \r\n\r\n".len();
        head.extend_from_slice(format!("x-last: {}\r\n\r\n", "b".repeat(room)).as_bytes());
        assert_eq!(head.len(), HEAD_LIMIT);
        head
    }

    #[test]
    fn adm_35_a_held_request_head_fed_one_byte_per_read_is_read_once() {
        let head = head_of_64_kib("GET /big HTTP/1.1");
        let mut scan = HeldScan::new();
        for n in 1..head.len() {
            assert_eq!(held_head(&mut scan, &head[..n]), HeldHead::Open, "at {n}");
            // Checked at each read, so that a rescan fails at once and not after minutes.
            let read = scan.bytes_read();
            assert!(read <= n, "at {n}: {read} bytes read");
        }
        assert_eq!(
            held_head(&mut scan, &head),
            HeldHead::Whole {
                end: HEAD_LIMIT,
                marked: false
            }
        );
        let request = scan.request();
        let read = scan.bytes_read();
        assert!(read <= 2 * HEAD_LIMIT, "{read} bytes read");
        assert_eq!(kept(&request), Some(0));
    }

    #[test]
    fn adm_35_a_held_request_head_of_64_kib_without_its_end_is_read_once() {
        let mut head = head_of_64_kib("GET /big HTTP/1.1");
        head.truncate(HEAD_LIMIT - 2);
        let mut scan = HeldScan::new();
        for n in 1..HEAD_LIMIT - 2 {
            assert_eq!(held_head(&mut scan, &head[..n]), HeldHead::Open, "at {n}");
            let read = scan.bytes_read();
            assert!(read <= n, "at {n}: {read} bytes read");
        }
        head.extend_from_slice(b"bb");
        assert_eq!(held_head(&mut scan, &head), HeldHead::Unjudged);
        let request = scan.request();
        assert!(scan.bytes_read() <= 2 * HEAD_LIMIT);
        assert_eq!(kept(&request), None);
    }

    #[test]
    fn adm_35_a_held_response_head_fed_one_byte_per_read_is_read_once() {
        let head = head_of_64_kib("HTTP/1.1 200 OK");
        let mut scan = ResponseScan::default();
        for n in 1..head.len() {
            assert_eq!(scan.feed(&head[..n]), Head::Open, "at {n}");
            let read = scan.read;
            assert!(read <= 2 * n, "at {n}: {read} bytes read");
        }
        assert_eq!(scan.feed(&head), Head::Done(HEAD_LIMIT, 200));
        let read = scan.read;
        assert!(read <= 2 * HEAD_LIMIT, "{read} bytes read");
    }

    #[test]
    fn adm_35_a_response_head_read_in_parts_reads_as_the_whole_head() {
        let heads: [&[u8]; 9] = [
            b"HTTP/1.1 200 OK\r\nA: b\r\n\r\nbody",
            b"\r\n\nHTTP/1.1 204 No Content\n\n",
            b"\r\n\r\r\nHTTP/1.1 200 OK\r\n\r\n",
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n\r\n",
            b"HTTP/1.1 x\r\n\r\n",
            b"\n\n\n",
            b"HTTP/1.1 200",
            b"",
            b"\r\r",
        ];
        for head in heads {
            // Every cut into two reads, and one byte per read.
            for cut in 0..=head.len() {
                let mut whole = ResponseScan::default();
                let expected = whole.feed(head);
                let mut parts = ResponseScan::default();
                let first = parts.feed(&head[..cut]);
                let got = if first == Head::Open {
                    parts.feed(head)
                } else {
                    first
                };
                assert_eq!(got, expected, "{head:?} cut at {cut}");
                if got == Head::Open {
                    assert_eq!(parts.blanks(), whole.blanks(), "{head:?} cut at {cut}");
                    assert_eq!(parts.blanks(), leading_blanks(head), "{head:?}");
                }
            }
        }
    }

    #[test]
    fn adm_35_a_request_head_read_in_parts_reads_as_the_whole_head() {
        let heads: [&[u8]; 8] = [
            b"GET / HTTP/1.1\r\nHost: a\r\n\r\n",
            b"\r\n\nGET / HTTP/1.1\nHost: a\nMimic-Load-Run: x\n\nbody",
            b"GET / HTTP/1.1\r\nX-A: 1\r\n folded\r\nMimic-Load-Run: x\r\n\r\n",
            b"GET / HTTP/1.1\r\nBad Header : x\r\n",
            b"POST / HTTP/1.1\r\nContent-Length: 5\r\nConnection: close\r\n\r\n12345",
            b"GET / HTT",
            b"\r\n\r\n\n",
            b"",
        ];
        for head in heads {
            let expected = (verdict(head), held_request_of(head));
            for cut in 0..=head.len() {
                let mut scan = HeldScan::new();
                let first = held_head(&mut scan, &head[..cut]);
                let got = if first == HeldHead::Open {
                    held_head(&mut scan, head)
                } else {
                    first
                };
                assert_eq!((got, scan.request()), expected, "{head:?} cut at {cut}");
            }
        }
    }

    /// The ends of the reads that cut `len` bytes at `cuts` (each a position, any order), the
    /// last one `len`.
    fn read_ends(len: usize, cuts: &[u16]) -> Vec<usize> {
        let mut ends: Vec<usize> = cuts
            .iter()
            .map(|&cut| usize::from(cut) % (len + 1))
            .chain([len])
            .collect();
        ends.sort_unstable();
        ends.dedup();
        ends
    }

    /// `held_head` fed the bytes in the reads that end at `ends`, as the client pump feeds it:
    /// it stops at the first verdict that is not open.
    fn held_in_reads(held: &[u8], ends: &[usize]) -> (HeldHead, HeldRequest) {
        let mut scan = HeldScan::new();
        let mut verdict = HeldHead::Open;
        for &end in ends {
            verdict = held_head(&mut scan, &held[..end]);
            if verdict != HeldHead::Open {
                break;
            }
        }
        (verdict, scan.request())
    }

    /// `ResponseScan` fed the bytes in the reads that end at `ends`, as the server pump feeds
    /// it, with its blank bytes at the last read.
    fn response_in_reads(held: &[u8], ends: &[usize]) -> (Head, usize) {
        let mut scan = ResponseScan::default();
        let mut head = Head::Open;
        for &end in ends {
            head = scan.feed(&held[..end]);
            if head != Head::Open {
                break;
            }
        }
        (head, scan.blanks())
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(5_000))]

        #[test]
        fn adm_35_any_reads_of_a_request_head_give_the_verdict_of_one_read(
            held in "(\r?\n){0,2}(GET|POST) /[a-z]{0,3} HTTP/1\\.[01]\r?\n\
                     ((Content-Length|Connection|Mimic-Load-Run|Host|X-A)[ :]{1,2}[ -~\t]{0,8}\r?\n\
                     |[ \t][a-z]{0,3}\r?\n){0,5}(\r?\n)?[ -~\r\n]{0,12}",
            bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..200),
            cuts in proptest::collection::vec(proptest::prelude::any::<u16>(), 0..12),
        ) {
            for held in [held.as_bytes(), &bytes[..]] {
                let one = held_in_reads(held, &[held.len()]);
                proptest::prop_assert_eq!(&one.0, &verdict(held));
                proptest::prop_assert_eq!(&one.1, &held_request_of(held));
                let reads = held_in_reads(held, &read_ends(held.len(), &cuts));
                proptest::prop_assert_eq!(reads, one);
            }
        }

        #[test]
        fn adm_35_any_reads_of_a_response_head_give_the_verdict_of_one_read(
            held in "(\r?\n){0,3}\r?(HTTP/1\\.1 [0-9x]{3}( [ -~]{0,5})?\r?\n)?\
                     ([A-Za-z-]{1,6}: [ -~]{0,6}\r?\n){0,4}(\r?\n)?[ -~\r\n]{0,10}",
            bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..200),
            cuts in proptest::collection::vec(proptest::prelude::any::<u16>(), 0..12),
        ) {
            for held in [held.as_bytes(), &bytes[..]] {
                let one = response_in_reads(held, &[held.len()]);
                let reads = response_in_reads(held, &read_ends(held.len(), &cuts));
                proptest::prop_assert_eq!(&reads.0, &one.0);
                if one.0 == Head::Open {
                    proptest::prop_assert_eq!(reads.1, one.1);
                    proptest::prop_assert_eq!(one.1, leading_blanks(held));
                }
            }
        }
    }

    fn held_request_of(held: &[u8]) -> HeldRequest {
        mimic_core::proxy::http1::held_request(held)
    }

    #[test]
    fn adm_22_held_head_tells_open_whole_and_unjudged() {
        for open in [
            &b"GET / HTTP/1.1\r\nHo"[..],
            b"GET / HTTP/1.1\r\nHost: a\r\n",
            b"GET / HTT",
            b"\r\n\r\n\n",
            b"",
        ] {
            assert_eq!(verdict(open), HeldHead::Open, "{open:?}");
        }
        let crlf = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n";
        assert_eq!(
            verdict(crlf),
            HeldHead::Whole {
                end: crlf.len(),
                marked: false
            }
        );
        let lf = b"\r\n\nGET / HTTP/1.1\nHost: a\nMimic-Load-Run: x\n\nbody";
        assert_eq!(
            verdict(lf),
            HeldHead::Whole {
                end: lf.len() - 4,
                marked: true
            }
        );
        for unjudged in [
            &b"GET / HTTP/1.1\r\nBad Header : x\r\n"[..],
            b"GET / HTTP/1.1\r\nno colon here\r\n\r\n",
            b"GET / HTTP/1.1\r\nX-A: 1\r\n folded\r\nMimic-Load-Run: x\r\n\r\n",
        ] {
            assert_eq!(verdict(unjudged), HeldHead::Unjudged, "{unjudged:?}");
        }
        // Under the codec's 256 lines: the 64 KiB decide.
        let mut big = b"GET / HTTP/1.1\r\n".to_vec();
        while big.len() < HEAD_LIMIT {
            big.extend_from_slice(format!("x-pad: {}\r\n", "a".repeat(400)).as_bytes());
        }
        assert_eq!(verdict(&big), HeldHead::Unjudged);
        assert_eq!(verdict(&big[..HEAD_LIMIT - 1]), HeldHead::Open);
        // Over them, the codec rejects the head at its 257th line.
        let mut long = b"GET / HTTP/1.1\r\n".to_vec();
        for _ in 0..256 {
            long.extend_from_slice(b"x: 1\r\n");
        }
        assert_eq!(verdict(&long), HeldHead::Unjudged);
        assert_eq!(verdict(&long[..long.len() - 7]), HeldHead::Open);
    }

    #[test]
    fn adm_20_kept_only_for_http11_without_close_expect_or_a_body_over_64_kib() {
        use mimic_core::proxy::http1::{RequestBody, RequestFraming, RequestHead, Version};
        let held = |version, body, close, expect, framed: bool| HeldRequest {
            state: HeadState::Whole(30),
            head: Some(RequestHead {
                method: "POST".into(),
                path: "/".into(),
                uri_authority: None,
                host: Some("a".into()),
                version,
                upgrade: false,
                connect: false,
            }),
            framing: framed.then_some(RequestFraming {
                end: 30,
                body,
                close,
                expect,
            }),
        };
        let v11 = Version::Http11;
        assert_eq!(
            kept(&held(v11, RequestBody::None, false, false, true)),
            Some(0)
        );
        assert_eq!(
            kept(&held(v11, RequestBody::Length(1024), false, false, true)),
            Some(1024)
        );
        assert_eq!(
            kept(&held(v11, RequestBody::Length(65_536), false, false, true)),
            Some(65_536)
        );
        for (name, request) in [
            (
                "65537",
                held(v11, RequestBody::Length(65_537), false, false, true),
            ),
            (
                "chunked",
                held(v11, RequestBody::Chunked, false, false, true),
            ),
            (
                "http/1.0",
                held(Version::Http10, RequestBody::None, false, false, true),
            ),
            ("close", held(v11, RequestBody::None, true, false, true)),
            (
                "expect",
                held(v11, RequestBody::Length(10), false, true, true),
            ),
            (
                "not framed",
                held(v11, RequestBody::None, false, false, false),
            ),
            (
                "no head",
                HeldRequest {
                    state: HeadState::Open,
                    head: None,
                    framing: None,
                },
            ),
        ] {
            assert_eq!(kept(&request), None, "{name}");
        }
    }

    #[test]
    fn adm_18_completed_counts_only_solicited_final_responses() {
        use mimic_core::proxy::http1::{RequestHead, ResponseHead, Version};
        let request = RequestHead {
            method: "GET".into(),
            path: "/".into(),
            uri_authority: None,
            host: None,
            version: Version::Http11,
            upgrade: false,
            connect: false,
        };
        let head = |status, request: Option<RequestHead>| ResponseHead {
            version: Version::Http11,
            status,
            request,
        };
        let end = Event::ResponseEnd { body_bytes: 0 };
        let solicited = Event::Response(head(200, Some(request.clone())));
        let mut answering = false;
        assert_eq!(
            completed(&mut answering, &[solicited.clone(), end.clone()]),
            1
        );
        assert!(!answering);
        assert_eq!(
            completed(&mut answering, std::slice::from_ref(&solicited)),
            0
        );
        assert!(answering);
        assert_eq!(completed(&mut answering, std::slice::from_ref(&end)), 1);
        let unsolicited = Event::Response(head(408, None));
        assert_eq!(completed(&mut answering, &[unsolicited, end.clone()]), 0);
        let interim = Event::Interim(head(103, Some(request.clone())));
        let switched = Event::Response(head(101, Some(request.clone())));
        assert_eq!(
            completed(&mut answering, &[interim.clone(), switched, Event::Tunnel]),
            1
        );
        assert_eq!(completed(&mut answering, &[interim]), 0);
        assert!(!answering);
    }

    /// PRX-33: the observation of a response (access line, metrics, discovery) comes after its
    /// bytes were written to the client: a sink that waits for the client to have the response
    /// cannot delay it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prx_33_response_bytes_do_not_wait_for_their_observation() {
        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
        let ((mut client, mut relay_client), (mut dest, mut relay_dest)) =
            (pair().await, pair().await);
        let (release, released) = std::sync::mpsc::channel::<()>();
        let relayed = tokio::spawn(async move {
            relay(
                &mut relay_client,
                &mut relay_dest,
                Vec::new(),
                move |event| {
                    if matches!(event, Event::Response(_)) {
                        let _ = released.recv_timeout(Duration::from_secs(10));
                    }
                },
                std::future::pending(),
                std::future::pending(),
            )
            .await
            .outcome
        });
        client.write_all(REQUEST).await.unwrap();
        let mut got = vec![0u8; REQUEST.len()];
        dest.read_exact(&mut got).await.unwrap();
        dest.write_all(RESPONSE).await.unwrap();
        let mut answer = vec![0u8; RESPONSE.len()];
        let read = timeout(Duration::from_secs(5), client.read_exact(&mut answer)).await;
        let _ = release.send(());
        read.expect("the response waited for its observation")
            .unwrap();
        assert_eq!(answer, RESPONSE);
        drop((client, dest));
        let _ = relayed.await;
    }
}
