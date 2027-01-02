//! What the two directions of a mesh connection tell the operator (spec §7.13, §9): the
//! `mimic_mesh_tls_*` counters, the `WARN` lines, and the reason of a handshake that failed.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mimic_core::mesh::tls::Reason;
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;

use super::lock;
use super::router::Limiter;
use crate::listener::Direction;

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ConnLabel {
    direction: &'static str,
    result: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct FailureLabel {
    direction: &'static str,
    reason: &'static str,
}

/// The counters of the mesh connections, by the result of the decision, and their two lines, at most
/// one each second (spec §9). Cheap to clone.
#[derive(Clone)]
pub struct MeshTlsSignals(Arc<Inner>);

struct Inner {
    connections: Family<ConnLabel, Counter>,
    failures: Family<FailureLabel, Counter>,
    started: Instant,
    /// One for each reason, for the two directions together.
    failed: Mutex<HashMap<Reason, Limiter>>,
    refused: Mutex<Limiter>,
}

impl Default for MeshTlsSignals {
    fn default() -> MeshTlsSignals {
        MeshTlsSignals(Arc::new(Inner {
            connections: Family::default(),
            failures: Family::default(),
            started: Instant::now(),
            failed: Mutex::default(),
            refused: Mutex::default(),
        }))
    }
}

impl MeshTlsSignals {
    pub fn register(&self, metrics: &mut Metrics) {
        // Every series exists from the start, at 0.
        for direction in ["inbound", "outbound"] {
            for result in ["mtls", "plain", "refused", "failed"] {
                let _ = self
                    .0
                    .connections
                    .get_or_create(&ConnLabel { direction, result });
            }
            for reason in Reason::ALL {
                let _ = self.0.failures.get_or_create(&FailureLabel {
                    direction,
                    reason: reason.label(),
                });
            }
        }
        let registry = metrics.registry_mut();
        registry.register(
            "mesh_tls_connections",
            "Mesh connections by direction and TLS decision result",
            self.0.connections.clone(),
        );
        registry.register(
            "mesh_tls_failures",
            "Failed mesh connections by direction and reason",
            self.0.failures.clone(),
        );
    }

    fn count(&self, direction: Direction, result: &'static str) {
        self.0
            .connections
            .get_or_create(&ConnLabel {
                direction: direction.as_str(),
                result,
            })
            .inc();
    }

    /// A mesh connection whose handshake is complete.
    pub(crate) fn mtls(&self, direction: Direction) {
        self.count(direction, "mtls");
    }

    pub(crate) fn plain(&self, direction: Direction) {
        self.count(direction, "plain");
    }

    /// A plain connection of `peer` to `dst` that `strict` does not permit.
    pub(crate) fn refused(&self, direction: Direction, peer: SocketAddr, dst: SocketAddr) {
        self.count(direction, "refused");
        let due = lock(&self.0.refused).refused(self.0.started.elapsed());
        if let Some(suppressed) = due {
            tracing::warn!(target: "mesh", %peer, %dst, suppressed, "mesh plain connection refused");
        }
    }

    /// A mesh connection with `peer` that failed. `expected`: the applications that a caller accepts,
    /// empty in a receiver.
    pub(crate) fn failed(
        &self,
        direction: Direction,
        reason: Reason,
        peer: SocketAddr,
        expected: &str,
    ) {
        self.count(direction, "failed");
        let (direction, reason_label) = (direction.as_str(), reason.label());
        self.0
            .failures
            .get_or_create(&FailureLabel {
                direction,
                reason: reason_label,
            })
            .inc();
        let due = lock(&self.0.failed)
            .entry(reason)
            .or_default()
            .refused(self.0.started.elapsed());
        if let Some(suppressed) = due {
            tracing::warn!(
                target: "mesh",
                direction,
                %peer,
                reason = reason_label,
                expected,
                suppressed,
                "mesh handshake failed"
            );
        }
    }
}

/// The reason of a handshake that `tokio-rustls` ended with `error`: the one of the error of `rustls`
/// inside it, else `protocol`.
pub(crate) fn handshake_reason(error: &io::Error) -> Reason {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .map_or(Reason::Protocol, mimic_mesh_tls::failure_reason)
}

#[cfg(test)]
mod tests {
    use rustls::CertificateError;

    use super::*;

    #[test]
    fn mtl_20_the_reason_of_a_handshake_is_the_one_of_the_tls_error_inside() {
        let tls = |error: rustls::Error| io::Error::new(io::ErrorKind::InvalidData, error);
        for (error, reason) in [
            (tls(CertificateError::Expired.into()), Reason::Expired),
            (
                tls(rustls::Error::NoCertificatesPresented),
                Reason::Untrusted,
            ),
            (tls(rustls::Error::HandshakeNotComplete), Reason::Protocol),
            (io::ErrorKind::ConnectionReset.into(), Reason::Protocol),
            (io::Error::other("closed"), Reason::Protocol),
        ] {
            assert_eq!(handshake_reason(&error), reason, "{error:?}");
        }
    }
}
