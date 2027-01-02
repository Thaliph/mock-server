//! GW-44 and GW-45: `gateway::view` build, canonical JSON, ETag, bounds and `from_json`
//! (spec §7.10 "Gateway view").

use std::net::IpAddr;

use proptest::prelude::*;
use serde_json::{Value, json};

use super::attach::attach;
use super::host::ANY;
use super::testkit::{gateway_parent, parent_gateway, parent_listener, shuffle};
use super::view::{Built, GatewayView, build};
use crate::Mode;
use crate::mesh::input::*;
use crate::mesh::testkit::{
    backend, ep, http_svc, route_at, route_grant, slice, snapshot, to_backends,
};
use crate::mesh::view::{Limits, View, build as mesh_build, etag};

const H2C: &str = "kubernetes.io/h2c";
const GOLDEN: &str = include_str!("golden/gateway_view.json");

fn prefix_match(value: &str) -> RouteMatch {
    RouteMatch {
        path: Some(PathMatch {
            kind: "PathPrefix".into(),
            value: value.into(),
        }),
        ..RouteMatch::default()
    }
}

fn gw_route(
    ns: &str,
    name: &str,
    created: i64,
    generation: i64,
    parents: Vec<ParentRef>,
    hostnames: &[&str],
    backends: Vec<BackendRef>,
) -> Route {
    let mut r = route_at(ns, name, created, parents, vec![to_backends(backends)]);
    r.generation = generation;
    r.hostnames = hostnames.iter().map(|h| (*h).to_string()).collect();
    r.rules[0].matches = vec![prefix_match("/")];
    r
}

fn fixture() -> Snapshot {
    let mut s = snapshot();
    s.services = vec![
        http_svc("shop", "store", "10.96.0.7"),
        http_svc("shop", "cart", "10.96.0.8"),
        http_svc("other", "own", "10.96.0.9"),
        http_svc("shop", "unused", "10.96.0.10"),
    ];
    s.slices = vec![slice(
        "shop",
        "store-x7k2p",
        "store",
        1,
        8080,
        vec![ep("10.244.1.17", true)],
    )];
    let mut alt = parent_listener("alt", 8080, None);
    alt.namespaces = RouteNamespaces::All;
    s.gateways = vec![parent_gateway(
        "shop",
        "web",
        vec![
            parent_listener("http", 80, None),
            parent_listener("api", 80, Some("api.example.com")),
            alt,
        ],
    )];
    s.routes = vec![
        gw_route(
            "shop",
            "store",
            1,
            3,
            vec![gateway_parent(None, "web", None, Some(80))],
            &[],
            vec![backend(None, "store", 80, None)],
        ),
        gw_route(
            "shop",
            "cart",
            2,
            2,
            vec![gateway_parent(None, "web", Some("http"), None)],
            &["cart.example.com"],
            vec![backend(None, "cart", 80, None)],
        ),
        gw_route(
            "other",
            "shop-other",
            3,
            3,
            vec![gateway_parent(Some("shop"), "web", Some("alt"), None)],
            &["other.example.com"],
            vec![backend(None, "own", 80, None)],
        ),
    ];
    s
}

fn built(s: &Snapshot) -> Built {
    build(s, &attach(s), "shop/web").expect("accepted Gateway has a view")
}

#[test]
fn gw_44_the_view_is_the_golden_json() {
    let b = built(&fixture());
    assert_eq!(b.json, GOLDEN.trim_end());
    assert_eq!(b.etag, etag(&b.json));
}

#[test]
fn gw_44_listeners_are_in_specificity_order() {
    let mut s = snapshot();
    s.gateways = vec![parent_gateway(
        "shop",
        "web",
        vec![
            parent_listener("any-b", 80, None),
            parent_listener("wild-short", 80, Some("*.example.com")),
            parent_listener("exact-a", 80, Some("a.example.com")),
            parent_listener("wild-long", 80, Some("*.a.example.com")),
            parent_listener("exact-bb", 80, Some("bb.example.com")),
            parent_listener("any-a", 80, None),
        ],
    )];
    let b = built(&s);
    let names: Vec<&str> = b.view.listeners[&80]
        .iter()
        .map(|l| l.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "exact-bb",
            "exact-a",
            "wild-long",
            "wild-short",
            "any-a",
            "any-b",
        ]
    );
}

