//! The authority that a Secret holds (spec §7.13 "Valid Secret"): its check, the first one, and
//! the signature of a leaf. No text of this file holds a byte of the Secret.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use k8s_openapi::ByteString;
use mimic_core::mesh::identity::Identity;
use mimic_mesh_tls::{Credentials, MAX_ROOTS, MeshKey, certificates};
use p256::pkcs8::der::pem::{LineEnding, encode_string};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
    PublicKeyData, SanType,
};
use time::OffsetDateTime;
use x509_parser::certificate::X509Certificate;
use x509_parser::prelude::FromDer;

use super::EXPIRED;
use crate::certs::{CA_LIFETIME, datetime, p256_key, serial, validity};
use crate::store::sha256_hex;

/// Lifetime of a leaf after its issuance.
const LEAF_LIFETIME: Duration = Duration::from_secs(24 * 3600);
/// The identity of the certificate that checks an authority. No process gets this certificate.
const CHECK_ID: &str = "spiffe://cluster.local/ns/mimic/app/check";
const CANNOT: &str = "the authority cannot sign a certificate";
const SUBJECT: &str = "ca.crt has a subject that the controller cannot write as an issuer";

pub(crate) type Data = BTreeMap<String, ByteString>;

/// Why there is no certificate for a request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SignError {
    /// The key of the request is not one to certify.
    Key,
    /// The authority cannot sign. The text is one of a fixed list.
    Authority(&'static str),
}

/// A valid Secret. This type has no `Debug`: it holds the private key.
pub(crate) struct Authority {
    issuer: Issuer<'static, KeyPair>,
    /// The SHA-256 of the signing root.
    root: String,
    /// The end of the signing root, in Unix seconds.
    not_after: u64,
    /// The SHA-256 of each trusted root.
    trusted: BTreeSet<String>,
    /// The PEM of each trusted root, and no other text of the Secret.
    roots: String,
}

impl Authority {
    /// The data of the Secret of a new authority.
    pub fn generate(now: SystemTime) -> Result<Data, String> {
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(DnType::CommonName, "mimic mesh");
        params
            .distinguished_name
            .push(DnType::OrganizationName, "mimic");
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        validity(&mut params, now, CA_LIFETIME);
        let new = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .and_then(|key| Ok((params.self_signed(&key)?.pem(), key.serialize_pem())));
        let (root, key) = new.map_err(|_| "cannot make a new authority")?;
        Ok([
            ("ca.crt", root.clone()),
            ("ca.key", key),
            ("roots.pem", root),
        ]
        .into_iter()
        .map(|(name, pem)| (name.to_string(), ByteString(pem.into_bytes())))
        .collect())
    }

