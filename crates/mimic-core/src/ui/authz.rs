//! Pure authorization, GitOps ownership, delegation validation, and audit redaction helpers for
//! the controller explorer UI and gated mutation API (spec §7.5, #1003). No I/O, no wall clock.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::asset;
use crate::discovery::redact::{self, Redactor};

/// Upper bound on `duration_seconds` accepted by any configuration (24 hours).
pub const MAX_ALLOWED_DURATION_SECS: u64 = 86_400;
/// Default `MIMIC_MUTATION_MAX_DURATION` (1 hour).
pub const DEFAULT_MAX_DURATION_SECS: u64 = 3_600;
/// Maximum length of a sanitized `change_id`.
pub const MAX_CHANGE_ID_LEN: usize = 64;
/// Maximum length of a redacted audit `reason`.
pub const MAX_REASON_LEN: usize = 256;

/// Role assigned to an explorer API identity (spec §7.5, #1003).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    ReadOnly,
    Grafana,
    Operator,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::ReadOnly => "read_only",
            Role::Grafana => "grafana",
            Role::Operator => "operator",
        }
    }

    pub fn can_write(self) -> bool {
        matches!(self, Role::Operator)
    }
}

/// Namespaces an identity may access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamespaceScope {
    All,
    Allowed(BTreeSet<String>),
}

impl NamespaceScope {
    pub fn allows(&self, namespace: &str) -> bool {
        match self {
            NamespaceScope::All => true,
            NamespaceScope::Allowed(set) => set.contains(namespace),
        }
    }

    pub fn is_all(&self) -> bool {
        matches!(self, NamespaceScope::All)
    }
}

/// Authenticated identity with only the SHA-256 digest of its token retained in memory.
#[derive(Clone, PartialEq, Eq)]
pub struct Principal {
    pub subject: String,
    pub role: Role,
    pub namespaces: NamespaceScope,
    token_digest: [u8; 32],
}

impl fmt::Debug for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Principal")
            .field("subject", &self.subject)
            .field("role", &self.role)
            .field("namespaces", &self.namespaces)
            .field("token_digest", &"<redacted>")
            .finish()
    }
}

impl Principal {
    pub fn can_read(&self, namespace: &str) -> bool {
        self.namespaces.allows(namespace)
    }

    pub fn can_mutate(&self, namespace: &str) -> bool {
        self.role.can_write() && self.namespaces.allows(namespace)
    }
}

/// Policy validation error returned when parsing `MIMIC_UI_AUTHZ_POLICY`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError(pub String);

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Parsed authorization policy holding SHA-256 digests only.
#[derive(Clone, Default)]
pub struct AuthzPolicy {
    principals: Vec<Principal>,
}

impl fmt::Debug for AuthzPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthzPolicy")
            .field("principals", &self.principals)
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyEntry {
    subject: String,
    role: Role,
    token: String,
    namespaces: Vec<String>,
}

fn sha256_bytes(input: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let out = hasher.finalize();
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&out);
    digest
}

