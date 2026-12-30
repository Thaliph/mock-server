//! The statuses that this process wrote (#1038). Both replicas write each status, and each compares
//! with the cluster. When they do not have the same input, each one would replace the result of the
//! other without end. Thus a process writes a new result immediately, and the same result again after
//! [`HOLD`] at the earliest.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;

use crate::mesh::convert::Key;

/// The time between two writes of the same result to one object.
pub const HOLD: Duration = Duration::from_secs(30);

/// The last result written to each object, and when.
#[derive(Default)]
pub struct Written(BTreeMap<Key, (Value, Instant)>);

impl Written {
    /// When `result` may be written to the object `key`; `None` for now.
    pub fn held(&self, key: &Key, result: &Value) -> Option<Instant> {
        let (last, at) = self.0.get(key)?;
        let due = *at + HOLD;
        (due > Instant::now() && *last == without_times(result)).then_some(due)
    }

    /// `result` was written to the object `key`.
    pub fn wrote(&mut self, key: Key, result: &Value) {
        self.0.insert(key, (without_times(result), Instant::now()));
    }

    pub fn retain(&mut self, exists: impl Fn(&Key) -> bool) {
        self.0.retain(|key, _| exists(key));
    }
}

/// `status` without the times of its conditions: they are of the write, not of the result.
fn without_times(status: &Value) -> Value {
    match status {
        Value::Array(items) => items.iter().map(without_times).collect(),
        Value::Object(fields) => fields
            .iter()
            .filter(|(name, _)| *name != "lastTransitionTime")
            .map(|(name, value)| (name.clone(), without_times(value)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}
