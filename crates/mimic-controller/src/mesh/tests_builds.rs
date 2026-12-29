//! MSH-26: where a view is built, how many at the same time, and in which order they are cached.

use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use futures::poll;
use mimic_core::Mode;
use mimic_core::mesh::view::FORMAT_2;

use super::MeshConfig;
use super::hub::{Answer, Hub};
use super::metrics::label;
use super::tests::{hub, put_service, put_slice, slice, svc, synced};
use super::tests_gateway::parent_gateway;

async fn ask(hub: &Hub, pod: &str) -> String {
    let answer = hub
        .answer_format("shop", pod, "pay", FORMAT_2, &|| Mode::None, &[], &|| {})
        .await;
    match answer {
        Answer::View(entry) => entry.json.clone(),
        _ => panic!("no view"),
    }
}

fn builds(hub: &Hub) -> u64 {
    let ok = label("result", "ok");
    hub.metrics().builds.get_or_create(&ok).get()
}

/// A Service with many endpoints: its build is longer than the start of a thread.
fn large(hub: &Hub) {
    synced(hub);
    put_service(hub, svc("shop", "cart", "10.96.0.1"));
    let ips: Vec<String> = (0..4000_u32)
        .map(|n| format!("10.1.{}.{}", n / 250, n % 250))
        .collect();
    let ips: Vec<&str> = ips.iter().map(String::as_str).collect();
    put_slice(hub, slice("shop", "cart", "cart-a", &ips));
    hub.publish_now();
}

#[tokio::test]
async fn msh_26_a_build_leaves_the_worker_to_the_other_requests() {
    let hub = hub(MeshConfig::default());
    large(&hub);
    // The runtime of the test has one worker: during a build on it, no other task has a turn.
    let mut request = pin!(ask(&hub, "a"));
    let mut turns = 0;
    let view = loop {
        if let Poll::Ready(view) = poll!(request.as_mut()) {
            break view;
        }
        turns += 1;
        tokio::task::yield_now().await;
    };
    assert!(turns > 10, "the build held the worker: {turns} turns");
    assert!(view.contains("10.1.15.249"));
    assert_eq!(builds(&hub), 1);
}

#[tokio::test]
async fn msh_26_at_most_two_views_are_built_at_the_same_time() {
    let hub = hub(MeshConfig::default());
    large(&hub);
    let permits = hub.builds();
    assert_eq!(permits.available_permits(), 2);
    let taken = permits.acquire_many(2).await.unwrap();
    let mut request = pin!(ask(&hub, "a"));
    assert!(poll!(request.as_mut()).is_pending());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        poll!(request.as_mut()).is_pending(),
        "a build without a permit"
    );
    drop(taken);
    request.await;
    assert_eq!(permits.available_permits(), 2);
    assert_eq!(builds(&hub), 1);
    // A cached view needs no permit.
    let _taken = permits.acquire_many(2).await.unwrap();
    ask(&hub, "b").await;
    assert_eq!(builds(&hub), 1);
}

#[tokio::test]
async fn msh_26_a_request_that_ends_during_its_build_keeps_the_permit_until_the_end() {
    let hub = hub(MeshConfig::default());
    large(&hub);
    let permits = hub.builds();
    let published = hub.published();
    let before = Arc::strong_count(&published);
    {
        let mut request = pin!(ask(&hub, "a"));
        assert!(poll!(request.as_mut()).is_pending());
    }
    // Only the thread of the build still holds the publication.
    assert_eq!(Arc::strong_count(&published), before + 1);
    let both = tokio::time::timeout(Duration::from_secs(30), permits.acquire_many(2));
    let both = both
        .await
        .expect("the build gives its permit back")
        .unwrap();
    assert_eq!(
        Arc::strong_count(&published),
        before,
        "the permit is back before the end of the build"
    );
    drop(both);
    ask(&hub, "a").await;
}

#[tokio::test]
async fn msh_26_an_older_publication_never_replaces_a_newer_view() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    put_service(&hub, svc("shop", "cart", "10.96.0.1"));
    hub.set_gateways(vec![parent_gateway("shop", "web", true, 80)]);
    hub.publish_now();
    let old = hub.published();
    // Two requests wait for a permit and for the first one. A publication comes in between.
    let taken = hub.builds();
    let taken = taken.acquire_many(2).await.unwrap();
    let mut first = pin!(ask(&hub, "a"));
    assert!(poll!(first.as_mut()).is_pending());
    put_service(&hub, svc("shop", "new", "10.96.0.2"));
    hub.publish_now();
    let mut second = pin!(ask(&hub, "b"));
    assert!(poll!(second.as_mut()).is_pending());
    drop(taken);
    let (_, second) = tokio::join!(first, second);
    assert!(second.contains("shop/new"), "{second}");
    assert!(ask(&hub, "c").await.contains("shop/new"));
    assert_eq!(builds(&hub), 2);

    let newer = hub
        .gateway_view(&hub.published(), "shop", "web")
        .await
        .unwrap();
    assert_eq!(builds(&hub), 3);
    let late = hub.gateway_view(&old, "shop", "web").await.unwrap();
    assert!(
        Arc::ptr_eq(&late, &newer),
        "a late request gets the newer view"
    );
    assert_eq!(builds(&hub), 3, "and builds none");
}
