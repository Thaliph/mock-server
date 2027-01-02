//! `mimic-init`: installs transparent redirection rules for a pod (`iptables-restore`,
//! `MIMIC_REDIRECT_TARGET=pod`, spec §4), for a virtual machine (`nft -f -`,
//! `MIMIC_REDIRECT_TARGET=host`, spec §7.11) or for a compose service (`nft -f -`,
//! `MIMIC_REDIRECT_TARGET=netns`, spec §7.12), then exits. With `MIMIC_REDIRECT_ACTION=hold`, it
//! drops its capabilities and keeps the network namespace until `SIGTERM`.

use std::collections::BTreeSet;
use std::io::Write;
use std::process::{Command, ExitCode, Output, Stdio};

use mimic_core::redirect::{
    Family, HostRedirectConfig, RedirectConfig, evaluate_netns_preflight, host_rules, netns_rules,
    parse_cap_eff_net_admin, rules,
};
use mimic_runtime::config::{ConfigError, Env};
use nix::sys::signal::{SigSet, Signal};
use rustix::thread::{
    CapabilitySet, CapabilitySets, capabilities, clear_ambient_capability_set, set_capabilities,
};

const BINARY: &str = "mimic-init";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const IF_INET6: &str = "/proc/net/if_inet6";
const MAX_APP_UIDS: usize = 16;
const MAX_INBOUND_PORTS: usize = 256;
const RESERVED_PORTS: [u16; 3] = [15001, 15006, 15100];

enum Mode {
    Pod(RedirectConfig),
    HostInstall(HostRedirectConfig),
    HostRemove,
    Netns {
        redirect: RedirectConfig,
        hold: bool,
    },
    NetnsCheck(RedirectConfig),
}

struct Config {
    log: String,
    mode: Mode,
}

fn rejected(var: &str, reason: &'static str) -> ConfigError {
    ConfigError::Rejected {
        var: var.into(),
        reason: reason.into(),
    }
}

fn parse_port(var: &str, value: &str) -> Result<u16, ConfigError> {
    match value.trim().parse::<u16>() {
        Ok(0) => Err(ConfigError::invalid(var, value, "port must be 1-65535")),
        Ok(port) => Ok(port),
        Err(e) => Err(ConfigError::invalid(var, value, e)),
    }
}

fn port_var(env: &Env, var: &str, default: u16) -> Result<u16, ConfigError> {
    env.optional(var)
        .map_or(Ok(default), |value| parse_port(var, value))
}

/// The target and the action, as an allowed pair.
fn parse_target_action(env: &Env) -> Result<(&str, &str), ConfigError> {
    let target = env.optional("MIMIC_REDIRECT_TARGET").unwrap_or("pod");
    if !["pod", "host", "netns"].contains(&target) {
        return Err(rejected(
            "MIMIC_REDIRECT_TARGET",
            "expected pod, host or netns",
        ));
    }
    let action = env.optional("MIMIC_REDIRECT_ACTION").unwrap_or("install");
    match (target, action) {
        (_, "install") | ("host", "remove") | ("netns", "hold" | "check") => Ok((target, action)),
        (_, "remove" | "hold" | "check") => Err(rejected(
            "MIMIC_REDIRECT_ACTION",
            "action not allowed with this target",
        )),
        _ => Err(rejected(
            "MIMIC_REDIRECT_ACTION",
            "expected install, remove, hold or check",
        )),
    }
}

fn parse_host_proxy_uid(env: &Env) -> Result<u32, ConfigError> {
    let var = "MIMIC_PROXY_UID";
    let raw = env.required(var)?;
    let uid = raw
        .trim()
        .parse::<u32>()
        .map_err(|_| rejected(var, "must be a numeric UID"))?;
    if uid == 0 {
        return Err(rejected(var, "must be positive"));
    }
    Ok(uid)
}

fn parse_app_uids(env: &Env, proxy_uid: u32) -> Result<BTreeSet<u32>, ConfigError> {
    let var = "MIMIC_APP_UIDS";
    let raw = env.required(var)?;
    let mut uids = BTreeSet::new();
    let mut count = 0usize;
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err(rejected(var, "empty UID entry"));
        }
        let uid = trimmed
            .parse::<u32>()
            .map_err(|_| rejected(var, "must be a numeric UID"))?;
        if uid == 0 {
            return Err(rejected(var, "must not contain zero"));
        }
        if uid == proxy_uid {
            return Err(rejected(var, "must not contain MIMIC_PROXY_UID"));
        }
        count += 1;
        if count > MAX_APP_UIDS {
            return Err(rejected(var, "at most 16 UIDs are allowed"));
        }
        uids.insert(uid);
    }
    if uids.is_empty() {
        return Err(ConfigError::Missing { var: var.into() });
    }
    Ok(uids)
}

