//! The condition `ModeApplied` (spec §7.4 "Mode applied"): do the ready pods of a deployment
//! follow its effective mode?

use serde_json::Value;

use crate::Mode;

/// `status` of a condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConditionStatus {
    True,
    False,
}

impl ConditionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ConditionStatus::True => "True",
            ConditionStatus::False => "False",
        }
    }
}

/// The condition `ModeApplied`, as a Kubernetes `metav1.Condition`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    pub status: ConditionStatus,
    pub reason: String,
    pub message: String,
    pub observed_generation: i64,
    /// RFC 3339, UTC, in seconds.
    pub last_transition_time: String,
}

impl Condition {
    /// The item of `status.conditions`.
    pub fn to_json(&self) -> Value {
        unimplemented!()
    }

    /// The `ModeApplied` item of a `status.conditions` list as the cluster returns it; `None` when
    /// there is none, or when it does not read as a condition.
    pub fn from_conditions(conditions: &Value) -> Option<Condition> {
        let _ = conditions;
        unimplemented!()
    }
}

/// What the pass knows of one deployment.
#[derive(Debug, Clone, Copy)]
pub struct ModeAppliedInput<'a> {
    /// The effective mode (it does not change the row).
    pub mode: Mode,
    /// `status.mode.pods`.
    pub pods: u64,
    /// `status.mode.otherPods`.
    pub other_pods: u64,
    /// `status.mode.readyReplicas`.
    pub ready_replicas: u64,
    /// `status.discovery.pods`.
    pub discovery_pods: u64,
    /// `metadata.generation` of the `MimicWorkload`.
    pub generation: i64,
    /// The condition the cache holds.
    pub cached: Option<&'a Condition>,
    /// Time of the pass, Unix milliseconds.
    pub now_ms: u64,
}

/// What the pass writes besides the counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub observed_generation: i64,
    pub condition: Condition,
}

/// `status.observedGeneration` and the condition `ModeApplied` (spec §7.4 "Mode applied").
pub fn mode_applied(input: &ModeAppliedInput<'_>) -> Applied {
    let _ = input;
    unimplemented!()
}
