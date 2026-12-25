//! The name of the application of a pod (spec §7.13 "Name of the application").

use k8s_openapi::api::core::v1::Pod;

/// Label that gives the application. The user writes it in the pod template.
pub const APPLICATION_LABEL: &str = "mimic.platform.io/application";

/// The rule that applies gives a name that is not a DNS-1123 subdomain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidName;

/// The name of the application of `pod`. `None`: no rule applies.
pub fn application_of(_pod: &Pod) -> Result<Option<String>, InvalidName> {
    Ok(None)
}
