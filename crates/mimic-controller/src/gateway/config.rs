//! The `MIMIC_GATEWAY_*` variables of the controller (spec §10.2, GW-16).

use std::collections::BTreeSet;

use k8s_openapi::api::core::v1::ResourceRequirements;
use mimic_core::gateway::{MEMORY_BASE, MEMORY_PER_CONNECTION, ServiceType, Settings};
use mimic_runtime::config::{ConfigError, Env};

use crate::mesh::config::cluster_name;
use crate::push_config::number;
use crate::{quantity, webhook_config};

const NAMESPACES: &str = "MIMIC_GATEWAY_NAMESPACES";
const SERVICE_TYPE: &str = "MIMIC_GATEWAY_SERVICE_TYPE";
const MAX_REPLICAS: &str = "MIMIC_GATEWAY_MAX_REPLICAS";
const MAX_CONNECTIONS: &str = "MIMIC_GATEWAY_MAX_CONNECTIONS";
const RESOURCES: &str = "MIMIC_GATEWAY_RESOURCES";
const DEFAULT_RESOURCES: &str =
    r#"{"requests":{"cpu":"100m","memory":"128Mi"},"limits":{"memory":"256Mi"}}"#;
/// Most entries of `MIMIC_GATEWAY_NAMESPACES`.
const MAX_NAMESPACES: usize = 256;

/// The gateway settings; `None` when `MIMIC_GATEWAY_NAMESPACES` is absent or empty (the gateway
/// is off). Every variable is checked either way. `image` and `log` are the sidecar's.
pub fn from_env(
    env: &Env,
    mesh_enabled: bool,
    image: &str,
    log: &str,
    controller_url: &str,
) -> Result<Option<Settings>, ConfigError> {
    let service_type = match env.optional(SERVICE_TYPE).unwrap_or("ClusterIP") {
        "ClusterIP" => ServiceType::ClusterIP,
        "NodePort" => ServiceType::NodePort,
        "LoadBalancer" => ServiceType::LoadBalancer,
        other => {
            return Err(ConfigError::invalid(
                SERVICE_TYPE,
                other,
                "expected ClusterIP, NodePort or LoadBalancer",
            ));
        }
    };
    let max_replicas = number(env, MAX_REPLICAS, 10_u32, 1, 100)?;
    let resources_value = env.optional(RESOURCES).unwrap_or(DEFAULT_RESOURCES);
    let resources = webhook_config::resources(env, RESOURCES, DEFAULT_RESOURCES)?;
    let raw: serde_json::Value = serde_json::from_str(resources_value)
        .map_err(|e| ConfigError::invalid(RESOURCES, resources_value, e))?;
    if let Some(map) = raw.as_object() {
        for key in map.keys() {
            if !matches!(key.as_str(), "limits" | "requests") {
                return Err(ConfigError::Rejected {
                    var: RESOURCES.into(),
                    reason: format!("unexpected key {key:?}, expected limits or requests"),
                });
            }
        }
    }
    let max_connections = number(env, MAX_CONNECTIONS, 512_u32, 1, 1_000_000)?;
    fits_memory(&resources, resources_value, max_connections)?;
    let namespaces = match env.optional(NAMESPACES).filter(|v| !v.is_empty()) {
        None => return Ok(None),
        Some(value) => namespaces(value)?,
    };
    if !mesh_enabled {
        return Err(ConfigError::invalid(
            NAMESPACES,
            env.optional(NAMESPACES).unwrap_or_default(),
            "needs MIMIC_MESH=on",
        ));
    }
    Ok(Some(Settings {
        namespaces,
        max_replicas,
        service_type,
        image: image.to_string(),
        log: log.to_string(),
        resources: serde_json::to_value(&resources)
            .map_err(|e| ConfigError::invalid(RESOURCES, resources_value, e))?,
        max_connections,
        controller_url: controller_url.to_string(),
        https_enabled: false,
    }))
}

/// The memory budget of the gateway role (§7.10): `max_connections` × 384 KiB + 48 MiB fits the
/// `limits.memory` of `resources`, which must exist.
fn fits_memory(
    resources: &ResourceRequirements,
    value: &str,
    max_connections: u32,
) -> Result<(), ConfigError> {
    let limit = resources
        .limits
        .as_ref()
        .and_then(|l| l.get("memory"))
        .map(|q| q.0.as_str());
    let limit = limit.ok_or_else(|| {
        ConfigError::invalid(
            RESOURCES,
            value,
            format!("needs limits.memory: {MAX_CONNECTIONS} is sized against it"),
        )
    })?;
    let budget =
        u128::from(max_connections) * u128::from(MEMORY_PER_CONNECTION) + u128::from(MEMORY_BASE);
    // In nano-units, so a limit a fraction of a byte short of the budget is refused.
    if quantity::nano(limit).is_some_and(|n| n >= budget * 1_000_000_000) {
        return Ok(());
    }
    Err(ConfigError::invalid(
        MAX_CONNECTIONS,
        &max_connections.to_string(),
        format!(
            "{max_connections} × 384 KiB + 48 MiB is more than the memory limit {limit} of {RESOURCES}"
        ),
    ))
}

/// Comma-separated DNS-1123 labels, at most 256, distinct.
fn namespaces(value: &str) -> Result<BTreeSet<String>, ConfigError> {
    let entries: Vec<&str> = value.split(',').collect();
    if entries.len() > MAX_NAMESPACES {
        return Err(ConfigError::invalid(
            NAMESPACES,
            value,
            format!("at most {MAX_NAMESPACES} namespaces"),
        ));
    }
    let mut set = BTreeSet::new();
    for entry in entries {
        if !cluster_name(entry) {
            return Err(ConfigError::invalid(
                NAMESPACES,
                value,
                format!("{entry:?} is not a DNS-1123 label"),
            ));
        }
        if !set.insert(entry.to_string()) {
            return Err(ConfigError::invalid(
                NAMESPACES,
                value,
                format!("{entry} is listed twice"),
            ));
        }
    }
    Ok(set)
}
