//! GRP-09 (#685): adversarial payloads, the shapes that allocate the most for their size, stay
//! under the worst-case allocation bound of the decoder.

use mimic_core::grpc::wire::{MAX_FIELDS, Message};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

/// The GRP-09 bound on what `Message::decode` allocates, as a multiple of the input: a field
/// costs 40 B, 72 B when length-delimited, plus the bytes of a string, and owns 2 bytes or more.
const BOUND: u64 = 36;

fn var(number: u8, v: u8) -> Vec<u8> {
    vec![number << 3, v]
}

/// A length-delimited field whose payload is shorter than 128 bytes.
fn len(number: u8, payload: &[u8]) -> Vec<u8> {
    [&[number << 3 | 2, payload.len() as u8][..], payload].concat()
}

/// `levels` nested one-field payloads, the innermost one empty.
fn chain(levels: usize) -> Vec<u8> {
    (0..levels).fold(Vec::new(), |inner, _| len(1, &inner))
}

/// `levels` nested payloads of `width` varint fields each, the next level last.
fn wide_levels(levels: usize, width: usize) -> Vec<u8> {
    (0..levels).fold(Vec::new(), |inner, _| {
        let fields = var(1, 0).repeat(width);
        if inner.is_empty() {
            return fields;
        }
        let mut out = fields;
        out.push(2 << 3 | 2);
        let mut n = inner.len();
        while n >= 0x80 {
            out.push((n & 0x7f) as u8 | 0x80);
            n >>= 7;
        }
        out.push(n as u8);
        out.extend(inner);
        out
    })
}

#[test]
fn grp_09_adversarial_payloads_allocate_at_most_36_times_their_size() {
    let shapes = [
        ("4096 varints", var(1, 0).repeat(MAX_FIELDS)),
        ("4096 empty values", len(1, b"").repeat(MAX_FIELDS)),
        ("4096 one-byte strings", len(1, b"a").repeat(MAX_FIELDS)),
        (
            "2048 one-field messages",
            len(1, &var(1, 0)).repeat(MAX_FIELDS / 2),
        ),
        ("132 chains of 31 levels", chain(31).repeat(MAX_FIELDS / 31)),
        ("31 levels of 128 varints", wide_levels(31, 128)),
        (
            "the seed of #682",
            include_bytes!("../../../fuzz/seeds/grpc/budget_order").to_vec(),
        ),
    ];
    let _profiler = dhat::Profiler::builder().testing().build();
    let mut worst = Vec::new();
    for (name, bytes) in &shapes {
        let before = dhat::HeapStats::get();
        let message = Message::decode(bytes).expect("decodes");
        let allocated = dhat::HeapStats::get().total_bytes - before.total_bytes;
        drop(message);
        let size = bytes.len() as u64;
        eprintln!(
            "{name}: {size} B, {allocated} B allocated, {:.1}x",
            allocated as f64 / size as f64
        );
        if allocated > BOUND * size {
            worst.push(format!("{name}: {allocated} B for {size} B"));
        }
    }
    assert!(worst.is_empty(), "over {BOUND} times the input: {worst:?}");
}
