//! GW-43: the listener and route selection of the gateway (spec §7.10 "Listener selection",
//! "Route selection").

use std::collections::BTreeMap;
use std::net::IpAddr;

use proptest::prelude::*;

use super::attach::attach;
use super::host::{Host, matches, specificity};
use super::table::GatewayTable;
use super::testkit::{gateway_parent, parent_gateway, shuffle, table_view};
use super::view::{GatewayRouteView, GatewayView, ListenerView};
use crate::mesh::input::*;
use crate::mesh::route::{MatchView, PathView, RequestParts, RouteView, RuleView, Table};
use crate::mesh::testkit::{backend, http_svc, route_at, snapshot};

fn path(kind: &str, value: &str) -> MatchView {
    MatchView {
        path: Some(PathView {
            kind: kind.into(),
            value: value.into(),
        }),
        ..MatchView::default()
    }
}

/// A rule with one `PathPrefix` match per prefix.
fn prefixes(values: &[&str]) -> RuleView {
    RuleView {
        backends: vec![],
        filters: None,
        matches: values.iter().map(|v| path("PathPrefix", v)).collect(),
        name: None,
        timeouts: None,
    }
}

fn route(name: &str, hostnames: &[&str], rules: Vec<RuleView>) -> GatewayRouteView {
    GatewayRouteView {
        hostnames: hostnames.iter().map(|h| (*h).to_string()).collect(),
        name: name.into(),
        rules,
    }
}

fn listener(name: &str, hostname: &str, routes: Vec<GatewayRouteView>) -> ListenerView {
    ListenerView {
        hostname: hostname.into(),
        name: name.into(),
        routes,
    }
}

fn view(listeners: Vec<(u16, ListenerView)>) -> GatewayView {
    let mut by_port: BTreeMap<u16, Vec<ListenerView>> = BTreeMap::new();
    for (port, l) in listeners {
        by_port.entry(port).or_default().push(l);
    }
    GatewayView {
        format: 1,
        gateway: "shop/web".into(),
        generations: BTreeMap::new(),
        listeners: by_port,
        services: BTreeMap::new(),
    }
}

fn req(path: &str) -> RequestParts<'_> {
    RequestParts {
        method: "GET",
        path,
        query: None,
        headers: &[],
    }
}

fn host(text: &str) -> Host {
    match text.parse::<IpAddr>() {
        Ok(ip) => Host::Ip(ip),
        Err(_) => Host::Name(text.into()),
    }
}

/// What a request selects, by name: the listener, and the hostname, route and rule of the hit.
type Picked = Option<(String, Option<(String, String, usize)>)>;

fn pick(v: &GatewayView, port: u16, h: &str, p: &str) -> Picked {
    let table = GatewayTable::new(v);
    let choice = table.select(port, &host(h), &req(p))?;
    let l = &v.listeners[&port][choice.listener];
    Some((
        l.name.clone(),
        choice.hit.map(|hit| {
            (
                hit.hostname.to_string(),
                l.routes[hit.route].name.clone(),
                hit.rule,
            )
        }),
    ))
}

fn listener_of(v: &GatewayView, h: &str, p: &str) -> String {
    pick(v, 80, h, p).expect("a listener").0
}

fn route_of(v: &GatewayView, h: &str, p: &str) -> (String, String) {
    let (_, hit) = pick(v, 80, h, p).expect("a listener");
    let (hostname, route, _) = hit.expect("a hit");
    (hostname, route)
}

/// Port 80: `exact`, `wild` and `any`, written least specific first.
fn three() -> GatewayView {
    view(vec![
        (
            80,
            listener(
                "any",
                "*",
                vec![route("r-any", &["*"], vec![prefixes(&["/"])])],
            ),
        ),
        (
            80,
            listener(
                "wild",
                "*.example.com",
                vec![route("r-wild", &["*.example.com"], vec![prefixes(&["/"])])],
            ),
        ),
        (
            80,
            listener(
                "exact",
                "api.example.com",
                vec![route(
                    "r-exact",
                    &["api.example.com"],
                    vec![prefixes(&["/api"])],
                )],
            ),
        ),
    ])
}

