//! MCK-25: opt-in allowlisted business header matching without secrets (#989).
//! Canaries never appear in assertion messages.

use std::net::SocketAddr;

use crate::discovery::egress::EgressSet;
use crate::discovery::observed::Observation;
use crate::discovery::redact::Redactor;
use crate::discovery::report::{Direction, Exchange, Limits, Report, Via};
use crate::discovery::scope::ScopeKey;

use super::{
    Index, MatchPolicy, Miss, Request, Tier, format_match_headers_header,
    parse_match_headers_header, sanitize_match_headers,
};

const AUTH: &str = "api.example.com:443";
const PLAIN: Via<'static> = Via {
    tls: true,
    sni: Some("api.example.com"),
    dst: None,
};
const CANARY_JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJjYW5hcnkifQ.c2lnbmF0dXJl";
const CANARY_TOKEN: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";

fn limits() -> Limits {
    Limits {
        max_literals: 8,
        max_endpoints: 256,
        max_authorities: 64,
        sample_budget: 16 << 20,
    }
}

type SampleSpec<'a> = (&'a [(&'a str, &'a str)], u16, &'a str);

fn record_with_redactor(redactor: &Redactor, entries: &[SampleSpec<'_>]) -> EgressSet {
    let mut report = Report::new(None);
    for (req_headers, status, body) in entries {
        report.record_at(
            ScopeKey::Authority(AUTH.into()),
            &PLAIN,
            &limits(),
            redactor,
            &Exchange {
                direction: Direction::Outbound,
                port: 443,
                method: "GET",
                path: "/orders",
                status: *status,
                head_ms: 5,
                host: None,
                grpc: false,
                grpc_schema: None,
                observation: Observation {
                    query: "",
                    req_headers,
                    req_body: None,
                    resp_headers: &[("content-type", "application/json")],
                    resp_body: Some(body.as_bytes()),
                    resp_trailers: &[],
                    resp_marks: &[],
                },
            },
        );
    }
    EgressSet::project(&report)
}

fn make_request<'a>(headers: &'a [(&'a str, &'a str)]) -> Request<'a> {
    Request {
        method: "GET",
        target: Some("api.example.com"),
        tls: true,
        sni: Some("api.example.com"),
        dst: "127.0.0.1:443".parse::<SocketAddr>().unwrap(),
        h2: false,
        path: "/orders",
        query: "",
        headers,
        body: None,
    }
}

#[test]
fn mck_25_allowlisted_business_headers_distinguish_samples_and_non_allowlisted_do_not() {
    let allow = vec!["x-api-version".to_string(), "x-tenant".to_string()];
    let redactor =
        Redactor::default().with_allowed_outbound_headers(allow.iter().map(String::as_str));
    let set = record_with_redactor(
        &redactor,
        &[
            (
                &[
                    ("x-tenant", "alpha"),
                    ("x-api-version", "2026-01"),
                    ("x-request-id", "req-1"),
                ],
                200,
                r#"{"tenant":"alpha"}"#,
            ),
            (
                &[
                    ("x-tenant", "beta"),
                    ("x-api-version", "2026-02"),
                    ("x-request-id", "req-2"),
                ],
                201,
                r#"{"tenant":"beta"}"#,
            ),
        ],
    );
    let index = Index::build(set);

    let alpha = make_request(&[
        ("X-Tenant", "alpha"),
        ("x-api-version", "2026-01"),
        ("x-request-id", "different-id"),
    ]);
    let hit_alpha = index
        .lookup_with_headers(&redactor, &alpha, MatchPolicy::Strict, &allow)
        .expect("alpha exact match");
    assert_eq!(hit_alpha.tier, Tier::Exact);
    assert_eq!(hit_alpha.answer.status(), 200);

    let beta = make_request(&[
        ("x-tenant", "beta"),
        ("X-Api-Version", "2026-02"),
        ("x-request-id", "another-id"),
    ]);
    let hit_beta = index
        .lookup_with_headers(&redactor, &beta, MatchPolicy::Strict, &allow)
        .expect("beta exact match");
    assert_eq!(hit_beta.tier, Tier::Exact);
    assert_eq!(hit_beta.answer.status(), 201);

    let unknown = make_request(&[("x-tenant", "gamma"), ("x-api-version", "2026-01")]);
    assert_eq!(
        index
            .lookup_with_headers(&redactor, &unknown, MatchPolicy::Strict, &allow)
            .unwrap_err(),
        Miss::NoMatch
    );

    let lenient = index
        .lookup_with_headers(&redactor, &unknown, MatchPolicy::Lenient, &allow)
        .expect("lenient match");
    assert_eq!(lenient.tier, Tier::Endpoint);
    assert_eq!(lenient.answer.status(), 200);

    // Without allowlist configured, the first sample answers regardless of header values.
    let without = index
        .lookup_with_headers(&Redactor::default(), &unknown, MatchPolicy::Strict, &[])
        .expect("empty allowlist ignores headers");
    assert_eq!(without.tier, Tier::Exact);
    assert_eq!(without.answer.status(), 200);
}

