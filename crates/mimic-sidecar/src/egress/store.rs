//! The persisted egress snapshot, `<MIMIC_TRUST_DIR>/state/egress.json` (spec §7.7, #612):
//! written through a temporary file (`0600`) and a rename, read back bounded and validated
//! before listeners bind.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::SystemTime;

use mimic_core::discovery::egress::{EgressSet, Refusal};

/// Reads and validates `<MIMIC_TRUST_DIR>/state/egress.json` up to `max_bytes`, returning the set,
/// byte length and file modification time. `Ok(None)` when the file does not exist or persistence
/// is disabled (`path` empty).
pub(super) fn read(
    path: &Path,
    max_bytes: usize,
) -> Result<Option<(EgressSet, usize, SystemTime)>, String> {
    if path.as_os_str().is_empty() {
        return Ok(None);
    }
    // A FIFO or a device would block the open or the read: only a regular file is read.
    let meta = match fs::metadata(path) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Err("not a regular file".to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read: {}", e.kind())),
    };
    if meta.len() > max_bytes as u64 {
        return Err("too large".to_string());
    }
    let mtime = meta.modified().unwrap_or_else(|_| SystemTime::now());
    let file = fs::File::open(path).map_err(|e| format!("cannot read: {}", e.kind()))?;
    let mut bytes = Vec::new();
    // Bound the read against a file that grows after the metadata check (TOCTOU).
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read: {}", e.kind()))?;
    if bytes.len() > max_bytes {
        return Err("too large".to_string());
    }
    let len = bytes.len();
    let set = std::str::from_utf8(&bytes)
        .map_err(|_| Refusal::Malformed)
        .and_then(EgressSet::from_json)
        .map_err(|r| r.reason().to_string())?;
    drop(bytes);
    Ok(Some((set, len, mtime)))
}

/// Atomically writes `bytes` to `path` with mode `0600` through `egress.tmp` and a rename.
/// Removes `egress.tmp` on error so partial writes never pin volume space.
pub(super) fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let error = |what: &str, e: std::io::Error| format!("{what}: {}", e.kind());
    let dir = path.parent().ok_or("no directory")?;
    fs::create_dir_all(dir).map_err(|e| error("create directory", e))?;
    let temporary = dir.join("egress.tmp");
    let write_tmp = || -> Result<(), String> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary).map_err(|e| error("open", e))?;
        file.write_all(bytes).map_err(|e| error("write", e))?;
        file.flush().map_err(|e| error("flush", e))
    };
    if let Err(e) = write_tmp() {
        let _ = fs::remove_file(&temporary);
        return Err(e);
    }
    if let Err(e) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error("rename", e));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snp_01_a_failed_write_leaves_no_egress_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress.json");
        let temporary = dir.path().join("egress.tmp");

        // The rename fails: a directory holds the place of the state file.
        fs::create_dir(&path).unwrap();
        let reason = write(&path, b"{}").unwrap_err();
        assert!(reason.starts_with("rename: "), "unexpected reason {reason}");
        assert!(!temporary.exists(), "egress.tmp left after a rename error");
        fs::remove_dir(&path).unwrap();

        // The write fails: a read-only egress.tmp from a crashed write cannot be opened.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&temporary, b"old").unwrap();
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o400)).unwrap();
            if fs::OpenOptions::new().write(true).open(&temporary).is_err() {
                let reason = write(&path, b"{}").unwrap_err();
                assert!(reason.starts_with("open: "), "unexpected reason {reason}");
                assert!(!temporary.exists(), "egress.tmp left after a write error");
            } else {
                eprintln!("skipped the open-error half of snp_01: a superuser opens a 0400 file");
            }
        }
    }

    #[test]
    fn snp_01_the_state_file_is_replaced_by_a_rename_not_written_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress.json");
        let held = dir.path().join("held.json");
        fs::write(&path, b"old").unwrap();
        // A second name of the old file: an in-place write would change it too.
        fs::hard_link(&path, &held).unwrap();

        write(&path, b"new").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read(&held).unwrap(), b"old", "the old file was changed");
        assert!(!dir.path().join("egress.tmp").exists());
    }
}
