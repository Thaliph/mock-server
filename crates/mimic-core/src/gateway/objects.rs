//! The objects of an accepted Gateway (spec §7.10 "Generated objects").

use std::collections::BTreeSet;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::accept::Acceptance;
use super::input::Gateway;
use super::{
    ADMIN_PORT, ADMIN_PORT_NAME, GATEWAY_API_VERSION, GATEWAY_LABEL, MANAGED_BY, MANAGER, MAX_NAME,
    Settings, UID,
};
use crate::inject::{INJECT_DISABLED, INJECT_LABEL, literal};

/// `app.kubernetes.io/name` of the generated objects and pods.
const APP_NAME: &str = "mimic-gateway";
/// The gateway's entry point.
const COMMAND: &str = "/usr/local/bin/mimic-sidecar";

/// Characters of the Gateway name kept in the hashed form.
const HASHED_PREFIX: usize = 46;
/// Hex digits of the SHA-256 in the hashed form.
const HASH_DIGITS: usize = 10;

/// The name of the Deployment, Service and PodDisruptionBudget of the Gateway `gateway`
/// (GW-01): `<gateway>-mimic` when that is a DNS-1035 label of at most 63 characters
/// (GEP-1762), else a cut of the name, `-`, 10 hex digits of its SHA-256 and `-mimic`.
pub fn name(gateway: &str) -> String {
    let plain = format!("{gateway}-mimic");
    if plain.len() <= MAX_NAME && dns_1035(&plain) {
        return plain;
    }
    let mut cut = String::new();
    if !gateway.starts_with(|c: char| c.is_ascii_lowercase()) {
        cut.push('g');
    }
    cut.extend(gateway.chars().map(|c| if c == '.' { '-' } else { c }));
    let mut out: String = cut.chars().take(HASHED_PREFIX).collect();
    out.truncate(out.trim_end_matches('-').len());
    out.push('-');
    out.push_str(&hex(&Sha256::digest(gateway.as_bytes()), HASH_DIGITS));
    out.push_str("-mimic");
    out
}

/// `[a-z]([-a-z0-9]*[a-z0-9])?`.
fn dns_1035(s: &str) -> bool {
    let b = s.as_bytes();
    let inner = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-';
    match (b.first(), b.last()) {
        (Some(first), Some(last)) => {
            first.is_ascii_lowercase() && *last != b'-' && b.iter().all(inner)
        }
        _ => false,
    }
}

/// The first `digits` lower-case hex digits of `bytes`.
fn hex(bytes: &[u8], digits: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|b| [HEX[usize::from(b >> 4)], HEX[usize::from(b & 0xf)]])
        .take(digits)
        .map(char::from)
        .collect()
}

/// The three objects of an accepted Gateway, as server-side apply bodies.
#[derive(Debug, Clone, PartialEq)]
pub struct Objects {
    pub deployment: Value,
    pub service: Value,
    pub pod_disruption_budget: Value,
}

