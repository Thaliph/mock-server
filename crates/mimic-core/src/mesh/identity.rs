//! The identity of a pod in the mesh (spec §7.13 "Identity and certificates"): its application,
//! written as a SPIFFE ID `spiffe://<trust domain>/ns/<namespace>/app/<application>`.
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

impl Default for TrustDomain {
    fn default() -> TrustDomain {
        TrustDomain("cluster.local".to_string())
    }
}

impl fmt::Display for TrustDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The reserved name: the application of each load generator. Its `_` is not permitted in a
/// DNS-1123 name, so no workload can have it.
pub const LOAD_GENERATOR: &str = "mimic_load";

/// An application of the mesh, `<namespace>/<application>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Application {
    namespace: String,
    name: String,
}

impl Application {
    /// The application of a workload, if the two names are a DNS-1123 label and a DNS-1123
    /// subdomain. Thus [`LOAD_GENERATOR`] is refused.
    pub fn new(namespace: &str, name: &str) -> Option<Application> {
        (label(namespace) && subdomain(name)).then(|| Application {
            namespace: namespace.to_string(),
            name: name.to_string(),
        })
    }

    /// The application of the load generators of `namespace`, if this is a DNS-1123 label.
    pub fn load_generator(namespace: &str) -> Option<Application> {
        label(namespace).then(|| Application {
            namespace: namespace.to_string(),
            name: LOAD_GENERATOR.to_string(),
        })
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for Application {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.namespace, self.name)
    }
}

/// The identity of a pod. Its text form is the SPIFFE ID.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Identity {
    pub trust_domain: TrustDomain,
    pub application: Application,
}

impl Identity {
    /// The identity that the SPIFFE ID `id` names. `None` for each other text.
    ///
    /// The bounds of the parts make an ID of at most 587 bytes, below the 2048 bytes of SPIFFE.
    pub fn parse(id: &str) -> Option<Identity> {
        let mut parts = id.strip_prefix("spiffe://")?.split('/');
        let trust_domain = TrustDomain::new(parts.next()?)?;
        let (Some("ns"), Some(namespace), Some("app"), Some(name), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return None;
        };
        let application = match name {
            LOAD_GENERATOR => Application::load_generator(namespace),
            _ => Application::new(namespace, name),
        }?;
        Some(Identity {
            trust_domain,
            application,
        })
    }
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Application { namespace, name } = &self.application;
        write!(
            f,
            "spiffe://{}/ns/{namespace}/app/{name}",
            self.trust_domain
        )
    }
}
