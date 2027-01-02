//! Pure per-parent `HTTPRoute` diagnostic view (spec §12.57, `GW-157`, #1004).
//!
//! Separates Gateway API `Gateway` parents from GAMMA mesh `Service` parents with zero I/O and
//! deterministic `BTreeMap` ordering so operators can diagnose `Accepted`, `ResolvedRefs`,
//! `Programmed`, `allowedRoutes`, hostname intersection, backend authorization, and observed
//! backend traffic independently.

use std::collections::BTreeMap;

use serde::Serialize;

use super::host;
use crate::condition::Condition;
use crate::mesh::input::{
    GATEWAY_GROUP, ParentGateway, ParentListener, ParentRef, ReferenceGrant, Route,
    RouteNamespaces, Service, Snapshot,
};
use crate::mesh::route::{compile, compile_for_gateway};

/// Observed traffic summary for a backend Service/deployment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TrafficSummary {
    pub observed_requests: u64,
    pub observed_errors: u64,
}

/// Serialized view of a Gateway API condition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConditionView {
    pub status: bool,
    pub reason: String,
    pub message: String,
}

impl From<&Condition> for ConditionView {
    fn from(cond: &Condition) -> Self {
        Self {
            status: cond.ok,
            reason: cond.reason.clone(),
            message: cond.message.clone(),
        }
    }
}

/// Summarized `Programmed` outcome for a parent attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProgrammedView {
    pub status: bool,
    pub reason: String,
}

/// Normalized `parentRef` identifying a Gateway parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParentRefView {
    pub group: String,
    pub kind: String,
    pub namespace: String,
    pub name: String,
    pub section_name: Option<String>,
    pub port: Option<u16>,
}

/// Per-listener attachment diagnosis for one Gateway parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListenerDiagnostic {
    pub name: String,
    pub port: u16,
    pub hostname: Option<String>,
    pub allowed_routes_namespaces: &'static str,
    pub http_route_allowed: bool,
    pub effective_hostnames: Vec<String>,
    pub attached: bool,
    pub rejection_reason: Option<&'static str>,
}

/// Per-backend resolution and traffic summary for a route rule backendRef.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackendDiagnostic {
    pub namespace: String,
    pub name: String,
    pub port: Option<u16>,
    pub weight: u32,
    pub status: &'static str,
    pub traffic: TrafficSummary,
}

/// Diagnostic row for one `HTTPRoute` parent pointing at a `Gateway`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GatewayParentDiagnostic {
    pub route_namespace: String,
    pub route_name: String,
    pub route_hostnames: Vec<String>,
    pub parent_ref: ParentRefView,
    pub gateway_found: bool,
    pub gateway_accepted: bool,
    pub listeners: Vec<ListenerDiagnostic>,
    pub accepted: ConditionView,
    pub resolved_refs: ConditionView,
    pub programmed: ProgrammedView,
    pub backends: Vec<BackendDiagnostic>,
}

/// Diagnostic row for one `HTTPRoute` parent pointing at a GAMMA mesh `Service`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GammaMeshParentDiagnostic {
    pub route_namespace: String,
    pub route_name: String,
    pub service_namespace: String,
    pub service_name: String,
    pub port: Option<u16>,
    pub accepted: ConditionView,
    pub resolved_refs: ConditionView,
    pub programmed: bool,
}

/// Combined diagnostic view separating Gateway API routes from GAMMA mesh routes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RouteDiagnosticView {
    pub gateway_routes: Vec<GatewayParentDiagnostic>,
    pub gamma_mesh_routes: Vec<GammaMeshParentDiagnostic>,
}

fn permitted(
    grants: Option<&[ReferenceGrant]>,
    route_ns: &str,
    backend_ns: &str,
    backend_name: &str,
) -> bool {
    grants.is_some_and(|list| {
        list.iter().any(|g| {
            g.namespace == backend_ns
                && g.from.iter().any(|f| {
                    f.group == GATEWAY_GROUP && f.kind == "HTTPRoute" && f.namespace == route_ns
                })
                && g.to.iter().any(|t| {
                    t.group.is_empty()
                        && t.kind == "Service"
                        && t.name
                            .as_deref()
                            .is_none_or(|n| n.is_empty() || n == backend_name)
                })
        })
    })
}

