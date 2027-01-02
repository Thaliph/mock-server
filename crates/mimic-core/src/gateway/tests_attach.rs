//! GW-40 to GW-42 and GW-46: the attachment of routes to the listeners of mimic Gateways and
//! their `status.parents` entries (spec §7.10 "Route attachment").

use proptest::prelude::*;
use serde_json::{Value, json};

use super::CONTROLLER_NAME as GATEWAY_CONTROLLER;
use super::attach::{Attached, MAX_PARENTS, RoutePlan, attach, plan_parents};
use super::testkit::{gateway_parent, parent_gateway, parent_listener, shuffle};
use crate::condition::Condition;
use crate::mesh::input::*;
use crate::mesh::route::{CONTROLLER_NAME as MESH_CONTROLLER, ParentStatus, compile};
use crate::mesh::testkit::{backend, http_svc, parent, route_at, snapshot, to_backends};

const NOW: &str = "2026-11-26T10:00:00Z";
const OLD: &str = "2026-11-01T08:00:00Z";
const OTHER: &str = "example.com/other";

/// `shop/web` (`http` 80 and `alt` 8080, no hostname, `Same`), `shop/down` (not accepted), the
/// Services `shop/store`, `other/own` and `risk/scoring`. `raw` (`TCP`) is not accepted, so it is
/// not in the input.
fn fixture() -> Snapshot {
    let mut s = snapshot();
    s.services = vec![
        http_svc("shop", "store", "10.96.0.1"),
        http_svc("other", "own", "10.96.0.2"),
        http_svc("risk", "scoring", "10.96.0.3"),
    ];
    let mut down = parent_gateway("shop", "down", vec![]);
    down.accepted = false;
    s.gateways = vec![
        parent_gateway(
            "shop",
            "web",
            vec![
                parent_listener("http", 80, None),
                parent_listener("alt", 8080, None),
            ],
        ),
        down,
    ];
    s
}

/// A route of `ns`, created at `created`, to the Service of its namespace.
fn route(ns: &str, name: &str, created: i64, parents: Vec<ParentRef>) -> Route {
    let own = if ns == "other" { "own" } else { "store" };
    route_at(
        ns,
        name,
        created,
        parents,
        vec![to_backends(vec![backend(None, own, 80, None)])],
    )
}

fn web(section: Option<&str>, port: Option<u16>) -> ParentRef {
    gateway_parent(None, "web", section, port)
}

fn with(routes: Vec<Route>) -> Attached {
    let mut s = fixture();
    s.routes = routes;
    attach(&s)
}

fn cond(ok: bool, reason: &str, message: &str) -> Condition {
    Condition {
        ok,
        reason: reason.into(),
        message: message.into(),
    }
}

fn accepted_ok() -> Condition {
    cond(true, "Accepted", "")
}

fn entries<'a>(a: &'a Attached, key: &str) -> &'a [ParentStatus] {
    a.parents.get(key).map_or(&[], Vec::as_slice)
}

fn first(a: &Attached, key: &str) -> Condition {
    entries(a, key)
        .first()
        .unwrap_or_else(|| panic!("no Gateway parent entry for {key}"))
        .accepted
        .clone()
}

/// The keys of the routes attached to `listener` of `shop/web`.
fn on<'a>(a: &'a Attached, listener: &str) -> Vec<&'a str> {
    a.gateways["shop/web"][listener]
        .routes
        .iter()
        .map(|r| r.key.as_str())
        .collect()
}

const NO_LISTENER: &str = "no listener matches sectionName or port";
const NOT_ACCEPTED: &str = "gateway is not accepted";
const NO_HOSTNAME: &str = "no listener hostname intersects the route hostnames";

fn url_rewrite() -> RouteFilter {
    RouteFilter {
        kind: "URLRewrite".into(),
        request_header_modifier: None,
        response_header_modifier: None,
        request_mirror: None,
        request_redirect: None,
    }
}

