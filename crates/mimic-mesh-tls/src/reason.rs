//! Why a mesh connection failed.

use std::fmt;
use std::sync::Arc;

use rustls::{CertificateError, Error, OtherError};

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
        match self {
            Reason::Expired => "expired",
            Reason::Untrusted => "untrusted",
            Reason::InvalidIdentity => "invalid_identity",
            Reason::IdentityMismatch => "identity_mismatch",
            Reason::Protocol => "protocol",
        }
    }

    /// The reason of an error that `rustls` gives for a handshake.
    pub fn of(error: &Error) -> Reason {
        match error {
            Error::NoCertificatesPresented => Reason::Untrusted,
            Error::InvalidCertificate(cause) => match cause {
                CertificateError::Expired
                | CertificateError::ExpiredContext { .. }
                | CertificateError::NotValidYet
                | CertificateError::NotValidYetContext { .. } => Reason::Expired,
                // A refusal of this crate, or an error of `webpki` that `rustls` does not name.
                CertificateError::Other(OtherError(inner)) => inner
                    .downcast_ref::<Reason>()
                    .copied()
                    .unwrap_or(Reason::Untrusted),
                _ => Reason::Untrusted,
            },
            _ => Reason::Protocol,
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl std::error::Error for Reason {}

impl From<Reason> for Error {
    /// The form in which a verifier gives a reason to `rustls`. [`Reason::of`] reads it back.
    fn from(reason: Reason) -> Error {
        CertificateError::Other(OtherError(Arc::new(reason))).into()
    }
}
