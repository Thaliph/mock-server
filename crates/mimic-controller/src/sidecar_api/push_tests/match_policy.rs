//! #607 step 2: `Mimic-Mock-Match` on the egress answer (spec §7.7): MSX-06 (I).

use kube::api::DynamicObject;
use mimic_core::mock::MatchPolicy;

use super::egress::{Pulled, pull, push_report, request};
use super::v2::{AUTHORITY, outbound_report};
use super::*;
use crate::workloads::{MockSettings, mock_of};

/// Applies a `MimicWorkload` for `deployment` in `namespace` built from `spec` via `mock_of`.
fn apply_workload(s: &Setup, namespace: &str, name: &str, spec: serde_json::Value) {
    let object: DynamicObject = serde_json::from_value(serde_json::json!({
        "apiVersion": "mimic.platform.io/v1alpha1",
        "kind": "MimicWorkload",
        "metadata": {"name": name, "namespace": namespace},
        "spec": spec,
    }))
    .unwrap();
    let deployment = object.data["spec"]["deployment"].as_str().unwrap();
    s.api
        .workloads
        .apply(namespace, name, deployment, vec![], vec![]);
    s.api.workloads.set_mock(namespace, name, mock_of(&object));
}

fn match_header(answer: &Pulled) -> Option<&str> {
    answer.header("mimic-mock-match")
}

