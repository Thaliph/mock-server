//! Injection decision (spec §7.1): which pods get the sidecar, which are skipped and why.

use crate::discovery::observed::pointer_token;
use crate::mesh::application::{self, InvalidName, LABEL_VALUE_MAX, application_of};
use crate::mock::TcpPolicy;
use k8s_openapi::api::core::v1::{Container, HTTPGetAction, Pod, Probe, ResourceRequirements};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Label key read on namespaces and pods.
pub const INJECT_LABEL: &str = "mimic.platform.io/inject";
/// The value of [`INJECT_LABEL`] on a pod that the webhook leaves untouched.
pub const INJECT_DISABLED: &str = "disabled";
/// Name of the injected sidecar init container, also the idempotence marker.
pub const SIDECAR_NAME: &str = "mimic-sidecar";
/// Name of the injected iptables init container.
pub const INIT_NAME: &str = "mimic-init";
/// Annotation holding the injected version.
pub const INJECTED_ANNOTATION: &str = "mimic.platform.io/injected";
/// Annotation of a pod that the webhook did not inject: why ([`SkipReason`]).
const SKIPPED_ANNOTATION: &str = "mimic.platform.io/skipped";
/// Label holding the deployment of an injected pod: the load test generator selects its targets
/// by it (spec §7.8, LDT-20).
pub const DEPLOYMENT_LABEL: &str = "mimic.platform.io/deployment";
/// The application mark: the annotation that says which application an injected pod is (§7.13
/// "Marks").
pub const APPLICATION_MARK: &str = "mimic.platform.io/mesh-application";
/// The receiver mark: the label with the version of the encryption that the sidecar accepts.
pub const RECEIVER_MARK: &str = "mimic.platform.io/mesh-tls";
/// The value written to [`RECEIVER_MARK`] by this version of mimic.
pub const RECEIVER_MARK_VERSION: &str = "1";
/// Annotation of an injected pod: the probes and the hooks with which the kubelet calls the app
/// directly.
pub const PLAIN_PROBES_ANNOTATION: &str = "mimic.platform.io/plain-probes";
/// Annotation of an injected pod without an identity: why.
pub const MESH_SKIPPED_ANNOTATION: &str = "mimic.platform.io/mesh-skipped";
/// Value of [`MESH_SKIPPED_ANNOTATION`]: the name of the application is not valid.
const INVALID_APPLICATION: &str = "invalid-application";
/// Sidecar admin port (probes, `/app-health`).
const ADMIN_PORT: i32 = 15100;
/// Name of the admin port, so that a `PodMonitor` can scrape it (spec §7.1, MON-03).
const ADMIN_PORT_NAME: &str = "mimic-admin";
/// Ports the sidecar owns in the pod's network namespace.
pub const RESERVED_PORTS: [i32; 3] = [15001, 15006, 15100];
/// UID of the sidecar, which the app must not use.
pub const PROXY_UID: i64 = 1337;
/// Volume holding the trust bundles, written by the sidecar and the `mimic-trust-<n>` containers.
const TRUST_VOLUME: &str = "mimic-trust";
/// `sizeLimit` of `mimic-trust`, in MiB.
pub const TRUST_VOLUME_LIMIT_MIB: u64 = 32;
/// Whether an egress cap leaves room in a volume of `limit_bytes` for `egress.tmp` and
/// `egress.json`, which exist together while the sidecar writes (§11.1).
pub fn egress_cap_fits(max_bytes: usize, limit_bytes: usize) -> bool {
    max_bytes < limit_bytes / 2
}
/// Volume holding the projected token for the sidecar API.
const TOKEN_VOLUME: &str = "mimic-token";
/// Where app containers see their image's trust bundle.
const APP_TRUST_PATH: &str = "/etc/mimic/tls";
/// Prefix of the injected trust init containers.
const TRUST_PREFIX: &str = "mimic-trust-";
/// Options pointing a JVM at the PKCS12 trust store (spec §7.1).
const JAVA_TRUST_OPTIONS: &str = "-Djavax.net.ssl.trustStore=/etc/mimic/tls/truststore.p12 -Djavax.net.ssl.trustStoreType=PKCS12 -Djavax.net.ssl.trustStorePassword=mimic";
/// Namespaces that are never injected, besides the controller's own.
pub const EXCLUDED_NAMESPACES: [&str; 3] = ["kube-system", "kube-public", "kube-node-lease"];

/// Whether mimic never injects a pod of `namespace`. The mesh ignores its marks (spec §7.13).
pub fn excluded(namespace: &str, controller_namespace: &str) -> bool {
    namespace == controller_namespace || EXCLUDED_NAMESPACES.contains(&namespace)
}

/// Value of the injection label on the pod's namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceMode {
    Enabled,
    Selected,
    Absent,
}

/// Why a pod is skipped (annotation `mimic.platform.io/skipped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkipReason {
    HostNetwork,
    UnsupportedOwner,
    PortConflict,
    UidConflict,
    NameConflict,
    /// The webhook could not decide or build the patch (#635, HA-03). `decide` never gives it.
    Unavailable,
}

/// Why a pod is left alone, without the `skipped` annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Untouched {
    ExcludedNamespace,
    PodDisabled,
    NotSelected,
    AlreadyInjected,
}

/// Outcome of [`decide`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Inject the sidecar for this deployment.
    Inject { deployment: String },
    /// Admit with the `skipped` annotation only.
    Skip {
        reason: SkipReason,
        deployment: Option<String>,
    },
    /// Admit unchanged, except for the marks of the mesh ([`uninjected_patch`]).
    Untouched(Untouched),
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::HostNetwork => "host-network",
            SkipReason::UnsupportedOwner => "unsupported-owner",
            SkipReason::PortConflict => "port-conflict",
            SkipReason::UidConflict => "uid-conflict",
            SkipReason::NameConflict => "name-conflict",
            SkipReason::Unavailable => "unavailable",
        }
    }
}

impl Untouched {
    pub fn as_str(self) -> &'static str {
        match self {
            Untouched::ExcludedNamespace => "excluded-namespace",
            Untouched::PodDisabled => "pod-disabled",
            Untouched::NotSelected => "not-selected",
            Untouched::AlreadyInjected => "already-injected",
        }
    }
}

/// Deployment owning the pod: its controlling ReplicaSet is named
/// `<deployment>-<pod-template-hash>`.
pub fn deployment_of(pod: &Pod) -> Option<String> {
    application::deployment_of(pod).map(str::to_string)
}

/// Whether `pod` already has the sidecar.
fn has_sidecar(pod: &Pod) -> bool {
    pod.spec.as_ref().is_some_and(|s| {
        s.init_containers
            .iter()
            .flatten()
            .any(|c| c.name == SIDECAR_NAME)
    })
}

/// Whether the sidecar of `pod` reads mesh connections: the mesh is on, and this version or a newer
/// one injected it, because an older one has no `MIMIC_MESH_TLS`. The variables of a pod never
/// change after its creation. The policy `<release>-mesh-marks` has the same rule (spec §7.13
/// "Marks").
fn has_receiver(pod: &Pod) -> bool {
    let inits = pod.spec.iter().flat_map(|s| &s.init_containers).flatten();
    inits.filter(|c| c.name == SIDECAR_NAME).any(|c| {
        let env = c.env.as_deref().unwrap_or_default();
        // The kubelet uses the last of two values with one name: all of them must say `on`.
        let mut switches = env.iter().filter(|e| e.name == "MIMIC_MESH").peekable();
        switches.peek().is_some()
            && switches.all(|e| e.value.as_deref() == Some("on"))
            && env.iter().any(|e| e.name == "MIMIC_MESH_TLS")
    })
}

/// Whether `name` is an injected trust-bundle init container (`mimic-trust-<n>`).
fn is_trust_container(name: &str) -> bool {
    name.strip_prefix(TRUST_PREFIX)
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Decides what to do with `pod` created in `namespace`. `workload_exists` tells whether a
/// `MimicWorkload` of that namespace has `spec.deployment` equal to the given name.
pub fn decide(
    pod: &Pod,
    namespace: &str,
    controller_namespace: &str,
    namespace_mode: NamespaceMode,
    workload_exists: impl Fn(&str) -> bool,
) -> Decision {
    if excluded(namespace, controller_namespace) {
        return Decision::Untouched(Untouched::ExcludedNamespace);
    }
    let pod_label = pod
        .metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(INJECT_LABEL))
        .map(String::as_str);
    let deployment = deployment_of(pod);
    let selected = match (pod_label, namespace_mode) {
        (Some(INJECT_DISABLED), _) => return Decision::Untouched(Untouched::PodDisabled),
        (Some("enabled"), _) | (_, NamespaceMode::Enabled) => true,
        (_, NamespaceMode::Selected) => deployment.as_deref().is_some_and(&workload_exists),
        (_, NamespaceMode::Absent) => false,
    };
    if !selected {
        return Decision::Untouched(Untouched::NotSelected);
    }
    let spec = pod.spec.as_ref();
    if has_sidecar(pod) {
        return Decision::Untouched(Untouched::AlreadyInjected);
    }
    let skip = |reason| Decision::Skip {
        reason,
        deployment: deployment.clone(),
    };
    let Some(deployment) = deployment.clone() else {
        return skip(SkipReason::UnsupportedOwner);
    };
    let Some(spec) = spec else {
        return Decision::Inject { deployment };
    };
    if spec.host_network == Some(true) {
        return skip(SkipReason::HostNetwork);
    }
    let port_conflict = spec.containers.iter().any(|c| {
        c.ports
            .iter()
            .flatten()
            .any(|p| RESERVED_PORTS.contains(&p.container_port))
    });
    if port_conflict {
        return skip(SkipReason::PortConflict);
    }
    let pod_uid = spec.security_context.as_ref().and_then(|s| s.run_as_user);
    let uid_conflict = pod_uid == Some(PROXY_UID)
        || spec
            .containers
            .iter()
            .any(|c| c.security_context.as_ref().and_then(|s| s.run_as_user) == Some(PROXY_UID));
    if uid_conflict {
        return skip(SkipReason::UidConflict);
    }
    let reserved =
        |name: &str| name == INIT_NAME || name == SIDECAR_NAME || is_trust_container(name);
    let mounts_conflict = |c: &Container| {
        c.volume_mounts.iter().flatten().any(|m| {
            m.mount_path.trim_end_matches('/') == APP_TRUST_PATH
                || m.name == TRUST_VOLUME
                || m.name == TOKEN_VOLUME
        })
    };
    let name_conflict = spec.containers.iter().any(|c| reserved(&c.name))
        || spec
            .init_containers
            .iter()
            .flatten()
            .any(|c| c.name == INIT_NAME || is_trust_container(&c.name))
        || spec
            .volumes
            .iter()
            .flatten()
            .any(|v| v.name == TRUST_VOLUME || v.name == TOKEN_VOLUME)
        || spec
            .containers
            .iter()
            .chain(spec.init_containers.iter().flatten())
            .any(mounts_conflict);
    if name_conflict {
        return skip(SkipReason::NameConflict);
    }
    Decision::Inject { deployment }
}

/// A literal `env` value as the kubelet will expand it: `$$` stands for a literal `$`.
pub(crate) fn literal(value: &str) -> String {
    value.replace('$', "$$")
}

/// One RFC 6902 operation of the injection patch.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct JsonPatchOp {
    pub op: &'static str,
    pub path: String,
    /// Absent (null) for `remove`.
    #[serde(skip_serializing_if = "serde_json::Value::is_null")]
    pub value: serde_json::Value,
}

/// What the webhook knows about the sidecar it injects (spec §10.2).
#[derive(Debug, Clone, PartialEq)]
pub struct InjectConfig {
    /// Value of the `mimic.platform.io/injected` annotation.
    pub version: String,
    pub sidecar_image: String,
    pub init_image: String,
    pub sidecar_resources: ResourceRequirements,
    /// `resources` of `mimic-init` (spec §10.2, INJ-24).
    pub init_resources: ResourceRequirements,
    /// `MIMIC_LOG` given to the sidecar.
    pub sidecar_log: String,
    /// `MIMIC_CONTROLLER_URL` given to the sidecar (spec §7.1).
    pub controller_url: String,
    /// Load testing is on (`MIMIC_LOAD_MAX_RUNS` above 0): the sidecar gets
    /// `MIMIC_LOAD_ENABLED=1` (spec §10.3).
    pub load_enabled: bool,
    /// The `MIMIC_MESH*` variables of the sidecar, in order (spec §7.1, M1): the controller's
    /// own values, so that the pods follow what the cluster says.
    pub mesh_env: Vec<(String, String)>,
    /// `MIMIC_MESH=on`: the pods get the application mark (spec §7.13 "Marks").
    pub mesh: bool,
}

/// What differs per pod in the TLS wiring (spec §7.1, §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsWiring {
    /// The deployment's root certificate, PEM.
    pub root_pem: String,
    /// `spec.tls.exclude` of the deployment, sorted and deduplicated.
    pub exclude: Vec<String>,
    /// `spec.discovery.redact` of the deployment, sorted and deduplicated (spec §6, §7).
    pub redact: Vec<String>,
    /// `spec.discovery.paths` of the deployment, sorted and deduplicated (spec §6, #986).
    pub paths: Vec<String>,
    /// The webhook CA, PEM, which the sidecar verifies the sidecar API against.
    pub controller_ca: String,
    /// The deployment's effective mode, `discovery` or `mock` (spec §7, F10).
    pub mode: String,
    /// `spec.mock.latencyFactor` in its shortest decimal form (`1`, `0.5`); only the
    /// effective one of a deployment in `mock` is ever not `1`.
    pub latency_factor: String,
    /// `spec.mock.passthrough` of the deployment, sorted and deduplicated.
    pub mock_passthrough: Vec<String>,
    /// The effective TCP policy of the deployment (spec §7, #608).
    pub mock_tcp: TcpPolicy,
    /// The start value of `MIMIC_MESH_TLS` for injected pods (spec §7.13 "Modes", MTL-35).
    pub mesh_tls: crate::mesh::tls::TlsMode,
    /// UTC deadline (Unix epoch seconds) when `mode` is time-bounded `discovery` (spec §7.7, #985).
    pub discovery_until: Option<u64>,
}

