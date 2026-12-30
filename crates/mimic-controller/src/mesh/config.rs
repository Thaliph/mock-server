//! The mesh variables of the controller (spec §10.2); an invalid value exits 2.

use std::time::Duration;

use mimic_core::mesh::identity::TrustDomain;
use mimic_core::mesh::view::Limits;
use mimic_runtime::config::{ConfigError, Env};

use crate::push_config::{GIB, KIB, MIB, number, size, usize_of};

/// The least time between two `200` views answered to one pod (spec §7.2).
pub const MIN_VIEW_INTERVAL: Duration = Duration::from_secs(1);

/// How long a request for a view waits for the newest one before it gets one of an older publication
/// (spec §7.2). It is below the timeout of the listener, `MIMIC_WEBHOOK_REQUEST_TIMEOUT` (5 s).
const OLDER_VIEW_AFTER: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub struct MeshConfig {
    /// `MIMIC_MESH`: `off` serves no view and starts no watch.
    pub enabled: bool,
    /// `MIMIC_MESH_TLS`: the cluster mesh TLS mode (§7.13).
    pub tls_mode: mimic_core::mesh::tls::TlsMode,
    /// `MIMIC_MESH_TRUST_DOMAIN`: the trust domain of the identities (spec §7.13).
    pub trust_domain: TrustDomain,
    /// `MIMIC_CLUSTER_NAME`.
    pub cluster: String,
    /// `MIMIC_MESH_WATCH_TIMEOUT`.
    pub watch_timeout: Duration,
    /// `MIMIC_MESH_DEBOUNCE`.
    pub debounce: Duration,
    /// `MIN_VIEW_INTERVAL` (spec §7.2): not an environment variable, only tests change it.
    pub min_view_interval: Duration,
    /// `OLDER_VIEW_AFTER` (spec §7.2): not an environment variable, only tests change it.
    pub older_view_after: Duration,
    /// `MIMIC_MESH_VIEW_CACHE_BYTES`.
    pub cache_bytes: u64,
    /// `MIMIC_SIDECAR_API_MAX_WATCHES`.
    pub max_watches: usize,
    /// `MIMIC_SIDECAR_API_MAX_WATCHES_PER_POD`.
    pub max_watches_per_pod: usize,
    /// `MIMIC_SIDECAR_API_WATCH_NAMESPACE_PERCENT`.
    pub watch_namespace_percent: usize,
    /// `MIMIC_MESH_MAX_SERVICES`, `MIMIC_MESH_MAX_ENDPOINTS` and `MIMIC_MESH_MAX_VIEW_BYTES`.
    pub limits: Limits,
    /// `MIMIC_MESH_STALE_AFTER`: not used here, handed to the sidecars (spec §7.1).
    pub stale_after: Duration,
    /// `MIMIC_MESH_STARTUP_WAIT`: handed to the sidecars like the previous one.
    pub startup_wait: Duration,
}

impl Default for MeshConfig {
    fn default() -> MeshConfig {
        MeshConfig {
            enabled: true,
            tls_mode: mimic_core::mesh::tls::TlsMode::Off,
            trust_domain: TrustDomain::default(),
            cluster: "local".to_string(),
            watch_timeout: Duration::from_secs(30),
            debounce: Duration::from_millis(100),
            min_view_interval: MIN_VIEW_INTERVAL,
            older_view_after: OLDER_VIEW_AFTER,
            cache_bytes: 64 * MIB,
            max_watches: 10_000,
            max_watches_per_pod: 2,
            watch_namespace_percent: 25,
            limits: Limits::default(),
            stale_after: Duration::from_secs(60),
            startup_wait: Duration::from_secs(2),
        }
    }
}

