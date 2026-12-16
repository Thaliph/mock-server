//! Protocol detection for the HTTP-aware proxy (spec §4.1). Pure functions of the bytes read
//! so far.

pub mod authority;
pub mod http1;
pub mod tls;

/// Most bytes detection looks at before it gives up.
pub const DETECT_LIMIT: usize = 16 * 1024;

/// The HTTP/2 client connection preface (RFC 9113 §3.4).
pub const H2_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Result of [`detect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detection {
    /// Not enough bytes to decide.
    NeedMore,
    /// A TLS ClientHello; `sni` is the server name when the hello carries one.
    Tls {
        sni: Option<String>,
    },
    Http1,
    H2,
    Opaque,
}

/// Classify the first bytes sent by a client.
///
/// `buf` holds everything read so far; the caller keeps reading while the answer is
/// [`Detection::NeedMore`]. Once `buf` reaches [`DETECT_LIMIT`] the answer is final.
pub fn detect(buf: &[u8]) -> Detection {
    Detector::default().detect(buf)
}

/// [`detect`] over the first bytes of one connection, read after read (PRX-34).
///
/// The answer is the answer of [`detect`] for the same bytes, but a call examines only the
/// bytes added since the last call and a bounded few before them, not the whole buffer again.
/// `buf` must start with the bytes of the last call. A final answer is kept: the next calls
/// give it again without looking at `buf`.
#[derive(Debug, Default)]
pub struct Detector {
    found: Option<Detection>,
    /// HTTP: where the scan of the method or of the request target stopped.
    pos: usize,
    /// HTTP: the start of the request target once the method is read, else 0.
    target: usize,
    /// TLS: the next byte of the records to read, the payload bytes left in its record (0 at a
    /// record header), the handshake bytes read, and their first 4 (the handshake header).
    record: usize,
    left: usize,
    handshake: usize,
    head: [u8; 4],
}

impl Detector {
    pub fn detect(&mut self, buf: &[u8]) -> Detection {
        if let Some(found) = &self.found {
            return found.clone();
        }
        let Some(&first) = buf.first() else {
            return Detection::NeedMore;
        };
        let undecided = if first == 0x16 {
            // Parsed once, when the records can hold the whole ClientHello or are not one.
            match hello_ready(buf, self).then(|| detect_tls(buf)).flatten() {
                Some(d) => return self.keep(d),
                None => Detection::Tls { sni: None },
            }
        } else {
            match detect_http(buf, self) {
                Some(d) => return self.keep(d),
                None => Detection::Opaque,
            }
        };
        if buf.len() >= DETECT_LIMIT {
            self.keep(undecided)
        } else {
            Detection::NeedMore
        }
    }

    fn keep(&mut self, found: Detection) -> Detection {
        self.found = Some(found.clone());
        found
    }
}

/// Whether the bytes of `buf` after `old`, its length before the last read, complete a
/// `\r\n\r\n`. The search starts 3 bytes before them, so an end cut over two reads is found,
/// and it does not go back to the start of `buf` (PRX-34).
pub fn head_ended(buf: &[u8], old: usize) -> bool {
    let from = old.saturating_sub(3).min(buf.len());
    buf[from..].windows(4).any(|w| w == b"\r\n\r\n")
}

/// HTTP/1.x request line or the HTTP/2 preface. `None` means more bytes are needed.
fn detect_http(buf: &[u8], at: &mut Detector) -> Option<Detection> {
    // Before the first scan only: a scan that needs more has passed a token byte.
    if at.pos == 0 {
        if buf.starts_with(H2_PREFACE) {
            return Some(Detection::H2);
        }
        // A proper prefix of the preface may still become it.
        if buf.len() < H2_PREFACE.len() && H2_PREFACE.starts_with(buf) {
            return None;
        }
    }
    let mut pos = at.pos;
    if at.target == 0 {
        // Method: a non-empty token, then a space.
        loop {
            match buf.get(pos) {
                None => {
                    #[cfg(test)]
                    count_examined(pos - at.pos);
                    at.pos = pos;
                    return None;
                }
                Some(b' ') if pos > 0 => break,
                Some(&b) if is_tchar(b) => pos += 1,
                Some(_) => return Some(Detection::Opaque),
            }
        }
        pos += 1;
        at.target = pos;
    }
    // Request target: visible bytes, non-empty.
    let start = at.target;
    while let Some(&b) = buf.get(pos) {
        if b == b' ' {
            break;
        }
        if b <= 0x20 || b == 0x7f {
            return Some(Detection::Opaque);
        }
        pos += 1;
    }
    #[cfg(test)]
    count_examined(pos - at.pos);
    at.pos = pos;
    if pos == start && pos < buf.len() {
        return Some(Detection::Opaque);
    }
    if pos == buf.len() {
        return None;
    }
    pos += 1;
    // `HTTP/1.0\r\n` or `HTTP/1.1\r\n`.
    let rest = &buf[pos..];
    for (i, &want) in b"HTTP/1.".iter().enumerate() {
        match rest.get(i) {
            None => return None,
            Some(&b) if b == want => {}
            Some(_) => return Some(Detection::Opaque),
        }
    }
    match rest.get(7) {
        None => return None,
        Some(b'0' | b'1') => {}
        Some(_) => return Some(Detection::Opaque),
    }
    match rest.get(8) {
        None => None,
        Some(b'\r') => match rest.get(9) {
            None => None,
            Some(b'\n') => Some(Detection::Http1),
            Some(_) => Some(Detection::Opaque),
        },
        Some(_) => Some(Detection::Opaque),
    }
}

/// Whether [`tls::parse_client_hello`] can give more than `NeedMore` for `buf`: a record
/// header it refuses, or handshake bytes that are not a ClientHello or hold all of it. Each
/// record header is read once and each payload byte is passed once.
fn hello_ready(buf: &[u8], at: &mut Detector) -> bool {
    loop {
        if at.left == 0 {
            let Some(header) = buf.get(at.record..at.record + 5) else {
                return false;
            };
            #[cfg(test)]
            count_examined(5);
            let len = usize::from(u16::from_be_bytes([header[3], header[4]]));
            let bad = if at.record == 0 {
                header[0] != 0x16 || header[1] != 3 || header[2] > 4 || len == 0 || len > 1 << 14
            } else {
                header[0] != 0x16
            };
            if bad {
                return true;
            }
            at.record += 5;
            at.left = len;
            continue;
        }
        let end = (at.record + at.left).min(buf.len());
        if end == at.record {
            return false;
        }
        let fill = buf[at.record..end]
            .iter()
            .take(4usize.saturating_sub(at.handshake));
        for (i, &b) in fill.enumerate() {
            #[cfg(test)]
            count_examined(1);
            at.head[at.handshake + i] = b;
        }
        at.handshake += end - at.record;
        at.left -= end - at.record;
        at.record = end;
        if at.handshake >= 4 {
            let head = at.head;
            let want =
                4 + (usize::from(head[1]) << 16 | usize::from(head[2]) << 8 | usize::from(head[3]));
            if head[0] != 1 || at.handshake >= want {
                return true;
            }
        }
    }
}

/// RFC 9110 `tchar`.
fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// A TLS ClientHello, possibly split over several handshake records. `None` means more bytes
/// are needed.
fn detect_tls(buf: &[u8]) -> Option<Detection> {
    #[cfg(test)]
    count_examined(buf.len());
    match tls::parse_client_hello(buf) {
        tls::Parsed::NeedMore => None,
        tls::Parsed::NotTls => Some(Detection::Opaque),
        tls::Parsed::Hello(hello) => Some(Detection::Tls { sni: hello.sni }),
    }
}

#[cfg(test)]
thread_local! {
    static EXAMINED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Test counter of the bytes detection examines (PRX-34).
#[cfg(test)]
fn count_examined(n: usize) {
    EXAMINED.with(|e| e.set(e.get() + n as u64));
}

/// The bytes examined on this thread since the last call.
#[cfg(test)]
fn take_examined() -> u64 {
    EXAMINED.with(|e| e.replace(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn tls_sni(name: &str) -> Vec<u8> {
        let host = name.as_bytes();
        let mut sni = Vec::new();
        sni.extend((host.len() as u16 + 3).to_be_bytes());
        sni.push(0);
        sni.extend((host.len() as u16).to_be_bytes());
        sni.extend(host);
        let mut ext = Vec::new();
        ext.extend(0u16.to_be_bytes());
        ext.extend((sni.len() as u16).to_be_bytes());
        ext.extend(sni);
        ext
    }

    fn client_hello(extensions: &[u8]) -> Vec<u8> {
        let mut body = vec![3, 3];
        body.extend([7u8; 32]);
        body.push(0);
        body.extend(2u16.to_be_bytes());
        body.extend([0x13, 0x01]);
        body.extend([1, 0]);
        body.extend((extensions.len() as u16).to_be_bytes());
        body.extend(extensions);
        let mut hs = vec![1];
        hs.extend(&(body.len() as u32).to_be_bytes()[1..]);
        hs.extend(body);
        hs
    }

    fn record(fragment: &[u8]) -> Vec<u8> {
        let mut r = vec![0x16, 3, 1];
        r.extend((fragment.len() as u16).to_be_bytes());
        r.extend(fragment);
        r
    }

    fn sni_of(name: &str) -> Detection {
        Detection::Tls {
            sni: Some(name.to_string()),
        }
    }

    #[test]
    fn prx_01_empty_needs_more() {
        assert_eq!(detect(b""), Detection::NeedMore);
    }

    #[test]
    fn prx_01_client_hello_with_sni() {
        let buf = record(&client_hello(&tls_sni("example.com")));
        assert_eq!(detect(&buf), sni_of("example.com"));
    }

    #[test]
    fn prx_01_client_hello_without_sni() {
        let buf = record(&client_hello(&[0, 10, 0, 2, 0, 0]));
        assert_eq!(detect(&buf), Detection::Tls { sni: None });
        let buf = record(&client_hello(&[]));
        assert_eq!(detect(&buf), Detection::Tls { sni: None });
    }

    #[test]
    fn prx_01_split_client_hello_needs_more_until_complete() {
        let buf = record(&client_hello(&tls_sni("split.example.org")));
        for n in 0..buf.len() {
            assert_eq!(detect(&buf[..n]), Detection::NeedMore, "prefix {n}");
        }
        assert_eq!(detect(&buf), sni_of("split.example.org"));
    }

    #[test]
    fn prx_01_client_hello_over_several_records() {
        let hello = client_hello(&tls_sni("multi.example.org"));
        let (a, rest) = hello.split_at(10);
        let (b, c) = rest.split_at(20);
        let mut buf = record(a);
        buf.extend(record(b));
        assert_eq!(detect(&buf), Detection::NeedMore);
        buf.extend(record(c));
        assert_eq!(detect(&buf[..buf.len() - 1]), Detection::NeedMore);
        assert_eq!(detect(&buf), sni_of("multi.example.org"));
    }

    #[test]
    fn prx_01_tls_garbage_after_record_header() {
        // Not a ClientHello handshake message.
        assert_eq!(detect(&record(&[2, 0, 0, 1, 0])), Detection::Opaque);
        // Truncated hello inside a complete record.
        assert_eq!(
            detect(&record(&[1, 0, 0, 4, 3, 3, 0, 0])),
            Detection::Tls { sni: None }
        );
        // Not TLS: bad version.
        assert_eq!(detect(&[0x16, 9, 9, 0, 5, 1]), Detection::Opaque);
    }

    #[test]
    fn prx_01_http1_request_lines() {
        for line in [
            &b"GET / HTTP/1.1\r\n"[..],
            b"POST /a?b=c HTTP/1.0\r\nHost: x\r\n",
            b"OPTIONS * HTTP/1.1\r\n",
            b"CONNECT example.com:443 HTTP/1.1\r\n",
            b"PURGE /cache HTTP/1.1\r\n",
            b"M-SEARCH * HTTP/1.1\r\n",
            b"PUT /x HTTP/1.1\r\n",
        ] {
            assert_eq!(detect(line), Detection::Http1, "{line:?}");
        }
    }

    #[test]
    fn prx_01_http1_partial_needs_more() {
        let line = b"DELETE /some/path HTTP/1.1\r\n";
        for n in 1..line.len() {
            assert_eq!(detect(&line[..n]), Detection::NeedMore, "prefix {n}");
        }
        assert_eq!(detect(line), Detection::Http1);
    }

    #[test]
    fn prx_01_h2_preface() {
        assert_eq!(detect(H2_PREFACE), Detection::H2);
        let mut more = H2_PREFACE.to_vec();
        more.extend([0, 0, 0, 4, 0, 0, 0, 0, 0, 0]);
        assert_eq!(detect(&more), Detection::H2);
        for n in 1..24 {
            assert_eq!(detect(&H2_PREFACE[..n]), Detection::NeedMore, "prefix {n}");
        }
    }

    #[test]
    fn prx_01_near_preface_is_not_h2() {
        assert_eq!(detect(b"PRI * HTTP/2.0\r\n\r\nSX"), Detection::Opaque);
    }

    #[test]
    fn prx_01_opaque_at_once() {
        for first in [
            &b"\x00"[..],
            b"\x05\x01",
            b"\xff",
            b" GET",
            b"\r\n",
            b"{\"a\":1}",
            b"\x17\x03\x03",
        ] {
            assert_eq!(detect(first), Detection::Opaque, "{first:?}");
        }
        assert_eq!(detect(b"SSH-2.0-OpenSSH_9.6\r\n"), Detection::Opaque);
        assert_eq!(detect(b"GET  / HTTP/1.1\r\n"), Detection::Opaque);
        // An empty request target is refused even when the version follows at once.
        assert_eq!(detect(b"GET  HTTP/1.1\r\n"), Detection::Opaque);
        assert_eq!(detect(b"GET / HTTP/2.0\r\n"), Detection::Opaque);
        assert_eq!(detect(b"GET / FTP/1.1\r\n"), Detection::Opaque);
    }

    #[test]
    fn prx_01_limit_without_decision() {
        let mut buf = b"GET /".to_vec();
        buf.resize(DETECT_LIMIT - 1, b'a');
        assert_eq!(detect(&buf), Detection::NeedMore);
        buf.push(b'a');
        assert_eq!(detect(&buf), Detection::Opaque);

        let mut tls = vec![0x16, 3, 1, 0x3f, 0xff, 1, 0, 0x3f, 0xfb];
        tls.resize(DETECT_LIMIT - 1, 0);
        assert_eq!(detect(&tls), Detection::NeedMore);
        tls.push(0);
        assert_eq!(detect(&tls), Detection::Tls { sni: None });
    }

    proptest! {
        #[test]
        fn prx_01_never_panics(buf in proptest::collection::vec(any::<u8>(), 0..300)) {
            let _ = detect(&buf);
        }

        #[test]
        fn prx_01_never_panics_tls_shaped(
            tail in proptest::collection::vec(any::<u8>(), 0..300),
            len in 0u16..400,
        ) {
            let mut buf = vec![0x16, 3, 1];
            buf.extend(len.to_be_bytes());
            buf.extend(tail);
            let _ = detect(&buf);
        }

        #[test]
        fn prx_01_prefixes_of_a_hello_never_decide_early(cut in 0usize..1000) {
            let buf = record(&client_hello(&tls_sni("prop.example.org")));
            let cut = cut.min(buf.len() - 1);
            prop_assert_eq!(detect(&buf[..cut]), Detection::NeedMore);
        }

        /// Arbitrary bytes, cut into reads of 1 to 8 bytes (PRX-34).
        #[test]
        fn prx_34_a_detector_answers_as_detect_after_each_read_for_any_bytes(
            input in proptest::collection::vec(any::<u8>(), 0..300),
            cuts in proptest::collection::vec(1usize..9, 1..20),
        ) {
            assert_same_after_each_read(&input, &cuts)?;
        }

        /// Request lines and near misses: a known start, then bytes of the request line.
        #[test]
        fn prx_34_a_detector_answers_as_detect_after_each_read_for_request_lines(
            start in proptest::sample::select(vec![
                &b""[..], b"GET ", b"GET /a HTTP/1.", b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r",
                b"PRI * HTTP/2.0\r\n", b"M-SEARCH * HTTP/1.1",
            ]),
            tail in proptest::collection::vec(
                proptest::sample::select(b"GET /aHTP1.0\r\n *\x7f\x16".to_vec()), 0..60),
            cuts in proptest::collection::vec(1usize..9, 1..20),
        ) {
            let mut input = start.to_vec();
            input.extend(tail);
            assert_same_after_each_read(&input, &cuts)?;
        }

        /// A ClientHello in records of arbitrary sizes, with one byte changed or not.
        #[test]
        fn prx_34_a_detector_answers_as_detect_after_each_read_for_client_hellos(
            sizes in proptest::collection::vec(1usize..40, 1..80),
            change in proptest::option::of((0usize..400, any::<u8>())),
            cuts in proptest::collection::vec(1usize..9, 1..20),
        ) {
            let hello = client_hello(&tls_sni("prop.example.org"));
            let mut input = Vec::new();
            let mut rest = &hello[..];
            for size in sizes.iter().cycle() {
                if rest.is_empty() {
                    break;
                }
                let (a, b) = rest.split_at((*size).min(rest.len()));
                input.extend(record(a));
                rest = b;
            }
            if let Some((at, byte)) = change {
                let at = at % input.len();
                input[at] = byte;
            }
            assert_same_after_each_read(&input, &cuts)?;
        }
    }

    /// The answer for a TLS record before PRX-34: the ClientHello parse of all the bytes.
    fn tls_whole(buf: &[u8]) -> Detection {
        match tls::parse_client_hello(buf) {
            tls::Parsed::NeedMore if buf.len() >= DETECT_LIMIT => Detection::Tls { sni: None },
            tls::Parsed::NeedMore => Detection::NeedMore,
            tls::Parsed::NotTls => Detection::Opaque,
            tls::Parsed::Hello(hello) => Detection::Tls { sni: hello.sni },
        }
    }

    /// Feeds `input` to one `Detector` in reads of the sizes of `cuts`, in turn, and checks
    /// after each read that it answers as `detect` does for the bytes read so far, and for a
    /// TLS record as the ClientHello parse of these bytes.
    fn assert_same_after_each_read(input: &[u8], cuts: &[usize]) -> Result<(), TestCaseError> {
        let mut detector = Detector::default();
        let mut read = 0;
        for cut in cuts.iter().cycle() {
            if read == input.len() {
                break;
            }
            read = (read + cut).min(input.len());
            let bytes = &input[..read];
            let answer = detector.detect(bytes);
            prop_assert_eq!(&answer, &detect(bytes), "after {} bytes", read);
            if input[0] == 0x16 {
                prop_assert_eq!(&answer, &tls_whole(bytes), "after {} bytes", read);
            }
        }
        Ok(())
    }

    /// Each byte of a request line, of the HTTP/2 preface and of a ClientHello in records of
    /// 1, 2, 3 … bytes changed in turn to a few values: the answer after each read of 1 and of
    /// 3 bytes is the answer of `detect` (PRX-34).
    #[test]
    fn prx_34_a_detector_answers_as_detect_for_each_one_byte_change() {
        let hello = client_hello(&tls_sni("change.example.org"));
        let mut records = Vec::new();
        let mut rest = &hello[..];
        for size in 1.. {
            if rest.is_empty() {
                break;
            }
            let (a, b) = rest.split_at(size.min(rest.len()));
            records.extend(record(a));
            rest = b;
        }
        let inputs = [
            b"GET /a HTTP/1.1\r\nHost: a\r\n".to_vec(),
            H2_PREFACE.to_vec(),
            records,
        ];
        for input in inputs {
            for at in 0..input.len() {
                for byte in [0, 1, 2, b' ', b'\r', 0x16, 0x17, 0xff] {
                    let mut changed = input.clone();
                    changed[at] = byte;
                    for cut in [1, 3] {
                        assert_same_after_each_read(&changed, &[cut]).unwrap();
                    }
                }
            }
        }
    }

    /// A head cut at every offset, then read 1, 2 or 3 bytes at a time: `head_ended`, kept over
    /// the reads, is first true at the read that holds the last byte. A head that ends with a
    /// bare `\n\n` never sets it.
    #[test]
    fn prx_34_head_ended_finds_an_end_cut_over_reads_at_every_offset() {
        let head = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n";
        for first in 1..=head.len() {
            for size in 1..=3 {
                let mut old = 0;
                let mut read = first;
                let mut ended = false;
                loop {
                    assert!(
                        !ended,
                        "ended before byte {read} (first {first}, size {size})"
                    );
                    ended |= head_ended(&head[..read], old);
                    if read == head.len() {
                        break;
                    }
                    old = read;
                    read = (read + size).min(head.len());
                }
                assert!(ended, "not ended (first {first}, size {size})");
            }
        }
        let bare = b"GET / HTTP/1.1\nHost: a\n\n";
        assert!((1..=bare.len()).all(|n| !head_ended(&bare[..n], n - 1)));
    }

    /// Feeds all of `input` to one `Detector` one byte per read and checks after each read
    /// that it has examined at most 8 bytes per byte read so far (PRX-34), and that a final
    /// answer does not change. Returns the first answer that is not `NeedMore` and its read.
    fn detect_bytewise_within_bound(input: &[u8]) -> (Detection, usize) {
        let mut detector = Detector::default();
        take_examined();
        let mut examined = 0u64;
        let mut found = (Detection::NeedMore, 0);
        for k in 1..=input.len() {
            let answer = detector.detect(&input[..k]);
            examined += take_examined();
            assert!(
                examined <= 8 * k as u64,
                "{examined} bytes examined after {k} bytes read"
            );
            if found.0 == Detection::NeedMore {
                found = (answer, k);
            } else {
                assert_eq!(answer, found.0, "after {k} bytes");
            }
        }
        found
    }

    /// `input` with 200 more bytes, from `more` repeated.
    fn with_more(input: &[u8], more: &[u8]) -> Vec<u8> {
        let mut out = input.to_vec();
        out.extend(more.iter().cycle().take(200));
        out
    }

    #[test]
    fn prx_34_a_long_request_target_in_one_byte_reads_is_examined_in_linear_work() {
        let mut input = b"GET /".to_vec();
        input.resize(DETECT_LIMIT, b'a');
        assert_eq!(
            detect_bytewise_within_bound(&input),
            (Detection::Opaque, DETECT_LIMIT)
        );
        let mut line = input[..DETECT_LIMIT - 20].to_vec();
        line.extend(b" HTTP/1.1\r\n");
        assert_eq!(
            detect_bytewise_within_bound(&with_more(&line, b"Host: a\r\n")),
            (Detection::Http1, line.len())
        );
    }

    #[test]
    fn prx_34_a_long_method_in_one_byte_reads_is_examined_in_linear_work() {
        let input = vec![b'A'; DETECT_LIMIT];
        assert_eq!(
            detect_bytewise_within_bound(&input),
            (Detection::Opaque, DETECT_LIMIT)
        );
    }

    #[test]
    fn prx_34_a_client_hello_in_one_byte_records_is_examined_in_linear_work() {
        // A handshake header that announces almost 16 KiB: still incomplete at the limit.
        let mut input = Vec::new();
        for byte in [1, 0, 0x3f, 0xfb].into_iter().chain(std::iter::repeat(7)) {
            if input.len() >= DETECT_LIMIT {
                break;
            }
            input.extend(record(&[byte]));
        }
        input.truncate(DETECT_LIMIT);
        assert_eq!(
            detect_bytewise_within_bound(&input),
            (Detection::Tls { sni: None }, DETECT_LIMIT)
        );
        // A whole ClientHello in 1-byte records, and in one record, then another record.
        let hello = client_hello(&tls_sni("bytes.example.org"));
        let more = record(&[0; 20]);
        for input in [
            hello.iter().flat_map(|b| record(&[*b])).collect(),
            record(&hello),
        ] {
            assert_eq!(
                detect_bytewise_within_bound(&with_more(&input, &more)),
                (sni_of("bytes.example.org"), input.len())
            );
        }
    }
}
