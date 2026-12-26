//! The mode of the mesh connections (spec §7.13 "Modes"), the times of the mesh certificate of a
//! process ("Identity and certificates"), and the reasons of a mesh connection that failed. The clock and the random values are inputs.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

/// The mode of the mesh connections (spec §7.13 "Modes").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TlsMode {
    #[default]
    Off,
    Permissive,
    Strict,
}

impl FromStr for TlsMode {
    /// What is expected.
    type Err = &'static str;

    fn from_str(value: &str) -> Result<TlsMode, &'static str> {
        match value {
            "off" => Ok(TlsMode::Off),
            "permissive" => Ok(TlsMode::Permissive),
            "strict" => Ok(TlsMode::Strict),
            _ => Err("expected off, permissive or strict"),
        }
    }
}

/// How long to wait after the receipt of a certificate before its renewal: from 7/24 to 8/24 of
/// the time from `received` (since the Unix epoch) to `not_after` (Unix seconds), at `random`
/// (0 to 1), and never below 1 s.
///
/// This is a delay and not a time of day: a clock that changes later does not move the renewal.
pub fn renewal_delay(received: Duration, not_after: u64, random: f64) -> Duration {
    Duration::from_secs(not_after)
        .saturating_sub(received)
        .mul_f64((7.0 + random.clamp(0.0, 1.0)) / 24.0)
        .max(Duration::from_secs(1))
}

/// How long to wait after a failed certificate request: `base` times `factor` (0.5 to 1, a random
/// number in the client), or `retry_after` if that is longer. `base` comes from
/// [`crate::proxy::tls::Backoff`].
pub fn retry_delay(base: Duration, factor: f64, retry_after: Option<Duration>) -> Duration {
    base.mul_f64(factor.clamp(0.5, 1.0))
        .max(retry_after.unwrap_or_default())
}

/// The `reason` of a mesh connection that failed (spec §9 "Mesh identity and mTLS"). It holds the
/// reasons of the check of a peer only: the later steps of §7.13 add the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The certificate of the peer expired, or is not valid yet.
    Expired,
    /// The peer gives no certificate, or its certificate fails a check that no other reason names.
    Untrusted,
    /// The SAN of the peer is not exactly one SPIFFE ID of the own trust domain.
    InvalidIdentity,
    /// The application of the peer is not an expected application.
    IdentityMismatch,
    /// Each other failure of the handshake.
    Protocol,
}

impl Reason {
    /// The value of the label `reason`.
    pub const fn label(self) -> &'static str {
        match self {
            Reason::Expired => "expired",
            Reason::Untrusted => "untrusted",
            Reason::InvalidIdentity => "invalid_identity",
            Reason::IdentityMismatch => "identity_mismatch",
            Reason::Protocol => "protocol",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl std::error::Error for Reason {}
