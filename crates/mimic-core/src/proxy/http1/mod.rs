//! Byte-exact HTTP/1 framer (spec §4.1, "HTTP/1.x" and "Unframed HTTP/1").
//!
//! The relay forwards every byte unchanged; the [`Codec`] only watches the two directions to
//! find message boundaries and to report what the access log and the metrics need. It never
//! answers and never rejects: input it cannot frame unambiguously yields
//! [`Event::Unframed`] and the codec goes silent (the rest of the connection is a tunnel).
//! State is bounded: a head or trailer section is buffered up to 64 KiB, a chunk-size line is
//! never buffered, at most 64 KiB of client bytes wait behind an upgrade request, at most
//! [`READ_AHEAD`] requests wait for their response. Bytes the codec holds or leaves unused
//! are never dropped by the relay (see [`Codec::client_bytes`], [`Codec::client_bytes_limited`]).

mod body;
#[cfg(test)]
mod proptests;
mod scan;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::mem;

use body::{Body, BodyScan, Cap};
use scan::{HeadScanner, Kind, Scan};

/// Largest head or trailer section, in bytes (the blank line included).
pub const HEAD_LIMIT: usize = 64 * 1024;
/// Most lines in a head (start line included) or in a trailer section.
pub const LINE_LIMIT: usize = 256;
/// Longest chunk-size line, line ending excluded.
pub const CHUNK_LINE_LIMIT: usize = 4 * 1024;
/// Longest `path` reported, in bytes.
pub const PATH_LIMIT: usize = 1024;
/// Longest `host` or `uri_authority` reported, in bytes (longer values are cut).
pub const AUTHORITY_LIMIT: usize = 1024;
/// Longest `method` reported, in bytes (longer values are cut).
pub const METHOD_LIMIT: usize = 64;
/// Payload bytes of a message body handed to the discovery tap (spec §6): the first
/// `CAPTURE_BODY_LIMIT` bytes; the `body_bytes` of the end event tells whether there were more.
pub const CAPTURE_BODY_LIMIT: usize = 256 * 1024;
/// Requests the relay reads ahead of their responses.
pub const READ_AHEAD: usize = 32;
/// Most bytes a [`RequestHead`] keeps (capacity of its strings included).
const HEAD_BOUND: usize =
    mem::size_of::<RequestHead>() + METHOD_LIMIT + PATH_LIMIT + 2 * AUTHORITY_LIMIT;
/// Bound of [`Codec::retained_bytes`] (allocated capacity, not length): a head, trailer
/// section or held buffer of at most 64 KiB in each direction, the requests waiting for a
/// response (at most [`READ_AHEAD`]), and the one head a body keeps on each side.
pub const RETAINED_LIMIT: usize = 2 * HEAD_LIMIT + (READ_AHEAD + 2) * HEAD_BOUND;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    Http10,
    Http11,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead {
    pub method: String,
    /// Path without query, at most [`PATH_LIMIT`] bytes; empty for `CONNECT`.
    pub path: String,
    /// Authority of an absolute-form target, or the target of a `CONNECT` (no userinfo).
    pub uri_authority: Option<String>,
    /// First `Host` header value.
    pub host: Option<String>,
    pub version: Version,
    /// `Connection: upgrade` with an `Upgrade` header.
    pub upgrade: bool,
    pub connect: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHead {
    pub version: Version,
    pub status: u16,
    /// The request this response answers; `None` when no request was pending.
    pub request: Option<RequestHead>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Client,
    Server,
}

/// Why a message could not be framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    HeadTooLarge,
    TooManyHeaderLines,
    TrailersTooLarge,
    TooManyTrailerLines,
    BareCr,
    BadStartLine,
    BadHeaderLine,
    ObsFold,
    /// Both `content-length` and `transfer-encoding`.
    ConflictingLength,
    BadContentLength,
    BadTransferEncoding,
    BadChunkSize,
    ChunkLineTooLong,
    BadChunkTerminator,
    /// Client bytes held back behind an upgrade request outgrew the head limit.
    HeldOverflow,
    /// A request head after [`READ_AHEAD`] unanswered ones, offered to [`Codec::client_bytes`]
    /// (the relay uses [`Codec::client_bytes_limited`], which never reports this).
    ReadAheadOverflow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unframed {
    pub side: Side,
    pub reason: Reason,
    /// The request known so far (for a response: the pending one).
    pub request: Option<RequestHead>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Request(RequestHead),
    /// The request, body included, is complete. `body_bytes` counts payload bytes (chunk
    /// data for `chunked`).
    RequestEnd {
        body_bytes: u64,
    },
    /// A `1xx` other than `101`: not the final response, the request stays pending.
    Interim(ResponseHead),
    /// The final response head (also `101`).
    Response(ResponseHead),
    ResponseEnd {
        body_bytes: u64,
    },
    /// The HTTP part is over (`101`, or 2xx to `CONNECT`): the rest is opaque.
    Tunnel,
    /// Framing gave up: the rest is opaque, no further event.
    Unframed(Unframed),
    /// Bytes for the discovery tap, only from a [`Codec::with_capture`] codec.
    Captured(Captured),
}

/// What a capturing codec hands over: the raw head right after its `Request` or `Response`
/// event (a `1xx` other than `101` is not captured), then the body payload in order, without
/// chunk framing, at most [`CAPTURE_BODY_LIMIT`] bytes per message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Captured {
    RequestHead(Vec<u8>),
    RequestBody(Vec<u8>),
    ResponseHead(Vec<u8>),
    ResponseBody(Vec<u8>),
}

