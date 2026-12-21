//! Configuration of the gateway role (spec §10.3): `MIMIC_ROLE`, read before any sidecar
//! variable, and the `MIMIC_GATEWAY_*` variables with `MIMIC_MAX_CONNECTIONS`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::time::Duration;

use mimic_core::gateway::ADMIN_PORT;
use mimic_core::gateway::host::valid as valid_hostname;
use mimic_core::mesh::mirror;
use mimic_runtime::config::{ConfigError, Env};

use crate::discovery::controller_target;
use crate::listener;
use crate::mesh::{
    CONNECT_VAR, ENDPOINT_LABELS_VAR, KIB, MIB, POOL_IDLE_VAR, RETRY_BUFFER_VAR, RETRY_TOTAL_VAR,
    STALE_VAR, duration, duration_in, number, size,
};

const ROLE_VAR: &str = "MIMIC_ROLE";
const PORTS_VAR: &str = "MIMIC_GATEWAY_PORTS";
const HEADER_TIMEOUT_VAR: &str = "MIMIC_GATEWAY_HEADER_TIMEOUT";
const IDLE_TIMEOUT_VAR: &str = "MIMIC_GATEWAY_IDLE_TIMEOUT";
const STREAM_IDLE_TIMEOUT_VAR: &str = "MIMIC_GATEWAY_STREAM_IDLE_TIMEOUT";
const DRAIN_DELAY_VAR: &str = "MIMIC_GATEWAY_DRAIN_DELAY";
const GATEWAY_NAME_VAR: &str = "MIMIC_GATEWAY_NAME";
const HTTPS_PORTS_VAR: &str = "MIMIC_GATEWAY_HTTPS_PORTS";
const CERT_DIR_VAR: &str = "MIMIC_GATEWAY_CERT_DIR";
const CERT_POLL_VAR: &str = "MIMIC_GATEWAY_CERT_POLL";
const DEFAULT_CERT_DIR: &str = "/var/run/mimic/certs";

const HEADER_TIMEOUT_RANGE: RangeInclusive<Duration> =
    Duration::from_secs(1)..=Duration::from_secs(5 * 60);
const IDLE_TIMEOUT_RANGE: RangeInclusive<Duration> =
    Duration::from_secs(1)..=Duration::from_secs(60 * 60);
const STREAM_IDLE_TIMEOUT_RANGE: RangeInclusive<Duration> =
    Duration::from_secs(1)..=Duration::from_secs(60 * 60);
const DRAIN_DELAY_RANGE: RangeInclusive<Duration> = Duration::ZERO..=Duration::from_secs(60);
const CERT_POLL_RANGE: RangeInclusive<Duration> =
    Duration::from_secs(1)..=Duration::from_secs(5 * 60);

/// What `mimic-sidecar` runs as (`MIMIC_ROLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Sidecar,
    Gateway,
    External,
}

impl Role {
    /// Unset or `sidecar`: the sidecar; `gateway`: the gateway role; `external`: VM external
    /// sidecar; anything else is invalid.
    pub fn from_env(env: &Env) -> Result<Role, ConfigError> {
        match env.optional(ROLE_VAR) {
            None | Some("sidecar") => Ok(Role::Sidecar),
            Some("gateway") => Ok(Role::Gateway),
            Some("external") => Ok(Role::External),
            Some(value) => Err(ConfigError::invalid(
                ROLE_VAR,
                value,
                "expected sidecar, gateway or external",
            )),
        }
    }
}

/// Most listener ports of one gateway.
pub const MAX_PORTS: usize = 64;
/// Longest `MIMIC_GATEWAY_PORTS` value: `MAX_PORTS` ports of 5 digits and their commas.
const MAX_PORTS_LEN: usize = MAX_PORTS * 6;

/// Where the gateway pulls its view when `MIMIC_CONTROLLER_URL` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayController {
    pub url: String,
    pub ca: String,
    pub server_name: Option<String>,
    pub token_file: PathBuf,
    pub gateway_name: String,
}

