//! The mesh authority of the controller (spec §7.13 "The mesh authority", design
//! `docs/design/mesh-security.md` §5): it keeps the root that signs the certificates of the mesh.
//!
//! The Secret `<release>-mesh-ca` holds the authority. The record, an annotation on the Secret of
//! the TLS seed, proves that an authority existed. Thus a lost Secret is not a first install, and
//! no replica creates a second authority.

mod root;

use std::time::{Duration, SystemTime};

use k8s_openapi::api::core::v1::Secret;
use kube::api::{GetParams, PostParams, Request};
use kube::{Client, Resource};
use mimic_runtime::config::{ConfigError, Env};
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

pub(crate) use root::Authority;

use crate::tls_ca::{RECHECK, RETRY};

/// The annotation on the Secret of the TLS seed that holds the record.
pub(crate) const RECORD: &str = "mimic.platform.io/mesh-roots";
/// The longest time of one request to the API server.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a pass reads the two Secrets again after a write that another client won.
const MAX_CONFLICTS: u32 = 5;

pub struct AuthorityConfig {
    pub namespace: String,
    /// `MIMIC_MESH_CA_SECRET`: the Secret of the authority.
    pub secret: String,
    /// `MIMIC_TLS_CA_SECRET`: the Secret that holds the record.
    pub record: String,
}

impl AuthorityConfig {
    pub fn from_env(env: &Env) -> Result<AuthorityConfig, ConfigError> {
        Ok(AuthorityConfig {
            namespace: env.required("MIMIC_NAMESPACE")?.to_string(),
            secret: env.required("MIMIC_MESH_CA_SECRET")?.to_string(),
            record: env.required("MIMIC_TLS_CA_SECRET")?.to_string(),
        })
    }
}

pub struct AuthorityMetrics {
    pub(crate) ready: Gauge,
    pub(crate) expiry: Gauge,
}

impl AuthorityMetrics {
    pub fn register(registry: &mut Registry) -> AuthorityMetrics {
        let metrics = AuthorityMetrics {
            ready: Gauge::default(),
            expiry: Gauge::default(),
        };
        registry.register(
            "mesh_ca_ready",
            "1 while the mesh authority can sign certificates",
            metrics.ready.clone(),
        );
        registry.register(
            "mesh_ca_expiry_timestamp_seconds",
            "Expiry of the signing root of the mesh, in seconds since the Unix epoch",
            metrics.expiry.clone(),
        );
        metrics
    }
}

/// Why the controller does not sign (spec §7.13 "States").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    Missing,
    UnknownRoot,
    Invalid,
    Unread,
}

impl Reason {
    pub fn label(self) -> &'static str {
        match self {
            Reason::Missing => "missing",
            Reason::UnknownRoot => "unknown_root",
            Reason::Invalid => "invalid",
            Reason::Unread => "unread",
        }
    }
}

/// What the two Secrets ask for: a row of the table of §7.13 "States".
enum Step {
    Create,
    Sign(Authority),
    Stop(Reason, &'static str),
}

/// The step for the Secret of the authority (`None`: it does not exist) and the record.
fn decide(secret: Option<&Secret>, record: Option<&str>, now: SystemTime) -> Step {
    let Some(secret) = secret else {
        return Step::Stop(Reason::Missing, "the Secret does not exist");
    };
    let data = secret.data.as_ref().filter(|data| !data.is_empty());
    match (data.map(|data| Authority::from_data(data, now)), record) {
        (None, None) => Step::Create,
        (None, Some(_)) => Step::Stop(
            Reason::Missing,
            "the Secret has no data, but the record shows an authority",
        ),
        (Some(Err(error)), _) => Step::Stop(Reason::Invalid, error),
        (Some(Ok(authority)), Some(record)) if !authority.is_in(record) => {
            Step::Stop(Reason::UnknownRoot, "no trusted root is in the record")
        }
        (Some(Ok(authority)), _) => Step::Sign(authority),
    }
}

/// Runs for ever: keeps the authority of the Secret in memory. It creates it only at the first
/// install. Replicas converge through the `resourceVersion` of the two Secrets.
pub async fn manage(client: Client, config: AuthorityConfig, metrics: AuthorityMetrics) {
    let mut keeper = Keeper::new(client, config, metrics);
    loop {
        let wait = keeper.pass(SystemTime::now()).await;
        tokio::time::sleep(wait).await;
    }
}

pub(crate) struct Keeper {
    client: Client,
    config: AuthorityConfig,
    pub(crate) metrics: AuthorityMetrics,
    /// The authority that signs. `None`: the controller does not sign.
    pub(crate) current: Option<Authority>,
    /// The reason of the last ERROR line, until the controller signs.
    pub(crate) reported: Option<Reason>,
    /// Whether the last pass failed.
    failing: bool,
}

impl Keeper {
    pub fn new(client: Client, config: AuthorityConfig, metrics: AuthorityMetrics) -> Keeper {
        Keeper {
            client,
            config,
            metrics,
            current: None,
            reported: None,
            failing: false,
        }
    }

    /// Reads the two Secrets and does their step. Gives the time to the next pass.
    pub async fn pass(&mut self, now: SystemTime) -> Duration {
        match self.converge(now).await {
            Ok(Ok(authority)) => {
                self.failing = false;
                self.sign_with(authority);
                RECHECK
            }
            Ok(Err((reason, error))) => {
                self.failing = false;
                self.stop(reason, error);
                RECHECK
            }
            Err(error) => {
                self.fail(&error, now);
                RETRY
            }
        }
    }

