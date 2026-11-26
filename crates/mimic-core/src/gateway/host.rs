//! Hostnames of the Gateway API (spec §7.10 "Route attachment", "Listener selection"): the
//! valid forms, the wildcard match, the effective hostnames of a route on a listener, the
//! specificity order and the host of a request.

use std::cmp::Reverse;
use std::net::IpAddr;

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

/// The request host of a `Host` or `:authority` value; `None` when it is not a host name or an
/// IP literal.
pub fn request_host(_authority: &str) -> Option<Host> {
    None
}

/// A lower-case DNS name of at most 253 bytes and labels of at most 63, with an optional `*.`
/// prefix.
pub fn valid(_hostname: &str) -> bool {
    false
}

/// `hostname` (valid or `*`) matches `host`.
pub fn matches(_hostname: &str, _host: &Host) -> bool {
    false
}

/// The effective hostnames of a route with `route` hostnames on a listener with `listener`,
/// sorted and distinct; empty when they do not intersect.
pub fn effective(_listener: Option<&str>, _route: &[String]) -> Vec<String> {
    vec![]
}

/// The order key of a hostname: exact names first, then wildcards, then `*`; longest first.
pub fn specificity(_hostname: &str) -> (u8, Reverse<usize>) {
    (0, Reverse(0))
}