/// Injection patch of `pod`, owned by `deployment`.
pub fn patch(
    pod: &Pod,
    deployment: &str,
    cfg: &InjectConfig,
    tls: &TlsWiring,
) -> Result<Vec<JsonPatchOp>, serde_json::Error> {
    let add = |path: String, value: Value| JsonPatchOp {
        op: "add",
        path,
        value,
    };
    let exclusions = excluded_inbound_ports(pod)
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let init = json!({
        "name": INIT_NAME,
        "image": cfg.init_image,
        "env": [{"name": "MIMIC_EXCLUDE_INBOUND_PORTS", "value": literal(&exclusions)}],
        "resources": serde_json::to_value(&cfg.init_resources)?,
        "securityContext": {
            "runAsUser": 0,
            "runAsNonRoot": false,
            "allowPrivilegeEscalation": false,
            "readOnlyRootFilesystem": true,
            "capabilities": {"drop": ["ALL"], "add": ["NET_ADMIN", "NET_RAW"]},
            "seccompProfile": {"type": "RuntimeDefault"},
        },
    });
    let field = |name: &str, path: &str| json!({"name": name, "valueFrom": {"fieldRef": {"fieldPath": path}}});
    let rewritten = app_probes(pod);
    let mut sidecar_env = vec![
        json!({"name": "MIMIC_WORKLOAD", "value": literal(deployment)}),
        field("MIMIC_POD_NAMESPACE", "metadata.namespace"),
        field("MIMIC_POD_NAME", "metadata.name"),
        field("MIMIC_POD_IP", "status.podIP"),
        json!({"name": "MIMIC_APP_PROBES", "value": literal(&serde_json::to_string(&rewritten)?)}),
        json!({"name": "MIMIC_LOG", "value": literal(&cfg.sidecar_log)}),
        json!({"name": "MIMIC_TLS_CA", "value": literal(&tls.root_pem)}),
        json!({"name": "MIMIC_CONTROLLER_URL", "value": literal(&cfg.controller_url)}),
        json!({"name": "MIMIC_CONTROLLER_CA", "value": literal(&tls.controller_ca)}),
    ];
    if !tls.exclude.is_empty() {
        sidecar_env
            .push(json!({"name": "MIMIC_TLS_EXCLUDE", "value": literal(&tls.exclude.join(","))}));
    }
    sidecar_env.push(json!({"name": "MIMIC_MODE", "value": literal(&tls.mode)}));
    if tls.mode == "discovery"
        && let Some(until) = tls.discovery_until
    {
        sidecar_env
            .push(json!({"name": "MIMIC_DISCOVERY_UNTIL", "value": literal(&until.to_string())}));
    }
    for (name, value) in &cfg.mesh_env {
        sidecar_env.push(json!({"name": name, "value": literal(value)}));
    }
    if cfg.mesh {
        sidecar_env
            .push(json!({"name": "MIMIC_MESH_TLS", "value": literal(tls.mesh_tls.as_str())}));
    }
    if cfg.load_enabled {
        sidecar_env.push(json!({"name": "MIMIC_LOAD_ENABLED", "value": "1"}));
    }
    if tls.latency_factor != "1" {
        sidecar_env.push(
            json!({"name": "MIMIC_MOCK_LATENCY_FACTOR", "value": literal(&tls.latency_factor)}),
        );
    }
    if !tls.mock_passthrough.is_empty() {
        sidecar_env.push(json!({"name": "MIMIC_MOCK_PASSTHROUGH", "value": literal(&tls.mock_passthrough.join(","))}));
    }
    if tls.mock_tcp == TcpPolicy::Refuse {
        sidecar_env.push(json!({"name": "MIMIC_MOCK_TCP", "value": TcpPolicy::Refuse.as_str()}));
    }
    // Bounds the glibc allocator of the sidecar (spec §7.1, MCK-18).
    sidecar_env.push(json!({"name": "MALLOC_ARENA_MAX", "value": "2"}));
    sidecar_env.push(json!({"name": "MALLOC_MMAP_THRESHOLD_", "value": "131072"}));
    if !tls.redact.is_empty() {
        sidecar_env.push(json!({"name": "MIMIC_DISCOVERY_REDACT_NAMES", "value": literal(&tls.redact.join(","))}));
    }
    if !tls.paths.is_empty() {
        sidecar_env
            .push(json!({"name": "MIMIC_DISCOVERY_PATHS", "value": literal(&tls.paths.join(","))}));
    }
    let mut sidecar = json!({
        "name": SIDECAR_NAME,
        "image": cfg.sidecar_image,
        "command": ["/usr/local/bin/mimic-sidecar"],
        "restartPolicy": "Always",
        "ports": [{"name": ADMIN_PORT_NAME, "containerPort": ADMIN_PORT, "protocol": "TCP"}],
        "env": sidecar_env,
        "volumeMounts": [
            {"name": TRUST_VOLUME, "mountPath": "/mimic"},
            {"name": TOKEN_VOLUME, "mountPath": "/var/run/secrets/mimic.platform.io", "readOnly": true},
        ],
        "resources": serde_json::to_value(&cfg.sidecar_resources)?,
        "startupProbe": {
            "httpGet": {"path": "/readyz", "port": ADMIN_PORT},
            "periodSeconds": 1,
            "failureThreshold": 60,
        },
        "livenessProbe": {
            "httpGet": {"path": "/healthz", "port": ADMIN_PORT},
            "periodSeconds": 10,
        },
        "securityContext": {
            "runAsUser": PROXY_UID,
            "runAsGroup": PROXY_UID,
            "runAsNonRoot": true,
            "allowPrivilegeEscalation": false,
            "readOnlyRootFilesystem": true,
            "capabilities": {"drop": ["ALL"]},
            "seccompProfile": {"type": "RuntimeDefault"},
        },
    });
    if cfg.mesh {
        sidecar["readinessProbe"] = json!({
            "httpGet": {"path": "/readyz/mesh", "port": ADMIN_PORT},
            "periodSeconds": 2,
        });
    }

    let spec = pod.spec.as_ref();
    let mut ops = Vec::new();
    let app_inits: &[Container] = spec
        .and_then(|s| s.init_containers.as_deref())
        .unwrap_or_default();
    let apps: &[Container] = spec.map_or(&[], |s| s.containers.as_slice());
    let images = distinct_images(app_inits.iter().chain(apps));
    let mut injected = vec![init, sidecar];
    for (n, (image, pull_policy)) in images.iter().enumerate() {
        injected.push(trust_container(n, image, *pull_policy, cfg, tls));
    }
    let shift = injected.len();
    if app_inits.is_empty() {
        ops.push(add("/spec/initContainers".into(), Value::Array(injected)));
    } else {
        for (i, container) in injected.into_iter().enumerate() {
            ops.push(add(format!("/spec/initContainers/{i}"), container));
        }
    }
    let volumes = json!([
        {"name": TRUST_VOLUME, "emptyDir": {"sizeLimit": format!("{TRUST_VOLUME_LIMIT_MIB}Mi")}},
        {"name": TOKEN_VOLUME, "projected": {"sources": [{"serviceAccountToken": {
            "audience": "mimic.platform.io", "expirationSeconds": 3600, "path": "token",
        }}]}},
    ]);
    if spec.is_some_and(|s| s.volumes.as_ref().is_some_and(|v| !v.is_empty())) {
        for volume in volumes.as_array().into_iter().flatten() {
            ops.push(add("/spec/volumes/-".into(), volume.clone()));
        }
    } else {
        ops.push(add("/spec/volumes".into(), volumes));
    }
    let bundle_of = |c: &Container| images.iter().position(|(i, _)| Some(i) == c.image.as_ref());
    for (i, c) in app_inits.iter().enumerate() {
        let base = format!("/spec/initContainers/{}", shift + i);
        wire_app_container(&mut ops, &base, c, bundle_of(c));
    }
    for (i, c) in apps.iter().enumerate() {
        wire_app_container(&mut ops, &format!("/spec/containers/{i}"), c, bundle_of(c));
    }
    // No label for a name too long for one, and the pod's own label under the key would make it a
    // target of another deployment: it goes (INJ-03).
    let label = (deployment.len() <= LABEL_VALUE_MAX).then(|| deployment.to_string());
    let mut annotations = vec![(INJECTED_ANNOTATION, Some(cfg.version.clone()))];
    let mut labels = vec![(DEPLOYMENT_LABEL, label)];
    if cfg.mesh {
        let (mesh_anns, receiver_lbl) = mesh_marks(pod, true, true);
        annotations.extend(mesh_anns);
        annotations.push((PLAIN_PROBES_ANNOTATION, plain_probes(pod)));
        labels.push(receiver_lbl);
    }
    ops.extend(metadata_patch(pod, &annotations, &labels));
    for (i, c) in spec.iter().flat_map(|s| &s.containers).enumerate() {
        for (field, kind, probe) in probes_of(c) {
            let Some(probe) =
                probe.filter(|_| rewritten.contains_key(&format!("{}/{kind}", c.name)))
            else {
                continue;
            };
            let base = format!("/spec/containers/{i}/{field}");
            let value = json!({
                "path": format!("/app-health/{}/{kind}", c.name),
                "port": ADMIN_PORT,
                "scheme": "HTTP",
            });
            if probe.http_get.is_some() {
                ops.push(JsonPatchOp {
                    op: "replace",
                    path: format!("{base}/httpGet"),
                    value,
                });
                continue;
            }
            let old = if probe.tcp_socket.is_some() {
                "tcpSocket"
            } else {
                "grpc"
            };
            ops.push(JsonPatchOp {
                op: "remove",
                path: format!("{base}/{old}"),
                value: Value::Null,
            });
            ops.push(add(format!("{base}/httpGet"), value));
        }
    }
    Ok(ops)
}

/// The patch of a pod that this call does not inject: the annotation of `skipped` if there is a
/// reason, and with the mesh on the right marks (spec §7.13 "Marks"). It changes nothing else.
pub fn uninjected_patch(pod: &Pod, skipped: Option<SkipReason>, mesh: bool) -> Vec<JsonPatchOp> {
    let mut annotations = Vec::new();
    let mut labels = Vec::new();
    if let Some(reason) = skipped {
        annotations.push((SKIPPED_ANNOTATION, Some(reason.as_str().to_string())));
    }
    if mesh {
        let (mesh_anns, receiver_lbl) = mesh_marks(pod, has_sidecar(pod), has_receiver(pod));
        annotations.extend(mesh_anns);
        labels.push(receiver_lbl);
    }
    metadata_patch(pod, &annotations, &labels)
}

/// Whether `pod` has one of the two marks.
pub fn has_mark(pod: &Pod) -> bool {
    let has = |map: &Option<BTreeMap<String, String>>, key: &str| {
        map.as_ref().is_some_and(|map| map.contains_key(key))
    };
    has(&pod.metadata.annotations, APPLICATION_MARK) || has(&pod.metadata.labels, RECEIVER_MARK)
}

/// A key of the metadata, and the value that it must have. `None`: the pod must not have the key.
type Wanted = (&'static str, Option<String>);

/// The application mark, `mesh-skipped`, and the receiver mark. A pod without a sidecar or without
/// a valid application name has neither mark, and a pod without a `receiver` has the first only.
fn mesh_marks(pod: &Pod, sidecar: bool, receiver: bool) -> ([Wanted; 2], Wanted) {
    let (mark, skipped) = match application_of(pod) {
        _ if !sidecar => (None, None),
        Ok(name) => (name, None),
        Err(InvalidName) => (None, Some(INVALID_APPLICATION.to_string())),
    };
    let receiver = (receiver && mark.is_some()).then(|| RECEIVER_MARK_VERSION.to_string());
    (
        [(APPLICATION_MARK, mark), (MESH_SKIPPED_ANNOTATION, skipped)],
        (RECEIVER_MARK, receiver),
    )
}

/// Lists unresolved `tcpSocket` probes and `httpGet`/`tcpSocket` lifecycle hooks as sorted
/// `<container>/<kind>` entries (`mimic.platform.io/plain-probes`, spec §7.13 "Marks", MTL-35).
pub fn plain_probes(pod: &Pod) -> Option<String> {
    let spec = pod.spec.as_ref()?;
    let mut entries = BTreeSet::new();
    for c in &spec.containers {
        for (kind, probe) in [
            ("liveness", c.liveness_probe.as_ref()),
            ("readiness", c.readiness_probe.as_ref()),
            ("startup", c.startup_probe.as_ref()),
        ] {
            if let Some(tcp) = probe.and_then(|p| p.tcp_socket.as_ref())
                && resolve(c, &tcp.port).is_none()
            {
                entries.insert(format!("{}/{kind}", c.name));
            }
        }
    }
    let app_inits =
        spec.init_containers.iter().flatten().filter(|c| {
            c.name != INIT_NAME && c.name != SIDECAR_NAME && !is_trust_container(&c.name)
        });
    for c in spec.containers.iter().chain(app_inits) {
        if let Some(lifecycle) = c.lifecycle.as_ref() {
            if lifecycle
                .post_start
                .as_ref()
                .is_some_and(|h| h.http_get.is_some() || h.tcp_socket.is_some())
            {
                entries.insert(format!("{}/postStart", c.name));
            }
            if lifecycle
                .pre_stop
                .as_ref()
                .is_some_and(|h| h.http_get.is_some() || h.tcp_socket.is_some())
            {
                entries.insert(format!("{}/preStop", c.name));
            }
        }
    }
    if entries.is_empty() {
        None
    } else {
        Some(entries.into_iter().collect::<Vec<_>>().join(","))
    }
}

/// The operations that give `pod` these annotations and labels. All the keys of one map are in one
/// call: a pod can have no map, and two operations that add it would lose the keys of the first.
fn metadata_patch(pod: &Pod, annotations: &[Wanted], labels: &[Wanted]) -> Vec<JsonPatchOp> {
    let mut ops = map_patch(
        "annotations",
        pod.metadata.annotations.as_ref(),
        annotations,
    );
    ops.extend(map_patch("labels", pod.metadata.labels.as_ref(), labels));
    ops
}

/// The operations for the map `/metadata/<field>`: one that adds it if the pod has none, else one
/// for each key that differs. `remove` of an absent key would fail the whole patch.
fn map_patch(
    field: &str,
    map: Option<&BTreeMap<String, String>>,
    wanted: &[Wanted],
) -> Vec<JsonPatchOp> {
    let op = |op, path, value| JsonPatchOp { op, path, value };
    let Some(map) = map else {
        let new: BTreeMap<_, _> = wanted
            .iter()
            .filter_map(|(key, value)| Some((*key, value.as_ref()?)))
            .collect();
        return match new.is_empty() {
            true => Vec::new(),
            false => vec![op("add", format!("/metadata/{field}"), json!(new))],
        };
    };
    wanted
        .iter()
        .filter(|(key, value)| map.get(*key) != value.as_ref())
        .map(|(key, value)| {
            let path = format!("/metadata/{field}/{}", pointer_token(key));
            match value {
                Some(value) => op("add", path, json!(value)),
                None => op("remove", path, Value::Null),
            }
        })
        .collect()
}

/// Images of `containers` with the pull policy of the first container running each, in order
/// of first appearance. A container without an image is not an app image (the API server
/// rejects it) and gets no bundle.
fn distinct_images<'a>(
    containers: impl Iterator<Item = &'a Container>,
) -> Vec<(String, Option<&'a str>)> {
    let mut images: Vec<(String, Option<&str>)> = Vec::new();
    for c in containers {
        if let Some(image) = &c.image
            && !images.iter().any(|(i, _)| i == image)
        {
            images.push((image.clone(), c.image_pull_policy.as_deref()));
        }
    }
    images
}

