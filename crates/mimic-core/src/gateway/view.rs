//! The gateway view (spec §7.10 "Gateway view", #457): what the controller sends to the pods of
//! one accepted Gateway. Its listeners in specificity order, their attached routes with their
//! effective hostnames, and the Services those routes name.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use super::attach::Attached;
use super::host::{ANY, MAX_ROUTE_HOSTNAMES, specificity, valid};
use super::{ADMIN_PORT, MAX_LISTENERS};
use crate::mesh::input::{Snapshot, TargetKind};
use crate::mesh::policy::{Winners, effective};
use crate::mesh::route::RuleView;
use crate::mesh::view::{
    AppProtocol, FORMAT, FORMAT_2, Fit, JoinContext, Limits, Lookup, MAX_RULES, MAX_SKIPPED_NAMES,
    ServiceView, check_identities_pending, check_rule, check_service, etag_for, generation_key,
    identities_pending_count, populate_mirror_labels, service_view, short, valid_key,
};

/// `tls` in a gateway view of format 2 (§7.13 "The view, format 2"): mode only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayTlsView {
    pub mode: String,
}

/// Field order is alphabetical in every struct below: the JSON is canonical (sorted keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayView {
    /// `mesh::view::FORMAT` or `FORMAT_2`.
    pub format: u32,
    /// `<namespace>/<name>`.
    pub gateway: String,
    pub generations: BTreeMap<String, i64>,
    /// Format 2 only: namespace -> {ip -> application}.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identities: Option<BTreeMap<String, BTreeMap<IpAddr, String>>>,
    /// Per port, the listeners in specificity order.
    pub listeners: BTreeMap<u16, Vec<ListenerView>>,
    /// Format 2 only: namespace -> sorted pending pod addresses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<BTreeMap<String, Vec<IpAddr>>>,
    /// Mesh Services; `routes` always empty.
    pub services: BTreeMap<String, ServiceView>,
    /// Format 2 only: cluster mesh TLS mode (`mode` only, no `plainPorts`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<GatewayTlsView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListenerView {
    /// Secret names (`HTTPS` listeners only); absent on `HTTP` listeners.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificates: Option<Vec<String>>,
    /// `*`: the listener has no `hostname`.
    pub hostname: String,
    pub name: String,
    /// Oldest first, then by key.
    pub routes: Vec<GatewayRouteView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayRouteView {
    /// The effective hostnames on the listener, sorted.
    pub hostnames: Vec<String>,
    /// `<namespace>/<name>`.
    pub name: String,
    pub rules: Vec<RuleView>,
}

/// A built gateway view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    pub view: GatewayView,
    pub json: String,
    pub etag: String,
    /// Services left out because of a bound.
    pub truncated: usize,
    /// Distinct marked pods left out because a Service did not fit the bounds (format 2).
    pub identities_truncated: usize,
    /// Keys of the first Services left out (at most `MAX_SKIPPED_NAMES`), in order.
    pub skipped: Vec<String>,
    /// Keys of the first routes left out (at most `MAX_SKIPPED_NAMES`), sorted.
    pub skipped_routes: Vec<String>,
}

/// Special addresses left out of the gateway view (§7.10, CVE-2021-25740): unspecified,
/// loopback, link-local, broadcast and multicast, after normalising IPv4-mapped IPv6 addresses.
fn is_special(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
        }
    }
}

/// Longest allowed DNS-1123 subdomain label.
const MAX_DNS_LABEL: usize = 63;
/// Most certificate Secret names on one listener (`GW-106`, spec §7.10).
pub const MAX_LISTENER_CERTIFICATES: usize = 64;
/// Most distinct certificate Secret names across one gateway view (`GW-106`, spec §7.10).
pub const MAX_VIEW_CERTIFICATES: usize = 16;

fn valid_dns_subdomain(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with("*.")
        && valid(name)
        && name.split('.').all(|label| label.len() <= MAX_DNS_LABEL)
}

fn valid_listener_name(name: &str) -> bool {
    valid_dns_subdomain(name)
}

/// Builds the gateway view of `gateway` (`<namespace>/<name>`) in format 1 using fixed
/// `Limits::default()`. Returns `None` when `gateway` is absent from `snapshot` or not accepted.
pub fn build(snapshot: &Snapshot, attached: &Attached, gateway: &str) -> Option<Built> {
    build_format(snapshot, attached, gateway, FORMAT)
}

