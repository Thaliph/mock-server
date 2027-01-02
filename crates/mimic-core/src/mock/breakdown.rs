//! Mock match tier breakdown and lenient threshold evaluator (spec §8, §12.11 `MCK-26`, #1047).
//!
//! Pure aggregation and threshold checking: no I/O, no wall clock, deterministic `BTreeMap` order.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::{Map, Value, json};

use super::Tier;

/// Maximum valid permille value (`0..=1000`).
pub const MAX_PERMILLE: u16 = 1_000;

fn floor_permille(count: u128, denom: u128) -> u16 {
    if denom == 0 {
        return 0;
    }
    let raw = count.saturating_mul(u128::from(MAX_PERMILLE)) / denom;
    u16::try_from(raw).unwrap_or(MAX_PERMILLE)
}

/// Raw counts for each mock match tier plus misses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchTierCounts {
    pub exact: u64,
    pub endpoint: u64,
    pub fallback: u64,
    pub miss: u64,
}

impl MatchTierCounts {
    /// Records one answered match tier using saturating arithmetic.
    pub fn record_tier(&mut self, tier: Tier) {
        match tier {
            Tier::Exact => self.exact = self.exact.saturating_add(1),
            Tier::Endpoint => self.endpoint = self.endpoint.saturating_add(1),
            Tier::Fallback => self.fallback = self.fallback.saturating_add(1),
        }
    }

    /// Records one miss (`599`) using saturating arithmetic.
    pub fn record_miss(&mut self) {
        self.miss = self.miss.saturating_add(1);
    }

    /// Merges `other` into `self` using saturating arithmetic.
    pub fn merge(&mut self, other: &MatchTierCounts) {
        self.exact = self.exact.saturating_add(other.exact);
        self.endpoint = self.endpoint.saturating_add(other.endpoint);
        self.fallback = self.fallback.saturating_add(other.fallback);
        self.miss = self.miss.saturating_add(other.miss);
    }

    /// Total exchanges across all four buckets (saturating).
    pub fn total(&self) -> u64 {
        self.exact
            .saturating_add(self.endpoint)
            .saturating_add(self.fallback)
            .saturating_add(self.miss)
    }

    /// Total approximate matches (`endpoint + fallback`, saturating).
    pub fn approximate(&self) -> u64 {
        self.endpoint.saturating_add(self.fallback)
    }

    /// Integer floor permille shares (`0..=1000`) computed in `u128`.
    ///
    /// `approximate` uses the combined floor `((endpoint + fallback) * 1000) / total`,
    /// avoiding double-floor rounding loss.
    pub fn shares_permille(&self) -> MatchSharesPermille {
        let denom = u128::from(self.exact)
            + u128::from(self.endpoint)
            + u128::from(self.fallback)
            + u128::from(self.miss);
        if denom == 0 {
            return MatchSharesPermille::default();
        }
        MatchSharesPermille {
            exact: floor_permille(u128::from(self.exact), denom),
            endpoint: floor_permille(u128::from(self.endpoint), denom),
            fallback: floor_permille(u128::from(self.fallback), denom),
            miss: floor_permille(u128::from(self.miss), denom),
            approximate: floor_permille(
                u128::from(self.endpoint) + u128::from(self.fallback),
                denom,
            ),
        }
    }

    /// Serialises this breakdown as deterministic JSON.
    pub fn to_json(&self) -> Value {
        json!({
            "exact": self.exact,
            "endpoint": self.endpoint,
            "fallback": self.fallback,
            "miss": self.miss,
        })
    }
}

/// Integer floor permille shares (`0..=1000`) for match tiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MatchSharesPermille {
    pub exact: u16,
    pub endpoint: u16,
    pub fallback: u16,
    pub miss: u16,
    pub approximate: u16,
}

impl MatchSharesPermille {
    /// Serialises these shares as deterministic JSON.
    pub fn to_json(&self) -> Value {
        json!({
            "exact": self.exact,
            "endpoint": self.endpoint,
            "fallback": self.fallback,
            "miss": self.miss,
            "approximate": self.approximate,
        })
    }
}

