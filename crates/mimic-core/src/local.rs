//! Local mode (spec §7.12, #585): the workloads file that replaces the `MimicWorkload` objects of
//! a cluster. Pure: no I/O, no clock.

use serde_json::{Map, Value};

use crate::Mode;
use crate::asset::subdomain;
use crate::discovery::paths::{MAX_PATHS, Paths};
use crate::discovery::policy::{MAX_EXCLUDE_DEPLOYMENTS, NAMESPACE_WILDCARD, parse_rfc3339_utc};
use crate::mock::{
    MAX_MATCH_HEADERS, MatchPolicy, TcpPolicy, is_valid_match_header_name, valid_asset_digest,
};
use crate::proxy::tls::{MAX_EXCLUDES, valid_host};

#[cfg(test)]
mod tests;

/// Most items of a workloads file.
pub const MAX_ITEMS: usize = 256;
/// Most characters of the path of a key in an error.
const MAX_FIELD: usize = 128;
/// Most entries of `spec.discovery.redact`, and most characters of one.
const MAX_REDACT: usize = 64;

/// The keys of an item. Another one is an error: a `mode` beside `spec` would have no effect.
const ITEM_KEYS: [&str; 5] = ["apiVersion", "kind", "metadata", "spec", "status"];

/// Why a workloads file is refused (spec §7.12 "Errors of the file"). It holds no value of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    TooLarge,
    Invalid {
        /// The index in `items` of the first item that is not valid.
        item: Option<usize>,
        /// The path of the key in the item, escaped, at most 128 characters.
        field: Option<String>,
    },
}

impl Refusal {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::TooLarge => "too_large",
            Self::Invalid { .. } => "invalid",
        }
    }
}

/// One `MimicWorkload` of the file, checked against the schema of the CRD.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// `metadata.name`, unique in the file.
    pub name: String,
    /// `spec` as written: the readers of a cluster object read it.
    pub spec: Value,
}

/// A workloads file that passed every check of spec §7.12, in the order of the file.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkloadsFile {
    pub items: Vec<Item>,
}

/// A key of `spec`: the path of its parent, its name and the check of its value.
type Key = (&'static str, &'static str, fn(&Value) -> bool);

/// The schema of `spec` in the `MimicWorkload` CRD (`deploy/helm/mimic/templates/crd.yaml`), without
/// `vm`. `local/spec_keys.txt` lists the same paths, and `scripts/check-chart.sh` compares it with
/// the CRD. `Paths::valid` also refuses a path that a redaction detector catches, which a pattern of
/// the CRD cannot do. A change of a pattern, a range or an enumeration of the CRD must also change this table.
const KEYS: [Key; 17] = [
    ("spec", "deployment", |v| {
        text(v, |s| s == NAMESPACE_WILDCARD || subdomain(s))
    }),
    ("spec", "discovery", Value::is_object),
    ("spec.discovery", "excludeDeployments", |v| {
        list(v, MAX_EXCLUDE_DEPLOYMENTS, subdomain)
    }),
    ("spec.discovery", "paths", |v| {
        list(v, MAX_PATHS, Paths::valid)
    }),
    ("spec.discovery", "redact", |v| {
        list(v, MAX_REDACT, redact_name)
    }),
    ("spec.discovery", "until", |v| {
        text(v, |s| s.len() <= 40 && parse_rfc3339_utc(s).is_some())
    }),
    ("spec", "mock", Value::is_object),
    ("spec.mock", "asset", |v| text(v, valid_asset_digest)),
    ("spec.mock", "assetImport", Value::is_boolean),
    ("spec.mock", "latencyFactor", |v| {
        v.as_f64().is_some_and(|f| (0.0..=100.0).contains(&f))
    }),
    ("spec.mock", "match", |v| {
        text(v, |s| s.parse::<MatchPolicy>().is_ok())
    }),
    ("spec.mock", "matchHeaders", |v| {
        list(v, MAX_MATCH_HEADERS, is_valid_match_header_name)
    }),
    ("spec.mock", "passthrough", |v| list(v, MAX_EXCLUDES, host)),
    ("spec.mock", "tcp", |v| {
        text(v, |s| s.parse::<TcpPolicy>().is_ok())
    }),
    ("spec", "mode", |v| text(v, |s| s.parse::<Mode>().is_ok())),
    ("spec", "tls", Value::is_object),
    ("spec.tls", "exclude", |v| list(v, MAX_EXCLUDES, host)),
];

