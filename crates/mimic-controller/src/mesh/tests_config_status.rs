//! CRV-03: the conditions of a `MimicConfig` in the cluster (spec §7.16), with a fake of the API
//! server that holds one object, applies the conditions by type and counts the requests.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kube::api::DynamicObject;
use serde_json::{Value, json};

use super::status::{self, ApplyFuture, StatusSink};
use super::tests::{hub, key, put_deployment, synced};
use super::{Event, Hub, MeshConfig, convert};

const T1: &str = "2026-12-29T10:00:00Z";
const T2: &str = "2026-12-29T10:00:01Z";
const T3: &str = "2026-12-29T11:00:00Z";

/// The API server: the `MimicConfig` `shop/c`, whose Deployment target is `cart`.
struct Cluster {
    object: Mutex<Value>,
    requests: Mutex<usize>,
    fail: Mutex<bool>,
}

impl Cluster {
    fn new(destinations: &[&str]) -> Cluster {
        let cluster = Cluster {
            object: Mutex::new(json!({
                "apiVersion": "mimic.platform.io/v1alpha1", "kind": "MimicConfig",
                "metadata": {"namespace": "shop", "name": "c", "uid": "u", "generation": 0,
                             "resourceVersion": "0", "creationTimestamp": "2026-12-29T09:00:00Z"},
            })),
            requests: Mutex::default(),
            fail: Mutex::default(),
        };
        cluster.edit(destinations);
        cluster
    }

    /// A user writes the spec.
    fn edit(&self, destinations: &[&str]) {
        let mut object = self.object.lock().unwrap();
        let destinations: Vec<_> = destinations
            .iter()
            .map(|name| json!({"namespace": "risk", "name": name}))
            .collect();
        object["spec"] = json!({
            "targetRefs": [{"group": "apps", "kind": "Deployment", "name": "cart"}],
            "destinations": destinations,
        });
        let generation = object["metadata"]["generation"].as_i64().unwrap();
        object["metadata"]["generation"] = json!(generation + 1);
        next_version(&mut object);
    }

    fn typed(&self) -> DynamicObject {
        serde_json::from_value(self.object.lock().unwrap().clone()).unwrap()
    }

    /// The watch of `hub` delivers the object.
    fn deliver(&self, hub: &Hub) {
        let (key, value) = convert::config_and_status(&self.typed()).unwrap();
        let (config, status) = Event::Apply(key, value).split();
        hub.feed_configs(config);
        hub.feed_config_status(status);
        hub.publish_now();
    }

    /// The condition `kind`, as the API server holds it.
    fn condition(&self, kind: &str) -> Value {
        let object = self.object.lock().unwrap();
        let conditions = object["status"]["conditions"].as_array().unwrap();
        let mut found = conditions.iter().filter(|c| c["type"] == kind);
        let condition = found.next().expect("the condition").clone();
        assert!(found.next().is_none(), "{kind} is there twice");
        condition
    }

