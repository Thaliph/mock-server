//! #611 (`MAP-02`, `MAP-04`): store key layout, pinning, cap, integrity check, and expiry sync.

use mimic_core::discovery::egress::{EgressSet, FORMAT};
use mimic_core::discovery::report::Via;
use mimic_core::discovery::scope::ScopeKey;

use super::*;
use crate::store::{PinError, PinOutcome, sha256_hex};

fn sample_set_bytes(tag: &str) -> (String, Vec<u8>) {
    let mut report = Report::new(None);
    report.record_at(
        ScopeKey::Authority("api.test:80".into()),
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
            path: &format!("/{tag}"),
            status: 200,
            head_ms: 3,
            host: None,
            grpc: false,
            observation: Observation::default(),
        },
    );
    let json = EgressSet::project_as(&report, FORMAT)
        .to_json()
        .expect("serialises");
    let digest = sha256_hex(json.as_bytes());
    (digest, json.into_bytes())
}

#[tokio::test]
async fn map_02_pin_list_read_cap_and_hash_check() {
    let mut cfg = config(Duration::from_secs(3600));
    cfg.max_assets = 2;
    let (store, _) = replica(None, cfg);
    let (ns, dep) = (unique("map02s"), "pay");
    let k = keys(&ns, dep).expect("valid keys");

    let (d1, b1) = sample_set_bytes("one");
    let (d2, b2) = sample_set_bytes("two");
    let (d3, b3) = sample_set_bytes("three");

    assert_eq!(store.read_asset(&ns, dep, "bad").await, Ok(None));
    assert_eq!(store.read_asset(&ns, dep, &d1).await, Ok(None));
    assert!(
        store
            .list_assets(&ns, dep)
            .await
            .expect("empty list")
            .is_empty()
    );

    let first = store
        .pin_asset(&ns, dep, &d1, &b1, 1000)
        .await
        .expect("first pin");
    assert_eq!(first, PinOutcome::Created);

    // Idempotent re-pin returns Exists even at/after later check.
    let again = store
        .pin_asset(&ns, dep, &d1, &b1, 2000)
        .await
        .expect("idempotent pin");
    assert_eq!(again, PinOutcome::Exists);

    let mut c = conn(None).await;
    let pttl_asset: i64 = cmd(&mut c, &["PTTL", &k.asset(&d1)]).await;
    let pttl_index: i64 = cmd(&mut c, &["PTTL", &k.assets]).await;
    assert_eq!(pttl_asset, -1);
    assert_eq!(pttl_index, -1);

    assert_eq!(store.read_asset(&ns, dep, &d1).await, Ok(Some(b1.clone())));

    let second = store
        .pin_asset(&ns, dep, &d2, &b2, 3000)
        .await
        .expect("second pin");
    assert_eq!(second, PinOutcome::Created);

    // Cap of 2 rejects a 3rd distinct digest, while re-pinning d1 still succeeds.
    assert_eq!(
        store.pin_asset(&ns, dep, &d3, &b3, 4000).await,
        Err(PinError::Cap)
    );
    assert_eq!(
        store.pin_asset(&ns, dep, &d1, &b1, 4500).await,
        Ok(PinOutcome::Exists)
    );

    let listed = store.list_assets(&ns, dep).await.expect("list");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].digest, d2);
    assert_eq!(listed[0].bytes, b2.len() as u64);
    assert_eq!(listed[1].digest, d1);
    assert_eq!(listed[1].bytes, b1.len() as u64);

    // Expired asset key is cleaned from `:assets` before checking the cap.
    let _: i64 = cmd(&mut c, &["DEL", &k.asset(&d2)]).await;
    assert_eq!(
        store.pin_asset(&ns, dep, &d3, &b3, 5000).await,
        Ok(PinOutcome::Created)
    );

    // Stored bytes tampered: read_asset and asset_available fail closed.
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let _: () = cmd(&mut c, &["SET", &k.asset(&d1), "tampered"]).await;
    assert_eq!(store.read_asset(&ns, dep, &d1).await, Ok(None));
    assert_eq!(store.asset_available(&ns, dep, &d1).await, Ok(false));
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(raw.contains("pinned mock asset unreadable"));
}
