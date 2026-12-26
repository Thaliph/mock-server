//! Local mode (spec §7.12, #585): the controller of a Docker Compose project. A file replaces the
//! `MimicWorkload` objects of the cluster, and a directory replaces its Secrets.

mod project;
mod state;

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use mimic_core::local::{Refusal, WorkloadsFile};
use mimic_runtime::config::{ConfigError, Env};
use serde_json::Value;

use crate::certs::{self, Decision};
use crate::resources::ResourceCache;
use crate::sidecar_api::LocalToken;
use crate::store::sha256_hex;
use crate::tls::CertSlot;
use crate::tls_ca::SeedSlot;
use crate::workloads::{self, WorkloadCache};

pub use project::Project;

/// The namespace of each workload of local mode.
pub const NAMESPACE: &str = "local";
/// Most bytes of the workloads file.
const MAX_FILE: usize = 1 << 20;
/// Between two reads of the workloads file.
const RELOAD: Duration = Duration::from_secs(2);

pub struct LocalConfig {
    /// `MIMIC_LOCAL_DIR`.
    dir: PathBuf,
    /// `MIMIC_LOCAL_SERVER_NAME`: the SAN of the serving certificate.
    server_name: String,
    /// `MIMIC_WORKLOADS_FILE`.
    path: PathBuf,
    /// The SHA-256 of the file at start.
    digest: String,
    /// The name and the `spec` of each item of the file at start.
    workloads: Vec<(String, Value)>,
}

impl LocalConfig {
    /// `None` without `MIMIC_PLATFORM=local`. Reads the workloads file: one that is refused is an
    /// invalid configuration.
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
        let var = "MIMIC_WORKLOADS_FILE";
        let path: PathBuf = env
            .optional(var)
            .unwrap_or("/etc/mimic/workloads.json")
            .into();
        let (digest, workloads) = read(&path)
            .and_then(|bytes| Ok((sha256_hex(&bytes), parse(&bytes)?)))
            .map_err(|refused| ConfigError::Rejected {
                var: var.into(),
                reason: refused.to_string(),
            })?;
        Ok(Some(LocalConfig {
            dir: env
                .optional("MIMIC_LOCAL_DIR")
                .unwrap_or("/var/lib/mimic")
                .into(),
            server_name: server_name.to_string(),
            path,
            digest,
            workloads,
        }))
    }

    /// Loads the local state and the workloads, so that the controller is ready, then follows the
    /// workloads file. Gives the token of the sidecars.
    pub fn load(
        self,
        cert: &CertSlot,
        seed: &SeedSlot,
        cache: Arc<WorkloadCache>,
        resources: Arc<ResourceCache>,
    ) -> io::Result<(LocalToken, Arc<Project>)> {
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
        let project = Arc::new(Project::new(cache, resources));
        project.set(self.workloads);
        let followed = project.clone();
        // A thread: a read can block, on a network volume for example.
        std::thread::Builder::new()
            .name("workloads-file".to_string())
            .spawn(move || follow(&self.path, self.digest, &followed))?;
        Ok((state.token, project))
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
        env = env.with(var, "unused".to_string());
    }
    match env.optional("MIMIC_MESH") {
        Some(_) => env,
        None => env.with("MIMIC_MESH", "off".to_string()),
    }
}

/// Why the workloads file is refused (spec §7.12 "Errors of the file"). It holds no value of the
/// file.
struct Refused {
    reason: &'static str,
    item: Option<usize>,
    /// Escaped by the parser.
    field: Option<String>,
}

impl Refused {
    fn file(reason: &'static str) -> Refused {
        Refused {
            reason,
            item: None,
            field: None,
        }
    }
}

impl From<Refusal> for Refused {
    fn from(refusal: Refusal) -> Refused {
        let reason = refusal.reason();
        match refusal {
            Refusal::TooLarge => Refused::file(reason),
            Refusal::Invalid { item, field } => Refused {
                reason,
                item,
                field,
            },
        }
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.reason)?;
        if let Some(item) = self.item {
            write!(f, ", item {item}")?;
        }
        if let Some(field) = &self.field {
            write!(f, ", field {field}")?;
        }
        Ok(())
    }
}

/// The bytes of the workloads file, at most one more than [`MAX_FILE`].
fn read(path: &Path) -> Result<Vec<u8>, Refused> {
    let unreadable = || Refused::file("unreadable");
    // Before the open: a FIFO would block it.
    if !fs::metadata(path).is_ok_and(|data| data.is_file()) {
        return Err(unreadable());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_FILE as u64 + 1).read_to_end(&mut bytes))
        .map_err(|_| unreadable())?;
    Ok(bytes)
}

/// The name and the `spec` of each item.
fn parse(bytes: &[u8]) -> Result<Vec<(String, Value)>, Refused> {
    // Before the UTF-8 check: `read` can cut a character.
    if bytes.len() > MAX_FILE {
        return Err(Refusal::TooLarge.into());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| Refused::file("invalid"))?;
    let file = WorkloadsFile::from_json(text, MAX_FILE)?;
    Ok(file
        .items
        .into_iter()
        .map(|item| (item.name, item.spec))
        .collect())
}

/// Puts each new valid content of the file at `path` in `project` (spec §7.12 "Reload"). `digest`
/// is that of the content that `project` holds.
fn follow(path: &Path, digest: String, project: &Project) -> ! {
    // `None`: the file cannot be read.
    let mut last = Some(digest);
    loop {
        std::thread::sleep(RELOAD);
        let content = read(path);
        let digest = content.as_ref().ok().map(|bytes| sha256_hex(bytes));
        if digest == last {
            continue;
        }
        match content.and_then(|bytes| parse(&bytes)) {
            Ok(items) => {
                let count = items.len();
                project.set(items);
                tracing::info!(items = count, sha256 = digest, "workloads file loaded");
            }
            Err(Refused {
                reason,
                item,
                field,
            }) => tracing::warn!(reason, item, field, "workloads file refused"),
        }
        last = digest;
    }
}
