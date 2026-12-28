//! MTL-58: the pod cache, and its watch against a scripted API server.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use http_body::Frame;
use http_body_util::{BodyExt, StreamBody};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use mimic_core::Mode;
use serde_json::{Value, json};

use super::pods::{Owner, OwnerKind, PLAIN_PROBES_MAX, Pod, convert};
use super::tests::{Lines, hub, key, put_service, svc, synced};
use super::tests_watch::{Body, event, json as answer};
use super::{Answer, Event, Hub, MeshConfig, watch as reflectors};

const CANARY: &str = "canary-51f0be7a";
/// The namespace of the controller.
const OWN: &str = "mimic-system";

/// The metadata of a marked pod of the Deployment `cart`, as the API server gives it.
fn metadata(name: &str, uid: &str) -> Value {
    json!({
        "namespace": "shop", "name": name, "uid": uid, "resourceVersion": "7",
        "creationTimestamp": "2026-12-24T10:00:00Z",
        "labels": {
            "app": CANARY,
            "mimic.platform.io/application": CANARY,
            "mimic.platform.io/gateway": "web",
            "mimic.platform.io/mesh-tls": "1",
            "pod-template-hash": "7d9f",
            "rollouts-pod-template-hash": "5c4b",
        },
        "annotations": {
            "mimic.platform.io/mesh-application": "cart",
            "mimic.platform.io/mesh-skipped": CANARY,
            "mimic.platform.io/plain-probes": "app/readiness",
            "example.com/secret": CANARY,
        },
        "ownerReferences": [
            {"apiVersion": "example.com/v1", "kind": "Audit", "name": CANARY, "uid": CANARY},
            {"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "cart-7d9f", "uid": CANARY,
             "controller": true},
        ],
        "finalizers": [CANARY],
        "managedFields": [{"manager": CANARY, "operation": "Update", "apiVersion": "v1",
                           "fieldsType": "FieldsV1", "fieldsV1": {"f:metadata": {}}}],
    })
}

fn converted(metadata: Value) -> Pod {
    let meta: ObjectMeta = serde_json::from_value(metadata).unwrap();
    convert(&meta, OWN).expect("a pod").1
}

#[test]
fn mtl_58_the_cache_holds_only_the_fields_of_the_spec() {
    let meta: ObjectMeta = serde_json::from_value(metadata("cart-7d9f-x", "u1")).unwrap();
    let (found, pod) = convert(&meta, OWN).unwrap();
    assert_eq!(found, key("shop", "cart-7d9f-x"));
    let want = Pod {
        uid: "u1".into(),
        created: 1_798_106_400,
        application: Some("cart".into()),
        receiver: Some("1".into()),
        plain_probes: Some("app/readiness".into()),
        owner: Some(Owner {
            kind: OwnerKind::ReplicaSet,
            name: "cart-7d9f".into(),
        }),
        template_hash: Some("7d9f".into()),
        rollout_hash: Some("5c4b".into()),
        gateway: Some("web".into()),
        injected: false,
        deployment: Some("cart".into()),
    };
    assert_eq!(pod, want);
    assert!(!format!("{pod:?}").contains(CANARY));

    // A pod with no metadata of a user.
    let bare = converted(json!({"namespace": "shop", "name": "p", "uid": "u2"}));
    let nothing = Pod {
        uid: "u2".into(),
        created: 0,
        application: None,
        receiver: None,
        plain_probes: None,
        owner: None,
        template_hash: None,
        rollout_hash: None,
        gateway: None,
        injected: false,
        deployment: None,
    };
    assert_eq!(bare, nothing);
    for absent in ["namespace", "name", "uid"] {
        let mut meta = metadata("p", "u3");
        meta[absent] = json!("");
        let meta: ObjectMeta = serde_json::from_value(meta).unwrap();
        assert_eq!(convert(&meta, OWN), None, "{absent}");
    }
}