#[test]
fn mck_25_secret_header_names_and_custom_redact_names_are_rejected_from_allowlist() {
    let base = Redactor::new(["x-internal-corp"]);
    let raw = [
        "Authorization",
        "Proxy-Authorization",
        "Cookie",
        "Set-Cookie",
        "X-Api-Key",
        "X-Auth-Token",
        "X-Signature",
        "X-Tenant-Key",
        "X-Req-Sig",
        "X-Internal-Corp",
        "X-Tenant",
        "x-tenant",
        "bad header",
        "X-Api-Version",
    ];
    let sanitized = sanitize_match_headers(raw, &base);
    assert_eq!(sanitized, vec!["x-api-version", "x-tenant"]);

    let outbound = base.with_allowed_outbound_headers(raw).outbound_request();
    assert_eq!(outbound.header("x-tenant", "acme"), "acme");
    assert_eq!(outbound.header("x-internal-corp", "secret"), "mimic-secret");
    assert_eq!(outbound.header("x-api-key", "secret"), "mimic-secret");
    assert_eq!(outbound.header("x-auth-token", "secret"), "mimic-secret");
    assert_eq!(outbound.header("x-signature", "secret"), "mimic-secret");
    assert_eq!(outbound.header("x-tenant-key", "secret"), "mimic-secret");
    assert_eq!(outbound.header("x-req-sig", "secret"), "mimic-secret");
}

