//! DSC-26 (#985): time-bounded namespace discovery policy with per-workload overrides.

use super::policy::{
    MAX_EXCLUDE_DEPLOYMENTS, NAMESPACE_WILDCARD, NamespaceDiscoveryPolicy,
    evaluate_namespace_discovery, format_discovery_until_header, parse_discovery_until_header,
    parse_rfc3339_utc,
};
use crate::Mode;

#[test]
fn dsc_26_parse_rfc3339_utc_handles_valid_and_rejects_invalid_timestamps() {
    assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:01Z"), Some(1));
    assert_eq!(
        parse_rfc3339_utc("2026-12-30T08:00:00Z"),
        Some(1_798_617_600)
    );
    assert_eq!(
        parse_rfc3339_utc("2024-02-29T23:59:59Z"),
        Some(1_709_251_199)
    );
    assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_utc("2023-02-29T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_utc("2026-12-30T08:00:00+01:00"), None);
    assert_eq!(parse_rfc3339_utc("2026-12-30 08:00:00Z"), None);
    assert_eq!(parse_rfc3339_utc("2026-13-01T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_utc("2026-12-32T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_utc("2026-12-30T24:00:00Z"), None);
    assert_eq!(parse_rfc3339_utc("not-a-timestamp"), None);
}

#[test]
fn dsc_26_namespace_policy_activates_until_deadline_and_expires() {
    assert_eq!(NAMESPACE_WILDCARD, "*");
    let policy = NamespaceDiscoveryPolicy {
        mode: Mode::Discovery,
        until: Some(1_000),
        exclude_deployments: vec!["billing".to_string()],
    };
    let active = evaluate_namespace_discovery(&[&policy], "api", 999);
    assert!(active.discovery);
    assert_eq!(active.until, Some(1_000));

    let at_deadline = evaluate_namespace_discovery(&[&policy], "api", 1_000);
    assert!(!at_deadline.discovery);
    assert_eq!(at_deadline.until, None);

    let after = evaluate_namespace_discovery(&[&policy], "api", 1_500);
    assert!(!after.discovery);
    assert_eq!(after.until, None);

    // Multiple "*" policies: earliest non-expired deadline wins.
    let longer = NamespaceDiscoveryPolicy {
        mode: Mode::Discovery,
        until: Some(2_000),
        exclude_deployments: vec![],
    };
    let expired = NamespaceDiscoveryPolicy {
        mode: Mode::Discovery,
        until: Some(900),
        exclude_deployments: vec![],
    };
    let combined = evaluate_namespace_discovery(&[&longer, &policy, &expired], "api", 999);
    assert!(combined.discovery);
    assert_eq!(combined.until, Some(1_000));
}

#[test]
fn dsc_26_explicit_workload_override_and_exclusions_always_win_and_mock_forbidden() {
    let policy = NamespaceDiscoveryPolicy {
        mode: Mode::Discovery,
        until: Some(5_000),
        exclude_deployments: vec!["billing".to_string()],
    };
    let other_policy = NamespaceDiscoveryPolicy {
        mode: Mode::Discovery,
        until: Some(6_000),
        exclude_deployments: vec![],
    };
    // Exclusion wins across multiple "*" policies.
    let excluded = evaluate_namespace_discovery(&[&policy, &other_policy], "billing", 1_000);
    assert!(!excluded.discovery);
    assert_eq!(excluded.until, None);

    // `mode: mock` on "*" is always ignored in core.
    let forbidden_mock = NamespaceDiscoveryPolicy {
        mode: Mode::Mock,
        until: Some(5_000),
        exclude_deployments: vec![],
    };
    let ignored = evaluate_namespace_discovery(&[&forbidden_mock], "api", 1_000);
    assert!(!ignored.discovery);
    assert_eq!(ignored.until, None);

    // `mode: discovery` on "*" without `until` is ignored (time-bounded required).
    let unbounded = NamespaceDiscoveryPolicy {
        mode: Mode::Discovery,
        until: None,
        exclude_deployments: vec![],
    };
    let ignored_unbounded = evaluate_namespace_discovery(&[&unbounded], "api", 1_000);
    assert!(!ignored_unbounded.discovery);
    assert_eq!(ignored_unbounded.until, None);

    // Exclusion list bound constant is 256.
    assert_eq!(MAX_EXCLUDE_DEPLOYMENTS, 256);
}

#[test]
fn dsc_26_discovery_until_header_round_trips_and_rejects_invalid() {
    assert_eq!(
        format_discovery_until_header(Some(1_798_617_600)),
        "1798617600"
    );
    assert_eq!(format_discovery_until_header(None), "");
    assert_eq!(
        parse_discovery_until_header(&["1798617600"]),
        Some(Some(1_798_617_600))
    );
    assert_eq!(parse_discovery_until_header(&[""]), Some(None));
    assert_eq!(parse_discovery_until_header(&["0"]), None);
    assert_eq!(parse_discovery_until_header(&["-1"]), None);
    assert_eq!(parse_discovery_until_header(&["abc"]), None);
    assert_eq!(parse_discovery_until_header(&["100", "200"]), None);
    assert_eq!(parse_discovery_until_header(&[]), None);
}
