//! The Map tab (spec §7.5, *Map tab*): the graph of which deployment calls which, built from
//! the stored outbound counters and the watched Services, laid out in layers and rendered as
//! SVG. Pure and deterministic: the same inputs in any order give the same bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use crate::mesh::input::{Snapshot, TargetKind};
use crate::mesh::policy::{Winners, consents};

mod layout;
mod render;

/// What one deployment sent to one authority: the stored counters, summed over its statuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub authority: String,
    pub exchanges: u64,
    /// The exchanges whose recorded status is 5xx or non-zero `grpc-status`.
    pub errors: u64,
    /// Recorded `origin.dst` addresses of the outbound scope (used as fallback when `authority`
    /// does not resolve to an in-cluster Service, e.g. reverse proxy preserving client `Host`).
    pub dsts: Vec<String>,
}

/// Read state of one deployment's stored outbound report (#976).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReportStatus {
    #[default]
    Ok,
    Empty,
    Unreadable,
}

impl ReportStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ReportStatus::Ok => "ok",
            ReportStatus::Empty => "empty",
            ReportStatus::Unreadable => "unreadable",
        }
    }
}

/// Confidence of how an edge's target was resolved (#972).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Resolution {
    Unknown,
    Inferred,
    Confirmed,
}

impl Resolution {
    pub fn as_str(self) -> &'static str {
        match self {
            Resolution::Unknown => "unknown",
            Resolution::Inferred => "inferred",
            Resolution::Confirmed => "confirmed",
        }
    }
}

/// A deployment with stored data and what it called.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub namespace: String,
    pub deployment: String,
    pub calls: Vec<Call>,
    pub status: ReportStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_deployments: usize,
    pub max_others: usize,
    pub max_edges: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_deployments: 1000,
            max_others: 200,
            max_edges: 2000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Deployment,
    Service,
    External,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub kind: Kind,
    pub namespace: String,
    pub name: String,
    pub label: String,
    pub layer: usize,
    pub x: i64,
    pub y: i64,
    pub href: Option<String>,
    pub report_status: Option<ReportStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub exchanges: u64,
    pub errors: u64,
    pub error_permille: u64,
    pub declared: bool,
    pub resolution: Resolution,
    pub authorities: Vec<String>,
    pub origin_dsts: Vec<String>,
    pub href: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dropped {
    pub nodes: usize,
    pub edges: usize,
}

/// Retention window (in hours) for bounded 1-minute map call buckets (#973, #1007).
pub const WINDOWED_RETENTION_HOURS: u32 = 24;

/// Retention-window boundary metadata for a rendered map (#1007).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapRetention {
    pub windowed_hours: u32,
    pub report_retention_seconds: Option<u64>,
    pub out_of_retention: bool,
    pub boundary_reason: Option<String>,
}

impl Default for MapRetention {
    fn default() -> MapRetention {
        MapRetention {
            windowed_hours: WINDOWED_RETENTION_HOURS,
            report_retention_seconds: None,
            out_of_retention: false,
            boundary_reason: None,
        }
    }
}

/// Computes whether the latest push age crosses the requested window or store retention boundary.
pub fn compute_retention(
    window: &str,
    age_seconds: Option<u64>,
    report_retention_seconds: Option<u64>,
) -> MapRetention {
    let windowed_secs = u64::from(WINDOWED_RETENTION_HOURS) * 3_600;
    let (out_of_retention, boundary_reason) = match age_seconds {
        Some(age) if window != "cumulative" && age > windowed_secs => (
            true,
            Some(format!(
                "Latest push is {age}s old, past the {WINDOWED_RETENTION_HOURS}h windowed bucket retention."
            )),
        ),
        Some(age) => match report_retention_seconds {
            Some(ttl) if ttl > 0 && age > ttl => (
                true,
                Some(format!(
                    "Latest push is {age}s old, past the {ttl}s store retention."
                )),
            ),
            _ => (false, None),
        },
        None => (false, None),
    };
    MapRetention {
        windowed_hours: WINDOWED_RETENTION_HOURS,
        report_retention_seconds,
        out_of_retention,
        boundary_reason,
    }
}

/// Data source, scope, and freshness metadata for a rendered map (#973).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapMeta {
    pub window: String,
    pub data_source: String,
    pub namespace: Option<String>,
    pub generated_at: Option<String>,
    pub latest_push_at: Option<String>,
    pub age_seconds: Option<u64>,
    pub mesh_synced: bool,
    pub retention: MapRetention,
}

