//! The mode of the mesh connections (spec §7.13 "Modes"), the times of the mesh certificate of a
//! process ("Identity and certificates"), and the reasons of a mesh connection that failed. The clock and the random values are inputs.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use crate::proxy::DETECT_LIMIT;
use crate::proxy::tls::{Parsed, parse_client_hello};

/// The ALPN protocol that identifies a mesh connection (spec §7.13 "The receiver").
pub const MESH_ALPN: &str = "mimic-mesh/1";

/// How long `permissive` holds server-first app bytes after the accept, waiting for the client's
/// first bytes (spec §7.13 "The receiver").
pub const PERMISSIVE_HOLD: Duration = Duration::from_millis(100);

/// The mode of the mesh connections (spec §7.13 "Modes").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum TlsMode {
    #[default]
    Off,
    Permissive,
    Strict,
}

impl TlsMode {
    /// Returns the mode name used in `MIMIC_MESH_TLS` and metrics.
    pub const fn as_str(self) -> &'static str {
        match self {
            TlsMode::Off => "off",
            TlsMode::Permissive => "permissive",
            TlsMode::Strict => "strict",
        }
    }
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

/// The decision of the receiver from the bytes read so far and the time since the accept (spec
/// §7.13 "The receiver", MTL-15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiverDecision {
    /// Keep reading client bytes (and wait for app bytes if connected).
    Wait,
    /// Hold server-first app bytes for this remaining duration while still reading client bytes.
    HoldApp(Duration),
    /// Flush waiting app bytes as plain and keep watching client bytes for a late mesh ClientHello.
    SendAppPlain,
    /// Definite mesh ClientHello before app bytes left: perform the TLS 1.3 mTLS handshake.
    MeshTls,
    /// Definite plain connection (non-mesh TLS, HTTP, other bytes, or incomplete prefix at limit).
    Plain,
    /// Strict mode on a port not in `plain_ports` saw plain traffic: reset without connecting.
    RefusePlain,
    /// Mesh ClientHello arrived after app bytes already left as plain: reset (`reason="late"`).
    ResetLate,
}

/// Decides what the receiver does with an inbound connection (MTL-15, MTL-21).
///
/// Pure function: no I/O, no wall clock, bounded by [`DETECT_LIMIT`].
pub fn receiver_decision(
    mode: TlsMode,
    port: u16,
    plain_ports: &[u16],
    client_bytes: &[u8],
    elapsed: Duration,
    app_bytes_waiting: bool,
    app_bytes_sent: bool,
) -> ReceiverDecision {
    let strict = mode == TlsMode::Strict && !plain_ports.contains(&port);
    // Reject short non-TLS prefixes (e.g. a 2-byte server-first reply like `ok`) immediately
    // instead of waiting for 5 bytes / the 30 s detection stall.
    let not_tls_prefix = client_bytes.first().is_some_and(|&b| b != 0x16)
        || client_bytes.get(1).is_some_and(|&b| b != 3)
        || client_bytes.get(2).is_some_and(|&b| b > 4);
    if not_tls_prefix {
        return if strict {
            ReceiverDecision::RefusePlain
        } else {
            ReceiverDecision::Plain
        };
    }
    match parse_client_hello(client_bytes) {
        Parsed::Hello(hello) if hello.alpn.iter().any(|p| p == MESH_ALPN) => {
            if app_bytes_sent {
                ReceiverDecision::ResetLate
            } else {
                ReceiverDecision::MeshTls
            }
        }
        Parsed::Hello(_) | Parsed::NotTls => {
            if strict {
                ReceiverDecision::RefusePlain
            } else {
                ReceiverDecision::Plain
            }
        }
        Parsed::NeedMore if client_bytes.len() >= DETECT_LIMIT => {
            if strict {
                ReceiverDecision::RefusePlain
            } else {
                ReceiverDecision::Plain
            }
        }
        Parsed::NeedMore => {
            if strict {
                ReceiverDecision::Wait
            } else if mode == TlsMode::Off {
                if app_bytes_waiting && !app_bytes_sent {
                    ReceiverDecision::SendAppPlain
                } else {
                    ReceiverDecision::Wait
                }
            } else if app_bytes_waiting && !app_bytes_sent {
                match PERMISSIVE_HOLD.checked_sub(elapsed) {
                    Some(rem) if !rem.is_zero() => ReceiverDecision::HoldApp(rem),
                    _ => ReceiverDecision::SendAppPlain,
                }
            } else {
                ReceiverDecision::Wait
            }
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

/// The `reason` of a mesh connection that failed (spec §9 "Mesh identity and mTLS").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// This process holds no certificate.
    NoCertificate,
    /// The certificate of this process or of the peer expired, or is not valid yet.
    Expired,
    /// The peer gives no certificate, or its certificate fails a check that no other reason names.
    Untrusted,
    /// The SAN of the peer is not exactly one SPIFFE ID of the own trust domain.
    InvalidIdentity,
    /// The application of the peer is not an expected application.
    IdentityMismatch,
    /// The handshake deadline ended before the handshake completed.
    Timeout,
    /// Receiver only: the mesh ClientHello arrived after the bytes of the app left as plain.
    Late,
    /// Receiver only: the connection exceeded a limit of concurrent handshakes.
    Limit,
    /// Each other failure of the handshake.
    Protocol,
}

impl Reason {
    /// All failure reasons in metric label order.
    pub const ALL: [Reason; 9] = [
        Reason::NoCertificate,
        Reason::Expired,
        Reason::Untrusted,
        Reason::InvalidIdentity,
        Reason::IdentityMismatch,
        Reason::Timeout,
        Reason::Late,
        Reason::Limit,
        Reason::Protocol,
    ];

    /// The value of the label `reason`.
    pub const fn label(self) -> &'static str {
        match self {
            Reason::NoCertificate => "no_certificate",
            Reason::Expired => "expired",
            Reason::Untrusted => "untrusted",
            Reason::InvalidIdentity => "invalid_identity",
            Reason::IdentityMismatch => "identity_mismatch",
            Reason::Timeout => "timeout",
            Reason::Late => "late",
            Reason::Limit => "limit",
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