impl AuthzPolicy {
    pub fn from_json(raw: &str) -> Result<Self, PolicyError> {
        let entries: Vec<PolicyEntry> = serde_json::from_str(raw)
            .map_err(|e| PolicyError(format!("invalid MIMIC_UI_AUTHZ_POLICY JSON: {e}")))?;
        if entries.is_empty() {
            return Err(PolicyError(
                "MIMIC_UI_AUTHZ_POLICY must contain at least one identity".to_string(),
            ));
        }
        let mut principals = Vec::with_capacity(entries.len());
        let mut seen_digests: BTreeSet<[u8; 32]> = BTreeSet::new();
        for entry in entries {
            let subject = entry.subject.trim();
            if subject.is_empty() || subject.len() > 128 {
                return Err(PolicyError(
                    "identity subject must be 1 to 128 characters".to_string(),
                ));
            }
            if entry.token.is_empty() {
                return Err(PolicyError(format!(
                    "identity '{subject}' has an empty token"
                )));
            }
            let token_digest = sha256_bytes(&entry.token);
            if !seen_digests.insert(token_digest) {
                return Err(PolicyError(
                    "duplicate tokens are not allowed in MIMIC_UI_AUTHZ_POLICY".to_string(),
                ));
            }
            if entry.namespaces.is_empty() {
                return Err(PolicyError(format!(
                    "identity '{subject}' must list at least one namespace or '*'"
                )));
            }
            let namespaces = if entry.namespaces.iter().any(|ns| ns == "*") {
                if entry.namespaces.len() != 1 {
                    return Err(PolicyError(format!(
                        "identity '{subject}' cannot combine '*' with specific namespaces"
                    )));
                }
                NamespaceScope::All
            } else {
                let mut allowed = BTreeSet::new();
                for ns in entry.namespaces {
                    if !asset::label(&ns) {
                        return Err(PolicyError(format!(
                            "identity '{subject}' has invalid namespace '{ns}'"
                        )));
                    }
                    allowed.insert(ns);
                }
                NamespaceScope::Allowed(allowed)
            };
            principals.push(Principal {
                subject: subject.to_string(),
                role: entry.role,
                namespaces,
                token_digest,
            });
        }
        Ok(AuthzPolicy { principals })
    }

    pub fn authenticate(&self, bearer_token: &str) -> Option<&Principal> {
        if bearer_token.is_empty() {
            return None;
        }
        let candidate = sha256_bytes(bearer_token);
        let mut matched: Option<&Principal> = None;
        for principal in &self.principals {
            if ct_eq_32(&principal.token_digest, &candidate) && matched.is_none() {
                matched = Some(principal);
            }
        }
        matched
    }

    pub fn len(&self) -> usize {
        self.principals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.principals.is_empty()
    }
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Detected GitOps owner for a `MimicWorkload` (spec §7.5, #1003).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitOpsOwner {
    pub kind: String,
    pub reference: String,
}

impl GitOpsOwner {
    pub fn label(&self) -> String {
        format!("{}:{}", self.kind, self.reference)
    }
}

/// Inspects metadata labels and annotations for Argo CD, Flux, Helm, or `mimic.platform.io/managed-by`.
pub fn detect_gitops_owner(
    labels: &BTreeMap<String, String>,
    annotations: &BTreeMap<String, String>,
) -> Option<GitOpsOwner> {
    if let Some(v) = annotations
        .get("argocd.argoproj.io/tracking-id")
        .or_else(|| labels.get("argocd.argoproj.io/instance"))
        .or_else(|| annotations.get("argocd.argoproj.io/instance"))
        .filter(|v| !v.trim().is_empty())
    {
        return Some(GitOpsOwner {
            kind: "argocd".to_string(),
            reference: v.trim().to_string(),
        });
    }
    if let Some(v) = labels
        .get("kustomize.toolkit.fluxcd.io/name")
        .or_else(|| labels.get("helm.toolkit.fluxcd.io/name"))
        .filter(|v| !v.trim().is_empty())
    {
        return Some(GitOpsOwner {
            kind: "flux".to_string(),
            reference: v.trim().to_string(),
        });
    }
    if let Some(v) = annotations
        .get("meta.helm.sh/release-name")
        .filter(|v| !v.trim().is_empty())
    {
        return Some(GitOpsOwner {
            kind: "helm".to_string(),
            reference: v.trim().to_string(),
        });
    }
    if labels
        .get("app.kubernetes.io/managed-by")
        .is_some_and(|v| v.eq_ignore_ascii_case("helm"))
    {
        return Some(GitOpsOwner {
            kind: "helm".to_string(),
            reference: "helm".to_string(),
        });
    }
    if let Some(v) = labels
        .get("mimic.platform.io/managed-by")
        .or_else(|| annotations.get("mimic.platform.io/managed-by"))
        .filter(|v| !v.trim().is_empty())
    {
        return Some(GitOpsOwner {
            kind: "custom".to_string(),
            reference: v.trim().to_string(),
        });
    }
    None
}

/// Bounded temporary action proposed through the gated delegation endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationAction {
    ModeOverride,
    CaptureWindow,
}

