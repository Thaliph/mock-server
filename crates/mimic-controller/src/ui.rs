//! Read API on `MIMIC_UI_ADDR` (spec §7.5, §7.6): the stored discovery data of a deployment
//! and its OpenAPI documents, on loopback peers only. Reads go through the `store` module.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, MatchedPath, Path, Query, RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use futures::{StreamExt, TryStreamExt};
use mimic_core::asset::{AssetFile, Source};
use mimic_core::discovery::egress::{EgressSet, FORMAT};
use mimic_core::discovery::openapi;
use mimic_core::discovery::report::Report;
use mimic_core::gateway::diagnose::{TrafficSummary, diagnose_routes};
use mimic_core::load::isolation::{MAX_ALLOWED_PASSTHROUGH, MAX_PASSTHROUGH_ENTRY_BYTES};
use mimic_core::load::summary::Summary as LoadSummary;
use mimic_core::mock::otlp::{OtlpCheckInput, OtlpProtocol, OtlpTarget, check_otlp_passthrough};
use mimic_core::mock::{Merged, MockSettings, effective, merge_missing, valid_asset_digest};
use mimic_core::ui::authz::Principal;
use mimic_core::ui::map::{Limits as MapLimits, Source as MapSource};
use mimic_runtime::config::{ConfigError, Env};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::{Registry, Unit};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::Semaphore;

use crate::mesh::Hub;
use crate::resources::ResourceCache;
use crate::store::{Half, PinError, PinOutcome, ReadError, Store, Summary, keys, sha256_hex};

pub(crate) mod asset_import;
mod assets;
pub(crate) mod mutations;
pub(crate) mod yaml;

/// `MIMIC_ENVIRONMENT` (spec §10.2): a DNS-1123 label, or absent. The error repeats no value.
pub fn environment(env: &Env) -> Result<Option<String>, ConfigError> {
    match env.optional("MIMIC_ENVIRONMENT") {
        None => Ok(None),
        Some(name) if crate::mesh::cluster_name(name) => Ok(Some(name.to_string())),
        Some(_) => Err(ConfigError::Rejected {
            var: "MIMIC_ENVIRONMENT".to_string(),
            reason: "expected 1 to 63 characters of a-z, 0-9 and -, starting and ending with a letter or digit".to_string(),
        }),
    }
}

/// `MIMIC_UI_PEERS`: whom the UI listener answers. Without this extension, [`Peers::Loopback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Peers {
    Loopback,
    /// Local mode only (spec §7.12, #585): each container that reaches the controller.
    Any,
}

impl Peers {
    /// `local`: whether the controller is in local mode.
    pub fn from_env(env: &Env, local: bool) -> Result<Peers, ConfigError> {
        let var = "MIMIC_UI_PEERS";
        match env.optional(var) {
            None | Some("loopback") => Ok(Peers::Loopback),
            Some("any") if local => Ok(Peers::Any),
            Some("any") => Err(ConfigError::invalid(
                var,
                "any",
                "needs MIMIC_PLATFORM=local",
            )),
            Some(other) => Err(ConfigError::invalid(var, other, "expected loopback or any")),
        }
    }
}

/// Renders at once per replica (spec §7.5).
const MAX_RENDERS: usize = 2;
/// Largest request body for `POST /v1/workloads/{ns}/{dep}/assets` (spec §7.5, #611).
const MAX_PIN_BODY: usize = 1024;
const DEFAULT_MAX_EGRESS: usize = 4 * 1024 * 1024;

/// Called on the blocking thread of a render, before it starts (tests hold renders with it).
pub(crate) type Hook = Arc<dyn Fn() + Send + Sync>;

type Labels = Vec<(String, String)>;