/// Builds the gateway view of `gateway` (`<namespace>/<name>`) in `format` (`FORMAT` or
/// `FORMAT_2`).
pub fn build_format(
    snapshot: &Snapshot,
    attached: &Attached,
    gateway: &str,
    format: u32,
) -> Option<Built> {
    let is_v2 = format == FORMAT_2;
    let gw = snapshot
        .gateways
        .iter()
        .find(|g| g.accepted && format!("{}/{}", g.namespace, g.name) == gateway)?;
    let attached_listeners = attached.gateways.get(gateway)?;
    let limits = Limits::default();

    struct PendingRoute<'a> {
        created: i64,
        key: String,
        gen_key: String,
        generation: i64,
        placements: Vec<(u16, usize, GatewayRouteView)>,
        targets: Vec<(String, u16)>,
        _marker: std::marker::PhantomData<&'a ()>,
    }

    let mut listeners: BTreeMap<u16, Vec<ListenerView>> = BTreeMap::new();
    let mut kept_names: Vec<(u16, String, Vec<&super::attach::AttachedRoute>)> = Vec::new();
    for (lname, lr) in attached_listeners {
        let hostname = lr.hostname.clone().unwrap_or_else(|| ANY.to_string());
        if (hostname != ANY && !valid(&hostname)) || !valid_listener_name(lname) {
            continue;
        }
        let certificates = if lr.certificates.is_empty() {
            None
        } else {
            let mut seen = BTreeSet::new();
            let deduped: Vec<String> = lr
                .certificates
                .iter()
                .filter(|c| seen.insert((*c).clone()))
                .cloned()
                .collect();
            Some(deduped)
        };
        kept_names.push((lr.port, lname.clone(), lr.routes.iter().collect()));
        listeners.entry(lr.port).or_default().push(ListenerView {
            certificates,
            hostname,
            name: lname.clone(),
            routes: Vec::new(),
        });
    }
    for list in listeners.values_mut() {
        list.sort_by(|a, b| {
            (specificity(&a.hostname), &a.name).cmp(&(specificity(&b.hostname), &b.name))
        });
    }
    let mut slot_of: BTreeMap<(u16, &str), usize> = BTreeMap::new();
    for (port, list) in &listeners {
        for (idx, l) in list.iter().enumerate() {
            slot_of.insert((*port, l.name.as_str()), idx);
        }
    }

    let mut by_route: BTreeMap<(i64, String), PendingRoute<'_>> = BTreeMap::new();
    for (port, lname, routes) in kept_names {
        let Some(&idx) = slot_of.get(&(port, lname.as_str())) else {
            continue;
        };
        for ar in routes {
            let Some(compiled) = attached.compiled.get(&ar.key) else {
                continue;
            };
            if ar.hostnames.is_empty()
                || ar.hostnames.len() > MAX_ROUTE_HOSTNAMES
                || ar.hostnames.iter().any(|h| h != ANY && !valid(h))
            {
                continue;
            }
            let Some((ns, name)) = ar.key.split_once('/') else {
                continue;
            };
            let entry = by_route
                .entry((ar.created, ar.key.clone()))
                .or_insert_with(|| PendingRoute {
                    created: ar.created,
                    key: ar.key.clone(),
                    gen_key: format!("httproute/{ns}/{name}@{}", ar.uid),
                    generation: ar.generation,
                    placements: Vec::new(),
                    targets: compiled.targets(),
                    _marker: std::marker::PhantomData,
                });
            entry.placements.push((
                port,
                idx,
                GatewayRouteView {
                    hostnames: ar.hostnames.clone(),
                    name: ar.key.clone(),
                    rules: compiled.rules().to_vec(),
                },
            ));
        }
    }

    let mut generations = BTreeMap::new();
    generations.insert(
        format!("gateway/{}/{name}@{}", gw.namespace, gw.uid, name = gw.name),
        gw.generation,
    );
    let mut view = GatewayView {
        format: if is_v2 { FORMAT_2 } else { FORMAT },
        gateway: gateway.to_string(),
        generations,
        identities: is_v2.then(BTreeMap::new),
        listeners,
        pending: is_v2.then(BTreeMap::new),
        services: BTreeMap::new(),
        tls: is_v2.then(|| GatewayTlsView {
            mode: snapshot.tls_mode.as_str().to_string(),
        }),
    };

    // Q1: attached routes count in the 4 MiB view bound before Services, oldest first, then by key.
    let mut bytes = view.to_json().len();
    let mut skipped_routes: BTreeSet<String> = BTreeSet::new();
    let mut gen_by_route: BTreeMap<String, String> = BTreeMap::new();
    let mut wanted_services: BTreeSet<String> = BTreeSet::new();

    for (_, pending) in by_route {
        let _ = pending.created;
        let gen_delta = serde_json::to_string(&pending.gen_key)
            .unwrap_or_default()
            .len()
            + 1
            + serde_json::to_string(&pending.generation)
                .unwrap_or_default()
                .len()
            + usize::from(!view.generations.is_empty());
        let mut routes_delta = 0usize;
        for (port, idx, rv) in &pending.placements {
            let list = &view.listeners[port][*idx].routes;
            routes_delta +=
                serde_json::to_string(rv).unwrap_or_default().len() + usize::from(!list.is_empty());
        }
        if bytes + gen_delta + routes_delta <= limits.max_view_bytes {
            bytes += gen_delta + routes_delta;
            view.generations
                .insert(pending.gen_key.clone(), pending.generation);
            gen_by_route.insert(pending.key.clone(), pending.gen_key);
            for (service, _) in &pending.targets {
                wanted_services.insert(service.clone());
            }
            for (port, idx, rv) in pending.placements {
                if let Some(listener) = view
                    .listeners
                    .get_mut(&port)
                    .and_then(|list| list.get_mut(idx))
                {
                    listener.routes.push(rv);
                }
            }
        } else {
            skipped_routes.insert(pending.key);
        }
    }

    let lookup = Lookup::new(snapshot);
    let join_ctx = is_v2.then(|| JoinContext::new(snapshot, None, |ip| !is_special(ip)));
    let winners = Winners::new(&snapshot.configs);
    let mut fit = Fit {
        bytes,
        endpoints: 0,
        skipped: Vec::new(),
        truncated: 0,
        identities_truncated: 0,
    };
    for key in wanted_services {
        let Some((ns, name)) = key.split_once('/') else {
            continue;
        };
        let Some(service) = lookup.services.get(&(ns, name)).copied() else {
            continue;
        };
        let join = join_ctx
            .as_ref()
            .map(|ctx| ctx.join_service(&lookup, service));
        let sv = (view.services.len() < limits.max_services).then(|| {
            let config = winners.get(TargetKind::Service, &service.namespace, &service.name);
            let mut sv = service_view(&lookup, service, effective(config));
            if let Some(j) = &join {
                sv.strict = j.strict;
            }
            if let Some(c) = config {
                sv.generations.insert(
                    format!("mimicconfig/{}/{}@{}", c.namespace, c.name, c.uid),
                    c.generation,
                );
            }
            for (port, view) in &mut sv.ports {
                view.app_protocol = service
                    .ports
                    .iter()
                    .find(|p| p.port == *port)
                    .and_then(|p| p.app_protocol.as_deref())
                    .and_then(AppProtocol::of);
            }
            sv.ips.retain(|ip| !is_special(*ip));
            for eps in sv.endpoints.values_mut() {
                eps.retain(|e| !is_special(e.ip));
            }
            sv
        });
        if let (Some(ids), Some(pend), Some(join)) = (&mut view.identities, &mut view.pending, join)
        {
            fit.place_v2(&mut view.services, ids, pend, &limits, key, sv, join);
        } else {
            fit.place(&mut view.services, &limits, key, sv);
        }
    }

    // Remove any route that names a Service left out by `Fit`.
    let held: BTreeSet<String> = view.services.keys().cloned().collect();
    for list in view.listeners.values_mut() {
        for listener in list {
            listener.routes.retain(|r| {
                let complete = attached
                    .compiled
                    .get(&r.name)
                    .is_some_and(|c| c.targets().iter().all(|(s, _)| held.contains(s)));
                if !complete {
                    skipped_routes.insert(r.name.clone());
                    if let Some(gk) = gen_by_route.get(&r.name) {
                        view.generations.remove(gk);
                    }
                }
                complete
            });
        }
    }

    let json = view.to_json();
    Some(Built {
        etag: etag_for(view.format, &json),
        view,
        json,
        truncated: fit.truncated,
        identities_truncated: fit.identities_truncated,
        skipped: fit.skipped,
        skipped_routes: skipped_routes.into_iter().take(MAX_SKIPPED_NAMES).collect(),
    })
}

