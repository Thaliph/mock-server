//! LDT-25: the results of the ended runs in `/metrics`.

use std::sync::Arc;

use mimic_core::load::job::run_id;
use prometheus_client::encoding::text::encode;
use prometheus_client::registry::Registry;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::{LoadMetrics, Object, Test, Tests, parse};

/// `<8 hex of n>-0000-…`: a uid whose run id names `n`.
fn uid(n: usize) -> String {
    format!("{n:08x}-0000-4000-8000-000000000000")
}

const MINUTE_MS: u64 = 60 * 1000;

fn total(requests: u64) -> Value {
    json!({"requests": requests, "missed": 2, "statuses": {"2xx": requests - 4, "5xx": 1},
           "errors": {"timeout": 2}, "mimicErrors": {"overloaded": 1}, "rps": 7,
           "latencyMicros": {"p50": 1500, "p90": 2000, "p99": 250_000, "max": 300_000}})
}

/// A run that ended `ago_ms` before now.
fn ended(name: &str, n: usize, ago_ms: u64) -> Test {
    let end = OffsetDateTime::now_utc() - std::time::Duration::from_millis(ago_ms);
    let object: Object = serde_json::from_value(json!({
        "apiVersion": "mimic.platform.io/v1alpha1", "kind": "MimicLoadTest",
        "metadata": {"namespace": "shop", "name": name, "uid": uid(n),
                     "creationTimestamp": "2026-12-30T10:00:00Z"},
        "spec": {"deployment": "pay", "duration": "10s"},
        "status": {"phase": "Failed", "reason": "ThresholdExceeded",
                   "endTime": end.format(&Rfc3339).unwrap(),
                   "results": {"total": total(20), "endpoints": []}}}))
    .unwrap();
    parse(&object).unwrap()
}

fn scrape(tests: &Arc<Tests>) -> String {
    let mut registry = Registry::with_prefix("mimic");
    LoadMetrics::register(&mut registry, tests.clone());
    let mut text = String::new();
    encode(&mut text, &registry).unwrap();
    text
}

fn lines<'a>(text: &'a str, name: &str) -> Vec<&'a str> {
    let start = format!("{name}{{");
    text.lines().filter(|l| l.starts_with(&start)).collect()
}

#[test]
fn ldt_25_an_ended_run_has_its_final_results_as_series() {
    let tests = Arc::new(Tests::default());
    tests.apply(ended("load-1", 1, 1_000));
    let text = scrape(&tests);
    let run = r#"run_namespace="shop",deployment="pay",load_test="load-1",run="000000010000""#;
    let expected = [
        ("requests", r#"result="2xx""#, "16.0"),
        ("requests", r#"result="5xx""#, "1.0"),
        ("requests", r#"result="timeout""#, "2.0"),
        ("requests", r#"result="overloaded""#, "1.0"),
        ("requests", r#"result="missed""#, "2.0"),
        ("rps", r#"phase="Failed",reason="ThresholdExceeded""#, "7.0"),
        ("latency_seconds", r#"quantile="0.5""#, "0.0015"),
        ("latency_seconds", r#"quantile="0.99""#, "0.25"),
    ];
    for (name, own, value) in expected {
        let line = format!("mimic_load_run_{name}{{{run},{own}}} {value}\n");
        assert!(text.contains(&line), "no {name} with {own}");
    }
    assert_eq!(text.matches("mimic_load_run_").count(), 8 + 3 * 2 + 1);
}

#[test]
fn ldt_25_two_runs_with_one_name_are_two_series() {
    // The object was deleted and created again between two scrapes.
    let tests = Arc::new(Tests::default());
    tests.apply(ended("load-1", 1, 1_000));
    let first = scrape(&tests);
    tests.apply(ended("load-1", 2, 0));
    let second = scrape(&tests);
    let (a, b) = (
        lines(&first, "mimic_load_run_rps"),
        lines(&second, "mimic_load_run_rps"),
    );
    assert_eq!((a.len(), b.len()), (1, 1));
    assert!(a[0].contains(&run_id(&uid(1))) && b[0].contains(&run_id(&uid(2))));
}

#[test]
fn ldt_25_only_the_last_runs_that_ended_with_results_have_series() {
    let tests = Arc::new(Tests::default());
    let mut running = ended("running", 1, 0);
    running.status["phase"] = json!("Running");
    let mut bare = ended("bare", 2, 0);
    bare.status["results"] = Value::Null;
    let mut odd = ended("odd", 3, 0);
    odd.status["endTime"] = json!("yesterday");
    for test in [running, bare, odd, ended("old", 4, 10 * MINUTE_MS + 1_000)] {
        tests.apply(test);
    }
    let text = scrape(&tests);
    assert!(!text.contains("mimic_load_run_"), "a run has series");
    // The end of the 10 minutes, less the time of the test.
    tests.apply(ended("kept", 5, 10 * MINUTE_MS - 20_000));
    assert!(scrape(&tests).contains("load_test=\"kept\""));
    tests.remove("shop", "kept");

    // More runs than the limit: the last ones to end stay.
    for n in 0..69 {
        tests.apply(ended(&format!("load-{n:03}"), 100 + n, 1_000 * n as u64));
    }
    let text = scrape(&tests);
    let rps = lines(&text, "mimic_load_run_rps");
    assert_eq!(rps.len(), 64);
    let has = |n: usize| rps.iter().any(|l| l.contains(&format!("load-{n:03}\"")));
    assert!(has(0) && has(63) && !has(64));

    tests.remove("shop", "load-000");
    assert!(!scrape(&tests).contains("load-000\""));
}

#[test]
fn ldt_25_a_status_cannot_hold_a_place_or_add_reasons() {
    let at = |ahead_ms: u64| {
        let end = OffsetDateTime::now_utc() + std::time::Duration::from_millis(ahead_ms);
        json!(end.format(&Rfc3339).unwrap())
    };
    let tests = Arc::new(Tests::default());
    tests.apply(ended("honest", 1, 1_000));
    // Ends in the future would sort first and stay for ever.
    for n in 0..70 {
        let mut late = ended(&format!("late-{n}"), 100 + n, 0);
        late.status["endTime"] = at(2 * MINUTE_MS);
        tests.apply(late);
    }
    // The clock of another replica can be a little ahead.
    let mut ahead = ended("ahead", 2, 0);
    ahead.status["endTime"] = at(30_000);
    tests.apply(ahead);
    let mut odd = ended("odd", 3, 0);
    odd.status["reason"] = json!("Any text of a status");
    tests.apply(odd);
    let text = scrape(&tests);
    let rps = lines(&text, "mimic_load_run_rps");
    assert_eq!(rps.len(), 3);
    for name in ["honest", "ahead", "odd"] {
        let label = format!("load_test=\"{name}\"");
        assert!(rps.iter().any(|l| l.contains(&label)), "no {name}");
    }
    assert!(
        !text.contains("Any text"),
        "a text of the status is a label"
    );
    assert!(rps.iter().any(|l| l.contains("reason=\"other\"")));
}