#[test]
fn gw_40_a_parent_without_group_and_kind_names_a_gateway_of_the_route_namespace() {
    let a = with(vec![route("shop", "r", 1, vec![web(None, None)])]);
    let got = entries(&a, "shop/r");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].index, 0);
    assert_eq!(got[0].accepted, accepted_ok());
    assert_eq!(got[0].resolved_refs, cond(true, "ResolvedRefs", ""));
    assert_eq!(on(&a, "http"), ["shop/r"]);
    assert_eq!(on(&a, "alt"), ["shop/r"]);
    assert!(a.compiled.contains_key("shop/r"));
}

#[test]
fn gw_40_section_name_and_port_select_the_listeners() {
    let a = with(vec![
        route("shop", "by-section", 1, vec![web(Some("alt"), None)]),
        route("shop", "by-port", 2, vec![web(None, Some(80))]),
        route("shop", "both", 3, vec![web(Some("alt"), Some(80))]),
        route("shop", "both-ok", 4, vec![web(Some("alt"), Some(8080))]),
    ]);
    assert_eq!(on(&a, "alt"), ["shop/by-section", "shop/both-ok"]);
    assert_eq!(on(&a, "http"), ["shop/by-port"]);
    assert_eq!(first(&a, "shop/by-section"), accepted_ok());
    assert_eq!(first(&a, "shop/by-port"), accepted_ok());
    assert_eq!(
        first(&a, "shop/both"),
        cond(false, "NoMatchingParent", NO_LISTENER)
    );
    assert!(!a.compiled.contains_key("shop/both"));
}

#[test]
fn gw_40_a_listener_that_is_not_accepted_or_a_gateway_that_is_not_accepted() {
    let a = with(vec![
        route("shop", "raw", 1, vec![web(Some("raw"), None)]),
        route(
            "shop",
            "down",
            2,
            vec![gateway_parent(None, "down", None, None)],
        ),
    ]);
    assert_eq!(
        first(&a, "shop/raw"),
        cond(false, "NoMatchingParent", NO_LISTENER)
    );
    assert_eq!(
        first(&a, "shop/down"),
        cond(false, "NoMatchingParent", NOT_ACCEPTED)
    );
    // A Gateway that is not accepted holds no listener.
    assert!(!a.gateways.contains_key("shop/down"));
    assert!(on(&a, "http").is_empty() && on(&a, "alt").is_empty());
}

#[test]
fn gw_40_parents_outside_the_input_get_no_entry() {
    let empty_group = ParentRef {
        group: String::new(),
        ..web(None, None)
    };
    let other_kind = ParentRef {
        kind: "Other".into(),
        ..web(None, None)
    };
    let a = with(vec![route(
        "shop",
        "r",
        1,
        vec![
            gateway_parent(None, "missing", None, None),
            gateway_parent(None, "foreign", None, None),
            gateway_parent(Some("unlisted"), "web", None, None),
            empty_group,
            other_kind,
        ],
    )]);
    assert!(!a.parents.contains_key("shop/r"), "{:?}", a.parents);
    assert!(!a.compiled.contains_key("shop/r"));
    assert!(on(&a, "http").is_empty() && on(&a, "alt").is_empty());
}

#[test]
fn gw_40_the_service_parent_entry_is_unchanged() {
    let s = fixture();
    let both = route(
        "shop",
        "r",
        1,
        vec![parent(None, "store", None), web(Some("http"), None)],
    );
    let only_service = Route {
        parents: vec![parent(None, "store", None)],
        ..both.clone()
    };
    // The mesh writes the entry of the Service, the gateway its own only.
    let mesh = compile(&both, &s.services, s.grants.as_deref());
    let alone = compile(&only_service, &s.services, s.grants.as_deref());
    assert_eq!(mesh.parents, alone.parents);
    assert_eq!(mesh.parents.len(), 1);
    let a = with(vec![both]);
    assert!(a.compiled["shop/r"].parents.is_empty());
    let got = entries(&a, "shop/r");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].index, 1);
    assert_eq!(got[0].accepted, accepted_ok());
}