impl DelegationAction {
    pub fn as_str(self) -> &'static str {
        match self {
            DelegationAction::ModeOverride => "mode_override",
            DelegationAction::CaptureWindow => "capture_window",
        }
    }
}

/// Request payload for `POST /v1/mutations/v1/workloads/<ns>/<dep>/delegations`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationRequest {
    pub action: DelegationAction,
    #[serde(default)]
    pub mode: Option<String>,
    pub duration_seconds: u64,
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
    pub expected_generation: i64,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub change_id: Option<String>,
}

/// Cached metadata of the target `MimicWorkload` evaluated for revision and GitOps ownership checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadSnapshot {
    pub namespace: String,
    pub deployment: String,
    pub name: String,
    pub generation: i64,
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
}

/// Result of evaluating a delegation request against authorization, bounds, revision, and GitOps ownership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationDecision {
    Proposed {
        expires_at_ms: u64,
    },
    GitOpsManaged {
        owner: GitOpsOwner,
        expires_at_ms: u64,
    },
    Denied {
        status: u16,
        outcome: &'static str,
    },
}

/// Evaluates a delegation request purely (no I/O, no wall clock).
pub fn evaluate_delegation(
    principal: &Principal,
    target_namespace: &str,
    request: &DelegationRequest,
    workload: Option<&WorkloadSnapshot>,
    now_ms: u64,
    max_duration_secs: u64,
) -> MutationDecision {
    if !principal.role.can_write() {
        return MutationDecision::Denied {
            status: 403,
            outcome: "read_only_identity",
        };
    }
    if !principal.can_mutate(target_namespace) {
        return MutationDecision::Denied {
            status: 403,
            outcome: "forbidden_namespace",
        };
    }
    let Some(wl) = workload else {
        return MutationDecision::Denied {
            status: 404,
            outcome: "not_found",
        };
    };
    if !principal.can_mutate(&wl.namespace) {
        return MutationDecision::Denied {
            status: 403,
            outcome: "forbidden_namespace",
        };
    }
    let cap = max_duration_secs.clamp(1, MAX_ALLOWED_DURATION_SECS);
    if request.duration_seconds == 0 || request.duration_seconds > cap {
        return MutationDecision::Denied {
            status: 400,
            outcome: "invalid_duration",
        };
    }
    if request.action == DelegationAction::ModeOverride
        && !matches!(request.mode.as_deref(), Some("none" | "discovery" | "mock"))
    {
        return MutationDecision::Denied {
            status: 400,
            outcome: "invalid",
        };
    }
    let computed_expiry = now_ms.saturating_add(request.duration_seconds.saturating_mul(1_000));
    let expires_at_ms = match request.expires_at_ms {
        Some(explicit) if explicit <= now_ms => {
            return MutationDecision::Denied {
                status: 410,
                outcome: "delegation_expired",
            };
        }
        Some(explicit) => explicit.min(computed_expiry),
        None => computed_expiry,
    };
    if wl.generation != request.expected_generation {
        return MutationDecision::Denied {
            status: 409,
            outcome: "stale_revision",
        };
    }
    if let Some(owner) = detect_gitops_owner(&wl.labels, &wl.annotations) {
        return MutationDecision::GitOpsManaged {
            owner,
            expires_at_ms,
        };
    }
    MutationDecision::Proposed { expires_at_ms }
}

/// Redacted structured audit record emitted for denials and mutation attempts (spec §7.5, #1003).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditRecord {
    pub change_id: String,
    pub subject: String,
    pub role: String,
    pub namespace: String,
    pub deployment: String,
    pub action: String,
    pub outcome: String,
    pub reason: String,
}

fn valid_change_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CHANGE_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Validates a caller-supplied `change_id` or derives a deterministic safe ID.
pub fn sanitize_change_id(
    candidate: Option<&str>,
    namespace: &str,
    deployment: &str,
    action: &str,
    now_ms: u64,
) -> String {
    if let Some(id) = candidate.map(str::trim).filter(|id| valid_change_id(id)) {
        return id.to_string();
    }
    let digest = sha256_bytes(&format!("{now_ms}:{namespace}:{deployment}:{action}"));
    let mut hex = String::with_capacity(16);
    for b in &digest[..6] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("chg-{hex}")
}