    /// The authority in the `data` of the Secret, if it is valid at `now`.
    pub fn from_data(data: &Data, now: SystemTime) -> Result<Authority, &'static str> {
        let text = |name: &str| {
            data.get(name)
                .and_then(|value| std::str::from_utf8(&value.0).ok())
                .unwrap_or_default()
        };
        let roots = certificates(text("roots.pem"), MAX_ROOTS)
            .ok_or("roots.pem does not hold 1 to 4 certificates")?;
        let ca = certificates(text("ca.crt"), 1)
            .ok_or("ca.crt does not hold one certificate")?
            .remove(0);
        if !roots.contains(&ca) {
            return Err("ca.crt is not in roots.pem");
        }
        let (_, cert) = X509Certificate::from_der(&ca).map_err(|_| "ca.crt does not parse")?;
        let key = KeyPair::from_pkcs8_pem_and_sign_algo(text("ca.key"), &PKCS_ECDSA_P256_SHA256)
            .map_err(|_| "ca.key is not a PKCS#8 key of ECDSA P-256")?;
        if key.subject_public_key_info() != cert.public_key().raw {
            return Err("ca.key is not the key of ca.crt");
        }
        if !writable(&cert) {
            return Err(SUBJECT);
        }
        let authority = Authority {
            issuer: Issuer::from_ca_cert_der(&ca, key).map_err(|_| "ca.crt cannot sign")?,
            root: sha256_hex(&ca),
            not_after: u64::try_from(cert.validity().not_after.timestamp()).unwrap_or(0),
            trusted: roots.iter().map(|root| sha256_hex(root)).collect(),
            roots: roots
                .iter()
                .map(|root| encode_string("CERTIFICATE", LineEnding::LF, root))
                .collect::<Result<_, _>>()
                .map_err(|_| "roots.pem cannot be written again")?,
        };
        if authority.expired(now) {
            return Err(EXPIRED);
        }
        authority.check(&cert, now)?;
        Ok(authority)
    }

    /// Signs a certificate and does the check of a sidecar on it, with the trusted roots. Thus an
    /// authority that the sidecars refuse is never in use.
    fn check(&self, ca: &X509Certificate, now: SystemTime) -> Result<(), &'static str> {
        let key = MeshKey::generate().map_err(|_| CANNOT)?;
        let identity = Identity::parse(CHECK_ID).ok_or(CANNOT)?;
        let leaf = self
            .sign(key.public_key(), &identity, now)
            .map_err(|_| CANNOT)?;
        // `rcgen` writes the name again: it does not keep each form of a name.
        let (_, cert) = X509Certificate::from_der(leaf.der()).map_err(|_| CANNOT)?;
        if cert.issuer().as_raw() != ca.subject().as_raw() {
            return Err(SUBJECT);
        }
        Credentials::accept(&key, &leaf.pem(), &self.roots, unix(now)).map(|_| ())
    }

    /// Certifies the key `public_key` (SubjectPublicKeyInfo, DER) for `identity`, in the form of
    /// §7.13 "Leaf certificate". The certificate never ends after the root. The root is checked
    /// here again: it can expire between two reads of the Secret.
    pub fn sign(
        &self,
        public_key: &[u8],
        identity: &Identity,
        now: SystemTime,
    ) -> Result<Certificate, SignError> {
        if self.expired(now) {
            return Err(SignError::Authority(EXPIRED));
        }
        let subject = p256_key(public_key).map_err(|_| SignError::Key)?;
        let failed = |_| SignError::Authority(CANNOT);
        let mut bytes = [0_u8; 16];
        rand::fill(&mut bytes);
        let mut params = CertificateParams::default();
        params.serial_number = Some(serial(bytes));
        // The SAN is critical, because the subject is empty.
        params.distinguished_name = DistinguishedName::new();
        params.subject_alt_names = vec![SanType::URI(
            identity.to_string().try_into().map_err(failed)?,
        )];
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        // The leaf always has a Subject Key Identifier. For a root without one, `rcgen` derives the
        // identifier from the key of the root.
        params.use_authority_key_identifier_extension = true;
        validity(&mut params, now, LEAF_LIFETIME);
        params.not_after = params.not_after.min(self.end());
        params.signed_by(&subject, &self.issuer).map_err(failed)
    }

    /// The end of the signing root.
    fn end(&self) -> OffsetDateTime {
        datetime(UNIX_EPOCH + Duration::from_secs(self.not_after))
    }

    /// The PEM of each trusted root.
    pub fn roots(&self) -> &str {
        &self.roots
    }

    pub fn expired(&self, now: SystemTime) -> bool {
        unix(now) >= self.not_after
    }

    pub fn not_after(&self) -> u64 {
        self.not_after
    }

    /// The field `root` of the log lines: the first 16 characters of the SHA-256.
    pub fn short_root(&self) -> &str {
        &self.root[..16]
    }

    /// Whether `other` has the same signing root and the same trusted roots.
    pub fn same(&self, other: &Authority) -> bool {
        self.root == other.root && self.trusted == other.trusted
    }

    /// The value of the record.
    pub fn record(&self) -> String {
        let trusted: Vec<&str> = self.trusted.iter().map(String::as_str).collect();
        trusted.join(",")
    }

    /// Whether the value `record` names one of the trusted roots.
    pub fn is_in(&self, record: &str) -> bool {
        record.split(',').any(|root| self.trusted.contains(root))
    }
}

/// Whether `rcgen` can write the types of the attributes of the subject. It panics for an OID with
/// less than two arcs, or with a first arc above 2. `x509-parser` gives such a first arc also for
/// a legal `2.x` with `x` of 40 or more.
fn writable(cert: &X509Certificate) -> bool {
    cert.subject().iter_attributes().all(|attribute| {
        attribute.attr_type().iter().is_some_and(|mut arcs| {
            arcs.next().is_some_and(|first| first <= 2) && arcs.next().is_some()
        })
    })
}

fn unix(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
