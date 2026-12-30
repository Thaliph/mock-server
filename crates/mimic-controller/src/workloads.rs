//! Cache of the `MimicWorkload`s (spec §7.1), indexed by namespace and `spec.deployment`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use futures::StreamExt;
use kube::api::{ApiResource, DynamicObject, GroupVersionKind};
use kube::runtime::watcher::{Config, Event};
use mimic_core::Mode;
use mimic_core::discovery::paths::{MAX_PATHS, Paths};
use mimic_core::discovery::policy::{
    NAMESPACE_WILDCARD, NamespaceDiscoveryPolicy, evaluate_namespace_discovery, parse_rfc3339_utc,
};
use mimic_core::discovery::redact::{MAX_EXTRA_NAMES, Redactor};
use mimic_core::mock;
pub use mimic_core::mock::{Effective, MockSettings, TcpPolicy};
use mimic_core::proxy::tls::MAX_EXCLUDES;

use crate::lenient;

/// `(namespace, name, spec.deployment, spec.tls.exclude, spec.discovery.redact)` of a
/// `MimicWorkload`.
pub type Entry = (String, String, String, Vec<String>, Vec<String>);

/// A `MimicWorkload` and the `status.discovery` it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub namespace: String,
    pub name: String,
    pub deployment: String,
    pub status: Option<serde_json::Value>,
    /// The `status.mode` the cluster holds for it.
    pub mode_status: Option<serde_json::Value>,
    /// The `status.mock` the cluster holds for it.
    pub mock_status: Option<serde_json::Value>,
    /// `metadata.generation`; 0 until the cache holds one.
    pub generation: i64,
    /// `status.observedGeneration` the cluster holds for it.
    pub observed_generation: Option<i64>,
    /// `status.conditions` the cluster holds for it.
    pub conditions: Option<serde_json::Value>,
}

/// `metadata.generation`, `status.observedGeneration` and `status.conditions` of a
/// `MimicWorkload` (spec §7.4 "Mode applied").
#[derive(Debug, Clone, Default)]
struct Held {
    generation: i64,
    observed_generation: Option<i64>,
    conditions: Option<serde_json::Value>,
}

/// `spec.deployment`, `spec.tls.exclude` and `spec.discovery.redact` of a `MimicWorkload`.
type Settings = (String, Vec<String>, Vec<String>);

#[derive(Default)]
struct State {
    /// `(namespace, MimicWorkload name)` to its settings.
    items: BTreeMap<(String, String), Settings>,
    /// `(namespace, MimicWorkload name)` to the `status.discovery` the cluster holds for it.
    statuses: BTreeMap<(String, String), serde_json::Value>,
    /// `(namespace, MimicWorkload name)` to the `status.mode` the cluster holds for it.
    mode_statuses: BTreeMap<(String, String), serde_json::Value>,
    /// `(namespace, MimicWorkload name)` to the `status.mock` the cluster holds for it.
    mock_statuses: BTreeMap<(String, String), serde_json::Value>,
    /// `(namespace, MimicWorkload name)` to its generation and the condition status it holds.
    held: BTreeMap<(String, String), Held>,
    /// `(namespace, MimicWorkload name)` to its mock settings (absent: the defaults).
    mocks: BTreeMap<(String, String), MockSettings>,
    /// `(namespace, MimicWorkload name)` to `spec.mock.matchHeaders` (#989).
    match_headers: BTreeMap<(String, String), Vec<String>>,
    /// `(namespace, MimicWorkload name)` to `spec.vm.serviceAccountName` (#586).
    vm_sa: BTreeMap<(String, String), String>,
    /// `(namespace, MimicWorkload name)` to the valid entries of `spec.discovery.paths` and the
    /// number of the others (absent: none).
    paths: BTreeMap<(String, String), (Vec<String>, usize)>,
    /// `(namespace, MimicWorkload name)` for `spec.deployment: "*"` namespace discovery policies (#985).
    namespace_policies: BTreeMap<(String, String), NamespaceDiscoveryPolicy>,
    /// `(namespace, MimicWorkload name)` to `spec.discovery.until` (Unix epoch seconds) (#985).
    discovery_until: BTreeMap<(String, String), u64>,
    synced: bool,
}

pub struct WorkloadCache {
    state: RwLock<State>,
    /// Counts the changes that can change a mode (the mesh view carries it).
    changes: tokio::sync::watch::Sender<u64>,
}

impl Default for WorkloadCache {
    fn default() -> WorkloadCache {
        WorkloadCache {
            state: RwLock::default(),
            changes: tokio::sync::watch::channel(0).0,
        }
    }
}

impl WorkloadCache {
    pub fn new() -> WorkloadCache {
        WorkloadCache::default()
    }

    /// Ticks when a `MimicWorkload` is added, removed or changes what its deployment's mode
    /// is made of (not for a status).
    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn changed(&self) {
        self.changes.send_modify(|n| *n += 1);
    }

    /// Adds or updates a `MimicWorkload`.
    pub fn apply(
        &self,
        namespace: &str,
        name: &str,
        deployment: &str,
        exclude: Vec<String>,
        redact: Vec<String>,
    ) {
        let settings = (deployment.to_string(), exclude, redact);
        let key = (namespace.to_string(), name.to_string());
        let mut state = self.write();
        let same = state.items.get(&key) == Some(&settings);
        state.items.insert(key, settings);
        drop(state);
        if !same {
            self.changed();
        }
    }

    pub fn remove(&self, namespace: &str, name: &str) {
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        let existed = state.items.remove(&key).is_some();
        state.statuses.remove(&key);
        state.mode_statuses.remove(&key);
        state.mock_statuses.remove(&key);
        state.held.remove(&key);
        state.mocks.remove(&key);
        state.match_headers.remove(&key);
        state.vm_sa.remove(&key);
        state.paths.remove(&key);
        state.namespace_policies.remove(&key);
        state.discovery_until.remove(&key);
        drop(state);
        if existed {
            self.changed();
        }
    }

    /// Takes the whole content of `list` after a (re)list and marks the cache synced, in one step
    /// (MCK-22): a reader never sees a `MimicWorkload` without its mode.
    fn adopt(&self, list: WorkloadCache) {
        let mut state = list
            .state
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        state.synced = true;
        *self.write() = state;
        self.changed();
    }

    /// Replaces the whole content by workloads with the default mode and marks the cache synced.
    pub fn replace(&self, items: impl IntoIterator<Item = Entry>) {
        let mut state = self.write();
        state.items = items
            .into_iter()
            .map(|(ns, n, d, e, r)| ((ns, n), (d, e, r)))
            .collect();
        state.statuses.clear();
        state.mode_statuses.clear();
        state.mock_statuses.clear();
        state.held.clear();
        state.mocks.clear();
        state.match_headers.clear();
        state.vm_sa.clear();
        state.paths.clear();
        state.namespace_policies.clear();
        state.discovery_until.clear();
        state.synced = true;
        drop(state);
        self.changed();
    }

    /// Records the mock settings of a `MimicWorkload`.
    pub fn set_mock(&self, namespace: &str, name: &str, mock: MockSettings) {
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        if !state.items.contains_key(&key) {
            return;
        }
        let before = state.mocks.get(&key).cloned();
        if mock == MockSettings::default() {
            state.mocks.remove(&key);
        } else {
            state.mocks.insert(key.clone(), mock);
        }
        let changed = before.as_ref() != state.mocks.get(&key);
        drop(state);
        if changed {
            self.changed();
        }
    }