/// The `mimic-trust-<n>` init container, which runs mimic's binary inside the app image.
fn trust_container(
    n: usize,
    image: &str,
    pull_policy: Option<&str>,
    cfg: &InjectConfig,
    tls: &TlsWiring,
) -> Value {
    let mut container = json!({
        "name": format!("{TRUST_PREFIX}{n}"),
        "image": image,
        "command": ["/mimic/bin/mimic-trust"],
        "env": [
            {"name": "MIMIC_TRUST_CA", "value": literal(&tls.root_pem)},
            {"name": "MIMIC_TRUST_OUT", "value": format!("/mimic/trust/{n}")},
            {"name": "MIMIC_LOG", "value": literal(&cfg.sidecar_log)},
        ],
        "volumeMounts": [{"name": TRUST_VOLUME, "mountPath": "/mimic"}],
        "resources": {
            "requests": {"cpu": "10m", "memory": "16Mi"},
            "limits": {"memory": "64Mi"},
        },
        "securityContext": {
            "runAsUser": PROXY_UID,
            "runAsGroup": PROXY_UID,
            "runAsNonRoot": true,
            "allowPrivilegeEscalation": false,
            "readOnlyRootFilesystem": true,
            "capabilities": {"drop": ["ALL"]},
            "seccompProfile": {"type": "RuntimeDefault"},
        },
    });
    if let Some(policy) = pull_policy {
        container["imagePullPolicy"] = json!(policy);
    }
    container
}

/// Mounts the bundle of `c`'s image and sets the trust variables it does not define itself.
/// `base` is the JSON pointer of the container in the patched pod.
fn wire_app_container(
    ops: &mut Vec<JsonPatchOp>,
    base: &str,
    c: &Container,
    bundle: Option<usize>,
) {
    let Some(n) = bundle else { return };
    let add = |path: String, value: Value| JsonPatchOp {
        op: "add",
        path,
        value,
    };
    let mount = json!({
        "name": TRUST_VOLUME,
        "mountPath": APP_TRUST_PATH,
        "readOnly": true,
        "subPath": format!("trust/{n}"),
    });
    if c.volume_mounts.as_ref().is_some_and(|m| !m.is_empty()) {
        ops.push(add(format!("{base}/volumeMounts/-"), mount));
    } else {
        ops.push(add(format!("{base}/volumeMounts"), json!([mount])));
    }
    let bundle_path = format!("{APP_TRUST_PATH}/ca-bundle.pem");
    let wanted = [
        ("SSL_CERT_FILE", bundle_path.as_str()),
        ("REQUESTS_CA_BUNDLE", bundle_path.as_str()),
        ("CURL_CA_BUNDLE", bundle_path.as_str()),
        ("NODE_EXTRA_CA_CERTS", "/etc/mimic/tls/node-extra-ca.pem"),
        ("JAVA_TOOL_OPTIONS", JAVA_TRUST_OPTIONS),
    ];
    let env = c.env.as_deref().unwrap_or_default();
    let mut added = Vec::new();
    for (name, value) in wanted {
        match env.iter().position(|e| e.name == name) {
            None => added.push(json!({"name": name, "value": value})),
            // The app's own options come later and win; `$(VAR)` references stay the app's.
            Some(i) if name == "JAVA_TOOL_OPTIONS" && env[i].value_from.is_none() => {
                let own = env[i].value.as_deref().unwrap_or_default();
                let value = if own.is_empty() {
                    value.to_string()
                } else {
                    format!("{value} {own}")
                };
                ops.push(JsonPatchOp {
                    op: "add",
                    path: format!("{base}/env/{i}/value"),
                    value: json!(value),
                });
            }
            Some(_) => {}
        }
    }
    if env.is_empty() {
        ops.push(add(format!("{base}/env"), Value::Array(added)));
    } else {
        for var in added {
            ops.push(add(format!("{base}/env/-"), var));
        }
    }
}

/// Liveness, readiness and startup probes of `c` with the field name and the sidecar's kind.
fn probes_of(c: &Container) -> [(&'static str, &'static str, Option<&Probe>); 3] {
    [
        ("livenessProbe", "livez", c.liveness_probe.as_ref()),
        ("readinessProbe", "readyz", c.readiness_probe.as_ref()),
        ("startupProbe", "startupz", c.startup_probe.as_ref()),
    ]
}

/// Port number behind `port`, a name being looked up in the container's own ports.
fn resolve(c: &Container, port: &IntOrString) -> Option<i32> {
    match port {
        IntOrString::Int(n) => Some(*n),
        IntOrString::String(name) => c
            .ports
            .iter()
            .flatten()
            .find(|p| p.name.as_deref() == Some(name))
            .map(|p| p.container_port),
    }
}

/// Inbound ports `mimic-init` must not redirect (spec §4): only the sidecar admin port, probe
/// ports stay intercepted because their probes go through the sidecar.
pub fn excluded_inbound_ports(_pod: &Pod) -> Vec<u16> {
    vec![ADMIN_PORT as u16]
}

