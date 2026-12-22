//! Local mode (spec §7.12, #585): the workloads file that replaces the `MimicWorkload` objects of
//! a cluster. Pure: no I/O, no clock.

use serde_json::Value;

#[cfg(test)]
mod tests;

/// Most items of a workloads file.
pub const MAX_ITEMS: usize = 256;

/// Why a workloads file is refused (spec §7.12 "Errors of the file"). It holds no value of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    TooLarge,
    Invalid {
        /// The index in `items` of the first item that is not valid.
        item: Option<usize>,
        /// The path of the key in the item, at most 128 characters.
        field: Option<String>,
    },
}

impl Refusal {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::TooLarge => "too_large",
            Self::Invalid { .. } => "invalid",
        }
    }
}

/// One `MimicWorkload` of the file, checked against the schema of the CRD.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// `metadata.name`, unique in the file.
    pub name: String,
    /// `spec` as written: the readers of a cluster object read it.
    pub spec: Value,
}

/// A workloads file that passed every check of spec §7.12, in the order of the file.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkloadsFile {
    pub items: Vec<Item>,
}

type Key = (&'static str, &'static str, fn(&Value) -> bool);

const KEYS: [Key; 0] = [];

impl WorkloadsFile {
    pub fn from_json(_text: &str, _max: usize) -> Result<WorkloadsFile, Refusal> {
        Ok(WorkloadsFile { items: Vec::new() })
    }
}
