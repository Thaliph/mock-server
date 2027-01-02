//! The form of the mesh authority and of its certificates (spec §7.13 "Valid Secret", "Leaf
//! certificate"): the parts of MTL-05 and MTL-06 that need no API server.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use k8s_openapi::ByteString;
use mimic_core::mesh::identity::Identity;
use mimic_mesh_tls::MeshKey;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384, PublicKeyData, SignatureAlgorithm,
};
use time::OffsetDateTime;
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::ParsedExtension;
use x509_parser::prelude::FromDer;

use super::authority::Authority;
use super::tests_authority::{assert_signs, now};
use crate::store::sha256_hex;

const YEAR: Duration = Duration::from_secs(365 * 24 * 3600);

pub(crate) fn at(time: SystemTime) -> OffsetDateTime {
    crate::certs::datetime(time)
}

/// An authority that an operator made.
pub(crate) struct Pki {
    pub pem: String,
    der: Vec<u8>,
    key: String,
}

impl Pki {
    pub fn new() -> Pki {
        Pki::with(|_| {})
    }

    /// An authority with one change of its root.
    pub fn with(change: impl FnOnce(&mut CertificateParams)) -> Pki {
        Pki::of(&PKCS_ECDSA_P256_SHA256, change)
    }

    fn of(
        algorithm: &'static SignatureAlgorithm,
        change: impl FnOnce(&mut CertificateParams),
    ) -> Pki {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, "ops");
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        params.not_before = at(now() - Duration::from_secs(3600));
        params.not_after = at(now() + YEAR);
        change(&mut params);
        let key = KeyPair::generate_for(algorithm).unwrap();
        let cert = params.self_signed(&key).unwrap();
        Pki {
            pem: cert.pem(),
            der: cert.der().to_vec(),
            key: key.serialize_pem(),
        }
    }

    pub fn sha256(&self) -> String {
        sha256_hex(&self.der)
    }
}

/// The data of a Secret with the signing root `ca` and the trusted `roots`.
pub(crate) fn data(ca: &Pki, roots: &[&Pki]) -> BTreeMap<String, ByteString> {
    let roots: String = roots.iter().map(|root| root.pem.as_str()).collect();
    secret(&ca.pem, &ca.key, &roots)
}

fn secret(ca: &str, key: &str, roots: &str) -> BTreeMap<String, ByteString> {
    [("ca.crt", ca), ("ca.key", key), ("roots.pem", roots)]
        .map(|(name, pem)| (name.to_string(), ByteString(pem.as_bytes().to_vec())))
        .into()
}

/// The Subject Key Identifier of a certificate, empty if it has none, and the key identifier of its
/// Authority Key Identifier. None of the two extensions is critical.
pub(crate) fn key_ids(pem: &str) -> (Vec<u8>, Option<Vec<u8>>) {
    let der = mimic_mesh_tls::certificates(pem, 1).unwrap();
    let (_, cert) = X509Certificate::from_der(&der[0]).unwrap();
    let (mut subject, mut authority) = (Vec::new(), None);
    for extension in cert.extensions() {
        match extension.parsed_extension() {
            ParsedExtension::SubjectKeyIdentifier(id) => subject = id.0.to_vec(),
            ParsedExtension::AuthorityKeyIdentifier(id) => {
                authority = id.key_identifier.as_ref().map(|id| id.0.to_vec());
            }
            _ => continue,
        }
        assert!(!extension.critical);
    }
    (subject, authority)
}

fn refusal(data: &BTreeMap<String, ByteString>) -> &'static str {
    match Authority::from_data(data, now()) {
        Ok(_) => "accepted",
        Err(error) => error,
    }
}

