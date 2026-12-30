//! The scoped view of a deployment (spec §7.9, design §4.2): a pure function of a
//! [`Snapshot`], canonical JSON, an ETag, and the strict reader a sidecar uses.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::admission::Contract;
use super::input::{EndpointSlice, Route, Service, Snapshot, TargetKind, TargetPort};
use super::policy::{
    MAX_FAULTS, MAX_RETRIES, MAX_SLOW_START_SECS, Policy, Winners, consents, contract, effective,
};
use super::route::{
    Compiled, MatchView, ModifierView, RouteView, RuleView, check_redirect, compile, refused_header,
};
use crate::Mode;

/// The view format this code writes and reads by default.
pub const FORMAT: u32 = 1;
/// The view format with pod identities, pending addresses, TLS mode and strict Services (§7.13).
pub const FORMAT_2: u32 = 2;
/// Maximum number of `plainPorts` in `tls` (§7.13 "One workload").
pub const MAX_PLAIN_PORTS: usize = 16;

/// How many skipped Services `Built::skipped` names.
pub const MAX_SKIPPED_NAMES: usize = 16;

/// `MIMIC_MESH_MAX_*` (spec §10.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub max_services: usize,
    pub max_endpoints: usize,
    pub max_view_bytes: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_services: 1024,
            max_endpoints: 10_000,
            max_view_bytes: 4 << 20,
        }
    }
}

/// An `appProtocol` of a Service port with an effect (§7.10): the other values are not in a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppProtocol {
    /// HTTP/2 with prior knowledge.
    #[serde(rename = "kubernetes.io/h2c")]
    H2c,
}

impl AppProtocol {
    pub fn of(value: &str) -> Option<AppProtocol> {
        (value == "kubernetes.io/h2c").then_some(AppProtocol::H2c)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PortView {
    /// Only in a gateway view (§7.10, #816).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_protocol: Option<AppProtocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub target_port: TargetPort,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointView {
    pub ip: IpAddr,
    pub port: u16,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
}

/// `tls` in a mesh view of format 2 (§7.13 "The view, format 2").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TlsView {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plain_ports: Vec<u16>,
}

/// Field order is alphabetical: the JSON is canonical (sorted keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceView {
    pub endpoints: BTreeMap<u16, Vec<EndpointView>>,
    pub generations: BTreeMap<String, i64>,
    pub ips: Vec<IpAddr>,
    pub policy: Policy,
    pub ports: BTreeMap<u16, PortView>,
    /// Oldest route first; absent when none applies (spec §7.9 "Routes").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteView>,
    /// `true` when the Service is strict (format 2 only); absent otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict: bool,
}

/// Field order is alphabetical: the JSON is canonical (sorted keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    /// The contract of the deployment's winning config (spec §7.9 "Admission"); never in a
    /// view of `mesh: false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission: Option<Contract>,
    pub cluster: String,
    pub format: u32,
    pub generations: BTreeMap<String, i64>,
    /// Format 2 only: namespace -> {ip -> application}.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identities: Option<BTreeMap<String, BTreeMap<IpAddr, String>>>,
    pub mesh: bool,
    pub mode: String,
    /// Format 2 only: namespace -> sorted pending pod addresses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<BTreeMap<String, Vec<IpAddr>>>,
    pub services: BTreeMap<String, ServiceView>,
    /// Format 2 only: effective mode and open plain ports of the caller's workload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsView>,
}

impl View {
    /// The canonical JSON.
    pub fn to_json(&self) -> String {
        // Plain structs and ordered maps: serialising them cannot fail.
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Reads a view, refusing what `build` never writes (MSH-12, MTL-38).
    pub fn from_json(text: &str, limits: &Limits) -> Result<View, String> {
        if text.len() > limits.max_view_bytes {
            return Err(format!("view over {} bytes", limits.max_view_bytes));
        }
        let mut view: View = serde_json::from_str(text).map_err(|e| short(&e.to_string()))?;
        if view.format != FORMAT && view.format != FORMAT_2 {
            return Err(format!("unsupported view format {}", view.format));
        }
        if view.mode.parse::<Mode>().is_err() {
            return Err("unknown mode".into());
        }
        check_identities_pending(
            view.format,
            view.identities.as_ref(),
            view.pending.as_ref(),
            |_| false,
        )?;
        if view.format == FORMAT {
            if view.tls.is_some() {
                return Err("tls in a view of format 1".into());
            }
            if view.services.values().any(|s| s.strict) {
                return Err("strict in a view of format 1".into());
            }
        } else {
            let Some(tls) = &view.tls else {
                return Err("missing tls in a view of format 2".into());
            };
            if tls.mode.parse::<super::tls::TlsMode>().is_err() {
                return Err("unknown tls mode".into());
            }
            if tls.plain_ports.len() > MAX_PLAIN_PORTS {
                return Err(format!("plainPorts over {MAX_PLAIN_PORTS}"));
            }
            let mut seen_ports = BTreeSet::new();
            for &port in &tls.plain_ports {
                if port == 0 || !seen_ports.insert(port) {
                    return Err("invalid or duplicate port in plainPorts".into());
                }
            }
        }
        if let Some(contract) = view.admission {
            if !view.mesh {
                return Err("admission in a view of mesh false".into());
            }
            if !contract.in_bounds() {
                return Err("admission out of bounds".into());
            }
        }
        if view.services.len() > limits.max_services {
            return Err(format!("view over {} services", limits.max_services));
        }
        if view.endpoint_count() > limits.max_endpoints {
            return Err(format!("view over {} endpoints", limits.max_endpoints));
        }
        for key in view
            .generations
            .keys()
            .chain(view.services.values().flat_map(|s| s.generations.keys()))
        {
            if !generation_key(key) {
                return Err("a generations key is not <kind>/<namespace>/<name>@<uid>".into());
            }
        }
        for (key, service) in &view.services {
            check_service(key, service)?;
            if service.ports.values().any(|p| p.app_protocol.is_some()) {
                return Err("a mesh service port holds appProtocol".into());
            }
        }
        check_routes(&view)?;
        for service in view.services.values_mut() {
            for route in &mut service.routes {
                populate_mirror_labels(&mut route.rules);
            }
        }
        Ok(view)
    }

    /// What the bound on the endpoints counts: the endpoints of the Services, and the entries of
    /// `identities` and `pending` of format 2 (spec §7.13 "Bounds").
    pub fn endpoint_count(&self) -> usize {
        self.service_endpoint_count()
            + identities_pending_count(self.identities.as_ref(), self.pending.as_ref())
    }

    /// The endpoints over all Services and ports (`mimic_mesh_view_endpoints`).
    pub fn service_endpoint_count(&self) -> usize {
        self.services
            .values()
            .map(ServiceView::endpoint_count)
            .sum()
    }
}

pub(crate) fn identities_pending_count(
    identities: Option<&BTreeMap<String, BTreeMap<IpAddr, String>>>,
    pending: Option<&BTreeMap<String, Vec<IpAddr>>>,
) -> usize {
    let ids: usize = identities
        .into_iter()
        .flat_map(|m| m.values())
        .map(BTreeMap::len)
        .sum();
    let pend: usize = pending
        .into_iter()
        .flat_map(|m| m.values())
        .map(Vec::len)
        .sum();
    ids + pend
}

pub(crate) fn valid_app(app: &str) -> bool {
    !app.is_empty() && app != "mimic_load" && crate::asset::subdomain(app)
}

pub(crate) fn check_identities_pending(
    format: u32,
    identities: Option<&BTreeMap<String, BTreeMap<IpAddr, String>>>,
    pending: Option<&BTreeMap<String, Vec<IpAddr>>>,
    reject_ip: impl Fn(IpAddr) -> bool,
) -> Result<(), String> {
    if format == FORMAT {
        if identities.is_some() || pending.is_some() {
            return Err("identities or pending in a view of format 1".into());
        }
        return Ok(());
    }
    let (Some(ids), Some(pend)) = (identities, pending) else {
        return Err("missing identities or pending in a view of format 2".into());
    };
    for (ns, map) in ids {
        if ns.is_empty() {
            return Err("empty namespace in identities".into());
        }
        for (&ip, app) in map {
            if reject_ip(ip) {
                return Err("special address in identities".into());
            }
            if !valid_app(app) {
                return Err("invalid application in identities".into());
            }
        }
    }
    for (ns, list) in pend {
        if ns.is_empty() {
            return Err("empty namespace in pending".into());
        }
        let mut seen = BTreeSet::new();
        let ns_ids = ids.get(ns);
        for &ip in list {
            if reject_ip(ip) {
                return Err("special address in pending".into());
            }
            if !seen.insert(ip) {
                return Err("duplicate address in pending".into());
            }
            if ns_ids.is_some_and(|m| m.contains_key(&ip)) {
                return Err("address present in both identities and pending".into());
            }
        }
    }
    Ok(())
}

impl ServiceView {
    pub fn endpoint_count(&self) -> usize {
        self.endpoints.values().map(Vec::len).sum()
    }

