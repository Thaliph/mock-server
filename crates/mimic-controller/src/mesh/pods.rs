//! What the controller keeps of a pod (spec §7.13 "Pod cache").
//!
//! The watch asks for the metadata only. A user writes most of it, so each value has a bound here:
//! nothing that a user can make large stays in memory.

use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use mimic_core::asset::subdomain;
use mimic_core::gateway::GATEWAY_LABEL;
use mimic_core::inject::{
    APPLICATION_MARK, INJECTED_ANNOTATION, PLAIN_PROBES_ANNOTATION, RECEIVER_MARK, excluded,
};
use mimic_core::mesh::application::{
    DEPLOYMENT_HASH_LABEL, ROLLOUT_HASH_LABEL, controller_of, gateway_application, without_hash,
};

use super::convert::{Key, key};

/// The pods that did not end. Kubernetes can give the address of an ended pod to another pod.
pub(super) const RUNNING: &str = "status.phase!=Succeeded,status.phase!=Failed";

/// The pods of one page of the list. Kubernetes permits 256 KiB of annotations for each pod, and
/// `kube` holds a whole page several times at once: its bytes, its text and its objects. Thus the
/// annotations of a page have a bound of 13 MiB here, and not the 128 MiB of the default page of
/// 500 pods: the memory limit of the controller is 768 MiB. This bound is for the annotations only.
/// The labels, the owner references and the `managedFields` of the pods add to it, and only the
/// limit of etcd for one object bounds them.
pub(super) const PAGE: u32 = 50;

/// The part of `mimic.platform.io/plain-probes` that is kept, in bytes.
pub(super) const PLAIN_PROBES_MAX: usize = 1024;

/// A pod of the cache. Its key gives the namespace and the name.
#[derive(Debug, Clone, PartialEq)]
pub struct Pod {
    pub uid: String,
    /// The creation time, in Unix seconds.
    pub created: i64,
    /// The application mark, if it is a DNS-1123 subdomain and if the webhook does not exclude the
    /// namespace. Any other mark counts as no mark.
    pub application: Option<String>,
    /// The value of the receiver mark, under the same condition on the namespace.
    pub receiver: Option<String>,
    pub plain_probes: Option<String>,
    pub owner: Option<Owner>,
    /// The label `pod-template-hash`.
    pub template_hash: Option<String>,
    /// The label `rollouts-pod-template-hash`.
    pub rollout_hash: Option<String>,
    /// The label `mimic.platform.io/gateway`.
    pub gateway: Option<String>,
    /// Whether `mimic.platform.io/injected` is present and non-empty (#966).
    pub injected: bool,
    /// Deployment name derived from a controlling `ReplicaSet` owner and `pod-template-hash` (#966).
    pub deployment: Option<String>,
}

impl Pod {
    /// The pod of a test, from its metadata.
    #[cfg(test)]
    pub fn of(meta: serde_json::Value) -> Pod {
        let meta = serde_json::from_value(meta).expect("metadata");
        convert(&meta, "mimic-system").expect("a pod").1
    }

    /// The application of a pod of the Gateways (spec §7.13 "The gateway"), which has no application
    /// mark. `None` for each other pod without a mark.
    pub fn gateway_application(&self) -> Option<&str> {
        let owner = self
            .owner
            .as_ref()
            .filter(|owner| owner.kind == OwnerKind::ReplicaSet)?;
        gateway_application(
            self.gateway.as_deref()?,
            &owner.name,
            self.template_hash.as_deref()?,
        )
    }

    /// Converts this cached pod into the pure input type of `mimic_core::mesh::input::Pod`.
    pub(super) fn to_input(&self, namespace: &str, name: &str) -> mimic_core::mesh::input::Pod {
        let owner = self
            .owner
            .as_ref()
            .map(|o| mimic_core::mesh::input::PodOwner {
                kind: match o.kind {
                    OwnerKind::ReplicaSet => mimic_core::mesh::input::PodOwnerKind::ReplicaSet,
                    OwnerKind::StatefulSet => mimic_core::mesh::input::PodOwnerKind::StatefulSet,
                },
                name: o.name.clone(),
            });
        mimic_core::mesh::input::Pod {
            namespace: namespace.to_string(),
            name: name.to_string(),
            uid: self.uid.clone(),
            created: self.created,
            application: self.application.clone(),
            receiver: self.receiver.as_deref() == Some("1"),
            owner,
            template_hash: self.template_hash.clone(),
            rollout_hash: self.rollout_hash.clone(),
        }
    }
}

/// The controlling owner of a pod, of the group `apps`. No rule reads another owner.
#[derive(Debug, Clone, PartialEq)]
pub struct Owner {
    pub kind: OwnerKind,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OwnerKind {
    ReplicaSet,
    StatefulSet,
}

/// The fields of `meta` that the cache holds. `None` for an object without a name or a UID. The
/// policy of the marks does not apply in the namespaces that the webhook excludes, so a mark there
/// counts as absent.
pub(super) fn convert(meta: &ObjectMeta, controller_namespace: &str) -> Option<(Key, Pod)> {
    let key = key(meta)?;
    let checked = !excluded(&key.0, controller_namespace);
    let label = |name: &str| meta.labels.as_ref()?.get(name).cloned();
    let annotation = |name: &str| meta.annotations.as_ref()?.get(name);
    let owner = controller_of(meta).and_then(owner);
    let template_hash = label(DEPLOYMENT_HASH_LABEL);
    let deployment = owner
        .as_ref()
        .filter(|o| o.kind == OwnerKind::ReplicaSet)
        .zip(template_hash.as_deref())
        .and_then(|(o, hash)| without_hash(&o.name, hash))
        .filter(|name| subdomain(name))
        .map(str::to_string);
    let pod = Pod {
        uid: meta.uid.clone().filter(|uid| !uid.is_empty())?,
        created: meta
            .creation_timestamp
            .as_ref()
            .map_or(0, |t| t.0.as_second()),
        application: annotation(APPLICATION_MARK)
            .filter(|name| checked && subdomain(name))
            .cloned(),
        receiver: label(RECEIVER_MARK).filter(|_| checked),
        plain_probes: annotation(PLAIN_PROBES_ANNOTATION)
            .map(|list| list[..list.floor_char_boundary(PLAIN_PROBES_MAX)].to_string()),
        owner,
        template_hash,
        rollout_hash: label(ROLLOUT_HASH_LABEL),
        gateway: label(GATEWAY_LABEL),
        injected: annotation(INJECTED_ANNOTATION).is_some_and(|v| !v.is_empty()),
        deployment,
    };
    Some((key, pod))
}

fn owner(reference: &OwnerReference) -> Option<Owner> {
    let kind = match reference.kind.as_str() {
        "ReplicaSet" => OwnerKind::ReplicaSet,
        "StatefulSet" => OwnerKind::StatefulSet,
        _ => return None,
    };
    subdomain(&reference.name).then(|| Owner {
        kind,
        name: reference.name.clone(),
    })
}