#[test]
fn gw_40_the_first_case_applies() {
    let mut s = fixture();
    s.gateways.push(parent_gateway(
        "shop",
        "hosts",
        vec![parent_listener("a", 80, Some("a.com"))],
    ));
    // 1 before 2.
    let down = route(
        "shop",
        "down",
        1,
        vec![gateway_parent(None, "down", Some("nope"), Some(1))],
    );
    // 2 before 3.
    let mut raw = route("shop", "raw", 2, vec![web(Some("raw"), None)]);
    raw.rules[0].filters = vec![url_rewrite()];
    // 3 before 4.
    let mut rewrite = route(
        "other",
        "rewrite",
        3,
        vec![gateway_parent(Some("shop"), "web", Some("http"), None)],
    );
    rewrite.rules[0].filters = vec![url_rewrite()];
    // 4 before 5.
    let mut far = route(
        "other",
        "far",
        4,
        vec![gateway_parent(Some("shop"), "hosts", None, None)],
    );
    far.hostnames = vec!["b.com".into()];
    // 5 before 6.
    let mut near = route(
        "shop",
        "near",
        5,
        vec![gateway_parent(None, "hosts", None, None)],
    );
    near.hostnames = vec!["b.com".into()];
    s.routes = vec![down, raw, rewrite, far, near];
    let a = attach(&s);
    assert_eq!(
        first(&a, "shop/down"),
        cond(false, "NoMatchingParent", NOT_ACCEPTED)
    );
    assert_eq!(
        first(&a, "shop/raw"),
        cond(false, "NoMatchingParent", NO_LISTENER)
    );
    assert_eq!(
        first(&a, "other/rewrite"),
        cond(
            false,
            "UnsupportedValue",
            "unsupported: rules[0].filters[0].type: URLRewrite"
        )
    );
    assert_eq!(
        first(&a, "other/far"),
        cond(
            false,
            "NotAllowedByListeners",
            "no listener allows routes from namespace other"
        )
    );
    assert_eq!(
        first(&a, "shop/near"),
        cond(false, "NoMatchingListenerHostname", NO_HOSTNAME)
    );
    assert!(a.compiled.is_empty(), "{:?}", a.compiled.keys());
}

#[test]
fn gw_40_a_route_with_retry_is_accepted_with_the_retry_message() {
    let mut r = route("shop", "r", 1, vec![web(Some("http"), None)]);
    r.rules[0].has_retry = true;
    let a = with(vec![r]);
    assert_eq!(
        first(&a, "shop/r"),
        cond(true, "Accepted", "retry is configured by MimicConfig")
    );
    assert_eq!(on(&a, "http"), ["shop/r"]);
}

#[test]
fn gw_41_from_same_and_from_all() {
    let r = route(
        "other",
        "r",
        1,
        vec![gateway_parent(Some("shop"), "web", Some("http"), None)],
    );
    let a = with(vec![r.clone()]);
    assert_eq!(
        first(&a, "other/r"),
        cond(
            false,
            "NotAllowedByListeners",
            "no listener allows routes from namespace other"
        )
    );
    assert!(on(&a, "http").is_empty());
    // A route of the Gateway's namespace attaches with `Same`.
    let a = with(vec![route("shop", "r", 1, vec![web(Some("http"), None)])]);
    assert_eq!(on(&a, "http"), ["shop/r"]);

    let mut s = fixture();
    s.gateways[0].listeners[0].namespaces = RouteNamespaces::All;
    s.routes = vec![r];
    let a = attach(&s);
    assert_eq!(first(&a, "other/r"), accepted_ok());
    assert_eq!(on(&a, "http"), ["other/r"]);
    assert!(on(&a, "alt").is_empty());
}

#[test]
fn gw_41_a_listener_without_http_route_allows_nothing() {
    let mut s = fixture();
    s.gateways[0].listeners[0].http_route = false;
    s.routes = vec![route("shop", "r", 1, vec![web(Some("http"), None)])];
    let a = attach(&s);
    assert_eq!(
        first(&a, "shop/r"),
        cond(
            false,
            "NotAllowedByListeners",
            "no listener allows routes from namespace shop"
        )
    );
    assert!(on(&a, "http").is_empty());
    // The other candidate still allows the route.
    s.routes = vec![route("shop", "r", 1, vec![web(None, None)])];
    let a = attach(&s);
    assert_eq!(first(&a, "shop/r"), accepted_ok());
    assert_eq!((on(&a, "http"), on(&a, "alt")), (vec![], vec!["shop/r"]));
}