#[test]
fn gw_44_only_named_services_are_in_the_view() {
    let b = built(&fixture());
    let keys: Vec<&str> = b.view.services.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["other/own", "shop/cart", "shop/store"]);
    assert!(!b.view.services.contains_key("shop/unused"));
    // `shop/store` attached to both `api` and `http` with different effective hostnames.
    let listeners = &b.view.listeners[&80];
    assert_eq!(listeners[0].name, "api");
    assert_eq!(listeners[0].routes[0].hostnames, vec!["api.example.com"]);
    assert_eq!(listeners[1].name, "http");
    assert_eq!(listeners[1].routes[0].hostnames, vec![ANY]);
}

#[test]
fn gw_44_consent_for_cross_namespace_backends() {
    let mut s = snapshot();
    s.services = vec![http_svc("risk", "scoring", "10.96.0.20")];
    s.gateways = vec![parent_gateway(
        "shop",
        "web",
        vec![parent_listener("http", 80, None)],
    )];
    let mut b_ref = backend(Some("risk"), "scoring", 80, None);
    b_ref.weight = Some(5);
    s.routes = vec![gw_route(
        "shop",
        "score",
        1,
        1,
        vec![gateway_parent(None, "web", None, None)],
        &[],
        vec![b_ref],
    )];
    let without = built(&s);
    assert!(
        !without.view.services.keys().any(|k| k.starts_with("risk/")),
        "no grant: risk/ absent"
    );
    let back = &without.view.listeners[&80][0].routes[0].rules[0].backends[0];
    assert_eq!(back.invalid, Some(true));
    assert_eq!(back.weight, 5);
    assert!(back.service.is_none());

    s.grants = Some(vec![route_grant("risk", "shop")]);
    let with_grant = built(&s);
    assert!(with_grant.view.services.contains_key("risk/scoring"));
    let back = &with_grant.view.listeners[&80][0].routes[0].rules[0].backends[0];
    assert_eq!(back.invalid, None);
    assert_eq!(back.service.as_deref(), Some("risk/scoring"));
}

#[test]
fn gw_44_special_endpoints_are_left_out() {
    let mut s = snapshot();
    s.services = vec![http_svc("shop", "store", "10.96.0.7")];
    s.slices = vec![slice(
        "shop",
        "store-x7k2p",
        "store",
        1,
        8080,
        vec![
            ep("0.0.0.0", true),
            ep("127.0.0.1", true),
            ep("169.254.1.1", true),
            ep("224.0.0.1", true),
            ep("::", true),
            ep("::1", true),
            ep("fe80::1", true),
            ep("ff02::1", true),
            ep("::ffff:127.0.0.1", true),
            ep("::ffff:169.254.1.1", true),
            ep("10.244.1.17", true),
        ],
    )];
    s.gateways = vec![parent_gateway(
        "shop",
        "web",
        vec![parent_listener("http", 80, None)],
    )];
    s.routes = vec![gw_route(
        "shop",
        "store",
        1,
        1,
        vec![gateway_parent(None, "web", None, None)],
        &[],
        vec![backend(None, "store", 80, None)],
    )];
    let b = built(&s);
    let eps = &b.view.services["shop/store"].endpoints[&80];
    assert_eq!(eps.len(), 1);
    assert_eq!(eps[0].ip, "10.244.1.17".parse::<IpAddr>().unwrap());
    assert_eq!(eps[0].port, 8080);
}

#[test]
fn gw_44_generations_hold_the_gateway_and_each_route() {
    let b = built(&fixture());
    let keys: Vec<&str> = b.view.generations.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![
            "gateway/shop/web@uid-web",
            "httproute/other/shop-other@uid-shop-other",
            "httproute/shop/cart@uid-cart",
            "httproute/shop/store@uid-store",
        ]
    );
}

#[test]
fn gw_44_no_mesh_fields() {
    let b = built(&fixture());
    let val: Value = serde_json::from_str(&b.json).expect("valid JSON");
    for forbidden in ["mode", "cluster", "mesh", "admission"] {
        assert!(val.get(forbidden).is_none(), "unexpected key {forbidden}");
    }
}

