//! What the controller keeps of a pod (spec §7.13 "Pod cache").
//!
//! The watch asks for the metadata only. A user writes most of it, so each value has a bound here:
//! nothing that a user can make large stays in memory.

use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

use super::convert::Key;

/// The pods that did not end. Kubernetes can give the address of an ended pod to another pod.
pub(super) const RUNNING: &str = "status.phase!=Succeeded,status.phase!=Failed";

/// The part of `mimic.platform.io/plain-probes` that is kept, in bytes.
pub(super) const PLAIN_PROBES_MAX: usize = 1024;

/// A pod of the cache. Its key gives the namespace and the name.
#[derive(Debug, Clone, PartialEq)]
pub struct Pod {
    pub uid: String,
    /// The creation time, in Unix seconds.
    pub created: i64,
    /// The application mark, if it is a DNS-1123 subdomain. Any other mark counts as no mark.
    pub application: Option<String>,
    /// The value of the receiver mark.
    pub receiver: Option<String>,
    pub plain_probes: Option<String>,
    pub owner: Option<Owner>,
    /// The label `pod-template-hash`.
    pub template_hash: Option<String>,
    /// The label `rollouts-pod-template-hash`.
    pub rollout_hash: Option<String>,
    /// The label `mimic.platform.io/gateway`.
    pub gateway: Option<String>,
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

/// The fields of `meta` that the cache holds. `None` for an object without a name or a UID.
pub(super) fn convert(_meta: &ObjectMeta) -> Option<(Key, Pod)> {
    None // MTL-58, not implemented yet
}