#[test]
fn gw_41_an_unsupported_route_attaches_nowhere() {
    let s = fixture();
    let mut r = route("shop", "r", 1, vec![web(None, None)]);
    r.rules[0].filters = vec![url_rewrite()];
    let a = with(vec![r.clone()]);
    let compiled = compile(&r, &s.services, s.grants.as_deref());
    assert_eq!(&first(&a, "shop/r"), compiled.route_accepted());
    assert_eq!(
        first(&a, "shop/r"),
        cond(
            false,
            "UnsupportedValue",
            "unsupported: rules[0].filters[0].type: URLRewrite"
        )
    );
    for listener in a.gateways["shop/web"].values() {
        assert_eq!(listener.attached_routes(), 0);
    }
    assert!(!a.compiled.contains_key("shop/r"));
}

#[test]
fn gw_142_a_redirect_attaches_to_the_gateway_and_not_to_the_service() {
    let mut r = route(
        "shop",
        "r",
        1,
        vec![web(Some("http"), None), parent(None, "store", None)],
    );
    r.rules[0].backend_refs.clear();
    r.rules[0].filters = vec![RouteFilter {
        kind: "RequestRedirect".into(),
        request_redirect: Some(Redirect::default()),
        ..url_rewrite()
    }];
    let s = Snapshot {
        routes: vec![r.clone()],
        ..fixture()
    };
    let a = attach(&s);
    assert_eq!(first(&a, "shop/r"), accepted_ok());
    assert_eq!(on(&a, "http"), ["shop/r"]);
    let mesh = compile(&r, &s.services, None);
    assert_eq!(mesh.parents.len(), 1);
    assert_eq!(mesh.parents[0].accepted.reason, "UnsupportedValue");
}

#[test]
fn gw_41_an_invalid_backend_attaches_with_ref_not_permitted() {
    let r = route_at(
        "shop",
        "r",
        1,
        vec![web(Some("http"), None)],
        vec![to_backends(vec![backend(
            Some("risk"),
            "scoring",
            80,
            None,
        )])],
    );
    let a = with(vec![r]);
    let got = &entries(&a, "shop/r")[0];
    assert_eq!(got.accepted, accepted_ok());
    assert_eq!(
        got.resolved_refs,
        cond(false, "RefNotPermitted", "risk/scoring")
    );
    assert_eq!(a.gateways["shop/web"]["http"].attached_routes(), 1);
    assert!(a.compiled.contains_key("shop/r"));
}

#[test]
fn gw_41_attached_routes_counts_routes() {
    let count = |routes: Vec<Route>| with(routes).gateways["shop/web"]["http"].attached_routes();
    assert_eq!(count(vec![]), 0);
    assert_eq!(
        count(vec![route("shop", "a", 1, vec![web(Some("http"), None)])]),
        1
    );
    let routes = vec![
        route("shop", "c", 3, vec![web(Some("http"), None)]),
        route(
            "shop",
            "a",
            1,
            vec![web(Some("http"), None), web(None, Some(80))],
        ),
        route("shop", "b", 1, vec![web(Some("http"), None)]),
    ];
    assert_eq!(count(routes.clone()), 3);
    // Oldest first, then by key; the route with two parents once.
    assert_eq!(on(&with(routes), "http"), ["shop/a", "shop/b", "shop/c"]);
    // A refused parent does not count.
    assert_eq!(
        count(vec![route(
            "shop",
            "x",
            1,
            vec![web(Some("http"), Some(8080))]
        )]),
        0
    );
}

#[test]
fn gw_41_an_attached_route_carries_its_identity() {
    let a = with(vec![route("shop", "r", 7, vec![web(Some("http"), None)])]);
    let got = &a.gateways["shop/web"]["http"];
    assert_eq!((got.port, got.hostname.as_deref()), (80, None));
    let r = &got.routes[0];
    assert_eq!(
        (
            r.key.as_str(),
            r.uid.as_str(),
            r.generation,
            r.created,
            r.hostnames.clone()
        ),
        ("shop/r", "uid-r", 3, 7, vec!["*".to_string()])
    );
    assert_eq!(a.compiled["shop/r"].name(), "shop/r");
}

