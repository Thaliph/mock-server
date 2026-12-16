//! Fuzz target for the head reader of a mesh-routed HTTP/1 connection (spec MSH-66, §4.1
//! limits 1 and 8).
//!
//! The first byte says whether `Upgrade` heads leave (bit 0) and whether the reader is the strict
//! edge reader of the gateway, `Reader::edge()` (bit 1, GW-56); the second seeds the sizes of the
//! reads, the rest is what the client sends. The reader never panics; what it passes on is a
//! prefix of the input; with what it holds back (a stop) or still buffers (an incomplete head)
//! nothing is lost; and the verdict is the same whether the input arrives whole or in reads of
//! any sizes. The edge reader also holds a head that is refused whole (it passes no byte of it),
//! and a head that it passes has at most one `Host`, at most one `Content-Length` and no `#` or
//! `\` in the target before the query.

#![no_main]

use libfuzzer_sys::fuzz_target;
use mimic_core::mesh::head::{Reader, Stop};

struct Outcome {
    stop: Option<Stop>,
    pass: Vec<u8>,
    held: Vec<u8>,
    pending: usize,
}

fn run(input: &[u8], upgrades: bool, mut seed: u8, cut: bool, edge: bool) -> Outcome {
    let mut reader = if edge { Reader::edge() } else { Reader::new() };
    let mut pass = Vec::new();
    let mut stop = None;
    let mut rest = input;
    while !rest.is_empty() {
        let size = if cut {
            seed = seed.wrapping_mul(97).wrapping_add(13);
            usize::from(seed % 23) + 1
        } else {
            rest.len()
        };
        let (chunk, tail) = rest.split_at(size.min(rest.len()));
        rest = tail;
        stop = stop.or(reader.feed(chunk, upgrades, &mut pass));
    }
    Outcome {
        stop,
        pass,
        held: reader.held().to_vec(),
        pending: reader.pending(),
    }
}

/// The end of the first head: the first empty line, with CRLF or a bare LF.
fn first_head_end(input: &[u8]) -> Option<usize> {
    (0..input.len()).find_map(|i| {
        let rest = input[i..].strip_prefix(b"\n")?;
        let rest_len = rest.strip_prefix(b"\r").unwrap_or(rest);
        rest_len
            .starts_with(b"\n")
            .then(|| input.len() - rest_len.len() + 1)
    })
}

/// What the edge reader promises for a head that it passes (`strict_edge_refuse`).
fn assert_edge_head(head: &[u8]) {
    let mut lines = head.split(|&b| b == b'\n');
    let first = lines.next().unwrap_or_default();
    let first = first.strip_suffix(b"\r").unwrap_or(first);
    if let Some(target) = first.split(|&b| b == b' ').nth(1) {
        let path = target.split(|&b| b == b'?').next().unwrap_or_default();
        assert!(
            !path.contains(&b'#') && !path.contains(&b'\\'),
            "no # or \\ in the target"
        );
    }
    let (mut hosts, mut lengths) = (0, 0);
    for line in lines {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break;
        }
        let name = line.split(|&b| b == b':').next().unwrap_or_default();
        hosts += usize::from(name.trim_ascii().eq_ignore_ascii_case(b"host"));
        lengths += usize::from(name.trim_ascii().eq_ignore_ascii_case(b"content-length"));
    }
    assert!(hosts <= 1 && lengths <= 1, "one Host, one Content-Length");
}

fuzz_target!(|data: &[u8]| {
    let [flags, seed, input @ ..] = data else {
        return;
    };
    let upgrades = flags & 1 == 1;
    let edge = flags & 2 == 2;
    let whole = run(input, upgrades, *seed, false, edge);
    assert!(input.starts_with(&whole.pass), "what passes is a prefix");
    if whole.stop.is_some() {
        assert_eq!(whole.pending, 0);
        assert_eq!(
            &input[whole.pass.len()..],
            &whole.held[..],
            "nothing is lost"
        );
    } else {
        assert_eq!(
            whole.pass.len() + whole.pending,
            input.len(),
            "nothing is lost"
        );
    }
    let cut = run(input, upgrades, *seed, true, edge);
    assert_eq!(
        cut.stop, whole.stop,
        "the verdict does not depend on the reads"
    );
    assert_eq!(cut.pass, whole.pass);
    assert_eq!(cut.held, whole.held);
    assert_eq!(cut.pending, whole.pending);
    if edge && let Some(end) = first_head_end(input) {
        // The first head alone: refused, it passes no byte; passed, it keeps the edge rules.
        let head = &input[..end];
        let one = run(head, upgrades, *seed, false, true);
        if matches!(one.stop, Some(Stop::Refused { .. })) {
            assert!(one.pass.is_empty(), "a refused head passes no byte");
        } else if one.pass == head {
            assert_edge_head(head);
        }
    }
});
