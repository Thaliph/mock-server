//! The caller of the local listener (spec §7.12 "Local listener", #585).

use std::collections::BTreeSet;
use std::sync::Mutex;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::*;

/// Most workload names of no item that are held.
// shortcut: a name that stays wrong keeps its place; past the limit, a restart is needed to warn.
const MAX_UNKNOWN: usize = 64;
/// Most names of items in the line.
const MAX_LISTED: usize = 10;

/// The local token of a compose project. It has no `Debug`: it is never logged.
pub struct LocalToken {
    token: Zeroizing<Vec<u8>>,
    /// The names of no item that already have their WARN.
    unknown: Mutex<BTreeSet<String>>,
}

impl LocalToken {
    /// The token that a file holds: 32 bytes in base64url with no padding.
    pub fn parse(bytes: &[u8]) -> Option<LocalToken> {
        let valid = URL_SAFE_NO_PAD.decode(bytes).ok()?.len() == 32;
        valid.then(|| LocalToken {
            token: Zeroizing::new(bytes.to_vec()),
            unknown: Mutex::default(),
        })
    }

    /// Whether an item of the workloads file names `workload`, which is a valid name. One WARN
    /// for each streak of refusals of a name (DCP-24).
    pub(super) fn has_item(
        &self,
        workloads: &WorkloadCache,
        namespace: &str,
        workload: &str,
    ) -> bool {
        let found = workloads.has(namespace, workload);
        let mut unknown = self.unknown.lock().unwrap_or_else(PoisonError::into_inner);
        if found {
            unknown.remove(workload);
        } else if unknown.len() < MAX_UNKNOWN && unknown.insert(workload.to_string()) {
            let items = workloads.deployments(namespace);
            let total = items.len();
            let items: Vec<String> = items.into_iter().take(MAX_LISTED).collect();
            tracing::warn!(
                workload,
                items = items.join(", "),
                total,
                "sidecar workload is in no item of the workloads file"
            );
        }
        found
    }

    /// The caller with this token: a sidecar of the project. The token names no workload.
    pub(super) fn authenticate(
        &self,
        headers: &HeaderMap,
        caller: &mut Caller,
    ) -> Result<Identity, Refusal> {
        let given = bearer(headers).ok_or(UNAUTHENTICATED)?;
        if !bool::from(self.token.ct_eq(given.as_bytes())) {
            return Err(UNAUTHENTICATED);
        }
        caller.namespace = crate::local::NAMESPACE.to_string();
        Ok(Identity {
            namespace: caller.namespace.clone(),
            service_account: None,
            pod: None,
            pod_uid: None,
        })
    }
}