fn labels(pairs: &[(&str, &str)]) -> Labels {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

fn render_histogram() -> Histogram {
    Histogram::new([
        0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
    ])
}

/// `mimic_ui_requests_total{route,code}`, `mimic_ui_render_duration_seconds{route}` and `mimic_ui_skipped_total{reason}` (spec
/// §9). `route` is a route pattern or `other`: no label holds request content.
#[derive(Clone)]
pub struct UiMetrics {
    requests: Family<Labels, Counter>,
    renders: Family<Labels, Histogram, fn() -> Histogram>,
    skipped: Family<Labels, Counter>,
    /// `mimic_asset_transfers_total{direction,result}` (spec §9, #709).
    transfers: Family<Labels, Counter>,
    /// `mimic_ui_audit_events_total{role,outcome}` (spec §9, #1003).
    audit: Family<Labels, Counter>,
}

impl Default for UiMetrics {
    fn default() -> Self {
        UiMetrics {
            requests: Family::default(),
            renders: Family::new_with_constructor(render_histogram),
            skipped: Family::default(),
            transfers: Family::default(),
            audit: Family::default(),
        }
    }
}

impl UiMetrics {
    pub fn register(registry: &mut Registry) -> UiMetrics {
        let metrics = UiMetrics::default();
        registry.register(
            "ui_requests",
            "Answers of the UI listener",
            metrics.requests.clone(),
        );
        registry.register_with_unit(
            "ui_render_duration",
            "Parse and render of a stored report",
            Unit::Seconds,
            metrics.renders.clone(),
        );
        registry.register(
            "ui_skipped",
            "Entries left out of the workload list",
            metrics.skipped.clone(),
        );
        registry.register(
            "asset_transfers",
            "Answers of the export and import routes of mock asset files",
            metrics.transfers.clone(),
        );
        registry.register(
            "ui_audit_events",
            "Authorization denials and mutation API audit events",
            metrics.audit.clone(),
        );
        metrics
    }
}

#[derive(Clone)]
struct Ui {
    store: Arc<Store>,
    metrics: UiMetrics,
    renders: Arc<Semaphore>,
    hook: Option<Hook>,
    resources: Arc<ResourceCache>,
    mesh: Option<Arc<Hub>>,
    max_egress: usize,
    map_limits: MapLimits,
    /// `MIMIC_ENVIRONMENT`: the `source.environment` of an exported asset file (#709).
    environment: Option<String>,
}

/// The router with the mimic resources of the cluster's watches (spec §7.5, explorer shell).
#[cfg(test)]
pub(crate) fn router_with(
    store: Arc<Store>,
    metrics: UiMetrics,
    resources: Arc<ResourceCache>,
) -> Router {
    build(store, metrics, None, resources, None, DEFAULT_MAX_EGRESS)
}

/// The router with the mesh hub too, for the Map tab (`None`: the mesh is off).
#[cfg_attr(not(test), allow(dead_code))]
pub fn router_mesh(
    store: Arc<Store>,
    metrics: UiMetrics,
    resources: Arc<ResourceCache>,
    mesh: Option<Arc<Hub>>,
) -> Router {
    build(store, metrics, None, resources, mesh, DEFAULT_MAX_EGRESS)
}

/// The router with mesh hub and egress size cap for pinned mock assets (#611).
pub fn router_full(
    store: Arc<Store>,
    metrics: UiMetrics,
    resources: Arc<ResourceCache>,
    mesh: Option<Arc<Hub>>,
    max_egress: usize,
    environment: Option<String>,
) -> Router {
    build_with_limits(
        store,
        metrics,
        None,
        resources,
        mesh,
        max_egress,
        MapLimits::default(),
        environment,
    )
}

#[cfg(test)]
pub(crate) fn router(store: Arc<Store>, metrics: UiMetrics) -> Router {
    build(
        store,
        metrics,
        None,
        ResourceCache::new(),
        None,
        DEFAULT_MAX_EGRESS,
    )
}

#[cfg(test)]
pub(crate) fn router_with_hook(store: Arc<Store>, metrics: UiMetrics, hook: Hook) -> Router {
    build(
        store,
        metrics,
        Some(hook),
        ResourceCache::new(),
        None,
        DEFAULT_MAX_EGRESS,
    )
}

#[cfg(test)]
pub(crate) fn router_map_limits(
    store: Arc<Store>,
    metrics: UiMetrics,
    map_limits: MapLimits,
) -> Router {
    build_with_limits(
        store,
        metrics,
        None,
        ResourceCache::new(),
        None,
        DEFAULT_MAX_EGRESS,
        map_limits,
        None,
    )
}

fn build(
    store: Arc<Store>,
    metrics: UiMetrics,
    hook: Option<Hook>,
    resources: Arc<ResourceCache>,
    mesh: Option<Arc<Hub>>,
    max_egress: usize,
) -> Router {
    build_with_limits(
        store,
        metrics,
        hook,
        resources,
        mesh,
        max_egress,
        MapLimits::default(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_with_limits(
    store: Arc<Store>,
    metrics: UiMetrics,
    hook: Option<Hook>,
    resources: Arc<ResourceCache>,
    mesh: Option<Arc<Hub>>,
    max_egress: usize,
    map_limits: MapLimits,
    environment: Option<String>,
) -> Router {
    let ui = Ui {
        store,
        metrics,
        renders: Arc::new(Semaphore::new(MAX_RENDERS)),
        hook,
        resources,
        mesh,
        max_egress,
        map_limits,
        environment,
    };
    Router::new()
        .route("/", get(|| async { Redirect::permanent("/ui/") }))
        .route("/ui/", get(assets::list_page))
        .route("/ui/map", get(assets::list_page))
        .route("/ui/endpoints", get(assets::list_page))
        .route("/ui/loadtests", get(assets::list_page))
        .route(
            "/ui/workloads/{namespace}/{deployment}",
            get(assets::workload_page),
        )
        .route(
            "/ui/workloads/{namespace}/{deployment}/openapi/{id}",
            get(assets::openapi_page),
        )
        .route(
            "/ui/workloads/{namespace}/{deployment}/resources/{kind}/{name}",
            get(assets::resource_page),
        )
        .route(
            "/ui/workloads/{namespace}/{deployment}/loadtests/{uid}",
            get(assets::run_page),
        )
        .route("/ui/assets/{*path}", get(assets::asset))
        .route("/v1/workloads", get(list))
        .route("/v1/resources", get(overview))
        .route("/v1/features", get(features))
        .route("/v1/map", get(map))
        .route("/v1/gateway/routes", get(gateway_routes))
        .route(
            "/v1/workloads/{namespace}/{deployment}/resources",
            get(held_resources),
        )
        .route("/v1/workloads/{namespace}/{deployment}", get(workload))
        .route("/v1/workloads/{namespace}/{deployment}/report", get(report))
        .route(
            "/v1/workloads/{namespace}/{deployment}/endpoints",
            get(endpoints),
        )
        .route(
            "/v1/workloads/{namespace}/{deployment}/missing",
            get(missing),
        )
        .route(
            "/v1/workloads/{namespace}/{deployment}/match-breakdown",
            get(match_breakdown),
        )
        .route(
            "/v1/workloads/{namespace}/{deployment}/openapi",
            get(openapi_index),
        )
        .route(
            "/v1/workloads/{namespace}/{deployment}/openapi/{id}",
            get(openapi_document),
        )
        .route(
            "/v1/workloads/{namespace}/{deployment}/loadtests",
            get(loadtests),
        )
        .route(
            "/v1/workloads/{namespace}/{deployment}/loadtests/{uid}",
            get(loadtest),
        )
        .route(
            "/v1/workloads/{namespace}/{deployment}/assets",
            get(list_assets).post(pin_asset),
        )
        .route(
            ASSET_FILE,
            get(export_asset).put(asset_import::import_asset),
        )
        .route(
            "/v1/workloads/{namespace}/{deployment}/otlp-preflight",
            get(otlp_preflight),
        )
        .route(mutations::DELEGATION_ROUTE, post(mutations::delegate))
        .layer(middleware::from_fn_with_state(
            ui.clone(),
            mutations::authz_gate,
        ))
        .layer(middleware::from_fn(loopback_only))
        .layer(middleware::from_fn_with_state(ui.clone(), count))
        .layer(middleware::from_fn(security_headers))
        .with_state(ui)
}

/// The `Content-Security-Policy` of spec §7.5: no inline or evaluated script, and the page can
/// only talk to the listener's own origin.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
                   font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; \
                   frame-ancestors 'none'";

/// The security headers on every answer, the `403`, `404` and `405` ones included (spec §7.5).
/// A handler's own `Cache-Control` (the versioned assets) is kept. No CORS header is ever added.
async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (
            header::HeaderName::from_static("cross-origin-opener-policy"),
            "same-origin",
        ),
        (
            header::HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

/// The route of one asset file: export and import (#709).
const ASSET_FILE: &str = "/v1/workloads/{namespace}/{deployment}/assets/{digest}";

/// Counts every answer, the `403` and `405` ones included, by route pattern, and the asset
/// transfer that an answer carries (spec §9).
async fn count(State(ui): State<Ui>, request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "other".to_string(), |path| path.as_str().to_string());
    let response = next.run(request).await;
    let code = response.status().as_u16().to_string();
    ui.metrics
        .requests
        .get_or_create(&labels(&[("route", &route), ("code", &code)]))
        .inc();
    if let Some(t) = response.extensions().get::<asset_import::Transfer>() {
        let pairs = [("direction", t.direction), ("result", t.result)];
        ui.metrics.transfers.get_or_create(&labels(&pairs)).inc();
    }
    response
}

/// `403` for a peer that is not a loopback address (unless [`Peers::Any`]), whatever the bind address, and for a `Host`
/// that is not a loopback name (DNS rebinding through an open port-forward). `HEAD` is served
/// by the `GET` routes; a `405` says `Allow: GET, HEAD` (spec §7.5).
async fn loopback_only(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok());
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_string());
    let is_file = route.as_deref() == Some(ASSET_FILE);
    let any_peer = request.extensions().get() == Some(&Peers::Any);
    if (any_peer || peer.ip().to_canonical().is_loopback()) && host.is_some_and(loopback_host) {
        let mut response = next.run(request).await;
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            let allow = match route.as_deref() {
                Some("/v1/workloads/{namespace}/{deployment}/assets") => "GET, HEAD, POST",
                Some(ASSET_FILE) => "GET, HEAD, PUT",
                Some(mutations::DELEGATION_ROUTE) => "POST",
                _ => "GET, HEAD",
            };
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static(allow));
            if is_file {
                return asset_import::transfer(response, "import", "method");
            }
        }
        response
    } else {
        let response = StatusCode::FORBIDDEN.into_response();
        if !is_file {
            return response;
        }
        // Each method that does not read is an import attempt, as for the `405`.
        let direction = if matches!(*request.method(), Method::GET | Method::HEAD) {
            "export"
        } else {
            "import"
        };
        asset_import::transfer(response, direction, "host")
    }
}

