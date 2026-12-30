//! DSC-26 (#985): namespace discovery policy egress headers, overrides, exclusions, and expiry.

use std::time::{SystemTime, UNIX_EPOCH};

use mimic_core::Mode;
use mimic_core::discovery::policy::{NAMESPACE_WILDCARD, NamespaceDiscoveryPolicy};

use super::egress::{pull, push_report, request};
use super::v2::{AUTHORITY, outbound_report};
use super::*;
use crate::workloads::MockSettings;

const SESSION: &str = "0123456789abcdef0123456789abcdef";

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after unix epoch")
        .as_secs()
}

fn concrete(s: &Setup, name: &str, deployment: &str, mock: bool, discovery: bool) {
    s.api
        .workloads
        .apply(&s.ns, name, deployment, vec![], vec![]);
    s.api.workloads.set_mock(
        &s.ns,
        name,
        MockSettings {
            mock,
            discovery,
            ..MockSettings::default()
        },
    );
}

#[tokio::test]
async fn dsc_26_namespace_discovery_policy_egress_headers_overrides_exclusions_and_expiry() {
    let s = setup(Options::default());
    let deadline = now_secs() + 3600;
    s.api
        .workloads
        .apply(&s.ns, "ns-default", NAMESPACE_WILDCARD, vec![], vec![]);
    s.api.workloads.set_namespace_policy(
        &s.ns,
        "ns-default",
        NamespaceDiscoveryPolicy {
            mode: Mode::Discovery,
            until: Some(deadline),
            exclude_deployments: vec!["billing".to_string()],
        },
    );
    push_report(&s, "api", SESSION, 1, &outbound_report(&[AUTHORITY])).await;

    // 1. Concrete workload absent: inherits namespace discovery + deadline on 200 and 304.
    let first = pull(&s, "api", None).await;
    assert_eq!(first.status, 200, "{}", first.text());
    assert_eq!(first.header("mimic-mode"), Some("discovery"));
    assert_eq!(
        first.header("mimic-discovery-until"),
        Some(deadline.to_string().as_str())
    );
    let etag = first.etag();
    let cached = pull(&s, "api", Some(&etag)).await;
    assert_eq!(cached.status, 304);
    assert_eq!(cached.header("mimic-mode"), Some("discovery"));
    assert_eq!(
        cached.header("mimic-discovery-until"),
        Some(deadline.to_string().as_str())
    );

    // 2. Excluded deployment stays `none` with empty header.
    let excluded = pull(&s, "billing", None).await;
    assert_eq!(excluded.status, 200);
    assert_eq!(excluded.header("mimic-mode"), Some("none"));
    assert_eq!(excluded.header("mimic-discovery-until"), Some(""));

    // 3. Explicit concrete `MimicWorkload` overrides namespace policy (`none` and `mock`).
    concrete(&s, "api-off", "api", false, false);
    let off = pull(&s, "api", None).await;
    assert_eq!(off.status, 200);
    assert_eq!(off.header("mimic-mode"), Some("none"));
    assert_eq!(off.header("mimic-discovery-until"), Some(""));

    concrete(&s, "api-mock", "api", true, false);
    let mocked = pull(&s, "api", None).await;
    assert_eq!(mocked.status, 200);
    assert_eq!(mocked.header("mimic-mode"), Some("mock"));
    assert_eq!(mocked.header("mimic-discovery-until"), Some(""));
    s.api.workloads.remove(&s.ns, "api-off");
    s.api.workloads.remove(&s.ns, "api-mock");

    // 4. Unauthorized refusal (401) carries no `Mimic-Discovery-Until`.
    let unauth = request(&s.router, Method::GET, Some("bad-token"), "api", "", None).await;
    assert_eq!(unauth.status, 401);
    assert_eq!(unauth.header("mimic-discovery-until"), None);

    // 5. Expired namespace policy reverts to `none` with empty header.
    s.api.workloads.set_namespace_policy(
        &s.ns,
        "ns-default",
        NamespaceDiscoveryPolicy {
            mode: Mode::Discovery,
            until: Some(now_secs().saturating_sub(1)),
            exclude_deployments: vec![],
        },
    );
    let expired = pull(&s, "api", None).await;
    assert_eq!(expired.status, 200);
    assert_eq!(expired.header("mimic-mode"), Some("none"));
    assert_eq!(expired.header("mimic-discovery-until"), Some(""));

    // 6. Namespace wildcard is never returned in concrete `deployments()` or `has()`.
    assert!(!s.api.workloads.has(&s.ns, NAMESPACE_WILDCARD));
    assert!(
        !s.api
            .workloads
            .deployments(&s.ns)
            .contains(NAMESPACE_WILDCARD)
    );
}
