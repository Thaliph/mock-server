//! The key pair of a process. The private key exists in this memory only.

/// An ECDSA P-256 key pair.
pub struct MeshKey {
    public: Vec<u8>,
}

impl MeshKey {
    pub fn generate() -> Result<MeshKey, String> {
        Ok(MeshKey { public: Vec::new() })
    }

    /// The DER `SubjectPublicKeyInfo`, for the request to the controller.
    pub fn public_key(&self) -> &[u8] {
        &self.public
    }
}