/// `localhost`, `127.0.0.1` or `[::1]`, with or without a port (but not with an empty one).
fn loopback_host(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port))
            if !name.ends_with(':')
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            name
        }
        _ => host,
    };
    name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "[::1]"
}

impl IntoResponse for ReadError {
    fn into_response(self) -> Response {
        match self {
            ReadError::Name => StatusCode::BAD_REQUEST,
            ReadError::NotFound => StatusCode::NOT_FOUND,
            ReadError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            ReadError::Unreadable => StatusCode::INTERNAL_SERVER_ERROR,
        }
        .into_response()
    }
}

/// The last millisecond of year 9999, the end of what RFC 3339 can write.
const MAX_MS: u64 = 253_402_300_799_999;

/// RFC 3339 in UTC, to the millisecond; a later instant is shown as [`MAX_MS`].
fn rfc3339(ms: u64) -> String {
    i128::from(ms.min(MAX_MS))
        .checked_mul(1_000_000)
        .and_then(|ns| OffsetDateTime::from_unix_timestamp_nanos(ns).ok())
        .and_then(|at| at.format(&Rfc3339).ok())
        .unwrap_or_default()
}

/// UTC with exactly three digits of fraction (`YYYY-MM-DDTHH:MM:SS.sssZ`), the form of
/// `source.pinned_at` in an asset file; a later instant than [`MAX_MS`] is shown as [`MAX_MS`].
fn utc_millis(ms: u64) -> String {
    let at = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms.min(MAX_MS)) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.millisecond()
    )
}

/// A `serde_json` map is sorted by key.
fn object(summary: &Summary) -> Map<String, Value> {
    let Value::Object(map) = json!({
        "namespace": summary.namespace,
        "deployment": summary.deployment,
        "endpoints": summary.endpoints,
        "exchanges": summary.exchanges,
        "sample_bytes": summary.sample_bytes,
        "last_push": rfc3339(summary.last_push_ms),
    }) else {
        unreachable!("an object literal")
    };
    map
}

async fn list(
    State(Ui { store, metrics, .. }): State<Ui>,
    principal: Option<axum::Extension<Principal>>,
) -> Result<Json, ReadError> {
    let (summaries, skipped) = store.list().await?;
    metrics
        .skipped
        .get_or_create(&labels(&[("reason", "meta-unreadable")]))
        .inc_by(skipped);
    let workloads: Vec<Value> = summaries
        .iter()
        .filter(|summary| {
            principal
                .as_ref()
                .is_none_or(|p| p.0.can_read(&summary.namespace))
        })
        .map(|summary| Value::Object(object(summary)))
        .collect();
    Ok(Json(json!({ "workloads": workloads })))
}

/// Every deployment the watched mimic resources name, with its mode (spec §7.5): from the
/// cache, never from Valkey.
async fn overview(
    State(Ui { resources, .. }): State<Ui>,
    principal: Option<axum::Extension<Principal>>,
) -> Json {
    let workloads: Vec<Value> = resources
        .overview()
        .into_iter()
        .filter(|o| {
            principal
                .as_ref()
                .is_none_or(|p| p.0.can_read(&o.namespace))
        })
        .map(|o| {
            let resources: Vec<Value> = o
                .resources
                .into_iter()
                .map(|(kind, name, status)| {
                    let mut entry = json!({ "kind": kind, "name": name });
                    if let Some(status) = status {
                        entry["status"] = status;
                    }
                    entry
                })
                .collect();
            json!({
                "namespace": o.namespace,
                "deployment": o.deployment,
                "mode": o.mode,
                "resources": resources,
            })
        })
        .collect();
    Json(json!({ "workloads": workloads }))
}

/// What the install offers, for the tabs that hide themselves (spec §7.5): a constant of the
/// process, no Valkey.
async fn features(State(Ui { resources, .. }): State<Ui>) -> Json {
    Json(json!({ "loadTest": { "enabled": resources.load_enabled() } }))
}

async fn held_resources(
    State(Ui { resources, .. }): State<Ui>,
    Path((namespace, deployment)): Path<(String, String)>,
) -> Result<Json, ReadError> {
    keys(&namespace, &deployment).map_err(|_| ReadError::Name)?;
    let held: Vec<Value> = resources
        .of(&namespace, &deployment)
        .iter()
        .map(crate::resources::Resource::to_json)
        .collect();
    Ok(Json(json!({ "resources": held })))
}

async fn workload(
    State(Ui { store, .. }): State<Ui>,
    Path((namespace, deployment)): Path<(String, String)>,
) -> Result<Json, ReadError> {
    let (summary, pods) = store.workload(&namespace, &deployment).await?;
    let mut map = object(&summary);
    let pods: Map<String, Value> = pods
        .into_iter()
        .map(|(pod, ms)| (pod, Value::String(rfc3339(ms))))
        .collect();
    map.insert("pods".to_string(), Value::Object(pods));
    Ok(Json(Value::Object(map)))
}

async fn report(
    State(Ui { store, .. }): State<Ui>,
    Path((namespace, deployment)): Path<(String, String)>,
) -> Result<Response, ReadError> {
    let bytes = store.report(&namespace, &deployment).await?;
    Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}

/// Parses the stored report (the check of a push), then runs `build` on it, on a blocking
/// thread, at most [`MAX_RENDERS`] at once; `None` from `build` is a scope the report lacks.
async fn render<F>(
    ui: &Ui,
    route: &str,
    namespace: &str,
    deployment: &str,
    half: Half,
    build: F,
) -> Result<Response, ReadError>
where
    F: FnOnce(&Report, u64) -> Option<Value> + Send + 'static,
{
    let failed = || {
        tracing::error!(namespace, deployment, "openapi render failed");
        ReadError::Unreadable
    };
    // Names and the read come first: an invalid or unknown request never waits for a slot.
    let stored = ui.store.stored_report(namespace, deployment, half).await?;
    // The permit moves into the blocking closure: a dropped request leaves the render running,
    // and the slot with it.
    let permit = ui
        .renders
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| failed())?;
    let hook = ui.hook.clone();
    let paths = ui.store.paths(namespace, deployment);
    let started = Instant::now();
    let rendered = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if let Some(hook) = hook {
            hook();
        }
        let version = stored.version;
        let mut report = stored.parse().ok_or(Failure::Report)?;
        report.set_paths(paths);
        let value = build(&report, version).ok_or(Failure::Absent)?;
        serde_json::to_vec(&value).map_err(|_| Failure::Render)
    })
    .await;
    ui.metrics
        .renders
        .get_or_create(&labels(&[("route", route)]))
        .observe(started.elapsed().as_secs_f64());
    match rendered {
        Ok(Ok(body)) => Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response()),
        Ok(Err(Failure::Absent)) => Err(ReadError::NotFound),
        Ok(Err(Failure::Report)) => {
            tracing::error!(namespace, deployment, "stored report unreadable");
            Err(ReadError::Unreadable)
        }
        Ok(Err(Failure::Render)) | Err(_) => Err(failed()),
    }
}