#[test]
fn gw_45_the_gateway_view_has_the_fixed_bounds() {
    let mut s = snapshot();
    let services: Vec<Service> = (0..1025)
        .map(|i| http_svc("shop", &format!("s{i:04}"), "10.96.1.1"))
        .collect();
    s.services = services;
    s.gateways = vec![parent_gateway(
        "shop",
        "web",
        vec![parent_listener("http", 80, None)],
    )];
    // Four routes of 16 rules x 16 backends cover s0000..=s1023; a fifth route names s1024.
    let mut routes = Vec::with_capacity(5);
    for r in 0..4usize {
        let mut rules = Vec::with_capacity(16);
        for rule_i in 0..16usize {
            let mut backs = Vec::with_capacity(16);
            for b_i in 0..16usize {
                let idx = r * 256 + rule_i * 16 + b_i;
                backs.push(backend(None, &format!("s{idx:04}"), 80, None));
            }
            rules.push(RouteRule {
                matches: vec![prefix_match("/")],
                backend_refs: backs,
                ..RouteRule::default()
            });
        }
        let mut route = route_at(
            "shop",
            &format!("r{r}"),
            r as i64,
            vec![gateway_parent(None, "web", None, None)],
            rules,
        );
        route.generation = 1;
        routes.push(route);
    }
    routes.push(gw_route(
        "shop",
        "r4",
        4,
        1,
        vec![gateway_parent(None, "web", None, None)],
        &[],
        vec![backend(None, "s1024", 80, None)],
    ));
    s.routes = routes;

    let b = built(&s);
    assert_eq!(b.view.services.len(), 1024);
    assert_eq!(b.truncated, 1);
    assert_eq!(b.skipped, vec!["shop/s1024"]);
    assert_eq!(b.skipped_routes, vec!["shop/r4"]);
    assert!(
        !b.view.listeners[&80][0]
            .routes
            .iter()
            .any(|r| r.name == "shop/r4")
    );
    assert!(
        !b.view
            .generations
            .keys()
            .any(|k| k.starts_with("httproute/shop/r4@"))
    );

    let mesh = mesh_build(
        &s,
        "shop",
        "web",
        Mode::Mock,
        &Limits {
            max_services: 1,
            ..Limits::default()
        },
    );
    assert_eq!(mesh.view.services.len(), 1);
}

#[test]
fn gw_45_routes_count_in_the_byte_bound() {
    let mut s = snapshot();
    s.services = vec![http_svc("shop", "store", "10.96.0.7")];
    s.gateways = vec![parent_gateway(
        "shop",
        "web",
        vec![parent_listener("http", 80, None)],
    )];
    // 80 attached routes of ~60 KiB each (~4.8 MiB together, over the 4 MiB view limit).
    let long_value = "v".repeat(3800);
    s.routes = (0..80usize)
        .map(|i| {
            let mut r = gw_route(
                "shop",
                &format!("r{i:02}"),
                i as i64,
                1,
                vec![gateway_parent(None, "web", None, None)],
                &[],
                vec![backend(None, "store", 80, None)],
            );
            r.rules[0].matches = (0..15)
                .map(|m| RouteMatch {
                    path: Some(PathMatch {
                        kind: "PathPrefix".into(),
                        value: format!("/p{i}-{m}"),
                    }),
                    headers: vec![NameMatch {
                        kind: "Exact".into(),
                        name: format!("x-h{m}"),
                        value: long_value.clone(),
                    }],
                    ..RouteMatch::default()
                })
                .collect();
            r
        })
        .collect();

    let b = built(&s);
    assert!(b.json.len() <= (4 << 20), "len {}", b.json.len());
    assert!(!b.skipped_routes.is_empty());
    assert!(
        b.skipped_routes
            .iter()
            .all(|name| name.as_str() >= "shop/r60"),
        "youngest routes skipped: {:?}",
        b.skipped_routes
    );
    assert!(GatewayView::from_json(&b.json).is_ok());
}

