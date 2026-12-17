//! Fuzz target for connection detection (spec PRX-34): the incremental `Detector` against the
//! one-shot `detect`, and for a TLS record against `tls::parse_client_hello`.
//!
//! The input is fed to one `Detector` in reads whose sizes come from the input itself: 1 to 8
//! bytes per read (1 to 61 once the buffer is over 2 KiB). After each read, over the buffer
//! read so far, cut at `DETECT_LIMIT`:
//!
//! 1. the `Detector` answers as `detect` does for the same bytes;
//! 2. when the buffer starts with a TLS record, it answers as the ClientHello parse says;
//! 3. a final answer (not `NeedMore`) never changes in the reads after it;
//! 4. the first final answer comes at the read where the one-shot answer first becomes final: over
//!    the bytes of the read before, `detect` (the parse for a TLS record) still says `NeedMore`
//!    (checked once, for the reads over 1 KiB).
//!
//! The sidecar never reads past `DETECT_LIMIT` for detection: a read that would cross it ends
//! there. The target then reads up to 64 bytes more, to check that a final answer is kept.

#![no_main]

use libfuzzer_sys::fuzz_target;
use mimic_core::proxy::tls::{Parsed, parse_client_hello};
use mimic_core::proxy::{DETECT_LIMIT, Detection, Detector, detect};

/// Bytes past `DETECT_LIMIT` the target feeds: a final answer must stay after the limit.
const PAST_LIMIT: usize = 64;

/// What `detect` answers for a buffer that starts with a TLS record, from the parse alone.
fn tls_whole(buf: &[u8]) -> Detection {
    match parse_client_hello(buf) {
        Parsed::NeedMore if buf.len() >= DETECT_LIMIT => Detection::Tls { sni: None },
        Parsed::NeedMore => Detection::NeedMore,
        Parsed::NotTls => Detection::Opaque,
        Parsed::Hello(hello) => Detection::Tls { sni: hello.sni },
    }
}

fuzz_target!(|input: &[u8]| {
    let input = &input[..input.len().min(DETECT_LIMIT + PAST_LIMIT)];
    let mut detector = Detector::default();
    let mut read = 0;
    let mut previous;
    let mut found: Option<Detection> = None;
    while read < input.len() {
        // The size of the read is taken from the next byte of the input.
        previous = read;
        let modulus = if read > 2048 { 61 } else { 8 };
        read = (read + 1 + usize::from(input[read]) % modulus).min(input.len());
        if read > DETECT_LIMIT && found.is_none() {
            read = DETECT_LIMIT;
        }
        let answer = detector.detect(&input[..read]);
        // Past the limit the answer is final: the bytes after it are not looked at.
        let buf = &input[..read.min(DETECT_LIMIT)];
        // Each one-shot call scans the whole buffer: it runs on short buffers and at the first final
        // answer only, so that reads of 1 byte over 16 KiB do not make the input take seconds.
        // The reads after the first final answer are held to it by property 3.
        if buf.len() <= 1024 || (answer != Detection::NeedMore && found.is_none()) {
            assert_eq!(
                answer,
                detect(buf),
                "detector and detect differ after {read} bytes"
            );
            if buf[0] == 0x16 {
                assert_eq!(
                    answer,
                    tls_whole(buf),
                    "detector and ClientHello parse differ after {read} bytes"
                );
            }
        }
        if previous > 1024 && answer != Detection::NeedMore && found.is_none() {
            // A TLS record is checked against the parse, which does not share the `Detector` code.
            let before = &input[..previous];
            assert_eq!(
                if before[0] == 0x16 { tls_whole(before) } else { detect(before) },
                Detection::NeedMore,
                "detector answered late: the one-shot answer is final after {previous} bytes"
            );
        }
        match &found {
            Some(first) => assert_eq!(&answer, first, "final answer changed after {read} bytes"),
            None if answer != Detection::NeedMore => found = Some(answer),
            None => {}
        }
    }
});
