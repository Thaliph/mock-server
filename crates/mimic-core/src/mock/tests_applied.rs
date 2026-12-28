//! MWC-01, MWC-02: the condition `ModeApplied` and `observedGeneration` (spec §7.4 "Mode applied").

use serde_json::json;

use super::*;
use crate::Mode;

/// 2026-12-02T10:00:00Z.
const NOW_MS: u64 = 1_796_205_600_000;
const NOW_TEXT: &str = "2026-12-02T10:00:00Z";
const LATER_MS: u64 = 1_796_205_630_000;

const NOT_FOLLOWING: &str = "Some pods pulled a mode that is not the effective mode.";
const NO_PULLS: &str = "Pods push reports, but no pod pulled the mode.";
const WITHOUT_SIDECAR: &str = "Some ready pods do not pull the mode. They have no sidecar, or their sidecar cannot reach the controller.";
const FOLLOWING: &str = "Each ready pod follows the effective mode.";

fn input(
    pods: u64,
    other_pods: u64,
    ready_replicas: u64,
    discovery_pods: u64,
) -> ModeAppliedInput<'static> {
    ModeAppliedInput {
        mode: Mode::Mock,
        pods,
        other_pods,
        instances: 0,
        other_instances: 0,
        vm: false,
        ready_replicas,
        discovery_pods,
        coverage: None,
        generation: 4,
        cached: None,
        now_ms: NOW_MS,
    }
}

/// `(status, reason, message)` of the row that `input` selects.
fn row(input: &ModeAppliedInput) -> (&'static str, String, String) {
    let c = mode_applied(input).condition;
    (c.status.as_str(), c.reason, c.message)
}

fn is(input: &ModeAppliedInput, status: &str, reason: &str, message: &str) -> bool {
    row(input) == (status, reason.to_string(), message.to_string())
}

#[test]
fn mwc_01_the_generation_is_the_observed_generation_of_the_status_and_of_the_condition() {
    let mut base = None;
    for generation in [1, 2, i64::MAX] {
        let out = mode_applied(&ModeAppliedInput {
            generation,
            ..input(2, 0, 2, 2)
        });
        assert_eq!(out.observed_generation, generation);
        assert_eq!(out.condition.observed_generation, generation);
        // Nothing else depends on the generation.
        let mut rest = out.clone();
        rest.observed_generation = 0;
        rest.condition.observed_generation = 0;
        match &base {
            None => base = Some(rest),
            Some(first) => assert_eq!(&rest, first),
        }
    }
}

#[test]
fn mwc_01_a_cached_condition_of_another_generation_does_not_change_the_output_generation() {
    let first = mode_applied(&input(2, 0, 2, 2));
    let next = mode_applied(&ModeAppliedInput {
        generation: 5,
        cached: Some(&first.condition),
        ..input(2, 0, 2, 2)
    });
    assert_eq!(next.observed_generation, 5);
    assert_eq!(next.condition.observed_generation, 5);
    // The status did not change, so neither did the time.
    assert_eq!(
        next.condition.last_transition_time,
        first.condition.last_transition_time
    );
}

#[test]
fn mwc_02_other_pods_give_pods_not_following_whatever_the_other_counts_are() {
    assert!(is(
        &input(2, 1, 2, 0),
        "False",
        "PodsNotFollowing",
        NOT_FOLLOWING
    ));
    assert!(is(
        &input(0, 1, 2, 1),
        "False",
        "PodsNotFollowing",
        NOT_FOLLOWING
    ));
    assert!(is(
        &input(0, 1, 0, 0),
        "False",
        "PodsNotFollowing",
        NOT_FOLLOWING
    ));
}

#[test]
fn mwc_02_no_pull_with_ready_pods_and_pushes_gives_no_pulls() {
    assert!(is(&input(0, 0, 2, 1), "False", "NoPulls", NO_PULLS));
    assert!(is(&input(0, 0, 1, 7), "False", "NoPulls", NO_PULLS));
}

#[test]
fn mwc_02_fewer_pods_than_ready_replicas_gives_pods_without_sidecar() {
    assert!(is(
        &input(1, 0, 2, 0),
        "False",
        "PodsWithoutSidecar",
        WITHOUT_SIDECAR
    ));
    assert!(is(
        &input(1, 0, 2, 5),
        "False",
        "PodsWithoutSidecar",
        WITHOUT_SIDECAR
    ));
    assert!(is(
        &input(0, 0, 2, 0),
        "False",
        "PodsWithoutSidecar",
        WITHOUT_SIDECAR
    ));
}

