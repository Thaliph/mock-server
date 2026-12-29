//! GW-48 and GW-50: Gateway views in `Hub` (shared LRU cache, `set_gateways` short-circuit,
//! long-poll `answer_gateway`) and combined `Service` + `Gateway` `HTTPRoute` `status.parents`.

use std::sync::Mutex;
use std::time::Duration;

use mimic_core::Mode;
use mimic_core::gateway::CONTROLLER_NAME as GATEWAY_CONTROLLER;
use mimic_core::mesh::input::{
    BackendRef, GATEWAY_GROUP, ParentGateway, ParentListener, ParentRef, Route, RouteNamespaces,
    RouteRule,
};
use mimic_core::mesh::route::compile;
use serde_json::{Value, json};

use super::convert::RouteObserved;
use super::hub::{Answer, Event, Hub};
use super::metrics::label;
use super::status::{
    MIMIC_CONTROLLER, PatchFuture, Plan, RouteSink, RouteState, plan_route, route_pass,
};
use super::tests::{hub, key, put_route, put_service, svc, synced};
use super::{MeshConfig, MeshMetrics};

const NOW: &str = "2026-11-25T10:00:00Z";

pub(crate) fn parent_gateway(ns: &str, name: &str, accepted: bool, port: u16) -> ParentGateway {
    ParentGateway {
        namespace: ns.into(),
        name: name.into(),
        uid: format!("uid-{name}"),
        generation: 1,
        accepted,
        listeners: if accepted {
            vec![ParentListener {
                name: "http".into(),
                port,
                hostname: None,
                namespaces: RouteNamespaces::Same,
                http_route: true,
                certificates: vec![],
            }]
        } else {
            vec![]
        },
    }
}

fn gateway_ref(ns: Option<&str>, name: &str) -> ParentRef {
    ParentRef {
        group: GATEWAY_GROUP.into(),
        kind: "Gateway".into(),
        namespace: ns.map(Into::into),
        name: name.into(),
        section_name: None,
        port: None,
    }
}

fn service_ref(name: &str) -> ParentRef {
    ParentRef {
        group: String::new(),
        kind: "Service".into(),
        namespace: None,
        name: name.into(),
        section_name: None,
        port: None,
    }
}

fn route_to(ns: &str, name: &str, parents: Vec<ParentRef>, backend_svc: &str) -> Route {
    Route {
        namespace: ns.into(),
        name: name.into(),
        uid: format!("uid-{name}"),
        generation: 3,
        created: 100,
        parents,
        hostnames: vec![],
        rules: vec![RouteRule {
            backend_refs: vec![BackendRef {
                group: String::new(),
                kind: "Service".into(),
                namespace: None,
                name: backend_svc.into(),
                port: Some(80),
                weight: None,
                has_filters: false,
            }],
            ..RouteRule::default()
        }],
        unknown_fields: vec![],
        oversize: false,
    }
}

fn builds_ok(hub: &Hub) -> u64 {
    hub.metrics()
        .builds
        .get_or_create(&label("result", "ok"))
        .get()
}

#[derive(Default)]
struct PatchRecorder {
    patches: Mutex<Vec<(String, Value)>>,
}

impl RouteSink for PatchRecorder {
    fn patch<'a>(&'a self, namespace: &'a str, name: &'a str, body: &'a Value) -> PatchFuture<'a> {
        Box::pin(async move {
            self.patches
                .lock()
                .unwrap()
                .push((format!("{namespace}/{name}"), body.clone()));
            Ok(())
        })
    }
}

#[tokio::test(start_paused = true)]
async fn gw_48_set_gateways_equal_input_does_not_publish() {
    let hub = hub(MeshConfig::default());
    tokio::spawn(hub.clone().run());
    tokio::task::yield_now().await;
    synced(&hub);
    let gw_a = parent_gateway("shop", "a", true, 80);
    let gw_b = parent_gateway("shop", "b", true, 81);
    hub.set_gateways(vec![gw_a.clone(), gw_b.clone()]);

    tokio::time::sleep(Duration::from_millis(1200)).await;
    let published = hub.published();
    assert!(published.gateways_synced);
    assert_eq!(published.snapshot.gateways.len(), 2);
    let epoch = published.epoch;

    // Identical set in a different order must not mark the hub dirty or republish.
    hub.set_gateways(vec![gw_b.clone(), gw_a.clone()]);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(hub.published().epoch, epoch);

    // An actual change triggers publication.
    let gw_b_changed = parent_gateway("shop", "b", true, 8080);
    hub.set_gateways(vec![gw_a, gw_b_changed]);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(hub.published().epoch > epoch);
}

