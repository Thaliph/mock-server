//! The match policy (spec §8 "Tiers", #607): `spec.mock.match`, and what the lookup does with an
//! answer that is not `exact`.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use crate::discovery::redact::Redactor;

/// Maximum number of opt-in allowlisted business headers for mock matching (#989).
pub const MAX_MATCH_HEADERS: usize = 16;
/// Maximum byte length of each allowlisted business header name (#989).
pub const MAX_MATCH_HEADER_BYTES: usize = 64;

/// `spec.mock.match` (spec §7). `traffic::MatchPolicy` is this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum MatchPolicy {
    /// Only an `exact` sample answers; any other request is a miss `no_match` (the default).
    #[default]
    Strict,
    /// The tiers `endpoint` and `fallback` answer too.
    Lenient,
}

impl MatchPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            MatchPolicy::Strict => "strict",
            MatchPolicy::Lenient => "lenient",
        }
    }
}

impl fmt::Display for MatchPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MatchPolicy {
    type Err = String;

    /// `strict` or `lenient`, in lower case.
    fn from_str(s: &str) -> Result<MatchPolicy, String> {
        match s {
            "strict" => Ok(MatchPolicy::Strict),
            "lenient" => Ok(MatchPolicy::Lenient),
            _ => Err(format!(
                "unknown match policy {s:?}, expected strict or lenient"
            )),
        }
    }
}

/// The `Mimic-Mock-Match` of an answer: exactly one value, `strict` or `lenient`.
pub fn parse_match_header(values: &[&str]) -> Option<MatchPolicy> {
    match values {
        [value] => value.parse().ok(),
        _ => None,
    }
}

/// True when `name` is a valid HTTP header name token for `spec.mock.matchHeaders` (1–64 ASCII
/// letters, digits or `-`).
pub fn is_valid_match_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_MATCH_HEADER_BYTES
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Lower-cases, validates, strips secret/custom-redacted names, sorts, deduplicates and caps
/// `names` to [`MAX_MATCH_HEADERS`].
pub fn sanitize_match_headers<'a>(
    names: impl IntoIterator<Item = &'a str>,
    redactor: &Redactor,
) -> Vec<String> {
    let outbound = redactor.outbound_request();
    let mut kept = BTreeSet::new();
    for raw in names {
        if !is_valid_match_header_name(raw) {
            continue;
        }
        let lower = raw.to_ascii_lowercase();
        if !outbound.name_matches(&lower) {
            kept.insert(lower);
        }
    }
    kept.into_iter().take(MAX_MATCH_HEADERS).collect()
}

/// Encodes a sanitized allowlist for `Mimic-Mock-Match-Headers`.
pub fn format_match_headers_header(headers: &[String]) -> String {
    headers.join(",")
}

/// Parses `Mimic-Mock-Match-Headers`: exactly one header line, either empty or a comma-separated
/// list of at most [`MAX_MATCH_HEADERS`] lower-case header names (`[a-z0-9-]`, 1–64 bytes).
pub fn parse_match_headers_header(values: &[&str]) -> Option<Vec<String>> {
    let [raw] = values else {
        return None;
    };
    if raw.is_empty() {
        return Some(Vec::new());
    }
    let mut parts = 0usize;
    let mut set = BTreeSet::new();
    for item in raw.split(',') {
        parts += 1;
        if parts > MAX_MATCH_HEADERS
            || item.is_empty()
            || item.len() > MAX_MATCH_HEADER_BYTES
            || !item
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return None;
        }
        set.insert(item.to_string());
    }
    if set.len() > MAX_MATCH_HEADERS {
        return None;
    }
    Some(set.into_iter().collect())
}
