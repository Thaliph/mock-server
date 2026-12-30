//! MSH-22, MSH-26: where a view is built and published, how many builds run at the same time, and what
//! the cache keeps of them.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

use futures::poll;
use mimic_core::Mode;
use mimic_core::mesh::view::FORMAT_2;

use super::MeshConfig;
use super::hub::{Answer, Hub};
use super::metrics::label;
use super::tests::{Lines, hub, put_service, put_slice, slice, svc, synced};
use super::tests_gateway::parent_gateway;

async fn ask(hub: &Arc<Hub>, pod: &str) -> String {
    let answer = hub
        .answer_format("shop", pod, "pay", FORMAT_2, &|| Mode::None, &[], &|| {})
        .await;
    match answer {
        Answer::View(entry) => entry.json.clone(),
        _ => panic!("no view"),
    }
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..500 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}");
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
async fn msh_26_a_build_whose_request_ended_is_cached() {
    let hub = hub(MeshConfig::default());
    large(&hub);
    let gone = |hub: &Arc<Hub>, pod: &'static str| {
        let hub = hub.clone();
        async move {
            let mut request = pin!(ask(&hub, pod));
            assert!(poll!(request.as_mut()).is_pending());
        }
    };
    // The request ends during its build, as at the timeout of the listener. The next one comes before
    // the end of the build, and ends too.
    gone(&hub, "a").await;
    gone(&hub, "b").await;
    // With the two permits taken, no build can start.
    let permits = hub.builds();
    let _taken = permits.acquire_many(2).await.unwrap();
    assert_eq!(builds(&hub), 1, "the build of the request that ended");
    let next = tokio::time::timeout(Duration::from_secs(5), ask(&hub, "a")).await;
    let view = next.expect("the next request builds nothing");
    assert!(view.contains("10.1.15.249"));
    assert_eq!(hub.turns(), 0, "no lock stays");
}

#[tokio::test]
async fn msh_26_a_request_waits_for_the_running_build_of_its_view() {
    let hub = hub(MeshConfig::default());
    large(&hub);
    {
        let mut request = pin!(ask(&hub, "a"));
        assert!(poll!(request.as_mut()).is_pending());
    }
    ask(&hub, "a").await;
    assert_eq!(builds(&hub), 1, "the build runs one time");
}

#[tokio::test]
async fn msh_26_a_namespace_with_many_views_to_build_delays_another_by_one_build() {
    let lines = Lines::default();
    let _guard = lines.capture();
    let hub = hub(MeshConfig::default());
    synced(&hub);
    let names: Vec<String> = (0..12).map(|n| format!("web{n:02}")).collect();
    let mut gateways: Vec<_> = names
        .iter()
        .map(|name| parent_gateway("many", name, true, 80))
        .collect();
    gateways.push(parent_gateway("shop", "web", true, 80));
    hub.set_gateways(gateways);
    hub.publish_now();
    let published = hub.published();
    let permits = hub.builds();
    let mut taken = permits.acquire_many(2).await.unwrap();
    let mut many: Vec<_> = names
        .iter()
        .map(|name| Box::pin(hub.gateway_view(&published, "many", name)))
        .collect();
    for request in &mut many {
        assert!(poll!(request.as_mut()).is_pending());
    }
    let mut other = pin!(hub.gateway_view(&published, "shop", "web"));
    assert!(poll!(other.as_mut()).is_pending());
    // One permit for all: the order of the builds is the order of the lines.
    drop(taken.split(1));
    let (_, shop) = tokio::join!(futures::future::join_all(many), other);
    assert!(shop.is_some());
    let order = lines.with("gateway view changed");
    let place = order.iter().position(|line| line.contains("shop"));
    assert!(place.is_some_and(|n| n <= 1), "{order:?}");
    assert_eq!(order.len(), 13, "each view was built");
    assert_eq!(hub.turns(), 0, "no lock stays");
}

#[tokio::test]
async fn msh_26_two_views_of_one_namespace_are_not_built_at_the_same_time() {
    let hub = hub(MeshConfig::default());
    large(&hub);
    let published = hub.published();
    let mut request = pin!(ask(&hub, "a"));
    assert!(poll!(request.as_mut()).is_pending());
    let mut second = pin!(hub.gateway_view(&published, "shop", "none"));
    assert!(poll!(second.as_mut()).is_pending());
    assert_eq!(
        hub.builds().available_permits(),
        1,
        "the second build of the namespace took no permit"
    );
    // A request that ends while it waits leaves its place too.
    {
        let mut third = pin!(hub.gateway_view(&published, "shop", "none"));
        assert!(poll!(third.as_mut()).is_pending());
    }
    let (_, none) = tokio::join!(request, second);
    assert!(none.is_none());
    assert_eq!(hub.turns(), 0, "no lock stays");
}

#[tokio::test]
async fn msh_22_a_publication_leaves_the_worker_to_the_other_requests() {
    let hub = hub(MeshConfig {
        debounce: Duration::from_millis(20),
        ..MeshConfig::default()
    });
    synced(&hub);
    let run = tokio::spawn(hub.clone().run());
    tokio::task::yield_now().await;
    // A thread holds the objects for 1 s: a publication lasts as long.
    let held = Arc::new(AtomicBool::new(false));
    let thread = std::thread::spawn({
        let (hub, held) = (hub.clone(), held.clone());
        move || {
            let _tables = hub.hold_tables();
            held.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(1));
            held.store(false, Ordering::SeqCst);
        }
    });
    until("the objects are held", || held.load(Ordering::SeqCst)).await;
    hub.dirty();
    let mut turns = 0;
    while held.load(Ordering::SeqCst) {
        turns += 1;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    thread.join().unwrap();
    assert!(turns > 20, "the publication held the worker: {turns} turns");
    until("one publication", || hub.published().epoch == 1).await;
    run.abort();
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
