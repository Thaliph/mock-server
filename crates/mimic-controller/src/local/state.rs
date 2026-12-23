//! The local state of `MIMIC_LOCAL_DIR` (spec §7.12 "Local state"): the seed, the server CA and the
//! local token. No error and no log line holds a content of these files.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::SystemTime;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rcgen::{KeyPair, PublicKeyData};
use x509_parser::pem::parse_x509_pem;

use crate::certs::{self, Decision, Stored};
use crate::tls_ca::Seed;

pub struct State {
    pub seed: Seed,
    /// The certificate and the key of the server CA, with no serving certificate.
    pub server_ca: Stored,
}

/// Loads the files of `dir`, and makes those that do not exist.
pub fn load(dir: &Path, now: SystemTime) -> io::Result<State> {
    let (state, shared) = (dir.join("state"), dir.join("shared"));
    make_dir(&state, 0o700).map_err(|e| failed("state", &e))?;
    make_dir(&shared, 0o750).map_err(|e| failed("shared", &e))?;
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
    if !holds(&shared.join(name), 0o644, &server_ca.ca_crt) {
        write(&shared, name, 0o644, &server_ca.ca_crt).map_err(|e| failed(name, &e))?;
        created.push(name);
    }
    keep(
        &shared,
        "token",
        0o640,
        &mut created,
        || {
            let mut token = [0_u8; 32];
            rand::fill(&mut token);
            Ok(URL_SAFE_NO_PAD.encode(token).into_bytes())
        },
        token,
    )?;
    if !created.is_empty() {
        tracing::info!(files = created.join(","), "local state created");
    }
    tracing::info!("local state loaded");
    Ok(State { seed, server_ca })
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
    let mut bytes = Vec::new();
    let valid = match File::open(dir.join(name)) {
        Ok(mut file) => {
            set_mode(&file, mode).map_err(|e| failed(name, &e))?;
            file.read_to_end(&mut bytes).is_ok()
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            bytes = make().map_err(io::Error::other)?;
            write(dir, name, mode, &bytes).map_err(|e| failed(name, &e))?;
            created.push(name);
            true
        }
        Err(_) => false,
    };
    valid.then(|| parse(&bytes)).flatten().ok_or_else(|| {
        tracing::error!(file = name, "local state invalid");
        io::Error::new(ErrorKind::InvalidData, "local state invalid")
    })
}

fn failed(name: &str, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("local state {name}: {error}"))
}

fn make_dir(path: &Path, mode: u32) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(mode).create(path)?;
    set_mode(&File::open(path)?, mode)
}

/// Gives `file` exactly `mode`: the umask can remove bits at the creation, and a person can add some.
fn set_mode(file: &File, mode: u32) -> io::Result<()> {
    if file.metadata()?.permissions().mode() & 0o7777 == mode {
        return Ok(());
    }
    file.set_permissions(Permissions::from_mode(mode))
}

/// Whether the file at `path` has `mode` and holds `bytes`.
fn holds(path: &Path, mode: u32, bytes: &[u8]) -> bool {
    fs::metadata(path).is_ok_and(|data| data.permissions().mode() & 0o7777 == mode)
        && fs::read(path).is_ok_and(|content| content == bytes)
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
    set_mode(&file, mode)?;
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

/// The local token: 32 bytes in base64url with no padding.
fn token(bytes: &[u8]) -> Option<()> {
    (URL_SAFE_NO_PAD.decode(bytes).ok()?.len() == 32).then_some(())
}
