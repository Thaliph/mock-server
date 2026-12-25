//! The mesh authority of the controller (spec §7.13 "The mesh authority", design
//! `docs/design/mesh-security.md` §5): it keeps the root that signs the certificates of the mesh.
//!
//! The Secret `<release>-mesh-ca` holds the authority. The record, an annotation on the Secret of
//! the TLS seed, proves that an authority existed. Thus a lost Secret is not a first install, and
//! no replica creates a second authority.

mod root;

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use futures::FutureExt;
use k8s_openapi::api::core::v1::Secret;
use kube::Client;
use mimic_runtime::config::{ConfigError, Env};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

pub(crate) use root::{Authority, SignError};

use super::metrics::{Labels, label};
use crate::secrets::Secrets;
use crate::tls_ca::{RECHECK, RETRY};

/// The annotation on the Secret of the TLS seed that holds the record.
pub(crate) const RECORD: &str = "mimic.platform.io/mesh-roots";
/// How often a pass reads the two Secrets again after a write that another client won.
const MAX_CONFLICTS: u32 = 5;
const EXPIRED: &str = "ca.crt expired";

/// The values of `result` of `mimic_mesh_certificates_total`.
const CERTIFICATE_RESULTS: [&str; 6] = [
    "ok",
    "invalid",
    "unauthorized",
    "forbidden",
    "unavailable",
    "rate_limited",
];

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

#[derive(Clone)]
pub struct AuthorityMetrics {
    pub(crate) ready: Gauge,
    pub(crate) expiry: Gauge,
    /// The answers of the certificate routes, by `result`.
    pub(crate) certificates: Family<Labels, Counter>,
}

/// The authority that signs now, for the certificate route. Empty while the controller does not
/// sign.
#[derive(Default)]
pub struct AuthoritySlot(RwLock<Option<Arc<Authority>>>);

impl AuthoritySlot {
    pub(crate) fn get(&self) -> Option<Arc<Authority>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set(&self, authority: Option<Arc<Authority>>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = authority;
    }
}

