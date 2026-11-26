//! GW-42 (hostnames): the valid forms, the wildcard match, the effective hostnames of a route
//! on a listener and the request host (spec §7.10 "Route attachment", "Listener selection").

use std::net::IpAddr;

use super::host::{ANY, Host, effective, matches, request_host, specificity, valid};

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

fn name(n: &str) -> Host {
    Host::Name(n.into())
}

fn ip(text: &str) -> Host {
    Host::Ip(text.parse::<IpAddr>().expect("an IP literal"))
}

#[test]
fn gw_42_effective_hostnames() {
    let cases: [(Option<&str>, &[&str], &[&str]); 7] = [
        (None, &[], &[ANY]),
        (None, &["a.com"], &["a.com"]),
        (Some("a.com"), &[], &["a.com"]),
        (
            Some("*.example.com"),
            &["a.example.com"],
            &["a.example.com"],
        ),
        (
            Some("a.example.com"),
            &["*.example.com"],
            &["a.example.com"],
        ),
        (
            Some("*.example.com"),
            &["*.a.example.com"],
            &["*.a.example.com"],
        ),
        (
            Some("*.example.com"),
            &["a.example.com", "b.org"],
            &["a.example.com"],
        ),
    ];
    for (listener, route, want) in cases {
        assert_eq!(
            effective(listener, &names(route)),
            names(want),
            "listener {listener:?}, route {route:?}"
        );
    }
    // Sorted and distinct: the more specific of a pair, once.
    assert_eq!(
        effective(
            Some("*.example.com"),
            &names(&["b.example.com", "a.example.com", "b.example.com"])
        ),
        names(&["a.example.com", "b.example.com"])
    );
    assert_eq!(
        effective(
            Some("a.example.com"),
            &names(&["*.example.com", "a.example.com"])
        ),
        names(&["a.example.com"])
    );
    assert_eq!(
        effective(None, &names(&["b.org", "a.com", "b.org"])),
        names(&["a.com", "b.org"])
    );
    // An invalid route hostname intersects nothing; the others still do.
    assert_eq!(
        effective(None, &names(&["Bad.com", "a_b.com", "a.com"])),
        names(&["a.com"])
    );
    assert_eq!(effective(None, &names(&["Bad.com"])), Vec::<String>::new());
    assert_eq!(
        effective(Some("*.example.com"), &names(&["*"])),
        Vec::<String>::new()
    );
    // More than 16 route hostnames: the whole list intersects nothing; 16 still do.
    let many: Vec<String> = (0..17).map(|i| format!("h{i}.example.com")).collect();
    assert_eq!(effective(None, &many), Vec::<String>::new());
    assert_eq!(effective(None, &many[..16]).len(), 16);
    // An invalid listener hostname gets no route.
    assert_eq!(
        effective(Some("API.example.com"), &[]),
        Vec::<String>::new()
    );
    assert_eq!(
        effective(Some("API.example.com"), &names(&["api.example.com"])),
        Vec::<String>::new()
    );
}

#[test]
fn gw_42_a_wildcard_needs_one_more_label() {
    let w = "*.example.com";
    assert!(matches(w, &name("a.example.com")));
    assert!(matches(w, &name("a.b.example.com")));
    assert!(!matches(w, &name("example.com")));
    assert!(!matches(w, &name("aexample.com")));
    assert!(!matches(w, &name(".example.com")));
    // Exact hostnames match the same host only; `*` matches any host.
    assert!(matches("a.example.com", &name("a.example.com")));
    assert!(!matches("a.example.com", &name("b.example.com")));
    assert!(!matches("a.example.com", &name("x.a.example.com")));
    assert!(matches(ANY, &name("a.example.com")));
    assert!(matches(ANY, &ip("10.0.0.1")));
    // An IP literal matches only `*`, also a hostname that is its text.
    assert!(!matches("10.0.0.1", &ip("10.0.0.1")));
    assert!(!matches("*.0.0.1", &ip("10.0.0.1")));
}

#[test]
fn gw_42_the_request_host() {
    assert_eq!(
        request_host("API.Example.COM:8080"),
        Some(name("api.example.com"))
    );
    assert_eq!(
        request_host("api.example.com."),
        Some(name("api.example.com"))
    );
    assert_eq!(
        request_host("api.example.com.:80"),
        Some(name("api.example.com"))
    );
    assert_eq!(request_host("[::1]:80"), Some(ip("::1")));
    assert_eq!(request_host("[::1]"), Some(ip("::1")));
    assert_eq!(request_host("10.0.0.1"), Some(ip("10.0.0.1")));
    assert_eq!(request_host("10.0.0.1:8080"), Some(ip("10.0.0.1")));
    for bad in [
        "",
        "exa mple",
        "a..com",
        "u@a.com",
        "(invalid)",
        ".",
        "a.com:",
        "a.com:x",
        "a.com:99999",
        "[::1",
        "[nope]:80",
        "::1",
        "a.com/x",
        "*.example.com",
    ] {
        assert_eq!(request_host(bad), None, "{bad:?}");
    }
    let long = format!("{}.com", "a".repeat(250));
    assert_eq!(long.len(), 254);
    assert_eq!(request_host(&long), None);
}

#[test]
fn gw_42_valid_hostnames() {
    let label = "a".repeat(63);
    let at_253 = format!("{label}.{label}.{label}.{}", "b".repeat(61));
    assert_eq!(at_253.len(), 253);
    for good in [
        "a.com",
        "a",
        "*.example.com",
        "*.a",
        "a-b.c0.example",
        "0.example",
        label.as_str(),
        at_253.as_str(),
    ] {
        assert!(valid(good), "{good:?}");
    }
    let at_254 = format!("{at_253}c");
    let wide = format!("{}.com", "a".repeat(64));
    for bad in [
        "",
        "*",
        "*.",
        ".a.com",
        "a.com.",
        "a..com",
        "API.example.com",
        "a.*.com",
        "**.a.com",
        "*a.com",
        "-a.com",
        "a-.com",
        "a_b.com",
        "a b.com",
        "a.com:80",
        "é.com",
        at_254.as_str(),
        wide.as_str(),
    ] {
        assert!(!valid(bad), "{bad:?}");
    }
}

#[test]
fn gw_43_hostnames_sort_by_specificity() {
    let mut list = vec![
        ANY,
        "*.example.com",
        "a.example.com",
        "*.a.example.com",
        "bb.example.com",
    ];
    list.sort_by_key(|h| (specificity(h), *h));
    assert_eq!(
        list,
        [
            "bb.example.com",
            "a.example.com",
            "*.a.example.com",
            "*.example.com",
            ANY
        ]
    );
}