#[tokio::test]
async fn gw_132_a_change_of_app_protocol_alone_changes_the_gateway_view() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    put_service(&hub, svc("shop", "api", "10.96.0.1"));
    put_route(
        &hub,
        route_to("shop", "r", vec![gateway_ref(None, "web")], "api"),
    );
    hub.set_gateways(vec![parent_gateway("shop", "web", true, 80)]);
    hub.publish_now();
    let plain = hub
        .gateway_view(&hub.published(), "shop", "web")
        .await
        .expect("a view");
    assert!(!plain.json.contains("appProtocol"));

    let mut service = svc("shop", "api", "10.96.0.1");
    service.ports[0].app_protocol = Some("kubernetes.io/h2c".into());
    put_service(&hub, service);
    hub.publish_now();
    let h2c = hub
        .gateway_view(&hub.published(), "shop", "web")
        .await
        .expect("a view");
    assert!(h2c.json.contains(r#""appProtocol":"kubernetes.io/h2c""#));
    assert_ne!(h2c.etag, plain.etag);
}

#[tokio::test]
async fn gw_48_gateway_view_shared_lru_cache_eviction_and_gzip_accounting() {
    let probe = hub(MeshConfig::default());
    synced(&probe);
    put_service(&probe, svc("ns0", "api", "10.96.0.1"));
    probe.set_gateways(vec![parent_gateway("ns0", "web", true, 80)]);
    probe.publish_now();
    let sample = probe
        .gateway_view(&probe.published(), "ns0", "web")
        .await
        .expect("gateway view built");
    let one = sample.json.len() as u64;
    assert_eq!(builds_ok(&probe), 1);

    let budget = one * 2 + one / 2;
    let hub = Hub::new(
        MeshConfig {
            cache_bytes: budget,
            ..MeshConfig::default()
        },
        MeshMetrics::default(),
    );
    synced(&hub);
    for ns in ["ns0", "ns1", "ns2"] {
        put_service(&hub, svc(ns, "api", "10.96.0.1"));
    }
    hub.set_gateways(vec![
        parent_gateway("ns0", "web", true, 80),
        parent_gateway("ns1", "web", true, 80),
        parent_gateway("ns2", "web", true, 80),
    ]);
    hub.publish_now();

    let published = hub.published();
    let e0 = hub.gateway_view(&published, "ns0", "web").await.unwrap();
    let _ = hub.gateway_view(&published, "ns1", "web").await.unwrap();
    assert_eq!(builds_ok(&hub), 2);
    // Touch ns0 so ns1 becomes least recently used, then admit ns2.
    let _ = hub.gateway_view(&published, "ns0", "web").await.unwrap();
    let _ = hub.gateway_view(&published, "ns2", "web").await.unwrap();
    assert_eq!(builds_ok(&hub), 3);
    assert!(hub.metrics().cache_bytes.get() as u64 <= budget);

    let _ = hub.gateway_view(&published, "ns0", "web").await.unwrap();
    assert_eq!(builds_ok(&hub), 3, "ns0 stayed cached");
    let _ = hub.gateway_view(&published, "ns1", "web").await.unwrap();
    assert_eq!(builds_ok(&hub), 4, "ns1 was evicted and rebuilt");

    // Gzip copy is counted once under the same cache budget and stays consistent with mesh views.
    let before = hub.metrics().cache_bytes.get() as usize;
    hub.compress(&e0);
    hub.compress(&e0);
    assert!(hub.cache_consistent());
    let _ = hub
        .answer("ns0", "pod-0", "api", &|| Mode::None, &[], &|| {})
        .await;
    assert!(hub.cache_consistent());
    assert!(hub.metrics().cache_bytes.get() as u64 <= budget);
    assert!(before > 0);

    // Over-budget gateway view is served but not cached.
    let tiny = Hub::new(
        MeshConfig {
            cache_bytes: 10,
            ..MeshConfig::default()
        },
        MeshMetrics::default(),
    );
    synced(&tiny);
    tiny.set_gateways(vec![parent_gateway("ns0", "web", true, 80)]);
    tiny.publish_now();
    let Answer::View(unbounded) = tiny
        .answer_gateway("ns0", "pod-0", "web", &[], &|| {})
        .await
    else {
        panic!("expected view");
    };
    assert!(unbounded.json.len() > 10);
    assert_eq!(tiny.metrics().cache_bytes.get(), 0);
}

#[tokio::test]
async fn gw_48_gateway_view_rebuilds_only_on_relevant_change() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    put_service(&hub, svc("shop", "api", "10.96.0.1"));
    hub.publish_now();

    // Mesh is synced, but gateways are not synced yet -> NotReady.
    assert!(matches!(
        hub.answer_gateway("shop", "pod-0", "web", &[], &|| {})
            .await,
        Answer::NotReady
    ));

    hub.set_gateways(vec![
        parent_gateway("shop", "web", true, 80),
        parent_gateway("shop", "bad", false, 80),
    ]);
    hub.publish_now();
    assert!(matches!(
        hub.answer_gateway("shop", "bad", "bad", &[], &|| {}).await,
        Answer::NotFound
    ));
    assert!(matches!(
        hub.answer_gateway("shop", "pod-0", "missing", &[], &|| {})
            .await,
        Answer::NotFound
    ));

    let Answer::View(first) = hub
        .answer_gateway("shop", "pod-0", "web", &[], &|| {})
        .await
    else {
        panic!("expected accepted gateway view");
    };
    assert_eq!(builds_ok(&hub), 1);

    // Identical gateway list + route status write causes zero rebuilds.
    let epoch = hub.published().epoch;
    hub.set_gateways(vec![
        parent_gateway("shop", "web", true, 80),
        parent_gateway("shop", "bad", false, 80),
    ]);
    hub.feed_route_status(Event::Apply(
        key("shop", "r"),
        RouteObserved {
            generation: 1,
            resource_version: "5".into(),
            parents: vec![],
        },
    ));
    assert_eq!(hub.published().epoch, epoch);
    let Answer::View(again) = hub
        .answer_gateway("shop", "pod-0", "web", &[], &|| {})
        .await
    else {
        panic!("expected cached view");
    };
    assert_eq!(
        (again.etag.clone(), builds_ok(&hub)),
        (first.etag.clone(), 1)
    );

    // Becoming unaccepted while held wakes immediately with NotFound.
    let h = hub.clone();
    let held_tag = first.etag.clone();
    let waiter = tokio::spawn(async move {
        let tag = held_tag.as_str();
        h.answer_gateway("shop", "pod-0", "web", &[tag], &|| {})
            .await
    });
    tokio::task::yield_now().await;
    hub.set_gateways(vec![parent_gateway("shop", "web", false, 80)]);
    hub.publish_now();
    assert!(matches!(waiter.await.unwrap(), Answer::NotFound));

    // Re-accepting with an attached route rebuilds with a new ETag.
    hub.set_gateways(vec![parent_gateway("shop", "web", true, 80)]);
    put_route(
        &hub,
        route_to("shop", "r", vec![gateway_ref(None, "web")], "api"),
    );
    hub.publish_now();
    let Answer::View(updated) = hub
        .answer_gateway("shop", "pod-0", "web", &[], &|| {})
        .await
    else {
        panic!("expected updated view");
    };
    assert_ne!(updated.etag, first.etag);
    assert_eq!(builds_ok(&hub), 2);
}

