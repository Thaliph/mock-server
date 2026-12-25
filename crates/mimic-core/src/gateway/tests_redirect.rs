//! GW-141: the `Location` of a redirect (spec §7.10 "Redirects").

use proptest::prelude::*;

use super::host::{Host, request_host};
use super::redirect::{MAX_LOCATION, Received, location};
use crate::mesh::route::{MatchView, PathView, RedirectView};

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
    location(redirect, &prefix(matched), received).unwrap()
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
                        location(&redirect, &prefix("/"), received),
                        Some(format!("{name}://a.test{shown}/x")),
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

    // The matcher removes one trailing `/`, and so does the redirect.
    assert_eq!(
        at(&replace("/xyz"), "/foo//", "a.test", "/foo//bar"),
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

#[test]
fn gw_141_a_location_over_16_kib_is_none() {
    let same = view(serde_json::json!({"status": 302}));
    let host = Host::Name("a.test".into());
    let length = |target: String| {
        let received = Received {
            tls: false,
            port: 80,
            host: &host,
            target: &target,
        };
        location(&same, &prefix("/"), received).map(|l| l.len())
    };
    let room = MAX_LOCATION - "http://a.test/?".len();
    assert_eq!(
        length(format!("/?{}", "a".repeat(room))),
        Some(MAX_LOCATION)
    );
    assert_eq!(length(format!("/?{}", "a".repeat(room + 1))), None);
    // One byte becomes three: the last one can pass the bound by one or two.
    for over in [1, 2] {
        let target = format!("/?{}\u{7f}", "a".repeat(room - 3 + over));
        assert_eq!(length(target), None);
    }
    // Two bytes of UTF-8 become six.
    assert_eq!(length(format!("/?{}", "\u{e9}".repeat(room / 6 + 1))), None);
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
