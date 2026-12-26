//! Fuzz target for the gateway view reader, selection table, and edge checks (spec GW-62,
//! §7.10).
//!
//! Feeds both raw inputs and mutated copies of the seed gateway view to `GatewayView::from_json`,
//! verifying short error messages, canonical round-trip fixed points, and the lookup property of
//! `GatewayTable::select` (GW-62): with a port, a host and a target taken from the input (its
//! query and its lines with a `:` as the request side of the matches, #780, also given to
//! `Matches::first` over every match of the view, #791), the
//! listener and the entry that it returns have a hostname that matches the request host, and
//! their indexes are in the view. It also exercises `gateway::edge::{check, strip_request,
//! strip_response}` and `gateway::host::request_host` on raw bytes without panics, and checks
//! that an accepted path has no dot segment and no `\` (GW-47, with the `..;`, `..%3b` and
//! `..%2f` forms of GW-78). The `Location` of a redirect keeps its host (GW-141).

#![no_main]

use std::collections::BTreeSet;
use std::net::IpAddr;

use libfuzzer_sys::fuzz_target;
use mimic_core::gateway::edge::{EdgeRequest, Version, check, strip_request, strip_response};
use mimic_core::gateway::host::{self, Host, request_host};
use mimic_core::gateway::redirect::{MAX_LOCATION, Received, location};
use mimic_core::gateway::table::{GatewayTable, TlsChoice};
use mimic_core::gateway::view::GatewayView;
use mimic_core::mesh::route::{Matches, RedirectView, RequestParts, split_target};
use mimic_core::mesh::view::etag;

const SEED: &str = include_str!("../seeds/gateway/view");

/// The probe of a lookup: a port, a host and a path, all taken from the input.
fn probe(data: &[u8]) -> (u16, String, String) {
    let [a, b, rest @ ..] = data else {
        return (0, String::new(), "/".into());
    };
    let (host, path) = match rest.iter().position(|&c| c == b'\n') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => rest.split_at(rest.len() / 2),
    };
    (
        u16::from_be_bytes([*a, *b]),
        String::from_utf8_lossy(host).into_owned(),
        String::from_utf8_lossy(path).into_owned(),
    )
}

/// The header fields of the input: its lines with a `:`, at most 64.
fn fields(text: &str) -> Vec<(&str, &[u8])> {
    text.split('\n')
        .take(64)
        .filter_map(|line| line.split_once(':'))
        .map(|(n, v)| (n, v.as_bytes()))
        .collect()
}

/// GW-62: a lookup returns a listener and an entry whose hostnames match the request host, or
/// none. The query and the header fields come from the input, for the request side of the
/// matches (#780).
fn check_lookup(view: &GatewayView, table: &GatewayTable, port: u16, host: &Host, target: &str) {
    let headers = fields(target);
    let (path, query) = split_target(target);
    let parts = RequestParts {
        method: "GET",
        path,
        query,
        headers: &headers,
    };
    // The fault matcher (`Matches::first`) over every match of the view, on the same request.
    let matches: Vec<_> = view
        .listeners
        .values()
        .flatten()
        .flat_map(|l| &l.routes)
        .flat_map(|r| &r.rules)
        .flat_map(|r| &r.matches)
        .collect();
    if let Some(i) = Matches::new(matches.iter().map(|m| Some(*m))).first(&parts) {
        assert!(i < matches.len(), "the first match is in the list");
    }
    let Some(choice) = table.select(port, host, &parts) else {
        return;
    };
    let listener = &view.listeners[&port][choice.listener];
    assert!(
        host::matches(&listener.hostname, host),
        "the listener matches the host"
    );
    if let Some(hit) = choice.hit {
        assert!(
            host::matches(hit.hostname, host),
            "the entry matches the host"
        );
        let route = &listener.routes[hit.route];
        assert!(
            route.hostnames.iter().any(|h| h == hit.hostname),
            "the route holds the hostname"
        );
        assert!(hit.rule < route.rules.len(), "the rule is in the route");
        let rule = &route.rules[hit.rule];
        if let Some(redirect) = rule.filters.as_ref().and_then(|f| f.redirect.as_ref()) {
            let received = Received {
                tls: listener.certificates.is_some(),
                port,
                host,
                target,
            };
            check_location(redirect, location(redirect, &rule.matches, received), host);
        }
    }
}

/// GW-141: a `Location` is short printable ASCII, on the host of the redirect or of the request.
fn check_location(redirect: &RedirectView, location: Option<String>, host: &Host) {
    let Some(location) = location else {
        return;
    };
    assert!(location.len() <= MAX_LOCATION, "a location is short");
    assert!(
        location.bytes().all(|b| b.is_ascii_graphic()),
        "a location is printable"
    );
    let rest = location.split_once("://").expect("a scheme").1;
    let authority = rest.split('/').next().unwrap_or_default();
    let expected = match (&redirect.hostname, host) {
        (Some(name), _) | (None, Host::Name(name)) => name.clone(),
        (None, Host::Ip(IpAddr::V4(ip))) => ip.to_string(),
        (None, Host::Ip(IpAddr::V6(ip))) => format!("[{ip}]"),
    };
    let port = authority.strip_prefix(expected.as_str());
    assert!(
        port.is_some_and(|p| {
            p.is_empty()
                || p.strip_prefix(':')
                    .is_some_and(|p| p.parse::<u16>().is_ok())
        }),
        "a location keeps its host"
    );
}

