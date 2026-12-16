//! Fuzz target for connection detection (spec PRX-34): the incremental `Detector` against the
//! one-shot `detect`, and for a TLS record against `tls::parse_client_hello`.
//!
//! The input is fed to one `Detector` in reads whose sizes come from the input itself: 1 to 8
//! bytes per read (1 to 61 once the buffer is over 2 KiB). After each read, over the buffer
//! read so far:
//!
//! 1. the `Detector` answers as `detect` does for the same bytes;
//! 2. when the buffer starts with a TLS record, it answers as the ClientHello parse says;
//! 3. a final answer (not `NeedMore`) never changes in the reads after it.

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
    let mut found: Option<Detection> = None;
    while read < input.len() {
        // The size of the read is taken from the next byte of the input.
        let modulus = if read > 2048 { 61 } else { 8 };
        read = (read + 1 + usize::from(input[read]) % modulus).min(input.len());
        let buf = &input[..read];
        let answer = detector.detect(buf);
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
        match &found {
            Some(first) => assert_eq!(&answer, first, "final answer changed after {read} bytes"),
            None if answer != Detection::NeedMore => found = Some(answer),
            None => {}
        }
    }
});