    /// The addresses of the endpoints, one for each port.
    fn addresses(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.endpoints.values().flatten().map(|e| e.ip)
    }
}

/// Whether `new_gens`/`new_svcs` has a lower generation than `old_gens`/`old_svcs` for any shared
/// key. Object keys include UID, so recreated objects have distinct keys.
pub fn generations_regress(
    old_gens: &BTreeMap<String, i64>,
    new_gens: &BTreeMap<String, i64>,
    old_svcs: &BTreeMap<String, ServiceView>,
    new_svcs: &BTreeMap<String, ServiceView>,
) -> bool {
    let lower = |old: &BTreeMap<String, i64>, new: &BTreeMap<String, i64>| {
        old.iter()
            .any(|(key, generation)| new.get(key).is_some_and(|n| n < generation))
    };
    lower(old_gens, new_gens)
        || old_svcs.iter().any(|(key, service)| {
            new_svcs
                .get(key)
                .is_some_and(|n| lower(&service.generations, &n.generations))
        })
}

/// The HTTPRoute CRD maxima (spec §7.9 "`View::from_json`").
pub(crate) const MAX_RULES: usize = 16;
pub(super) const MAX_MATCHES: usize = 64;
pub(super) const MAX_ITEMS: usize = 16;
pub(super) const MAX_WEIGHT: u32 = 1_000_000;
const MAX_VALUE_BYTES: usize = 4096;
/// A path of a match or of a redirect.
pub(super) const MAX_PATH_BYTES: usize = 1024;
/// A header name (RTE-45); `Table` and the modifiers never hold more.
const MAX_NAME_BYTES: usize = 256;
const METHODS: [&str; 9] = [
    "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
];

/// A lower-case HTTP token of at most 256 bytes.
pub(super) fn header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b"!#$%&'*+-.^_`|~".contains(&b)
        })
}

pub(super) fn header_value(value: &str) -> bool {
    value.len() <= MAX_VALUE_BYTES && !value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
}

/// A path match value (the type is checked apart).
pub(super) fn path_value(value: &str) -> bool {
    value.starts_with('/')
        && value.len() <= MAX_PATH_BYTES
        && !value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
}

pub(super) fn method(method: &str) -> bool {
    METHODS.contains(&method)
}

pub(super) fn fraction(numerator: u32, denominator: u32) -> bool {
    denominator != 0 && numerator <= denominator
}

/// Refuses in `routes` what `build` never writes (RTE-12).
fn check_routes(view: &View) -> Result<(), String> {
    // A Service of the view with the port, as a backend or mirror names it.
    let held = |service: &str, port: u16| {
        view.services
            .get(service)
            .is_some_and(|s| s.ports.contains_key(&port))
    };
    for service in view.services.values() {
        for route in &service.routes {
            if route.name.split('/').filter(|p| !p.is_empty()).count() != 2 {
                return Err("a route name is not <namespace>/<name>".into());
            }
            if let Some(ports) = &route.ports
                && (ports.is_empty() || ports.iter().any(|p| !service.ports.contains_key(p)))
            {
                return Err("a route port is not a port of its service".into());
            }
            if route.rules.len() > MAX_RULES {
                return Err(format!("route over {MAX_RULES} rules"));
            }
            for rule in &route.rules {
                if rule.filters.as_ref().is_some_and(|f| f.redirect.is_some()) {
                    return Err("a mesh route holds a redirect".into());
                }
                check_rule(rule, &held)?;
            }
        }
    }
    Ok(())
}

