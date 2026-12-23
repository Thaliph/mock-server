//! Local mode (spec §7.12, #585): the controller of a Docker Compose project. A file replaces the
//! `MimicWorkload` objects of the cluster, and a directory replaces its Secrets.

mod state;

use std::io;
use std::path::PathBuf;
use std::time::SystemTime;

use kube::api::{DynamicObject, ObjectMeta};
use mimic_runtime::config::{ConfigError, Env};
use serde_json::{Value, json};

use crate::certs::{self, Decision};
use crate::resources::{Resource, ResourceCache};
use crate::sidecar_api::LocalToken;
use crate::tls::CertSlot;
use crate::tls_ca::SeedSlot;
use crate::workloads::{self, WorkloadCache};

/// The namespace of each workload of local mode.
pub const NAMESPACE: &str = "local";

pub struct LocalConfig {
    /// `MIMIC_LOCAL_DIR`.
    dir: PathBuf,
    /// `MIMIC_LOCAL_SERVER_NAME`: the SAN of the serving certificate.
    server_name: String,
    /// The name and the `spec` of each item of `MIMIC_WORKLOADS_FILE` at start.
    workloads: Vec<(String, Value)>,
}

impl LocalConfig {
    /// `None` without `MIMIC_PLATFORM=local`.
    pub fn from_env(env: &Env) -> Result<Option<LocalConfig>, ConfigError> {
        match env.optional("MIMIC_PLATFORM") {
            None | Some("kubernetes") => return Ok(None),
            Some("local") => {}
            Some(other) => {
                return Err(ConfigError::invalid(
                    "MIMIC_PLATFORM",
                    other,
                    "expected kubernetes or local",
                ));
            }
        }
        for (var, set) in [
            ("MIMIC_MESH", env.optional("MIMIC_MESH") == Some("on")),
            (
                "MIMIC_LOAD_MAX_RUNS",
                env.parse_or("MIMIC_LOAD_MAX_RUNS", 0_u64)? > 0,
            ),
            (
                "MIMIC_GATEWAY_NAMESPACES",
                env.optional("MIMIC_GATEWAY_NAMESPACES").is_some(),
            ),
            (
                "MIMIC_VM_API_ADDR",
                env.optional("MIMIC_VM_API_ADDR").is_some(),
            ),
        ] {
            if set {
                return Err(ConfigError::Rejected {
                    var: var.into(),
                    reason: "not available with MIMIC_PLATFORM=local".into(),
                });
            }
        }
        let var = "MIMIC_LOCAL_SERVER_NAME";
        let server_name = env.optional(var).unwrap_or("mimic-controller");
        if !workloads::valid_subdomain(server_name) {
            return Err(ConfigError::invalid(
                var,
                server_name,
                "expected a DNS-1123 subdomain",
            ));
        }
        Ok(Some(LocalConfig {
            dir: env
                .optional("MIMIC_LOCAL_DIR")
                .unwrap_or("/var/lib/mimic")
                .into(),
            server_name: server_name.to_string(),
            // Waits for the parser of #864: `MIMIC_WORKLOADS_FILE` is not read yet.
            workloads: Vec::new(),
        }))
    }

    /// Loads the local state and the workloads, so that the controller is ready. Gives the
    /// token of the sidecars.
    pub fn load(
        self,
        cert: &CertSlot,
        seed: &SeedSlot,
        cache: &WorkloadCache,
        resources: &ResourceCache,
    ) -> io::Result<LocalToken> {
        let now = SystemTime::now();
        let state = state::load(&self.dir, now)?;
        certs::issue(
            &state.server_ca,
            Decision::NewServing,
            &self.server_name,
            now,
        )
        .and_then(|issued| {
            cert.set_pem(&issued.tls_crt, &issued.tls_key)?;
            cert.set_ca_pem(&issued.ca_crt);
            Ok(())
        })
        .map_err(io::Error::other)?;
        seed.set(state.seed);
        publish(self.workloads, cache, resources);
        Ok(state.token)
    }
}

/// `env` for the rest of the configuration. Local mode does not read the variables that name an
/// object or an image of the cluster: they get a fixed value that nothing uses.
pub fn without_cluster(env: &Env) -> Env {
    let mut env = env.clone();
    for var in [
        "MIMIC_NAMESPACE",
        "MIMIC_WEBHOOK_SERVICE",
        "MIMIC_WEBHOOK_SECRET",
        "MIMIC_WEBHOOK_CONFIGURATION",
        "MIMIC_INJECT_SIDECAR_IMAGE",
        "MIMIC_INJECT_INIT_IMAGE",
        "MIMIC_TLS_CA_SECRET",
    ] {
        env.set(var, "unused");
    }
    if env.optional("MIMIC_MESH").is_none() {
        env.set("MIMIC_MESH", "off");
    }
    env
}

/// Puts the items (name and `spec`) in the caches that the watches fill in a cluster, through the same readers.
fn publish(items: Vec<(String, Value)>, cache: &WorkloadCache, resources: &ResourceCache) {
    let objects: Vec<DynamicObject> = items
        .into_iter()
        .map(|(name, spec)| DynamicObject {
            types: None,
            metadata: ObjectMeta {
                name: Some(name),
                namespace: Some(NAMESPACE.to_string()),
                generation: Some(1),
                ..ObjectMeta::default()
            },
            data: json!({"spec": spec}),
        })
        .collect();
    cache.replace(objects.iter().filter_map(workloads::entry));
    for object in &objects {
        let name = object.metadata.name.as_deref().unwrap_or_default();
        cache.set_held(NAMESPACE, name, 1, None, None);
        cache.set_mock(NAMESPACE, name, workloads::mock_of(object));
    }
    let shown = objects
        .iter()
        .filter_map(|object| Resource::from_object("MimicWorkload", object));
    resources.replace("MimicWorkload", shown.collect());
}
