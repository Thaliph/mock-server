//! The `Location` of a redirect that the gateway answers (spec §7.10 "Redirects"). Pure.

use std::net::IpAddr;

use super::host::Host;
use crate::mesh::route::{
    MatchView, PREFIX, RedirectView, redirect_prefix as prefix, split_target,
};

/// Longest `Location`: a client that does not read its answers makes the gateway hold them, up to
/// three times the bytes of the target (the memory budget, §7.10).
pub const MAX_LOCATION: usize = 16 * 1024;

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
/// URL of printable ASCII. `None`: it is longer than [`MAX_LOCATION`].
pub fn location(redirect: &RedirectView, matches: &[MatchView], req: Received) -> Option<String> {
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
    let (start, kept) = match &redirect.path {
        None => ("", path),
        Some(p) if p.kind == PREFIX => {
            let kept = prefix(matches)
                .and_then(|m| path.strip_prefix(m))
                .unwrap_or(path);
            if kept.is_empty() {
                (or_root(&p.value), "")
            } else {
                (p.value.trim_end_matches('/'), kept)
            }
        }
        Some(p) => (or_root(&p.value), ""),
    };
    let mark = if query.is_some() { "?" } else { "" };
    for text in [start, kept, mark, query.unwrap_or_default()] {
        push(&mut out, text)?;
    }
    Some(out)
}

fn or_root(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

/// Adds `text`, a byte that is not printable ASCII percent-encoded; `None` over [`MAX_LOCATION`].
fn push(out: &mut String, text: &str) -> Option<()> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for b in text.bytes() {
        if out.len() >= MAX_LOCATION {
            return None;
        }
        if b.is_ascii_graphic() {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0xf)]));
        }
    }
    (out.len() <= MAX_LOCATION).then_some(())
}
