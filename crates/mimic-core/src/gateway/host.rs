//! Hostnames of the Gateway API (spec §7.10 "Route attachment", "Listener selection"): the
//! valid forms, the wildcard match, the effective hostnames of a route on a listener, the
//! specificity order and the host of a request.

use std::cmp::Reverse;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::proxy::authority::{INVALID_AUTHORITY, normalise_authority};

/// The host of a request: a lower-case name without port and trailing dot, or an IP literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Host {
    Name(String),
    Ip(IpAddr),
}

/// The hostname of a listener without `hostname` and of a route without `hostnames`: any host.
pub const ANY: &str = "*";
/// Most `hostnames` of a route (the CRD's `maxItems`); a longer list matches no listener.
pub const MAX_ROUTE_HOSTNAMES: usize = 16;

/// Longest hostname, in bytes (a DNS name).
const MAX_HOSTNAME: usize = 253;
/// Longest DNS label, in bytes.
const MAX_LABEL: usize = 63;

/// The request host of a `Host` or `:authority` value (§7.10 "Listener selection"): the
/// normalised authority of §9 without its port; `None` when it is not a host name or an IP
/// literal.
pub fn request_host(authority: &str) -> Option<Host> {
    // Port 0 is the default: no real port is removed, every other one is cut below.
    let normal = normalise_authority(authority, 0);
    if normal == INVALID_AUTHORITY {
        return None;
    }
    if let Some(rest) = normal.strip_prefix('[') {
        let (addr, _) = rest.split_once(']')?;
        return addr
            .parse::<Ipv6Addr>()
            .ok()
            .map(|a| Host::Ip(IpAddr::V6(a)));
    }
    let host = normal.split_once(':').map_or(normal.as_str(), |(h, _)| h);
    Some(match host.parse::<Ipv4Addr>() {
        Ok(a) => Host::Ip(IpAddr::V4(a)),
        Err(_) => Host::Name(host.to_string()),
    })
}

/// A lower-case DNS name of at most 253 bytes and labels of at most 63, with an optional `*.`
/// prefix.
pub fn valid(hostname: &str) -> bool {
    let name = hostname.strip_prefix("*.").unwrap_or(hostname);
    hostname.len() <= MAX_HOSTNAME
        && !name.is_empty()
        && name.split('.').all(|label| {
            let b = label.as_bytes();
            !b.is_empty()
                && b.len() <= MAX_LABEL
                && b[0] != b'-'
                && b[b.len() - 1] != b'-'
                && b.iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        })
}

/// `hostname` (valid or `*`) matches `host`. An IP literal matches only `*`.
pub fn matches(hostname: &str, host: &Host) -> bool {
    match host {
        _ if hostname == ANY => true,
        Host::Ip(_) => false,
        Host::Name(name) => name_matches(hostname, name),
    }
}

/// `hostname` matches the name `name`: `*.<s>` a name that ends with `.<s>` and has at least
/// one more label, any other hostname the same name.
fn name_matches(hostname: &str, name: &str) -> bool {
    match hostname.strip_prefix("*.") {
        Some(suffix) => name
            .strip_suffix(suffix)
            .and_then(|head| head.strip_suffix('.'))
            .is_some_and(|head| !head.is_empty()),
        None => hostname == name,
    }
}

/// The effective hostnames of a route with `route` hostnames on a listener with `listener`
/// (§7.10 "Hostnames"), sorted and distinct; empty when they do not intersect. An invalid
/// hostname intersects nothing, and so does a route with more than 16.
pub fn effective(listener: Option<&str>, route: &[String]) -> Vec<String> {
    if route.len() > MAX_ROUTE_HOSTNAMES || listener.is_some_and(|l| !valid(l)) {
        return vec![];
    }
    let mut out: Vec<String> = match (listener, route.is_empty()) {
        (None, true) => vec![ANY.into()],
        (Some(l), true) => vec![l.into()],
        (listener, false) => route
            .iter()
            .filter(|h| valid(h))
            .filter_map(|h| match listener {
                None => Some(h.clone()),
                Some(l) if l == h || name_matches(l, h) => Some(h.clone()),
                Some(l) if name_matches(h, l) => Some(l.into()),
                Some(_) => None,
            })
            .collect(),
    };
    out.sort();
    out.dedup();
    out
}

/// The order key of a hostname: exact names first, then wildcards, then `*`; longest first.
pub fn specificity(hostname: &str) -> (u8, Reverse<usize>) {
    let class = if hostname == ANY {
        2
    } else if hostname.starts_with("*.") {
        1
    } else {
        0
    };
    (class, Reverse(hostname.len()))
}
