//! The view state held in memory by the gateway role (spec §7.10, `GW-52`): view +
//! selection table, generation regression protection, view age/staleness, and pull metrics.
//! Never written to disk.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use mimic_core::gateway::table::GatewayTable;
use mimic_core::gateway::view::GatewayView;
use mimic_core::mesh::view::{ServiceView, generations_regress};
use mimic_runtime::metrics::Metrics;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Unit;

use super::certs::CertStore;
use super::config::GatewayConfig;
use crate::exchange::Refusals;
use crate::listener::{Direction, DirectionLabel, TunnelMetrics};
use crate::mesh::{MeshEnv, ResultLabel, Router, lock};
use crate::red::{DEFAULT_MAX_AUTHORITIES, ProxyMetrics};

/// A validated view paired with its pre-built selection table.
pub(crate) struct Installed {
    pub(crate) view: Arc<GatewayView>,
    pub(crate) table: Arc<GatewayTable>,
}

struct Held {
    view: Arc<GatewayView>,
    etag: String,
}

struct Contact {
    at: Option<Instant>,
    stale_warned: bool,
}

struct Inner {
    controller: bool,
    https_ports: BTreeSet<u16>,
    stale_after: Duration,
    env: MeshEnv,
    proxy: ProxyMetrics,
    refusals: Refusals,
    active_fam: Family<DirectionLabel, Gauge>,
    errors_fam: Family<DirectionLabel, Counter>,
    active_gauge: Gauge,
    accept_errors: Counter,
    connections: Family<ResultLabel, Counter>,
    tls_handshakes: Family<ResultLabel, Counter>,
    certs: CertStore,
    installed: RwLock<Option<Arc<Installed>>>,
    held: Mutex<Option<Held>>,
    contact: Mutex<Contact>,
    seen: AtomicBool,
    pulls: Family<ResultLabel, Counter>,
    age: Gauge,
    services: Gauge,
    endpoints: Gauge,
}

/// Shared view state for the gateway role.
#[derive(Clone)]
pub struct GatewayState(Arc<Inner>);

impl GatewayState {
    pub fn new(config: &GatewayConfig) -> GatewayState {
        let env = MeshEnv::new(
            Router::new_gateway(config),
            config.retry_buffer_total,
            config.retry_buffer,
        );
        let (active_fam, errors_fam) = TunnelMetrics::gateway_families();
        let (active_gauge, accept_errors) =
            TunnelMetrics::gateway_handles(&active_fam, &errors_fam);
        GatewayState(Arc::new(Inner {
            controller: config.controller.is_some(),
            https_ports: config.https_ports.clone(),
            stale_after: config.stale_after,
            env,
            proxy: ProxyMetrics::new(DEFAULT_MAX_AUTHORITIES),
            refusals: Refusals::default(),
            active_fam,
            errors_fam,
            active_gauge,
            accept_errors,
            connections: Family::default(),
            tls_handshakes: Family::default(),
            certs: CertStore::new(config),
            installed: RwLock::new(None),
            held: Mutex::new(None),
            contact: Mutex::new(Contact {
                at: None,
                stale_warned: false,
            }),
            seen: AtomicBool::new(false),
            pulls: Family::default(),
            age: Gauge::default(),
            services: Gauge::default(),
            endpoints: Gauge::default(),
        }))
    }

    pub fn register(&self, metrics: &mut Metrics) {
        for result in ["ok", "not_modified", "older", "invalid", "error"] {
            let _ = self.0.pulls.get_or_create(&ResultLabel { result });
        }
        let registry = metrics.registry_mut();
        registry.register(
            "mesh_view_pulls",
            "Mesh view requests of the sidecar, by result",
            self.0.pulls.clone(),
        );
        registry.register_with_unit(
            "mesh_view_age",
            "Time since the last 200 or 304 of the mesh view, 0 without a view",
            Unit::Seconds,
            self.0.age.clone(),
        );
        registry.register(
            "mesh_view_services",
            "Services in the mesh view held by the sidecar",
            self.0.services.clone(),
        );
        registry.register(
            "mesh_view_endpoints",
            "Endpoints in the mesh view held by the sidecar",
            self.0.endpoints.clone(),
        );
        self.0.env.register_metrics(metrics);
        self.0.proxy.register_existing(metrics);
        TunnelMetrics::register_conn_metrics_existing(
            metrics,
            &self.0.errors_fam,
            &self.0.active_fam,
            &[Direction::Gateway],
        );
        self.0.certs.register(metrics);
        for result in ["accepted", "refused"] {
            let _ = self.0.connections.get_or_create(&ResultLabel { result });
        }
        metrics.registry_mut().register(
            "gateway_connections",
            "TCP connections of gateway listeners, by result",
            self.0.connections.clone(),
        );
        for result in ["ok", "no_certificate", "failed"] {
            let _ = self.0.tls_handshakes.get_or_create(&ResultLabel { result });
        }
        metrics.registry_mut().register(
            "gateway_tls_handshakes",
            "TLS handshakes of gateway HTTPS listeners, by result",
            self.0.tls_handshakes.clone(),
        );
    }