/// Why a render stopped, logged by the caller (the blocking thread logs nothing).
enum Failure {
    /// The stored report does not parse or fails the structural check.
    Report,
    /// The report holds no such scope.
    Absent,
    /// The document does not serialise.
    Render,
}

async fn endpoints(
    State(ui): State<Ui>,
    matched: MatchedPath,
    Path((namespace, deployment)): Path<(String, String)>,
) -> Result<Response, ReadError> {
    let max_literals = ui.store.limits().max_literals;
    render(
        &ui,
        matched.as_str(),
        &namespace,
        &deployment,
        Half::Both,
        move |report, _| Some(openapi::endpoint_list(report, max_literals)),
    )
    .await
}

/// The calls of the pods in `mock` that the recording does not have (spec §7.5, #1027).
async fn missing(
    State(Ui { store, .. }): State<Ui>,
    Path((namespace, deployment)): Path<(String, String)>,
) -> Result<Json, ReadError> {
    let (calls, truncated) = merge_missing(store.missing(&namespace, &deployment).await?);
    let calls: Vec<Value> = calls
        .into_iter()
        .map(|Merged { call, pods }| {
            json!({
                "authority": call.authority,
                "count": call.count,
                "last_seen": rfc3339(call.last_seen.saturating_mul(1000)),
                "method": call.method,
                "pods": pods,
                "reason": call.reason,
                "template": call.template,
            })
        })
        .collect();
    Ok(Json(json!({ "calls": calls, "truncated": truncated })))
}

async fn openapi_index(
    State(ui): State<Ui>,
    matched: MatchedPath,
    Path((namespace, deployment)): Path<(String, String)>,
) -> Result<Response, ReadError> {
    render(
        &ui,
        matched.as_str(),
        &namespace,
        &deployment,
        Half::Both,
        |report, _| Some(openapi::index(report)),
    )
    .await
}

async fn openapi_document(
    State(ui): State<Ui>,
    matched: MatchedPath,
    Path((namespace, deployment, id)): Path<(String, String, String)>,
) -> Result<Response, ReadError> {
    let half = match openapi::parse_document_id(&id) {
        None => return Err(ReadError::Name),
        Some(openapi::DocId::Inbound(_)) => Half::Inbound,
        Some(openapi::DocId::Outbound(_)) => Half::Outbound,
    };
    let (ns, dep) = (namespace.clone(), deployment.clone());
    render(
        &ui,
        matched.as_str(),
        &namespace,
        &deployment,
        half,
        move |report, version| openapi::document(report, &ns, &dep, version, &id),
    )
    .await
}

/// A Kubernetes uid: 8-4-4-4-12 lower-case hex digits.
fn uuid(uid: &str) -> bool {
    uid.len() == 36
        && uid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

/// One stored run as the read API shows it (spec §7.5): names, phases, times and numbers only;
/// `None` for a run whose hash has expired. The summary is parsed and written again, so nothing
/// but its numbers and endpoint names can reach the page.
fn run_object(
    fields: &BTreeMap<String, String>,
    namespace: &str,
    deployment: &str,
    uid: &str,
) -> Option<(Map<String, Value>, Option<LoadSummary>)> {
    let phase = fields.get("phase")?;
    let name = fields
        .get("spec")
        .and_then(|spec| serde_json::from_str::<Value>(spec).ok())
        .and_then(|spec| spec.get("name")?.as_str().map(str::to_string))
        .unwrap_or_default();
    let ms = |field: &str| fields.get(field)?.parse::<u64>().ok();
    let summary = fields.get("summary").and_then(|text| {
        let parsed = serde_json::from_str::<LoadSummary>(text);
        if parsed.is_err() && first_unreadable(uid) {
            tracing::error!(namespace, deployment, uid, "load test summary unreadable");
        }
        parsed.ok()
    });
    let Value::Object(map) = json!({
        "uid": uid,
        "run": mimic_core::load::job::run_id(uid),
        "name": name,
        "phase": phase,
        "reason": fields.get("reason").cloned().unwrap_or_default(),
        "start": ms("start").map(rfc3339),
        "end": ms("end").map(rfc3339),
        "total": summary.as_ref().map(|s| &s.total),
    }) else {
        unreachable!("an object literal")
    };
    Some((map, summary))
}

/// True the first time a run's summary is found unreadable by this process: one line per run,
/// not per read.
fn first_unreadable(uid: &str) -> bool {
    static SEEN: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
    let mut seen = SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if seen.len() >= 1024 {
        seen.clear();
    }
    seen.insert(uid.to_string())
}

async fn loadtests(
    State(Ui { store, .. }): State<Ui>,
    Path((namespace, deployment)): Path<(String, String)>,
) -> Result<Json, ReadError> {
    let mut runs = Vec::new();
    let uids = store.load_uids(&namespace, &deployment).await?;
    let fields = store.load_fields_of(&namespace, &deployment, &uids).await?;
    for (uid, fields) in uids.iter().zip(&fields) {
        if let Some((map, _)) = run_object(fields, &namespace, &deployment, uid) {
            runs.push(Value::Object(map));
        }
    }
    Ok(Json(json!({ "loadtests": runs })))
}

async fn loadtest(
    State(Ui { store, .. }): State<Ui>,
    Path((namespace, deployment, uid)): Path<(String, String, String)>,
) -> Result<Json, ReadError> {
    keys(&namespace, &deployment).map_err(|_| ReadError::Name)?;
    if !uuid(&uid) {
        return Err(ReadError::Name);
    }
    let fields = store.load_fields(&namespace, &deployment, &uid).await?;
    let (mut map, summary) =
        run_object(&fields, &namespace, &deployment, &uid).ok_or(ReadError::NotFound)?;
    map.insert("summary".to_string(), json!(summary));
    Ok(Json(Value::Object(map)))
}

/// Supported time windows for `GET /v1/map` (#973).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MapWindow {
    Cumulative,
    FiveMinutes,
    FifteenMinutes,
    OneHour,
    TwentyFourHours,
}

impl MapWindow {
    fn parse(raw: &str) -> Option<MapWindow> {
        match raw {
            "cumulative" => Some(MapWindow::Cumulative),
            "5m" => Some(MapWindow::FiveMinutes),
            "15m" => Some(MapWindow::FifteenMinutes),
            "1h" => Some(MapWindow::OneHour),
            "24h" => Some(MapWindow::TwentyFourHours),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            MapWindow::Cumulative => "cumulative",
            MapWindow::FiveMinutes => "5m",
            MapWindow::FifteenMinutes => "15m",
            MapWindow::OneHour => "1h",
            MapWindow::TwentyFourHours => "24h",
        }
    }

