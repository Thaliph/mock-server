//! The calls that the recording does not have (spec §8 "Missing calls", #1027): the bounded table
//! of a sidecar, the body that carries it to the controller, and the union of several pods.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};

use super::Miss;
use crate::discovery::redact::segment_rule;
use crate::discovery::scope::{self, ScopeKey};
use crate::discovery::template::{Seg, is_param, render, split_path};

/// The most calls of a table, of a body and of an answer of the read API.
pub const MAX_MISSING: usize = 64;
/// The largest body, in bytes.
pub const MAX_MISSING_BYTES: usize = 32 * 1024;
/// The longest template, in bytes. A longer one is cut after a segment and ends with [`CUT`].
pub const MAX_TEMPLATE_BYTES: usize = 512;
const CUT: &str = "/...";
/// The longest method that is kept as it is.
const MAX_METHOD_BYTES: usize = 32;
const OTHER_METHOD: &str = "OTHER";

/// One call with no recording. The fields are in alphabetical order: the JSON is canonical.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Missing {
    /// The scope key of §6.1.
    pub authority: String,
    pub count: u64,
    /// Unix time in seconds.
    pub last_seen: u64,
    pub method: String,
    pub reason: String,
    pub template: String,
}

/// The calls of one pod since its last entry into `mock`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MissingCalls {
    pub calls: Vec<Missing>,
    /// The pod had more calls than the list holds.
    pub truncated: bool,
}

/// A call of the read API: one key over all the pods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub call: Missing,
    /// The pods that made it.
    pub pods: usize,
}

/// True for a reason that a new recording can remove. The others say something of the sidecar.
fn recordable(reason: &str) -> bool {
    [
        Miss::Authority,
        Miss::Endpoint,
        Miss::NoMatch,
        Miss::Connect,
        Miss::Upgrade,
    ]
    .iter()
    .any(|known| known.as_str() == reason)
}

/// The template of a raw path (§6): no query, each id-like or secret segment a parameter. The path
/// of a gRPC call is a name, so only its secrets go, as in a recording.
fn template(path: &str, grpc: bool) -> String {
    let path = path.split(['?', '#']).next().unwrap_or_default();
    if path.is_empty() {
        return "/".to_string();
    }
    let segs: Vec<Seg> = split_path(path)
        .into_iter()
        .map(|s| {
            let hidden = private(s) || (!grpc && is_param(s));
            if hidden || s.chars().any(char::is_control) {
                Seg::Param
            } else {
                Seg::Literal(s.to_string())
            }
        })
        .collect();
    // As the controller does it: the name of a parameter can look like a secret.
    redact_template(&render(&segs))
}

/// True for a segment that a value detector catches, or that can be an e-mail address, also in
/// percent escapes.
fn private(segment: &str) -> bool {
    segment_rule(segment).is_some() || percent_decode_str(segment).any(|b| b == b'@')
}

/// The method of an entry: a caller can put a long text or a secret there.
fn method(received: &str) -> &str {
    if received.len() > MAX_METHOD_BYTES || private(received) {
        OTHER_METHOD
    } else {
        received
    }
}

fn cut(template: String) -> String {
    if template.len() <= MAX_TEMPLATE_BYTES {
        return template;
    }
    let mut room = MAX_TEMPLATE_BYTES - CUT.len();
    while !template.is_char_boundary(room) {
        room -= 1;
    }
    let end = template[..room].rfind('/').unwrap_or(0);
    format!("{}{CUT}", &template[..end])
}

/// A template of a body with the value detectors applied again. The name of a parameter comes from
/// the segment before it, so it is checked too. A long segment stays: it can be a gRPC service.
fn redact_template(template: &str) -> String {
    let mut out = String::with_capacity(template.len());
    for (i, segment) in split_path(template).into_iter().enumerate() {
        out.push('/');
        let name = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}'));
        let secret = match name {
            Some(name) if name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') => {
                segment_rule(name).is_some()
            }
            _ => private(segment),
        };
        if secret {
            out.push_str(&format!("{{param{}}}", i + 1));
        } else {
            out.push_str(segment);
        }
    }
    cut(out)
}

fn valid(call: &Missing) -> bool {
    matches!(
        ScopeKey::parse(&call.authority),
        Some(ScopeKey::Authority(_))
    ) && call.count > 0
        && recordable(&call.reason)
        && (1..=MAX_METHOD_BYTES).contains(&call.method.len())
        && call.method.bytes().all(|b| b.is_ascii_graphic())
        && call.template.starts_with('/')
        && call.template.len() <= MAX_TEMPLATE_BYTES
        && !call.template.contains(['?', '#'])
        && !call.template.chars().any(char::is_control)
}

impl MissingCalls {
    /// The body of a sidecar, checked, with the detectors applied again and no time after `now`.
    /// `None` when it breaks a rule of §7.2.
    pub fn parse(body: &[u8], now: u64) -> Option<MissingCalls> {
        if body.len() > MAX_MISSING_BYTES {
            return None;
        }
        let mut list: MissingCalls = serde_json::from_slice(body).ok()?;
        if list.calls.len() > MAX_MISSING || !list.calls.iter().all(valid) {
            return None;
        }
        for call in &mut list.calls {
            call.authority = scope::redact_authority(&call.authority);
            call.template = redact_template(&call.template);
            call.method = method(&call.method).to_string();
            call.last_seen = call.last_seen.min(now);
        }
        Some(list)
    }