impl Default for MapMeta {
    fn default() -> MapMeta {
        MapMeta {
            window: "cumulative".to_string(),
            data_source: "valkey_reports".to_string(),
            namespace: None,
            generated_at: None,
            latest_push_at: None,
            age_seconds: None,
            mesh_synced: false,
            retention: MapRetention::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Map {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub dropped: Dropped,
    pub unreadable: usize,
    pub truncated: bool,
    pub meta: MapMeta,
    pub width: i64,
    pub height: i64,
}

/// The height and width of a node's box in the layout.
pub const NODE_H: i64 = 36;
pub const NODE_W: i64 = 200;

/// An authority is cut here before it is used anywhere (spec §7.5).
const MAX_AUTHORITY: usize = 255;

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Deployment => "deployment",
            Kind::Service => "service",
            Kind::External => "external",
        }
    }
}

/// `text` cut to at most `max` characters, on a character boundary.
fn truncate(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// `text` shown in at most `max` characters: the rest is replaced by `…`.
fn ellipsize(text: &str, max: usize) -> String {
    if text.chars().nth(max).is_none() {
        return text.to_string();
    }
    format!("{}…", truncate(text, max - 1))
}

/// A DNS-1123 label.
fn label_ok(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

/// What an authority resolves to.
enum Target {
    /// A Kubernetes Service, as `(namespace, name, resolution)`.
    Service(String, String, Resolution),
    /// A Deployment without a watched Service (only used for short names), as `(namespace, name, resolution)`.
    Deployment(String, String, Resolution),
    External,
}

/// What resolution reads: the watched Services and the deployments with data.
struct Context<'a> {
    has_mesh: bool,
    services: BTreeSet<(&'a str, &'a str)>,
    ips: BTreeMap<String, (&'a str, &'a str)>,
    deployments: BTreeSet<(&'a str, &'a str)>,
}

/// The host of an authority, lower-cased, without port, brackets or final dot.
fn host_of(authority: &str) -> String {
    let lower = authority.to_ascii_lowercase();
    let host = match lower
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
    {
        Some((inner, _)) => inner,
        None if lower.matches(':').count() == 1 => lower.split_once(':').map_or(&*lower, |h| h.0),
        None => &lower,
    };
    host.strip_suffix('.').unwrap_or(host).to_string()
}

/// The rules of spec §7.5, *Map tab* (#968, #972).
fn resolve(authority: &str, caller: &str, ctx: &Context<'_>) -> Target {
    let host = host_of(authority);
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ctx.ips.get(&ip.to_string()) {
            Some((ns, name)) => Target::Service(
                (*ns).to_string(),
                (*name).to_string(),
                Resolution::Confirmed,
            ),
            None => Target::External,
        };
    }
    let labels: Vec<&str> = host.split('.').collect();
    if !labels.iter().all(|l| label_ok(l)) {
        return Target::External;
    }
    let svc_or_dep = |ns: &str, name: &str| {
        if ctx.services.contains(&(ns, name)) {
            Target::Service(ns.to_string(), name.to_string(), Resolution::Confirmed)
        } else if ctx.deployments.contains(&(ns, name)) {
            Target::Deployment(ns.to_string(), name.to_string(), Resolution::Inferred)
        } else {
            Target::External
        }
    };
    match labels.as_slice() {
        [name] => svc_or_dep(caller, name),
        [name, ns] => svc_or_dep(ns, name),
        [name, ns, "svc"] | [name, ns, "svc", "cluster", "local"] => {
            if ctx.has_mesh {
                if ctx.services.contains(&(ns, name)) {
                    Target::Service(
                        (*ns).to_string(),
                        (*name).to_string(),
                        Resolution::Confirmed,
                    )
                } else {
                    Target::External
                }
            } else {
                Target::Service((*ns).to_string(), (*name).to_string(), Resolution::Inferred)
            }
        }
        _ => Target::External,
    }
}

