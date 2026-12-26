//! The check of the certificate of a peer (spec §7.13 "The receiver", "The caller").

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use ::ring::digest::{SHA256, digest};
use mimic_core::mesh::identity::{Application, Identity, TrustDomain};
use mimic_core::mesh::tls::Reason;
use mimic_core::proxy::tls::Validity;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::verify_server_cert_signed_by_trust_anchor;
use rustls::crypto::{WebPkiSupportedAlgorithms, ring, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{ParsedCertificate, WebPkiClientVerifier};
use rustls::{
    DigitallySignedStruct, DistinguishedName, Error, PeerIncompatible, RootCertStore,
    SignatureScheme,
};
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::{GeneralName, SubjectAlternativeName};
use x509_parser::oid_registry::OID_X509_EXT_SUBJECT_ALT_NAME;
use x509_parser::prelude::FromDer;
use x509_parser::time::ASN1Time;

use crate::reason::{failure_reason, refusal};

/// The most trusted roots of the authority, and thus of an answer (spec §7.13 "The mesh authority").
pub const MAX_ROOTS: usize = 4;

/// What a process trusts: the roots of the authority, and its own trust domain.
pub struct Trust {
    trust_domain: TrustDomain,
    roots: Arc<RootCertStore>,
    /// The name of each root of the store, in the same order.
    names: Vec<String>,
    /// The check of the chain of a caller.
    callers: Arc<dyn ClientCertVerifier>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl Trust {
    /// Trusts those of the 1 to 4 certificates of `roots` (PEM) that did not expire at `now` (Unix
    /// seconds). Each one must be a CA. `webpki` examines neither of the two for a root.
    pub fn new(roots: &str, trust_domain: TrustDomain, now: u64) -> Result<Trust, &'static str> {
        let certificates =
            certificates(roots, MAX_ROOTS).ok_or("the answer does not hold 1 to 4 roots")?;
        let mut store = RootCertStore::empty();
        let mut names = Vec::new();
        for root in certificates {
            let (_, cert) =
                X509Certificate::from_der(&root).map_err(|_| "a root does not parse")?;
            if !matches!(cert.basic_constraints(), Ok(Some(ext)) if ext.value.ca) {
                return Err("a root is not a CA");
            }
            // An old root can stay beside the new one: alone, it must not stop the renewals. A root
            // that is not valid yet shows a late clock, and the dates of each leaf are checked.
            if now < validity(&cert).not_after {
                names.push(root_name(&root));
                store.add(root).map_err(|_| "a root does not parse")?;
            }
        }
        if store.is_empty() {
            return Err("each root expired");
        }
        let roots = Arc::new(store);
        let provider = Arc::new(ring::default_provider());
        let algorithms = provider.signature_verification_algorithms;
        let callers = WebPkiClientVerifier::builder_with_provider(roots.clone(), provider)
            .build()
            .map_err(|_| "no verifier for these roots")?;
        Ok(Trust {
            trust_domain,
            roots,
            names,
            callers,
            algorithms,
        })
    }

    /// The application of a caller, from its certificate `leaf` (DER), at `now` (Unix seconds).
    pub fn check_caller(&self, leaf: &[u8], now: u64) -> Result<Application, Reason> {
        // Only a root signs a leaf (its path length is 0), and `webpki` does not read the path
        // length of a root: the other certificates of the peer are never used.
        self.callers
            .verify_client_cert(&CertificateDer::from(leaf), &[], unix(now))
            .map_err(|e| failure_reason(&e))?;
        self.application(leaf)
    }

    /// The application of a receiver, from its certificate `leaf` (DER), at `now` (Unix seconds).
    /// It must be one of `expected`.
    pub fn check_receiver(
        &self,
        leaf: &[u8],
        expected: &BTreeSet<Application>,
        now: u64,
    ) -> Result<Application, Reason> {
        self.check_chain(leaf, &self.roots, now)
            .map_err(|e| failure_reason(&e))?;
        let application = self.application(leaf)?;
        if !expected.contains(&application) {
            return Err(Reason::IdentityMismatch);
        }
        Ok(application)
    }

    fn check_chain(&self, leaf: &[u8], roots: &RootCertStore, now: u64) -> Result<(), Error> {
        verify_server_cert_signed_by_trust_anchor(
            &ParsedCertificate::try_from(&CertificateDer::from(leaf))?,
            roots,
            // As for a caller.
            &[],
            unix(now),
            self.algorithms.all,
        )
    }

    /// The names of the trusted roots, in the order of the answer.
    pub(crate) fn names(&self) -> &[String] {
        &self.names
    }

    /// The name of the root that signed `leaf` (DER). The roots can have one subject, and the key
    /// identifiers are not checked, so only the signature tells.
    pub(crate) fn signer(&self, leaf: &[u8], now: u64) -> Option<&str> {
        let one = |root| RootCertStore { roots: vec![root] };
        self.roots
            .roots
            .iter()
            .zip(&self.names)
            .find(|(root, _)| self.check_chain(leaf, &one((*root).clone()), now).is_ok())
            .map(|(_, name)| name.as_str())
    }

    /// The application in `leaf`. A root signed it, it is valid now, and `webpki` found the usage
    /// of its side in its extended key usage, if it has this extension.
    fn application(&self, leaf: &[u8]) -> Result<Application, Reason> {
        let (_, cert) = X509Certificate::from_der(leaf).map_err(|_| Reason::Untrusted)?;
        // `webpki` accepts each usage for a certificate without the extension.
        if !matches!(cert.extended_key_usage(), Ok(Some(_))) {
            return Err(Reason::Untrusted);
        }
        identity(&cert)
            .filter(|id| id.trust_domain == self.trust_domain)
            .map(|id| id.application)
            .ok_or(Reason::InvalidIdentity)
    }

    fn check_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }
}