    fn data_source(self) -> &'static str {
        match self {
            MapWindow::Cumulative => "valkey_reports",
            _ => "valkey_windowed_buckets",
        }
    }

    fn duration_ms(self) -> Option<u64> {
        match self {
            MapWindow::Cumulative => None,
            MapWindow::FiveMinutes => Some(5 * 60 * 1000),
            MapWindow::FifteenMinutes => Some(15 * 60 * 1000),
            MapWindow::OneHour => Some(60 * 60 * 1000),
            MapWindow::TwentyFourHours => Some(24 * 60 * 60 * 1000),
        }
    }
}

struct MapQuery {
    svg: bool,
    namespace: Option<String>,
    window: MapWindow,
}

/// Strictly parses `GET /v1/map` query params (`format=svg`, `namespace=<dns-1123>`,
/// `window=cumulative|5m|15m|1h|24h`), rejecting unknown, empty, duplicate, or invalid values.
fn parse_map_query(raw: Option<&str>) -> Option<MapQuery> {
    let mut svg = false;
    let mut seen_format = false;
    let mut namespace = None;
    let mut window = None;
    let Some(raw) = raw else {
        return Some(MapQuery {
            svg: false,
            namespace: None,
            window: MapWindow::Cumulative,
        });
    };
    if raw.is_empty() {
        return None;
    }
    for pair in raw.split('&') {
        let (key, value) = pair.split_once('=')?;
        if value.is_empty() {
            return None;
        }
        match key {
            "format" if !seen_format && value == "svg" => {
                seen_format = true;
                svg = true;
            }
            "namespace" if namespace.is_none() && crate::store::valid_name(value) => {
                namespace = Some(value.to_string());
            }
            "window" if window.is_none() => {
                window = Some(MapWindow::parse(value)?);
            }
            _ => return None,
        }
    }
    Some(MapQuery {
        svg,
        namespace,
        window: window.unwrap_or(MapWindow::Cumulative),
    })
}

/// One deployment with its calls: its `:outbound` half read and parsed under the render limit.
/// A missing outbound half is marked `Empty`; an unreadable report is marked `Unreadable`.
async fn map_source(ui: &Ui, summary: &Summary) -> Result<MapSource, ReadError> {
    let (namespace, deployment) = (&summary.namespace, &summary.deployment);
    let mut source = MapSource {
        namespace: namespace.clone(),
        deployment: deployment.clone(),
        calls: Vec::new(),
        status: mimic_core::ui::map::ReportStatus::Empty,
    };
    let stored = match ui
        .store
        .stored_report(namespace, deployment, Half::Outbound)
        .await
    {
        Ok(stored) => stored,
        Err(ReadError::Unavailable) => return Err(ReadError::Unavailable),
        Err(ReadError::NotFound) => {
            tracing::warn!(
                namespace = namespace.as_str(),
                deployment = deployment.as_str(),
                error = ?ReadError::NotFound,
                "stored outbound calls not read"
            );
            source.status = mimic_core::ui::map::ReportStatus::Empty;
            return Ok(source);
        }
        Err(e) => {
            tracing::warn!(
                namespace = namespace.as_str(),
                deployment = deployment.as_str(),
                error = ?e,
                "stored outbound calls not read"
            );
            source.status = mimic_core::ui::map::ReportStatus::Unreadable;
            return Ok(source);
        }
    };
    let permit = ui
        .renders
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ReadError::Unreadable)?;
    let parsed = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        stored
            .parse()
            .map(|report| crate::store::map_calls_of(&report))
    })
    .await;
    match parsed {
        Ok(Some(calls)) => {
            source.status = if calls.is_empty() {
                mimic_core::ui::map::ReportStatus::Empty
            } else {
                mimic_core::ui::map::ReportStatus::Ok
            };
            source.calls = calls;
        }
        Ok(None) => {
            tracing::error!(
                namespace = namespace.as_str(),
                deployment = deployment.as_str(),
                "stored report unreadable"
            );
            source.status = mimic_core::ui::map::ReportStatus::Unreadable;
        }
        Err(_) => return Err(ReadError::Unreadable),
    }
    Ok(source)
}

async fn map_source_window(
    ui: &Ui,
    summary: &Summary,
    since_ms: u64,
    now_ms: u64,
) -> Result<MapSource, ReadError> {
    let calls = ui
        .store
        .read_map_window(&summary.namespace, &summary.deployment, since_ms, now_ms)
        .await?;
    let status = if calls.is_empty() {
        mimic_core::ui::map::ReportStatus::Empty
    } else {
        mimic_core::ui::map::ReportStatus::Ok
    };
    Ok(MapSource {
        namespace: summary.namespace.clone(),
        deployment: summary.deployment.clone(),
        calls,
        status,
    })
}

/// How many reports the Map tab reads at once.
const MAP_READS: usize = 8;

/// The sources of the first `cap` deployments of `summaries` (already sorted by name): the
/// others are not read, so one request does not cost more as the store grows.
async fn read_sources(
    ui: &Ui,
    summaries: Vec<Summary>,
    cap: usize,
) -> Result<Vec<MapSource>, ReadError> {
    futures::stream::iter(summaries.into_iter().take(cap))
        .map(|summary| {
            let ui = ui.clone();
            async move { map_source(&ui, &summary).await }
        })
        .buffered(MAP_READS)
        .try_collect()
        .await
}

async fn read_sources_window(
    ui: &Ui,
    summaries: Vec<Summary>,
    cap: usize,
    since_ms: u64,
    now_ms: u64,
) -> Result<Vec<MapSource>, ReadError> {
    futures::stream::iter(summaries.into_iter().take(cap))
        .map(|summary| {
            let ui = ui.clone();
            async move { map_source_window(&ui, &summary, since_ms, now_ms).await }
        })
        .buffered(MAP_READS)
        .try_collect()
        .await
}

