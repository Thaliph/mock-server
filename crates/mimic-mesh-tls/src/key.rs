//! The key pair of a process. The private key exists in this memory only.

use std::sync::Arc;

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
use rustls::crypto::ring::sign::any_ecdsa_type;
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::sign::SigningKey;

/// An ECDSA P-256 key pair. No function gives the private key.
pub struct MeshKey {
    pub(crate) signer: Arc<dyn SigningKey>,
    public: Vec<u8>,
}

impl MeshKey {
    pub fn generate() -> Result<MeshKey, String> {
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &SystemRandom::new())
                .map_err(|_| "no key pair from the random source")?;
        let signer = any_ecdsa_type(&PrivatePkcs8KeyDer::from(pkcs8.as_ref()).into())
            .map_err(|e| e.to_string())?;
        let public = signer
            .public_key()
            .ok_or("the key pair has no public key")?
            .to_vec();
        Ok(MeshKey { signer, public })
    }

    /// The DER `SubjectPublicKeyInfo`, for the request to the controller.
    pub fn public_key(&self) -> &[u8] {
        &self.public
    }
}