#[test]
fn mtl_05_a_new_authority_has_the_form_of_the_spec() {
    let new = Authority::generate(now()).unwrap();
    let key = String::from_utf8(new["ca.key"].0.clone()).unwrap();
    assert!(key.starts_with("-----BEGIN PRIVATE KEY-----"));
    let pem = String::from_utf8(new["ca.crt"].0.clone()).unwrap();
    let (_, pem) = x509_parser::pem::parse_x509_pem(pem.as_bytes()).unwrap();
    let cert = pem.parse_x509().unwrap();
    let constraints = cert.basic_constraints().unwrap().unwrap().value;
    assert_eq!(
        (constraints.ca, constraints.path_len_constraint),
        (true, Some(0))
    );
    let usage = cert.key_usage().unwrap().unwrap().value;
    assert_eq!(usage.flags, 1 << 5, "keyCertSign only");
    let curve = cert.public_key().algorithm.parameters.as_ref().unwrap();
    assert_eq!(curve.as_oid().unwrap().to_string(), "1.2.840.10045.3.1.7");
    cert.verify_signature(None).unwrap();
    let start = now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    assert_eq!(cert.validity().not_before.timestamp(), start - 3600);
    assert_eq!(
        cert.validity().not_after.timestamp() - start,
        10 * YEAR.as_secs() as i64
    );
    // Each one is new.
    assert_ne!(Authority::generate(now()).unwrap()["ca.key"], new["ca.key"]);
}

#[test]
fn mtl_05_a_leaf_has_the_form_of_the_spec() {
    let pki = Pki::new();
    let authority = Authority::from_data(&data(&pki, &[&pki]), now())
        .ok()
        .unwrap();
    let id = "spiffe://cluster.local/ns/shop/app/cart";
    let identity = Identity::parse(id).unwrap();
    let key = MeshKey::generate().unwrap();
    // `assert_signs` does the check of the sidecar. It does not see the exact dates and the serial.
    assert_signs(&authority, &pki.pem);
    let serials: Vec<Vec<u8>> = (0..2)
        .map(|_| {
            let leaf = authority.sign(key.public_key(), &identity, now()).unwrap();
            let (_, cert) = X509Certificate::from_der(leaf.der()).unwrap();
            assert_eq!(cert.public_key().raw, key.public_key());
            let start = now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
            assert_eq!(cert.validity().not_before.timestamp(), start - 3600);
            assert_eq!(cert.validity().not_after.timestamp(), start + 24 * 3600);
            let constraints = cert.basic_constraints().unwrap().unwrap();
            assert!(!constraints.value.ca);
            assert_eq!(cert.raw_serial().len(), 16);
            cert.raw_serial().to_vec()
        })
        .collect();
    assert_ne!(serials[0], serials[1]);

    // Only a P-256 key gets a certificate.
    let p384 = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).unwrap();
    for other in [&p384.subject_public_key_info()[..], b"junk"] {
        assert!(authority.sign(other, &identity, now()).is_err());
    }
}

#[test]
fn mtl_02_a_leaf_names_the_key_of_a_root_without_a_key_identifier() {
    let own = Pki::new();
    // `rcgen` writes the identifier in each root: here, another OID hides it. The change breaks the
    // signature of the root, which nobody checks.
    let oid = [0x06, 0x03, 0x55, 0x1d, 0x0e];
    let hidden = with_oid(&own.der, &oid, &[0x06, 0x03, 0x55, 0x1d, 0x7f], 1);
    let root = pem(&hidden);
    assert_eq!(key_ids(&root), (Vec::new(), None));
    let read = Authority::from_data(&secret(&root, &own.key, &root), now());
    let authority = read.unwrap_or_else(|error| panic!("{error}"));
    assert_signs(&authority, &root);
    let identity = Identity::parse("spiffe://cluster.local/ns/shop/app/cart").unwrap();
    let key = MeshKey::generate().unwrap();
    let leaf = authority.sign(key.public_key(), &identity, now()).unwrap();
    // The first 20 bytes of the SHA-256 of the `SubjectPublicKeyInfo` (RFC 7093, method 1).
    let derived = |spki: &[u8]| sha256_hex(spki)[..40].to_string();
    let hex = |id: &[u8]| id.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let (_, cert) = X509Certificate::from_der(&own.der).unwrap();
    let (subject, issuer) = key_ids(&leaf.pem());
    assert_eq!(hex(&issuer.unwrap()), derived(cert.public_key().raw));
    assert_eq!(hex(&subject), derived(key.public_key()));
}

