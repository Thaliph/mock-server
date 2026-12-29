//! Pure OTLP collector passthrough preflight checks (spec §12.11, `MCK-23`, #984).
//!
//! Mirrors the sidecar's `MIMIC_MOCK_PASSTHROUGH` matching rules (`Exclusions::matches`) with no
//! I/O and deterministic `BTreeSet` output so operators can verify collector exceptions before
//! switching to `mock` or starting a strict `MimicLoadTest`.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use serde::Serialize;

use crate::Mode;
use crate::proxy::tls::{Exclusions, MAX_EXCLUDES};

const DUMMY_IP: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

/// OTLP export protocol checked against `spec.mock.passthrough`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum OtlpProtocol {
    Http,
    Https,
    Grpc,
    GrpcTls,
}

impl OtlpProtocol {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "http" => Some(Self::Http),
            "https" => Some(Self::Https),
            "grpc" => Some(Self::Grpc),
            "grpc-tls" => Some(Self::GrpcTls),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Grpc => "grpc",
            Self::GrpcTls => "grpc-tls",
        }
    }
}

/// Outcome of an OTLP collector passthrough preflight check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OtlpCheckStatus {
    Allowed,
    NotApplicable,
    Intercepted,
    InvalidTarget,
    BlockedByStrictIsolation,
}

/// Destination OTLP collector descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtlpTarget {
    pub protocol: OtlpProtocol,
    pub host: Option<String>,
    pub ip: Option<IpAddr>,
}

/// Input to [`check_otlp_passthrough`].
#[derive(Debug, Clone, Copy)]
pub struct OtlpCheckInput<'a> {
    pub mode: Mode,
    pub passthrough: &'a [String],
    pub target: &'a OtlpTarget,
    pub strict_allowed_passthrough: Option<&'a [String]>,
}

/// Deterministic JSON-serializable report of an OTLP passthrough preflight check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OtlpCheckReport {
    pub status: OtlpCheckStatus,
    pub mode: &'static str,
    pub protocol: OtlpProtocol,
    pub target_host: Option<String>,
    pub target_ip: Option<String>,
    pub matched_entry: Option<String>,
    pub required_entry: Option<String>,
    pub invalid_passthrough_entries: Vec<String>,
    pub reason: String,
    pub hints: Vec<String>,
}

fn normalize_entry(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn parse_passthrough(entries: &[String]) -> (Vec<(String, Exclusions)>, Vec<String>) {
    let mut valid = Vec::new();
    let mut invalid = BTreeSet::new();
    for raw in entries.iter().take(MAX_EXCLUDES) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match Exclusions::parse(trimmed) {
            Ok(parsed) => valid.push((trimmed.to_string(), parsed)),
            Err(_) => {
                invalid.insert(trimmed.to_string());
            }
        }
    }
    (valid, invalid.into_iter().collect())
}

fn first_match(
    entries: &[(String, Exclusions)],
    sni_or_host: Option<&str>,
    ip: IpAddr,
) -> Option<String> {
    entries
        .iter()
        .find(|(_, exc)| exc.matches(sni_or_host, ip))
        .map(|(raw, _)| raw.clone())
}