/// How the body of a request held whole is framed (see [`held_request`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestBody {
    None,
    Length(u64),
    Chunked,
}

/// A whole request head the codec frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestFraming {
    /// Bytes of the head: leading blank lines and its blank line included.
    pub end: usize,
    pub body: RequestBody,
    /// A `Connection` field holds the token `close` (any case, any list position).
    pub close: bool,
    /// An `Expect` field, any value.
    pub expect: bool,
}

/// How far [`held_request`] read the head at the start of some bytes, with the codec's scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadState {
    /// Not whole yet, every byte so far valid.
    Open,
    /// Whole: its end, leading blank lines and its blank line included. Its framing may still
    /// be one the codec refuses (see [`HeldRequest::framing`]).
    Whole(usize),
    /// A byte the scanner rejects: a line, or a limit ([`HEAD_LIMIT`], [`LINE_LIMIT`]).
    Unframed,
}

/// What [`held_request`] read of the request head at the start of some bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldRequest {
    pub state: HeadState,
    /// The request line read as the codec reads it (with `host` once the head is whole); `None`
    /// when no complete request line parses.
    pub head: Option<RequestHead>,
    /// `Some` only for a whole head that [`Codec::client_bytes`] would frame.
    pub framing: Option<RequestFraming>,
}

/// Reads at most one head at the start of `held`, with the codec's own rules (limits, line
/// syntax, framing); the bytes after its blank line are not read. A relay that holds a head
/// and answers it itself decides from this where the request ends.
pub fn held_request(held: &[u8]) -> HeldRequest {
    let mut scan = HeldScan::new();
    scan.feed(held);
    scan.request()
}

/// [`held_request`] for a head that comes in several reads (spec ADM-35): each
/// [`HeldScan::feed`] reads only the bytes added since the one before, so a head costs its
/// size once, however small its reads are. One scan reads one head.
#[derive(Debug)]
pub struct HeldScan {
    scanner: HeadScanner,
    /// Bytes at the start of the held ones that the scanner has read.
    fed: usize,
    state: HeadState,
    /// Bytes the scan read: each byte fed, and the head again when [`HeldScan::request`] reads
    /// its lines.
    read: usize,
}

impl Default for HeldScan {
    fn default() -> Self {
        Self::new()
    }
}

impl HeldScan {
    pub fn new() -> Self {
        Self {
            scanner: HeadScanner::new(Kind::Request),
            fed: 0,
            state: HeadState::Open,
            read: 0,
        }
    }