/// The Map tab (spec §7.5): the graph of the stored outbound counters (or bounded 1-minute
/// buckets when `?window=` is set) and the hub's snapshot, as JSON or, with `?format=svg`, as SVG.
async fn map(
    State(ui): State<Ui>,
    matched: MatchedPath,
    RawQuery(query): RawQuery,
    principal: Option<axum::Extension<Principal>>,
) -> Result<Response, ReadError> {
    let parsed_query = parse_map_query(query.as_deref()).ok_or(ReadError::Name)?;
    let principal = principal.map(|axum::Extension(p)| p);
    if let (Some(p), Some(ns)) = (principal.as_ref(), parsed_query.namespace.as_deref())
        && !p.can_read(ns)
    {
        return Ok((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "forbidden_namespace" })),
        )
            .into_response());
    }
    let started = Instant::now();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let (mut summaries, skipped) = ui.store.list().await?;
    if let Some(ref p) = principal {
        summaries.retain(|s| p.can_read(&s.namespace));
    }
    if let Some(ref ns) = parsed_query.namespace {
        summaries.retain(|s| s.namespace == *ns);
    }
    let latest_push_ms = summaries.iter().map(|s| s.last_push_ms).max();
    ui.metrics
        .skipped
        .get_or_create(&labels(&[("reason", "meta-unreadable")]))
        .inc_by(skipped);
    let limits = ui.map_limits;
    let unread = summaries.len().saturating_sub(limits.max_deployments);
    let sources = match parsed_query.window.duration_ms() {
        None => read_sources(&ui, summaries, limits.max_deployments).await?,
        Some(dur) => {
            let since_ms = now_ms.saturating_sub(dur);
            read_sources_window(&ui, summaries, limits.max_deployments, since_ms, now_ms).await?
        }
    };
    // The view of the hub counts only once every list is complete (spec §7.5, *Not declared*).
    let published = ui
        .mesh
        .as_ref()
        .map(|hub| hub.published())
        .filter(|p| p.synced);
    let mesh_synced = published.is_some();
    let permit = ui
        .renders
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ReadError::Unreadable)?;
    let unreadable_meta = usize::try_from(skipped).unwrap_or(usize::MAX);
    let svg = parsed_query.svg;
    let ns_filter = parsed_query.namespace.clone();
    let age_seconds = latest_push_ms.map(|last| now_ms.saturating_sub(last) / 1000);
    let window_str = parsed_query.window.as_str().to_string();
    let retention = mimic_core::ui::map::compute_retention(
        &window_str,
        age_seconds,
        Some(ui.store.retention_seconds()),
    );
    let meta = mimic_core::ui::map::MapMeta {
        window: window_str,
        data_source: parsed_query.window.data_source().to_string(),
        namespace: parsed_query.namespace,
        generated_at: Some(rfc3339(now_ms)),
        latest_push_at: latest_push_ms.map(rfc3339),
        age_seconds,
        mesh_synced,
        retention,
    };
    let body = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut map = mimic_core::ui::map::build_with_diagnostics(
            &sources,
            published.as_deref().map(|p| &p.snapshot),
            &limits,
            unread,
            unreadable_meta,
        );
        if let Some(ref ns) = ns_filter {
            map.filter_namespace(ns);
        }
        if let Some(ref p) = principal {
            let allowed_in_ns: BTreeSet<String> = map
                .nodes
                .iter()
                .filter(|n| {
                    n.kind != mimic_core::ui::map::Kind::External && p.can_read(&n.namespace)
                })
                .map(|n| n.id.clone())
                .collect();
            map.edges.retain(|e| {
                allowed_in_ns.contains(&e.from)
                    && (allowed_in_ns.contains(&e.to) || e.to.starts_with("ext:"))
            });
            let referenced_ext: BTreeSet<&str> = map
                .edges
                .iter()
                .filter(|e| e.to.starts_with("ext:"))
                .map(|e| e.to.as_str())
                .collect();
            map.nodes.retain(|n| {
                if n.kind == mimic_core::ui::map::Kind::External {
                    referenced_ext.contains(n.id.as_str())
                } else {
                    allowed_in_ns.contains(&n.id)
                }
            });
            map.relayout();
        }
        map.meta = meta;
        if svg { map.to_svg() } else { map.to_json() }
    })
    .await
    .map_err(|_| ReadError::Unreadable)?;
    ui.metrics
        .renders
        .get_or_create(&labels(&[("route", matched.as_str())]))
        .observe(started.elapsed().as_secs_f64());
    let content_type = if svg {
        "image/svg+xml"
    } else {
        "application/json"
    };
    Ok(([(header::CONTENT_TYPE, content_type)], body).into_response())
}

fn loopback_origin(origin: &str) -> bool {
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    !authority.contains(['/', '?', '#', '@']) && loopback_host(authority)
}

/// The longest canonical `source` of an asset file (spec §7.5): a longer field is not read.
const SOURCE_MAX: usize = 467;

async fn list_assets(
    State(Ui { store, .. }): State<Ui>,
    Path((namespace, deployment)): Path<(String, String)>,
) -> Result<Json, ReadError> {
    let items = store.list_assets(&namespace, &deployment).await?;
    let assets: Vec<Value> = items
        .into_iter()
        .map(|item| {
            let mut entry = json!({
                "asset": item.digest,
                "bytes": item.bytes,
                "origin": if item.source.is_some() { "imported" } else { "pinned" },
                "pinned_at": rfc3339(item.pinned_at_ms),
            });
            // A field that is too long or does not parse shows no `source`, never `null`.
            let source = item
                .source
                .filter(|s| s.len() <= SOURCE_MAX)
                .and_then(|s| serde_json::from_slice::<Source>(&s).ok())
                .and_then(|s| serde_json::to_value(s).ok());
            if let Some(source) = source {
                entry["source"] = source;
            }
            entry
        })
        .collect();
    Ok(Json(json!({ "assets": assets })))
}