#[test]
fn gw_42_an_attached_route_holds_its_effective_hostnames() {
    let mut s = fixture();
    s.gateways[0]
        .listeners
        .push(parent_listener("wild", 80, Some("*.example.com")));
    let mut r = route("shop", "r", 1, vec![web(None, Some(80))]);
    r.hostnames = vec!["b.org".into(), "a.example.com".into()];
    s.routes = vec![r];
    let a = attach(&s);
    assert_eq!(first(&a, "shop/r"), accepted_ok());
    let hostnames = |listener: &str| a.gateways["shop/web"][listener].routes[0].hostnames.clone();
    assert_eq!(hostnames("wild"), ["a.example.com"]);
    assert_eq!(hostnames("http"), ["a.example.com", "b.org"]);
    assert_eq!(
        a.gateways["shop/web"]["wild"].hostname.as_deref(),
        Some("*.example.com")
    );
}

#[test]
fn gw_42_no_intersection_gives_no_matching_listener_hostname() {
    let mut s = fixture();
    s.gateways.push(parent_gateway(
        "shop",
        "hosts",
        vec![
            parent_listener("wild", 80, Some("*.example.com")),
            parent_listener("a", 81, Some("a.com")),
        ],
    ));
    let at = |name: &str, section: &str, hostname: &str| {
        let mut r = route(
            "shop",
            name,
            1,
            vec![gateway_parent(None, "hosts", Some(section), None)],
        );
        r.hostnames = vec![hostname.into()];
        r
    };
    s.routes = vec![
        at("apex", "wild", "example.com"),
        at("b", "a", "b.com"),
        at("ok", "a", "a.com"),
    ];
    let a = attach(&s);
    for key in ["shop/apex", "shop/b"] {
        assert_eq!(
            first(&a, key),
            cond(false, "NoMatchingListenerHostname", NO_HOSTNAME),
            "{key}"
        );
    }
    assert_eq!(first(&a, "shop/ok"), accepted_ok());
    assert_eq!(a.gateways["shop/hosts"]["wild"].attached_routes(), 0);
    assert_eq!(a.gateways["shop/hosts"]["a"].attached_routes(), 1);
}

#[test]
fn gw_42_invalid_hostnames_attach_nowhere() {
    let mut s = fixture();
    s.gateways[0]
        .listeners
        .push(parent_listener("upper", 9090, Some("API.example.com")));
    let mut many = route("shop", "many", 1, vec![web(Some("http"), None)]);
    many.hostnames = (0..17).map(|i| format!("h{i}.example.com")).collect();
    let upper = route("shop", "upper", 2, vec![web(Some("upper"), None)]);
    s.routes = vec![many, upper];
    let a = attach(&s);
    for key in ["shop/many", "shop/upper"] {
        assert_eq!(
            first(&a, key),
            cond(false, "NoMatchingListenerHostname", NO_HOSTNAME),
            "{key}"
        );
    }
    assert_eq!(a.gateways["shop/web"]["upper"].attached_routes(), 0);
}

// GW-46: the entries to write.

fn ok_pair(generation: i64, at: &str) -> Vec<Value> {
    vec![
        json!({"lastTransitionTime": at, "message": "", "observedGeneration": generation,
               "reason": "Accepted", "status": "True", "type": "Accepted"}),
        json!({"lastTransitionTime": at, "message": "", "observedGeneration": generation,
               "reason": "ResolvedRefs", "status": "True", "type": "ResolvedRefs"}),
    ]
}

fn gateway_ref(section: &str) -> Value {
    json!({"group": GATEWAY_GROUP, "kind": "Gateway", "name": "web", "sectionName": section})
}

fn store_ref() -> Value {
    json!({"group": "", "kind": "Service", "name": "store"})
}

fn other_entry(i: usize) -> Value {
    json!({"parentRef": {"group": "", "kind": "Service", "name": format!("o{i}")},
           "controllerName": OTHER, "conditions": [], "futureField": [i]})
}