#[test]
fn mtl_58_a_value_that_a_user_writes_has_a_bound_in_the_cache() {
    // The API server accepts 256 KiB of annotations, and an owner name of any length.
    let long = "a".repeat(200 * 1024);
    let marked = |value: &str| {
        let mut meta = metadata("p", "u");
        meta["annotations"]["mimic.platform.io/mesh-application"] = json!(value);
        converted(meta).application
    };
    assert_eq!(marked(&long), None);
    for wrong in ["", "Cart", "mimic_load", "-cart", "cart/pay"] {
        assert_eq!(marked(wrong), None, "{wrong:?}");
    }
    // One label can have more than 63 characters: Kubernetes checks the whole length only.
    let longest = "a".repeat(253);
    assert_eq!(marked(&longest), Some(longest.clone()));
    assert_eq!(marked(&"a".repeat(254)), None);

    let owned = |kind: &str, api: &str, name: &str, controller: bool| {
        let mut meta = metadata("p", "u");
        meta["ownerReferences"] = json!([{"apiVersion": api, "kind": kind, "name": name,
                                          "uid": "o", "controller": controller}]);
        converted(meta).owner.map(|o| (o.kind, o.name))
    };
    let db = Some((OwnerKind::StatefulSet, "db".to_string()));
    assert_eq!(owned("StatefulSet", "apps/v1", "db", true), db);
    assert_eq!(owned("StatefulSet", "apps/v1", "db", false), None);
    assert_eq!(owned("StatefulSet", "example.com/v1", "db", true), None);
    assert_eq!(owned("ReplicaSet", "apps/v1", &long, true), None);
    let replica_set = format!("{}-7d9f8c6b54", "d".repeat(53));
    assert_eq!(
        owned("ReplicaSet", "apps/v1", &replica_set, true),
        Some((OwnerKind::ReplicaSet, replica_set.clone()))
    );
    assert_eq!(owned("DaemonSet", "apps/v1", "agent", true), None);
    assert_eq!(owned(&long, "apps/v1", "db", true), None);

    let probes = |value: &str| {
        let mut meta = metadata("p", "u");
        meta["annotations"]["mimic.platform.io/plain-probes"] = json!(value);
        converted(meta).plain_probes.unwrap()
    };
    let fits = "p".repeat(PLAIN_PROBES_MAX);
    assert_eq!(probes(&fits), fits);
    assert_eq!(probes(&format!("{fits}x")), fits);
    assert_eq!(probes(&long).capacity(), PLAIN_PROBES_MAX);
    // A character of 2 bytes over the bound is left out whole.
    let wide = format!("{}é", "p".repeat(PLAIN_PROBES_MAX - 1));
    assert_eq!(probes(&wide), "p".repeat(PLAIN_PROBES_MAX - 1));
}

#[test]
fn mtl_57_the_cache_holds_no_mark_of_an_excluded_namespace() {
    let marks = |namespace: &str| {
        let mut meta = metadata("p", "u");
        meta["namespace"] = json!(namespace);
        let pod = converted(meta);
        // Only the marks are absent. The rule of a gateway pod does not read them.
        let mut rest = pod.clone();
        (rest.application, rest.receiver) = (Some("cart".into()), Some("1".into()));
        assert_eq!(rest, converted(metadata("p", "u")), "{namespace}");
        (pod.application, pod.receiver)
    };
    // The policy does not check the marks of these namespaces.
    for namespace in [OWN, "kube-system", "kube-public", "kube-node-lease"] {
        assert_eq!(marks(namespace), (None, None), "{namespace}");
    }
    for namespace in ["shop", "mimic", "mimic-system-2"] {
        let both = (Some("cart".to_string()), Some("1".to_string()));
        assert_eq!(marks(namespace), both, "{namespace}");
    }
}

/// The rows of MTL-56, which give the mark that the webhook writes.
const ROWS: &str = include_str!("../../../mimic-core/tests/fixtures/mesh-application.json");

#[test]
fn mtl_58_the_cache_keeps_each_application_that_the_webhook_gives() {
    let rows: Vec<Value> = serde_json::from_str(ROWS).unwrap();
    let mut names = 0;
    for row in &rows {
        let Some(application) = row["application"].as_str() else {
            continue;
        };
        let mut meta = metadata("p", "u");
        meta["labels"] = row["labels"].clone();
        meta["ownerReferences"] = row["ownerReferences"].clone();
        meta["annotations"]["mimic.platform.io/mesh-application"] = json!(application);
        let pod = converted(meta);
        assert_eq!(
            pod.application.as_deref(),
            Some(application),
            "{}",
            row["name"]
        );
        let owners = row["ownerReferences"].as_array().unwrap();
        let owner = owners.iter().find(|o| o["controller"] == true);
        let owner = owner.and_then(|o| o["name"].as_str());
        // The API server refuses a longer name of a ReplicaSet.
        let owner = owner.filter(|name| name.len() <= 253);
        assert_eq!(
            pod.owner.map(|o| o.name).as_deref(),
            owner,
            "{}",
            row["name"]
        );
        names += 1;
    }
    assert!(names > 10, "{names} rows with an application");
}