/// The gateway role's configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayConfig {
    /// As written: 1 to 64 distinct ports, never the admin port.
    pub ports: Vec<u16>,
    /// Time allowed for a request head, from the accept or from the first byte after an answer.
    pub header_timeout: Duration,
    /// An idle keep-alive connection is closed after this long.
    pub idle_timeout: Duration,
    /// A routed request with no head or body progress for this long is ended.
    pub stream_idle_timeout: Duration,
    /// After `SIGTERM`, how long listeners keep accepting while `/readyz` is `503`.
    pub drain_delay: Duration,
    /// Connections served at once, over all listeners together.
    pub max_connections: usize,
    /// Optional controller target (`MIMIC_CONTROLLER_URL`).
    pub controller: Option<GatewayController>,
    /// Ports of `ports` that terminate TLS (`MIMIC_GATEWAY_HTTPS_PORTS`).
    pub https_ports: BTreeSet<u16>,
    /// Directory holding mounted TLS Secret subdirectories (`MIMIC_GATEWAY_CERT_DIR`).
    pub cert_dir: PathBuf,
    /// Period of certificate file polls (`MIMIC_GATEWAY_CERT_POLL`).
    pub cert_poll: Duration,
    /// `MIMIC_MESH_STALE_AFTER`.
    pub stale_after: Duration,
    /// `MIMIC_MESH_CONNECT_TIMEOUT`.
    pub connect_timeout: Duration,
    /// `MIMIC_MESH_POOL_IDLE_TIMEOUT`.
    pub pool_idle_timeout: Duration,
    /// `MIMIC_MESH_RETRY_BUFFER`.
    pub retry_buffer: usize,
    /// `MIMIC_MESH_RETRY_BUFFER_TOTAL`.
    pub retry_buffer_total: usize,
    /// `MIMIC_METRICS_MAX_ENDPOINTS`.
    pub max_endpoint_labels: usize,
    /// Test-only overrides (never read from env, ADM-29 pattern).
    #[doc(hidden)]
    pub avoid_failed_for: Duration,
    #[doc(hidden)]
    pub refusal_delay: Duration,
    #[doc(hidden)]
    pub mirror_timeout: Duration,
    #[doc(hidden)]
    pub seed: Option<u64>,
    #[doc(hidden)]
    pub redirect: BTreeMap<SocketAddr, SocketAddr>,
}

impl Default for GatewayConfig {
    fn default() -> GatewayConfig {
        GatewayConfig {
            ports: Vec::new(),
            header_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(60),
            stream_idle_timeout: Duration::from_secs(300),
            drain_delay: Duration::from_secs(5),
            max_connections: listener::DEFAULT_MAX_CONNECTIONS,
            controller: None,
            https_ports: BTreeSet::new(),
            cert_dir: PathBuf::from(DEFAULT_CERT_DIR),
            cert_poll: Duration::from_secs(10),
            stale_after: Duration::from_secs(60),
            connect_timeout: Duration::from_secs(2),
            pool_idle_timeout: Duration::from_secs(90),
            retry_buffer: 64 * KIB,
            retry_buffer_total: 8 * MIB,
            max_endpoint_labels: 256,
            avoid_failed_for: Duration::from_secs(5),
            refusal_delay: Duration::from_millis(25),
            mirror_timeout: Duration::from_millis(mirror::TIMEOUT_MS),
            seed: None,
            redirect: BTreeMap::new(),
        }
    }
}