/// Redacts bearer tokens, sensitive `key=value` / `key:value` pairs, and control characters from an audit reason.
pub fn redact_reason(raw: Option<&str>) -> String {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let redactor = Redactor::new(std::iter::empty::<&str>());
    let mut out = Vec::new();
    let mut redact_next = false;
    for token in text.split_whitespace() {
        let cleaned: String = token.chars().filter(|c| !c.is_control()).collect();
        if cleaned.is_empty() {
            continue;
        }
        if redact_next {
            out.push("<redacted>".to_string());
            redact_next = false;
            continue;
        }
        if cleaned.eq_ignore_ascii_case("bearer") || cleaned.eq_ignore_ascii_case("basic") {
            out.push(cleaned);
            redact_next = true;
            continue;
        }
        if let Some((k, v)) = cleaned.split_once('=').or_else(|| cleaned.split_once(':')) {
            let sep = if cleaned.contains('=') { '=' } else { ':' };
            let key_ok = redactor.name_matches(k) || redactor.header_name_matches(k);
            if key_ok || redact::value_placeholder(v).is_some() {
                out.push(format!("{k}{sep}<redacted>"));
                continue;
            }
        }
        if redact::value_placeholder(&cleaned).is_some() {
            out.push("<redacted>".to_string());
        } else {
            out.push(cleaned);
        }
    }
    let joined = out.join(" ");
    if joined.len() <= MAX_REASON_LEN {
        joined
    } else {
        let mut end = MAX_REASON_LEN;
        while !joined.is_char_boundary(end) {
            end -= 1;
        }
        joined[..end].to_string()
    }
}

