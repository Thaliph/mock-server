//! Relayed destinations (spec §8 "Relayed connections", #608): their order, and the
//! `Mimic-Relayed` header that carries them from the sidecar to the controller (spec §7.7).

use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, SocketAddr};

/// The most destinations of a `Mimic-Relayed` value and of `status.mode.relayed`.
pub const MAX_RELAYED: usize = 8;
/// The longest `Mimic-Relayed` value, in bytes.
pub const MAX_RELAYED_BYTES: usize = 512;

/// A relayed destination `<ip>:<port>`. Ordered by address: IPv4 before IPv6, then by
/// number, then by port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Destination {
    ip: IpAddr,
    port: u16,
}

impl From<SocketAddr> for Destination {
    /// The address and the port only: an IPv6 flow label or scope is dropped.
    fn from(addr: SocketAddr) -> Destination {
        Destination {
            ip: addr.ip(),
            port: addr.port(),
        }
    }
}

impl Destination {
    pub fn addr(self) -> SocketAddr {
        SocketAddr::new(self.ip, self.port)
    }
}

impl fmt::Display for Destination {
    /// `<ip>:<port>`, or `[<ip>]:<port>` for IPv6.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.addr().fmt(f)
    }
}

/// A `Mimic-Relayed` value that passed the check of spec §7.7.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Relayed {
    /// Sorted and deduplicated: 1 to [`MAX_RELAYED`].
    pub destinations: BTreeSet<Destination>,
    /// The value ended with `more`: the pod relayed more.
    pub more: bool,
}

impl Relayed {
    /// The check of spec §7.7: at most 512 bytes, 1 to 8 destinations `<ip>:<port>` (IPv6 as
    /// `[<ip>]:<port>`, port 1–65535) separated by `,`, then an optional last token `more`.
    pub fn parse(text: &str) -> Option<Relayed> {
        if text.len() > MAX_RELAYED_BYTES {
            return None;
        }
        let tokens: Vec<&str> = text.split(',').collect();
        let (listed, more) = match tokens.split_last() {
            Some((&MORE, listed)) => (listed, true),
            _ => (tokens.as_slice(), false),
        };
        if listed.is_empty() || listed.len() > MAX_RELAYED {
            return None;
        }
        let destinations = listed
            .iter()
            .map(|token| destination(token))
            .collect::<Option<BTreeSet<_>>>()?;
        Some(Relayed { destinations, more })
    }

    /// The canonical form: the destinations in address order, then `more`.
    pub fn canonical(&self) -> String {
        join(self.destinations.iter(), self.more)
    }
}

const MORE: &str = "more";

/// `<ipv4>:<port>` or `[<ipv6>]:<port>`, the port 1–65535 in decimal digits only. An IPv6
/// scope, a name or an IPv4 address in brackets does not pass.
fn destination(token: &str) -> Option<Destination> {
    let (ip, port) = match token.strip_prefix('[') {
        Some(rest) => {
            let (ip, port) = rest.split_once("]:")?;
            (IpAddr::V6(ip.parse().ok()?), port)
        }
        None => {
            let (ip, port) = token.split_once(':')?;
            (IpAddr::V4(ip.parse().ok()?), port)
        }
    };
    if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    (port != 0).then_some(Destination { ip, port })
}

fn join<'a>(destinations: impl Iterator<Item = &'a Destination>, more: bool) -> String {
    let mut text = destinations
        .map(Destination::to_string)
        .collect::<Vec<_>>()
        .join(",");
    if more {
        text.push(',');
        text.push_str(MORE);
    }
    text
}

/// The `Mimic-Relayed` of a pull (spec §7.7): the first 8 destinations of the relayed set,
/// then `more` when it holds more or is `full`. `None` for an empty set.
pub fn relayed_header(set: &BTreeSet<Destination>, full: bool) -> Option<String> {
    if set.is_empty() {
        return None;
    }
    Some(join(
        set.iter().take(MAX_RELAYED),
        full || set.len() > MAX_RELAYED,
    ))
}
