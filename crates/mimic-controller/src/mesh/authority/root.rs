//! The authority that a Secret holds (spec §7.13 "Valid Secret"): its check, the first one, and
//! the signature of a leaf. No text of this file holds a byte of the Secret.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use k8s_openapi::ByteString;
use mimic_core::mesh::identity::Identity;
use mimic_mesh_tls::{Credentials, MAX_ROOTS, MeshKey, certificates};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
    PublicKeyData, SanType,
};
use x509_parser::certificate::X509Certificate;
use x509_parser::prelude::FromDer;

use crate::certs::datetime;
use crate::store::sha256_hex;
use crate::tls_ca::{ROOT_LIFETIME, SKEW, p256_key, serial};

/// Lifetime of a leaf after its issuance.
const LEAF_LIFETIME: Duration = Duration::from_secs(24 * 3600);
/// The identity of the certificate that checks an authority. No process gets this certificate.
const CHECK_ID: &str = "spiffe://cluster.local/ns/mimic/app/check";

pub(crate) type Data = BTreeMap<String, ByteString>;

/// A valid Secret. This type has no `Debug`: it holds the private key.
pub(crate) struct Authority {
    issuer: Issuer<'static, KeyPair>,
    /// The SHA-256 of the signing root.
    root: String,
    /// The end of the signing root, in Unix seconds.
    not_after: u64,
    /// The SHA-256 of each trusted root.
    trusted: BTreeSet<String>,
}

impl Authority {
    /// The data of the Secret of a new authority.
    pub fn generate(_now: SystemTime) -> Result<Data, String> {
        Err("not implemented".to_string())
    }

    /// The authority in the `data` of the Secret, if it is valid at `now`.
    pub fn from_data(_data: &Data, _now: SystemTime) -> Result<Authority, &'static str> {
        Err("not implemented")
    }

    /// Certifies the key `public_key` (SubjectPublicKeyInfo, DER) for `identity`, in the form of
    /// §7.13 "Leaf certificate".
    pub fn sign(
        &self,
        _public_key: &[u8],
        _identity: &Identity,
        _now: SystemTime,
    ) -> Result<Certificate, String> {
        Err("not implemented".to_string())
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

fn unix(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
