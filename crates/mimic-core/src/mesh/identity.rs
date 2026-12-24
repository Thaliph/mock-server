//! The identity of a pod in the mesh (spec §7.13 "Identity and certificates"): its Kubernetes
//! service account, written as a SPIFFE ID
//! `spiffe://<trust domain>/ns/<namespace>/sa/<service account>`.
//!
//! Each part is checked and bounded, and an ID has one form only: a name that the parser accepts
//! is written back with the same bytes.

use std::fmt;

use crate::asset::{label, subdomain};

/// The trust domain of the identities (`MIMIC_MESH_TRUST_DOMAIN`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TrustDomain(String);

impl TrustDomain {
    /// `name`, if it has 1 to 253 characters of `a-z`, `0-9`, `.`, `-`, `_`.
    pub fn new(name: &str) -> Option<TrustDomain> {
        let allowed = |b: u8| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_');
        ((1..=253).contains(&name.len()) && name.bytes().all(allowed))
            .then(|| TrustDomain(name.to_string()))
    }
}

impl fmt::Display for TrustDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An account of the mesh, `<namespace>/<service account>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Account {
    namespace: String,
    service_account: String,
}

impl Account {
    /// The account, if Kubernetes permits the two names: a DNS-1123 label and a DNS-1123
    /// subdomain.
    pub fn new(namespace: &str, service_account: &str) -> Option<Account> {
        (label(namespace) && subdomain(service_account)).then(|| Account {
            namespace: namespace.to_string(),
            service_account: service_account.to_string(),
        })
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn service_account(&self) -> &str {
        &self.service_account
    }
}

impl fmt::Display for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.namespace, self.service_account)
    }
}

/// The identity of a pod. Its text form is the SPIFFE ID.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Identity {
    pub trust_domain: TrustDomain,
    pub account: Account,
}

impl Identity {
    /// The identity that the SPIFFE ID `id` names. `None` for each other text.
    ///
    /// The bounds of the parts make an ID of at most 586 bytes, below the 2048 bytes of SPIFFE.
    pub fn parse(id: &str) -> Option<Identity> {
        let mut parts = id.strip_prefix("spiffe://")?.split('/');
        let trust_domain = TrustDomain::new(parts.next()?)?;
        let (Some("ns"), Some(namespace), Some("sa"), Some(service_account), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return None;
        };
        Some(Identity {
            trust_domain,
            account: Account::new(namespace, service_account)?,
        })
    }
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Account {
            namespace,
            service_account,
        } = &self.account;
        write!(
            f,
            "spiffe://{}/ns/{namespace}/sa/{service_account}",
            self.trust_domain
        )
    }
}
