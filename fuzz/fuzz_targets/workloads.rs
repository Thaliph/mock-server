//! Fuzz target for the workloads file of local mode (spec DCP-04, §7.12).
//!
//! The input is read two ways:
//!
//! 1. as text, by `WorkloadsFile::from_json`: arbitrary bytes never panic, an error is in the
//!    bounds of §7.12, and the items of a file it accepts write and read back equal;
//! 2. as writes over a valid file (every three bytes: two of position, one of value), which
//!    goes through the same path.

#![no_main]

use std::fmt::Write;

use libfuzzer_sys::fuzz_target;
use mimic_core::local::{MAX_ITEMS, Refusal, WorkloadsFile};

/// The size limit of the controller: 1 MiB.
const MAX: usize = 1 << 20;

/// A valid file: the output of `kubectl get mimicworkloads -o json` with each key of `spec`.
const SEED: &str = include_str!("../seeds/workloads/file");

/// The items of `file` as a workloads file.
fn write(file: &WorkloadsFile) -> String {
    let mut out = String::from("{\"items\":[");
    for (i, item) in file.items.iter().enumerate() {
        let comma = if i == 0 { "" } else { "," };
        write!(
            out,
            "{comma}{{\"apiVersion\":\"mimic.platform.io/v1alpha1\",\"kind\":\"MimicWorkload\",\
             \"metadata\":{{\"name\":\"{}\"}},\"spec\":{}}}",
            item.name, item.spec
        )
        .expect("a String takes any text");
    }
    out.push_str("]}");
    out
}

fn read_back(text: &str) {
    match WorkloadsFile::from_json(text, MAX) {
        Ok(file) => {
            assert!(file.items.len() <= MAX_ITEMS, "the items are bounded");
            let back = WorkloadsFile::from_json(&write(&file), usize::MAX);
            assert!(back == Ok(file), "a written file reads back equal");
        }
        Err(Refusal::TooLarge) => assert!(text.len() > MAX, "only a long text is too large"),
        Err(Refusal::Invalid { item, field }) => {
            assert!(item.is_none_or(|i| i < MAX_ITEMS), "the index is bounded");
            let field = field.unwrap_or_default();
            assert!(field.chars().count() <= 128, "the path is cut");
            assert!(
                !field.chars().any(char::is_control),
                "the path is safe to print"
            );
        }
    }
}

fuzz_target!(|data: &[u8]| {
    read_back(&String::from_utf8_lossy(data));
    let mut bytes = SEED.as_bytes().to_vec();
    for write in data.chunks_exact(3) {
        if let Some(at) = usize::from(write[0])
            .checked_mul(256)
            .and_then(|n| n.checked_add(usize::from(write[1])))
            .and_then(|n| n.checked_rem(bytes.len()))
        {
            bytes[at] = write[2];
        }
    }
    read_back(&String::from_utf8_lossy(&bytes));
});