    /// Reads the bytes of `held` after those of the earlier calls, which must be its start
    /// (bytes held only grow while their head is open). A whole or unframed head stays so.
    pub fn feed(&mut self, held: &[u8]) -> HeadState {
        if self.state != HeadState::Open {
            return self.state;
        }
        // Each read starts again from the first byte (#602, red).
        self.scanner = HeadScanner::new(Kind::Request);
        self.fed = 0;
        let (used, scan) = self.scanner.feed(held);
        self.read += used;
        self.fed += used;
        self.state = match scan {
            Scan::Done => HeadState::Whole(self.fed),
            Scan::Unframed(_) => HeadState::Unframed,
            Scan::More => HeadState::Open,
        };
        self.state
    }

    /// Bytes read so far, for the work bound of ADM-35.
    pub fn bytes_read(&self) -> usize {
        self.read
    }

    /// What the bytes fed so far say of the head (see [`HeldRequest`]).
    pub fn request(&mut self) -> HeldRequest {
        let scanner = &self.scanner;
        self.read += scanner.raw().len();
        let no_fields = || collect_fields(std::iter::empty());
        match self.state {
            HeadState::Whole(end) => {
                let mut lines = scanner.lines();
                let start = lines.next().unwrap_or_default();
                let fields = collect_fields(lines);
                let head = request_head(start, &fields);
                let body = head
                    .as_ref()
                    .and_then(|head| fields.framing(true, head.version).ok())
                    .and_then(|framing| match framing {
                        Framing::Length(n) if n > 0 => Some(RequestBody::Length(n)),
                        Framing::Length(_) | Framing::None => Some(RequestBody::None),
                        Framing::Chunked => Some(RequestBody::Chunked),
                        // Never a request's.
                        Framing::UntilClose => None,
                    });
                let framing = body.map(|body| RequestFraming {
                    end,
                    body,
                    close: fields.connection_close,
                    expect: fields.expect,
                });
                HeldRequest {
                    state: self.state,
                    head,
                    framing,
                }
            }
            // As the codec names an unframed head: its first line, no field.
            HeadState::Unframed => HeldRequest {
                state: self.state,
                head: scanner
                    .lines()
                    .next()
                    .and_then(|line| request_head(line, &no_fields())),
                framing: None,
            },
            // Only a request line read whole (its line end seen) is one.
            HeadState::Open => HeldRequest {
                state: self.state,
                head: scanner
                    .raw()
                    .contains(&b'\n')
                    .then(|| scanner.lines().next())
                    .flatten()
                    .and_then(|line| request_head(line, &no_fields())),
                framing: None,
            },
        }
    }
}

/// What a head says about its body and its upgrade, before the direction-specific rules.
struct Fields {
    content_lengths: Vec<u64>,
    bad_content_length: bool,
    /// Transfer codings of every `transfer-encoding` header, lowercase.
    codings: Option<Vec<String>>,
    /// A transfer coding with parameters, or a quote: recipients disagree on what it frames.
    coding_parameters: bool,
    host: Option<String>,
    connection_upgrade: bool,
    /// A `connection` field holds the token `close`.
    connection_close: bool,
    has_upgrade: bool,
    /// An `expect` field, any value.
    expect: bool,
}

enum Framing {
    None,
    Length(u64),
    Chunked,
    UntilClose,
}