#[test]
fn mwc_02_enough_pods_gives_pods_following() {
    assert!(is(&input(2, 0, 2, 0), "True", "PodsFollowing", FOLLOWING));
    assert!(is(&input(3, 0, 2, 3), "True", "PodsFollowing", FOLLOWING));
    assert!(is(&input(0, 0, 0, 0), "True", "PodsFollowing", FOLLOWING));
    // Pushes without a ready pod are no proof of a missing pull.
    assert!(is(&input(0, 0, 0, 4), "True", "PodsFollowing", FOLLOWING));
}

#[test]
fn mwc_02_exactly_one_row_applies_and_the_mode_does_not_change_it() {
    for pods in 0..=3 {
        for other_pods in 0..=3 {
            for ready in 0..=3 {
                for discovery in 0..=3 {
                    // The table of the spec, in order.
                    let want = if other_pods > 0 {
                        ("False", "PodsNotFollowing")
                    } else if pods == 0 && ready > 0 && discovery > 0 {
                        ("False", "NoPulls")
                    } else if pods < ready {
                        ("False", "PodsWithoutSidecar")
                    } else {
                        ("True", "PodsFollowing")
                    };
                    for mode in [Mode::None, Mode::Discovery, Mode::Mock] {
                        let i = ModeAppliedInput {
                            mode,
                            ..input(pods, other_pods, ready, discovery)
                        };
                        let (status, reason, _) = row(&i);
                        assert_eq!(
                            (status, reason.as_str()),
                            want,
                            "{mode:?} pods {pods} other {other_pods} ready {ready} discovery {discovery}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn mwc_02_without_a_cached_condition_the_time_is_the_time_of_the_pass() {
    let c = mode_applied(&input(2, 0, 2, 0)).condition;
    assert_eq!(c.last_transition_time, NOW_TEXT);
    assert_eq!(c.observed_generation, 4);
}

#[test]
fn mwc_02_the_same_status_with_another_reason_keeps_the_cached_time() {
    // `False` `PodsWithoutSidecar` in the cache; `False` `NoPulls` now.
    let cached = Condition {
        status: ConditionStatus::False,
        reason: "PodsWithoutSidecar".into(),
        message: WITHOUT_SIDECAR.into(),
        observed_generation: 4,
        last_transition_time: "2026-12-01T08:00:00Z".into(),
    };
    let out = mode_applied(&ModeAppliedInput {
        cached: Some(&cached),
        ..input(0, 0, 2, 1)
    });
    assert_eq!(out.condition.reason, "NoPulls");
    assert_eq!(out.condition.message, NO_PULLS);
    assert_eq!(out.condition.last_transition_time, "2026-12-01T08:00:00Z");
}

#[test]
fn mwc_02_a_new_message_alone_keeps_the_cached_time() {
    let cached = Condition {
        status: ConditionStatus::True,
        reason: "PodsFollowing".into(),
        message: "an older text".into(),
        observed_generation: 4,
        last_transition_time: "2026-12-01T08:00:00Z".into(),
    };
    let out = mode_applied(&ModeAppliedInput {
        cached: Some(&cached),
        ..input(2, 0, 2, 0)
    });
    assert_eq!(out.condition.message, FOLLOWING);
    assert_eq!(out.condition.last_transition_time, "2026-12-01T08:00:00Z");
}

#[test]
fn mwc_02_another_status_takes_the_time_of_the_pass() {
    let cached = Condition {
        status: ConditionStatus::False,
        reason: "PodsWithoutSidecar".into(),
        message: WITHOUT_SIDECAR.into(),
        observed_generation: 4,
        last_transition_time: "2026-12-01T08:00:00Z".into(),
    };
    let out = mode_applied(&ModeAppliedInput {
        cached: Some(&cached),
        now_ms: LATER_MS,
        ..input(2, 0, 2, 0)
    });
    assert_eq!(out.condition.status, ConditionStatus::True);
    assert_eq!(out.condition.last_transition_time, "2026-12-02T10:00:30Z");
}

#[test]
fn mwc_02_the_time_is_rfc_3339_in_utc_to_the_second() {
    // The milliseconds are cut, not rounded.
    let c = mode_applied(&ModeAppliedInput {
        now_ms: NOW_MS + 999,
        ..input(1, 0, 0, 0)
    })
    .condition;
    assert_eq!(c.last_transition_time, NOW_TEXT);
}

#[test]
fn mwc_02_the_condition_is_a_kubernetes_condition_and_reads_back_from_its_list() {
    let c = mode_applied(&input(0, 0, 2, 1)).condition;
    let json = c.to_json();
    assert_eq!(
        json,
        json!({
            "type": "ModeApplied",
            "status": "False",
            "reason": "NoPulls",
            "message": NO_PULLS,
            "observedGeneration": 4,
            "lastTransitionTime": NOW_TEXT,
        })
    );
    // The cluster returns the list; other types in it are not ours.
    let list = json!([{"type": "Other", "status": "True", "reason": "R", "message": "m",
        "lastTransitionTime": NOW_TEXT}, json]);
    assert_eq!(Condition::from_conditions(&list), Some(c));
}

#[test]
fn mwc_02_a_list_without_a_readable_condition_gives_none() {
    assert_eq!(Condition::from_conditions(&json!([])), None);
    assert_eq!(Condition::from_conditions(&json!("x")), None);
    assert_eq!(
        Condition::from_conditions(&json!([{"type": "ModeApplied", "status": "Maybe",
            "reason": "R", "message": "m", "lastTransitionTime": NOW_TEXT}])),
        None
    );
    // Without a time, the item is not a condition the cluster would hold.
    assert_eq!(
        Condition::from_conditions(&json!([{"type": "ModeApplied", "status": "True",
            "reason": "R", "message": "m"}])),
        None
    );
}

const INSTANCES_NOT_FOLLOWING: &str =
    "Some instances pulled a mode that is not the effective mode.";
const NO_INSTANCE_PULLS: &str = "No instance pulled the mode.";

fn vm_input(
    mode: Mode,
    pods: u64,
    other_pods: u64,
    instances: u64,
    other_instances: u64,
    ready_replicas: u64,
    discovery_pods: u64,
) -> ModeAppliedInput<'static> {
    ModeAppliedInput {
        mode,
        pods,
        other_pods,
        instances,
        other_instances,
        vm: true,
        ready_replicas,
        discovery_pods,
        coverage: None,
        generation: 4,
        cached: None,
        now_ms: NOW_MS,
    }
}

#[test]
fn vm_16_external_workload_mode_applied_rows_and_messages() {
    // No instance pulls and no ready replicas -> False NoInstancePulls in every mode.
    for mode in [Mode::None, Mode::Discovery, Mode::Mock] {
        assert!(
            is(
                &vm_input(mode, 0, 0, 0, 0, 0, 0),
                "False",
                "NoInstancePulls",
                NO_INSTANCE_PULLS
            ),
            "mode {mode:?}"
        );
    }
    // otherInstances 1 -> False InstancesNotFollowing.
    assert!(is(
        &vm_input(Mode::Mock, 0, 0, 1, 1, 0, 0),
        "False",
        "InstancesNotFollowing",
        INSTANCES_NOT_FOLLOWING
    ));
    // instances 1 and no pod -> True PodsFollowing.
    assert!(is(
        &vm_input(Mode::Mock, 0, 0, 1, 0, 0, 0),
        "True",
        "PodsFollowing",
        FOLLOWING
    ));
    // Instances do not hide pods without a sidecar.
    assert!(is(
        &vm_input(Mode::Mock, 0, 0, 2, 0, 2, 0),
        "False",
        "PodsWithoutSidecar",
        WITHOUT_SIDECAR
    ));
    // Pods following with no instance pulls -> False NoInstancePulls.
    assert!(is(
        &vm_input(Mode::Mock, 2, 0, 0, 0, 2, 0),
        "False",
        "NoInstancePulls",
        NO_INSTANCE_PULLS
    ));
    // Row 2 (NoPulls) does not apply with spec.vm: discovery_pods from an instance still gives
    // PodsWithoutSidecar when ready_replicas > pods.
    assert!(is(
        &vm_input(Mode::Mock, 0, 0, 1, 0, 2, 1),
        "False",
        "PodsWithoutSidecar",
        WITHOUT_SIDECAR
    ));
    // Without spec.vm, instances and other_instances have no effect on MWC-02 rows.
    for (instances, other_instances) in [(0, 0), (0, 2), (3, 1)] {
        let out = ModeAppliedInput {
            instances,
            other_instances,
            vm: false,
            ..input(2, 0, 2, 0)
        };
        assert!(is(&out, "True", "PodsFollowing", FOLLOWING));
    }
}

#[test]
fn mwc_05_coverage_detects_uninjected_same_name_replacement_and_stale_pulls() {
    use std::collections::BTreeMap;

    let expected = vec![
        ExpectedPod {
            name: "app-0".into(),
            uid: "uid-a1".into(),
            injected: true,
        },
        ExpectedPod {
            name: "app-1".into(),
            uid: "uid-b2-new".into(),
            injected: false,
        },
    ];
    let pulls: BTreeMap<String, String> = [
        ("app-0".into(), format!("mock {NOW_MS} uid-a1")),
        ("app-1".into(), format!("mock {NOW_MS} uid-b1-old")),
        ("vm:ext-1".into(), format!("mock {NOW_MS}")),
    ]
    .into_iter()
    .collect();

    let cov = evaluate_coverage(Mode::Mock, &expected, true, &pulls, 300_000, NOW_MS);
    assert_eq!(
        cov.state,
        CoverageState::Partial,
        "coverage state should be partial"
    );
    assert_eq!(cov.expected, 2, "expected should count both running pods");
    assert_eq!(cov.injected, 1, "injected should count only app-0");
    assert_eq!(
        cov.active, 1,
        "active should credit only matching UID app-0"
    );
    assert_eq!(cov.uninjected, 1, "uninjected should count fail-open app-1");
    assert_eq!(cov.other_mode, 0, "other_mode should be zero");
    assert_eq!(
        cov.stale, 1,
        "stale should count old UID pull and ignore vm: prefix"
    );

    let out = mode_applied(&ModeAppliedInput {
        coverage: Some(cov),
        ..input(2, 0, 2, 0)
    });
    assert_eq!(
        (out.condition.status, out.condition.reason.as_str()),
        (ConditionStatus::False, "PodsWithoutSidecar"),
        "coverage with uninjected pod must override legacy count of 2 pulls"
    );

    // Legacy 2-token pull credits injected pod only, never uninjected pod.
    let legacy: BTreeMap<String, String> = [
        ("app-0".into(), format!("mock {NOW_MS}")),
        ("app-1".into(), format!("mock {NOW_MS}")),
    ]
    .into_iter()
    .collect();
    let cov_legacy = evaluate_coverage(Mode::Mock, &expected, true, &legacy, 300_000, NOW_MS);
    assert_eq!(cov_legacy.active, 1, "legacy pull credits injected app-0");
    assert_eq!(
        cov_legacy.uninjected, 1,
        "uninjected app-1 stays uninjected"
    );
    assert_eq!(
        cov_legacy.stale, 1,
        "legacy pull on uninjected app-1 counts as stale"
    );

    // Unsynced pod cache returns unknown and leaves legacy counts in charge.
    let cov_unknown = evaluate_coverage(Mode::Mock, &expected, false, &pulls, 300_000, NOW_MS);
    assert_eq!(
        cov_unknown.state,
        CoverageState::Unknown,
        "unsynced cache must be unknown"
    );
    let out_unknown = mode_applied(&ModeAppliedInput {
        coverage: Some(cov_unknown),
        ..input(2, 0, 2, 0)
    });
    assert_eq!(
        (
            out_unknown.condition.status,
            out_unknown.condition.reason.as_str()
        ),
        (ConditionStatus::True, "PodsFollowing"),
        "unknown coverage must fall back to legacy mode_applied counts"
    );

    // Invalid UID token is rejected as unreadable by parse_pull.
    assert_eq!(
        parse_pull(&format!("mock {NOW_MS} uid-a1")),
        Some((Mode::Mock, NOW_MS, Some("uid-a1"))),
        "valid 3-token pull should parse"
    );
    assert_eq!(
        parse_pull(&format!("mock {NOW_MS}")),
        Some((Mode::Mock, NOW_MS, None)),
        "valid 2-token pull should parse"
    );
    assert_eq!(
        parse_pull(&format!("mock {NOW_MS} {}", "x".repeat(129))),
        None,
        "UID longer than 128 bytes must be rejected"
    );
    assert_eq!(
        parse_pull(&format!("mock {NOW_MS} bad uid")),
        None,
        "whitespace in UID must be rejected"
    );
}