/// One original probe as handed to the sidecar in `MIMIC_APP_PROBES`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum AppProbe {
    /// `tcpSocket`: the sidecar connects to `host` (default the pod IP) and `port`.
    #[serde(rename_all = "camelCase")]
    Tcp {
        tcp_socket: TcpTarget,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<i32>,
    },
    /// `grpc`: the sidecar calls `grpc.health.v1.Health/Check` on the pod IP and `port`.
    #[serde(rename_all = "camelCase")]
    Grpc {
        grpc: GrpcTarget,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<i32>,
    },
    /// `httpGet`: the fields of the `HTTPGetAction`.
    #[serde(rename_all = "camelCase")]
    Http {
        #[serde(flatten)]
        get: HTTPGetAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<i32>,
    },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TcpTarget {
    pub port: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GrpcTarget {
    pub port: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}

/// Original `httpGet`, `tcpSocket` and `grpc` probes of the app containers, keyed
/// `<container>/<livez|readyz|startupz>`, named ports resolved; a probe whose named port does
/// not resolve is left out (and not rewritten), so it fails as it would without mimic.
pub fn app_probes(pod: &Pod) -> BTreeMap<String, AppProbe> {
    let mut out = BTreeMap::new();
    for c in pod.spec.iter().flat_map(|s| &s.containers) {
        for (_, kind, probe) in probes_of(c) {
            let Some(probe) = probe else { continue };
            let timeout_seconds = probe.timeout_seconds;
            let app = if let Some(get) = &probe.http_get {
                resolve(c, &get.port).map(|port| AppProbe::Http {
                    get: HTTPGetAction {
                        port: IntOrString::Int(port),
                        ..get.clone()
                    },
                    timeout_seconds,
                })
            } else if let Some(tcp) = &probe.tcp_socket {
                resolve(c, &tcp.port).map(|port| AppProbe::Tcp {
                    tcp_socket: TcpTarget {
                        port,
                        host: tcp.host.clone().filter(|h| !h.is_empty()),
                    },
                    timeout_seconds,
                })
            } else {
                probe.grpc.as_ref().map(|g| AppProbe::Grpc {
                    grpc: GrpcTarget {
                        port: g.port,
                        service: g.service.clone().filter(|s| !s.is_empty()),
                    },
                    timeout_seconds,
                })
            };
            if let Some(app) = app {
                out.insert(format!("{}/{kind}", c.name), app);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::{
        Container, ContainerPort, PodSecurityContext, PodSpec, SecurityContext,
    };
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
    use std::collections::BTreeMap;

    fn pod() -> Pod {
        Pod {
            metadata: ObjectMeta {
                labels: Some(BTreeMap::from([(
                    "pod-template-hash".to_string(),
                    "5d8f7c9b6".to_string(),
                )])),
                owner_references: Some(vec![OwnerReference {
                    api_version: "apps/v1".into(),
                    kind: "ReplicaSet".into(),
                    name: "shop-api-5d8f7c9b6".into(),
                    controller: Some(true),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: "app".into(),
                    image: Some("app:1".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn with_label(mut p: Pod, v: &str) -> Pod {
        p.metadata
            .labels
            .get_or_insert_default()
            .insert(INJECT_LABEL.into(), v.into());
        p
    }

    fn spec(p: &mut Pod) -> &mut PodSpec {
        p.spec.as_mut().unwrap()
    }

    fn owner(p: &mut Pod) -> &mut OwnerReference {
        &mut p.metadata.owner_references.as_mut().unwrap()[0]
    }

    fn run(p: &Pod, ns: NamespaceMode, workload: bool) -> Decision {
        decide(p, "shop", "mimic-system", ns, |d| {
            workload && d == "shop-api"
        })
    }

    fn injected() -> Decision {
        Decision::Inject {
            deployment: "shop-api".into(),
        }
    }

    fn not_selected() -> Decision {
        Decision::Untouched(Untouched::NotSelected)
    }

    fn skip(reason: SkipReason) -> Decision {
        Decision::Skip {
            reason,
            deployment: Some("shop-api".into()),
        }
    }

    #[test]
    fn inj_01_selection_table() {
        use NamespaceMode::*;
        for workload in [false, true] {
            for ns in [Enabled, Selected, Absent] {
                assert_eq!(
                    run(&with_label(pod(), "disabled"), ns, workload),
                    Decision::Untouched(Untouched::PodDisabled)
                );
                assert_eq!(run(&with_label(pod(), "enabled"), ns, workload), injected());
            }
            assert_eq!(run(&pod(), Enabled, workload), injected());
            assert_eq!(run(&pod(), Absent, workload), not_selected());
            assert_eq!(
                run(&pod(), Selected, workload),
                if workload { injected() } else { not_selected() }
            );
        }
    }

    #[test]
    fn inj_01_selected_matches_only_its_own_deployment() {
        let d = decide(
            &pod(),
            "shop",
            "mimic-system",
            NamespaceMode::Selected,
            |d| d == "other",
        );
        assert_eq!(d, not_selected());
    }

    #[test]
    fn inj_01_excluded_namespaces_are_never_injected() {
        for ns in [
            "kube-system",
            "kube-public",
            "kube-node-lease",
            "mimic-system",
        ] {
            let p = with_label(pod(), "enabled");
            let d = decide(&p, ns, "mimic-system", NamespaceMode::Enabled, |_| true);
            assert_eq!(d, Decision::Untouched(Untouched::ExcludedNamespace), "{ns}");
        }
    }

    #[test]
    fn inj_01_deployment_from_replicaset_and_hash() {
        assert_eq!(deployment_of(&pod()).as_deref(), Some("shop-api"));
        let mut p = pod();
        owner(&mut p).name = "a-b-2-5d8f7c9b6".into();
        assert_eq!(deployment_of(&p).as_deref(), Some("a-b-2"));
    }

    #[test]
    fn inj_01_unsupported_owner() {
        let cases: Vec<fn(&mut Pod)> = vec![
            |p| p.metadata.owner_references = None,
            |p| owner(p).kind = "StatefulSet".into(),
            |p| owner(p).controller = None,
            |p| p.metadata.labels = None,
            |p| owner(p).name = "shop-api-other".into(),
            |p| owner(p).name = "5d8f7c9b6".into(),
            |p| owner(p).name = "-5d8f7c9b6".into(),
        ];
        for (i, mutate) in cases.iter().enumerate() {
            let mut p = pod();
            mutate(&mut p);
            assert_eq!(deployment_of(&p), None, "case {i}");
            // A pod labelled `enabled` is skipped with the reason; an unlabelled pod of a
            // selected namespace is simply not selected.
            let mut labelled = p.clone();
            labelled
                .metadata
                .labels
                .get_or_insert_default()
                .insert(INJECT_LABEL.into(), "enabled".into());
            assert_eq!(
                run(&labelled, NamespaceMode::Selected, true),
                Decision::Skip {
                    reason: SkipReason::UnsupportedOwner,
                    deployment: None
                },
                "case {i}"
            );
            assert_eq!(
                run(&p, NamespaceMode::Selected, true),
                not_selected(),
                "case {i}"
            );
        }
    }

    #[test]
    fn ha_03_the_unavailable_reason_is_the_annotation_value_and_no_selection_gives_it() {
        use NamespaceMode::*;
        assert_eq!(SkipReason::Unavailable.as_str(), "unavailable");
        for reason in [
            SkipReason::HostNetwork,
            SkipReason::UnsupportedOwner,
            SkipReason::PortConflict,
            SkipReason::UidConflict,
            SkipReason::NameConflict,
        ] {
            assert_ne!(reason.as_str(), "unavailable");
        }
        let mut host = pod();
        spec(&mut host).host_network = Some(true);
        let mut orphan = pod();
        orphan.metadata.owner_references = None;
        for p in [pod(), host, orphan, with_label(pod(), "enabled")] {
            for ns in [Enabled, Selected, Absent] {
                for workload in [false, true] {
                    assert!(
                        !matches!(
                            run(&p, ns, workload),
                            Decision::Skip {
                                reason: SkipReason::Unavailable,
                                ..
                            }
                        ),
                        "{ns:?} {workload}"
                    );
                }
            }
        }
    }

    #[test]
    fn inj_02_host_network() {
        let mut p = pod();
        spec(&mut p).host_network = Some(true);
        assert_eq!(
            run(&p, NamespaceMode::Enabled, false),
            skip(SkipReason::HostNetwork)
        );
        assert_eq!(SkipReason::HostNetwork.as_str(), "host-network");
    }

    #[test]
    fn inj_02_port_conflict() {
        for port in [15001, 15006, 15100] {
            let mut p = pod();
            spec(&mut p).containers[0].ports = Some(vec![ContainerPort {
                container_port: port,
                ..Default::default()
            }]);
            assert_eq!(
                run(&p, NamespaceMode::Enabled, false),
                skip(SkipReason::PortConflict)
            );
        }
        let mut p = pod();
        spec(&mut p).containers[0].ports = Some(vec![ContainerPort {
            container_port: 8080,
            ..Default::default()
        }]);
        assert_eq!(run(&p, NamespaceMode::Enabled, false), injected());
    }

    #[test]
    fn inj_02_uid_conflict() {
        let mut p = pod();
        spec(&mut p).security_context = Some(PodSecurityContext {
            run_as_user: Some(1337),
            ..Default::default()
        });
        assert_eq!(
            run(&p, NamespaceMode::Enabled, false),
            skip(SkipReason::UidConflict)
        );
        let mut p = pod();
        spec(&mut p).containers[0].security_context = Some(SecurityContext {
            run_as_user: Some(1337),
            ..Default::default()
        });
        assert_eq!(
            run(&p, NamespaceMode::Enabled, false),
            skip(SkipReason::UidConflict)
        );
        let mut p = pod();
        spec(&mut p).containers[0].security_context = Some(SecurityContext {
            run_as_user: Some(65532),
            ..Default::default()
        });
        assert_eq!(run(&p, NamespaceMode::Enabled, false), injected());
    }

    #[test]
    fn inj_02_already_injected_is_untouched() {
        let mut p = pod();
        spec(&mut p).init_containers = Some(vec![Container {
            name: SIDECAR_NAME.into(),
            ..Default::default()
        }]);
        let untouched = Decision::Untouched(Untouched::AlreadyInjected);
        assert_eq!(run(&p, NamespaceMode::Enabled, false), untouched);
        // Even when it would otherwise be skipped.
        spec(&mut p).host_network = Some(true);
        assert_eq!(run(&p, NamespaceMode::Enabled, false), untouched);
    }

    // ---- patch (INJ-03, INJ-04) ----

    use k8s_openapi::api::core::v1::{GRPCAction, Probe, TCPSocketAction};
    use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
    use serde_json::{Value, json};

    fn cfg() -> InjectConfig {
        InjectConfig {
            version: "0.1.0".into(),
            sidecar_image: "ghcr.io/x/mimic-sidecar@sha256:aa".into(),
            init_image: "ghcr.io/x/mimic-init@sha256:bb".into(),
            sidecar_resources: serde_json::from_value(json!({
                "requests": {"cpu": "50m", "memory": "64Mi"},
                "limits": {"memory": "128Mi"}
            }))
            .unwrap(),
            init_resources: serde_json::from_value(json!({
                "requests": {"cpu": "10m", "memory": "16Mi"},
                "limits": {"cpu": "100m", "memory": "32Mi"}
            }))
            .unwrap(),
            sidecar_log: "debug".into(),
            controller_url: "https://mimic.mimic-system.svc:8444".into(),
            load_enabled: false,
            mesh_env: Vec::new(),
            mesh: false,
        }
    }

    fn wiring() -> TlsWiring {
        TlsWiring {
            root_pem: "-----BEGIN CERTIFICATE-----\nROOT $x\n-----END CERTIFICATE-----\n".into(),
            exclude: Vec::new(),
            redact: Vec::new(),
            paths: Vec::new(),
            controller_ca: "-----BEGIN CERTIFICATE-----\nWEBHOOK\n-----END CERTIFICATE-----\n"
                .into(),
            mode: "discovery".into(),
            latency_factor: "1".into(),
            mock_passthrough: Vec::new(),
            mock_tcp: TcpPolicy::Relay,
            mesh_tls: crate::mesh::tls::TlsMode::Off,
            discovery_until: None,
        }
    }

    fn apply(p: &Pod) -> Value {
        apply_with(p, &wiring())
    }

    fn apply_with_deployment(p: &Pod, deployment: &str) -> Value {
        let ops = patch(p, deployment, &cfg(), &wiring()).unwrap();
        let mut doc = serde_json::to_value(p).unwrap();
        let ops: json_patch::Patch =
            serde_json::from_value(serde_json::to_value(&ops).unwrap()).unwrap();
        json_patch::patch(&mut doc, &ops).unwrap();
        doc
    }

    fn apply_with(p: &Pod, tls: &TlsWiring) -> Value {
        let ops = patch(p, "shop-api", &cfg(), tls).unwrap();
        let mut doc = serde_json::to_value(p).unwrap();
        let ops: json_patch::Patch =
            serde_json::from_value(serde_json::to_value(&ops).unwrap()).unwrap();
        json_patch::patch(&mut doc, &ops).unwrap();
        doc
    }

    fn http(port: IntOrString, path: &str) -> Probe {
        Probe {
            http_get: Some(HTTPGetAction {
                port,
                path: Some(path.into()),
                scheme: Some("HTTPS".into()),
                host: Some("localhost".into()),
                ..Default::default()
            }),
            period_seconds: Some(7),
            timeout_seconds: Some(3),
            failure_threshold: Some(5),
            ..Default::default()
        }
    }

    fn tcp(port: IntOrString) -> Probe {
        Probe {
            tcp_socket: Some(TCPSocketAction { port, host: None }),
            ..Default::default()
        }
    }

    fn grpc(port: i32) -> Probe {
        Probe {
            grpc: Some(GRPCAction {
                port,
                service: None,
            }),
            ..Default::default()
        }
    }

    fn named(name: &str, port: i32) -> ContainerPort {
        ContainerPort {
            name: Some(name.into()),
            container_port: port,
            ..Default::default()
        }
    }

    fn init_names(doc: &Value) -> Vec<&str> {
        doc["spec"]["initContainers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn inj_21_dollars_of_literal_env_values_are_doubled() {
        let mut p = pod();
        let mut probe = http(IntOrString::Int(8080), "/x/$(HOME)/$$");
        probe.http_get.as_mut().unwrap().http_headers =
            Some(vec![k8s_openapi::api::core::v1::HTTPHeader {
                name: "X".into(),
                value: "a$b".into(),
            }]);
        spec(&mut p).containers[0].liveness_probe = Some(probe);
        let doc = apply(&p);
        let mut seen = 0;
        for c in doc["spec"]["initContainers"].as_array().unwrap() {
            for e in c["env"].as_array().unwrap() {
                let Some(v) = e["value"].as_str() else {
                    continue;
                };
                // Kubelet expansion: `$$` is a literal `$`; a lone `$` or `$(VAR)` would differ.
                assert!(!v.replace("$$", "").contains('$'), "{}: {v}", e["name"]);
                if e["name"] == "MIMIC_APP_PROBES" {
                    let decoded: BTreeMap<String, AppProbe> =
                        serde_json::from_str(&v.replace("$$", "$")).unwrap();
                    assert_eq!(decoded, app_probes(&p));
                    seen += 1;
                }
            }
        }
        assert_eq!(seen, 1);
        assert!(
            doc["spec"]["initContainers"][1]["env"][4]["value"]
                .as_str()
                .unwrap()
                .contains("$$(HOME)/$$$$")
        );
    }

    #[test]
    fn inj_21_name_conflict() {
        let named = |n: &str| Container {
            name: n.into(),
            ..Default::default()
        };
        for n in ["mimic-init", "mimic-sidecar"] {
            let mut p = pod();
            spec(&mut p).containers.push(named(n));
            assert_eq!(
                run(&p, NamespaceMode::Enabled, false),
                skip(SkipReason::NameConflict),
                "{n}"
            );
        }
        let mut p = pod();
        spec(&mut p).init_containers = Some(vec![named("mimic-init")]);
        assert_eq!(
            run(&p, NamespaceMode::Enabled, false),
            skip(SkipReason::NameConflict)
        );
        assert_eq!(SkipReason::NameConflict.as_str(), "name-conflict");
        // With the sidecar present the pod is already injected.
        spec(&mut p)
            .init_containers
            .as_mut()
            .unwrap()
            .push(named(SIDECAR_NAME));
        assert_eq!(
            run(&p, NamespaceMode::Enabled, false),
            Decision::Untouched(Untouched::AlreadyInjected)
        );
    }

    #[test]
    fn inj_03_init_containers_go_first_also_when_none() {
        // The one app image has its trust container after the sidecar (TLS-11).
        assert_eq!(
            init_names(&apply(&pod())),
            ["mimic-init", "mimic-sidecar", "mimic-trust-0"]
        );
        let mut p = pod();
        spec(&mut p).init_containers = Some(vec![Container {
            name: "migrate".into(),
            ..Default::default()
        }]);
        assert_eq!(
            init_names(&apply(&p)),
            ["mimic-init", "mimic-sidecar", "mimic-trust-0", "migrate"]
        );
    }

    #[test]
    fn inj_03_annotation_added_with_and_without_existing_ones() {
        let doc = apply(&pod());
        assert_eq!(
            doc["metadata"]["annotations"],
            json!({"mimic.platform.io/injected": "0.1.0"})
        );
        let mut p = pod();
        p.metadata.annotations = Some(BTreeMap::from([("a".to_string(), "b".to_string())]));
        let doc = apply(&p);
        assert_eq!(
            doc["metadata"]["annotations"],
            json!({"a": "b", "mimic.platform.io/injected": "0.1.0"})
        );
    }

    #[test]
    fn ldt_20_the_patch_labels_the_pod_with_its_deployment() {
        // Created when the pod has no labels, and replacing a value the pod set (LDT-20, INJ-03).
        let doc = apply(&pod());
        assert_eq!(
            doc["metadata"]["labels"]["mimic.platform.io/deployment"],
            "shop-api"
        );
        assert_eq!(doc["metadata"]["labels"]["pod-template-hash"], "5d8f7c9b6");
        let mut p = pod();
        p.metadata.labels = None;
        assert_eq!(
            apply(&p)["metadata"]["labels"],
            json!({"mimic.platform.io/deployment": "shop-api"})
        );
        let mut p = pod();
        p.metadata
            .labels
            .get_or_insert_default()
            .insert("mimic.platform.io/deployment".into(), "other".into());
        assert_eq!(
            apply(&p)["metadata"]["labels"]["mimic.platform.io/deployment"],
            "shop-api"
        );
    }

    #[test]
    fn ldt_11_the_sidecar_gets_load_enabled_only_with_load_testing_on() {
        let env = |load_enabled: bool| {
            let cfg = InjectConfig {
                load_enabled,
                ..cfg()
            };
            let ops = patch(&pod(), "shop-api", &cfg, &wiring()).unwrap();
            let ops = serde_json::to_value(&ops).unwrap();
            ops.to_string().contains("MIMIC_LOAD_ENABLED")
        };
        assert!(!env(false));
        assert!(env(true));
    }

    #[test]
    fn ldt_20_a_name_too_long_for_a_label_value_gets_no_label() {
        // 63 characters is the longest label value; a longer name gets no label, so the
        // injection still succeeds and such a deployment has no load test target (§7.8).
        let name = "a".repeat(63);
        let doc = apply_with_deployment(&pod(), &name);
        assert_eq!(
            doc["metadata"]["labels"]["mimic.platform.io/deployment"],
            name
        );
        let long = "a".repeat(64);
        let ops = patch(&pod(), &long, &cfg(), &wiring()).unwrap();
        assert!(
            ops.iter()
                .all(|op| !op.path.contains("mimic.platform.io~1deployment")
                    && op.path != "/metadata/labels"),
            "a label for a 64-character deployment: {ops:?}"
        );
        let doc = apply_with_deployment(&pod(), &long);
        assert!(
            doc["metadata"]["labels"]
                .get("mimic.platform.io/deployment")
                .is_none()
        );
    }

    #[test]
    fn ldt_20_a_long_name_removes_a_deployment_label_the_pod_carries() {
        // When the deployment name is too long for a label, a label under the key that the pod
        // carries itself (say, for another deployment) is removed, so the pod is no load test
        // target. Only then: `remove` of an absent path would fail the whole patch (§7.8, INJ-03).
        let long = "a".repeat(64);
        let mut p = pod();
        p.metadata
            .labels
            .get_or_insert_default()
            .insert("mimic.platform.io/deployment".into(), "other".into());
        let ops = patch(&p, &long, &cfg(), &wiring()).unwrap();
        let removes: Vec<&JsonPatchOp> = ops.iter().filter(|op| op.op == "remove").collect();
        assert_eq!(removes.len(), 1, "{ops:?}");
        assert_eq!(
            removes[0].path,
            "/metadata/labels/mimic.platform.io~1deployment"
        );
        let doc = apply_with_deployment(&p, &long);
        assert!(
            doc["metadata"]["labels"]
                .get("mimic.platform.io/deployment")
                .is_none()
        );
        assert_eq!(doc["metadata"]["labels"]["pod-template-hash"], "5d8f7c9b6");
        // No such label on the pod: no remove, and a 63-character name still gets its label.
        let ops = patch(&pod(), &long, &cfg(), &wiring()).unwrap();
        assert!(ops.iter().all(|op| op.op != "remove"), "{ops:?}");
        let name = "a".repeat(63);
        let ops = patch(&p, &name, &cfg(), &wiring()).unwrap();
        assert!(ops.iter().all(|op| op.op != "remove"), "{ops:?}");
        assert_eq!(
            apply_with_deployment(&p, &name)["metadata"]["labels"]["mimic.platform.io/deployment"],
            name
        );
    }

    #[test]
    fn inj_03_patch_is_deterministic() {
        let mut p = pod();
        spec(&mut p).containers[0].readiness_probe = Some(http(IntOrString::Int(8080), "/r"));
        spec(&mut p).containers[0].liveness_probe = Some(http(IntOrString::Int(8080), "/l"));
        let a = serde_json::to_string(&patch(&p, "shop-api", &cfg(), &wiring()).unwrap()).unwrap();
        let b = serde_json::to_string(&patch(&p, "shop-api", &cfg(), &wiring()).unwrap()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn inj_03_init_container_security() {
        let doc = apply(&pod());
        let init = &doc["spec"]["initContainers"][0];
        assert_eq!(init["image"], "ghcr.io/x/mimic-init@sha256:bb");
        assert_eq!(
            init["securityContext"],
            json!({
                "runAsUser": 0,
                "runAsNonRoot": false,
                "allowPrivilegeEscalation": false,
                "readOnlyRootFilesystem": true,
                "capabilities": {"drop": ["ALL"], "add": ["NET_ADMIN", "NET_RAW"]},
                "seccompProfile": {"type": "RuntimeDefault"}
            })
        );
        assert!(init.get("volumeMounts").is_none());
        assert!(init.get("restartPolicy").is_none());
    }

    #[test]
    fn inj_24_init_container_resources_come_from_the_configuration() {
        let doc = apply(&pod());
        assert_eq!(
            doc["spec"]["initContainers"][0]["resources"],
            json!({
                "requests": {"cpu": "10m", "memory": "16Mi"},
                "limits": {"cpu": "100m", "memory": "32Mi"}
            })
        );
        // The sidecar keeps its own value.
        assert_eq!(
            doc["spec"]["initContainers"][1]["resources"],
            json!({"requests": {"cpu": "50m", "memory": "64Mi"}, "limits": {"memory": "128Mi"}})
        );
        let cfg = InjectConfig {
            init_resources: ResourceRequirements::default(),
            ..cfg()
        };
        let ops = patch(&pod(), "shop-api", &cfg, &wiring()).unwrap();
        let doc = serde_json::to_value(&ops).unwrap();
        assert_eq!(doc[0]["value"][0]["resources"], json!({}));
    }

    #[test]
    fn mon_03_the_sidecar_declares_the_named_admin_port() {
        let a = apply(&pod());
        assert_eq!(
            a["spec"]["initContainers"][1]["ports"],
            json!([{"name": "mimic-admin", "containerPort": 15100, "protocol": "TCP"}])
        );
        assert_eq!(a, apply(&pod()));
    }

    #[test]
    fn inj_03_sidecar_container() {
        let doc = apply(&pod());
        let sc = &doc["spec"]["initContainers"][1];
        assert_eq!(sc["image"], "ghcr.io/x/mimic-sidecar@sha256:aa");
        // The shared image's entrypoint is the controller.
        assert_eq!(sc["command"], json!(["/usr/local/bin/mimic-sidecar"]));
        assert_eq!(sc["restartPolicy"], "Always");
        assert_eq!(
            sc["securityContext"],
            json!({
                "runAsUser": 1337,
                "runAsGroup": 1337,
                "runAsNonRoot": true,
                "allowPrivilegeEscalation": false,
                "readOnlyRootFilesystem": true,
                "capabilities": {"drop": ["ALL"]},
                "seccompProfile": {"type": "RuntimeDefault"}
            })
        );
        assert_eq!(
            sc["startupProbe"]["httpGet"],
            json!({"path": "/readyz", "port": 15100})
        );
        assert_eq!(
            sc["livenessProbe"]["httpGet"],
            json!({"path": "/healthz", "port": 15100})
        );
        assert_eq!(
            sc["resources"],
            json!({"requests": {"cpu": "50m", "memory": "64Mi"}, "limits": {"memory": "128Mi"}})
        );
        // Mounts and TLS variables are TLS-11's.
        let env: BTreeMap<_, _> = sc["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["name"].as_str().unwrap(), e))
            .collect();
        assert_eq!(env["MIMIC_WORKLOAD"]["value"], "shop-api");
        assert_eq!(env["MIMIC_LOG"]["value"], "debug");
        for (name, field) in [
            ("MIMIC_POD_NAMESPACE", "metadata.namespace"),
            ("MIMIC_POD_NAME", "metadata.name"),
            ("MIMIC_POD_IP", "status.podIP"),
        ] {
            assert_eq!(env[name]["valueFrom"]["fieldRef"]["fieldPath"], field);
        }
        assert_eq!(env["MIMIC_APP_PROBES"]["value"], "{}");
    }

    #[test]
    fn inj_03_app_containers_change_only_http_probes() {
        let mut p = pod();
        {
            let c = &mut spec(&mut p).containers[0];
            c.env = Some(vec![]);
            c.readiness_probe = Some(http(IntOrString::Int(8080), "/ready"));
            c.liveness_probe = Some(Probe {
                exec: Some(Default::default()),
                ..Default::default()
            });
        }
        let mut expected = serde_json::to_value(&p).unwrap();
        expected["spec"]["containers"][0]["env"] = json!([]);
        expected["spec"]["containers"][0]["readinessProbe"]["httpGet"] =
            json!({"path": "/app-health/app/readyz", "port": 15100, "scheme": "HTTP"});
        // Everything else is the original, init containers and annotation aside.
        let mut after = apply(&p);
        // The trust wiring (TLS-11) is the only other change: its mount and variables.
        let c = after["spec"]["containers"][0].as_object_mut().unwrap();
        assert_eq!(
            c.remove("volumeMounts").unwrap().as_array().unwrap().len(),
            1
        );
        c.insert("env".into(), json!([]));
        let spec_map = after["spec"].as_object_mut().unwrap();
        spec_map.remove("volumes");
        spec_map.remove("initContainers");
        after["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("annotations");
        // The deployment label is the pod's own metadata change (LDT-20).
        after["metadata"]["labels"]
            .as_object_mut()
            .unwrap()
            .remove("mimic.platform.io/deployment");
        assert_eq!(after, expected);
        let rp = &after["spec"]["containers"][0]["readinessProbe"];
        assert_eq!(rp["periodSeconds"], 7);
        assert_eq!(rp["timeoutSeconds"], 3);
        assert_eq!(rp["failureThreshold"], 5);
    }

    #[test]
    fn inj_04_probe_ports_are_not_excluded() {
        let mut p = pod();
        spec(&mut p).containers[0].ports = Some(vec![named("db", 5432), named("web", 8080)]);
        spec(&mut p).containers[0].liveness_probe = Some(tcp(IntOrString::String("db".into())));
        spec(&mut p).containers[0].readiness_probe = Some(tcp(IntOrString::Int(5432)));
        spec(&mut p).containers[0].startup_probe = Some(grpc(50051));
        assert_eq!(excluded_inbound_ports(&p), vec![15100]);
        let doc = apply(&p);
        assert_eq!(
            doc["spec"]["initContainers"][0]["env"],
            json!([{"name": "MIMIC_EXCLUDE_INBOUND_PORTS", "value": "15100"}])
        );
    }

    #[test]
    fn inj_04_remove_op_has_no_value_key() {
        let mut p = pod();
        spec(&mut p).containers[0].readiness_probe = Some(tcp(IntOrString::Int(9000)));
        let ops = patch(&p, "shop-api", &cfg(), &wiring()).unwrap();
        let remove: Vec<Value> = ops
            .iter()
            .filter(|o| o.op == "remove")
            .map(|o| serde_json::to_value(o).unwrap())
            .collect();
        assert_eq!(
            remove,
            vec![json!({"op": "remove", "path": "/spec/containers/0/readinessProbe/tcpSocket"})]
        );
    }

    #[test]
    fn inj_04_tcp_and_grpc_probes_are_rewritten() {
        let mut p = pod();
        spec(&mut p).containers[0].ports = Some(vec![named("db", 5432)]);
        let mut live = tcp(IntOrString::String("db".into()));
        live.period_seconds = Some(7);
        live.failure_threshold = Some(5);
        live.timeout_seconds = Some(2);
        spec(&mut p).containers[0].liveness_probe = Some(live);
        let mut ready = grpc(50051);
        ready.grpc.as_mut().unwrap().service = Some("svc.Name".into());
        spec(&mut p).containers[0].readiness_probe = Some(ready);
        spec(&mut p).containers[0].startup_probe = Some(tcp(IntOrString::String("nope".into())));
        let probes = app_probes(&p);
        assert_eq!(
            probes.keys().map(String::as_str).collect::<Vec<_>>(),
            ["app/livez", "app/readyz"]
        );
        assert_eq!(
            serde_json::to_value(&probes["app/livez"]).unwrap(),
            json!({"tcpSocket": {"port": 5432}, "timeoutSeconds": 2})
        );
        assert_eq!(
            serde_json::to_value(&probes["app/readyz"]).unwrap(),
            json!({"grpc": {"port": 50051, "service": "svc.Name"}})
        );
        let doc = apply(&p);
        let c = &doc["spec"]["containers"][0];
        assert_eq!(
            c["livenessProbe"],
            json!({
                "httpGet": {"path": "/app-health/app/livez", "port": 15100, "scheme": "HTTP"},
                "periodSeconds": 7, "failureThreshold": 5, "timeoutSeconds": 2,
            })
        );
        assert_eq!(
            c["readinessProbe"],
            json!({"httpGet": {"path": "/app-health/app/readyz", "port": 15100, "scheme": "HTTP"}})
        );
        // An unresolvable name is left to fail as it would without mimic.
        assert_eq!(c["startupProbe"], json!({"tcpSocket": {"port": "nope"}}));
        let value = doc["spec"]["initContainers"][1]["env"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "MIMIC_APP_PROBES")
            .unwrap()["value"]
            .as_str()
            .unwrap();
        let parsed: BTreeMap<String, AppProbe> = serde_json::from_str(value).unwrap();
        assert_eq!(parsed, probes);
    }

    #[test]
    fn inj_04_http_probe_ports_are_not_excluded() {
        let mut p = pod();
        spec(&mut p).containers[0].ports = Some(vec![named("web", 8080)]);
        spec(&mut p).containers[0].liveness_probe =
            Some(http(IntOrString::String("web".into()), "/l"));
        spec(&mut p).containers[0].readiness_probe = Some(http(IntOrString::Int(9090), "/r"));
        assert_eq!(excluded_inbound_ports(&p), vec![15100]);
    }

    #[test]
    fn inj_04_app_probes_and_rewrite() {
        let mut p = pod();
        spec(&mut p).containers[0].ports = Some(vec![named("web", 8080)]);
        spec(&mut p).containers[0].liveness_probe =
            Some(http(IntOrString::String("web".into()), "/l"));
        spec(&mut p).containers[0].readiness_probe = Some(http(IntOrString::Int(9090), "/r"));
        spec(&mut p).containers[0].startup_probe =
            Some(http(IntOrString::String("nope".into()), "/s"));
        spec(&mut p).containers.push(Container {
            name: "side".into(),
            readiness_probe: Some(Probe {
                exec: Some(Default::default()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let probes = app_probes(&p);
        // An unresolvable name is left to fail as it would without mimic.
        assert_eq!(
            probes.keys().map(String::as_str).collect::<Vec<_>>(),
            ["app/livez", "app/readyz"]
        );
        let AppProbe::Http {
            get,
            timeout_seconds,
        } = &probes["app/livez"]
        else {
            panic!("not an httpGet probe");
        };
        assert_eq!(get.port, IntOrString::Int(8080));
        assert_eq!(get.path.as_deref(), Some("/l"));
        assert_eq!(get.scheme.as_deref(), Some("HTTPS"));
        assert_eq!(get.host.as_deref(), Some("localhost"));
        assert_eq!(*timeout_seconds, Some(3));
        let AppProbe::Http { get, .. } = &probes["app/readyz"] else {
            panic!("not an httpGet probe");
        };
        assert_eq!(get.port, IntOrString::Int(9090));

        let doc = apply(&p);
        let value = doc["spec"]["initContainers"][1]["env"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "MIMIC_APP_PROBES")
            .unwrap()["value"]
            .as_str()
            .unwrap();
        let parsed: BTreeMap<String, AppProbe> = serde_json::from_str(value).unwrap();
        assert!(value.contains("\"timeoutSeconds\":3"));
        assert_eq!(parsed, probes);
        let c = &doc["spec"]["containers"][0];
        for (k, kind) in [("livenessProbe", "livez"), ("readinessProbe", "readyz")] {
            assert_eq!(
                c[k]["httpGet"],
                json!({"path": format!("/app-health/app/{kind}"), "port": 15100, "scheme": "HTTP"})
            );
        }
        assert_eq!(c["startupProbe"]["httpGet"]["port"], "nope");
        assert_eq!(c["livenessProbe"]["periodSeconds"], 7);
        assert_eq!(
            doc["spec"]["containers"][1]["readinessProbe"],
            json!({"exec": {}})
        );
    }

    // ---- TLS trust wiring (TLS-11, TLS-12) ----

    fn container(name: &str, image: &str) -> Container {
        Container {
            name: name.into(),
            image: Some(image.into()),
            ..Default::default()
        }
    }

    fn env_of(c: &Value) -> BTreeMap<String, Value> {
        c["env"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|e| (e["name"].as_str().unwrap().to_string(), e.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    const JAVA: &str = "-Djavax.net.ssl.trustStore=/etc/mimic/tls/truststore.p12 -Djavax.net.ssl.trustStoreType=PKCS12 -Djavax.net.ssl.trustStorePassword=mimic";

    #[test]
    fn snp_04_a_cap_of_half_the_trust_volume_or_more_is_refused() {
        let limit = TRUST_VOLUME_LIMIT_MIB as usize * 1024 * 1024;
        assert!(egress_cap_fits(4 * 1024 * 1024, limit));
        assert!(egress_cap_fits(limit / 2 - 1, limit));
        assert!(!egress_cap_fits(limit / 2, limit));
        assert!(!egress_cap_fits(1024 * 1024 * 1024, limit));
    }

    #[test]
    fn snp_04_the_patch_gives_the_trust_volume_its_limit_constant() {
        let doc = apply(&pod());
        assert_eq!(
            doc["spec"]["volumes"][0]["emptyDir"]["sizeLimit"],
            json!(format!("{TRUST_VOLUME_LIMIT_MIB}Mi"))
        );
    }

    #[test]
    fn tls_11_volumes() {
        let doc = apply(&pod());
        assert_eq!(
            doc["spec"]["volumes"],
            json!([
                {"name": "mimic-trust", "emptyDir": {"sizeLimit": "32Mi"}},
                {"name": "mimic-token", "projected": {"sources": [{"serviceAccountToken": {
                    "audience": "mimic.platform.io", "expirationSeconds": 3600, "path": "token"
                }}]}}
            ])
        );
        // Added to the pod's own volumes when it has some.
        let mut p = pod();
        spec(&mut p).volumes = Some(vec![k8s_openapi::api::core::v1::Volume {
            name: "data".into(),
            ..Default::default()
        }]);
        let doc = apply(&p);
        let names: Vec<_> = doc["spec"]["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["data", "mimic-trust", "mimic-token"]);
    }

    #[test]
    fn tls_11_sidecar_mounts_and_variables() {
        let mut tls = wiring();
        tls.exclude = vec!["*.corp.example".into(), "api.example.com".into()];
        let doc = apply_with(&pod(), &tls);
        let sc = &doc["spec"]["initContainers"][1];
        assert_eq!(
            sc["volumeMounts"],
            json!([
                {"name": "mimic-trust", "mountPath": "/mimic"},
                {"name": "mimic-token", "mountPath": "/var/run/secrets/mimic.platform.io", "readOnly": true}
            ])
        );
        let env = env_of(sc);
        // `$` is doubled in literal values (INJ-21).
        assert_eq!(
            env["MIMIC_TLS_CA"]["value"],
            "-----BEGIN CERTIFICATE-----\nROOT $$x\n-----END CERTIFICATE-----\n"
        );
        assert_eq!(
            env["MIMIC_CONTROLLER_CA"]["value"],
            "-----BEGIN CERTIFICATE-----\nWEBHOOK\n-----END CERTIFICATE-----\n"
        );
        assert_eq!(
            env["MIMIC_CONTROLLER_URL"]["value"],
            "https://mimic.mimic-system.svc:8444"
        );
        assert_eq!(
            env["MIMIC_TLS_EXCLUDE"]["value"],
            "*.corp.example,api.example.com"
        );
    }

    #[test]
    fn mck_18_the_sidecar_gets_the_allocator_settings() {
        let doc = apply_with(&pod(), &wiring());
        let env = env_of(&doc["spec"]["initContainers"][1]);
        assert_eq!(env["MALLOC_ARENA_MAX"]["value"], "2");
        assert_eq!(env["MALLOC_MMAP_THRESHOLD_"]["value"], "131072");
    }

    #[test]
    fn msh_39_the_sidecar_gets_the_mesh_variables_of_the_controller() {
        let env = |cfg: &InjectConfig| {
            let ops = patch(&pod(), "shop-api", cfg, &wiring()).unwrap();
            let mut doc = serde_json::to_value(pod()).unwrap();
            let ops: json_patch::Patch =
                serde_json::from_value(serde_json::to_value(&ops).unwrap()).unwrap();
            json_patch::patch(&mut doc, &ops).unwrap();
            env_of(&doc["spec"]["initContainers"][1])
        };
        // Nothing the controller did not give.
        assert!(!env(&cfg()).contains_key("MIMIC_MESH"));
        let mut with = cfg();
        with.mesh_env = vec![
            ("MIMIC_MESH".into(), "off".into()),
            ("MIMIC_MESH_STALE_AFTER".into(), "90s".into()),
            ("MIMIC_MESH_STARTUP_WAIT".into(), "$2s".into()),
        ];
        let found = env(&with);
        assert_eq!(found["MIMIC_MESH"]["value"], "off");
        assert_eq!(found["MIMIC_MESH_STALE_AFTER"]["value"], "90s");
        // As every literal: `$` is escaped for the kubelet.
        assert_eq!(found["MIMIC_MESH_STARTUP_WAIT"]["value"], "$$2s");
    }

    #[test]
    fn mck_01_mode_is_always_set_and_the_factor_and_passthrough_only_when_not_default() {
        let env = |tls: &TlsWiring| {
            let doc = apply_with(&pod(), tls);
            env_of(&doc["spec"]["initContainers"][1])
        };
        let found = env(&wiring());
        assert_eq!(found["MIMIC_MODE"]["value"], "discovery");
        assert!(!found.contains_key("MIMIC_MOCK_LATENCY_FACTOR"));
        assert!(!found.contains_key("MIMIC_MOCK_PASSTHROUGH"));
        let mut tls = wiring();
        tls.mode = "mock".into();
        let found = env(&tls);
        assert_eq!(found["MIMIC_MODE"]["value"], "mock");
        assert!(!found.contains_key("MIMIC_MOCK_LATENCY_FACTOR"));
        tls.latency_factor = "0.5".into();
        tls.mock_passthrough = vec!["*.corp.example".into(), "db.example.com".into()];
        let found = env(&tls);
        assert_eq!(found["MIMIC_MOCK_LATENCY_FACTOR"]["value"], "0.5");
        assert_eq!(
            found["MIMIC_MOCK_PASSTHROUGH"]["value"],
            "*.corp.example,db.example.com"
        );
        // Byte-identical for the same input (INJ-03).
        assert_eq!(apply_with(&pod(), &tls), apply_with(&pod(), &tls));
    }

    #[test]
    fn mtc_01_the_patch_sets_mimic_mock_tcp_for_refuse_only() {
        let env = |tls: &TlsWiring| {
            let doc = apply_with(&pod(), tls);
            env_of(&doc["spec"]["initContainers"][1])
        };
        let mut tls = wiring();
        tls.mode = "mock".into();
        assert!(!env(&tls).contains_key("MIMIC_MOCK_TCP"));
        tls.mock_tcp = TcpPolicy::Refuse;
        assert_eq!(env(&tls)["MIMIC_MOCK_TCP"]["value"], "refuse");
        // The policy goes with the pod whatever its mode: a later switch to mock uses it.
        tls.mode = "discovery".into();
        assert_eq!(env(&tls)["MIMIC_MOCK_TCP"]["value"], "refuse");
        assert_eq!(apply_with(&pod(), &tls), apply_with(&pod(), &tls));
    }

    #[test]
    fn tls_11_only_the_sidecar_mounts_the_state_directory_read_write() {
        let doc = apply(&pod());
        let trust = |c: &Value| -> Vec<Value> {
            c["volumeMounts"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|m| m["name"] == "mimic-trust")
                .collect()
        };
        // `/mimic/state/mode` lives in the sidecar's own read-write mount of the volume.
        let sidecar = &doc["spec"]["initContainers"][1];
        assert_eq!(sidecar["name"], "mimic-sidecar");
        assert_eq!(
            trust(sidecar),
            [json!({"name": "mimic-trust", "mountPath": "/mimic"})]
        );
        // The app only sees a `trust/<n>` subpath, read-only.
        let mounted = trust(&doc["spec"]["containers"][0]);
        assert!(!mounted.is_empty());
        for m in mounted {
            assert_eq!(m["readOnly"], true, "{m}");
            assert!(m["subPath"].as_str().unwrap().starts_with("trust/"), "{m}");
        }
    }

    #[test]
    fn dsc_20_redact_variable_is_the_joined_names_and_absent_without_any() {
        let mut tls = wiring();
        tls.redact = vec!["pin".into(), "x-tenant-key".into()];
        let doc = apply_with(&pod(), &tls);
        let env = env_of(&doc["spec"]["initContainers"][1]);
        assert_eq!(
            env["MIMIC_DISCOVERY_REDACT_NAMES"]["value"],
            "pin,x-tenant-key"
        );
        let doc = apply(&pod());
        let env = env_of(&doc["spec"]["initContainers"][1]);
        assert!(!env.contains_key("MIMIC_DISCOVERY_REDACT_NAMES"));
    }

    #[test]
    fn pth_06_paths_variable_is_the_joined_paths_and_absent_without_any() {
        let mut tls = wiring();
        tls.paths = vec!["/products/{sku}".into(), "/search".into()];
        let doc = apply_with(&pod(), &tls);
        let env = env_of(&doc["spec"]["initContainers"][1]);
        assert_eq!(
            env["MIMIC_DISCOVERY_PATHS"]["value"],
            "/products/{sku},/search"
        );
        let doc = apply(&pod());
        let env = env_of(&doc["spec"]["initContainers"][1]);
        assert!(!env.contains_key("MIMIC_DISCOVERY_PATHS"));
    }

    #[test]
    fn tls_12_exclude_variable_is_absent_without_exclusions() {
        let doc = apply(&pod());
        let env = env_of(&doc["spec"]["initContainers"][1]);
        assert!(!env.contains_key("MIMIC_TLS_EXCLUDE"));
        assert!(env.contains_key("MIMIC_TLS_CA"));
    }

    #[test]
    fn tls_11_one_trust_container_per_distinct_image_in_first_appearance_order() {
        let mut p = pod();
        {
            let s = spec(&mut p);
            s.init_containers = Some(vec![container("migrate", "db:1")]);
            s.containers = vec![
                container("app", "app:1"),
                container("proxy", "db:1"),
                container("worker", "app:1"),
            ];
            s.containers[1].image_pull_policy = Some("Always".into());
        }
        let doc = apply(&p);
        assert_eq!(
            init_names(&doc),
            [
                "mimic-init",
                "mimic-sidecar",
                "mimic-trust-0",
                "mimic-trust-1",
                "migrate"
            ]
        );
        let inits = doc["spec"]["initContainers"].as_array().unwrap();
        let (t0, t1) = (&inits[2], &inits[3]);
        assert_eq!(t0["image"], "db:1");
        assert_eq!(t1["image"], "app:1");
        // The pull policy of the first container running the image, none when unset.
        assert!(t0.get("imagePullPolicy").is_none());
        let mut p2 = p.clone();
        spec(&mut p2).init_containers.as_mut().unwrap()[0].image_pull_policy =
            Some("IfNotPresent".into());
        assert_eq!(
            apply(&p2)["spec"]["initContainers"][2]["imagePullPolicy"],
            "IfNotPresent"
        );
        for (n, t) in [t0, t1].into_iter().enumerate() {
            assert_eq!(t["command"], json!(["/mimic/bin/mimic-trust"]));
            assert_eq!(
                t["securityContext"],
                json!({
                    "runAsUser": 1337,
                    "runAsGroup": 1337,
                    "runAsNonRoot": true,
                    "allowPrivilegeEscalation": false,
                    "readOnlyRootFilesystem": true,
                    "capabilities": {"drop": ["ALL"]},
                    "seccompProfile": {"type": "RuntimeDefault"}
                })
            );
            assert_eq!(
                t["resources"],
                json!({"requests": {"cpu": "10m", "memory": "16Mi"}, "limits": {"memory": "64Mi"}})
            );
            assert_eq!(
                t["volumeMounts"],
                json!([{"name": "mimic-trust", "mountPath": "/mimic"}])
            );
            assert!(t.get("restartPolicy").is_none());
            let env = env_of(t);
            assert_eq!(env["MIMIC_TRUST_OUT"]["value"], format!("/mimic/trust/{n}"));
            assert_eq!(env["MIMIC_LOG"]["value"], "debug");
            assert!(
                env["MIMIC_TRUST_CA"]["value"]
                    .as_str()
                    .unwrap()
                    .contains("ROOT $$x")
            );
        }
        // Each app container and app init container mounts the bundle of its own image.
        let mount = |c: &Value| c["volumeMounts"].clone();
        let sub = |n: u8| {
            json!([{"name": "mimic-trust", "mountPath": "/etc/mimic/tls", "readOnly": true,
                "subPath": format!("trust/{n}")}])
        };
        assert_eq!(mount(&inits[4]), sub(0));
        let apps = doc["spec"]["containers"].as_array().unwrap();
        assert_eq!(mount(&apps[0]), sub(1));
        assert_eq!(mount(&apps[1]), sub(0));
        assert_eq!(mount(&apps[2]), sub(1));
    }

    #[test]
    fn tls_11_app_variables_and_the_ones_the_container_defines() {
        let mut p = pod();
        let var = |n: &str, v: &str| k8s_openapi::api::core::v1::EnvVar {
            name: n.into(),
            value: Some(v.into()),
            ..Default::default()
        };
        {
            let s = spec(&mut p);
            s.init_containers = Some(vec![container("migrate", "app:1")]);
            s.containers = vec![container("app", "app:1"), container("java", "app:1")];
            s.containers[0].env = Some(vec![var("SSL_CERT_FILE", "/mine.pem"), var("KEEP", "1")]);
            s.containers[1].env = Some(vec![var("JAVA_TOOL_OPTIONS", "-Xmx1g $(HOME)")]);
        }
        let doc = apply(&p);
        let app = env_of(&doc["spec"]["containers"][0]);
        assert_eq!(app["SSL_CERT_FILE"]["value"], "/mine.pem");
        assert_eq!(app["KEEP"]["value"], "1");
        assert_eq!(
            app["REQUESTS_CA_BUNDLE"]["value"],
            "/etc/mimic/tls/ca-bundle.pem"
        );
        assert_eq!(
            app["CURL_CA_BUNDLE"]["value"],
            "/etc/mimic/tls/ca-bundle.pem"
        );
        assert_eq!(
            app["NODE_EXTRA_CA_CERTS"]["value"],
            "/etc/mimic/tls/node-extra-ca.pem"
        );
        assert_eq!(app["JAVA_TOOL_OPTIONS"]["value"], JAVA);
        // The app's own options come later; `$` is not touched (the app wrote them).
        let java = env_of(&doc["spec"]["containers"][1]);
        assert_eq!(
            java["JAVA_TOOL_OPTIONS"]["value"],
            format!("{JAVA} -Xmx1g $(HOME)")
        );
        assert_eq!(
            java["SSL_CERT_FILE"]["value"],
            "/etc/mimic/tls/ca-bundle.pem"
        );
        // App init containers get the wiring too.
        let migrate = env_of(&doc["spec"]["initContainers"][3]);
        assert_eq!(migrate["JAVA_TOOL_OPTIONS"]["value"], JAVA);
    }

    #[test]
    fn tls_11_value_from_java_options_are_untouched() {
        let mut p = pod();
        spec(&mut p).containers[0].env = Some(vec![k8s_openapi::api::core::v1::EnvVar {
            name: "JAVA_TOOL_OPTIONS".into(),
            value_from: Some(Default::default()),
            ..Default::default()
        }]);
        let doc = apply(&p);
        let env = &doc["spec"]["containers"][0]["env"];
        let java: Vec<_> = env
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["name"] == "JAVA_TOOL_OPTIONS")
            .collect();
        assert_eq!(java.len(), 1);
        assert!(java[0].get("value").is_none());
    }

    #[test]
    fn tls_11_existing_mounts_are_kept_and_app_has_no_token() {
        let mut p = pod();
        spec(&mut p).containers[0].volume_mounts =
            Some(vec![k8s_openapi::api::core::v1::VolumeMount {
                name: "data".into(),
                mount_path: "/data".into(),
                ..Default::default()
            }]);
        let doc = apply(&p);
        let mounts = doc["spec"]["containers"][0]["volumeMounts"]
            .as_array()
            .unwrap();
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[0]["name"], "data");
        assert!(
            !doc["spec"]["containers"]
                .to_string()
                .contains("mimic-token")
        );
        assert!(
            !doc["spec"]["initContainers"][0]
                .to_string()
                .contains("mimic-trust")
        );
    }

    #[test]
    fn tls_11_patch_is_deterministic() {
        let mut p = pod();
        spec(&mut p).containers.push(container("b", "b:1"));
        let a = serde_json::to_vec(&patch(&p, "shop-api", &cfg(), &wiring()).unwrap()).unwrap();
        let b = serde_json::to_vec(&patch(&p, "shop-api", &cfg(), &wiring()).unwrap()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn tls_11_name_conflict() {
        use k8s_openapi::api::core::v1::{Volume, VolumeMount};
        let mut cases: Vec<Pod> = Vec::new();
        for n in ["mimic-trust-0", "mimic-trust-12"] {
            let mut p = pod();
            spec(&mut p).containers.push(container(n, "x"));
            cases.push(p);
        }
        for v in ["mimic-trust", "mimic-token"] {
            let mut p = pod();
            spec(&mut p).volumes = Some(vec![Volume {
                name: v.into(),
                ..Default::default()
            }]);
            cases.push(p);
        }
        for path in ["/etc/mimic/tls", "/etc/mimic/tls/"] {
            let mut p = pod();
            spec(&mut p).containers[0].volume_mounts = Some(vec![VolumeMount {
                name: "data".into(),
                mount_path: path.into(),
                ..Default::default()
            }]);
            cases.push(p);
        }
        for p in &cases {
            assert_eq!(
                run(p, NamespaceMode::Enabled, false),
                skip(SkipReason::NameConflict)
            );
        }
        // Other names and paths are fine.
        let mut p = pod();
        spec(&mut p)
            .containers
            .push(container("mimic-trusted", "x"));
        spec(&mut p)
            .containers
            .push(container("mimic-trust-x", "x"));
        spec(&mut p).containers[0].volume_mounts = Some(vec![VolumeMount {
            name: "data".into(),
            mount_path: "/etc/mimic/tls-other".into(),
            ..Default::default()
        }]);
        assert_eq!(run(&p, NamespaceMode::Enabled, false), injected());
    }

    #[test]
    fn tls_11_volume_mount_name_conflict() {
        use k8s_openapi::api::core::v1::VolumeMount;
        for mount_name in ["mimic-trust", "mimic-token"] {
            // App container volumeMount reusing a mimic volume name (even with no volume entry).
            let mut app = pod();
            spec(&mut app).containers[0].volume_mounts = Some(vec![VolumeMount {
                name: mount_name.into(),
                mount_path: "/data".into(),
                ..Default::default()
            }]);
            assert_eq!(
                run(&app, NamespaceMode::Enabled, false),
                skip(SkipReason::NameConflict),
                "app container mount {mount_name}"
            );

            // Init container volumeMount reusing a mimic volume name.
            let mut init = pod();
            let mut migrate = container("migrate", "busybox");
            migrate.volume_mounts = Some(vec![VolumeMount {
                name: mount_name.into(),
                mount_path: "/data".into(),
                ..Default::default()
            }]);
            spec(&mut init).init_containers = Some(vec![migrate]);
            assert_eq!(
                run(&init, NamespaceMode::Enabled, false),
                skip(SkipReason::NameConflict),
                "init container mount {mount_name}"
            );
        }

        // Unrelated volumeMount name still injects.
        let mut ok = pod();
        spec(&mut ok).containers[0].volume_mounts = Some(vec![VolumeMount {
            name: "mimic-other".into(),
            mount_path: "/data".into(),
            ..Default::default()
        }]);
        assert_eq!(run(&ok, NamespaceMode::Enabled, false), injected());
    }

    // ---- marks (spec §7.13 "Marks", MTL-56) ----

    fn mesh_cfg() -> InjectConfig {
        InjectConfig {
            mesh: true,
            mesh_env: vec![("MIMIC_MESH".into(), "on".into())],
            ..cfg()
        }
    }

    /// The operations as JSON, and the pod after them.
    fn applied(p: &Pod, ops: &[JsonPatchOp]) -> (Value, Value) {
        let mut doc = serde_json::to_value(p).unwrap();
        let ops = serde_json::to_value(ops).unwrap();
        let parsed: json_patch::Patch = serde_json::from_value(ops.clone()).unwrap();
        json_patch::patch(&mut doc, &parsed).unwrap();
        (ops, doc)
    }

    fn label(p: &mut Pod, key: &str, value: &str) {
        let labels = p.metadata.labels.get_or_insert_default();
        labels.insert(key.into(), value.into());
    }

    fn annotate(p: &mut Pod, key: &str, value: &str) {
        let annotations = p.metadata.annotations.get_or_insert_default();
        annotations.insert(key.into(), value.into());
    }

    fn with_sidecar(p: Pod) -> Pod {
        with_sidecar_env(
            p,
            json!([{"name": "MIMIC_MESH", "value": "on"}, {"name": "MIMIC_MESH_TLS", "value": "off"}]),
        )
    }

    fn with_sidecar_env(mut p: Pod, env: Value) -> Pod {
        spec(&mut p).init_containers = Some(vec![Container {
            name: SIDECAR_NAME.into(),
            env: serde_json::from_value(env).unwrap(),
            ..Default::default()
        }]);
        p
    }

    #[test]
    fn mtl_56_inj_03_the_patch_writes_the_application_mark() {
        let marked = |p: &Pod| applied(p, &patch(p, "shop-api", &mesh_cfg(), &wiring()).unwrap());
        // Without an annotation, with one, and with a mark of the template.
        let (first, doc) = marked(&pod());
        assert_eq!(
            doc["metadata"]["annotations"],
            json!({
                "mimic.platform.io/injected": "0.1.0",
                "mimic.platform.io/mesh-application": "shop-api",
            })
        );
        assert_eq!(marked(&pod()).0, first, "the same pod gives the same bytes");
        let mut p = pod();
        annotate(&mut p, "a", "b");
        annotate(&mut p, APPLICATION_MARK, "pay");
        assert_eq!(
            marked(&p).1["metadata"]["annotations"],
            json!({
                "a": "b",
                "mimic.platform.io/injected": "0.1.0",
                "mimic.platform.io/mesh-application": "shop-api",
            })
        );
        // The label gives the application, and the deployment stays the workload.
        let mut p = pod();
        label(&mut p, "mimic.platform.io/application", "pay");
        let doc = marked(&p).1;
        assert_eq!(
            doc["metadata"]["annotations"][APPLICATION_MARK], "pay",
            "the label is before the owner"
        );
        assert_eq!(doc["metadata"]["labels"][DEPLOYMENT_LABEL], "shop-api");
        assert_eq!(
            doc["spec"]["initContainers"][1]["env"][0],
            json!({"name": "MIMIC_WORKLOAD", "value": "shop-api"})
        );
    }

    #[test]
    fn mtl_56_the_mark_is_the_only_difference_that_the_mesh_makes_in_the_patch() {
        let ops = |cfg: &InjectConfig| patch(&pod(), "shop-api", cfg, &wiring()).unwrap();
        let on = mesh_cfg();
        let mut doc = applied(&pod(), &ops(&on)).1;
        let annotations = doc["metadata"]["annotations"].as_object_mut().unwrap();
        assert_eq!(
            annotations.remove(APPLICATION_MARK),
            Some(json!("shop-api")),
            "mesh on adds application mark"
        );
        let labels = doc["metadata"]["labels"].as_object_mut().unwrap();
        assert_eq!(
            labels.remove(RECEIVER_MARK),
            Some(json!("1")),
            "mesh on adds receiver mark"
        );
        let sidecar = doc["spec"]["initContainers"][1].as_object_mut().unwrap();
        assert_eq!(
            sidecar.remove("readinessProbe"),
            Some(json!({
                "httpGet": {"path": "/readyz/mesh", "port": ADMIN_PORT},
                "periodSeconds": 2,
            })),
            "mesh on adds /readyz/mesh readinessProbe"
        );
        let env = sidecar["env"].as_array_mut().unwrap();
        let idx = env
            .iter()
            .position(|e| e["name"] == "MIMIC_MESH_TLS")
            .expect("mesh on adds MIMIC_MESH_TLS");
        assert_eq!(
            env.remove(idx),
            json!({"name": "MIMIC_MESH_TLS", "value": "off"}),
            "MIMIC_MESH_TLS starts at off"
        );
        assert_eq!(
            doc,
            applied(&pod(), &ops(&InjectConfig { mesh: false, ..on })).1,
            "mesh on makes no other change to the patch"
        );
    }

    #[test]
    fn mtl_56_the_patch_never_keeps_a_wrong_receiver_mark() {
        let mut p = pod();
        label(&mut p, RECEIVER_MARK, "2");
        let doc = applied(&p, &patch(&p, "shop-api", &mesh_cfg(), &wiring()).unwrap()).1;
        assert_eq!(
            doc["metadata"]["labels"],
            json!({
                "mimic.platform.io/deployment": "shop-api",
                "mimic.platform.io/mesh-tls": "1",
                "pod-template-hash": "5d8f7c9b6",
            }),
            "wrong receiver mark is replaced by 1 for a valid pod"
        );
        let mut bad = pod();
        label(&mut bad, "mimic.platform.io/application", "Pay");
        label(&mut bad, RECEIVER_MARK, "2");
        let bad_doc = applied(
            &bad,
            &patch(&bad, "shop-api", &mesh_cfg(), &wiring()).unwrap(),
        )
        .1;
        assert!(
            bad_doc["metadata"]["labels"].get(RECEIVER_MARK).is_none(),
            "receiver mark is removed for an invalid application"
        );
    }

    #[test]
    fn mtl_56_an_invalid_label_injects_the_pod_without_a_mark() {
        let mock = TlsWiring {
            mode: "mock".into(),
            ..wiring()
        };
        let doc = |p: &Pod| applied(p, &patch(p, "shop-api", &mesh_cfg(), &mock).unwrap()).1;
        for value in ["Pay", "pay_canary", "", "mimic_load"] {
            for template_mark in [None, Some("shop-api")] {
                let mut p = pod();
                if let Some(mark) = template_mark {
                    annotate(&mut p, APPLICATION_MARK, mark);
                }
                let mut valid = doc(&p);
                label(&mut p, "mimic.platform.io/application", value);
                let mut invalid = doc(&p);
                assert_eq!(
                    invalid["metadata"]["annotations"],
                    json!({
                        "mimic.platform.io/injected": "0.1.0",
                        "mimic.platform.io/mesh-skipped": "invalid-application",
                    }),
                    "{value:?}"
                );
                let env = invalid["spec"]["initContainers"][1]["env"]
                    .as_array()
                    .unwrap();
                assert!(env.contains(&json!({"name": "MIMIC_MODE", "value": "mock"})));
                // The rest of the pod is that of a pod with a valid name (except receiver mark).
                let labels = invalid["metadata"]["labels"].as_object_mut().unwrap();
                assert_eq!(
                    labels.remove("mimic.platform.io/application"),
                    Some(json!(value)),
                    "{value:?} label"
                );
                assert!(
                    labels.get(RECEIVER_MARK).is_none(),
                    "{value:?} must keep no receiver mark"
                );
                let valid_labels = valid["metadata"]["labels"].as_object_mut().unwrap();
                assert_eq!(
                    valid_labels.remove(RECEIVER_MARK),
                    Some(json!("1")),
                    "valid pod carries receiver mark"
                );
                for pod in [&mut valid, &mut invalid] {
                    pod["metadata"]["annotations"] = Value::Null;
                }
                assert_eq!(invalid, valid, "{value:?}");
            }
        }
    }

    #[test]
    fn mtl_56_the_patch_removes_a_mesh_skipped_that_does_not_agree() {
        let mut p = pod();
        annotate(&mut p, MESH_SKIPPED_ANNOTATION, INVALID_APPLICATION);
        let doc = applied(&p, &patch(&p, "shop-api", &mesh_cfg(), &wiring()).unwrap()).1;
        assert_eq!(
            doc["metadata"]["annotations"],
            json!({
                "mimic.platform.io/injected": "0.1.0",
                "mimic.platform.io/mesh-application": "shop-api",
            })
        );
    }

    #[test]
    fn mtl_56_with_the_mesh_off_the_patch_does_not_read_the_label_or_the_marks() {
        let ops = |p: &Pod| {
            let ops = patch(p, "shop-api", &cfg(), &wiring()).unwrap();
            serde_json::to_value(ops).unwrap()
        };
        let mut plain = pod();
        annotate(&mut plain, "a", "b");
        for value in ["pay", "Pay"] {
            let mut p = plain.clone();
            label(&mut p, "mimic.platform.io/application", value);
            label(&mut p, RECEIVER_MARK, "1");
            annotate(&mut p, APPLICATION_MARK, "cart");
            assert_eq!(ops(&p), ops(&plain), "{value}");
        }
    }

    #[test]
    fn mtl_56_inj_02_only_the_marks_of_an_injected_pod_are_corrected() {
        let corrected = |p: &Pod| applied(p, &uninjected_patch(p, None, true));
        // Both marks are right: no operation.
        let mut p = with_sidecar(pod());
        annotate(&mut p, APPLICATION_MARK, "shop-api");
        label(&mut p, RECEIVER_MARK, "1");
        assert_eq!(corrected(&p).0, json!([]));
        // The application changed after the first call.
        label(&mut p, "mimic.platform.io/application", "pay");
        assert_eq!(
            corrected(&p).0,
            json!([{
                "op": "add",
                "path": "/metadata/annotations/mimic.platform.io~1mesh-application",
                "value": "pay",
            }])
        );
        // An injected pod with no annotation, and with another one, gets both marks.
        let mut bare = with_sidecar(pod());
        assert_eq!(
            corrected(&bare).0,
            json!([
                {
                    "op": "add",
                    "path": "/metadata/annotations",
                    "value": {"mimic.platform.io/mesh-application": "shop-api"},
                },
                {
                    "op": "add",
                    "path": "/metadata/labels/mimic.platform.io~1mesh-tls",
                    "value": "1",
                },
            ])
        );
        annotate(&mut bare, "a", "b");
        assert_eq!(
            corrected(&bare).1["metadata"]["annotations"],
            json!({"a": "b", "mimic.platform.io/mesh-application": "shop-api"})
        );
        // A wrong receiver mark is corrected to "1", and the application mark stays.
        let mut p = with_sidecar(pod());
        annotate(&mut p, APPLICATION_MARK, "shop-api");
        label(&mut p, RECEIVER_MARK, "2");
        assert_eq!(
            corrected(&p).0,
            json!([{
                "op": "add",
                "path": "/metadata/labels/mimic.platform.io~1mesh-tls",
                "value": "1",
            }])
        );
    }

    #[test]
    fn mtl_56_a_pod_without_an_application_or_without_a_sidecar_loses_its_marks() {
        let mut copy = with_sidecar(pod());
        copy.metadata.owner_references = None;
        for (case, clean) in [("copy", copy), ("no sidecar", pod())] {
            assert_eq!(uninjected_patch(&clean, None, true), [], "{case}");
            let mut p = clean.clone();
            annotate(&mut p, "a", "b");
            let want = serde_json::to_value(&p).unwrap();
            annotate(&mut p, APPLICATION_MARK, "shop-api");
            annotate(&mut p, MESH_SKIPPED_ANNOTATION, INVALID_APPLICATION);
            label(&mut p, RECEIVER_MARK, "1");
            assert_eq!(
                applied(&p, &uninjected_patch(&p, None, true)).1,
                want,
                "{case}"
            );
        }
    }

    #[test]
    fn mtl_56_mesh_skipped_agrees_with_the_mark_of_an_injected_pod() {
        let patched = |p: &Pod| applied(p, &uninjected_patch(p, None, true));
        let mut p = with_sidecar(pod());
        label(&mut p, "mimic.platform.io/application", "Pay");
        annotate(&mut p, APPLICATION_MARK, "shop-api");
        label(&mut p, RECEIVER_MARK, "1");
        let (ops, doc) = patched(&p);
        assert_eq!(
            doc["metadata"]["annotations"],
            json!({"mimic.platform.io/mesh-skipped": "invalid-application"})
        );
        assert!(
            doc["metadata"]["labels"].get(RECEIVER_MARK).is_none(),
            "invalid application removes receiver mark"
        );
        assert_eq!(ops.as_array().unwrap().len(), 3);
        // The label becomes valid.
        let mut p: Pod = serde_json::from_value(doc).unwrap();
        assert_eq!(patched(&p).0, json!([]));
        label(&mut p, "mimic.platform.io/application", "pay");
        let (_, valid) = patched(&p);
        assert_eq!(
            valid["metadata"]["annotations"],
            json!({"mimic.platform.io/mesh-application": "pay"})
        );
        assert_eq!(
            valid["metadata"]["labels"][RECEIVER_MARK], "1",
            "valid application restores receiver mark"
        );
    }

    #[test]
    fn mtl_56_inj_02_a_skipped_pod_gets_its_reason_and_its_marks_in_one_operation_for_each_map() {
        let reason = Some(SkipReason::Unavailable);
        let skipped = "mimic.platform.io/skipped";
        // No map: one operation holds the two annotations, plus one for the receiver mark label.
        let bare = with_sidecar(pod());
        assert_eq!(
            applied(&bare, &uninjected_patch(&bare, reason, true)).0,
            json!([
                {
                    "op": "add",
                    "path": "/metadata/annotations",
                    "value": {(APPLICATION_MARK): "shop-api", (skipped): "unavailable"},
                },
                {
                    "op": "add",
                    "path": "/metadata/labels/mimic.platform.io~1mesh-tls",
                    "value": "1",
                },
            ])
        );
        // With the maps, each key has its operation, and the other keys stay.
        let mut p = pod();
        annotate(&mut p, "a", "b");
        annotate(&mut p, APPLICATION_MARK, "pay");
        label(&mut p, RECEIVER_MARK, "1");
        let (ops, doc) = applied(&p, &uninjected_patch(&p, reason, true));
        assert_eq!(
            ops,
            json!([
                {"op": "add", "path": "/metadata/annotations/mimic.platform.io~1skipped", "value": "unavailable"},
                {"op": "remove", "path": "/metadata/annotations/mimic.platform.io~1mesh-application"},
                {"op": "remove", "path": "/metadata/labels/mimic.platform.io~1mesh-tls"},
            ])
        );
        assert_eq!(
            doc["metadata"]["annotations"],
            json!({"a": "b", (skipped): "unavailable"})
        );
        // With the mesh off, the marks are not read, and no reason gives no operation.
        assert_eq!(
            applied(&p, &uninjected_patch(&p, reason, false)).0,
            json!([ops[0]])
        );
        assert_eq!(uninjected_patch(&p, None, false), []);
    }

    // ---- receiver mark, MIMIC_MESH_TLS, readinessProbe, plain-probes (MTL-35, INJ-03) ----

    #[test]
    fn mtl_35_inj_03_mesh_on_adds_receiver_mark_env_and_readiness_probe() {
        use crate::mesh::tls::TlsMode;

        for mode in [TlsMode::Off, TlsMode::Permissive, TlsMode::Strict] {
            let tls = TlsWiring {
                mesh_tls: mode,
                ..wiring()
            };
            let (_, doc) = applied(
                &pod(),
                &patch(&pod(), "shop-api", &mesh_cfg(), &tls).unwrap(),
            );
            let sidecar = &doc["spec"]["initContainers"][1];
            assert_eq!(sidecar["name"], SIDECAR_NAME, "sidecar init container name");
            let env = sidecar["env"].as_array().unwrap();
            assert!(
                env.contains(&json!({"name": "MIMIC_MESH_TLS", "value": mode.as_str()})),
                "MIMIC_MESH_TLS must equal {} when mesh is on",
                mode.as_str()
            );
            assert_eq!(
                sidecar["readinessProbe"],
                json!({
                    "httpGet": {"path": "/readyz/mesh", "port": ADMIN_PORT},
                    "periodSeconds": 2,
                }),
                "sidecar readinessProbe for mode {}",
                mode.as_str()
            );
            assert_eq!(
                sidecar["startupProbe"],
                json!({
                    "httpGet": {"path": "/readyz", "port": ADMIN_PORT},
                    "periodSeconds": 1,
                    "failureThreshold": 60,
                }),
                "sidecar startupProbe must stay unchanged"
            );
            assert_eq!(
                sidecar["livenessProbe"],
                json!({
                    "httpGet": {"path": "/healthz", "port": ADMIN_PORT},
                    "periodSeconds": 10,
                }),
                "sidecar livenessProbe must stay unchanged"
            );
            assert_eq!(
                doc["metadata"]["annotations"][APPLICATION_MARK], "shop-api",
                "receiver mark requires application mark"
            );
            assert_eq!(
                doc["metadata"]["labels"][RECEIVER_MARK], "1",
                "mesh on must add receiver mark"
            );
            let patched: Pod = serde_json::from_value(doc).unwrap();
            assert_eq!(
                uninjected_patch(&patched, None, true),
                vec![],
                "second call on injected pod must return empty patch"
            );
        }

        // Mesh off adds none of these.
        let tls = TlsWiring {
            mesh_tls: TlsMode::Strict,
            ..wiring()
        };
        let (_, doc) = applied(&pod(), &patch(&pod(), "shop-api", &cfg(), &tls).unwrap());
        let sidecar = &doc["spec"]["initContainers"][1];
        assert!(
            sidecar.get("readinessProbe").is_none(),
            "mesh off must add no readinessProbe"
        );
        assert!(
            !sidecar["env"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["name"] == "MIMIC_MESH_TLS"),
            "mesh off must add no MIMIC_MESH_TLS"
        );
        assert!(
            doc["metadata"]["annotations"]
                .get(APPLICATION_MARK)
                .is_none(),
            "mesh off must add no application mark"
        );
        assert!(
            doc["metadata"]["labels"].get(RECEIVER_MARK).is_none(),
            "mesh off must add no receiver mark"
        );
    }

    #[test]
    fn mtl_35_inj_02_only_a_sidecar_that_reads_mesh_connections_gets_the_receiver_mark() {
        let on = json!({"name": "MIMIC_MESH", "value": "on"});
        let off = json!({"name": "MIMIC_MESH", "value": "off"});
        let bare = json!({"name": "MIMIC_MESH"});
        let from = json!({"name": "MIMIC_MESH", "valueFrom": {"fieldRef": {"fieldPath": "metadata.name"}}});
        let tls = json!({"name": "MIMIC_MESH_TLS", "value": "off"});
        for (case, env, receives) in [
            ("this version", json!([on, tls]), true),
            (
                "a mode with no value",
                json!([{"name": "MIMIC_MESH_TLS"}, on]),
                true,
            ),
            ("an older sidecar", json!([on]), false),
            ("no variable", json!([]), false),
            ("no list", Value::Null, false),
            ("the mesh off", json!([off, tls]), false),
            ("no switch", json!([tls]), false),
            ("a switch with no value", json!([bare, tls]), false),
            ("a switch with a reference", json!([from, tls]), false),
            ("the last switch is off", json!([on, tls, off]), false),
        ] {
            for before in [None, Some("1"), Some("2")] {
                let mut p = with_sidecar_env(pod(), env.clone());
                if let Some(value) = before {
                    label(&mut p, RECEIVER_MARK, value);
                }
                for skipped in [None, Some(SkipReason::Unavailable)] {
                    let (_, doc) = applied(&p, &uninjected_patch(&p, skipped, true));
                    let got = doc["metadata"]["labels"].get(RECEIVER_MARK);
                    let want = receives.then(|| json!("1"));
                    assert_eq!(got, want.as_ref(), "{case}, before: {before:?}");
                    // The certificate route needs this mark in each sidecar of the mesh.
                    assert_eq!(doc["metadata"]["annotations"][APPLICATION_MARK], "shop-api");
                }
            }
        }
        // A container of the app with the two variables is not the sidecar.
        let mut p = with_sidecar_env(pod(), Value::Null);
        spec(&mut p).containers[0].env = serde_json::from_value(json!([on, tls])).unwrap();
        label(&mut p, RECEIVER_MARK, "1");
        let (_, doc) = applied(&p, &uninjected_patch(&p, None, true));
        assert_eq!(doc["metadata"]["labels"].get(RECEIVER_MARK), None);
    }

    #[test]
    fn mtl_35_plain_probes_lists_unresolved_tcp_probe_and_lifecycle_hooks() {
        use k8s_openapi::api::core::v1::{
            ExecAction, Lifecycle, LifecycleHandler, TCPSocketAction,
        };

        // Resolved probes and exec hooks -> annotation absent.
        let mut clean = pod();
        {
            let c = &mut spec(&mut clean).containers[0];
            c.ports = Some(vec![ContainerPort {
                name: Some("http".into()),
                container_port: 8080,
                ..Default::default()
            }]);
            c.readiness_probe = Some(Probe {
                tcp_socket: Some(TCPSocketAction {
                    port: IntOrString::String("http".into()),
                    host: None,
                }),
                ..Default::default()
            });
            c.lifecycle = Some(Lifecycle {
                pre_stop: Some(LifecycleHandler {
                    exec: Some(ExecAction {
                        command: Some(vec!["true".into()]),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        let (_, doc) = applied(
            &clean,
            &patch(&clean, "shop-api", &mesh_cfg(), &wiring()).unwrap(),
        );
        assert!(
            doc["metadata"]["annotations"]
                .get(PLAIN_PROBES_ANNOTATION)
                .is_none(),
            "resolved tcpSocket probe and exec hook must not set plain-probes"
        );

        // Unresolved tcpSocket probe + httpGet postStart + tcpSocket preStop -> sorted list.
        let mut p = pod();
        {
            let c = &mut spec(&mut p).containers[0];
            c.readiness_probe = Some(Probe {
                tcp_socket: Some(TCPSocketAction {
                    port: IntOrString::String("missing".into()),
                    host: None,
                }),
                ..Default::default()
            });
            c.lifecycle = Some(Lifecycle {
                post_start: Some(LifecycleHandler {
                    http_get: Some(HTTPGetAction {
                        port: IntOrString::Int(8080),
                        path: Some("/started".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                pre_stop: Some(LifecycleHandler {
                    tcp_socket: Some(TCPSocketAction {
                        port: IntOrString::Int(8080),
                        host: None,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        let (_, doc) = applied(&p, &patch(&p, "shop-api", &mesh_cfg(), &wiring()).unwrap());
        assert_eq!(
            doc["metadata"]["annotations"][PLAIN_PROBES_ANNOTATION],
            "app/postStart,app/preStop,app/readiness",
            "plain-probes must list unresolved tcpSocket probe and httpGet/tcpSocket hooks"
        );

        // Mesh off leaves plain-probes absent.
        let (_, off) = applied(&p, &patch(&p, "shop-api", &cfg(), &wiring()).unwrap());
        assert!(
            off["metadata"]["annotations"]
                .get(PLAIN_PROBES_ANNOTATION)
                .is_none(),
            "mesh off must not set plain-probes"
        );
    }

    #[test]
    fn mtl_35_no_marks_when_mesh_off_skipped_or_invalid_application() {
        use crate::mesh::tls::TlsMode;

        let tls = TlsWiring {
            mesh_tls: TlsMode::Permissive,
            ..wiring()
        };

        // Skipped pod: removes both marks.
        let mut skipped = pod();
        annotate(&mut skipped, APPLICATION_MARK, "shop-api");
        label(&mut skipped, RECEIVER_MARK, "1");
        let (_, doc) = applied(
            &skipped,
            &uninjected_patch(&skipped, Some(SkipReason::HostNetwork), true),
        );
        assert!(
            doc["metadata"]["annotations"]
                .get(APPLICATION_MARK)
                .is_none(),
            "skipped pod must keep no application mark"
        );
        assert!(
            doc["metadata"]["labels"].get(RECEIVER_MARK).is_none(),
            "skipped pod must keep no receiver mark"
        );

        // Invalid application name: sidecar is injected with env and probe, but no mark.
        for bad in ["Pay", "mimic_load"] {
            let mut p = pod();
            label(&mut p, "mimic.platform.io/application", bad);
            label(&mut p, RECEIVER_MARK, "1");
            annotate(&mut p, APPLICATION_MARK, "shop-api");
            let (_, doc) = applied(&p, &patch(&p, "shop-api", &mesh_cfg(), &tls).unwrap());
            assert_eq!(
                doc["metadata"]["annotations"][MESH_SKIPPED_ANNOTATION], INVALID_APPLICATION,
                "invalid application {bad:?} must set mesh-skipped"
            );
            assert!(
                doc["metadata"]["annotations"]
                    .get(APPLICATION_MARK)
                    .is_none(),
                "invalid application {bad:?} must have no application mark"
            );
            assert!(
                doc["metadata"]["labels"].get(RECEIVER_MARK).is_none(),
                "invalid application {bad:?} must have no receiver mark"
            );
            let sidecar = &doc["spec"]["initContainers"][1];
            assert!(
                sidecar["env"]
                    .as_array()
                    .unwrap()
                    .contains(&json!({"name": "MIMIC_MESH_TLS", "value": "permissive"})),
                "invalid application {bad:?} sidecar still gets MIMIC_MESH_TLS"
            );
            assert_eq!(
                sidecar["readinessProbe"]["httpGet"]["path"], "/readyz/mesh",
                "invalid application {bad:?} sidecar still gets /readyz/mesh probe"
            );
        }
    }
}