    pub(crate) fn connection(&self, result: &'static str) {
        self.0
            .connections
            .get_or_create(&ResultLabel { result })
            .inc();
    }

    pub(crate) fn tls_handshake(&self, result: &'static str) {
        self.0
            .tls_handshakes
            .get_or_create(&ResultLabel { result })
            .inc();
    }

    pub fn certs(&self) -> &CertStore {
        &self.0.certs
    }

    pub(crate) fn proxy(&self) -> &ProxyMetrics {
        &self.0.proxy
    }

    pub(crate) fn refusals(&self) -> &Refusals {
        &self.0.refusals
    }

    pub(crate) fn active_gauge(&self) -> Gauge {
        self.0.active_gauge.clone()
    }

    pub(crate) fn accept_error(&self) {
        self.0.accept_errors.inc();
    }

    pub(crate) fn env(&self) -> &MeshEnv {
        &self.0.env
    }

    pub(crate) fn stop(&self) {
        self.0.env.stop();
    }

    pub(crate) fn pull(&self, result: &'static str) {
        self.0.pulls.get_or_create(&ResultLabel { result }).inc();
    }

    pub(crate) fn etag(&self) -> Option<String> {
        lock(&self.0.held).as_ref().map(|h| h.etag.clone())
    }

    pub(crate) fn current(&self) -> Option<Arc<Installed>> {
        self.0
            .installed
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn regresses(&self, view: &GatewayView) -> bool {
        let held = lock(&self.0.held);
        let Some(held) = held.as_ref() else {
            return false;
        };
        generations_regress(
            &held.view.generations,
            &view.generations,
            &held.view.services,
            &view.services,
        )
    }

    pub(crate) fn offer(&self, view: Arc<GatewayView>, etag: &str) -> bool {
        if self.regresses(&view) {
            return false;
        }
        let table = Arc::new(GatewayTable::with_https_ports(&view, &self.0.https_ports));
        if !self.0.https_ports.is_empty() {
            let cert_names: BTreeSet<String> = view
                .listeners
                .values()
                .flatten()
                .filter_map(|l| l.certificates.as_ref())
                .flatten()
                .cloned()
                .collect();
            self.0.certs.set_names(cert_names);
        }
        let route_names = view
            .listeners
            .values()
            .flatten()
            .flat_map(|l| l.routes.iter().map(|r| r.name.as_str()));
        self.0
            .env
            .router()
            .apply_services(&view.services, route_names);
        let services = view.services.len();
        let endpoints: usize = view
            .services
            .values()
            .map(ServiceView::endpoint_count)
            .sum();
        *self.0.installed.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(Installed {
            view: view.clone(),
            table,
        }));
        self.0
            .services
            .set(i64::try_from(services).unwrap_or(i64::MAX));
        self.0
            .endpoints
            .set(i64::try_from(endpoints).unwrap_or(i64::MAX));
        *lock(&self.0.held) = Some(Held {
            view,
            etag: etag.to_string(),
        });
        self.0.seen.store(true, Ordering::Release);
        {
            let mut c = lock(&self.0.contact);
            c.at = Some(Instant::now());
            c.stale_warned = false;
        }
        tracing::info!(
            target: "mesh",
            services,
            endpoints,
            etag,
            "mesh view applied"
        );
        true
    }

    pub(crate) fn touch(&self) {
        let mut c = lock(&self.0.contact);
        c.at = Some(Instant::now());
        c.stale_warned = false;
    }

    pub(crate) fn stale(&self) -> bool {
        lock(&self.0.contact)
            .at
            .is_some_and(|at| at.elapsed() >= self.0.stale_after)
    }

    pub(crate) fn ready(&self) -> Result<(), String> {
        if !self.0.controller || self.0.seen.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err("waiting for the gateway view".to_string())
        }
    }

    pub(crate) fn tick(&self) {
        self.0.env.router().metrics.evict(Instant::now());
        self.0.env.router().sweep();
        let (age, warn) = {
            let mut c = lock(&self.0.contact);
            let Some(at) = c.at else {
                return;
            };
            let age = at.elapsed();
            let warn = age >= self.0.stale_after && !std::mem::replace(&mut c.stale_warned, true);
            (age, warn)
        };
        self.0
            .age
            .set(i64::try_from(age.as_secs()).unwrap_or(i64::MAX));
        if warn {
            tracing::warn!(
                target: "mesh",
                age_seconds = age.as_secs(),
                stale_after_seconds = self.0.stale_after.as_secs(),
                "mesh view stale"
            );
        }
    }

    pub async fn run_age(self, stop: impl std::future::Future<Output = ()>) {
        let ticking = async {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                self.tick();
            }
        };
        tokio::select! {
            () = stop => {}
            () = ticking => {}
        }
    }
}