impl AuthorityMetrics {
    pub fn register(registry: &mut Registry) -> AuthorityMetrics {
        let metrics = AuthorityMetrics {
            ready: Gauge::default(),
            expiry: Gauge::default(),
            certificates: Family::default(),
        };
        // Each series exists from the start, so a rate has a first value.
        for result in CERTIFICATE_RESULTS {
            let _ = metrics.certificates.get_or_create(&label("result", result));
        }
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
        registry.register(
            "mesh_certificates",
            "Answers of the certificate routes of the mesh, by result",
            metrics.certificates.clone(),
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

/// Whether the controller signs.
pub(crate) enum State {
    /// No pass gave a result.
    Starting,
    Signs(Arc<Authority>),
    /// The ERROR line of this reason is written.
    Stopped(Reason),
}

/// The result of a pass: a row of the table of §7.13 "States".
enum Outcome {
    Signs(Arc<Authority>),
    Stopped(Reason, &'static str),
}

/// What the two Secrets ask for.
enum Step {
    Create,
    Take(Outcome),
}

/// The step for the Secret of the authority (`None`: it does not exist) and the record.
fn decide(secret: Option<&Secret>, record: Option<&str>, now: SystemTime) -> Step {
    let stopped = |reason, error| Step::Take(Outcome::Stopped(reason, error));
    let Some(secret) = secret else {
        return stopped(Reason::Missing, "the Secret does not exist");
    };
    let data = secret.data.as_ref().filter(|data| !data.is_empty());
    match (data.map(|data| Authority::from_data(data, now)), record) {
        (None, None) => Step::Create,
        (None, Some(_)) => stopped(
            Reason::Missing,
            "the Secret has no data, but the record shows an authority",
        ),
        (Some(Err(error)), _) => stopped(Reason::Invalid, error),
        (Some(Ok(authority)), Some(record)) if !authority.is_in(record) => {
            stopped(Reason::UnknownRoot, "no trusted root is in the record")
        }
        (Some(Ok(authority)), _) => Step::Take(Outcome::Signs(Arc::new(authority))),
    }
}

/// Runs for ever: keeps the authority of the Secret in memory. It creates it only at the first
/// install. Replicas converge through the `resourceVersion` of the two Secrets. A pass that panics
/// stops the signature, and the next pass starts again.
pub async fn manage(
    client: Client,
    config: AuthorityConfig,
    slot: Arc<AuthoritySlot>,
    metrics: AuthorityMetrics,
) {
    let mut keeper = Keeper::new(client, config, slot, metrics);
    loop {
        let pass = AssertUnwindSafe(keeper.pass(SystemTime::now())).catch_unwind();
        let wait = pass.await.unwrap_or_else(|_| {
            // The panic hook already wrote the panic message to stderr, as text. The JSON line does
            // not repeat it.
            keeper.stop(Reason::Unread, "the check of the Secrets panicked");
            RETRY
        });
        tokio::time::sleep(wait).await;
    }
}

pub(crate) struct Keeper {
    secrets: Secrets,
    config: AuthorityConfig,
    pub(crate) metrics: AuthorityMetrics,
    pub(crate) state: State,
    pub(crate) slot: Arc<AuthoritySlot>,
    /// Whether the last pass failed.
    failing: bool,
}

impl Keeper {
    pub fn new(
        client: Client,
        config: AuthorityConfig,
        slot: Arc<AuthoritySlot>,
        metrics: AuthorityMetrics,
    ) -> Keeper {
        Keeper {
            secrets: Secrets::new(client, &config.namespace),
            config,
            metrics,
            state: State::Starting,
            slot,
            failing: false,
        }
    }

    /// Reads the two Secrets and does their step. Gives the time to the next pass.
    pub async fn pass(&mut self, now: SystemTime) -> Duration {
        match self.converge(now).await {
            Ok(outcome) => {
                self.failing = false;
                match outcome {
                    Outcome::Signs(authority) => self.sign_with(authority),
                    Outcome::Stopped(reason, error) => self.stop(reason, error),
                }
                RECHECK
            }
            Err(error) => {
                self.fail(&error, now);
                RETRY
            }
        }
    }

    fn sign_with(&mut self, authority: Arc<Authority>) {
        self.metrics.ready.set(1);
        self.metrics
            .expiry
            .set(i64::try_from(authority.not_after()).unwrap_or(i64::MAX));
        if !matches!(&self.state, State::Signs(current) if current.same(&authority)) {
            tracing::info!(root = authority.short_root(), "mesh authority loaded");
        }
        self.slot.set(Some(authority.clone()));
        self.state = State::Signs(authority);
    }

    fn stop(&mut self, reason: Reason, error: &str) {
        self.slot.set(None);
        self.metrics.ready.set(0);
        self.metrics.expiry.set(0);
        if !matches!(self.state, State::Stopped(last) if last == reason) {
            tracing::error!(reason = reason.label(), error, "mesh authority not ready");
        }
        self.state = State::Stopped(reason);
    }

    /// A read or a write failed: the state stays, but an expired root does not sign.
    fn fail(&mut self, error: &str, now: SystemTime) {
        match &self.state {
            State::Signs(current) if current.expired(now) => {
                self.stop(Reason::Invalid, EXPIRED);
            }
            State::Starting => self.stop(Reason::Unread, error),
            _ if !self.failing => tracing::warn!(error, "mesh authority not read"),
            _ => {}
        }
        self.failing = true;
    }

    /// Reads and writes the two Secrets until one step stays. The error is a failed request.
    async fn converge(&self, now: SystemTime) -> Result<Outcome, String> {
        let (mut conflicts, mut created, mut confirmed) = (0, false, false);
        loop {
            // In this order: a record that is absent after the Secret was read empty proves that
            // no authority existed at the first read.
            let secret = self.secrets.read(&self.config.secret).await?;
            let Some(mut seed) = self.secrets.read(&self.config.record).await? else {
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
                    let written = self.secrets.replace(&self.config.secret, &secret).await?;
                    if written {
                        created = true;
                        tracing::info!(root = root.short_root(), "mesh authority created");
                    }
                    written
                }
                Step::Take(Outcome::Signs(authority)) => {
                    let new = authority.record();
                    if record == Some(new.as_str()) {
                        return Ok(Outcome::Signs(authority));
                    }
                    annotations.insert(RECORD.to_string(), new);
                    if self.secrets.replace(&self.config.record, &seed).await? {
                        return Ok(Outcome::Signs(authority));
                    }
                    false
                }
                Step::Take(stopped) if confirmed => return Ok(stopped),
                // Another replica can write the two Secrets between the two reads.
                Step::Take(_) => {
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
}