/// What the blocking part of an export found.
enum Checked {
    /// The asset file, and the length of its set.
    Ready(Vec<u8>, usize),
    Unreadable,
    Changed(&'static str),
}

/// `GET` and `HEAD` of `…/assets/<sha256>`: the asset file of a live pinned asset (spec §7.5,
/// #709). Counts the answer in `mimic_asset_transfers_total`, except the `400`.
async fn export_asset(
    State(ui): State<Ui>,
    method: Method,
    Path((namespace, deployment, digest)): Path<(String, String, String)>,
) -> Response {
    if keys(&namespace, &deployment).is_err() || !valid_asset_digest(&digest) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let (response, result) = export(&ui, &namespace, &deployment, &digest, method).await;
    ui.metrics
        .transfers
        .get_or_create(&labels(&[("direction", "export"), ("result", result)]))
        .inc();
    response
}

async fn export(
    ui: &Ui,
    namespace: &str,
    deployment: &str,
    digest: &str,
    method: Method,
) -> (Response, &'static str) {
    let refused = |status: StatusCode, result| (status.into_response(), result);
    let read_failed = |e: ReadError| match e {
        ReadError::Unavailable => refused(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        _ => refused(StatusCode::INTERNAL_SERVER_ERROR, "unreadable"),
    };
    // Before the cache has listed, the redaction names of the deployment are unknown (#727).
    if !ui.store.workloads_synced() {
        tracing::warn!(
            namespace,
            deployment,
            asset = digest,
            reason = "not_synced",
            "mock asset export refused"
        );
        let body = Json(json!({ "error": "not_synced" }));
        return (
            (StatusCode::SERVICE_UNAVAILABLE, body).into_response(),
            "not_synced",
        );
    }
    // The permit covers the reads, the check and the file body, as for a render.
    let Ok(permit) = ui.renders.clone().acquire_owned().await else {
        return refused(StatusCode::INTERNAL_SERVER_ERROR, "unreadable");
    };
    let pinned_at_ms = match ui
        .store
        .asset_pinned_at(namespace, deployment, digest)
        .await
    {
        Ok(Some(ms)) => ms,
        Ok(None) => return refused(StatusCode::NOT_FOUND, "not_found"),
        Err(e) => return read_failed(e),
    };
    let stored = match ui.store.read_asset_raw(namespace, deployment, digest).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return refused(StatusCode::NOT_FOUND, "not_found"),
        Err(e) => return read_failed(e),
    };
    let redactor = ui.store.redactor_rules(namespace, deployment).1;
    let hook = ui.hook.clone();
    let expected = digest.to_string();
    let source = Source {
        deployment: deployment.to_string(),
        environment: ui.environment.clone(),
        namespace: namespace.to_string(),
        pinned_at: utc_millis(pinned_at_ms),
    };
    let checked = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if let Some(hook) = hook {
            hook();
        }
        if sha256_hex(&stored) != expected {
            return Checked::Unreadable;
        }
        let Some(set) = std::str::from_utf8(&stored)
            .ok()
            .and_then(|text| EgressSet::from_json(text).ok())
        else {
            return Checked::Unreadable;
        };
        match set.redaction_change(&redactor) {
            Some(change) => Checked::Changed(change.class()),
            None => Checked::Ready(AssetFile::to_json(&stored, &source), stored.len()),
        }
    })
    .await;
    let (body, set_len) = match checked {
        Ok(Checked::Ready(body, set_len)) => (body, set_len),
        Ok(Checked::Unreadable) => {
            tracing::error!(
                namespace,
                deployment,
                asset = digest,
                "pinned mock asset unreadable"
            );
            return refused(StatusCode::INTERNAL_SERVER_ERROR, "unreadable");
        }
        Ok(Checked::Changed(class)) => {
            tracing::warn!(
                namespace,
                deployment,
                asset = digest,
                reason = "redaction",
                class,
                "mock asset export refused"
            );
            let body = Json(json!({ "error": "redaction", "class": class }));
            return (
                (StatusCode::UNPROCESSABLE_ENTITY, body).into_response(),
                "redaction",
            );
        }
        Err(_) => {
            tracing::error!(
                namespace,
                deployment,
                asset = digest,
                "mock asset export failed"
            );
            return refused(StatusCode::INTERNAL_SERVER_ERROR, "unreadable");
        }
    };
    if method == Method::GET {
        tracing::info!(
            namespace,
            deployment,
            asset = digest,
            bytes = set_len,
            "mock asset exported"
        );
    }
    let disposition = format!(
        "attachment; filename=\"{deployment}-{}.mimic-asset.json\"",
        &digest[..12]
    );
    let response = (
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (header::CONTENT_DISPOSITION, disposition),
            (header::CONTENT_LENGTH, body.len().to_string()),
        ],
        body,
    )
        .into_response();
    (response, "ok")
}

/// Why a snapshot cannot be built from the stored `:outbound`.
enum Unpinnable {
    Status(StatusCode),
    Unreadable,
}

/// The CSRF checks of a write route (spec §7.5): `403` for a non-loopback `Origin` or a
/// `Sec-Fetch-Site` other than `same-origin` or `none`, `415` without `application/json`.
fn csrf_refusal(headers: &HeaderMap) -> Option<StatusCode> {
    if let Some(origin) = headers.get(header::ORIGIN) {
        let ok = origin.to_str().ok().is_some_and(loopback_origin);
        if !ok {
            return Some(StatusCode::FORBIDDEN);
        }
    }
    if let Some(site) = headers.get("sec-fetch-site") {
        let ok = site
            .to_str()
            .ok()
            .is_some_and(|v| v == "same-origin" || v == "none");
        if !ok {
            return Some(StatusCode::FORBIDDEN);
        }
    }
    let ct_ok = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("application/json"));
    (!ct_ok).then_some(StatusCode::UNSUPPORTED_MEDIA_TYPE)
}

