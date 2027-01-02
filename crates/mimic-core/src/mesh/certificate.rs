//! The two bodies of `POST /v1/mesh/certificate` (spec §7.13 "Route"). The bytes of the request
//! `{"public_key": "<base64 DER>"}` come from a pod, so nothing else passes, and no error holds a
//! part of them.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

/// Largest body of a certificate request.
pub const MAX_REQUEST: usize = 4 * 1024;

/// Largest answer: one certificate and at most four roots.
pub const MAX_ANSWER: usize = 64 * 1024;

/// The DER of a `SubjectPublicKeyInfo` of P-256 up to its point, which is not compressed. Only the
/// 64 bytes of the coordinates come after it.
const P256: [u8; 27] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04,
];
const COORDINATES: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    public_key: String,
}

/// The body `200`. The process ignores a field that it does not know: a newer controller can add one.
#[derive(Serialize, Deserialize)]
pub struct Answer {
    /// The certificate of the process, PEM.
    pub certificate: String,
    /// Each trusted root, PEM.
    pub roots: String,
}

/// The body of a request for `public_key` (DER `SubjectPublicKeyInfo`).
pub fn request(public_key: &[u8]) -> String {
    serde_json::json!({"public_key": STANDARD.encode(public_key)}).to_string()
}

/// The public key (DER `SubjectPublicKeyInfo`) in the `body` of a request. The error is the
/// `reason` of the log line. The caller must check that the point is on the curve.
pub fn requested_key(body: &[u8]) -> Result<Vec<u8>, &'static str> {
    // `serde` also reads a struct from a list of its values.
    if body.trim_ascii_start().first() != Some(&b'{') {
        return Err("malformed");
    }
    let request: Request = serde_json::from_slice(body).map_err(|_| "malformed")?;
    STANDARD
        .decode(request.public_key)
        .ok()
        .filter(|der| der.len() == P256.len() + COORDINATES && der.starts_with(&P256))
        .ok_or("public_key")
}
