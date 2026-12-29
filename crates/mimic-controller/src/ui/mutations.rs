//! Per-namespace explorer authorization and gated versioned mutation proposal route (spec §7.5,
//! #1003). The controller never writes `MimicWorkload` specs and gains no write RBAC on them.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use mimic_core::ui::authz::{
    AuditRecord, AuthzPolicy, DEFAULT_MAX_DURATION_SECS, DelegationAction, DelegationRequest,
    MAX_ALLOWED_DURATION_SECS, MutationDecision, Principal, WorkloadSnapshot, build_audit_record,
    evaluate_delegation,
};
use mimic_runtime::config::{ConfigError, Env};
use serde_json::{Value, json};

use super::{Json, Ui, csrf_refusal, labels, rfc3339};
use crate::store::keys;

/// Maximum body size of `POST /v1/mutations/v1/workloads/{ns}/{dep}/delegations`.
const MAX_DELEGATION_BODY: usize = 8 * 1024;
/// Route pattern for delegation proposals.
pub(super) const DELEGATION_ROUTE: &str =
    "/v1/mutations/v1/workloads/{namespace}/{deployment}/delegations";
const MUTATION_PREFIX: &str = "/v1/mutations/v1/";
const CHANGE_ID_HEADER: &str = "x-mimic-change-id";

/// Authorization and mutation API settings parsed from `MIMIC_UI_AUTHZ_POLICY`,
/// `MIMIC_MUTATION_API`, and `MIMIC_MUTATION_MAX_DURATION` (spec §10.2, #1003).
#[derive(Clone, Debug)]
pub struct AuthzConfig {
    pub policy: Option<Arc<AuthzPolicy>>,
    pub mutation_enabled: bool,
    pub max_duration_secs: u64,
}

impl Default for AuthzConfig {
    fn default() -> Self {
        AuthzConfig {
            policy: None,
            mutation_enabled: false,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
        }
    }
}

impl AuthzConfig {
    pub fn from_env(env: &Env) -> Result<AuthzConfig, ConfigError> {
        let policy = match env.optional("MIMIC_UI_AUTHZ_POLICY") {
            None => None,
            Some(raw) => {
                // Never include `raw` in the error message: it holds bearer tokens.
                let parsed = AuthzPolicy::from_json(raw).map_err(|e| ConfigError::Rejected {
                    var: "MIMIC_UI_AUTHZ_POLICY".to_string(),
                    reason: e.to_string(),
                })?;
                Some(Arc::new(parsed))
            }
        };
        let mutation_enabled = env.parse_or("MIMIC_MUTATION_API", false)?;
        let max_duration_secs: u64 =
            env.parse_or("MIMIC_MUTATION_MAX_DURATION", DEFAULT_MAX_DURATION_SECS)?;
        if max_duration_secs == 0 || max_duration_secs > MAX_ALLOWED_DURATION_SECS {
            return Err(ConfigError::Rejected {
                var: "MIMIC_MUTATION_MAX_DURATION".to_string(),
                reason: format!("expected 1 to {MAX_ALLOWED_DURATION_SECS}"),
            });
        }
        if mutation_enabled && policy.is_none() {
            return Err(ConfigError::Rejected {
                var: "MIMIC_MUTATION_API".to_string(),
                reason: "requires MIMIC_UI_AUTHZ_POLICY".to_string(),
            });
        }
        Ok(AuthzConfig {
            policy,
            mutation_enabled,
            max_duration_secs,
        })
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty() && !token.contains(' ')).then_some(token)
}

fn json_error(status: StatusCode, error: &str, change_id: Option<&str>) -> Response {
    let mut response = (status, Json(json!({ "error": error }))).into_response();
    if let Some(id) = change_id
        && let Ok(val) = HeaderValue::from_str(id)
    {
        response.headers_mut().insert(CHANGE_ID_HEADER, val);
    }
    response
}

fn emit_audit(ui: &Ui, record: &AuditRecord) -> HeaderValue {
    if record.outcome == "proposed" {
        tracing::info!(
            change_id = record.change_id,
            subject = record.subject,
            role = record.role,
            namespace = record.namespace,
            deployment = record.deployment,
            action = record.action,
            outcome = record.outcome,
            reason = record.reason,
            "mutation api audit"
        );
    } else {
        tracing::warn!(
            change_id = record.change_id,
            subject = record.subject,
            role = record.role,
            namespace = record.namespace,
            deployment = record.deployment,
            action = record.action,
            outcome = record.outcome,
            reason = record.reason,
            "mutation api audit"
        );
    }
    ui.metrics
        .audit
        .get_or_create(&labels(&[
            ("role", record.role.as_str()),
            ("outcome", record.outcome.as_str()),
        ]))
        .inc();
    HeaderValue::from_str(&record.change_id).unwrap_or_else(|_| HeaderValue::from_static("chg-0"))
}