/// The bounds of a match, in a route and in a fault (spec §7.9 "`View::from_json`").
fn check_match(m: &MatchView) -> Result<(), String> {
    if m.headers.len() > MAX_ITEMS || m.query_params.len() > MAX_ITEMS {
        return Err(format!("match over {MAX_ITEMS} headers or query params"));
    }
    for h in &m.headers {
        if !header_name(&h.name) {
            return Err("a header match name is not a lower-case token".into());
        }
    }
    for nv in m.headers.iter().chain(&m.query_params) {
        if !header_value(&nv.value) {
            return Err("a match value is not valid".into());
        }
    }
    if let Some(path) = &m.path
        && (!matches!(path.kind.as_str(), "Exact" | "PathPrefix") || !path_value(&path.value))
    {
        return Err("a path match is not valid".into());
    }
    if m.method.as_deref().is_some_and(|m| !method(m)) {
        return Err("a method is not one of the CRD".into());
    }
    Ok(())
}

/// Checks `<namespace>/<name>` key format.
pub(crate) fn valid_key(key: &str) -> bool {
    matches!(
        key.split_once('/'),
        Some((ns, name)) if !ns.is_empty() && !name.is_empty() && !name.contains('/')
    )
}

/// Validates a `ServiceView` and its key (`View::from_json` and `GatewayView::from_json`).
pub(crate) fn check_service(key: &str, service: &ServiceView) -> Result<(), String> {
    if !valid_key(key) {
        return Err("a service key is not <namespace>/<name>".into());
    }
    if service.policy.load_balancer.slow_start_seconds > MAX_SLOW_START_SECS {
        return Err(format!("slowStartSeconds over {MAX_SLOW_START_SECS}"));
    }
    if service.policy.retries > MAX_RETRIES {
        return Err(format!("retries over {MAX_RETRIES}"));
    }
    if !service.policy.retry_budget.in_bounds() {
        return Err("retryBudget out of bounds".into());
    }
    if !service.policy.outlier_detection.in_bounds() {
        return Err("outlierDetection out of bounds".into());
    }
    if !service.policy.circuit_breaker.in_bounds() {
        return Err("circuitBreaker out of bounds".into());
    }
    if service.policy.faults.len() > MAX_FAULTS {
        return Err(format!("faults over {MAX_FAULTS}"));
    }
    for fault in &service.policy.faults {
        if !fault.in_bounds() {
            return Err("a fault is out of bounds".into());
        }
        if let Some(m) = &fault.r#match {
            check_match(m)?;
        }
    }
    Ok(())
}

/// Populates runtime `MirrorView.label` (`#[serde(skip)]`) after deserialization.
pub(crate) fn populate_mirror_labels(rules: &mut [RuleView]) {
    for rule in rules {
        if let Some(filters) = &mut rule.filters {
            for mirror in &mut filters.mirrors {
                mirror.label = format!("{}:{}", mirror.service, mirror.port);
            }
        }
    }
}

pub(crate) fn check_rule(rule: &RuleView, held: &dyn Fn(&str, u16) -> bool) -> Result<(), String> {
    if rule.matches.len() > MAX_MATCHES {
        return Err(format!("rule over {MAX_MATCHES} matches"));
    }
    for m in &rule.matches {
        check_match(m)?;
    }
    if rule.backends.len() > MAX_ITEMS {
        return Err(format!("rule over {MAX_ITEMS} backends"));
    }
    for b in &rule.backends {
        let shape_ok = match (b.invalid, &b.service, b.port) {
            (Some(true), None, None) => true,
            (None, Some(service), Some(port)) => held(service, port),
            _ => false,
        };
        if !shape_ok {
            return Err("a backend is invalid or names a service or port not held".into());
        }
        if b.weight > MAX_WEIGHT {
            return Err(format!("weight over {MAX_WEIGHT}"));
        }
    }
    if let Some(filters) = &rule.filters {
        if filters.mirrors.len() > MAX_ITEMS {
            return Err(format!("rule over {MAX_ITEMS} mirrors"));
        }
        for m in &filters.mirrors {
            if !held(&m.service, m.port) {
                return Err("a mirror names a service or port not held".into());
            }
            if !fraction(m.numerator, m.denominator) {
                return Err("a mirror fraction is out of bounds".into());
            }
        }
        for modifier in [&filters.request_headers, &filters.response_headers]
            .into_iter()
            .flatten()
        {
            check_modifier(modifier)?;
        }
        if let Some(redirect) = &filters.redirect {
            check_redirect(rule, redirect)?;
        }
    }
    Ok(())
}

fn check_modifier(m: &ModifierView) -> Result<(), String> {
    if m.set.len() > MAX_ITEMS || m.add.len() > MAX_ITEMS || m.remove.len() > MAX_ITEMS {
        return Err(format!("modifier over {MAX_ITEMS} items"));
    }
    for name in m
        .set
        .iter()
        .chain(&m.add)
        .map(|nv| &nv.name)
        .chain(&m.remove)
    {
        if !header_name(name) || refused_header(name) {
            return Err("a modifier name is not allowed".into());
        }
    }
    if m.set
        .iter()
        .chain(&m.add)
        .any(|nv| !header_value(&nv.value))
    {
        return Err("a modifier value is not valid".into());
    }
    Ok(())
}

/// `<kind>/<namespace>/<name>@<uid>`: the identity of an object including its UID, so that an
/// object deleted and created again is another key (spec §7.9).
pub(crate) fn generation_key(key: &str) -> bool {
    let Some((id, uid)) = key.rsplit_once('@') else {
        return false;
    };
    let parts: Vec<&str> = id.split('/').collect();
    key.len() <= 600 && !uid.is_empty() && parts.len() == 3 && parts.iter().all(|p| !p.is_empty())
}

/// An error message cut to 200 bytes: a parser's message may quote the input.
pub(crate) fn short(message: &str) -> String {
    let mut end = message.len().min(200);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_string()
}

/// The ETag of canonical bytes: `"<format>-<sha256 hex>"`.
pub fn etag_for(format: u32, json: &str) -> String {
    let digest = Sha256::digest(json.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("\"{format}-{hex}\"")
}

/// The ETag of canonical bytes for format 1: `"1-<sha256 hex>"`.
pub fn etag(json: &str) -> String {
    etag_for(FORMAT, json)
}

/// The key of a Service in a view; the one place that could prefix a cluster (design §16).
pub fn service_key(namespace: &str, name: &str) -> String {
    format!("{namespace}/{name}")
}

/// A built view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    pub view: View,
    pub json: String,
    pub etag: String,
    /// Services left out because of a bound.
    pub truncated: usize,
    /// Distinct marked pods left out because a Service did not fit the bounds (format 2).
    pub identities_truncated: usize,
    /// Keys of the first Services left out (at most `MAX_SKIPPED_NAMES`), in order.
    pub skipped: Vec<String>,
    /// `<namespace>/<name>` of the first routes left out of a Service because they name a
    /// Service the view does not hold (at most `MAX_SKIPPED_NAMES`), in order.
    pub skipped_routes: Vec<String>,
}