fn pod(uid: &str) -> Pod {
    converted(metadata("p", uid))
}

/// `mimic_mesh_objects{kind="pod"}`; `None` while the series does not exist.
fn gauge(hub: &Hub) -> Option<i64> {
    let label = super::metrics::label("kind", "pod");
    hub.metrics().objects.get(&label).map(|g| g.get())
}

#[test]
fn mtl_58_a_list_replaces_the_cache_when_it_is_complete() {
    let hub = hub(MeshConfig::default());
    let get = |name: &str, uid: &str| hub.pod("shop", name, uid).is_some();
    hub.feed_pods(Event::Init);
    hub.feed_pods(Event::InitApply(key("shop", "a"), pod("a1")));
    // The list is not complete: the certificate route must not answer that a pod has no mark.
    assert!(!get("a", "a1"));
    assert_eq!(gauge(&hub), None, "no series before the first list");
    hub.feed_pods(Event::InitApply(key("shop", "b"), pod("b1")));
    hub.feed_pods(Event::InitDone);
    assert!(get("a", "a1") && get("b", "b1"));
    assert_eq!(gauge(&hub), Some(2));

    // After a gap, the new list does not hold `a`, which vanished in the meantime.
    hub.feed_pods(Event::Init);
    hub.feed_pods(Event::InitApply(key("shop", "b"), pod("b2")));
    assert!(get("a", "a1") && get("b", "b1"), "the old content is kept");
    hub.feed_pods(Event::InitDone);
    assert!(!get("a", "a1") && !get("b", "b1") && get("b", "b2"));
    assert_eq!(gauge(&hub), Some(1));

    // The three values must agree: a pod with the name of a deleted pod is another pod.
    let found = hub.pod("shop", "b", "b2");
    assert_eq!(found, Some(pod("b2")));
    assert_eq!(hub.pod("risk", "b", "b2"), None);
    assert_eq!(hub.pod("shop", "b", ""), None);
}

/// One request that the fake API server got: the method, the URI and the header `accept`.
type Seen = (String, String, String);

/// The pods of a fake API server. `refused` answers `403`, as RBAC does.
#[derive(Default)]
struct Cluster {
    refused: bool,
    pods: Vec<Value>,
    seen: Vec<Seen>,
    /// The watch that is open.
    events: Option<UnboundedSender<Bytes>>,
}

type Shared = Arc<Mutex<Cluster>>;

fn object(metadata: &Value) -> Value {
    json!({"apiVersion": "meta.k8s.io/v1", "kind": "PartialObjectMetadata", "metadata": metadata})
}

fn respond(cluster: &Shared, request: &http::Request<kube::client::Body>) -> http::Response<Body> {
    let mut cluster = cluster.lock().unwrap();
    let accept = request.headers()[http::header::ACCEPT].to_str().unwrap();
    cluster.seen.push((
        request.method().to_string(),
        request.uri().to_string(),
        accept.to_string(),
    ));
    if cluster.refused {
        let message = "pods is forbidden: User \"system:serviceaccount:mimic-system:mimic-controller\" \
                       cannot list resource \"pods\" in API group \"\" at the cluster scope";
        return answer(
            403,
            &json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
                    "message": message, "reason": "Forbidden", "details": {"kind": "pods"},
                    "code": 403}),
        );
    }
    if !request.uri().to_string().contains("watch=true") {
        let items: Vec<Value> = cluster.pods.iter().map(object).collect();
        return answer(
            200,
            &json!({"apiVersion": "meta.k8s.io/v1", "kind": "PartialObjectMetadataList",
                    "metadata": {"resourceVersion": "10"}, "items": items}),
        );
    }
    let (sender, events) = unbounded::<Bytes>();
    cluster.events = Some(sender);
    let frames = futures::StreamExt::map(events, |line| Ok::<_, Infallible>(Frame::data(line)));
    http::Response::new(StreamBody::new(frames).boxed_unsync())
}

fn client(cluster: &Shared) -> kube::Client {
    let cluster = cluster.clone();
    let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
        let response = respond(&cluster, &request);
        async move { Ok::<_, Infallible>(response) }
    });
    kube::Client::new(service, "default")
}

