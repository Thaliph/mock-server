//! Webhook and injection settings of the controller (spec §10.2).

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use k8s_openapi::api::core::v1::ResourceRequirements;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use mimic_core::inject::InjectConfig;
use mimic_core::mesh::tls::TlsMode;
use mimic_core::mesh::view::Limits;
use mimic_runtime::config::{ConfigError, Env};

use crate::mesh::MeshConfig;
use crate::quantity;

const DEFAULT_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8443);
const DEFAULT_API_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8444);
const DEFAULT_RESOURCES: &str =
    r#"{"requests":{"cpu":"50m","memory":"64Mi"},"limits":{"memory":"128Mi"}}"#;
/// `mimic-init` runs for tens of milliseconds and `iptables-restore` peaks near 12 MiB (INJ-25).
const DEFAULT_INIT_RESOURCES: &str =
    r#"{"requests":{"cpu":"10m","memory":"16Mi"},"limits":{"cpu":"100m","memory":"32Mi"}}"#;

pub struct WebhookConfig {
    pub addr: SocketAddr,
    pub max_connections: usize,
    pub request_timeout: Duration,
    /// Namespace of the controller, never injected.
    pub namespace: String,
    pub service: String,
    pub secret: String,
    pub configuration: String,
    pub inject: InjectConfig,
    /// `MIMIC_MESH_TLS` of the controller, which the sidecars get as their start value.
    pub mesh_tls: TlsMode,
}

impl WebhookConfig {
    pub fn from_env(env: &Env, version: &str) -> Result<WebhookConfig, ConfigError> {
        let sidecar_resources =
            resources(env, "MIMIC_INJECT_SIDECAR_RESOURCES", DEFAULT_RESOURCES)?;
        let init_resources = resources(env, "MIMIC_INJECT_INIT_RESOURCES", DEFAULT_INIT_RESOURCES)?;
        let sidecar_log = env.optional("MIMIC_INJECT_SIDECAR_LOG").unwrap_or("info");
        mimic_runtime::logging::filter(sidecar_log)
            .map_err(|e| ConfigError::invalid("MIMIC_INJECT_SIDECAR_LOG", sidecar_log, e))?;
        let namespace = env.required("MIMIC_NAMESPACE")?;
        let service = env.required("MIMIC_WEBHOOK_SERVICE")?;
        let api_addr: SocketAddr = env.parse_or("MIMIC_SIDECAR_API_ADDR", DEFAULT_API_ADDR)?;
        let mesh = MeshConfig::from_env(env)?;
        let controller_url = format!("https://{service}.{namespace}.svc:{}", api_addr.port());
        Ok(WebhookConfig {
            addr: env.parse_or("MIMIC_WEBHOOK_ADDR", DEFAULT_ADDR)?,
            max_connections: max_connections(env)?,
            request_timeout: request_timeout(env)?,
            namespace: env.required("MIMIC_NAMESPACE")?.to_string(),
            service: env.required("MIMIC_WEBHOOK_SERVICE")?.to_string(),
            secret: env.required("MIMIC_WEBHOOK_SECRET")?.to_string(),
            configuration: env.required("MIMIC_WEBHOOK_CONFIGURATION")?.to_string(),
            inject: InjectConfig {
                version: version.to_string(),
                sidecar_image: env.required("MIMIC_INJECT_SIDECAR_IMAGE")?.to_string(),
                init_image: env.required("MIMIC_INJECT_INIT_IMAGE")?.to_string(),
                sidecar_resources,
                init_resources,
                sidecar_log: sidecar_log.to_string(),
                controller_url,
                load_enabled: env.parse_or("MIMIC_LOAD_MAX_RUNS", 0_u32)? > 0,
                mesh_env: mesh_env(&mesh),
                mesh: mesh.enabled,
            },
            mesh_tls: mesh.tls_mode,
        })
    }
}

/// `resources` of an injected container (or the gateway) from the JSON in `var`, else `default`.
pub(crate) fn resources(
    env: &Env,
    var: &str,
    default: &str,
) -> Result<ResourceRequirements, ConfigError> {
    let value = env.optional(var).unwrap_or(default);
    let resources: ResourceRequirements =
        serde_json::from_str(value).map_err(|e| ConfigError::invalid(var, value, e))?;
    // The API server rejects a pod with a bad quantity, so the controller must not patch one (INJ-26).
    let rejected = |reason: String| ConfigError::Rejected {
        var: var.into(),
        reason,
    };
    let nano = |section: &str, map: &Option<BTreeMap<String, Quantity>>| {
        let mut parsed = BTreeMap::new();
        for (key, quantity) in map.iter().flatten() {
            let n = quantity::nano(&quantity.0)
                .ok_or_else(|| rejected(format!("{section}.{key} is not a quantity")))?;
            parsed.insert(key.clone(), n);
        }
        Ok::<_, ConfigError>(parsed)
    };
    let requests = nano("requests", &resources.requests)?;
    let limits = nano("limits", &resources.limits)?;
    for (key, request) in &requests {
        if limits.get(key).is_some_and(|limit| request > limit) {
            return Err(rejected(format!(
                "requests.{key} is greater than limits.{key}"
            )));
        }
    }
    Ok(resources)
}

