//! MTL-21 (certificate): the seeds of the fuzz target `mesh_certificate`
//! (`fuzz/fuzz_targets/mesh_certificate.rs`) on a stable toolchain. The checks mirror the target;
//! keep both in step.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use mimic_core::mesh::certificate::requested_key;
use mimic_core::mesh::identity::Identity;
use mimic_mesh_tls::{Credentials, MeshKey, Trust, leaf_identity};
use rcgen::KeyPair;

use crate::pki::{Authority, CART, NOW, PAY, application, leaf};

fn path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/seeds/mesh_certificate")
        .join(name)
}

fn seed(name: &str) -> Vec<u8> {
    fs::read(path(name)).unwrap()
}

fn text(name: &str) -> String {
    String::from_utf8(seed(name)).unwrap()
}

/// Makes the five seeds again, with new keys that nobody keeps. Necessary when the form of a leaf
/// or of an identity changes:
/// `cargo test -p mimic-mesh-tls --test mtls write_the_seeds -- --ignored`.
#[test]
#[ignore = "writes the seeds of the fuzz target"]
fn mtl_21_write_the_seeds() {
    let authority = Authority::new();
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = leaf(CART).signed_by(&key, &authority.issuer).unwrap();
    fs::write(path("spiffe_id"), CART).unwrap();
    fs::write(path("leaf"), cert.der()).unwrap();
    fs::write(path("leaf_pem"), cert.pem()).unwrap();
    fs::write(path("root_pem"), &authority.pem).unwrap();
    // The lines between the two marks of the PEM are the base64 of the DER.
    let pem = key.public_key_pem();
    let key: String = pem.lines().filter(|line| !line.starts_with('-')).collect();
    fs::write(path("request"), format!(r#"{{"public_key":"{key}"}}"#)).unwrap();
}

#[test]
fn mtl_21_no_changed_byte_of_a_request_gives_another_type_of_key() {
    let request = seed("request");
    let key = requested_key(&request).unwrap();
    assert_eq!(key.len(), 91);
    let (mut refused, mut points) = (0, 0);
    for at in 0..request.len() {
        for value in [0, b'"', b'\\', b'=', b'A', 0x80, 0xff, request[at] ^ 1] {
            let mut changed = request.clone();
            changed[at] = value;
            match requested_key(&changed) {
                Err(_) => refused += 1,
                // The 64 bytes of the point.
                Ok(other) => {
                    assert_eq!((other.len(), &other[..27]), (91, &key[..27]), "byte {at}");
                    points += usize::from(other != key);
                }
            }
        }
    }
    assert!(refused > 0 && points > 0);
    for end in 0..request.len() {
        assert!(requested_key(&request[..end]).is_err(), "{end} bytes");
    }
}

#[test]
fn mtl_21_the_seed_certificate_passes_each_check() {
    // Else the target examines refusals only.
    let id = Identity::parse(CART).unwrap();
    assert_eq!(text("spiffe_id"), CART);
    let leaf = seed("leaf");
    assert_eq!(leaf_identity(&leaf), Some(id.clone()));
    let trust = Trust::new(&text("root_pem"), id.trust_domain.clone(), NOW).unwrap();
    assert_eq!(trust.check_caller(&leaf, NOW), Ok(id.application.clone()));
    let expected = BTreeSet::from([application(CART), application(PAY)]);
    assert_eq!(
        trust.check_receiver(&leaf, &expected, NOW),
        Ok(id.application.clone())
    );
    // The form, the SAN included, is checked before the key.
    let key = MeshKey::generate().unwrap();
    let refused = Credentials::accept(&key, &text("leaf_pem"), &text("root_pem"), NOW);
    assert_eq!(refused.err(), Some("the certificate is for another key"));
}

#[test]
fn mtl_21_no_changed_byte_gives_another_identity() {
    let id = Identity::parse(CART).unwrap();
    let trust = Trust::new(&text("root_pem"), id.trust_domain.clone(), NOW).unwrap();
    let leaf = seed("leaf");
    let mut names = 0;
    for at in 0..leaf.len() {
        for value in [0, 1, 0x7f, 0x80, 0xff, leaf[at] ^ 1, leaf[at] ^ 0x20] {
            let mut changed = leaf.clone();
            changed[at] = value;
            if let Ok(application) = trust.check_caller(&changed, NOW) {
                assert_eq!(application, id.application, "byte {at}");
            }
            if let Some(name) = leaf_identity(&changed) {
                let name = name.to_string();
                assert!(changed.windows(name.len()).any(|w| w == name.as_bytes()));
                names += usize::from(name != CART);
            }
        }
    }
    assert!(names > 0, "the reader of the SAN sees the changed bytes");
    for end in 0..leaf.len() {
        assert_eq!(leaf_identity(&leaf[..end]), None, "{end} bytes");
        assert!(trust.check_caller(&leaf[..end], NOW).is_err());
    }
}

#[test]
fn mtl_21_no_changed_root_gives_another_identity() {
    let id = Identity::parse(CART).unwrap();
    let (root, leaf) = (text("root_pem"), seed("leaf"));
    let check = |roots: &str| {
        Trust::new(roots, id.trust_domain.clone(), NOW)
            .map(|trust| trust.check_caller(&leaf, NOW).ok())
    };
    let (mut refused, mut trusted, mut others) = (0, 0, 0);
    for at in 0..root.len() {
        for value in [b'A', b'/', b'-', b'\n', 0x80] {
            let mut changed = root.clone().into_bytes();
            changed[at] = value;
            match check(&String::from_utf8_lossy(&changed)) {
                Err(_) => refused += 1,
                Ok(None) => others += 1,
                Ok(Some(application)) => {
                    assert_eq!(application, id.application, "byte {at}");
                    trusted += 1;
                }
            }
        }
    }
    // The changes reach each result: no root, another root, and the root of the seed.
    assert!(refused > 0 && others > 0 && trusted > 0);
}
