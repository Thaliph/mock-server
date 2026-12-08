//! The match policy (spec §8 "Tiers", #607): `spec.mock.match`, and what the lookup does with an
//! answer that is not `exact`.

use std::fmt;
use std::str::FromStr;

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
