//! What a process holds to open and accept mesh connections.

use std::collections::BTreeSet;
use std::sync::Arc;

use mimic_core::mesh::identity::{Application, Identity};
use mimic_core::mesh::tls::Reason;
use mimic_core::proxy::tls::Validity;
use rustls::client::Resumption;
use rustls::crypto::ring;
use rustls::server::NoServerSessionStorage;
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::time_provider::TimeProvider;
use rustls::version::TLS13;
use rustls::{ClientConfig, Error, ServerConfig};
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::{ExtendedKeyUsage, KeyUsage};
use x509_parser::oid_registry::{OID_SIG_ECDSA_WITH_SHA256, OID_X509_EXT_SUBJECT_ALT_NAME};
use x509_parser::prelude::FromDer;

use crate::ALPN;
use crate::key::MeshKey;
use crate::peer::{CallerVerifier, ReceiverVerifier, Trust, certificates, identity, validity};

/// The longest time from `notBefore` to `notAfter`: 1 h before the issuance and 24 h after it.
const MAX_LIFETIME: u64 = 25 * 3600;

/// A checked certificate with its key, and the roots that came with it.
pub struct Credentials {
    identity: Identity,
    validity: Validity,
    trust: Arc<Trust>,
    /// The name of the root that signed the certificate.
    root: String,
    certified: Arc<CertifiedKey>,
}

impl Credentials {
    /// Checks the answer of the controller to the request of a certificate for `key`: the PEM of
    /// the `certificate` and of the `roots`, at `now` (Unix seconds). The error is one of a fixed
    /// list of texts, with no byte of the answer.
    ///
    /// The process does not know its application and its trust domain before: it reads them in the
    /// certificate (design §11).
    pub fn accept(
        key: &MeshKey,
        certificate: &str,
        roots: &str,
        now: u64,
    ) -> Result<Credentials, &'static str> {
        let chain =
            certificates(certificate, 1).ok_or("the answer does not hold one certificate")?;
        let leaf = &chain[0];
        let (_, cert) =
            X509Certificate::from_der(leaf).map_err(|_| "the certificate does not parse")?;
        let (identity, validity) = check_form(&cert)?;
        if cert.public_key().raw != key.public_key() {
            return Err("the certificate is for another key");
        }
        let trust = Trust::new(roots, identity.trust_domain.clone(), now)?;
        if !validity.usable(now) {
            return Err(Reason::Expired.label());
        }
        // The two sides use the certificate, so it must pass the check of each one.
        let own = BTreeSet::from([identity.application.clone()]);
        trust
            .check_caller(leaf, now)
            .and_then(|_| trust.check_receiver(leaf, &own, now))
            .map_err(|reason| reason.label())?;
        let root = trust
            .signer(leaf, now)
            .ok_or(Reason::Untrusted.label())?
            .to_string();
        Ok(Credentials {
            identity,
            validity,
            trust: Arc::new(trust),
            root,
            certified: Arc::new(CertifiedKey::new(chain, key.signer.clone())),
        })
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    pub fn validity(&self) -> Validity {
        self.validity
    }

    /// The name of the root that signed the certificate: the first 16 hex characters of its SHA-256.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// The names of the trusted roots, in the order of the answer. An expired root is not one.
    pub fn roots(&self) -> &[String] {
        self.trust.names()
    }

    /// The configuration of the inbound side: it accepts each application of the mesh, and
    /// refuses a caller with no certificate. `clock` gives the time of the check.
    ///
    /// `rustls` accepts a caller that offers no ALPN protocol. The owner of the connection must
    /// refuse it after the handshake, when `alpn_protocol()` is not [`ALPN`].
    pub fn receiver(&self, clock: Arc<dyn TimeProvider>) -> Result<ServerConfig, Error> {
        let mut config =
            ServerConfig::builder_with_details(Arc::new(ring::default_provider()), clock)
                .with_protocol_versions(&[&TLS13])?
                .with_client_cert_verifier(Arc::new(CallerVerifier(self.trust.clone())))
                .with_cert_resolver(self.resolver());
        config.alpn_protocols = vec![ALPN.to_vec()];
        // No resumption: the certificate of the caller is checked for each connection.
        config.session_storage = Arc::new(NoServerSessionStorage {});
        config.send_tls13_tickets = 0;
        config.max_early_data_size = 0;
        Ok(config)
    }

    /// The configuration of the outbound side: the receiver must have one of the `expected`
    /// applications. `clock` gives the time of the check. The name that a connection needs is not
    /// used.
    ///
    /// `rustls` accepts a receiver that selects no ALPN protocol. The owner of the connection must
    /// refuse it after the handshake, when `alpn_protocol()` is not [`ALPN`].
    pub fn caller(
        &self,
        expected: BTreeSet<Application>,
        clock: Arc<dyn TimeProvider>,
    ) -> Result<ClientConfig, Error> {
        let mut config =
            ClientConfig::builder_with_details(Arc::new(ring::default_provider()), clock)
                .with_protocol_versions(&[&TLS13])?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(ReceiverVerifier {
                    trust: self.trust.clone(),
                    expected,
                }))
                .with_client_cert_resolver(self.resolver());
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.enable_sni = false;
        config.resumption = Resumption::disabled();
        config.enable_early_data = false;
        Ok(config)
    }

    fn resolver(&self) -> Arc<SingleCertAndKey> {
        Arc::new(SingleCertAndKey::from(self.certified.clone()))
    }
}

/// Checks the parts of the form of §7.13 "Leaf certificate" that the check of a peer does not
/// examine. The key is examined with the key of the process. A shorter lifetime is accepted. The
/// serial number, the Subject Key Identifier and the Authority Key Identifier are not examined. No
/// decision uses them: the signature tells which root signed the certificate.
fn check_form(cert: &X509Certificate) -> Result<(Identity, Validity), &'static str> {
    if cert.signature_algorithm.algorithm != OID_SIG_ECDSA_WITH_SHA256 {
        return Err("the signature is not ECDSA with SHA-256");
    }
    if cert.subject().iter().next().is_some() {
        return Err("the subject is not empty");
    }
    let critical = matches!(
        cert.get_extension_unique(&OID_X509_EXT_SUBJECT_ALT_NAME),
        Ok(Some(san)) if san.critical
    );
    let identity = identity(cert)
        .filter(|_| critical)
        .ok_or("the SAN is not one critical SPIFFE ID")?;
    if !matches!(cert.basic_constraints(), Ok(Some(ext)) if !ext.value.ca) {
        return Err("the basic constraints are not CA:FALSE");
    }
    let digital_signature = KeyUsage { flags: 1 };
    if !matches!(cert.key_usage(), Ok(Some(ext)) if *ext.value == digital_signature) {
        return Err("the key usage is not digitalSignature");
    }
    let both = ExtendedKeyUsage {
        any: false,
        server_auth: true,
        client_auth: true,
        code_signing: false,
        email_protection: false,
        time_stamping: false,
        ocsp_signing: false,
        other: Vec::new(),
    };
    if !matches!(cert.extended_key_usage(), Ok(Some(ext)) if *ext.value == both) {
        return Err("the extended key usage is not serverAuth and clientAuth");
    }
    let validity = validity(cert);
    if validity.not_after.saturating_sub(validity.not_before) > MAX_LIFETIME {
        return Err("the lifetime is longer than 25 h");
    }
    Ok((identity, validity))
}
