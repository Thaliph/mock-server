//! The `RequestRedirect` filter (spec §7.10 "Redirects"): its form in a gateway view, the values
//! it accepts. `gateway::redirect` answers with it. Pure.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

use super::table::match_prefix;
use super::{MatchView, PathView, RuleView};
use crate::gateway::host::valid;
use crate::mesh::input::Redirect;
use crate::mesh::view::MAX_PATH_BYTES;

const FULL_PATH: &str = "ReplaceFullPath";
pub(crate) const PREFIX: &str = "ReplacePrefixMatch";
const TYPE: &str = "path.type";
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
    pub(super) fn refused(&self) -> Option<&'static str> {
        if self
            .scheme
            .as_deref()
            .is_some_and(|s| !matches!(s, "http" | "https"))
        {
            return Some("scheme");
        }
        if self.hostname.as_deref().is_some_and(|h| !precise(h)) {
            return Some("hostname");
        }
        if let Some(p) = &self.path {
            let field = match p.kind.as_str() {
                FULL_PATH => "path.replaceFullPath",
                PREFIX => "path.replacePrefixMatch",
                _ => return Some(TYPE),
            };
            if !replacement(&p.value) {
                return Some(field);
            }
        }
        if self.port == Some(0) {
            return Some("port");
        }
        if !matches!(self.status, 301 | 302 | 303 | 307 | 308) {
            return Some("statusCode");
        }
        None
    }

    /// `matches` can have this redirect: a prefix is replaced only for one `PathPrefix` match.
    fn fits(&self, matches: &[MatchView]) -> bool {
        self.path.as_ref().is_none_or(|p| p.kind != PREFIX) || prefix(matches).is_some()
    }
}

/// The checks of a rule with a redirect in a view (GW-143).
pub(crate) fn check(rule: &RuleView, redirect: &RedirectView) -> Result<(), String> {
    if let Some(field) = redirect.refused() {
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
            let at = format!("{at}.requestRedirect.{field}");
            // As for the other types that are not supported, the message has the value.
            return Some(match &redirect.path {
                Some(p) if field == TYPE => format!("{at}: {}", p.kind),
                _ => at,
            });
        }
        if !redirect.fits(matches) {
            return Some(format!("{at}.requestRedirect.{TYPE}: {PREFIX}"));
        }
        found = Some(redirect);
    }
    found?;
    if let Some(j) = rule.filters.iter().position(|f| f.kind == "RequestMirror") {
        return Some(format!("{at}.filters[{j}].type: RequestMirror"));
    }
    (!rule.backend_refs.is_empty()).then(|| format!("{at}.backendRefs"))
}

/// The prefix that the only match removes, a `PathPrefix`.
pub(crate) fn prefix(matches: &[MatchView]) -> Option<&str> {
    match matches {
        [MatchView { path: Some(p), .. }] if p.kind == "PathPrefix" => Some(match_prefix(&p.value)),
        _ => None,
    }
}

/// A DNS name without a wildcard, not an IP address.
fn precise(name: &str) -> bool {
    valid(name) && !name.starts_with("*.") && name.parse::<Ipv4Addr>().is_err()
}

fn replacement(path: &str) -> bool {
    (path.is_empty() || path.starts_with('/'))
        && path.len() <= MAX_PATH_BYTES
        && path
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'?' | b'#' | b'\\'))
}
