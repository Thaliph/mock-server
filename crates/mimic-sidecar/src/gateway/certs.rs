//! Gateway TLS certificate store (`GW-111`, `GW-112`, `GW-126`, spec §7.10).
//!
//! Reads Secret pairs (`tls.crt` and `tls.key`) from `<MIMIC_GATEWAY_CERT_DIR>/<name>` using
//! atomic `..data` symlink verification (at most 3 tries per poll) so kubelet volume rotations
//! never produce mismatched pairs or spurious warnings. Holds only SHA-256 digests and parsed
//! `Arc<CertifiedKey>` in memory — never caches raw file bytes and never logs keys, certs, or
//! parse error details.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::future::Future;
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
use rustls::sign::CertifiedKey;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use x509_parser::certificate::X509Certificate;
use x509_parser::pem::Pem;
use x509_parser::prelude::FromDer;
use zeroize::Zeroizing;

use super::config::GatewayConfig;

/// Maximum bytes accepted for `tls.crt` or `tls.key` (§7.10).
pub const MAX_CERT_BYTES: usize = 64 * 1024;

/// Maximum `..data` resolution retries per Secret in one poll (§7.10, `GW-126`).
const MAX_TRIES: usize = 3;

const STATES: [&str; 4] = ["loaded", "stale", "missing", "invalid"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadReason {
    Missing,
    TooLarge,
    Invalid,
    UnsupportedKey,
    KeyMismatch,
}

impl LoadReason {
    pub fn as_str(self) -> &'static str {
        match self {
            LoadReason::Missing => "missing",
            LoadReason::TooLarge => "too_large",
            LoadReason::Invalid => "invalid",
            LoadReason::UnsupportedKey => "unsupported_key",
            LoadReason::KeyMismatch => "key_mismatch",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EncodeLabelSet)]
struct CertStateLabel {
    state: &'static str,
}

enum Tracked {
    Empty,
    Loaded {
        cert: Arc<CertifiedKey>,
        digest: [u8; 32],
        stale_reason: Option<LoadReason>,
    },
    Failed {
        digest: Option<[u8; 32]>,
        reason: LoadReason,
    },
}

struct Inner {
    dir: PathBuf,
    poll: Duration,
    provider: Arc<CryptoProvider>,
    slots: Mutex<BTreeMap<String, Tracked>>,
    gauge: Family<CertStateLabel, Gauge>,
    wake: Notify,
}

/// Shared TLS certificate store for the gateway role.
#[derive(Clone)]
pub struct CertStore(Arc<Inner>);

impl CertStore {
    pub fn new(config: &GatewayConfig) -> CertStore {
        CertStore(Arc::new(Inner {
            dir: config.cert_dir.clone(),
            poll: config.cert_poll,
            provider: Arc::new(rustls::crypto::ring::default_provider()),
            slots: Mutex::new(BTreeMap::new()),
            gauge: Family::default(),
            wake: Notify::new(),
        }))
    }

    pub fn register(&self, metrics: &mut Metrics) {
        for state in STATES {
            let _ = self.0.gauge.get_or_create(&CertStateLabel { state });
        }
        metrics.registry_mut().register(
            "gateway_certificates",
            "TLS certificate Secrets in the gateway view, by state",
            self.0.gauge.clone(),
        );
    }

    /// Updates the set of tracked Secret names from the active gateway view (§7.10).
    /// Unknown or path-unsafe names are ignored. Vanished names are removed with their keys.
    pub fn set_names(&self, names: BTreeSet<String>) {
        let mut added = false;
        let counts = {
            let mut slots = self.lock();
            slots.retain(|k, _| names.contains(k));
            for name in names {
                if valid_secret_name(&name) && !slots.contains_key(&name) {
                    slots.insert(name, Tracked::Empty);
                    added = true;
                }
            }
            count_states(&slots)
        };
        self.set_gauges(&counts);
        if added {
            self.0.wake.notify_one();
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<CertifiedKey>> {
        let slots = self.lock();
        match slots.get(name) {
            Some(Tracked::Loaded { cert, .. }) => Some(cert.clone()),
            _ => None,
        }
    }

    pub fn poll_once(&self) {
        self.poll_with(&mut |_| {});
    }

    #[cfg(test)]
    pub(crate) fn poll_with_hook(&self, hook: &mut dyn FnMut(&Path)) {
        self.poll_with(hook);
    }

    #[cfg(test)]
    pub(crate) fn counts(&self) -> BTreeMap<&'static str, i64> {
        count_states(&self.lock())
    }

    /// Polls certificate directories every `MIMIC_GATEWAY_CERT_POLL` or when new Secret names
    /// arrive, until `stop` resolves.
    pub async fn run(self, stop: impl Future<Output = ()>) {
        let mut interval = tokio::time::interval(self.0.poll);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => return,
                _ = interval.tick() => {}
                () = self.0.wake.notified() => {}
            }
            let store = self.clone();
            let _ = tokio::task::spawn_blocking(move || store.poll_once()).await;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Tracked>> {
        self.0.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_gauges(&self, counts: &BTreeMap<&'static str, i64>) {
        for state in STATES {
            let value = counts.get(state).copied().unwrap_or(0);
            self.0
                .gauge
                .get_or_create(&CertStateLabel { state })
                .set(value);
        }
    }

    fn poll_with(&self, hook: &mut dyn FnMut(&Path)) {
        let names: Vec<String> = self.lock().keys().cloned().collect();
        for name in names {
            let secret_dir = self.0.dir.join(&name);
            let outcome = read_pair(&secret_dir, hook);
            let mut slots = self.lock();
            let Some(slot) = slots.get_mut(&name) else {
                continue;
            };
            apply_outcome(&name, slot, outcome, &self.0.provider);
        }
        let counts = count_states(&self.lock());
        self.set_gauges(&counts);
    }
}

fn count_states(slots: &BTreeMap<String, Tracked>) -> BTreeMap<&'static str, i64> {
    let mut counts: BTreeMap<&'static str, i64> = STATES.into_iter().map(|s| (s, 0)).collect();
    for tracked in slots.values() {
        let label = match tracked {
            Tracked::Empty => continue,
            Tracked::Loaded {
                stale_reason: None, ..
            } => "loaded",
            Tracked::Loaded {
                stale_reason: Some(_),
                ..
            } => "stale",
            Tracked::Failed {
                reason: LoadReason::Missing,
                ..
            } => "missing",
            Tracked::Failed { .. } => "invalid",
        };
        if let Some(n) = counts.get_mut(label) {
            *n += 1;
        }
    }
    counts
}

fn apply_outcome(name: &str, slot: &mut Tracked, outcome: ReadOutcome, provider: &CryptoProvider) {
    match outcome {
        ReadOutcome::Contended => {}
        ReadOutcome::Failure(reason) => record_failure(name, slot, None, reason),
        ReadOutcome::Bytes(crt, key) => {
            let digest = pair_digest(&crt, &key);
            if matches!(
                slot,
                Tracked::Loaded {
                    digest: d,
                    stale_reason: None,
                    ..
                } if *d == digest
            ) || matches!(
                slot,
                Tracked::Failed {
                    digest: Some(d),
                    ..
                } if *d == digest
            ) {
                return;
            }
            if let Tracked::Loaded {
                digest: d,
                stale_reason: Some(_),
                ..
            } = slot
                && *d == digest
            {
                if let Tracked::Loaded { stale_reason, .. } = slot {
                    *stale_reason = None;
                }
                tracing::info!(secret = %name, "gateway certificate loaded");
                return;
            }
            match parse_pair(&crt, &key, provider) {
                Ok(cert) => {
                    *slot = Tracked::Loaded {
                        cert: Arc::new(cert),
                        digest,
                        stale_reason: None,
                    };
                    tracing::info!(secret = %name, "gateway certificate loaded");
                }
                Err(reason) => record_failure(name, slot, Some(digest), reason),
            }
        }
    }
}

fn record_failure(name: &str, slot: &mut Tracked, digest: Option<[u8; 32]>, reason: LoadReason) {
    match slot {
        Tracked::Loaded { stale_reason, .. } => {
            if *stale_reason != Some(reason) {
                *stale_reason = Some(reason);
                tracing::warn!(secret = %name, reason = reason.as_str(), "gateway certificate not loaded");
            }
        }
        Tracked::Failed {
            digest: prev_digest,
            reason: prev_reason,
        } => {
            *prev_digest = digest;
            if *prev_reason != reason {
                *prev_reason = reason;
                tracing::warn!(secret = %name, reason = reason.as_str(), "gateway certificate not loaded");
            }
        }
        Tracked::Empty => {
            *slot = Tracked::Failed { digest, reason };
            tracing::warn!(secret = %name, reason = reason.as_str(), "gateway certificate not loaded");
        }
    }
}

enum ReadOutcome {
    Bytes(Vec<u8>, Zeroizing<Vec<u8>>),
    Failure(LoadReason),
    Contended,
}

enum ReadErr {
    Missing,
    TooLarge,
    Invalid,
}

fn read_bounded(path: &Path) -> Result<Zeroizing<Vec<u8>>, ReadErr> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Err(ReadErr::Missing);
        }
        Err(_) => return Err(ReadErr::Missing),
    };
    if !file.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return Err(ReadErr::Invalid);
    }
    let mut buf = Zeroizing::new(Vec::new());
    let limit = (MAX_CERT_BYTES + 1) as u64;
    if file.take(limit).read_to_end(&mut buf).is_err() {
        return Err(ReadErr::Missing);
    }
    if buf.len() > MAX_CERT_BYTES {
        return Err(ReadErr::TooLarge);
    }
    Ok(buf)
}

