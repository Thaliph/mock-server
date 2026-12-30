//! `mimic-sidecar`: transparent proxy injected next to the app (spec §2): process skeleton
//! (configuration, logs, admin listener, graceful shutdown), the connection layer (INJ-07, PRX-05) and
//! the `/app-health` probe forwarder (INJ-18).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::os::unix::net::UnixDatagram;
use std::process::ExitCode;
use std::sync::Arc;

use mimic_runtime::admin::{self, Readiness, Shutdown};
use mimic_runtime::config::{CommonConfig, ConfigError, Env};
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::discovery::{Discovery, DiscoveryConfig, ShipConfig};
use mimic_sidecar::egress::{EgressConfig, EgressMetrics, Puller, Snapshot};
use mimic_sidecar::gateway::{self, config::Role};
use mimic_sidecar::limits;
use mimic_sidecar::listen_fds::{self, Passed};
use mimic_sidecar::listener::{self, Direction, Shared, TunnelConfig, TunnelMetrics};
use mimic_sidecar::load::{LoadConfig, Marker};
use mimic_sidecar::mesh::certificate::{self, CertificateClient, CertificateState};
use mimic_sidecar::mesh::{Follower, MeshConfig, MeshState};
use mimic_sidecar::missing::MissingClient;
use mimic_sidecar::mock::Mock;
use mimic_sidecar::mode::{ModeConfig, ModeState};
use mimic_sidecar::probes::{self, Probes};
use mimic_sidecar::red::ProxyMetrics;
use mimic_sidecar::tls::ca::{CaClient, CaMetrics, CaState};
use mimic_sidecar::tls::intercept::{Interception, TlsMetrics};
use mimic_sidecar::tls::{self, TlsConfig};

const BINARY: &str = "mimic-sidecar";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_ADMIN: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 15100);

