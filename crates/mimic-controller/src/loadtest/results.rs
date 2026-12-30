//! The results of the last runs as series of the controller (spec §9, LDT-25). A generator pod can
//! end before Prometheus reads it; the status of its `MimicLoadTest` holds the final results, so each
//! scrape reads them there.

use std::fmt::{Error, Result};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use mimic_core::load::job::run_id;
use mimic_core::load::summary::Row;
use prometheus_client::collector::Collector;
use prometheus_client::encoding::{DescriptorEncoder, EncodeMetric};
use prometheus_client::metrics::gauge::ConstGauge;
use prometheus_client::registry::Unit;
use serde::Deserialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::{Test, Tests};

/// How long the results of an ended run stay in the series: some scrapes at any usual interval.
pub const KEPT_MS: u64 = 10 * 60 * 1000;
/// The most runs in the series; the last ones to end stay.
pub const MAX_RUNS: usize = 64;

/// A clock of another replica can be ahead by this much; a later end is not an end.
const AHEAD_MS: u64 = 60 * 1000;
/// The reasons of a run that ended (spec §7.8). A status can hold any text, and a label must
/// have few values: another reason is `other`.
pub const REASONS: [&str; 18] = [
    "Busy",
    "ClusterBusy",
    "Completed",
    "Disabled",
    "Invalid",
    "IsolationViolation",
    "JobFailed",
    "ModeLeft",
    "NamespaceBusy",
    "NoEndpoints",
    "NoReport",
    "NoTargets",
    "NotMock",
    "Stopped",
    "StoreFull",
    "ThresholdExceeded",
    "TooManyPending",
    "Unverified",
];

#[derive(Debug)]
pub struct RunResults(pub Arc<Tests>);

struct Run {
    namespace: String,
    deployment: String,
    name: String,
    uid: String,
    phase: String,
    reason: &'static str,
    ended_ms: u64,
    total: Row,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The run of `test`, when it ended with results in the [`KEPT_MS`] before `now_ms`.
fn run(test: &Test, now_ms: u64) -> Option<Run> {
    if !test.ended() {
        return None;
    }
    let end = OffsetDateTime::parse(test.status.get("endTime")?.as_str()?, &Rfc3339).ok()?;
    let ended_ms = u64::try_from(end.unix_timestamp_nanos() / 1_000_000).ok()?;
    if now_ms.saturating_sub(ended_ms) >= KEPT_MS || ended_ms.saturating_sub(now_ms) > AHEAD_MS {
        return None;
    }
    let total = Row::deserialize(test.status.get("results")?.get("total")?).ok()?;
    Some(Run {
        namespace: test.namespace.clone(),
        deployment: test.deployment.clone(),
        name: test.name.clone(),
        uid: test.uid.clone(),
        phase: test.phase().to_string(),
        reason: REASONS
            .into_iter()
            .find(|known| *known == test.reason())
            .unwrap_or("other"),
        ended_ms,
        total,
    })
}

/// The runs of the series at `now_ms`, the last one to end first.
fn recent(tests: &Tests, now_ms: u64) -> Vec<Run> {
    let mut runs = tests.select(|test| run(test, now_ms));
    runs.sort_by(|a, b| (b.ended_ms, &b.uid).cmp(&(a.ended_ms, &a.uid)));
    runs.truncate(MAX_RUNS);
    runs
}

/// The requests of `row` by result, as the generator counts them, and the sends that it missed.
fn by_result(row: &Row) -> Vec<(&'static str, u64)> {
    let statuses = row.statuses.iter().map(|(class, n)| (class.as_str(), *n));
    let errors = row.errors.iter().map(|(kind, n)| (kind.as_str(), *n));
    let refusals = row.mimic_errors.iter().map(|(why, n)| (why.as_str(), *n));
    statuses
        .chain(errors)
        .chain(refusals)
        .chain([("missed", row.missed)])
        .collect()
}

/// One gauge family: for each run, its values with the labels that name each one.
fn family<const N: usize>(
    encoder: &mut DescriptorEncoder,
    (name, help, unit): (&str, &str, Option<&Unit>),
    runs: &[Run],
    values: impl Fn(&Run) -> Vec<([(&'static str, String); N], f64)>,
) -> Result {
    if runs.is_empty() {
        return Ok(());
    }
    let kind = ConstGauge::new(0.0).metric_type();
    let mut metric = encoder.encode_descriptor(name, help, unit, kind)?;
    for run in runs {
        for (own, value) in values(run) {
            let mut labels = vec![
                ("run_namespace", run.namespace.clone()),
                ("deployment", run.deployment.clone()),
                ("load_test", run.name.clone()),
                ("run", run_id(&run.uid)),
            ];
            labels.extend(own);
            ConstGauge::new(value).encode(metric.encode_family(&labels)?)?;
        }
    }
    Ok(())
}

impl RunResults {
    fn encode_at(&self, encoder: &mut DescriptorEncoder, now_ms: u64) -> Result {
        let runs = recent(&self.0, now_ms);
        family(
            encoder,
            (
                "load_run_requests",
                "Requests of a load test run that ended, by result, and the sends it missed",
                None,
            ),
            &runs,
            |run| {
                by_result(&run.total)
                    .into_iter()
                    .map(|(result, n)| ([("result", result.to_string())], n as f64))
                    .collect()
            },
        )?;
        family(
            encoder,
            (
                "load_run_rps",
                "Requests per second of a load test run that ended, with its end state",
                None,
            ),
            &runs,
            |run| {
                let labels = [
                    ("phase", run.phase.clone()),
                    ("reason", run.reason.to_string()),
                ];
                vec![(labels, run.total.rps as f64)]
            },
        )?;
        family(
            encoder,
            (
                "load_run_latency",
                "Latency of a load test run that ended",
                Some(&Unit::Seconds),
            ),
            &runs,
            |run| {
                let latency = &run.total.latency_micros;
                [("0.5", latency.p50), ("0.99", latency.p99)]
                    .map(|(q, micros)| ([("quantile", q.to_string())], micros as f64 / 1e6))
                    .to_vec()
            },
        )
    }
}

impl Collector for RunResults {
    fn encode(&self, mut encoder: DescriptorEncoder) -> std::result::Result<(), Error> {
        self.encode_at(&mut encoder, now_ms())
    }
}
