//! External sidecar root fetch, persistence, and host trust bundle generation (spec §7.11,
//! VM-10).
//!
//! Creates `<MIMIC_TRUST_DIR>/state` (mode `0700`), loads `state/root.pem` if present or polls
//! the controller's VM listener for up to 10 s before readiness, writes the five §7.1 trust
//! bundle files to `<MIMIC_TRUST_DIR>/trust/host/` (directory `0755`, files `0644`), and
//! never writes `bin/` or private key material.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mimic_core::proxy::tls::Backoff;
use tokio::time::{Instant, sleep};

use super::CaConfig;
use super::ca::{self, CaClient, CaMetrics, CaState, api_client};
use crate::discovery::Target;

/// Maximum time startup waits for the controller to supply the workload root certificate.
pub const ROOT_WAIT: Duration = Duration::from_secs(10);
/// Maximum time startup waits for the first intermediate when `state/root.pem` already exists.
/// Keeps `/readyz` within the 2 s budget of VM-10 when the controller is unreachable.
pub const SAVED_ROOT_INTERMEDIATE_WAIT: Duration = Duration::from_secs(1);
/// Upper bound on `state/root.pem` size (matches controller response cap).
const MAX_ROOT_BYTES: u64 = 64 * 1024;
/// Request timeout during the bounded startup root fetch.
const STARTUP_REQ_TIMEOUT: Duration = Duration::from_secs(3);

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn ensure_state_dir(trust_dir: &Path) -> io::Result<PathBuf> {
    let dir = trust_dir.join("state");
    let existed = dir.exists();
    fs::create_dir_all(&dir)?;
    if !existed {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

fn read_saved_root(state_dir: &Path) -> Option<(String, Vec<u8>)> {
    let path = state_dir.join("root.pem");
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_ROOT_BYTES {
        return None;
    }
    let file = fs::File::open(&path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_ROOT_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_ROOT_BYTES {
        return None;
    }
    let pem = String::from_utf8(bytes).ok()?;
    let der = ca::first_certificate(&pem)?;
    Some((pem, der))
}

fn write_root_atomic(state_dir: &Path, pem: &str) -> io::Result<()> {
    let path = state_dir.join("root.pem");
    let tmp = state_dir.join("root.pem.tmp");
    let res = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        file.write_all(pem.as_bytes())?;
        file.flush()?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))?;
        fs::rename(&tmp, &path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn write_host_bundle(trust_dir: &Path, root_pem: Option<&str>) -> io::Result<()> {
    let out = trust_dir.join("trust").join("host");
    mimic_trust::build_host(Path::new("/"), &out, root_pem)
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(())
}

/// Runs the external sidecar's startup root + trust bundle step before `/readyz` answers `200`.
///
/// When `state/root.pem` exists, waits at most 1 s for the first intermediate certificate before
/// readiness so the application's first TLS call after `READY=1` is intercepted. If the controller
/// is unreachable or fails, proceeds as before so `/readyz` stays within 2 s (VM-10).
///
/// Returns `Some(CaState)` when a root certificate is available at startup (either loaded from
/// `state/root.pem` or fetched within 10 s), and `None` otherwise (outbound TLS stays `no_ca`
/// until restart while a background task waits to persist `state/root.pem`).
pub async fn prepare_external_tls(
    trust_dir: &Path,
    target: &Target,
    metrics: CaMetrics,
) -> io::Result<Option<Arc<CaState>>> {
    let state_dir = ensure_state_dir(trust_dir)?;
    let saved = read_saved_root(&state_dir);

    let (root_pem, root_der, initial_current) = if let Some((pem, der)) = saved {
        let current = fetch_intermediate_within(target, &der, SAVED_ROOT_INTERMEDIATE_WAIT).await;
        (Some(pem), Some(der), current)
    } else {
        match fetch_root_within(target, ROOT_WAIT).await {
            Some((pem, der, current)) => {
                if let Err(e) = write_root_atomic(&state_dir, &pem) {
                    tracing::warn!(error = %e.kind(), "cannot save root certificate");
                }
                (Some(pem), Some(der), Some(current))
            }
            None => {
                tracing::info!("root not available");
                (None, None, None)
            }
        }
    };

    if let Err(e) = write_host_bundle(trust_dir, root_pem.as_deref()) {
        tracing::error!(error = %e, "host trust bundle not published");
    }

    let (Some(root_pem), Some(root_der)) = (root_pem, root_der) else {
        spawn_late_root_saver(state_dir, target.clone());
        return Ok(None);
    };

    let state = Arc::new(CaState::new(metrics).map_err(io::Error::other)?);
    if let Some(current) = initial_current {
        state.install_with_metric(current);
    }
    let config = CaConfig {
        root_pem,
        root_der,
        controller_url: target.url.clone(),
        controller_ca: target.ca.clone(),
        server_name: target.server_name.clone(),
        token_file: target.token_file.clone(),
        deployment: target.workload.clone(),
    };
    let client = CaClient::for_external(config, state.clone()).map_err(io::Error::other)?;
    tokio::spawn(client.run());
    Ok(Some(state))
}

async fn fetch_intermediate_within(
    target: &Target,
    root_der: &[u8],
    budget: Duration,
) -> Option<ca::Current> {
    let http = api_client(&target.ca, target.server_name.as_deref(), budget).ok()?;
    let result = tokio::time::timeout(
        budget,
        ca::fetch_intermediate(
            &http,
            &target.url,
            &target.token_file,
            &target.workload,
            root_der,
            unix_now(),
        ),
    )
    .await;
    result.ok()?.ok()
}

async fn fetch_root_within(
    target: &Target,
    budget: Duration,
) -> Option<(String, Vec<u8>, ca::Current)> {
    let http = api_client(
        &target.ca,
        target.server_name.as_deref(),
        STARTUP_REQ_TIMEOUT,
    )
    .ok()?;
    let deadline = Instant::now() + budget;
    let mut delay = Duration::from_millis(200);
    loop {
        if let Ok(got) = ca::fetch_with_root(
            &http,
            &target.url,
            &target.token_file,
            &target.workload,
            unix_now(),
        )
        .await
        {
            return Some(got);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let wait = delay.min(deadline.saturating_duration_since(now));
        sleep(wait).await;
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

fn spawn_late_root_saver(state_dir: PathBuf, target: Target) {
    tokio::spawn(async move {
        let Ok(http) = api_client(
            &target.ca,
            target.server_name.as_deref(),
            Duration::from_secs(10),
        ) else {
            return;
        };
        let mut backoff = Backoff::default();
        loop {
            if let Ok((pem, _, _)) = ca::fetch_with_root(
                &http,
                &target.url,
                &target.token_file,
                &target.workload,
                unix_now(),
            )
            .await
            {
                match write_root_atomic(&state_dir, &pem) {
                    Ok(()) => {
                        tracing::info!("root saved, restart to intercept");
                        return;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e.kind(), "cannot save root certificate");
                    }
                }
            }
            sleep(backoff.failure()).await;
        }
    });
}