/// The `MIMIC_MESH*` variables the sidecars get (spec §7.1): the switch and the ages always, the
/// bounds of the view only when they are not the defaults.
fn mesh_env(mesh: &MeshConfig) -> Vec<(String, String)> {
    let seconds = |d: Duration| {
        if d.subsec_millis() == 0 {
            format!("{}s", d.as_secs())
        } else {
            format!("{}ms", d.as_millis())
        }
    };
    let mut env = vec![
        (
            "MIMIC_MESH".to_string(),
            if mesh.enabled { "on" } else { "off" }.to_string(),
        ),
        (
            "MIMIC_MESH_STALE_AFTER".to_string(),
            seconds(mesh.stale_after),
        ),
        (
            "MIMIC_MESH_STARTUP_WAIT".to_string(),
            seconds(mesh.startup_wait),
        ),
    ];
    let defaults = Limits::default();
    for (name, value, default) in [
        (
            "MIMIC_MESH_MAX_SERVICES",
            mesh.limits.max_services,
            defaults.max_services,
        ),
        (
            "MIMIC_MESH_MAX_ENDPOINTS",
            mesh.limits.max_endpoints,
            defaults.max_endpoints,
        ),
        (
            "MIMIC_MESH_MAX_VIEW_BYTES",
            mesh.limits.max_view_bytes,
            defaults.max_view_bytes,
        ),
    ] {
        if value != default {
            env.push((name.to_string(), value.to_string()));
        }
    }
    env
}

fn max_connections(env: &Env) -> Result<usize, ConfigError> {
    let var = "MIMIC_WEBHOOK_MAX_CONNECTIONS";
    let value = env.parse_or(var, 256_usize)?;
    if (1..=65535).contains(&value) {
        Ok(value)
    } else {
        Err(ConfigError::invalid(
            var,
            &value.to_string(),
            "expected 1 to 65535",
        ))
    }
}

