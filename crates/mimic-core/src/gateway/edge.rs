//! The edge checks of the gateway (spec §7.10 "Edge checks", "Strip of request fields", #457):
//! a request that a backend could read in another way than the gateway (smuggling, an ambiguous
//! authority or path) is refused before any routing. Pure, one pass over the fields, no
//! allocation but the request host.

use super::host::Host;
use crate::mesh::reason::Reason;

/// The protocol of a request as the client spoke it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    Http10,
    Http11,
    Http2,
}

/// A request head as the gateway received it.
#[derive(Debug, Clone, Copy)]
pub struct EdgeRequest<'a> {
    pub version: Version,
    pub method: &'a str,
    /// HTTP/1: the request-target as received. HTTP/2: `:path`.
    pub target: &'a str,
    /// HTTP/2: `:authority`. HTTP/1: `None` (read from the target).
    pub authority: Option<&'a str>,
    /// Field lines in the order received, names in any case (as `RequestParts::headers`).
    pub fields: &'a [(&'a str, &'a [u8])],
}

/// The field of a load test run that only the controller's load jobs send (§7.8).
pub const LOAD_RUN_FIELD: &str = "mimic-load-run";

/// The edge checks of §7.10, in their order: framing, then `Upgrade` and `CONNECT`, then the
/// authority, then the path. `Ok`: the request host. `Err`: `InvalidRequest` (`400`) or
/// `Unsupported` (`501`).
pub fn check(_req: &EdgeRequest) -> Result<Host, Reason> {
    Err(Reason::NoRoute)
}

/// A request field the gateway removes before the route match: an `x-mimic-*` signal or the
/// load run field, in any case.
pub fn strip_request(_name: &str) -> bool {
    false
}

/// A response field of a backend the gateway removes: an `x-mimic-*` signal, in any case.
pub fn strip_response(_name: &str) -> bool {
    false
}
