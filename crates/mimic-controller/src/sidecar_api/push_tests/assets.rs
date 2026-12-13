//! #611 (`MAP-03`): pinned egress pulls, format-1 gRPC stripping, `:sets` tracking, revert
//! on unpin, and fail-closed missing/corrupt handling.

use mimic_core::discovery::egress::{EgressSet, FORMAT, FORMAT_1};
use mimic_core::discovery::report::Via;
use mimic_core::discovery::sample::Sample;
use mimic_core::discovery::scope::ScopeKey;

use super::egress::{Pulled, pull, push_report, request};
use super::grpc::grpc_report_of;
use super::sets::sets_when;
use super::v2::AUTHORITY;
use super::*;
use crate::store::{PinOutcome, sha256_hex};
use crate::workloads::MockSettings;

fn workload_asset(s: &Setup, mode: &str, asset: Option<&str>) {
    s.api
        .workloads
        .apply(&s.ns, "pay-workload", "pay", vec![], vec![]);
    s.api.workloads.set_mock(
        &s.ns,
        "pay-workload",
        MockSettings {
            mock: mode == "mock",
            discovery: mode == "discovery",
            asset: asset.map(str::to_string),
            ..MockSettings::default()
        },
    );
}

async fn pull_fmt(s: &Setup, format: u32, none_match: Option<&str>) -> Pulled {
    let tok = token(&s.ns, "pay", "t");
    request(
        &s.router,
        Method::GET,
        Some(&tok),
        "pay",
        &format!("?format={format}"),
        none_match,
    )
    .await
}

fn live_report(path: &str) -> Report {
    let mut report = Report::new(Some(pod_of("pay")));
    report.record_at(
        ScopeKey::Authority(AUTHORITY.to_string()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 80,
            method: "GET",
            path,
            status: 200,
            head_ms: 4,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation::default(),
        },
    );
    report.stamp(today());
    report
}

fn grpc_outbound_report(path: &str) -> Report {
    let mut report = grpc_report_of(path, true);
    report.stamp(today());
    report
}

#[tokio::test]
async fn map_03_pinned_pull_serves_asset_strips_format1_records_sets_and_reverts() {
    let s = setup(Options::default());
    // Push pinned snapshot (gRPC endpoint) and pin it directly in the store.
    push_report(
        &s,
        "pay",
        SESSION,
        1,
        &grpc_outbound_report("/pkg.Pinned/Call"),
    )
    .await;
    let stored = s
        .api
        .store
        .stored_report(&s.ns, "pay", crate::store::Half::Outbound)
        .await
        .expect("outbound")
        .parse()
        .expect("parses");
    let pinned_json = EgressSet::project_as(&stored, FORMAT)
        .to_json()
        .expect("serialises");
    let d1 = sha256_hex(pinned_json.as_bytes());
    assert_eq!(
        s.api
            .store
            .pin_asset(&s.ns, "pay", &d1, pinned_json.as_bytes(), 1000)
            .await,
        Ok(PinOutcome::Created)
    );

    // Replace `:outbound`/`:grpc` with HTTP `/live-only` only, leaving `:asset:<d1>` intact.
    let k = keys(&s.ns, "pay").expect("valid keys");
    let _: i64 = redis::cmd("DEL")
        .arg(&k.outbound)
        .arg(&k.grpc)
        .query_async(&mut conn().await)
        .await
        .unwrap();
    push_report(&s, "pay", SESSION, 2, &live_report("/live-only")).await;

    // In discovery mode, spec.mock.asset is ignored and live :outbound is served.
    workload_asset(&s, "discovery", Some(&d1));
    let disc = pull_fmt(&s, 2, None).await;
    assert_eq!(disc.status, 200);
    assert!(disc.text().contains("/live-only"));
    assert!(!disc.text().contains("/pkg.Pinned/Call"));

    // In mock mode, spec.mock.asset serves the pinned asset, format 2 and 304.
    workload_asset(&s, "mock", Some(&d1));
    let p2 = pull_fmt(&s, 2, None).await;
    assert_eq!(p2.status, 200);
    assert_eq!(p2.header("mimic-mode"), Some("mock"));
    assert_eq!(p2.etag(), format!("\"2-{d1}\""));
    assert!(p2.text().contains("/pkg.Pinned/Call"));
    assert!(!p2.text().contains("/live-only"));
    let parsed2 = EgressSet::from_json(&p2.text()).expect("format 2 valid");
    assert!(
        parsed2
            .authorities
            .values()
            .flat_map(|a| &a.endpoints)
            .flat_map(|e| &e.samples)
            .any(Sample::is_grpc)
    );

    let nm2 = pull_fmt(&s, 2, Some(&p2.etag())).await;
    assert_eq!(nm2.status, 304);
    assert_eq!(nm2.etag(), format!("\"2-{d1}\""));
    assert_eq!(nm2.header("mimic-mode"), Some("mock"));

    // `:sets` records the unquoted ETag.
    let expected_2 = format!("2-{d1}");
    let sets_2 = sets_when(&s, |m| m.get(&pod_of("pay")) == Some(&expected_2)).await;
    assert_eq!(sets_2.get(&pod_of("pay")), Some(&expected_2));

    // Format 1 strips gRPC parts and answers "1-<d1>".
    let p1 = pull_fmt(&s, 1, None).await;
    assert_eq!(p1.status, 200);
    assert_eq!(p1.etag(), format!("\"1-{d1}\""));
    let parsed1 = EgressSet::from_json(&p1.text()).expect("format 1 valid without grpc");
    assert!(
        !parsed1
            .authorities
            .values()
            .flat_map(|a| &a.endpoints)
            .flat_map(|e| &e.samples)
            .any(Sample::is_grpc)
    );
    assert_eq!(parsed1.format, FORMAT_1);
    let expected_1 = format!("1-{d1}");
    let sets_1 = sets_when(&s, |m| m.get(&pod_of("pay")) == Some(&expected_1)).await;
    assert_eq!(sets_1.get(&pod_of("pay")), Some(&expected_1));

    // Unpinning reverts egress pulls to live :outbound.
    workload_asset(&s, "mock", None);
    let reverted = pull_fmt(&s, 2, None).await;
    assert_eq!(reverted.status, 200);
    assert!(reverted.text().contains("/live-only"));
    assert!(!reverted.text().contains("/pkg.Pinned/Call"));
}

