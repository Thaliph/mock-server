//! The proxy listeners that systemd passes to the role `external` (spec §7.11, #867): the protocol of
//! `sd_listen_fds(3)`, with each point checked. systemd holds the sockets while the sidecar does not
//! run, so no other local user can bind them.

use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use mimic_runtime::config::{ConfigError, Env};
use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use socket2::{Protocol, SockRef, Type};
use tokio::net::TcpListener;

use crate::listener::{Direction, TunnelConfig};

const FDS_VAR: &str = "LISTEN_FDS";
const PID_VAR: &str = "LISTEN_PID";
const NAMES_VAR: &str = "LISTEN_FDNAMES";
/// The name of each descriptor: the socket unit of the release archive.
const NAME: &str = "mimic-sidecar.socket";
const FIRST_FD: RawFd = 3;
const MAX_FDS: usize = 16;

/// The checked sockets, with their addresses.
pub struct Passed {
    inbound: Vec<(OwnedFd, SocketAddr)>,
    outbound: Vec<(OwnedFd, SocketAddr)>,
}

/// The listeners of one direction, with the address of each one.
type Listeners = Vec<(TcpListener, SocketAddr)>;

/// Takes the sockets of `LISTEN_FDS`, or `None` when it is unset. Call it before the process opens
/// a descriptor. `ipv6`: the host has IPv6, so each configured IPv6 address needs a socket.
pub fn take(env: &Env, tunnel: &TunnelConfig, ipv6: bool) -> Result<Option<Passed>, ConfigError> {
    let Some(value) = env.optional(FDS_VAR) else {
        return Ok(None);
    };
    let count = value
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=MAX_FDS).contains(n))
        .ok_or_else(|| ConfigError::invalid(FDS_VAR, value, "expected a number from 1 to 16"))?;
    let pid = std::process::id().to_string();
    if env.required(PID_VAR)? != pid {
        return Err(rejected(PID_VAR, format!("not the process ID {pid}")));
    }
    let names: Vec<_> = env.required(NAMES_VAR)?.split(':').collect();
    if names.len() != count || names.iter().any(|name| *name != NAME) {
        let reason = format!("expected {NAME} for each of the {count} descriptors");
        return Err(rejected(NAMES_VAR, reason));
    }

    let fds = FIRST_FD..FIRST_FD + count as RawFd;
    // All of them before `own`, which opens descriptors: a free number could become one of these.
    for fd in fds.clone() {
        std::fs::read_link(format!("/proc/self/fd/{fd}")).map_err(|e| bad_fd(fd, e))?;
    }
    let mut passed = Passed {
        inbound: Vec::new(),
        outbound: Vec::new(),
    };
    let mut seen = Vec::new();
    for fd in fds {
        let socket = own(fd).map_err(|e| bad_fd(fd, e))?;
        let addr =
            listening_addr(&socket).ok_or_else(|| bad_fd(fd, "not a TCP socket that listens"))?;
        if seen.contains(&addr) {
            return Err(bad_fd(fd, format!("{addr} comes two times")));
        }
        seen.push(addr);
        if tunnel.inbound.contains(&addr) {
            passed.inbound.push((socket, addr));
        } else if tunnel.outbound.contains(&addr) {
            passed.outbound.push((socket, addr));
        } else {
            let reason = format!("{addr} is not in MIMIC_INBOUND_ADDRS or MIMIC_OUTBOUND_ADDRS");
            return Err(bad_fd(fd, reason));
        }
    }
    match missing(tunnel, &seen, ipv6) {
        Some(addr) => Err(rejected(FDS_VAR, format!("no socket for {addr}"))),
        None => Ok(Some(passed)),
    }
}

impl Passed {
    /// The inbound and the outbound listeners. Needs the runtime.
    pub fn into_listeners(self) -> io::Result<(Listeners, Listeners)> {
        Ok((
            listeners(Direction::Inbound, self.inbound)?,
            listeners(Direction::Outbound, self.outbound)?,
        ))
    }
}

fn listeners(direction: Direction, sockets: Vec<(OwnedFd, SocketAddr)>) -> io::Result<Listeners> {
    sockets
        .into_iter()
        .map(|(socket, addr)| {
            let listener = std::net::TcpListener::from(socket);
            listener.set_nonblocking(true)?;
            tracing::info!(direction = direction.as_str(), %addr, "tunnel listening");
            Ok((TcpListener::from_std(listener)?, addr))
        })
        .collect()
}

/// The first configured address with no socket. An IPv6 one can be absent when the host has no IPv6.
fn missing(tunnel: &TunnelConfig, seen: &[SocketAddr], ipv6: bool) -> Option<SocketAddr> {
    let configured = tunnel.inbound.iter().chain(&tunnel.outbound);
    configured
        .filter(|addr| ipv6 || addr.is_ipv4())
        .find(|addr| !seen.contains(addr))
        .copied()
}

/// The address of `socket` when it is a TCP socket that listens.
fn listening_addr(socket: &OwnedFd) -> Option<SocketAddr> {
    let socket = SockRef::from(socket);
    let listens = socket.r#type().ok()? == Type::STREAM
        && socket.protocol().ok()? == Some(Protocol::TCP)
        && socket.is_listener().ok()?;
    socket.local_addr().ok()?.as_socket().filter(|_| listens)
}

/// Takes the ownership of `fd`. Without `unsafe`, a number cannot become an [`OwnedFd`]. So the process
/// sends the descriptor to itself (`SCM_RIGHTS`), receives an owned copy and closes the original.
fn own(fd: RawFd) -> io::Result<OwnedFd> {
    let (sender, receiver) = UnixStream::pair()?;
    sendmsg::<()>(
        sender.as_raw_fd(),
        &[IoSlice::new(&[0])],
        &[ControlMessage::ScmRights(&[fd])],
        MsgFlags::empty(),
        None,
    )?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    recvmsg(
        &receiver,
        &mut [IoSliceMut::new(&mut [0])],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    let owned = control.drain().find_map(|message| match message {
        RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
        _ => None,
    });
    nix::unistd::close(fd)?;
    owned.ok_or_else(|| io::Error::other("the kernel did not pass the descriptor"))
}

fn rejected(var: &str, reason: String) -> ConfigError {
    ConfigError::Rejected {
        var: var.into(),
        reason,
    }
}

fn bad_fd(fd: RawFd, reason: impl std::fmt::Display) -> ConfigError {
    rejected(FDS_VAR, format!("descriptor {fd}: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_19_an_ipv6_address_can_be_absent_only_without_ipv6() {
        let tunnel = TunnelConfig::from_env(&Env::default()).unwrap();
        let v4 = ["127.0.0.1:15001", "0.0.0.0:15006"].map(|a| a.parse().unwrap());
        assert_eq!(missing(&tunnel, &v4, false), None);
        let inbound_v6 = "[::]:15006".parse().unwrap();
        assert_eq!(missing(&tunnel, &v4, true), Some(inbound_v6));
        let outbound_v4 = "127.0.0.1:15001".parse().unwrap();
        assert_eq!(missing(&tunnel, &v4[1..], false), Some(outbound_v4));
    }
}