impl MeshConfig {
    pub fn from_env(env: &Env) -> Result<MeshConfig, ConfigError> {
        let defaults = MeshConfig::default();
        let enabled = match env.optional("MIMIC_MESH") {
            None | Some("on") => true,
            Some("off") => false,
            Some(other) => {
                return Err(ConfigError::invalid(
                    "MIMIC_MESH",
                    other,
                    "expected on or off",
                ));
            }
        };
        let tls_mode = tls_mode(env)?;
        let trust_domain = match env.optional("MIMIC_MESH_TRUST_DOMAIN") {
            None => defaults.trust_domain,
            Some(name) => TrustDomain::new(name).ok_or_else(|| {
                ConfigError::invalid(
                    "MIMIC_MESH_TRUST_DOMAIN",
                    name,
                    "expected 1 to 253 characters of a-z, 0-9, ., - and _",
                )
            })?,
        };
        let cluster = match env.optional("MIMIC_CLUSTER_NAME") {
            None => defaults.cluster,
            Some(name) if cluster_name(name) => name.to_string(),
            Some(name) => {
                return Err(ConfigError::invalid(
                    "MIMIC_CLUSTER_NAME",
                    name,
                    "expected 1 to 63 characters of a-z, 0-9 and -, starting and ending with a letter or digit",
                ));
            }
        };
        let max_view_bytes = size(
            env,
            "MIMIC_MESH_MAX_VIEW_BYTES",
            defaults.limits.max_view_bytes as u64,
            64 * KIB,
            256 * MIB,
        )?;
        // The cache holds a view with its gzip copy: without that, each request would build it again.
        let min_cache_bytes = 2 * max_view_bytes.max(defaults.limits.max_view_bytes as u64);
        Ok(MeshConfig {
            enabled,
            tls_mode,
            trust_domain,
            cluster,
            watch_timeout: millis(
                env,
                "MIMIC_MESH_WATCH_TIMEOUT",
                defaults.watch_timeout,
                Duration::from_millis(100),
                Duration::from_secs(600),
            )?,
            debounce: millis(
                env,
                "MIMIC_MESH_DEBOUNCE",
                defaults.debounce,
                Duration::from_millis(10),
                Duration::from_secs(1),
            )?,
            min_view_interval: defaults.min_view_interval,
            older_view_after: defaults.older_view_after,
            cache_bytes: size(
                env,
                "MIMIC_MESH_VIEW_CACHE_BYTES",
                defaults.cache_bytes.max(min_cache_bytes),
                min_cache_bytes,
                4 * GIB,
            )?,
            max_watches: number(
                env,
                "MIMIC_SIDECAR_API_MAX_WATCHES",
                defaults.max_watches,
                1,
                1_000_000,
            )?,
            max_watches_per_pod: number(
                env,
                "MIMIC_SIDECAR_API_MAX_WATCHES_PER_POD",
                defaults.max_watches_per_pod,
                1,
                100,
            )?,
            watch_namespace_percent: number(
                env,
                "MIMIC_SIDECAR_API_WATCH_NAMESPACE_PERCENT",
                defaults.watch_namespace_percent,
                1,
                100,
            )?,
            limits: Limits {
                max_services: number(
                    env,
                    "MIMIC_MESH_MAX_SERVICES",
                    defaults.limits.max_services,
                    1,
                    100_000,
                )?,
                max_endpoints: number(
                    env,
                    "MIMIC_MESH_MAX_ENDPOINTS",
                    defaults.limits.max_endpoints,
                    1,
                    1_000_000,
                )?,
                max_view_bytes: usize_of(max_view_bytes),
            },
            stale_after: millis(
                env,
                "MIMIC_MESH_STALE_AFTER",
                defaults.stale_after,
                Duration::from_secs(1),
                Duration::from_secs(3600),
            )?,
            startup_wait: millis(
                env,
                "MIMIC_MESH_STARTUP_WAIT",
                defaults.startup_wait,
                Duration::ZERO,
                Duration::from_secs(60),
            )?,
        })
    }
}

/// Checks `MIMIC_MESH_TLS` (spec §7.13 "Values that are not delivered").
fn tls_mode(env: &Env) -> Result<mimic_core::mesh::tls::TlsMode, ConfigError> {
    let value = env.optional("MIMIC_MESH_TLS").unwrap_or("off");
    let reason = match value {
        "off" => return Ok(mimic_core::mesh::tls::TlsMode::Off),
        "permissive" | "strict" => "not delivered yet, expected off",
        _ => "expected off",
    };
    Err(ConfigError::invalid("MIMIC_MESH_TLS", value, reason))
}

/// A DNS-1123 label: also the form of `MIMIC_ENVIRONMENT` (#709).
pub(crate) fn cluster_name(name: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    name.len() <= 63
        && edge(name.chars().next())
        && edge(name.chars().next_back())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A duration of `min..=max`.
fn millis(
    env: &Env,
    var: &str,
    default: Duration,
    min: Duration,
    max: Duration,
) -> Result<Duration, ConfigError> {
    let value = env.duration_or(var, default)?;
    if (min..=max).contains(&value) {
        Ok(value)
    } else {
        Err(ConfigError::invalid(
            var,
            &format!("{}ms", value.as_millis()),
            format!(
                "expected from {}ms to {}ms",
                min.as_millis(),
                max.as_millis()
            ),
        ))
    }
}