#[allow(clippy::too_many_arguments)]
fn audited_error(
    ui: &Ui,
    status: StatusCode,
    principal: Option<&Principal>,
    namespace: &str,
    deployment: &str,
    action: &str,
    outcome: &'static str,
    change_id: Option<&str>,
    reason: Option<&str>,
) -> Response {
    let record = build_audit_record(
        principal,
        namespace,
        deployment,
        action,
        outcome,
        change_id,
        reason,
        now_ms(),
    );
    let hdr = emit_audit(ui, &record);
    let mut response = (status, Json(json!({ "error": outcome }))).into_response();
    response.headers_mut().insert(CHANGE_ID_HEADER, hdr);
    response
}

/// Parses `(namespace, deployment)` from `/v1/workloads/{ns}/{dep}...`.
fn workload_target(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/v1/workloads/")?;
    let mut parts = rest.split('/');
    let ns = parts.next().filter(|s| !s.is_empty())?;
    let dep = parts.next().filter(|s| !s.is_empty())?;
    Some((ns, dep))
}

/// Middleware enforcing optional `MIMIC_UI_AUTHZ_POLICY` on `/v1/*` routes (spec §7.5, #1003).
/// Static `/ui/*` pages stay unchanged; `/v1/mutations/v1/*` performs its own full check sequence.
pub(super) async fn authz_gate(State(ui): State<Ui>, mut request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    if !path.starts_with("/v1/") || path.starts_with(MUTATION_PREFIX) {
        return next.run(request).await;
    }
    let policy = request
        .extensions()
        .get::<Arc<AuthzConfig>>()
        .and_then(|cfg| cfg.policy.clone());
    let Some(policy) = policy else {
        return next.run(request).await;
    };
    let Some(token) = extract_bearer(request.headers()) else {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized", None);
    };
    let Some(principal) = policy.authenticate(token).cloned() else {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized", None);
    };
    if let Some((ns, dep)) = workload_target(&path) {
        let is_write = !matches!(*request.method(), Method::GET | Method::HEAD);
        if is_write && !principal.role.can_write() {
            return audited_error(
                &ui,
                StatusCode::FORBIDDEN,
                Some(&principal),
                ns,
                dep,
                "asset_write",
                "read_only_identity",
                None,
                None,
            );
        }
        if !principal.can_read(ns) {
            if is_write {
                return audited_error(
                    &ui,
                    StatusCode::FORBIDDEN,
                    Some(&principal),
                    ns,
                    dep,
                    "asset_write",
                    "forbidden_namespace",
                    None,
                    None,
                );
            }
            return json_error(StatusCode::FORBIDDEN, "forbidden_namespace", None);
        }
    }
    request.extensions_mut().insert(principal);
    next.run(request).await
}

