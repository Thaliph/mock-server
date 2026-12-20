//! Gateway TLS termination with bounded handshake turns (`GW-108`, `GW-109`, `GW-110`, `GW-123`,
//! `GW-125`, spec §7.10).

use std::sync::Arc;

use rustls::sign::CertifiedKey;

/// Maximum concurrent cryptographic handshake turns across the process (decision 18, `GW-125`).
pub const HANDSHAKE_TURNS: usize = 4;

/// Wrapper function injected by `GW-125` tests to instrument `SigningKey::sign`.
pub type CertWrapper = Arc<dyn Fn(Arc<CertifiedKey>) -> Arc<CertifiedKey> + Send + Sync>;

/// Returns `true` when the current thread holds a handshake turn permit (`GW-125`).
#[doc(hidden)]
pub fn in_handshake_turn() -> bool {
    false
}

/// Turn-enforcement mode used solely by `GW-125` mutant verification tests.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnMode {
    All,
    IntoConnectionOnly,
    None,
}

/// Runs one TLS 1.3 handshake (optionally forcing a HelloRetryRequest) through the gateway
/// handshake driver under `mode`, returning `(unsigned_signatures, peak_turns, total_signatures)`
/// via the caller-supplied `cert` wrapper (`GW-125` mutant check).
#[doc(hidden)]
pub async fn run_mutant_handshake_check(
    _cert: Arc<CertifiedKey>,
    _hrr: bool,
    _mode: TurnMode,
) -> Result<usize, String> {
    Err("TLS handshake driver not implemented yet".into())
}