impl GatewayConfig {
    pub fn from_env(env: &Env, shutdown_grace: Duration) -> Result<GatewayConfig, ConfigError> {
        let defaults = GatewayConfig::default();
        let drain_delay = duration_in(
            env,
            DRAIN_DELAY_VAR,
            defaults.drain_delay,
            DRAIN_DELAY_RANGE,
            "expected a duration from 0s to 60s",
        )?;
        if drain_delay >= shutdown_grace {
            return Err(ConfigError::invalid(
                DRAIN_DELAY_VAR,
                env.optional(DRAIN_DELAY_VAR).unwrap_or("5s"),
                "must be less than MIMIC_SHUTDOWN_GRACE",
            ));
        }
        let controller = match controller_target(env)? {
            Some(ctrl) => {
                let gateway_name = env.required(GATEWAY_NAME_VAR)?;
                if gateway_name.is_empty()
                    || gateway_name.starts_with("*.")
                    || !valid_hostname(gateway_name)
                {
                    return Err(ConfigError::invalid(
                        GATEWAY_NAME_VAR,
                        gateway_name,
                        "expected a DNS-1123 subdomain of at most 253 characters",
                    ));
                }
                Some(GatewayController {
                    url: ctrl.url,
                    ca: ctrl.ca,
                    server_name: ctrl.server_name,
                    token_file: ctrl.token_file,
                    gateway_name: gateway_name.to_string(),
                })
            }
            None => None,
        };
        let ports = ports(env.required(PORTS_VAR)?)?;
        let https_ports = https_ports(env, &ports)?;
        let cert_dir = env
            .optional(CERT_DIR_VAR)
            .map_or_else(|| PathBuf::from(DEFAULT_CERT_DIR), PathBuf::from);
        let cert_poll = duration_in(
            env,
            CERT_POLL_VAR,
            defaults.cert_poll,
            CERT_POLL_RANGE,
            "expected a duration from 1s to 5m",
        )?;
        Ok(GatewayConfig {
            ports,
            header_timeout: duration_in(
                env,
                HEADER_TIMEOUT_VAR,
                defaults.header_timeout,
                HEADER_TIMEOUT_RANGE,
                "expected a duration from 1s to 5m",
            )?,
            idle_timeout: duration_in(
                env,
                IDLE_TIMEOUT_VAR,
                defaults.idle_timeout,
                IDLE_TIMEOUT_RANGE,
                "expected a duration from 1s to 1h",
            )?,
            stream_idle_timeout: duration_in(
                env,
                STREAM_IDLE_TIMEOUT_VAR,
                defaults.stream_idle_timeout,
                STREAM_IDLE_TIMEOUT_RANGE,
                "expected a duration from 1s to 1h",
            )?,
            drain_delay,
            max_connections: listener::max_connections(env)?,
            controller,
            https_ports,
            cert_dir,
            cert_poll,
            stale_after: duration(
                env,
                STALE_VAR,
                defaults.stale_after,
                Duration::from_secs(1),
                Duration::from_secs(3600),
            )?,
            connect_timeout: duration(
                env,
                CONNECT_VAR,
                defaults.connect_timeout,
                Duration::from_millis(100),
                Duration::from_secs(10),
            )?,
            pool_idle_timeout: duration(
                env,
                POOL_IDLE_VAR,
                defaults.pool_idle_timeout,
                Duration::from_secs(1),
                Duration::from_secs(3600),
            )?,
            retry_buffer: size(env, RETRY_BUFFER_VAR, defaults.retry_buffer, 0..=MIB)?,
            retry_buffer_total: size(
                env,
                RETRY_TOTAL_VAR,
                defaults.retry_buffer_total,
                MIB..=64 * MIB,
            )?,
            max_endpoint_labels: number(
                env,
                ENDPOINT_LABELS_VAR,
                defaults.max_endpoint_labels,
                10_000,
            )?,
            ..defaults
        })
    }
}

fn ports(value: &str) -> Result<Vec<u16>, ConfigError> {
    parse_port_list(PORTS_VAR, value)
}

fn https_ports(env: &Env, allowed: &[u16]) -> Result<BTreeSet<u16>, ConfigError> {
    let Some(value) = env.optional(HTTPS_PORTS_VAR) else {
        return Ok(BTreeSet::new());
    };
    let parsed = parse_port_list(HTTPS_PORTS_VAR, value)?;
    let set: BTreeSet<u16> = parsed.into_iter().collect();
    if !set.iter().all(|p| allowed.contains(p)) {
        return Err(ConfigError::invalid(
            HTTPS_PORTS_VAR,
            value,
            "every HTTPS port must be in MIMIC_GATEWAY_PORTS",
        ));
    }
    Ok(set)
}

