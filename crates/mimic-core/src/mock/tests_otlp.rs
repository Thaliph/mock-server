//! MCK-23: pure OTLP collector passthrough preflight checks (#984).

use std::net::IpAddr;

use super::otlp::{
    OtlpCheckInput, OtlpCheckStatus, OtlpProtocol, OtlpTarget, check_otlp_passthrough,
};
use crate::Mode;

fn ip(s: &str) -> IpAddr {
    s.parse().expect("valid ip")
}

#[test]
fn mck_23_otlp_http_allows_matching_host_wildcard_or_ip_and_flags_intercepted() {
    let target = OtlpTarget {
        protocol: OtlpProtocol::Http,
        host: Some("otel.obs.svc.cluster.local".to_string()),
        ip: Some(ip("10.96.0.42")),
    };
    let exact = ["otel.obs.svc.cluster.local".to_string()];
    let report = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &exact,
        target: &target,
        strict_allowed_passthrough: None,
    });
    assert_eq!(report.status, OtlpCheckStatus::Allowed);
    assert_eq!(
        report.matched_entry.as_deref(),
        Some("otel.obs.svc.cluster.local")
    );

    let wildcard = ["*.obs.svc.cluster.local".to_string()];
    let report_wc = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &wildcard,
        target: &target,
        strict_allowed_passthrough: None,
    });
    assert_eq!(report_wc.status, OtlpCheckStatus::Allowed);

    let by_ip = ["10.96.0.42".to_string()];
    let report_ip = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &by_ip,
        target: &target,
        strict_allowed_passthrough: None,
    });
    assert_eq!(report_ip.status, OtlpCheckStatus::Allowed);
    assert_eq!(report_ip.matched_entry.as_deref(), Some("10.96.0.42"));

    let empty: [String; 0] = [];
    let intercepted = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &empty,
        target: &target,
        strict_allowed_passthrough: None,
    });
    assert_eq!(intercepted.status, OtlpCheckStatus::Intercepted);
    assert_eq!(
        intercepted.required_entry.as_deref(),
        Some("otel.obs.svc.cluster.local")
    );
}

#[test]
fn mck_23_otlp_cleartext_grpc_requires_ip_and_rejects_hostname_only_passthrough() {
    let no_ip = OtlpTarget {
        protocol: OtlpProtocol::Grpc,
        host: Some("otel.obs.svc.cluster.local".to_string()),
        ip: None,
    };
    let hostname_only = ["otel.obs.svc.cluster.local".to_string()];
    let invalid = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &hostname_only,
        target: &no_ip,
        strict_allowed_passthrough: None,
    });
    assert_eq!(invalid.status, OtlpCheckStatus::InvalidTarget);
    assert_eq!(invalid.required_entry, None);

    let with_ip = OtlpTarget {
        protocol: OtlpProtocol::Grpc,
        host: Some("otel.obs.svc.cluster.local".to_string()),
        ip: Some(ip("10.96.0.42")),
    };
    let intercepted = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &hostname_only,
        target: &with_ip,
        strict_allowed_passthrough: None,
    });
    assert_eq!(intercepted.status, OtlpCheckStatus::Intercepted);
    assert_eq!(intercepted.required_entry.as_deref(), Some("10.96.0.42"));
    assert!(
        intercepted.hints.iter().any(|h| h.contains("4317")),
        "expected cleartext gRPC 4317 hint, got {:?}",
        intercepted.hints
    );

    let by_ip = ["10.96.0.42".to_string()];
    let allowed = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &by_ip,
        target: &with_ip,
        strict_allowed_passthrough: None,
    });
    assert_eq!(allowed.status, OtlpCheckStatus::Allowed);
    assert_eq!(allowed.matched_entry.as_deref(), Some("10.96.0.42"));
}

#[test]
fn mck_23_otlp_tls_matches_sni_host_not_ip_and_flags_invalid_passthrough_entries() {
    let target = OtlpTarget {
        protocol: OtlpProtocol::GrpcTls,
        host: Some("otel.example.com".to_string()),
        ip: Some(ip("10.96.0.42")),
    };
    let bad_and_ip = [
        "otel.example.com:4317".to_string(),
        "https://otel.example.com".to_string(),
        "10.96.0.42".to_string(),
    ];
    let report = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &bad_and_ip,
        target: &target,
        strict_allowed_passthrough: None,
    });
    assert_eq!(report.status, OtlpCheckStatus::Intercepted);
    assert_eq!(
        report.invalid_passthrough_entries,
        vec![
            "https://otel.example.com".to_string(),
            "otel.example.com:4317".to_string(),
        ]
    );
    assert_eq!(report.required_entry.as_deref(), Some("otel.example.com"));
    assert!(
        report
            .hints
            .iter()
            .any(|h| h.to_ascii_lowercase().contains("sni")),
        "expected SNI hint, got {:?}",
        report.hints
    );

    let no_sni = OtlpTarget {
        protocol: OtlpProtocol::Https,
        host: None,
        ip: Some(ip("10.96.0.42")),
    };
    let by_ip = ["10.96.0.42".to_string()];
    let ip_ok = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &by_ip,
        target: &no_sni,
        strict_allowed_passthrough: None,
    });
    assert_eq!(ip_ok.status, OtlpCheckStatus::Allowed);
}

#[test]
fn mck_23_otlp_preflight_checks_non_mock_and_strict_isolation_allowed_passthrough() {
    let target = OtlpTarget {
        protocol: OtlpProtocol::Http,
        host: Some("otel.obs.svc".to_string()),
        ip: None,
    };
    let bad = ["http://otel.obs.svc".to_string()];
    let discovery = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Discovery,
        passthrough: &bad,
        target: &target,
        strict_allowed_passthrough: None,
    });
    assert_eq!(discovery.status, OtlpCheckStatus::NotApplicable);
    assert_eq!(
        discovery.invalid_passthrough_entries,
        vec!["http://otel.obs.svc".to_string()]
    );

    let passthrough = ["OTEL.obs.svc".to_string()];
    let blocked = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &passthrough,
        target: &target,
        strict_allowed_passthrough: Some(&[]),
    });
    assert_eq!(blocked.status, OtlpCheckStatus::BlockedByStrictIsolation);
    assert_eq!(blocked.matched_entry.as_deref(), Some("OTEL.obs.svc"));
    assert_eq!(blocked.required_entry.as_deref(), Some("OTEL.obs.svc"));

    let allowed = [" otel.obs.svc ".to_string()];
    let ok = check_otlp_passthrough(OtlpCheckInput {
        mode: Mode::Mock,
        passthrough: &passthrough,
        target: &target,
        strict_allowed_passthrough: Some(&allowed),
    });
    assert_eq!(ok.status, OtlpCheckStatus::Allowed);
}
