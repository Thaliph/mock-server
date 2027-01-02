//! Endpoint discovery (spec §6): the pure part. Path templating, redaction, latency histogram and the
//! mergeable report, with schemas, volatility and samples.

pub mod check;
pub mod egress;
pub mod histogram;
pub mod observed;
pub mod openapi;
mod openapi_parts;
pub mod overlay;
pub mod paths;
pub mod placeholder;
pub mod policy;
pub mod redact;
pub mod report;
pub mod sample;
pub mod schema;
pub mod scope;
pub mod status;
pub mod store;
pub mod template;
pub mod volatile;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_aex;
#[cfg(test)]
mod tests_check;
#[cfg(test)]
mod tests_ctl;
#[cfg(test)]
mod tests_egress;
#[cfg(test)]
mod tests_followup;
#[cfg(test)]
mod tests_m2_1106;
#[cfg(test)]
mod tests_new_endpoint;
#[cfg(test)]
mod tests_openapi;
#[cfg(test)]
mod tests_openapi_ops;
#[cfg(test)]
mod tests_outbound_openapi;
#[cfg(test)]
mod tests_outbound_view;
#[cfg(test)]
mod tests_paths;
#[cfg(test)]
mod tests_plh;
#[cfg(test)]
mod tests_policy;
#[cfg(test)]
mod tests_pul;
#[cfg(test)]
mod tests_push_v2;
#[cfg(test)]
mod tests_reredact_outbound;
#[cfg(test)]
mod tests_sample_floor;
#[cfg(test)]
mod tests_samples;
#[cfg(test)]
mod tests_schema;
#[cfg(test)]
mod tests_scope;
#[cfg(test)]
mod tests_status;
#[cfg(test)]
mod tests_store;
#[cfg(test)]
mod tests_store_outbound;
