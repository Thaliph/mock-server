//! `status.conditions` of the `MimicConfig`s (spec §7, §7.2): computed by `mesh::policy` from
//! each published snapshot and applied, by server-side apply with the field manager
//! `mimic-mesh`, when it differs from what the cluster holds. Both replicas do it, and each keeps
//! the `lastTransitionTime` that it reads (spec §7.16).
//!
//! The `status.parents[]` of the `HTTPRoute`s (spec §7.9 "Routes") is written differently: the
//! list is atomic and shared with the other controllers of the route, so it is a JSON merge patch
//! carrying the `resourceVersion` that was read, which keeps their entries and replaces mimic's.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use kube::api::{Api, ApiResource, DynamicObject, GroupVersionKind, Patch, PatchParams};
use mimic_core::gateway::attach::{is_mimic, plan_parents};
use mimic_core::mesh::input::Route;
#[cfg(test)]
use mimic_core::mesh::policy::Condition;
use mimic_core::mesh::policy::{ConfigStatus, statuses};
use mimic_core::mesh::route::{Compiled, ParentStatus, compile};
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::convert::Key;
use super::hub::Hub;
use crate::lenient::Lenient;
use crate::written::Written;

pub const FIELD_MANAGER: &str = "mimic-mesh";

/// A failed apply is tried again after this long without another change.
const RETRY: Duration = Duration::from_secs(30);

/// Forced: `status.conditions` belongs to this manager alone, so a conflict is no second owner
/// to respect.
pub fn apply_params() -> PatchParams {
    PatchParams::apply(FIELD_MANAGER).force()
}

pub type ApplyFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// Applies the status of a `MimicConfig`.
pub trait StatusSink: Send + Sync {
    fn apply<'a>(&'a self, namespace: &'a str, name: &'a str, body: &'a Value) -> ApplyFuture<'a>;
}

/// Server-side apply on the status subresource.
pub struct KubeSink {
    client: Arc<OnceCell<kube::Client>>,
}

impl KubeSink {
    /// `client` is set once the cluster client is available; applies fail until then.
    pub fn new(client: Arc<OnceCell<kube::Client>>) -> KubeSink {
        KubeSink { client }
    }
}

impl StatusSink for KubeSink {
    fn apply<'a>(&'a self, namespace: &'a str, name: &'a str, body: &'a Value) -> ApplyFuture<'a> {
        Box::pin(async move {
            let client = self.client.get().ok_or("no Kubernetes client yet")?;
            let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
                "mimic.platform.io",
                "v1alpha1",
                "MimicConfig",
            ));
            let api = Api::<Lenient<DynamicObject>>::namespaced_with(
                client.clone(),
                namespace,
                &resource,
            );
            api.patch_status(name, &apply_params(), &Patch::Apply(body))
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }
}

/// The conditions of one `MimicConfig`; `observed` are those of the cluster, whose
/// `lastTransitionTime` stays while the `status` does not change.
fn conditions(status: &ConfigStatus, generation: i64, observed: &[Value], now: &str) -> Vec<Value> {
    [
        ("Accepted", &status.accepted),
        ("ResolvedRefs", &status.resolved_refs),
    ]
    .into_iter()
    .map(|(kind, condition)| {
        let previous = observed.iter().find(|c| c["type"] == kind);
        condition.to_json(kind, generation, previous, now)
    })
    .collect()
}

/// The object applied for one `MimicConfig`.
fn body(name: &str, conditions: &[Value]) -> Value {
    json!({
        "apiVersion": "mimic.platform.io/v1alpha1",
        "kind": "MimicConfig",
        "metadata": {"name": name},
        "status": {"conditions": conditions},
    })
}

/// What the writer of the `MimicConfig`s remembers between two passes.
#[derive(Default)]
pub struct ConfigState {
    /// The `resourceVersion` an apply was computed from: the config is not decided again before the
    /// watch delivers another one.
    sent: BTreeMap<Key, String>,
    written: Written,
}

/// One pass over the published snapshot: applies the conditions that differ from the cluster's
/// (spec §7.4 "Mode applied", "Write only on change"). The same result waits
/// [`crate::written::HOLD`] (§7.16).
/// Returns when the next pass must run without another change.
pub async fn pass(
    hub: &Hub,
    state: &mut ConfigState,
    sink: &dyn StatusSink,
    now: &str,
) -> Option<Instant> {
    let published = hub.published();
    let statuses = statuses(&published.snapshot);
    state.sent.retain(|key, _| statuses.contains_key(key));
    state.written.retain(|key| statuses.contains_key(key));
    let mut again: Option<Instant> = None;
    let mut wake = |at: Instant| again = Some(again.map_or(at, |before| before.min(at)));
    for config in &published.snapshot.configs {
        let key = (config.namespace.clone(), config.name.clone());
        let (Some(status), Some(observed)) = (statuses.get(&key), hub.observed_config(&key)) else {
            continue;
        };
        // The snapshot or the watch is behind the other: the next publication decides.
        if observed.generation != config.generation
            || state.sent.get(&key) == Some(&observed.resource_version)
        {
            continue;
        }
        let conditions = conditions(status, config.generation, &observed.conditions, now);
        if conditions.iter().all(|c| observed.conditions.contains(c)) {
            continue;
        }
        let body = body(&key.1, &conditions);
        if let Some(due) = state.written.held(&key, &body["status"]) {
            wake(due);
            continue;
        }
        match sink.apply(&key.0, &key.1, &body).await {
            Ok(()) => {
                state.written.wrote(key.clone(), &body["status"]);
                state.sent.insert(key, observed.resource_version);
            }
            Err(error) => {
                wake(Instant::now() + RETRY);
                tracing::warn!(
                    namespace = key.0,
                    name = key.1,
                    error,
                    "MimicConfig status not applied"
                );
            }
        }
    }
    again
}

