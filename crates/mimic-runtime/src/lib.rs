//! Process plumbing shared by every mimic binary: configuration from the environment, JSON
//! logs, Prometheus metrics, the admin listener (health, readiness, metrics) and graceful
//! shutdown (spec §9, §10).

pub mod admin;
pub mod config;
pub mod logging;
pub mod metrics;
#[cfg(feature = "testing")]
pub mod testing;

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

/// Exit code of a process stopped by an invalid configuration (FND-01).
pub const EXIT_CONFIG: u8 = 2;

/// Handles `--version`: prints `<binary> <version>` and tells the caller to exit.
pub fn version_flag(binary: &str, version: &str) -> Option<ExitCode> {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{binary} {version}");
        return Some(ExitCode::SUCCESS);
    }
    None
}

/// Handles `--ready`, the health check of an image that has no shell (spec §7.12): one
/// `GET /readyz` to `MIMIC_ADMIN_ADDR`, exit 0 for a `200` within 2 s, else 1. It reads no other
/// variable, binds nothing and writes nothing on stdout.
pub fn ready_flag(binary: &str, default_admin: SocketAddr) -> Option<ExitCode> {
    if std::env::args().nth(1).as_deref() != Some("--ready") {
        return None;
    }
    let mut addr = match config::Env::from_os().parse_or("MIMIC_ADMIN_ADDR", default_admin) {
        Ok(addr) => addr,
        Err(e) => return Some(config_failure(binary, &e)),
    };
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr.ip() {
            IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    // One deadline for the whole exchange: the exit of the process ends the thread.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(answers_200(addr).unwrap_or(false)));
    Some(match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(true) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    })
}

fn answers_200(addr: SocketAddr) -> std::io::Result<bool> {
    let mut stream = TcpStream::connect(addr)?;
    write!(
        stream,
        "GET /readyz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )?;
    // The status only: the 12 bytes of `HTTP/1.1 200`.
    let mut head = [0; 12];
    stream.read_exact(&mut head)?;
    Ok(head.ends_with(b" 200"))
}

/// Reports an invalid configuration on stderr and returns exit code 2. Logging is not set
/// up yet at this point, hence plain stderr.
pub fn config_failure(binary: &str, error: &config::ConfigError) -> ExitCode {
    eprintln!("{binary}: invalid configuration: {error}");
    ExitCode::from(EXIT_CONFIG)
}
