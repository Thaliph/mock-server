//! GRP-09 (#693): on any payload up to `MAX_PAYLOAD`, random bytes or protobuf-like trees, a
//! decode that succeeds allocates at most 36 times the input. The fixed shapes live in
//! `grp_09_worst_case_allocation.rs`; this binary holds the only profiler, run on one thread.

use std::cell::Cell;

use mimic_core::grpc::wire::{MAX_PAYLOAD, Message};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestRng, TestRunner};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

/// The GRP-09 bound on what `Message::decode` allocates, as a multiple of the input.
const BOUND: u64 = 36;

fn push_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v & 0x7f) as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn field(number: u32, wire: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    push_varint(&mut out, u64::from(number) << 3 | u64::from(wire));
    out.extend_from_slice(body);
    out
}

fn len_field(number: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    push_varint(&mut body, payload.len() as u64);
    body.extend_from_slice(payload);
    field(number, 2, &body)
}

/// One field of any wire type; a length-delimited one holds bytes, often a valid string.
fn leaf() -> impl Strategy<Value = Vec<u8>> {
    let number = prop_oneof![1u32..16, 16u32..2048];
    prop_oneof![
        (number.clone(), any::<u64>()).prop_map(|(n, v)| {
            let mut body = Vec::new();
            push_varint(&mut body, v);
            field(n, 0, &body)
        }),
        (number.clone(), any::<u32>()).prop_map(|(n, v)| field(n, 5, &v.to_le_bytes())),
        (number.clone(), any::<u64>()).prop_map(|(n, v)| field(n, 1, &v.to_le_bytes())),
        (number.clone(), "[a-z ]{0,40}").prop_map(|(n, s)| len_field(n, s.as_bytes())),
        // The costliest field per byte: 2 bytes, 72 B, exactly 36 times.
        (1u32..16).prop_map(|n| len_field(n, b"")),
        (number, prop::collection::vec(any::<u8>(), 0..40)).prop_map(|(n, b)| len_field(n, &b)),
    ]
}

/// A payload built from fields, nested length-delimited payloads and repeats.
fn structured() -> impl Strategy<Value = Vec<u8>> {
    leaf().prop_recursive(40, 4096, 8, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 1..8).prop_map(|parts| parts.concat()),
            (1u32..16, inner.clone()).prop_map(|(n, p)| len_field(n, &p)),
            // A repeat keeps the payload within the bound the decoder reads.
            (inner, 1usize..3000)
                .prop_map(|(p, times)| { p.repeat(times.min(MAX_PAYLOAD / p.len().max(1))) }),
        ]
    })
}

fn random_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        8 => prop::collection::vec(any::<u8>(), 0..512),
        1 => prop::collection::vec(any::<u8>(), 0..=MAX_PAYLOAD),
    ]
}

#[test]
fn grp_09_decode_allocates_at_most_36_times_the_input_on_any_payload() {
    let _profiler = dhat::Profiler::builder().testing().build();
    let (decoded, worst) = (Cell::new(0u32), Cell::new(0f64));
    // A fixed seed: the same 3000 inputs on every run.
    let mut runner = TestRunner::new_with_rng(
        Config {
            cases: 3000,
            failure_persistence: None,
            ..Config::default()
        },
        TestRng::from_seed(RngAlgorithm::ChaCha, &[7; 32]),
    );
    let result = runner.run(
        &prop_oneof![3 => structured(), 1 => random_bytes()],
        |bytes: Vec<u8>| {
            let before = dhat::HeapStats::get().total_bytes;
            let message = Message::decode(&bytes);
            let allocated = dhat::HeapStats::get().total_bytes - before;
            if message.is_ok() {
                decoded.set(decoded.get() + 1);
                worst.set(
                    worst
                        .get()
                        .max(allocated as f64 / bytes.len().max(1) as f64),
                );
                prop_assert!(
                    allocated <= BOUND * bytes.len() as u64,
                    "{allocated} B allocated for {} B, {:.1}x: {bytes:?}",
                    bytes.len(),
                    allocated as f64 / bytes.len() as f64
                );
            }
            drop(message);
            Ok::<(), TestCaseError>(())
        },
    );
    let (decoded, worst) = (decoded.get(), worst.get());
    eprintln!("{decoded} of 3000 inputs decoded, worst ratio {worst:.4}x");
    if let Err(e) = result {
        panic!("{e}");
    }
    // With the seed above 1366 inputs decode; the floor leaves a margin for a change of the
    // strategy. The worst ratio of the seed is exactly 36 (an empty field of 2 bytes costs
    // 72 B): the run reaches the bound, so a decoder that allocates more fails it.
    assert!(
        decoded >= 1000,
        "only {decoded} inputs decode: the strategy tests too little"
    );
    assert!(
        worst >= BOUND as f64,
        "the worst ratio is {worst:.4}x: the run does not reach the bound"
    );
}