#[test]
fn gw_43_the_most_specific_listener_wins() {
    let v = three();
    assert_eq!(listener_of(&v, "api.example.com", "/api"), "exact");
    assert_eq!(listener_of(&v, "x.example.com", "/"), "wild");
    assert_eq!(listener_of(&v, "a.b.example.com", "/"), "wild");
    assert_eq!(listener_of(&v, "other.org", "/"), "any");
    assert_eq!(listener_of(&v, "example.com", "/"), "any");
    assert_eq!(listener_of(&v, "10.0.0.1", "/"), "any");
    assert_eq!(listener_of(&v, "::1", "/"), "any");
    // An exact listener named as an IP literal does not take the IP host.
    let v = view(vec![
        (80, listener("ip", "10.0.0.1", vec![])),
        (80, listener("any", "*", vec![])),
    ]);
    assert_eq!(listener_of(&v, "10.0.0.1", "/"), "any");
    // Without `*`, a host that no listener matches selects nothing.
    let v = view(vec![(80, listener("exact", "api.example.com", vec![]))]);
    assert_eq!(pick(&v, 80, "other.org", "/"), None);
}

#[test]
fn gw_43_a_selected_listener_never_falls_back() {
    let v = three();
    assert_eq!(
        pick(&v, 80, "api.example.com", "/x"),
        Some(("exact".into(), None))
    );
    assert_eq!(
        pick(&v, 80, "api.example.com", "/api/x"),
        Some((
            "exact".into(),
            Some(("api.example.com".into(), "r-exact".into(), 0))
        ))
    );
}

/// Listener `any`: route A `[shop.example.com]` on `a_paths`, route B `[*.example.com]` on
/// `/cart`.
fn grouped(a_paths: &[&str]) -> GatewayView {
    view(vec![(
        80,
        listener(
            "any",
            "*",
            vec![
                route("a", &["shop.example.com"], vec![prefixes(a_paths)]),
                route("b", &["*.example.com"], vec![prefixes(&["/cart"])]),
            ],
        ),
    )])
}

#[test]
fn gw_43_route_hostname_before_match_precedence() {
    let v = grouped(&["/"]);
    assert_eq!(
        route_of(&v, "shop.example.com", "/cart"),
        ("shop.example.com".into(), "a".into())
    );
    assert_eq!(
        route_of(&v, "a.example.com", "/cart"),
        ("*.example.com".into(), "b".into())
    );
    assert_eq!(
        pick(&v, 80, "a.example.com", "/"),
        Some(("any".into(), None))
    );
}

#[test]
fn gw_43_the_wildcard_route_wins_without_an_exact_match() {
    let v = grouped(&["/only"]);
    assert_eq!(
        route_of(&v, "shop.example.com", "/cart"),
        ("*.example.com".into(), "b".into())
    );
    assert_eq!(
        route_of(&v, "shop.example.com", "/only/x"),
        ("shop.example.com".into(), "a".into())
    );
}

#[test]
fn gw_43_equal_entries_go_to_the_oldest_route() {
    // The view writes routes oldest first: `old` (created 10) before `new` (created 20). `new`
    // also holds a more specific hostname, so its index is in two groups.
    let v = view(vec![(
        80,
        listener(
            "any",
            "*",
            vec![
                route("other", &["x.org"], vec![prefixes(&["/"])]),
                route(
                    "old",
                    &["*.example.com", "a.example.com"],
                    vec![prefixes(&["/"])],
                ),
                route(
                    "new",
                    &["a.example.com", "*.example.com"],
                    vec![prefixes(&["/"])],
                ),
            ],
        ),
    )]);
    assert_eq!(
        route_of(&v, "a.example.com", "/"),
        ("a.example.com".into(), "old".into())
    );
    assert_eq!(
        route_of(&v, "b.example.com", "/"),
        ("*.example.com".into(), "old".into())
    );
}

#[test]
fn gw_43_an_ip_literal_matches_only_any() {
    let v = view(vec![(
        80,
        listener(
            "any",
            "*",
            vec![
                route("named", &["a.com"], vec![prefixes(&["/"])]),
                route("all", &["*"], vec![prefixes(&["/x"])]),
            ],
        ),
    )]);
    assert_eq!(route_of(&v, "10.0.0.1", "/x"), ("*".into(), "all".into()));
    assert_eq!(pick(&v, 80, "10.0.0.1", "/"), Some(("any".into(), None)));
    assert_eq!(route_of(&v, "a.com", "/"), ("a.com".into(), "named".into()));
}