/// What the Services and slices of a snapshot are looked up by.
pub(crate) struct Lookup<'a> {
    pub(crate) services: BTreeMap<(&'a str, &'a str), &'a Service>,
    slices: BTreeMap<(&'a str, &'a str), Vec<&'a EndpointSlice>>,
}

impl<'a> Lookup<'a> {
    pub(crate) fn new(snapshot: &'a Snapshot) -> Lookup<'a> {
        let mut slices: BTreeMap<(&str, &str), Vec<&EndpointSlice>> = BTreeMap::new();
        for slice in &snapshot.slices {
            slices
                .entry((slice.namespace.as_str(), slice.service.as_str()))
                .or_default()
                .push(slice);
        }
        for list in slices.values_mut() {
            list.sort_by(|a, b| a.name.cmp(&b.name));
        }
        Lookup {
            services: snapshot
                .services
                .iter()
                .map(|s| ((s.namespace.as_str(), s.name.as_str()), s))
                .collect(),
            slices,
        }
    }
}

pub(crate) fn service_view(lookup: &Lookup<'_>, service: &Service, policy: Policy) -> ServiceView {
    let ips: BTreeSet<IpAddr> = service
        .cluster_ips
        .iter()
        .filter_map(|ip| ip.parse().ok())
        .collect();
    let slices = lookup
        .slices
        .get(&(service.namespace.as_str(), service.name.as_str()))
        .map_or(&[][..], Vec::as_slice);
    let generations = slices
        .iter()
        .map(|s| {
            (
                format!("endpointslice/{}/{}@{}", s.namespace, s.name, s.uid),
                s.generation,
            )
        })
        .collect();
    let mut ports = BTreeMap::new();
    let mut endpoints = BTreeMap::new();
    for port in &service.ports {
        ports.entry(port.port).or_insert_with(|| PortView {
            app_protocol: None,
            name: port.name.clone().filter(|n| !n.is_empty()),
            target_port: port.target_port.clone(),
        });
        let name = port.name.as_deref().unwrap_or("");
        let mut ready = Vec::new();
        let mut terminating = Vec::new();
        for slice in slices {
            for sp in slice
                .ports
                .iter()
                .filter(|p| p.name.as_deref().unwrap_or("") == name)
            {
                for e in &slice.endpoints {
                    let Ok(ip) = e.ip.parse::<IpAddr>() else {
                        continue;
                    };
                    let view = |ready| EndpointView {
                        ip,
                        port: sp.port,
                        ready,
                        zone: e.zone.clone().filter(|z| !z.is_empty()),
                    };
                    if e.ready {
                        ready.push(view(true));
                    } else if e.serving && e.terminating {
                        terminating.push(view(false));
                    }
                }
            }
        }
        let mut chosen = if ready.is_empty() { terminating } else { ready };
        chosen.sort();
        chosen.dedup_by_key(|e| (e.ip, e.port));
        endpoints.insert(port.port, chosen);
    }
    ServiceView {
        endpoints,
        generations,
        ips: ips.into_iter().collect(),
        policy,
        ports,
        routes: Vec::new(),
        strict: false,
    }
}

/// A programmed route and its compilation.
struct RouteEntry<'a> {
    route: &'a Route,
    compiled: Compiled,
}

impl RouteEntry<'_> {
    fn key(&self) -> String {
        format!("{}/{}", self.route.namespace, self.route.name)
    }
}

/// The routes of `service` for a caller of `caller` (GAMMA): the consumer routes of the caller's
/// namespace when there are any, else the producer routes, oldest first (`entries` is sorted).
fn scoped_routes<'a, 'b>(
    entries: &'a [RouteEntry<'b>],
    service: &Service,
    caller: &str,
) -> Vec<&'a RouteEntry<'b>> {
    let key = service_key(&service.namespace, &service.name);
    let pick = |ns: &str| -> Vec<&'a RouteEntry<'b>> {
        entries
            .iter()
            .filter(|e| e.route.namespace == ns && e.compiled.attachments.contains_key(&key))
            .collect()
    };
    if caller != service.namespace {
        let consumer = pick(caller);
        if !consumer.is_empty() {
            return consumer;
        }
    }
    pick(&service.namespace)
}

/// The view of deployment `deployment` of `namespace` in format 1 (spec §7.9).
pub fn build(
    snapshot: &Snapshot,
    namespace: &str,
    deployment: &str,
    mode: Mode,
    limits: &Limits,
) -> Built {
    build_format(snapshot, namespace, deployment, mode, limits, FORMAT)
}

