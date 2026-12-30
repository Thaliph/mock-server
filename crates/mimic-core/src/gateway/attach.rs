//! Route attachment (spec §7.10 "Route attachment", #457): which `HTTPRoute`s attach to which
//! listener of the mimic Gateways, with their effective hostnames, and the `status.parents`
//! entries of the routes. Pure: the snapshot is the whole input, `now` a parameter.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::{CONTROLLER_NAME, host};
use crate::condition::{Condition, bounded};
use crate::mesh::input::{
    GATEWAY_GROUP, ParentGateway, ParentListener, ParentRef, Route, RouteNamespaces, Snapshot,
};
use crate::mesh::route::{
    CONTROLLER_NAME as MESH_CONTROLLER, Compiled, ParentStatus, compile_for_gateway,
};

/// A route attached to a listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedRoute {
    /// `<namespace>/<name>`.
    pub key: String,
    pub uid: String,
    pub generation: i64,
    pub created: i64,
    /// The effective hostnames on the listener: sorted, distinct, never empty.
    pub hostnames: Vec<String>,
}

/// The routes attached to one listener, oldest first, then by key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerRoutes {
    pub port: u16,
    pub hostname: Option<String>,
    pub certificates: Vec<String>,
    pub routes: Vec<AttachedRoute>,
}

impl ListenerRoutes {
    /// `attachedRoutes` of the listener status.
    pub fn attached_routes(&self) -> u32 {
        u32::try_from(self.routes.len()).unwrap_or(u32::MAX)
    }
}

/// The attachment of one snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attached {
    /// Accepted Gateway key -> listener name -> its routes.
    pub gateways: BTreeMap<String, BTreeMap<String, ListenerRoutes>>,
    /// Route key -> the entries of its Gateway parents, in `parentRefs` order.
    pub parents: BTreeMap<String, Vec<ParentStatus>>,
    /// Route key -> its compilation, for the attached routes only.
    pub compiled: BTreeMap<String, Compiled>,
}

/// The attachment of every route of `snapshot` to its Gateways (§7.10 "Route attachment").
pub fn attach(snapshot: &Snapshot) -> Attached {
    let mut known: BTreeMap<String, &ParentGateway> = BTreeMap::new();
    for g in &snapshot.gateways {
        known.insert(format!("{}/{}", g.namespace, g.name), g);
    }
    let mut gateways: BTreeMap<String, BTreeMap<String, ListenerRoutes>> = known
        .iter()
        .filter(|(_, g)| g.accepted)
        .map(|(key, g)| {
            let listeners = g
                .listeners
                .iter()
                .map(|l| {
                    let routes = ListenerRoutes {
                        port: l.port,
                        hostname: l.hostname.clone(),
                        certificates: l.certificates.clone(),
                        routes: vec![],
                    };
                    (l.name.clone(), routes)
                })
                .collect();
            (key.clone(), listeners)
        })
        .collect();
    // Oldest first, then by key: each listener gets its routes in that order.
    let mut routes: Vec<(i64, String, &Route)> = snapshot
        .routes
        .iter()
        .map(|r| (r.created, format!("{}/{}", r.namespace, r.name), r))
        .collect();
    routes.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));

    let mut parents = BTreeMap::new();
    let mut compiled = BTreeMap::new();
    for (_, key, route) in routes {
        let named: Vec<(usize, &ParentGateway)> = route
            .parents
            .iter()
            .enumerate()
            .filter(|(_, p)| p.group == GATEWAY_GROUP && p.kind == "Gateway")
            .filter_map(|(index, p)| {
                let ns = p.namespace.as_deref().unwrap_or(&route.namespace);
                known.get(&format!("{ns}/{}", p.name)).map(|g| (index, *g))
            })
            .collect();
        if named.is_empty() {
            continue;
        }
        let c = compile_for_gateway(route, &snapshot.services, snapshot.grants.as_deref());
        // (Gateway key, listener name) -> effective hostnames, each listener once.
        let mut joins: BTreeMap<(String, &str), Vec<String>> = BTreeMap::new();
        let mut entries = vec![];
        for (index, gateway) in named {
            let accepted = parent_accepted(route, &route.parents[index], gateway, &c, &mut joins);
            entries.push(ParentStatus {
                index,
                accepted,
                resolved_refs: c.resolved_refs().clone(),
            });
        }
        let attached = !joins.is_empty();
        for ((gateway, listener), hostnames) in joins {
            if let Some(l) = gateways.get_mut(&gateway).and_then(|g| g.get_mut(listener)) {
                l.routes.push(AttachedRoute {
                    key: key.clone(),
                    uid: route.uid.clone(),
                    generation: route.generation,
                    created: route.created,
                    hostnames,
                });
            }
        }
        if attached {
            compiled.insert(key.clone(), c);
        }
        parents.insert(key, entries);
    }
    Attached {
        gateways,
        parents,
        compiled,
    }
}

