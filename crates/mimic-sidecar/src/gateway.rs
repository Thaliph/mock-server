//! The gateway role of `mimic-sidecar` (spec §7.10, `MIMIC_ROLE=gateway`): listeners that answer
//! every request `404` `no-route` until routing exists (#457), bounded for untrusted clients. It
//! reads the common variables, `MIMIC_MAX_CONNECTIONS` and the `MIMIC_GATEWAY_*` ones only.

pub mod certs;
#[cfg(test)]
mod certs_tests;
pub mod config;
pub mod follow;
pub(crate) mod idle;
pub(crate) mod resets;
pub mod route;
pub mod serve;
pub mod state;
pub mod tls;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::sync::Arc;

use mimic_runtime::admin::{self, Shutdown};
use mimic_runtime::config::{CommonConfig, Env};
use mimic_runtime::metrics::Metrics;

use crate::listener;
use config::GatewayConfig;
use follow::GatewayFollower;
use serve::Gateway;

const BINARY: &str = "mimic-sidecar";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_ADMIN: SocketAddr = SocketAddr::new(
    IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    mimic_core::gateway::ADMIN_PORT,
);

/// The whole process of the gateway role.
pub fn main(env: &Env) -> ExitCode {
    let common = match CommonConfig::from_env(env, DEFAULT_ADMIN) {
        Ok(common) => common,
        Err(e) => return mimic_runtime::config_failure(BINARY, &e),
    };
    let config = match GatewayConfig::from_env(env, common.shutdown_grace) {
        Ok(config) => config,
        Err(e) => return mimic_runtime::config_failure(BINARY, &e),
    };
    let mut log = mimic_runtime::logging::init(&common.log);
    if let Err(e) = crate::hardening::harden() {
        tracing::error!(error = %e, "cannot harden the process");
        log.finish();
        return ExitCode::FAILURE;
    }
    let code = run(common, config);
    // Flush the queued lines (the shutdown ones included) before exiting.
    log.finish();
    code
}

#[tokio::main]
async fn run(common: CommonConfig, config: GatewayConfig) -> ExitCode {
    let ports = config
        .ports
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",");
    if let Some(ref controller) = config.controller {
        tracing::info!(
            version = VERSION,
            ports = %ports,
            gateway = %controller.gateway_name,
            "gateway starting"
        );
    } else {
        tracing::info!(version = VERSION, ports = %ports, "gateway starting");
    }
    // Registered before any listener is announced: an early SIGTERM is not lost.
    let shutdown = match Shutdown::install() {
        Ok(shutdown) => shutdown,
        Err(e) => {
            tracing::error!(error = %e, "gateway stopped");
            return ExitCode::FAILURE;
        }
    };
    listener::raise_fd_limit();
    let gateway = Gateway::new(config.clone());
    let follower = match GatewayFollower::new(&config, gateway.state().clone()) {
        Ok(follower) => follower,
        Err(e) => {
            tracing::error!(error = %e, "gateway stopped");
            return ExitCode::FAILURE;
        }
    };
    let listeners = match gateway.bind(listener::pod_has_ipv6()) {
        Ok(listeners) => listeners,
        Err(e) => {
            tracing::error!(port = e.port, addr = %e.addr, error = %e.source, "gateway listener failed");
            return ExitCode::FAILURE;
        }
    };
    gateway.spawn(listeners);
    let mut metrics = Metrics::new("gateway", VERSION);
    gateway.state().register(&mut metrics);
    let metrics = Arc::new(metrics);
    if let Some(follower) = follower {
        let stop = shutdown.clone();
        tokio::spawn(follower.run(async move {
            stop.wait().await;
        }));
    }
    {
        let state = gateway.state().clone();
        let stop = shutdown.clone();
        tokio::spawn(state.run_age(async move {
            stop.wait().await;
        }));
    }
    if !config.https_ports.is_empty() {
        let certs = gateway.state().certs().clone();
        let stop = shutdown.clone();
        tokio::spawn(certs.run(async move {
            stop.wait().await;
        }));
    }
    let admin_listener = match admin::bind(common.admin_addr).await {
        Ok(listener) => listener,
        Err(e) => {
            tracing::error!(error = %e, "gateway stopped");
            return ExitCode::FAILURE;
        }
    };
    let grace = common.shutdown_grace;
    let drain_delay = config.drain_delay.min(grace);
    // The admin listener keeps answering (`/readyz` 503) while the drain delay and connection
    // drain run, and stops when the drain ends.
    let drained = {
        let (gateway, shutdown) = (gateway.clone(), shutdown.clone());
        async move {
            shutdown.wait().await;
            gateway.mark_stopping();
            if !drain_delay.is_zero() {
                tokio::time::sleep(drain_delay).await;
            }
            gateway.shutdown();
            gateway.drain(grace.saturating_sub(drain_delay)).await;
        }
    };
    // Whatever the admin drain takes, the process ends with the grace.
    let over = async {
        shutdown.clone().wait().await;
        tokio::time::sleep(grace).await;
    };
    let router = admin::router(metrics, gateway.readiness());
    let served = tokio::select! {
        served = admin::serve_until(admin_listener, router, grace, drained) => served,
        () = over => Ok(()),
    };
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "gateway stopped");
            ExitCode::FAILURE
        }
    }
}