/// The view of deployment `deployment` of `namespace` in `format` (`FORMAT` or `FORMAT_2`).
pub fn build_format(
    snapshot: &Snapshot,
    namespace: &str,
    deployment: &str,
    mode: Mode,
    limits: &Limits,
    format: u32,
) -> Built {
    let is_v2 = format == FORMAT_2;
    let winners = Winners::new(&snapshot.configs);
    let own = winners.get(TargetKind::Deployment, namespace, deployment);
    let mesh = own.and_then(|c| c.mesh_enabled).unwrap_or(true);
    let mut view = View {
        // Set before the empty view is measured: it counts in `max_view_bytes`.
        admission: if mesh { contract(own) } else { None },
        cluster: snapshot.cluster.clone(),
        format: if is_v2 { FORMAT_2 } else { FORMAT },
        generations: BTreeMap::new(),
        identities: is_v2.then(BTreeMap::new),
        mesh,
        mode: mode.as_str().to_string(),
        pending: is_v2.then(BTreeMap::new),
        services: BTreeMap::new(),
        tls: is_v2.then(|| effective_tls(snapshot.tls_mode, own)),
    };
    if let Some(c) = own {
        view.generations.insert(
            format!("mimicconfig/{}/{}@{}", c.namespace, c.name, c.uid),
            c.generation,
        );
    }
    if !view.mesh && !is_v2 {
        view.generations.clear();
        let json = view.to_json();
        return Built {
            etag: etag_for(format, &json),
            view,
            json,
            truncated: 0,
            identities_truncated: 0,
            skipped: Vec::new(),
            skipped_routes: Vec::new(),
        };
    }
    let lookup = Lookup::new(snapshot);
    let join_ctx = is_v2.then(|| JoinContext::new(snapshot, Some(namespace), |_| true));
    // Priority order: the Services of the namespace by name, then the declared destinations
    // that exist and consent, by key.
    let mut candidates: Vec<&Service> = lookup
        .services
        .range((namespace, "")..)
        .take_while(|((ns, _), _)| *ns == namespace)
        .map(|(_, s)| *s)
        .collect();
    let declared: BTreeSet<(&str, &str)> = own
        .and_then(|c| c.destinations.as_ref())
        .into_iter()
        .flatten()
        .filter(|d| d.namespace != namespace)
        .filter(|d| consents(snapshot.grants.as_deref(), namespace, &d.namespace, &d.name))
        .map(|d| (d.namespace.as_str(), d.name.as_str()))
        .collect();
    candidates.extend(
        declared
            .iter()
            .filter_map(|key| lookup.services.get(key).copied()),
    );

    let entries: Vec<RouteEntry> = if view.mesh {
        let mut list: Vec<RouteEntry> = snapshot
            .routes
            .iter()
            .map(|route| RouteEntry {
                route,
                compiled: compile(route, &snapshot.services, snapshot.grants.as_deref()),
            })
            .filter(|e| e.compiled.programmed)
            .collect();
        list.sort_by_key(|e| (e.route.created, e.key()));
        list
    } else {
        Vec::new()
    };

    let mut fit = Fit {
        bytes: view.to_json().len(),
        ..Fit::default()
    };
    let mut in_scope = BTreeSet::new();
    for service in &candidates {
        let key = service_key(&service.namespace, &service.name);
        in_scope.insert(key.clone());
        let mut routes = if view.mesh {
            scoped_routes(&entries, service, namespace)
        } else {
            Vec::new()
        };
        routes.retain(|e| e.compiled.view_for(&key).is_some());
        fit.add(
            &mut view,
            limits,
            &winners,
            &lookup,
            service,
            &routes,
            join_ctx.as_ref(),
        );
    }

    // The closure (depth 1): what the routes of the view name and the view does not hold yet,
    // in key order, after every Service of the scope.
    let by_name: BTreeMap<String, &RouteEntry> = entries.iter().map(|e| (e.key(), e)).collect();
    let wanted: BTreeSet<String> = view
        .services
        .values()
        .flat_map(|s| &s.routes)
        .filter_map(|r| by_name.get(&r.name))
        .flat_map(|e| e.compiled.targets())
        .map(|(service, _)| service)
        .filter(|key| !view.services.contains_key(key) && !in_scope.contains(key))
        .collect();
    for key in &wanted {
        let service = key
            .split_once('/')
            .and_then(|k| lookup.services.get(&k).copied());
        if let Some(service) = service {
            fit.add(
                &mut view,
                limits,
                &winners,
                &lookup,
                service,
                &[],
                join_ctx.as_ref(),
            );
        }
    }

    if is_v2 {
        view.pending = Some(fit.take_pending());
    }

    let skipped_routes = leave_out_incomplete_routes(&mut view.services);
    let json = view.to_json();
    Built {
        etag: etag_for(view.format, &json),
        view,
        json,
        truncated: fit.truncated,
        identities_truncated: fit.identities_truncated,
        skipped: fit.skipped,
        skipped_routes: skipped_routes.into_iter().take(MAX_SKIPPED_NAMES).collect(),
    }
}

