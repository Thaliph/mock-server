//! The effective mode of a deployment (spec §7): what its `MimicWorkload`s say, combined.

use std::collections::BTreeSet;

use super::latency::format_factor;
use super::matching::MatchPolicy;
use super::tcp::TcpPolicy;
use crate::Mode;
use crate::proxy::tls::MAX_EXCLUDES;

/// The latency factor, in hundredths, of a `MimicWorkload` that sets none: 1.
pub const DEFAULT_FACTOR: u32 = 100;

/// `spec.mode`, `spec.mock.latencyFactor`, `spec.mock.passthrough`, `spec.mock.tcp` and the rest of `spec.mock` of a
/// `MimicWorkload` (spec §7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockSettings {
    /// `spec.mode` is `mock`.
    pub mock: bool,
    /// `spec.mode` is `discovery`. Neither this nor `mock`: `none`, which adds nothing.
    pub discovery: bool,
    /// `spec.mock.latencyFactor` in hundredths, rounded half up (0 to 10 000).
    pub factor: u32,
    pub passthrough: Vec<String>,
    /// `spec.mock.tcp`, whatever `spec.mode` says (#608).
    pub tcp: TcpPolicy,
    /// `spec.mock.match`, whatever `spec.mode` says (#607). A workload without it is `strict`.
    pub matching: MatchPolicy,
    /// `spec.mock.asset` (64 lower-case hex chars when valid, `None` when absent, #611).
    pub asset: Option<String>,
    /// `spec.mock.assetImport`, whatever `spec.mode` says (#709). A workload without it is `false`.
    pub asset_import: bool,
}

impl Default for MockSettings {
    fn default() -> MockSettings {
        MockSettings {
            mock: false,
            discovery: false,
            factor: DEFAULT_FACTOR,
            passthrough: Vec::new(),
            tcp: TcpPolicy::Relay,
            matching: MatchPolicy::Strict,
            asset: None,
            asset_import: false,
        }
    }
}

/// The mode of a deployment, from all its `MimicWorkload`s (spec §7 "Effective mode").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effective {
    pub mock: bool,
    /// At least one workload says `discovery` (and none `mock`, else `mock` wins in `mode`).
    pub discovery: bool,
    /// Latency factor in hundredths.
    pub factor: u32,
    /// Sorted, deduplicated, at most [`MAX_EXCLUDES`] entries.
    pub passthrough: Vec<String>,
    /// The effective TCP policy: `refuse` when any workload says so (#608).
    pub tcp: TcpPolicy,
    /// The effective match policy: `lenient` only when each workload says so (#607).
    pub matching: MatchPolicy,
    /// Effective pinned asset SHA-256 hex digest in `mock` (#611).
    pub asset: Option<String>,
    /// True when two or more `mock` `MimicWorkload`s disagree on `spec.mock.asset` (#611).
    pub asset_conflict: bool,
    /// The deployment accepts imports: each workload sets `spec.mock.assetImport` (#709).
    pub accepts_import: bool,
}

impl Effective {
    pub fn mode(&self) -> Mode {
        if self.mock {
            Mode::Mock
        } else if self.discovery {
            Mode::Discovery
        } else {
            Mode::None
        }
    }

    /// `Mimic-Latency-Factor` and `MIMIC_MOCK_LATENCY_FACTOR`: the shortest decimal that reads
    /// back to the same value (`1`, `0.5`, `0.05`, `100`).
    pub fn factor_text(&self) -> String {
        format_factor(self.factor)
    }
}

/// True when `digest` is a 64-character lower-case hex SHA-256 digest (#611).
pub fn valid_asset_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Fail-closed `ETag` for a missing or unreadable pinned mock asset (#611).
pub fn missing_asset_etag(format: u32, digest: &str) -> String {
    format!("\"{format}-missing-{digest}\"")
}

/// The effective mode of the `MimicWorkload`s of one deployment, given in name order:
/// `mock` when any of them says so, else `discovery` when any of them does, else `none`, with
/// the latency factor of the first `mock` one and the union of all their passthrough lists.
/// The TCP policy is `refuse` when any of them says so, whatever its mode (#608). The match
/// policy is `lenient` only when each of them says so, whatever its mode (#607). The deployment
/// accepts imports only when each of them sets `spec.mock.assetImport` (#709). No workload
/// gives `none`, factor 1, `relay`, `strict`, no import.
pub fn effective<'a>(workloads: impl IntoIterator<Item = &'a MockSettings>) -> Effective {
    let mut found = Effective {
        mock: false,
        discovery: false,
        factor: DEFAULT_FACTOR,
        passthrough: Vec::new(),
        tcp: TcpPolicy::Relay,
        matching: MatchPolicy::Strict,
        asset: None,
        asset_conflict: false,
        accepts_import: false,
    };
    let mut lenient = true;
    let mut imports = true;
    let mut any = false;
    let mut union = BTreeSet::new();
    for settings in workloads {
        if settings.mock {
            if !found.mock {
                found.mock = true;
                found.factor = settings.factor;
            }
            if let Some(digest) = settings.asset.as_deref().filter(|d| valid_asset_digest(d)) {
                match found.asset.as_deref() {
                    None => found.asset = Some(digest.to_string()),
                    Some(first) if first != digest => found.asset_conflict = true,
                    Some(_) => {}
                }
            }
        }
        found.discovery |= settings.discovery;
        if settings.tcp == TcpPolicy::Refuse {
            found.tcp = TcpPolicy::Refuse;
        }
        union.extend(settings.passthrough.iter().cloned());
        any = true;
        lenient &= settings.matching == MatchPolicy::Lenient;
        imports &= settings.asset_import;
    }
    if any && lenient {
        found.matching = MatchPolicy::Lenient;
    }
    found.accepts_import = any && imports;
    found.passthrough = union.into_iter().take(MAX_EXCLUDES).collect();
    found
}
