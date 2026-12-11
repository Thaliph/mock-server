//! #610 (`MAV-03`): `GET /v1/workloads/<dep>/egress` writes each pod's normalised unquoted `ETag`
//! on `200` and `304` to `:sets` with the expiry of `:pulls`, leaving `:pulls` unchanged
//! (spec §7.3, §7.7).

use mimic_core::discovery::egress::normalize_etag;

use super::egress::{Pulled, pull, push_report};
use super::v2::{AUTHORITY, outbound_report};
use super::*;
use crate::workloads::MockSettings;

fn workload(s: &Setup, mode: &str) {
    s.api
        .workloads
        .apply(&s.ns, "pay-workload", "pay", vec![], vec![]);
    s.api.workloads.set_mock(
        &s.ns,
        "pay-workload",
        MockSettings {
            mock: mode == "mock",
            discovery: mode == "discovery",
            ..MockSettings::default()
        },
    );
}

async fn sets(s: &Setup) -> BTreeMap<String, String> {
    let key = keys(&s.ns, "pay").unwrap().sets;
    redis::cmd("HGETALL")
        .arg(key)
        .query_async(&mut conn().await)
        .await
        .unwrap()
}

async fn pulls(s: &Setup) -> BTreeMap<String, String> {
    let key = keys(&s.ns, "pay").unwrap().pulls;
    redis::cmd("HGETALL")
        .arg(key)
        .query_async(&mut conn().await)
        .await
        .unwrap()
}

pub(super) async fn sets_when(
    s: &Setup,
    done: impl Fn(&BTreeMap<String, String>) -> bool,
) -> BTreeMap<String, String> {
    for _ in 0..200 {
        let found = sets(s).await;
        if done(&found) {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("`:sets` never reached the expected state");
}

async fn pulled_since(s: &Setup, after: u128) {
    let key = keys(&s.ns, "pay").unwrap().pulls;
    for _ in 0..200 {
        let map: BTreeMap<String, String> = redis::cmd("HGETALL")
            .arg(&key)
            .query_async(&mut conn().await)
            .await
            .unwrap();
        let at = map
            .get(&pod_of("pay"))
            .and_then(|f| f.split_once(' '))
            .and_then(|(_, ms)| ms.parse::<u128>().ok());
        if at.is_some_and(|at| at >= after) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the `:pulls` write never ended");
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

#[tokio::test]
async fn mav_03_200_and_304_write_unquoted_etag_to_sets_with_pulls_expiry() {
    let s = setup(Options::default());
    push_report(&s, "pay", SESSION, 1, &outbound_report(&[AUTHORITY])).await;
    workload(&s, "mock");

    let before = now_ms();
    let first = pull(&s, "pay", None).await;
    assert_eq!(first.status, 200);
    let want_etag = normalize_etag(&first.etag()).expect("valid etag");
    pulled_since(&s, before).await;

    let found_sets = sets_when(&s, |m| m.contains_key(&pod_of("pay"))).await;
    assert_eq!(found_sets[&pod_of("pay")], want_etag);

    // `:pulls` stays untouched (`<mode> <ms>`).
    let found_pulls = pulls(&s).await;
    let (mode, ms) = found_pulls[&pod_of("pay")]
        .split_once(' ')
        .expect("mode ms");
    assert_eq!(mode, "mock");
    assert!(ms.parse::<u64>().is_ok());

    // Expiry matches `:pulls` (<= 24 h field TTL, full store TTL on the key).
    let key = keys(&s.ns, "pay").unwrap().sets;
    let mut c = conn().await;
    let field_ttl: Vec<i64> = redis::cmd("HPTTL")
        .arg(&key)
        .arg("FIELDS")
        .arg(1)
        .arg(pod_of("pay"))
        .query_async(&mut c)
        .await
        .unwrap();
    assert!((1..=86_400_000).contains(&field_ttl[0]), "{field_ttl:?}");
    let key_ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(key_ttl > 86_400_000, "{key_ttl}");

    // Switch to discovery and pull with If-None-Match -> 304 still writes `:sets`.
    workload(&s, "discovery");
    let before = now_ms();
    let cached: Pulled = pull(&s, "pay", Some(&first.etag())).await;
    assert_eq!(cached.status, 304);
    pulled_since(&s, before).await;
    let found_sets = sets(&s).await;
    assert_eq!(found_sets[&pod_of("pay")], want_etag);
    let found_pulls = pulls(&s).await;
    assert!(found_pulls[&pod_of("pay")].starts_with("discovery "));

    // Switch back to none -> `:sets` field for the pod is cleared (`HDEL`).
    workload(&s, "none");
    let before = now_ms();
    let in_none = pull(&s, "pay", Some(&first.etag())).await;
    assert_eq!(in_none.status, 304);
    pulled_since(&s, before).await;
    let cleared = sets(&s).await;
    assert!(!cleared.contains_key(&pod_of("pay")));
}
