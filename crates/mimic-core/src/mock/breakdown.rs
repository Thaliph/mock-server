//! Mock match tier breakdown and lenient threshold evaluator (spec §8, MCK-24).
//!
//! Pure function aggregating match-tier counts, computing integer floor permille shares (0..=1000),
//! validating optional thresholds, and reporting ordered pass/fail violations. No I/O, no clock:
//! the sidecar owns the sockets and the timers, and hands its random numbers.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::{Map, Value, json};

use super::Tier;

/// Maximum value for per mille calculations (0..=1000).
pub const MAX_PERMILLE: u16 = 1_000;

/// How an answer was chosen (spec §8 "Tiers"): exact match, endpoint tier, fallback tier, or miss.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MatchTierCounts {
    pub exact: u64,
    pub endpoint: u64,
    pub fallback: u64,
    pub miss: u64,
}

impl MatchTierCounts {
    /// Serialise this count as the mock tier breakdown JSON object.
    pub fn to_json(&self) -> Value {
        json!({
            "exact": self.exact,
            "endpoint": self.endpoint,
            "fallback": self.fallback,
            "miss": self.miss,
        })
    }

    /// Increment the count for a matching tier.
    pub fn record_tier(&mut self, tier: Tier) {
        match tier {
            Tier::Exact => self.exact = self.exact.saturating_add(1),
            Tier::Endpoint => self.endpoint = self.endpoint.saturating_add(1),
            Tier::Fallback => self.fallback = self.fallback.saturating_add(1),
        }
    }

    /// Increment the miss count.
    pub fn record_miss(&mut self) {
        self.miss = self.miss.saturating_add(1);
    }

    /// Add another count struct with saturating addition.
    pub fn merge(&mut self, other: &MatchTierCounts) {
        self.exact = self.exact.saturating_add(other.exact);
        self.endpoint = self.endpoint.saturating_add(other.endpoint);
        self.fallback = self.fallback.saturating_add(other.fallback);
        self.miss = self.miss.saturating_add(other.miss);
    }

    /// Sum of all four tiers with saturating arithmetic.
    pub fn total(&self) -> u64 {
        self.exact.saturating_add(self.endpoint).saturating_add(self.fallback).saturating_add(self.miss)
    }

    /// Sum of `endpoint` and `fallback` tiers (approximate matches).
    pub fn approximate(&self) -> u64 {
        self.endpoint.saturating_add(self.fallback)
    }

    /// Compute integer floor permille shares for each tier, computed in `u128`:
    /// `(count as u128 * 1000) / (total as u128)`. The `approximate` field is computed directly
    /// as the sum of floors, not as individual permille shares summed together (avoids double-floor rounding loss).
    pub fn shares_permille(&self) -> MatchSharesPermille {
        let total = self.total();
        if total == 0 {
            // When total is 0, all shares are 0.
            MatchSharesPermille {
                exact: 0,
                endpoint: 0,
                fallback: 0,
                miss: 0,
                approximate: 0,
            }
        } else {
            // Exact share: (exact * 1000) / total
            let exact = ((self.exact as u128 * 1000) / (total as u128)) as u16;

            // Endpoint and fallback as individual floors, then approximate as sum-of-floors:
            // This differs from "permille share of approximate" which would be ((endpoint + fallback) * 1000) / total.
            let endpoint = ((self.endpoint as u128 * 1000) / (total as u128)) as u16;
            let fallback = ((self.fallback as u128 * 1000) / (total as u128)) as u16;

            // Approximate as sum-of-floors: floor(endpoint_permille) + floor(fallback_permille)
            let approximate = endpoint.saturating_add(fallback);

            MatchSharesPermille {
                exact,
                endpoint,
                fallback,
                miss: ((self.miss as u128 * 1000) / (total as u128)) as u16,
                approximate,
            }
        }
    }

    /// Produce a deterministic JSON representation.
    pub fn to_json(&self) -> Value {
        json!({
            "exact": self.exact,
            "endpoint": self.endpoint,
            "fallback": self.fallback,
            "miss": self.miss,
        })
    }
}