/// Whether the caller's winning `MimicConfig` declares the Service and its namespace consents
/// (spec §7.9); true when nothing is checked.
fn declared(
    mesh: Option<(&Snapshot, &Winners<'_>)>,
    caller: (&str, &str),
    service: (&str, &str),
) -> bool {
    let Some((snapshot, winners)) = mesh else {
        return true;
    };
    if caller.0 == service.0 {
        return true;
    }
    winners
        .get(TargetKind::Deployment, caller.0, caller.1)
        .and_then(|c| c.destinations.as_ref())
        .is_some_and(|dests| {
            dests
                .iter()
                .any(|d| d.namespace == service.0 && d.name == service.1)
        })
        && consents(snapshot.grants.as_deref(), caller.0, service.0, service.1)
}

/// `(exchanges, errors, dsts)` per authority.
type Sums<'a> = BTreeMap<&'a str, (u64, u64, BTreeSet<&'a str>)>;

struct Weight {
    exchanges: u64,
    errors: u64,
    declared: bool,
    resolution: Resolution,
    authorities: BTreeSet<String>,
    origin_dsts: BTreeSet<String>,
}

fn href_deployment(namespace: &str, deployment: &str) -> String {
    format!(
        "/ui/workloads/{}/{}",
        render::percent(namespace),
        render::percent(deployment)
    )
}

fn href_endpoints(namespace: &str, deployment: &str, authorities: &[String]) -> String {
    let base = format!(
        "/ui/endpoints?deployment={}%2F{}",
        render::percent(namespace),
        render::percent(deployment)
    );
    if authorities.is_empty() {
        base
    } else {
        format!(
            "{base}&authority={}",
            render::percent(&authorities.join(","))
        )
    }
}

/// The map of `sources`; `mesh` is the hub's snapshot once its lists are complete (`None`: the
/// mesh is off or not listed yet, nothing is flagged and only names resolve).
pub fn build(sources: &[Source], mesh: Option<&Snapshot>, limits: &Limits) -> Map {
    build_with_diagnostics(sources, mesh, limits, 0, 0)
}

/// Like [`build`], adding `unread` deployments skipped before reading into `dropped.nodes`.
pub fn build_with_unread(
    sources: &[Source],
    mesh: Option<&Snapshot>,
    limits: &Limits,
    unread: usize,
) -> Map {
    build_with_diagnostics(sources, mesh, limits, unread, 0)
}

/// Like [`build_with_unread`], also including `unreadable_meta` skipped metadata entries (#976).
pub fn build_with_diagnostics(
    sources: &[Source],
    mesh: Option<&Snapshot>,
    limits: &Limits,
    unread: usize,
    unreadable_meta: usize,
) -> Map {
    // What each deployment sent to each authority, summed over duplicated sources and calls.
    let mut called: BTreeMap<(&str, &str), Sums> = BTreeMap::new();
    let mut statuses: BTreeMap<(&str, &str), ReportStatus> = BTreeMap::new();
    for source in sources {
        let key = (source.namespace.as_str(), source.deployment.as_str());
        let entry = statuses.entry(key).or_insert(source.status);
        if source.status > *entry {
            *entry = source.status;
        }
        let calls = called.entry(key).or_default();
        for call in &source.calls {
            let sum = calls
                .entry(truncate(&call.authority, MAX_AUTHORITY))
                .or_default();
            sum.0 = sum.0.saturating_add(call.exchanges);
            sum.1 = sum.1.saturating_add(call.errors);
            for dst in &call.dsts {
                sum.2.insert(truncate(dst, MAX_AUTHORITY));
            }
        }
    }
    let mut services: Vec<_> = mesh.map_or(&[][..], |m| &m.services[..]).iter().collect();
    services.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    let mut ctx = Context {
        has_mesh: mesh.is_some(),
        services: services
            .iter()
            .map(|s| (s.namespace.as_str(), s.name.as_str()))
            .collect(),
        ips: BTreeMap::new(),
        deployments: called.keys().copied().collect(),
    };
    for s in &services {
        for ip in s
            .cluster_ips
            .iter()
            .filter_map(|ip| ip.parse::<IpAddr>().ok())
        {
            ctx.ips
                .entry(ip.to_string())
                .or_insert((&s.namespace, &s.name));
        }
    }
    let mut slices: Vec<_> = mesh.map_or(&[][..], |m| &m.slices[..]).iter().collect();
    slices.sort_by(|a, b| {
        (&a.namespace, &a.service, &a.name).cmp(&(&b.namespace, &b.service, &b.name))
    });
    for slice in &slices {
        for ep in &slice.endpoints {
            if let Ok(ip) = ep.ip.parse::<IpAddr>() {
                // ClusterIPs were inserted first, so they always win over EndpointSlice pod IPs.
                ctx.ips
                    .entry(ip.to_string())
                    .or_insert((&slice.namespace, &slice.service));
            }
        }
    }
    let winners = mesh.map(|m| Winners::new(&m.configs));
    let checked = mesh.zip(winners.as_ref());
    let kept: BTreeSet<(&str, &str)> = called
        .keys()
        .copied()
        .take(limits.max_deployments)
        .collect();
    let unreadable = unreadable_meta.saturating_add(
        kept.iter()
            .filter(|key| statuses.get(*key).copied() == Some(ReportStatus::Unreadable))
            .count(),
    );
    let mut dropped = Dropped {
        nodes: (called.len() - kept.len()).saturating_add(unread),
        edges: 0,
    };

    // Services always stay svc:<ns>/<name> so a homonymous Deployment never hijacks them (#968).
    let service_target = |sns: &str,
                          name: &str,
                          ns: &str,
                          dep: &str,
                          resolution: Resolution,
                          leaves: &mut BTreeMap<String, Node>| {
        let node = Node {
            id: format!("svc:{sns}/{name}"),
            kind: Kind::Service,
            label: format!("{sns}/{name}"),
            namespace: sns.to_string(),
            name: name.to_string(),
            layer: 0,
            x: 0,
            y: 0,
            href: None,
            report_status: None,
        };
        let id = node.id.clone();
        leaves.entry(id.clone()).or_insert(node);
        (id, declared(checked, (ns, dep), (sns, name)), resolution)
    };

    // The edges between node ids, before the bounds.
    let mut edges: BTreeMap<(String, String), Weight> = BTreeMap::new();
    let mut leaves: BTreeMap<String, Node> = BTreeMap::new();
    for (&(ns, dep), calls) in &called {
        let from = format!("dep:{ns}/{dep}");
        for (&authority, (exchanges, errors, dsts)) in calls {
            let (to, flagged, resolution) = match resolve(authority, ns, &ctx) {
                Target::Service(sns, name, resolution) => {
                    service_target(&sns, &name, ns, dep, resolution, &mut leaves)
                }
                Target::Deployment(dns, dname, resolution) => {
                    (format!("dep:{dns}/{dname}"), true, resolution)
                }
                Target::External => {
                    let mut matched: BTreeSet<(&str, &str)> = BTreeSet::new();
                    let mut unmatched = false;
                    for dst in dsts {
                        match host_of(dst)
                            .parse::<IpAddr>()
                            .ok()
                            .and_then(|ip| ctx.ips.get(&ip.to_string()).copied())
                        {
                            Some(svc) => {
                                matched.insert(svc);
                            }
                            None => {
                                unmatched = true;
                            }
                        }
                    }
                    if matched.len() == 1 && !unmatched {
                        let (sns, name) = matched.into_iter().next().expect("single service");
                        service_target(sns, name, ns, dep, Resolution::Inferred, &mut leaves)
                    } else {
                        let node = Node {
                            id: format!("ext:{authority}"),
                            kind: Kind::External,
                            namespace: String::new(),
                            name: authority.to_string(),
                            label: authority.to_string(),
                            layer: 0,
                            x: 0,
                            y: 0,
                            href: None,
                            report_status: None,
                        };
                        let id = node.id.clone();
                        leaves.entry(id.clone()).or_insert(node);
                        (id, true, Resolution::Unknown)
                    }
                }
            };
            if to == from {
                continue;
            }
            let weight = edges.entry((from.clone(), to)).or_insert(Weight {
                exchanges: 0,
                errors: 0,
                declared: flagged,
                resolution,
                authorities: BTreeSet::new(),
                origin_dsts: BTreeSet::new(),
            });
            weight.exchanges = weight.exchanges.saturating_add(*exchanges);
            weight.errors = weight.errors.saturating_add(*errors);
            weight.resolution = weight.resolution.min(resolution);
            weight.authorities.insert(authority.to_string());
            for dst in dsts {
                weight.origin_dsts.insert((*dst).to_string());
            }
        }
    }

    // Bounds: an edge with a dropped deployment at an end goes first, then the lightest other
    // nodes with their edges, then the lightest edges.
    let is_kept = |id: &str| match id.strip_prefix("dep:").and_then(|r| r.split_once('/')) {
        Some((ns, dep)) => kept.contains(&(ns, dep)),
        None => true,
    };
    let before = edges.len();
    edges.retain(|(from, to), _| is_kept(from) && is_kept(to));
    dropped.edges += before - edges.len();
    let mut totals: BTreeMap<&str, u64> = BTreeMap::new();
    for ((_, to), w) in &edges {
        if leaves.contains_key(to) {
            let total = totals.entry(to).or_default();
            *total = total.saturating_add(w.exchanges);
        }
    }
    let mut ranked: Vec<(&str, u64)> = totals.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let others: BTreeSet<String> = ranked
        .iter()
        .take(limits.max_others)
        .map(|(id, _)| (*id).to_string())
        .collect();
    dropped.nodes += ranked.len() - others.len();
    let before = edges.len();
    edges.retain(|(_, to), _| !leaves.contains_key(to) || others.contains(to));
    dropped.edges += before - edges.len();
    let mut ordered: Vec<((String, String), Weight)> = edges.into_iter().collect();
    ordered.sort_by(|a, b| b.1.exchanges.cmp(&a.1.exchanges).then(a.0.cmp(&b.0)));
    if ordered.len() > limits.max_edges {
        dropped.edges += ordered.len() - limits.max_edges;
        ordered.truncate(limits.max_edges);
    }
    ordered.sort_by(|a, b| a.0.cmp(&b.0));
    let referenced: BTreeSet<&str> = ordered.iter().map(|((_, to), _)| to.as_str()).collect();
    dropped.nodes += others
        .iter()
        .filter(|id| !referenced.contains(id.as_str()))
        .count();

    let mut nodes: BTreeMap<String, Node> = kept
        .iter()
        .map(|&(ns, dep)| {
            let id = format!("dep:{ns}/{dep}");
            let report_status = Some(statuses.get(&(ns, dep)).copied().unwrap_or_default());
            let node = Node {
                id: id.clone(),
                kind: Kind::Deployment,
                namespace: ns.to_string(),
                name: dep.to_string(),
                label: format!("{ns}/{dep}"),
                layer: 0,
                x: 0,
                y: 0,
                href: Some(href_deployment(ns, dep)),
                report_status,
            };
            (id, node)
        })
        .collect();
    for id in &referenced {
        if let Some(node) = leaves.remove(*id) {
            nodes.insert(node.id.clone(), node);
        }
    }
    let edges: Vec<Edge> = ordered
        .into_iter()
        .map(|((from, to), w)| {
            let authorities: Vec<String> = w.authorities.into_iter().collect();
            let origin_dsts: Vec<String> = w.origin_dsts.into_iter().collect();
            let href = match from.strip_prefix("dep:").and_then(|r| r.split_once('/')) {
                Some((ns, dep)) => href_endpoints(ns, dep, &authorities),
                None => String::new(),
            };
            Edge {
                error_permille: u64::try_from(
                    u128::from(w.errors) * 1000 / u128::from(w.exchanges.max(1)),
                )
                .unwrap_or(u64::MAX),
                from,
                to,
                exchanges: w.exchanges,
                errors: w.errors,
                declared: w.declared,
                resolution: w.resolution,
                authorities,
                origin_dsts,
                href,
            }
        })
        .collect();
    let truncated = dropped.nodes > 0 || dropped.edges > 0;
    let mut map = Map {
        nodes: nodes.into_values().collect(),
        edges,
        dropped,
        unreadable,
        truncated,
        meta: MapMeta::default(),
        width: 0,
        height: 0,
    };
    layout::place(&mut map);
    map
}

impl Map {
    /// Retains only deployment and Service nodes in `namespace`, edges from `namespace` to
    /// `namespace` or `ext:`, and external nodes referenced by those edges, then recomputes layout.
    pub fn filter_namespace(&mut self, namespace: &str) {
        let allowed_in_ns: BTreeSet<String> = self
            .nodes
            .iter()
            .filter(|n| n.kind != Kind::External && n.namespace == namespace)
            .map(|n| n.id.clone())
            .collect();
        self.edges.retain(|e| {
            allowed_in_ns.contains(&e.from)
                && (allowed_in_ns.contains(&e.to) || e.to.starts_with("ext:"))
        });
        let referenced_ext: BTreeSet<String> = self
            .edges
            .iter()
            .filter(|e| e.to.starts_with("ext:"))
            .map(|e| e.to.clone())
            .collect();
        self.nodes.retain(|n| {
            if n.kind == Kind::External {
                referenced_ext.contains(&n.id)
            } else {
                allowed_in_ns.contains(&n.id)
            }
        });
        self.meta.namespace = Some(namespace.to_string());
        self.relayout();
    }

    /// Recomputes node coordinates and SVG canvas dimensions after filtering.
    pub fn relayout(&mut self) {
        layout::place(self);
    }

    /// The JSON answer of `GET /v1/map`: sorted keys, so the same map is the same bytes.
    pub fn to_json(&self) -> String {
        render::json(self)
    }

    /// The SVG of the map.
    pub fn to_svg(&self) -> String {
        render::svg(self)
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_prop;