fn parse_inbound_ports(env: &Env) -> Result<BTreeSet<u16>, ConfigError> {
    let var = "MIMIC_INBOUND_PORTS";
    let Some(raw) = env.optional(var) else {
        return Ok(BTreeSet::new());
    };
    let mut ports = BTreeSet::new();
    let mut count = 0usize;
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err(rejected(var, "empty port entry"));
        }
        let port = trimmed
            .parse::<u16>()
            .map_err(|_| rejected(var, "port must be 1-65535"))?;
        if port == 0 {
            return Err(rejected(var, "port must be 1-65535"));
        }
        if RESERVED_PORTS.contains(&port) {
            return Err(rejected(var, "port is reserved by mimic"));
        }
        count += 1;
        if count > MAX_INBOUND_PORTS {
            return Err(rejected(var, "at most 256 ports are allowed"));
        }
        ports.insert(port);
    }
    Ok(ports)
}

/// The variables of the targets `pod` and `netns`.
fn parse_redirect(env: &Env) -> Result<RedirectConfig, ConfigError> {
    let var = "MIMIC_EXCLUDE_INBOUND_PORTS";
    let mut exclude_inbound_ports = BTreeSet::new();
    for item in env.optional(var).unwrap_or_default().split(',') {
        if !item.trim().is_empty() {
            exclude_inbound_ports.insert(parse_port(var, item)?);
        }
    }
    Ok(RedirectConfig {
        inbound_port: port_var(env, "MIMIC_INBOUND_PORT", 15006)?,
        outbound_port: port_var(env, "MIMIC_OUTBOUND_PORT", 15001)?,
        proxy_uid: env.parse_or("MIMIC_PROXY_UID", 1337)?,
        exclude_inbound_ports,
    })
}

fn parse_netns(env: &Env) -> Result<RedirectConfig, ConfigError> {
    for var in ["MIMIC_APP_UIDS", "MIMIC_INBOUND_PORTS"] {
        if env.optional(var).is_some() {
            return Err(rejected(var, "not allowed with the target netns"));
        }
    }
    let redirect = parse_redirect(env)?;
    if redirect.proxy_uid == 0 {
        return Err(rejected("MIMIC_PROXY_UID", "must be positive"));
    }
    Ok(redirect)
}

fn config(env: &Env) -> Result<Config, ConfigError> {
    let log = env.optional("MIMIC_LOG").unwrap_or("info").to_string();
    mimic_runtime::logging::filter(&log).map_err(|e| ConfigError::invalid("MIMIC_LOG", &log, e))?;
    let mode = match parse_target_action(env)? {
        ("host", "remove") => Mode::HostRemove,
        ("host", _) => {
            let proxy_uid = parse_host_proxy_uid(env)?;
            let app_uids = parse_app_uids(env, proxy_uid)?;
            let inbound_ports = parse_inbound_ports(env)?;
            Mode::HostInstall(HostRedirectConfig {
                inbound_port: port_var(env, "MIMIC_INBOUND_PORT", 15006)?,
                outbound_port: port_var(env, "MIMIC_OUTBOUND_PORT", 15001)?,
                inbound_ports,
                app_uids,
            })
        }
        ("netns", "check") => Mode::NetnsCheck(parse_netns(env)?),
        ("netns", action) => Mode::Netns {
            redirect: parse_netns(env)?,
            hold: action == "hold",
        },
        _ => Mode::Pod(parse_redirect(env)?),
    };
    Ok(Config { log, mode })
}

/// The pod has IPv6 when `/proc/net/if_inet6` lists an address other than `::1`.
fn has_ipv6(if_inet6: &str) -> bool {
    const LOOPBACK: &str = "00000000000000000000000000000001";
    if_inet6
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .any(|address| address != LOOPBACK)
}

fn restore(family: Family, input: &str) -> Result<(), String> {
    let command = match family {
        Family::V4 => "iptables-restore",
        Family::V6 => "ip6tables-restore",
    };
    let mut child = Command::new(command)
        .arg("--noflush")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot run {command}: {e}"))?;
    let written = child
        .stdin
        .take()
        .ok_or_else(|| format!("{command}: no stdin"))?
        .write_all(input.as_bytes());
    let status = child
        .wait()
        .map_err(|e| format!("{command}: wait failed: {e}"))?;
    if !status.success() {
        return Err(format!("{command} failed: {status}"));
    }
    written.map_err(|e| format!("{command}: cannot write rules: {e}"))
}