fn read_direct(dir: &Path, hook: &mut dyn FnMut(&Path)) -> ReadOutcome {
    let crt = read_bounded(&dir.join("tls.crt")).map(|b| b.to_vec());
    hook(dir);
    let key = read_bounded(&dir.join("tls.key"));
    match (crt, key) {
        (Err(ReadErr::TooLarge), _) | (_, Err(ReadErr::TooLarge)) => {
            ReadOutcome::Failure(LoadReason::TooLarge)
        }
        (Err(ReadErr::Missing), _) | (_, Err(ReadErr::Missing)) => {
            ReadOutcome::Failure(LoadReason::Missing)
        }
        (Err(ReadErr::Invalid), _) | (_, Err(ReadErr::Invalid)) => {
            ReadOutcome::Failure(LoadReason::Invalid)
        }
        (Ok(c), Ok(k)) => ReadOutcome::Bytes(c, k),
    }
}

fn safe_version_dir(secret_dir: &Path, target: &Path) -> Option<PathBuf> {
    let mut comps = target.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Some(secret_dir.join(target)),
        _ => None,
    }
}

fn read_pair(secret_dir: &Path, hook: &mut dyn FnMut(&Path)) -> ReadOutcome {
    if fs::symlink_metadata(secret_dir).is_err() {
        return ReadOutcome::Failure(LoadReason::Missing);
    }
    let dot_data = secret_dir.join("..data");
    match fs::read_link(&dot_data) {
        Err(e) if e.kind() == ErrorKind::NotFound => return read_direct(secret_dir, hook),
        Err(_) => return ReadOutcome::Failure(LoadReason::Invalid),
        Ok(_) => {}
    }
    for _ in 0..MAX_TRIES {
        let before = match fs::read_link(&dot_data) {
            Ok(target) => target,
            Err(e) if e.kind() == ErrorKind::NotFound => return read_direct(secret_dir, hook),
            Err(_) => return ReadOutcome::Failure(LoadReason::Invalid),
        };
        let Some(ver_dir) = safe_version_dir(secret_dir, &before) else {
            return ReadOutcome::Failure(LoadReason::Invalid);
        };
        let crt = read_bounded(&ver_dir.join("tls.crt")).map(|b| b.to_vec());
        hook(&ver_dir);
        let key = read_bounded(&ver_dir.join("tls.key"));
        let Ok(after) = fs::read_link(&dot_data) else {
            continue;
        };
        if after != before {
            continue;
        }
        return match (crt, key) {
            (Err(ReadErr::TooLarge), _) | (_, Err(ReadErr::TooLarge)) => {
                ReadOutcome::Failure(LoadReason::TooLarge)
            }
            (Err(ReadErr::Missing), _) | (_, Err(ReadErr::Missing)) => {
                ReadOutcome::Failure(LoadReason::Missing)
            }
            (Err(ReadErr::Invalid), _) | (_, Err(ReadErr::Invalid)) => {
                ReadOutcome::Failure(LoadReason::Invalid)
            }
            (Ok(c), Ok(k)) => ReadOutcome::Bytes(c, k),
        };
    }
    ReadOutcome::Contended
}

