//! LDT-03, LDT-04 and LDT-05: schedule, results, validation, gate and the run's objects.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use serde_json::{Value, json};

use super::gate::{Gate, Target, gate, targets};
use super::histogram::Histogram;
use super::job::{JobInput, PolicyInput, job, job_name, network_policy};
use super::plan::{Endpoint, Plan};
use super::schedule::{
    ClosedBackoff, LoadModel, Pacer, Share, effective_rate, planned_rate, pods, sends_due, split,
    workers,
};
use super::summary::{Class, ErrorKind, PodResults, Stats, summary};
use super::validate::{Limits, Params, validate};
use crate::Mode;

/// Largest relative error of a bucket bound: 2^(1/16).
const STEP: f64 = 1.044_274_5;

mod schedule_tests {
    use super::*;

    #[test]
    fn ldt_03_open_model_ramps_then_holds_the_rate() {
        // Rate 100, rampUp 10 s, duration 20 s.
        let due = |t| sends_due(100, 10_000, 20_000, t);
        assert!(due(10_000).abs_diff(500) <= 1, "{}", due(10_000));
        assert!((due(20_000) - due(10_000)).abs_diff(1000) <= 1);
        assert_eq!(due(0), 0);
        // None after the duration.
        assert_eq!(due(25_000), due(20_000));
        assert_eq!(due(3_600_000), due(20_000));
        // Without ramp the rate is constant.
        assert_eq!(sends_due(100, 0, 20_000, 1_000), 100);
    }

    #[test]
    fn mon_12_planned_rate_ramps_holds_and_stops() {
        let at = |t| planned_rate(Some(100), 10_000, 20_000, t).expect("open model");
        assert_eq!(at(0), 0.0);
        assert_eq!(at(5_000), 50.0);
        assert_eq!(at(10_000), 100.0);
        assert_eq!(at(19_999), 100.0);
        assert_eq!(at(20_001), 0.0);
        assert_eq!(at(3_600_000), 0.0);
        // Without ramp the rate holds from the start.
        assert_eq!(planned_rate(Some(100), 0, 20_000, 0), Some(100.0));
    }

    #[test]
    fn mon_12_the_pods_of_a_run_plan_their_share_and_the_closed_model_none() {
        let shares = split(300, Some(1001), 100);
        let rates: Vec<_> = shares
            .iter()
            .map(|s| planned_rate(s.rate, 0, 10_000, 5_000))
            .collect();
        assert_eq!(rates, vec![Some(334.0), Some(334.0), Some(333.0)]);
        assert_eq!(planned_rate(None, 0, 10_000, 5_000), None);
        assert_eq!(split(300, None, 100)[0].rate, None);
    }

    #[test]
    fn ldt_03_a_pacer_sends_what_is_due_and_nothing_after_the_duration() {
        let mut p = Pacer::new(100, 10_000, 20_000, 1_000);
        let (mut first, mut second, mut late) = (0, 0, 0);
        for t in (10..=30_000u64).step_by(10) {
            let tick = p.tick(t, 0);
            assert_eq!(tick.missed, 0);
            match t {
                ..=10_000 => first += tick.send,
                10_001..=20_000 => second += tick.send,
                _ => late += tick.send,
            }
        }
        assert!(first.abs_diff(500) <= 1, "{first}");
        assert!(second.abs_diff(1000) <= 1, "{second}");
        assert_eq!(late, 0);
    }

    #[test]
    fn ldt_03_a_send_due_with_the_concurrency_in_flight_is_missed_not_delayed() {
        let mut p = Pacer::new(100, 0, 20_000, 2);
        // 100 sends due at 1 s, everything in flight: all missed.
        let t = p.tick(1_000, 2);
        assert_eq!((t.send, t.missed), (0, 100));
        // One slot free: one send, the rest missed.
        let t = p.tick(2_000, 1);
        assert_eq!((t.send, t.missed), (1, 99));
        // Nothing is carried over: with free slots only the new sends are due.
        let t = p.tick(2_010, 0);
        assert_eq!((t.send, t.missed), (1, 0));
    }

    #[test]
    fn ldt_03_closed_model_workers_rise_from_one_to_the_concurrency() {
        let w = |t| workers(10, 10_000, 60_000, t);
        assert_eq!(w(0), 1);
        assert_eq!(w(5_000), 5);
        assert_eq!(w(10_000), 10);
        assert_eq!(w(59_999), 10);
        assert_eq!(w(60_000), 0);
        assert_eq!(workers(10, 0, 60_000, 0), 10);
        assert_eq!(workers(1, 10_000, 60_000, 3_000), 1);
    }

    #[test]
    fn ldt_03_a_run_is_split_over_ceil_concurrency_over_pod_concurrency_pods() {
        assert_eq!(pods(300, 128), 3);
        assert_eq!(pods(128, 128), 1);
        assert_eq!(pods(129, 128), 2);
        let s = split(300, Some(1001), 128);
        let share = |c, r| Share {
            concurrency: c,
            rate: Some(r),
        };
        assert_eq!(s, [share(100, 334), share(100, 334), share(100, 333)]);
        let s = split(10, None, 4);
        assert_eq!(
            s.iter()
                .map(|s| (s.concurrency, s.rate))
                .collect::<Vec<_>>(),
            [(4, None), (3, None), (3, None)]
        );
    }
}