fn trim_ows(mut v: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = v {
        v = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = v {
        v = rest;
    }
    v
}

fn collect_fields<'a>(lines: impl Iterator<Item = &'a [u8]>) -> Fields {
    let mut f = Fields {
        content_lengths: Vec::new(),
        bad_content_length: false,
        codings: None,
        coding_parameters: false,
        host: None,
        connection_upgrade: false,
        connection_close: false,
        has_upgrade: false,
        expect: false,
    };
    for line in lines {
        // A folded continuation belongs to a header that is not a framing header (the
        // scanner rejects the others); it carries nothing the codec reads.
        if matches!(line.first(), Some(b' ' | b'\t')) {
            continue;
        }
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let (name, value) = (&line[..colon], trim_ows(&line[colon + 1..]));
        if name.eq_ignore_ascii_case(b"content-length") {
            for item in value.split(|&b| b == b',') {
                let item = trim_ows(item);
                let parsed = if item.is_empty() || !item.iter().all(u8::is_ascii_digit) {
                    None
                } else {
                    std::str::from_utf8(item)
                        .ok()
                        .and_then(|s| s.parse::<u64>().ok())
                };
                match parsed {
                    Some(n) => f.content_lengths.push(n),
                    None => f.bad_content_length = true,
                }
            }
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            let codings = f.codings.get_or_insert_with(Vec::new);
            f.coding_parameters |= value.iter().any(|&b| b == b';' || b == b'"');
            for item in value.split(|&b| b == b',') {
                let item = trim_ows(item);
                if !item.is_empty() {
                    codings.push(String::from_utf8_lossy(item).to_ascii_lowercase());
                }
            }
        } else if name.eq_ignore_ascii_case(b"host") {
            if f.host.is_none() {
                f.host = Some(String::from_utf8_lossy(value).into_owned());
            }
        } else if name.eq_ignore_ascii_case(b"connection") {
            for token in value.split(|&b| b == b',').map(trim_ows) {
                f.connection_upgrade |= token.eq_ignore_ascii_case(b"upgrade");
                f.connection_close |= token.eq_ignore_ascii_case(b"close");
            }
        } else if name.eq_ignore_ascii_case(b"upgrade") {
            f.has_upgrade = true;
        } else if name.eq_ignore_ascii_case(b"expect") {
            f.expect = true;
        }
    }
    f
}

impl Fields {
    fn framing(&self, request: bool, version: Version) -> Result<Framing, Reason> {
        if self.bad_content_length || self.content_lengths.windows(2).any(|w| w[0] != w[1]) {
            return Err(Reason::BadContentLength);
        }
        if self.coding_parameters {
            return Err(Reason::BadTransferEncoding);
        }
        match (&self.codings, self.content_lengths.first()) {
            (Some(_), Some(_)) => Err(Reason::ConflictingLength),
            (Some(codings), None) => {
                let chunked = codings.last().is_some_and(|c| c == "chunked");
                if request && (!chunked || version == Version::Http10) {
                    Err(Reason::BadTransferEncoding)
                } else if chunked {
                    Ok(Framing::Chunked)
                } else {
                    Ok(Framing::UntilClose)
                }
            }
            (None, Some(&n)) => Ok(Framing::Length(n)),
            (None, None) if request => Ok(Framing::None),
            (None, None) => Ok(Framing::UntilClose),
        }
    }
}

fn truncate(mut s: String, limit: usize) -> String {
    if s.len() > limit {
        let mut end = limit;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        // The cut tail would stay allocated, and counted, otherwise.
        s.shrink_to_fit();
    }
    s
}

/// Bytes a request head keeps in memory.
fn head_size(head: &RequestHead) -> usize {
    mem::size_of::<RequestHead>()
        + head.method.capacity()
        + head.path.capacity()
        + head.uri_authority.as_ref().map_or(0, String::capacity)
        + head.host.as_ref().map_or(0, String::capacity)
}

/// The part of an authority after any userinfo.
fn host_port(authority: &str) -> String {
    let host = authority.rsplit('@').next().unwrap_or_default();
    truncate(host.to_string(), AUTHORITY_LIMIT)
}

/// What follows `<scheme>://` when `target` is in absolute form (RFC 9112 §3.2.2): the target
/// starts with a scheme (RFC 3986 §3.1). A `://` later in an origin-form target (in its path or
/// query) is not one, or a client could spoof the logged authority and path.
fn absolute_form(target: &str) -> Option<&str> {
    let (scheme, rest) = target.split_once("://")?;
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid.then_some(rest)
}

fn request_head(line: &[u8], fields: &Fields) -> Option<RequestHead> {
    let (method, target, minor) = scan::parse_request_line(line)?;
    let method = truncate(String::from_utf8_lossy(method).into_owned(), METHOD_LIMIT);
    let target = String::from_utf8_lossy(target);
    let connect = method == "CONNECT";
    let (path, uri_authority) = if connect {
        (String::new(), Some(host_port(&target)))
    } else if let Some(rest) = absolute_form(&target) {
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let path = rest[end..].split(['?', '#']).next().unwrap_or_default();
        let path = if path.is_empty() { "/" } else { path };
        (path.to_string(), Some(host_port(&rest[..end])))
    } else {
        let path = target.split(['?', '#']).next().unwrap_or_default();
        (path.to_string(), None)
    };
    Some(RequestHead {
        method,
        path: truncate(path, PATH_LIMIT),
        uri_authority,
        host: fields.host.clone().map(|h| truncate(h, AUTHORITY_LIMIT)),
        version: if minor == 0 {
            Version::Http10
        } else {
            Version::Http11
        },
        upgrade: fields.connection_upgrade && fields.has_upgrade,
        connect,
    })
}

