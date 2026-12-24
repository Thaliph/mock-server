//! The check of the certificate of a peer (spec §7.13 "The receiver", "The caller").

use std::collections::BTreeSet;

use mimic_core::mesh::identity::{Account, Identity, TrustDomain};

use crate::reason::Reason;

/// What a process trusts: the roots of the authority, and its own trust domain.
pub struct Trust {
    _trust_domain: TrustDomain,
}

impl Trust {
    pub fn new(roots: &str, trust_domain: TrustDomain) -> Result<Trust, &'static str> {
        let _ = roots;
        Ok(Trust {
            _trust_domain: trust_domain,
        })
    }

    /// The account of a caller, from its certificate `leaf` (DER), at `now` (Unix seconds).
    pub fn check_caller(&self, leaf: &[u8], now: u64) -> Result<Account, Reason> {
        let _ = (leaf, now);
        Err(Reason::Protocol)
    }

    /// The account of a receiver, which must be one of `expected`.
    pub fn check_receiver(
        &self,
        leaf: &[u8],
        expected: &BTreeSet<Account>,
        now: u64,
    ) -> Result<Account, Reason> {
        let _ = (leaf, expected, now);
        Err(Reason::Protocol)
    }
}

/// The identity in the certificate `leaf` (DER), if its SAN is exactly one entry, a SPIFFE ID.
pub fn leaf_identity(leaf: &[u8]) -> Option<Identity> {
    let _ = leaf;
    None
}