#[tokio::test]
async fn msx_06_200_and_304_carry_mimic_mock_match_in_every_mode_and_4xx_do_not() {
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &outbound_report(&[AUTHORITY])).await;

    // Without a `MimicWorkload`: `none`, `200` and `304` carry `Mimic-Mock-Match: strict`.
    let none_200 = pull(&s, "pay", None).await;
    assert_eq!(
        (none_200.status, match_header(&none_200)),
        (200, Some("strict"))
    );
    let none_etag = none_200.etag();
    let none_304 = pull(&s, "pay", Some(&none_etag)).await;
    assert_eq!(
        (none_304.status, none_304.etag(), match_header(&none_304)),
        (304, none_etag, Some("strict"))
    );

    // One `MimicWorkload` in mock has `spec.mock.match: lenient`: `200` and `304` carry `lenient`.
    apply_workload(
        &s,
        &s.ns,
        "pay-workload",
        serde_json::json!({"deployment": "pay", "mode": "mock", "mock": {"match": "lenient"}}),
    );
    let first = pull(&s, "pay", None).await;
    assert_eq!(first.status, 200);
    assert_eq!(match_header(&first), Some("lenient"));
    let held = first.etag();
    let cached = pull(&s, "pay", Some(&held)).await;
    assert_eq!(
        (cached.status, cached.etag(), match_header(&cached)),
        (304, held.clone(), Some("lenient"))
    );

    // Setting `strict` gives `304`, the same `ETag`, and `Mimic-Mock-Match: strict`.
    apply_workload(
        &s,
        &s.ns,
        "pay-workload",
        serde_json::json!({"deployment": "pay", "mode": "mock", "mock": {"match": "strict"}}),
    );
    let strict = pull(&s, "pay", Some(&held)).await;
    assert_eq!(
        (strict.status, strict.etag(), match_header(&strict)),
        (304, held.clone(), Some("strict"))
    );

    // A second `MimicWorkload` of the deployment, without `spec.mock`, gives `strict`.
    apply_workload(
        &s,
        &s.ns,
        "pay-workload",
        serde_json::json!({"deployment": "pay", "mode": "mock", "mock": {"match": "lenient"}}),
    );
    assert_eq!(
        match_header(&pull(&s, "pay", Some(&held)).await),
        Some("lenient")
    );
    apply_workload(
        &s,
        &s.ns,
        "pay-second",
        serde_json::json!({"deployment": "pay"}),
    );
    let with_second_304 = pull(&s, "pay", Some(&held)).await;
    assert_eq!(
        (
            with_second_304.status,
            with_second_304.etag(),
            match_header(&with_second_304)
        ),
        (304, held.clone(), Some("strict"))
    );
    let with_second_200 = pull(&s, "pay", None).await;
    assert_eq!(
        (with_second_200.status, match_header(&with_second_200)),
        (200, Some("strict"))
    );
    s.api.workloads.remove(&s.ns, "pay-second");

    // In `none` and `discovery`, `200` and `304` carry `Mimic-Mock-Match`.
    for mode in ["none", "discovery"] {
        for (policy, expected) in [
            (MatchPolicy::Lenient, "lenient"),
            (MatchPolicy::Strict, "strict"),
        ] {
            s.api.workloads.set_mock(
                &s.ns,
                "pay-workload",
                MockSettings {
                    discovery: mode == "discovery",
                    matching: policy,
                    ..MockSettings::default()
                },
            );
            let full = pull(&s, "pay", None).await;
            assert_eq!(
                (full.status, full.etag(), match_header(&full)),
                (200, held.clone(), Some(expected))
            );
            let cached = pull(&s, "pay", Some(&held)).await;
            assert_eq!(
                (cached.status, cached.etag(), match_header(&cached)),
                (304, held.clone(), Some(expected))
            );
        }
    }

    // A pod of namespace `b` gets the policy of its own deployment, never that of namespace `a`.
    let b = unique("elsewhere");
    apply_workload(
        &s,
        &s.ns,
        "pay-workload",
        serde_json::json!({"deployment": "pay", "mode": "mock", "mock": {"match": "lenient"}}),
    );
    apply_workload(
        &s,
        &b,
        "pay-workload",
        serde_json::json!({"deployment": "pay", "mode": "mock", "mock": {"match": "strict"}}),
    );
    let tok_b = token(&b, "pay", "t");
    let answer_b = request(
        &s.router,
        Method::GET,
        Some(&tok_b),
        "pay",
        "?format=1",
        None,
    )
    .await;
    assert_eq!(
        (answer_b.status, match_header(&answer_b)),
        (200, Some("strict"))
    );
    assert_eq!(
        match_header(&pull(&s, "pay", Some(&held)).await),
        Some("lenient")
    );

    // Refusals before the caller is authorized, and of a bad request, carry no `Mimic-Mock-Match`.
    let tok = token(&s.ns, "pay", "t");
    for (method, credential, query, status) in [
        (Method::GET, None, "?format=1", 401),
        (Method::GET, Some("other-pod"), "?format=1", 403),
        (Method::GET, Some(tok.as_str()), "?format=3", 400),
        (Method::POST, Some(tok.as_str()), "?format=1", 405),
    ] {
        let answer = request(&s.router, method, credential, "pay", query, None).await;
        assert_eq!((answer.status, match_header(&answer)), (status, None));
    }

    let limited = setup(Options {
        rate: 1,
        ..Options::default()
    });
    apply_workload(
        &limited,
        &limited.ns,
        "pay-workload",
        serde_json::json!({"deployment": "pay", "mode": "mock", "mock": {"match": "lenient"}}),
    );
    let _ = pull(&limited, "pay", None).await;
    let _ = pull(&limited, "pay", None).await;
    let answer_429 = pull(&limited, "pay", None).await;
    assert_eq!((answer_429.status, match_header(&answer_429)), (429, None));

    // A controller that cannot give the set still gives the policy (#900).
    let down = setup(Options {
        valkey: "redis://127.0.0.1:1".to_string(),
        ..Options::default()
    });
    apply_workload(
        &down,
        &down.ns,
        "pay-workload",
        serde_json::json!({"deployment": "pay", "mode": "mock", "mock": {"match": "lenient"}}),
    );
    let answer_503 = pull(&down, "pay", None).await;
    assert_eq!(
        (answer_503.status, match_header(&answer_503)),
        (503, Some("lenient"))
    );

    let large = setup(Options {
        max_egress: 64 << 10,
        ..Options::default()
    });
    apply_workload(
        &large,
        &large.ns,
        "pay-workload",
        serde_json::json!({"deployment": "pay", "mode": "mock", "mock": {"match": "lenient"}}),
    );
    push_report(&large, "pay", SESSION, 1, &super::egress::fat_report("k")).await;
    let answer_507 = pull(&large, "pay", None).await;
    assert_eq!(
        (answer_507.status, match_header(&answer_507)),
        (507, Some("lenient"))
    );
}

