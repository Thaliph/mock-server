//! What the two directions of a mesh connection share (spec §7.13): why a handshake failed.

use std::io;

use mimic_core::mesh::tls::Reason;

/// The reason of a handshake that `tokio-rustls` ended with `error`: the one of the error of `rustls`
/// inside it, else `protocol`.
pub(crate) fn handshake_reason(error: &io::Error) -> Reason {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .map_or(Reason::Protocol, mimic_mesh_tls::failure_reason)
}

#[cfg(test)]
mod tests {
    use rustls::CertificateError;

    use super::*;

    #[test]
    fn mtl_20_the_reason_of_a_handshake_is_the_one_of_the_tls_error_inside() {
        let tls = |error: rustls::Error| io::Error::new(io::ErrorKind::InvalidData, error);
        for (error, reason) in [
            (tls(CertificateError::Expired.into()), Reason::Expired),
            (
                tls(rustls::Error::NoCertificatesPresented),
                Reason::Untrusted,
            ),
            (tls(rustls::Error::HandshakeNotComplete), Reason::Protocol),
            (io::ErrorKind::ConnectionReset.into(), Reason::Protocol),
            (io::Error::other("closed"), Reason::Protocol),
        ] {
            assert_eq!(handshake_reason(&error), reason, "{error:?}");
        }
    }
}
