//! One pass of the reconciler: each `MimicLoadTest` is `Pending` (gate, admission, Job) or
//! `Running` (end conditions, status); the Valkey scripts decide between the replicas.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mimic_core::Mode;
use mimic_core::load::gate::{self, Gate};
use mimic_core::load::isolation::{
    IsolationInput, IsolationMode, check_isolation, format_violations, validate_isolation,
};
use mimic_core::load::job::{JobInput, PolicyInput, job, job_name, network_policy};
use mimic_core::load::plan::{self, Plan};
use mimic_core::load::schedule::{LoadModel, effective_rate, pods};
use mimic_core::load::summary::{PodResults, Summary, summary};
use mimic_core::load::ticket::{self, Payload};
use mimic_core::load::validate::{Params, validate};
use serde_json::{Value, json};

use super::{
    Built, JobState, Kind, POST_RESERVE, POSTS_MAX_WAIT_MS, PostsRead, REPORT_INTERVAL_MS,
    Reconciler, RunState, TICK, Test, status_of, summary_json,
};
use crate::sidecar_api::load::RunInfo;
use crate::store::load::{Admit, AdmitError, AdmitLimits, Ended, MAX_SUMMARY, StoredPost};
use crate::store::{Half, ReadError};

/// A call to the cluster that takes longer is abandoned.
const API_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the Job of a running run is looked at.
const JOB_CHECK_MS: u64 = 5_000;

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn rfc3339(ms: u64) -> String {
    let nanos = i128::from(ms) * 1_000_000;
    time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

/// What the pods' final posts decide, as (phase, reason, message, cleanup): a generator that saw
/// the target leave mock mode, or not answer as the deployment, aborts the run; every worker
/// posted a final result and it succeeds; otherwise nothing yet.
fn final_verdict(
    posts: &BTreeMap<String, StoredPost>,
    workers: u64,
) -> Option<(&'static str, &'static str, &'static str, bool)> {
    let stop = posts
        .values()
        .filter(|p| p.final_post)
        .find_map(|p| match p.reason.as_deref() {
            Some("ModeLeft") => Some((
                "Aborted",
                "ModeLeft",
                "a generator saw the target leave mock mode",
                true,
            )),
            Some("Unverified") => Some((
                "Aborted",
                "Unverified",
                "a target did not answer as the deployment under test",
                true,
            )),
            Some("NoTargets") => Some(("Failed", "NoTargets", "no verified target", true)),
            _ => None,
        });
    if stop.is_some() {
        return stop;
    }
    (posts.len() as u64 >= workers && posts.values().all(|p| p.final_post)).then_some((
        "Succeeded",
        "Completed",
        "",
        false,
    ))
}

fn clock_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, ms)
}