/// Applies the statuses for every publication and every config read, for ever.
pub async fn run(hub: Arc<Hub>, sink: Arc<dyn StatusSink>) {
    let mut published = hub.subscribe();
    let mut observed = hub.config_changes();
    let mut state = ConfigState::default();
    loop {
        let synced = published.borrow_and_update().synced;
        observed.borrow_and_update();
        let again = match synced {
            true => pass(&hub, &mut state, &*sink, &clock()).await,
            false => None,
        };
        tokio::select! {
            changed = published.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            changed = observed.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep_until(again.unwrap_or_else(Instant::now)), if again.is_some() => {}
        }
    }
}

/// The controller of the entries of `status.parents[]` of Service parents.
pub use mimic_core::mesh::route::CONTROLLER_NAME as MIMIC_CONTROLLER;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchError {
    /// `409`: the route changed since it was read.
    Conflict,
    Other(String),
}

pub type PatchFuture<'a> = Pin<Box<dyn Future<Output = Result<(), PatchError>> + Send + 'a>>;

/// Patches the status of an `HTTPRoute`.
pub trait RouteSink: Send + Sync {
    fn patch<'a>(&'a self, namespace: &'a str, name: &'a str, body: &'a Value) -> PatchFuture<'a>;
}

/// Merge patch on the status subresource of the route.
pub struct KubeRouteSink {
    client: Arc<OnceCell<kube::Client>>,
}

impl KubeRouteSink {
    /// `client` is set once the cluster client is available; patches fail until then.
    pub fn new(client: Arc<OnceCell<kube::Client>>) -> KubeRouteSink {
        KubeRouteSink { client }
    }
}

impl RouteSink for KubeRouteSink {
    fn patch<'a>(&'a self, namespace: &'a str, name: &'a str, body: &'a Value) -> PatchFuture<'a> {
        Box::pin(async move {
            let client = self
                .client
                .get()
                .ok_or_else(|| PatchError::Other("no Kubernetes client yet".into()))?;
            let resource = super::watch::gateway_api("v1", "HTTPRoute");
            let api = Api::<Lenient<DynamicObject>>::namespaced_with(
                client.clone(),
                namespace,
                &resource,
            );
            match api
                .patch_status(name, &route_patch_params(), &Patch::Merge(body))
                .await
            {
                Ok(_) => Ok(()),
                Err(kube::Error::Api(status)) if status.code == 409 => Err(PatchError::Conflict),
                Err(error) => Err(PatchError::Other(error.to_string())),
            }
        })
    }
}

/// A route's patch that failed is tried again after this long.
const ROUTE_RETRY: Duration = Duration::from_secs(30);

/// What to do with the status of one route.
pub use mimic_core::gateway::attach::RoutePlan as Plan;

/// What the writer remembers between two passes.
#[derive(Default)]
pub struct RouteState {
    /// The `resourceVersion` a patch was sent from, answered `ok` or `conflict`: the route is not
    /// decided again before the watch delivers another one, so a patch is never sent twice from
    /// the same read.
    sent: BTreeMap<Key, String>,
    /// The routes whose patch failed, and when each may be tried again; present for as long as
    /// the streak lasts (one WARN per streak).
    failing: BTreeMap<Key, Instant>,
    /// Mimic's entries of the last patch answered `ok`.
    written: Written,
}

/// Only `status.parents` is replaced, by a merge patch (the other controllers' entries are in the
/// list written back): the field manager is `mimic-mesh`.
pub fn route_patch_params() -> PatchParams {
    PatchParams {
        field_manager: Some(FIELD_MANAGER.to_string()),
        ..PatchParams::default()
    }
}

/// The merge patch: the `resourceVersion` read as precondition, and the new `status.parents`.
pub fn route_body(resource_version: &str, parents: &[Value]) -> Value {
    json!({
        "metadata": {"resourceVersion": resource_version},
        "status": {"parents": parents},
    })
}

/// A condition of mimic's entry; `previous` is the cluster's condition of the same type, whose
/// `lastTransitionTime` stays while the `status` does not change. `plan_parents` writes the
/// entries; the RTE-14 tests read one condition through this.
#[cfg(test)]
pub fn route_condition(
    kind: &str,
    c: &Condition,
    generation: i64,
    previous: Option<&Value>,
    now: &str,
) -> Value {
    c.to_json(kind, generation, previous, now)
}