/// Every entry of mimic for `r` in the fixture: the mesh ones first, so that the order of the
/// list comes from `index` alone.
fn plan(r: &Route, observed: &[Value], now: &str) -> RoutePlan {
    let mut s = fixture();
    s.routes = vec![r.clone()];
    let a = attach(&s);
    let compiled = compile(r, &s.services, s.grants.as_deref());
    let mut list: Vec<(&str, &ParentStatus)> = compiled
        .parents
        .iter()
        .map(|p| (MESH_CONTROLLER, p))
        .collect();
    let key = format!("{}/{}", r.namespace, r.name);
    list.extend(entries(&a, &key).iter().map(|p| (GATEWAY_CONTROLLER, p)));
    plan_parents(r, &list, observed, now)
}

fn written(plan: RoutePlan) -> Vec<Value> {
    match plan {
        RoutePlan::Write(list) => list,
        other => panic!("not a write: {other:?}"),
    }
}

fn three() -> Route {
    route(
        "shop",
        "r",
        1,
        vec![
            web(Some("alt"), None),
            parent(None, "store", None),
            web(Some("http"), None),
        ],
    )
}

#[test]
fn gw_46_entries_follow_other_controllers_in_parent_order() {
    let list = written(plan(&three(), &[other_entry(0)], NOW));
    assert_eq!(list.len(), 4);
    assert_eq!(list[0], other_entry(0));
    let want = [
        (GATEWAY_CONTROLLER, gateway_ref("alt")),
        (MESH_CONTROLLER, store_ref()),
        (GATEWAY_CONTROLLER, gateway_ref("http")),
    ];
    for (got, (controller, parent_ref)) in list[1..].iter().zip(want) {
        assert_eq!(
            got,
            &json!({"conditions": ok_pair(3, NOW), "controllerName": controller,
                    "parentRef": parent_ref})
        );
    }
    // The other controller's entries stay first, whatever the observed order.
    let observed = [list[1].clone(), other_entry(0), list[3].clone()];
    assert_eq!(written(plan(&three(), &observed, NOW)), list);
    // The parent `namespace` and `port`, as written.
    let r = route(
        "shop",
        "p",
        1,
        vec![gateway_parent(Some("shop"), "web", None, Some(80))],
    );
    let list = written(plan(&r, &[], NOW));
    assert_eq!(
        list[0]["parentRef"],
        json!({"group": GATEWAY_GROUP, "kind": "Gateway", "name": "web", "namespace": "shop",
               "port": 80})
    );
}

#[test]
fn gw_46_last_transition_time_follows_rte_14() {
    let r = route_at(
        "shop",
        "r",
        1,
        vec![web(Some("http"), None)],
        vec![to_backends(vec![backend(
            Some("risk"),
            "scoring",
            80,
            None,
        )])],
    );
    let held = |controller: &str, at: &str| {
        json!({"parentRef": gateway_ref("http"), "controllerName": controller, "conditions": [
            {"lastTransitionTime": at, "message": "", "observedGeneration": 2,
             "reason": "Earlier", "status": "True", "type": "Accepted"},
            {"lastTransitionTime": at, "message": "", "observedGeneration": 2,
             "reason": "ResolvedRefs", "status": "True", "type": "ResolvedRefs"}]})
    };
    // A mesh entry with the same `parentRef` comes first: the previous entry is found by the
    // pair (controller, parentRef), not by the parentRef alone.
    let observed = [
        held(MESH_CONTROLLER, "2026-10-01T00:00:00Z"),
        held(GATEWAY_CONTROLLER, OLD),
    ];
    let list = written(plan(&r, &observed, NOW));
    assert_eq!(
        list,
        [
            json!({"controllerName": GATEWAY_CONTROLLER, "parentRef": gateway_ref("http"),
                "conditions": [
            {"lastTransitionTime": OLD, "message": "", "observedGeneration": 3,
             "reason": "Accepted", "status": "True", "type": "Accepted"},
            {"lastTransitionTime": NOW, "message": "risk/scoring", "observedGeneration": 3,
             "reason": "RefNotPermitted", "status": "False", "type": "ResolvedRefs"}]})
        ]
    );
    assert_eq!(plan(&r, &list, "2026-11-27T00:00:00Z"), RoutePlan::Keep);
}

