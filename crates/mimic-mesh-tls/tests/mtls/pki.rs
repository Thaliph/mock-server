//! An authority of a test, and its certificates.

use std::sync::Arc;
use std::time::Duration;

use mimic_core::mesh::identity::{Application, Identity};
use mimic_mesh_tls::{Credentials, MeshKey};
use rcgen::{
    BasicConstraints, CertificateParams, CustomExtension, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
    SanType, SignatureAlgorithm, SubjectPublicKeyInfo,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::sign::CertifiedKey;
use rustls::time_provider::TimeProvider;
use time::OffsetDateTime;

/// The time of each test.
pub const NOW: u64 = 1_800_000_000;
pub const HOUR: u64 = 3600;
pub const CART: &str = "spiffe://cluster.local/ns/shop/app/cart";
pub const PAY: &str = "spiffe://cluster.local/ns/shop/app/pay";
pub const LOAD: &str = "spiffe://cluster.local/ns/shop/app/mimic_load";

#[derive(Debug)]
struct Fixed;

impl TimeProvider for Fixed {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(Duration::from_secs(NOW)))
    }
}

pub fn clock() -> Arc<dyn TimeProvider> {
    Arc::new(Fixed)
}

pub fn at(secs: u64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(secs as i64).unwrap()
}

pub fn uri(id: &str) -> SanType {
    SanType::URI(id.try_into().unwrap())
}

pub fn dns(name: &str) -> SanType {
    SanType::DnsName(name.try_into().unwrap())
}

pub fn application(id: &str) -> Application {
    Identity::parse(id).unwrap().application
}

/// A certificate of the form of §7.13 "Leaf certificate".
pub fn leaf(id: &str) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params.subject_alt_names = vec![uri(id)];
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    params.not_before = at(NOW - HOUR);
    params.not_after = at(NOW + 24 * HOUR);
    params
}

/// A leaf of `id` whose SAN extension holds the bytes `value`.
pub fn raw_san(id: &str, value: Vec<u8>, critical: bool) -> CertificateParams {
    let mut san = CustomExtension::from_oid_content(&[2, 5, 29, 17], value);
    san.set_criticality(critical);
    let mut params = leaf(id);
    params.subject_alt_names.clear();
    params.custom_extensions = vec![san];
    params
}

/// The DER of a SAN with the one URI `id`.
pub fn san_value(id: &str) -> Vec<u8> {
    let length = u8::try_from(id.len()).unwrap();
    [&[0x30, length + 2, 0x86, length], id.as_bytes()].concat()
}

pub fn ca() -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    // Each authority has the same name: a check of the name of the issuer is not sufficient.
    params
        .distinguished_name
        .push(DnType::CommonName, "mimic mesh");
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.not_before = at(NOW - HOUR);
    params.not_after = at(NOW + 24 * 365 * HOUR);
    params
}

pub struct Authority {
    pub issuer: Issuer<'static, KeyPair>,
    pub pem: String,
}

impl Authority {
    pub fn new() -> Authority {
        Authority::with(&ca(), &PKCS_ECDSA_P256_SHA256)
    }

    pub fn with(params: &CertificateParams, algorithm: &'static SignatureAlgorithm) -> Authority {
        let key = KeyPair::generate_for(algorithm).unwrap();
        let cert = params.self_signed(&key).unwrap();
        Authority {
            pem: cert.pem(),
            issuer: Issuer::new(params.clone(), key),
        }
    }

    /// The first 16 hex characters of the SHA-256 of the root.
    pub fn name(&self) -> String {
        let root = CertificateDer::from_pem_slice(self.pem.as_bytes()).unwrap();
        let digest = ring::digest::digest(&ring::digest::SHA256, &root);
        let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        hex[..16].to_string()
    }

    /// The answer of the controller for `key`: the PEM of a certificate.
    pub fn sign(&self, params: &CertificateParams, key: &MeshKey) -> String {
        let spki = SubjectPublicKeyInfo::from_der(key.public_key()).unwrap();
        params.signed_by(&spki, &self.issuer).unwrap().pem()
    }

    /// What a mimic process of the application `id` holds.
    pub fn credentials(&self, id: &str) -> Credentials {
        let key = MeshKey::generate().unwrap();
        let answer = self.sign(&leaf(id), &key);
        Credentials::accept(&key, &answer, &self.pem, NOW).unwrap()
    }

    /// A certificate and its key for a peer that does not use the crate.
    pub fn certify(&self, params: &CertificateParams) -> CertifiedKey {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        certified(vec![cert.der().clone()], &key)
    }
}

pub fn certified(chain: Vec<CertificateDer<'static>>, key: &KeyPair) -> CertifiedKey {
    let der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let signer = rustls::crypto::ring::sign::any_ecdsa_type(&der).unwrap();
    CertifiedKey::new(chain, signer)
}
