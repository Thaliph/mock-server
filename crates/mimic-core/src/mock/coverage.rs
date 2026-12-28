//! Per-pod UID injection coverage (spec §7.4, #966).
//!
//! Pure function comparing the pod cache's non-terminated Deployment pods against `:pulls`
//! (`<mode> <ms>` or `<mode> <ms> <uid>`).

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::convergence::{VM_PULL_PREFIX, parse_pull};
use crate::Mode;

/// How far in the future a `:pulls` timestamp may be (clock skew between replicas).
const SKEW_MS: u64 = 60_000;

/// One non-terminated pod of a Deployment known from the pod cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedPod {
    pub name: String,
    pub uid: String,
    pub injected: bool,
}

/// Overall injection and pull coverage state written to `status.mode.coverage.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageState {
    Full,
    Partial,
    None,
    Unknown,
}

impl CoverageState {
    pub fn as_str(self) -> &'static str {
        match self {
            CoverageState::Full => "full",
            CoverageState::Partial => "partial",
            CoverageState::None => "none",
            CoverageState::Unknown => "unknown",
        }
    }
}

/// Computed `status.mode.coverage` summary for one Deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coverage {
    pub state: CoverageState,
    pub expected: u64,
    pub injected: u64,
    pub active: u64,
    pub uninjected: u64,
    pub other_mode: u64,
    pub stale: u64,
}

impl Coverage {
    /// Serialises this summary as the `status.mode.coverage` JSON object.
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state.as_str(),
            "expected": self.expected,
            "injected": self.injected,
            "active": self.active,
            "uninjected": self.uninjected,
            "otherMode": self.other_mode,
            "stale": self.stale,
        })
    }
}

/// Compares `:pulls` against the non-terminated Deployment pods in the pod cache.
///
/// - When `synced` is `false`, returns [`CoverageState::Unknown`] with zeroed counts.
/// - A 3-token pull matches an expected pod only when both name and UID match and `injected` is
///   `true`.
/// - A legacy 2-token pull matches an expected pod only when name matches and `injected` is `true`.
/// - Any other in-window non-VM pull counts in `stale`.
pub fn evaluate_coverage(
    effective: Mode,
    expected_pods: &[ExpectedPod],
    synced: bool,
    pulls: &BTreeMap<String, String>,
    window_ms: u64,
    now_ms: u64,
) -> Coverage {
    if !synced {
        return Coverage {
            state: CoverageState::Unknown,
            expected: 0,
            injected: 0,
            active: 0,
            uninjected: 0,
            other_mode: 0,
            stale: 0,
        };
    }

    let by_name: BTreeMap<&str, &ExpectedPod> = expected_pods
        .iter()
        .map(|pod| (pod.name.as_str(), pod))
        .collect();
    let expected = u64::try_from(expected_pods.len()).unwrap_or(u64::MAX);
    let injected =
        u64::try_from(expected_pods.iter().filter(|p| p.injected).count()).unwrap_or(u64::MAX);
    let uninjected = expected.saturating_sub(injected);

    let mut active = 0u64;
    let mut other_mode = 0u64;
    let mut stale = 0u64;

    for (name, field) in pulls {
        if name.starts_with(VM_PULL_PREFIX) {
            continue;
        }
        let Some((mode, at, uid)) = parse_pull(field) else {
            continue;
        };
        if at > now_ms.saturating_add(SKEW_MS) || now_ms.saturating_sub(at) > window_ms {
            continue;
        }
        let matches = by_name
            .get(name.as_str())
            .is_some_and(|pod| pod.injected && uid.is_none_or(|pull_uid| pull_uid == pod.uid));
        if matches {
            if mode == effective {
                active += 1;
            } else {
                other_mode += 1;
            }
        } else {
            stale += 1;
        }
    }

    let state = if expected == 0 || active == 0 {
        CoverageState::None
    } else if active == expected && uninjected == 0 && other_mode == 0 {
        CoverageState::Full
    } else {
        CoverageState::Partial
    };

    Coverage {
        state,
        expected,
        injected,
        active,
        uninjected,
        other_mode,
        stale,
    }
}
