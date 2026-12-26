//! The check of the answer of the controller (spec §7.13 "Check of the answer"): the rows of
//! MTL-10 that do not need the process, and each other part of the form of a leaf.

use mimic_mesh_tls::{Credentials, MeshKey};
use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384,
};

use crate::pki::{
    Authority, CART, HOUR, NOW, PAY, application, at, ca, dns, leaf, raw_san, san_value, uri,
};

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
    // `webpki` accepts a leaf without the basic constraints: it reads them as `CA:FALSE`.
    let constraints = "the basic constraints are not CA:FALSE";
    for is_ca in [IsCa::NoCa, ca().is_ca] {
        assert_eq!(changed(&authority, |p| p.is_ca = is_ca), constraints);
    }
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
    let authority = Authority::with(&ca(), &PKCS_ECDSA_P384_SHA384);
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

/// An authority whose root has one change.
fn authority(change: impl FnOnce(&mut CertificateParams)) -> Authority {
    let mut params = ca();
    change(&mut params);
    Authority::with(&params, &PKCS_ECDSA_P256_SHA256)
}

#[test]
fn mtl_10_a_root_that_is_not_a_ca_is_refused() {
    let valid = Authority::new();
    for is_ca in [IsCa::NoCa, IsCa::ExplicitNoCa] {
        let other = authority(|p| p.is_ca = is_ca);
        assert_eq!(changed(&other, |_| {}), "a root is not a CA", "{is_ca:?}");
        // Also beside the valid root of the leaf, and also after its end.
        let expired = authority(|p| {
            p.is_ca = is_ca;
            p.not_after = at(NOW);
        });
        for other in [other, expired] {
            let key = MeshKey::generate().unwrap();
            let answer = valid.sign(&leaf(CART), &key);
            let roots = format!("{}{}", valid.pem, other.pem);
            assert_eq!(refusal(&key, &answer, &roots), "a root is not a CA");
        }
    }
}

#[test]
fn mtl_10_an_expired_root_is_skipped_and_refused_only_without_another_one() {
    let valid = Authority::new();
    let ends = |secs| authority(|p| p.not_after = at(secs));
    let (expired, last_second) = (ends(NOW), ends(NOW + 1));
    assert_eq!(changed(&expired, |_| {}), "each root expired");
    assert_eq!(changed(&last_second, |_| {}), "accepted");

    // The old root can stay in the answer after a change of the authority, in each order.
    for roots in [[&expired, &valid], [&valid, &expired]] {
        let roots = roots.map(|a| a.pem.as_str()).concat();
        let key = MeshKey::generate().unwrap();
        let own = Credentials::accept(&key, &valid.sign(&leaf(CART), &key), &roots, NOW).unwrap();
        assert_eq!(own.identity().application, application(CART));
        // It is not trusted: a leaf that it signed is refused.
        let answer = expired.sign(&leaf(CART), &key);
        assert_eq!(refusal(&key, &answer, &roots), "untrusted");
    }
    // A skipped root counts for the limit of 4.
    let key = MeshKey::generate().unwrap();
    let roots = expired.pem.repeat(4) + &valid.pem;
    assert_eq!(
        refusal(&key, &valid.sign(&leaf(CART), &key), &roots),
        "the answer does not hold 1 to 4 roots"
    );
}

#[test]
fn mtl_10_a_root_that_is_not_valid_yet_is_accepted() {
    // The clock of the process is behind the one of the controller.
    let new = authority(|p| p.not_before = at(NOW + HOUR));
    assert_eq!(changed(&new, |_| {}), "accepted");
}

#[test]
fn mtl_46_the_credentials_name_their_roots_and_the_one_that_signed() {
    let valid = Authority::new();
    let (other, expired) = (Authority::new(), authority(|p| p.not_after = at(NOW)));
    let (own, second) = (valid.name(), other.name());
    assert_eq!(own.len(), 16);
    // The roots have one subject, so their order must not decide.
    for (roots, names) in [
        ([&expired, &other, &valid], [&second, &own]),
        ([&valid, &expired, &other], [&own, &second]),
    ] {
        let key = MeshKey::generate().unwrap();
        let roots = roots.map(|a| a.pem.as_str()).concat();
        let held = Credentials::accept(&key, &valid.sign(&leaf(CART), &key), &roots, NOW).unwrap();
        assert_eq!(held.root(), own);
        assert_eq!(held.roots().iter().collect::<Vec<_>>(), names);
    }
}