/// The exit status and the first line of stderr, cut and with its control characters escaped.
fn nft_failed(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr.trim_start().lines().next().unwrap_or_default();
    let mut error = format!("nft failed: {}", output.status);
    if !line.is_empty() {
        error.push_str(": ");
    }
    for c in line.trim_end().chars().take(200) {
        if c.is_control() {
            error.extend(c.escape_debug());
        } else {
            error.push(c);
        }
    }
    error
}

fn run_nft_install(input: &str) -> Result<(), String> {
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run nft: {}", e.kind()))?;
    let written = child
        .stdin
        .take()
        .ok_or_else(|| String::from("nft: no stdin"))?
        .write_all(input.as_bytes());
    let output = child
        .wait_with_output()
        .map_err(|e| format!("nft: wait failed: {}", e.kind()))?;
    if !output.status.success() {
        return Err(nft_failed(&output));
    }
    written.map_err(|e| format!("nft: cannot write rules: {}", e.kind()))
}

fn run_nft_remove() -> Result<(), String> {
    let output = Command::new("nft")
        .args(["delete", "table", "inet", "mimic"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("cannot run nft: {}", e.kind()))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    if stderr.contains("no such file or directory") || stderr.contains("does not exist") {
        return Ok(());
    }
    Err(nft_failed(&output))
}

/// Empties the capability sets of the calling thread, except the bounding set (spec §7.12).
fn drop_capabilities() -> Result<(), String> {
    let none = CapabilitySet::empty();
    clear_ambient_capability_set()
        .and_then(|()| {
            set_capabilities(
                None,
                CapabilitySets {
                    effective: none,
                    permitted: none,
                    inheritable: none,
                },
            )
        })
        .map_err(|e| format!("cannot drop the capabilities: {e}"))
}

/// The steps of the target `netns` that must run while the process has one thread. `capset` and
/// the signal mask act on the calling thread only; the thread of the logger inherits both.
fn prepare_netns(redirect: &RedirectConfig, hold: Option<&SigSet>) -> Result<(), String> {
    if let Some(sigterm) = hold {
        // First: with no handler, PID 1 ignores a SIGTERM that comes during `nft`. A blocked one
        // stays pending until `wait`.
        sigterm
            .thread_block()
            .map_err(|e| format!("cannot block SIGTERM: {e}"))?;
    }
    run_nft_install(&netns_rules(redirect))?;
    if hold.is_some() {
        drop_capabilities()?;
    }
    Ok(())
}

/// Installs the rules of a compose service; with `hold`, then waits for `SIGTERM`.
fn netns(log: &str, redirect: &RedirectConfig, hold: bool) -> ExitCode {
    let sigterm = hold.then(|| SigSet::from(Signal::SIGTERM));
    let prepared = prepare_netns(redirect, sigterm.as_ref());
    let _log = mimic_runtime::logging::init(log);
    if let Err(e) = prepared {
        tracing::error!(target: "netns", error = %e, "redirection failed");
        return ExitCode::FAILURE;
    }
    tracing::info!(
        target: "netns",
        exclude_inbound_ports = join(&redirect.exclude_inbound_ports),
        "redirection installed"
    );
    if let Some(sigterm) = sigterm {
        tracing::info!(target: "netns", "holding");
        if let Err(e) = sigterm.wait() {
            tracing::error!(target: "netns", error = %e, "cannot wait for SIGTERM");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn has_net_admin() -> Option<bool> {
    if let Ok(caps) = capabilities(None) {
        return Some(caps.effective.contains(CapabilitySet::NET_ADMIN));
    }
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| parse_cap_eff_net_admin(&s))
}

fn run_nft_check(input: &str) -> (bool, bool, String) {
    let mut child = match Command::new("nft")
        .args(["-c", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return (false, false, format!("cannot run nft: {}", e.kind())),
    };
    let written = child
        .stdin
        .take()
        .ok_or_else(|| String::from("nft: no stdin"))
        .and_then(|mut stdin| {
            stdin
                .write_all(input.as_bytes())
                .map_err(|e| format!("nft: cannot write rules: {}", e.kind()))
        });
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(e) => return (true, false, format!("nft: wait failed: {}", e.kind())),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let detail = if stderr.trim().is_empty() {
            format!("nft failed: {}", output.status)
        } else {
            stderr
        };
        return (true, false, detail);
    }
    if let Err(e) = written {
        return (true, false, e);
    }
    (true, true, String::new())
}

/// Runs a read-only `nft -c -f -` preflight check for compose mode (spec §7.12, `DCP-27`).
fn netns_check(log: &str, redirect: &RedirectConfig) -> ExitCode {
    let _log = mimic_runtime::logging::init(log);
    let cap_net_admin = has_net_admin();
    let (nft_found, nft_ok, stderr) = run_nft_check(&netns_rules(redirect));
    let report = evaluate_netns_preflight(cap_net_admin, nft_found, nft_ok, &stderr);
    if report.ok {
        tracing::info!(
            target: "netns",
            check = "preflight",
            nft_mode = "check",
            cap_net_admin = ?report.cap_net_admin,
            "preflight passed"
        );
        return ExitCode::SUCCESS;
    }
    let cause = report
        .cause
        .unwrap_or(mimic_core::redirect::PreflightCause::NftCheckFailed);
    let detail = report.detail.unwrap_or_default();
    tracing::error!(
        target: "netns",
        check = "preflight",
        cause = cause.as_str(),
        hint = cause.hint(),
        cap_net_admin = ?report.cap_net_admin,
        error = %detail,
        "preflight failed"
    );
    ExitCode::FAILURE
}

fn join<T: ToString>(items: impl IntoIterator<Item = T>) -> String {
    let items: Vec<String> = items.into_iter().map(|i| i.to_string()).collect();
    items.join(",")
}

fn main() -> ExitCode {
    if let Some(code) = mimic_runtime::version_flag(BINARY, VERSION) {
        return code;
    }
    let config = match config(&Env::from_os()) {
        Ok(config) => config,
        Err(e) => return mimic_runtime::config_failure(BINARY, &e),
    };
    match config.mode {
        Mode::Netns { redirect, hold } => netns(&config.log, &redirect, hold),
        Mode::NetnsCheck(redirect) => netns_check(&config.log, &redirect),
        Mode::HostInstall(host) => {
            let _log = mimic_runtime::logging::init(&config.log);
            if let Err(e) = run_nft_install(&host_rules(&host)) {
                tracing::error!(target: "host", error = %e, "redirection failed");
                return ExitCode::FAILURE;
            }
            tracing::info!(
                target: "host",
                inbound_ports = join(&host.inbound_ports),
                app_uids = join(&host.app_uids),
                "redirection installed"
            );
            ExitCode::SUCCESS
        }
        Mode::HostRemove => {
            let _log = mimic_runtime::logging::init(&config.log);
            if let Err(e) = run_nft_remove() {
                tracing::error!(target: "host", error = %e, "redirection failed");
                return ExitCode::FAILURE;
            }
            tracing::info!(target: "host", "redirection removed");
            ExitCode::SUCCESS
        }
        Mode::Pod(redirect) => {
            let _log = mimic_runtime::logging::init(&config.log);
            let mut families = vec![Family::V4];
            if has_ipv6(&std::fs::read_to_string(IF_INET6).unwrap_or_default()) {
                families.push(Family::V6);
            } else {
                tracing::info!("no IPv6 in the pod, skipping the IPv6 rules");
            }
            for family in &families {
                if let Err(e) = restore(*family, &rules(&redirect, *family)) {
                    tracing::error!(family = family.as_str(), error = %e, "redirection failed");
                    return ExitCode::FAILURE;
                }
            }
            tracing::info!(
                families = join(families.iter().map(|f| f.as_str())),
                excluded_ports = join(&redirect.exclude_inbound_ports),
                "redirection installed"
            );
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inj_06_ipv6_is_present_only_when_an_address_is_listed() {
        assert!(!has_ipv6(""));
        assert!(!has_ipv6("\n"));
        assert!(has_ipv6(
            "fe80000000000000a8bb3cfffe123456 02 40 20 80 eth0\n"
        ));
    }

    #[test]
    fn inj_22_loopback_alone_is_no_ipv6() {
        let lo = "00000000000000000000000000000001 01 80 10 80 lo\n";
        assert!(!has_ipv6(lo));
        assert!(has_ipv6(&format!(
            "{lo}20010db8000000000000000000000002 02 40 00 80 eth0\n"
        )));
        assert!(has_ipv6(&format!(
            "{lo}fe80000000000000a8bb3cfffe123456 02 40 20 80 eth0\n"
        )));
    }
}