#[tokio::test]
async fn mck_25_egress_carries_sanitized_match_headers_and_push_preserves_them() {
    use mimic_core::discovery::observed::Observation;
    use mimic_core::discovery::redact::Redactor;
    use mimic_core::discovery::report::{Direction, Exchange, Report, Via};
    use mimic_core::discovery::scope::ScopeKey;

    let s = setup(Options::default());
    let apply_with_spec = |name: &str, spec: serde_json::Value| {
        let object: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "mimic.platform.io/v1alpha1",
            "kind": "MimicWorkload",
            "metadata": {"name": name, "namespace": s.ns},
            "spec": spec,
        }))
        .unwrap();
        crate::workloads::apply(&s.api.workloads, &object, None);
    };

    // Two workloads union their allowlists, lower-case, sort, deduplicate and strip secrets.
    apply_with_spec(
        "pay-a",
        serde_json::json!({
            "deployment": "pay",
            "mode": "mock",
            "mock": {"matchHeaders": ["X-Tenant", "Authorization", "X-Api-Key", "X-Custom-Secret"]},
            "discovery": {"redact": ["X-Custom-Secret"]}
        }),
    );
    apply_with_spec(
        "pay-b",
        serde_json::json!({
            "deployment": "pay",
            "mode": "mock",
            "mock": {"matchHeaders": ["X-Api-Version", "x-tenant", "X-Signature"]}
        }),
    );

    // Push an outbound exchange with an allowlisted header and a secret header.
    let mut report = Report::new(Some(pod_of("pay")));
    let allow_redactor = Redactor::new(["x-custom-secret"])
        .with_allowed_outbound_headers(["x-tenant", "x-api-version"]);
    report.record_at(
        ScopeKey::Authority(AUTHORITY.to_string()),
        &Via {
            tls: true,
            sni: Some("api.example.com"),
            dst: None,
        },
        &LIMITS,
        &allow_redactor,
        &Exchange {
            direction: Direction::Outbound,
            port: 443,
            method: "GET",
            path: "/v1/orders",
            status: 200,
            head_ms: 4,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation {
                query: "",
                req_headers: &[
                    ("x-tenant", "acme"),
                    ("x-api-version", "2026-01"),
                    ("x-custom-secret", "must-not-stay"),
                ],
                req_body: None,
                resp_headers: &[("content-type", "application/json")],
                resp_body: Some(br#"{"ok":true}"#),
                resp_trailers: &[],
                resp_marks: &[],
            },
        },
    );
    push_report(&s, "pay", SESSION, 1, &report).await;

    let first = pull(&s, "pay", None).await;
    assert_eq!(first.status, 200);
    assert_eq!(
        first.header("mimic-mock-match-headers"),
        Some("x-api-version,x-tenant")
    );
    let body = first.text();
    assert!(body.contains("acme"), "allowlisted header value kept");
    assert!(
        !body.contains("must-not-stay"),
        "custom redacted header value stripped"
    );

    let etag = first.etag();
    let cached = pull(&s, "pay", Some(&etag)).await;
    assert_eq!(cached.status, 304);
    assert_eq!(
        cached.header("mimic-mock-match-headers"),
        Some("x-api-version,x-tenant")
    );

    // Clearing matchHeaders emits an empty header on 304.
    apply_with_spec(
        "pay-a",
        serde_json::json!({"deployment": "pay", "mode": "mock"}),
    );
    apply_with_spec(
        "pay-b",
        serde_json::json!({"deployment": "pay", "mode": "mock"}),
    );
    let cleared = pull(&s, "pay", Some(&etag)).await;
    assert_eq!(cleared.status, 304);
    assert_eq!(cleared.header("mimic-mock-match-headers"), Some(""));

    // 401/403/400/405/429 carry no header; authorized 503 carries it.
    let tok = token(&s.ns, "pay", "t");
    for (method, credential, query, status) in [
        (Method::GET, None, "?format=1", 401),
        (Method::GET, Some("other-pod"), "?format=1", 403),
        (Method::GET, Some(tok.as_str()), "?format=3", 400),
        (Method::POST, Some(tok.as_str()), "?format=1", 405),
    ] {
        let answer = request(&s.router, method, credential, "pay", query, None).await;
        assert_eq!(
            (answer.status, answer.header("mimic-mock-match-headers")),
            (status, None)
        );
    }

    let down = setup(Options {
        valkey: "redis://127.0.0.1:1".to_string(),
        ..Options::default()
    });
    let object: DynamicObject = serde_json::from_value(serde_json::json!({
        "apiVersion": "mimic.platform.io/v1alpha1",
        "kind": "MimicWorkload",
        "metadata": {"name": "pay-down", "namespace": down.ns},
        "spec": {"deployment": "pay", "mode": "mock", "mock": {"matchHeaders": ["X-Tenant"]}},
    }))
    .unwrap();
    crate::workloads::apply(&down.api.workloads, &object, None);
    let answer_503 = pull(&down, "pay", None).await;
    assert_eq!(
        (
            answer_503.status,
            answer_503.header("mimic-mock-match-headers")
        ),
        (503, Some("x-tenant"))
    );
}