fn string_map(value: Option<&Value>) -> BTreeMap<String, String> {
    value
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn cached_workload(ui: &Ui, namespace: &str, deployment: &str) -> Option<WorkloadSnapshot> {
    let wl = ui
        .resources
        .of(namespace, deployment)
        .into_iter()
        .find(|r| r.kind == "MimicWorkload")?;
    let generation = wl
        .metadata
        .get("generation")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let labels = string_map(wl.metadata.get("labels"));
    let annotations = string_map(wl.metadata.get("annotations"));
    Some(WorkloadSnapshot {
        namespace: wl.namespace,
        deployment: wl.deployment,
        name: wl.name,
        generation,
        labels,
        annotations,
    })
}

fn proposal_yaml(
    wl: &WorkloadSnapshot,
    req: &DelegationRequest,
    expires_at_ms: u64,
    change_id: &str,
    principal: &Principal,
) -> String {
    let mut spec = serde_json::Map::new();
    spec.insert(
        "deployment".to_string(),
        Value::String(wl.deployment.clone()),
    );
    if req.action == DelegationAction::ModeOverride
        && let Some(mode) = &req.mode
    {
        spec.insert("mode".to_string(), Value::String(mode.clone()));
    }
    let doc = json!({
        "apiVersion": "mimic.platform.io/v1alpha1",
        "kind": "MimicWorkload",
        "metadata": {
            "annotations": {
                "mimic.platform.io/change-id": change_id,
                "mimic.platform.io/delegated-by": principal.subject,
                "mimic.platform.io/expires-at": rfc3339(expires_at_ms),
                "mimic.platform.io/proposed-action": req.action.as_str(),
            },
            "name": wl.name,
            "namespace": wl.namespace,
        },
        "spec": spec,
    });
    crate::ui::yaml::render(&doc)
}

/// `POST /v1/mutations/v1/workloads/{namespace}/{deployment}/delegations` (spec §7.5, #1003).
pub(super) async fn delegate(
    State(ui): State<Ui>,
    Path((namespace, deployment)): Path<(String, String)>,
    authz: Option<Extension<Arc<AuthzConfig>>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if keys(&namespace, &deployment).is_err() {
        return json_error(StatusCode::BAD_REQUEST, "invalid", None);
    }
    let cfg = authz.map(|Extension(c)| c).unwrap_or_default();

    // If a policy is configured and the caller presents a read-only/grafana token, always audit
    // and refuse with `read_only_identity` even when mutations are disabled (UAZ-04).
    let authenticated = cfg.policy.as_ref().and_then(|policy| {
        extract_bearer(&headers).and_then(|tok| policy.authenticate(tok).cloned())
    });
    if let Some(ref principal) = authenticated
        && !principal.role.can_write()
    {
        return audited_error(
            &ui,
            StatusCode::FORBIDDEN,
            Some(principal),
            &namespace,
            &deployment,
            "delegation",
            "read_only_identity",
            None,
            None,
        );
    }
    if !cfg.mutation_enabled {
        return audited_error(
            &ui,
            StatusCode::FORBIDDEN,
            authenticated.as_ref(),
            &namespace,
            &deployment,
            "delegation",
            "mutation_disabled",
            None,
            None,
        );
    }
    match csrf_refusal(&headers) {
        Some(StatusCode::UNSUPPORTED_MEDIA_TYPE) => {
            return audited_error(
                &ui,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                authenticated.as_ref(),
                &namespace,
                &deployment,
                "delegation",
                "media_type",
                None,
                None,
            );
        }
        Some(status) => {
            return audited_error(
                &ui,
                status,
                authenticated.as_ref(),
                &namespace,
                &deployment,
                "delegation",
                "csrf",
                None,
                None,
            );
        }
        None => {}
    }
    let Some(principal) = authenticated else {
        return audited_error(
            &ui,
            StatusCode::UNAUTHORIZED,
            None,
            &namespace,
            &deployment,
            "delegation",
            "unauthorized",
            None,
            None,
        );
    };
    let Ok(bytes) = axum::body::to_bytes(body, MAX_DELEGATION_BODY).await else {
        return audited_error(
            &ui,
            StatusCode::PAYLOAD_TOO_LARGE,
            Some(&principal),
            &namespace,
            &deployment,
            "delegation",
            "too_large",
            None,
            None,
        );
    };
    let Ok(req) = serde_json::from_slice::<DelegationRequest>(&bytes) else {
        return audited_error(
            &ui,
            StatusCode::BAD_REQUEST,
            Some(&principal),
            &namespace,
            &deployment,
            "delegation",
            "invalid",
            None,
            None,
        );
    };
    let now = now_ms();
    if !principal.can_mutate(&namespace) {
        return audited_error(
            &ui,
            StatusCode::FORBIDDEN,
            Some(&principal),
            &namespace,
            &deployment,
            req.action.as_str(),
            "forbidden_namespace",
            req.change_id.as_deref(),
            req.reason.as_deref(),
        );
    }
    let wl = cached_workload(&ui, &namespace, &deployment);
    let decision = evaluate_delegation(
        &principal,
        &namespace,
        &req,
        wl.as_ref(),
        now,
        cfg.max_duration_secs,
    );
    match decision {
        MutationDecision::Denied { status, outcome } => {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            audited_error(
                &ui,
                code,
                Some(&principal),
                &namespace,
                &deployment,
                req.action.as_str(),
                outcome,
                req.change_id.as_deref(),
                req.reason.as_deref(),
            )
        }
        MutationDecision::GitOpsManaged {
            owner,
            expires_at_ms,
        } => {
            let record = build_audit_record(
                Some(&principal),
                &namespace,
                &deployment,
                req.action.as_str(),
                "gitops_managed",
                req.change_id.as_deref(),
                req.reason.as_deref(),
                now,
            );
            let hdr = emit_audit(&ui, &record);
            let proposal = wl
                .as_ref()
                .map(|w| proposal_yaml(w, &req, expires_at_ms, &record.change_id, &principal))
                .unwrap_or_default();
            let mut response = (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "gitops_managed",
                    "owner": owner.label(),
                    "change_id": record.change_id,
                    "proposal": proposal,
                })),
            )
                .into_response();
            response.headers_mut().insert(CHANGE_ID_HEADER, hdr);
            response
        }
        MutationDecision::Proposed { expires_at_ms } => {
            let record = build_audit_record(
                Some(&principal),
                &namespace,
                &deployment,
                req.action.as_str(),
                "proposed",
                req.change_id.as_deref(),
                req.reason.as_deref(),
                now,
            );
            let hdr = emit_audit(&ui, &record);
            let proposal = wl
                .as_ref()
                .map(|w| proposal_yaml(w, &req, expires_at_ms, &record.change_id, &principal))
                .unwrap_or_default();
            let mut response = (
                StatusCode::OK,
                Json(json!({
                    "status": "proposed",
                    "change_id": record.change_id,
                    "expires_at": rfc3339(expires_at_ms),
                    "proposal": proposal,
                })),
            )
                .into_response();
            response.headers_mut().insert(CHANGE_ID_HEADER, hdr);
            response
        }
    }
}