/// Sends one event on the open watch, and gives the hub the time to read it.
async fn send(cluster: &Shared, kind: &str, object: Value) {
    let line = event(kind, &object);
    let sender = cluster.lock().unwrap().events.clone().expect("a watch");
    sender.unbounded_send(line.into()).unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
}

#[tokio::test(start_paused = true)]
async fn mtl_58_the_watch_asks_for_metadata_and_a_pod_that_ends_leaves_the_cache() {
    let cluster = Shared::default();
    cluster.lock().unwrap().pods = vec![metadata("a", "a1"), metadata("b", "b1")];
    let hub = hub(MeshConfig::default());
    let watching = tokio::spawn(reflectors::pods(
        client(&cluster),
        hub.clone(),
        OWN.to_string(),
    ));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let get = |name: &str, uid: &str| hub.pod("shop", name, uid).is_some();
    assert!(get("a", "a1") && get("b", "b1"));
    let seen = cluster.lock().unwrap().seen.clone();
    assert_eq!(seen.len(), 2, "one list and one watch: {seen:?}");
    for ((method, uri, accept), as_kind) in seen
        .iter()
        .zip(["PartialObjectMetadataList;", "PartialObjectMetadata;"])
    {
        assert_eq!(method, "GET");
        assert!(uri.contains("/api/v1/pods?"), "{uri}");
        let selector = "fieldSelector=status.phase%21%3DSucceeded%2Cstatus.phase%21%3DFailed";
        assert!(uri.contains(selector), "{uri}");
        assert!(
            accept.contains(&format!("application/json;as={as_kind}g=meta.k8s.io;v=v1")),
            "{accept}"
        );
        // The API server gives the first type of the list that it knows.
        assert!(!accept.contains(','), "{accept}");
    }

    // 50 pods of 256 KiB of annotations are one page.
    let parameters = seen[0].1.split_once('?').unwrap().1;
    assert!(
        parameters.split('&').any(|p| p == "limit=50"),
        "{parameters}"
    );

    // A pod that does not match the selector any more is a DELETED event, as a deletion.
    send(&cluster, "DELETED", object(&metadata("a", "a1"))).await;
    assert!(!get("a", "a1") && get("b", "b1"));
    // The name comes back with another UID.
    send(&cluster, "ADDED", object(&metadata("a", "a2"))).await;
    assert!(!get("a", "a1") && get("a", "a2"));
    // A change of the marks replaces the entry.
    let mut changed = metadata("b", "b1");
    changed["annotations"] = json!({});
    send(&cluster, "MODIFIED", object(&changed)).await;
    assert_eq!(hub.pod("shop", "b", "b1").unwrap().application, None);
    assert_eq!(gauge(&hub), Some(2));

    // A gap: the API server does not have the events any more. `b` was deleted in this time.
    cluster.lock().unwrap().pods = vec![metadata("a", "a2")];
    let gone = json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                      "reason": "Expired", "message": "too old resource version", "code": 410});
    send(&cluster, "ERROR", gone).await;
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert!(get("a", "a2") && !get("b", "b1"));
    assert_eq!(gauge(&hub), Some(1));
    assert!(!watching.is_finished());
}

#[tokio::test(start_paused = true)]
async fn mtl_58_a_refused_watch_stops_no_view_and_starts_again_with_the_permission() {
    let lines = Lines::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(lines.clone())
            .finish(),
    );
    let cluster = Shared::default();
    cluster.lock().unwrap().refused = true;
    cluster.lock().unwrap().pods = vec![metadata("a", "a1")];
    let hub = hub(MeshConfig::default());
    // Sync all watches except pods so the refused pod watch is the only missing list.
    hub.feed_services(Event::Init);
    hub.feed_services(Event::InitDone);
    hub.feed_slices(Event::Init);
    hub.feed_slices(Event::InitDone);
    hub.feed_configs(Event::Init);
    hub.feed_configs(Event::InitDone);
    hub.feed_deployments(Event::Init);
    hub.feed_deployments(Event::InitDone);
    hub.feed_grants(Event::Init);
    hub.feed_grants(Event::InitDone);
    hub.feed_routes(Event::Init);
    hub.feed_routes(Event::InitDone);
    put_service(&hub, svc("shop", "cart", "10.0.0.1"));
    tokio::spawn(reflectors::pods(
        client(&cluster),
        hub.clone(),
        OWN.to_string(),
    ));
    tokio::time::sleep(Duration::from_secs(300)).await;
    hub.publish_now();
    let mode = || Mode::Mock;
    for fmt in [1, 2] {
        let view = hub
            .answer_format("shop", "p", "cart", fmt, &mode, &[], &|| ())
            .await;
        assert!(
            matches!(view, Answer::NotReady),
            "from step 11, format={fmt} must wait for pods"
        );
    }
    assert_eq!(gauge(&hub), None);
    // One request and one line each 10 s.
    let tries = cluster.lock().unwrap().seen.len();
    assert!((29..=31).contains(&tries), "{tries} requests in 300 s");
    let line = "\"level\":\"WARN\",\"fields\":{\"message\":\"mesh watch error\"";
    assert_eq!(lines.count(line), tries);
    // The line names the permission that is absent.
    assert!(lines.count("cannot list resource") >= tries);

    // The new ClusterRole.
    cluster.lock().unwrap().refused = false;
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert!(hub.pod("shop", "a", "a1").is_some());
    assert_eq!(gauge(&hub), Some(1));
    hub.publish_now();
    let view = hub
        .answer_format("shop", "p", "cart", 2, &mode, &[], &|| ())
        .await;
    let Answer::View(entry) = view else {
        panic!("expected view after pod watch recovers");
    };
    assert!(entry.json.contains("10.0.0.1"), "{}", entry.json);
}

