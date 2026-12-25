//! The `RequestRedirect` filter (spec §7.10 "Redirects"): its form in a gateway view, the values
//! it accepts and the `Location` of an answer. Pure.

use std::net::{IpAddr, Ipv4Addr};

use serde::{Deserialize, Serialize};

use super::{MatchView, PathView, RuleView};
use crate::gateway::host::{Host, valid};
use crate::mesh::input::Redirect;

const FULL_PATH: &str = "ReplaceFullPath";
const PREFIX: &str = "ReplacePrefixMatch";
/// Longest replacement path (the CRD's `maxLength`).
const MAX_PATH: usize = 1024;
const DEFAULT_STATUS: u16 = 302;

/// Field order is alphabetical: the JSON is canonical (sorted keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedirectView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    pub status: u16,
}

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

impl RedirectView {
    /// The filter as a view holds it. A value that does not fit its type becomes one that
    /// [`RedirectView::refused`] names.
    pub(super) fn new(r: &Redirect) -> RedirectView {
        let fit = |n: u32| u16::try_from(n).unwrap_or(0);
        RedirectView {
            hostname: r.hostname.clone(),
            path: r.path.as_ref().map(|p| PathView {
                kind: p.kind.clone(),
                // `?` is in no accepted path: a missing value is refused, not taken as empty.
                value: p.value.clone().unwrap_or_else(|| "?".into()),
            }),
            port: r.port.map(fit),
            scheme: r.scheme.clone(),
            status: r.status.map_or(DEFAULT_STATUS, fit),
        }
    }

    /// The first field, under `requestRedirect`, with a value that is not accepted.
    pub(super) fn refused(&self) -> Option<String> {
        if self
            .scheme
            .as_deref()
            .is_some_and(|s| !matches!(s, "http" | "https"))
        {
            return Some("scheme".into());
        }
        if self.hostname.as_deref().is_some_and(|h| !precise(h)) {
            return Some("hostname".into());
        }
        if let Some(p) = &self.path {
            let field = match p.kind.as_str() {
                FULL_PATH => "replaceFullPath",
                PREFIX => "replacePrefixMatch",
                other => return Some(format!("path.type: {other}")),
            };
            if !replacement(&p.value) {
                return Some(format!("path.{field}"));
            }
        }
        if self.port == Some(0) {
            return Some("port".into());
        }
        if !matches!(self.status, 301 | 302 | 303 | 307 | 308) {
            return Some("statusCode".into());
        }
        None
    }

    /// `matches` can have this redirect: a prefix is replaced only for one `PathPrefix` match.
    fn fits(&self, matches: &[MatchView]) -> bool {
        self.path.as_ref().is_none_or(|p| p.kind != PREFIX) || prefix(matches).is_some()
    }

    /// The `Location` of the answer to `req`, which matched a rule with `matches`: an absolute
    /// URL of printable ASCII.
    pub fn location(&self, matches: &[MatchView], req: Received) -> String {
        let scheme = match self.scheme.as_deref() {
            Some(s) => s,
            None if req.tls => "https",
            None => "http",
        };
        let known = if scheme == "https" { 443 } else { 80 };
        let port = match (self.port, &self.scheme) {
            (Some(port), _) => port,
            (None, Some(_)) => known,
            (None, None) => req.port,
        };
        let (path, query) = match req.target.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (req.target, None),
        };
        let path = if path.starts_with('/') { path } else { "/" };

        let mut out = format!("{scheme}://");
        match (&self.hostname, req.host) {
            (Some(name), _) | (None, Host::Name(name)) => out.push_str(name),
            (None, Host::Ip(IpAddr::V4(ip))) => out.push_str(&ip.to_string()),
            (None, Host::Ip(IpAddr::V6(ip))) => out.push_str(&format!("[{ip}]")),
        }
        if port != known {
            out.push_str(&format!(":{port}"));
        }
        match &self.path {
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
}

/// The checks of a rule with a redirect in a view (GW-143).
pub(crate) fn check(rule: &RuleView, redirect: &RedirectView) -> Result<(), String> {
    if let Some(field) = redirect.refused() {
        let field = field.split(':').next().unwrap_or_default();
        return Err(format!("a redirect {field} is not valid"));
    }
    if !redirect.fits(&rule.matches) {
        return Err("a redirect replaces the prefix of no single match".into());
    }
    let mirrors = rule.filters.as_ref().is_some_and(|f| !f.mirrors.is_empty());
    if !rule.backends.is_empty() || mirrors {
        return Err("a rule has a redirect and a backend".into());
    }
    Ok(())
}

/// The path of the first item of the rule at `at` that a redirect does not permit; `None` when
/// the rule has no redirect. `matches` are those of the view.
pub(super) fn unsupported(
    at: &str,
    rule: &crate::mesh::input::RouteRule,
    matches: &[MatchView],
) -> Option<String> {
    let mut found = None;
    for (j, f) in rule.filters.iter().enumerate() {
        if f.kind != "RequestRedirect" {
            continue;
        }
        let at = format!("{at}.filters[{j}]");
        if found.is_some() {
            return Some(format!("{at}.type: RequestRedirect"));
        }
        let Some(redirect) = f.request_redirect.as_ref().map(RedirectView::new) else {
            return Some(format!("{at}.requestRedirect"));
        };
        if let Some(field) = redirect.refused() {
            return Some(format!("{at}.requestRedirect.{field}"));
        }
        if !redirect.fits(matches) {
            return Some(format!("{at}.requestRedirect.path.type: {PREFIX}"));
        }
        found = Some(redirect);
    }
    found?;
    if let Some(j) = rule.filters.iter().position(|f| f.kind == "RequestMirror") {
        return Some(format!("{at}.filters[{j}].type: RequestMirror"));
    }
    (!rule.backend_refs.is_empty()).then(|| format!("{at}.backendRefs"))
}

/// The value of the only match, a `PathPrefix`, without its last `/`.
fn prefix(matches: &[MatchView]) -> Option<&str> {
    match matches {
        [MatchView { path: Some(p), .. }] if p.kind == "PathPrefix" => {
            Some(p.value.trim_end_matches('/'))
        }
        _ => None,
    }
}

/// A DNS name without a wildcard, not an IP address.
fn precise(name: &str) -> bool {
    valid(name) && !name.starts_with("*.") && name.parse::<Ipv4Addr>().is_err()
}

fn replacement(path: &str) -> bool {
    (path.is_empty() || path.starts_with('/'))
        && path.len() <= MAX_PATH
        && path
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'?' | b'#' | b'\\'))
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