async fn pin_asset(
    State(ui): State<Ui>,
    Path((namespace, deployment)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if keys(&namespace, &deployment).is_err() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let Some(status) = csrf_refusal(&headers) {
        return status.into_response();
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_PIN_BODY).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if !bytes.iter().all(|b| b.is_ascii_whitespace()) {
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if !map.is_empty() {
            return StatusCode::BAD_REQUEST.into_response();
        }
    }
    // Before the cache has listed, the redaction names of the deployment are unknown (#731).
    if !ui.store.workloads_synced() {
        tracing::warn!(
            namespace,
            deployment,
            reason = "not_synced",
            "mock asset pin refused"
        );
        let body = Json(json!({ "error": "not_synced" }));
        return (StatusCode::SERVICE_UNAVAILABLE, body).into_response();
    }
    let Ok(permit) = ui.renders.clone().acquire_owned().await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let stored = match ui
        .store
        .stored_report(&namespace, &deployment, Half::Outbound)
        .await
    {
        Ok(stored) => stored,
        Err(e) => return e.into_response(),
    };
    let redactor = ui.store.redactor_rules(&namespace, &deployment).1;
    let max_egress = ui.max_egress;
    let hook = ui.hook.clone();
    let built = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if let Some(hook) = hook {
            hook();
        }
        let Some(mut report) = stored.parse() else {
            return Err(Unpinnable::Unreadable);
        };
        report.re_redact(&redactor);
        let set = EgressSet::project_as(&report, FORMAT);
        if set.authorities.is_empty() {
            return Err(Unpinnable::Status(StatusCode::NOT_FOUND));
        }
        let Some(payload) = set
            .to_json_capped(max_egress)
            .map_err(|_| Unpinnable::Status(StatusCode::INTERNAL_SERVER_ERROR))?
        else {
            return Err(Unpinnable::Status(StatusCode::INSUFFICIENT_STORAGE));
        };
        let digest = sha256_hex(&payload);
        Ok((digest, payload))
    })
    .await;
    let (digest, payload) = match built {
        Ok(Ok(pair)) => pair,
        Ok(Err(Unpinnable::Status(status))) => return status.into_response(),
        Ok(Err(Unpinnable::Unreadable)) => {
            tracing::error!(
                namespace,
                deployment,
                key = "outbound",
                "stored report unreadable"
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let len = payload.len();
    let (status, pinned_at_ms, outcome) = match ui
        .store
        .pin_asset(&namespace, &deployment, &digest, &payload, now_ms)
        .await
    {
        Ok(PinOutcome::Created) => (StatusCode::CREATED, now_ms, "created"),
        Ok(PinOutcome::Exists(at)) => (StatusCode::OK, at, "exists"),
        Err(PinError::Name) => return StatusCode::BAD_REQUEST.into_response(),
        Err(PinError::Cap) => return StatusCode::INSUFFICIENT_STORAGE.into_response(),
        Err(PinError::Unavailable) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    tracing::info!(
        namespace,
        deployment,
        asset = digest,
        outcome,
        "mock asset pinned"
    );
    (
        status,
        Json(json!({
            "asset": digest,
            "bytes": len,
            "pinned_at": rfc3339(pinned_at_ms),
        })),
    )
        .into_response()
}

#[derive(serde::Deserialize)]
struct OtlpPreflightQuery {
    protocol: Option<String>,
    host: Option<String>,
    ip: Option<String>,
    strict: Option<bool>,
    allowed: Option<String>,
}

fn bad_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

/// `GET /v1/workloads/{namespace}/{deployment}/otlp-preflight` (spec §12.11, `MCK-23`, #984).
async fn otlp_preflight(
    State(ui): State<Ui>,
    Path((namespace, deployment)): Path<(String, String)>,
    Query(query): Query<OtlpPreflightQuery>,
) -> Response {
    let Some(protocol) = query.protocol.as_deref().and_then(OtlpProtocol::parse) else {
        return bad_request("protocol must be http, https, grpc, or grpc-tls");
    };
    let host = match query
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        Some(h)
            if h.len() <= 253
                && !h
                    .bytes()
                    .any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) =>
        {
            Some(h.to_string())
        }
        Some(_) => return bad_request("invalid host parameter"),
        None => None,
    };
    let ip = match query.ip.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => match s.parse::<IpAddr>() {
            Ok(addr) => Some(addr),
            Err(_) => return bad_request("invalid ip parameter"),
        },
        None => None,
    };
    let strict_allowed: Option<Vec<String>> = if query.strict.unwrap_or(false) {
        let mut parsed = Vec::new();
        if let Some(raw) = query.allowed.as_deref() {
            for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if parsed.len() >= MAX_ALLOWED_PASSTHROUGH
                    || entry.len() > MAX_PASSTHROUGH_ENTRY_BYTES
                {
                    return bad_request("invalid allowed parameter");
                }
                parsed.push(entry.to_string());
            }
        }
        Some(parsed)
    } else {
        None
    };

    let settings: Vec<MockSettings> = ui
        .resources
        .of(&namespace, &deployment)
        .into_iter()
        .filter(|r| r.kind == "MimicWorkload")
        .map(|r| {
            let mode = r.spec.get("mode").and_then(Value::as_str);
            let passthrough = r
                .spec
                .get("mock")
                .and_then(|m| m.get("passthrough"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            MockSettings {
                mock: mode == Some("mock"),
                discovery: mode == Some("discovery"),
                passthrough,
                ..MockSettings::default()
            }
        })
        .collect();
    let eff = effective(&settings);
    let target = OtlpTarget { protocol, host, ip };
    let report = check_otlp_passthrough(OtlpCheckInput {
        mode: eff.mode(),
        passthrough: &eff.passthrough,
        target: &target,
        strict_allowed_passthrough: strict_allowed.as_deref(),
    });
    match serde_json::to_value(report) {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[derive(serde::Deserialize)]
struct GatewayRoutesQuery {
    namespace: Option<String>,
}

/// `GET /v1/gateway/routes` (spec §12.57, `GW-157`, #1004).
async fn gateway_routes(
    State(ui): State<Ui>,
    principal: Option<axum::Extension<Principal>>,
    Query(query): Query<GatewayRoutesQuery>,
) -> Response {
    let principal = principal.map(|axum::Extension(p)| p);
    let namespace = match query
        .namespace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(ns) if crate::mesh::cluster_name(ns) => Some(ns.to_string()),
        Some(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid namespace parameter" })),
            )
                .into_response();
        }
        None => None,
    };
    if let (Some(p), Some(ns)) = (principal.as_ref(), namespace.as_deref())
        && !p.can_read(ns)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "forbidden_namespace" })),
        )
            .into_response();
    }
    let Some(hub) = ui.mesh.as_ref() else {
        return (
            StatusCode::OK,
            Json(json!({
                "gateway_enabled": false,
                "synced": false,
                "traffic_available": false,
                "gateway_routes": [],
                "gamma_mesh_routes": [],
            })),
        )
            .into_response();
    };
    let pub_snap = hub.published();
    let mut traffic = BTreeMap::new();
    let traffic_available = match ui.store.list().await {
        Ok((summaries, _)) => {
            for s in summaries {
                if principal
                    .as_ref()
                    .is_some_and(|p| !p.can_read(&s.namespace))
                {
                    continue;
                }
                traffic.insert(
                    format!("{}/{}", s.namespace, s.deployment),
                    TrafficSummary {
                        observed_requests: s.exchanges,
                        observed_errors: 0,
                    },
                );
            }
            true
        }
        Err(_) => false,
    };
    let mut view = diagnose_routes(&pub_snap.snapshot, &traffic, namespace.as_deref());
    if let Some(ref p) = principal
        && namespace.is_none()
    {
        view.gateway_routes
            .retain(|r| p.can_read(&r.route_namespace));
        view.gamma_mesh_routes
            .retain(|r| p.can_read(&r.route_namespace));
    }
    (
        StatusCode::OK,
        Json(json!({
            "gateway_enabled": true,
            "synced": pub_snap.synced && pub_snap.gateways_synced,
            "traffic_available": traffic_available,
            "gateway_routes": view.gateway_routes,
            "gamma_mesh_routes": view.gamma_mesh_routes,
        })),
    )
        .into_response()
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MatchBreakdownQuery {
    max_approximate_permille: Option<String>,
    max_fallback_permille: Option<String>,
    max_miss_permille: Option<String>,
}

fn parse_permille(raw: Option<&str>, name: &str) -> Result<Option<u16>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let val = raw
        .parse::<u16>()
        .ok()
        .filter(|&v| v <= mimic_core::mock::MAX_PERMILLE)
        .ok_or_else(|| format!("{name} must be an integer from 0 to 1000"))?;
    Ok(Some(val))
}

/// `GET /v1/workloads/{namespace}/{deployment}/match-breakdown` (`MCK-27`, #988).
async fn match_breakdown(
    State(Ui { store, .. }): State<Ui>,
    Path((namespace, deployment)): Path<(String, String)>,
    Query(query): Query<MatchBreakdownQuery>,
) -> Response {
    let thresholds = match (
        parse_permille(
            query.max_approximate_permille.as_deref(),
            "maxApproximatePermille",
        ),
        parse_permille(
            query.max_fallback_permille.as_deref(),
            "maxFallbackPermille",
        ),
        parse_permille(query.max_miss_permille.as_deref(), "maxMissPermille"),
    ) {
        (Ok(max_approximate_permille), Ok(max_fallback_permille), Ok(max_miss_permille)) => {
            mimic_core::mock::MatchThresholds {
                max_approximate_permille,
                max_fallback_permille,
                max_miss_permille,
            }
        }
        (Err(msg), _, _) | (_, Err(msg), _) | (_, _, Err(msg)) => return bad_request(&msg),
    };
    let pods = match store.match_breakdown(&namespace, &deployment).await {
        Ok(pods) => pods,
        Err(err) => return err.into_response(),
    };
    let (merged, truncated) = mimic_core::mock::merge_pod_breakdowns(pods);
    let report = match mimic_core::mock::evaluate_match_breakdown(merged, thresholds) {
        Ok(report) => report,
        Err(err) => return bad_request(&err.to_string()),
    };
    let mut value = report.to_json();
    if let Some(obj) = value.as_object_mut() {
        obj.insert("truncated".to_string(), json!(truncated));
    }
    Json(value).into_response()
}

struct Json(Value);

impl IntoResponse for Json {
    fn into_response(self) -> Response {
        let body = serde_json::to_vec(&self.0).unwrap_or_default();
        ([(header::CONTENT_TYPE, "application/json")], body).into_response()
    }
}

#[cfg(test)]
mod tests;
