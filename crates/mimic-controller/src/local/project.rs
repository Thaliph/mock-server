//! The set of workloads of a compose project (spec §7.12): it has the place of the API server. It
//! gives each object its generation, holds its status, and fills the caches that the watches fill
//! in a cluster.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use kube::api::{DynamicObject, ObjectMeta};
use mimic_core::mock::Applied;
use serde_json::{Value, json};

use super::NAMESPACE;
use crate::resources::{Resource, ResourceCache};
use crate::status::{ApplyFuture, DeploymentReader, ReadFuture, Ready, StatusSink, status_body};
use crate::workloads::{self, WorkloadCache};

const KIND: &str = "MimicWorkload";

pub struct Project {
    cache: Arc<WorkloadCache>,
    resources: Arc<ResourceCache>,
    /// By `metadata.name`.
    objects: Mutex<BTreeMap<String, DynamicObject>>,
}

impl Project {
    pub fn new(cache: Arc<WorkloadCache>, resources: Arc<ResourceCache>) -> Project {
        // Marks the cache as synced.
        cache.replace([]);
        Project {
            cache,
            resources,
            objects: Mutex::default(),
        }
    }

    /// Replaces the set by `items`, the name and the `spec` of each one.
    pub fn set(&self, items: Vec<(String, Value)>) {
        let mut objects = self.objects.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = BTreeMap::new();
        for (name, spec) in items {
            let mut object = objects.remove(&name).unwrap_or_else(|| DynamicObject {
                types: None,
                metadata: ObjectMeta {
                    name: Some(name.clone()),
                    namespace: Some(NAMESPACE.to_string()),
                    ..ObjectMeta::default()
                },
                data: json!({}),
            });
            if object.data.get("spec") != Some(&spec) {
                let generation = object.metadata.generation.unwrap_or(0) + 1;
                object.metadata.generation = Some(generation);
                object.data["spec"] = spec;
                self.publish(&object);
            }
            next.insert(name, object);
        }
        // After the new ones: an item with a new name for one deployment leaves no gap.
        for name in objects.keys() {
            self.cache.remove(NAMESPACE, name);
            self.resources.remove(KIND, NAMESPACE, name);
        }
        *objects = next;
    }

    fn publish(&self, object: &DynamicObject) {
        // Each workload acts as if it has `spec.vm` (§7.12 "Status"). Nothing reads the account.
        workloads::apply(&self.cache, object, Some("local".to_string()));
        if let Some(mut resource) = Resource::from_object(KIND, object) {
            resource.status = object.data.get("status").cloned();
            self.resources.apply(resource);
        }
    }
}

impl StatusSink for Project {
    fn apply<'a>(
        &'a self,
        _: &'a str,
        name: &'a str,
        discovery: &'a Value,
        mode: &'a Value,
        mock: Option<&'a Value>,
        applied: &'a Applied,
    ) -> ApplyFuture<'a> {
        Box::pin(async move {
            let mut objects = self.objects.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(object) = objects.get_mut(name) {
                object.data["status"] =
                    status_body(name, discovery, mode, mock, applied)["status"].take();
                self.publish(object);
            }
            Ok(())
        })
    }
}

impl DeploymentReader for Project {
    fn ready_replicas<'a>(&'a self, _: &'a str, _: &'a str) -> ReadFuture<'a> {
        Box::pin(async { Ok(Ready::NotFound) })
    }
}