    /// Records `spec.mock.matchHeaders` of a `MimicWorkload` (#989).
    pub fn set_match_headers(&self, namespace: &str, name: &str, headers: Vec<String>) {
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        if !state.items.contains_key(&key) {
            return;
        }
        let before = state.match_headers.get(&key).cloned();
        if headers.is_empty() {
            state.match_headers.remove(&key);
        } else {
            state.match_headers.insert(key.clone(), headers);
        }
        let changed = before.as_ref() != state.match_headers.get(&key);
        drop(state);
        if changed {
            self.changed();
        }
    }

    /// Records `spec.vm.serviceAccountName` of a `MimicWorkload` (#586).
    pub fn set_vm(&self, namespace: &str, name: &str, service_account: Option<String>) {
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        if !state.items.contains_key(&key) {
            return;
        }
        let before = state.vm_sa.get(&key).cloned();
        match service_account {
            Some(sa) => {
                state.vm_sa.insert(key.clone(), sa);
            }
            None => {
                state.vm_sa.remove(&key);
            }
        }
        let changed = before.as_ref() != state.vm_sa.get(&key);
        drop(state);
        if changed {
            self.changed();
        }
    }

    /// Records the valid entries of `spec.discovery.paths` of a `MimicWorkload` (#986). The others
    /// are counted, and logged when the list changes.
    pub fn set_paths(&self, namespace: &str, name: &str, mut paths: Vec<String>) {
        let all = paths.len();
        paths.retain(|path| Paths::valid(path));
        let refused = all - paths.len();
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        if !state.items.contains_key(&key) {
            return;
        }
        let held = (paths, refused);
        if state.paths.get(&key).is_some_and(|before| *before == held) {
            return;
        }
        state.paths.insert(key, held);
        drop(state);
        if refused > 0 {
            tracing::warn!(namespace, name, refused, "discovery path refused");
        }
    }

    /// `spec.discovery.paths` of every `MimicWorkload` of `namespace` naming `deployment`: the
    /// sorted, deduplicated union of the valid entries, not cut.
    fn all_paths(&self, namespace: &str, deployment: &str) -> Vec<String> {
        let state = self.read();
        let items = state.items.iter();
        let items = items.filter(|((ns, _), (d, _, _))| ns == namespace && d == deployment);
        let union: BTreeSet<&String> = items
            .filter_map(|(key, _)| state.paths.get(key))
            .flat_map(|(paths, _)| paths)
            .collect();
        union.into_iter().cloned().collect()
    }

    /// The declared paths of a deployment, cut to the first [`MAX_PATHS`]. The webhook, the egress
    /// pull and the store use this same list, so that a sidecar and the store put a path at one
    /// place.
    pub fn paths(&self, namespace: &str, deployment: &str) -> Vec<String> {
        let mut union = self.all_paths(namespace, deployment);
        union.truncate(MAX_PATHS);
        union
    }

    /// [`WorkloadCache::paths`] for the variable of a pod: a cut list is logged.
    pub fn paths_of_pod(&self, namespace: &str, deployment: &str) -> Vec<String> {
        let mut union = self.all_paths(namespace, deployment);
        if union.len() > MAX_PATHS {
            tracing::warn!(
                namespace,
                deployment,
                entries = union.len(),
                kept = MAX_PATHS,
                "discovery paths truncated"
            );
            union.truncate(MAX_PATHS);
        }
        union
    }

    /// Records a namespace discovery policy (`spec.deployment: "*"`) (#985).
    pub fn set_namespace_policy(
        &self,
        namespace: &str,
        name: &str,
        policy: NamespaceDiscoveryPolicy,
    ) {
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        if !state.items.contains_key(&key) {
            return;
        }
        let before = state.namespace_policies.get(&key).cloned();
        state.namespace_policies.insert(key.clone(), policy);
        let changed = before.as_ref() != state.namespace_policies.get(&key);
        drop(state);
        if changed {
            self.changed();
        }
    }

    /// Records `spec.discovery.until` (Unix epoch seconds) of a concrete `MimicWorkload` (#985).
    pub fn set_discovery_until(&self, namespace: &str, name: &str, until: Option<u64>) {
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        if !state.items.contains_key(&key) {
            return;
        }
        let before = state.discovery_until.get(&key).copied();
        match until {
            Some(ts) => {
                state.discovery_until.insert(key.clone(), ts);
            }
            None => {
                state.discovery_until.remove(&key);
            }
        }
        let changed = before != state.discovery_until.get(&key).copied();
        drop(state);
        if changed {
            self.changed();
        }
    }

    /// The `spec.deployment` of each concrete `MimicWorkload` of the namespace (`"*"` excluded).
    pub fn deployments(&self, namespace: &str) -> BTreeSet<String> {
        let state = self.read();
        state
            .items
            .iter()
            .filter(|(key, (d, _, _))| key.0 == namespace && d != NAMESPACE_WILDCARD)
            .map(|(_, (d, _, _))| d.clone())
            .collect()
    }

    /// Whether any `MimicWorkload` in `namespace` for `deployment` has `spec.vm`.
    pub fn has_vm(&self, namespace: &str, deployment: &str) -> bool {
        let state = self.read();
        state.items.iter().any(|(key, (d, _, _))| {
            key.0 == namespace && d == deployment && state.vm_sa.contains_key(key)
        })
    }

    /// Whether a `MimicWorkload` in `namespace` for `deployment` allows VM `service_account`.
    pub fn allows_vm(&self, namespace: &str, deployment: &str, service_account: &str) -> bool {
        let state = self.read();
        state.items.iter().any(|(key, (d, _, _))| {
            key.0 == namespace
                && d == deployment
                && state.vm_sa.get(key).is_some_and(|sa| sa == service_account)
        })
    }

    /// The effective mode of `deployment` in `namespace` (spec §7): `mock` when any of its
    /// `MimicWorkload`s says so, with the latency factor of the first of them in name order and
    /// the union of their passthrough lists. Falls back to namespace discovery policy (`"*"`)
    /// when no concrete `MimicWorkload` names `deployment` (#985).
    pub fn effective(&self, namespace: &str, deployment: &str) -> Effective {
        self.effective_with_deadline(namespace, deployment).0
    }

