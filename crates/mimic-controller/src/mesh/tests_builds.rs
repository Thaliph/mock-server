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

/// Asks as a sidecar that holds `held`. `None`: the request ends at the timeout of the listener.
async fn pull(hub: &Arc<Hub>, ns: &str, held: &Option<String>, cutoff: Duration) -> Pulled {
    let held: Vec<&str> = held.iter().map(String::as_str).collect();
    let request = hub.answer_format(ns, "a", "pay", FORMAT_2, &|| Mode::None, &held, &|| {});
    match tokio::time::timeout(cutoff, request).await {
        Ok(Answer::View(entry)) => Some((entry.etag.clone(), entry.json.clone())),
        Ok(_) => panic!("no view"),
        Err(_) => None,
    }
}

type Pulled = Option<(String, String)>;

/// The time of these tests goes on only while no thread builds.
const LISTENER: Duration = Duration::from_secs(5);

/// A request whose build waits for a permit until its end, then the end of this build.
async fn pull_without_permit(hub: &Arc<Hub>, held: &Option<String>) -> Pulled {
    let before = builds(hub);
    let permits = hub.builds();
    let taken = permits.acquire_many(2).await.unwrap();
    let pulled = pull(hub, "shop", held, LISTENER).await;
    drop(taken);
    until("the build of the request", || builds(hub) == before + 1).await;
    until("no turn is held", || hub.turns() == 0).await;
    pulled
}

#[tokio::test(start_paused = true)]
async fn msh_26_with_a_publication_after_each_build_the_requests_get_the_view_before() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    put_service(&hub, svc("shop", "cart", "10.96.0.1"));
    hub.publish_now();
    let mut served = 0;
    for round in 0..8 {
        // Each request ends before its build.
        let view = pull_without_permit(&hub, &None).await;
        assert_eq!(view.is_some(), round > 0, "round {round}");
        served += usize::from(view.is_some());
        // Another namespace: the view of this one does not change.
        put_service(&hub, svc("other", &format!("s{round}"), "10.96.1.1"));
        hub.publish_now();
    }
    assert_eq!((served, builds(&hub)), (7, 8));
}

#[tokio::test(start_paused = true)]
async fn msh_26_an_older_view_is_served_only_when_the_new_one_is_late() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    put_service(&hub, svc("shop", "s0", "10.96.0.1"));
    hub.publish_now();
    let first = pull(&hub, "shop", &None, LISTENER).await.unwrap();
    put_service(&hub, svc("shop", "s1", "10.96.0.2"));
    hub.publish_now();
    let taken = hub.builds();
    let taken = taken.acquire_many(2).await.unwrap();
    // The new view is asked for first, and the request waits for it.
    let short = Duration::from_millis(900);
    assert!(pull(&hub, "shop", &None, short).await.is_none());
    let late = pull(&hub, "shop", &None, LISTENER).await.unwrap();
    assert_eq!(late.0, first.0);
    // The next pull holds this view: it gets the new one, or none.
    let held = Some(late.0);
    assert!(pull(&hub, "shop", &held, LISTENER).await.is_none());
    drop(taken);
    let next = pull(&hub, "shop", &held, LISTENER).await.unwrap();
    assert!(next.1.contains("shop/s1"), "{}", next.1);
    // With a permit, a new view needs no second pull.
    put_service(&hub, svc("shop", "s2", "10.96.0.3"));
    hub.publish_now();
    let new = pull(&hub, "shop", &None, LISTENER).await.unwrap();
    assert!(new.1.contains("shop/s2"), "{}", new.1);
}

#[tokio::test(start_paused = true)]
async fn msh_26_a_sidecar_never_goes_back_to_a_view_older_than_its_own() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    let change = |n: usize| {
        put_service(&hub, svc("shop", &format!("s{n}"), "10.96.0.1"));
        hub.publish_now();
    };
    let newest = |view: &str| {
        (0..20)
            .rev()
            .find(|n| view.contains(&format!("shop/s{n}\"")))
    };
    // The view changes at each round, and each request ends before its build.
    change(0);
    let (mut held, mut last, mut served) = (None, None, 0);
    for round in 1..9 {
        if let Some((etag, json)) = pull_without_permit(&hub, &held).await {
            let got = newest(&json);
            assert!(got > last, "round {round}: {got:?} after {last:?}");
            (held, last, served) = (Some(etag), got, served + 1);
        }
        change(round);
    }
    assert_eq!(served, 7);
    // A view that this replica does not know, for example of the other one: it can be newer than the
    // view of the cache. After a publication and a build that follow the request, it is not.
    let unknown = Some("\"2-of-the-other-replica\"".to_string());
    assert!(pull_without_permit(&hub, &unknown).await.is_none());
    change(9);
    assert!(pull_without_permit(&hub, &unknown).await.is_none());
    change(10);
    let (_, view) = pull_without_permit(&hub, &unknown).await.unwrap();
    assert_eq!(newest(&view), Some(9));
    // A view that comes back is as new as its last build.
    let hub_ = &hub;
    let only = |name: &str| {
        hub_.feed_services(super::hub::Event::Init);
        let service = svc("back", name, "10.96.0.9");
        hub_.feed_services(super::hub::Event::InitApply(
            ("back".into(), name.into()),
            service,
        ));
        hub_.feed_services(super::hub::Event::InitDone);
        hub_.publish_now();
    };
    let mut etags = Vec::new();
    for name in ["a", "b", "a"] {
        only(name);
        etags.push(pull(&hub, "back", &None, LISTENER).await.unwrap().0);
    }
    assert_eq!(etags[0], etags[2]);
    only("c");
    let taken = hub.builds();
    let _taken = taken.acquire_many(2).await.unwrap();
    let held = Some(etags[2].clone());
    assert!(pull(&hub, "back", &held, LISTENER).await.is_none());
    let held = Some(etags[1].clone());
    let newer = pull(&hub, "back", &held, LISTENER).await.unwrap();
    assert_eq!(newer.0, etags[2]);
}

