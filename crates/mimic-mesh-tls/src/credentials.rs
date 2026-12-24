//! What a process holds to open and accept mesh connections.

use std::collections::BTreeSet;
use std::sync::Arc;

use mimic_core::mesh::identity::{Account, Identity};
use mimic_core::proxy::tls::Validity;
use rustls::time_provider::TimeProvider;
use rustls::{ClientConfig, ServerConfig};

use crate::key::MeshKey;

/// A checked certificate with its key, and the roots that came with it.
pub struct Credentials {
    identity: Identity,
    validity: Validity,
}

impl Credentials {
    /// Checks the answer of the controller to the request of a certificate for `key`.
    pub fn accept(
        key: &MeshKey,
        certificate: &str,
        roots: &str,
        now: u64,
    ) -> Result<Credentials, &'static str> {
        let _ = (key, certificate, roots, now);
        Err("not written")
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    pub fn validity(&self) -> Validity {
        self.validity
    }

    /// The configuration of the inbound side.
    pub fn receiver(&self, clock: Arc<dyn TimeProvider>) -> Result<ServerConfig, rustls::Error> {
        let _ = clock;
        Err(rustls::Error::General("not written".into()))
    }

    /// The configuration of the outbound side.
    pub fn caller(
        &self,
        expected: BTreeSet<Account>,
        clock: Arc<dyn TimeProvider>,
    ) -> Result<ClientConfig, rustls::Error> {
        let _ = (expected, clock);
        Err(rustls::Error::General("not written".into()))
    }
}