fn pair_digest(crt: &[u8], key: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update((crt.len() as u64).to_le_bytes());
    hasher.update(crt);
    hasher.update((key.len() as u64).to_le_bytes());
    hasher.update(key);
    hasher.finalize().into()
}

fn parse_pair(
    crt_bytes: &[u8],
    key_bytes: &[u8],
    provider: &CryptoProvider,
) -> Result<CertifiedKey, LoadReason> {
    let mut chain = Vec::new();
    for item in Pem::iter_from_buffer(crt_bytes) {
        let pem = item.map_err(|_| LoadReason::Invalid)?;
        if pem.label != "CERTIFICATE" {
            return Err(LoadReason::Invalid);
        }
        X509Certificate::from_der(&pem.contents).map_err(|_| LoadReason::Invalid)?;
        chain.push(CertificateDer::from(pem.contents));
    }
    if chain.is_empty() {
        return Err(LoadReason::Invalid);
    }

    if has_pem_headers(key_bytes) {
        return Err(LoadReason::Invalid);
    }
    let mut key_blocks: Vec<(String, Zeroizing<Vec<u8>>)> = Vec::new();
    for item in Pem::iter_from_buffer(key_bytes) {
        let pem = item.map_err(|_| LoadReason::Invalid)?;
        key_blocks.push((pem.label, Zeroizing::new(pem.contents)));
    }
    if key_blocks.len() != 1 {
        return Err(LoadReason::Invalid);
    }
    let (label, mut raw_der) = key_blocks.pop().ok_or(LoadReason::Invalid)?;
    if !valid_asn1_key_der(&raw_der) {
        return Err(LoadReason::Invalid);
    }
    let der_bytes = std::mem::take(&mut *raw_der);
    let key_der = match label.as_str() {
        "PRIVATE KEY" => PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der_bytes)),
        "RSA PRIVATE KEY" => PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der_bytes)),
        "EC PRIVATE KEY" => PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der_bytes)),
        _ => return Err(LoadReason::Invalid),
    };

    let signing_key = provider
        .key_provider
        .load_private_key(key_der)
        .map_err(|_| LoadReason::UnsupportedKey)?;
    let ck = CertifiedKey::new(chain, signing_key);
    ck.keys_match().map_err(|_| LoadReason::KeyMismatch)?;
    Ok(ck)
}

