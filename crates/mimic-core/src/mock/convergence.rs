//! Mode convergence (spec §7.4): how many pods follow the effective mode of their deployment,
//! and the destinations that the pods in mock relayed (#608).

use std::collections::{BTreeMap, BTreeSet};

use super::relayed::{MAX_RELAYED, Relayed};
use crate::Mode;
use crate::discovery::egress::normalize_etag;

/// Prefix of `:pulls` field keys written by the VM listener (spec §7.11, #586).
pub const VM_PULL_PREFIX: &str = "vm:";

/// The pods and VM instances of a deployment by what their last egress answer carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Convergence {
    /// Pods within the window whose last answer carried the effective mode.
    pub pods: u64,
    /// Pods within the window whose last answer carried the other mode.
    pub other_pods: u64,
    /// VM instances within the window whose last answer carried the effective mode.
    pub instances: u64,
    /// VM instances within the window whose last answer carried the other mode.
    pub other_instances: u64,
    /// Fields that do not read as `<mode> <ms>` or lie too far in the future; in neither count.
    pub unreadable: u64,
}

/// How far in the future a `:pulls` timestamp may be (clock skew between replicas).
const SKEW_MS: u64 = 60_000;

/// Maximum byte length of the optional pod UID token in `:pulls` (spec §7.3, #966).
pub const MAX_PULL_UID_BYTES: usize = 128;

/// Parses a `:pulls` value of `<mode> <ms>` or `<mode> <ms> <uid>` (spec §7.3, #966).
///
/// When present, `<uid>` must be non-empty ASCII without whitespace and at most
/// [`MAX_PULL_UID_BYTES`] bytes. Extra tokens or invalid UIDs return `None`.
pub fn parse_pull(field: &str) -> Option<(Mode, u64, Option<&str>)> {
    let mut parts = field.split(' ');
    let mode_str = parts.next()?;
    let at_str = parts.next()?;
    let uid = match (parts.next(), parts.next()) {
        (None, None) => None,
        (Some(uid), None)
            if !uid.is_empty()
                && uid.len() <= MAX_PULL_UID_BYTES
                && uid.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            Some(uid)
        }
        _ => return None,
    };
    let mode = [Mode::None, Mode::Discovery, Mode::Mock]
        .into_iter()
        .find(|m| m.as_str() == mode_str)?;
    let at = at_str.parse::<u64>().ok()?;
    Some((mode, at, uid))
}

/// Counts the `:pulls` fields (pod to `<mode> <ms>` or `<mode> <ms> <uid>`): a field at or after
/// `now_ms - window_ms` and at most a minute ahead of `now_ms` counts for its mode; an older one
/// is in neither count.
pub fn convergence(
    effective: Mode,
    pulls: &BTreeMap<String, String>,
    window_ms: u64,
    now_ms: u64,
) -> Convergence {
    let mut found = Convergence::default();
    for (name, field) in pulls {
        let is_vm = name.starts_with(VM_PULL_PREFIX);
        match pulled(effective, field, window_ms, now_ms) {
            Pulled::Effective if is_vm => found.instances += 1,
            Pulled::Effective => found.pods += 1,
            Pulled::Other if is_vm => found.other_instances += 1,
            Pulled::Other => found.other_pods += 1,
            Pulled::Old => {}
            Pulled::Unreadable => found.unreadable += 1,
        }
    }
    found
}

/// What a `:pulls` field says of its pod.
enum Pulled {
    /// Within the window, with the effective mode: counted in `pods`.
    Effective,
    /// Within the window, with another mode: counted in `other_pods`.
    Other,
    /// Older than the window: in neither count.
    Old,
    /// Not `<mode> <ms>` (or `<mode> <ms> <uid>`), or too far in the future.
    Unreadable,
}

fn pulled(effective: Mode, field: &str, window_ms: u64, now_ms: u64) -> Pulled {
    match parse_pull(field) {
        Some((_, at, _)) if at > now_ms.saturating_add(SKEW_MS) => Pulled::Unreadable,
        Some((_, at, _)) if now_ms.saturating_sub(at) > window_ms => Pulled::Old,
        Some((mode, _, _)) if mode == effective => Pulled::Effective,
        Some(_) => Pulled::Other,
        None => Pulled::Unreadable,
    }
}

/// `status.mode.relayed` and `relayedTruncated` of a deployment (spec §7.4 "Relayed
/// destinations").
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RelayedStatus {
    /// At most [`MAX_RELAYED`] destinations in address order; empty: both fields are absent.
    pub relayed: Vec<String>,
    /// More destinations than `relayed` holds; never `true` with `relayed` empty.
    pub truncated: bool,
    /// `:relayed` fields of counted pods that do not pass the check; not used.
    pub unreadable: u64,
}

/// The union of the `:relayed` fields (pod to a checked `Mimic-Relayed` value) of the pods that
/// [`convergence`] counts in `pods`, only when `effective` is `mock`.
pub fn relayed_status(
    effective: Mode,
    pulls: &BTreeMap<String, String>,
    relayed: &BTreeMap<String, String>,
    window_ms: u64,
    now_ms: u64,
) -> RelayedStatus {
    let mut found = RelayedStatus::default();
    if effective != Mode::Mock {
        return found;
    }
    let mut union = BTreeSet::new();
    let mut more = false;
    for (pod, field) in relayed {
        let counted = pulls.get(pod).is_some_and(|pull| {
            matches!(
                pulled(effective, pull, window_ms, now_ms),
                Pulled::Effective
            )
        });
        if !counted {
            continue;
        }
        match Relayed::parse(field) {
            Some(checked) => {
                union.extend(checked.destinations);
                more |= checked.more;
            }
            None => found.unreadable += 1,
        }
    }
    found.truncated = !union.is_empty() && (more || union.len() > MAX_RELAYED);
    found.relayed = union
        .iter()
        .take(MAX_RELAYED)
        .map(ToString::to_string)
        .collect();
    found
}

/// Maximum number of distinct `ETag` values in `status.mode.sets` (spec §7.4, #610).
pub const MAX_SETS: usize = 4;

/// `status.mode.sets` of a deployment (spec §7.4 "Visible mock version", #610).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SetsStatus {
    /// At most [`MAX_SETS`] distinct valid unquoted `ETag`s in lexicographical order.
    pub sets: Vec<String>,
    /// `:sets` fields of in-window pods that do not pass [`normalize_etag`].
    pub unreadable: u64,
}

/// Collects the `:sets` values of pods whose `:pulls` entry falls within `window_ms` (any valid
/// mode, respecting clock skew), validated and deduplicated in lexicographical order up to
/// [`MAX_SETS`] entries.
pub fn sets_status(
    pulls: &BTreeMap<String, String>,
    sets: &BTreeMap<String, String>,
    window_ms: u64,
    now_ms: u64,
) -> SetsStatus {
    let mut found = SetsStatus::default();
    let mut unique = BTreeSet::new();
    for (pod, field) in sets {
        let in_window = pulls.get(pod).is_some_and(|pull| {
            matches!(
                pulled(Mode::Mock, pull, window_ms, now_ms),
                Pulled::Effective | Pulled::Other
            )
        });
        if !in_window {
            continue;
        }
        match normalize_etag(field) {
            Some(etag) => {
                unique.insert(etag);
            }
            None => found.unreadable += 1,
        }
    }
    found.sets = unique.into_iter().take(MAX_SETS).collect();
    found
}