    /// Effective mode and optional discovery deadline (Unix epoch seconds) at the current wall
    /// clock time (spec §7, §7.7, #985).
    pub fn effective_with_deadline(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> (Effective, Option<u64>) {
        self.effective_at(namespace, deployment, now_secs())
    }

    /// Effective mode and optional discovery deadline at Unix epoch second `now`.
    pub fn effective_at(
        &self,
        namespace: &str,
        deployment: &str,
        now: u64,
    ) -> (Effective, Option<u64>) {
        let state = self.read();
        let default = MockSettings::default();
        // `items` is sorted by `(namespace, name)`, so the settings come in name order.
        let concrete: Vec<_> = state
            .items
            .iter()
            .filter(|(key, (d, _, _))| {
                key.0 == namespace && d == deployment && d != NAMESPACE_WILDCARD
            })
            .collect();
        if !concrete.is_empty() {
            let mut eff = mock::effective(
                concrete
                    .iter()
                    .map(|(key, _)| state.mocks.get(*key).unwrap_or(&default)),
            );
            if eff.mock || !eff.discovery {
                return (eff, None);
            }
            let mut unbounded = false;
            let mut earliest: Option<u64> = None;
            let mut any_active = false;
            for (key, _) in &concrete {
                let settings = state.mocks.get(*key).unwrap_or(&default);
                if !settings.discovery {
                    continue;
                }
                match state.discovery_until.get(*key).copied() {
                    None => {
                        unbounded = true;
                        any_active = true;
                    }
                    Some(until) if now < until => {
                        any_active = true;
                        earliest = Some(earliest.map_or(until, |c| c.min(until)));
                    }
                    Some(_) => {}
                }
            }
            if !any_active {
                eff.discovery = false;
                return (eff, None);
            }
            return (eff, (!unbounded).then_some(earliest).flatten());
        }
        let policies: Vec<_> = state
            .namespace_policies
            .iter()
            .filter(|((ns, _), _)| ns == namespace)
            .map(|(_, policy)| policy)
            .collect();
        let evaluated = evaluate_namespace_discovery(&policies, deployment, now);
        if evaluated.discovery {
            let mut eff = mock::effective(std::iter::empty());
            eff.discovery = true;
            (eff, evaluated.until)
        } else {
            (mock::effective(std::iter::empty()), None)
        }
    }

    /// Records the `status.discovery` the cluster holds for a `MimicWorkload`.
    pub fn set_status(&self, namespace: &str, name: &str, status: Option<serde_json::Value>) {
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        if !state.items.contains_key(&key) {
            return;
        }
        match status {
            Some(status) => state.statuses.insert(key, status),
            None => state.statuses.remove(&key),
        };
    }

    /// Records the `status.mode` the cluster holds for a `MimicWorkload`.
    pub fn set_mode_status(&self, namespace: &str, name: &str, status: Option<serde_json::Value>) {
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        if !state.items.contains_key(&key) {
            return;
        }
        match status {
            Some(status) => state.mode_statuses.insert(key, status),
            None => state.mode_statuses.remove(&key),
        };
    }

    /// Records the `status.mock` the cluster holds for a `MimicWorkload`.
    pub fn set_mock_status(&self, namespace: &str, name: &str, status: Option<serde_json::Value>) {
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        if !state.items.contains_key(&key) {
            return;
        }
        match status {
            Some(status) => state.mock_statuses.insert(key, status),
            None => state.mock_statuses.remove(&key),
        };
    }

    /// Records the generation of a `MimicWorkload` and the `status.observedGeneration` and
    /// `status.conditions` the cluster holds for it.
    pub fn set_held(
        &self,
        namespace: &str,
        name: &str,
        generation: i64,
        observed_generation: Option<i64>,
        conditions: Option<serde_json::Value>,
    ) {
        let mut state = self.write();
        let key = (namespace.to_string(), name.to_string());
        if !state.items.contains_key(&key) {
            return;
        }
        let held = Held {
            generation,
            observed_generation,
            conditions,
        };
        state.held.insert(key, held);
    }

    /// Every concrete `MimicWorkload` with the status it holds, sorted by namespace then name (`"*"` excluded).
    pub fn targets(&self) -> Vec<Target> {
        let state = self.read();
        state
            .items
            .iter()
            .filter(|(_, (deployment, _, _))| deployment != NAMESPACE_WILDCARD)
            .map(|(key, (deployment, _, _))| {
                let held = state.held.get(key).cloned().unwrap_or_default();
                Target {
                    namespace: key.0.clone(),
                    name: key.1.clone(),
                    deployment: deployment.clone(),
                    status: state.statuses.get(key).cloned(),
                    mode_status: state.mode_statuses.get(key).cloned(),
                    mock_status: state.mock_statuses.get(key).cloned(),
                    generation: held.generation,
                    observed_generation: held.observed_generation,
                    conditions: held.conditions,
                }
            })
            .collect()
    }

    pub fn is_synced(&self) -> bool {
        self.read().synced
    }

    /// Whether a concrete `MimicWorkload` of `namespace` has `spec.deployment` equal to `deployment`.
    pub fn has(&self, namespace: &str, deployment: &str) -> bool {
        if deployment == NAMESPACE_WILDCARD {
            return false;
        }
        self.read()
            .items
            .iter()
            .any(|((ns, _), (d, _, _))| ns == namespace && d == deployment)
    }

    /// `spec.tls.exclude` of every `MimicWorkload` of `namespace` naming `deployment`: the
    /// sorted, deduplicated union (spec §5), cut to the sidecar's limit of
    /// [`MAX_EXCLUDES`] entries: a longer list would make it exit.
    pub fn exclude(&self, namespace: &str, deployment: &str) -> Vec<String> {
        let mut union = self.union(namespace, deployment, |(_, exclude, _)| exclude);
        if union.len() > MAX_EXCLUDES {
            tracing::warn!(
                namespace,
                deployment,
                entries = union.len(),
                kept = MAX_EXCLUDES,
                "tls exclude truncated"
            );
            union.truncate(MAX_EXCLUDES);
        }
        union
    }

    /// `spec.discovery.redact` of every `MimicWorkload` of `namespace` naming `deployment`: the
    /// sorted, deduplicated union, lower-cased (spec §7): the CRD accepts any case, the sidecar
    /// compares names in lower case.
    pub fn redact(&self, namespace: &str, deployment: &str) -> Vec<String> {
        self.union(namespace, deployment, |(_, _, redact)| redact)
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// [`WorkloadCache::redact`] for the variable of a pod (#890): cut to the sidecar's limit of
    /// [`MAX_EXTRA_NAMES`], because a longer list would make it exit. A push is redacted again with
    /// the whole union before it is stored.
    pub fn redact_of_pod(&self, namespace: &str, deployment: &str) -> Vec<String> {
        let mut union = self.redact(namespace, deployment);
        if union.len() > MAX_EXTRA_NAMES {
            tracing::warn!(
                namespace,
                deployment,
                entries = union.len(),
                kept = MAX_EXTRA_NAMES,
                "discovery redact truncated"
            );
            union.truncate(MAX_EXTRA_NAMES);
        }
        union
    }

    /// `spec.mock.matchHeaders` of every `MimicWorkload` of `namespace` naming `deployment`:
    /// lower-cased, validated, sanitized against built-in secret rules and `spec.discovery.redact`,
    /// sorted, deduplicated and capped at [`mock::MAX_MATCH_HEADERS`] (#989).
    pub fn match_headers(&self, namespace: &str, deployment: &str) -> Vec<String> {
        let redact = self.redact(namespace, deployment);
        let redactor = Redactor::new(redact.iter().map(String::as_str));
        let state = self.read();
        let raw: Vec<String> = state
            .items
            .iter()
            .filter(|((ns, _), (d, _, _))| ns == namespace && d == deployment)
            .filter_map(|(key, _)| state.match_headers.get(key))
            .flatten()
            .cloned()
            .collect();
        drop(state);
        mock::sanitize_match_headers(raw.iter().map(String::as_str), &redactor)
    }

    /// The [`Redactor`] of `deployment` in `namespace`, combining `spec.discovery.redact` with
    /// sanitized `spec.mock.matchHeaders` (#989).
    pub fn redactor(&self, namespace: &str, deployment: &str) -> Redactor {
        let redact = self.redact(namespace, deployment);
        let match_headers = self.match_headers(namespace, deployment);
        Redactor::new(redact.iter().map(String::as_str))
            .with_allowed_outbound_headers(match_headers.iter().map(String::as_str))
    }

    /// The lists that only the webhook gives to a pod, for an external sidecar (spec §7.7, #887):
    /// `spec.mock.passthrough`, `spec.tls.exclude` and `spec.discovery.redact`, then
    /// `spec.discovery.paths`, none of them cut.
    pub fn lists(&self, namespace: &str, deployment: &str) -> [Vec<String>; 4] {
        let state = self.read();
        let passthrough: BTreeSet<&String> = state
            .items
            .iter()
            .filter(|((ns, _), (d, _, _))| ns == namespace && d == deployment)
            .filter_map(|(key, _)| state.mocks.get(key))
            .flat_map(|mock| &mock.passthrough)
            .collect();
        let passthrough = passthrough.into_iter().cloned().collect();
        drop(state);
        [
            passthrough,
            self.union(namespace, deployment, |(_, exclude, _)| exclude),
            self.redact(namespace, deployment),
            self.all_paths(namespace, deployment),
        ]
    }

    fn union(
        &self,
        namespace: &str,
        deployment: &str,
        field: fn(&Settings) -> &Vec<String>,
    ) -> Vec<String> {
        let state = self.read();
        let union: BTreeSet<&String> = state
            .items
            .iter()
            .filter(|((ns, _), (d, _, _))| ns == namespace && d == deployment)
            .flat_map(|(_, settings)| field(settings))
            .collect();
        union.into_iter().cloned().collect()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub fn synced_with(items: &[(&str, &str, &str)]) -> WorkloadCache {
        let items: Vec<_> = items
            .iter()
            .map(|(a, b, c)| (*a, *b, *c, &[][..]))
            .collect();
        WorkloadCache::synced_with_exclude(&items)
    }

    #[cfg(test)]
    pub fn synced_with_exclude(items: &[(&str, &str, &str, &[&str])]) -> WorkloadCache {
        let items: Vec<_> = items
            .iter()
            .map(|(a, b, c, e)| (*a, *b, *c, *e, &[][..]))
            .collect();
        WorkloadCache::synced_with_settings(&items)
    }

    #[cfg(test)]
    pub fn synced_with_settings(items: &[TestWorkload]) -> WorkloadCache {
        let owned = |list: &[&str]| list.iter().map(|x| x.to_string()).collect();
        let cache = WorkloadCache::new();
        cache.replace(items.iter().map(|(a, b, c, e, r)| {
            (
                a.to_string(),
                b.to_string(),
                c.to_string(),
                owned(e),
                owned(r),
            )
        }));
        cache
    }
}

/// `(namespace, name, deployment, exclude, redact)` of a test workload.
#[cfg(test)]
pub type TestWorkload<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], &'a [&'a str]);

