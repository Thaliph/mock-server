//! The asset file (spec §7.5, #709): a pinned mock asset as one file that an SRE moves from one
//! environment to another. Pure: no I/O, no clock.

use serde::{Deserialize, Deserializer, Serialize};

use crate::discovery::egress::EgressSet;

#[cfg(test)]
mod tests;

/// The `format` of an asset file.
pub const FORMAT: &str = "mimic-asset/1";

/// Why an asset file is refused. `reason` is the fixed string of the answer and the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    TooLarge,
    Invalid,
    Digest,
}

impl Refusal {
    pub fn reason(self) -> &'static str {
        match self {
            Self::TooLarge => "too_large",
            Self::Invalid => "invalid",
            Self::Digest => "digest",
        }
    }
}

/// Where an asset comes from: a claim of the exporting controller, never verified (spec §11.1).
/// Fields in byte order of their names: the JSON is canonical.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub deployment: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub environment: Option<String>,
    pub namespace: String,
    pub pinned_at: String,
}

/// A field that may be absent but is never `null`.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// An asset file that passed every check of spec §7.5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetFile {
    /// The hex SHA-256 of `bytes`.
    pub asset: String,
    /// The canonical bytes of `set` (`EgressSet::to_json`).
    pub bytes: String,
    pub set: EgressSet,
    /// With `pinned_at` in UTC, to the millisecond.
    pub source: Source,
}

impl AssetFile {
    /// Reads an asset file of at most `max` bytes. Never panics, whatever the input.
    pub fn from_json(_text: &str, _max: usize) -> Result<AssetFile, Refusal> {
        Err(Refusal::Invalid)
    }

    /// The asset file of `set_bytes`, as they are, with sorted keys.
    pub fn to_json(_set_bytes: &[u8], _source: &Source) -> Vec<u8> {
        Vec::new()
    }
}
