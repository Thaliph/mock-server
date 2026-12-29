//! GW-157: pure per-parent HTTP route diagnostic view (#1004).

use std::collections::BTreeMap;

use super::diagnose::{TrafficSummary, diagnose_routes};
use crate::mesh::input::{
    BackendRef, GATEWAY_GROUP, GrantFrom, GrantTo, ParentGateway, ParentListener, ParentRef,
    ReferenceGrant, Route, RouteMatch, RouteNamespaces, RouteRule, Service, ServicePort, Snapshot,
    TargetPort,
};

fn svc(ns: &str, name: &str, port: u16) -> Service {
    Service {
        namespace: ns.to_string(),
        name: name.to_string(),
        cluster_ips: vec![],
        ports: vec![ServicePort {
            port,
            name: None,
            target_port: TargetPort::Number(port),
            app_protocol: None,
        }],
    }
}

fn gw(ns: &str, name: &str, hostname: Option<&str>, namespaces: RouteNamespaces) -> ParentGateway {
    ParentGateway {
        namespace: ns.to_string(),
        name: name.to_string(),
        uid: "gw-uid".to_string(),
        generation: 1,
        accepted: true,
        listeners: vec![ParentListener {
            name: "http".to_string(),
            port: 80,
            hostname: hostname.map(ToOwned::to_owned),
            namespaces,
            http_route: true,
            certificates: vec![],
        }],
    }
}

fn gw_parent(ns: &str, name: &str, section: Option<&str>) -> ParentRef {
    ParentRef {
        group: GATEWAY_GROUP.to_string(),
        kind: "Gateway".to_string(),
        namespace: Some(ns.to_string()),
        name: name.to_string(),
        section_name: section.map(ToOwned::to_owned),
        port: None,
    }
}

fn route(
    ns: &str,
    name: &str,
    parents: Vec<ParentRef>,
    hostnames: Vec<&str>,
    backend_ns: Option<&str>,
    backend_name: &str,
    backend_port: Option<u16>,
) -> Route {
    Route {
        namespace: ns.to_string(),
        name: name.to_string(),
        uid: format!("uid-{name}"),
        generation: 1,
        created: 1,
        parents,
        hostnames: hostnames.into_iter().map(ToOwned::to_owned).collect(),
        rules: vec![RouteRule {
            name: None,
            matches: vec![RouteMatch::default()],
            backend_refs: vec![BackendRef {
                group: String::new(),
                kind: "Service".to_string(),
                namespace: backend_ns.map(ToOwned::to_owned),
                name: backend_name.to_string(),
                port: backend_port,
                weight: Some(1),
                has_filters: false,
            }],
            filters: vec![],
            request_timeout: None,
            backend_request_timeout: None,
            has_retry: false,
        }],
        unknown_fields: vec![],
        oversize: false,
    }
}

#[test]
fn gw_157_distinct_reasons_for_ref_not_permitted_hostname_mismatch_and_missing_backend() {
    let snapshot = Snapshot {
        gateways: vec![gw(
            "edge",
            "public",
            Some("api.example.com"),
            RouteNamespaces::All,
        )],
        services: vec![svc("backend", "orders", 8080)],
        grants: Some(vec![]),
        routes: vec![
            // Accepted on listener, cross-namespace backend without ReferenceGrant.
            route(
                "app",
                "no-grant",
                vec![gw_parent("edge", "public", Some("http"))],
                vec!["api.example.com"],
                Some("backend"),
                "orders",
                Some(8080),
            ),
            // Hostname does not match listener hostname.
            route(
                "app",
                "bad-host",
                vec![gw_parent("edge", "public", Some("http"))],
                vec!["other.example.com"],
                Some("app"),
                "missing",
                Some(8080),
            ),
            // Accepted on listener, backend service missing in same namespace.
            route(
                "app",
                "missing-backend",
                vec![gw_parent("edge", "public", Some("http"))],
                vec!["api.example.com"],
                None,
                "ghost",
                Some(8080),
            ),
        ],
        ..Snapshot::default()
    };

    let view = diagnose_routes(&snapshot, &BTreeMap::new(), None);
    assert_eq!(view.gateway_routes.len(), 3);
    let by_name: BTreeMap<&str, _> = view
        .gateway_routes
        .iter()
        .map(|r| (r.route_name.as_str(), r))
        .collect();

    let no_grant = by_name["no-grant"];
    assert!(no_grant.accepted.status);
    assert!(!no_grant.resolved_refs.status);
    assert_eq!(no_grant.resolved_refs.reason, "RefNotPermitted");
    assert!(!no_grant.programmed.status);
    assert_eq!(no_grant.programmed.reason, "RefNotPermitted");
    assert_eq!(no_grant.backends[0].status, "ref_not_permitted");

    let bad_host = by_name["bad-host"];
    assert!(!bad_host.accepted.status);
    assert_eq!(bad_host.accepted.reason, "NoMatchingListenerHostname");
    assert!(!bad_host.programmed.status);
    assert_eq!(bad_host.programmed.reason, "NoMatchingListenerHostname");
    assert_eq!(
        bad_host.listeners[0].rejection_reason,
        Some("NoMatchingListenerHostname")
    );

    let missing = by_name["missing-backend"];
    assert!(missing.accepted.status);
    assert!(!missing.resolved_refs.status);
    assert_eq!(missing.resolved_refs.reason, "BackendNotFound");
    assert!(!missing.programmed.status);
    assert_eq!(missing.programmed.reason, "BackendNotFound");
    assert_eq!(missing.backends[0].status, "backend_not_found");
}

