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

    let mut c = conn(None).await;
    let pttl_initial: i64 = cmd(&mut c, &["PTTL", &k.asset(&d1)]).await;
    let pttl_idx_initial: i64 = cmd(&mut c, &["PTTL", &k.assets]).await;
    assert!(pttl_initial > 0 && pttl_initial <= 3_600_000);
    assert!(pttl_idx_initial > 0 && pttl_idx_initial <= 3_600_000);

    // Idempotent re-pin returns Exists and never calls PERSIST (TTL stays finite).
    tokio::time::sleep(Duration::from_millis(20)).await;
    let again = store
        .pin_asset(&ns, dep, &d1, &b1, 2000)
        .await
        .expect("idempotent pin");
    assert_eq!(again, PinOutcome::Exists(1000));

    let pttl_asset: i64 = cmd(&mut c, &["PTTL", &k.asset(&d1)]).await;
    let pttl_index: i64 = cmd(&mut c, &["PTTL", &k.assets]).await;
    assert!(pttl_asset > 0 && pttl_asset <= pttl_initial);
    assert!(pttl_index > 0 && pttl_index <= pttl_idx_initial);

    // If `:assets` is already persisted (written before the sliding expiry), a new pin keeps
    // `:assets` persisted while setting finite TTL on `:asset:<d2>`.
    let _: i64 = cmd(&mut c, &["PERSIST", &k.assets]).await;
    let second = store
        .pin_asset(&ns, dep, &d2, &b2, 3000)
        .await
        .expect("second pin");
    assert_eq!(second, PinOutcome::Created);
    let pttl_d2: i64 = cmd(&mut c, &["PTTL", &k.asset(&d2)]).await;
    let pttl_idx_persisted: i64 = cmd(&mut c, &["PTTL", &k.assets]).await;
    assert!(pttl_d2 > 0 && pttl_d2 <= 3_600_000);
    assert_eq!(pttl_idx_persisted, -1);

    assert_eq!(store.read_asset(&ns, dep, &d1).await, Ok(Some(b1.clone())));

    // Cap of 2 rejects a 3rd distinct digest, while re-pinning d1 still succeeds.
    assert_eq!(
        store.pin_asset(&ns, dep, &d3, &b3, 4000).await,
        Err(PinError::Cap)
    );
    assert_eq!(
        store.pin_asset(&ns, dep, &d1, &b1, 4500).await,
        Ok(PinOutcome::Exists(1000))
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

    // Stored bytes tampered: read_asset fails closed while asset_exists tracks key presence.
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let _: () = cmd(&mut c, &["SET", &k.asset(&d1), "tampered"]).await;
    assert_eq!(store.asset_exists(&ns, dep, &d1).await, Ok(true));
    assert_eq!(store.read_asset(&ns, dep, &d1).await, Ok(None));
    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(raw.contains("pinned mock asset unreadable"));
    let _: i64 = cmd(&mut c, &["DEL", &k.asset(&d1)]).await;
    assert_eq!(store.asset_exists(&ns, dep, &d1).await, Ok(false));
}

#[tokio::test]
async fn map_02_pin_keeps_a_member_that_another_replica_pinned_again_during_the_stale_check() {
    let (store, _) = replica(None, config(Duration::from_secs(3600)));
    let (ns, dep) = (unique("map02r"), "pay");
    let k = keys(&ns, dep).expect("valid keys");
    let (d1, b1) = sample_set_bytes("one");
    let (d2, b2) = sample_set_bytes("two");

    // `d1` is a member of `:assets` whose key expired: the stale check finds it.
    assert_eq!(
        store.pin_asset(&ns, dep, &d1, &b1, 1000).await,
        Ok(PinOutcome::Created)
    );
    let mut c = conn(None).await;
    let _: i64 = cmd(&mut c, &["DEL", &k.asset(&d1)]).await;

    // Another replica pins `d1` again between the stale check and the write of this pin.
    let (key, bytes) = (k.asset(&d1), b1.clone());
    store.intrude_once(Box::pin(async move {
        let mut c = conn(None).await;
        let _: () = cmd(&mut c, &["SET", &key, &String::from_utf8(bytes).unwrap()]).await;
    }));
    assert_eq!(
        store.pin_asset(&ns, dep, &d2, &b2, 2000).await,
        Ok(PinOutcome::Created)
    );

    let members: Vec<String> = cmd(&mut c, &["ZRANGE", &k.assets, "0", "-1"]).await;
    assert!(members.contains(&d1), "a live pinned asset left `:assets`");
    assert!(members.contains(&d2));
}

#[tokio::test]
async fn map_04_sync_assets_keeps_a_member_that_another_replica_pinned_again_during_the_pass() {
    let (store, _) = replica(None, config(Duration::from_secs(3600)));
    let (ns, dep) = (unique("map04r"), "pay");
    let k = keys(&ns, dep).expect("valid keys");
    let (d1, b1) = sample_set_bytes("one");

    // `d1` is a member of `:assets` whose key expired: the pass finds it.
    assert_eq!(
        store.pin_asset(&ns, dep, &d1, &b1, 1000).await,
        Ok(PinOutcome::Created)
    );
    let mut c = conn(None).await;
    let _: i64 = cmd(&mut c, &["DEL", &k.asset(&d1)]).await;

    // Another replica pins `d1` again while the pass runs, before it removes members.
    let (key, bytes) = (k.asset(&d1), b1.clone());
    store.intrude_once(Box::pin(async move {
        let mut c = conn(None).await;
        let _: () = cmd(&mut c, &["SET", &key, &String::from_utf8(bytes).unwrap()]).await;
    }));
    store
        .sync_assets(&ns, dep, Some(&d1))
        .await
        .expect("the pass runs");

    let members: Vec<String> = cmd(&mut c, &["ZRANGE", &k.assets, "0", "-1"]).await;
    assert_eq!(
        members,
        vec![d1.clone()],
        "a live pinned asset left `:assets`"
    );
    let pttl: i64 = cmd(&mut c, &["PTTL", &k.asset(&d1)]).await;
    assert!(
        pttl > 0 && pttl <= 3_600_000,
        "the pass slides the expiry: {pttl}"
    );
}

#[tokio::test]
async fn map_04_sync_assets_removes_expired_and_invalid_members_only() {
    let (store, _) = replica(None, config(Duration::from_secs(3600)));
    let (ns, dep) = (unique("map04e"), "pay");
    let k = keys(&ns, dep).expect("valid keys");
    let (d1, b1) = sample_set_bytes("one");
    let (d2, b2) = sample_set_bytes("two");
    for (d, b) in [(&d1, &b1), (&d2, &b2)] {
        assert_eq!(
            store.pin_asset(&ns, dep, d, b, 1000).await,
            Ok(PinOutcome::Created)
        );
    }
    let mut c = conn(None).await;
    let _: i64 = cmd(&mut c, &["DEL", &k.asset(&d2)]).await;
    let _: i64 = cmd(&mut c, &["ZADD", &k.assets, "1", "not-a-digest"]).await;

    store
        .sync_assets(&ns, dep, Some(&d1))
        .await
        .expect("the pass runs");

    let members: Vec<String> = cmd(&mut c, &["ZRANGE", &k.assets, "0", "-1"]).await;
    assert_eq!(members, vec![d1]);
}
