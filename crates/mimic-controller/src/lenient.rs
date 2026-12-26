//! How the controller reads the objects of the cluster (spec §9 "Objects that the controller
//! cannot read").
//!
//! Each object is read alone: one that the controller cannot read does not stop a list.

use std::borrow::Cow;
use std::fmt::Debug;
use std::future::ready;

use futures::{Stream, StreamExt};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::Api;
use kube::runtime::WatchStreamExt;
use kube::runtime::watcher::{self, Event};
use kube::{Client, Resource, ResourceExt};
use serde::de::{DeserializeOwned, Error, IgnoredAny};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

/// An object of the API server, without its `managedFields`: no code reads them, and serde skips
/// them without a parse.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct Lenient<K> {
    object: K,
    /// `false`: the object cannot be read, and `object` has only its [`Identity`].
    #[serde(skip)]
    readable: bool,
}

impl<K> Lenient<K> {
    /// The object. `None` if it cannot be read.
    pub fn read(self) -> Option<K> {
        self.readable.then_some(self.object)
    }
}

#[derive(Deserialize)]
struct Raw {
    #[serde(default)]
    metadata: RawMeta,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

#[derive(Default, Deserialize)]
struct RawMeta {
    #[serde(default, rename = "managedFields")]
    _managed_fields: IgnoredAny,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

/// What is kept of an object that cannot be read: serde skips each other value without a parse.
#[derive(Deserialize)]
struct Named {
    metadata: Identity,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Identity {
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<String>,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    uid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resource_version: Option<String>,
}

/// The object in `text`. `None` if `serde_json` or `K` refuses a value of it.
fn whole<K: DeserializeOwned>(text: &str) -> Option<K> {
    let raw: Raw = serde_json::from_str(text).ok()?;
    let mut object = raw.rest;
    object.insert("metadata".to_string(), Value::Object(raw.metadata.rest));
    K::deserialize(Value::Object(object)).ok()
}

/// An object with the identity in `text` only.
fn named<K: DeserializeOwned>(text: &str) -> Option<K> {
    let Named { metadata } = serde_json::from_str(text).ok()?;
    K::deserialize(json!({ "metadata": metadata })).ok()
}

impl<'de, K: DeserializeOwned> Deserialize<'de> for Lenient<K> {
    /// The text of the object comes first: its end is known, also if a value of it cannot be
    /// parsed. Thus an error stays in one object. The text exists only while serde reads JSON, so
    /// `type` must come before `object` in an event of a watch. The API server writes this order.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Lenient<K>, D::Error> {
        let text = Box::<RawValue>::deserialize(deserializer)?;
        let (object, readable) = match whole(text.get()) {
            Some(object) => (Some(object), true),
            None => (named(text.get()), false),
        };
        // An error of serde can quote a value of the object: no error and no log line holds it.
        let object = object.ok_or_else(|| D::Error::custom("an object without a valid name"))?;
        Ok(Lenient { object, readable })
    }
}

impl<K: Resource> Resource for Lenient<K> {
    type DynamicType = K::DynamicType;
    type Scope = K::Scope;

    /// It decides the header `Accept`.
    fn metadata_api() -> bool {
        K::metadata_api()
    }

    fn kind(dt: &K::DynamicType) -> Cow<'_, str> {
        K::kind(dt)
    }

    fn group(dt: &K::DynamicType) -> Cow<'_, str> {
        K::group(dt)
    }

    fn version(dt: &K::DynamicType) -> Cow<'_, str> {
        K::version(dt)
    }

    fn plural(dt: &K::DynamicType) -> Cow<'_, str> {
        K::plural(dt)
    }

    fn meta(&self) -> &ObjectMeta {
        self.object.meta()
    }

    fn meta_mut(&mut self) -> &mut ObjectMeta {
        self.object.meta_mut()
    }
}

/// Watches the objects `K` of the cluster, with the backoff of `kube`. An object that cannot be read
/// writes one WARN and counts as absent: a list goes on without it, and a change to it is a
/// deletion.
pub fn watch<K>(
    client: Client,
    dt: &K::DynamicType,
    config: watcher::Config,
) -> impl Stream<Item = Result<Event<K>, watcher::Error>> + use<K>
where
    K: Resource + Clone + DeserializeOwned + Debug + Send + 'static,
{
    let kind = K::kind(dt).into_owned();
    let events = watcher::watcher(Api::<Lenient<K>>::all_with(client, dt), config);
    events.default_backoff().filter_map(move |event| {
        ready(match event {
            Ok(Event::Init) => Some(Ok(Event::Init)),
            Ok(Event::InitDone) => Some(Ok(Event::InitDone)),
            Ok(Event::InitApply(found)) => {
                warn_unreadable(&kind, &found);
                found.read().map(|object| Ok(Event::InitApply(object)))
            }
            Ok(Event::Apply(found)) if found.readable => Some(Ok(Event::Apply(found.object))),
            Ok(Event::Apply(found)) => {
                warn_unreadable(&kind, &found);
                Some(Ok(Event::Delete(found.object)))
            }
            Ok(Event::Delete(found)) => Some(Ok(Event::Delete(found.object))),
            Err(error) => Some(Err(error)),
        })
    })
}

