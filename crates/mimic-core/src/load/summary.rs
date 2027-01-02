//! Results of a run (spec §7.8 "Results"): per endpoint and in total.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::histogram::Histogram;
use super::plan::Plan;
use crate::mesh::reason::Reason;

/// Status class of a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Class {
    #[serde(rename = "2xx")]
    C2xx,
    #[serde(rename = "3xx")]
    C3xx,
    #[serde(rename = "4xx")]
    C4xx,
    #[serde(rename = "5xx")]
    C5xx,
}

impl Class {
    /// The value of the label `result`, as in the results.
    pub const fn as_str(self) -> &'static str {
        match self {
            Class::C2xx => "2xx",
            Class::C3xx => "3xx",
            Class::C4xx => "4xx",
            Class::C5xx => "5xx",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorKind {
    Timeout,
    Connect,
    Reset,
    Protocol,
    Refused,
    Unverified,
}

impl ErrorKind {
    /// The value of the label `result`, as in the results.
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorKind::Timeout => "timeout",
            ErrorKind::Connect => "connect",
            ErrorKind::Reset => "reset",
            ErrorKind::Protocol => "protocol",
            ErrorKind::Refused => "refused",
            ErrorKind::Unverified => "unverified",
        }
    }
}

/// A key of `mimicErrors`: one of [`Reason::trusted_inbound`], ordered and written as its
/// `x-mimic-error` value, so that a map reads `connect-failed`, `overloaded`, `queue-timeout`
/// (spec §7.8 "Results").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "&'static str")]
pub struct MimicError(Reason);

impl MimicError {
    /// The key of a trusted inbound refusal; none for any other reason.
    pub fn new(reason: Reason) -> Option<MimicError> {
        if Reason::trusted_inbound().contains(&reason) {
            Some(MimicError(reason))
        } else {
            None
        }
    }

    pub const fn reason(self) -> Reason {
        self.0
    }

    pub const fn as_str(self) -> &'static str {
        self.0.as_str()
    }
}

impl Ord for MimicError {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl PartialOrd for MimicError {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

// The error never quotes the value: it comes from a post.
impl TryFrom<String> for MimicError {
    type Error = &'static str;

    fn try_from(value: String) -> Result<MimicError, Self::Error> {
        Reason::parse(value.as_bytes())
            .and_then(MimicError::new)
            .ok_or("unknown mimicErrors key")
    }
}

impl From<MimicError> for &'static str {
    fn from(key: MimicError) -> &'static str {
        key.as_str()
    }
}

fn bump<K: Ord>(map: &mut BTreeMap<K, u64>, key: K, n: u64) {
    let c = map.entry(key).or_default();
    *c = c.saturating_add(n);
}

/// Cumulative counts of one endpoint, on one pod or merged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stats {
    pub requests: u64,
    pub missed: u64,
    pub statuses: BTreeMap<Class, u64>,
    pub errors: BTreeMap<ErrorKind, u64>,
    /// Trusted inbound refusals, by reason; left out when there is none (an F11 document).
    #[serde(
        rename = "mimicErrors",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub mimic_errors: BTreeMap<MimicError, u64>,
    pub latency: Histogram,
}

impl Stats {
    /// A response head arrived `micros` after the first byte was written.
    pub fn response(&mut self, status: u16, micros: u64) {
        let class = match status {
            200..=299 => Class::C2xx,
            300..=399 => Class::C3xx,
            400..=499 => Class::C4xx,
            500..=599 => Class::C5xx,
            // Not a final status of HTTP/1.1.
            _ => return self.error(ErrorKind::Protocol),
        };
        self.requests = self.requests.saturating_add(1);
        bump(&mut self.statuses, class, 1);
        self.latency.record(micros);
    }

    /// A request that got no usable response.
    pub fn error(&mut self, kind: ErrorKind) {
        self.requests = self.requests.saturating_add(1);
        bump(&mut self.errors, kind, 1);
    }