/// The objects of `gw` (GW-05, GW-06); `None` exactly when it is not accepted (GW-07). The
/// listener order is never read: the ports are the sorted ones of the acceptance.
pub fn objects(
    gw: &Gateway,
    acceptance: &Acceptance,
    settings: &Settings,
    controller_ca: &str,
) -> Option<Objects> {
    if !acceptance.is_accepted() || controller_ca.is_empty() {
        return None;
    }
    let ports = acceptance.ports();
    let (https_ports, cert_secrets) = served_https(gw, acceptance);
    let metadata = json!({
        "labels": {
            MANAGED_BY: MANAGER,
            "app.kubernetes.io/name": APP_NAME,
            "gateway.networking.k8s.io/gateway-class-name": gw.class,
            "gateway.networking.k8s.io/gateway-name": gw.name,
            GATEWAY_LABEL: gw.name,
        },
        "name": name(&gw.name),
        "namespace": gw.namespace,
        // No `blockOwnerDeletion`: the admission policy refuses it (§7.10).
        "ownerReferences": [{
            "apiVersion": GATEWAY_API_VERSION,
            "controller": true,
            "kind": "Gateway",
            "name": gw.name,
            "uid": gw.uid,
        }],
    });
    let selector = json!({GATEWAY_LABEL: gw.name});
    let ports_env = ports
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut container_ports: Vec<Value> = ports
        .iter()
        .map(|p| json!({"containerPort": p, "protocol": "TCP"}))
        .collect();
    container_ports
        .push(json!({"containerPort": ADMIN_PORT, "name": ADMIN_PORT_NAME, "protocol": "TCP"}));
    let service_ports: Vec<Value> = ports
        .iter()
        .map(|p| {
            json!({
                "name": format!("{}-{p}", protocol(acceptance, *p)),
                "port": p,
                "protocol": "TCP",
                "targetPort": p,
            })
        })
        .collect();
    let mut env = vec![
        json!({"name": "MIMIC_CONTROLLER_CA", "value": literal(controller_ca)}),
        json!({"name": "MIMIC_CONTROLLER_URL", "value": literal(&settings.controller_url)}),
    ];
    if !https_ports.is_empty() {
        let https_ports_env = https_ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        env.push(json!({"name": "MIMIC_GATEWAY_HTTPS_PORTS", "value": https_ports_env}));
    }
    env.extend([
        json!({"name": "MIMIC_GATEWAY_NAME", "value": literal(&gw.name)}),
        json!({"name": "MIMIC_GATEWAY_PORTS", "value": ports_env}),
        json!({"name": "MIMIC_LOG", "value": literal(&settings.log)}),
        json!({"name": "MIMIC_MAX_CONNECTIONS", "value": settings.max_connections.to_string()}),
        json!({"name": "MIMIC_ROLE", "value": "gateway"}),
    ]);
    let mut volumes = vec![json!({
        "name": "mimic-token",
        "projected": {
            "sources": [{
                "serviceAccountToken": {
                    "audience": "mimic.platform.io",
                    "expirationSeconds": 3600,
                    "path": "token",
                }
            }]
        },
    })];
    let mut volume_mounts = vec![json!({
        "mountPath": "/var/run/secrets/mimic.platform.io",
        "name": "mimic-token",
        "readOnly": true,
    })];
    for (idx, secret_name) in cert_secrets.iter().enumerate() {
        let vol_name = format!("mimic-cert-{idx}");
        volumes.push(json!({
            "name": vol_name,
            "secret": {
                "defaultMode": 288,
                "items": [
                    {"key": "tls.crt", "path": "tls.crt"},
                    {"key": "tls.key", "path": "tls.key"},
                ],
                "optional": true,
                "secretName": secret_name,
            },
        }));
        volume_mounts.push(json!({
            "mountPath": format!("/var/run/mimic/certs/{secret_name}"),
            "name": vol_name,
            "readOnly": true,
        }));
    }
    let mut pod_security_context = json!({
        "runAsGroup": UID,
        "runAsNonRoot": true,
        "runAsUser": UID,
        "seccompProfile": {"type": "RuntimeDefault"},
        // Binds ports below 1024 without a capability; allowed by `restricted`.
        "sysctls": [{"name": "net.ipv4.ip_unprivileged_port_start", "value": "0"}],
    });
    if !cert_secrets.is_empty() {
        pod_security_context["fsGroup"] = json!(UID);
    }
    let deployment = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": metadata,
        "spec": {
            "replicas": acceptance.replicas,
            "selector": {"matchLabels": selector},
            "strategy": {"rollingUpdate": {"maxSurge": 1, "maxUnavailable": 0}, "type": "RollingUpdate"},
            "template": {
                "metadata": {"labels": {
                    "app.kubernetes.io/name": APP_NAME,
                    GATEWAY_LABEL: gw.name,
                    INJECT_LABEL: INJECT_DISABLED,
                }},
                "spec": {
                    "automountServiceAccountToken": false,
                    "containers": [{
                        "command": [COMMAND],
                        "env": env,
                        "image": settings.image,
                        "livenessProbe": {"httpGet": {"path": "/healthz", "port": ADMIN_PORT}},
                        "name": "gateway",
                        "ports": container_ports,
                        "readinessProbe": {"httpGet": {"path": "/readyz", "port": ADMIN_PORT}},
                        "resources": settings.resources,
                        "securityContext": {
                            "allowPrivilegeEscalation": false,
                            "capabilities": {"drop": ["ALL"]},
                            "readOnlyRootFilesystem": true,
                        },
                        "volumeMounts": volume_mounts,
                    }],
                    "enableServiceLinks": false,
                    "securityContext": pod_security_context,
                    "topologySpreadConstraints": [{
                        "labelSelector": {"matchLabels": selector},
                        "maxSkew": 1,
                        "topologyKey": "kubernetes.io/hostname",
                        "whenUnsatisfiable": "ScheduleAnyway",
                    }],
                    "volumes": volumes,
                },
            },
        },
    });
    let service = json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": metadata,
        "spec": {
            "ports": service_ports,
            "selector": selector,
            "type": settings.service_type.as_str(),
        },
    });
    let pod_disruption_budget = json!({
        "apiVersion": "policy/v1",
        "kind": "PodDisruptionBudget",
        "metadata": metadata,
        "spec": {"maxUnavailable": 1, "selector": {"matchLabels": selector}},
    });
    Some(Objects {
        deployment,
        service,
        pod_disruption_budget,
    })
}

/// Distinct ports and Secret names of the served `HTTPS` listeners, each sorted ascending.
fn served_https<'a>(
    gw: &'a Gateway,
    acceptance: &Acceptance,
) -> (BTreeSet<u16>, BTreeSet<&'a str>) {
    let mut ports = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    for (listener, state) in gw.listeners.iter().zip(&acceptance.listeners) {
        if !state.served || state.protocol != "HTTPS" {
            continue;
        }
        ports.insert(state.port);
        if let Some(refs) = listener
            .tls
            .as_ref()
            .and_then(|t| t.certificate_refs.as_deref())
        {
            for r in refs {
                secrets.insert(r.name.as_str());
            }
        }
    }
    (ports, secrets)
}

/// The protocol of the first served listener on `port`, in lower case (`http`, `https`).
fn protocol(acceptance: &Acceptance, port: u16) -> String {
    acceptance
        .listeners
        .iter()
        .find(|l| l.served && l.port == port)
        .map(|l| l.protocol.to_ascii_lowercase())
        .unwrap_or_default()
}