#[test]
fn gw_157_listener_allowed_routes_no_matching_parent_and_programmed_with_traffic() {
    let snapshot = Snapshot {
        gateways: vec![
            gw(
                "edge",
                "same-ns",
                Some("*.example.com"),
                RouteNamespaces::Same,
            ),
            gw(
                "edge",
                "public",
                Some("*.example.com"),
                RouteNamespaces::All,
            ),
        ],
        services: vec![svc("backend", "orders", 8080)],
        grants: Some(vec![ReferenceGrant {
            namespace: "backend".to_string(),
            from: vec![GrantFrom {
                group: GATEWAY_GROUP.to_string(),
                kind: "HTTPRoute".to_string(),
                namespace: "app".to_string(),
            }],
            to: vec![GrantTo {
                group: String::new(),
                kind: "Service".to_string(),
                name: Some("orders".to_string()),
            }],
        }]),
        routes: vec![
            route(
                "app",
                "denied-ns",
                vec![gw_parent("edge", "same-ns", Some("http"))],
                vec!["orders.example.com"],
                Some("backend"),
                "orders",
                Some(8080),
            ),
            route(
                "app",
                "unknown-gw",
                vec![gw_parent("edge", "does-not-exist", None)],
                vec!["orders.example.com"],
                Some("backend"),
                "orders",
                Some(8080),
            ),
            route(
                "app",
                "healthy",
                vec![gw_parent("edge", "public", Some("http"))],
                vec!["orders.example.com"],
                Some("backend"),
                "orders",
                Some(8080),
            ),
        ],
        ..Snapshot::default()
    };
    let mut traffic = BTreeMap::new();
    traffic.insert(
        "backend/orders".to_string(),
        TrafficSummary {
            observed_requests: 42,
            observed_errors: 3,
        },
    );

    let view = diagnose_routes(&snapshot, &traffic, None);
    let by_name: BTreeMap<&str, _> = view
        .gateway_routes
        .iter()
        .map(|r| (r.route_name.as_str(), r))
        .collect();

    assert_eq!(
        by_name["denied-ns"].accepted.reason,
        "NotAllowedByListeners"
    );
    assert!(!by_name["denied-ns"].programmed.status);
    assert_eq!(
        by_name["denied-ns"].programmed.reason,
        "NotAllowedByListeners"
    );

    assert!(!by_name["unknown-gw"].gateway_found);
    assert_eq!(by_name["unknown-gw"].accepted.reason, "NoMatchingParent");
    assert!(!by_name["unknown-gw"].programmed.status);

    let healthy = by_name["healthy"];
    assert!(healthy.gateway_found);
    assert!(healthy.gateway_accepted);
    assert!(healthy.accepted.status);
    assert!(healthy.resolved_refs.status);
    assert!(healthy.programmed.status);
    assert_eq!(healthy.programmed.reason, "Programmed");
    assert_eq!(healthy.backends[0].status, "resolved");
    assert_eq!(healthy.backends[0].traffic.observed_requests, 42);
    assert_eq!(healthy.backends[0].traffic.observed_errors, 3);
}

#[test]
fn gw_157_separates_gateway_parents_from_gamma_mesh_service_parents_and_filters_namespace() {
    let gamma_parent = ParentRef {
        group: String::new(),
        kind: "Service".to_string(),
        namespace: Some("app".to_string()),
        name: "orders".to_string(),
        section_name: None,
        port: Some(8080),
    };
    let snapshot = Snapshot {
        gateways: vec![gw("edge", "public", None, RouteNamespaces::All)],
        services: vec![svc("app", "orders", 8080), svc("other", "billing", 8080)],
        routes: vec![
            route(
                "app",
                "mixed",
                vec![gw_parent("edge", "public", Some("http")), gamma_parent],
                vec!["orders.example.com"],
                None,
                "orders",
                Some(8080),
            ),
            route(
                "other",
                "billing-gw",
                vec![gw_parent("edge", "public", Some("http"))],
                vec!["billing.example.com"],
                None,
                "billing",
                Some(8080),
            ),
        ],
        ..Snapshot::default()
    };

    let all = diagnose_routes(&snapshot, &BTreeMap::new(), None);
    assert_eq!(all.gateway_routes.len(), 2);
    assert_eq!(all.gamma_mesh_routes.len(), 1);
    assert_eq!(all.gamma_mesh_routes[0].service_name, "orders");
    assert!(all.gamma_mesh_routes[0].programmed);

    let filtered = diagnose_routes(&snapshot, &BTreeMap::new(), Some("app"));
    assert_eq!(filtered.gateway_routes.len(), 1);
    assert_eq!(filtered.gateway_routes[0].route_name, "mixed");
    assert_eq!(filtered.gamma_mesh_routes.len(), 1);
}