impl GatewayView {
    /// The canonical JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Reads a gateway view, refusing what `build` never writes (GW-45).
    pub fn from_json(text: &str) -> Result<GatewayView, String> {
        let limits = Limits::default();
        if text.len() > limits.max_view_bytes {
            return Err(format!("view over {} bytes", limits.max_view_bytes));
        }
        let mut view: GatewayView =
            serde_json::from_str(text).map_err(|e| short(&e.to_string()))?;
        if view.format != FORMAT && view.format != FORMAT_2 {
            return Err(format!("unsupported view format {}", view.format));
        }
        check_identities_pending(
            view.format,
            view.identities.as_ref(),
            view.pending.as_ref(),
            is_special,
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
            if tls.mode.parse::<crate::mesh::tls::TlsMode>().is_err() {
                return Err("unknown tls mode".into());
            }
        }
        if !valid_key(&view.gateway) {
            return Err("gateway key is not <namespace>/<name>".into());
        }
        let mut listener_count = 0usize;
        let mut distinct_certs: BTreeSet<&str> = BTreeSet::new();
        for (&port, list) in &view.listeners {
            if port == 0 || port == ADMIN_PORT {
                return Err(format!("invalid listener port {port}"));
            }
            listener_count = listener_count.saturating_add(list.len());
            if listener_count > MAX_LISTENERS {
                return Err(format!("listeners over {MAX_LISTENERS}"));
            }
            let mut port_has_certs: Option<bool> = None;
            for listener in list {
                if !valid_listener_name(&listener.name) {
                    return Err("a listener name is not valid".into());
                }
                if listener.hostname != ANY && !valid(&listener.hostname) {
                    return Err("a listener hostname is not valid".into());
                }
                let has_certs = listener.certificates.is_some();
                if port_has_certs.is_some_and(|prev| prev != has_certs) {
                    return Err(format!(
                        "port {port} mixes listeners with and without certificates"
                    ));
                }
                port_has_certs = Some(has_certs);
                if let Some(certs) = &listener.certificates {
                    if certs.is_empty() {
                        return Err("listener certificates must not be empty".into());
                    }
                    if certs.len() > MAX_LISTENER_CERTIFICATES {
                        return Err(format!(
                            "listener certificates over {MAX_LISTENER_CERTIFICATES}"
                        ));
                    }
                    for name in certs {
                        if !valid_dns_subdomain(name) {
                            return Err("invalid name in listener certificates".into());
                        }
                        distinct_certs.insert(name.as_str());
                        if distinct_certs.len() > MAX_VIEW_CERTIFICATES {
                            return Err(format!("view certificates over {MAX_VIEW_CERTIFICATES}"));
                        }
                    }
                }
                for route in &listener.routes {
                    if !valid_key(&route.name) {
                        return Err("a route key is not <namespace>/<name>".into());
                    }
                    if route.hostnames.is_empty() {
                        return Err("a route has no hostnames".into());
                    }
                    if route.hostnames.len() > MAX_ROUTE_HOSTNAMES {
                        return Err(format!("route over {MAX_ROUTE_HOSTNAMES} hostnames"));
                    }
                    if route.hostnames.iter().any(|h| h != ANY && !valid(h)) {
                        return Err("a route hostname is not valid".into());
                    }
                    if route.rules.len() > MAX_RULES {
                        return Err(format!("route over {MAX_RULES} rules"));
                    }
                    let held = |service: &str, port: u16| {
                        view.services
                            .get(service)
                            .is_some_and(|s| s.ports.contains_key(&port))
                    };
                    for rule in &route.rules {
                        check_rule(rule, &held)?;
                    }
                }
            }
        }
        if view.services.len() > limits.max_services {
            return Err(format!("view over {} services", limits.max_services));
        }
        let endpoints: usize = view
            .services
            .values()
            .map(ServiceView::endpoint_count)
            .sum::<usize>()
            + identities_pending_count(view.identities.as_ref(), view.pending.as_ref());
        if endpoints > limits.max_endpoints {
            return Err(format!("view over {} endpoints", limits.max_endpoints));
        }
        for (key, service) in &view.services {
            check_service(key, service)?;
            if !service.routes.is_empty() {
                return Err("a gateway service holds routes".into());
            }
            if service.ips.iter().any(|&ip| is_special(ip))
                || service
                    .endpoints
                    .values()
                    .flatten()
                    .any(|e| is_special(e.ip))
            {
                return Err("a gateway endpoint or service ip is a special address".into());
            }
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
        for list in view.listeners.values_mut() {
            for listener in list {
                for route in &mut listener.routes {
                    populate_mirror_labels(&mut route.rules);
                }
            }
        }
        Ok(view)
    }
}