    /// A trusted refusal of the target's inbound admission: a request, counted under its
    /// reason only (no status, no latency).
    pub fn refusal(&mut self, error: MimicError) {
        self.requests = self.requests.saturating_add(1);
        bump(&mut self.mimic_errors, error, 1);
    }

    /// Sends that were due with the concurrency in flight (not requests).
    pub fn missed(&mut self, n: u64) {
        self.missed = self.missed.saturating_add(n);
    }

    pub fn merge(&mut self, other: &Stats) {
        self.requests = self.requests.saturating_add(other.requests);
        self.missed = self.missed.saturating_add(other.missed);
        for (class, n) in &other.statuses {
            bump(&mut self.statuses, *class, *n);
        }
        for (kind, n) in &other.errors {
            bump(&mut self.errors, *kind, *n);
        }
        for (error, n) in &other.mimic_errors {
            bump(&mut self.mimic_errors, *error, *n);
        }
        self.latency.merge(&other.latency);
    }
}

/// The cumulative results of one generator pod: one `Stats` per plan endpoint, in plan order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PodResults {
    pub endpoints: Vec<Stats>,
}

impl PodResults {
    pub fn merge(&mut self, other: &PodResults) {
        if self.endpoints.len() < other.endpoints.len() {
            self.endpoints
                .resize_with(other.endpoints.len(), Stats::default);
        }
        for (mine, theirs) in self.endpoints.iter_mut().zip(&other.endpoints) {
            mine.merge(theirs);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Latency {
    pub p50: u64,
    pub p90: u64,
    pub p99: u64,
    pub max: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub requests: u64,
    pub missed: u64,
    pub statuses: BTreeMap<Class, u64>,
    pub errors: BTreeMap<ErrorKind, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mimic_errors: BTreeMap<MimicError, u64>,
    pub rps: u64,
    pub latency_micros: Latency,
    /// Offered requests (`requests + missed`); omitted in legacy F11 summaries (#970).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offered: Option<u64>,
    /// Successful `2xx` responses only (#970).
    #[serde(rename = "useful2xx", default, skip_serializing_if = "Option::is_none")]
    pub useful_2xx: Option<u64>,
    /// `useful2xx * 1000 / elapsed_ms`, rounded (#970).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub useful_rps: Option<u64>,
    /// Sum of `mimicErrors` and `errors.refused` (#970).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusals: Option<u64>,
    /// Sum of non-refused `errors` and `statuses.5xx` (#970).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_count: Option<u64>,
    /// Sum of `statuses`, the exact count behind `latencyMicros` (#970).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_responses: Option<u64>,
}

/// Failure thresholds of a `MimicLoadTest` run (spec §7.8, #970).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Thresholds {
    pub max_refusal_percent: Option<u8>,
    pub max_error_percent: Option<u8>,
}

/// A breached failure threshold (field name and counts only, never traffic values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThresholdBreach {
    pub field: &'static str,
    pub count: u64,
    pub total: u64,
    pub limit_percent: u8,
}

impl ThresholdBreach {
    pub fn message(&self) -> String {
        let pct = (u128::from(self.count) * 100 + u128::from(self.total / 2))
            / u128::from(self.total.max(1));
        format!(
            "{} exceeded: {}% ({}/{}) > {}%",
            self.field, pct, self.count, self.total, self.limit_percent
        )
    }
}

impl Thresholds {
    /// Returns the first breached threshold using exact integer arithmetic (`count * 100 > total * limit`).
    pub fn check(&self, row: &Row) -> Option<ThresholdBreach> {
        let sent = row.requests;
        if sent == 0 {
            return None;
        }
        let refusals = row.refusals.unwrap_or_else(|| {
            row.mimic_errors
                .values()
                .copied()
                .fold(0u64, u64::saturating_add)
                .saturating_add(row.errors.get(&ErrorKind::Refused).copied().unwrap_or(0))
        });
        let errors = row.error_count.unwrap_or_else(|| {
            row.errors
                .iter()
                .filter(|(k, _)| **k != ErrorKind::Refused)
                .map(|(_, v)| *v)
                .fold(0u64, u64::saturating_add)
                .saturating_add(row.statuses.get(&Class::C5xx).copied().unwrap_or(0))
        });
        if let Some(limit) = self.max_refusal_percent
            && u128::from(refusals) * 100 > u128::from(sent) * u128::from(limit)
        {
            return Some(ThresholdBreach {
                field: "spec.thresholds.maxRefusalPercent",
                count: refusals,
                total: sent,
                limit_percent: limit,
            });
        }
        if let Some(limit) = self.max_error_percent
            && u128::from(errors) * 100 > u128::from(sent) * u128::from(limit)
        {
            return Some(ThresholdBreach {
                field: "spec.thresholds.maxErrorPercent",
                count: errors,
                total: sent,
                limit_percent: limit,
            });
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointRow {
    pub method: String,
    pub port: u16,
    pub template: String,
    #[serde(flatten)]
    pub row: Row,
}

/// `status.results`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub total: Row,
    pub endpoints: Vec<EndpointRow>,
}

/// The summary of the pods' cumulative results after `elapsed_ms`.
pub fn summary(plan: &Plan, pods: &[PodResults], elapsed_ms: u64) -> Summary {
    let mut merged = PodResults {
        endpoints: vec![Stats::default(); plan.endpoints.len()],
    };
    for pod in pods {
        merged.merge(pod);
    }
    let mut total = Stats::default();
    let mut endpoints = Vec::with_capacity(plan.endpoints.len());
    for (endpoint, stats) in plan.endpoints.iter().zip(&merged.endpoints) {
        total.merge(stats);
        endpoints.push(EndpointRow {
            method: endpoint.method.clone(),
            port: endpoint.port,
            template: endpoint.template.clone(),
            row: row(stats, elapsed_ms),
        });
    }
    Summary {
        total: row(&total, elapsed_ms),
        endpoints,
    }
}

fn rate_per_sec(count: u64, elapsed_ms: u64) -> u64 {
    if elapsed_ms == 0 {
        0
    } else {
        let n = u128::from(count) * 1000 + u128::from(elapsed_ms / 2);
        u64::try_from(n / u128::from(elapsed_ms)).unwrap_or(u64::MAX)
    }
}

fn row(stats: &Stats, elapsed_ms: u64) -> Row {
    let rps = rate_per_sec(stats.requests, elapsed_ms);
    let offered = stats.requests.saturating_add(stats.missed);
    let useful_2xx = stats.statuses.get(&Class::C2xx).copied().unwrap_or(0);
    let useful_rps = rate_per_sec(useful_2xx, elapsed_ms);
    let refusals = stats
        .mimic_errors
        .values()
        .copied()
        .fold(0u64, u64::saturating_add)
        .saturating_add(stats.errors.get(&ErrorKind::Refused).copied().unwrap_or(0));
    let error_count = stats
        .errors
        .iter()
        .filter(|(k, _)| **k != ErrorKind::Refused)
        .map(|(_, v)| *v)
        .fold(0u64, u64::saturating_add)
        .saturating_add(stats.statuses.get(&Class::C5xx).copied().unwrap_or(0));
    let timed_responses = stats
        .statuses
        .values()
        .copied()
        .fold(0u64, u64::saturating_add);
    Row {
        requests: stats.requests,
        missed: stats.missed,
        statuses: stats.statuses.clone(),
        errors: stats.errors.clone(),
        mimic_errors: stats.mimic_errors.clone(),
        rps,
        latency_micros: Latency {
            p50: stats.latency.percentile(50),
            p90: stats.latency.percentile(90),
            p99: stats.latency.percentile(99),
            max: stats.latency.max(),
        },
        offered: Some(offered),
        useful_2xx: Some(useful_2xx),
        useful_rps: Some(useful_rps),
        refusals: Some(refusals),
        error_count: Some(error_count),
        timed_responses: Some(timed_responses),
    }
}
