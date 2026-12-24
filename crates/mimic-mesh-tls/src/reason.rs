//! Why a mesh connection failed.

use std::fmt;

/// The `reason` of a failed handshake (spec §9 "Mesh identity and mTLS").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The certificate of the peer expired, or is not valid yet.
    Expired,
    /// The peer gives no certificate, or its certificate fails a check that no other reason names.
    Untrusted,
    /// The SAN of the peer is not exactly one SPIFFE ID of the own trust domain.
    InvalidIdentity,
    /// The account of the peer is not an expected account.
    IdentityMismatch,
    /// Each other failure of the handshake.
    Protocol,
}

impl Reason {
    /// The value of the label `reason`.
    pub fn label(self) -> &'static str {
        ""
    }

    /// The reason of an error that `rustls` gives for a handshake.
    pub fn of(error: &rustls::Error) -> Reason {
        let _ = error;
        Reason::Protocol
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl std::error::Error for Reason {}