fn parse_port_list(var: &str, value: &str) -> Result<Vec<u16>, ConfigError> {
    let invalid = |reason: &str| ConfigError::invalid(var, value, reason);
    // Bounded before the split: the work does not grow with the value.
    if value.len() > MAX_PORTS_LEN {
        return Err(ConfigError::Rejected {
            var: var.into(),
            reason: format!("too long: more than {MAX_PORTS_LEN} bytes"),
        });
    }
    let mut ports = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in value.split(',') {
        // Digits only, no sign, no leading zero, at most 5 of them.
        let digits = !entry.is_empty()
            && entry.len() <= 5
            && entry.bytes().all(|b| b.is_ascii_digit())
            && !entry.starts_with('0');
        let port = entry
            .parse::<u16>()
            .ok()
            .filter(|_| digits)
            .ok_or_else(|| invalid("expected comma-separated numbers from 1 to 65535"))?;
        if port == ADMIN_PORT {
            return Err(invalid(&format!("{ADMIN_PORT} is the admin port")));
        }
        if !seen.insert(port) {
            return Err(invalid("a port is listed twice"));
        }
        ports.push(port);
    }
    if ports.len() > MAX_PORTS {
        return Err(invalid("more than 64 ports"));
    }
    Ok(ports)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        Env::from_pairs(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())))
    }

    fn ports(value: &str) -> Result<Vec<u16>, String> {
        GatewayConfig::from_env(
            &env(&[("MIMIC_GATEWAY_PORTS", value)]),
            Duration::from_secs(30),
        )
        .map(|c| c.ports)
        .map_err(|e| e.to_string())
    }

    #[test]
    fn gw_18_role_is_sidecar_or_gateway_exactly() {
        assert_eq!(Role::from_env(&env(&[])).unwrap(), Role::Sidecar);
        // An empty value is unset, as for every variable (spec §10).
        assert_eq!(
            Role::from_env(&env(&[("MIMIC_ROLE", "")])).unwrap(),
            Role::Sidecar
        );
        assert_eq!(
            Role::from_env(&env(&[("MIMIC_ROLE", "sidecar")])).unwrap(),
            Role::Sidecar
        );
        assert_eq!(
            Role::from_env(&env(&[("MIMIC_ROLE", "gateway")])).unwrap(),
            Role::Gateway
        );
        for bad in ["proxy", "Gateway", " gateway", "gateway "] {
            let error = Role::from_env(&env(&[("MIMIC_ROLE", bad)])).unwrap_err();
            assert!(error.to_string().contains("MIMIC_ROLE"), "{bad:?}: {error}");
        }
    }

    #[test]
    fn gw_18_ports_are_digits_without_sign_leading_zero_or_empty_entry() {
        assert_eq!(ports("80"), Ok(vec![80]));
        assert_eq!(ports("8080,80,65535,1"), Ok(vec![8080, 80, 65535, 1]));
        let many: Vec<String> = (1..=64).map(|p| p.to_string()).collect();
        assert_eq!(ports(&many.join(",")).map(|p| p.len()), Ok(64));
        for bad in [
            "+80",
            "080",
            " 80",
            "80 ",
            "80,",
            ",80",
            "80,,81",
            "0",
            "65536",
            "99999999999",
            "15100",
            "80,80",
            "http",
            "-1",
        ] {
            let error = ports(bad).unwrap_err();
            assert!(error.contains("MIMIC_GATEWAY_PORTS"), "{bad:?}: {error}");
        }
        let error = ports(
            &(1..=65)
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(","),
        );
        assert!(error.is_err());
    }

    #[test]
    fn gw_18_a_ports_value_over_the_bound_is_refused_before_the_split() {
        // 64 entries of 6 bytes at most: one byte more is refused whatever it holds.
        let long = format!("{}1", "1,".repeat(MAX_PORTS * 3));
        assert!(long.len() > MAX_PORTS * 6);
        let error = ports(&long).unwrap_err();
        assert!(error.contains("MIMIC_GATEWAY_PORTS"), "{error}");
        assert!(error.contains("too long"), "{error}");
    }

    #[test]
    fn gw_18_timeouts_default_and_bounds() {
        let grace = Duration::from_secs(30);
        let config =
            GatewayConfig::from_env(&env(&[("MIMIC_GATEWAY_PORTS", "80")]), grace).unwrap();
        assert_eq!(config.header_timeout, Duration::from_secs(10));
        assert_eq!(config.idle_timeout, Duration::from_secs(60));
        assert_eq!(config.stream_idle_timeout, Duration::from_secs(300));
        assert_eq!(config.drain_delay, Duration::from_secs(5));
        assert_eq!(
            config.max_connections,
            crate::listener::DEFAULT_MAX_CONNECTIONS
        );
        let with = |var: &str, value: &str| {
            GatewayConfig::from_env(&env(&[("MIMIC_GATEWAY_PORTS", "80"), (var, value)]), grace)
        };
        let header = "MIMIC_GATEWAY_HEADER_TIMEOUT";
        let idle = "MIMIC_GATEWAY_IDLE_TIMEOUT";
        assert_eq!(
            with(header, "1s").unwrap().header_timeout,
            Duration::from_secs(1)
        );
        assert_eq!(
            with(header, "5m").unwrap().header_timeout,
            Duration::from_secs(300)
        );
        assert_eq!(
            with(idle, "1s").unwrap().idle_timeout,
            Duration::from_secs(1)
        );
        assert_eq!(
            with(idle, "1h").unwrap().idle_timeout,
            Duration::from_secs(3600)
        );
        for (var, value) in [
            (header, "0s"),
            (header, "500ms"),
            (header, "6m"),
            (header, "soon"),
            (idle, "0s"),
            (idle, "999ms"),
            (idle, "2h"),
        ] {
            let error = with(var, value).unwrap_err().to_string();
            assert!(error.contains(var), "{var}={value}: {error}");
        }
        assert_eq!(
            with("MIMIC_MAX_CONNECTIONS", "4").unwrap().max_connections,
            4
        );
        assert!(with("MIMIC_MAX_CONNECTIONS", "0").is_err());
    }

    #[test]
    fn gw_52_controller_and_tuning_bounds() {
        let grace = Duration::from_secs(30);
        let with = |extra: &[(&str, &str)]| {
            let mut pairs = vec![("MIMIC_GATEWAY_PORTS", "80")];
            pairs.extend_from_slice(extra);
            GatewayConfig::from_env(&env(&pairs), grace)
        };
        assert_eq!(
            with(&[("MIMIC_GATEWAY_STREAM_IDLE_TIMEOUT", "1s")])
                .unwrap()
                .stream_idle_timeout,
            Duration::from_secs(1)
        );
        assert_eq!(
            with(&[("MIMIC_GATEWAY_DRAIN_DELAY", "0s")])
                .unwrap()
                .drain_delay,
            Duration::ZERO
        );
        assert_eq!(
            with(&[("MIMIC_MESH_RETRY_BUFFER", "128Ki")])
                .unwrap()
                .retry_buffer,
            128 * KIB
        );
        assert_eq!(
            with(&[("MIMIC_MESH_RETRY_BUFFER_TOTAL", "16Mi")])
                .unwrap()
                .retry_buffer_total,
            16 * MIB
        );
        assert!(
            with(&[("MIMIC_MESH_STALE_AFTER", "0s")])
                .unwrap_err()
                .to_string()
                .contains("MIMIC_MESH_STALE_AFTER")
        );
        assert!(
            with(&[("MIMIC_MESH_RETRY_BUFFER_TOTAL", "512Ki")])
                .unwrap_err()
                .to_string()
                .contains("MIMIC_MESH_RETRY_BUFFER_TOTAL")
        );
    }

    #[test]
    fn gw_113_https_ports_and_cert_store_config() {
        let grace = Duration::from_secs(30);
        let cfg =
            GatewayConfig::from_env(&env(&[("MIMIC_GATEWAY_PORTS", "80,443")]), grace).unwrap();
        assert!(cfg.https_ports.is_empty());
        assert_eq!(cfg.cert_dir, PathBuf::from("/var/run/mimic/certs"));
        assert_eq!(cfg.cert_poll, Duration::from_secs(10));

        let ok = GatewayConfig::from_env(
            &env(&[
                ("MIMIC_GATEWAY_PORTS", "80,443,8443"),
                ("MIMIC_GATEWAY_HTTPS_PORTS", "8443,443"),
                ("MIMIC_GATEWAY_CERT_DIR", "/tmp/certs"),
                ("MIMIC_GATEWAY_CERT_POLL", "1s"),
            ]),
            grace,
        )
        .unwrap();
        assert_eq!(ok.https_ports, BTreeSet::from([443, 8443]));
        assert_eq!(ok.cert_dir, PathBuf::from("/tmp/certs"));
        assert_eq!(ok.cert_poll, Duration::from_secs(1));

        let max_poll = GatewayConfig::from_env(
            &env(&[
                ("MIMIC_GATEWAY_PORTS", "80"),
                ("MIMIC_GATEWAY_CERT_POLL", "5m"),
            ]),
            grace,
        )
        .unwrap();
        assert_eq!(max_poll.cert_poll, Duration::from_secs(300));

        for (var, val) in [
            ("MIMIC_GATEWAY_HTTPS_PORTS", "8443"),
            ("MIMIC_GATEWAY_HTTPS_PORTS", "443,443"),
            ("MIMIC_GATEWAY_HTTPS_PORTS", "x"),
            ("MIMIC_GATEWAY_HTTPS_PORTS", "0443"),
            ("MIMIC_GATEWAY_HTTPS_PORTS", "443,"),
            ("MIMIC_GATEWAY_HTTPS_PORTS", "15100"),
            ("MIMIC_GATEWAY_CERT_POLL", "0s"),
            ("MIMIC_GATEWAY_CERT_POLL", "999ms"),
            ("MIMIC_GATEWAY_CERT_POLL", "5m1s"),
            ("MIMIC_GATEWAY_CERT_POLL", "6m"),
            ("MIMIC_GATEWAY_CERT_POLL", "abc"),
        ] {
            let err = GatewayConfig::from_env(
                &env(&[("MIMIC_GATEWAY_PORTS", "80,443"), (var, val)]),
                grace,
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains(var), "{var}={val}: {err}");
        }
    }
}