#[tokio::test]
async fn map_03_missing_or_corrupt_asset_fails_closed_and_valkey_down_gives_503() {
    let s = setup(Options::default());
    // Live :outbound has /live-only, which must NEVER leak when a pinned asset is missing/corrupt.
    push_report(&s, "pay", SESSION, 1, &live_report("/live-only")).await;

    let missing_digest = "a".repeat(64);
    workload_asset(&s, "mock", Some(&missing_digest));

    let ans = pull_fmt(&s, 2, None).await;
    assert_eq!(ans.status, 200);
    assert_eq!(ans.header("mimic-mode"), Some("mock"));
    assert_eq!(ans.etag(), format!("\"2-missing-{missing_digest}\""));
    let set: EgressSet = EgressSet::from_json(&ans.text()).expect("empty set");
    assert!(set.authorities.is_empty());

    // Holding `"2-<digest>"` must NOT get 304 when the asset is missing.
    let stale_match = pull_fmt(&s, 2, Some(&format!("\"2-{missing_digest}\""))).await;
    assert_eq!(stale_match.status, 200);
    assert_eq!(
        stale_match.etag(),
        format!("\"2-missing-{missing_digest}\"")
    );

    // Holding `"2-missing-<digest>"` DOES get 304 while the asset remains missing.
    let missing_nm = pull_fmt(&s, 2, Some(&format!("\"2-missing-{missing_digest}\""))).await;
    assert_eq!(missing_nm.status, 304);
    assert_eq!(missing_nm.etag(), format!("\"2-missing-{missing_digest}\""));

    // Corrupt stored asset bytes -> fail closed instead of live :outbound.
    let k = keys(&s.ns, "pay").expect("valid keys");
    let corrupt_digest = "b".repeat(64);
    let _: () = redis::cmd("SET")
        .arg(k.asset(&corrupt_digest))
        .arg("corrupt-bytes")
        .query_async(&mut conn().await)
        .await
        .unwrap();
    workload_asset(&s, "mock", Some(&corrupt_digest));
    let corrupt_ans = pull_fmt(&s, 1, None).await;
    assert_eq!(corrupt_ans.status, 200);
    assert_eq!(corrupt_ans.header("mimic-mode"), Some("mock"));
    assert_eq!(
        corrupt_ans.etag(),
        format!("\"1-missing-{corrupt_digest}\"")
    );
    let empty1: EgressSet = EgressSet::from_json(&corrupt_ans.text()).expect("empty format 1");
    assert!(empty1.authorities.is_empty());

    // Valkey unavailable while pinned -> 503 (never 200 empty).
    let down = setup(Options {
        valkey: "redis://127.0.0.1:1".to_string(),
        ..Options::default()
    });
    workload_asset(&down, "mock", Some(&missing_digest));
    let outage = pull(&down, "pay", None).await;
    assert_eq!(outage.status, 503);
}