#[test]
fn gw_43_unknown_port_and_view_order() {
    let v = three();
    assert_eq!(pick(&v, 81, "api.example.com", "/api"), None);
    let mut reversed = v.clone();
    for listeners in reversed.listeners.values_mut() {
        listeners.reverse();
    }
    for h in ["api.example.com", "x.example.com", "other.org", "10.0.0.1"] {
        for p in ["/", "/api", "/x"] {
            assert_eq!(pick(&v, 80, h, p), pick(&reversed, 80, h, p), "{h} {p}");
        }
    }
    // Equal specificity: by listener name.
    let v = view(vec![
        (
            80,
            listener("b", "*", vec![route("rb", &["*"], vec![prefixes(&["/"])])]),
        ),
        (
            80,
            listener("a", "*", vec![route("ra", &["*"], vec![prefixes(&["/"])])]),
        ),
    ]);
    assert_eq!(listener_of(&v, "x.org", "/"), "a");
}

fn mesh_route(name: &str, matches: Vec<MatchView>) -> RouteView {
    RouteView {
        name: name.into(),
        ports: None,
        rules: vec![RuleView {
            backends: vec![],
            filters: None,
            matches,
            name: None,
            timeouts: None,
        }],
    }
}

#[test]
fn gw_43_select_where_keeps_the_mesh_order() {
    // RTE-08's precedence: Exact, then the longest prefix, then the method, then the order.
    let mut get = path("PathPrefix", "/a");
    get.method = Some("GET".into());
    let routes = vec![
        mesh_route("prefix", vec![path("PathPrefix", "/a")]),
        mesh_route("longer", vec![path("PathPrefix", "/a/b")]),
        mesh_route("exact", vec![path("Exact", "/a/b")]),
        mesh_route("get", vec![get]),
    ];
    let t = Table::new(&routes, 80);
    let rules: Vec<&[RuleView]> = routes.iter().map(|r| r.rules.as_slice()).collect();
    let from_rules = Table::from_rules(rules);
    for p in ["/a/b", "/a/b/c", "/a", "/x"] {
        let r = req(p);
        assert_eq!(t.select_where(&r, |_| true), t.select(&r), "{p}");
        assert_eq!(from_rules.select(&r), t.select(&r), "{p}");
    }
    let r = req("/a/b");
    assert_eq!(t.select(&r), Some((2, 0)));
    assert_eq!(t.select_where(&r, |i| i != 2), Some((1, 0)));
    assert_eq!(t.select_where(&r, |i| i != 2 && i != 1), Some((3, 0)));
    assert_eq!(t.select_where(&r, |i| i == 0), Some((0, 0)));
    assert_eq!(t.select_where(&r, |_| false), None);
    // `from_rules` ignores no route: `Table::new` keeps those of the port only.
    let mut on_81 = routes.clone();
    on_81[2].ports = Some(vec![81]);
    let t = Table::new(&on_81, 80);
    assert_eq!(t.select(&r), Some((1, 0)));
    let rules: Vec<&[RuleView]> = on_81.iter().map(|r| r.rules.as_slice()).collect();
    assert_eq!(Table::from_rules(rules).select(&r), Some((2, 0)));
}

// Properties over views built from attached snapshots.

const NAMES: [&str; 8] = [
    "a.example.com",
    "b.example.com",
    "*.example.com",
    "*.a.example.com",
    "x.a.example.com",
    "example.com",
    "other.org",
    "*.org",
];

const HOSTS: [&str; 9] = [
    "a.example.com",
    "b.example.com",
    "x.a.example.com",
    "y.example.com",
    "example.com",
    "other.org",
    "z.org",
    "10.0.0.1",
    "::1",
];

fn any_rule() -> impl Strategy<Value = RouteRule> {
    (
        prop::collection::vec(
            (
                prop::sample::select(vec!["PathPrefix", "Exact"]),
                prop::sample::select(vec!["/", "/a", "/a/b"]),
            ),
            1..3,
        ),
        prop::option::of(Just("GET")),
    )
        .prop_map(|(paths, method)| RouteRule {
            matches: paths
                .into_iter()
                .map(|(kind, value)| RouteMatch {
                    path: Some(PathMatch {
                        kind: kind.into(),
                        value: value.into(),
                    }),
                    method: method.map(Into::into),
                    ..RouteMatch::default()
                })
                .collect(),
            backend_refs: vec![backend(None, "store", 80, None)],
            ..RouteRule::default()
        })
}