#[test]
fn gw_45_from_json_refuses() {
    let base: Value = serde_json::from_str(GOLDEN.trim_end()).unwrap();
    let bad = |v: Value| {
        let s = serde_json::to_string(&v).unwrap();
        assert!(GatewayView::from_json(&s).is_err(), "accepted bad view");
    };

    // Unknown field at each level.
    let mut v = base.clone();
    v["extra"] = json!(1);
    bad(v);

    let mut v = base.clone();
    v["listeners"]["80"][0]["extra"] = json!(1);
    bad(v);

    let mut v = base.clone();
    v["listeners"]["80"][0]["routes"][0]["extra"] = json!(1);
    bad(v);

    let mut v = base.clone();
    v["listeners"]["80"][0]["routes"][0]["rules"][0]["extra"] = json!(1);
    bad(v);

    let mut v = base.clone();
    v["services"]["shop/store"]["extra"] = json!(1);
    bad(v);

    let mut v = base.clone();
    v["services"]["shop/store"]["endpoints"]["80"][0]["extra"] = json!(1);
    bad(v);

    // Bad format.
    let mut v = base.clone();
    v["format"] = json!(2);
    bad(v);

    // Bad ports: 0, 65536, 15100.
    for port in ["0", "65536", "15100"] {
        let mut v = base.clone();
        let entry = v["listeners"]["80"].clone();
        v["listeners"]
            .as_object_mut()
            .unwrap()
            .insert(port.into(), entry);
        bad(v);
    }

    // 65 listeners across ports.
    let mut v = base.clone();
    let mut ls = Vec::new();
    for i in 0..65 {
        ls.push(json!({"hostname": "*", "name": format!("l{i}"), "routes": []}));
    }
    v["listeners"] = json!({"80": ls});
    bad(v);

    // Invalid listener hostnames.
    for h in ["API.example.com", "a.*.com", &"a".repeat(254)] {
        let mut v = base.clone();
        v["listeners"]["80"][0]["hostname"] = json!(h);
        bad(v);
    }

    // 17 route hostnames.
    let mut v = base.clone();
    v["listeners"]["80"][0]["routes"][0]["hostnames"] = json!(
        (0..17)
            .map(|i| format!("h{i}.example.com"))
            .collect::<Vec<_>>()
    );
    bad(v);

    // Backend naming a Service the view does not hold.
    let mut v = base.clone();
    v["listeners"]["80"][0]["routes"][0]["rules"][0]["backends"][0]["service"] = json!("shop/none");
    bad(v);

    // Document over 4 MiB.
    let huge = format!("{}{}", GOLDEN.trim_end(), " ".repeat((4 << 20) + 1));
    assert!(GatewayView::from_json(&huge).is_err());
}