/// Optional upper-bound thresholds in permille (`0..=1000`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MatchThresholds {
    pub max_approximate_permille: Option<u16>,
    pub max_fallback_permille: Option<u16>,
    pub max_miss_permille: Option<u16>,
}

impl MatchThresholds {
    /// Validates that every configured threshold is in `0..=1000` in fixed field order.
    pub fn validate(&self) -> Result<(), MatchThresholdError> {
        for (field, value) in [
            ("max_approximate_permille", self.max_approximate_permille),
            ("max_fallback_permille", self.max_fallback_permille),
            ("max_miss_permille", self.max_miss_permille),
        ] {
            if let Some(value) = value
                && value > MAX_PERMILLE
            {
                return Err(MatchThresholdError::OutOfRange { field, value });
            }
        }
        Ok(())
    }
}

/// Validation error for [`MatchThresholds`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchThresholdError {
    OutOfRange { field: &'static str, value: u16 },
}

impl fmt::Display for MatchThresholdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange { field, value } => {
                write!(f, "{field} must be <= {MAX_PERMILLE}, got {value}")
            }
        }
    }
}

impl std::error::Error for MatchThresholdError {}

/// Single threshold violation for overall traffic or one endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThresholdViolation {
    /// `None` for overall scope; `Some(endpoint_key)` for a single endpoint.
    pub endpoint: Option<String>,
    /// One of `"approximate"`, `"fallback"`, `"miss"`.
    pub metric: &'static str,
    pub observed_permille: u16,
    pub limit_permille: u16,
}

impl ThresholdViolation {
    /// Serialises this violation as deterministic camelCase JSON.
    pub fn to_json(&self) -> Value {
        json!({
            "endpoint": self.endpoint,
            "metric": self.metric,
            "observedPermille": self.observed_permille,
            "limitPermille": self.limit_permille,
        })
    }
}

/// Aggregated breakdown and threshold evaluation result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchBreakdownReport {
    pub counts: MatchTierCounts,
    pub shares_permille: MatchSharesPermille,
    pub by_endpoint: BTreeMap<String, MatchTierCounts>,
    pub passed: bool,
    pub violations: Vec<ThresholdViolation>,
}

impl MatchBreakdownReport {
    /// Serialises this report as deterministic camelCase JSON.
    pub fn to_json(&self) -> Value {
        let mut by_endpoint = Map::new();
        for (key, counts) in &self.by_endpoint {
            by_endpoint.insert(
                key.clone(),
                json!({
                    "total": counts.total(),
                    "counts": counts.to_json(),
                    "sharesPermille": counts.shares_permille().to_json(),
                }),
            );
        }
        json!({
            "total": self.counts.total(),
            "counts": self.counts.to_json(),
            "sharesPermille": self.shares_permille.to_json(),
            "byEndpoint": Value::Object(by_endpoint),
            "passed": self.passed,
            "violations": self.violations.iter().map(ThresholdViolation::to_json).collect::<Vec<_>>(),
        })
    }
}

fn check_scope(
    endpoint: Option<&str>,
    counts: &MatchTierCounts,
    thresholds: MatchThresholds,
    violations: &mut Vec<ThresholdViolation>,
) {
    if counts.total() == 0 {
        return;
    }
    let shares = counts.shares_permille();
    for (metric, observed, limit) in [
        (
            "approximate",
            shares.approximate,
            thresholds.max_approximate_permille,
        ),
        (
            "fallback",
            shares.fallback,
            thresholds.max_fallback_permille,
        ),
        ("miss", shares.miss, thresholds.max_miss_permille),
    ] {
        if let Some(limit_permille) = limit
            && observed > limit_permille
        {
            violations.push(ThresholdViolation {
                endpoint: endpoint.map(str::to_string),
                metric,
                observed_permille: observed,
                limit_permille,
            });
        }
    }
}