impl fmt::Debug for Trust {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Trust")
            .field("trust_domain", &self.trust_domain)
            .field("roots", &self.roots.len())
            .finish_non_exhaustive()
    }
}

/// The name of a root in a log line and a metric: the first 16 hex characters of the SHA-256 of its
/// DER.
fn root_name(root: &[u8]) -> String {
    let digest = digest(&SHA256, root);
    let start = &digest.as_ref()[..8];
    start.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unix(now: u64) -> UnixTime {
    UnixTime::since_unix_epoch(Duration::from_secs(now))
}

/// The 1 to `max` certificates of `pem`. `None` for another number, or if the PEM is not valid.
pub fn certificates(pem: &str, max: usize) -> Option<Vec<CertificateDer<'static>>> {
    let certificates: Vec<_> = CertificateDer::pem_slice_iter(pem.as_bytes())
        .take(max + 1)
        .collect::<Result<_, _>>()
        .ok()?;
    (1..=max)
        .contains(&certificates.len())
        .then_some(certificates)
}

pub(crate) fn validity(cert: &X509Certificate) -> Validity {
    let unix = |time: ASN1Time| u64::try_from(time.timestamp()).unwrap_or(0);
    Validity {
        not_before: unix(cert.validity().not_before),
        not_after: unix(cert.validity().not_after),
    }
}

/// The identity in the certificate `leaf` (DER), if its SAN is exactly one entry, a SPIFFE ID.
/// This does not check who signed the certificate.
pub fn leaf_identity(leaf: &[u8]) -> Option<Identity> {
    let (_, cert) = X509Certificate::from_der(leaf).ok()?;
    identity(&cert)
}

/// The names of all types count here. `valid_uri_names` of `webpki` gives the URI entries only, so
/// it cannot show that there is no other entry.
pub(crate) fn identity(cert: &X509Certificate) -> Option<Identity> {
    let san = cert
        .get_extension_unique(&OID_X509_EXT_SUBJECT_ALT_NAME)
        .ok()??;
    let (rest, names) = SubjectAlternativeName::from_der(san.value).ok()?;
    match (rest, names.general_names.as_slice()) {
        ([], [GeneralName::URI(uri)]) => Identity::parse(uri),
        _ => None,
    }
}

/// The configurations have TLS 1.3 only, so `rustls` never asks for a check of TLS 1.2.
fn tls12() -> Error {
    PeerIncompatible::ServerTlsVersionIsDisabledByOurConfig.into()
}

/// The check of the caller, in the receiver.
#[derive(Debug)]
pub(crate) struct CallerVerifier(pub(crate) Arc<Trust>);

impl ClientCertVerifier for CallerVerifier {
    /// A caller has one certificate: a list of authorities does not help it.
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.0
            .check_caller(end_entity, now.as_secs())
            .map_err(refusal)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(tls12())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0.check_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.algorithms.supported_schemes()
    }
}

/// The check of the receiver, in the caller.
#[derive(Debug)]
pub(crate) struct ReceiverVerifier {
    pub(crate) trust: Arc<Trust>,
    pub(crate) expected: BTreeSet<Application>,
}

impl ServerCertVerifier for ReceiverVerifier {
    /// The expected applications replace the name of the server, which the mesh does not use.
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.trust
            .check_receiver(end_entity, &self.expected, now.as_secs())
            .map_err(refusal)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(tls12())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.trust.check_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.trust.algorithms.supported_schemes()
    }
}