    fn sign_with(&mut self, authority: Authority) {
        self.reported = None;
        self.metrics.ready.set(1);
        self.metrics
            .expiry
            .set(i64::try_from(authority.not_after()).unwrap_or(i64::MAX));
        if !self.current.as_ref().is_some_and(|c| c.same(&authority)) {
            tracing::info!(root = authority.short_root(), "mesh authority loaded");
        }
        self.current = Some(authority);
    }

    fn stop(&mut self, reason: Reason, error: &str) {
        self.current = None;
        self.metrics.ready.set(0);
        self.metrics.expiry.set(0);
        if self.reported != Some(reason) {
            tracing::error!(reason = reason.label(), error, "mesh authority not ready");
            self.reported = Some(reason);
        }
    }

    /// A read or a write failed: the state stays, but an expired root does not sign.
    fn fail(&mut self, error: &str, now: SystemTime) {
        if self.current.as_ref().is_some_and(|c| c.expired(now)) {
            self.stop(Reason::Invalid, "ca.crt expired");
        } else if self.current.is_none() && self.reported.is_none() {
            self.stop(Reason::Unread, error);
        } else if !self.failing {
            tracing::warn!(error, "mesh authority not read");
        }
        self.failing = true;
    }

    /// Reads and writes the two Secrets until one step stays. The error is a failed request.
    async fn converge(
        &self,
        now: SystemTime,
    ) -> Result<Result<Authority, (Reason, &'static str)>, String> {
        if SystemTime::UNIX_EPOCH < now {
            return Err("not implemented".to_string());
        }
        let (mut conflicts, mut created, mut confirmed) = (0, false, false);
        loop {
            // In this order: a record that is absent after the Secret was read empty proves that
            // no authority existed at the first read.
            let secret = self.read(&self.config.secret).await?;
            let Some(mut seed) = self.read(&self.config.record).await? else {
                return Err(format!("the Secret {} does not exist", self.config.record));
            };
            let annotations = seed.metadata.annotations.get_or_insert_default();
            let record = annotations.get(RECORD).map(String::as_str);
            let written = match decide(secret.as_ref(), record, now) {
                Step::Create if created => {
                    return Err("the new authority is not in the Secret".to_string());
                }
                Step::Create => {
                    let data = Authority::generate(now)?;
                    let root = Authority::from_data(&data, now)?;
                    let mut secret = secret.unwrap_or_default();
                    secret.data = Some(data);
                    let written = self.write(&self.config.secret, &secret).await?;
                    if written {
                        created = true;
                        tracing::info!(root = root.short_root(), "mesh authority created");
                    }
                    written
                }
                Step::Sign(authority) => {
                    let new = authority.record();
                    if record == Some(new.as_str()) {
                        return Ok(Ok(authority));
                    }
                    annotations.insert(RECORD.to_string(), new);
                    if self.write(&self.config.record, &seed).await? {
                        return Ok(Ok(authority));
                    }
                    false
                }
                Step::Stop(reason, error) if confirmed => return Ok(Err((reason, error))),
                // Another replica can write the two Secrets between the two reads.
                Step::Stop(..) => {
                    confirmed = true;
                    true
                }
            };
            if !written {
                conflicts += 1;
                if conflicts > MAX_CONFLICTS {
                    return Err("another client changed the Secrets at each write".to_string());
                }
            }
        }
    }

    /// The Secret `name`, or `None` if it does not exist.
    async fn read(&self, name: &str) -> Result<Option<Secret>, String> {
        let request = self.request().get(name, &GetParams::default());
        match self.send("read", name, request).await? {
            // Not `Api::get`: when an answer does not parse, `kube` logs the answer.
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|_| format!("read of the Secret {name}: the answer does not parse")),
            Err(404) => Ok(None),
            Err(code) => Err(format!("read of the Secret {name}: status {code}")),
        }
    }

    /// Replaces the Secret `name` with `secret`. `false`: its `resourceVersion` is not the last one.
    async fn write(&self, name: &str, secret: &Secret) -> Result<bool, String> {
        let body = serde_json::to_vec(secret)
            .map_err(|_| format!("write of the Secret {name}: it has no JSON form"))?;
        let request = self.request().replace(name, &PostParams::default(), body);
        match self.send("write", name, request).await? {
            Ok(_) => Ok(true),
            Err(409) => Ok(false),
            Err(code) => Err(format!("write of the Secret {name}: status {code}")),
        }
    }

    fn request(&self) -> Request {
        Request::new(Secret::url_path(&(), Some(&self.config.namespace)))
    }

    /// The body of a successful answer, or the status of another answer.
    async fn send(
        &self,
        action: &str,
        name: &str,
        request: Result<hyper::Request<Vec<u8>>, kube::core::request::Error>,
    ) -> Result<Result<String, u16>, String> {
        let request =
            request.map_err(|_| format!("{action} of the Secret {name}: not a valid name"))?;
        match tokio::time::timeout(REQUEST_TIMEOUT, self.client.request_text(request)).await {
            Ok(Ok(text)) => Ok(Ok(text)),
            Ok(Err(kube::Error::Api(status))) => Ok(Err(status.code)),
            Ok(Err(_)) => Err(format!("{action} of the Secret {name}: no valid answer")),
            Err(_) => Err(format!("{action} of the Secret {name}: no answer in 10 s")),
        }
    }
}