fn main() -> ExitCode {
    if let Some(code) = mimic_runtime::version_flag(BINARY, VERSION) {
        return code;
    }
    if let Some(code) = mimic_runtime::ready_flag(BINARY, DEFAULT_ADMIN) {
        return code;
    }
    let env = Env::from_os();
    // Before any sidecar variable: the gateway and external roles read their own sets.
    let role = match Role::from_env(&env) {
        Ok(Role::Gateway) => return gateway::main(&env),
        Ok(role) => role,
        Err(e) => return mimic_runtime::config_failure(BINARY, &e),
    };
    let config = match CommonConfig::from_env(&env, DEFAULT_ADMIN) {
        Ok(config) => config,
        Err(e) => return mimic_runtime::config_failure(BINARY, &e),
    };
    let tunnel = match TunnelConfig::from_env(&env) {
        Ok(tunnel) => tunnel,
        Err(e) => return mimic_runtime::config_failure(BINARY, &e),
    };
    let (probes, tls, discovery, ship, egress, mode, pod, load, mesh, external) = match role {
        Role::External => {
            // First: it must see the descriptors as systemd passed them.
            let sockets = match listen_fds::take(&env, &tunnel, listener::pod_has_ipv6()) {
                Ok(sockets) => sockets,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let env = match tls::with_controller_ca_file(&env) {
                Ok(env) => env,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            if let Err(e) = validate_external(&env) {
                return mimic_runtime::config_failure(BINARY, &e);
            }
            let tls = match TlsConfig::from_env_without_ca(&env) {
                Ok(tls) => tls,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let discovery = match DiscoveryConfig::from_env(&env) {
                Ok(discovery) => discovery,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let ship = match ShipConfig::from_env(&env) {
                Ok(ship) => ship,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let egress = match EgressConfig::from_env(&env, &tls.trust_dir) {
                Ok(egress) => egress,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let mode = match ModeConfig::from_env(&env, &tls.trust_dir) {
                Ok(mode) => mode,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let probes = match Probes::from_env(&Env::default()) {
                Ok(probes) => probes,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let notify_socket = std::env::var_os("NOTIFY_SOCKET").filter(|v| !v.is_empty());
            (
                probes,
                tls,
                discovery,
                ship,
                egress,
                mode,
                None,
                None,
                MeshConfig::default(),
                Some(ExternalOpts {
                    notify_socket,
                    sockets,
                }),
            )
        }
        Role::Sidecar => {
            let probes = match Probes::from_env(&env) {
                Ok(probes) => probes,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let tls = match TlsConfig::from_env(&env) {
                Ok(tls) => tls,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let discovery = match DiscoveryConfig::from_env(&env) {
                Ok(discovery) => discovery,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let ship = match ShipConfig::from_env(&env) {
                Ok(ship) => ship,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let egress = match EgressConfig::from_env(&env, &tls.trust_dir) {
                Ok(egress) => egress,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let mode = match ModeConfig::from_env(&env, &tls.trust_dir) {
                Ok(mode) => mode,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            let mesh = match MeshConfig::from_env(&env, &tls.trust_dir) {
                Ok(mesh) => mesh,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            if let Err(e) = validate_controller_server_name(&env) {
                return mimic_runtime::config_failure(BINARY, &e);
            }
            let pod = env.optional("MIMIC_POD_NAME").map(str::to_string);
            let load = match LoadConfig::from_env(&env, &tls) {
                Ok(load) => load,
                Err(e) => return mimic_runtime::config_failure(BINARY, &e),
            };
            (
                probes, tls, discovery, ship, egress, mode, pod, load, mesh, None,
            )
        }
        Role::Gateway => return gateway::main(&env),
    };
    let mut log = mimic_runtime::logging::init(&config.log);
    // Before any key exists: no core dump, not readable through /proc by other processes.
    if let Err(e) = mimic_sidecar::hardening::harden() {
        tracing::error!(error = %e, "cannot harden the process");
        log.finish();
        return ExitCode::FAILURE;
    }
    let limits = limits::limits(&tunnel, &discovery, &egress, &mode);
    let code = match run(
        config,
        tunnel,
        probes,
        tls,
        (discovery, ship, egress, mode, pod),
        (load, mesh, external),
        &limits,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "sidecar stopped");
            ExitCode::FAILURE
        }
    };
    // Flush the queued lines (the shutdown ones included) before exiting.
    log.finish();
    code
}

struct ExternalOpts {
    notify_socket: Option<OsString>,
    /// The proxy listeners that systemd passed.
    sockets: Option<Passed>,
}

#[tokio::main]
async fn run(
    config: CommonConfig,
    tunnel: TunnelConfig,
    probes: Probes,
    tls: TlsConfig,
    (discovery, ship, egress, mut mode, pod): (
        DiscoveryConfig,
        ShipConfig,
        EgressConfig,
        ModeConfig,
        Option<String>,
    ),
    (load, mesh, external): (Option<LoadConfig>, MeshConfig, Option<ExternalOpts>),
    limits: &BTreeMap<&'static str, u64>,
) -> std::io::Result<()> {
    tracing::info!(version = VERSION, "sidecar starting");
    // Registered before any listener is announced: an early SIGTERM is not lost.
    let shutdown = Shutdown::install()?;
    let mut metrics = Metrics::new("sidecar", VERSION);
    limits::register(&mut metrics, limits);
    let tunnel_metrics = TunnelMetrics::register(&mut metrics);
    let proxy_metrics = ProxyMetrics::register(&mut metrics, tunnel.max_authorities);
    let ca_metrics = CaMetrics::register(&mut metrics);
    let tls_metrics = TlsMetrics::register(&mut metrics);
    let redactor = discovery.redactor();
    mode.redact_names = discovery.redact_names.clone();
    mode.paths = discovery.paths.clone();
    let discovery = Discovery::start(&discovery, pod)?;
    discovery.register(&mut metrics);
    let missing_config = ship.clone();
    let shipper = discovery.shipper(ship).map_err(std::io::Error::other)?;
    let egress_metrics = EgressMetrics::default();
    egress_metrics.register(&mut metrics);
    let max_pending = mode.max_pending;
    let passthrough = mode.passthrough.clone();
    mode.exclusions = tls.exclusions.clone();
    mode.external = external.is_some();
    let mode = ModeState::start(&mode, &mut metrics).await;
    discovery.follow(mode.clone());
    // With the mesh off nothing of it exists: no state, no metric, no classification.
    let mesh_state = if mesh.enabled {
        let state = MeshState::new(&mesh);
        state.register(&mut metrics);
        state.restore().await;
        Some(state)
    } else {
        None
    };
    let mesh_tls = mesh_state
        .as_ref()
        .map_or(mesh.tls, |state| state.current_tls_mode());
    let certificate = mesh.enabled.then(|| {
        let state = CertificateState::new(mesh_tls);
        state.register(&mut metrics);
        if let Some(mesh) = &mesh_state {
            mesh.set_certificate(state.clone());
        }
        state
    });
    if let Some(mesh) = &mesh_state {
        mesh.tls_signals().register(&mut metrics);
    }
    let certificates = match (&certificate, &mesh.target) {
        (Some(state), Some(target)) => Some(
            CertificateClient::new(
                &target.url,
                &target.ca,
                target.server_name.as_deref(),
                target.token_file.clone(),
                state.clone(),
            )
            .map_err(std::io::Error::other)?,
        ),
        _ => None,
    };
    let follower = match &mesh_state {
        Some(state) => {
            Follower::new(mesh, state.clone(), mode.clone()).map_err(std::io::Error::other)?
        }
        None => None,
    };
    // In mode `none` nothing is recorded (spec §3).
    let recording = mode.recording();
    let load = load.map(|config| Marker::new(config, mode.clone(), &mut metrics));
    let snapshot = Snapshot::new(mode.clone());
    snapshot
        .restore(&egress.state_file, egress.max_bytes, &egress_metrics)
        .await;
    let mock = Mock::with_budget(
        snapshot.clone(),
        max_pending,
        redactor,
        discovery.tap().budget(),
    );
    mock.register(&mut metrics);
    mock.set_passthrough(passthrough);
    let missing =
        MissingClient::new(missing_config, mock.clone()).map_err(std::io::Error::other)?;
    let external_target = external.as_ref().and_then(|_| egress.target.clone());
    let (notify_socket, sockets) = external.map_or((None, None), |e| (e.notify_socket, e.sockets));
    let puller =
        Puller::new(egress, egress_metrics, snapshot.clone()).map_err(std::io::Error::other)?;
    let metrics = Arc::new(metrics);
    // In role external, fetch/load root.pem and publish trust/host/ before readiness (spec §7.11).
    let ca = match external_target {
        Some(ref target) => {
            tls::external::prepare_external_tls(&tls.trust_dir, target, ca_metrics).await?
        }
        None => start_ca(&tls, ca_metrics)?,
    };
    let interception = Interception::new(
        tls.exclusions.clone(),
        ca,
        tls::SYSTEM_STORES.iter().map(Into::into).collect(),
        tls.trust_dir.clone(),
        tls_metrics,
    )
    .following(mode.clone());

    // The listeners are bound before the admin listener serves, so `/readyz` answers 200 only
    // once they accept connections.
    listener::raise_fd_limit();
    let from_systemd = sockets.is_some();
    let (inbound, outbound) = match sockets {
        Some(sockets) => sockets.into_listeners()?,
        None => {
            let ipv6 = listener::pod_has_ipv6();
            (
                listener::bind_all(Direction::Inbound, &tunnel.inbound, ipv6)?,
                listener::bind_all(Direction::Outbound, &tunnel.outbound, ipv6)?,
            )
        }
    };
    let bound: Vec<_> = inbound.iter().chain(&outbound).map(|(_, a)| *a).collect();
    let listener = admin::bind(config.admin_addr).await?;
    let mut forbidden = bound.clone();
    forbidden.push(listener.local_addr()?);
    discovery.enable_reflection(forbidden, {
        let stop = shutdown.clone();
        async move { stop.wait().await }
    });
    let mut shared = Shared::new(
        bound,
        tunnel_metrics,
        Arc::new(listener::kernel_original_dst),
    )
    .with_max_connections(tunnel.max_connections)
    .with_proxy_metrics(proxy_metrics)
    .with_discovery(discovery.tap().gated(recording))
    .with_mock(mock)
    .with_tls(interception);
    if let Some(load) = &load {
        shared = shared.with_load(load.clone());
    }
    if let Some(state) = &mesh_state {
        shared = shared.with_mesh(state.clone());
    }
    if let Some(cert) = &certificate {
        shared = shared
            .with_mesh_certificate(cert.clone())
            .with_mesh_tls(mesh_tls);
    }
    let shared = Arc::new(shared);
    // The listeners stop accepting and the relays wind down on the signal.
    tokio::spawn({
        let (shared, stop) = (shared.clone(), shutdown.clone());
        async move {
            stop.wait().await;
            shared.shutdown();
        }
    });
    let inbound = inbound.into_iter().map(|(l, _)| (l, Direction::Inbound));
    let outbound = outbound.into_iter().map(|(l, _)| (l, Direction::Outbound));
    for (listener, direction) in inbound.chain(outbound) {
        if from_systemd {
            listener::serve_waiting(&listener, direction, &shared)?;
        }
        listener::spawn_listener(listener, direction, shared.clone());
    }

    let grace = config.shutdown_grace;
    // Pulling stops at the signal: a pull in flight is abandoned.
    if let Some(puller) = puller {
        let stop = shutdown.clone();
        tokio::spawn(puller.run(async move { stop.wait().await }));
    }
    if let Some(follower) = follower {
        let stop = shutdown.clone();
        tokio::spawn(follower.run(async move { stop.wait().await }));
    }
    if let Some(certificates) = certificates {
        let stop = shutdown.clone();
        tokio::spawn(certificates.run(async move { stop.wait().await }));
    }
    if let Some(state) = mesh_state.clone() {
        let stop = shutdown.clone();
        tokio::spawn(state.run_age(async move { stop.wait().await }));
    }
    // Responses in flight get the grace period too, in parallel with the admin drain; the
    // connections left at its end are closed.
    // Shipping stops at the signal; once the proxy has drained, what was recorded is flushed
    // within what remains of the grace.
    let shipping = shipper.map(|mut shipper| {
        let stop = shutdown.clone();
        tokio::spawn(async move {
            shipper.run(stop.wait()).await;
            shipper
        })
    });
    let missing = missing.map(|mut client| {
        let stop = shutdown.clone();
        tokio::spawn(async move {
            client.run(stop.wait()).await;
            client
        })
    });
    // With shipping, the drain stops at three quarters of the grace: a drain held open by a request
    // that never ends must not leave the flush with nothing (spec §4.1, §7.2).
    let drain_grace = if shipping.is_some() {
        grace / 4 * 3
    } else {
        grace
    };
    // Ready for systemd once the mode is known. In one task with the drain: `READY=1` never follows
    // `STOPPING=1` (spec §7.11).
    let known = mode.clone();
    let drain = async {
        let mut stop = std::pin::pin!(shutdown.clone().wait());
        tokio::select! {
            biased;
            () = &mut stop => {}
            () = known.becomes_known() => {
                send_notify(notify_socket.as_deref(), "READY=1");
                stop.await;
            }
        }
        send_notify(notify_socket.as_deref(), "STOPPING=1");
        let begun = std::time::Instant::now();
        shared.drain(drain_grace).await;
        let shipper = match shipping {
            Some(task) => task.await.ok(),
            None => None,
        };
        let missing = match missing {
            Some(task) => task.await.ok(),
            None => None,
        };
        let left = grace.saturating_sub(begun.elapsed());
        tokio::join!(
            async {
                if let Some(mut shipper) = shipper {
                    shipper.flush(left).await;
                }
            },
            async {
                if let Some(mut missing) = missing {
                    missing.drain(left).await;
                }
            }
        );
    };
    // Ready once the listeners accept connections and the first view is in, or has been waited
    // for (spec §7.9). An external sidecar, once its mode is known (spec §7.11, #900): the app then
    // starts after it.
    let readiness = match mesh_state {
        Some(state) => Readiness::new(move || {
            let state = state.clone();
            async move { state.ready() }
        }),
        None => Readiness::new(move || {
            let known = mode.known();
            async move {
                known
                    .then_some(())
                    .ok_or_else(|| "waiting for the mode".to_string())
            }
        }),
    };
    let mut admin_router = admin::router(metrics, readiness)
        .merge(probes::router(Arc::new(probes)))
        .merge(discovery.router())
        .merge(snapshot.router())
        .merge(certificate::router(certificate));
    if let Some(load) = &load {
        admin_router = admin_router.merge(load.router());
    }
    let (served, ()) = tokio::join!(
        admin::serve_until(listener, admin_router, grace, shutdown.clone().wait(),),
        drain
    );
    served
}

fn validate_controller_server_name(env: &Env) -> Result<(), ConfigError> {
    const VAR: &str = "MIMIC_CONTROLLER_SERVER_NAME";
    let Some(name) = env.optional(VAR) else {
        return Ok(());
    };
    if name.starts_with("*.")
        || name.parse::<std::net::IpAddr>().is_ok()
        || !mimic_core::gateway::host::valid(name)
    {
        return Err(ConfigError::invalid(VAR, name, "expected a DNS name"));
    }
    Ok(())
}

/// Validates role `external` rules (spec §7.11, VM-08) before any listener binds.
fn validate_external(env: &Env) -> Result<(), ConfigError> {
    if env.optional("MIMIC_MESH") == Some("on") {
        return Err(ConfigError::Rejected {
            var: "MIMIC_MESH".into(),
            reason: "not allowed in role external".into(),
        });
    }
    if env.optional("MIMIC_LOAD_ENABLED").is_some() {
        return Err(ConfigError::Rejected {
            var: "MIMIC_LOAD_ENABLED".into(),
            reason: "not allowed in role external".into(),
        });
    }
    env.required("MIMIC_WORKLOAD")?;
    env.required("MIMIC_POD_NAMESPACE")?;
    let url = env.required("MIMIC_CONTROLLER_URL")?;
    if !url.starts_with("https://") {
        return Err(ConfigError::invalid(
            "MIMIC_CONTROLLER_URL",
            url,
            "expected an https:// URL",
        ));
    }
    let ca = env.required("MIMIC_CONTROLLER_CA")?;
    if mimic_sidecar::tls::ca::first_certificate(ca).is_none() {
        return Err(ConfigError::invalid(
            "MIMIC_CONTROLLER_CA",
            "<pem>",
            "not a PEM certificate",
        ));
    }
    validate_controller_server_name(env)?;
    Ok(())
}

/// Best-effort systemd `sd_notify` datagram (role `external` only, spec §7.11, VM-11).
fn send_notify(socket: Option<&std::ffi::OsStr>, message: &str) {
    let Some(path) = socket else {
        return;
    };
    let Ok(sock) = UnixDatagram::unbound() else {
        return;
    };
    #[cfg(target_os = "linux")]
    if let Some(raw) = std::os::unix::ffi::OsStrExt::as_bytes(path).strip_prefix(b"@") {
        use std::os::linux::net::SocketAddrExt;
        if let Ok(addr) = std::os::unix::net::SocketAddr::from_abstract_name(raw) {
            let _ = sock.send_to_addr(message.as_bytes(), &addr);
        }
        return;
    }
    let _ = sock.send_to(message.as_bytes(), path);
}

/// Publishes the `mimic-trust` volume and starts the renewal task. `None` without
/// `MIMIC_TLS_CA`: no interception, every outbound TLS connection is passed through.
fn start_ca(tls: &TlsConfig, metrics: CaMetrics) -> std::io::Result<Option<Arc<CaState>>> {
    let Some(config) = tls.ca.clone() else {
        tracing::info!("MIMIC_TLS_CA is empty: outbound TLS is passed through");
        return Ok(None);
    };
    let stores: Vec<_> = tls::SYSTEM_STORES.iter().map(Into::into).collect();
    if let Err(e) = tls::publish_trust(&tls.trust_dir, &tls.trust_binary, &stores) {
        // The app images' bundles cannot be built: the apps would not trust the mimic root.
        tracing::error!(error = %e, dir = %tls.trust_dir.display(), "trust volume not published");
        return Ok(None);
    }
    let state = Arc::new(CaState::new(metrics).map_err(std::io::Error::other)?);
    let client = CaClient::new(config, state.clone()).map_err(std::io::Error::other)?;
    tokio::spawn(client.run());
    Ok(Some(state))
}
