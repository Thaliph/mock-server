//! The condition `ModeApplied` (spec §7.4 "Mode applied"): do the ready pods of a deployment
//! follow its effective mode?

use serde_json::{Value, json};

use super::coverage::{Coverage, CoverageState};
use crate::Mode;
use crate::discovery::status::rfc3339_seconds;

/// `type` of the condition.
const TYPE: &str = "ModeApplied";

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
        json!({
            "type": TYPE,
            "status": self.status.as_str(),
            "reason": self.reason,
            "message": self.message,
            "observedGeneration": self.observed_generation,
            "lastTransitionTime": self.last_transition_time,
        })
    }

    /// The `ModeApplied` item of a `status.conditions` list as the cluster returns it; `None` when
    /// there is none, or when it does not read as a condition.
    pub fn from_conditions(conditions: &Value) -> Option<Condition> {
        let item = conditions
            .as_array()?
            .iter()
            .find(|item| item.get("type").and_then(Value::as_str) == Some(TYPE))?;
        let text = |field: &str| item.get(field)?.as_str().map(str::to_string);
        let status = match item.get("status")?.as_str()? {
            "True" => ConditionStatus::True,
            "False" => ConditionStatus::False,
            _ => return None,
        };
        Some(Condition {
            status,
            reason: text("reason")?,
            message: text("message")?,
            // Optional in a `metav1.Condition`: a status written before the generation was known.
            observed_generation: item
                .get("observedGeneration")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            last_transition_time: text("lastTransitionTime")?,
        })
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
    /// `status.mode.instances`.
    pub instances: u64,
    /// `status.mode.otherInstances`.
    pub other_instances: u64,
    /// Whether any `MimicWorkload` of the workload has `spec.vm` (§7.11, #586).
    pub vm: bool,
    /// `status.mode.readyReplicas`.
    pub ready_replicas: u64,
    /// `status.discovery.pods`.
    pub discovery_pods: u64,
    /// Per-pod UID injection coverage from the pod cache when enabled (spec §7.4, #966).
    pub coverage: Option<Coverage>,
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
///
/// The first row of the table applies; the mode does not change the row. The time of the
/// condition is the cached one while its `status` stays the same.
pub fn mode_applied(input: &ModeAppliedInput<'_>) -> Applied {
    let known_cov = input
        .coverage
        .filter(|cov| cov.state != CoverageState::Unknown && cov.expected > 0);
    let (status, reason, message) = if input.other_pods > 0
        || known_cov.is_some_and(|cov| cov.other_mode > 0)
    {
        (
            ConditionStatus::False,
            "PodsNotFollowing",
            "Some pods pulled a mode that is not the effective mode.",
        )
    } else if !input.vm && input.pods == 0 && input.ready_replicas > 0 && input.discovery_pods > 0 {
        (
            ConditionStatus::False,
            "NoPulls",
            "Pods push reports, but no pod pulled the mode.",
        )
    } else if known_cov.is_some_and(|cov| cov.uninjected > 0 || cov.active < cov.expected)
        || input.pods < input.ready_replicas
    {
        (
            ConditionStatus::False,
            "PodsWithoutSidecar",
            "Some ready pods do not pull the mode. They have no sidecar, or their sidecar cannot reach the controller.",
        )
    } else if input.vm && input.other_instances > 0 {
        (
            ConditionStatus::False,
            "InstancesNotFollowing",
            "Some instances pulled a mode that is not the effective mode.",
        )
    } else if input.vm && input.instances == 0 {
        (
            ConditionStatus::False,
            "NoInstancePulls",
            "No instance pulled the mode.",
        )
    } else {
        (
            ConditionStatus::True,
            "PodsFollowing",
            "Each ready pod follows the effective mode.",
        )
    };
    let last_transition_time = match input.cached {
        Some(cached) if cached.status == status => cached.last_transition_time.clone(),
        _ => rfc3339_seconds(input.now_ms),
    };
    Applied {
        observed_generation: input.generation,
        condition: Condition {
            status,
            reason: reason.to_string(),
            message: message.to_string(),
            observed_generation: input.generation,
            last_transition_time,
        },
    }
}