#[tokio::test]
async fn gw_50_combined_mesh_and_gateway_parents_single_merge_patch() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    put_service(&hub, svc("shop", "cart", "10.96.0.1"));
    hub.set_gateways(vec![parent_gateway("shop", "web", true, 80)]);
    put_route(
        &hub,
        route_to(
            "shop",
            "combo",
            vec![service_ref("cart"), gateway_ref(None, "web")],
            "cart",
        ),
    );
    let foreign = json!({
        "parentRef": {"group": "gateway.networking.k8s.io", "kind": "Gateway", "name": "istio"},
        "controllerName": "istio.io/gateway-controller",
        "conditions": [],
    });
    hub.feed_route_status(Event::Apply(
        key("shop", "combo"),
        RouteObserved {
            generation: 3,
            resource_version: "11".into(),
            parents: vec![foreign.clone()],
        },
    ));
    hub.publish_now();

    let sink = PatchRecorder::default();
    let mut state = RouteState::default();
    route_pass(&hub, &mut state, &sink, NOW).await;

    let patches = sink.patches.lock().unwrap();
    assert_eq!(patches.len(), 1, "expected a single merge patch per route");
    let parents = patches[0].1["status"]["parents"].as_array().unwrap();
    assert_eq!(parents.len(), 3);
    assert_eq!(parents[0], foreign);
    assert_eq!(parents[1]["controllerName"], MIMIC_CONTROLLER);
    assert_eq!(parents[1]["parentRef"]["kind"], "Service");
    assert_eq!(parents[2]["controllerName"], GATEWAY_CONTROLLER);
    assert_eq!(parents[2]["parentRef"]["kind"], "Gateway");
}

