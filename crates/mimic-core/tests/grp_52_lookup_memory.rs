//! GRP-52 (#462): a lookup allocates at most 8 MiB at its peak on 1 MiB adversarial
//! reflection answers and sends at most 64 KiB per round. One test per binary: `dhat` allows
//! one profiler at a time.

use mimic_core::grpc::reflection::{
    Action, Answer, Lookup, MAX_RESPONSE_BYTES, ReflectionError, Response,
};

mod common;

use common::proto::{len, response_services};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn raw_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(0);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn ok(body: &[u8]) -> Answer<'_> {
    Answer {
        http_status: 200,
        grpc_status: Some("0"),
        body,
    }
}

fn empty_files_answer() -> Vec<u8> {
    // `FileDescriptorResponse`: repeated `file_descriptor_proto` (1) = empty (`0a 00`).
    let mut inner = Vec::with_capacity(MAX_RESPONSE_BYTES - 16);
    while inner.len() + 2 <= MAX_RESPONSE_BYTES - 16 {
        inner.extend_from_slice(&[0x0a, 0x00]);
    }
    let payload = len(4, &inner);
    let framed = raw_frame(&payload);
    assert!(framed.len() <= MAX_RESPONSE_BYTES);
    framed
}

fn empty_services_answer() -> Vec<u8> {
    // `ListServiceResponse`: repeated `service` (1) = empty `ServiceResponse` (`0a 02 0a 00`).
    let mut inner = Vec::with_capacity(MAX_RESPONSE_BYTES - 16);
    while inner.len() + 4 <= MAX_RESPONSE_BYTES - 16 {
        inner.extend_from_slice(&[0x0a, 0x02, 0x0a, 0x00]);
    }
    let payload = len(6, &inner);
    let framed = raw_frame(&payload);
    assert!(framed.len() <= MAX_RESPONSE_BYTES);
    framed
}

fn imports_storm_answer() -> Vec<u8> {
    // One `FileDescriptorProto` named `a.proto` with ~100k distinct 4-byte dependencies.
    let mut proto = len(1, b"a.proto");
    let mut i = 0u32;
    while proto.len() + 6 <= MAX_RESPONSE_BYTES - 32 {
        let name = [
            b'a' + ((i / (26 * 26 * 26)) % 26) as u8,
            b'a' + ((i / (26 * 26)) % 26) as u8,
            b'a' + ((i / 26) % 26) as u8,
            b'a' + (i % 26) as u8,
        ];
        proto.extend_from_slice(&[0x1a, 0x04]);
        proto.extend_from_slice(&name);
        i += 1;
    }
    let payload = len(4, &len(1, &proto));
    let framed = raw_frame(&payload);
    assert!(framed.len() <= MAX_RESPONSE_BYTES);
    framed
}

fn empty_frames_answer() -> Vec<u8> {
    let count = MAX_RESPONSE_BYTES / 5;
    let mut out = Vec::with_capacity(count * 5);
    for _ in 0..count {
        out.extend_from_slice(&[0, 0, 0, 0, 0]);
    }
    assert!(out.len() <= MAX_RESPONSE_BYTES);
    out
}

fn repeated_merge_answer(outer_field: u32, entry: &[u8], per_chunk: usize) -> Vec<u8> {
    let chunk = len(outer_field, &entry.repeat(per_chunk));
    let repeats = (MAX_RESPONSE_BYTES - 16) / chunk.len();
    let payload = chunk.repeat(repeats);
    let framed = raw_frame(&payload);
    assert!(framed.len() <= MAX_RESPONSE_BYTES);
    framed
}

#[test]
fn grp_52_lookup_adversarial_answers_stay_within_8_mib() {
    let listed = raw_frame(&response_services(&["pkg.A"]));
    let empty_files = empty_files_answer();
    let empty_services = empty_services_answer();
    let imports_storm = imports_storm_answer();
    let empty_frames = empty_frames_answer();
    let merge_files = repeated_merge_answer(4, &[0x0a, 0x00], 500);
    let merge_services = repeated_merge_answer(6, &[0x0a, 0x02, 0x0a, 0x00], 250);

    // Direct Response::decode rejects >1024 entries merged across repeated field 4 / 6.
    assert_eq!(
        Response::decode(&merge_files[5..]),
        Err(ReflectionError::TooLarge)
    );
    assert_eq!(
        Response::decode(&merge_services[5..]),
        Err(ReflectionError::TooLarge)
    );

    let _profiler = dhat::Profiler::builder().testing().build();

    // Case 1: 1 MiB of empty FileDescriptorProto entries.
    let mut lookup = Lookup::new();
    assert!(matches!(lookup.next(), Action::Send(_)));
    lookup.answer(ok(&listed));
    assert!(matches!(lookup.next(), Action::Send(_)));
    lookup.answer(ok(&empty_files));
    drop(lookup);

    // Case 2: 1 MiB of empty ServiceResponse entries.
    let mut lookup = Lookup::new();
    assert!(matches!(lookup.next(), Action::Send(_)));
    lookup.answer(ok(&empty_services));
    drop(lookup);

    // Case 3: 1 MiB FileDescriptorProto with ~100k distinct dependencies.
    let mut lookup = Lookup::new();
    assert!(matches!(lookup.next(), Action::Send(_)));
    lookup.answer(ok(&listed));
    assert!(matches!(lookup.next(), Action::Send(_)));
    lookup.answer(ok(&imports_storm));
    if let Action::Send(round) = lookup.next() {
        assert!(
            round.body.len() <= 64 * 1024,
            "round body {} bytes exceeds 64 KiB",
            round.body.len()
        );
    }
    drop(lookup);

    // Case 4: ~200k empty 5-byte gRPC frames.
    let mut lookup = Lookup::new();
    assert!(matches!(lookup.next(), Action::Send(_)));
    lookup.answer(ok(&empty_frames));
    drop(lookup);

    // Case 5: repeated field 4 & 6 merge inside one ServerReflectionResponse.
    let mut lookup = Lookup::new();
    assert!(matches!(lookup.next(), Action::Send(_)));
    lookup.answer(ok(&listed));
    assert!(matches!(lookup.next(), Action::Send(_)));
    lookup.answer(ok(&merge_files));
    drop(lookup);

    let mut lookup = Lookup::new();
    assert!(matches!(lookup.next(), Action::Send(_)));
    lookup.answer(ok(&merge_services));
    drop(lookup);

    let stats = dhat::HeapStats::get();
    eprintln!("GRP52 lookup peak={}", stats.max_bytes);
    assert!(stats.max_bytes <= 8 << 20, "peak {} bytes", stats.max_bytes);
}
