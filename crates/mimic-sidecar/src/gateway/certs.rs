//! Gateway TLS certificate store (`GW-111`, `GW-112`, `GW-126`, spec §7.10).

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use rustls::sign::CertifiedKey;

use super::config::GatewayConfig;

/// Maximum bytes accepted for `tls.crt` or `tls.key` (§7.10).
pub const MAX_CERT_BYTES: usize = 64 * 1024;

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

/// Shared TLS certificate store for the gateway role.
#[derive(Clone)]
pub struct CertStore {
    _inner: Arc<Mutex<()>>,
    _dir: PathBuf,
    _poll: Duration,
    _gauge: Family<CertStateLabel, Gauge>,
}

impl CertStore {
    pub fn new(config: &GatewayConfig) -> CertStore {
        CertStore {
            _inner: Arc::new(Mutex::new(())),
            _dir: config.cert_dir.clone(),
            _poll: config.cert_poll,
            _gauge: Family::default(),
        }
    }

    pub fn register(&self, _metrics: &mut Metrics) {}

    pub fn set_names(&self, _names: BTreeSet<String>) {}

    pub fn get(&self, _name: &str) -> Option<Arc<CertifiedKey>> {
        None
    }

    pub fn poll_once(&self) {}

    #[cfg(test)]
    pub(crate) fn poll_with_hook(&self, _hook: &mut dyn FnMut(&Path)) {}

    #[cfg(test)]
    pub(crate) fn counts(&self) -> BTreeMap<&'static str, i64> {
        BTreeMap::new()
    }

    pub async fn run(self, stop: impl Future<Output = ()>) {
        stop.await;
    }
}