#[tokio::test(start_paused = true)]
async fn msh_26_an_older_view_is_served_for_one_minute() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    hub.publish_now();
    pull(&hub, "shop", &None, LISTENER).await.unwrap();
    put_service(&hub, svc("other", "s", "10.96.1.1"));
    hub.publish_now();
    let taken = hub.builds();
    let _taken = taken.acquire_many(2).await.unwrap();
    tokio::time::advance(Duration::from_secs(50)).await;
    assert!(pull(&hub, "shop", &None, LISTENER).await.is_some());
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(pull(&hub, "shop", &None, LISTENER).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn msh_26_a_request_that_ends_while_it_waits_does_not_lose_its_build() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    hub.set_gateways(vec![parent_gateway("shop", "web", true, 80)]);
    hub.publish_now();
    let published = hub.published();
    let permits = hub.builds();
    let taken = permits.acquire_many(2).await.unwrap();
    // The first waits for a permit, the second for the namespace, and each one ends. The others ask for
    // the same view: they leave no more work.
    let cutoff = Duration::from_millis(100);
    for _ in 0..3 {
        assert!(pull(&hub, "shop", &None, cutoff).await.is_none());
        let gateway = hub.gateway_view(&published, "shop", "web");
        assert!(tokio::time::timeout(cutoff, gateway).await.is_err());
    }
    assert_eq!(hub.turns(), 3, "two views and one namespace");
    drop(taken);
    until("the two builds", || builds(&hub) == 2).await;
    until("no turn is held", || hub.turns() == 0).await;
    let _taken = permits.acquire_many(2).await.unwrap();
    assert!(pull(&hub, "shop", &None, cutoff).await.is_some());
    let gateway = hub.gateway_view(&published, "shop", "web");
    assert!(tokio::time::timeout(cutoff, gateway).await.is_ok());
}

/// More views than the builds of the time of a request, with a publication during most of them.
#[tokio::test]
async fn msh_26_each_of_70_namespaces_gets_its_view_when_the_builds_are_late() {
    const NAMESPACES: usize = 70;
    let hub = hub(MeshConfig {
        older_view_after: Duration::from_millis(40),
        min_view_interval: Duration::ZERO,
        ..MeshConfig::default()
    });
    synced(&hub);
    let ips: Vec<String> = (0..400_u32)
        .map(|n| format!("10.1.{}.{}", n / 250, n % 250))
        .collect();
    let ips: Vec<&str> = ips.iter().map(String::as_str).collect();
    let names: Vec<String> = (0..NAMESPACES).map(|n| format!("ns{n:02}")).collect();
    for ns in &names {
        put_service(&hub, svc(ns, "cart", "10.96.0.1"));
        put_slice(&hub, slice(ns, "cart", "cart-a", &ips));
    }
    hub.publish_now();
    // One build at a time.
    let permits = hub.builds();
    let _taken = permits.acquire().await.unwrap();
    let mut round = 0;
    let publications = async {
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            round += 1;
            put_service(&hub, svc("other", &format!("s{}", round % 5), "10.96.1.1"));
            let hub = hub.clone();
            let publish = tokio::task::spawn_blocking(move || hub.publish_now());
            publish.await.unwrap();
        }
    };
    // Each namespace asks without end: one that has its view does not leave its place to the others.
    let served = std::cell::RefCell::new(std::collections::BTreeSet::new());
    let pulls = futures::future::join_all(names.iter().map(|ns| {
        let (hub, served) = (&hub, &served);
        async move {
            while served.borrow().len() < NAMESPACES {
                let cutoff = Duration::from_millis(150);
                if pull(hub, ns, &None, cutoff).await.is_some() {
                    served.borrow_mut().insert(ns);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }));
    let all = async {
        tokio::select! {
            _ = pulls => {}
            () = publications => {}
        }
    };
    let done = tokio::time::timeout(Duration::from_secs(60), all).await;
    let served = served.borrow().len();
    assert!(done.is_ok(), "{served} served, {} builds", builds(&hub));
}
