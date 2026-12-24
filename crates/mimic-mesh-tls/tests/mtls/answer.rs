//! The check of the answer of the controller (spec §7.13 "Check of the answer"): the rows of
//! MTL-10 that do not need the process, and each other part of the form of a leaf.

use mimic_mesh_tls::{Credentials, MeshKey};
use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyUsagePurpose, PKCS_ECDSA_P384_SHA384,
};

use crate::pki::{Authority, CART, HOUR, NOW, PAY, at, ca, dns, leaf, raw_san, san_value, uri};

fn refusal(key: &MeshKey, certificate: &str, roots: &str) -> &'static str {
    match Credentials::accept(key, certificate, roots, NOW) {
        Ok(_) => "accepted",
        Err(reason) => reason,
    }
}

/// The refusal of a leaf of `authority` with one change.
fn changed(authority: &Authority, change: impl FnOnce(&mut CertificateParams)) -> &'static str {
    let key = MeshKey::generate().unwrap();
    let mut params = leaf(CART);
    change(&mut params);
    refusal(&key, &authority.sign(&params, &key), &authority.pem)
}

#[test]
fn mtl_10_a_valid_answer_gives_the_identity_and_the_validity() {
    let authority = Authority::new();
    let own = authority.credentials(CART);
    assert_eq!(own.identity().to_string(), CART);
    assert_eq!(own.validity().not_before, NOW - HOUR);
    assert_eq!(own.validity().not_after, NOW + 24 * HOUR);
    // The tests of the renewal use short certificates.
    assert_eq!(
        changed(&authority, |p| p.not_after = at(NOW + 24)),
        "accepted"
    );
}

#[test]
fn mtl_10_each_key_is_new() {
    let (a, b) = (MeshKey::generate().unwrap(), MeshKey::generate().unwrap());
    assert_ne!(a.public_key(), b.public_key());
    // The DER of a P-256 `SubjectPublicKeyInfo` has 91 bytes.
    assert_eq!(a.public_key().len(), 91);
}

#[test]
fn mtl_10_a_leaf_for_another_key_or_another_authority_is_refused() {
    let authority = Authority::new();
    let (own, other) = (MeshKey::generate().unwrap(), MeshKey::generate().unwrap());
    let answer = authority.sign(&leaf(CART), &other);
    assert_eq!(
        refusal(&own, &answer, &authority.pem),
        "the certificate is for another key"
    );
    let answer = authority.sign(&leaf(CART), &own);
    assert_eq!(refusal(&own, &answer, &Authority::new().pem), "untrusted");
    assert_eq!(refusal(&own, &answer, &authority.pem), "accepted");
}

#[test]
fn mtl_10_a_leaf_that_is_not_valid_now_is_refused() {
    let authority = Authority::new();
    for (from, to) in [
        (NOW - 2 * HOUR, NOW - 1),
        (NOW - HOUR, NOW),
        (NOW + 1, NOW + HOUR),
    ] {
        let refused = changed(&authority, |p| {
            p.not_before = at(from);
            p.not_after = at(to);
        });
        assert_eq!(refused, "expired", "{from} {to}");
    }
}

#[test]
fn mtl_10_a_leaf_of_another_form_is_refused() {
    let authority = Authority::new();
    let san = "the SAN is not one critical SPIFFE ID";
    assert_eq!(
        changed(&authority, |p| p.subject_alt_names =
            vec![uri(CART), uri(PAY)]),
        san
    );
    assert_eq!(
        changed(&authority, |p| p.subject_alt_names =
            vec![uri(CART), dns("a.b")]),
        san
    );
    assert_eq!(changed(&authority, |p| p.subject_alt_names.clear()), san);
    let raw = |critical| {
        changed(&authority, |p| {
            *p = raw_san(CART, san_value(CART), critical)
        })
    };
    assert_eq!((raw(true), raw(false)), ("accepted", san));
    let subject = changed(&authority, |p| {
        p.distinguished_name.push(DnType::CommonName, "cart");
    });
    assert_eq!(subject, "the subject is not empty");
    assert_eq!(changed(&authority, |p| p.is_ca = ca().is_ca), "untrusted");
    for usages in [
        vec![],
        vec![KeyUsagePurpose::KeyCertSign],
        vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyCertSign,
        ],
    ] {
        assert_eq!(
            changed(&authority, |p| p.key_usages = usages),
            "the key usage is not digitalSignature"
        );
    }
    let (server, client) = (
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    for usages in [
        vec![],
        vec![server.clone()],
        vec![client.clone()],
        vec![server.clone(), client.clone(), ExtendedKeyUsagePurpose::Any],
        vec![server, client, ExtendedKeyUsagePurpose::CodeSigning],
    ] {
        assert_eq!(
            changed(&authority, |p| p.extended_key_usages = usages),
            "the extended key usage is not serverAuth and clientAuth"
        );
    }
    assert_eq!(
        changed(&authority, |p| p.not_after = at(NOW + 24 * HOUR + 1)),
        "the lifetime is longer than 25 h"
    );
}

#[test]
fn mtl_10_a_signature_that_is_not_ecdsa_p256_with_sha_256_is_refused() {
    let authority = Authority::with_key(&PKCS_ECDSA_P384_SHA384);
    assert_eq!(
        changed(&authority, |_| {}),
        "the signature is not ECDSA with SHA-256"
    );
}

#[test]
fn mtl_10_the_answer_has_one_certificate_and_1_to_4_roots() {
    let authority = Authority::new();
    let key = MeshKey::generate().unwrap();
    let answer = authority.sign(&leaf(CART), &key);
    let one = "the answer does not hold one certificate";
    let roots = "the answer does not hold 1 to 4 roots";
    for certificate in ["", "no PEM", &format!("{answer}{answer}")] {
        assert_eq!(refusal(&key, certificate, &authority.pem), one);
    }
    for (count, expected) in [(0, roots), (1, "accepted"), (4, "accepted"), (5, roots)] {
        // The root of the leaf is the last one.
        let mut pem: String = (1..count).map(|_| Authority::new().pem).collect();
        if count > 0 {
            pem.push_str(&authority.pem);
        }
        assert_eq!(refusal(&key, &answer, &pem), expected, "{count} roots");
    }
    let broken = authority.pem.replacen("MII", "!!!", 1);
    assert_eq!(refusal(&key, &answer, &broken), roots);
    // PEM that holds no certificate in its base64.
    let empty = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
    assert_eq!(
        refusal(&key, empty, &authority.pem),
        "the certificate does not parse"
    );
    assert_eq!(refusal(&key, &answer, empty), "a root does not parse");
}