#[derive(Debug)]
struct Pending {
    seq: u64,
    head: RequestHead,
}

#[derive(Debug)]
enum ReqState {
    Head(HeadScanner),
    Body {
        body: Body,
        head: RequestHead,
    },
    /// Behind an upgrade request: bytes wait for its final response.
    Held {
        seq: u64,
        buf: Vec<u8>,
    },
}

impl Default for ReqState {
    fn default() -> Self {
        ReqState::Head(HeadScanner::new(Kind::Request))
    }
}

#[derive(Debug)]
enum RespState {
    Head(HeadScanner),
    Body {
        body: Body,
        request: Option<RequestHead>,
    },
}

impl Default for RespState {
    fn default() -> Self {
        RespState::Head(HeadScanner::new(Kind::Response))
    }
}

/// Framer for one connection, both directions.
#[derive(Debug, Default)]
pub struct Codec {
    req: ReqState,
    resp: RespState,
    pending: VecDeque<Pending>,
    next_seq: u64,
    /// Unframed or tunnelled: no more events.
    opaque: bool,
    /// Emit [`Event::Captured`].
    capture: bool,
    req_cap: Cap,
    resp_cap: Cap,
    /// [`Codec::client_bytes_limited`] stops after each complete request, and
    /// [`Codec::server_bytes_limited`] after each complete response.
    one_request: bool,
}

impl Codec {
    pub fn new() -> Self {
        Self::default()
    }

    /// A codec that also emits [`Event::Captured`] for the discovery tap.
    pub fn with_capture() -> Self {
        Self {
            capture: true,
            ..Self::default()
        }
    }

    /// A codec whose [`Codec::client_bytes_limited`] uses no byte of a request after the end of
    /// the previous one in the same call, so that the relay sees every request start (the
    /// load marker of spec §7.8 is judged there, before any byte of the head is forwarded).
    pub fn one_request_at_a_time(mut self) -> Self {
        self.one_request = true;
        self
    }

    /// Bytes read from the client, all of them used. Without the relay's flow control: a
    /// request head after [`READ_AHEAD`] unanswered ones is [`Reason::ReadAheadOverflow`].
    ///
    /// Held bytes: after a request that asks for an upgrade or is a `CONNECT`, the codec keeps
    /// the client bytes that follow (up to [`HEAD_LIMIT`]) until the final response. They have
    /// been read and are never dropped: the relay forwards them unchanged whatever happens.
    /// On `101` or a 2xx to `CONNECT` ([`Event::Tunnel`]) the codec stops parsing them; on a
    /// declined upgrade it parses them as the next requests.
    pub fn client_bytes(&mut self, data: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        self.feed_requests(data, false, &mut events);
        events
    }

    /// Bytes read from the destination.
    pub fn server_bytes(&mut self, data: &[u8]) -> Vec<Event> {
        self.feed_responses(data, false).1
    }

    /// Like [`Codec::server_bytes`], but on a codec made with
    /// [`Codec::one_request_at_a_time`] it uses no byte after the end of a response: returns
    /// how many bytes were used, so that the relay sees every response start.
    pub fn server_bytes_limited(&mut self, data: &[u8]) -> (usize, Vec<Event>) {
        self.feed_responses(data, true)
    }