fn effective_tls(cluster: super::tls::TlsMode, own: Option<&super::input::Config>) -> TlsView {
    if cluster == super::tls::TlsMode::Off {
        return TlsView {
            mode: "off".to_string(),
            plain_ports: Vec::new(),
        };
    }
    let spec = own.and_then(|c| c.mesh_tls.as_ref());
    let mode = spec
        .and_then(|t| t.mode)
        .map_or(cluster, |m| m.max(cluster));
    let mut ports: BTreeSet<u16> = BTreeSet::new();
    if let Some(spec) = spec {
        for &p in &spec.plain_ports {
            if p != 0 {
                ports.insert(p);
            }
        }
    }
    TlsView {
        mode: mode.as_str().to_string(),
        plain_ports: ports.into_iter().take(MAX_PLAIN_PORTS).collect(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum IpState<'a> {
    /// At least one referenced pod is missing from the cache (or has a different UID).
    Pending,
    /// At least one referenced pod has both marks: newest `created`, then highest `uid`.
    Marked {
        created: i64,
        uid: &'a str,
        app: &'a str,
    },
    /// Every referenced pod is in the cache without both marks (or no `targetRef`).
    Unmarked,
}

fn merge_ip_state<'a>(cur: IpState<'a>, next: IpState<'a>) -> IpState<'a> {
    match (cur, next) {
        (IpState::Pending, _) | (_, IpState::Pending) => IpState::Pending,
        (
            IpState::Marked {
                created: c1,
                uid: u1,
                app: a1,
            },
            IpState::Marked {
                created: c2,
                uid: u2,
                app: a2,
            },
        ) => {
            if (c2, u2) > (c1, u1) {
                IpState::Marked {
                    created: c2,
                    uid: u2,
                    app: a2,
                }
            } else {
                IpState::Marked {
                    created: c1,
                    uid: u1,
                    app: a1,
                }
            }
        }
        (m @ IpState::Marked { .. }, IpState::Unmarked)
        | (IpState::Unmarked, m @ IpState::Marked { .. }) => m,
        (IpState::Unmarked, IpState::Unmarked) => IpState::Unmarked,
    }
}

/// The entries of format 2 for one Service, all of the namespace of this Service.
pub(crate) struct ServiceJoin<'a> {
    namespace: &'a str,
    identities: Vec<(IpAddr, &'a str)>,
    pending: Vec<IpAddr>,
    pub(crate) marked_pods: usize,
    pub(crate) strict: bool,
}

pub(crate) struct JoinContext<'a> {
    cluster_mode: super::tls::TlsMode,
    caller_ns: Option<&'a str>,
    pods: BTreeMap<(&'a str, &'a str), &'a super::input::Pod>,
    own_ns_ips: BTreeSet<IpAddr>,
    resolved: BTreeMap<(&'a str, IpAddr), IpState<'a>>,
    strict_deployments: BTreeMap<&'a str, BTreeSet<&'a str>>,
    keep_ip: Box<dyn Fn(IpAddr) -> bool + 'a>,
}

impl<'a> JoinContext<'a> {
    pub(crate) fn new(
        snapshot: &'a Snapshot,
        caller_ns: Option<&'a str>,
        keep_ip: impl Fn(IpAddr) -> bool + 'a,
    ) -> JoinContext<'a> {
        let pods: BTreeMap<(&str, &str), &super::input::Pod> = snapshot
            .pods
            .iter()
            .map(|p| ((p.namespace.as_str(), p.name.as_str()), p))
            .collect();
        let mut own_ns_ips = BTreeSet::new();
        let mut resolved: BTreeMap<(&str, IpAddr), IpState<'a>> = BTreeMap::new();
        for slice in &snapshot.slices {
            for ep in &slice.endpoints {
                let Ok(ip) = ep.ip.parse::<IpAddr>() else {
                    continue;
                };
                if !keep_ip(ip) {
                    continue;
                }
                if caller_ns == Some(slice.namespace.as_str()) {
                    own_ns_ips.insert(ip);
                }
                let state = match &ep.pod {
                    None => IpState::Unmarked,
                    Some(target) => {
                        match pods.get(&(slice.namespace.as_str(), target.name.as_str())) {
                            Some(pod) if pod.uid == target.uid => match &pod.application {
                                Some(app) if pod.receiver => IpState::Marked {
                                    created: pod.created,
                                    uid: pod.uid.as_str(),
                                    app: app.as_str(),
                                },
                                _ => IpState::Unmarked,
                            },
                            _ => IpState::Pending,
                        }
                    }
                };
                let key = (slice.namespace.as_str(), ip);
                match resolved.get(&key).cloned() {
                    Some(prev) => {
                        resolved.insert(key, merge_ip_state(prev, state));
                    }
                    None => {
                        resolved.insert(key, state);
                    }
                }
            }
        }
        let mut strict_deployments: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        if snapshot.tls_mode != super::tls::TlsMode::Off {
            let winners = Winners::new(&snapshot.configs);
            let mut dep_names: BTreeSet<(&str, &str)> = BTreeSet::new();
            for cfg in &snapshot.configs {
                for t in &cfg.targets {
                    if t.kind == TargetKind::Deployment {
                        dep_names.insert((cfg.namespace.as_str(), t.name.as_str()));
                    }
                }
            }
            for (ns, name) in dep_names {
                if let Some(w) = winners.get(TargetKind::Deployment, ns, name)
                    && w.mesh_tls
                        .as_ref()
                        .and_then(|t| t.mode)
                        .is_some_and(|m| m == super::tls::TlsMode::Strict)
                {
                    strict_deployments.entry(ns).or_default().insert(name);
                }
            }
        }
        JoinContext {
            cluster_mode: snapshot.tls_mode,
            caller_ns,
            pods,
            own_ns_ips,
            resolved,
            strict_deployments,
            keep_ip: Box::new(keep_ip),
        }
    }

    pub(crate) fn join_service<'s>(
        &'s self,
        lookup: &Lookup<'_>,
        service: &'s Service,
    ) -> ServiceJoin<'s> {
        let slices = lookup
            .slices
            .get(&(service.namespace.as_str(), service.name.as_str()))
            .map_or(&[][..], Vec::as_slice);
        let ns = service.namespace.as_str();
        let own_ns = self.caller_ns.is_none_or(|c| c == ns);
        let strict_deps = self.strict_deployments.get(ns);
        let mut ips: BTreeSet<IpAddr> = BTreeSet::new();
        let mut marked_pods: BTreeSet<(&str, &str)> = BTreeSet::new();
        let mut strict = false;
        for slice in slices {
            for ep in &slice.endpoints {
                let Ok(ip) = ep.ip.parse::<IpAddr>() else {
                    continue;
                };
                if !(self.keep_ip)(ip) {
                    continue;
                }
                if own_ns || !self.own_ns_ips.contains(&ip) {
                    ips.insert(ip);
                }
                if let Some(target) = &ep.pod {
                    let cached = self
                        .pods
                        .get(&(ns, target.name.as_str()))
                        .filter(|p| p.uid == target.uid)
                        .copied();
                    if let Some(pod) = cached
                        && pod.receiver
                        && pod.application.is_some()
                    {
                        marked_pods.insert((pod.name.as_str(), pod.uid.as_str()));
                        if self.cluster_mode == super::tls::TlsMode::Strict {
                            strict = true;
                        }
                    }
                    if !strict
                        && let Some(deps) = strict_deps
                        && pod_matches_any(target.name.as_str(), cached, deps)
                    {
                        strict = true;
                    }
                }
            }
        }
        let mut identities = Vec::new();
        let mut pending = Vec::new();
        for ip in ips {
            match self.resolved.get(&(ns, ip)) {
                Some(IpState::Marked { app, .. }) => {
                    identities.push((ip, *app));
                }
                Some(IpState::Pending) => {
                    pending.push(ip);
                }
                _ => {}
            }
        }
        ServiceJoin {
            namespace: ns,
            identities,
            pending,
            marked_pods: marked_pods.len(),
            strict,
        }
    }
}

fn pod_matches_any(
    pod_name: &str,
    cached: Option<&super::input::Pod>,
    strict_deps: &BTreeSet<&str>,
) -> bool {
    if let Some(pod) = cached
        && let Some(owner) = &pod.owner
    {
        match owner.kind {
            super::input::PodOwnerKind::ReplicaSet => {
                for hash in [&pod.template_hash, &pod.rollout_hash]
                    .into_iter()
                    .flatten()
                {
                    if let Some(name) = super::application::without_hash(&owner.name, hash)
                        && strict_deps.contains(name)
                    {
                        return true;
                    }
                }
            }
            super::input::PodOwnerKind::StatefulSet => {
                if strict_deps.contains(owner.name.as_str()) {
                    return true;
                }
            }
        }
    }
    strict_deps.iter().any(|dep| {
        crate::identity::pod_of_deployment(pod_name, dep)
            || crate::identity::pod_of_statefulset(pod_name, dep)
    })
}

