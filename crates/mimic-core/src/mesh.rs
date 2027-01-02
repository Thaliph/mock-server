//! The mimic mesh, pure part (spec §7, §7.9; design `docs/design/mimic-mesh.md` §4.2, §6):
//! the plain input structs the controller fills from its watches, the policy of `MimicConfig`s
//! (precedence, validation, defaults), the scoped view of a deployment and the admission state
//! of one pod.

pub mod admission;
pub mod application;
pub mod certificate;
pub mod fault;
pub mod head;
pub mod identity;
pub mod input;
pub mod lb;
pub mod mirror;
pub mod outlier;
pub mod policy;
pub mod reason;
pub mod refusal;
pub mod retry;
pub mod route;
pub mod strip;
pub mod timeout;
pub mod tls;
pub mod utilization;
pub mod view;

#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_admission;
#[cfg(test)]
mod tests_application;
#[cfg(test)]
mod tests_apply;
#[cfg(test)]
mod tests_budget;
#[cfg(test)]
mod tests_certificate;
#[cfg(test)]
mod tests_consent;
#[cfg(test)]
mod tests_contract;
#[cfg(test)]
mod tests_eject;
#[cfg(test)]
mod tests_fault;
#[cfg(test)]
mod tests_from_json;
#[cfg(test)]
mod tests_head;
#[cfg(test)]
mod tests_identity;
#[cfg(test)]
mod tests_lb;
#[cfg(test)]
mod tests_match;
#[cfg(test)]
mod tests_mirror;
#[cfg(test)]
mod tests_outlier;
#[cfg(test)]
mod tests_policy;
#[cfg(test)]
mod tests_prop;
#[cfg(test)]
mod tests_reason;
#[cfg(test)]
mod tests_retry;
#[cfg(test)]
mod tests_route;
#[cfg(test)]
mod tests_routes_view;
#[cfg(test)]
mod tests_strip;
#[cfg(test)]
mod tests_timeout;
#[cfg(test)]
mod tests_tls;
#[cfg(test)]
mod tests_utilization;
#[cfg(test)]
mod tests_view_v2;
