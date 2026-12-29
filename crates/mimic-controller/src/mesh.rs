//! The mesh view of the controller (spec §7.2, §7.9; design `docs/design/mimic-mesh.md` §4):
//! reflectors on the objects a view is built from, the hub that coalesces their changes and
//! serves the views, the status of the `MimicConfig`s, and the authority of the mesh (spec
//! §7.13). What a view holds is decided by
//! `mimic_core::mesh`, a pure function; this module is the process plumbing around it.

pub mod authority;
pub(crate) mod config;
pub(crate) mod convert;
mod hub;
pub(crate) mod metrics;
mod pods;
pub mod status;
pub(crate) mod table;
pub(crate) mod watch;

pub use config::MeshConfig;
pub(crate) use config::cluster_name;
pub use hub::{Answer, Entry, Event, Hub, Published};
pub use metrics::MeshMetrics;
pub(crate) use pods::Pod;
pub use watch::spawn;

#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod tests_authority;
#[cfg(test)]
pub(crate) mod tests_authority_form;
#[cfg(test)]
mod tests_builds;
#[cfg(test)]
mod tests_config;
#[cfg(test)]
mod tests_config_status;
#[cfg(test)]
mod tests_convert;
#[cfg(test)]
pub(crate) mod tests_gateway;
#[cfg(test)]
mod tests_pods;
#[cfg(test)]
mod tests_route;
#[cfg(test)]
mod tests_route_status;
#[cfg(test)]
pub(crate) mod tests_watch;
