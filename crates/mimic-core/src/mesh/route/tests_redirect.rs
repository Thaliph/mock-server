//! GW-142: the `RequestRedirect` filter (spec §7.10 "Redirects").

use super::*;
use crate::mesh::input::{PathMatch, Redirect, RedirectPath};
use crate::mesh::testkit::{backend, http_svc, parent, route_at};

fn view(json: serde_json::Value) -> RedirectView {
    serde_json::from_value(json).unwrap()
}

fn filter(redirect: Redirect) -> RouteFilter {
    RouteFilter {
        kind: "RequestRedirect".into(),
        request_redirect: Some(redirect),
        ..RouteFilter::default()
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
    assert!(gateway.parents.is_empty());
    assert_eq!(gateway.view_for("shop/cart"), None);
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
fn gw_142_the_items_of_a_redirect_are_checked_last() {
    let bad = Redirect {
        port: Some(0),
        ..Redirect::default()
    };
    let rule = RouteRule {
        filters: vec![filter(bad)],
        request_timeout: Some("1x".into()),
        ..RouteRule::default()
    };
    let c = compile_for_gateway(&route(rule), &services(), None);
    let message = &c.route_accepted().message;
    assert_eq!(message, "unsupported: rules[0].timeouts.request");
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
        request_mirror: Some(Mirror {
            group: String::new(),
            kind: "Service".into(),
            namespace: None,
            name: "cart".into(),
            port: Some(80),
            percent: None,
            fraction: None,
        }),
        ..RouteFilter::default()
    });
    assert_eq!(
        refused(mirrored),
        "unsupported: rules[0].filters[1].type: RequestMirror"
    );
}