fn ns_policy_str(policy: RouteNamespaces) -> &'static str {
    match policy {
        RouteNamespaces::Same => "Same",
        RouteNamespaces::All => "All",
    }
}

fn diagnose_gateway_parent(
    route: &Route,
    parent: &ParentRef,
    gateway: Option<&ParentGateway>,
    services: &BTreeMap<String, &Service>,
    grants: Option<&[ReferenceGrant]>,
    traffic: &BTreeMap<String, TrafficSummary>,
) -> GatewayParentDiagnostic {
    let parent_ns = parent
        .namespace
        .clone()
        .unwrap_or_else(|| route.namespace.clone());
    let compiled = compile_for_gateway(
        route,
        &services.values().copied().cloned().collect::<Vec<_>>(),
        grants,
    );
    let mut listeners = Vec::new();
    let mut gateway_found = false;
    let mut gateway_accepted = false;
    let mut any_attached = false;

    let accepted = match gateway {
        None => ConditionView {
            status: false,
            reason: "NoMatchingParent".to_string(),
            message: format!("gateway {parent_ns}/{} not found", parent.name),
        },
        Some(gw) => {
            gateway_found = true;
            gateway_accepted = gw.accepted;
            if !gw.accepted {
                ConditionView {
                    status: false,
                    reason: "NoMatchingParent".to_string(),
                    message: "gateway is not accepted".to_string(),
                }
            } else {
                let candidates: Vec<&ParentListener> = gw
                    .listeners
                    .iter()
                    .filter(|l| parent.section_name.as_ref().is_none_or(|s| *s == l.name))
                    .filter(|l| parent.port.is_none_or(|p| p == l.port))
                    .collect();
                if candidates.is_empty() {
                    ConditionView {
                        status: false,
                        reason: "NoMatchingParent".to_string(),
                        message: "no listener matches sectionName or port".to_string(),
                    }
                } else {
                    let mut any_allowed = false;
                    for l in &candidates {
                        let allowed = l.http_route
                            && (l.namespaces == RouteNamespaces::All
                                || route.namespace == gw.namespace);
                        let effective_hostnames = if allowed {
                            any_allowed = true;
                            host::effective(l.hostname.as_deref(), &route.hostnames)
                        } else {
                            Vec::new()
                        };
                        let attached = allowed && !effective_hostnames.is_empty();
                        any_attached |= attached;
                        let rejection_reason = if !allowed {
                            Some("NotAllowedByListeners")
                        } else if effective_hostnames.is_empty() {
                            Some("NoMatchingListenerHostname")
                        } else {
                            None
                        };
                        listeners.push(ListenerDiagnostic {
                            name: l.name.clone(),
                            port: l.port,
                            hostname: l.hostname.clone(),
                            allowed_routes_namespaces: ns_policy_str(l.namespaces),
                            http_route_allowed: l.http_route,
                            effective_hostnames,
                            attached,
                            rejection_reason,
                        });
                    }
                    if !compiled.programmed {
                        ConditionView::from(compiled.route_accepted())
                    } else if !any_allowed {
                        ConditionView {
                            status: false,
                            reason: "NotAllowedByListeners".to_string(),
                            message: format!(
                                "no listener allows routes from namespace {}",
                                route.namespace
                            ),
                        }
                    } else if !any_attached {
                        ConditionView {
                            status: false,
                            reason: "NoMatchingListenerHostname".to_string(),
                            message: "no listener hostname intersects the route hostnames"
                                .to_string(),
                        }
                    } else {
                        ConditionView::from(compiled.route_accepted())
                    }
                }
            }
        }
    };

    let resolved_refs = ConditionView::from(compiled.resolved_refs());
    let programmed =
        if accepted.status && resolved_refs.status && compiled.programmed && any_attached {
            ProgrammedView {
                status: true,
                reason: "Programmed".to_string(),
            }
        } else if !accepted.status {
            ProgrammedView {
                status: false,
                reason: accepted.reason.clone(),
            }
        } else if !resolved_refs.status {
            ProgrammedView {
                status: false,
                reason: resolved_refs.reason.clone(),
            }
        } else {
            ProgrammedView {
                status: false,
                reason: "UnsupportedValue".to_string(),
            }
        };

    let mut seen_backends = BTreeMap::new();
    for rule in &route.rules {
        for b in &rule.backend_refs {
            let b_ns = b.namespace.as_deref().unwrap_or(&route.namespace);
            let key = format!("{b_ns}/{}", b.name);
            let status = if !b.group.is_empty() || b.kind != "Service" {
                "invalid_kind"
            } else if b_ns != route.namespace && !permitted(grants, &route.namespace, b_ns, &b.name)
            {
                "ref_not_permitted"
            } else {
                match (services.get(&key), b.port) {
                    (Some(svc), Some(port)) if svc.ports.iter().any(|sp| sp.port == port) => {
                        "resolved"
                    }
                    _ => "backend_not_found",
                }
            };
            seen_backends
                .entry((key.clone(), b.port))
                .or_insert(BackendDiagnostic {
                    namespace: b_ns.to_string(),
                    name: b.name.clone(),
                    port: b.port,
                    weight: b.weight.unwrap_or(1),
                    status,
                    traffic: traffic.get(&key).copied().unwrap_or_default(),
                });
        }
    }

    GatewayParentDiagnostic {
        route_namespace: route.namespace.clone(),
        route_name: route.name.clone(),
        route_hostnames: route.hostnames.clone(),
        parent_ref: ParentRefView {
            group: parent.group.clone(),
            kind: parent.kind.clone(),
            namespace: parent_ns,
            name: parent.name.clone(),
            section_name: parent.section_name.clone(),
            port: parent.port,
        },
        gateway_found,
        gateway_accepted,
        listeners,
        accepted,
        resolved_refs,
        programmed,
        backends: seen_backends.into_values().collect(),
    }
}