impl WorkloadsFile {
    /// Reads a workloads file of at most `max` bytes (spec §7.12). Never panics, whatever the input.
    pub fn from_json(text: &str, max: usize) -> Result<WorkloadsFile, Refusal> {
        if text.len() > max {
            return Err(Refusal::TooLarge);
        }
        // The text of a `serde_json` error can hold a value of the file: it is dropped.
        let file: Map<String, Value> =
            serde_json::from_str(text).map_err(|_| invalid(None, None))?;
        let list = file
            .get("items")
            .and_then(Value::as_array)
            .filter(|list| list.len() <= MAX_ITEMS)
            .ok_or_else(|| invalid(None, Some("items")))?;
        let mut items: Vec<Item> = Vec::with_capacity(list.len());
        for (index, value) in list.iter().enumerate() {
            let object = value
                .as_object()
                .ok_or_else(|| invalid(Some(index), None))?;
            let item = item(object).map_err(|field| invalid(Some(index), Some(&field)))?;
            if items.iter().any(|other| other.name == item.name) {
                return Err(invalid(Some(index), Some("metadata.name")));
            }
            items.push(item);
        }
        Ok(WorkloadsFile { items })
    }
}

fn invalid(item: Option<usize>, field: Option<&str>) -> Refusal {
    Refusal::Invalid {
        item,
        // A key comes from the file: no control or bidirectional character reaches a terminal.
        field: field.map(|path| {
            path.chars()
                .flat_map(char::escape_debug)
                .take(MAX_FIELD)
                .collect()
        }),
    }
}

/// One item of the file, or the path of its first key that is not valid.
fn item(object: &Map<String, Value>) -> Result<Item, String> {
    for (key, want) in [
        ("apiVersion", "mimic.platform.io/v1alpha1"),
        ("kind", "MimicWorkload"),
    ] {
        if object.get(key).and_then(Value::as_str) != Some(want) {
            return Err(key.to_string());
        }
    }
    if let Some(key) = object.keys().find(|key| !ITEM_KEYS.contains(&key.as_str())) {
        return Err(key.clone());
    }
    let name = object
        .get("metadata")
        .and_then(|metadata| metadata.get("name"))
        .and_then(Value::as_str)
        .filter(|name| subdomain(name))
        .ok_or("metadata.name")?;
    let spec = object.get("spec").ok_or("spec")?;
    check_keys(spec.as_object().ok_or("spec")?, "spec")?;
    if spec.get("deployment").is_none() {
        return Err("spec.deployment".to_string());
    }
    if spec.get("deployment").and_then(Value::as_str) == Some(NAMESPACE_WILDCARD) {
        let mode = spec.get("mode").and_then(Value::as_str);
        if mode == Some("mock") {
            return Err("spec.mode".to_string());
        }
        if mode == Some("discovery") && spec.get("discovery").and_then(|d| d.get("until")).is_none()
        {
            return Err("spec.discovery.until".to_string());
        }
    }
    Ok(Item {
        name: name.to_string(),
        spec: spec.clone(),
    })
}

/// Checks each key of `object`, whose path is `parent`, against [`KEYS`].
fn check_keys(object: &Map<String, Value>, parent: &str) -> Result<(), String> {
    for (key, value) in object {
        let path = format!("{parent}.{key}");
        let known = KEYS.iter().find(|(p, k, _)| *p == parent && k == key);
        if !known.is_some_and(|(_, _, valid)| valid(value)) {
            return Err(path);
        }
        if let Some(object) = value.as_object() {
            check_keys(object, &path)?;
        }
    }
    Ok(())
}

fn text(value: &Value, valid: fn(&str) -> bool) -> bool {
    value.as_str().is_some_and(valid)
}

fn list(value: &Value, max: usize, valid: fn(&str) -> bool) -> bool {
    value
        .as_array()
        .is_some_and(|list| list.len() <= max && list.iter().all(|entry| text(entry, valid)))
}

/// An entry of `spec.tls.exclude` and `spec.mock.passthrough`: a DNS name, `*.` and a DNS name, or
/// the characters of an IPv6 literal, at most 253 bytes.
fn host(entry: &str) -> bool {
    let ipv6 = |entry: &str| {
        entry
            .split_once(':')
            .is_some_and(|(_, rest)| !rest.is_empty())
            && entry
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'.' || b == b':')
    };
    entry.len() <= 253
        && (valid_host(entry.strip_prefix("*.").unwrap_or(entry)).is_some() || ipv6(entry))
}

/// An entry of `spec.discovery.redact`.
fn redact_name(name: &str) -> bool {
    (1..=MAX_REDACT).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