#[tokio::test]
async fn gw_50_unlisted_or_foreign_gateway_writes_nothing_and_clears_stale_entry() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    put_service(&hub, svc("shop", "cart", "10.96.0.1"));
    hub.set_gateways(vec![]);
    put_route(
        &hub,
        route_to(
            "shop",
            "only-foreign",
            vec![gateway_ref(None, "istio")],
            "cart",
        ),
    );
    let foreign = json!({
        "parentRef": {"group": "gateway.networking.k8s.io", "kind": "Gateway", "name": "istio"},
        "controllerName": "istio.io/gateway-controller",
        "conditions": [],
    });
    hub.feed_route_status(Event::Apply(
        key("shop", "only-foreign"),
        RouteObserved {
            generation: 3,
            resource_version: "12".into(),
            parents: vec![foreign.clone()],
        },
    ));
    hub.publish_now();

    let sink = PatchRecorder::default();
    let mut state = RouteState::default();
    route_pass(&hub, &mut state, &sink, NOW).await;
    assert!(
        sink.patches.lock().unwrap().is_empty(),
        "no prior mimic entry and no mimic target -> zero patches"
    );

    // While `web` is a mimic Gateway, `mimic.platform.io/gateway-controller` writes Accepted=True.
    hub.set_gateways(vec![parent_gateway("shop", "web", true, 80)]);
    put_route(
        &hub,
        route_to("shop", "transient", vec![gateway_ref(None, "web")], "cart"),
    );
    hub.feed_route_status(Event::Apply(
        key("shop", "transient"),
        RouteObserved {
            generation: 3,
            resource_version: "13".into(),
            parents: vec![foreign.clone()],
        },
    ));
    hub.publish_now();
    route_pass(&hub, &mut state, &sink, NOW).await;
    assert_eq!(
        sink.patches.lock().unwrap().len(),
        1,
        "accepted mimic gateway writes gateway-controller parent status"
    );

    // Once `web` leaves mimic/listed namespaces, the next pass clears the stale mimic entry.
    let written = sink.patches.lock().unwrap()[0].1["status"]["parents"]
        .as_array()
        .unwrap()
        .clone();
    hub.set_gateways(vec![]);
    hub.feed_route_status(Event::Apply(
        key("shop", "transient"),
        RouteObserved {
            generation: 3,
            resource_version: "14".into(),
            parents: written,
        },
    ));
    hub.publish_now();
    route_pass(&hub, &mut state, &sink, NOW).await;
    let patches = sink.patches.lock().unwrap();
    assert_eq!(patches.len(), 2);
    assert_eq!(
        patches[1].1["status"]["parents"].as_array().unwrap(),
        &[foreign]
    );
}

#[test]
fn gw_50_thirty_two_parent_limit_counts_both_controllers() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    let svcs = vec![svc("shop", "cart", "10.96.0.1")];
    put_service(&hub, svcs[0].clone());
    hub.set_gateways(vec![parent_gateway("shop", "web", true, 80)]);
    let r = route_to(
        "shop",
        "limit",
        vec![service_ref("cart"), gateway_ref(None, "web")],
        "cart",
    );
    put_route(&hub, r.clone());
    hub.publish_now();

    let published = hub.published();
    let compiled = compile(&r, &svcs, Some(&[]));
    let gw_parents = published
        .attached
        .parents
        .get("shop/limit")
        .map_or(&[][..], Vec::as_slice);
    assert_eq!(gw_parents.len(), 1);

    let others = |n: usize| -> Vec<Value> {
        (0..n)
            .map(|i| {
                json!({
                    "parentRef": {"group": "", "kind": "Service", "name": format!("o{i}")},
                    "controllerName": "example.com/other",
                    "conditions": [],
                })
            })
            .collect()
    };
    let Plan::Write(list) = plan_route(&r, &compiled, gw_parents, &others(30), NOW) else {
        panic!("30 foreign + 2 mimic must fit within 32");
    };
    assert_eq!(list.len(), 32);
    assert_eq!(
        plan_route(&r, &compiled, gw_parents, &others(31), NOW),
        Plan::TooMany
    );
}