/// Validates `thresholds`, aggregates `by_endpoint`, and checks limits in deterministic order.
pub fn evaluate_match_breakdown(
    by_endpoint: BTreeMap<String, MatchTierCounts>,
    thresholds: MatchThresholds,
) -> Result<MatchBreakdownReport, MatchThresholdError> {
    thresholds.validate()?;
    let mut overall = MatchTierCounts::default();
    for counts in by_endpoint.values() {
        overall.merge(counts);
    }
    let mut violations = Vec::new();
    check_scope(None, &overall, thresholds, &mut violations);
    for (endpoint, counts) in &by_endpoint {
        check_scope(Some(endpoint.as_str()), counts, thresholds, &mut violations);
    }
    let passed = violations.is_empty();
    Ok(MatchBreakdownReport {
        counts: overall,
        shares_permille: overall.shares_permille(),
        by_endpoint,
        passed,
        violations,
    })
}

/// Largest serialised `PodMatchBreakdown` body accepted by the controller (32 KiB).
pub const MAX_BREAKDOWN_BYTES: usize = 32 * 1024;
/// Most distinct endpoint keys held per pod or after merging across pods.
pub const MAX_BREAKDOWN_ENDPOINTS: usize = 256;
/// Longest endpoint key accepted in bytes.
pub const MAX_BREAKDOWN_KEY_BYTES: usize = 256;
/// Overflow key used when distinct endpoints reach [`MAX_BREAKDOWN_ENDPOINTS`].
pub const OTHER_ENDPOINT: &str = "other";

/// Per-pod match tier breakdown wire format (`MCK-27`, #988).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PodMatchBreakdown {
    pub by_endpoint: BTreeMap<String, MatchTierCounts>,
    pub truncated: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTierCounts {
    exact: u64,
    endpoint: u64,
    fallback: u64,
    miss: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawPodMatchBreakdown {
    by_endpoint: BTreeMap<String, RawTierCounts>,
    truncated: bool,
}

fn valid_breakdown_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_BREAKDOWN_KEY_BYTES
        && !key.contains(['?', '#'])
        && !key.chars().any(char::is_control)
}

impl PodMatchBreakdown {
    /// Parses and validates a `PodMatchBreakdown` JSON body under strict size and key bounds.
    pub fn parse(body: &[u8]) -> Option<PodMatchBreakdown> {
        if body.len() > MAX_BREAKDOWN_BYTES {
            return None;
        }
        let raw: RawPodMatchBreakdown = serde_json::from_slice(body).ok()?;
        if raw.by_endpoint.len() > MAX_BREAKDOWN_ENDPOINTS {
            return None;
        }
        let mut by_endpoint = BTreeMap::new();
        for (key, c) in raw.by_endpoint {
            if !valid_breakdown_key(&key) {
                return None;
            }
            by_endpoint.insert(
                key,
                MatchTierCounts {
                    exact: c.exact,
                    endpoint: c.endpoint,
                    fallback: c.fallback,
                    miss: c.miss,
                },
            );
        }
        Some(PodMatchBreakdown {
            by_endpoint,
            truncated: raw.truncated,
        })
    }

    /// Serialises canonically as deterministic JSON bytes (`BTreeMap` key order).
    pub fn to_json(&self) -> Vec<u8> {
        let mut map = Map::new();
        for (k, c) in &self.by_endpoint {
            map.insert(k.clone(), c.to_json());
        }
        json!({
            "byEndpoint": Value::Object(map),
            "truncated": self.truncated,
        })
        .to_string()
        .into_bytes()
    }
}

/// Epoch-scoped bounded breakdown accumulator owned by one sidecar (`MCK-27`, #988).
#[derive(Debug, Default)]
pub struct MatchBreakdownTable {
    epoch: u64,
    revision: u64,
    by_endpoint: BTreeMap<String, MatchTierCounts>,
    truncated: bool,
}

