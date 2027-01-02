//! Bounded read of a file whose kind and size the process does not control.

use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

/// The text of the file at `path`, of at most `max` bytes; `None` without a file. No error holds
/// content of the file.
pub(crate) fn read_regular(path: &Path, max: u64) -> Result<Option<String>, String> {
    let error = |e: std::io::Error| format!("cannot read: {}", e.kind());
    // A FIFO or a device would block the open or the read: only a regular file is read.
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err("not a regular file".to_string()),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(error(e)),
    }
    let file = fs::File::open(path).map_err(error)?;
    let mut text = String::new();
    // Bounded also when the file grows after the check.
    file.take(max + 1)
        .read_to_string(&mut text)
        .map_err(error)?;
    if text.len() as u64 > max {
        return Err("too large".to_string());
    }
    Ok(Some(text))
}
