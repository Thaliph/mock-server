//! The asset file (spec §7.5, #709): a pinned mock asset as one file that an SRE moves from one
//! environment to another. Pure: no I/O, no clock.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::discovery::egress::{self, EgressSet};
use crate::mock::valid_asset_digest;

#[cfg(test)]
mod tests;

/// The `format` of an asset file.
pub const FORMAT: &str = "mimic-asset/1";

/// Why an asset file is refused. `reason` is the fixed string of the answer and the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    TooLarge,
    Invalid,
    Digest,
}

impl Refusal {
    pub fn reason(self) -> &'static str {
        match self {
            Self::TooLarge => "too_large",
            Self::Invalid => "invalid",
            Self::Digest => "digest",
        }
    }
}

/// Where an asset comes from: a claim of the exporting controller, never verified (spec §11.1).
/// Fields in byte order of their names: the JSON is canonical.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub deployment: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub environment: Option<String>,
    pub namespace: String,
    pub pinned_at: String,
}

/// A field that may be absent but is never `null`.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// An asset file that passed every check of spec §7.5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetFile {
    /// The hex SHA-256 of `bytes`.
    pub asset: String,
    /// The canonical bytes of `set` (`EgressSet::to_json`).
    pub bytes: String,
    pub set: EgressSet,
    /// With `pinned_at` in UTC, to the millisecond.
    pub source: Source,
}

impl AssetFile {
    /// Reads an asset file of at most `max` bytes (spec §7.5). Never panics, whatever the input.
    pub fn from_json(text: &str, max: usize) -> Result<AssetFile, Refusal> {
        if text.len() > max {
            return Err(Refusal::TooLarge);
        }
        let file: File = serde_json::from_str(text).map_err(|_| Refusal::Invalid)?;
        let mut source = file.source;
        let valid = file.format == FORMAT
            && valid_asset_digest(&file.asset)
            && label(&source.namespace)
            && subdomain(&source.deployment)
            && source.environment.as_deref().is_none_or(label);
        if !valid {
            return Err(Refusal::Invalid);
        }
        source.pinned_at = utc_millis(&source.pinned_at).ok_or(Refusal::Invalid)?;
        let set = EgressSet::from_json(file.set.get()).map_err(|_| Refusal::Invalid)?;
        if set.format != egress::FORMAT {
            return Err(Refusal::Invalid);
        }
        let bytes = set.to_json().map_err(|_| Refusal::Invalid)?;
        let asset = sha256_hex(bytes.as_bytes());
        if asset != file.asset {
            return Err(Refusal::Digest);
        }
        Ok(AssetFile {
            asset,
            bytes,
            set,
            source,
        })
    }

    /// The asset file of `set_bytes`, put in as they are, with sorted keys (spec §7.5).
    pub fn to_json(set_bytes: &[u8], source: &Source) -> Vec<u8> {
        // Plain data: serialisation cannot fail.
        let source = serde_json::to_vec(source).unwrap_or_default();
        let mut out = Vec::with_capacity(set_bytes.len() + source.len() + 128);
        out.extend_from_slice(b"{\"asset\":\"");
        out.extend_from_slice(sha256_hex(set_bytes).as_bytes());
        out.extend_from_slice(b"\",\"format\":\"");
        out.extend_from_slice(FORMAT.as_bytes());
        out.extend_from_slice(b"\",\"set\":");
        out.extend_from_slice(set_bytes);
        out.extend_from_slice(b",\"source\":");
        out.extend_from_slice(&source);
        out.push(b'}');
        out
    }
}

/// The file as read: `set` is kept as text for the check of `EgressSet::from_json`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    asset: String,
    format: String,
    set: Box<RawValue>,
    source: Source,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A DNS-1123 label: 1 to 63 lower-case letters, digits or `-`, a letter or digit at each end.
pub(crate) fn label(name: &str) -> bool {
    name.len() <= 63 && label_chars(name)
}

/// A DNS-1123 subdomain: at most 253 bytes of labels joined by `.`.
pub(crate) fn subdomain(name: &str) -> bool {
    name.len() <= 253 && name.split('.').all(label_chars)
}

fn label_chars(name: &str) -> bool {
    let edge = |b: Option<&u8>| b.is_some_and(u8::is_ascii_alphanumeric);
    let bytes = name.as_bytes();
    edge(bytes.first())
        && edge(bytes.last())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// An RFC 3339 date-time written again in UTC, to the millisecond (`YYYY-MM-DDTHH:MM:SS.sssZ`,
/// a longer fraction is cut); `None` when it is not RFC 3339, or not in the years 0000 to 9999
/// once in UTC.
fn utc_millis(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let num = |at: usize| -> Option<i64> {
        let d = b.get(at..at + 2)?;
        d.iter()
            .all(u8::is_ascii_digit)
            .then(|| i64::from(d[0] - b'0') * 10 + i64::from(d[1] - b'0'))
    };
    let is = |at: usize, any: &[u8]| b.get(at).is_some_and(|c| any.contains(c));
    if !(is(4, b"-") && is(7, b"-") && is(10, b"Tt") && is(13, b":") && is(16, b":")) {
        return None;
    }
    let year = num(0)? * 100 + num(2)?;
    let (month, day) = (num(5)?, num(8)?);
    let (hour, minute, second) = (num(11)?, num(14)?, num(17)?);
    let mut at = 19;
    let mut millis = 0;
    if is(at, b".") {
        let digits = b[at + 1..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        // Three digits, padded with zeros: the rest of the fraction is cut.
        millis = b[at + 1..at + 1 + digits]
            .iter()
            .chain(b"000")
            .take(3)
            .fold(0, |n, c| n * 10 + i64::from(c - b'0'));
        at += 1 + digits;
    }
    let offset = match b.get(at..)? {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (h, m) = (num(at + 1)?, num(at + 4)?);
            if h > 23 || m > 59 {
                return None;
            }
            if *sign == b'-' {
                -(h * 60 + m)
            } else {
                h * 60 + m
            }
        }
        _ => return None,
    };
    // A day that does not exist (30 February) does not come back from the conversion.
    let days = days_from_civil(year, month, day);
    if !(1..=12).contains(&month)
        || civil(days) != (year, month, day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset * 60;
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let (year, month, day) = civil(days);
    if !(0..=9999).contains(&year) {
        return None;
    }
    let (hour, minute, second) = (rest / 3_600, rest / 60 % 60, rest % 60);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
    ))
}

/// Days since 1970-01-01 of a date of the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a number of days since 1970-01-01.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}