/// The client of the cluster, waited for as long as it takes (outside a cluster it never comes).
pub async fn client() -> kube::Client {
    loop {
        match kube::Client::try_default().await {
            Ok(client) => return client,
            Err(e) => {
                tracing::warn!(error = %e, "no Kubernetes client yet");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

/// Keeps `cache` in line with the `MimicWorkload`s of the cluster, for ever. As long as it is
/// unsynced, `/inject/workload` fails closed and the controller is not ready.
pub async fn watch(client: kube::Client, cache: Arc<WorkloadCache>) {
    let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
        "mimic.platform.io",
        "v1alpha1",
        "MimicWorkload",
    ));
    let mut events = std::pin::pin!(lenient::watch(client, &resource, Config::default()));
    let mut listing = WorkloadCache::new();
    while let Some(event) = events.next().await {
        match event {
            Ok(event) => on_event(&cache, &mut listing, event),
            Err(e) => tracing::warn!(error = %e, "MimicWorkload watch error"),
        }
    }
}

/// Applies one event to `cache`. `listing` holds what a list under way gave so far: it takes the
/// place of the content in one step at its end.
fn on_event(cache: &WorkloadCache, listing: &mut WorkloadCache, event: Event<DynamicObject>) {
    match event {
        Event::Init => *listing = WorkloadCache::new(),
        Event::InitApply(object) => apply(listing, &object, vm_of(&object)),
        Event::InitDone => {
            cache.adopt(std::mem::take(listing));
            tracing::info!("MimicWorkload cache synced");
        }
        Event::Apply(object) => apply(cache, &object, vm_of(&object)),
        Event::Delete(object) => remove(cache, &object),
    }
}

fn remove(cache: &WorkloadCache, object: &DynamicObject) {
    if let (Some(ns), Some(name)) = (&object.metadata.namespace, &object.metadata.name) {
        cache.remove(ns, name);
    }
}

/// `status.discovery` of a `MimicWorkload`, as the cluster holds it.
fn held_status(object: &DynamicObject) -> Option<serde_json::Value> {
    object.data.get("status")?.get("discovery").cloned()
}

/// `status.mode` of a `MimicWorkload`, as the cluster holds it.
fn held_mode(object: &DynamicObject) -> Option<serde_json::Value> {
    object.data.get("status")?.get("mode").cloned()
}

/// `status.mock` of a `MimicWorkload`, as the cluster holds it.
fn held_mock(object: &DynamicObject) -> Option<serde_json::Value> {
    object.data.get("status")?.get("mock").cloned()
}

/// `metadata.generation`, `status.observedGeneration` and `status.conditions` of a
/// `MimicWorkload`, as the cluster holds them.
fn held_of(object: &DynamicObject) -> (i64, Option<i64>, Option<serde_json::Value>) {
    let status = object.data.get("status");
    (
        object.metadata.generation.unwrap_or(0),
        status
            .and_then(|s| s.get("observedGeneration"))
            .and_then(serde_json::Value::as_i64),
        status.and_then(|s| s.get("conditions")).cloned(),
    )
}

/// `spec.mode` and `spec.mock` of a `MimicWorkload`; what the CRD would refuse, and a missing mode, read as
/// the default (`none`, factor 1, `relay`, `strict`, spec §7).
pub fn mock_of(object: &DynamicObject) -> MockSettings {
    let Some(spec) = object.data.get("spec") else {
        return MockSettings::default();
    };
    let wildcard = spec.get("deployment").and_then(|d| d.as_str()) == Some(NAMESPACE_WILDCARD);
    let mock = spec.get("mock");
    let mode = spec.get("mode").and_then(|m| m.as_str());
    MockSettings {
        mock: !wildcard && mode == Some("mock"),
        discovery: mode == Some("discovery"),
        factor: mock
            .and_then(|m| m.get("latencyFactor"))
            .and_then(|f| f.as_f64())
            .and_then(hundredths)
            .unwrap_or(100),
        passthrough: mock
            .and_then(|m| m.get("passthrough"))
            .and_then(|list| list.as_array())
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.as_str().map(str::to_string))
            .collect(),
        tcp: mock
            .and_then(|m| m.get("tcp"))
            .and_then(|t| t.as_str())
            .and_then(|t| t.parse::<TcpPolicy>().ok())
            .unwrap_or_default(),
        matching: mock
            .and_then(|m| m.get("match"))
            .and_then(|m| m.as_str())
            .and_then(|m| m.parse::<mock::MatchPolicy>().ok())
            .unwrap_or_default(),
        asset: mock
            .and_then(|m| m.get("asset"))
            .and_then(|a| a.as_str())
            .filter(|digest| mock::valid_asset_digest(digest))
            .map(str::to_string),
        asset_import: mock
            .and_then(|m| m.get("assetImport"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Parses `spec.discovery.until` (UTC RFC 3339) into Unix epoch seconds.
pub fn discovery_until_of(object: &DynamicObject) -> Option<u64> {
    object
        .data
        .get("spec")?
        .get("discovery")?
        .get("until")?
        .as_str()
        .and_then(parse_rfc3339_utc)
}

/// Reads `spec.discovery.excludeDeployments` (bounded to 256 valid DNS-1123 subdomains).
pub fn exclude_deployments_of(object: &DynamicObject) -> Vec<String> {
    object
        .data
        .get("spec")
        .and_then(|s| s.get("discovery"))
        .and_then(|d| d.get("excludeDeployments"))
        .and_then(|list| list.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .filter(|name| valid_subdomain(name))
        .take(mimic_core::discovery::policy::MAX_EXCLUDE_DEPLOYMENTS)
        .map(str::to_string)
        .collect()
}

/// `factor` (0 to 100) in hundredths, rounded half up on its shortest decimal form, so that
/// `1.005` gives 101 whatever its binary value.
fn hundredths(factor: f64) -> Option<u32> {
    if !(0.0..=100.0).contains(&factor) {
        return None;
    }
    let text = factor.to_string();
    let (whole, frac) = text.split_once('.').unwrap_or((&text, ""));
    let digit = |at: usize| frac.as_bytes().get(at).map_or(0, |d| u32::from(d - b'0'));
    let rounded = u32::from(digit(2) >= 5);
    Some(whole.parse::<u32>().ok()? * 100 + digit(0) * 10 + digit(1) + rounded)
}

/// `spec.mock.matchHeaders` of a `MimicWorkload` (#989).
pub fn match_headers_of(object: &DynamicObject) -> Vec<String> {
    strings_of(object, "mock", "matchHeaders")
}

/// The strings of the list `spec.<section>.<field>`.
fn strings_of(object: &DynamicObject, section: &str, field: &str) -> Vec<String> {
    object
        .data
        .get("spec")
        .and_then(|spec| spec.get(section))
        .and_then(|section| section.get(field))
        .and_then(|list| list.as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().map(str::to_string))
        .collect()
}

/// Puts one object in the cache, with the service account `vm` of its VM instances.
pub fn apply(cache: &WorkloadCache, object: &DynamicObject, vm: Option<String>) {
    let Some((ns, name, deployment, exclude, redact)) = entry(object) else {
        return remove(cache, object);
    };
    cache.apply(&ns, &name, &deployment, exclude, redact);
    cache.set_status(&ns, &name, held_status(object));
    cache.set_mode_status(&ns, &name, held_mode(object));
    cache.set_mock_status(&ns, &name, held_mock(object));
    let (generation, observed, conditions) = held_of(object);
    cache.set_held(&ns, &name, generation, observed, conditions);
    let mock = mock_of(object);
    let until = discovery_until_of(object);
    cache.set_mock(&ns, &name, mock.clone());
    cache.set_match_headers(&ns, &name, match_headers_of(object));
    cache.set_vm(&ns, &name, vm);
    cache.set_paths(&ns, &name, strings_of(object, "discovery", "paths"));
    if deployment == NAMESPACE_WILDCARD {
        let mode = if mock.discovery {
            Mode::Discovery
        } else {
            Mode::None
        };
        cache.set_namespace_policy(
            &ns,
            &name,
            NamespaceDiscoveryPolicy {
                mode,
                until,
                exclude_deployments: exclude_deployments_of(object),
            },
        );
        cache.set_discovery_until(&ns, &name, None);
    } else {
        cache.set_discovery_until(&ns, &name, until);
    }
}

/// `spec.vm.serviceAccountName` of a `MimicWorkload`, validated as a DNS-1123 subdomain.
pub fn vm_of(object: &DynamicObject) -> Option<String> {
    let sa = object
        .data
        .get("spec")?
        .get("vm")?
        .get("serviceAccountName")?
        .as_str()?;
    valid_subdomain(sa).then(|| sa.to_string())
}

pub fn valid_subdomain(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|label| {
            let b = label.as_bytes();
            let edge = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
            !b.is_empty()
                && b.len() <= 63
                && edge(b[0])
                && edge(b[b.len() - 1])
                && b.iter().all(|&c| edge(c) || c == b'-')
        })
}

pub fn entry(object: &DynamicObject) -> Option<Entry> {
    let spec = object.data.get("spec")?;
    let deployment = spec.get("deployment")?.as_str()?;
    Some((
        object.metadata.namespace.clone()?,
        object.metadata.name.clone()?,
        deployment.to_string(),
        strings_of(object, "tls", "exclude"),
        strings_of(object, "discovery", "redact"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inj_08_cache_is_keyed_by_namespace_and_spec_deployment() {
        let cache = WorkloadCache::new();
        assert!(!cache.is_synced());
        cache.replace([("shop".into(), "w1".into(), "api".into(), vec![], vec![])]);
        assert!(cache.is_synced());
        assert!(cache.has("shop", "api"));
        assert!(!cache.has("shop", "web"));
        assert!(!cache.has("other", "api"));
    }

    #[test]
    fn inj_08_cache_keeps_a_deployment_selected_while_one_workload_names_it() {
        let cache = WorkloadCache::synced_with(&[("shop", "w1", "api"), ("shop", "w2", "api")]);
        cache.remove("shop", "w1");
        assert!(cache.has("shop", "api"));
        cache.remove("shop", "w2");
        assert!(!cache.has("shop", "api"));
        cache.apply("shop", "w3", "web", vec![], vec![]);
        assert!(cache.has("shop", "web"));
        cache.apply("shop", "w3", "api", vec![], vec![]);
        assert!(!cache.has("shop", "web") && cache.has("shop", "api"));
    }

    #[test]
    fn inj_08_cache_replace_drops_vanished_workloads() {
        let cache = WorkloadCache::synced_with(&[("shop", "w1", "api")]);
        cache.replace([("shop".into(), "w2".into(), "web".into(), vec![], vec![])]);
        assert!(!cache.has("shop", "api") && cache.has("shop", "web"));
    }

    #[test]
    fn tls_12_exclusions_are_the_sorted_deduplicated_union_per_deployment() {
        let cache = WorkloadCache::synced_with_exclude(&[
            ("shop", "w1", "api", &["b.test", "a.test"]),
            ("shop", "w2", "api", &["b.test", "*.c.test"]),
            ("shop", "w3", "web", &["web.test"]),
            ("other", "w4", "api", &["other.test"]),
        ]);
        assert_eq!(
            cache.exclude("shop", "api"),
            ["*.c.test", "a.test", "b.test"]
        );
        assert_eq!(cache.exclude("shop", "web"), ["web.test"]);
        assert!(cache.exclude("shop", "none").is_empty());
        cache.remove("shop", "w2");
        assert_eq!(cache.exclude("shop", "api"), ["a.test", "b.test"]);
    }

    #[test]
    fn tls_28_the_exclusion_union_is_cut_to_256_entries_in_sorted_order() {
        let names: Vec<Vec<String>> = (0..3)
            .map(|w| {
                (0..100)
                    .map(|i| format!("h{:03}.test", w * 100 + i))
                    .collect()
            })
            .collect();
        let cache = WorkloadCache::new();
        for (i, list) in names.iter().enumerate() {
            cache.apply("shop", &format!("w{i}"), "api", list.clone(), vec![]);
        }
        let union = cache.exclude("shop", "api");
        assert_eq!(union.len(), 256);
        assert_eq!(union[0], "h000.test");
        assert_eq!(union[255], "h255.test");
    }

    #[test]
    fn dsc_20_redactions_are_the_sorted_deduplicated_union_per_deployment() {
        let cache = WorkloadCache::synced_with_settings(&[
            ("shop", "w1", "api", &[], &["x-tenant-key", "pin"]),
            ("shop", "w2", "api", &["a.test"], &["pin", "badge"]),
            ("shop", "w3", "web", &[], &["web-key"]),
            ("other", "w4", "api", &[], &["other-key"]),
        ]);
        assert_eq!(
            cache.redact("shop", "api"),
            ["badge", "pin", "x-tenant-key"]
        );
        assert_eq!(cache.exclude("shop", "api"), ["a.test"]);
        assert_eq!(cache.redact("shop", "web"), ["web-key"]);
        assert!(cache.redact("shop", "none").is_empty());
        cache.remove("shop", "w2");
        assert_eq!(cache.redact("shop", "api"), ["pin", "x-tenant-key"]);
    }

    #[test]
    fn dsc_20_redactions_are_lower_cased() {
        let cache = WorkloadCache::synced_with_settings(&[
            ("shop", "w1", "api", &[], &["X-Tenant-Key", "Pin"]),
            ("shop", "w2", "api", &[], &["pin", "BADGE"]),
        ]);
        assert_eq!(
            cache.redact("shop", "api"),
            ["badge", "pin", "x-tenant-key"]
        );
    }

    #[test]
    fn dsc_24_the_names_that_redact_a_push_again_are_never_cut() {
        let cache = WorkloadCache::new();
        let names = (0..1025).map(|i| format!("n{i:04}")).collect();
        cache.apply("shop", "w1", "api", vec![], names);
        assert_eq!(cache.redact("shop", "api").len(), 1025);
    }

    #[test]
    fn pth_06_paths_are_the_sorted_union_of_the_valid_entries() {
        let cache = WorkloadCache::new();
        let object = |name: &str, deployment: &str, paths: serde_json::Value| {
            serde_json::from_value::<DynamicObject>(serde_json::json!({
                "apiVersion": "mimic.platform.io/v1alpha1",
                "kind": "MimicWorkload",
                "metadata": {"name": name, "namespace": "shop"},
                "spec": {"deployment": deployment, "discovery": {"paths": paths}},
            }))
            .unwrap()
        };
        let set = |name, deployment, paths| apply(&cache, &object(name, deployment, paths), None);
        set("w1", "api", serde_json::json!(["/search", "/p/{sku}"]));
        set(
            "w2",
            "api",
            serde_json::json!(["/a", "/search", "no path", 7]),
        );
        set("w3", "other", serde_json::json!(["/not-mine"]));
        assert_eq!(cache.paths("shop", "api"), ["/a", "/p/{sku}", "/search"]);
        assert!(cache.paths("elsewhere", "api").is_empty());
        let many: Vec<String> = (0..64).map(|i| format!("/m{i:02}")).collect();
        set("w1", "api", serde_json::json!(many));
        let paths = cache.paths("shop", "api");
        assert_eq!((paths.len(), paths[0].as_str()), (MAX_PATHS, "/a"));
        assert_eq!(cache.paths_of_pod("shop", "api"), paths);
        assert_eq!(cache.lists("shop", "api")[3].len(), 66);
        remove(&cache, &object("w1", "api", serde_json::json!([])));
        set("w2", "api", serde_json::json!([]));
        assert!(cache.paths("shop", "api").is_empty());
    }

    #[test]
    fn dsc_20_entry_reads_spec_discovery_redact() {
        let object: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "mimic.platform.io/v1alpha1", "kind": "MimicWorkload",
            "metadata": {"name": "w", "namespace": "shop"},
            "spec": {"deployment": "api", "discovery": {"redact": ["pin", 7, "x-tenant-key"]}},
        }))
        .unwrap();
        let (_, _, _, exclude, redact) = entry(&object).unwrap();
        assert!(exclude.is_empty());
        assert_eq!(redact, ["pin", "x-tenant-key"]);
    }

    #[test]
    fn tls_12_entry_reads_spec_tls_exclude() {
        let object: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "mimic.platform.io/v1alpha1", "kind": "MimicWorkload",
            "metadata": {"name": "w", "namespace": "shop"},
            "spec": {"deployment": "api", "tls": {"exclude": ["a.test", 7, "b.test"]}},
        }))
        .unwrap();
        let (ns, name, deployment, exclude, _) = entry(&object).unwrap();
        assert_eq!(
            (ns.as_str(), name.as_str(), deployment.as_str()),
            ("shop", "w", "api")
        );
        assert_eq!(exclude, ["a.test", "b.test"]);
    }

    /// A `MimicWorkload` in `mock` (`on`) or in `discovery`.
    fn mock(on: bool, factor: u32, passthrough: &[&str]) -> MockSettings {
        MockSettings {
            mock: on,
            discovery: !on,
            factor,
            passthrough: passthrough.iter().map(|p| p.to_string()).collect(),
            tcp: TcpPolicy::Relay,
            matching: mock::MatchPolicy::Strict,
            asset: None,
            asset_import: false,
        }
    }

    #[test]
    fn non_06_no_workload_gives_none_and_a_discovery_one_gives_discovery() {
        let cache = WorkloadCache::synced_with(&[("shop", "w1", "api")]);
        let none = cache.effective("shop", "web");
        assert_eq!(
            (none.mode().as_str(), none.factor_text()),
            ("none", "1".into())
        );
        assert!(none.passthrough.is_empty());
        // A workload that says nothing about its mode is `none` as well.
        assert_eq!(cache.effective("shop", "api").mode().as_str(), "none");
        cache.set_mock("shop", "w1", mock(false, 100, &[]));
        let found = cache.effective("shop", "api");
        assert_eq!(found.mode().as_str(), "discovery");
        assert_eq!(found.factor, 100);
    }

    #[test]
    fn non_06_mock_of_reads_none_discovery_and_mock_and_a_stored_discovery_stays() {
        let object = |spec: serde_json::Value| -> DynamicObject {
            serde_json::from_value(serde_json::json!({
                "apiVersion": "mimic.platform.io/v1alpha1", "kind": "MimicWorkload",
                "metadata": {"name": "w", "namespace": "shop"}, "spec": spec,
            }))
            .unwrap()
        };
        let mode_of = |spec| {
            let cache = WorkloadCache::synced_with(&[("shop", "w", "api")]);
            cache.set_mock("shop", "w", mock_of(&object(spec)));
            cache.effective("shop", "api").mode().as_str()
        };
        // What an object created before M0 holds: the default the API server persisted.
        assert_eq!(
            mode_of(serde_json::json!({"deployment": "api", "mode": "discovery"})),
            "discovery"
        );
        assert_eq!(
            mode_of(serde_json::json!({"deployment": "api", "mode": "none"})),
            "none"
        );
        assert_eq!(
            mode_of(serde_json::json!({"deployment": "api", "mode": "mock"})),
            "mock"
        );
        assert_eq!(mode_of(serde_json::json!({"deployment": "api"})), "none");
        assert_eq!(
            mode_of(serde_json::json!({"deployment": "api", "mode": "record"})),
            "none"
        );
    }

    #[test]
    fn mck_01_one_mock_workload_makes_the_deployment_mock_with_the_first_factor_in_name_order() {
        let cache = WorkloadCache::synced_with(&[
            ("shop", "a", "api"),
            ("shop", "b", "api"),
            ("shop", "c", "api"),
            ("other", "a", "api"),
        ]);
        cache.set_mock("shop", "c", mock(true, 300, &[]));
        cache.set_mock("shop", "b", mock(true, 50, &[]));
        cache.set_mock("shop", "a", mock(false, 700, &[]));
        cache.set_mock("other", "a", mock(true, 900, &[]));
        let found = cache.effective("shop", "api");
        assert_eq!(found.mode().as_str(), "mock");
        assert_eq!(found.factor_text(), "0.5");
        // Another namespace never leaks in.
        assert_eq!(cache.effective("other", "api").factor, 900);
        cache.remove("shop", "b");
        assert_eq!(cache.effective("shop", "api").factor, 300);
        cache.remove("shop", "c");
        assert_eq!(cache.effective("shop", "api").mode().as_str(), "discovery");
    }

    #[test]
    fn mck_01_passthrough_is_the_sorted_deduplicated_union_cut_to_256() {
        let cache = WorkloadCache::synced_with(&[("shop", "a", "api"), ("shop", "b", "api")]);
        cache.set_mock("shop", "a", mock(false, 100, &["b.test", "a.test"]));
        cache.set_mock("shop", "b", mock(true, 100, &["b.test", "*.c.test"]));
        assert_eq!(
            cache.effective("shop", "api").passthrough,
            ["*.c.test", "a.test", "b.test"]
        );
        let many: Vec<String> = (0..200).map(|i| format!("h{i:03}.test")).collect();
        let more: Vec<String> = (100..300).map(|i| format!("h{i:03}.test")).collect();
        fn refs(v: &[String]) -> Vec<&str> {
            v.iter().map(String::as_str).collect()
        }
        cache.set_mock("shop", "a", mock(false, 100, &refs(&many)));
        cache.set_mock("shop", "b", mock(false, 100, &refs(&more)));
        let union = cache.effective("shop", "api").passthrough;
        assert_eq!(union.len(), 256);
        assert_eq!(
            (union[0].as_str(), union[255].as_str()),
            ("h000.test", "h255.test")
        );
    }

    #[test]
    fn mck_01_factor_text_is_the_shortest_decimal() {
        let text = |factor| {
            Effective {
                mock: true,
                discovery: false,
                factor,
                passthrough: Vec::new(),
                tcp: TcpPolicy::Relay,
                matching: mock::MatchPolicy::Strict,
                asset: None,
                asset_conflict: false,
                accepts_import: false,
            }
            .factor_text()
        };
        assert_eq!(
            [
                text(100),
                text(50),
                text(0),
                text(10_000),
                text(5),
                text(130),
                text(101)
            ],
            ["1", "0.5", "0", "100", "0.05", "1.3", "1.01"]
        );
    }

    #[test]
    fn mck_01_mock_of_reads_the_spec_and_rounds_the_factor_half_up() {
        let object = |spec: serde_json::Value| -> DynamicObject {
            serde_json::from_value(serde_json::json!({
                "apiVersion": "mimic.platform.io/v1alpha1", "kind": "MimicWorkload",
                "metadata": {"name": "w", "namespace": "shop"}, "spec": spec,
            }))
            .unwrap()
        };
        let read = |spec| mock_of(&object(spec));
        assert_eq!(
            read(serde_json::json!({"deployment": "api"})),
            MockSettings::default()
        );
        let full = read(serde_json::json!({"deployment": "api", "mode": "mock",
            "mock": {"latencyFactor": 0.5, "passthrough": ["a.test", 7, "b.test"]}}));
        assert_eq!(full, mock(true, 50, &["a.test", "b.test"]));
        let factor = |f: f64| {
            read(serde_json::json!({"deployment": "api", "mock": {"latencyFactor": f}})).factor
        };
        assert_eq!(
            [
                factor(0.005),
                factor(0.004),
                factor(1.005),
                factor(0.0),
                factor(100.0),
                factor(2.0)
            ],
            [1, 0, 101, 0, 10_000, 200]
        );
        // A value the CRD would refuse reads as the default.
        assert_eq!(factor(101.0), 100);
        assert_eq!(factor(-1.0), 100);
    }

    #[test]
    fn mtc_01_mock_of_reads_spec_mock_tcp_and_one_refuse_wins_whatever_its_mode() {
        let object = |spec: serde_json::Value| -> DynamicObject {
            serde_json::from_value(serde_json::json!({
                "apiVersion": "mimic.platform.io/v1alpha1", "kind": "MimicWorkload",
                "metadata": {"name": "w", "namespace": "shop"}, "spec": spec,
            }))
            .unwrap()
        };
        let tcp = |spec| mock_of(&object(spec)).tcp;
        assert_eq!(
            tcp(serde_json::json!({"deployment": "api", "mock": {"tcp": "refuse"}})),
            TcpPolicy::Refuse
        );
        assert_eq!(
            tcp(serde_json::json!({"deployment": "api", "mode": "mock", "mock": {"tcp": "relay"}})),
            TcpPolicy::Relay
        );
        assert_eq!(
            tcp(serde_json::json!({"deployment": "api"})),
            TcpPolicy::Relay
        );
        // A value the CRD would refuse reads as the default.
        assert_eq!(
            tcp(serde_json::json!({"deployment": "api", "mock": {"tcp": "Refuse"}})),
            TcpPolicy::Relay
        );

        let cache = WorkloadCache::synced_with(&[("shop", "a", "api"), ("shop", "b", "api")]);
        cache.set_mock("shop", "b", mock(true, 100, &[]));
        assert_eq!(cache.effective("shop", "api").tcp, TcpPolicy::Relay);
        // `a` says `discovery` and `refuse`: the deployment is in mock, with `refuse`.
        let mut refuse = mock(false, 100, &[]);
        refuse.tcp = TcpPolicy::Refuse;
        cache.set_mock("shop", "a", refuse);
        let found = cache.effective("shop", "api");
        assert_eq!(
            (found.mode().as_str(), found.tcp),
            ("mock", TcpPolicy::Refuse)
        );
        // A workload in `none` that only says `refuse` still counts.
        cache.set_mock(
            "shop",
            "a",
            MockSettings {
                tcp: TcpPolicy::Refuse,
                ..MockSettings::default()
            },
        );
        assert_eq!(cache.effective("shop", "api").tcp, TcpPolicy::Refuse);
        cache.remove("shop", "a");
        assert_eq!(cache.effective("shop", "api").tcp, TcpPolicy::Relay);
    }

    #[test]
    fn aim_01_mock_of_reads_spec_mock_asset_import_and_the_cache_needs_each_workload() {
        let object = |name: &str, spec: serde_json::Value| -> DynamicObject {
            serde_json::from_value(serde_json::json!({
                "apiVersion": "mimic.platform.io/v1alpha1", "kind": "MimicWorkload",
                "metadata": {"name": name, "namespace": "dev"}, "spec": spec,
            }))
            .unwrap()
        };
        let import = |spec| mock_of(&object("w", spec)).asset_import;
        assert!(import(
            serde_json::json!({"deployment": "pay", "mock": {"assetImport": true}})
        ));
        for spec in [
            serde_json::json!({"deployment": "pay"}),
            serde_json::json!({"deployment": "pay", "mock": {"assetImport": false}}),
            // A value the CRD would refuse reads as the default (`false`).
            serde_json::json!({"deployment": "pay", "mock": {"assetImport": "true"}}),
        ] {
            assert!(!import(spec));
        }
        let cache = WorkloadCache::synced_with(&[("dev", "a", "pay"), ("dev", "b", "pay")]);
        let on =
            serde_json::json!({"deployment": "pay", "mode": "mock", "mock": {"assetImport": true}});
        cache.set_mock("dev", "a", mock_of(&object("a", on.clone())));
        assert!(!cache.effective("dev", "pay").accepts_import);
        cache.set_mock("dev", "b", mock_of(&object("b", on)));
        assert!(cache.effective("dev", "pay").accepts_import);
    }

    #[test]
    fn msx_06_mock_of_reads_spec_mock_match_and_defaults_to_strict() {
        let object = |spec: serde_json::Value| -> DynamicObject {
            serde_json::from_value(serde_json::json!({
                "apiVersion": "mimic.platform.io/v1alpha1", "kind": "MimicWorkload",
                "metadata": {"name": "w", "namespace": "shop"}, "spec": spec,
            }))
            .unwrap()
        };
        let matching = |spec| mock_of(&object(spec)).matching;
        assert_eq!(
            matching(serde_json::json!({"deployment": "api", "mock": {"match": "lenient"}})),
            mock::MatchPolicy::Lenient
        );
        assert_eq!(
            matching(
                serde_json::json!({"deployment": "api", "mode": "mock", "mock": {"match": "strict"}})
            ),
            mock::MatchPolicy::Strict
        );
        assert_eq!(
            matching(serde_json::json!({"deployment": "api"})),
            mock::MatchPolicy::Strict
        );
        assert_eq!(
            matching(serde_json::json!({"deployment": "api", "mock": {"latencyFactor": 0.5}})),
            mock::MatchPolicy::Strict
        );
        // Values the CRD would refuse read as the default (`strict`).
        for bad in [
            serde_json::json!("Strict"),
            serde_json::json!("LENIENT"),
            serde_json::json!("exact"),
            serde_json::json!(1),
        ] {
            assert_eq!(
                matching(serde_json::json!({"deployment": "api", "mock": {"match": bad}})),
                mock::MatchPolicy::Strict
            );
        }

        // Two workloads: `lenient` only when every MimicWorkload of the deployment says `lenient`,
        // including a workload without `spec.mock` (stored as default, absent from `mocks`).
        let cache = WorkloadCache::synced_with(&[("shop", "a", "api"), ("shop", "b", "api")]);
        let lenient_mock = mock_of(&object(
            serde_json::json!({"deployment": "api", "mode": "mock", "mock": {"match": "lenient"}}),
        ));
        let lenient_none = mock_of(&object(
            serde_json::json!({"deployment": "api", "mock": {"match": "lenient"}}),
        ));
        let bare = mock_of(&object(serde_json::json!({"deployment": "api"})));
        cache.set_mock("shop", "a", lenient_mock);
        cache.set_mock("shop", "b", lenient_none.clone());
        assert_eq!(
            cache.effective("shop", "api").matching,
            mock::MatchPolicy::Lenient
        );
        cache.set_mock("shop", "b", bare);
        assert_eq!(
            cache.effective("shop", "api").matching,
            mock::MatchPolicy::Strict
        );
        cache.remove("shop", "b");
        assert_eq!(
            cache.effective("shop", "api").matching,
            mock::MatchPolicy::Lenient
        );
        // Adding a workload in `discovery` with `strict` turns it back to `strict`.
        cache.apply("shop", "b", "api", vec![], vec![]);
        cache.set_mock(
            "shop",
            "b",
            mock_of(&object(
                serde_json::json!({"deployment": "api", "mode": "discovery", "mock": {"match": "strict"}}),
            )),
        );
        assert_eq!(
            cache.effective("shop", "api").matching,
            mock::MatchPolicy::Strict
        );
    }

    /// A list that starts again must not show a deployment in `mock` as `none`: its pods would make
    /// real calls.
    #[test]
    fn mck_22_a_new_list_never_shows_a_mode_that_no_list_held() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let object = |name: &str| -> DynamicObject {
            serde_json::from_value(serde_json::json!({
                "apiVersion": "mimic.platform.io/v1alpha1",
                "kind": "MimicWorkload",
                "metadata": {"name": name, "namespace": "shop"},
                "spec": {"deployment": name, "mode": "mock", "mock": {"tcp": "refuse"},
                         "vm": {"serviceAccountName": "vm"}},
            }))
            .unwrap()
        };
        let cache = WorkloadCache::new();
        let relist = |names: &[String]| {
            let mut listing = Default::default();
            on_event(&cache, &mut listing, Event::Init);
            for name in names {
                on_event(&cache, &mut listing, Event::InitApply(object(name)));
            }
            on_event(&cache, &mut listing, Event::InitDone);
        };
        let names: Vec<String> = (0..200).map(|i| format!("w{i:03}")).collect();
        assert!(!cache.is_synced());
        relist(&names);
        assert!(cache.is_synced());

        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut wrong = 0;
                while !done.load(Ordering::Relaxed) {
                    let mode = cache.effective("shop", "w199");
                    let refuses = mode.mock && mode.tcp == TcpPolicy::Refuse;
                    wrong += usize::from(!refuses || !cache.allows_vm("shop", "w199", "vm"));
                }
                wrong
            });
            for _ in 0..200 {
                relist(&names);
            }
            done.store(true, Ordering::Relaxed);
            assert_eq!(
                reader.join().unwrap(),
                0,
                "reads of a state that no list held"
            );
        });

        // A workload that the new list does not have is gone.
        relist(&names[..199]);
        assert!(!cache.effective("shop", "w199").mock);
        assert!(!cache.has("shop", "w199"));
        assert!(cache.effective("shop", "w198").mock);
    }

    #[test]
    fn mwc_04_the_generation_and_the_status_conditions_are_read_from_the_object() {
        let object: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "mimic.platform.io/v1alpha1",
            "kind": "MimicWorkload",
            "metadata": {"name": "w1", "namespace": "shop", "generation": 4},
            "spec": {"deployment": "api"},
            "status": {"observedGeneration": 3, "conditions": [{"type": "ModeApplied"}]},
        }))
        .unwrap();
        assert_eq!(
            held_of(&object),
            (
                4,
                Some(3),
                Some(serde_json::json!([{"type": "ModeApplied"}]))
            )
        );
        // A new object has neither status nor generation yet.
        let bare: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "mimic.platform.io/v1alpha1",
            "kind": "MimicWorkload",
            "metadata": {"name": "w1", "namespace": "shop"},
            "spec": {"deployment": "api"},
        }))
        .unwrap();
        assert_eq!(held_of(&bare), (0, None, None));
    }
}
