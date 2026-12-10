//! Import of a mock asset (spec §7.5, #709): red stub.

use std::sync::Arc;
use std::time::Duration;

pub(crate) const IDLE: Duration = Duration::ZERO;

pub(crate) fn total_deadline(_cap: usize) -> Duration {
    Duration::ZERO
}

pub struct Import;

impl Import {
    pub fn new(_enabled: bool) -> Arc<Import> {
        Arc::new(Import)
    }
}