#[test]
fn mtl_06_a_secret_that_is_not_valid_is_refused_with_its_cause() {
    let (own, other) = (Pki::new(), Pki::new());
    let roots = "roots.pem does not hold 1 to 4 certificates";
    let one = "ca.crt does not hold one certificate";
    let key = "ca.key is not a PKCS#8 key of ECDSA P-256";
    assert_eq!(refusal(&data(&own, &[&own])), "accepted");
    let cases = [
        (data(&own, &[]), roots),
        (data(&own, &[&own, &other, &other, &other, &other]), roots),
        (data(&own, &[&other]), "ca.crt is not in roots.pem"),
        (secret("", &own.key, &own.pem), one),
        (
            secret(&format!("{}{}", own.pem, own.pem), &own.key, &own.pem),
            one,
        ),
        (
            secret(&own.pem, &other.key, &own.pem),
            "ca.key is not the key of ca.crt",
        ),
        (secret(&own.pem, "", &own.pem), key),
        (secret(&own.pem, &own.pem, &own.pem), key),
    ];
    for (index, (data, expected)) in cases.iter().enumerate() {
        assert_eq!(refusal(data), *expected, "case {index}");
    }
    let p384 = Pki::of(&PKCS_ECDSA_P384_SHA384, |_| {});
    assert_eq!(refusal(&data(&p384, &[&p384])), key);
    // Each key of the Secret must be present, and each one must be UTF-8.
    for (name, expected) in [("ca.crt", one), ("ca.key", key), ("roots.pem", roots)] {
        let mut without = data(&own, &[&own]);
        without.remove(name);
        assert_eq!(refusal(&without), expected);
        without.insert(name.to_string(), ByteString(vec![0xff; 40]));
        assert_eq!(refusal(&without), expected);
    }
}

#[test]
fn mtl_06_only_the_signing_root_must_be_in_its_dates() {
    let own = Pki::new();
    let second = Duration::from_secs(1);
    let expired = Pki::with(|p| p.not_after = at(now()));
    let last_second = Pki::with(|p| p.not_after = at(now() + second));
    assert_eq!(refusal(&data(&expired, &[&expired])), "ca.crt expired");
    assert_eq!(
        refusal(&data(&expired, &[&own, &expired])),
        "ca.crt expired"
    );
    assert_eq!(refusal(&data(&last_second, &[&last_second])), "accepted");
    // An old root beside the signing root, and a root of an operator with a clock that is ahead.
    assert_eq!(refusal(&data(&own, &[&expired, &own])), "accepted");
    let later = Pki::with(|p| p.not_before = at(now() + Duration::from_secs(3600)));
    assert_eq!(refusal(&data(&later, &[&later])), "accepted");
}

#[test]
fn mtl_06_an_authority_that_a_sidecar_refuses_is_not_valid() {
    let own = Pki::new();
    for is_ca in [IsCa::NoCa, IsCa::ExplicitNoCa] {
        let leaf = Pki::with(|p| p.is_ca = is_ca);
        assert_eq!(refusal(&data(&leaf, &[&leaf])), "a root is not a CA");
        assert_eq!(refusal(&data(&own, &[&own, &leaf])), "a root is not a CA");
    }
    // Two attributes `CN` in the subject: `rcgen` keeps one of them, so no sidecar would find the
    // issuer. The change of one byte breaks the signature of the root, which nobody checks.
    let two = Pki::with(|p| {
        p.distinguished_name.push(DnType::OrganizationName, "team");
    });
    let organization = [0x06, 0x03, 0x55, 0x04, 0x0a];
    let pem = pem(&with_oid(
        &two.der,
        &organization,
        &[0x06, 0x03, 0x55, 0x04, 0x03],
        2,
    ));
    assert_eq!(
        refusal(&secret(&pem, &two.key, &pem)),
        "ca.crt has a subject that the controller cannot write as an issuer"
    );
}