    /// The JSON of the list, at most [`MAX_MISSING_BYTES`]: the oldest calls go first.
    pub fn to_json(&self) -> Vec<u8> {
        let mut list = self.clone();
        list.calls.sort_by_key(|call| Reverse(call.last_seen));
        loop {
            match serde_json::to_vec(&list) {
                Ok(json) if json.len() > MAX_MISSING_BYTES && !list.calls.is_empty() => {
                    list.calls.pop();
                    list.truncated = true;
                }
                Ok(json) => return json,
                // Strings and numbers always serialise.
                Err(_) => return Vec::new(),
            }
        }
    }
}

type Key = (String, String, String, String);

fn key(call: &Missing) -> Key {
    (
        call.authority.clone(),
        call.template.clone(),
        call.method.clone(),
        call.reason.clone(),
    )
}

/// The union of the lists of the pods: the latest call first, at most [`MAX_MISSING`]. The second
/// value is true when a list or the union was cut.
pub fn merge(lists: impl IntoIterator<Item = MissingCalls>) -> (Vec<Merged>, bool) {
    let mut truncated = false;
    let mut all: BTreeMap<Key, Merged> = BTreeMap::new();
    for list in lists {
        truncated |= list.truncated;
        // Two calls of one pod can have one key after the redaction: the pod counts once.
        let mut of_pod: BTreeMap<Key, Missing> = BTreeMap::new();
        for call in list.calls {
            of_pod
                .entry(key(&call))
                .and_modify(|held| add(held, &call))
                .or_insert(call);
        }
        for (key, call) in of_pod {
            all.entry(key)
                .and_modify(|held| {
                    add(&mut held.call, &call);
                    held.pods += 1;
                })
                .or_insert(Merged { call, pods: 1 });
        }
    }
    let mut out: Vec<Merged> = all.into_values().collect();
    // Stable: calls of the same second stay in key order.
    out.sort_by_key(|m| Reverse(m.call.last_seen));
    truncated |= out.len() > MAX_MISSING;
    out.truncate(MAX_MISSING);
    (out, truncated)
}

fn add(held: &mut Missing, call: &Missing) {
    held.count = held.count.saturating_add(call.count);
    held.last_seen = held.last_seen.max(call.last_seen);
}

/// A call as the table holds it, made before the table is locked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingCall(Key);

impl MissingCall {
    /// `authority` is a scope key of §6.1 and `path` the path of the request. `None` for a reason
    /// that no recording removes.
    pub fn new(
        reason: Miss,
        authority: String,
        method: &str,
        path: &str,
        grpc: bool,
    ) -> Option<MissingCall> {
        let reason = reason.as_str();
        if !recordable(reason) {
            return None;
        }
        Some(MissingCall((
            authority,
            template(path, grpc),
            self::method(method).to_string(),
            reason.to_string(),
        )))
    }
}

/// The table of a sidecar. It starts again at each entry into `mock`.
#[derive(Debug, Default)]
pub struct MissingTable {
    /// The mode period of the calls; `None` before the first one.
    period: Option<u64>,
    calls: BTreeMap<Key, (u64, u64)>,
    truncated: bool,
    /// Changes with each change of the table.
    revision: u64,
}

impl MissingTable {
    /// Notes that the sidecar is in `mock` in `period`: a new period empties the table.
    pub fn enter(&mut self, period: u64) {
        if self.period != Some(period) {
            *self = MissingTable {
                period: Some(period),
                revision: self.revision + 1,
                ..MissingTable::default()
            };
        }
    }

    /// One call with no recording. The call that is the oldest leaves a full table.
    pub fn record(&mut self, MissingCall(key): MissingCall, now: u64) {
        self.revision += 1;
        if let Some((count, last)) = self.calls.get_mut(&key) {
            *count = count.saturating_add(1);
            *last = now.max(*last);
            return;
        }
        if self.calls.len() >= MAX_MISSING {
            self.truncated = true;
            let oldest = self
                .calls
                .iter()
                .min_by_key(|(_, (_, last))| *last)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.calls.remove(&oldest);
            }
        }
        self.calls.insert(key, (1, now));
    }

    /// The table and its revision.
    pub fn snapshot(&self) -> (u64, MissingCalls) {
        let calls = self
            .calls
            .iter()
            .map(
                |((authority, template, method, reason), (count, last))| Missing {
                    authority: authority.clone(),
                    count: *count,
                    last_seen: *last,
                    method: method.clone(),
                    reason: reason.clone(),
                    template: template.clone(),
                },
            )
            .collect();
        let list = MissingCalls {
            calls,
            truncated: self.truncated,
        };
        (self.revision, list)
    }
}

/// Builds a redacted, bounded endpoint key `"{method} {authority}{template}"` for match tier
/// breakdown reporting (`MCK-27`, #988), reusing the same redaction and templating as missing
/// calls so no raw IDs or secrets enter breakdown keys.
pub fn breakdown_key(authority: &str, method_raw: &str, path: &str, grpc: bool) -> String {
    let m = method(method_raw);
    let t = template(path, grpc);
    let mut key = if authority.is_empty() {
        format!("{m} {t}")
    } else {
        format!("{m} {authority}{t}")
    };
    if key.chars().any(char::is_control) {
        key = key.chars().filter(|c| !c.is_control()).collect();
    }
    if key.len() > super::breakdown::MAX_BREAKDOWN_KEY_BYTES {
        let mut end = super::breakdown::MAX_BREAKDOWN_KEY_BYTES;
        while !key.is_char_boundary(end) {
            end -= 1;
        }
        key.truncate(end);
    }
    if key.is_empty() {
        super::breakdown::OTHER_ENDPOINT.to_string()
    } else {
        key
    }
}