impl MatchBreakdownTable {
    /// Resets the table when entering a new mock mode `epoch`.
    pub fn enter(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.by_endpoint.clear();
            self.truncated = false;
            self.revision = self.revision.saturating_add(1);
        }
    }

    fn slot(&mut self, key: &str) -> &mut MatchTierCounts {
        if self.by_endpoint.contains_key(key) {
            return self.by_endpoint.entry(key.to_string()).or_default();
        }
        // Reserve one slot for `OTHER_ENDPOINT` when hitting the cap.
        let cap = MAX_BREAKDOWN_ENDPOINTS.saturating_sub(1);
        if self.by_endpoint.len() >= cap && !self.by_endpoint.contains_key(OTHER_ENDPOINT) {
            self.truncated = true;
            return self
                .by_endpoint
                .entry(OTHER_ENDPOINT.to_string())
                .or_default();
        }
        if self.by_endpoint.contains_key(OTHER_ENDPOINT)
            && self.by_endpoint.len() >= MAX_BREAKDOWN_ENDPOINTS
        {
            self.truncated = true;
            return self
                .by_endpoint
                .entry(OTHER_ENDPOINT.to_string())
                .or_default();
        }
        self.by_endpoint.entry(key.to_string()).or_default()
    }

    /// Records one matched tier for redacted endpoint `key`.
    pub fn record_tier(&mut self, key: &str, tier: Tier) {
        self.slot(key).record_tier(tier);
        self.revision = self.revision.saturating_add(1);
    }

    /// Records one miss (`599`) for redacted endpoint `key`.
    pub fn record_miss(&mut self, key: &str) {
        self.slot(key).record_miss();
        self.revision = self.revision.saturating_add(1);
    }

    /// Returns `(revision, snapshot)` for idempotent shipping to the controller.
    pub fn snapshot(&self) -> (u64, PodMatchBreakdown) {
        (
            self.revision,
            PodMatchBreakdown {
                by_endpoint: self.by_endpoint.clone(),
                truncated: self.truncated,
            },
        )
    }
}

