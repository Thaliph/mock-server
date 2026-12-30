//! The edge checks of the gateway (spec §7.10 "Edge checks", "Strip of request fields", #457):
//! a request that a backend could read in another way than the gateway (smuggling, an ambiguous
//! authority or path) is refused before any routing. Pure, one pass over the fields, no
//! allocation but the request host.

use super::host::{Host, request_host};
use crate::mesh::reason::Reason;
use crate::mesh::route::split_target;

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
    /// The request ends with its head: it has no body.
    pub ended: bool,
}

/// The field of a load test run that only the controller's load jobs send (§7.8).
pub const LOAD_RUN_FIELD: &str = "mimic-load-run";

/// The longest method. The gateway keeps copies of it in its memory budget (§7.10).
pub const MAX_METHOD: usize = 64;

/// The edge checks of §7.10, in their order: the length of the method, framing, then `Upgrade` and
/// `CONNECT`, then the authority, then the path. `Ok`: the request host. `Err`: `InvalidRequest`
/// (`400`) or `Unsupported` (`501`).
pub fn check(req: &EdgeRequest) -> Result<Host, Reason> {
    if req.method.len() > MAX_METHOD {
        return Err(Reason::InvalidRequest);
    }
    let mut cl_count = 0usize;
    let mut cl_valid = true;
    let mut cl_zero = true;
    let mut te_count = 0usize;
    let mut te_chunked = true;
    let mut has_upgrade = false;
    let mut host_count = 0usize;
    let mut host_value: Option<&[u8]> = None;

    for &(name, value) in req.fields {
        if name.eq_ignore_ascii_case("content-length") {
            cl_count += 1;
            if !is_valid_content_length(value) {
                cl_valid = false;
            }
            cl_zero &= trim_ows(value).iter().all(|&b| b == b'0');
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            te_count += 1;
            if !is_chunked(value) {
                te_chunked = false;
            }
        } else if name.eq_ignore_ascii_case("upgrade") {
            has_upgrade = true;
        } else if name.eq_ignore_ascii_case("host") {
            host_count += 1;
            host_value = Some(value);
        }
    }

    if (te_count > 0
        && (cl_count > 0 || req.version != Version::Http11 || te_count != 1 || !te_chunked))
        || cl_count > 1
        || (cl_count == 1 && !cl_valid)
        // END_STREAM with a length: an HTTP/1.1 backend would read the next request as the body.
        || (req.version == Version::Http2 && req.ended && !cl_zero)
    {
        return Err(Reason::InvalidRequest);
    }

    if req.method == "CONNECT" || has_upgrade {
        return Err(Reason::Unsupported);
    }

    if host_count > 1 || (req.version == Version::Http11 && host_count == 0) {
        return Err(Reason::InvalidRequest);
    }

    let header_host = match host_value {
        Some(v) => Some(
            std::str::from_utf8(v)
                .ok()
                .and_then(request_host)
                .ok_or(Reason::InvalidRequest)?,
        ),
        None => None,
    };

    let target_raw = match req.version {
        Version::Http10 | Version::Http11 => absolute_form_authority(req.target),
        Version::Http2 => req.authority,
    };
    let target_host = match target_raw {
        Some(raw) => Some(request_host(raw).ok_or(Reason::InvalidRequest)?),
        None => None,
    };

    let host = match (target_host, header_host) {
        (Some(t), Some(h)) if t != h => return Err(Reason::InvalidRequest),
        (Some(t), _) => t,
        (None, Some(h)) => h,
        (None, None) => return Err(Reason::InvalidRequest),
    };

    if req.version == Version::Http2
        && !(req.target.starts_with('/') || (req.method == "OPTIONS" && req.target == "*"))
    {
        return Err(Reason::InvalidRequest);
    }
    let pre_query = req.target.split_once('?').map_or(req.target, |(h, _)| h);
    if pre_query.contains('#') {
        return Err(Reason::InvalidRequest);
    }
    let (path, _) = split_target(req.target);
    if has_ambiguous_path(path) {
        return Err(Reason::InvalidRequest);
    }

    Ok(host)
}

fn trim_ows(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|&b| b != b' ' && b != b'\t')
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|&b| b != b' ' && b != b'\t')
        .map_or(start, |i| i + 1);
    &value[start..end]
}

fn is_valid_content_length(value: &[u8]) -> bool {
    let trimmed = trim_ows(value);
    !trimmed.is_empty()
        && trimmed.iter().all(|b| b.is_ascii_digit())
        && std::str::from_utf8(trimmed)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .is_some()
}

fn is_chunked(value: &[u8]) -> bool {
    trim_ows(value).eq_ignore_ascii_case(b"chunked")
}

fn absolute_form_authority(target: &str) -> Option<&str> {
    let i = target.find("://")?;
    let scheme = &target[..i];
    if scheme.is_empty() || scheme.bytes().any(|b| matches!(b, b'/' | b'?' | b'#')) {
        return None;
    }
    let rest = &target[i + 3..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    Some(&rest[..end])
}

fn has_ambiguous_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.iter().any(|&b| b == b'\\' || b == b'#')
        || bytes.windows(3).any(|w| w.eq_ignore_ascii_case(b"%5c"))
    {
        return true;
    }
    bytes.split(|&b| b == b'/').any(|seg| {
        // A backend that decodes first reads `%2f` as `/`: it ends a segment for the dot test.
        let mut rest = seg;
        while let Some(i) = rest.windows(3).position(|w| w.eq_ignore_ascii_case(b"%2f")) {
            if is_dot_segment(&rest[..i]) {
                return true;
            }
            rest = &rest[i + 3..];
        }
        is_dot_segment(rest)
    })
}

fn is_dot_segment(seg: &[u8]) -> bool {
    // A backend that removes path parameters (`;…`, or `%3b…` once decoded) reads `..;x` as `..`.
    let end = (0..seg.len())
        .find(|&i| {
            seg[i] == b';'
                || seg[i..]
                    .get(..3)
                    .is_some_and(|w| w.eq_ignore_ascii_case(b"%3b"))
        })
        .unwrap_or(seg.len());
    let seg = &seg[..end];
    let mut i = 0;
    let mut dots = 0u8;
    while i < seg.len() {
        if seg[i] == b'.' {
            i += 1;
        } else if seg
            .get(i..i + 3)
            .is_some_and(|w| w.eq_ignore_ascii_case(b"%2e"))
        {
            i += 3;
        } else {
            return false;
        }
        dots += 1;
        if dots > 2 {
            return false;
        }
    }
    dots == 1 || dots == 2
}

/// A request field the gateway removes before the route match: an `x-mimic-*` signal or the
/// load run field, in any case.
pub fn strip_request(name: &str) -> bool {
    strip_response(name) || name.eq_ignore_ascii_case(LOAD_RUN_FIELD)
}

/// A response field of a backend the gateway removes: an `x-mimic-*` signal, in any case.
pub fn strip_response(name: &str) -> bool {
    name.as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"x-mimic-"))
}
