//! The name of the application of a pod (spec §7.13 "Name of the application").
//!
//! The `ValidatingAdmissionPolicy` `<release>-mesh-marks` gives the same name in CEL
//! (`deploy/helm/mimic/templates/mesh-marks.yaml`). A change here needs the same change there:
//! `tests/fixtures/mesh-application.json` has the rows that test the two.

use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};

use crate::asset::subdomain;
use crate::gateway::objects;

/// Label that gives the application. The user writes it in the pod template.
pub const APPLICATION_LABEL: &str = "mimic.platform.io/application";
/// Label with the hash of the pod template of a Deployment.
pub const DEPLOYMENT_HASH_LABEL: &str = "pod-template-hash";
/// Label with the hash of the pod template of a Rollout of Argo Rollouts.
pub const ROLLOUT_HASH_LABEL: &str = "rollouts-pod-template-hash";
/// Longest label value (Kubernetes).
pub(crate) const LABEL_VALUE_MAX: usize = 63;

/// The rule that applies gives a name that is not a DNS-1123 subdomain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidName;

/// The name of the application of `pod`. `None`: no rule applies. The first rule that applies
/// decides: a wrong label never gives the name of the owner.
pub fn application_of(pod: &Pod) -> Result<Option<String>, InvalidName> {
    if let Some(name) = label_of(pod, APPLICATION_LABEL) {
        return match name.len() <= LABEL_VALUE_MAX && subdomain(name) {
            true => Ok(Some(name.to_string())),
            false => Err(InvalidName),
        };
    }
    let name = deployment_of(pod)
        .or_else(|| replica_set_without(pod, ROLLOUT_HASH_LABEL))
        .or_else(|| owner_of(pod, "StatefulSet"));
    match name {
        Some(name) if !subdomain(name) => Err(InvalidName),
        name => Ok(name.map(str::to_string)),
    }
}

/// The Deployment that owns `pod`: its controlling ReplicaSet is
/// `<deployment>-<pod-template-hash>`.
pub(crate) fn deployment_of(pod: &Pod) -> Option<&str> {
    replica_set_without(pod, DEPLOYMENT_HASH_LABEL)
}

/// `<name>`, if the controlling ReplicaSet of `pod` is `<name>-<h>` and `<h>` is its label
/// `hash_label`.
fn replica_set_without<'a>(pod: &'a Pod, hash_label: &str) -> Option<&'a str> {
    without_hash(owner_of(pod, "ReplicaSet")?, label_of(pod, hash_label)?)
}

/// `<name>`, if the ReplicaSet `owner` is `<name>-<hash>`.
fn without_hash<'a>(owner: &'a str, hash: &str) -> Option<&'a str> {
    let name = owner.strip_suffix(hash)?.strip_suffix('-')?;
    (!hash.is_empty() && !name.is_empty()).then_some(name)
}

/// The application of a pod of the Gateway `gateway`: its Deployment, which the ReplicaSet
/// `owner` and the label `pod-template-hash` give. `None` if this is not the Deployment that mimic
/// generates for this Gateway (spec §7.13 "The gateway").
pub fn gateway_application<'a>(gateway: &str, owner: &'a str, hash: &str) -> Option<&'a str> {
    without_hash(owner, hash).filter(|name| name.is_empty() && *name == objects::name(gateway))
}

/// The controlling owner of an object, if it has the group `apps`. No rule reads another owner.
pub fn controller_of(meta: &ObjectMeta) -> Option<&OwnerReference> {
    let mut owners = meta.owner_references.iter().flatten();
    let owner = owners.find(|o| o.controller == Some(true))?;
    owner.api_version.starts_with("apps/").then_some(owner)
}

/// The name of the controlling owner of `pod`, if it has this `kind`.
fn owner_of<'a>(pod: &'a Pod, kind: &str) -> Option<&'a str> {
    let owner = controller_of(&pod.metadata)?;
    (owner.kind == kind).then_some(owner.name.as_str())
}

fn label_of<'a>(pod: &'a Pod, key: &str) -> Option<&'a str> {
    Some(pod.metadata.labels.as_ref()?.get(key)?.as_str())
}
