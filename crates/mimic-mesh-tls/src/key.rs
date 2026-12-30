//! The key pair of a process. The private key exists in this memory only.

use std::sync::Arc;

use p256::SecretKey;
use p256::pkcs8::EncodePrivateKey;
use ring::rand::{SecureRandom, SystemRandom};
use rustls::crypto::ring::sign::any_ecdsa_type;
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::sign::SigningKey;
use zeroize::Zeroizing;

/// Upper bound on rejection-sampling draws for a uniform P-256 scalar (probability of exhausting
/// all 16 draws is below 2^-500).
const MAX_SCALAR_ATTEMPTS: usize = 16;

/// An ECDSA P-256 key pair. No function gives the private key.
pub struct MeshKey {
    pub(crate) signer: Arc<dyn SigningKey>,
    public: Vec<u8>,
}

impl MeshKey {
    pub fn generate() -> Result<MeshKey, String> {
        let rng = SystemRandom::new();
        let mut raw = Zeroizing::new([0u8; 32]);
        let secret = {
            let mut found = None;
            for _ in 0..MAX_SCALAR_ATTEMPTS {
                rng.fill(&mut *raw)
                    .map_err(|_| "no key pair from the random source")?;
                if let Ok(key) = SecretKey::from_slice(&*raw) {
                    found = Some(key);
                    break;
                }
            }
            found.ok_or("no key pair from the random source")?
        };
        drop(raw);
        let doc = secret
            .to_pkcs8_der()
            .map_err(|_| "cannot encode generated key pair")?;
        drop(secret);
        let signer = any_ecdsa_type(&PrivatePkcs8KeyDer::from(doc.as_bytes()).into())
            .map_err(|e| e.to_string())?;
        drop(doc);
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

#[cfg(test)]
mod tests {
    use rustls::SignatureScheme;

    use super::*;

    #[test]
    fn t_29_mesh_key_generate_produces_valid_p256_signer() {
        let key = MeshKey::generate().expect("key pair generated");
        let spki = key.public_key();
        assert!(!spki.is_empty(), "public key SPKI must not be empty");
        assert!(
            key.signer
                .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
                .is_some(),
            "signer must support ECDSA_NISTP256_SHA256"
        );
        let sig_signer = key
            .signer
            .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
            .expect("scheme selected");
        let sig = sig_signer.sign(b"mimic-mesh-key-test").expect("signs");
        assert!(!sig.is_empty(), "signature must not be empty");

        let other = MeshKey::generate().expect("second key pair generated");
        assert_ne!(
            spki,
            other.public_key(),
            "distinct generations must yield distinct public keys"
        );
    }
}