/// Decides what to write for `route`, given the `status.parents` the cluster holds: the entries
/// of its Service parents (`gateway::attach::plan_parents`).
pub fn plan_route(
    route: &Route,
    compiled: &Compiled,
    gateway_parents: &[ParentStatus],
    observed: &[Value],
    now: &str,
) -> Plan {
    let mut entries: Vec<_> = compiled
        .parents
        .iter()
        .map(|p| (MIMIC_CONTROLLER, p))
        .collect();
    entries.extend(
        gateway_parents
            .iter()
            .map(|p| (mimic_core::gateway::CONTROLLER_NAME, p)),
    );
    plan_parents(route, &entries, observed, now)
}

/// One pass over the published snapshot: one patch at a time, for each route whose entries differ
/// from the cluster's. The same entries wait [`crate::written::HOLD`]. Returns when the next route
/// that failed or waits may be tried again.
pub async fn route_pass(
    hub: &Hub,
    state: &mut RouteState,
    sink: &dyn RouteSink,
    now: &str,
) -> Option<Instant> {
    let published = hub.published();
    let mut held: Option<Instant> = None;
    if published.gateway_crd == Some(true) && !published.gateways_synced {
        return state.failing.values().min().copied();
    }
    let snapshot = &published.snapshot;
    let keys: BTreeSet<Key> = snapshot
        .routes
        .iter()
        .map(|r| (r.namespace.clone(), r.name.clone()))
        .collect();
    state.sent.retain(|key, _| keys.contains(key));
    state.failing.retain(|key, _| keys.contains(key));
    state.written.retain(|key| keys.contains(key));
    for route in &snapshot.routes {
        let key = (route.namespace.clone(), route.name.clone());
        let Some(observed) = hub.observed_route(&key) else {
            continue;
        };
        // The snapshot or the watch is behind the other: the next publication decides.
        if observed.generation != route.generation
            || state.sent.get(&key) == Some(&observed.resource_version)
            || state
                .failing
                .get(&key)
                .is_some_and(|due| *due > Instant::now())
        {
            continue;
        }
        let compiled = compile(route, &snapshot.services, snapshot.grants.as_deref());
        let route_key = format!("{}/{}", route.namespace, route.name);
        let gateway_parents = published
            .attached
            .parents
            .get(&route_key)
            .map_or(&[][..], Vec::as_slice);
        let failed = match plan_route(route, &compiled, gateway_parents, &observed.parents, now) {
            Plan::Keep => {
                state.failing.remove(&key);
                continue;
            }
            Plan::TooMany => Some("status.parents would exceed 32 entries".to_string()),
            Plan::Write(parents) => {
                let ours: Value = parents.iter().filter(|e| is_mimic(e)).cloned().collect();
                if let Some(due) = state.written.held(&key, &ours) {
                    state.failing.remove(&key);
                    held = Some(held.map_or(due, |before| before.min(due)));
                    continue;
                }
                let body = route_body(&observed.resource_version, &parents);
                match sink.patch(&key.0, &key.1, &body).await {
                    Ok(()) => {
                        hub.count_route_status("ok");
                        state.written.wrote(key.clone(), &ours);
                        state.sent.insert(key.clone(), observed.resource_version);
                        state.failing.remove(&key);
                        None
                    }
                    Err(PatchError::Conflict) => {
                        hub.count_route_status("conflict");
                        state.sent.insert(key.clone(), observed.resource_version);
                        state.failing.remove(&key);
                        None
                    }
                    Err(PatchError::Other(error)) => Some(error),
                }
            }
        };
        if let Some(error) = failed {
            hub.count_route_status("error");
            let due = Instant::now() + ROUTE_RETRY;
            if state.failing.insert(key.clone(), due).is_none() {
                tracing::warn!(
                    route = format!("{}/{}", key.0, key.1),
                    error,
                    "httproute status failed"
                );
            }
        }
    }
    state.failing.values().copied().chain(held).min()
}

/// RFC 3339, in seconds, of now.
pub(crate) fn clock() -> String {
    let now = time::OffsetDateTime::now_utc();
    now.replace_nanosecond(0)
        .unwrap_or(now)
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Writes the statuses of the routes for every publication and every route read, for ever.
pub async fn run_routes(hub: Arc<Hub>, sink: Arc<dyn RouteSink>) {
    let mut published = hub.subscribe();
    let mut observed = hub.route_changes();
    let mut state = RouteState::default();
    loop {
        let current = published.borrow_and_update().clone();
        observed.borrow_and_update();
        let due =
            if current.synced && (current.gateway_crd != Some(true) || current.gateways_synced) {
                route_pass(&hub, &mut state, &*sink, &clock()).await
            } else {
                None
            };
        tokio::select! {
            changed = published.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            changed = observed.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = async {
                match due {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
    }
}