    fn feed_responses(&mut self, mut data: &[u8], limited: bool) -> (usize, Vec<Event>) {
        let total = data.len();
        let mut events = Vec::new();
        while !data.is_empty() && !self.opaque {
            if limited
                && self.one_request
                && events
                    .iter()
                    .any(|e| matches!(e, Event::ResponseEnd { .. }))
                && matches!(&self.resp, RespState::Head(scanner) if scanner.is_fresh())
            {
                break;
            }
            match mem::take(&mut self.resp) {
                RespState::Head(mut scanner) => {
                    let (n, scan) = scanner.feed(data);
                    data = &data[n..];
                    match scan {
                        Scan::More => self.resp = RespState::Head(scanner),
                        Scan::Unframed(reason) => {
                            let request = self.pending.front().map(|p| p.head.clone());
                            self.unframed(Side::Server, reason, request, &mut events);
                        }
                        Scan::Done => self.response_head(&scanner, &mut events),
                    }
                }
                RespState::Body { mut body, request } => {
                    let (n, scan) = body.feed(data, &mut self.resp_cap);
                    data = &data[n..];
                    if !self.resp_cap.out.is_empty() {
                        let bytes = mem::take(&mut self.resp_cap.out);
                        events.push(Event::Captured(Captured::ResponseBody(bytes)));
                    }
                    match scan {
                        BodyScan::More => self.resp = RespState::Body { body, request },
                        BodyScan::Done(body_bytes) => {
                            events.push(Event::ResponseEnd { body_bytes });
                        }
                        BodyScan::Unframed(reason) => {
                            self.unframed(Side::Server, reason, request, &mut events);
                        }
                    }
                }
            }
        }
        let used = if self.opaque {
            total
        } else {
            total - data.len()
        };
        (used, events)
    }

    /// The destination closed (FIN): ends a close-delimited response.
    pub fn server_eof(&mut self) -> Vec<Event> {
        if let RespState::Body { body, .. } = &self.resp
            && let Some(body_bytes) = body.at_eof()
        {
            self.resp = RespState::default();
            return vec![Event::ResponseEnd { body_bytes }];
        }
        Vec::new()
    }

    /// Like [`Codec::client_bytes`], but stops before the head of a request that would read
    /// more than [`READ_AHEAD`] requests ahead of their responses. Returns how many bytes of
    /// `data` were used; the relay forwards exactly those, keeps the rest unread (TCP
    /// back-pressure) and offers it again after a response completed.
    ///
    /// It also stops right after a request that asks for an upgrade or is a `CONNECT`
    /// (the client must wait for the final response). The bytes not used are never dropped:
    /// on [`Event::Tunnel`] or [`Event::Unframed`] the relay forwards them unchanged, and
    /// after any other final response it offers them again. Once the codec is opaque, every
    /// byte is used.
    pub fn client_bytes_limited(&mut self, data: &[u8]) -> (usize, Vec<Event>) {
        let mut events = Vec::new();
        let used = self.feed_requests(data, true, &mut events);
        (used, events)
    }

    /// Bytes the codec keeps for its parsing: partial head or trailer section, held client
    /// bytes, requests waiting for a response. Never above [`RETAINED_LIMIT`].
    pub fn retained_bytes(&self) -> usize {
        let req = match &self.req {
            ReqState::Head(scanner) => scanner.retained(),
            ReqState::Body { body, head } => body.retained() + head_size(head),
            ReqState::Held { buf, .. } => buf.capacity(),
        };
        let resp = match &self.resp {
            RespState::Head(scanner) => scanner.retained(),
            RespState::Body { body, request } => {
                body.retained() + request.as_ref().map_or(0, head_size)
            }
        };
        let pending: usize = self.pending.iter().map(|p| head_size(&p.head)).sum();
        req + resp + pending
    }

    /// Between two messages: no request waiting for its response, no message half-read, not
    /// opaque. Only then may the relay close the connection (shutdown) without cutting anything.
    pub fn idle(&self) -> bool {
        !self.opaque
            && self.pending.is_empty()
            && matches!(&self.req, ReqState::Head(scanner) if scanner.is_fresh())
            && matches!(&self.resp, RespState::Head(scanner) if scanner.is_fresh())
    }

    /// No request is half-read and the connection is still framed: the next client byte starts
    /// a request (responses to earlier ones may be pending).
    pub fn between_requests(&self) -> bool {
        !self.opaque && matches!(&self.req, ReqState::Head(scanner) if scanner.is_fresh())
    }

    /// No response is half-read and the connection is still framed: the next destination byte
    /// starts a response (or an interim one).
    pub fn between_responses(&self) -> bool {
        !self.opaque && matches!(&self.resp, RespState::Head(scanner) if scanner.is_fresh())
    }