#[test]
fn gw_46_33_entries_give_no_patch() {
    let others = |n: usize| (0..n).map(other_entry).collect::<Vec<_>>();
    assert_eq!(MAX_PARENTS, 32);
    assert_eq!(plan(&three(), &others(30), NOW), RoutePlan::TooMany);
    let list = written(plan(&three(), &others(29), NOW));
    assert_eq!(list.len(), 32);
}

#[test]
fn gw_46_a_stale_gateway_entry_is_removed() {
    let r = route("shop", "r", 1, vec![parent(None, "store", None)]);
    let stale = json!({"parentRef": gateway_ref("http"), "controllerName": GATEWAY_CONTROLLER,
                       "conditions": ok_pair(3, OLD)});
    let list = written(plan(&r, &[other_entry(0), stale], NOW));
    assert_eq!(
        list,
        [
            other_entry(0),
            json!({"conditions": ok_pair(3, NOW), "controllerName": MESH_CONTROLLER,
                   "parentRef": store_ref()})
        ]
    );
    // Without any mimic entry to write, a stale one alone is removed too.
    let none = route("shop", "n", 1, vec![]);
    let stale = json!({"parentRef": gateway_ref("http"), "controllerName": GATEWAY_CONTROLLER,
                       "conditions": ok_pair(3, OLD)});
    assert_eq!(
        written(plan(&none, &[stale, other_entry(1)], NOW)),
        [other_entry(1)]
    );
    assert_eq!(plan(&none, &[other_entry(1)], NOW), RoutePlan::Keep);
}

// GW-41 properties.

const HOSTS: [&str; 5] = [
    "a.example.com",
    "b.example.com",
    "*.example.com",
    "x.org",
    "Bad.example.com",
];

fn any_listener() -> impl Strategy<Value = ParentListener> {
    (
        0usize..4,
        prop::sample::select(vec![80u16, 8080]),
        prop::option::of(prop::sample::select(HOSTS.to_vec())),
        prop::bool::ANY,
        prop::bool::weighted(0.9),
    )
        .prop_map(|(i, port, hostname, all, http_route)| ParentListener {
            name: format!("l{i}"),
            port,
            hostname: hostname.map(Into::into),
            namespaces: if all {
                RouteNamespaces::All
            } else {
                RouteNamespaces::Same
            },
            http_route,
            certificates: vec![],
        })
}

fn any_gateway(name: &'static str) -> impl Strategy<Value = ParentGateway> {
    (
        prop::bool::weighted(0.8),
        prop::collection::vec(any_listener(), 0..4),
    )
        .prop_map(move |(accepted, listeners)| {
            let mut listeners = listeners;
            listeners.sort_by(|a, b| a.name.cmp(&b.name));
            listeners.dedup_by(|a, b| a.name == b.name);
            ParentGateway {
                listeners: if accepted { listeners } else { vec![] },
                accepted,
                ..parent_gateway("shop", name, vec![])
            }
        })
}

fn any_parent() -> impl Strategy<Value = ParentRef> {
    prop_oneof![
        4 => (
            prop::sample::select(vec!["web", "edge", "down", "missing"]),
            prop::option::of(prop::sample::select(vec!["l0", "l1", "l2"])),
            prop::option::of(prop::sample::select(vec![80u16, 8080])),
            prop::bool::ANY,
        )
            .prop_map(|(name, section, port, explicit)| {
                gateway_parent(explicit.then_some("shop"), name, section, port)
            }),
        1 => Just(parent(Some("shop"), "store", None)),
    ]
}

fn any_route(i: usize) -> impl Strategy<Value = Route> {
    (
        prop::sample::select(vec!["shop", "other"]),
        0i64..3,
        prop::collection::vec(any_parent(), 0..4),
        prop::collection::vec(prop::sample::select(HOSTS.to_vec()), 0..3),
        prop::sample::select(vec!["store", "own", "scoring"]),
        prop::bool::weighted(0.1),
    )
        .prop_map(move |(ns, created, parents, hostnames, to, rewrite)| {
            let target = if to == "scoring" {
                backend(Some("risk"), to, 80, None)
            } else {
                backend(
                    Some(if to == "own" { "other" } else { "shop" }),
                    to,
                    80,
                    None,
                )
            };
            let mut r = route_at(
                ns,
                &format!("r{i}"),
                created,
                parents,
                vec![to_backends(vec![target])],
            );
            r.hostnames = hostnames.into_iter().map(Into::into).collect();
            if rewrite {
                r.rules[0].filters = vec![url_rewrite()];
            }
            r
        })
}

