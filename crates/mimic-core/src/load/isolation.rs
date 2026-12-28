//! Isolated load profile validation and egress checks (spec §7.8, `LDT-22`, #967).

use std::collections::BTreeSet;

use crate::traffic::TcpPolicy;

/// Maximum entries allowed in `spec.isolation.allowedPassthrough`.
pub const MAX_ALLOWED_PASSTHROUGH: usize = 32;
/// Maximum UTF-8 byte length of one `spec.isolation.allowedPassthrough` entry.
pub const MAX_PASSTHROUGH_ENTRY_BYTES: usize = 256;

/// Enforcement level of `MimicLoadTest.spec.isolation.mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationMode {
    #[default]
    Default,
    Strict,
}

impl IsolationMode {
    pub fn parse(raw: &str) -> Option<IsolationMode> {
        match raw {
            "default" => Some(IsolationMode::Default),
            "strict" => Some(IsolationMode::Strict),
            _ => None,
        }
    }
}

/// Parsed `spec.isolation` block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IsolationSpec {
    pub mode: IsolationMode,
    pub allowed_passthrough: BTreeSet<String>,
    pub allow_mirrors: bool,
}

/// Live workload and namespace egress state checked against an [`IsolationSpec`].
#[derive(Debug, Clone, Copy)]
pub struct IsolationInput<'a> {
    pub mock: bool,
    pub tcp: TcpPolicy,
    pub passthrough: &'a [String],
    pub active_mirrors: &'a [String],
}

/// One reason a strict isolated load run cannot start or continue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsolationViolation {
    NotMock,
    TcpRelayAllowed,
    UnapprovedPassthrough(Vec<String>),
    ActiveMirrors(Vec<String>),
}

fn normalize_entry(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// Validates raw `spec.isolation` fields; returns `(field, message)` on the first error.
pub fn validate_isolation(
    raw_mode: Option<&str>,
    raw_allowed: &[String],
) -> Result<(), (&'static str, String)> {
    if let Some(mode) = raw_mode
        && IsolationMode::parse(mode).is_none()
    {
        return Err((
            "spec.isolation.mode",
            "spec.isolation.mode must be default or strict".to_string(),
        ));
    }
    if raw_allowed.len() > MAX_ALLOWED_PASSTHROUGH {
        return Err((
            "spec.isolation.allowedPassthrough",
            format!(
                "spec.isolation.allowedPassthrough must have at most {MAX_ALLOWED_PASSTHROUGH} entries"
            ),
        ));
    }
    for entry in raw_allowed {
        let trimmed = entry.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_PASSTHROUGH_ENTRY_BYTES {
            return Err((
                "spec.isolation.allowedPassthrough",
                format!(
                    "spec.isolation.allowedPassthrough entries must be 1 to {MAX_PASSTHROUGH_ENTRY_BYTES} bytes"
                ),
            ));
        }
    }
    Ok(())
}

/// Evaluates whether `input` satisfies `spec` deterministically (no I/O, no secrets).
pub fn check_isolation(
    spec: &IsolationSpec,
    input: &IsolationInput<'_>,
) -> Vec<IsolationViolation> {
    if spec.mode == IsolationMode::Default {
        return Vec::new();
    }
    let mut violations = Vec::new();
    if !input.mock {
        violations.push(IsolationViolation::NotMock);
    }
    if input.tcp != TcpPolicy::Refuse {
        violations.push(IsolationViolation::TcpRelayAllowed);
    }
    let allowed: BTreeSet<String> = spec
        .allowed_passthrough
        .iter()
        .map(|s| normalize_entry(s))
        .collect();
    let unapproved: BTreeSet<String> = input
        .passthrough
        .iter()
        .map(|s| normalize_entry(s))
        .filter(|entry| !entry.is_empty() && !allowed.contains(entry))
        .collect();
    if !unapproved.is_empty() {
        violations.push(IsolationViolation::UnapprovedPassthrough(
            unapproved.into_iter().collect(),
        ));
    }
    if !spec.allow_mirrors && !input.active_mirrors.is_empty() {
        let mirrors: BTreeSet<String> = input.active_mirrors.iter().cloned().collect();
        violations.push(IsolationViolation::ActiveMirrors(
            mirrors.into_iter().collect(),
        ));
    }
    violations
}

/// Formats isolation violations into a bounded, deterministic status message.
pub fn format_violations(violations: &[IsolationViolation]) -> String {
    let mut parts = Vec::with_capacity(violations.len());
    for violation in violations {
        match violation {
            IsolationViolation::NotMock => parts.push("deployment is not in mock mode".to_string()),
            IsolationViolation::TcpRelayAllowed => {
                parts.push("spec.mock.tcp must be refuse".to_string())
            }
            IsolationViolation::UnapprovedPassthrough(entries) => {
                let shown: Vec<&str> = entries.iter().take(4).map(String::as_str).collect();
                let more = entries.len().saturating_sub(shown.len());
                if more == 0 {
                    parts.push(format!("unapproved passthrough: {}", shown.join(", ")));
                } else {
                    parts.push(format!(
                        "unapproved passthrough: {} (+{more} more)",
                        shown.join(", ")
                    ));
                }
            }
            IsolationViolation::ActiveMirrors(mirrors) => {
                let shown: Vec<&str> = mirrors.iter().take(4).map(String::as_str).collect();
                let more = mirrors.len().saturating_sub(shown.len());
                if more == 0 {
                    parts.push(format!("active mirror routes: {}", shown.join(", ")));
                } else {
                    parts.push(format!(
                        "active mirror routes: {} (+{more} more)",
                        shown.join(", ")
                    ));
                }
            }
        }
    }
    format!("isolated load check failed: {}", parts.join("; "))
}
