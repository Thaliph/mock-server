//! #611 (`MAP-03`): pinned egress pulls, format-1 gRPC stripping, `:sets` tracking, revert
//! on unpin, and fail-closed missing/corrupt handling.

use mimic_core::discovery::egress::{EgressSet, FORMAT, FORMAT_1};
use mimic_core::discovery::sample::Sample;

use super::egress::{Pulled, pull, request};
use super::grpc::grpc_report_of;
use super::sets::sets_when;
use super::v2::outbound_report;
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

fn grpc_outbound_report(path: &str) -> String {
    let mut report = grpc_report_of(path, true);
    report.stamp(today());
    report.to_json().expect("serialises")
}

#[tokio::test]
async fn map_03_pinned_pull_serves_asset_strips_format1_records_sets_and_reverts() {
    let s = Setup::new().await;
    // Push pinned snapshot (gRPC endpoint) and pin it directly in the store.
    assert_eq!(
        push_bytes(
            &s.router,
            &token(&s.ns, "pay", "p1"),
            "pay",
            grpc_outbound_report("/pkg.Pinned/Call")
        )
        .await,
        200
    );
    let stored = s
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
        s.store
            .pin_asset(&s.ns, "pay", &d1, pinned_json.as_bytes(), 1000)
            .await,
        Ok(PinOutcome::Created)
    );

    // Subsequent push updates live :outbound with HTTP /live-only.
    let live_json = outbound_report("pay-1", 2, &["/live-only"]);
    assert_eq!(
        push_bytes(&s.router, &token(&s.ns, "pay", "p2"), "pay", live_json).await,
        200
    );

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
    let sets_2 = sets_when(&s, |m| {
        m.get(&pod_of("pay"))
            .is_some_and(|v| v == &format!("2-{d1}"))
    })
    .await;
    assert_eq!(
        sets_2.get(&pod_of("pay")).map(String::as_str),
        Some(format!("2-{d1}").as_str())
    );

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
    let sets_1 = sets_when(&s, |m| {
        m.get(&pod_of("pay"))
            .is_some_and(|v| v == &format!("1-{d1}"))
    })
    .await;
    assert_eq!(
        sets_1.get(&pod_of("pay")).map(String::as_str),
        Some(format!("1-{d1}").as_str())
    );

    // Unpinning reverts egress pulls to live :outbound.
    workload_asset(&s, "mock", None);
    let reverted = pull_fmt(&s, 2, None).await;
    assert_eq!(reverted.status, 200);
    assert!(reverted.text().contains("/live-only"));
    assert!(!reverted.text().contains("/pkg.Pinned/Call"));
}

#[tokio::test]
async fn map_03_missing_or_corrupt_asset_fails_closed_and_valkey_down_gives_503() {
    let s = Setup::new().await;
    // Live :outbound has /live-only, which must NEVER leak when a pinned asset is missing/corrupt.
    let live_json = outbound_report("pay-1", 1, &["/live-only"]);
    assert_eq!(
        push_bytes(&s.router, &token(&s.ns, "pay", "p1"), "pay", live_json).await,
        200
    );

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
    let down = Setup::with_valkey("redis://127.0.0.1:1").await;
    workload_asset(&down, "mock", Some(&missing_digest));
    let outage = pull(&down, "pay", None).await;
    assert_eq!(outage.status, 503);
}