/// Merges per-pod breakdowns across a Deployment using saturating sums, capping distinct keys
/// at [`MAX_BREAKDOWN_ENDPOINTS`] with overflow folded into [`OTHER_ENDPOINT`].
pub fn merge_pod_breakdowns(
    pods: impl IntoIterator<Item = PodMatchBreakdown>,
) -> (BTreeMap<String, MatchTierCounts>, bool) {
    let mut merged: BTreeMap<String, MatchTierCounts> = BTreeMap::new();
    let mut truncated = false;
    let cap = MAX_BREAKDOWN_ENDPOINTS.saturating_sub(1);
    for pod in pods {
        truncated |= pod.truncated;
        for (key, counts) in pod.by_endpoint {
            if merged.contains_key(&key) {
                merged.entry(key).or_default().merge(&counts);
            } else if merged.len() >= cap && key != OTHER_ENDPOINT {
                truncated = true;
                merged
                    .entry(OTHER_ENDPOINT.to_string())
                    .or_default()
                    .merge(&counts);
            } else {
                merged.entry(key).or_default().merge(&counts);
            }
        }
    }
    (merged, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(exact: u64, endpoint: u64, fallback: u64, miss: u64) -> MatchTierCounts {
        MatchTierCounts {
            exact,
            endpoint,
            fallback,
            miss,
        }
    }

    #[test]
    fn mck_26_empty_input_returns_zero_shares_and_passes_with_valid_thresholds() {
        let report = evaluate_match_breakdown(
            BTreeMap::new(),
            MatchThresholds {
                max_approximate_permille: Some(0),
                max_fallback_permille: Some(0),
                max_miss_permille: Some(0),
            },
        )
        .expect("empty input with valid thresholds succeeds");
        assert_eq!(report.counts.total(), 0);
        assert_eq!(report.shares_permille, MatchSharesPermille::default());
        assert!(report.passed);
        assert!(report.violations.is_empty());

        let err = evaluate_match_breakdown(
            BTreeMap::new(),
            MatchThresholds {
                max_miss_permille: Some(1_001),
                ..MatchThresholds::default()
            },
        )
        .expect_err("thresholds must be validated even when by_endpoint is empty");
        assert_eq!(
            err,
            MatchThresholdError::OutOfRange {
                field: "max_miss_permille",
                value: 1_001,
            }
        );
    }

    #[test]
    fn mck_26_zero_total_endpoint_is_skipped_in_threshold_checks() {
        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert("GET /empty".to_string(), MatchTierCounts::default());
        by_endpoint.insert("GET /ok".to_string(), counts(10, 0, 0, 0));

        let report = evaluate_match_breakdown(
            by_endpoint,
            MatchThresholds {
                max_approximate_permille: Some(0),
                max_fallback_permille: Some(0),
                max_miss_permille: Some(0),
            },
        )
        .expect("valid report");
        assert!(report.passed);
        assert!(report.violations.is_empty());
        assert_eq!(report.counts.total(), 10);
        assert!(report.by_endpoint.contains_key("GET /empty"));
    }

    #[test]
    fn mck_26_exact_boundary_passes_at_limit_and_fails_at_limit_plus_one() {
        let mut at_limit = BTreeMap::new();
        at_limit.insert("GET /a".to_string(), counts(799, 150, 50, 1));
        let thresholds = MatchThresholds {
            max_approximate_permille: Some(200),
            max_fallback_permille: Some(50),
            max_miss_permille: Some(1),
        };
        let ok = evaluate_match_breakdown(at_limit, thresholds).expect("valid");
        assert!(ok.passed);
        assert!(ok.violations.is_empty());

        let mut over_limit = BTreeMap::new();
        over_limit.insert("GET /a".to_string(), counts(797, 150, 51, 2));
        let bad = evaluate_match_breakdown(over_limit, thresholds).expect("valid");
        assert!(!bad.passed);
        assert_eq!(
            bad.violations,
            vec![
                ThresholdViolation {
                    endpoint: None,
                    metric: "approximate",
                    observed_permille: 201,
                    limit_permille: 200,
                },
                ThresholdViolation {
                    endpoint: None,
                    metric: "fallback",
                    observed_permille: 51,
                    limit_permille: 50,
                },
                ThresholdViolation {
                    endpoint: None,
                    metric: "miss",
                    observed_permille: 2,
                    limit_permille: 1,
                },
                ThresholdViolation {
                    endpoint: Some("GET /a".to_string()),
                    metric: "approximate",
                    observed_permille: 201,
                    limit_permille: 200,
                },
                ThresholdViolation {
                    endpoint: Some("GET /a".to_string()),
                    metric: "fallback",
                    observed_permille: 51,
                    limit_permille: 50,
                },
                ThresholdViolation {
                    endpoint: Some("GET /a".to_string()),
                    metric: "miss",
                    observed_permille: 2,
                    limit_permille: 1,
                },
            ]
        );
    }

    #[test]
    fn mck_26_combined_floor_approximate_differs_from_sum_of_floors() {
        let c = counts(4, 1, 1, 0);
        let shares = c.shares_permille();
        assert_eq!(shares.exact, 666);
        assert_eq!(shares.endpoint, 166);
        assert_eq!(shares.fallback, 166);
        assert_eq!(shares.miss, 0);
        assert_eq!(shares.approximate, 333);
        assert_ne!(shares.approximate, shares.endpoint + shares.fallback);

        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert("GET /mix".to_string(), c);
        let ok = evaluate_match_breakdown(
            by_endpoint.clone(),
            MatchThresholds {
                max_approximate_permille: Some(333),
                ..MatchThresholds::default()
            },
        )
        .expect("valid");
        assert!(ok.passed);

        let bad = evaluate_match_breakdown(
            by_endpoint,
            MatchThresholds {
                max_approximate_permille: Some(332),
                ..MatchThresholds::default()
            },
        )
        .expect("valid");
        assert!(!bad.passed);
        assert_eq!(bad.violations[0].observed_permille, 333);
    }

    #[test]
    fn mck_26_u64_max_counts_do_not_overflow_or_panic() {
        let one_max = counts(u64::MAX, 1, 0, 0);
        assert_eq!(one_max.total(), u64::MAX);
        assert_eq!(one_max.shares_permille().exact, 999);
        assert_eq!(one_max.shares_permille().endpoint, 0);
        assert_eq!(one_max.shares_permille().approximate, 0);

        let all_max = counts(u64::MAX, u64::MAX, u64::MAX, u64::MAX);
        assert_eq!(all_max.total(), u64::MAX);
        assert_eq!(all_max.approximate(), u64::MAX);
        assert_eq!(
            all_max.shares_permille(),
            MatchSharesPermille {
                exact: 250,
                endpoint: 250,
                fallback: 250,
                miss: 250,
                approximate: 500,
            }
        );

        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert("GET /huge".to_string(), all_max);
        let report = evaluate_match_breakdown(
            by_endpoint,
            MatchThresholds {
                max_approximate_permille: Some(500),
                max_fallback_permille: Some(250),
                max_miss_permille: Some(250),
            },
        )
        .expect("must not overflow");
        assert!(report.passed);
    }

    #[test]
    fn mck_26_invalid_threshold_errors_in_field_order_naming_field_and_value() {
        let all_bad = MatchThresholds {
            max_approximate_permille: Some(1_001),
            max_fallback_permille: Some(1_002),
            max_miss_permille: Some(1_003),
        };
        let e1 = all_bad.validate().expect_err("approx checked first");
        assert_eq!(
            e1,
            MatchThresholdError::OutOfRange {
                field: "max_approximate_permille",
                value: 1_001,
            }
        );
        assert!(e1.to_string().contains("max_approximate_permille"));
        assert!(e1.to_string().contains("1001"));

        let fallback_bad = MatchThresholds {
            max_approximate_permille: Some(1_000),
            max_fallback_permille: Some(1_200),
            max_miss_permille: Some(1_300),
        };
        let e2 = fallback_bad
            .validate()
            .expect_err("fallback checked second");
        assert_eq!(
            e2,
            MatchThresholdError::OutOfRange {
                field: "max_fallback_permille",
                value: 1_200,
            }
        );
        assert!(e2.to_string().contains("max_fallback_permille"));
        assert!(e2.to_string().contains("1200"));

        let miss_bad = MatchThresholds {
            max_approximate_permille: Some(1_000),
            max_fallback_permille: Some(1_000),
            max_miss_permille: Some(u16::MAX),
        };
        let e3 = miss_bad.validate().expect_err("miss checked third");
        assert_eq!(
            e3,
            MatchThresholdError::OutOfRange {
                field: "max_miss_permille",
                value: u16::MAX,
            }
        );
        assert!(e3.to_string().contains("max_miss_permille"));
        assert!(e3.to_string().contains(&u16::MAX.to_string()));
    }

    #[test]
    fn mck_26_violation_order_is_overall_then_sorted_endpoints_and_fixed_metric_order() {
        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert("GET /b".to_string(), counts(0, 1, 2, 1));
        by_endpoint.insert("GET /a".to_string(), counts(0, 2, 1, 1));

        let report = evaluate_match_breakdown(
            by_endpoint,
            MatchThresholds {
                max_approximate_permille: Some(100),
                max_fallback_permille: Some(100),
                max_miss_permille: Some(100),
            },
        )
        .expect("valid");
        assert!(!report.passed);
        let keys: Vec<(Option<&str>, &str)> = report
            .violations
            .iter()
            .map(|v| (v.endpoint.as_deref(), v.metric))
            .collect();
        assert_eq!(
            keys,
            vec![
                (None, "approximate"),
                (None, "fallback"),
                (None, "miss"),
                (Some("GET /a"), "approximate"),
                (Some("GET /a"), "fallback"),
                (Some("GET /a"), "miss"),
                (Some("GET /b"), "approximate"),
                (Some("GET /b"), "fallback"),
                (Some("GET /b"), "miss"),
            ]
        );
    }

    #[test]
    fn mck_26_to_json_is_deterministic_with_camel_case_and_by_endpoint_object() {
        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert("GET /z".to_string(), counts(1, 0, 1, 0));
        by_endpoint.insert("GET /a".to_string(), counts(2, 1, 0, 1));

        let report = evaluate_match_breakdown(
            by_endpoint,
            MatchThresholds {
                max_approximate_permille: Some(200),
                ..MatchThresholds::default()
            },
        )
        .expect("valid");
        let first = serde_json::to_string(&report.to_json()).expect("serialize");
        let second = serde_json::to_string(&report.to_json()).expect("serialize");
        assert_eq!(first, second);

        let value = report.to_json();
        assert_eq!(
            value,
            json!({
                "total": 6,
                "counts": { "exact": 3, "endpoint": 1, "fallback": 1, "miss": 1 },
                "sharesPermille": {
                    "exact": 500,
                    "endpoint": 166,
                    "fallback": 166,
                    "miss": 166,
                    "approximate": 333,
                },
                "byEndpoint": {
                    "GET /a": {
                        "total": 4,
                        "counts": { "exact": 2, "endpoint": 1, "fallback": 0, "miss": 1 },
                        "sharesPermille": {
                            "exact": 500,
                            "endpoint": 250,
                            "fallback": 0,
                            "miss": 250,
                            "approximate": 250,
                        },
                    },
                    "GET /z": {
                        "total": 2,
                        "counts": { "exact": 1, "endpoint": 0, "fallback": 1, "miss": 0 },
                        "sharesPermille": {
                            "exact": 500,
                            "endpoint": 0,
                            "fallback": 500,
                            "miss": 0,
                            "approximate": 500,
                        },
                    },
                },
                "passed": false,
                "violations": [
                    {
                        "endpoint": null,
                        "metric": "approximate",
                        "observedPermille": 333,
                        "limitPermille": 200,
                    },
                    {
                        "endpoint": "GET /a",
                        "metric": "approximate",
                        "observedPermille": 250,
                        "limitPermille": 200,
                    },
                    {
                        "endpoint": "GET /z",
                        "metric": "approximate",
                        "observedPermille": 500,
                        "limitPermille": 200,
                    },
                ],
            })
        );
    }

    #[test]
    fn mck_26_record_tier_record_miss_and_merge_saturate() {
        let mut c = MatchTierCounts::default();
        c.record_tier(Tier::Exact);
        c.record_tier(Tier::Endpoint);
        c.record_tier(Tier::Fallback);
        c.record_miss();
        assert_eq!(c, counts(1, 1, 1, 1));
        assert_eq!(c.total(), 4);
        assert_eq!(c.approximate(), 2);

        let max = counts(u64::MAX, u64::MAX, u64::MAX, u64::MAX);
        c.merge(&max);
        assert_eq!(c, max);
        c.record_tier(Tier::Exact);
        c.record_miss();
        assert_eq!(c, max);
    }

    #[test]
    fn mck_27_pod_match_breakdown_round_trips_and_rejects_oversized_or_invalid() {
        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert(
            "GET users.test:80/users/{users_id}".to_string(),
            counts(2, 1, 0, 1),
        );
        let original = PodMatchBreakdown {
            by_endpoint,
            truncated: false,
        };
        let encoded = original.to_json();
        assert!(encoded.len() <= MAX_BREAKDOWN_BYTES);
        assert_eq!(PodMatchBreakdown::parse(&encoded), Some(original));

        // Oversized body rejected.
        assert_eq!(
            PodMatchBreakdown::parse(&vec![b' '; MAX_BREAKDOWN_BYTES + 1]),
            None
        );

        // Unknown field rejected.
        assert_eq!(
            PodMatchBreakdown::parse(br#"{"byEndpoint":{},"truncated":false,"extra":1}"#),
            None
        );

        // Invalid keys (empty, control char, query, fragment, oversized) rejected.
        for bad_key in ["", "GET /a?token=1", "GET /a#frag", "GET /a\nbad"] {
            let payload = serde_json::json!({
                "byEndpoint": {
                    bad_key: {"exact": 1, "endpoint": 0, "fallback": 0, "miss": 0}
                },
                "truncated": false
            })
            .to_string();
            assert_eq!(
                PodMatchBreakdown::parse(payload.as_bytes()),
                None,
                "key {bad_key:?}"
            );
        }
        let long_key = "a".repeat(MAX_BREAKDOWN_KEY_BYTES + 1);
        let long_payload = serde_json::json!({
            "byEndpoint": {
                long_key: {"exact": 1, "endpoint": 0, "fallback": 0, "miss": 0}
            },
            "truncated": false
        })
        .to_string();
        assert_eq!(PodMatchBreakdown::parse(long_payload.as_bytes()), None);

        // Over endpoint cap rejected.
        let mut too_many = BTreeMap::new();
        for i in 0..=MAX_BREAKDOWN_ENDPOINTS {
            too_many.insert(format!("GET /ep-{i}"), counts(1, 0, 0, 0));
        }
        let raw = PodMatchBreakdown {
            by_endpoint: too_many,
            truncated: false,
        }
        .to_json();
        assert_eq!(PodMatchBreakdown::parse(&raw), None);
    }

    #[test]
    fn mck_27_match_breakdown_table_resets_on_new_epoch_and_caps_endpoints_with_other() {
        let mut table = MatchBreakdownTable::default();
        table.enter(1);
        for i in 0..(MAX_BREAKDOWN_ENDPOINTS + 5) {
            table.record_tier(&format!("GET api.test:80/r{i}"), Tier::Exact);
        }
        let (rev1, snap1) = table.snapshot();
        assert!(rev1 > 0);
        assert!(snap1.truncated);
        assert_eq!(snap1.by_endpoint.len(), MAX_BREAKDOWN_ENDPOINTS);
        assert!(snap1.by_endpoint.contains_key(OTHER_ENDPOINT));
        assert_eq!(
            snap1.by_endpoint.values().map(|c| c.exact).sum::<u64>(),
            (MAX_BREAKDOWN_ENDPOINTS + 5) as u64
        );

        // New epoch clears previous period.
        table.enter(2);
        table.record_miss("GET api.test:80/new");
        let (rev2, snap2) = table.snapshot();
        assert!(rev2 > rev1);
        assert!(!snap2.truncated);
        assert_eq!(snap2.by_endpoint.len(), 1);
        assert_eq!(snap2.by_endpoint["GET api.test:80/new"], counts(0, 0, 0, 1));
    }

    #[test]
    fn mck_27_merge_pod_breakdowns_sums_across_pods_saturating() {
        let mut p1 = BTreeMap::new();
        p1.insert("GET /a".to_string(), counts(u64::MAX, 1, 0, 0));
        let mut p2 = BTreeMap::new();
        p2.insert("GET /a".to_string(), counts(5, 2, 3, 4));
        p2.insert("GET /b".to_string(), counts(1, 0, 0, 0));

        let (merged, truncated) = merge_pod_breakdowns([
            PodMatchBreakdown {
                by_endpoint: p1,
                truncated: false,
            },
            PodMatchBreakdown {
                by_endpoint: p2,
                truncated: true,
            },
        ]);
        assert!(truncated);
        assert_eq!(merged["GET /a"], counts(u64::MAX, 3, 3, 4));
        assert_eq!(merged["GET /b"], counts(1, 0, 0, 0));
    }
}