/// GW-107: SNI and TLS route selection agree with view hostnames and fail closed on protocol
/// mismatch.
fn check_tls_lookup(
    view: &GatewayView,
    table: &GatewayTable,
    port: u16,
    raw_sni: Option<&str>,
    host: &Host,
    target: &str,
) {
    let Some(sni) = table.select_sni(port, raw_sni) else {
        return;
    };
    let sni_listener = &view.listeners[&port][sni.listener];
    assert!(
        sni_listener.certificates.is_some(),
        "an SNI listener must carry certificates"
    );
    assert_eq!(sni_listener.name, sni.name);
    let headers = fields(target);
    let (path, query) = split_target(target);
    let parts = RequestParts {
        method: "GET",
        path,
        query,
        headers: &headers,
    };
    if let TlsChoice::Matched(choice) = table.select_tls(port, sni.name, host, &parts) {
        assert_eq!(choice.listener, sni.listener);
        assert!(
            host::matches(&sni_listener.hostname, host),
            "the matched TLS listener matches the host"
        );
        if let Some(hit) = choice.hit {
            assert!(host::matches(hit.hostname, host));
            let route = &sni_listener.routes[hit.route];
            assert!(route.hostnames.iter().any(|h| h == hit.hostname));
            assert!(hit.rule < route.rules.len());
        }
    }
}

fn check_view(text: &str, data: &[u8]) {
    match GatewayView::from_json(text) {
        Err(e) => assert!(e.len() <= 200, "an error message is short"),
        Ok(view) => {
            let json = view.to_json();
            let back = GatewayView::from_json(&json).expect("a gateway view reads back");
            assert_eq!(back, view);
            assert_eq!(back.to_json(), json);
            assert_eq!(etag(&json), etag(&back.to_json()));

            let tls_ports: BTreeSet<u16> = view
                .listeners
                .iter()
                .filter(|(_, ls)| !ls.is_empty() && ls.iter().all(|l| l.certificates.is_some()))
                .map(|(p, _)| *p)
                .collect();
            let table = GatewayTable::new(&view);
            let tls_table = GatewayTable::with_https_ports(&view, &tls_ports);
            let (port, host, path) = probe(data);
            // The hosts that the view names (a wildcard as one name under it), then the input's.
            let mut hosts: Vec<Host> = view
                .listeners
                .values()
                .flatten()
                .flat_map(|l| {
                    std::iter::once(&l.hostname).chain(l.routes.iter().flat_map(|r| &r.hostnames))
                })
                .map(|h| Host::Name(h.replace('*', "a")))
                .collect();
            hosts.extend(request_host(&host));
            let ports: Vec<u16> = view.listeners.keys().copied().chain([port]).collect();
            for &port in &ports {
                for h in &hosts {
                    check_lookup(&view, &table, port, h, &path);
                    check_lookup(&view, &table, port, h, "/");
                    check_tls_lookup(&view, &tls_table, port, Some(&host), h, &path);
                    check_tls_lookup(&view, &tls_table, port, None, h, "/");
                }
            }
        }
    }
}

fn check_edge(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let _ = request_host(&text);
    let _ = strip_request(&text);
    let _ = strip_response(&text);

    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or("");
    let mut first_parts = first.splitn(3, ' ');
    let method = first_parts.next().unwrap_or("GET");
    let target = first_parts.next().unwrap_or("/");
    let ver = match data.first().copied().unwrap_or(0) % 3 {
        0 => Version::Http10,
        1 => Version::Http11,
        _ => Version::Http2,
    };
    let authority = (ver == Version::Http2).then_some(first_parts.next().unwrap_or("app.example"));
    let fields: Vec<(&str, &[u8])> = lines
        .take(32)
        .filter_map(|line| line.split_once(':'))
        .map(|(n, v)| (n.trim(), v.as_bytes()))
        .collect();
    let _ = split_target(target);
    let accepted = check(&EdgeRequest {
        version: ver,
        method,
        target,
        authority,
        fields: &fields,
        ended: data.len() % 2 == 0,
    });
    if accepted.is_ok() {
        // GW-47 and GW-78: `%2f` ends a segment, and a segment is cut at its first `;` or `%3b`.
        let (path, _) = split_target(target);
        let lower = path.to_ascii_lowercase();
        assert!(
            !lower.contains('\\') && !lower.contains('#') && !lower.contains("%5c"),
            "an accepted path has no backslash, fragment or encoded backslash"
        );
        for segment in lower.split('/').flat_map(|s| s.split("%2f")) {
            let cut = segment.split(';').next().unwrap_or_default();
            let plain = cut
                .split("%3b")
                .next()
                .unwrap_or_default()
                .replace("%2e", ".");
            assert!(
                plain != "." && plain != "..",
                "an accepted path has no dot segment"
            );
        }
    }
}

fuzz_target!(|data: &[u8]| {
    check_view(&String::from_utf8_lossy(data), data);

    let mut bytes = SEED.as_bytes().to_vec();
    for write in data.chunks_exact(3) {
        if let Some(at) = usize::from(write[0])
            .checked_mul(256)
            .and_then(|n| n.checked_add(usize::from(write[1])))
            .and_then(|n| n.checked_rem(bytes.len()))
        {
            bytes[at] = write[2];
        }
    }
    check_view(&String::from_utf8_lossy(&bytes), data);
    check_view(SEED, data);
    check_edge(data);
});