#[tokio::test(start_paused = true)]
async fn mtl_58_a_change_of_a_pod_publishes_a_new_epoch() {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    tokio::spawn(hub.clone().run());
    tokio::task::yield_now().await;
    hub.dirty();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let epoch = hub.published().epoch;
    assert!(epoch > 0 && hub.published().synced);
    hub.feed_pods(Event::Apply(key("shop", "a"), pod("a1")));
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(hub.published().epoch > epoch);
}

#[test]
fn mwc_05_pod_cache_tracks_injected_and_deployment_for_expected_pods() {
    let mut injected_meta = metadata("cart-7d9f-a", "u-inj");
    injected_meta["annotations"]["mimic.platform.io/injected"] = json!("1.0.0");
    let injected_pod = converted(injected_meta);
    assert!(
        injected_pod.injected,
        "non-empty injected annotation marks pod injected"
    );
    assert_eq!(
        injected_pod.deployment.as_deref(),
        Some("cart"),
        "deployment should be derived from ReplicaSet owner and pod-template-hash"
    );

    let mut fail_open_meta = metadata("cart-7d9f-b", "u-open");
    fail_open_meta["annotations"]["mimic.platform.io/injected"] = json!("");
    let fail_open_pod = converted(fail_open_meta);
    assert!(
        !fail_open_pod.injected,
        "empty injected annotation must count as uninjected"
    );
    assert_eq!(
        fail_open_pod.deployment.as_deref(),
        Some("cart"),
        "fail-open pod still belongs to Deployment cart"
    );

    let bare_pod = converted(json!({"namespace": "shop", "name": "bare", "uid": "u-bare"}));
    assert!(!bare_pod.injected, "pod without annotation is not injected");
    assert_eq!(
        bare_pod.deployment, None,
        "pod without ReplicaSet owner has no deployment"
    );

    let hub = hub(MeshConfig::default());
    let (unsynced, list) = hub.expected_pods("shop", "cart");
    assert!(!unsynced, "pod cache must report unsynced before InitDone");
    assert!(
        list.is_empty(),
        "unsynced cache must return empty expected list"
    );

    hub.feed_pods(Event::Init);
    hub.feed_pods(Event::InitApply(key("shop", "cart-7d9f-a"), injected_pod));
    hub.feed_pods(Event::InitApply(key("shop", "cart-7d9f-b"), fail_open_pod));
    hub.feed_pods(Event::InitApply(key("shop", "bare"), bare_pod));
    hub.feed_pods(Event::InitDone);

    let (synced_ok, list) = hub.expected_pods("shop", "cart");
    assert!(synced_ok, "pod cache must report synced after InitDone");
    assert_eq!(
        list.len(),
        2,
        "only the two cart Deployment pods should be returned"
    );
    assert_eq!(
        list[0].name, "cart-7d9f-a",
        "expected pods should be ordered deterministically"
    );
    assert!(list[0].injected, "cart-7d9f-a should be marked injected");
    assert_eq!(
        list[1].name, "cart-7d9f-b",
        "second pod should be cart-7d9f-b"
    );
    assert!(!list[1].injected, "cart-7d9f-b should be marked uninjected");
}