#[tokio::test]
async fn map_03_concurrent_waiters_fail_closed_on_corrupt_pinned_asset() {
    use std::sync::atomic::Ordering;

    let s = setup(Options::default());
    let k = keys(&s.ns, "pay").expect("valid keys");
    let corrupt_digest = "c".repeat(64);
    let _: () = redis::cmd("SET")
        .arg(k.asset(&corrupt_digest))
        .arg("corrupt-bytes")
        .query_async(&mut conn().await)
        .await
        .unwrap();
    workload_asset(&s, "mock", Some(&corrupt_digest));

    // Hold the blocking build so two concurrent pulls enter Lead + Wait on the same flight.
    // A failed test must not leave it held: the runtime waits for the blocked threads.
    struct Release(crate::sidecar_api::egress::Cache);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.pause.store(false, Ordering::SeqCst);
        }
    }
    let _release = Release(s.api.egress.clone());
    s.api.egress.pause.store(true, Ordering::SeqCst);
    let first = tokio::spawn({
        let router = s.router.clone();
        let tok = token(&s.ns, "pay", "p1");
        async move { request(&router, Method::GET, Some(&tok), "pay", "?format=2", None).await }
    });
    wait_until("the lead build runs", || s.api.egress.running() == 1).await;
    let second = tokio::spawn({
        let router = s.router.clone();
        let tok = token(&s.ns, "pay", "p2");
        async move { request(&router, Method::GET, Some(&tok), "pay", "?format=2", None).await }
    });
    // The second pull joined the flight of the first: it waits, and no second build starts.
    wait_until("the second pull waits", || s.api.egress.waiting() == 1).await;
    s.api.egress.pause.store(false, Ordering::SeqCst);

    for ans in [first.await.unwrap(), second.await.unwrap()] {
        assert_eq!(ans.status, 200);
        assert_eq!(ans.header("mimic-mode"), Some("mock"));
        assert_eq!(ans.etag(), format!("\"2-missing-{corrupt_digest}\""));
        let empty: EgressSet = EgressSet::from_json(&ans.text()).expect("empty set");
        assert!(empty.authorities.is_empty());
    }
    assert_eq!(s.api.egress.peak(), 1);
}

/// Polls `ready` for at most 5 s, then fails the test.
async fn wait_until(what: &str, ready: impl Fn() -> bool) {
    for _ in 0..1000 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out: {what}");
}

#[tokio::test]
async fn map_03_corrupt_asset_with_a_held_content_etag_gets_304() {
    let s = setup(Options::default());
    let k = keys(&s.ns, "pay").expect("valid keys");
    let digest = "d".repeat(64);
    let _: () = redis::cmd("SET")
        .arg(k.asset(&digest))
        .arg("corrupt-bytes")
        .query_async(&mut conn().await)
        .await
        .unwrap();
    workload_asset(&s, "mock", Some(&digest));

    // The ETag is the content hash: a pod that holds `"2-<digest>"` holds the right set, so the
    // `304` is safe even when the stored bytes are damaged now. Only a missing key never gets it.
    let held = pull_fmt(&s, 2, Some(&format!("\"2-{digest}\""))).await;
    assert_eq!(held.status, 304);
    assert_eq!(held.etag(), format!("\"2-{digest}\""));
    // A pod that holds nothing gets the fail-closed empty set.
    let fresh = pull_fmt(&s, 2, None).await;
    assert_eq!(fresh.status, 200);
    assert_eq!(fresh.etag(), format!("\"2-missing-{digest}\""));
}

#[tokio::test]
async fn map_03_asset_errors_log_once_per_streak_and_missing_and_unreadable_are_separate() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let count = |text: &str| {
        let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        raw.matches(text).count()
    };
    let s = setup(Options::default());
    let k = keys(&s.ns, "pay").expect("valid keys");
    let mut c = conn().await;

    // A missing asset logs once, however many pulls it fails.
    let gone = "a".repeat(64);
    workload_asset(&s, "mock", Some(&gone));
    for _ in 0..3 {
        assert_eq!(pull_fmt(&s, 2, None).await.status, 200);
    }
    assert_eq!(count("pinned mock asset missing"), 1);

    // An unreadable asset of the same deployment is another failure: it logs too, once.
    let corrupt = "b".repeat(64);
    let _: () = redis::cmd("SET")
        .arg(k.asset(&corrupt))
        .arg("corrupt-bytes")
        .query_async(&mut c)
        .await
        .unwrap();
    workload_asset(&s, "mock", Some(&corrupt));
    for _ in 0..3 {
        assert_eq!(pull_fmt(&s, 2, None).await.status, 200);
    }
    assert_eq!(count("pinned mock asset unreadable"), 1);

    // An answer from a good asset ends the streak: the next loss of an asset logs again.
    push_report(&s, "pay", SESSION, 1, &live_report("/good")).await;
    let report = s
        .api
        .store
        .stored_report(&s.ns, "pay", crate::store::Half::Outbound)
        .await
        .expect("outbound")
        .parse()
        .expect("parses");
    let json = EgressSet::project_as(&report, FORMAT).to_json().unwrap();
    let good = sha256_hex(json.as_bytes());
    assert_eq!(
        s.api
            .store
            .pin_asset(&s.ns, "pay", &good, json.as_bytes(), 1000)
            .await,
        Ok(PinOutcome::Created)
    );
    workload_asset(&s, "mock", Some(&good));
    let ok = pull_fmt(&s, 2, None).await;
    assert!(ok.text().contains("/good"));
    let _: i64 = redis::cmd("DEL")
        .arg(k.asset(&good))
        .query_async(&mut c)
        .await
        .unwrap();
    // The cached projection answers until the digest changes: another missing asset follows.
    workload_asset(&s, "mock", Some(&gone));
    assert_eq!(pull_fmt(&s, 2, None).await.status, 200);
    assert_eq!(count("pinned mock asset missing"), 2);
}

