//! VM listener routes and Secret-bound JWT claim extraction (spec §7.11, VM-04, VM-05).

use std::sync::Arc;

use axum::Router;

use super::SidecarApi;

/// Maximum length of the base64url-encoded JWT payload read on step 4 (§7.11).
pub(super) const MAX_JWT_PAYLOAD: usize = 8 * 1024;

/// Router for the VM listener: serves only the three routes of §7.11.
pub fn router(_api: Arc<SidecarApi>) -> Router {
    Router::new()
}

/// Extracts `kubernetes.io.secret.name` from the JWT payload without verifying the signature
/// (the API server `TokenReview` already verified the token at step 2).
#[allow(dead_code)]
pub(super) fn secret_instance(_bearer: &str) -> Option<String> {
    None
}