impl Reconciler {
    /// Passes every [`TICK`], for ever.
    pub async fn run(&self) {
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            self.tick(clock_ms()).await;
        }
    }

    /// One pass at `now_ms` (Unix milliseconds).
    pub async fn tick(&self, now_ms: u64) {
        let mut pending: BTreeMap<String, usize> = BTreeMap::new();
        let mut running = 0;
        let mut live = Vec::new();
        for test in self.tests.list() {
            if test.ended() {
                self.runs.remove(&test.namespace, &test.name);
                continue;
            }
            live.push(test.uid.clone());
            self.runs.apply(self.run_info(&test));
            if test.phase() == "Running" {
                running += 1;
                self.running(&test, now_ms).await;
            } else {
                let rank = pending.entry(test.namespace.clone()).or_default();
                let mine = *rank;
                *rank += 1;
                self.pending(&test, mine, now_ms).await;
            }
        }
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|uid, _| live.contains(uid));
        self.metrics.active.set(running);
    }

    fn resolved_rate(&self, test: &Test) -> Option<u64> {
        effective_rate(
            test.spec.model,
            test.spec.rate,
            test.spec.concurrency,
            self.config.limits.max_rate,
            self.config.limits.pod_concurrency,
        )
    }

    fn run_info(&self, test: &Test) -> RunInfo {
        RunInfo {
            namespace: test.namespace.clone(),
            name: test.name.clone(),
            uid: test.uid.clone(),
            deployment: test.deployment.clone(),
            concurrency: test.spec.concurrency,
            rate: self.resolved_rate(test),
            duration_ms: test.spec.duration_ms,
            ramp_up_ms: test.spec.ramp_up_ms,
            timeout_ms: test.spec.timeout_ms,
            start_timeout_ms: ms(self.config.start_timeout),
            pod_concurrency: self.config.limits.pod_concurrency,
            max_consecutive_refusals: test.spec.max_consecutive_refusals,
            stop: test.stop,
        }
    }

    fn with_state<T>(&self, uid: &str, f: impl FnOnce(&mut RunState) -> T) -> T {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(state.entry(uid.to_string()).or_default())
    }

    /// Applies `status` unless the cluster holds it already.
    async fn set_status(&self, test: &Test, status: Value) {
        if test.status == status {
            return;
        }
        let call = self
            .cluster
            .apply_status(&test.namespace, &test.name, &status);
        let result = tokio::time::timeout(API_TIMEOUT, call)
            .await
            .unwrap_or_else(|_| Err("no answer in time".to_string()));
        if let Err(error) = result {
            tracing::warn!(
                namespace = test.namespace,
                name = test.name,
                error,
                "load test status not applied"
            );
        }
    }

    /// A run that ends in `Pending`: one that was admitted already (its Job was refused, or the
    /// view of this replica is stale) is ended in the store with its Job deleted; any other
    /// has nothing but its status.
    async fn terminate(&self, test: &Test, phase: &str, reason: &str, message: &str, now_ms: u64) {
        match self
            .store
            .load_active(&test.namespace, &test.deployment, &test.uid)
            .await
        {
            Ok(Some(_)) => return self.end(test, phase, reason, message, now_ms, true).await,
            Ok(None) => {}
            Err(_) => {
                self.outage(test, "valkey", "load test end deferred");
                return;
            }
        }
        self.status_only(test, phase, reason, message, now_ms).await;
    }

    /// Logs (WARN, `message`) the first pass of an outage of `reason` that keeps a run from going
    /// on; the next passes retry without a line, until [`Reconciler::progressed`]. Each reason
    /// has its own state: a change of reason during an outage logs the new one.
    fn outage(&self, test: &Test, reason: &'static str, message: &str) {
        let first = self.with_state(&test.uid, |s| s.waiting.insert(reason));
        if first {
            tracing::warn!(
                namespace = test.namespace,
                name = test.name,
                reason,
                "{message}"
            );
        }
    }

    /// The run got past what it waited for: the next outage logs again.
    fn progressed(&self, test: &Test) {
        self.with_state(&test.uid, |s| s.waiting.clear());
    }

    /// The outage of `reason` is over: it logs again if it comes back.
    fn recovered(&self, test: &Test, reason: &'static str) {
        self.with_state(&test.uid, |s| s.waiting.remove(reason));
    }

    /// The final status of a run the store holds no state for.
    async fn status_only(
        &self,
        test: &Test,
        phase: &str,
        reason: &str,
        message: &str,
        now_ms: u64,
    ) {
        let mut status = status_of(phase, reason, message);
        status["endTime"] = json!(rfc3339(now_ms));
        if let Some(skipped) = test.status.get("skipped") {
            status["skipped"] = skipped.clone();
        }
        self.set_status(test, status).await;
        self.count(phase, reason);
    }

    async fn fail(&self, test: &Test, reason: &str, message: &str, now_ms: u64) {
        self.terminate(test, "Failed", reason, message, now_ms)
            .await;
    }

    fn count(&self, phase: &str, reason: &str) {
        self.metrics
            .runs
            .get_or_create(&vec![
                ("phase".to_string(), phase.to_string()),
                ("reason".to_string(), reason.to_string()),
            ])
            .inc();
    }

    async fn pending(&self, test: &Test, rank: usize, now_ms: u64) {
        let cfg = &self.config;
        if cfg.max_runs == 0 {
            return self
                .fail(
                    test,
                    "Disabled",
                    "load tests are disabled (MIMIC_LOAD_MAX_RUNS=0)",
                    now_ms,
                )
                .await;
        }
        if test
            .spec
            .model_raw
            .as_deref()
            .is_some_and(|m| LoadModel::parse(m).is_none())
        {
            return self
                .fail(test, "Invalid", "spec.model must be open or closed", now_ms)
                .await;
        }
        let params = Params {
            model: test.spec.model,
            concurrency: test.spec.concurrency,
            rate: test.spec.rate,
            duration_ms: test.spec.duration_ms,
            ramp_up_ms: test.spec.ramp_up_ms,
            timeout_ms: test.spec.timeout_ms,
            max_refusal_percent: test.spec.max_refusal_percent,
            max_error_percent: test.spec.max_error_percent,
            max_approximate_percent: test.spec.max_approximate_percent,
            max_fallback_percent: test.spec.max_fallback_percent,
            max_consecutive_refusals: test.spec.max_consecutive_refusals,
        };
        if let Err(invalid) = validate(&params, &cfg.limits) {
            return self.fail(test, "Invalid", &invalid.message, now_ms).await;
        }
        if let Err((_field, message)) = validate_isolation(
            test.spec.isolation_mode_raw.as_deref(),
            &test.spec.allowed_passthrough_raw,
        ) {
            return self.fail(test, "Invalid", &message, now_ms).await;
        }
        if test.stop {
            let message = "stopped before it started";
            return self
                .terminate(test, "Aborted", "Stopped", message, now_ms)
                .await;
        }
        if rank >= cfg.max_pending {
            let message = "too many Pending runs in the namespace (MIMIC_LOAD_MAX_PENDING)";
            return self.fail(test, "TooManyPending", message, now_ms).await;
        }
        if test.spec.isolation.mode == IsolationMode::Strict {
            let effective = self.workloads.effective(&test.namespace, &test.deployment);
            let active_mirrors = self
                .mirrors
                .as_ref()
                .map(|m| m.active_mirrors(&test.namespace))
                .unwrap_or_default();
            // Pass mock: true during preflight so non-mock deployments still wait in WaitingForMock
            // unless an egress violation is already present.
            let violations = check_isolation(
                &test.spec.isolation,
                &IsolationInput {
                    mock: true,
                    tcp: effective.tcp,
                    passthrough: &effective.passthrough,
                    active_mirrors: &active_mirrors,
                },
            );
            if !violations.is_empty() {
                return self
                    .fail(
                        test,
                        "IsolationViolation",
                        &format_violations(&violations),
                        now_ms,
                    )
                    .await;
            }
        }
        let (waiting, failed, message) = if !self.slices.is_synced() {
            (
                "WaitingForTargets",
                "NoTargets",
                "waiting for the EndpointSlice cache",
            )
        } else {
            let targets = self.slices.targets(&test.namespace, &test.deployment);
            let pulls = match self.store.pulls(&test.namespace, &test.deployment).await {
                Ok(pulls) => pulls,
                Err(ReadError::Unavailable) => {
                    return self.outage(test, "valkey", "load test admission waiting");
                }
                Err(_) => BTreeMap::new(),
            };
            let mode = self
                .workloads
                .effective(&test.namespace, &test.deployment)
                .mode();
            match gate::gate(mode, &targets, &pulls, now_ms, ms(cfg.pod_window)) {
                Gate::Open => return self.admit(test, targets.len(), now_ms).await,
                Gate::WaitingForMock => (
                    "WaitingForMock",
                    "NotMock",
                    if mode == Mode::Mock {
                        "waiting for every target pod to pull the mock mode"
                    } else {
                        "waiting for the deployment to be in mock mode"
                    },
                ),
                Gate::WaitingForTargets => (
                    "WaitingForTargets",
                    "NoTargets",
                    "waiting for a ready pod behind a Service",
                ),
            }
        };
        self.progressed(test);
        if now_ms.saturating_sub(test.created_ms) >= ms(cfg.start_timeout) {
            self.fail(test, failed, message, now_ms).await;
        } else {
            self.set_status(test, status_of("Pending", waiting, message))
                .await;
        }
    }

    async fn admit(&self, test: &Test, targets: usize, now_ms: u64) {
        let cfg = &self.config;
        let (ns, dep) = (&test.namespace, &test.deployment);
        let cached = self.with_state(&test.uid, |s| s.built.clone());
        let built = match cached {
            Some(built) => built,
            None => {
                let stored = match self.store.stored_report(ns, dep, Half::Inbound).await {
                    Ok(stored) => stored,
                    Err(ReadError::Unavailable) => {
                        return self.outage(test, "valkey", "load test admission waiting");
                    }
                    Err(ReadError::NotFound) => {
                        return self
                            .fail(
                                test,
                                "NoReport",
                                "no stored report for the deployment",
                                now_ms,
                            )
                            .await;
                    }
                    Err(_) => {
                        return self
                            .fail(test, "NoReport", "the stored report is unreadable", now_ms)
                            .await;
                    }
                };
                let spec = plan::Spec {
                    include: test.spec.include.clone(),
                    exclude: test.spec.exclude.clone(),
                    credentials: test.spec.credentials.clone(),
                    max_endpoints: cfg.max_endpoints,
                    max_plan: cfg.max_plan,
                };
                let built = tokio::task::spawn_blocking(move || {
                    let report = stored.parse()?;
                    let planned = plan::plan(&report, &spec);
                    let json = planned.plan.to_json().ok()?;
                    let ports: Vec<u16> = planned.plan.endpoints.iter().map(|e| e.port).collect();
                    let skipped = planned
                        .skipped
                        .into_iter()
                        .map(|(reason, count)| (reason.to_string(), count))
                        .collect();
                    let coverage = json!({
                        "totalExchanges": planned.coverage.total_exchanges,
                        "coveredExchanges": planned.coverage.covered_exchanges,
                        "skippedExchanges": planned.coverage.skipped_exchanges,
                        "coveragePermille": planned.coverage.coverage_permille,
                        "coveragePercent": planned.coverage.coverage_percent,
                        "skippedByReason": planned.coverage.skipped_by_reason,
                    });
                    Some(Built {
                        json,
                        ports,
                        skipped,
                        coverage,
                    })
                })
                .await
                .ok()
                .flatten();
                let Some(built) = built else {
                    return self
                        .fail(test, "NoReport", "the stored report is unreadable", now_ms)
                        .await;
                };
                let built = Arc::new(built);
                self.with_state(&test.uid, |s| s.built = Some(built.clone()));
                built
            }
        };
        let (plan_json, ports) = (&built.json, &built.ports);
        let skipped: BTreeMap<&str, u64> = built
            .skipped
            .iter()
            .map(|(reason, count)| (reason.as_str(), *count))
            .collect();
        if ports.is_empty() {
            self.progressed(test);
            let mut status = status_of(
                "Failed",
                "NoEndpoints",
                "no endpoint of the report can be loaded",
            );
            status["skipped"] = json!(skipped);
            status["coverage"] = built.coverage.clone();
            status["endTime"] = json!(rfc3339(now_ms));
            self.set_status(test, status).await;
            self.count("Failed", "NoEndpoints");
            return;
        }
        // Without the seed or the webhook CA the run waits: neither is a reason to fail it.
        let (Some(seed), Some(ca)) = (self.seed.get(), self.cert.ca_pem()) else {
            let missing = if self.seed.get().is_none() {
                "seed"
            } else {
                "ca"
            };
            return self.outage(test, missing, "load test admission waiting");
        };
        let Ok(root) = crate::tls_ca::derive_root(&seed, ns, dep) else {
            tracing::error!(
                namespace = ns.as_str(),
                deployment = dep.as_str(),
                "load ticket root not derived"
            );
            return;
        };
        let deadline_s =
            test.spec.duration_ms.div_ceil(1000) + ms(cfg.start_timeout).div_ceil(1000) + 60;
        let deadline_ms = now_ms + deadline_s * 1000;
        let payload = Payload {
            deployment: dep.clone(),
            exp: deadline_ms / 1000,
            namespace: ns.clone(),
            uid: test.uid.clone(),
        };
        let ticket = ticket::issue(&payload, |input| root.sign(input));
        let workers = pods(test.spec.concurrency, cfg.limits.pod_concurrency);
        let resolved_rate = self.resolved_rate(test);
        let spec_json = json!({
            "name": test.name, "deployment": dep, "concurrency": test.spec.concurrency,
            "model": test.spec.model.as_str(),
            "rate": resolved_rate, "durationMs": test.spec.duration_ms,
            "rampUpMs": test.spec.ramp_up_ms, "timeoutMs": test.spec.timeout_ms,
            "maxConsecutiveRefusals": test.spec.max_consecutive_refusals,
        })
        .to_string();
        let admitted = self
            .store
            .load_admit(&Admit {
                namespace: ns,
                deployment: dep,
                uid: &test.uid,
                spec: &spec_json,
                plan: plan_json,
                ticket: &ticket,
                now_ms,
                deadline_ms,
                reserve: built.json.len() as u64 + workers * POST_RESERVE + MAX_SUMMARY as u64,
                limits: AdmitLimits {
                    max_runs: cfg.max_runs,
                    max_namespace_runs: cfg.max_namespace_runs,
                    budget: cfg.store_budget,
                },
            })
            .await;
        if admitted != Err(AdmitError::Unavailable) {
            self.progressed(test);
            self.with_state(&test.uid, |s| s.built = None);
        }
        let (reason, message) = match admitted {
            Ok(()) => {
                return self
                    .start(test, ports, targets, &skipped, &built.coverage, &ca, now_ms)
                    .await;
            }
            Err(AdmitError::Unavailable) => {
                return self.outage(test, "valkey", "load test admission waiting");
            }
            Err(AdmitError::Busy) => ("Busy", "the deployment has an active run"),
            Err(AdmitError::NamespaceBusy) => (
                "NamespaceBusy",
                "the namespace has too many active runs (MIMIC_LOAD_MAX_NAMESPACE_RUNS)",
            ),
            Err(AdmitError::ClusterBusy) => (
                "ClusterBusy",
                "the cluster has too many active runs (MIMIC_LOAD_MAX_RUNS)",
            ),
            Err(AdmitError::StoreFull) => (
                "StoreFull",
                "the run does not fit the load store budget (MIMIC_LOAD_STORE_BUDGET)",
            ),
            Err(AdmitError::Name) => (
                "Invalid",
                "the namespace, deployment or uid is not a valid name",
            ),
        };
        self.fail(test, reason, message, now_ms).await;
    }

    /// Creates the NetworkPolicy and the Job of an admitted run (both idempotent).
    #[allow(clippy::too_many_arguments)]
    async fn start(
        &self,
        test: &Test,
        ports: &[u16],
        targets: usize,
        skipped: &BTreeMap<&str, u64>,
        coverage: &Value,
        ca: &str,
        now_ms: u64,
    ) {
        let cfg = &self.config;
        let ns = &test.namespace;
        let created = async {
            if let Some(network) = &cfg.network {
                let policy = network_policy(&PolicyInput {
                    namespace: ns,
                    name: &test.name,
                    uid: &test.uid,
                    deployment: &test.deployment,
                    ports,
                    controller_namespace: &cfg.controller_namespace,
                    controller_labels: &network.controller_labels,
                    controller_port: cfg.controller_port,
                    dns_namespace: &network.dns_namespace,
                    dns_labels: &network.dns_labels,
                    metrics_from: &network.metrics_from,
                });
                self.create(ns, Kind::NetworkPolicy, &policy).await?;
            }
            let object = job(&JobInput {
                namespace: ns,
                name: &test.name,
                uid: &test.uid,
                deployment: &test.deployment,
                concurrency: test.spec.concurrency,
                duration_ms: test.spec.duration_ms,
                pod_concurrency: cfg.limits.pod_concurrency,
                start_timeout_ms: ms(cfg.start_timeout),
                report_interval_ms: REPORT_INTERVAL_MS,
                max_plan: cfg.max_plan,
                image: &cfg.image,
                resources: &cfg.resources,
                controller_url: &cfg.controller_url,
                controller_ca: ca,
                secret_name: test.spec.secret_name.as_deref(),
            });
            self.create(ns, Kind::Job, &object).await
        }
        .await;
        match created {
            Ok(new) => {
                let mut status = status_of("Running", "", "");
                status["startTime"] = json!(rfc3339(now_ms));
                status["targets"] = json!(targets);
                status["pods"] = json!(0);
                status["skipped"] = json!(skipped);
                status["coverage"] = coverage.clone();
                self.with_state(&test.uid, |s| s.start_ms = Some(now_ms));
                self.set_status(test, status).await;
                if new {
                    tracing::info!(
                        namespace = ns.as_str(),
                        name = test.name,
                        deployment = test.deployment,
                        uid = test.uid,
                        concurrency = test.spec.concurrency,
                        model = test.spec.model.as_str(),
                        rate = self.resolved_rate(test).unwrap_or(0),
                        duration_ms = test.spec.duration_ms,
                        targets,
                        "load test started"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    namespace = ns.as_str(),
                    name = test.name,
                    error,
                    "load test Job not created"
                );
                // The run holds a slot: do not keep it for ever behind a refused Job.
                if now_ms.saturating_sub(test.created_ms) >= ms(cfg.start_timeout) {
                    self.end(
                        test,
                        "Failed",
                        "JobFailed",
                        "the Job could not be created",
                        now_ms,
                        true,
                    )
                    .await;
                }
            }
        }
    }

    async fn create(&self, ns: &str, kind: Kind, object: &Value) -> Result<bool, String> {
        tokio::time::timeout(API_TIMEOUT, self.cluster.create(ns, kind, object))
            .await
            .unwrap_or_else(|_| Err("no answer in time".to_string()))
    }

    async fn delete_objects(&self, test: &Test) {
        let name = job_name(&test.uid);
        let mut kinds = vec![Kind::Job];
        if self.config.network.is_some() {
            kinds.push(Kind::NetworkPolicy);
        }
        for kind in kinds {
            let call = self.cluster.delete(&test.namespace, kind, &name);
            let result = tokio::time::timeout(API_TIMEOUT, call)
                .await
                .unwrap_or_else(|_| Err("no answer in time".to_string()));
            if let Err(error) = result {
                tracing::warn!(
                    namespace = test.namespace,
                    name = test.name,
                    error,
                    "load test object not deleted"
                );
            }
        }
    }

    async fn running(&self, test: &Test, now_ms: u64) {
        let (ns, dep, uid) = (&test.namespace, &test.deployment, &test.uid);
        match self.store.load_active(ns, dep, uid).await {
            Ok(Some(_)) => {}
            Ok(None) => return self.recover(test, now_ms).await,
            Err(_) => return,
        }
        if test.stop {
            return self
                .end(
                    test,
                    "Aborted",
                    "Stopped",
                    "stopped by spec.stop",
                    now_ms,
                    true,
                )
                .await;
        }
        let effective = self.workloads.effective(ns, dep);
        if !effective.mock {
            let message = "the deployment left mock mode";
            return self
                .end(test, "Aborted", "ModeLeft", message, now_ms, true)
                .await;
        }
        if test.spec.isolation.mode == IsolationMode::Strict {
            let active_mirrors = self
                .mirrors
                .as_ref()
                .map(|m| m.active_mirrors(ns))
                .unwrap_or_default();
            let violations = check_isolation(
                &test.spec.isolation,
                &IsolationInput {
                    mock: effective.mock,
                    tcp: effective.tcp,
                    passthrough: &effective.passthrough,
                    active_mirrors: &active_mirrors,
                },
            );
            if !violations.is_empty() {
                return self
                    .end(
                        test,
                        "Aborted",
                        "IsolationViolation",
                        &format_violations(&violations),
                        now_ms,
                        true,
                    )
                    .await;
            }
        }
        let Some(posts) = self.posts_of(test, now_ms).await else {
            return;
        };
        let workers = pods(test.spec.concurrency, self.config.limits.pod_concurrency);
        if let Some((phase, reason, message, cleanup)) = final_verdict(&posts, workers) {
            return self
                .end(test, phase, reason, message, now_ms, cleanup)
                .await;
        }
        let due = self.with_state(uid, |s| {
            let due = s
                .last_job_check_ms
                .is_none_or(|at| now_ms.saturating_sub(at) >= JOB_CHECK_MS);
            if due {
                s.last_job_check_ms = Some(now_ms);
            }
            due
        });
        if due {
            let job = job_name(uid);
            let call = self.cluster.job_state(ns, &job);
            match tokio::time::timeout(API_TIMEOUT, call).await {
                Ok(Ok(JobState::Failed)) => {
                    return self
                        .job_lost(test, workers, "the generator Job failed", now_ms)
                        .await;
                }
                Ok(Ok(JobState::Gone)) => {
                    return self
                        .job_lost(test, workers, "the generator Job is gone", now_ms)
                        .await;
                }
                Ok(Ok(JobState::Complete)) => {
                    // The posts above may be older than the last final post (it can land
                    // after the read): read them again before deciding that a worker never
                    // reported.
                    let Some(posts) = self.read_posts(test, now_ms).await else {
                        self.with_state(uid, |s| s.last_job_check_ms = None);
                        return;
                    };
                    let (phase, reason, message, cleanup) = final_verdict(&posts, workers)
                        .unwrap_or((
                            "Failed",
                            "NoReport",
                            "the generator Job completed without every final report",
                            false,
                        ));
                    return self
                        .end(test, phase, reason, message, now_ms, cleanup)
                        .await;
                }
                _ => {}
            }
        }
        let interval = ms(self.config.status_interval);
        let report = self.with_state(uid, |s| {
            let due = s
                .last_status_ms
                .is_none_or(|at| now_ms.saturating_sub(at) >= interval);
            if due {
                s.last_status_ms = Some(now_ms);
            }
            due
        });
        if !report {
            return;
        }
        let Some(plan) = self.plan_of(test).await else {
            return;
        };
        let start = self.start_of(test, now_ms).await;
        let results: Vec<PodResults> = posts.values().map(|p| p.results.clone()).collect();
        let summary = summary(&plan, &results, now_ms.saturating_sub(start));
        let mut status = test.status.clone();
        status["phase"] = json!("Running");
        status["pods"] = json!(posts.len());
        status["targets"] = json!(self.slices.targets(ns, dep).len());
        status["results"] = serde_json::from_str(&summary_json(&summary)).unwrap_or(Value::Null);
        self.set_status(test, status).await;
    }

    /// The Job failed or is gone. A generator that met a mode refusal exits 1, so the mode watch
    /// event and the final post may be newer than this pass: look again before `JobFailed`.
    async fn job_lost(&self, test: &Test, workers: u64, message: &str, now_ms: u64) {
        let (ns, dep, uid) = (&test.namespace, &test.deployment, &test.uid);
        let Some(posts) = self.read_posts(test, now_ms).await else {
            self.with_state(uid, |s| s.last_job_check_ms = None);
            return;
        };
        // The mode last: no await separates this read from the decision.
        if !self.workloads.effective(ns, dep).mock {
            let message = "the deployment left mock mode";
            return self
                .end(test, "Aborted", "ModeLeft", message, now_ms, true)
                .await;
        }
        match final_verdict(&posts, workers) {
            Some((phase, reason, message, cleanup)) if phase != "Succeeded" => {
                self.end(test, phase, reason, message, now_ms, cleanup)
                    .await
            }
            _ => {
                self.end(test, "Failed", "JobFailed", message, now_ms, false)
                    .await
            }
        }
    }

    /// The pods' results: read again after a wait that doubles (from 1 s to
    /// [`POSTS_MAX_WAIT_MS`]) while a read finds them unchanged, and none at all while it lasts.
    async fn posts_of(&self, test: &Test, now_ms: u64) -> Option<BTreeMap<String, StoredPost>> {
        let held = self.with_state(&test.uid, |s| {
            s.posts
                .as_ref()
                .filter(|p| now_ms.saturating_sub(p.at_ms) < p.wait_ms)
                .map(|p| p.posts.clone())
        });
        if held.is_some() {
            return held;
        }
        self.read_posts(test, now_ms).await
    }

    /// Reads the pods' results now and sets the wait before the next read; a failed read is
    /// logged once per outage.
    async fn read_posts(&self, test: &Test, now_ms: u64) -> Option<BTreeMap<String, StoredPost>> {
        let read = self
            .store
            .load_posts(&test.namespace, &test.deployment, &test.uid)
            .await;
        let Ok(posts) = read else {
            self.outage(test, "posts", "load test posts unreadable");
            return None;
        };
        self.recovered(test, "posts");
        self.with_state(&test.uid, |s| {
            let wait_ms = match &s.posts {
                Some(last) if last.posts == posts => match last.wait_ms {
                    0 => 1_000,
                    wait => (wait * 2).min(POSTS_MAX_WAIT_MS),
                },
                _ => 0,
            };
            s.posts = Some(PostsRead {
                at_ms: now_ms,
                wait_ms,
                posts: posts.clone(),
            });
        });
        Some(posts)
    }

    async fn plan_of(&self, test: &Test) -> Option<Arc<Plan>> {
        if let Some(plan) = self.with_state(&test.uid, |s| s.plan.clone()) {
            return Some(plan);
        }
        let run = self
            .store
            .load_run(&test.namespace, &test.deployment, &test.uid)
            .await
            .ok()??;
        let plan = Arc::new(Plan::from_json(&run.plan, self.config.max_plan).ok()?);
        self.with_state(&test.uid, |s| s.plan = Some(plan.clone()));
        Some(plan)
    }

    async fn start_of(&self, test: &Test, now_ms: u64) -> u64 {
        if let Some(start) = self.with_state(&test.uid, |s| s.start_ms) {
            return start;
        }
        let stored = self
            .store
            .load_fields(&test.namespace, &test.deployment, &test.uid)
            .await
            .ok()
            .and_then(|f| f.get("start")?.parse::<u64>().ok())
            .unwrap_or(now_ms);
        self.with_state(&test.uid, |s| s.start_ms = Some(stored));
        stored
    }

    /// Ends a run: stops its generators and removes its Job (`cleanup`), keeps the results as
    /// the summary, releases the slot, applies the final status.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn end(
        &self,
        test: &Test,
        phase: &str,
        reason: &str,
        message: &str,
        now_ms: u64,
        cleanup: bool,
    ) {
        debug_assert!(
            super::results::REASONS.contains(&reason),
            "a reason that the series of the runs do not know"
        );
        let (ns, dep, uid) = (&test.namespace, &test.deployment, &test.uid);
        if cleanup {
            // The flag first: a generator that polls before its pod is gone stops.
            if self.store.load_stop(ns, dep, uid).await.is_err() {
                tracing::warn!(
                    namespace = ns.as_str(),
                    name = test.name,
                    "load test stop flag not set"
                );
            }
            self.delete_objects(test).await;
        }
        let posts = self
            .store
            .load_posts(ns, dep, uid)
            .await
            .unwrap_or_default();
        let plan = self.plan_of(test).await.unwrap_or_default();
        let start = self.start_of(test, now_ms).await;
        let results: Vec<PodResults> = posts.values().map(|p| p.results.clone()).collect();
        let summary: Summary = summary(&plan, &results, now_ms.saturating_sub(start));
        let thresholds = mimic_core::load::summary::Thresholds {
            max_refusal_percent: test
                .spec
                .max_refusal_percent
                .and_then(|v| u8::try_from(v).ok()),
            max_error_percent: test
                .spec
                .max_error_percent
                .and_then(|v| u8::try_from(v).ok()),
        };
        let (phase, reason, message) = if phase == "Succeeded"
            && reason == "Completed"
            && let Some(breach) = thresholds.check(&summary.total)
        {
            ("Failed", "ThresholdExceeded", breach.message())
        } else if phase == "Succeeded"
            && reason == "Completed"
            && (test.spec.max_approximate_percent.is_some()
                || test.spec.max_fallback_percent.is_some())
        {
            let pods = self
                .store
                .match_breakdown(ns, dep)
                .await
                .unwrap_or_default();
            let (merged, _truncated) = mimic_core::mock::merge_pod_breakdowns(pods);
            let match_thresholds = mimic_core::mock::MatchThresholds {
                max_approximate_permille: test
                    .spec
                    .max_approximate_percent
                    .and_then(|p| u16::try_from(p).ok())
                    .map(|p| p.saturating_mul(10)),
                max_fallback_permille: test
                    .spec
                    .max_fallback_percent
                    .and_then(|p| u16::try_from(p).ok())
                    .map(|p| p.saturating_mul(10)),
                max_miss_permille: None,
            };
            match mimic_core::mock::evaluate_match_breakdown(merged, match_thresholds) {
                Ok(report) if !report.passed => {
                    let first = report.violations.first();
                    let msg = match first {
                        Some(v) if v.metric == "approximate" => format!(
                            "spec.thresholds.maxApproximatePercent exceeded: {} permille > {} permille",
                            v.observed_permille, v.limit_permille
                        ),
                        Some(v) if v.metric == "fallback" => format!(
                            "spec.thresholds.maxFallbackPercent exceeded: {} permille > {} permille",
                            v.observed_permille, v.limit_permille
                        ),
                        Some(v) => format!(
                            "match breakdown threshold {} exceeded: {} permille > {} permille",
                            v.metric, v.observed_permille, v.limit_permille
                        ),
                        None => "match breakdown threshold exceeded".to_string(),
                    };
                    ("Failed", "ThresholdExceeded", msg)
                }
                _ => (phase, reason, message.to_string()),
            }
        } else {
            (phase, reason, message.to_string())
        };
        let message = message.as_str();
        let text = summary_json(&summary);
        let ended = Ended {
            phase,
            reason,
            summary: &text,
            end_ms: now_ms,
        };
        match self.store.load_end(ns, dep, uid, &ended).await {
            Ok(true) => {
                self.count(phase, reason);
                let errors: u64 = summary.total.errors.values().sum();
                tracing::info!(
                    namespace = ns.as_str(),
                    name = test.name,
                    deployment = dep.as_str(),
                    uid = uid.as_str(),
                    phase,
                    reason,
                    requests = summary.total.requests,
                    errors,
                    "load test ended"
                );
            }
            // Another replica ended it first: its phase, reason and summary are the stored ones.
            Ok(false) => return self.recover(test, now_ms).await,
            Err(_) => return,
        }
        let mut status = status_of(phase, reason, message);
        status["startTime"] = test.status.get("startTime").cloned().unwrap_or(Value::Null);
        status["endTime"] = json!(rfc3339(now_ms));
        status["pods"] = json!(posts.len());
        for field in ["targets", "skipped", "coverage"] {
            if let Some(value) = test.status.get(field) {
                status[field] = value.clone();
            }
        }
        status["results"] = serde_json::from_str(&text).unwrap_or(Value::Null);
        self.set_status(test, status).await;
        self.with_state(uid, |s| *s = RunState::default());
    }

    /// The run ended elsewhere (or its status apply failed): the status follows the store.
    async fn recover(&self, test: &Test, now_ms: u64) {
        let fields = match self
            .store
            .load_fields(&test.namespace, &test.deployment, &test.uid)
            .await
        {
            Ok(fields) => fields,
            Err(_) => return,
        };
        let (Some(phase), Some(reason)) = (fields.get("phase"), fields.get("reason")) else {
            return self
                .status_only(test, "Failed", "JobFailed", "the run state is gone", now_ms)
                .await;
        };
        let end_ms = fields
            .get("end")
            .and_then(|e| e.parse().ok())
            .unwrap_or(now_ms);
        let mut status = status_of(phase, reason, "");
        status["startTime"] = test.status.get("startTime").cloned().unwrap_or(Value::Null);
        status["endTime"] = json!(rfc3339(end_ms));
        for field in ["targets", "skipped", "coverage"] {
            if let Some(value) = test.status.get(field) {
                status[field] = value.clone();
            }
        }
        // The pods that posted come from the stored run: the status of this replica may be
        // older than the final one the winner applied.
        if let Some(pods) = fields.get("pods").and_then(|p| p.parse::<u64>().ok()) {
            status["pods"] = json!(pods);
        } else if let Some(pods) = test.status.get("pods") {
            status["pods"] = pods.clone();
        }
        status["results"] = fields
            .get("summary")
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        self.set_status(test, status).await;
    }

    /// Replaces the cache by a fresh listing. Objects deleted while the watch was down are not
    /// in it.
    pub async fn resync(&self, listing: Vec<Test>) {
        let listed: std::collections::BTreeSet<_> = listing
            .iter()
            .map(|t| (t.namespace.clone(), t.name.clone()))
            .collect();
        for (namespace, name) in self.tests.keys() {
            if listed.contains(&(namespace.clone(), name.clone())) {
                continue;
            }
            if let Some(gone) = self.tests.remove(&namespace, &name) {
                self.deleted(&gone).await;
            }
        }
        // Recreated under the same name while the watch was down: the old uid's run ends.
        for new in &listing {
            if let Some(old) = self
                .tests
                .get(&new.namespace, &new.name)
                .filter(|t| t.uid != new.uid)
            {
                self.deleted(&old).await;
            }
        }
        for test in listing {
            self.tests.apply(test);
        }
    }

    /// A `MimicLoadTest` was added or changed.
    /// One whose name a held object has with another uid (the Delete event was missed) ends the
    /// old uid's run first, as [`Reconciler::resync`] does.
    pub async fn applied(&self, test: Test) {
        let held = self
            .tests
            .get(&test.namespace, &test.name)
            .filter(|t| t.uid != test.uid);
        if let Some(old) = held {
            self.deleted(&old).await;
        }
        self.tests.apply(test);
    }

    /// A `MimicLoadTest` was deleted: the Job goes (also by owner reference) and the slot is
    /// released.
    pub async fn deleted(&self, test: &Test) {
        self.runs.remove(&test.namespace, &test.name);
        self.with_state(&test.uid, |s| *s = RunState::default());
        if test.ended() {
            return;
        }
        let _ = self
            .store
            .load_stop(&test.namespace, &test.deployment, &test.uid)
            .await;
        self.delete_objects(test).await;
        let ended = Ended {
            phase: "Aborted",
            reason: "Stopped",
            summary: "{}",
            end_ms: clock_ms(),
        };
        let _ = self
            .store
            .load_end(&test.namespace, &test.deployment, &test.uid, &ended)
            .await;
    }
}