/// Builds a sanitized, redacted audit record with a deterministic fallback `change_id`.
#[allow(clippy::too_many_arguments)]
pub fn build_audit_record(
    principal: Option<&Principal>,
    namespace: &str,
    deployment: &str,
    action: &str,
    outcome: &str,
    change_id: Option<&str>,
    reason: Option<&str>,
    now_ms: u64,
) -> AuditRecord {
    let (subject, role) = match principal {
        Some(p) => (p.subject.clone(), p.role.as_str().to_string()),
        None => ("anonymous".to_string(), "anonymous".to_string()),
    };
    AuditRecord {
        change_id: sanitize_change_id(change_id, namespace, deployment, action, now_ms),
        subject,
        role,
        namespace: namespace.to_string(),
        deployment: deployment.to_string(),
        action: action.to_string(),
        outcome: outcome.to_string(),
        reason: redact_reason(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn operator() -> Principal {
        let policy = AuthzPolicy::from_json(
            r#"[{"subject":"sre","role":"operator","token":"tok-op-secret-99","namespaces":["shop"]}]"#,
        )
        .expect("valid policy");
        policy
            .authenticate("tok-op-secret-99")
            .expect("authenticated")
            .clone()
    }

    fn workload(generation: i64) -> WorkloadSnapshot {
        WorkloadSnapshot {
            namespace: "shop".to_string(),
            deployment: "front".to_string(),
            name: "front".to_string(),
            generation,
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
        }
    }

    fn base_req() -> DelegationRequest {
        DelegationRequest {
            action: DelegationAction::CaptureWindow,
            mode: None,
            duration_seconds: 300,
            expires_at_ms: None,
            expected_generation: 4,
            reason: Some("investigate latency".to_string()),
            change_id: Some("chg-2026-001".to_string()),
        }
    }

    #[test]
    fn uaz_01_policy_parses_hashes_authenticates_and_redacts_debug() {
        let raw = r#"[
            {"subject":"viewer","role":"read_only","token":"tok-ro-123","namespaces":["shop","pay"]},
            {"subject":"graf","role":"grafana","token":"tok-graf-456","namespaces":["shop"]},
            {"subject":"admin","role":"operator","token":"tok-admin-789","namespaces":["*"]}
        ]"#;
        let policy = AuthzPolicy::from_json(raw).expect("valid policy");
        assert_eq!(policy.len(), 3);
        let debug = format!("{policy:?}");
        assert!(!debug.contains("tok-ro-123"));
        assert!(!debug.contains("tok-graf-456"));
        assert!(!debug.contains("tok-admin-789"));

        let viewer = policy.authenticate("tok-ro-123").expect("viewer auth");
        assert_eq!(viewer.role, Role::ReadOnly);
        assert!(viewer.can_read("shop"));
        assert!(viewer.can_read("pay"));
        assert!(!viewer.can_read("orders"));
        assert!(!viewer.can_mutate("shop"));

        let graf = policy.authenticate("tok-graf-456").expect("grafana auth");
        assert_eq!(graf.role, Role::Grafana);
        assert!(!graf.can_mutate("shop"));

        let admin = policy.authenticate("tok-admin-789").expect("admin auth");
        assert!(admin.can_read("anything"));
        assert!(admin.can_mutate("anything"));

        assert!(policy.authenticate("wrong-token").is_none());
        assert!(policy.authenticate("").is_none());
    }

    #[test]
    fn uaz_01_policy_rejects_invalid_entries() {
        let cases = [
            "[]",
            "not json",
            r#"[{"subject":"a","role":"read_only","token":"","namespaces":["shop"]}]"#,
            r#"[{"subject":"a","role":"read_only","token":"dup","namespaces":["shop"]},{"subject":"b","role":"operator","token":"dup","namespaces":["shop"]}]"#,
            r#"[{"subject":"a","role":"superuser","token":"t","namespaces":["shop"]}]"#,
            r#"[{"subject":"a","role":"read_only","token":"t","namespaces":[]}]"#,
            r#"[{"subject":"a","role":"read_only","token":"t","namespaces":["Bad_NS"]}]"#,
            r#"[{"subject":"","role":"read_only","token":"t","namespaces":["shop"]}]"#,
            r#"[{"subject":"a","role":"read_only","token":"t","namespaces":["*","shop"]}]"#,
        ];
        for (i, raw) in cases.iter().enumerate() {
            assert!(
                AuthzPolicy::from_json(raw).is_err(),
                "expected invalid policy error for case {i}"
            );
        }
    }

    #[test]
    fn uaz_02_detect_gitops_owner_recognizes_controllers() {
        let mut labels = BTreeMap::new();
        let mut annotations = BTreeMap::new();
        assert_eq!(detect_gitops_owner(&labels, &annotations), None);

        annotations.insert(
            "argocd.argoproj.io/tracking-id".to_string(),
            "app:mimic/front".to_string(),
        );
        let owner = detect_gitops_owner(&labels, &annotations).expect("argocd");
        assert_eq!(owner.kind, "argocd");
        annotations.clear();

        labels.insert(
            "kustomize.toolkit.fluxcd.io/name".to_string(),
            "apps".to_string(),
        );
        let owner = detect_gitops_owner(&labels, &annotations).expect("flux");
        assert_eq!(owner.kind, "flux");
        labels.clear();

        annotations.insert("meta.helm.sh/release-name".to_string(), "shop".to_string());
        let owner = detect_gitops_owner(&labels, &annotations).expect("helm");
        assert_eq!(owner.kind, "helm");
        annotations.clear();

        labels.insert(
            "app.kubernetes.io/managed-by".to_string(),
            "Helm".to_string(),
        );
        let owner = detect_gitops_owner(&labels, &annotations).expect("helm label");
        assert_eq!(owner.kind, "helm");
        labels.clear();

        labels.insert(
            "mimic.platform.io/managed-by".to_string(),
            "gitops-bot".to_string(),
        );
        let owner = detect_gitops_owner(&labels, &annotations).expect("custom managed-by");
        assert_eq!(owner.kind, "custom");
        assert_eq!(owner.reference, "gitops-bot");
    }

    #[test]
    fn uaz_03_evaluate_delegation_enforces_role_ns_bounds_revision_and_gitops() {
        let op = operator();
        let ro = AuthzPolicy::from_json(
            r#"[{"subject":"ro","role":"read_only","token":"tok-ro","namespaces":["shop"]}]"#,
        )
        .expect("policy")
        .authenticate("tok-ro")
        .expect("ro")
        .clone();
        let wl = workload(4);
        let now_ms = 1_000_000;

        assert_eq!(
            evaluate_delegation(&ro, "shop", &base_req(), Some(&wl), now_ms, 3600),
            MutationDecision::Denied {
                status: 403,
                outcome: "read_only_identity",
            }
        );

        let mut other_ns = wl.clone();
        other_ns.namespace = "billing".to_string();
        assert_eq!(
            evaluate_delegation(&op, "billing", &base_req(), Some(&other_ns), now_ms, 3600),
            MutationDecision::Denied {
                status: 403,
                outcome: "forbidden_namespace",
            }
        );
        // Must deny forbidden namespace before revealing whether the workload exists.
        assert_eq!(
            evaluate_delegation(&op, "billing", &base_req(), None, now_ms, 3600),
            MutationDecision::Denied {
                status: 403,
                outcome: "forbidden_namespace",
            }
        );

        let mut bad_dur = base_req();
        bad_dur.duration_seconds = 3601;
        assert_eq!(
            evaluate_delegation(&op, "shop", &bad_dur, Some(&wl), now_ms, 3600),
            MutationDecision::Denied {
                status: 400,
                outcome: "invalid_duration",
            }
        );

        let mut expired = base_req();
        expired.expires_at_ms = Some(now_ms - 1);
        assert_eq!(
            evaluate_delegation(&op, "shop", &expired, Some(&wl), now_ms, 3600),
            MutationDecision::Denied {
                status: 410,
                outcome: "delegation_expired",
            }
        );

        let mut stale = base_req();
        stale.expected_generation = 3;
        assert_eq!(
            evaluate_delegation(&op, "shop", &stale, Some(&wl), now_ms, 3600),
            MutationDecision::Denied {
                status: 409,
                outcome: "stale_revision",
            }
        );

        assert_eq!(
            evaluate_delegation(&op, "shop", &base_req(), None, now_ms, 3600),
            MutationDecision::Denied {
                status: 404,
                outcome: "not_found",
            }
        );

        let mut managed = wl.clone();
        managed.annotations.insert(
            "argocd.argoproj.io/instance".to_string(),
            "shop-prod".to_string(),
        );
        match evaluate_delegation(&op, "shop", &base_req(), Some(&managed), now_ms, 3600) {
            MutationDecision::GitOpsManaged {
                owner,
                expires_at_ms,
            } => {
                assert_eq!(owner.kind, "argocd");
                assert_eq!(expires_at_ms, now_ms + 300_000);
            }
            other => panic!("expected GitOpsManaged, got {other:?}"),
        }

        assert_eq!(
            evaluate_delegation(&op, "shop", &base_req(), Some(&wl), now_ms, 3600),
            MutationDecision::Proposed {
                expires_at_ms: now_ms + 300_000,
            }
        );
    }

    #[test]
    fn uaz_03_audit_record_preserves_change_id_and_redacts_secrets() {
        let op = operator();
        let sample_reason = format!(
            "failed with Authorization Bearer {} {}=canary-key-000",
            "canary-bearer-000",
            concat!("api_", "key")
        );
        let rec = build_audit_record(
            Some(&op),
            "shop",
            "front",
            "capture_window",
            "gitops_managed",
            Some("chg-42_ok"),
            Some(&sample_reason),
            1_700_000_000_000,
        );
        assert_eq!(rec.change_id, "chg-42_ok");
        assert_eq!(rec.role, "operator");
        assert!(!rec.reason.contains("canary-bearer-000"));
        assert!(!rec.reason.contains("canary-key-000"));

        let fallback = build_audit_record(
            None,
            "shop",
            "front",
            "capture_window",
            "unauthorized",
            Some("bad id with spaces\nand newlines!"),
            None,
            1_700_000_000_000,
        );
        assert!(fallback.change_id.starts_with("chg-"));
        assert_eq!(fallback.role, "anonymous");
        assert_eq!(fallback.subject, "anonymous");
    }
}
