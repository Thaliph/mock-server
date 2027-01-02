//! The local state of `MIMIC_LOCAL_DIR` (spec §7.12 "Local state"): the seed, the server CA and the
//! local token. No error and no log line holds a content of these files.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::SystemTime;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rcgen::{KeyPair, PublicKeyData};
use x509_parser::pem::parse_x509_pem;

use crate::certs::{self, Decision, Stored};
use crate::sidecar_api::LocalToken;
use crate::tls_ca::Seed;

/// Most bytes read of a file: each valid one is shorter.
const MAX_FILE: u64 = 64 * 1024;

pub struct State {
    pub seed: Seed,
    /// The certificate and the key of the server CA, with no serving certificate.
    pub server_ca: Stored,
    pub token: LocalToken,
}

/// Loads the files of `dir`, and makes those that do not exist.
pub fn load(dir: &Path, now: SystemTime) -> io::Result<State> {
    let (state, shared) = (dir.join("state"), dir.join("shared"));
    let lock = make_dir(&state, "state", 0o700).map_err(|e| failed("state", &e))?;
    if let Err(e) = lock.try_lock() {
        let e = match e {
            TryLockError::WouldBlock => io::Error::other("another controller uses it"),
            TryLockError::Error(e) => e,
        };
        return Err(failed("state", &e));
    }
    // The lock is held until the process ends.
    std::mem::forget(lock);
    make_dir(&shared, "shared", 0o750).map_err(|e| failed("shared", &e))?;
    let mut created = Vec::new();
    let seed = keep(
        &state,
        "seed",
        0o600,
        &mut created,
        || Ok(Seed::generate(now).to_json()),
        Seed::from_json,
    )?;
    let server_ca = keep(
        &state,
        "server-ca.pem",
        0o600,
        &mut created,
        || {
            let ca = certs::issue(&Stored::default(), Decision::NewCa, "unused", now)?;
            Ok([ca.ca_crt, ca.ca_key].concat())
        },
        |bytes| server_ca(bytes, now),
    )?;
    let name = "ca.pem";
    if !holds(&shared, name, 0o644, &server_ca.ca_crt) {
        write(&shared, name, 0o644, &server_ca.ca_crt).map_err(|e| failed(name, &e))?;
        created.push(name);
    }
    let token = keep(
        &shared,
        "token",
        0o640,
        &mut created,
        || {
            let mut token = [0_u8; 32];
            rand::fill(&mut token);
            Ok(URL_SAFE_NO_PAD.encode(token).into_bytes())
        },
        LocalToken::parse,
    )?;
    if !created.is_empty() {
        tracing::info!(files = created.join(","), "local state created");
    }
    tracing::info!("local state loaded");
    Ok(State {
        seed,
        server_ca,
        token,
    })
}

/// The value of the file `name`, which `make` gives if the file does not exist. A file that exists
/// is never replaced.
fn keep<T>(
    dir: &Path,
    name: &'static str,
    mode: u32,
    created: &mut Vec<&'static str>,
    make: impl FnOnce() -> Result<Vec<u8>, String>,
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> io::Result<T> {
    let path = dir.join(name);
    let mut bytes = Vec::new();
    // Before the open: a FIFO would block it, and a symbolic link would give `mode` to its target.
    let valid = match fs::symlink_metadata(&path) {
        Ok(data) if data.is_file() => match File::open(&path) {
            Ok(file) => {
                set_mode(&file, name, mode).map_err(|e| failed(name, &e))?;
                file.take(MAX_FILE).read_to_end(&mut bytes).is_ok()
            }
            Err(_) => false,
        },
        Err(e) if e.kind() == ErrorKind::NotFound => {
            bytes = make().map_err(io::Error::other)?;
            write(dir, name, mode, &bytes).map_err(|e| failed(name, &e))?;
            created.push(name);
            true
        }
        _ => false,
    };
    valid.then(|| parse(&bytes)).flatten().ok_or_else(|| {
        tracing::error!(file = name, "local state invalid");
        io::Error::new(ErrorKind::InvalidData, "local state invalid")
    })
}

fn failed(name: &str, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("local state {name}: {error}"))
}

fn make_dir(path: &Path, name: &str, mode: u32) -> io::Result<File> {
    DirBuilder::new().recursive(true).mode(mode).create(path)?;
    let dir = File::open(path)?;
    set_mode(&dir, name, mode)?;
    Ok(dir)
}

/// Gives `file` exactly `mode`: the umask can remove bits at the creation, and a person can add some.
fn set_mode(file: &File, name: &str, mode: u32) -> io::Result<()> {
    let current = file.metadata()?.permissions().mode() & 0o7777;
    if current == mode {
        return Ok(());
    }
    warn_if_wide(name, current, mode);
    file.set_permissions(Permissions::from_mode(mode))
}

fn warn_if_wide(name: &str, current: u32, mode: u32) {
    if current & 0o777 & !mode != 0 {
        tracing::warn!(file = name, "local state mode corrected");
    }
}

/// Whether the file `name` of `dir` has `mode` and holds `bytes`. If not, the caller replaces it.
fn holds(dir: &Path, name: &str, mode: u32, bytes: &[u8]) -> bool {
    let path = dir.join(name);
    // The mode of a symbolic link is always wide: only that of a regular file counts.
    let Some(data) = fs::symlink_metadata(&path)
        .ok()
        .filter(fs::Metadata::is_file)
    else {
        return false;
    };
    let current = data.permissions().mode() & 0o7777;
    warn_if_wide(name, current, mode);
    current == mode && fs::read(path).is_ok_and(|content| content == bytes)
}

/// Writes a temporary file, then renames it: a reader sees all the bytes or no file.
fn write(dir: &Path, name: &str, mode: u32, bytes: &[u8]) -> io::Result<()> {
    let temporary = dir.join(format!(".{name}.tmp"));
    // A controller that stopped before the rename leaves one.
    if let Err(e) = fs::remove_file(&temporary)
        && e.kind() != ErrorKind::NotFound
    {
        return Err(e);
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temporary)?;
    set_mode(&file, name, mode)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, dir.join(name))
}

/// The certificate, then its key. The certificate alone goes to `shared/ca.pem`, so the cut must
/// never leave a byte of the key in it.
fn server_ca(bytes: &[u8], now: SystemTime) -> Option<Stored> {
    const END: &str = "-----END CERTIFICATE-----\n";
    let text = std::str::from_utf8(bytes).ok()?;
    let (certificate, key) = text.split_at(text.find(END)? + END.len());
    if !certificate.starts_with("-----BEGIN CERTIFICATE-----\n") {
        return None;
    }
    let (_, pem) = parse_x509_pem(certificate.as_bytes()).ok()?;
    let parsed = pem.parse_x509().ok()?;
    let pair = KeyPair::from_pem(key).ok()?;
    let valid = parsed.is_ca()
        && parsed.public_key().raw == pair.subject_public_key_info()
        && certs::not_after(certificate.as_bytes())? > now;
    valid.then(|| Stored {
        ca_crt: certificate.into(),
        ca_key: key.into(),
        ..Stored::default()
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn dcp_06_an_expired_server_ca_is_not_valid() {
        let now = SystemTime::now();
        let ca = certs::issue(&Stored::default(), Decision::NewCa, "unused", now).unwrap();
        let file = [ca.ca_crt, ca.ca_key].concat();
        let after = |days: u64| now + Duration::from_secs(days * 24 * 3600);
        // Ten years, of 365 days or with the leap days.
        assert!(server_ca(&file, after(3649)).is_some());
        assert!(server_ca(&file, after(3654)).is_none());
    }
}