fn request_timeout(env: &Env) -> Result<Duration, ConfigError> {
    let var = "MIMIC_WEBHOOK_REQUEST_TIMEOUT";
    let value = env.duration_or(var, Duration::from_secs(5))?;
    if value.is_zero() {
        let given = env.optional(var).unwrap_or_default();
        return Err(ConfigError::invalid(
            var,
            given,
            "expected a duration above 0",
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUIRED: [(&str, &str); 6] = [
        ("MIMIC_NAMESPACE", "mimic-system"),
        ("MIMIC_WEBHOOK_SERVICE", "mimic"),
        ("MIMIC_WEBHOOK_SECRET", "mimic-webhook-tls"),
        ("MIMIC_WEBHOOK_CONFIGURATION", "mimic-injector"),
        ("MIMIC_INJECT_SIDECAR_IMAGE", "sidecar:1"),
        ("MIMIC_INJECT_INIT_IMAGE", "init:1"),
    ];

    fn env(extra: &[(&str, &str)]) -> Env {
        Env::from_pairs(
            REQUIRED
                .iter()
                .chain(extra)
                .map(|(k, v)| (k.to_string(), v.to_string())),
        )
    }

    #[test]
    fn inj_08_defaults() {
        let cfg = WebhookConfig::from_env(&env(&[]), "1.2.3").unwrap();
        assert_eq!(cfg.addr, "0.0.0.0:8443".parse().unwrap());
        assert_eq!(cfg.inject.sidecar_log, "info");
        assert_eq!(cfg.inject.version, "1.2.3");
        let limits = cfg.inject.sidecar_resources.limits.unwrap();
        assert_eq!(limits["memory"].0, "128Mi");
    }

    #[test]
    fn inj_25_init_resources_default_valid_and_invalid() {
        let init = |pairs: &[(&str, &str)]| WebhookConfig::from_env(&env(pairs), "1");
        let default = init(&[]).unwrap().inject.init_resources;
        assert_eq!(
            serde_json::to_value(&default).unwrap(),
            serde_json::json!({
                "requests": {"cpu": "10m", "memory": "16Mi"},
                "limits": {"cpu": "100m", "memory": "32Mi"}
            })
        );
        let custom = r#"{"requests":{"cpu":"20m","memory":"24Mi"},"limits":{"memory":"48Mi"}}"#;
        let cfg = init(&[("MIMIC_INJECT_INIT_RESOURCES", custom)]).unwrap();
        assert_eq!(
            serde_json::to_value(&cfg.inject.init_resources).unwrap(),
            serde_json::from_str::<serde_json::Value>(custom).unwrap()
        );
        // The sidecar value is not touched by the init value.
        assert_eq!(
            cfg.inject.sidecar_resources.limits.unwrap()["memory"].0,
            "128Mi"
        );
        for bad in ["{not json", r#"{"limits":"128Mi"}"#, "[]"] {
            let err = init(&[("MIMIC_INJECT_INIT_RESOURCES", bad)])
                .err()
                .expect(bad);
            assert!(
                err.to_string().contains("MIMIC_INJECT_INIT_RESOURCES"),
                "{bad}: {err}"
            );
        }
    }

    const RESOURCE_VARS: [&str; 2] = [
        "MIMIC_INJECT_SIDECAR_RESOURCES",
        "MIMIC_INJECT_INIT_RESOURCES",
    ];

    fn with_resources(var: &str, json: &str) -> Result<WebhookConfig, ConfigError> {
        WebhookConfig::from_env(&env(&[(var, json)]), "1")
    }

    #[test]
    fn inj_26_bad_quantity_names_variable_and_key() {
        for var in RESOURCE_VARS {
            for bad in [
                "abc", "1.2.3Mi", "-1", "", "1Xi", "1mi", "Mi", "1e", "1e+", "1.5.",
            ] {
                let json = format!(r#"{{"limits":{{"memory":{bad:?}}}}}"#);
                let err = with_resources(var, &json).err().expect(bad).to_string();
                assert!(err.contains(var), "{bad:?}: {err}");
                assert!(err.contains("limits.memory"), "{bad:?}: {err}");
                assert!(!err.contains(&json), "{bad:?}: {err}");
            }
            let json = r#"{"requests":{"cpu":"50m","ephemeral-storage":"x1"}}"#;
            let err = with_resources(var, json).err().unwrap().to_string();
            assert!(err.contains("requests.ephemeral-storage"), "{err}");
            assert!(!err.contains(json), "{err}");
        }
    }

    #[test]
    fn inj_26_good_quantities_pass() {
        for var in RESOURCE_VARS {
            for good in [
                "100m",
                "0.5",
                "1Gi",
                "128974848",
                "129e6",
                "1E3",
                "1E",
                "+1",
                ".5",
                "5.",
                "0",
                "1.5Ki",
                "12e-3",
                "1n",
            ] {
                let json = format!(r#"{{"limits":{{"memory":{good:?}}}}}"#);
                with_resources(var, &json).unwrap_or_else(|e| panic!("{good:?}: {e}"));
            }
        }
    }

    #[test]
    fn inj_26_request_above_limit_is_refused() {
        for var in RESOURCE_VARS {
            for (key, request, limit) in [
                ("cpu", "200m", "100m"),
                ("cpu", "1.5", "1"),
                ("memory", "129Mi", "128Mi"),
                ("memory", "1Gi", "128974848"),
                ("memory", "129e6", "128974847"),
                ("ephemeral-storage", "2Gi", "1G"),
                // Quantities below 1n round up, as Kubernetes does.
                ("cpu", "1.5n", "1n"),
                ("cpu", "1e-50", "0"),
            ] {
                let value = format!(
                    r#"{{"requests":{{"{key}":"{request}"}},"limits":{{"{key}":"{limit}"}}}}"#
                );
                let err = with_resources(var, &value).err().expect(&value).to_string();
                assert!(err.contains(var), "{value}: {err}");
                assert!(err.contains(key), "{value}: {err}");
                assert!(!err.contains(&value), "{value}: {err}");
            }
            // Equal quantities in other units, a key without a limit, and other keys pass.
            for value in [
                r#"{"requests":{"memory":"128974848"},"limits":{"memory":"123Mi"}}"#,
                r#"{"requests":{"cpu":"1000m","memory":"1Gi"},"limits":{"cpu":"1","memory":"1024Mi"}}"#,
                r#"{"requests":{"cpu":"2"},"limits":{"memory":"1Mi"}}"#,
                r#"{"requests":{"cpu":"0.5n"},"limits":{"cpu":"1n"}}"#,
            ] {
                with_resources(var, value).unwrap_or_else(|e| panic!("{value}: {e}"));
            }
        }
    }

    #[test]
    fn msh_39_the_mesh_variables_for_the_sidecars() {
        let cfg = WebhookConfig::from_env(&env(&[]), "1").unwrap();
        fn pairs(cfg: &WebhookConfig) -> Vec<(&str, &str)> {
            cfg.inject
                .mesh_env
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect()
        }
        assert_eq!(
            pairs(&cfg),
            [
                ("MIMIC_MESH", "on"),
                ("MIMIC_MESH_STALE_AFTER", "60s"),
                ("MIMIC_MESH_STARTUP_WAIT", "2s"),
            ]
        );
        // MTL-56: the marks follow the same switch.
        assert!(cfg.inject.mesh);
        let extra = [
            ("MIMIC_MESH", "off"),
            ("MIMIC_MESH_STALE_AFTER", "90s"),
            ("MIMIC_MESH_STARTUP_WAIT", "500ms"),
            ("MIMIC_MESH_MAX_SERVICES", "7"),
            ("MIMIC_MESH_MAX_VIEW_BYTES", "64Ki"),
        ];
        let cfg = WebhookConfig::from_env(&env(&extra), "1").unwrap();
        assert_eq!(
            pairs(&cfg),
            [
                ("MIMIC_MESH", "off"),
                ("MIMIC_MESH_STALE_AFTER", "90s"),
                ("MIMIC_MESH_STARTUP_WAIT", "500ms"),
                ("MIMIC_MESH_MAX_SERVICES", "7"),
                ("MIMIC_MESH_MAX_VIEW_BYTES", "65536"),
            ]
        );
        assert!(!cfg.inject.mesh);
        // An invalid value exits 2 (the controller's own parsing).
        for (var, value) in [
            ("MIMIC_MESH_STALE_AFTER", "0s"),
            ("MIMIC_MESH_STALE_AFTER", "2h"),
            ("MIMIC_MESH_STARTUP_WAIT", "61s"),
        ] {
            let err = WebhookConfig::from_env(&env(&[(var, value)]), "1").err();
            assert!(err.is_some_and(|e| e.to_string().contains(var)), "{var}");
        }
    }

    #[test]
    fn tls_12_controller_url_names_the_service_and_the_sidecar_api_port() {
        let cfg = WebhookConfig::from_env(&env(&[]), "1").unwrap();
        assert_eq!(
            cfg.inject.controller_url,
            "https://mimic.mimic-system.svc:8444"
        );
        let extra = [("MIMIC_SIDECAR_API_ADDR", "0.0.0.0:9444")];
        let cfg = WebhookConfig::from_env(&env(&extra), "1").unwrap();
        assert_eq!(
            cfg.inject.controller_url,
            "https://mimic.mimic-system.svc:9444"
        );
    }

    #[test]
    fn inj_19_listener_limit_defaults_and_values() {
        let cfg = WebhookConfig::from_env(&env(&[]), "1").unwrap();
        assert_eq!(cfg.max_connections, 256);
        assert_eq!(cfg.request_timeout, Duration::from_secs(5));
        let extra = [
            ("MIMIC_WEBHOOK_MAX_CONNECTIONS", "4"),
            ("MIMIC_WEBHOOK_REQUEST_TIMEOUT", "500ms"),
        ];
        let cfg = WebhookConfig::from_env(&env(&extra), "1").unwrap();
        assert_eq!(cfg.max_connections, 4);
        assert_eq!(cfg.request_timeout, Duration::from_millis(500));
    }

    #[test]
    fn inj_08_each_required_variable_is_required() {
        for (var, _) in REQUIRED {
            let pairs = REQUIRED.iter().filter(|(k, _)| *k != var);
            let env = Env::from_pairs(pairs.map(|(k, v)| (k.to_string(), v.to_string())));
            let err = WebhookConfig::from_env(&env, "1").err().expect(var);
            assert!(err.to_string().contains(var), "{var}: {err}");
        }
    }

    #[test]
    fn inj_08_invalid_values_are_rejected() {
        for (var, value) in [
            ("MIMIC_WEBHOOK_ADDR", "nope"),
            ("MIMIC_WEBHOOK_MAX_CONNECTIONS", "0"),
            ("MIMIC_WEBHOOK_MAX_CONNECTIONS", "65536"),
            ("MIMIC_WEBHOOK_MAX_CONNECTIONS", "-1"),
            ("MIMIC_WEBHOOK_REQUEST_TIMEOUT", "0s"),
            ("MIMIC_WEBHOOK_REQUEST_TIMEOUT", "0ms"),
            ("MIMIC_WEBHOOK_REQUEST_TIMEOUT", "5"),
            ("MIMIC_INJECT_SIDECAR_RESOURCES", "{not json"),
            ("MIMIC_INJECT_SIDECAR_LOG", "info,=="),
        ] {
            let err = WebhookConfig::from_env(&env(&[(var, value)]), "1")
                .err()
                .expect(var);
            assert!(err.to_string().contains(var), "{var}: {err}");
        }
    }
}
