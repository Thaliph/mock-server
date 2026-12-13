//! GRP-52 (#462): a schema at the bounds of §6.5 holds at most 4 MiB, and its build allocates at
//! most 5 MiB at its peak. One test per binary: `dhat` allows one profiler at a time.

use mimic_core::grpc::reflection::MAX_FILES;
use mimic_core::grpc::schema::{MAX_METHODS, MAX_NAME_LEN, Schema};

mod common;

use common::proto::{field, file_proto, message, method, service};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

/// A name of `MAX_NAME_LEN` bytes that starts with `prefix`.
fn name(prefix: &str) -> String {
    format!("{prefix}{}", "x".repeat(MAX_NAME_LEN - prefix.len()))
}

/// 256 files, each with its package, 1 service of 4 methods and 8 messages of 4 fields: 1024
/// methods, 2048 messages, 8192 fields, every name 128 bytes, every type referenced.
fn at_the_bounds() -> Vec<Vec<u8>> {
    let methods_per_file = MAX_METHODS / MAX_FILES;
    (0..MAX_FILES)
        .map(|f| {
            let package = name(&format!("p{f}"));
            let types: Vec<String> = (0..8).map(|m| name(&format!("M{m}"))).collect();
            let reference = |m: usize| format!(".{package}.{}", types[m % 8]);
            let messages: Vec<Vec<u8>> = (0..8)
                .map(|m| {
                    let fields: Vec<Vec<u8>> = (0..4)
                        .map(|i| {
                            let number = u32::try_from(i + 1).expect("small");
                            let to = reference(m + i);
                            field(&name(&format!("f{i}_")), number, Some(11), Some(&to))
                        })
                        .collect();
                    message(&types[m], &fields, &[])
                })
                .collect();
            let methods: Vec<Vec<u8>> = (0..methods_per_file)
                .map(|m| method(&name(&format!("R{m}")), &reference(m), &reference(m + 1)))
                .collect();
            file_proto(
                &name(&format!("file{f}")),
                &package,
                &messages,
                &[service(&name("S"), &methods)],
            )
        })
        .collect()
}

#[test]
fn grp_52_a_schema_at_the_bounds_fits_4_mib() {
    let files = at_the_bounds();
    let _profiler = dhat::Profiler::builder().testing().build();
    let schema = Schema::read(files.iter().map(Vec::as_slice)).expect("the bounds are read");
    let stats = dhat::HeapStats::get();
    eprintln!("GRP52 kept={} peak={}", stats.curr_bytes, stats.max_bytes);
    assert_eq!(
        (schema.services(), schema.messages(), schema.fields()),
        (256, 2048, 8192)
    );
    assert!(
        stats.curr_bytes <= 4 << 20,
        "kept {} bytes",
        stats.curr_bytes
    );
    assert!(stats.max_bytes <= 5 << 20, "peak {} bytes", stats.max_bytes);
}
