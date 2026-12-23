//! The caller of the local listener (spec §7.12 "Local listener", #585).

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::*;

/// The local token of a compose project. It has no `Debug`: it is never logged.
pub struct LocalToken(Zeroizing<Vec<u8>>);

impl LocalToken {
    /// The token that a file holds: 32 bytes in base64url with no padding.
    pub fn parse(bytes: &[u8]) -> Option<LocalToken> {
        let valid = URL_SAFE_NO_PAD.decode(bytes).ok()?.len() == 32;
        valid.then(|| LocalToken(Zeroizing::new(bytes.to_vec())))
    }

    /// The caller with this token: a sidecar of the project. The token names no workload.
    pub(super) fn authenticate(
        &self,
        headers: &HeaderMap,
        caller: &mut Caller,
    ) -> Result<Identity, Refusal> {
        let given = bearer(headers).ok_or(UNAUTHENTICATED)?;
        if !bool::from(self.0.ct_eq(given.as_bytes())) {
            return Err(UNAUTHENTICATED);
        }
        caller.namespace = crate::local::NAMESPACE.to_string();
        Ok(Identity {
            namespace: caller.namespace.clone(),
            service_account: None,
            pod: None,
        })
    }
}