#[tokio::test]
async fn map_03_pinning_a_deployment_ends_its_unreadable_outbound_streak() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &live_report("/good")).await;
    let report = s
        .api
        .store
        .stored_report(&s.ns, "pay", crate::store::Half::Outbound)
        .await
        .expect("outbound")
        .parse()
        .expect("parses");
    let json = EgressSet::project_as(&report, FORMAT).to_json().unwrap();
    let good = sha256_hex(json.as_bytes());
    assert_eq!(
        s.api
            .store
            .pin_asset(&s.ns, "pay", &good, json.as_bytes(), 1000)
            .await,
        Ok(PinOutcome::Created)
    );
    super::egress::set_outbound(&s, "pay", "{\"version\":2,\"bogus\":1}").await;
    super::egress::hdel_meta(&s, "pay", "outbound_digest").await;
    let errors = || {
        super::lines(&capture)
            .into_iter()
            .filter(|l| l["message"] == "stored report unreadable")
            .count()
    };

    assert_eq!(pull_fmt(&s, 2, None).await.status, 500);
    assert_eq!(errors(), 1);
    // The pinned asset answers: the streak of the unreadable `:outbound` ends there.
    workload_asset(&s, "mock", Some(&good));
    assert_eq!(pull_fmt(&s, 2, None).await.status, 200);
    workload_asset(&s, "mock", None);
    assert_eq!(pull_fmt(&s, 2, None).await.status, 500);
    assert_eq!(errors(), 2);
}

#[tokio::test]
async fn aim_03_an_import_changes_no_pull_and_serves_the_asset_once_pinned() {
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &live_report("/live-only")).await;
    workload_asset(&s, "discovery", None);
    let before = pull_fmt(&s, 2, None).await;
    assert_eq!(before.status, 200);

    let mut other = Report::new(Some(pod_of("pay")));
    other.record_at(
        ScopeKey::Authority(AUTHORITY.to_string()),
        &Via {
            tls: false,
            sni: None,
            dst: None,
        },
        &LIMITS,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Outbound,
            port: 80,
            method: "GET",
            path: "/imported",
            status: 200,
            head_ms: 4,
            host: None,
            grpc: false,
            grpc_schema: None,
            observation: Observation::default(),
        },
    );
    let set = EgressSet::project_as(&other, FORMAT)
        .to_json()
        .expect("serialises");
    let d = sha256_hex(set.as_bytes());
    let source = mimic_core::asset::Source {
        deployment: "pay".to_string(),
        environment: Some("prod".to_string()),
        namespace: "prod".to_string(),
        pinned_at: "2026-12-09T10:00:00.000Z".to_string(),
    };
    assert_eq!(
        s.api
            .store
            .import_asset(&s.ns, "pay", &d, set.as_bytes(), 1000, &source)
            .await,
        Ok(PinOutcome::Created)
    );

    let after = pull_fmt(&s, 2, None).await;
    assert_eq!(after.status, 200);
    assert_eq!(after.etag(), before.etag());
    assert_eq!(after.header("mimic-mode"), before.header("mimic-mode"));
    assert!(!after.text().contains("/imported"));

    workload_asset(&s, "mock", Some(&d));
    let pinned = pull_fmt(&s, 2, None).await;
    assert_eq!(pinned.status, 200);
    assert_eq!(pinned.etag(), format!("\"2-{d}\""));
    assert_eq!(pinned.header("mimic-mode"), Some("mock"));
    assert!(pinned.text().contains("/imported"));
}