/// A deterministic stream (SplitMix64).
fn stream(mut state: u64) -> impl FnMut() -> u64 {
    move || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn histogram(values: &[u64]) -> Histogram {
    let mut h = Histogram::default();
    for v in values {
        h.record(*v);
    }
    h
}

fn endpoint(method: &str, template: &str) -> Endpoint {
    Endpoint {
        method: method.into(),
        port: 8080,
        template: template.into(),
        host: None,
        weight: 1,
        volatile: vec![],
        samples: vec![],
    }
}

fn plan2() -> Plan {
    Plan {
        credentials: vec![],
        endpoints: vec![endpoint("GET", "/a"), endpoint("POST", "/b/{b_id}")],
    }
}

mod results_tests {
    use super::*;
    use crate::load::summary::Thresholds;

    #[test]
    fn ldt_04_a_bucket_bound_is_at_most_4_4_percent_above_its_values() {
        let mut next = stream(1);
        let mut values: Vec<u64> = (0..=2_000).collect();
        values.extend((0..5_000).map(|_| 1 + next() % 300_000_000));
        values.extend((0..28).map(|i| 1u64 << i));
        for v in values {
            let b = Histogram::bucket(v);
            let bound = Histogram::bound(b);
            assert!(bound >= v, "value {v} above its bound {bound}");
            assert!(bound as f64 <= v.max(1) as f64 * STEP, "{v} -> {bound}");
        }
    }

    #[test]
    fn ldt_04_percentiles_of_100000_latencies_are_within_4_4_percent() {
        let mut next = stream(42);
        // Log-uniform between 10 µs and 10 s.
        let mut values: Vec<u64> = (0..100_000)
            .map(|_| {
                let x = (next() % 1_000_000) as f64 / 1_000_000.0;
                (10.0 * 1_000_000f64.powf(x)) as u64
            })
            .collect();
        let h = histogram(&values);
        values.sort_unstable();
        assert_eq!(h.count(), 100_000);
        for p in [50u64, 90, 99] {
            let exact = values[(p as usize * values.len()).div_ceil(100) - 1];
            let got = h.percentile(p);
            assert!(got >= exact, "p{p}: {got} < {exact}");
            assert!(got as f64 <= exact as f64 * STEP, "p{p}: {got} vs {exact}");
        }
        // `max` is the bound of the highest bucket.
        let top = *values.last().unwrap_or(&0);
        assert_eq!(h.max(), Histogram::bound(Histogram::bucket(top)));
        assert_eq!(Histogram::default().max(), 0);
        assert_eq!(Histogram::default().percentile(99), 0);
    }

    #[test]
    fn ldt_04_merging_is_commutative_associative_and_equals_the_union() {
        let mut next = stream(9);
        let mut set = |n: usize| -> Vec<u64> { (0..n).map(|_| next() % 5_000_000).collect() };
        let (a, b, c) = (set(300), set(500), set(7));
        let (ha, hb, hc) = (histogram(&a), histogram(&b), histogram(&c));
        let merged = |x: &Histogram, y: &Histogram| {
            let mut m = x.clone();
            m.merge(y);
            m
        };
        assert_eq!(merged(&ha, &hb), merged(&hb, &ha));
        assert_eq!(
            merged(&merged(&ha, &hb), &hc),
            merged(&ha, &merged(&hb, &hc))
        );
        let union: Vec<u64> = a.iter().chain(&b).chain(&c).copied().collect();
        assert_eq!(merged(&merged(&ha, &hb), &hc), histogram(&union));
    }

    fn pod(seed: u64) -> PodResults {
        let mut next = stream(seed);
        let mut r = PodResults {
            endpoints: vec![Stats::default(), Stats::default()],
        };
        for _ in 0..200 {
            let i = (next() % 2) as usize;
            match next() % 7 {
                0 => r.endpoints[i].error(ErrorKind::Timeout),
                1 => r.endpoints[i].missed(1 + next() % 3),
                _ => r.endpoints[i].response(200 + (next() % 4) as u16 * 100, 1 + next() % 90_000),
            }
        }
        r
    }

    #[test]
    fn ldt_04_the_summary_of_two_pods_is_the_summary_of_their_union() {
        let (a, b) = (pod(1), pod(2));
        let mut union = a.clone();
        union.merge(&b);
        let plan = plan2();
        assert_eq!(
            summary(&plan, &[a.clone(), b.clone()], 10_000),
            summary(&plan, &[union], 10_000)
        );
        assert_eq!(
            summary(&plan, &[a.clone(), b.clone()], 10_000),
            summary(&plan, &[b, a], 10_000)
        );
    }

    #[test]
    fn ldt_04_rps_is_requests_times_1000_over_elapsed_rounded() {
        let mut s = Stats::default();
        for _ in 0..7 {
            s.response(200, 100);
        }
        let pods = [PodResults {
            endpoints: vec![s, Stats::default()],
        }];
        let sum = summary(&plan2(), &pods, 2_000);
        assert_eq!(sum.total.requests, 7);
        assert_eq!(sum.total.rps, 4); // 3.5 rounds up
        assert_eq!(sum.endpoints[0].row.rps, 4);
        assert_eq!(sum.endpoints[1].row.rps, 0);
        assert_eq!(summary(&plan2(), &pods, 3_000).total.rps, 2); // 2.33
        assert_eq!(summary(&plan2(), &pods, 0).total.rps, 0);
    }

    #[test]
    fn ldt_04_statuses_and_errors_fall_in_the_listed_classes_only() {
        let mut s = Stats::default();
        for status in [200, 204, 301, 404, 503, 599] {
            s.response(status, 10);
        }
        // Not a final status: a protocol error, not a status.
        s.response(100, 10);
        s.response(600, 10);
        s.response(0, 10);
        assert_eq!(
            s.statuses,
            BTreeMap::from([
                (Class::C2xx, 2),
                (Class::C3xx, 1),
                (Class::C4xx, 1),
                (Class::C5xx, 2)
            ])
        );
        assert_eq!(s.errors, BTreeMap::from([(ErrorKind::Protocol, 3)]));
        assert_eq!(s.requests, 9);
        assert_eq!(s.latency.count(), 6);
        s.error(ErrorKind::Connect);
        s.missed(4);
        assert_eq!((s.requests, s.missed), (10, 4));
        let json = serde_json::to_value(&s).unwrap_or(Value::Null);
        let keys: Vec<&String> = json["statuses"]
            .as_object()
            .map_or(vec![], |m| m.keys().collect());
        assert_eq!(keys, ["2xx", "3xx", "4xx", "5xx"]);
        // A class outside the list is refused when read.
        let bad = json!({"requests": 1, "missed": 0, "statuses": {"6xx": 1}, "errors": {}, "latency": {}});
        assert!(serde_json::from_value::<Stats>(bad).is_err());
        let bad = json!({"requests": 1, "missed": 0, "statuses": {}, "errors": {"dns": 1}, "latency": {}});
        assert!(serde_json::from_value::<Stats>(bad).is_err());
    }

    /// The paths of `status.results` in the MimicLoadTest CRD, each with its type.
    /// `scripts/check-chart.sh` compares this file with the CRD.
    const RESULTS_KEYS: &str = include_str!("results_keys.txt");

    /// One line `<path> <type>` for each leaf of `value`; the items of a list have the path `<list>[]`.
    fn leaves(path: &str, value: &Value, out: &mut BTreeSet<String>) {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    leaves(&format!("{path}.{key}"), value, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    leaves(&format!("{path}[]"), item, out);
                }
            }
            Value::String(_) => {
                out.insert(format!("{path} string"));
            }
            Value::Number(n) if n.is_u64() => {
                out.insert(format!("{path} integer"));
            }
            _ => panic!("{path} is not a text or a whole number"),
        }
    }

    #[test]
    fn crv_04_the_summary_has_the_paths_of_results_keys_and_no_other() {
        let mut stats = Stats::default();
        for status in [200, 300, 400, 500] {
            stats.response(status, 10);
        }
        // A new kind does not compile here until the list has it.
        let kinds = [
            ErrorKind::Timeout,
            ErrorKind::Connect,
            ErrorKind::Reset,
            ErrorKind::Protocol,
            ErrorKind::Refused,
            ErrorKind::Unverified,
        ];
        for kind in kinds {
            match kind {
                ErrorKind::Timeout
                | ErrorKind::Connect
                | ErrorKind::Reset
                | ErrorKind::Protocol
                | ErrorKind::Refused
                | ErrorKind::Unverified => stats.error(kind),
            }
        }
        for reason in Reason::trusted_inbound() {
            stats.refusal(MimicError::new(reason).expect("an inbound refusal"));
        }
        let plan = Plan {
            endpoints: vec![endpoint("GET", "/a"); 64],
            ..plan2()
        };
        let pods = [PodResults {
            endpoints: vec![stats; 64],
        }];
        let results = serde_json::to_value(summary(&plan, &pods, 1_000)).expect("JSON");
        assert_eq!(results["endpoints"].as_array().map(Vec::len), Some(64));
        let mut got = BTreeSet::new();
        leaves("results", &results, &mut got);
        let want: BTreeSet<String> = RESULTS_KEYS.lines().map(str::to_string).collect();
        assert_eq!(got, want);
    }

    /// Every object key and string of a JSON value.
    fn words(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, v) in m {
                    out.push(k.clone());
                    words(v, out);
                }
            }
            Value::Array(a) => a.iter().for_each(|v| words(v, out)),
            Value::String(s) => out.push(s.clone()),
            _ => {}
        }
    }

    #[test]
    fn ldt_04_the_serialisation_is_deterministic_and_holds_names_and_numbers_only() {
        let pods = [pod(3), pod(4)];
        let sum = summary(&plan2(), &pods, 12_345);
        let a = serde_json::to_string(&sum).unwrap_or_default();
        let b = serde_json::to_string(&summary(&plan2(), &pods, 12_345)).unwrap_or_default();
        assert!(!a.is_empty());
        assert_eq!(a, b);
        let value: Value = serde_json::from_str(&a).unwrap_or(Value::Null);
        let mut seen = Vec::new();
        words(&value, &mut seen);
        let allowed = [
            "total",
            "endpoints",
            "method",
            "port",
            "template",
            "requests",
            "missed",
            "statuses",
            "errors",
            "rps",
            "latencyMicros",
            "p50",
            "p90",
            "p99",
            "max",
            "GET",
            "POST",
            "/a",
            "/b/{b_id}",
            "2xx",
            "3xx",
            "4xx",
            "5xx",
            "timeout",
            "connect",
            "reset",
            "protocol",
            "refused",
            "unverified",
            "offered",
            "useful2xx",
            "usefulRps",
            "refusals",
            "errorCount",
            "timedResponses",
        ];
        for w in &seen {
            assert!(allowed.contains(&w.as_str()), "unexpected {w:?}");
        }
        // Round trip.
        assert_eq!(
            serde_json::from_str::<crate::load::summary::Summary>(&a).ok(),
            Some(sum)
        );
    }
    use crate::load::summary::{EndpointRow, Latency, MimicError, Row, Summary};
    use crate::mesh::reason::Reason;

    // --- ADM-58: mimicErrors -------------------------------------------------------------

    fn key(reason: Reason) -> MimicError {
        MimicError::new(reason).expect("a trusted reason")
    }

    #[test]
    fn adm_58_mimic_error_keys_are_the_three_trusted_reasons_in_spec_order() {
        for r in Reason::ALL {
            assert_eq!(
                MimicError::new(r).is_some(),
                Reason::trusted_inbound().contains(&r),
                "{r:?}"
            );
        }
        let map = BTreeMap::from([
            (key(Reason::Overloaded), 1u64),
            (key(Reason::QueueTimeout), 2),
            (key(Reason::ConnectFailed), 3),
        ]);
        assert_eq!(
            serde_json::to_string(&map).unwrap_or_default(),
            r#"{"connect-failed":3,"overloaded":1,"queue-timeout":2}"#
        );
        assert_eq!(key(Reason::Overloaded).as_str(), "overloaded");
        assert_eq!(key(Reason::QueueTimeout).reason(), Reason::QueueTimeout);
    }

    /// The same responses and errors, the second with refusals too.
    fn twins() -> (Stats, Stats) {
        let mut plain = Stats::default();
        for status in [200, 503, 404] {
            plain.response(status, 1_000);
        }
        plain.error(ErrorKind::Timeout);
        plain.error(ErrorKind::Timeout);
        let mut refused = plain.clone();
        for (reason, n) in [
            (Reason::Overloaded, 4),
            (Reason::QueueTimeout, 1),
            (Reason::ConnectFailed, 2),
        ] {
            for _ in 0..n {
                refused.refusal(key(reason));
            }
        }
        (plain, refused)
    }

    fn sum_identity(requests: u64, value: &Value) {
        let total = |field: &str| -> u64 {
            value[field]
                .as_object()
                .map_or(0, |m| m.values().filter_map(Value::as_u64).sum())
        };
        assert_eq!(
            requests,
            total("statuses") + total("errors") + total("mimicErrors"),
            "{value}"
        );
    }

    #[test]
    fn adm_58_refusals_count_in_requests_and_mimic_errors_only() {
        let (plain, refused) = twins();
        assert_eq!(
            (&plain.statuses, &plain.errors, &plain.latency, plain.missed),
            (
                &refused.statuses,
                &refused.errors,
                &refused.latency,
                refused.missed
            )
        );
        assert_eq!(refused.requests, 12);
        let want = BTreeMap::from([
            (key(Reason::ConnectFailed), 2),
            (key(Reason::Overloaded), 4),
            (key(Reason::QueueTimeout), 1),
        ]);
        assert_eq!(refused.mimic_errors, want);
        let stats = serde_json::to_string(&refused).unwrap_or_default();
        let (errors, mimic, latency) = (
            stats.find("\"errors\"").unwrap_or(usize::MAX),
            stats.find("\"mimicErrors\"").unwrap_or(usize::MAX),
            stats.find("\"latency\"").unwrap_or(0),
        );
        assert!(errors < mimic && mimic < latency, "{stats}");
        sum_identity(
            refused.requests,
            &serde_json::from_str(&stats).unwrap_or(Value::Null),
        );

        let pods = [PodResults {
            endpoints: vec![refused, Stats::default()],
        }];
        let sum = summary(&plan2(), &pods, 2_000);
        assert_eq!(sum.total.mimic_errors, want);
        assert_eq!(sum.endpoints[0].row.mimic_errors, want);
        assert!(sum.endpoints[1].row.mimic_errors.is_empty());
        assert_eq!((sum.total.requests, sum.total.rps), (12, 6));
        let row = serde_json::to_string(&sum.total).unwrap_or_default();
        let (errors, mimic, rps) = (
            row.find("\"errors\"").unwrap_or(usize::MAX),
            row.find("\"mimicErrors\"").unwrap_or(usize::MAX),
            row.find("\"rps\"").unwrap_or(0),
        );
        assert!(errors < mimic && mimic < rps, "{row}");
        sum_identity(
            sum.total.requests,
            &serde_json::from_str(&row).unwrap_or(Value::Null),
        );
    }

    /// [`pod`] with refusals of a drawn reason too.
    fn pod_refusing(seed: u64) -> PodResults {
        let mut r = pod(seed);
        let mut next = stream(seed ^ 0x5A5A);
        let keys = Reason::trusted_inbound().map(key);
        for _ in 0..100 {
            let i = (next() % 2) as usize;
            r.endpoints[i].refusal(keys[(next() % 3) as usize]);
        }
        r
    }

    #[test]
    fn adm_58_merging_with_mimic_errors_is_commutative_and_associative() {
        let (a, b, c) = (pod_refusing(1), pod_refusing(2), pod_refusing(3));
        let merged = |x: &PodResults, y: &PodResults| {
            let mut m = x.clone();
            m.merge(y);
            m
        };
        let plan = plan2();
        let ab = merged(&a, &b);
        assert_eq!(
            summary(&plan, &[a.clone(), b.clone()], 10_000),
            summary(&plan, &[b.clone(), a.clone()], 10_000)
        );
        assert_eq!(
            summary(&plan, &[a.clone(), b.clone()], 10_000),
            summary(&plan, std::slice::from_ref(&ab), 10_000)
        );
        assert_eq!(merged(&ab, &c), merged(&a, &merged(&b, &c)));
        let both: u64 = a.endpoints[0].mimic_errors.values().sum::<u64>()
            + b.endpoints[0].mimic_errors.values().sum::<u64>();
        assert_eq!(ab.endpoints[0].mimic_errors.values().sum::<u64>(), both);
        let sum = summary(&plan, &[a, b, c], 10_000);
        for row in std::iter::once(&sum.total).chain(sum.endpoints.iter().map(|e| &e.row)) {
            assert!(!row.mimic_errors.is_empty());
            sum_identity(
                row.requests,
                &serde_json::to_value(row).unwrap_or(Value::Null),
            );
        }
    }

    /// The summary of an F11 run, as stored (`ui/tests/loadtests.rs`).
    const F11_SUMMARY: &str = r#"{"total":{"requests":30,"missed":1,"statuses":{"2xx":29,"5xx":1},"errors":{"timeout":2},"rps":15,"latencyMicros":{"p50":900,"p90":2000,"p99":5000,"max":9000}},"endpoints":[{"method":"GET","port":8080,"template":"/a","requests":30,"missed":1,"statuses":{"2xx":29,"5xx":1},"errors":{"timeout":2},"rps":15,"latencyMicros":{"p50":900,"p90":2000,"p99":5000,"max":9000}}]}"#;

    #[test]
    fn adm_58_without_refusals_the_f11_bytes_are_unchanged() {
        let read: Summary = serde_json::from_str(F11_SUMMARY).expect("an F11 summary");
        assert!(read.total.mimic_errors.is_empty());
        assert_eq!(
            serde_json::to_string(&read).unwrap_or_default(),
            F11_SUMMARY
        );
        let sum = summary(&plan2(), &[pod(3), pod(4)], 12_345);
        let text = serde_json::to_string(&sum).unwrap_or_default();
        assert!(
            !text.contains("mimicErrors"),
            "an empty mimicErrors written"
        );
        let stats = serde_json::to_string(&Stats::default()).unwrap_or_default();
        assert!(!stats.contains("mimicErrors"), "{stats}");
        assert_eq!(
            serde_json::from_str::<Stats>(&stats).ok(),
            Some(Stats::default())
        );
    }

    #[test]
    fn adm_58_unknown_keys_and_non_integer_values_are_refused() {
        let ok = r#"{"requests":1,"missed":0,"statuses":{},"errors":{},"mimicErrors":{"overloaded":1},"latency":{}}"#;
        assert!(serde_json::from_str::<Stats>(ok).is_ok());
        let total = |mimic: &str| {
            F11_SUMMARY.replacen(
                r#""rps":15"#,
                &format!(r#""mimicErrors":{mimic},"rps":15"#),
                1,
            )
        };
        assert!(serde_json::from_str::<Summary>(&total(r#"{"overloaded":1}"#)).is_ok());
        for mimic in [
            r#"{"breaker-open":1}"#,
            r#"{"Overloaded":1}"#,
            r#"{"queue_timeout":1}"#,
            r#"{"app-refused":1}"#,
            r#"{"":1}"#,
            r#"{"overloaded":-1}"#,
            r#"{"overloaded":1.5}"#,
            r#"{"overloaded":"1"}"#,
            r#"{"overloaded":null}"#,
            r#"{"overloaded":18446744073709551616}"#,
            r#"["overloaded"]"#,
            r#""overloaded""#,
            "1",
        ] {
            let stats = ok.replace(r#"{"overloaded":1}"#, mimic);
            let err = serde_json::from_str::<Stats>(&stats).err();
            assert!(err.is_some(), "{mimic} in Stats");
            assert!(
                !err.map(|e| e.to_string())
                    .unwrap_or_default()
                    .contains("breaker-open"),
                "the key in the message"
            );
            assert!(
                serde_json::from_str::<Summary>(&total(mimic)).is_err(),
                "{mimic} in Summary"
            );
        }
    }

    #[test]
    fn adm_58_sixty_four_rows_at_the_maximum_fit_in_192_kib() {
        let max = u64::MAX;
        let row = Row {
            requests: max,
            missed: max,
            statuses: [Class::C2xx, Class::C3xx, Class::C4xx, Class::C5xx]
                .into_iter()
                .map(|c| (c, max))
                .collect(),
            errors: [
                ErrorKind::Timeout,
                ErrorKind::Connect,
                ErrorKind::Reset,
                ErrorKind::Protocol,
                ErrorKind::Refused,
                ErrorKind::Unverified,
            ]
            .into_iter()
            .map(|k| (k, max))
            .collect(),
            mimic_errors: Reason::trusted_inbound().map(|r| (key(r), max)).into(),
            rps: max,
            latency_micros: Latency {
                p50: max,
                p90: max,
                p99: max,
                max,
            },
            offered: Some(max),
            useful_2xx: Some(max),
            useful_rps: Some(max),
            refusals: Some(max),
            error_count: Some(max),
            timed_responses: Some(max),
        };
        let s = Summary {
            total: row.clone(),
            endpoints: (0..64)
                .map(|_| EndpointRow {
                    method: "OPTIONS".into(),
                    port: 65535,
                    template: format!("/{}", "a".repeat(2047)),
                    row: row.clone(),
                })
                .collect(),
        };
        let len = serde_json::to_string(&s).unwrap_or_default().len();
        assert!(len > 170_000 && len <= 192 << 10, "{len}");
    }

    #[test]
    fn ldt_21_summary_separates_offered_useful_2xx_refusals_errors_and_timed_responses() {
        let mut s = Stats::default();
        s.response(200, 1_000);
        s.response(201, 2_000);
        s.response(404, 3_000);
        s.response(502, 4_000);
        s.error(ErrorKind::Timeout);
        s.error(ErrorKind::Refused);
        s.refusal(key(Reason::Overloaded));
        s.refusal(key(Reason::QueueTimeout));
        s.refusal(key(Reason::Overloaded));
        s.missed(5);

        let sum = summary(&plan2(), &[PodResults { endpoints: vec![s] }], 2_000);
        let row = &sum.total;
        assert_eq!(row.requests, 9, "total sent requests must equal 9");
        assert_eq!(row.missed, 5, "missed sends must equal 5");
        assert_eq!(
            row.offered,
            Some(14),
            "offered must equal requests + missed"
        );
        assert_eq!(
            row.useful_2xx,
            Some(2),
            "useful2xx must count 2xx responses only"
        );
        assert_eq!(
            row.useful_rps,
            Some(1),
            "usefulRps must be useful2xx * 1000 / elapsed_ms"
        );
        assert_eq!(
            row.refusals,
            Some(4),
            "refusals must sum mimicErrors and errors.refused"
        );
        assert_eq!(
            row.error_count,
            Some(2),
            "errorCount must sum non-refused errors and 5xx"
        );
        assert_eq!(
            row.timed_responses,
            Some(4),
            "timedResponses must count responses included in latencyMicros"
        );
        let json = serde_json::to_value(row).expect("Row serialises");
        assert_eq!(json["offered"], 14, "JSON must include offered");
        assert_eq!(json["useful2xx"], 2, "JSON must include useful2xx");
        assert_eq!(json["usefulRps"], 1, "JSON must include usefulRps");
        assert_eq!(json["refusals"], 4, "JSON must include refusals");
        assert_eq!(json["errorCount"], 2, "JSON must include errorCount");
        assert_eq!(
            json["timedResponses"], 4,
            "JSON must include timedResponses"
        );
    }

    #[test]
    fn ldt_21_thresholds_fail_when_refusal_or_error_ratio_exceeds_limit() {
        // 80% refusals (8 of 10) vs 1% threshold -> breach.
        let mut s80 = Stats::default();
        for _ in 0..2 {
            s80.response(200, 500);
        }
        for _ in 0..8 {
            s80.refusal(key(Reason::Overloaded));
        }
        let r80 = summary(
            &plan2(),
            &[PodResults {
                endpoints: vec![s80],
            }],
            1_000,
        )
        .total;
        let t1 = Thresholds {
            max_refusal_percent: Some(1),
            max_error_percent: None,
        };
        let breach = t1.check(&r80).expect("80% refusals must breach 1% limit");
        assert_eq!(
            breach.field, "spec.thresholds.maxRefusalPercent",
            "breach must name maxRefusalPercent"
        );
        assert_eq!(breach.count, 8, "breach count must equal 8 refusals");
        assert_eq!(breach.total, 10, "breach total must equal 10 sent requests");
        assert!(
            breach.message().contains("8/10"),
            "breach message must include counts: {}",
            breach.message()
        );

        // Exact boundary: 1 of 100 vs 1% -> pass; 1 of 1000 vs 0% -> breach.
        let mut s1 = Stats::default();
        for _ in 0..99 {
            s1.response(200, 500);
        }
        s1.refusal(key(Reason::QueueTimeout));
        let r1 = summary(
            &plan2(),
            &[PodResults {
                endpoints: vec![s1],
            }],
            1_000,
        )
        .total;
        assert!(
            t1.check(&r1).is_none(),
            "1/100 refusals must pass 1% threshold"
        );
        let t0 = Thresholds {
            max_refusal_percent: Some(0),
            max_error_percent: None,
        };
        let mut s_tiny = Stats::default();
        for _ in 0..999 {
            s_tiny.response(200, 500);
        }
        s_tiny.error(ErrorKind::Refused);
        let r_tiny = summary(
            &plan2(),
            &[PodResults {
                endpoints: vec![s_tiny],
            }],
            1_000,
        )
        .total;
        assert!(
            t0.check(&r_tiny).is_some(),
            "1/1000 refusal must breach 0% threshold"
        );

        // Error threshold counts 5xx + non-refused errors.
        let mut s_err = Stats::default();
        for _ in 0..98 {
            s_err.response(200, 500);
        }
        s_err.response(503, 500);
        s_err.error(ErrorKind::Timeout);
        let r_err = summary(
            &plan2(),
            &[PodResults {
                endpoints: vec![s_err],
            }],
            1_000,
        )
        .total;
        let te = Thresholds {
            max_refusal_percent: None,
            max_error_percent: Some(1),
        };
        let ebreach = te.check(&r_err).expect("2/100 errors must breach 1% limit");
        assert_eq!(
            ebreach.field, "spec.thresholds.maxErrorPercent",
            "breach must name maxErrorPercent"
        );

        // Zero sent requests must not trigger a breach.
        let empty = summary(
            &plan2(),
            &[PodResults {
                endpoints: vec![Stats::default()],
            }],
            1_000,
        )
        .total;
        assert!(
            t0.check(&empty).is_none(),
            "zero sent requests must never breach a threshold"
        );
    }
}

fn limits() -> Limits {
    Limits {
        max_concurrency: 256,
        max_rate: 2000,
        max_duration_ms: 30 * 60_000,
        pod_concurrency: 128,
    }
}

fn params() -> Params {
    Params {
        model: LoadModel::Open,
        concurrency: 10,
        rate: Some(200),
        duration_ms: 300_000,
        ramp_up_ms: 30_000,
        timeout_ms: 10_000,
        max_refusal_percent: None,
        max_error_percent: None,
        max_approximate_percent: None,
        max_fallback_percent: None,
        max_consecutive_refusals: None,
    }
}

fn slice(items: Value) -> k8s_openapi::api::discovery::v1::EndpointSlice {
    serde_json::from_value(json!({
        "apiVersion": "discovery.k8s.io/v1",
        "kind": "EndpointSlice",
        "metadata": {"name": "s", "namespace": "ns"},
        "addressType": "IPv4",
        "endpoints": items,
    }))
    .expect("a slice")
}

fn ep(pod: &str, ip: &str, ready: Option<bool>) -> Value {
    let mut e = json!({
        "addresses": [ip],
        "targetRef": {"kind": "Pod", "name": pod, "namespace": "ns"},
    });
    if let Some(r) = ready {
        e["conditions"] = json!({"ready": r});
    }
    e
}

fn target(pod: &str, ip: &str) -> Target {
    Target {
        pod: pod.into(),
        ip: ip.parse::<IpAddr>().expect("an ip"),
    }
}

mod validation_tests {
    use super::*;

    #[test]
    fn ldt_05_a_value_above_its_limit_is_invalid_with_the_field_name() {
        assert_eq!(validate(&params(), &limits()), Ok(()));
        let bad = |p: Params| validate(&p, &limits()).err();
        let field = |p: Params| bad(p).map(|e| e.field);
        assert_eq!(
            field(Params {
                concurrency: 257,
                ..params()
            }),
            Some("spec.concurrency")
        );
        assert_eq!(
            field(Params {
                rate: Some(2001),
                ..params()
            }),
            Some("spec.rate")
        );
        assert_eq!(
            field(Params {
                duration_ms: 30 * 60_000 + 1,
                ..params()
            }),
            Some("spec.duration")
        );
        assert_eq!(
            field(Params {
                ramp_up_ms: 300_001,
                ..params()
            }),
            Some("spec.rampUp")
        );
        assert_eq!(
            field(Params {
                timeout_ms: 60_001,
                ..params()
            }),
            Some("spec.timeout")
        );
        // The message names the field and the limit.
        let e = bad(Params {
            rate: Some(2001),
            ..params()
        })
        .expect("invalid");
        assert!(e.message.contains("spec.rate") && e.message.contains("MIMIC_LOAD_MAX_RATE"));
        // The CRD floors.
        assert_eq!(
            field(Params {
                concurrency: 0,
                ..params()
            }),
            Some("spec.concurrency")
        );
        assert_eq!(
            field(Params {
                rate: Some(0),
                ..params()
            }),
            Some("spec.rate")
        );
        assert_eq!(
            field(Params {
                duration_ms: 9_999,
                ramp_up_ms: 0,
                ..params()
            }),
            Some("spec.duration")
        );
        assert_eq!(
            field(Params {
                timeout_ms: 99,
                ..params()
            }),
            Some("spec.timeout")
        );
        // The edges are valid; the closed model has no rate.
        let edge = Params {
            model: LoadModel::Open,
            concurrency: 256,
            rate: Some(2000),
            duration_ms: 30 * 60_000,
            ramp_up_ms: 30 * 60_000,
            timeout_ms: 100,
            max_refusal_percent: None,
            max_error_percent: None,
            max_consecutive_refusals: None,
            max_approximate_percent: None,
            max_fallback_percent: None,
        };
        assert_eq!(validate(&edge, &limits()), Ok(()));
        assert_eq!(
            validate(
                &Params {
                    model: LoadModel::Closed,
                    rate: None,
                    ..params()
                },
                &limits()
            ),
            Ok(())
        );
    }
}

mod gate_tests {
    use super::*;

    const NOW: u64 = 1_700_000_000_000;
    const WINDOW: u64 = 300_000;

    fn pulls(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn two() -> Vec<Target> {
        vec![
            target("a-6d4c8f9b7-xxxxx", "10.0.0.1"),
            target("a-6d4c8f9b7-zzzzz", "10.0.0.2"),
        ]
    }

    #[test]
    fn ldt_05_the_gate_opens_only_in_mock_with_every_target_pulling_mock() {
        let fresh = format!("mock {}", NOW - 1_000);
        let ok = pulls(&[("a-6d4c8f9b7-xxxxx", &fresh), ("a-6d4c8f9b7-zzzzz", &fresh)]);
        assert_eq!(gate(Mode::Mock, &two(), &ok, NOW, WINDOW), Gate::Open);
        // Effective mode discovery.
        assert_eq!(
            gate(Mode::Discovery, &two(), &ok, NOW, WINDOW),
            Gate::WaitingForMock
        );
        // No target.
        assert_eq!(
            gate(Mode::Mock, &[], &ok, NOW, WINDOW),
            Gate::WaitingForTargets
        );
        // A pod still in discovery.
        let d = format!("discovery {}", NOW - 1_000);
        let one_discovery = pulls(&[("a-6d4c8f9b7-xxxxx", &fresh), ("a-6d4c8f9b7-zzzzz", &d)]);
        assert_eq!(
            gate(Mode::Mock, &two(), &one_discovery, NOW, WINDOW),
            Gate::WaitingForMock
        );
        // An expired field.
        let old = format!("mock {}", NOW - WINDOW - 1);
        let expired = pulls(&[("a-6d4c8f9b7-xxxxx", &fresh), ("a-6d4c8f9b7-zzzzz", &old)]);
        assert_eq!(
            gate(Mode::Mock, &two(), &expired, NOW, WINDOW),
            Gate::WaitingForMock
        );
        // On the edge of the window it still counts.
        let edge = format!("mock {}", NOW - WINDOW);
        let at_edge = pulls(&[("a-6d4c8f9b7-xxxxx", &fresh), ("a-6d4c8f9b7-zzzzz", &edge)]);
        assert_eq!(gate(Mode::Mock, &two(), &at_edge, NOW, WINDOW), Gate::Open);
        // 3-token entry with valid pod UID opens the gate (#966).
        let with_uid = format!("mock {} uid-pod-1", NOW - 1_000);
        let uid_ok = pulls(&[
            ("a-6d4c8f9b7-xxxxx", &with_uid),
            ("a-6d4c8f9b7-zzzzz", &fresh),
        ]);
        assert_eq!(
            gate(Mode::Mock, &two(), &uid_ok, NOW, WINDOW),
            Gate::Open,
            "3-token mock pull with valid pod UID must open the gate"
        );
        // Invalid UID (> 128 bytes or extra whitespace token) keeps the gate waiting.
        let long_uid = format!("mock {} {}", NOW - 1_000, "x".repeat(129));
        let bad_uid = pulls(&[
            ("a-6d4c8f9b7-xxxxx", &long_uid),
            ("a-6d4c8f9b7-zzzzz", &fresh),
        ]);
        assert_eq!(
            gate(Mode::Mock, &two(), &bad_uid, NOW, WINDOW),
            Gate::WaitingForMock,
            "overlong pod UID in :pulls must be rejected"
        );
        let spaced_uid = format!("mock {} a b", NOW - 1_000);
        let extra_tok = pulls(&[
            ("a-6d4c8f9b7-xxxxx", &spaced_uid),
            ("a-6d4c8f9b7-zzzzz", &fresh),
        ]);
        assert_eq!(
            gate(Mode::Mock, &two(), &extra_tok, NOW, WINDOW),
            Gate::WaitingForMock,
            "extra whitespace token in :pulls must be rejected"
        );
        // No field at all, and a field that does not parse.
        let missing = pulls(&[("a-6d4c8f9b7-xxxxx", &fresh)]);
        assert_eq!(
            gate(Mode::Mock, &two(), &missing, NOW, WINDOW),
            Gate::WaitingForMock
        );
        let junk = pulls(&[("a-6d4c8f9b7-xxxxx", &fresh), ("a-6d4c8f9b7-zzzzz", "mock")]);
        assert_eq!(
            gate(Mode::Mock, &two(), &junk, NOW, WINDOW),
            Gate::WaitingForMock
        );
        // A pod that is not a target does not matter.
        let extra = pulls(&[
            ("a-6d4c8f9b7-xxxxx", &fresh),
            ("a-6d4c8f9b7-zzzzz", &fresh),
            ("a-6d4c8f9b7-ggggg", &d),
        ]);
        assert_eq!(gate(Mode::Mock, &two(), &extra, NOW, WINDOW), Gate::Open);
    }

    #[test]
    fn ldt_05_a_pulls_timestamp_in_the_future_beyond_the_skew_is_stale() {
        let at = |ms: u64| {
            let f = format!("mock {ms}");
            pulls(&[("a-6d4c8f9b7-xxxxx", &f), ("a-6d4c8f9b7-zzzzz", &f)])
        };
        // Within 60 s of skew it counts, beyond it does not.
        assert_eq!(
            gate(Mode::Mock, &two(), &at(NOW + 60_000), NOW, WINDOW),
            Gate::Open
        );
        assert_eq!(
            gate(Mode::Mock, &two(), &at(NOW + 60_001), NOW, WINDOW),
            Gate::WaitingForMock
        );
        assert_eq!(
            gate(Mode::Mock, &two(), &at(u64::MAX), NOW, WINDOW),
            Gate::WaitingForMock
        );
    }

    #[test]
    fn ldt_03_a_rate_below_the_pod_count_is_invalid_naming_the_rate() {
        // 256 over 128 per pod: 2 pods.
        let p = |rate| Params {
            concurrency: 256,
            rate: Some(rate),
            ..params()
        };
        let bad = validate(&p(1), &limits()).err();
        assert_eq!(bad.as_ref().map(|i| i.field), Some("spec.rate"));
        assert!(bad.is_some_and(|i| i.message.contains("pods")));
        assert_eq!(validate(&p(2), &limits()), Ok(()));
        // Every pod then gets at least 1 and the total is exact.
        let s = split(256, Some(2), 128);
        assert!(s.iter().all(|s| s.rate.is_some_and(|r| r >= 1)));
        assert_eq!(s.iter().filter_map(|s| s.rate).sum::<u64>(), 2);
        // Closed model has no such rule.
        let closed = Params {
            model: LoadModel::Closed,
            rate: None,
            ..p(1)
        };
        assert_eq!(validate(&closed, &limits()), Ok(()));
    }

    #[test]
    fn ldt_05_targets_are_ready_pods_of_the_deployment_one_per_pod() {
        let slices = [
            slice(json!([
                ep("a-6d4c8f9b7-zzzzz", "10.0.0.2", Some(true)),
                ep("a-6d4c8f9b7-xxxxx", "10.0.0.1", None),
                // Another deployment whose name starts with `a-`.
                ep("a-b-6d4c8f9b7-xxxxx", "10.0.0.9", Some(true)),
                // Not ready.
                ep("a-6d4c8f9b7-ggggg", "10.0.0.3", Some(false)),
                // Not a pod.
                {"addresses": ["10.0.0.4"], "targetRef": {"kind": "Node", "name": "a-6d4c8f9b7-hhhhh"}},
                {"addresses": ["10.0.0.5"]},
            ])),
            // The same pod behind another Service, and a second address of a pod.
            slice(json!([
                ep("a-6d4c8f9b7-xxxxx", "10.0.0.1", Some(true)),
                {"addresses": ["10.0.0.6", "10.0.0.7"], "targetRef": {"kind": "Pod", "name": "a-6d4c8f9b7-jjjjj"}},
            ])),
        ];
        assert_eq!(
            targets(&slices, "a"),
            [
                target("a-6d4c8f9b7-jjjjj", "10.0.0.6"),
                target("a-6d4c8f9b7-xxxxx", "10.0.0.1"),
                target("a-6d4c8f9b7-zzzzz", "10.0.0.2"),
            ]
        );
        assert_eq!(
            targets(&slices, "a-b"),
            [target("a-b-6d4c8f9b7-xxxxx", "10.0.0.9")]
        );
        assert!(targets(&[], "a").is_empty());
    }
}

const UID: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

fn resources() -> Value {
    json!({"requests": {"cpu": "500m", "memory": "128Mi"}, "limits": {"cpu": "2", "memory": "256Mi"}})
}

fn input<'a>(resources: &'a Value, secret: Option<&'a str>) -> JobInput<'a> {
    JobInput {
        namespace: "shop",
        name: "load-1",
        uid: UID,
        deployment: "payment",
        concurrency: 300,
        duration_ms: 300_000,
        pod_concurrency: 128,
        start_timeout_ms: 300_000,
        report_interval_ms: 5_000,
        max_plan: 8 << 20,
        image: "ghcr.io/thaliph/mimic@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        resources,
        controller_url: "https://mimic-controller.mimic-system.svc:8444",
        controller_ca: "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        secret_name: secret,
    }
}

fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The checks of the Job `ValidatingAdmissionPolicy` of §11, in Rust (the policy itself is
/// installed by the chart, LDT-17).
fn job_admitted(job: &Value, image: &str) -> Result<(), String> {
    let pod = &job["spec"]["template"]["spec"];
    let label = |v: &Value, k: &str| v["metadata"]["labels"][k].as_str().map(str::to_string);
    for l in [
        "app.kubernetes.io/managed-by",
        "mimic.platform.io/load-test",
    ] {
        label(job, l).ok_or(format!("job label {l}"))?;
        label(&job["spec"]["template"], l).ok_or(format!("pod label {l}"))?;
    }
    if label(&job["spec"]["template"], "mimic.platform.io/inject").as_deref() != Some("disabled") {
        return Err("inject label".into());
    }
    let containers = pod["containers"].as_array().ok_or("containers")?;
    if containers.len() != 1 {
        return Err("one container".into());
    }
    for forbidden in [
        "initContainers",
        "ephemeralContainers",
        "nodeName",
        "tolerations",
        "hostAliases",
        "hostNetwork",
        "hostPID",
        "hostIPC",
        "hostUsers",
        "shareProcessNamespace",
    ] {
        if !pod[forbidden].is_null() && pod[forbidden] != json!(false) {
            return Err(format!("forbidden {forbidden}"));
        }
    }
    let c = &containers[0];
    if c["image"] != image
        || c["command"] != json!(["/usr/local/bin/mimic-load"])
        || !c["args"].is_null()
        || !c["envFrom"].is_null()
    {
        return Err("image, command or args".into());
    }
    let allowed = [
        "MIMIC_LOAD_RUN",
        "MIMIC_LOAD_DEPLOYMENT",
        "MIMIC_CONTROLLER_URL",
        "MIMIC_CONTROLLER_CA",
        "MIMIC_LOAD_TOKEN_FILE",
        "MIMIC_LOAD_CREDENTIALS_DIR",
        "MIMIC_LOAD_REPORT_INTERVAL",
        "MIMIC_LOAD_MAX_PLAN",
    ];
    for e in c["env"].as_array().ok_or("env")? {
        let name = e["name"].as_str().unwrap_or_default();
        if !allowed.contains(&name) || !e["value"].is_string() || !e["valueFrom"].is_null() {
            return Err(format!("env {name}"));
        }
    }
    if pod["automountServiceAccountToken"] != json!(false)
        || pod["serviceAccountName"] != json!("default")
    {
        return Err("service account".into());
    }
    // The UID reads the credentials through the pod's fsGroup and the Secret's mode (#414).
    if pod["securityContext"]["fsGroup"] != json!(65532) {
        return Err("fsGroup must be 65532".into());
    }
    let sc = &c["securityContext"];
    if sc["runAsNonRoot"] != json!(true)
        || sc["runAsUser"] != json!(65532)
        || sc["allowPrivilegeEscalation"] != json!(false)
        || sc["readOnlyRootFilesystem"] != json!(true)
        || sc["capabilities"] != json!({"drop": ["ALL"]})
        || sc["privileged"] == json!(true)
        || pod["securityContext"]["seccompProfile"]["type"] != json!("RuntimeDefault")
    {
        return Err("security context".into());
    }
    let mut secrets = 0;
    for v in pod["volumes"].as_array().ok_or("volumes")? {
        if let Some(p) = v["projected"].as_object() {
            let sources = p["sources"].as_array().ok_or("sources")?;
            let [src] = sources.as_slice() else {
                return Err("one source".into());
            };
            let t = &src["serviceAccountToken"];
            if t["audience"] != json!("mimic.platform.io/load")
                || t["expirationSeconds"].as_u64().is_none_or(|s| s > 600)
            {
                return Err("token".into());
            }
        } else if v["secret"].is_object() {
            secrets += 1;
            if v["secret"]["defaultMode"] != json!(0o440) {
                return Err("defaultMode must be 0440".into());
            }
            let m = c["volumeMounts"]
                .as_array()
                .ok_or("mounts")?
                .iter()
                .find(|m| m["name"] == v["name"]);
            if m.is_none_or(|m| {
                m["mountPath"] != json!("/mimic/credentials") || m["readOnly"] != json!(true)
            }) {
                return Err("secret mount".into());
            }
        } else {
            return Err("volume kind".into());
        }
    }
    if secrets > 1 {
        return Err("secret volumes".into());
    }
    let annotated = job["metadata"]["annotations"]["mimic.platform.io/credentials-secret"].as_str();
    let volume = pod["volumes"]
        .as_array()
        .and_then(|vs| vs.iter().find(|v| v["secret"].is_object()))
        .map(|v| v["secret"]["secretName"].as_str());
    if annotated != volume.flatten() {
        return Err("credentials secret: the volume and the annotation differ".into());
    }
    Ok(())
}

fn env_of(job: &Value) -> BTreeMap<String, String> {
    job["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|e| {
                    (
                        e["name"].as_str().unwrap_or_default().to_string(),
                        e["value"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

mod object_tests {
    use super::*;

    #[test]
    fn mon_03_the_generator_declares_the_named_admin_port() {
        let r = resources();
        let j = job(&input(&r, None));
        assert_eq!(
            j["spec"]["template"]["spec"]["containers"][0]["ports"],
            json!([{"name": "mimic-admin", "containerPort": 15100, "protocol": "TCP"}])
        );
    }

    #[test]
    fn ldt_05_the_job_for_concurrency_300_has_the_shape_of_the_spec() {
        let r = resources();
        let j = job(&input(&r, None));
        assert_eq!(j["apiVersion"], "batch/v1");
        assert_eq!(j["kind"], "Job");
        assert_eq!(job_name(UID), "mimic-load-7c9e66797425");
        assert_eq!(j["metadata"]["name"], "mimic-load-7c9e66797425");
        assert_eq!(j["metadata"]["namespace"], "shop");
        let s = &j["spec"];
        assert_eq!(s["completionMode"], "Indexed");
        assert_eq!(s["parallelism"], 3);
        assert_eq!(s["completions"], 3);
        assert_eq!(s["backoffLimit"], 0);
        // duration + MIMIC_LOAD_START_TIMEOUT + 60 s.
        assert_eq!(s["activeDeadlineSeconds"], 300 + 300 + 60);
        assert_eq!(s["ttlSecondsAfterFinished"], 3600);
        let owner = &j["metadata"]["ownerReferences"][0];
        assert_eq!(owner["apiVersion"], "mimic.platform.io/v1alpha1");
        assert_eq!(owner["kind"], "MimicLoadTest");
        assert_eq!(owner["name"], "load-1");
        assert_eq!(owner["uid"], UID);
        assert_eq!(owner["blockOwnerDeletion"], false);
        assert_eq!(
            j["metadata"]["labels"]["mimic.platform.io/load-test"],
            "load-1"
        );
        assert_eq!(
            j["metadata"]["labels"]["app.kubernetes.io/managed-by"],
            "mimic"
        );
        let t = &s["template"];
        assert_eq!(
            t["metadata"]["labels"]["mimic.platform.io/inject"],
            "disabled"
        );
        assert_eq!(
            t["metadata"]["labels"]["mimic.platform.io/load-test"],
            "load-1"
        );
        // LDT-25: the identity of the run, the same as in the name of the Job.
        assert_eq!(
            t["metadata"]["labels"]["mimic.platform.io/load-run"],
            "7c9e66797425"
        );
        assert_eq!(t["spec"]["restartPolicy"], "Never");
        assert_eq!(t["spec"]["automountServiceAccountToken"], false);
        let c = &t["spec"]["containers"][0];
        assert_eq!(c["name"], "mimic-load");
        assert_eq!(c["resources"], r);
        assert_eq!(c["securityContext"]["runAsUser"], 65532);
        // The projected token, and no secret volume without credentials.
        let volumes = t["spec"]["volumes"].as_array().expect("volumes");
        assert_eq!(volumes.len(), 1);
        assert_eq!(
            volumes[0]["projected"]["sources"][0]["serviceAccountToken"]["audience"],
            "mimic.platform.io/load"
        );
        assert_eq!(
            volumes[0]["projected"]["sources"][0]["serviceAccountToken"]["expirationSeconds"],
            600
        );
        // Literal env of §10.6 names.
        let env = env_of(&j);
        assert_eq!(env["MIMIC_LOAD_RUN"], format!("shop/load-1/{UID}"));
        assert_eq!(env["MIMIC_LOAD_DEPLOYMENT"], "payment");
        assert_eq!(
            env["MIMIC_CONTROLLER_URL"],
            "https://mimic-controller.mimic-system.svc:8444"
        );
        assert!(env["MIMIC_CONTROLLER_CA"].starts_with("-----BEGIN CERTIFICATE-----"));
        assert_eq!(
            env["MIMIC_LOAD_TOKEN_FILE"],
            "/var/run/secrets/mimic.platform.io/load-token"
        );
        assert_eq!(env["MIMIC_LOAD_REPORT_INTERVAL"], "5s");
        assert_eq!(env["MIMIC_LOAD_MAX_PLAN"], (8 << 20).to_string());
        assert!(!env.contains_key("MIMIC_LOAD_CREDENTIALS_DIR"));
        assert!(
            j["metadata"]["annotations"].is_null(),
            "no credentials, no annotation"
        );
        assert_eq!(job_admitted(&j, input(&r, None).image), Ok(()));
        // Same input, same object.
        assert_eq!(j, job(&input(&r, None)));
    }

    #[test]
    fn ldt_05_the_secret_volume_exists_only_with_credentials() {
        let r = resources();
        let j = job(&input(&r, Some("payment-load")));
        let pod = &j["spec"]["template"]["spec"];
        let secret = pod["volumes"]
            .as_array()
            .expect("volumes")
            .iter()
            .find(|v| v["secret"].is_object())
            .expect("a secret volume");
        assert_eq!(secret["secret"]["secretName"], "payment-load");
        assert_eq!(secret["secret"]["optional"], false);
        // The key must be readable by the non-root UID through fsGroup (#414).
        assert_eq!(secret["secret"]["defaultMode"], 0o440);
        assert_eq!(pod["securityContext"]["fsGroup"], 65532);
        assert_eq!(
            pod["securityContext"]["fsGroupChangePolicy"],
            "OnRootMismatch"
        );
        let mount = pod["containers"][0]["volumeMounts"]
            .as_array()
            .expect("mounts")
            .iter()
            .find(|m| m["name"] == secret["name"])
            .expect("a mount");
        assert_eq!(mount["mountPath"], "/mimic/credentials");
        assert_eq!(mount["readOnly"], true);
        assert_eq!(
            env_of(&j)["MIMIC_LOAD_CREDENTIALS_DIR"],
            "/mimic/credentials"
        );
        // The policy ties the volume to this annotation (spec §11, LDT-17).
        assert_eq!(
            j["metadata"]["annotations"]["mimic.platform.io/credentials-secret"],
            "payment-load"
        );
        assert_eq!(job_admitted(&j, input(&r, None).image), Ok(()));
    }

    #[test]
    fn ldt_05_the_pod_count_follows_the_concurrency_and_the_deadline_the_durations() {
        let r = resources();
        let mut i = input(&r, None);
        i.concurrency = 128;
        i.duration_ms = 10_500;
        i.start_timeout_ms = 5_000;
        let j = job(&i);
        assert_eq!(j["spec"]["parallelism"], 1);
        assert_eq!(j["spec"]["completions"], 1);
        // 10.5 s rounds up.
        assert_eq!(j["spec"]["activeDeadlineSeconds"], 11 + 5 + 60);
        i.report_interval_ms = 1_500;
        assert_eq!(env_of(&job(&i))["MIMIC_LOAD_REPORT_INTERVAL"], "1500ms");
    }

    #[test]
    fn ldt_05_the_admission_policy_refuses_what_the_spec_forbids() {
        let r = resources();
        let image = input(&r, None).image;
        let ok = job(&input(&r, Some("s")));
        let with = |path: &str, v: Value| {
            let mut j = ok.clone();
            let (parent, key) = path.rsplit_once('/').expect("a pointer");
            let slot = j
                .pointer_mut(parent)
                .and_then(Value::as_object_mut)
                .expect("a parent object");
            slot.insert(key.to_string(), v);
            j
        };
        let p = "/spec/template/spec";
        assert!(
            job_admitted(
                &with("/spec/template/spec/containers/0/image", json!("x:latest")),
                image
            )
            .is_err()
        );
        assert!(
            job_admitted(
                &with(&format!("{p}/automountServiceAccountToken"), json!(true)),
                image
            )
            .is_err()
        );
        let with_secret = job(&input(&r, Some("payment-load")));
        assert_eq!(job_admitted(&with_secret, image), Ok(()));
        let mut other = with_secret.clone();
        other["metadata"]["annotations"]["mimic.platform.io/credentials-secret"] = json!("other");
        assert!(
            job_admitted(&other, image).is_err(),
            "a Secret the annotation does not name"
        );
        assert!(
            job_admitted(
                &with(&format!("{p}/containers/0/args"), json!(["--x"])),
                image
            )
            .is_err()
        );
        assert!(
            job_admitted(
                &with(
                    &format!("{p}/volumes/0/projected/sources/0/serviceAccountToken/audience"),
                    json!("")
                ),
                image
            )
            .is_err()
        );
        assert!(
            job_admitted(
                &with(
                    &format!(
                        "{p}/volumes/0/projected/sources/0/serviceAccountToken/expirationSeconds"
                    ),
                    json!(3600)
                ),
                image
            )
            .is_err()
        );
        // The UID reads the credentials through fsGroup 65532 and the Secret's mode 0440 (LDT-17, #414).
        assert!(
            job_admitted(
                &with(&format!("{p}/securityContext/fsGroup"), json!(0)),
                image
            )
            .is_err(),
            "a pod fsGroup other than 65532"
        );
        let mut wide_mode = with_secret.clone();
        for v in wide_mode["spec"]["template"]["spec"]["volumes"]
            .as_array_mut()
            .expect("volumes")
            .iter_mut()
        {
            if v["secret"].is_object() {
                v["secret"]["defaultMode"] = json!(0o644);
            }
        }
        assert!(
            job_admitted(&wide_mode, image).is_err(),
            "a Secret volume not of mode 0440"
        );
    }

    fn policy<'a>(
        ports: &'a [u16],
        controller: &'a BTreeMap<String, String>,
        dns: &'a BTreeMap<String, String>,
        metrics: &'a [Value],
    ) -> PolicyInput<'a> {
        PolicyInput {
            namespace: "shop",
            name: "load-1",
            uid: UID,
            deployment: "payment",
            ports,
            controller_namespace: "mimic-system",
            controller_labels: controller,
            controller_port: 8444,
            dns_namespace: "kube-system",
            dns_labels: dns,
            metrics_from: metrics,
        }
    }

    #[test]
    fn ldt_05_the_network_policy_reaches_the_deployment_the_controller_and_dns_only() {
        let controller = labels(&[("app.kubernetes.io/name", "mimic-controller")]);
        let dns = labels(&[("k8s-app", "kube-dns")]);
        let n = network_policy(&policy(&[8080, 9090, 8080], &controller, &dns, &[]));
        assert_eq!(n["apiVersion"], "networking.k8s.io/v1");
        assert_eq!(n["kind"], "NetworkPolicy");
        assert_eq!(n["metadata"]["namespace"], "shop");
        assert_eq!(n["metadata"]["name"], "mimic-load-7c9e66797425");
        assert_eq!(n["metadata"]["ownerReferences"][0]["uid"], UID);
        assert_eq!(
            n["metadata"]["ownerReferences"][0]["blockOwnerDeletion"],
            false
        );
        assert_eq!(
            n["metadata"]["labels"]["mimic.platform.io/load-test"],
            "load-1"
        );
        let spec = &n["spec"];
        assert_eq!(
            spec["podSelector"]["matchLabels"],
            json!({"mimic.platform.io/load-test": "load-1"})
        );
        assert_eq!(spec["policyTypes"], json!(["Ingress", "Egress"]));
        // No ingress rule without a metrics source.
        assert_eq!(spec["ingress"].as_array().map_or(0, Vec::len), 0);
        let egress = spec["egress"].as_array().expect("egress");
        assert_eq!(egress.len(), 3);
        // The deployment's pods on the plan's ports (once each) and 15100.
        assert_eq!(
            egress[0]["to"],
            json!([{"podSelector": {"matchLabels": {"mimic.platform.io/deployment": "payment"}}}])
        );
        let ports: Vec<u64> = egress[0]["ports"]
            .as_array()
            .expect("ports")
            .iter()
            .map(|p| p["port"].as_u64().unwrap_or(0))
            .collect();
        assert_eq!(ports, [8080, 9090, 15100]);
        assert!(
            egress[0]["ports"]
                .as_array()
                .expect("ports")
                .iter()
                .all(|p| p["protocol"] == "TCP")
        );
        // The controller on 8444.
        assert_eq!(
            egress[1],
            json!({
                "to": [{
                    "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "mimic-system"}},
                    "podSelector": {"matchLabels": {"app.kubernetes.io/name": "mimic-controller"}},
                }],
                "ports": [{"protocol": "TCP", "port": 8444}],
            })
        );
        // DNS on 53, UDP and TCP.
        assert_eq!(
            egress[2],
            json!({
                "to": [{
                    "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "kube-system"}},
                    "podSelector": {"matchLabels": {"k8s-app": "kube-dns"}},
                }],
                "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}],
            })
        );
    }

    #[test]
    fn ldt_05_the_metrics_source_may_reach_the_admin_port_only() {
        let controller = labels(&[("app", "c")]);
        let dns = labels(&[("k8s-app", "kube-dns")]);
        let from = [json!({"namespaceSelector": {"matchLabels": {"name": "monitoring"}}})];
        let n = network_policy(&policy(&[8080], &controller, &dns, &from));
        assert_eq!(
            n["spec"]["ingress"],
            json!([{"from": from, "ports": [{"protocol": "TCP", "port": 15100}]}])
        );
        // Same input, same object.
        assert_eq!(
            n,
            network_policy(&policy(&[8080], &controller, &dns, &from))
        );
    }
}

mod model_tests {
    use super::*;

    #[test]
    fn ldt_24_effective_rate_defaults_to_capped_open_model() {
        assert_eq!(LoadModel::default(), LoadModel::Open);
        assert_eq!(LoadModel::parse("open"), Some(LoadModel::Open));
        assert_eq!(LoadModel::parse("closed"), Some(LoadModel::Closed));
        assert_eq!(LoadModel::parse("burst"), None);
        assert_eq!(
            effective_rate(LoadModel::Open, None, 10, 2000, 128),
            Some(100),
            "default open-model rate should be concurrency * 10"
        );
        assert_eq!(
            effective_rate(LoadModel::Open, None, 256, 2000, 128),
            Some(2000),
            "default open-model rate must be capped at max_rate"
        );
        assert_eq!(
            effective_rate(LoadModel::Open, None, 1, 2000, 128),
            Some(10),
            "default open-model rate for concurrency 1 should be 10"
        );
        assert_eq!(
            effective_rate(LoadModel::Open, None, 256, 2000, 1),
            Some(2000),
            "default open-model rate is capped at max_rate and stays at least pod count"
        );
        assert!(
            effective_rate(LoadModel::Open, None, 256, 2000, 1).is_some_and(|r| r >= pods(256, 1)),
            "default open-model rate must be at least the pod count"
        );
        assert_eq!(
            effective_rate(LoadModel::Open, Some(42), 10, 2000, 128),
            Some(42),
            "explicit open-model rate must be preserved"
        );
        assert_eq!(
            effective_rate(LoadModel::Closed, None, 10, 2000, 128),
            None,
            "closed model must have no planned rate"
        );
    }

    #[test]
    fn ldt_24_validate_rejects_closed_with_rate_and_zero_refusal_cap() {
        let base = params();
        let closed_with_rate = Params {
            model: LoadModel::Closed,
            rate: Some(10),
            ..base
        };
        assert_eq!(
            validate(&closed_with_rate, &limits())
                .err()
                .map(|e| e.field),
            Some("spec.rate"),
            "closed model must reject explicit spec.rate"
        );
        let zero_cap = Params {
            model: LoadModel::Closed,
            rate: None,
            max_consecutive_refusals: Some(0),
            ..base
        };
        assert_eq!(
            validate(&zero_cap, &limits()).err().map(|e| e.field),
            Some("spec.maxConsecutiveRefusals"),
            "maxConsecutiveRefusals 0 must be rejected"
        );
        let pods_over_cap = Params {
            model: LoadModel::Open,
            concurrency: 256,
            rate: None,
            ..base
        };
        let tight = Limits {
            max_rate: 1,
            pod_concurrency: 128,
            ..limits()
        };
        assert_eq!(
            validate(&pods_over_cap, &tight).err().map(|e| e.field),
            Some("spec.rate"),
            "default open-model rate must fail when pod count exceeds max_rate"
        );
        let closed_ok = Params {
            model: LoadModel::Closed,
            rate: None,
            max_consecutive_refusals: Some(5),
            ..base
        };
        assert_eq!(
            validate(&closed_ok, &limits()),
            Ok(()),
            "valid closed-model params with positive maxConsecutiveRefusals must pass"
        );
    }

    #[test]
    fn ldt_24_closed_backoff_scales_exponentially_caps_resets_and_stops() {
        let mut bounded = ClosedBackoff::new(Some(3));
        assert_eq!(bounded.record_refusal(), 10);
        assert!(!bounded.exceeded());
        assert_eq!(bounded.record_refusal(), 20);
        assert!(!bounded.exceeded());
        assert_eq!(bounded.record_refusal(), 40);
        assert!(bounded.exceeded());
        bounded.record_ok();
        assert_eq!(bounded.consecutive(), 0);
        assert!(!bounded.exceeded());
        assert_eq!(bounded.record_refusal(), 10);

        let mut unbounded = ClosedBackoff::new(None);
        let delays: Vec<u64> = (0..9).map(|_| unbounded.record_refusal()).collect();
        assert_eq!(delays, vec![10, 20, 40, 80, 160, 320, 640, 1000, 1000]);
        assert!(!unbounded.exceeded());
    }
}
