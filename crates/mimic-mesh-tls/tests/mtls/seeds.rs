//! MTL-21 (certificate): the seeds of the fuzz target `mesh_certificate`
//! (`fuzz/fuzz_targets/mesh_certificate.rs`) on a stable toolchain. The checks mirror the target;
//! keep both in step.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use mimic_core::mesh::identity::Identity;
use mimic_mesh_tls::{Credentials, MeshKey, Trust, leaf_identity};

use crate::pki::{CART, NOW, PAY, account};

fn seed(name: &str) -> Vec<u8> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/mesh_certificate");
    fs::read(dir.join(name)).unwrap()
}

fn text(name: &str) -> String {
    String::from_utf8(seed(name)).unwrap()
}

#[test]
fn mtl_21_the_seed_certificate_passes_each_check() {
    // Else the target examines refusals only.
    let id = Identity::parse(CART).unwrap();
    assert_eq!(text("spiffe_id"), CART);
    let leaf = seed("leaf");
    assert_eq!(leaf_identity(&leaf), Some(id.clone()));
    let trust = Trust::new(&text("root_pem"), id.trust_domain.clone(), NOW).unwrap();
    assert_eq!(trust.check_caller(&leaf, NOW), Ok(id.account.clone()));
    let expected = BTreeSet::from([account(CART), account(PAY)]);
    assert_eq!(
        trust.check_receiver(&leaf, &expected, NOW),
        Ok(id.account.clone())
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
            if let Ok(account) = trust.check_caller(&changed, NOW) {
                assert_eq!(account, id.account, "byte {at}");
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
                Ok(Some(account)) => {
                    assert_eq!(account, id.account, "byte {at}");
                    trusted += 1;
                }
            }
        }
    }
    // The changes reach each result: no root, another root, and the root of the seed.
    assert!(refused > 0 && others > 0 && trusted > 0);
}
