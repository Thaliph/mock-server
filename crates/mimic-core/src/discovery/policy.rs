//! Time-bounded namespace discovery policy and header helpers (spec §7, §7.7, #985).
//!
//! Pure logic only: no I/O and no wall clock (`now_secs` is passed in by callers).

use crate::Mode;

/// Wildcard `spec.deployment` value that defines a namespace-wide discovery policy.
pub const NAMESPACE_WILDCARD: &str = "*";

/// Maximum entries accepted in `spec.discovery.excludeDeployments`.
pub const MAX_EXCLUDE_DEPLOYMENTS: usize = 256;

/// Maximum byte length accepted for a `Mimic-Discovery-Until` header or env value.
pub const MAX_DISCOVERY_UNTIL_BYTES: usize = 32;

/// A `MimicWorkload` with `spec.deployment: "*"`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NamespaceDiscoveryPolicy {
    pub mode: Mode,
    /// UTC deadline in Unix epoch seconds (`> 0`). Required when `mode == Mode::Discovery`.
    pub until: Option<u64>,
    /// DNS-1123 Deployment names excluded from the namespace default.
    pub exclude_deployments: Vec<String>,
}

/// Effective result of evaluating all namespace `"*"` policies for one Deployment at `now_secs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EffectiveDiscovery {
    pub discovery: bool,
    pub until: Option<u64>,
}

/// Evaluates all namespace `"*"` policies for `deployment` at UTC epoch second `now_secs`.
///
/// Rules (spec §7, #985):
/// - `Mode::Mock` on `"*"` is always forbidden and ignored.
/// - `Mode::Discovery` on `"*"` without `until` is ignored (time-bounded is required).
/// - If any `"*"` policy excludes `deployment` (via `exclude_deployments`), discovery is off.
/// - Among active non-expired discovery policies (`now_secs < until`), the earliest `until` wins.
pub fn evaluate_namespace_discovery(
    policies: &[&NamespaceDiscoveryPolicy],
    deployment: &str,
    now_secs: u64,
) -> EffectiveDiscovery {
    let mut earliest: Option<u64> = None;
    for policy in policies {
        if policy
            .exclude_deployments
            .iter()
            .any(|name| name == deployment)
        {
            return EffectiveDiscovery::default();
        }
        if policy.mode != Mode::Discovery {
            continue;
        }
        let Some(until) = policy.until else {
            continue;
        };
        if now_secs >= until {
            continue;
        }
        earliest = Some(earliest.map_or(until, |current| current.min(until)));
    }
    match earliest {
        Some(until) => EffectiveDiscovery {
            discovery: true,
            until: Some(until),
        },
        None => EffectiveDiscovery::default(),
    }
}

/// Formats `until` for the `Mimic-Discovery-Until` response header.
///
/// `Some(ts)` formats as decimal Unix epoch seconds; `None` formats as empty string.
pub fn format_discovery_until_header(until: Option<u64>) -> String {
    match until {
        Some(ts) => ts.to_string(),
        None => String::new(),
    }
}

/// Parses the `Mimic-Discovery-Until` header values.
///
/// - Returns `Some(None)` for a single empty value (unbounded or not in discovery).
/// - Returns `Some(Some(ts))` for a single decimal `u64 > 0`.
/// - Returns `None` if absent, duplicated, non-decimal, `0`, or oversized.
pub fn parse_discovery_until_header(values: &[&str]) -> Option<Option<u64>> {
    if values.len() != 1 {
        return None;
    }
    let raw = values[0];
    if raw.is_empty() {
        return Some(None);
    }
    parse_discovery_until_epoch(raw).map(Some)
}

/// Parses a decimal Unix epoch second timestamp (`u64 > 0`, ASCII digits only).
pub fn parse_discovery_until_epoch(raw: &str) -> Option<u64> {
    if raw.is_empty()
        || raw.len() > MAX_DISCOVERY_UNTIL_BYTES
        || !raw.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let ts = raw.parse::<u64>().ok()?;
    (ts > 0).then_some(ts)
}

/// Parses a strict UTC RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ`, optional fractional seconds
/// ignored) into Unix epoch seconds (`> 0`). Rejects non-UTC offsets, invalid calendar dates,
/// leap-year errors, and timestamps at or before the Unix epoch (`1970-01-01T00:00:00Z`).
pub fn parse_rfc3339_utc(input: &str) -> Option<u64> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 || bytes.last() != Some(&b'Z') {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    // Optional fractional seconds `.digits` right before `Z`.
    if bytes.len() > 20 {
        let frac = &bytes[19..bytes.len() - 1];
        if frac.len() < 2 || frac[0] != b'.' || !frac[1..].iter().all(u8::is_ascii_digit) {
            return None;
        }
    }
    let year = parse_digits(&bytes[0..4])? as i64;
    let month = parse_digits(&bytes[5..7])? as u32;
    let day = parse_digits(&bytes[8..10])? as u32;
    let hour = parse_digits(&bytes[11..13])?;
    let minute = parse_digits(&bytes[14..16])?;
    let second = parse_digits(&bytes[17..19])?;

    if year < 1970 || !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    (secs > 0).then_some(secs)
}

fn parse_digits(slice: &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for &b in slice {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(value)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let m = i64::from(month);
    let d = i64::from(day);
    let y = if m <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
