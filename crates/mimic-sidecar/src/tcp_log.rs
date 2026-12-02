//! What the sidecar writes about opaque TCP in mock (spec §8 "Opaque TCP in mock", #608): one
//! INFO line per refused destination and mode period, at most 256 of them, then one WARN.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Mutex, PoisonError};

use mimic_core::mock::Destination;

/// Destinations logged per mode period.
const MAX_LOGGED: usize = 256;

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

/// The refuse log of a sidecar.
#[derive(Default)]
pub struct TcpLog {
    refused: Mutex<Period>,
}

impl TcpLog {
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
