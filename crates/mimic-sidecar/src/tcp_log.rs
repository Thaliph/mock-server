//! What the sidecar keeps and writes about opaque TCP in mock (spec §8 "Opaque TCP in mock" and
//! "Relayed connections", #608): one INFO line per refused or relayed destination and mode
//! period, at most 256 of them, then one WARN; the relayed set that the pull sends in
//! `Mimic-Relayed`; and `mimic_mock_relayed_total{port}`.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Mutex, PoisonError};

use mimic_core::mock::{Destination, relayed_header};
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;

/// Destinations logged, and kept in the relayed set, per mode period.
const MAX_LOGGED: usize = 256;
/// Port values of `mimic_mock_relayed_total` per process; the next ports count as `other`.
const MAX_PORTS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct PortLabel {
    port: String,
}

/// The destinations logged in one mode period.
#[derive(Default)]
struct Period {
    epoch: u64,
    seen: BTreeSet<Destination>,
    /// The set reached [`MAX_LOGGED`] and a new destination came: its warning is written.
    full: bool,
}

impl Period {
    /// Starts a new period when `epoch` is not the one held.
    fn at(&mut self, epoch: u64) -> &mut Period {
        if self.epoch != epoch {
            *self = Period {
                epoch,
                ..Period::default()
            };
        }
        self
    }

    /// Adds `destination`: `Ok(true)` when it is new, `Ok(false)` when it was there, and when
    /// the set is full `Err(true)` the first time (the caller warns), `Err(false)` after.
    fn add(&mut self, destination: Destination) -> Result<bool, bool> {
        if self.seen.contains(&destination) {
            return Ok(false);
        }
        if self.seen.len() >= MAX_LOGGED {
            return Err(!std::mem::replace(&mut self.full, true));
        }
        self.seen.insert(destination);
        Ok(true)
    }
}

/// The refuse log, the relayed set and the relayed counter of a sidecar.
#[derive(Default)]
pub struct TcpLog {
    refused: Mutex<Period>,
    relayed: Mutex<Period>,
    /// The ports that have a series of their own.
    ports: Mutex<BTreeSet<u16>>,
    relays: Family<PortLabel, Counter>,
}

impl TcpLog {
    /// Exposes `mimic_mock_relayed_total`; a series is created by its first count.
    pub fn register(&self, metrics: &mut Metrics) {
        metrics.registry_mut().register(
            "mock_relayed",
            "Relayed connections in mock, by destination port",
            self.relays.clone(),
        );
    }

    /// A relayed connection to `dst` in mode period `epoch` (spec §8 "Relayed connections"):
    /// counted by port, added to the relayed set, and logged when it is new in the set.
    pub fn relayed(&self, epoch: u64, dst: SocketAddr, traffic: &'static str) {
        let port = {
            let mut ports = self.ports.lock().unwrap_or_else(PoisonError::into_inner);
            if ports.contains(&dst.port()) || ports.len() < MAX_PORTS {
                ports.insert(dst.port());
                dst.port().to_string()
            } else {
                "other".to_string()
            }
        };
        self.relays.get_or_create(&PortLabel { port }).inc();
        let destination = Destination::from(dst);
        let added = self
            .relayed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .at(epoch)
            .add(destination);
        match added {
            Ok(true) => tracing::info!(
                target: "mock",
                destination = %destination,
                traffic,
                "tcp relayed in mock"
            ),
            Err(true) => tracing::warn!(target: "mock", "tcp relay log limit reached"),
            Ok(false) | Err(false) => {}
        }
    }

    /// The `Mimic-Relayed` of the relayed set of mode period `epoch`: `None` when it is empty.
    pub fn header(&self, epoch: u64) -> Option<String> {
        let period = self.relayed.lock().unwrap_or_else(PoisonError::into_inner);
        if period.epoch != epoch {
            return None;
        }
        relayed_header(&period.seen, period.full)
    }

    /// A connection that `refuse` closed (`traffic` is `tcp` or `silent`), in mode period
    /// `epoch`.
    pub fn refused(&self, epoch: u64, dst: SocketAddr, traffic: &'static str) {
        let destination = Destination::from(dst);
        let added = self
            .refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .at(epoch)
            .add(destination);
        match added {
            Ok(true) => tracing::info!(
                target: "mock",
                destination = %destination,
                traffic,
                "tcp refused in mock"
            ),
            Err(true) => tracing::warn!(target: "mock", "tcp refuse log limit reached"),
            Ok(false) | Err(false) => {}
        }
    }
}