/// The `Accepted` condition of the Gateway parent `parent` of `route`: the first of the six
/// cases of §7.10 that applies. Adds the listeners the parent attaches the route to `joins`.
fn parent_accepted<'g>(
    route: &Route,
    parent: &ParentRef,
    gateway: &'g ParentGateway,
    compiled: &Compiled,
    joins: &mut BTreeMap<(String, &'g str), Vec<String>>,
) -> Condition {
    if !gateway.accepted {
        return Condition::refused("NoMatchingParent", "gateway is not accepted".into());
    }
    let candidates: Vec<&ParentListener> = gateway
        .listeners
        .iter()
        .filter(|l| parent.section_name.as_ref().is_none_or(|s| *s == l.name))
        .filter(|l| parent.port.is_none_or(|p| p == l.port))
        .collect();
    if candidates.is_empty() {
        return Condition::refused(
            "NoMatchingParent",
            "no listener matches sectionName or port".into(),
        );
    }
    if !compiled.programmed {
        return compiled.route_accepted().clone();
    }
    let allowing: Vec<&ParentListener> = candidates
        .into_iter()
        .filter(|l| {
            l.http_route
                && (l.namespaces == RouteNamespaces::All || route.namespace == gateway.namespace)
        })
        .collect();
    if allowing.is_empty() {
        return Condition::refused(
            "NotAllowedByListeners",
            bounded(&format!(
                "no listener allows routes from namespace {}",
                route.namespace
            )),
        );
    }
    let key = format!("{}/{}", gateway.namespace, gateway.name);
    let mut attached = false;
    for l in allowing {
        let hostnames = host::effective(l.hostname.as_deref(), &route.hostnames);
        if !hostnames.is_empty() {
            attached = true;
            joins.insert((key.clone(), l.name.as_str()), hostnames);
        }
    }
    if !attached {
        return Condition::refused(
            "NoMatchingListenerHostname",
            "no listener hostname intersects the route hostnames".into(),
        );
    }
    compiled.route_accepted().clone()
}

/// `status.parents` holds at most this many entries in the CRD.
pub const MAX_PARENTS: usize = 32;

/// What to do with the status of one route.
#[derive(Debug, Clone, PartialEq)]
pub enum RoutePlan {
    /// The cluster holds mimic's entries already (up to `lastTransitionTime` of unchanged
    /// conditions).
    Keep,
    /// The whole `status.parents` to write.
    Write(Vec<Value>),
    /// The list would exceed the 32 entries of the CRD.
    TooMany,
}

/// `parent` as the route writes it, which is how its entry is told from another.
fn parent_ref(p: &ParentRef) -> Value {
    let mut value = json!({"group": p.group, "kind": p.kind, "name": p.name});
    if let Some(namespace) = &p.namespace {
        value["namespace"] = json!(namespace);
    }
    if let Some(section) = &p.section_name {
        value["sectionName"] = json!(section);
    }
    if let Some(port) = p.port {
        value["port"] = json!(port);
    }
    value
}

/// An entry of one of mimic's two controllers: the mesh (Service parents) or the Gateway.
pub fn is_mimic(entry: &Value) -> bool {
    entry["controllerName"] == MESH_CONTROLLER || entry["controllerName"] == CONTROLLER_NAME
}

/// Decides what to write for `route`, given mimic's `entries` (`controllerName`, conditions)
/// and the `status.parents` the cluster holds. The entries of other controllers are kept as
/// they are and in their order, mimic's follow in `parentRefs` order; the previous entry of
/// each is the one of the same `controllerName` and `parentRef`. `now` (RFC 3339, seconds) is
/// the time of the conditions that change.
pub fn plan_parents(
    route: &Route,
    entries: &[(&str, &ParentStatus)],
    observed: &[Value],
    now: &str,
) -> RoutePlan {
    let mut sorted: Vec<&(&str, &ParentStatus)> = entries.iter().collect();
    sorted.sort_by_key(|(_, status)| status.index);
    let ours: Vec<Value> = sorted
        .into_iter()
        .filter_map(|(controller, status)| {
            let parent_ref = parent_ref(route.parents.get(status.index)?);
            let before = observed
                .iter()
                .find(|e| e["controllerName"] == *controller && e["parentRef"] == parent_ref);
            let previous = |kind: &str| {
                before
                    .and_then(|e| e["conditions"].as_array())
                    .and_then(|list| list.iter().find(|c| c["type"] == kind))
            };
            let generation = route.generation;
            Some(json!({
                "parentRef": parent_ref,
                "controllerName": controller,
                "conditions": [
                    status.accepted.to_json("Accepted", generation, previous("Accepted"), now),
                    status.resolved_refs.to_json("ResolvedRefs", generation,
                        previous("ResolvedRefs"), now),
                ],
            }))
        })
        .collect();
    let held: Vec<&Value> = observed.iter().filter(|e| is_mimic(e)).collect();
    if held.len() == ours.len() && held.iter().zip(&ours).all(|(a, b)| *a == b) {
        return RoutePlan::Keep;
    }
    let mut list: Vec<Value> = observed.iter().filter(|e| !is_mimic(e)).cloned().collect();
    list.extend(ours);
    if list.len() > MAX_PARENTS {
        RoutePlan::TooMany
    } else {
        RoutePlan::Write(list)
    }
}