#[test]
fn gw_45_from_json_refuses_what_build_never_writes() {
    let base: Value = serde_json::from_str(GOLDEN.trim_end()).unwrap();
    let bad = |v: Value| {
        assert!(GatewayView::from_json(&serde_json::to_string(&v).unwrap()).is_err());
    };

    // Invalid route hostname.
    let mut v = base.clone();
    v["listeners"]["80"][0]["routes"][0]["hostnames"] = json!(["Bad.Example.com"]);
    bad(v);

    // Service holding routes.
    let mut v = base.clone();
    v["services"]["shop/store"]["routes"] = json!([]);
    // Non-empty routes on Service must be rejected.
    v["services"]["shop/store"]["routes"] = json!([{"name": "shop/store", "rules": []}]);
    bad(v);

    // Special endpoint (IPv4-mapped loopback and broadcast) and special service ClusterIPs.
    let mut v = base.clone();
    v["services"]["shop/store"]["endpoints"]["80"] =
        json!([{"ip": "::ffff:127.0.0.1", "port": 8080, "ready": true}]);
    bad(v);

    let mut v = base.clone();
    v["services"]["shop/store"]["endpoints"]["80"] =
        json!([{"ip": "255.255.255.255", "port": 8080, "ready": true}]);
    bad(v);

    for special_ip in [
        "127.0.0.1",
        "169.254.169.254",
        "::1",
        "::ffff:127.0.0.1",
        "255.255.255.255",
    ] {
        let mut v = base.clone();
        v["services"]["shop/store"]["ips"] = json!([special_ip]);
        bad(v);
    }

    // Invalid listener name or empty route hostnames.
    for lname in [
        "",
        "BadName",
        "has\nnewline",
        "*.example.com",
        &"a".repeat(254),
    ] {
        let mut v = base.clone();
        v["listeners"]["80"][0]["name"] = json!(lname);
        bad(v);
    }

    let mut v = base.clone();
    v["listeners"]["80"][0]["routes"][0]["hostnames"] = json!([]);
    bad(v);

    // Invalid gateway key.
    let mut v = base.clone();
    v["gateway"] = json!("web");
    bad(v);

    // Builder leaves out listener with invalid hostname/name, ignores invalid route hostname
    // and 17 hostnames, and filters IPv4-mapped/broadcast special endpoints and service IPs.
    let mut s = snapshot();
    let mut svc = http_svc("shop", "store", "10.96.0.7");
    svc.cluster_ips.push("127.0.0.1".parse().unwrap());
    svc.cluster_ips.push("169.254.169.254".parse().unwrap());
    svc.cluster_ips.push("255.255.255.255".parse().unwrap());
    s.services = vec![svc];
    s.slices = vec![slice(
        "shop",
        "store-x7k2p",
        "store",
        1,
        8080,
        vec![
            ep("::ffff:127.0.0.1", true),
            ep("::ffff:169.254.1.1", true),
            ep("255.255.255.255", true),
            ep("10.244.1.17", true),
        ],
    )];
    s.gateways = vec![parent_gateway(
        "shop",
        "web",
        vec![
            parent_listener("http", 80, None),
            parent_listener("bad", 80, Some("API.example.com")),
            parent_listener("BadName", 80, None),
        ],
    )];
    let many: Vec<&str> = (0..17).map(|_| "a.com").collect();
    let mut r_bad = gw_route(
        "shop",
        "bad-host",
        1,
        1,
        vec![gateway_parent(None, "web", None, None)],
        &["Bad.Host"],
        vec![backend(None, "store", 80, None)],
    );
    let r_many = gw_route(
        "shop",
        "many-hosts",
        2,
        1,
        vec![gateway_parent(None, "web", None, None)],
        &many,
        vec![backend(None, "store", 80, None)],
    );
    let r_ok = gw_route(
        "shop",
        "ok",
        3,
        1,
        vec![gateway_parent(None, "web", None, None)],
        &["ok.example.com"],
        vec![backend(None, "store", 80, None)],
    );
    r_bad.hostnames = vec!["Bad.Host".into()];
    s.routes = vec![r_bad, r_many, r_ok];
    let b = built(&s);
    assert_eq!(b.view.listeners[&80].len(), 1);
    assert_eq!(b.view.listeners[&80][0].routes.len(), 1);
    assert_eq!(b.view.listeners[&80][0].routes[0].name, "shop/ok");
    assert_eq!(b.view.services["shop/store"].endpoints[&80].len(), 1);
    assert_eq!(b.view.services["shop/store"].ips.len(), 1);
    assert!(GatewayView::from_json(&b.json).is_ok());
}

