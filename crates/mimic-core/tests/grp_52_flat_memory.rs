//! GRP-52 (#462): 1 MiB of descriptors made of messages of one field each is `too_large`, and
//! its read allocates at most 5 MiB at its peak. One test per binary: `dhat` allows one profiler
//! at a time.

use mimic_core::grpc::schema::{Schema, SchemaError};

mod common;

use common::proto::{field, file_proto, message};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[test]
fn grp_52_flat_descriptors_stop_early() {
    let one = field("a", 1, Some(9), None);
    let mut messages = Vec::new();
    let mut size = 0;
    while size < 1 << 20 {
        let declared = message(
            &format!("m{}", messages.len()),
            std::slice::from_ref(&one),
            &[],
        );
        size += declared.len() + 2;
        messages.push(declared);
    }
    let file = file_proto("a.proto", "p", &messages, &[]);
    drop(messages);
    assert!(file.len() >= 1 << 20);
    let _profiler = dhat::Profiler::builder().testing().build();
    let read = Schema::read([file.as_slice()]);
    let stats = dhat::HeapStats::get();
    eprintln!("GRP52 flat peak={}", stats.max_bytes);
    assert_eq!(read.err(), Some(SchemaError::TooLarge));
    assert!(stats.max_bytes <= 5 << 20, "peak {} bytes", stats.max_bytes);
}