/// Builds a deterministic per-parent diagnostic view from a snapshot and optional traffic map.
pub fn diagnose_routes(
    snapshot: &Snapshot,
    traffic: &BTreeMap<String, TrafficSummary>,
    namespace: Option<&str>,
) -> RouteDiagnosticView {
    let gateways: BTreeMap<String, &ParentGateway> = snapshot
        .gateways
        .iter()
        .map(|g| (format!("{}/{}", g.namespace, g.name), g))
        .collect();
    let services: BTreeMap<String, &Service> = snapshot
        .services
        .iter()
        .map(|s| (format!("{}/{}", s.namespace, s.name), s))
        .collect();
    let grants = snapshot.grants.as_deref();

    let mut routes: Vec<&Route> = snapshot
        .routes
        .iter()
        .filter(|r| namespace.is_none_or(|ns| r.namespace == ns))
        .collect();
    routes.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));

    let mut gateway_routes = Vec::new();
    let mut gamma_mesh_routes = Vec::new();

    for route in routes {
        let gamma_compiled = compile(route, &snapshot.services, grants);
        for (index, parent) in route.parents.iter().enumerate() {
            if parent.group == GATEWAY_GROUP && parent.kind == "Gateway" {
                let gw_ns = parent.namespace.as_deref().unwrap_or(&route.namespace);
                let gw = gateways.get(&format!("{gw_ns}/{}", parent.name)).copied();
                gateway_routes.push(diagnose_gateway_parent(
                    route, parent, gw, &services, grants, traffic,
                ));
            } else if parent.group.is_empty() && parent.kind == "Service" {
                let svc_ns = parent
                    .namespace
                    .clone()
                    .unwrap_or_else(|| route.namespace.clone());
                let (accepted, resolved_refs) =
                    match gamma_compiled.parents.iter().find(|p| p.index == index) {
                        Some(status) => (
                            ConditionView::from(&status.accepted),
                            ConditionView::from(&status.resolved_refs),
                        ),
                        None => (
                            ConditionView {
                                status: false,
                                reason: "NoMatchingParent".to_string(),
                                message: "service parent not found".to_string(),
                            },
                            ConditionView::from(gamma_compiled.resolved_refs()),
                        ),
                    };
                gamma_mesh_routes.push(GammaMeshParentDiagnostic {
                    route_namespace: route.namespace.clone(),
                    route_name: route.name.clone(),
                    service_namespace: svc_ns,
                    service_name: parent.name.clone(),
                    port: parent.port,
                    programmed: gamma_compiled.programmed
                        && accepted.status
                        && resolved_refs.status,
                    accepted,
                    resolved_refs,
                });
            }
        }
    }

    RouteDiagnosticView {
        gateway_routes,
        gamma_mesh_routes,
    }
}