    fn since(&self, kind: &str) -> String {
        self.condition(kind)["lastTransitionTime"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn requests(&self) -> usize {
        *self.requests.lock().unwrap()
    }
}

fn next_version(object: &mut Value) {
    let version = &mut object["metadata"]["resourceVersion"];
    let next = version.as_str().unwrap().parse::<u64>().unwrap() + 1;
    *version = json!(next.to_string());
}

impl StatusSink for Cluster {
    fn apply<'a>(&'a self, ns: &'a str, name: &'a str, body: &'a Value) -> ApplyFuture<'a> {
        Box::pin(async move {
            *self.requests.lock().unwrap() += 1;
            if *self.fail.lock().unwrap() {
                return Err("boom".to_string());
            }
            assert_eq!((ns, name), ("shop", "c"));
            let mut object = self.object.lock().unwrap();
            let mut held = object["status"]["conditions"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for condition in body["status"]["conditions"].as_array().unwrap() {
                match held.iter_mut().find(|c| c["type"] == condition["type"]) {
                    Some(c) => *c = condition.clone(),
                    None => held.push(condition.clone()),
                }
            }
            if object["status"]["conditions"] != json!(held) {
                object["status"] = json!({"conditions": held});
                next_version(&mut object);
            }
            Ok(())
        })
    }
}

/// A controller process with the Deployment `cart`, whose watch listed the object.
fn controller(cluster: &Cluster) -> Arc<Hub> {
    let hub = hub(MeshConfig::default());
    synced(&hub);
    put_deployment(&hub, "shop", "cart");
    cluster.deliver(&hub);
    hub
}

#[tokio::test]
async fn crv_03_each_condition_has_the_six_fields_and_an_empty_message_is_present() {
    let cluster = Cluster::new(&["scoring"]);
    let hub = controller(&cluster);
    assert!(
        status::pass(&hub, &mut Default::default(), &cluster, T1)
            .await
            .is_none()
    );
    assert_eq!(
        cluster.condition("Accepted"),
        json!({"type": "Accepted", "status": "True", "reason": "Accepted", "message": "",
               "observedGeneration": 1, "lastTransitionTime": T1})
    );
    let refs = cluster.condition("ResolvedRefs");
    let mut fields: Vec<_> = refs.as_object().unwrap().keys().cloned().collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "lastTransitionTime",
            "message",
            "observedGeneration",
            "reason",
            "status",
            "type"
        ]
    );
    assert_eq!(
        (&refs["status"], &refs["reason"]),
        (&json!("False"), &json!("RefNotPermitted"))
    );
}

#[tokio::test]
async fn crv_03_only_a_change_of_the_status_moves_the_transition_time_of_that_condition() {
    let cluster = Cluster::new(&["scoring"]);
    let hub = controller(&cluster);
    let mut sent = Default::default();
    assert!(status::pass(&hub, &mut sent, &cluster, T1).await.is_none());
    cluster.deliver(&hub);

    // `Accepted` goes from True to False.
    hub.feed_deployments(Event::Delete(key("shop", "cart")));
    hub.publish_now();
    assert!(status::pass(&hub, &mut sent, &cluster, T2).await.is_none());
    assert_eq!(cluster.condition("Accepted")["reason"], "TargetNotFound");
    assert_eq!(cluster.since("Accepted"), T2);
    assert_eq!(cluster.since("ResolvedRefs"), T1);
    cluster.deliver(&hub);

    // Only the message of `ResolvedRefs` changes.
    let before = cluster.condition("ResolvedRefs")["message"].clone();
    cluster.edit(&["scoring", "other"]);
    cluster.deliver(&hub);
    assert!(status::pass(&hub, &mut sent, &cluster, T3).await.is_none());
    let refs = cluster.condition("ResolvedRefs");
    assert_ne!(refs["message"], before, "the message did not change");
    assert_eq!(refs["observedGeneration"], 2);
    assert_eq!(cluster.since("ResolvedRefs"), T1);
    assert_eq!(cluster.since("Accepted"), T2);
    assert_eq!(cluster.requests(), 3);
}

#[tokio::test]
async fn crv_03_two_controllers_end_with_one_time_and_send_nothing_more() {
    let cluster = Cluster::new(&[]);
    let (a, b) = (controller(&cluster), controller(&cluster));
    let (mut sent_a, mut sent_b) = (Default::default(), Default::default());
    // Both read the object without a status, so both apply it, a second apart.
    assert!(status::pass(&a, &mut sent_a, &cluster, T1).await.is_none());
    assert!(status::pass(&b, &mut sent_b, &cluster, T2).await.is_none());
    // Before the watch delivers the result, a pass does not send the same thing again.
    assert!(status::pass(&a, &mut sent_a, &cluster, T3).await.is_none());
    assert_eq!(cluster.requests(), 2);
    cluster.deliver(&a);
    cluster.deliver(&b);
    assert!(status::pass(&a, &mut sent_a, &cluster, T3).await.is_none());
    assert!(status::pass(&b, &mut sent_b, &cluster, T3).await.is_none());
    assert_eq!(cluster.requests(), 2);
    assert_eq!(cluster.since("Accepted"), T2);
}

#[tokio::test]
async fn crv_03_a_new_controller_keeps_the_transition_times_that_it_lists() {
    let cluster = Cluster::new(&["scoring"]);
    let old = controller(&cluster);
    assert!(
        status::pass(&old, &mut Default::default(), &cluster, T1)
            .await
            .is_none()
    );

    let new = controller(&cluster);
    let mut sent = Default::default();
    assert!(status::pass(&new, &mut sent, &cluster, T3).await.is_none());
    assert_eq!(cluster.requests(), 1, "nothing changed");
    // Its first apply keeps the times too.
    cluster.edit(&["other"]);
    cluster.deliver(&new);
    assert!(status::pass(&new, &mut sent, &cluster, T3).await.is_none());
    assert_eq!(cluster.requests(), 2);
    assert_eq!(cluster.condition("Accepted")["observedGeneration"], 2);
    for kind in ["Accepted", "ResolvedRefs"] {
        assert_eq!(cluster.since(kind), T1, "{kind}");
    }
}

#[tokio::test(start_paused = true)]
async fn crv_03_the_writer_follows_the_watch_and_tries_a_failed_apply_again() {
    let cluster = Arc::new(Cluster::new(&[]));
    let hub = controller(&cluster);
    *cluster.fail.lock().unwrap() = true;
    tokio::spawn(status::run(hub.clone(), cluster.clone()));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(cluster.requests(), 1);
    *cluster.fail.lock().unwrap() = false;
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(cluster.requests(), 2);
    assert_eq!(cluster.condition("Accepted")["status"], "True");

    // Somebody empties the status: the event of the watch is enough, the config is the same.
    tokio::time::sleep(Duration::from_secs(30)).await;
    {
        let mut object = cluster.object.lock().unwrap();
        object["status"] = json!({});
        next_version(&mut object);
    }
    let (key, (_, observed)) = convert::config_and_status(&cluster.typed()).unwrap();
    hub.feed_config_status(Event::Apply(key, observed));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(cluster.requests(), 3);
    assert_eq!(cluster.condition("Accepted")["status"], "True");
}

#[tokio::test]
async fn crv_03_a_status_of_another_generation_than_the_config_waits() {
    let cluster = Cluster::new(&["scoring"]);
    let hub = controller(&cluster);
    let mut sent = Default::default();
    // The status of generation 2 is there before the spec of generation 2.
    cluster.edit(&["other"]);
    let (key, value) = convert::config_and_status(&cluster.typed()).unwrap();
    let (config, observed) = Event::Apply(key, value).split();
    hub.feed_config_status(observed);
    hub.publish_now();
    assert!(status::pass(&hub, &mut sent, &cluster, T1).await.is_none());
    assert_eq!(cluster.requests(), 0);
    hub.feed_configs(config);
    hub.publish_now();
    assert!(status::pass(&hub, &mut sent, &cluster, T1).await.is_none());
    assert_eq!(cluster.requests(), 1);
    assert_eq!(cluster.condition("Accepted")["observedGeneration"], 2);
}

/// The watch of each hub delivers each new version of the object after 5 ms.
async fn watch(cluster: Arc<Cluster>, hubs: [Arc<Hub>; 2]) {
    let mut seen = Value::Null;
    loop {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let object = cluster.typed();
        let version = json!(object.metadata.resource_version);
        if version == seen {
            continue;
        }
        seen = version;
        for hub in &hubs {
            let (key, (_, observed)) = convert::config_and_status(&object).unwrap();
            hub.feed_config_status(Event::Apply(key, observed));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn crv_03_two_controllers_that_do_not_agree_write_every_30_seconds_at_most() {
    let cluster = Arc::new(Cluster::new(&[]));
    let (a, b) = (controller(&cluster), controller(&cluster));
    // `b` does not know the Deployment.
    b.feed_deployments(Event::Delete(key("shop", "cart")));
    b.publish_now();
    for hub in [&a, &b] {
        tokio::spawn(status::run(hub.clone(), cluster.clone()));
    }
    tokio::spawn(watch(cluster.clone(), [a.clone(), b.clone()]));
    tokio::time::sleep(Duration::from_secs(29)).await;
    assert_eq!(cluster.requests(), 2);
    tokio::time::sleep(Duration::from_secs(271)).await;
    let requests = cluster.requests();
    assert!(
        (12..=22).contains(&requests),
        "{requests} requests in 300 s"
    );

    // A new result does not wait, and then nothing more is sent.
    put_deployment(&b, "shop", "cart");
    b.publish_now();
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(cluster.condition("Accepted")["status"], "True");
    let settled = cluster.requests();
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(cluster.requests(), settled);
}