fn any_snapshot() -> impl Strategy<Value = Snapshot> {
    let listeners = prop::collection::vec(
        (
            prop::sample::select(vec![80u16, 80, 8080]),
            prop::option::of(prop::sample::select(NAMES.to_vec())),
        ),
        1..=6,
    );
    let routes = prop::collection::vec(
        (
            0i64..3,
            prop::collection::vec(prop::sample::select(NAMES.to_vec()), 0..3),
            prop::collection::vec(any_rule(), 1..3),
        ),
        0..=8,
    );
    (listeners, routes).prop_map(|(listeners, routes)| {
        let mut s = snapshot();
        s.services = vec![http_svc("shop", "store", "10.96.0.1")];
        let listeners = listeners
            .into_iter()
            .enumerate()
            .map(|(i, (port, hostname))| ParentListener {
                name: format!("l{i}"),
                port,
                hostname: hostname.map(Into::into),
                namespaces: RouteNamespaces::Same,
                http_route: true,
            })
            .collect();
        s.gateways = vec![parent_gateway("shop", "web", listeners)];
        s.routes = routes
            .into_iter()
            .enumerate()
            .map(|(i, (created, hostnames, rules))| {
                let mut r = route_at(
                    "shop",
                    &format!("r{i}"),
                    created,
                    vec![gateway_parent(None, "web", None, None)],
                    rules,
                );
                r.hostnames = hostnames.into_iter().map(Into::into).collect();
                r
            })
            .collect();
        s
    })
}

fn reordered(s: &Snapshot, seed: u64) -> Snapshot {
    Snapshot {
        routes: shuffle(&s.routes, seed ^ 1),
        gateways: s
            .gateways
            .iter()
            .map(|g| ParentGateway {
                listeners: shuffle(&g.listeners, seed ^ 2),
                ..g.clone()
            })
            .collect(),
        ..s.clone()
    }
}

/// `(listener name, route key, rule)` of the request on every port of the view.
fn choices(v: &GatewayView, h: &str, p: &str) -> Vec<Picked> {
    [80, 8080]
        .into_iter()
        .map(|port| pick(v, port, h, p))
        .collect()
}

proptest! {
    #[test]
    fn gw_43_any_order_gives_the_same_choice(
        s in any_snapshot(),
        seed in any::<u64>(),
        h in prop::sample::select(HOSTS.to_vec()),
        p in prop::sample::select(vec!["/", "/a", "/a/b", "/b"]),
    ) {
        let v = table_view(&attach(&s), "shop/web");
        let mut again = table_view(&attach(&reordered(&s, seed)), "shop/web");
        for listeners in again.listeners.values_mut() {
            *listeners = shuffle(listeners, seed ^ 3);
        }
        prop_assert_eq!(choices(&v, h, p), choices(&again, h, p));
    }

    #[test]
    fn gw_43_a_hit_matches_the_host(
        s in any_snapshot(),
        h in prop::sample::select(HOSTS.to_vec()),
        p in prop::sample::select(vec!["/", "/a", "/a/b", "/b"]),
    ) {
        let v = table_view(&attach(&s), "shop/web");
        let table = GatewayTable::new(&v);
        let target = host(h);
        for (port, listeners) in &v.listeners {
            let Some(choice) = table.select(*port, &target, &req(p)) else {
                prop_assert!(listeners.iter().all(|l| !matches(&l.hostname, &target)));
                continue;
            };
            let chosen = &listeners[choice.listener];
            prop_assert!(matches(&chosen.hostname, &target));
            // No listener that matches is more specific.
            prop_assert!(listeners.iter().all(|l| !matches(&l.hostname, &target)
                || specificity(&l.hostname) >= specificity(&chosen.hostname)));
            if let Some(hit) = choice.hit {
                prop_assert!(matches(hit.hostname, &target), "{} {}", hit.hostname, h);
                let route = &chosen.routes[hit.route];
                prop_assert!(route.hostnames.iter().any(|n| n == hit.hostname));
                prop_assert!(hit.rule < route.rules.len());
            }
        }
    }
}