fn warn_unreadable<K: Resource>(kind: &str, found: &Lenient<K>) {
    if !found.readable {
        tracing::warn!(
            kind,
            namespace = found.namespace().unwrap_or_default(),
            name = found.name_any(),
            "object not readable, skipped"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use bytes::Bytes;
    use http_body::Frame;
    use http_body_util::{BodyExt, StreamBody};
    use k8s_openapi::api::apps::v1::Deployment;
    use kube::api::DynamicObject;
    use kube::runtime::watcher::Config;

    use super::*;
    use crate::mesh::tests::Lines;
    use crate::mesh::tests_watch::{event, json as answer, scripted};

    const CANARY: &str = "canary-6e02f9d1";
    const REFUSED: &str = "refused-value";

    /// A Deployment. The type refuses it if `replicas` is [`REFUSED`].
    fn deployment(name: &str, replicas: impl Into<Value>) -> Value {
        json!({
            "metadata": {"namespace": "shop", "name": name, "uid": name, "resourceVersion": "7",
                         "annotations": {"note": CANARY},
                         "managedFields": CANARY},
            "spec": {"replicas": replicas.into(), "selector": {}, "template": {}},
        })
    }

    /// A value of 200 levels: `serde_json` skips it, and does not parse it.
    fn nested() -> Value {
        (0..200).fold(json!(1), |inner, _| json!([inner]))
    }

    #[test]
    fn ha_16_managed_fields_are_skipped_without_a_parse() {
        let nested = nested().to_string();
        for skipped in [r#"[{"manager": 1}]"#, "null", r#""text""#, &nested] {
            let text = format!(
                r#"{{"apiVersion": "v1", "kind": "K", "metadata": {{"name": "a", "labels":
                {{"managedFields": "kept"}}, "managedFields": {skipped}}}, "spec": {{"n": 1.5}}}}"#
            );
            let found: Lenient<DynamicObject> = serde_json::from_str(&text).unwrap();
            let object = found.read().expect("readable");
            let want = json!({"apiVersion": "v1", "kind": "K", "spec": {"n": 1.5},
                              "metadata": {"name": "a", "labels": {"managedFields": "kept"}}});
            assert_eq!(serde_json::to_value(object).unwrap(), want);
        }
    }

    #[test]
    fn ha_16_an_object_that_is_not_readable_has_its_identity_only() {
        // The type refuses the first value. The parser refuses the second one, in each part.
        let mut label = deployment("odd", 1);
        label["metadata"]["labels"] = nested();
        for refused in [
            deployment("odd", REFUSED),
            deployment("odd", nested()),
            label,
        ] {
            let text = refused.to_string();
            let found: Lenient<Deployment> = serde_json::from_str(&text).unwrap();
            let want = json!({"namespace": "shop", "name": "odd", "uid": "odd",
                              "resourceVersion": "7"});
            assert_eq!(serde_json::to_value(found.meta()).unwrap(), want);
            assert_eq!(found.read(), None);
        }
        let error =
            serde_json::from_value::<Lenient<Deployment>>(json!({"metadata": {"name": [CANARY]}}));
        let error = error.unwrap_err().to_string();
        assert_eq!(error, "an object without a valid name");
    }

    /// Each event as a word, with the name of its object.
    fn word(event: Result<Event<Deployment>, watcher::Error>) -> String {
        match event.expect("no error") {
            Event::Init => "init".to_string(),
            Event::InitApply(o) => format!("list {}", o.name_any()),
            Event::InitDone => "done".to_string(),
            Event::Apply(o) => format!("apply {}", o.name_any()),
            Event::Delete(o) => format!("delete {}", o.name_any()),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ha_16_one_object_that_is_not_readable_does_not_stop_a_watch() {
        let lines = Lines::default();
        let subscriber = tracing_subscriber::fmt().json().with_writer(lines.clone());
        let _guard = tracing::subscriber::set_default(subscriber.finish());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let client = scripted(&seen, |uri| {
            if !uri.query().unwrap_or("").contains("watch=true") {
                let items = [
                    deployment("a", 1),
                    deployment("odd", REFUSED),
                    deployment("nested", nested()),
                    deployment("b", 2),
                ];
                return answer(
                    200,
                    &json!({"apiVersion": "apps/v1", "kind": "DeploymentList",
                            "metadata": {"resourceVersion": "7"}, "items": items}),
                );
            }
            let events = [
                ("MODIFIED", deployment("a", REFUSED)),
                ("MODIFIED", deployment("a", 1)),
                ("MODIFIED", deployment("a", nested())),
                ("MODIFIED", deployment("a", 1)),
                ("DELETED", deployment("a", REFUSED)),
                ("ADDED", deployment("c", 1)),
            ]
            .map(|(kind, object)| event(kind, &object));
            let frames = futures::stream::iter(events.map(|e| Ok(Frame::data(Bytes::from(e)))));
            let open = frames.chain(futures::stream::pending());
            http::Response::new(StreamBody::new(open).boxed_unsync())
        });
        let events = watch::<Deployment>(client, &(), Config::default());
        let got = events.take(10).map(word).collect::<Vec<_>>();
        let got = tokio::time::timeout(Duration::from_secs(60), got).await;
        let want = [
            "init", "list a", "list b", "done", "delete a", "apply a", "delete a", "apply a",
            "delete a", "apply c",
        ];
        assert_eq!(got.expect("10 events"), want);
        assert_eq!(seen.lock().unwrap().len(), 2, "one list and one watch");

        // One line for each time that the object is read, with its name only.
        let line = "\"message\":\"object not readable, skipped\",\"kind\":\"Deployment\",\"namespace\":\"shop\"";
        assert_eq!(lines.count(line), 4);
        assert_eq!(lines.count("\"name\":\"odd\"}"), 1);
        assert_eq!(lines.count("\"name\":\"nested\"}"), 1);
        assert_eq!(lines.count("\"name\":\"a\"}"), 2);
        assert_eq!((lines.count(CANARY), lines.count(REFUSED)), (0, 0));
    }

    #[test]
    fn ha_16_the_type_asks_for_the_same_representation() {
        use kube::core::PartialObjectMeta;
        assert!(Lenient::<PartialObjectMeta<Deployment>>::metadata_api());
        assert!(!Lenient::<Deployment>::metadata_api());
    }
}
