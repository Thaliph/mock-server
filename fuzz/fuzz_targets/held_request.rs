//! Fuzz target for the reader of a held request head and the readers of a refusal head (spec
//! ADM-36, ADM-35).
//!
//! The first byte holds flags (bit 0: the status of the answer is 503, bit 1: the expected
//! address is IPv6), the second seeds the sizes of the reads, the rest is the input. For the
//! input as a request head:
//!
//! 1. `held_request` never panics;
//! 2. a `framing` with no body or `Length(n)` ends the request where the codec ends it: a codec
//!    that reads one request at a time, fed the head, `n` body bytes and a next request, uses
//!    exactly `end + n` bytes in its first call, ends the request and reports no `Unframed`.
//!    Over 1 MiB, the head and 1 MiB of body: all used, the request not ended, no `Unframed`;
//! 3. `held_request` gives a `framing` exactly when the codec frames the head;
//! 4. a `HeldScan` fed the input in reads of any sizes says what `held_request` says.
//!
//! For the input as the fields of an answer (one `name: value` per line), the refusal readers
//! never panic, and `classify` trusts an inbound refusal only when it has every field of one.

#![no_main]

use std::net::SocketAddr;

use libfuzzer_sys::fuzz_target;
use mimic_core::load::answer::{Answer, Expected, MARKER, classify};
use mimic_core::mesh::reason::Reason;
use mimic_core::mesh::refusal::{Origin, origin, refusal_head};
use mimic_core::proxy::http1::{Codec, Event, HeadState, HeldScan, RequestBody, held_request};

/// The request after the refused one, as a kept connection gets it.
const NEXT: &[u8] = b"GET / HTTP/1.1\r\n\r\n";
/// Most body bytes property 2 sends.
const BODY_LIMIT: u64 = 1 << 20;
const POD: &str = "p-1";

/// Whether a codec that reads one request at a time frames the head at the start of `bytes`.
fn codec_frames(bytes: &[u8]) -> bool {
    let mut codec = Codec::new().one_request_at_a_time();
    let (_, events) = codec.client_bytes_limited(bytes);
    events.iter().any(|e| matches!(e, Event::Request(_)))
        && !events.iter().any(|e| matches!(e, Event::Unframed(_)))
}

fn check_head(input: &[u8], mut seed: u8) {
    let held = held_request(input);
    let head_bytes = match held.state {
        HeadState::Whole(end) => &input[..end],
        HeadState::Open | HeadState::Unframed => input,
    };
    assert_eq!(
        held.framing.is_some(),
        codec_frames(head_bytes),
        "framed as the codec frames it"
    );
    if let Some(framing) = &held.framing {
        assert_eq!(held.state, HeadState::Whole(framing.end));
        let n = match framing.body {
            RequestBody::None => Some(0),
            RequestBody::Length(n) => Some(n),
            RequestBody::Chunked => None,
        };
        if let Some(n) = n {
            // A larger body is cut at 1 MiB: the request is then not over.
            let sent = usize::try_from(n.min(BODY_LIMIT)).expect("at most 1 MiB");
            let mut wire = input[..framing.end].to_vec();
            wire.resize(framing.end + sent, b'x');
            if n <= BODY_LIMIT {
                wire.extend_from_slice(NEXT);
            }
            let mut codec = Codec::new().one_request_at_a_time();
            let (used, events) = codec.client_bytes_limited(&wire);
            assert_eq!(used, framing.end + sent, "the request uses end + n bytes");
            assert_eq!(
                events.iter().any(|e| matches!(e, Event::RequestEnd { .. })),
                n <= BODY_LIMIT,
                "the request ends after n bytes"
            );
            assert!(
                !events.iter().any(|e| matches!(e, Event::Unframed(_))),
                "no unframed"
            );
        }
    }
    // The same head, read by the hold in reads of any sizes.
    let mut scan = HeldScan::new();
    let mut at = 0;
    while at < input.len() {
        seed = seed.wrapping_mul(97).wrapping_add(13);
        at = (at + usize::from(seed % 23) + 1).min(input.len());
        if scan.feed(&input[..at]) != HeadState::Open {
            break;
        }
    }
    scan.feed(input);
    assert_eq!(scan.request(), held, "the reads do not change the head");
}

/// `name: value` per line; a line without a colon is a name without a value.
fn fields(input: &[u8]) -> Vec<(&[u8], &[u8])> {
    input
        .split(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .map(|line| match line.iter().position(|&b| b == b':') {
            Some(colon) => (&line[..colon], line[colon + 1..].trim_ascii()),
            None => (line, &b""[..]),
        })
        .collect()
}

fn only<'a>(fields: &[(&[u8], &'a [u8])], name: &str) -> Option<&'a [u8]> {
    let mut values = fields
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))
        .map(|&(_, v)| v);
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

fn check_answer(input: &[u8], status: u16, addr: SocketAddr) {
    let fields = fields(input);
    for &(_, value) in &fields {
        if let Some(Origin::Pod(name)) = origin(value) {
            assert_eq!([&b"inbound; pod="[..], name].concat(), value);
        }
    }
    if let Some(head) = refusal_head(status, fields.iter().copied()) {
        assert_eq!(status, 503);
        assert!(Reason::trusted_inbound().contains(&head.reason));
        let _ = head.displays(addr);
    }
    let expected = Expected { pod: POD, addr };
    if let Answer::Inbound(_) = classify(status, fields.iter().copied(), &expected) {
        assert_eq!(status, 503);
        assert!(
            !fields
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case(MARKER.as_bytes())),
            "no load marker"
        );
        let error = only(&fields, "x-mimic-error").expect("one x-mimic-error");
        let reason = Reason::parse(error).expect("a reason");
        assert!(Reason::trusted_inbound().contains(&reason));
        assert_eq!(
            only(&fields, "x-mimic-origin"),
            Some(format!("inbound; pod={POD}").as_bytes())
        );
        assert_eq!(
            only(&fields, "x-mimic-endpoint"),
            Some(addr.to_string().as_bytes())
        );
    }
}

fuzz_target!(|data: &[u8]| {
    let [flags, seed, input @ ..] = data else {
        return;
    };
    check_head(input, *seed);
    let status = if flags & 1 == 1 {
        503
    } else {
        u16::from(*seed) + 100
    };
    let addr: SocketAddr = if flags & 2 == 2 {
        "[fd00::7]:8080".parse().expect("an address")
    } else {
        "10.0.0.7:8080".parse().expect("an address")
    };
    check_answer(input, status, addr);
});