/// What the entries of one namespace add to a map of namespaces: its bytes and their number. It
/// skips an entry that the map `held`, and stops with `None` once the number passes `room`: each
/// Service that does not fit a full view must not cost all its entries.
pub(super) fn entries_delta<T>(
    entries: impl Iterator<Item = T>,
    held: impl Fn(&T) -> bool,
    bytes_of: impl Fn(&T) -> usize,
    namespace: Namespace<'_>,
    room: usize,
) -> Option<(usize, usize)> {
    let (mut bytes, mut count) = (0, 0);
    for entry in entries {
        if held(&entry) {
            continue;
        }
        if count == room {
            return None;
        }
        // `"<namespace>":{}` once, then the entries with their commas.
        bytes += bytes_of(&entry)
            + if count > 0 || namespace.exists {
                1
            } else {
                json_len(namespace.name) + 3 + usize::from(!namespace.first)
            };
        count += 1;
    }
    Some((bytes, count))
}

/// The namespace of the entries, in a map of namespaces.
pub(super) struct Namespace<'a> {
    pub name: &'a str,
    /// The map has it already.
    pub exists: bool,
    /// The map is empty.
    pub first: bool,
}

fn json_len(value: impl Serialize) -> usize {
    serde_json::to_string(&value).unwrap_or_default().len()
}

fn format2_delta(
    identities: &BTreeMap<String, BTreeMap<IpAddr, String>>,
    pending: &BTreeMap<String, BTreeSet<IpAddr>>,
    join: &ServiceJoin<'_>,
    room: usize,
) -> Option<(usize, usize)> {
    let ns = join.namespace;
    let (ids, pend) = (identities.get(ns), pending.get(ns));
    let (id_bytes, id_count) = entries_delta(
        join.identities.iter(),
        |(ip, _)| ids.is_some_and(|m| m.contains_key(ip)),
        |(ip, app)| json_len(ip) + 1 + json_len(app),
        Namespace {
            name: ns,
            exists: ids.is_some(),
            first: identities.is_empty(),
        },
        room,
    )?;
    let (pend_bytes, pend_count) = entries_delta(
        join.pending.iter(),
        |ip| pend.is_some_and(|s| s.contains(ip)),
        |ip| json_len(ip),
        Namespace {
            name: ns,
            exists: pend.is_some(),
            first: pending.is_empty(),
        },
        room - id_count,
    )?;
    Some((id_bytes + pend_bytes, id_count + pend_count))
}

fn apply_join(
    identities: &mut BTreeMap<String, BTreeMap<IpAddr, String>>,
    pending: &mut BTreeMap<String, BTreeSet<IpAddr>>,
    join: ServiceJoin<'_>,
) {
    if !join.identities.is_empty() {
        let ids = identities.entry(join.namespace.to_string()).or_default();
        ids.extend(join.identities.iter().map(|(ip, a)| (*ip, a.to_string())));
    }
    if !join.pending.is_empty() {
        let pend = pending.entry(join.namespace.to_string()).or_default();
        pend.extend(join.pending);
    }
}

/// The running totals of the bounds while Services are added in priority order.
#[derive(Default)]
pub(crate) struct Fit {
    pub bytes: usize,
    pub endpoints: usize,
    /// `pending` of the view while Services enter it: [`Fit::take_pending`] gives the sorted lists.
    pub pending: BTreeMap<String, BTreeSet<IpAddr>>,
    pub skipped: Vec<String>,
    pub truncated: usize,
    pub identities_truncated: usize,
}

impl Fit {
    /// The `pending` of the view, when each Service was placed.
    pub(crate) fn take_pending(&mut self) -> BTreeMap<String, Vec<IpAddr>> {
        std::mem::take(&mut self.pending)
            .into_iter()
            .map(|(ns, ips)| (ns, ips.into_iter().collect()))
            .collect()
    }

    /// Adds `service` with its `routes` when it fits what is left of the bounds, else counts it
    /// as left out and tries the next one.
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        view: &mut View,
        limits: &Limits,
        winners: &Winners<'_>,
        lookup: &Lookup<'_>,
        service: &Service,
        routes: &[&RouteEntry<'_>],
        join_ctx: Option<&JoinContext<'_>>,
    ) {
        let key = service_key(&service.namespace, &service.name);
        let join = join_ctx.map(|ctx| ctx.join_service(lookup, service));
        // Once `max_services` is reached nothing else fits: no need to build the rest.
        let sv = (view.services.len() < limits.max_services).then(|| {
            let config = if view.mesh {
                winners.get(TargetKind::Service, &service.namespace, &service.name)
            } else {
                None
            };
            let mut sv = service_view(lookup, service, effective(config));
            if let Some(j) = &join {
                sv.strict = j.strict;
            }
            if let Some(c) = config {
                sv.generations.insert(
                    format!("mimicconfig/{}/{}@{}", c.namespace, c.name, c.uid),
                    c.generation,
                );
            }
            for e in routes {
                if let Some(rv) = e.compiled.view_for(&key) {
                    sv.routes.push(rv);
                    sv.generations.insert(
                        format!(
                            "httproute/{}/{}@{}",
                            e.route.namespace, e.route.name, e.route.uid
                        ),
                        e.route.generation,
                    );
                }
            }
            sv
        });
        if let (Some(ids), Some(join)) = (&mut view.identities, join) {
            self.place_v2(&mut view.services, ids, limits, key, sv, join);
        } else {
            self.place(&mut view.services, limits, key, sv);
        }
    }

    /// Places `sv` into `services` when its endpoints and serialised bytes fit `limits`.
    pub(crate) fn place(
        &mut self,
        services: &mut BTreeMap<String, ServiceView>,
        limits: &Limits,
        key: String,
        sv: Option<ServiceView>,
    ) {
        let fitted = sv.and_then(|sv| {
            let entry = serde_json::to_string(&key).unwrap_or_default().len()
                + 1
                + serde_json::to_string(&sv).unwrap_or_default().len()
                + usize::from(!services.is_empty());
            let count = sv.endpoint_count();
            (services.len() < limits.max_services
                && self.endpoints + count <= limits.max_endpoints
                && self.bytes + entry <= limits.max_view_bytes)
                .then_some((sv, entry, count))
        });
        match fitted {
            Some((sv, entry, count)) => {
                self.bytes += entry;
                self.endpoints += count;
                services.insert(key, sv);
            }
            None => {
                self.truncated += 1;
                if self.skipped.len() < MAX_SKIPPED_NAMES {
                    self.skipped.push(key);
                }
            }
        }
    }