fn any_snapshot() -> impl Strategy<Value = Snapshot> {
    let gateways = (
        any_gateway("web"),
        prop::option::of(any_gateway("edge")),
        prop::option::of(any_gateway("down")),
    );
    let routes = (0usize..=8).prop_flat_map(|n| (0..n).map(any_route).collect::<Vec<_>>());
    (gateways, routes).prop_map(|((web, edge, down), routes)| {
        let mut s = fixture();
        s.gateways = [Some(web), edge, down].into_iter().flatten().collect();
        s.routes = routes;
        s
    })
}

fn reordered(s: &Snapshot, seed: u64) -> Snapshot {
    Snapshot {
        services: shuffle(&s.services, seed ^ 1),
        routes: shuffle(&s.routes, seed ^ 2),
        gateways: shuffle(
            &s.gateways
                .iter()
                .map(|g| ParentGateway {
                    listeners: shuffle(&g.listeners, seed ^ 3),
                    ..g.clone()
                })
                .collect::<Vec<_>>(),
            seed ^ 4,
        ),
        grants: s.grants.as_ref().map(|g| shuffle(g, seed ^ 5)),
        ..s.clone()
    }
}

proptest! {
    #[test]
    fn gw_41_any_order_gives_the_same_attachment(s in any_snapshot(), seed in any::<u64>()) {
        let a = attach(&s);
        prop_assert_eq!(&a, &attach(&reordered(&s, seed)));
        for listeners in a.gateways.values() {
            for l in listeners.values() {
                let keys: Vec<(i64, &str)> =
                    l.routes.iter().map(|r| (r.created, r.key.as_str())).collect();
                prop_assert!(keys.windows(2).all(|w| w[0] < w[1]), "{:?}", keys);
                for r in &l.routes {
                    prop_assert!(!r.hostnames.is_empty());
                    prop_assert!(
                        r.hostnames.iter().all(|h| h == "*" || super::host::valid(h)),
                        "{:?}", r.hostnames
                    );
                    prop_assert!(a.compiled.contains_key(&r.key));
                }
            }
        }
        for (key, list) in &a.parents {
            let route = s.routes.iter().find(|r| format!("{}/{}", r.namespace, r.name) == *key);
            prop_assert!(route.is_some());
            let indexes: Vec<usize> = list.iter().map(|p| p.index).collect();
            prop_assert!(indexes.windows(2).all(|w| w[0] < w[1]), "{:?}", indexes);
            for entry in list {
                let parent = route.map(|r| &r.parents[entry.index]);
                prop_assert_eq!(parent.map(|p| p.kind.as_str()), Some("Gateway"));
            }
        }
    }

    #[test]
    fn gw_41_no_message_holds_a_hostname(
        s in any_snapshot(),
        hosts in prop::collection::vec("[a-z]{1,8}\\.example\\.com", 1..4),
        route_hosts in prop::collection::vec("[a-z]{1,8}\\.example\\.com", 1..3),
    ) {
        let mut s = s;
        for (i, g) in s.gateways.iter_mut().enumerate() {
            for l in &mut g.listeners {
                l.hostname = Some(hosts[i % hosts.len()].clone());
            }
        }
        for (i, r) in s.routes.iter_mut().enumerate() {
            // Half of the routes share a listener hostname, the others most likely do not.
            r.hostnames = if i % 2 == 0 { hosts.clone() } else { route_hosts.clone() };
        }
        let a = attach(&s);
        for list in a.parents.values() {
            for p in list {
                for message in [&p.accepted.message, &p.resolved_refs.message] {
                    prop_assert!(!message.contains("example.com"), "{}", message);
                }
            }
        }
    }
}