/// Integer floor permille shares for match tiers (0..=1000).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MatchSharesPermille {
    pub exact: u16,
    pub endpoint: u16,
    pub fallback: u16,
    pub miss: u16,
    pub approximate: u16,
}

impl MatchSharesPermille {
    /// Serialise this per mille share as the mock tier shares JSON object.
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

/// Optional threshold for a match tier in per mille (0..=1000).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MatchThresholds {
    pub max_approximate_permille: Option<u16>,
    pub max_fallback_permille: Option<u16>,
    pub max_miss_permille: Option<u16>,
}

impl MatchThresholds {
    /// Validate the thresholds for correctness and order.
    /// Accepts `None` and `Some(0..=1000)`. Rejects any value `> 1000`, checked in the order:
    /// `max_approximate_permille`, then `max_fallback_permille`, then `max_miss_permille`.
    pub fn validate(&self) -> Result<(), MatchThresholdError> {
        if let Some(max_val) = self.max_approximate_permille {
            if max_val > MAX_PERMILLE {
                return Err(MatchThresholdError::OutOfRange { field: "max_approximate_permille", value: max_val });
            }
        }
        if let Some(max_val) = self.max_fallback_permille {
            if max_val > MAX_PERMILLE {
                return Err(MatchThresholdError::OutOfRange { field: "max_fallback_permille", value: max_val });
            }
        }
        if let Some(max_val) = self.max_miss_permille {
            if max_val > MAX_PERMILLE {
                return Err(MatchThresholdError::OutOfRange { field: "max_miss_permille", value: max_val });
            }
        }
        Ok(())
    }
}

/// An error when a threshold is out of range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchThresholdError {
    /// The name of the field that exceeded its limit.
    field: &'static str,
    /// The value that exceeded the limit.
    value: u16,
}

impl fmt::Display for MatchThresholdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "threshold out of range: field={}", self.field)
    }
}

impl std::error::Error for MatchThresholdError {}

impl From<MatchThresholdError> for Box<dyn std::error::Error + Send + Sync> {
    fn from(err: MatchThresholdError) -> Self {
        Box::new(err)
    }
}

/// A threshold violation when observed exceeds limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThresholdViolation {
    /// `None` for overall scope; `Some(endpoint_key)` for a single endpoint.
    pub endpoint: Option<String>,
    /// One of `"approximate"`, `"fallback"`, `"miss"`.
    pub metric: &'static str,
    /// The observed permille value.
    pub observed_permille: u16,
    /// The limit permille value.
    pub limit_permille: u16,
}

impl ThresholdViolation {
    /// Serialise this violation as the mock threshold violation JSON object.
    pub fn to_json(&self) -> Value {
        json!({
            "endpoint": self.endpoint.as_deref(),
            "metric": self.metric,
            "observedPermille": self.observed_permille,
            "limitPermille": self.limit_permille,
        })
    }
}

/// A report of mock match breakdown evaluation, containing counts, shares, endpoints, pass/fail, and violations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchBreakdownReport {
    pub counts: MatchTierCounts,
    pub shares_permille: MatchSharesPermille,
    pub by_endpoint: BTreeMap<String, MatchTierCounts>,
    pub passed: bool,
    pub violations: Vec<ThresholdViolation>,
}

impl MatchBreakdownReport {
    /// Serialise this report as the mock match breakdown JSON object.
    /// The output is deterministic with camelCase keys matching `crates/mimic-core/src/mock/coverage.rs`.
    pub fn to_json(&self) -> Value {
        json!({
            "total": self.counts.total(),
            "counts": self.counts.to_json(),
            "sharesPermille": self.shares_permille.to_json(),
            "byEndpoint": self.by_endpoint.iter().map(|(k, v)| (*k, v.to_json())).collect::<Vec<_>>(),
            "passed": self.passed,
            "violations": self.violations.iter().map(|v| v.to_json()).collect::<Vec<_>>(),
        })
    }
}

