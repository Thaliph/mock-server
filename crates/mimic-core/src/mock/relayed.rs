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
    pub fn parse(_text: &str) -> Option<Relayed> {
        todo!()
    }

    /// The canonical form: the destinations in address order, then `more`.
    pub fn canonical(&self) -> String {
        todo!()
    }
}

/// The `Mimic-Relayed` of a pull (spec §7.7): the first 8 destinations of the relayed set,
/// then `more` when it holds more or is `full`. `None` for an empty set.
pub fn relayed_header(_set: &BTreeSet<Destination>, _full: bool) -> Option<String> {
    todo!()
}
