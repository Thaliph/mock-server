//! GW-141 and GW-142: the `RequestRedirect` filter (spec §7.10 "Redirects").

use proptest::prelude::*;

use super::*;
use crate::gateway::host::{Host, request_host};
use crate::mesh::input::{PathMatch, Redirect, RedirectPath};
use crate::mesh::testkit::{backend, http_svc, parent, route_at};

fn view(json: serde_json::Value) -> RedirectView {
    serde_json::from_value(json).unwrap()
}

fn prefix(value: &str) -> Vec<MatchView> {
    vec![MatchView {
        path: Some(PathView {
            kind: "PathPrefix".into(),
            value: value.into(),
        }),
        ..MatchView::default()
    }]
}

fn at(redirect: &RedirectView, matched: &str, host: &str, target: &str) -> String {
    let received = Received {
        tls: false,
        port: 80,
        host: &request_host(host).unwrap(),
        target,
    };
    redirect.location(&prefix(matched), received)
}

#[test]
fn gw_141_scheme_and_port() {
    for tls in [false, true] {
        for listener in [80, 443, 8080, 8443] {
            for scheme in [None, Some("http"), Some("https")] {
                for port in [None, Some(80), Some(443), Some(8443)] {
                    let redirect = RedirectView {
                        hostname: None,
                        path: None,
                        port,
                        scheme: scheme.map(Into::into),
                        status: 301,
                    };
                    let received = Received {
                        tls,
                        port: listener,
                        host: &Host::Name("a.test".into()),
                        target: "/x",
                    };
                    let https = scheme.map_or(tls, |s| s == "https");
                    let known = if https { 443 } else { 80 };
                    let expected = port.unwrap_or(if scheme.is_some() { known } else { listener });
                    let shown = if expected == known {
                        String::new()
                    } else {
                        format!(":{expected}")
                    };
                    let name = if https { "https" } else { "http" };
                    assert_eq!(
                        redirect.location(&prefix("/"), received),
                        format!("{name}://a.test{shown}/x"),
                        "{tls} {listener} {scheme:?} {port:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn gw_141_paths() {
    let replace = |value: &str| {
        view(serde_json::json!({
            "path": {"type": "ReplacePrefixMatch", "value": value}, "status": 302
        }))
    };
    for matched in ["/foo", "/foo/"] {
        for (value, expected) in [
            ("/xyz", ["/xyz/bar", "/xyz/", "/xyz"]),
            ("/xyz/", ["/xyz/bar", "/xyz/", "/xyz/"]),
            ("/", ["/bar", "/", "/"]),
            ("", ["/bar", "/", "/"]),
        ] {
            for (target, path) in ["/foo/bar", "/foo/", "/foo"].into_iter().zip(expected) {
                assert_eq!(
                    at(&replace(value), matched, "a.test", target),
                    format!("http://a.test{path}"),
                    "{matched} {value} {target}"
                );
            }
        }
    }
    assert_eq!(
        at(&replace("/xyz"), "/", "a.test", "/bar"),
        "http://a.test/xyz/bar"
    );

    let full = |value: &str| {
        view(serde_json::json!({
            "path": {"type": "ReplaceFullPath", "value": value}, "status": 302
        }))
    };
    assert_eq!(
        at(&full("/new"), "/", "a.test", "/old/x?q=1"),
        "http://a.test/new?q=1"
    );
    assert_eq!(at(&full(""), "/", "a.test", "/old"), "http://a.test/");
}

#[test]
fn gw_141_host_query_and_odd_targets() {
    let same = view(serde_json::json!({"status": 302}));
    for (host, target, expected) in [
        ("A.Test:8080", "/x?", "http://a.test/x?"),
        (
            "a.test",
            "/x?u=//e.test/?y",
            "http://a.test/x?u=//e.test/?y",
        ),
        ("[::1]:80", "/", "http://[::1]/"),
        ("10.0.0.1", "/", "http://10.0.0.1/"),
        ("a.test", "*", "http://a.test/"),
        ("a.test", "//e.test/x", "http://a.test//e.test/x"),
        ("a.test", "/caf\u{e9}", "http://a.test/caf%C3%A9"),
    ] {
        assert_eq!(at(&same, "/", host, target), expected);
    }
    let named = view(serde_json::json!({"hostname": "b.test", "status": 302}));
    assert_eq!(at(&named, "/", "a.test", "/x"), "http://b.test/x");
}

proptest! {
    #[test]
    fn gw_141_the_location_is_printable_and_keeps_its_authority(
        target in "/\\PC{0,40}",
        value in "(/[!-\"$->@-\\[\\]-~]{0,10})?",
        kind in prop::sample::select(vec!["ReplaceFullPath", "ReplacePrefixMatch"]),
        port in prop::option::of(1u16..),
    ) {
        let redirect = RedirectView {
            hostname: None,
            path: Some(PathView { kind: kind.into(), value }),
            port,
            scheme: Some("https".into()),
            status: 301,
        };
        prop_assert_eq!(redirect.refused(), None);
        let url = at(&redirect, "/", "a.test", &target);
        prop_assert!(url.bytes().all(|b| b.is_ascii_graphic()));
        let rest = url.strip_prefix("https://").unwrap();
        let expected = match port {
            None | Some(443) => "a.test".to_string(),
            Some(port) => format!("a.test:{port}"),
        };
        prop_assert_eq!(rest.split_once('/').unwrap().0, expected);
    }
}

fn filter(redirect: Redirect) -> RouteFilter {
    RouteFilter {
        kind: "RequestRedirect".into(),
        request_header_modifier: None,
        response_header_modifier: None,
        request_mirror: None,
        request_redirect: Some(redirect),
    }
}

fn path(kind: &str, value: Option<&str>) -> Redirect {
    Redirect {
        path: Some(RedirectPath {
            kind: kind.into(),
            value: value.map(Into::into),
        }),
        ..Redirect::default()
    }
}

fn matching(kind: &str, value: &str) -> RouteMatch {
    RouteMatch {
        path: Some(PathMatch {
            kind: kind.into(),
            value: value.into(),
        }),
        ..RouteMatch::default()
    }
}

fn route(rule: RouteRule) -> Route {
    route_at("shop", "r", 1, vec![parent(None, "cart", None)], vec![rule])
}

fn services() -> Vec<Service> {
    vec![http_svc("shop", "cart", "10.96.0.7")]
}

#[test]
fn gw_142_a_redirect_is_programmed_for_a_gateway_and_not_for_a_service() {
    let r = route(RouteRule {
        filters: vec![filter(Redirect {
            scheme: Some("https".into()),
            hostname: Some("www.example.com".into()),
            port: Some(8443),
            status: Some(301),
            ..path("ReplaceFullPath", Some("/new"))
        })],
        ..RouteRule::default()
    });
    let gateway = compile_for_gateway(&r, &services(), None);
    assert!(gateway.programmed);
    assert!(gateway.targets().is_empty());
    assert!(gateway.rules()[0].backends.is_empty());
    assert_eq!(
        serde_json::to_string(&gateway.rules()[0].filters).unwrap(),
        r#"{"redirect":{"hostname":"www.example.com","path":{"type":"ReplaceFullPath","value":"/new"},"port":8443,"scheme":"https","status":301}}"#
    );

    let service = compile(&r, &services(), None);
    assert!(!service.programmed);
    assert_eq!(service.view_for("shop/cart"), None);
    assert_eq!(
        service.parents[0].accepted.message,
        "unsupported: rules[0].filters[0].type: RequestRedirect"
    );

    let plain = route(RouteRule {
        filters: vec![filter(Redirect::default())],
        ..RouteRule::default()
    });
    let plain = compile_for_gateway(&plain, &services(), None);
    let redirect = plain.rules()[0].filters.as_ref().unwrap().redirect.clone();
    assert_eq!(redirect, Some(view(serde_json::json!({"status": 302}))));
}

#[test]
fn gw_142_each_value_out_of_the_table_names_its_field() {
    let refused = |rule: RouteRule| {
        let c = compile_for_gateway(&route(rule), &services(), None);
        assert!(!c.programmed && c.rules().is_empty());
        assert_eq!(c.route_accepted().reason, "UnsupportedValue");
        c.route_accepted().message.clone()
    };
    let one = |redirect: Redirect| RouteRule {
        filters: vec![filter(redirect)],
        ..RouteRule::default()
    };
    let with = |set: fn(&mut Redirect)| {
        let mut redirect = Redirect::default();
        set(&mut redirect);
        redirect
    };
    let long = format!("/{}", "a".repeat(1024));
    for (redirect, field) in [
        (with(|r| r.scheme = Some("ftp".into())), "scheme"),
        (with(|r| r.hostname = Some("*.a.test".into())), "hostname"),
        (with(|r| r.hostname = Some("10.0.0.1".into())), "hostname"),
        (with(|r| r.hostname = Some("a.test/x".into())), "hostname"),
        (with(|r| r.port = Some(0)), "port"),
        (with(|r| r.port = Some(65_536 + 80)), "port"),
        (with(|r| r.status = Some(300)), "statusCode"),
        (with(|r| r.status = Some(65_536 + 301)), "statusCode"),
        (path("Other", None), "path.type: Other"),
        (path("ReplaceFullPath", None), "path.replaceFullPath"),
        (path("ReplaceFullPath", Some("new")), "path.replaceFullPath"),
        (
            path("ReplaceFullPath", Some("/a?b")),
            "path.replaceFullPath",
        ),
        (
            path("ReplaceFullPath", Some("/a#b")),
            "path.replaceFullPath",
        ),
        (
            path("ReplaceFullPath", Some("/a\\b")),
            "path.replaceFullPath",
        ),
        (
            path("ReplaceFullPath", Some("/a b")),
            "path.replaceFullPath",
        ),
        (
            path("ReplacePrefixMatch", Some(&long)),
            "path.replacePrefixMatch",
        ),
    ] {
        assert_eq!(
            refused(one(redirect)),
            format!("unsupported: rules[0].filters[0].requestRedirect.{field}")
        );
    }

    for matches in [
        vec![matching("Exact", "/a")],
        vec![matching("PathPrefix", "/a"), matching("PathPrefix", "/b")],
    ] {
        let rule = RouteRule {
            matches,
            ..one(path("ReplacePrefixMatch", Some("/x")))
        };
        assert_eq!(
            refused(rule),
            "unsupported: rules[0].filters[0].requestRedirect.path.type: ReplacePrefixMatch"
        );
    }

    let mut twice = one(Redirect::default());
    twice.filters.push(filter(Redirect::default()));
    assert_eq!(
        refused(twice),
        "unsupported: rules[0].filters[1].type: RequestRedirect"
    );
    let mut empty = one(Redirect::default());
    empty.filters[0].request_redirect = None;
    assert_eq!(
        refused(empty),
        "unsupported: rules[0].filters[0].requestRedirect"
    );
    let mut to_backend = one(Redirect::default());
    to_backend.backend_refs = vec![backend(None, "cart", 80, None)];
    assert_eq!(refused(to_backend), "unsupported: rules[0].backendRefs");
    let mut mirrored = one(Redirect::default());
    mirrored.filters.push(RouteFilter {
        kind: "RequestMirror".into(),
        request_redirect: None,
        request_mirror: Some(Mirror {
            group: String::new(),
            kind: "Service".into(),
            namespace: None,
            name: "cart".into(),
            port: Some(80),
            percent: None,
            fraction: None,
        }),
        ..mirrored.filters[0].clone()
    });
    assert_eq!(
        refused(mirrored),
        "unsupported: rules[0].filters[1].type: RequestMirror"
    );
}