/// Evaluates whether an outbound OTLP collector call bypasses mocking under `spec.mock.passthrough`
/// and optional strict load isolation (`spec.isolation.allowedPassthrough`).
pub fn check_otlp_passthrough(input: OtlpCheckInput<'_>) -> OtlpCheckReport {
    let (valid_entries, invalid_passthrough_entries) = parse_passthrough(input.passthrough);
    let target_host = input
        .target
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(ToOwned::to_owned);
    let target_ip = input.target.ip.map(|ip| ip.to_string());

    let mut hints = Vec::new();
    if !invalid_passthrough_entries.is_empty() {
        hints.push(
            "spec.mock.passthrough entries must be bare hostnames, *.suffix wildcards, or IP addresses without schemes or ports"
                .to_string(),
        );
    }

    if input.mode != Mode::Mock {
        return OtlpCheckReport {
            status: OtlpCheckStatus::NotApplicable,
            mode: input.mode.as_str(),
            protocol: input.target.protocol,
            target_host,
            target_ip,
            matched_entry: None,
            required_entry: None,
            invalid_passthrough_entries,
            reason: format!(
                "effective mode is {}; outbound OTLP traffic is not mocked",
                input.mode.as_str()
            ),
            hints,
        };
    }

    let matched = match input.target.protocol {
        OtlpProtocol::Grpc => {
            let Some(ip) = input.target.ip else {
                hints.push(
                    "pass the collector ClusterIP (without port) for cleartext gRPC (port 4317)"
                        .to_string(),
                );
                return OtlpCheckReport {
                    status: OtlpCheckStatus::InvalidTarget,
                    mode: input.mode.as_str(),
                    protocol: input.target.protocol,
                    target_host,
                    target_ip,
                    matched_entry: None,
                    required_entry: None,
                    invalid_passthrough_entries,
                    reason: "cleartext gRPC (h2c) requires a collector IP address".to_string(),
                    hints,
                };
            };
            let hit = first_match(&valid_entries, None, ip);
            if hit.is_none() {
                if target_host
                    .as_deref()
                    .is_some_and(|h| first_match(&valid_entries, Some(h), DUMMY_IP).is_some())
                {
                    hints.push(
                        "cleartext gRPC (port 4317) has no SNI or HTTP Host pre-check; add the collector ClusterIP instead of only a hostname"
                            .to_string(),
                    );
                } else {
                    hints.push(format!(
                        "add the collector ClusterIP {ip} to spec.mock.passthrough for cleartext gRPC (port 4317)"
                    ));
                }
            }
            (hit, Some(ip.to_string()))
        }
        OtlpProtocol::Http => {
            if target_host.is_none() && input.target.ip.is_none() {
                hints.push("provide host and/or ip for OTLP over HTTP (port 4318)".to_string());
                return OtlpCheckReport {
                    status: OtlpCheckStatus::InvalidTarget,
                    mode: input.mode.as_str(),
                    protocol: input.target.protocol,
                    target_host,
                    target_ip,
                    matched_entry: None,
                    required_entry: None,
                    invalid_passthrough_entries,
                    reason: "OTLP HTTP target requires host or ip".to_string(),
                    hints,
                };
            }
            let by_ip = input
                .target
                .ip
                .and_then(|ip| first_match(&valid_entries, None, ip));
            let by_host = if by_ip.is_some() {
                None
            } else {
                target_host
                    .as_deref()
                    .and_then(|h| match h.parse::<IpAddr>() {
                        Ok(ip) => first_match(&valid_entries, None, ip),
                        Err(_) => first_match(&valid_entries, Some(h), DUMMY_IP),
                    })
            };
            let required = target_host.clone().or_else(|| target_ip.clone());
            let hit = by_ip.or(by_host);
            if hit.is_none()
                && let Some(ref req) = required
            {
                hints.push(format!(
                    "add {req} to spec.mock.passthrough for OTLP over HTTP (port 4318)"
                ));
            }
            (hit, required)
        }
        OtlpProtocol::Https | OtlpProtocol::GrpcTls => {
            if target_host.is_none() && input.target.ip.is_none() {
                hints.push("provide host (SNI) or ip for TLS OTLP export".to_string());
                return OtlpCheckReport {
                    status: OtlpCheckStatus::InvalidTarget,
                    mode: input.mode.as_str(),
                    protocol: input.target.protocol,
                    target_host,
                    target_ip,
                    matched_entry: None,
                    required_entry: None,
                    invalid_passthrough_entries,
                    reason: "TLS OTLP target requires host (SNI) or ip".to_string(),
                    hints,
                };
            }
            if let Some(ref host) = target_host {
                let hit = first_match(&valid_entries, Some(host), DUMMY_IP);
                if hit.is_none() {
                    if input
                        .target
                        .ip
                        .is_some_and(|ip| first_match(&valid_entries, None, ip).is_some())
                    {
                        hints.push(format!(
                            "TLS connections with SNI match hostname or *.suffix entries, not IP addresses; add {host} to spec.mock.passthrough"
                        ));
                    } else {
                        hints.push(format!(
                            "add {host} to spec.mock.passthrough for TLS OTLP export"
                        ));
                    }
                }
                (hit, Some(host.clone()))
            } else {
                let ip = input.target.ip.expect("checked above");
                let hit = first_match(&valid_entries, None, ip);
                if hit.is_none() {
                    hints.push(format!(
                        "add {ip} to spec.mock.passthrough (or provide the TLS SNI hostname)"
                    ));
                }
                (hit, Some(ip.to_string()))
            }
        }
    };

    let (matched_entry, required_entry) = matched;
    match matched_entry {
        None => OtlpCheckReport {
            status: OtlpCheckStatus::Intercepted,
            mode: input.mode.as_str(),
            protocol: input.target.protocol,
            target_host,
            target_ip,
            matched_entry: None,
            required_entry,
            invalid_passthrough_entries,
            reason: "no valid spec.mock.passthrough entry matches this OTLP collector target"
                .to_string(),
            hints,
        },
        Some(entry) => {
            if let Some(strict_allowed) = input.strict_allowed_passthrough {
                let allowed_set: BTreeSet<String> = strict_allowed
                    .iter()
                    .map(|s| normalize_entry(s))
                    .filter(|s| !s.is_empty())
                    .collect();
                if !allowed_set.contains(&normalize_entry(&entry)) {
                    hints.push(format!(
                        "add {entry} to spec.isolation.allowedPassthrough for strict load runs"
                    ));
                    return OtlpCheckReport {
                        status: OtlpCheckStatus::BlockedByStrictIsolation,
                        mode: input.mode.as_str(),
                        protocol: input.target.protocol,
                        target_host,
                        target_ip,
                        matched_entry: Some(entry.clone()),
                        required_entry: Some(entry),
                        invalid_passthrough_entries,
                        reason: "passthrough entry matches in mock mode but is not approved in strict load isolation"
                            .to_string(),
                        hints,
                    };
                }
            }
            OtlpCheckReport {
                status: OtlpCheckStatus::Allowed,
                mode: input.mode.as_str(),
                protocol: input.target.protocol,
                target_host,
                target_ip,
                matched_entry: Some(entry),
                required_entry: None,
                invalid_passthrough_entries,
                reason: "matching spec.mock.passthrough entry allows OTLP export in mock mode"
                    .to_string(),
                hints,
            }
        }
    }
}
