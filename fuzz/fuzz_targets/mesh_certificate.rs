//! Fuzz target for the check of a mesh certificate and the parser of SPIFFE IDs (spec MTL-21,
//! §7.13).
//!
//! The input is read six ways:
//!
//! 1. as a SPIFFE ID: a name that the parser accepts is written back with the same bytes;
//! 2. as the certificate (DER) of a peer, on the two sides;
//! 3. as the answer of the controller (PEM), for the certificate and for the roots;
//! 4. as the roots (PEM) of a process that checks the seed certificate;
//! 5. as writes over the seed certificate, its PEM and the PEM of its root (every three bytes: two
//!    of position, one of value), which go through the same paths;
//! 6. as the body of a certificate request, and as writes over the seed request: a key that passes
//!    has the size and the algorithm of the key in the seed.
//!
//! Nothing panics. A certificate that passes the check of a peer has the application of the seed,
//! because nobody can sign another one here, whatever the roots are.
//! `crates/mimic-mesh-tls/tests/mtls/seeds.rs` shows that the seed passes each check.

#![no_main]

use std::collections::BTreeSet;
use std::sync::LazyLock;

use libfuzzer_sys::fuzz_target;
use mimic_core::mesh::certificate::requested_key;
use mimic_core::mesh::identity::Identity;
use mimic_mesh_tls::{Credentials, MeshKey, Trust, leaf_identity};

const LEAF: &[u8] = include_bytes!("../seeds/mesh_certificate/leaf");
const LEAF_PEM: &str = include_str!("../seeds/mesh_certificate/leaf_pem");
const ROOT_PEM: &str = include_str!("../seeds/mesh_certificate/root_pem");
const REQUEST: &[u8] = include_bytes!("../seeds/mesh_certificate/request");
const ID: &str = include_str!("../seeds/mesh_certificate/spiffe_id");
/// A time in the validity of the seed.
const NOW: u64 = 1_800_000_000;

static SEED: LazyLock<Identity> = LazyLock::new(|| Identity::parse(ID).expect("a SPIFFE ID"));
static TRUST: LazyLock<Trust> =
    LazyLock::new(|| Trust::new(ROOT_PEM, SEED.trust_domain.clone(), NOW).expect("a root"));
static KEY: LazyLock<MeshKey> = LazyLock::new(|| MeshKey::generate().expect("a key pair"));

fn name(text: &str) {
    if let Some(id) = Identity::parse(text) {
        assert_eq!(id.to_string(), text, "one form for each identity");
    }
}

fn certificate(der: &[u8]) {
    if let Some(id) = leaf_identity(der) {
        let id = id.to_string();
        assert!(
            der.windows(id.len()).any(|w| w == id.as_bytes()),
            "the identity is in the certificate"
        );
    }
    let expected = BTreeSet::from([SEED.application.clone()]);
    for application in [
        TRUST.check_caller(der, NOW),
        TRUST.check_receiver(der, &expected, NOW),
    ]
    .into_iter()
    .flatten()
    {
        assert!(application == SEED.application, "a signed application does not change");
    }
}

fn roots(text: &str) {
    if let Ok(trust) = Trust::new(text, SEED.trust_domain.clone(), NOW)
        && let Ok(application) = trust.check_caller(LEAF, NOW)
    {
        assert!(application == SEED.application, "a signed application does not change");
    }
}

fn answer(certificate: &str, roots: &str) {
    assert!(
        Credentials::accept(&KEY, certificate, roots, NOW).is_err(),
        "no certificate is for the key of this process"
    );
}

/// The controller gives an accepted key to its ECDSA library: only the point can be wrong.
fn request(body: &[u8]) {
    const COORDINATES: usize = 64;
    if let Ok(key) = requested_key(body) {
        let seed = requested_key(REQUEST).expect("a request");
        assert_eq!(key.len(), seed.len());
        let end = seed.len() - COORDINATES;
        assert_eq!(key[..end], seed[..end], "the key is a P-256 key");
    }
}

fn written(seed: &[u8], data: &[u8]) -> Vec<u8> {
    let mut bytes = seed.to_vec();
    for write in data.chunks_exact(3) {
        let at = usize::from(write[0]) * 256 + usize::from(write[1]);
        let len = bytes.len();
        bytes[at % len] = write[2];
    }
    bytes
}

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    name(&text);
    name(&String::from_utf8_lossy(&written(ID.as_bytes(), data)));
    certificate(data);
    certificate(&written(LEAF, data));
    answer(&text, ROOT_PEM);
    answer(LEAF_PEM, &text);
    roots(&text);
    let root = written(ROOT_PEM.as_bytes(), data);
    let root = String::from_utf8_lossy(&root);
    roots(&root);
    answer(
        &String::from_utf8_lossy(&written(LEAF_PEM.as_bytes(), data)),
        &root,
    );
    request(data);
    request(&written(REQUEST, data));
});