/// The DER `der` with each of the `times` occurrences of `from` replaced with `to`. Both have the
/// same length.
fn with_oid(der: &[u8], from: &[u8], to: &[u8], times: usize) -> Vec<u8> {
    let mut der = der.to_vec();
    let mut found = 0;
    for start in 0..der.len() - from.len() {
        if der[start..].starts_with(from) {
            der[start..start + from.len()].copy_from_slice(to);
            found += 1;
        }
    }
    assert_eq!(found, times);
    der
}

fn pem(der: &[u8]) -> String {
    use base64::Engine;
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        base64::engine::general_purpose::STANDARD.encode(der)
    )
}

#[test]
fn mtl_06_a_subject_that_the_controller_cannot_write_is_refused() {
    let own = Pki::new();
    let name = [0x06, 0x03, 0x55, 0x04, 0x03];
    for (oid, case) in [
        (
            [0x06, 0x03, 0x88, 0x04, 0x03],
            "2.5xx: two bytes for the second arc",
        ),
        (
            [0x06, 0x03, 0x78, 0x04, 0x03],
            "2.40: a first byte above 119",
        ),
        ([0x06, 0x03, 0xff, 0xff, 0x7f], "a large second arc"),
    ] {
        let pem = pem(&with_oid(&own.der, &name, &oid, 2));
        assert_eq!(
            refusal(&secret(&pem, &own.key, &pem)),
            "ca.crt has a subject that the controller cannot write as an issuer",
            "{case}"
        );
    }
    // An OID with one arc: the value of the attribute takes the two bytes that are left.
    for (oid, value) in [(vec![0x06, 0x01, 0x00], "0"), (vec![0x06, 0x00], "none")] {
        let subject = [&oid[..], &[0x0c, 0x08 - oid.len() as u8 - 2], b"operators"].concat();
        let start = [&name[..], &[0x0c, 0x03], b"ops"].concat();
        let pem = pem(&with_oid(&own.der, &start, &subject[..start.len()], 2));
        assert_eq!(
            refusal(&secret(&pem, &own.key, &pem)),
            "ca.crt has a subject that the controller cannot write as an issuer",
            "{value}"
        );
    }
}

#[test]
fn mtl_06_no_content_of_the_root_is_a_panic() {
    let own = Pki::with(|p| {
        p.distinguished_name.push(DnType::OrganizationName, "team");
    });
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below as u64) as usize
    };
    for _ in 0..5_000 {
        let mut der = own.der.clone();
        for _ in 0..=random(4) {
            let at = random(der.len());
            match random(3) {
                0 => der[at] = random(256) as u8,
                1 => drop(der.remove(at)),
                _ => der.insert(at, random(256) as u8),
            }
        }
        let pem = pem(&der);
        refusal(&secret(&pem, &own.key, &pem));
    }
}

#[test]
fn mtl_06_other_text_in_the_secret_is_not_an_error() {
    let own = Pki::new();
    // An operator adds the key of the new root to `roots.pem` by mistake.
    let roots = format!("# the root of 2027\n{}{}", own.key, own.pem);
    let mixed = secret(&own.pem, &own.key, &roots);
    let authority = Authority::from_data(&mixed, now()).ok().unwrap();
    assert_eq!(authority.record(), own.sha256());
    // The answer of the certificate route has the certificate only.
    assert_eq!(authority.roots(), own.pem);
    // A root that is there twice is in the record once.
    let twice = Authority::from_data(&data(&own, &[&own, &own]), now())
        .ok()
        .unwrap();
    assert_eq!(twice.record(), own.sha256());
}