fn has_pem_headers(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return true;
    };
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("-----BEGIN ") {
            inside = true;
            continue;
        }
        if line.starts_with("-----END ") {
            inside = false;
            continue;
        }
        if inside && line.contains(':') {
            return true;
        }
    }
    false
}

/// Checks minimal ASN.1 DER structure (`SEQUENCE { INTEGER ... }`) spanning the full buffer so
/// truncated/corrupted bytes map to `invalid` rather than `unsupported_key`.
fn valid_asn1_key_der(der: &[u8]) -> bool {
    let Some((&0x30, rest)) = der.split_first() else {
        return false;
    };
    let Some((len, body)) = parse_der_len(rest) else {
        return false;
    };
    if len != body.len() {
        return false;
    }
    let Some((&0x02, after_tag)) = body.split_first() else {
        return false;
    };
    let Some((int_len, int_rest)) = parse_der_len(after_tag) else {
        return false;
    };
    int_len >= 1 && int_rest.len() > int_len
}

fn parse_der_len(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let (&first, rest) = bytes.split_first()?;
    if first & 0x80 == 0 {
        return Some((usize::from(first), rest));
    }
    let count = usize::from(first & 0x7f);
    if count == 0 || count > std::mem::size_of::<usize>() || rest.len() < count {
        return None;
    }
    let (len_bytes, tail) = rest.split_at(count);
    // DER forbids leading zero length octets or short lengths in long form.
    if len_bytes[0] == 0 {
        return None;
    }
    let mut len = 0usize;
    for &b in len_bytes {
        len = (len << 8) | usize::from(b);
    }
    (len >= 128).then_some((len, tail))
}

fn valid_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}