#[test]
fn gw_45_errors_are_short() {
    let huge_key = "k".repeat(1 << 20);
    let text = format!(r#"{{"{huge_key}":1}}"#);
    let err = GatewayView::from_json(&text).unwrap_err();
    assert!(err.len() <= 200, "err len {}", err.len());
}

const GOLDEN_HTTPS: &str = include_str!("golden/gateway_view_https.json");

fn https_listener(name: &str, port: u16, hostname: Option<&str>, certs: &[&str]) -> ParentListener {
    let mut l = parent_listener(name, port, hostname);
    l.certificates = certs.iter().map(|c| (*c).to_string()).collect();
    l
}

#[test]
fn gw_106_https_certificates_golden_and_dedup() {
    let mut s = snapshot();
    s.services = vec![http_svc("shop", "store", "10.96.0.7")];
    s.slices = vec![slice(
        "shop",
        "store-x7k2p",
        "store",
        1,
        8080,
        vec![ep("10.244.1.17", true)],
    )];
    s.gateways = vec![parent_gateway(
        "shop",
        "web",
        vec![
            parent_listener("http", 80, None),
            https_listener(
                "api",
                443,
                Some("api.example.com"),
                &["api-tls", "api-tls", "old-tls"],
            ),
            https_listener("any", 443, None, &["web-tls"]),
        ],
    )];
    s.routes = vec![gw_route(
        "shop",
        "store",
        1,
        3,
        vec![gateway_parent(None, "web", None, None)],
        &[],
        vec![backend(None, "store", 80, None)],
    )];
    let got = built(&s);
    assert_eq!(got.json, GOLDEN_HTTPS);
    assert_eq!(
        got.view.listeners[&443][0].certificates.as_deref(),
        Some(&["api-tls".to_string(), "old-tls".to_string()][..])
    );
    assert_eq!(
        got.view.listeners[&443][1].certificates.as_deref(),
        Some(&["web-tls".to_string()][..])
    );
    assert!(got.view.listeners[&80][0].certificates.is_none());
    let round_trip = GatewayView::from_json(&got.json).expect("valid HTTPS view");
    assert_eq!(round_trip, got.view);
    assert_eq!(round_trip.to_json(), got.json);
    assert_eq!(etag(&round_trip.to_json()), got.etag);
}

#[test]
fn gw_106_from_json_refuses_invalid_and_mixed_certificates() {
    let base: Value = serde_json::from_str(GOLDEN_HTTPS).unwrap();
    let assert_refused = |v: Value, label: &str| {
        let err = GatewayView::from_json(&v.to_string()).expect_err(label);
        assert!(
            err.contains("certificates"),
            "{label}: error must name certificates"
        );
    };

    // Empty certificates list.
    let mut v = base.clone();
    v["listeners"]["443"][0]["certificates"] = json!([]);
    assert_refused(v, "empty certificates");

    // Boundary 64 accepted vs 65 refused (repeated within the 16-distinct view limit).
    let mut v64 = base.clone();
    let list64: Vec<String> = (0..64).map(|i| format!("c{}", i % 16)).collect();
    v64["listeners"]["443"] = json!([{
        "certificates": list64,
        "hostname": "*",
        "name": "any",
        "routes": []
    }]);
    assert!(
        GatewayView::from_json(&v64.to_string()).is_ok(),
        "64 names (<=16 distinct) must be accepted"
    );

    let mut v65 = v64.clone();
    let list65: Vec<String> = (0..65).map(|i| format!("c{}", i % 16)).collect();
    v65["listeners"]["443"][0]["certificates"] = json!(list65);
    assert_refused(v65, "65 certificate names");

    // DNS-1123 subdomain boundary: 253 accepted vs 254 refused, plus 63 vs 64 label and bad chars.
    let sub253 = format!("{}a", "a.".repeat(126));
    assert_eq!(sub253.len(), 253);
    let sub254 = format!("{}ab", "a.".repeat(126));
    assert_eq!(sub254.len(), 254);
    let label63 = "a".repeat(63);
    let label64 = "a".repeat(64);
    for ok_name in [sub253.as_str(), label63.as_str(), "a1-b2.c3"] {
        let mut ok_v = base.clone();
        ok_v["listeners"]["443"] = json!([{
            "certificates": [ok_name],
            "hostname": "*",
            "name": "any",
            "routes": []
        }]);
        assert!(
            GatewayView::from_json(&ok_v.to_string()).is_ok(),
            "valid certificate name boundary must succeed"
        );
    }
    for bad_name in [
        "../x",
        "a/b",
        "Web-tls",
        "*.wild",
        "*",
        "-lead",
        "trail-",
        "a..b",
        "",
        sub254.as_str(),
        label64.as_str(),
    ] {
        let mut bad_v = base.clone();
        bad_v["listeners"]["443"][0]["certificates"] = json!([bad_name]);
        assert_refused(bad_v, "invalid DNS-1123 certificate name");
    }

    // Distinct view names boundary: 16 distinct accepted vs 17 distinct refused across view.
    let mut v16 = base.clone();
    let d15: Vec<String> = (0..15).map(|i| format!("s{i}")).collect();
    v16["listeners"]["443"][0]["certificates"] = json!(d15);
    v16["listeners"]["443"][1]["certificates"] = json!(["s15"]);
    assert!(
        GatewayView::from_json(&v16.to_string()).is_ok(),
        "16 distinct names across view must succeed"
    );

    let mut v17 = v16.clone();
    v17["listeners"]["443"][1]["certificates"] = json!(["s15", "s16"]);
    assert_refused(v17, "17 distinct names across view");

    // Mixed port: one listener with certificates and one without (both orders).
    let mut mix1 = base.clone();
    mix1["listeners"]["443"][1]
        .as_object_mut()
        .unwrap()
        .remove("certificates");
    assert_refused(mix1, "mixed port: with then without certificates");

    let mut mix2 = base.clone();
    mix2["listeners"]["443"][0]
        .as_object_mut()
        .unwrap()
        .remove("certificates");
    assert_refused(mix2, "mixed port: without then with certificates");
}

fn any_gateway_snapshot() -> impl Strategy<Value = Snapshot> {
    let hosts = prop::sample::select(vec![
        "api.example.com",
        "*.example.com",
        "a.example.com",
        "other.org",
    ]);
    let listeners = prop::collection::vec(
        (
            prop::sample::select(vec![80u16, 80, 8080]),
            prop::option::of(hosts.clone()),
            prop::sample::select(vec![RouteNamespaces::Same, RouteNamespaces::All]),
        ),
        2..=4,
    );
    let routes = prop::collection::vec(
        (
            prop::sample::select(vec!["shop", "other"]),
            0i64..4,
            prop::collection::vec(hosts, 0..3),
            prop::bool::ANY,
        ),
        0..=8,
    );
    (listeners, routes).prop_map(|(listeners, routes)| {
        let mut s = snapshot();
        s.services = vec![
            http_svc("shop", "store", "10.96.0.7"),
            http_svc("other", "own", "10.96.0.9"),
        ];
        s.slices = vec![slice(
            "shop",
            "store-s",
            "store",
            1,
            8080,
            vec![ep("10.244.1.17", true), ep("127.0.0.1", true)],
        )];
        let ls = listeners
            .into_iter()
            .enumerate()
            .map(|(i, (port, hostname, ns))| ParentListener {
                name: format!("l{i}"),
                port,
                hostname: hostname.map(Into::into),
                namespaces: ns,
                http_route: true,
                certificates: vec![],
            })
            .collect();
        s.gateways = vec![parent_gateway("shop", "web", ls)];
        s.routes = routes
            .into_iter()
            .enumerate()
            .map(|(i, (ns, created, hs, cross))| {
                let target = if cross {
                    backend(Some("other"), "own", 80, None)
                } else {
                    backend(Some("shop"), "store", 80, None)
                };
                let hs_refs: Vec<&str> = hs.to_vec();
                gw_route(
                    ns,
                    &format!("r{i}"),
                    created,
                    1,
                    vec![gateway_parent(Some("shop"), "web", None, None)],
                    &hs_refs,
                    vec![target],
                )
            })
            .collect();
        s.grants = Some(vec![route_grant("other", "shop")]);
        s
    })
}

fn reordered_snap(s: &Snapshot, seed: u64) -> Snapshot {
    Snapshot {
        services: shuffle(&s.services, seed ^ 1),
        slices: shuffle(&s.slices, seed ^ 2),
        routes: shuffle(&s.routes, seed ^ 3),
        gateways: s
            .gateways
            .iter()
            .map(|g| ParentGateway {
                listeners: shuffle(&g.listeners, seed ^ 4),
                ..g.clone()
            })
            .collect(),
        ..s.clone()
    }
}

proptest! {
    #[test]
    fn gw_44_any_order_gives_the_same_bytes(s in any_gateway_snapshot(), seed in any::<u64>()) {
        let a = built(&s);
        let b = built(&reordered_snap(&s, seed));
        prop_assert_eq!(a.json, b.json);
        prop_assert_eq!(a.etag, b.etag);
    }

    #[test]
    fn gw_45_from_json_reads_every_built_view_back(s in any_gateway_snapshot()) {
        let b = built(&s);
        let parsed = GatewayView::from_json(&b.json);
        prop_assert!(parsed.is_ok());
        prop_assert_eq!(parsed.unwrap().to_json(), b.json);
    }
}

#[test]
fn gw_131_only_h2c_is_in_the_gateway_view() {
    let plain = built(&fixture());
    let with = |value: &str| {
        let mut s = fixture();
        s.services[0].ports[0].app_protocol = Some(value.into());
        s
    };
    for value in ["https", "kubernetes.io/ws", ""] {
        assert_eq!(built(&with(value)).json, plain.json, "{value}");
    }

    let s = with(H2C);
    let b = built(&s);
    let json: Value = serde_json::from_str(&b.json).unwrap();
    assert_eq!(
        json["services"]["shop/store"]["ports"]["80"],
        json!({"appProtocol": H2C, "name": "http", "targetPort": "http"})
    );
    assert_eq!(
        json["services"]["shop/cart"]["ports"]["80"]["appProtocol"],
        Value::Null
    );
    assert_ne!(b.etag, plain.etag);
    let read = GatewayView::from_json(&b.json).expect("the view reads back");
    assert_eq!(read.to_json(), b.json);
    for value in ["https", ""] {
        let mut other = json.clone();
        other["services"]["shop/store"]["ports"]["80"]["appProtocol"] = value.into();
        assert!(GatewayView::from_json(&other.to_string()).is_err());
    }

    let mesh = mesh_build(&s, "shop", "web", Mode::Discovery, &Limits::default());
    assert!(!mesh.json.contains("appProtocol"));
    let mut mesh: Value = serde_json::from_str(&mesh.json).unwrap();
    assert!(View::from_json(&mesh.to_string(), &Limits::default()).is_ok());
    mesh["services"]["shop/store"]["ports"]["80"]["appProtocol"] = H2C.into();
    assert!(View::from_json(&mesh.to_string(), &Limits::default()).is_err());
}

#[test]
fn gw_143_a_view_with_a_redirect_reads_back_and_nothing_else_does() {
    let mut s = fixture();
    let rule = &mut s.routes[0].rules[0];
    rule.backend_refs.clear();
    rule.filters = vec![RouteFilter {
        kind: "RequestRedirect".into(),
        request_header_modifier: None,
        response_header_modifier: None,
        request_mirror: None,
        request_redirect: Some(Redirect {
            scheme: Some("https".into()),
            status: Some(301),
            ..Redirect::default()
        }),
    }];
    let b = built(&s);
    let read = GatewayView::from_json(&b.json).expect("the view reads back");
    assert_eq!(read.to_json(), b.json);
    let json: Value = serde_json::from_str(&b.json).unwrap();
    // The routes of the listener without a hostname are oldest first.
    let at = "/listeners/80/1/routes/0/rules/0";
    let rule = json.pointer(at).unwrap();
    assert_eq!(rule["backends"], json!([]));
    assert_eq!(
        rule["filters"],
        json!({"redirect": {"scheme": "https", "status": 301}})
    );

    let with = |field: &str, value: Value| {
        let mut json = json.clone();
        json.pointer_mut(at).unwrap()[field] = value;
        GatewayView::from_json(&json.to_string())
    };
    let redirect = |value: Value| with("filters", json!({"redirect": value}));
    assert!(redirect(json!({"status": 308})).is_ok());
    for bad in [
        json!({}),
        json!({"status": 300}),
        json!({"status": 301, "scheme": "ftp"}),
        json!({"status": 301, "hostname": "*.a.test"}),
        json!({"status": 301, "hostname": "10.0.0.1"}),
        json!({"status": 301, "hostname": "a.test\r\nx: y"}),
        json!({"status": 301, "port": 0}),
        json!({"status": 301, "path": {"type": "Other", "value": "/"}}),
        json!({"status": 301, "path": {"type": "ReplaceFullPath", "value": "x"}}),
        json!({"status": 301, "path": {"type": "ReplaceFullPath", "value": "/\r\n"}}),
        json!({"status": 301, "other": 1}),
    ] {
        assert!(redirect(bad.clone()).is_err(), "{bad}");
    }
    let backend = json!([{"port": 80, "service": "shop/cart", "weight": 1}]);
    assert!(with("backends", backend).is_err());
    let mirrored = json!({
        "mirrors": [{"denominator": 1, "numerator": 1, "port": 80, "service": "shop/cart"}],
        "redirect": {"status": 301},
    });
    assert!(with("filters", mirrored).is_err());
    let prefix = json!({"redirect": {
        "path": {"type": "ReplacePrefixMatch", "value": "/x"}, "status": 301,
    }});
    assert!(with("filters", prefix.clone()).is_ok());
    let mut two = json.clone();
    let rule = two.pointer_mut(at).unwrap();
    rule["filters"] = prefix;
    let first = rule["matches"][0].clone();
    rule["matches"].as_array_mut().unwrap().push(first);
    assert!(GatewayView::from_json(&two.to_string()).is_err());

    // A mesh view never holds a redirect.
    let mut s = fixture();
    s.routes = vec![route_at(
        "shop",
        "mesh",
        1,
        vec![crate::mesh::testkit::parent(None, "store", None)],
        vec![to_backends(vec![])],
    )];
    let mesh = mesh_build(&s, "shop", "web", Mode::Discovery, &Limits::default());
    let mut mesh: Value = serde_json::from_str(&mesh.json).unwrap();
    assert!(View::from_json(&mesh.to_string(), &Limits::default()).is_ok());
    mesh["services"]["shop/store"]["routes"][0]["rules"][0]["filters"] =
        json!({"redirect": {"status": 301}});
    assert!(View::from_json(&mesh.to_string(), &Limits::default()).is_err());
}
