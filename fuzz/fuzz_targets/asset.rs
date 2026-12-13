//! Fuzz target for the asset file (spec AEX-01, §7.5).
//!
//! The input is read two ways:
//!
//! 1. as text, by `AssetFile::from_json`: arbitrary bytes never panic, and a file it accepts
//!    writes and reads back byte for byte;
//! 2. as writes over a valid file (every three bytes: two of position, one of value), which
//!    goes through the same path.

#![no_main]

use libfuzzer_sys::fuzz_target;
use mimic_core::asset::AssetFile;

/// The cap of the import route at the default `MIMIC_SIDECAR_API_MAX_EGRESS`: 4 MiB plus 64 KiB.
const MAX: usize = (4 << 20) + (64 << 10);

/// A valid file: a format 2 set with an HTTP and a gRPC sample, and a full `source`.
const SEED: &str = include_str!("../seeds/asset/file");

fn read_back(text: &str) {
    let Ok(file) = AssetFile::from_json(text, MAX) else {
        return;
    };
    let written = AssetFile::to_json(file.bytes.as_bytes(), &file.source);
    let written = std::str::from_utf8(&written).expect("a file is UTF-8");
    match AssetFile::from_json(written, MAX) {
        Ok(back) => {
            assert_eq!(back, file);
            let again = AssetFile::to_json(back.bytes.as_bytes(), &back.source);
            assert_eq!(again, written.as_bytes());
        }
        Err(e) => panic!("a written file is refused: {}", e.reason()),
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