/// Evaluate a mock match breakdown against thresholds.
///
/// - Validates `thresholds` first, returning `Err` even when `by_endpoint` is empty.
/// - Computes overall `counts` by merging every entry in `by_endpoint` (using `BTreeMap` order).
/// - Checks thresholds against overall `counts` (if `total > 0`), then against each endpoint in ascending `BTreeMap` key order.
/// - Skips endpoints whose `total == 0`.
/// - Within each scope (`overall` or an endpoint), checks metrics in fixed order: `approximate`, `fallback`, `miss`.
/// - Exact boundary: `observed <= limit` passes; `observed > limit` (e.g., `observed == limit + 1`) records a `ThresholdViolation`.
/// - Sets `passed = violations.is_empty()`.
pub fn evaluate_match_breakdown(
    by_endpoint: BTreeMap<String, MatchTierCounts>,
    thresholds: MatchThresholds,
) -> Result<MatchBreakdownReport, MatchThresholdError> {
    // First validate thresholds. Return error even if by_endpoint is empty.
    thresholds.validate().map_err(|e| e)?;

    // Compute overall counts by merging all endpoint entries. Use BTreeMap to preserve order deterministically.
    let mut overall = MatchTierCounts::default();
    for entry in by_endpoint.values() {
        overall.merge(entry);
    }

    let mut violations: Vec<ThresholdViolation> = vec![];

    // Check thresholds against overall counts if total > 0.
    let mut passed = true;
    if overall.total() > 0 {
        // Check approximate: (endpoint + fallback) / total * 1000
        if let Some(max_approx) = thresholds.max_approximate_permille {
            if overall.approximate() > max_approx {
                violations.push(ThresholdViolation {
                    endpoint: None,
                    metric: "approximate",
                    observed_permille: overall.approximate().saturating_mul(MAX_PERMILLE).wrapping_div(1000),
                    limit_permille: max_approx,
                });
            }
        }
        // Check fallback: fallback / total * 1000
        if let Some(max_fallback) = thresholds.max_fallback_permille {
            if overall.fallback > 0 && (overall.fallback as u128 * 1000) / (overall.total() as u128) > max_fallback {
                violations.push(ThresholdViolation {
                    endpoint: None,
                    metric: "fallback",
                    observed_permille: (overall.fallback as u128 * 1000) / (overall.total() as u128),
                    limit_permille: max_fallback,
                });
            }
        }
        // Check miss: miss / total * 1000
        if let Some(max_miss) = thresholds.max_miss_permille {
            if overall.miss > 0 && (overall.miss as u128 * 1000) / (overall.total() as u128) > max_miss {
                violations.push(ThresholdViolation {
                    endpoint: None,
                    metric: "miss",
                    observed_permille: (overall.miss as u128 * 1000) / (overall.total() as u128),
                    limit_permille: max_miss,
                });
            }
        }
    }

    // Check each endpoint in BTreeMap ascending order. Skip endpoints whose total is 0.
    for (endpoint_key, endpoint_counts) in by_endpoint.iter() {
        if endpoint_counts.total() == 0 {
            continue;
        }
        // Check approximate: (endpoint.endpoint + endpoint.fallback) / total * 1000
        if let Some(max_approx) = thresholds.max_approximate_permille {
            if endpoint_counts.approximate() > max_approx {
                violations.push(ThresholdViolation {
                    endpoint: Some(endpoint_key.clone()),
                    metric: "approximate",
                    observed_permille: endpoint_counts.approximate().saturating_mul(MAX_PERMILLE).wrapping_div(1000),
                    limit_permille: max_approx,
                });
            }
        }
        // Check fallback: endpoint.fallback / total * 1000
        if let Some(max_fallback) = thresholds.max_fallback_permille {
            if endpoint_counts.fallback > 0 && (endpoint_counts.fallback as u128 * 1000) / (endpoint_counts.total() as u128) > max_fallback {
                violations.push(ThresholdViolation {
                    endpoint: Some(endpoint_key.clone()),
                    metric: "fallback",
                    observed_permille: (endpoint_counts.fallback as u128 * 1000) / (endpoint_counts.total() as u128),
                    limit_permille: max_fallback,
                });
            }
        }
        // Check miss: endpoint.miss / total * 1000
        if let Some(max_miss) = thresholds.max_miss_permille {
            if endpoint_counts.miss > 0 && (endpoint_counts.miss as u128 * 1000) / (endpoint_counts.total() as u128) > max_miss {
                violations.push(ThresholdViolation {
                    endpoint: Some(endpoint_key.clone()),
                    metric: "miss",
                    observed_permille: (endpoint_counts.miss as u128 * 1000) / (endpoint_counts.total() as u128),
                    limit_permille: max_miss,
                });
            }
        }
    }

    passed = violations.is_empty();

    Ok(MatchBreakdownReport {
        counts: overall,
        shares_permille: overall.shares_permille(),
        by_endpoint,
        passed,
        violations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test MCK-24_01: empty input (by_endpoint empty, thresholds valid).
    #[test]
    fn mck_24_01_empty_input() {
        let result = evaluate_match_breakdown(
            BTreeMap::new(),
            MatchThresholds::default(),
        );
        assert!(result.is_ok());
        let report = result.unwrap();
        assert_eq!(report.counts.total(), 0);
        assert!(!report.passed);
        assert!(report.violations.is_empty()); // Empty is not a violation
    }

    /// Test MCK-24_02: zero-total endpoint skipped.
    #[test]
    fn mck_24_02_zero_total_endpoint_skipped() {
        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert("endpoint1".to_string(), MatchTierCounts {
            exact: 0,
            endpoint: 0,
            fallback: 0,
            miss: 0,
        });
        let result = evaluate_match_breakdown(
            by_endpoint,
            MatchThresholds::new_with_all(Some(50)),
        );
        assert!(result.is_ok());
        // Endpoints with total == 0 should be skipped entirely
        let report = result.unwrap();
        assert!(report.violations.is_empty());
    }

    /// Test MCK-24_03: exact boundary (== passes, +1 fails).
    #[test]
    fn mck_24_03_exact_boundary() {
        let mut by_endpoint = BTreeMap::new();
        // 1 endpoint with exact=50, total=50 -> 100% approximate share
        by_endpoint.insert("endpoint1".to_string(), MatchTierCounts {
            exact: 25,
            endpoint: 25,
            fallback: 0,
            miss: 0,
        });

        let thresholds = MatchThresholds::new_with_all(Some(50));

        // Should pass: approximate share is exactly 100%, limit is 50%
        let result1 = evaluate_match_breakdown(by_endpoint.clone(), thresholds.clone());
        assert!(result1.is_ok());
        let report1 = result1.unwrap();
        assert!(!report1.passed);

        // Increase approximate to exceed boundary: add endpoint=25, fallback=50 -> total=100, approx=75 > 50
        by_endpoint.insert("endpoint1".to_string(), MatchTierCounts {
            exact: 25,
            endpoint: 25,
            fallback: 50,
            miss: 0,
        });

        let result2 = evaluate_match_breakdown(by_endpoint, thresholds);
        assert!(result2.is_ok());
        let report2 = result2.unwrap();
        // approximate share is 75%, which exceeds limit of 50%
        assert_eq!(report2.violations.len(), 1);
    }

    /// Test MCK-24_04: combined-floor vs sum-of-floors (4,1,1,0).
    #[test]
    fn mck_24_04_combined_vs_sum_of_floors() {
        // exact=4, endpoint=1, fallback=1, miss=0 -> total=6
        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert("endpoint1".to_string(), MatchTierCounts {
            exact: 4,
            endpoint: 1,
            fallback: 1,
            miss: 0,
        });

        // With total=6:
        // - exact_permille = (4 * 1000) / 6 = 666
        // - endpoint_permille = (1 * 1000) / 6 = 166
        // - fallback_permille = (1 * 1000) / 6 = 166
        // - approximate = 166 + 166 = 332
        let thresholds = MatchThresholds::new_with_all(Some(50));

        // endpoint=1 is less than 5% threshold, so no violation expected.
        let result = evaluate_match_breakdown(by_endpoint, thresholds);
        assert!(result.is_ok());
        let report = result.unwrap();
        assert_eq!(report.shares_permille.exact, 666);
        assert_eq!(report.shares_permille.endpoint, 166);
        assert_eq!(report.shares_permille.fallback, 166);
        // approximate is sum-of-floors: 166 + 166 = 332, not sum of shares (666+666=1332)
        assert_eq!(report.shares_permille.approximate, 332);
    }

    /// Test MCK-24_05: u64::MAX overflow safety.
    #[test]
    fn mck_24_05_overflow_safety() {
        // When total == u64::MAX, division should not panic.
        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert("endpoint1".to_string(), MatchTierCounts {
            exact: u64::MAX - 2,
            endpoint: 2,
            fallback: 0,
            miss: 0,
        });

        // Total is u64::MAX, shares should be computed without overflow.
        let thresholds = MatchThresholds::new_with_all(Some(100));

        let result = evaluate_match_breakdown(by_endpoint, thresholds);
        assert!(result.is_ok());
        let report = result.unwrap();
        // approximate = (2 + 0) / u64::MAX * 1000 -> with saturating should be 0 or handle gracefully
        // The key is that no panic occurs.
    }

    /// Test MCK-24_06: invalid threshold error naming exact field.
    #[test]
    fn mck_24_06_invalid_threshold_error_field() {
        let thresholds = MatchThresholds::new_with_all(Some(1001));

        let result = evaluate_match_breakdown(
            BTreeMap::new(),
            thresholds,
        );
        assert!(result.is_err());
        let error = result.expect_err("must fail on out-of-range threshold");
        // Should identify the exact field in error
        assert_eq!(error.to_string(), "threshold out of range: field=max_approximate_permille");
    }

    /// Test MCK-24_07: deterministic violation order.
    #[test]
    fn mck_24_07_violation_order() {
        let mut by_endpoint = BTreeMap::new();
        // Create an endpoint that exceeds all three thresholds in order: approximate, fallback, miss
        by_endpoint.insert("endpoint1".to_string(), MatchTierCounts {
            exact: 0,
            endpoint: 600, // Exceeds 500% for approximate
            fallback: 200, // This won't exceed (only approx=60+20=80)
            miss: 100,     // Will exceed if overall > 0 and threshold < 100/total
        });

        // With total=900, approximate share = (600+200)/900*1000 = 800 > 500
        let thresholds = MatchThresholds::new_with_all(Some(50));

        let result = evaluate_match_breakdown(by_endpoint, thresholds);
        assert!(result.is_ok());
        let report = result.unwrap();
        // Check order: first should be approximate since total > 0 and approx > limit
        assert_eq!(report.violations[0].metric, "approximate");
        assert_eq!(report.violations.len(), 1);
    }

    /// Test MCK-24_08: deterministic JSON output.
    #[test]
    fn mck_24_08_deterministic_json() {
        let mut by_endpoint = BTreeMap::new();
        by_endpoint.insert("endpoint1".to_string(), MatchTierCounts {
            exact: 50,
            endpoint: 30,
            fallback: 20,
            miss: 0,
        });

        let thresholds = MatchThresholds::new_with_all(Some(100));

        let result = evaluate_match_breakdown(by_endpoint, thresholds);
        assert!(result.is_ok());
        let report = result.unwrap();

        // Check deterministic JSON output (keys in order)
        let json_value = report.to_json();
        assert_eq!(json_value["total"], 100u64);
        assert_eq!(json_value["counts"]["exact"], 50u64);
    }
}