    /// Places `sv` together with its format-2 `identities`/`pending` entries when all fit.
    pub(crate) fn place_v2(
        &mut self,
        services: &mut BTreeMap<String, ServiceView>,
        identities: &mut BTreeMap<String, BTreeMap<IpAddr, String>>,
        limits: &Limits,
        key: String,
        sv: Option<ServiceView>,
        join: ServiceJoin<'_>,
    ) {
        let marked_pods = join.marked_pods;
        let fitted = sv.and_then(|sv| {
            let room = limits
                .max_endpoints
                .checked_sub(self.endpoints + sv.endpoint_count())?;
            let (j_bytes, j_count) = format2_delta(identities, &self.pending, &join, room)?;
            let svc_bytes = serde_json::to_string(&key).unwrap_or_default().len()
                + 1
                + serde_json::to_string(&sv).unwrap_or_default().len()
                + usize::from(!services.is_empty());
            let entry = svc_bytes + j_bytes;
            let count = sv.endpoint_count() + j_count;
            (services.len() < limits.max_services && self.bytes + entry <= limits.max_view_bytes)
                .then_some((sv, entry, count))
        });
        match fitted {
            Some((sv, entry, count)) => {
                self.bytes += entry;
                self.endpoints += count;
                services.insert(key, sv);
                apply_join(identities, &mut self.pending, join);
            }
            None => {
                self.truncated += 1;
                self.identities_truncated += marked_pods;
                if self.skipped.len() < MAX_SKIPPED_NAMES {
                    self.skipped.push(key);
                }
            }
        }
    }
}

/// Merges a format-1 view onto the last accepted format-2 view (spec §7.13 "A view of format 1
/// after a view of format 2", MTL-40).
///
/// Preserves `identities`, `pending`, `strict` Services, and `tls` from `prev_v2`. An endpoint of a
/// `mesh: true` format-1 view that `prev_v2` does not hold is added to `pending`: one that it held
/// without an entry is unmarked. On `mesh: false`, preserves `prev_v2` Services/ports/endpoints/strict
/// with default policy and without routes or admission.
///
/// Format 1 does not say which Services are strict. Thus a Service is strict too when it names an
/// endpoint of a strict Service of `prev_v2`, unless `prev_v2` held it with this endpoint and said that
/// it is not strict.
///
/// The Services enter within `limits`, as in a view that the controller builds: the strict ones of
/// `prev_v2` first, then its others. Else the next start could not read the saved view, and would lose
/// the mode.
pub fn merge_format1_onto_format2(v1: &View, prev_v2: &View, limits: &Limits) -> View {
    let mut identities = prev_v2.identities.clone().unwrap_or_default();
    let mut fit = Fit {
        pending: prev_v2
            .pending
            .iter()
            .flatten()
            .filter(|(_, ips)| !ips.is_empty())
            .map(|(ns, ips)| (ns.clone(), ips.iter().copied().collect()))
            .collect(),
        ..Fit::default()
    };
    let mut view = View {
        admission: if v1.mesh { v1.admission } else { None },
        cluster: v1.cluster.clone(),
        format: FORMAT_2,
        generations: v1.generations.clone(),
        identities: prev_v2.identities.clone(),
        mesh: v1.mesh,
        mode: v1.mode.clone(),
        pending: prev_v2.pending.clone(),
        services: BTreeMap::new(),
        tls: prev_v2.tls.clone(),
    };
    fit.bytes = view.to_json().len();
    fit.endpoints = view.endpoint_count();

    let mut known: BTreeSet<(&str, IpAddr)> = BTreeSet::new();
    let mut of_strict: BTreeSet<(&str, IpAddr)> = BTreeSet::new();
    for (ns, ips) in prev_v2.identities.iter().flatten() {
        known.extend(ips.keys().map(|ip| (ns.as_str(), *ip)));
    }
    for (key, service) in &prev_v2.services {
        let ns = namespace_of(key);
        known.extend(service.addresses().map(|ip| (ns, ip)));
        if service.strict {
            of_strict.extend(service.addresses().map(|ip| (ns, ip)));
        }
    }

    let from = if v1.mesh { v1 } else { prev_v2 };
    let mut keys: Vec<&String> = from.services.keys().collect();
    // The strict ones, the others of `prev_v2`, the new ones.
    keys.sort_by_key(|key| {
        prev_v2
            .services
            .get(*key)
            .map_or(2, |s| u8::from(!s.strict))
    });
    for key in keys {
        let ns = namespace_of(key);
        let mut service = from.services[key].clone();
        let before = prev_v2.services.get(key);
        let had: BTreeSet<IpAddr> = before.iter().flat_map(|s| s.addresses()).collect();
        service.strict = before.is_some_and(|s| s.strict)
            || service
                .addresses()
                .any(|ip| of_strict.contains(&(ns, ip)) && !had.contains(&ip));
        if !v1.mesh {
            service.policy = super::policy::defaults();
            service.routes = Vec::new();
        }
        let unknown: BTreeSet<IpAddr> = service
            .addresses()
            .filter(|ip| !known.contains(&(ns, *ip)))
            .collect();
        let join = ServiceJoin {
            namespace: ns,
            identities: Vec::new(),
            pending: unknown.into_iter().collect(),
            marked_pods: 0,
            strict: service.strict,
        };
        fit.place_v2(
            &mut view.services,
            &mut identities,
            limits,
            key.clone(),
            Some(service),
            join,
        );
    }
    view.identities = Some(identities);
    view.pending = Some(fit.take_pending());
    leave_out_incomplete_routes(&mut view.services);
    view
}

fn namespace_of(key: &str) -> &str {
    key.split_once('/').map_or(key, |(ns, _)| ns)
}

/// Leaves out each route that names a Service that `services` does not hold, with its generation.
/// Gives the names of these routes.
fn leave_out_incomplete_routes(services: &mut BTreeMap<String, ServiceView>) -> BTreeSet<String> {
    let mut left_out = BTreeSet::new();
    let held: BTreeSet<String> = services.keys().cloned().collect();
    for service in services.values_mut() {
        let ServiceView {
            routes,
            generations,
            ..
        } = service;
        routes.retain(|route| {
            let complete = route.rules.iter().all(|rule| {
                let mirrors = rule.filters.iter().flat_map(|f| &f.mirrors);
                rule.backends
                    .iter()
                    .filter_map(|b| b.service.as_ref())
                    .chain(mirrors.map(|m| &m.service))
                    .all(|name| held.contains(name))
            });
            if !complete {
                let object = format!("httproute/{}@", route.name);
                generations.retain(|key, _| !key.starts_with(&object));
                left_out.insert(route.name.clone());
            }
            complete
        });
    }
    left_out
}
