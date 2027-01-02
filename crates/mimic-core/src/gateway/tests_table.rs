//! GW-43: the listener and route selection of the gateway (spec §7.10 "Listener selection",
//! "Route selection").

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use proptest::prelude::*;

use super::attach::attach;
use super::host::{self, Host, matches, specificity};
use super::table::{GatewayTable, TlsChoice};
use super::testkit::{gateway_parent, parent_gateway, shuffle, table_view};
use super::view::{GatewayRouteView, GatewayView, ListenerView};
use crate::mesh::input::*;
use crate::mesh::route::{
    MatchView, Matches, PathView, RequestParts, RouteView, RuleView, Table, take_steps,
};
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
        certificates: None,
        hostname: hostname.into(),
        name: name.into(),
        routes,
    }
}

fn tls_listener(
    name: &str,
    hostname: &str,
    certs: &[&str],
    routes: Vec<GatewayRouteView>,
) -> ListenerView {
    ListenerView {
        certificates: Some(certs.iter().map(|c| (*c).to_string()).collect()),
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
        identities: None,
        listeners: by_port,
        pending: None,
        services: BTreeMap::new(),
        tls: None,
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
                certificates: vec![],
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

// GW-75: one pass over the entries of the selected listener (#764).

/// One rule of `matches` matches `PathPrefix value`.
fn rule_of(count: usize, value: &str) -> RuleView {
    RuleView {
        backends: vec![],
        filters: None,
        matches: (0..count).map(|_| path("PathPrefix", value)).collect(),
        name: None,
        timeouts: None,
    }
}

/// Port 80, one listener `any` with 8 routes of 120 nested wildcards (`*.a` to 120 labels,
/// 16 a route) that no request holds, and 90 routes `filler.example` of 16 rules of 64 matches.
/// E = 92 168 entries, R = 98 routes.
fn attack_view() -> GatewayView {
    let names: Vec<String> = (1..=120)
        .map(|n| format!("*.{}", ["a"; 120][..n].join(".")))
        .collect();
    let mut routes: Vec<GatewayRouteView> = names
        .chunks(16)
        .enumerate()
        .map(|(i, chunk)| {
            let hostnames: Vec<&str> = chunk.iter().map(String::as_str).collect();
            route(
                &format!("evil/w{i}"),
                &hostnames,
                vec![rule_of(1, "/never")],
            )
        })
        .collect();
    for i in 0..90 {
        routes.push(route(
            &format!("evil/f{i}"),
            &["filler.example"],
            (0..16).map(|_| rule_of(64, "/f")).collect(),
        ));
    }
    view(vec![(80, listener("any", "*", routes))])
}

/// `a.a.….a` of 126 labels (251 bytes): every nested wildcard matches it.
fn deep_host() -> String {
    ["a"; 126].join(".")
}

#[test]
fn gw_75_attack_view_is_in_bounds() {
    let text = attack_view().to_json();
    assert!(
        4_000_000 < text.len() && text.len() <= 4_194_304,
        "{}",
        text.len()
    );
    let read = GatewayView::from_json(&text).expect("the view is accepted");
    let routes = &read.listeners[&80][0].routes;
    assert_eq!(routes.len(), 98);
    let entries: usize = routes
        .iter()
        .flat_map(|r| &r.rules)
        .map(|r| r.matches.len())
        .sum();
    assert_eq!(entries, 92_168);
}

#[test]
fn gw_75_nested_wildcards_select_in_one_pass() {
    let v = attack_view();
    let table = GatewayTable::new(&v);
    take_steps();
    let choice = table.select(80, &host(&deep_host()), &req("/x"));
    let steps = take_steps();
    assert_eq!(
        choice.map(|c| (c.listener, c.hit.is_none())),
        Some((0, true))
    );
    assert!(steps <= 92_168 + 16 * 98, "{steps} steps");
}

#[test]
fn gw_75_a_hit_at_the_best_hostname_stops_the_scan() {
    let v = attack_view();
    let table = GatewayTable::new(&v);
    take_steps();
    let choice = table
        .select(80, &host("filler.example"), &req("/f"))
        .expect("listener");
    let steps = take_steps();
    let hit = choice.hit.expect("a hit");
    assert_eq!(
        (
            hit.hostname,
            v.listeners[&80][0].routes[hit.route].name.as_str(),
            hit.rule
        ),
        ("filler.example", "evil/f0", 0)
    );
    assert!(steps < 1_000, "{steps} steps");
}

#[test]
fn gw_75_no_matching_hostname_makes_no_step() {
    let v = attack_view();
    let table = GatewayTable::new(&v);
    for h in ["other.org", "10.0.0.1"] {
        take_steps();
        let choice = table.select(80, &host(h), &req("/x")).expect("listener");
        assert_eq!((choice.listener, choice.hit.is_none()), (0, true), "{h}");
        assert_eq!(take_steps(), 0, "{h}");
    }
}

#[test]
fn gw_75_equal_rank_keeps_the_older_route() {
    let v = view(vec![(
        80,
        listener(
            "l",
            "*",
            vec![
                route("A", &["x.a.a"], vec![prefixes(&["/only"])]),
                route("B", &["*.a.a"], vec![prefixes(&["/"])]),
                route("C", &["*.a.a"], vec![prefixes(&["/"])]),
            ],
        ),
    )]);
    let hit = |p| pick(&v, 80, "x.a.a", p).expect("listener").1;
    assert_eq!(hit("/p"), Some(("*.a.a".into(), "B".into(), 0)));
    assert_eq!(hit("/only/x"), Some(("x.a.a".into(), "A".into(), 0)));
}

#[test]
fn gw_75_select_ranked_contract() {
    let mut get = path("PathPrefix", "/a");
    get.method = Some("GET".into());
    let routes = vec![
        mesh_route("prefix", vec![path("PathPrefix", "/a")]),
        mesh_route("longer", vec![path("PathPrefix", "/a/b")]),
        mesh_route("exact", vec![path("Exact", "/a/b")]),
        mesh_route("get", vec![get]),
    ];
    let t = Table::new(&routes, 80);
    let r = req("/a/b");
    let m = u32::MAX;
    assert_eq!(t.select_ranked(&r, &[m, 1, 0, m], 0), Some((2, 0, 0)));
    assert_eq!(t.select_ranked(&r, &[0, 1, m, 0], 0), Some((3, 0, 0)));
    assert_eq!(t.select_ranked(&r, &[m; 4], 0), None);
    assert_eq!(t.select_ranked(&r, &[], 0), None);
    assert_eq!(t.select_ranked(&r, &[m, 1], 0), Some((1, 0, 1)));
}

const NESTED: [&str; 10] = [
    "*", "a.a.a", "*.a", "*.a.a", "b.a.a", "*.b.a.a", "x.org", "*.org", "a.a", "c.a.a.a",
];

/// The order of spec §7.10: each matching route hostname, most specific first, takes the first
/// entry of its routes that holds (`select_where`, one scan for each hostname).
fn reference_select(v: &GatewayView, h: &str, p: &str, method: &str) -> Picked {
    let l = &v.listeners[&80][0];
    let target = host(h);
    let mut names: Vec<&str> = l
        .routes
        .iter()
        .flat_map(|r| &r.hostnames)
        .map(String::as_str)
        .collect();
    names.sort_by_key(|n| (specificity(n), *n));
    names.dedup();
    let rules: Vec<&[RuleView]> = l.routes.iter().map(|r| r.rules.as_slice()).collect();
    let table = Table::from_rules(rules);
    let request = RequestParts { method, ..req(p) };
    let hit = names
        .into_iter()
        .filter(|n| matches(n, &target))
        .find_map(|n| {
            table
                .select_where(&request, |r| l.routes[r].hostnames.iter().any(|x| x == n))
                .map(|(route, rule)| (n.to_string(), l.routes[route].name.clone(), rule))
        });
    Some((l.name.clone(), hit))
}

fn any_nested_match() -> impl Strategy<Value = MatchView> {
    (
        prop::sample::select(vec!["PathPrefix", "Exact"]),
        prop::sample::select(vec!["/", "/a", "/a/b"]),
        prop::option::of(Just("GET".to_string())),
    )
        .prop_map(|(kind, value, method)| MatchView {
            method,
            ..path(kind, value)
        })
}

fn any_nested_route(i: usize) -> impl Strategy<Value = GatewayRouteView> {
    (
        prop::sample::subsequence(NESTED.to_vec(), 1..6).prop_shuffle(),
        prop::collection::vec(prop::collection::vec(any_nested_match(), 1..4), 1..4),
    )
        .prop_map(move |(hostnames, rules)| {
            let rules = rules
                .into_iter()
                .map(|matches| RuleView {
                    matches,
                    ..prefixes(&[])
                })
                .collect();
            route(&format!("r{i}"), &hostnames, rules)
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn gw_75_same_choice_as_the_group_loop(
        routes in (0usize..10).prop_flat_map(|n| (0..n).map(any_nested_route).collect::<Vec<_>>()),
        h in prop::sample::select(vec!["a.a.a", "b.a.a", "c.b.a.a", "c.a.a.a", "a.a", "z.org", "10.0.0.1"]),
        p in prop::sample::select(vec!["/", "/a", "/a/b", "/b"]),
        method in prop::sample::select(vec!["GET", "POST"]),
    ) {
        let v = view(vec![(80, listener("l", "*", routes))]);
        let table = GatewayTable::new(&v);
        let request = RequestParts { method, ..req(p) };
        let choice = table.select(80, &host(h), &request).expect("listener");
        let got: Picked = Some((
            "l".into(),
            choice.hit.map(|hit| {
                (
                    hit.hostname.to_string(),
                    v.listeners[&80][0].routes[hit.route].name.clone(),
                    hit.rule,
                )
            }),
        ));
        prop_assert_eq!(got, reference_select(&v, h, p, method));
    }
}

// GW-80: a selection reads the request side of a match once (#780).

const MAX_VIEW: usize = 4_194_304;

/// A match with no path and the one item `name` = `value`: a header item, else a query item.
fn item_match(header: bool, name: &str, value: &str) -> MatchView {
    let item = vec![crate::mesh::route::NameValue {
        name: name.into(),
        value: value.into(),
    }];
    if header {
        MatchView {
            headers: item,
            ..MatchView::default()
        }
    } else {
        MatchView {
            query_params: item,
            ..MatchView::default()
        }
    }
}

/// View H (`header`) or view Q: port 80, one listener `any` with as many routes `q.example`
/// of 16 rules of 64 matches as a 4 MiB view holds. Each match has the one item `x-never` or
/// `never` equal to `1`. Gives the view, E and R.
fn cost_view(header: bool) -> (GatewayView, usize, usize) {
    let name = if header { "x-never" } else { "never" };
    let one = |i: usize| {
        let rule = RuleView {
            matches: vec![item_match(header, name, "1"); 64],
            ..prefixes(&[])
        };
        route(&format!("evil/q{i:04}"), &["q.example"], vec![rule; 16])
    };
    let of = |n: usize| view(vec![(80, listener("any", "*", (0..n).map(one).collect()))]);
    let base = of(1).to_json().len();
    let per_route = of(2).to_json().len() - base;
    let routes = 1 + (MAX_VIEW - base) / per_route;
    let v = of(routes);
    let text = v.to_json();
    assert!(text.len() <= MAX_VIEW && MAX_VIEW < text.len() + per_route);
    GatewayView::from_json(&text).expect("the view is accepted");
    (v, routes * 16 * 64, routes)
}

/// `GET /` with `query` and `headers`; Q and H of the request.
fn cost_request<'a>(
    query: Option<&'a str>,
    headers: &'a [(&'a str, &'a [u8])],
) -> (RequestParts<'a>, u64, u64) {
    let q = query.map_or(0, str::len) as u64;
    let h = headers
        .iter()
        .map(|(n, v)| n.len() + v.len())
        .sum::<usize>() as u64;
    let r = RequestParts {
        query,
        headers,
        ..req("/")
    };
    (r, q, h)
}

fn long_value() -> String {
    format!("never={}", "x".repeat(59_994))
}

fn many_pairs() -> String {
    vec!["a=1"; 15_000].join("&")
}

/// Units of `GatewayTable::select` to `q.example`: the listener and no entry.
fn gateway_units(v: &GatewayView, r: &RequestParts) -> u64 {
    let table = GatewayTable::new(v);
    take_steps();
    let choice = table.select(80, &host("q.example"), r);
    let units = take_steps();
    assert_eq!(
        choice.map(|c| (c.listener, c.hit.is_none())),
        Some((0, true))
    );
    units
}

#[test]
fn gw_80_a_long_query_value_is_read_once() {
    let (v, e, routes) = cost_view(false);
    let query = long_value();
    let (r, q, _) = cost_request(Some(&query), &[]);
    assert_eq!(q, 60_000);
    let units = gateway_units(&v, &r);
    let bound = (e + 16 * routes) as u64 + q + 2 * e as u64;
    assert!(units <= bound, "{units} units, bound {bound}");
}

#[test]
fn gw_80_many_query_pairs_are_read_once() {
    let (v, e, routes) = cost_view(false);
    let query = many_pairs();
    let (r, q, _) = cost_request(Some(&query), &[]);
    let units = gateway_units(&v, &r);
    let bound = (e + 16 * routes) as u64 + q + 2 * e as u64;
    assert!(units <= bound, "{units} units, bound {bound}");
}

#[test]
fn gw_80_many_header_lines_are_read_once() {
    let (v, e, routes) = cost_view(true);
    let lines: Vec<(&str, &[u8])> = vec![("x-never", b"0"); 2_000];
    for count in [2_000, 1] {
        let (r, _, h) = cost_request(None, &lines[..count]);
        let units = gateway_units(&v, &r);
        let bound = (e + 16 * routes) as u64 + h + 2 * e as u64;
        assert!(
            units <= bound,
            "{count} lines: {units} units, bound {bound}"
        );
    }
}

#[test]
fn gw_80_the_mesh_table_reads_the_request_once() {
    let query_long = long_value();
    let query_pairs = many_pairs();
    let lines: Vec<(&str, &[u8])> = vec![("x-never", b"0"); 2_000];
    let requests = [
        cost_request(Some(&query_long), &[]),
        cost_request(Some(&query_pairs), &[]),
        cost_request(None, &lines),
        cost_request(None, &lines[..1]),
    ];
    for header in [false, true] {
        let (v, e, _) = cost_view(header);
        let rules: Vec<&[RuleView]> = v.listeners[&80][0]
            .routes
            .iter()
            .map(|r| r.rules.as_slice())
            .collect();
        let table = Table::from_rules(rules);
        for (i, (r, q, h)) in requests.iter().enumerate() {
            take_steps();
            assert_eq!(table.select(r), None, "request {i}");
            let units = take_steps();
            let bound = e as u64 + q + h + 2 * e as u64;
            assert!(
                units <= bound,
                "header view {header}, request {i}: {units} units, bound {bound}"
            );
        }
    }
}

/// View N: port 80, one listener `any` with one route `q.example` of 16 rules of 64 matches.
/// Match `i` has the one query item `n<i mod 1 000>` = `1`: N = 1 000 item names (#794).
fn names_view() -> (GatewayView, usize) {
    let rules = (0..16)
        .map(|r| RuleView {
            matches: (0..64)
                .map(|m| item_match(false, &format!("n{:03}", (r * 64 + m) % 1_000), "1"))
                .collect(),
            ..prefixes(&[])
        })
        .collect();
    let routes = vec![route("evil/names", &["q.example"], rules)];
    (view(vec![(80, listener("any", "*", routes))]), 16 * 64)
}

#[test]
fn gw_80_the_query_name_lookup_does_not_grow_with_the_item_names() {
    let (v, e) = names_view();
    let matches: Vec<MatchView> = v.listeners[&80][0].routes[0]
        .rules
        .iter()
        .flat_map(|r| r.matches.clone())
        .collect();
    let rules: Vec<&[RuleView]> = vec![v.listeners[&80][0].routes[0].rules.as_slice()];
    let table = Table::from_rules(rules);
    let faults = Matches::new(matches.iter().map(Some));
    // `zzzz` has the length of the item names, so the lookup hashes it. The last query names
    // each item name in turn, so each pair also finds the kept value of its name.
    let cycle: Vec<String> = (0..13_107).map(|i| format!("n{:03}", i % 1_000)).collect();
    for query in [
        "&".repeat(65_536),
        "a&".repeat(32_768),
        "zzzz&".repeat(13_107),
        cycle.join("&"),
    ] {
        let (r, q, _) = cost_request(Some(&query), &[]);
        assert!(q >= 65_534);
        let bound = (e + 16) as u64 + 3 * q + 2 * e as u64;
        let units = gateway_units(&v, &r);
        assert!(units <= bound, "gateway: {units} units, bound {bound}");
        take_steps();
        assert_eq!(table.select(&r), None);
        let units = take_steps();
        assert!(units <= bound, "mesh: {units} units, bound {bound}");
        assert_eq!(faults.first(&r), None);
        let units = take_steps();
        assert!(units <= bound, "faults: {units} units, bound {bound}");
    }
}

// GW-82: every query pair is read, and the first valid pair of a name wins (#780, #791).

/// `PathPrefix /` with the query item `v` = `2` (`q`), the header item `x-v` = `2` (`h`), or
/// no item (`c`).
fn cap_match(kind: &str) -> MatchView {
    let item = vec![crate::mesh::route::NameValue {
        name: if kind == "h" { "x-v" } else { "v" }.into(),
        value: "2".into(),
    }];
    match kind {
        "q" => MatchView {
            query_params: item,
            ..path("PathPrefix", "/")
        },
        "h" => MatchView {
            headers: item,
            ..path("PathPrefix", "/")
        },
        _ => path("PathPrefix", "/"),
    }
}

/// The routes that `Table::select`, `GatewayTable::select` and `Matches::first` give for
/// `GET /?query` with `headers`, over one route of one match for each of `kinds`, oldest first.
fn cap_select(kinds: &[&str], query: &str, headers: &[(&str, &[u8])]) -> [Option<String>; 3] {
    let matches: Vec<MatchView> = kinds.iter().map(|k| cap_match(k)).collect();
    let rules: Vec<Vec<RuleView>> = matches
        .iter()
        .map(|m| {
            vec![RuleView {
                matches: vec![m.clone()],
                ..prefixes(&[])
            }]
        })
        .collect();
    let r = RequestParts {
        query: Some(query),
        headers,
        ..req("/")
    };
    let name = |i: usize| kinds[i].to_string();
    let mesh = Table::from_rules(rules.iter().map(Vec::as_slice))
        .select(&r)
        .map(|(route, _)| name(route));
    let routes = kinds
        .iter()
        .zip(&rules)
        .map(|(k, rules)| route(&format!("ns/{k}"), &["q.example"], rules.clone()))
        .collect();
    let v = view(vec![(80, listener("any", "*", routes))]);
    let table = GatewayTable::new(&v);
    let choice = table.select(80, &host("q.example"), &r).expect("listener");
    assert_eq!(choice.listener, 0);
    let gateway = choice.hit.map(|hit| name(hit.route));
    let faults = Matches::new(matches.iter().map(Some)).first(&r).map(name);
    [mesh, gateway, faults]
}

fn all(kind: Option<&str>) -> [Option<String>; 3] {
    let kind = kind.map(String::from);
    [kind.clone(), kind.clone(), kind]
}

fn pairs(pair: &str, count: usize) -> String {
    vec![pair; count].join("&")
}

#[test]
fn gw_82_a_pair_after_128_filler_pairs_holds() {
    let q_c = ["q", "c"];
    let after_128 = format!("{}&v=2", pairs("a=1", 128));
    assert_eq!(cap_select(&q_c, &after_128, &[]), all(Some("q")));
    let after_15_000 = format!("{}&v=2", pairs("a=1", 15_000));
    assert_eq!(cap_select(&q_c, &after_15_000, &[]), all(Some("q")));
}

#[test]
fn gw_82_empty_and_invalid_pairs_before_the_pair() {
    let q_c = ["q", "c"];
    let empty = format!("{}v=2", "&".repeat(128));
    assert_eq!(cap_select(&q_c, &empty, &[]), all(Some("q")));
    let invalid = format!("{}&v=2", pairs("%zz=1", 128));
    assert_eq!(cap_select(&q_c, &invalid, &[]), all(Some("q")));
}

#[test]
fn gw_82_the_first_valid_pair_of_the_name_wins() {
    let q_c = ["q", "c"];
    let query = format!("v=2&{}&v=3", pairs("a=1", 500));
    assert_eq!(cap_select(&q_c, &query, &[]), all(Some("q")));
    let query = format!("v=%zz&{}&v=2", pairs("a=1", 500));
    assert_eq!(cap_select(&q_c, &query, &[]), all(Some("q")));
    let query = format!("{}&v=2", pairs("v=3", 15_000));
    assert_eq!(cap_select(&q_c, &query, &[]), all(Some("c")));
}

#[test]
fn gw_82_no_route_holds_when_the_pair_differs() {
    let query = format!("{}&v=3", pairs("a=1", 128));
    assert_eq!(cap_select(&["q"], &query, &[]), all(None));
}

#[test]
fn gw_82_the_kept_query_holds_one_value_per_item_name() {
    let rules = vec![RuleView {
        matches: vec![MatchView {
            query_params: ["v", "w"]
                .map(|name| crate::mesh::route::NameValue {
                    name: name.into(),
                    value: "1".into(),
                })
                .into(),
            ..path("PathPrefix", "/")
        }],
        ..prefixes(&[])
    }];
    let table = Table::from_rules([rules.as_slice()]);
    let query = format!("{}&w=1&{}", pairs("v=1", 15_000), pairs("a=1", 15_000));
    let kept = table.kept_query(&query);
    assert_eq!(
        kept,
        vec![
            (b"v".to_vec(), b"1".to_vec()),
            (b"w".to_vec(), b"1".to_vec())
        ]
    );
}

#[test]
fn gw_82_headers_have_no_cap() {
    let mut lines: Vec<(&str, &[u8])> = vec![("a", b"1"); 1_999];
    lines.push(("x-v", b"2"));
    let query = pairs("a=1", 500);
    assert_eq!(cap_select(&["h"], &query, &lines), all(Some("h")));
}

fn https_443_view(include_any: bool) -> GatewayView {
    let r_api = route("shop/api", &["api.example.com"], vec![prefixes(&["/"])]);
    let r_wild = route("shop/wild", &["*.example.com"], vec![prefixes(&["/"])]);
    let r_any = route("shop/any", &["*"], vec![prefixes(&["/"])]);
    let mut ls = vec![
        (
            443,
            tls_listener("wild", "*.example.com", &["wild-tls"], vec![r_wild]),
        ),
        (
            443,
            tls_listener("api", "api.example.com", &["api-tls"], vec![r_api]),
        ),
    ];
    if include_any {
        ls.push((443, tls_listener("any", "*", &["any-tls"], vec![r_any])));
    }
    view(ls)
}

#[test]
fn gw_107_sni_selection_and_normalization() {
    let tls_ports = BTreeSet::from([443]);

    // With api, wild, and any listeners on 443.
    let v_with_any = https_443_view(true);
    let table = GatewayTable::with_https_ports(&v_with_any, &tls_ports);
    let name_at = |sni: Option<&str>| {
        table.select_sni(443, sni).map(|sel| {
            assert_eq!(sel.name, v_with_any.listeners[&443][sel.listener].name);
            sel.name
        })
    };

    assert_eq!(name_at(Some("api.example.com")), Some("api"));
    assert_eq!(name_at(Some("API.Example.COM.")), Some("api"));
    // Only one trailing dot is stripped (spec §7.10).
    assert_eq!(name_at(Some("api.example.com..")), Some("any"));
    assert_eq!(name_at(Some("x.example.com")), Some("wild"));
    assert_eq!(name_at(Some("other.org")), Some("any"));
    assert_eq!(name_at(None), Some("any"));
    assert_eq!(name_at(Some("")), Some("any"));
    assert_eq!(name_at(Some("192.0.2.1")), Some("any"));
    assert_eq!(name_at(Some("2001:db8::1")), Some("any"));
    assert_eq!(name_at(Some("[2001:db8::1]")), Some("any"));

    // Without any listener on 443.
    let v_no_any = https_443_view(false);
    let table_no_any = GatewayTable::with_https_ports(&v_no_any, &tls_ports);
    assert!(table_no_any.select_sni(443, None).is_none());
    assert!(table_no_any.select_sni(443, Some("192.0.2.1")).is_none());
    assert!(table_no_any.select_sni(443, Some("2001:db8::1")).is_none());
    assert!(table_no_any.select_sni(443, Some("other.org")).is_none());
}

#[test]
fn gw_107_tls_host_selection_and_misdirected() {
    let tls_ports = BTreeSet::from([443]);

    let v = https_443_view(true);
    let table = GatewayTable::with_https_ports(&v, &tls_ports);
    let api_sni = table
        .select_sni(443, Some("api.example.com"))
        .expect("api")
        .name;
    let wild_sni = table
        .select_sni(443, Some("x.example.com"))
        .expect("wild")
        .name;
    let any_sni = table.select_sni(443, None).expect("any").name;

    // SNI listener wild + Host api.example.com -> misdirected (421).
    assert_eq!(
        table.select_tls(443, wild_sni, &host("api.example.com"), &req("/")),
        TlsChoice::Misdirected
    );
    // SNI listener wild + Host y.example.com -> wild and its routes.
    match table.select_tls(443, wild_sni, &host("y.example.com"), &req("/")) {
        TlsChoice::Matched(choice) => {
            assert_eq!(v.listeners[&443][choice.listener].name, "wild");
            let hit = choice.hit.expect("wild route matches");
            assert_eq!(
                v.listeners[&443][choice.listener].routes[hit.route].name,
                "shop/wild"
            );
        }
        other => panic!("expected Matched for y.example.com on wild, got {other:?}"),
    }
    // SNI listener api + request_host("api.example.com:443") -> api and its routes.
    let h_with_port = host::request_host("api.example.com:443").expect("valid host with port");
    match table.select_tls(443, api_sni, &h_with_port, &req("/")) {
        TlsChoice::Matched(choice) => {
            assert_eq!(v.listeners[&443][choice.listener].name, "api");
            let hit = choice.hit.expect("api route matches");
            assert_eq!(
                v.listeners[&443][choice.listener].routes[hit.route].name,
                "shop/api"
            );
        }
        other => panic!("expected Matched for api.example.com:443, got {other:?}"),
    }
    // SNI listener any + IP literal host -> Matched(any); SNI any + api.example.com -> Misdirected.
    assert!(matches!(
        table.select_tls(443, any_sni, &host("192.0.2.1"), &req("/")),
        TlsChoice::Matched(_)
    ));
    assert_eq!(
        table.select_tls(443, any_sni, &host("api.example.com"), &req("/")),
        TlsChoice::Misdirected
    );
    // Removed pinned listener in a reloaded view fails closed as Misdirected.
    assert_eq!(
        table.select_tls(443, "removed-listener", &host("y.example.com"), &req("/")),
        TlsChoice::Misdirected
    );

    // Cross-view reload index shift: pinned listener name survives listener insertion before it.
    let v_shifted = view(vec![
        (
            443,
            tls_listener("extra", "extra.example.com", &["extra-tls"], vec![]),
        ),
        (
            443,
            tls_listener(
                "wild",
                "*.example.com",
                &["wild-tls"],
                vec![route(
                    "shop/wild",
                    &["*.example.com"],
                    vec![prefixes(&["/"])],
                )],
            ),
        ),
    ]);
    let table_shifted = GatewayTable::with_https_ports(&v_shifted, &tls_ports);
    match table_shifted.select_tls(443, wild_sni, &host("y.example.com"), &req("/")) {
        TlsChoice::Matched(choice) => {
            assert_eq!(choice.listener, 1);
            assert_eq!(v_shifted.listeners[&443][choice.listener].name, "wild");
        }
        other => panic!("expected shifted wild index 1, got {other:?}"),
    }
    assert_eq!(
        table_shifted.select_tls(443, wild_sni, &host("extra.example.com"), &req("/")),
        TlsChoice::Misdirected
    );

    // Without `any`: `other.org` gives `NoRoute` regardless of SNI listener.
    let v_no_any = https_443_view(false);
    let table_no_any = GatewayTable::with_https_ports(&v_no_any, &tls_ports);
    let api_only = table_no_any
        .select_sni(443, Some("api.example.com"))
        .expect("api")
        .name;
    let wild_only = table_no_any
        .select_sni(443, Some("x.example.com"))
        .expect("wild")
        .name;
    assert_eq!(
        table_no_any.select_tls(443, api_only, &host("other.org"), &req("/")),
        TlsChoice::NoRoute
    );
    assert_eq!(
        table_no_any.select_tls(443, wild_only, &host("other.org"), &req("/")),
        TlsChoice::NoRoute
    );
}

#[test]
fn gw_107_port_protocol_fail_closed() {
    // 1. Config does NOT list 443 as HTTPS, but view has certificates on 443 -> no-route for all HTTP hosts.
    let mut v_tls = https_443_view(true);
    v_tls.listeners.insert(
        80,
        vec![listener(
            "http",
            "api.example.com",
            vec![route(
                "shop/http",
                &["api.example.com"],
                vec![prefixes(&["/"])],
            )],
        )],
    );
    let http_only_table = GatewayTable::with_https_ports(&v_tls, &BTreeSet::new());
    assert!(
        http_only_table
            .select(443, &host("api.example.com"), &req("/"))
            .is_none()
    );
    assert!(
        http_only_table
            .select(443, &host("other.org"), &req("/"))
            .is_none()
    );
    assert!(
        http_only_table
            .select_sni(443, Some("api.example.com"))
            .is_none()
    );
    // Cleartext port 80 still works.
    assert!(
        http_only_table
            .select(80, &host("api.example.com"), &req("/"))
            .is_some()
    );

    // 2. Config lists 443 as HTTPS, but view has listeners on 443 WITHOUT certificates -> no SNI listener.
    let v_http_443 = view(vec![(
        443,
        listener(
            "http-on-443",
            "api.example.com",
            vec![route(
                "shop/http",
                &["api.example.com"],
                vec![prefixes(&["/"])],
            )],
        ),
    )]);
    let tls_cfg = BTreeSet::from([443, 8443]);
    let mismatch_table = GatewayTable::with_https_ports(&v_http_443, &tls_cfg);
    assert!(
        mismatch_table
            .select_sni(443, Some("api.example.com"))
            .is_none()
    );
    assert!(mismatch_table.select_sni(443, None).is_none());
    assert!(
        mismatch_table
            .select(443, &host("api.example.com"), &req("/"))
            .is_none()
    );

    // 3. Config lists 8443 as HTTPS, but view has NO listener on 8443 -> no SNI listener.
    assert!(
        mismatch_table
            .select_sni(8443, Some("api.example.com"))
            .is_none()
    );
    assert!(mismatch_table.select_sni(8443, None).is_none());

    // 4. Unvalidated mixed port in memory (one with certs, one without) -> fails closed in both directions.
    let v_mixed = view(vec![
        (
            443,
            tls_listener("tls", "api.example.com", &["api-tls"], vec![]),
        ),
        (443, listener("http", "*", vec![])),
    ]);
    let mixed_tls = GatewayTable::with_https_ports(&v_mixed, &BTreeSet::from([443]));
    assert!(mixed_tls.select_sni(443, Some("api.example.com")).is_none());
    assert!(mixed_tls.select_sni(443, None).is_none());
    assert!(
        mixed_tls
            .select(443, &host("api.example.com"), &req("/"))
            .is_none()
    );
    let mixed_http = GatewayTable::with_https_ports(&v_mixed, &BTreeSet::new());
    assert!(
        mixed_http
            .select(443, &host("api.example.com"), &req("/"))
            .is_none()
    );
}
