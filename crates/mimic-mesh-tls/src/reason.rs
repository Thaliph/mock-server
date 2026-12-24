//! The reasons of a failed mesh connection, to and from the errors of `rustls`.

use std::sync::Arc;

use mimic_core::mesh::tls::Reason;
use rustls::{CertificateError, Error, OtherError};

/// The reason of an error that `rustls` gives for a handshake.
pub fn failure_reason(error: &Error) -> Reason {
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

/// The form in which a verifier gives a reason to `rustls`. [`failure_reason`] reads it back.
pub(crate) fn refusal(reason: Reason) -> Error {
    CertificateError::Other(OtherError(Arc::new(reason))).into()
}