    /// Unframed or tunnelled: the codec no longer parses.
    pub fn is_opaque(&self) -> bool {
        self.opaque
    }

    /// Payload bytes of the request body being read, 0 between two requests.
    pub fn request_body_bytes(&self) -> u64 {
        match &self.req {
            ReqState::Body { body, .. } => body.seen(),
            _ => 0,
        }
    }

    /// Payload bytes of the response body being read, 0 between two responses.
    pub fn response_body_bytes(&self) -> u64 {
        match &self.resp {
            RespState::Body { body, .. } => body.seen(),
            _ => 0,
        }
    }

    /// Requests read and not yet answered by a final response.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    fn unframed(
        &mut self,
        side: Side,
        reason: Reason,
        request: Option<RequestHead>,
        events: &mut Vec<Event>,
    ) {
        self.opaque = true;
        events.push(Event::Unframed(Unframed {
            side,
            reason,
            request,
        }));
    }

    /// Feed client bytes; returns how many were used (all of them unless `limited`).
    fn feed_requests(&mut self, mut data: &[u8], limited: bool, events: &mut Vec<Event>) -> usize {
        let total = data.len();
        let first_request = self.next_seq;
        while !data.is_empty() && !self.opaque {
            if limited
                && self.one_request
                && self.next_seq != first_request
                && matches!(&self.req, ReqState::Head(scanner) if scanner.is_fresh())
            {
                break;
            }
            // Only a fresh head can wait: the count grows when a head completes.
            if matches!(self.req, ReqState::Head(_)) && self.pending.len() >= READ_AHEAD {
                if limited {
                    break;
                }
                self.unframed(Side::Client, Reason::ReadAheadOverflow, None, events);
                break;
            }
            if limited && matches!(self.req, ReqState::Held { .. }) {
                break;
            }
            match mem::take(&mut self.req) {
                ReqState::Head(mut scanner) => {
                    let (n, scan) = scanner.feed(data);
                    data = &data[n..];
                    match scan {
                        Scan::More => self.req = ReqState::Head(scanner),
                        Scan::Unframed(reason) => {
                            let no_fields = collect_fields(std::iter::empty());
                            let known = scanner
                                .lines()
                                .next()
                                .and_then(|line| request_head(line, &no_fields));
                            self.unframed(Side::Client, reason, known, events);
                        }
                        Scan::Done => self.request_head(&scanner, events),
                    }
                }
                ReqState::Body { mut body, head } => {
                    let (n, scan) = body.feed(data, &mut self.req_cap);
                    data = &data[n..];
                    if !self.req_cap.out.is_empty() {
                        let bytes = mem::take(&mut self.req_cap.out);
                        events.push(Event::Captured(Captured::RequestBody(bytes)));
                    }
                    match scan {
                        BodyScan::More => self.req = ReqState::Body { body, head },
                        BodyScan::Done(body_bytes) => self.request_done(&head, body_bytes, events),
                        BodyScan::Unframed(reason) => {
                            self.unframed(Side::Client, reason, Some(head), events);
                        }
                    }
                }
                ReqState::Held { seq, mut buf } => {
                    if buf.len() + data.len() > HEAD_LIMIT {
                        // The copy is dropped, the bytes are all used: the relay forwards them.
                        let held = self.pending.iter().find(|p| p.seq == seq);
                        let request = held.map(|p| p.head.clone());
                        self.unframed(Side::Client, Reason::HeldOverflow, request, events);
                    } else {
                        // Grow geometrically but never past the limit, so the allocation
                        // (what is counted) stays within it.
                        let needed = buf.len() + data.len();
                        if needed > buf.capacity() {
                            let target = needed.max(2 * buf.capacity()).min(HEAD_LIMIT);
                            buf.reserve_exact(target - buf.len());
                        }
                        buf.extend_from_slice(data);
                        self.req = ReqState::Held { seq, buf };
                    }
                    return total;
                }
            }
        }
        if self.opaque {
            total
        } else {
            total - data.len()
        }
    }

    fn request_head(&mut self, scanner: &HeadScanner, events: &mut Vec<Event>) {
        let mut lines = scanner.lines();
        let start = lines.next().unwrap_or_default();
        let fields = collect_fields(lines);
        let Some(head) = request_head(start, &fields) else {
            self.unframed(Side::Client, Reason::BadStartLine, None, events);
            return;
        };
        let framing = match fields.framing(true, head.version) {
            Ok(framing) => framing,
            Err(reason) => {
                self.unframed(Side::Client, reason, Some(head), events);
                return;
            }
        };
        self.pending.push_back(Pending {
            seq: self.next_seq,
            head: head.clone(),
        });
        events.push(Event::Request(head.clone()));
        if self.capture {
            events.push(Event::Captured(Captured::RequestHead(
                scanner.raw().to_vec(),
            )));
            self.req_cap.room = CAPTURE_BODY_LIMIT;
        }
        match framing {
            Framing::Length(n) if n > 0 => {
                self.req = ReqState::Body {
                    body: Body::length(n),
                    head,
                };
            }
            Framing::Chunked => {
                self.req = ReqState::Body {
                    body: Body::chunked(),
                    head,
                };
            }
            _ => self.request_done(&head, 0, events),
        }
    }

    /// The request is complete: next head, or hold behind an upgrade still unanswered.
    fn request_done(&mut self, head: &RequestHead, body_bytes: u64, events: &mut Vec<Event>) {
        events.push(Event::RequestEnd { body_bytes });
        let seq = self.next_seq;
        self.next_seq += 1;
        self.req = if (head.upgrade || head.connect) && self.pending.iter().any(|p| p.seq == seq) {
            ReqState::Held {
                seq,
                buf: Vec::new(),
            }
        } else {
            ReqState::default()
        };
    }

    fn response_head(&mut self, scanner: &HeadScanner, events: &mut Vec<Event>) {
        let mut lines = scanner.lines();
        let start = lines.next().unwrap_or_default();
        let front = self.pending.front().map(|p| p.head.clone());
        let Some((minor, status)) = scan::parse_status_line(start) else {
            self.unframed(Side::Server, Reason::BadStartLine, front, events);
            return;
        };
        let version = if minor == 0 {
            Version::Http10
        } else {
            Version::Http11
        };
        let head = ResponseHead {
            version,
            status,
            request: front.clone(),
        };
        if status < 200 && status != 101 {
            events.push(Event::Interim(head));
            return;
        }
        let answered = self.pending.pop_front();
        let connect_ok = (200..300).contains(&status) && front.as_ref().is_some_and(|r| r.connect);
        if status == 101 || connect_ok {
            events.push(Event::Response(head));
            if self.capture {
                events.push(Event::Captured(Captured::ResponseHead(
                    scanner.raw().to_vec(),
                )));
            }
            events.push(Event::Tunnel);
            self.opaque = true;
            return;
        }
        let bodyless =
            status == 204 || status == 304 || front.as_ref().is_some_and(|r| r.method == "HEAD");
        let framing = if bodyless {
            Ok(Framing::None)
        } else {
            collect_fields(lines).framing(false, version)
        };
        let body = match framing {
            Ok(Framing::Length(n)) if n > 0 => Some(Body::length(n)),
            Ok(Framing::Chunked) => Some(Body::chunked()),
            Ok(Framing::UntilClose) => Some(Body::until_close()),
            Ok(_) => None,
            Err(reason) => {
                self.unframed(Side::Server, reason, front, events);
                return;
            }
        };
        events.push(Event::Response(head));
        if self.capture {
            events.push(Event::Captured(Captured::ResponseHead(
                scanner.raw().to_vec(),
            )));
            self.resp_cap.room = CAPTURE_BODY_LIMIT;
        }
        match body {
            Some(body) => {
                self.resp = RespState::Body {
                    body,
                    request: front,
                }
            }
            None => events.push(Event::ResponseEnd { body_bytes: 0 }),
        }
        // A declined upgrade or CONNECT: the client bytes held behind it are HTTP again.
        let released = matches!(
            (&self.req, &answered),
            (ReqState::Held { seq, .. }, Some(a)) if a.seq == *seq
        );
        if released && let ReqState::Held { buf, .. } = mem::take(&mut self.req) {
            self.feed_requests(&buf, false, events);
        }
    }
}
