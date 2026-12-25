//! The `Location` of a redirect that the gateway answers (spec §7.10 "Redirects"). Pure.

use std::net::IpAddr;

use super::host::Host;
use crate::mesh::route::{
    MatchView, PREFIX, RedirectView, redirect_prefix as prefix, split_target,
};

/// What the `Location` takes from the request and its listener.
#[derive(Debug, Clone, Copy)]
pub struct Received<'a> {
    /// The listener is an `HTTPS` listener.
    pub tls: bool,
    /// The port of the listener.
    pub port: u16,
    /// The request host (§7.10 "Listener selection").
    pub host: &'a Host,
    /// The path and the query of the target, as received.
    pub target: &'a str,
}

/// The `Location` of the answer to `req`, which matched a rule with `matches`: an absolute
/// URL of printable ASCII.
pub fn location(redirect: &RedirectView, matches: &[MatchView], req: Received) -> String {
    let scheme = match redirect.scheme.as_deref() {
        Some(s) => s,
        None if req.tls => "https",
        None => "http",
    };
    let known = if scheme == "https" { 443 } else { 80 };
    let port = match (redirect.port, &redirect.scheme) {
        (Some(port), _) => port,
        (None, Some(_)) => known,
        (None, None) => req.port,
    };
    let (path, query) = split_target(req.target);
    let path = if path.starts_with('/') { path } else { "/" };

    let mut out = format!("{scheme}://");
    match (&redirect.hostname, req.host) {
        (Some(name), _) | (None, Host::Name(name)) => out.push_str(name),
        (None, Host::Ip(IpAddr::V4(ip))) => out.push_str(&ip.to_string()),
        (None, Host::Ip(IpAddr::V6(ip))) => out.push_str(&format!("[{ip}]")),
    }
    if port != known {
        out.push_str(&format!(":{port}"));
    }
    match &redirect.path {
        None => push(&mut out, path),
        Some(p) if p.kind == PREFIX => {
            let kept = prefix(matches)
                .and_then(|m| path.strip_prefix(m))
                .unwrap_or(path);
            if kept.is_empty() {
                push(&mut out, or_root(&p.value));
            } else {
                push(&mut out, p.value.trim_end_matches('/'));
                push(&mut out, kept);
            }
        }
        Some(p) => push(&mut out, or_root(&p.value)),
    }
    if let Some(query) = query {
        out.push('?');
        push(&mut out, query);
    }
    out
}

fn or_root(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

/// Adds `text`; a byte that is not printable ASCII is percent-encoded.
fn push(out: &mut String, text: &str) {
    for b in text.bytes() {
        if b.is_ascii_graphic() {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
}