#[test]
fn mck_25_secret_value_inside_allowlisted_header_is_redacted_and_not_matched() {
    let allow = vec!["x-tenant".to_string()];
    let redactor =
        Redactor::default().with_allowed_outbound_headers(allow.iter().map(String::as_str));
    let set = record_with_redactor(
        &redactor,
        &[(&[("x-tenant", CANARY_JWT)], 200, r#"{"ok":true}"#)],
    );
    let json = serde_json::to_string(&set).expect("serialize egress set");
    assert!(
        !json.contains(CANARY_JWT),
        "JWT canary leaked into egress set"
    );

    let index = Index::build(set);
    let req_with_token = make_request(&[("x-tenant", CANARY_TOKEN)]);
    let hit = index
        .lookup_with_headers(&redactor, &req_with_token, MatchPolicy::Strict, &allow)
        .expect("redacted placeholder header is ignored on both sides");
    assert_eq!(hit.tier, Tier::Exact);
}

#[test]
fn mck_25_parse_match_headers_header_accepts_empty_and_valid_and_rejects_invalid() {
    assert_eq!(parse_match_headers_header(&[""]), Some(Vec::new()));
    assert_eq!(
        parse_match_headers_header(&["x-tenant,x-api-version,x-tenant"]),
        Some(vec!["x-api-version".to_string(), "x-tenant".to_string()])
    );
    assert_eq!(
        format_match_headers_header(&["x-api-version".to_string(), "x-tenant".to_string()]),
        "x-api-version,x-tenant"
    );

    // Invalid cases: multiple header lines, uppercase, spaces, empty element, bad chars, >16.
    assert_eq!(parse_match_headers_header(&[]), None);
    assert_eq!(parse_match_headers_header(&["x-a", "x-b"]), None);
    assert_eq!(parse_match_headers_header(&["X-Tenant"]), None);
    assert_eq!(parse_match_headers_header(&["x-tenant, x-ver"]), None);
    assert_eq!(parse_match_headers_header(&["x-tenant,"]), None);
    assert_eq!(parse_match_headers_header(&["x_tenant"]), None);
    let too_long = "x".repeat(65);
    assert_eq!(parse_match_headers_header(&[too_long.as_str()]), None);
    let seventeen = (0..17)
        .map(|i| format!("x-h-{i}"))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(parse_match_headers_header(&[seventeen.as_str()]), None);
}

#[test]
fn mck_25_outbound_redactor_preserves_allowlisted_non_secret_headers_only() {
    let base = Redactor::new(["x-secret-biz"]);
    let with_allow = base
        .with_allowed_outbound_headers(["x-tenant", "x-secret-biz", "x-api-key"])
        .outbound_request();
    assert!(!with_allow.header_name_matches("x-tenant"));
    assert!(with_allow.header_name_matches("x-other-unlisted"));
    assert!(with_allow.header_name_matches("x-secret-biz"));
    assert!(with_allow.header_name_matches("x-api-key"));
    assert_eq!(with_allow.header("x-tenant", "eu-west"), "eu-west");
    assert_eq!(with_allow.header("x-other-unlisted", "val"), "mimic-secret");
    assert_eq!(with_allow.header("x-tenant", CANARY_TOKEN), "mimic-token");
    assert_eq!(
        with_allow.header("x-tenant", "https://example.test/path?token=abc"),
        "https://example.test/path?token=mimic-token"
    );
}

/// Records one exchange of `x-tenant: <tenant>` for each `(redactor, tenant, body)`.
fn record_each(entries: &[(&Redactor, &str, &str)]) -> EgressSet {
    let headers: Vec<[(&str, &str); 1]> = entries.iter().map(|e| [("x-tenant", e.1)]).collect();
    let entries: Vec<RedactedSpec<'_>> = entries
        .iter()
        .zip(&headers)
        .map(|((redactor, _, body), headers)| (*redactor, &headers[..], *body))
        .collect();
    record_with_headers(&entries)
}

type RedactedSpec<'a> = (&'a Redactor, &'a [(&'a str, &'a str)], &'a str);

/// Records one exchange with these headers for each `(redactor, headers, body)`.
fn record_with_headers(entries: &[RedactedSpec<'_>]) -> EgressSet {
    let mut report = Report::new(None);
    for (redactor, req_headers, body) in entries {
        report.record_at(
            ScopeKey::Authority(AUTH.into()),
            &PLAIN,
            &limits(),
            redactor,
            &Exchange {
                direction: Direction::Outbound,
                port: 443,
                method: "GET",
                path: "/orders",
                status: 200,
                head_ms: 5,
                host: None,
                grpc: false,
                grpc_schema: None,
                observation: Observation {
                    query: "",
                    req_headers,
                    req_body: None,
                    resp_headers: &[("content-type", "application/json")],
                    resp_body: Some(body.as_bytes()),
                    resp_trailers: &[],
                    resp_marks: &[],
                },
            },
        );
    }
    EgressSet::project(&report)
}

#[test]
fn mck_30_a_sample_with_the_header_value_wins_over_one_recorded_before_the_list() {
    let allow = vec!["x-tenant".to_string()];
    let before = Redactor::default();
    let after = before.with_allowed_outbound_headers(allow.iter().map(String::as_str));
    // The samples are in the order of their content hash: with 32 old answers, some are first.
    for old in 0..32 {
        let body = format!(r#"{{"old":{old}}}"#);
        let index = Index::build(record_each(&[
            (&before, "alpha", &body),
            (&after, "beta", r#"{"tenant":"beta"}"#),
        ]));
        let answer = |tenant: &str| {
            let headers = [("x-tenant", tenant)];
            let request = make_request(&headers);
            let hit = index
                .lookup_with_headers(&after, &request, MatchPolicy::Strict, &allow)
                .expect("an exact sample");
            assert_eq!(hit.tier, Tier::Exact, "old answer {old}, tenant {tenant}");
            String::from_utf8(hit.answer.body.to_vec()).expect("a JSON text")
        };
        assert_eq!(
            answer("beta"),
            r#"{"tenant":"beta"}"#,
            "old answer {old}: the sample of beta must answer beta"
        );
        assert_eq!(
            answer("alpha"),
            body,
            "old answer {old}: without a sample of alpha, the old sample answers"
        );
    }
}

#[test]
fn mck_31_a_listed_header_that_looks_volatile_is_still_compared() {
    let allow = vec!["x-tenant".to_string()];
    let redactor =
        Redactor::default().with_allowed_outbound_headers(allow.iter().map(String::as_str));
    // One call for each tenant: 3 observations, all distinct, are volatile (spec §6).
    let set = record_each(&[
        (&redactor, "alpha", r#"{"tenant":"alpha"}"#),
        (&redactor, "beta", r#"{"tenant":"beta"}"#),
        (&redactor, "gamma", r#"{"tenant":"gamma"}"#),
    ]);
    assert!(
        serde_json::to_string(&set)
            .expect("an egress set")
            .contains(r#""request.header/x-tenant""#),
        "the header must be volatile, else this test checks nothing"
    );
    let index = Index::build(set);
    for tenant in ["alpha", "beta", "gamma"] {
        let headers = [("x-tenant", tenant)];
        let hit = index
            .lookup_with_headers(
                &redactor,
                &make_request(&headers),
                MatchPolicy::Strict,
                &allow,
            )
            .expect("an exact sample");
        let body = String::from_utf8(hit.answer.body.to_vec()).expect("a JSON text");
        assert_eq!(body, format!(r#"{{"tenant":"{tenant}"}}"#));
    }
    let unknown = [("x-tenant", "delta")];
    assert_eq!(
        index
            .lookup_with_headers(
                &redactor,
                &make_request(&unknown),
                MatchPolicy::Strict,
                &allow,
            )
            .unwrap_err(),
        Miss::NoMatch,
        "a tenant that was not recorded has no exact sample"
    );
}

#[test]
fn mck_30_of_two_partial_samples_the_one_with_more_compared_fields_wins_and_a_tie_goes_to_the_first()
 {
    let list = |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
    let none = Redactor::default();
    let tenant = none.with_allowed_outbound_headers(["x-tenant"]);
    let both = none.with_allowed_outbound_headers(["x-region", "x-tenant"]);
    let allow = list(&["x-region", "x-tenant"]);
    // The JWT is a placeholder on each side: no sample can have all the fields of the request.
    let sent = [("x-region", CANARY_JWT), ("x-tenant", "beta")];
    for old in 0..32 {
        let old_body = format!(r#"{{"old":{old}}}"#);
        let set = record_with_headers(&[
            (&none, &sent, &old_body),
            (&tenant, &sent, r#"{"tenant":"beta"}"#),
        ]);
        let index = Index::build(set);
        let hit = index
            .lookup_with_headers(&both, &make_request(&sent), MatchPolicy::Strict, &allow)
            .expect("an exact sample");
        assert_eq!(hit.tier, Tier::Exact);
        assert!(
            &*hit.answer.body == br#"{"tenant":"beta"}"#,
            "old answer {old}: the sample that compares the tenant must answer"
        );

        // Two samples that compare no header: the first one answers.
        let set = record_with_headers(&[
            (&none, &sent, &old_body),
            (&none, &sent, r#"{"tenant":"beta"}"#),
        ]);
        let first = serde_json::to_string(&set).expect("an egress set");
        let old_is_first =
            first.find(&format!(r#""old":{old}"#)) < first.find(r#""tenant":"beta""#);
        let index = Index::build(set);
        let hit = index
            .lookup_with_headers(&both, &make_request(&sent), MatchPolicy::Strict, &allow)
            .expect("an exact sample");
        assert_eq!(
            &*hit.answer.body == old_body.as_bytes(),
            old_is_first,
            "old answer {old}: a tie must go to the first sample"
        );
    }
}
