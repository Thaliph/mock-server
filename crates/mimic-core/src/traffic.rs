//! The state of the outbound traffic of an app container (spec §3.1). One pure function gives
//! the state for each combination of inputs; the table of §3.1 is the oracle of its test.

use crate::Mode;
use crate::mock::{Miss, Tier};
use crate::proxy::tls::Reason;

/// Whether the webhook injected the pod (§7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sidecar {
    Injected,
    Absent,
}

/// `spec.mock.match` (#607).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchPolicy {
    Strict,
    Lenient,
}

/// `spec.mock.tcp` (#608).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpPolicy {
    Relay,
    Refuse,
}

/// The kind of traffic that the sidecar detects. For HTTP, the value carries the result of the
/// §8 tiers for the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Traffic {
    Http(Result<Tier, Miss>),
    TlsHttp(Result<Tier, Miss>),
    TlsOther,
    TlsPassed(Reason),
    Tcp,
    Silent,
    Udp443,
    Udp,
}

/// The inputs of the table of §3.1, and the mesh switch (which no state depends on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outbound {
    pub sidecar: Sidecar,
    pub mode: Mode,
    /// The traffic matches `MIMIC_MOCK_PASSTHROUGH`.
    pub passthrough: bool,
    pub mesh: bool,
    pub matching: MatchPolicy,
    pub tcp: TcpPolicy,
    pub traffic: Traffic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Live,
    Mocked,
    Miss,
    Closed,
    Relayed,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Live => "live",
            State::Mocked => "mocked",
            State::Miss => "miss",
            State::Closed => "closed",
            State::Relayed => "relayed",
        }
    }
}

/// The state of one outbound request or connection (spec §3.1).
pub fn state(outbound: &Outbound) -> State {
    if outbound.sidecar == Sidecar::Absent {
        return State::Live;
    }
    let request = match outbound.traffic {
        Traffic::Udp => return State::Live,
        Traffic::Udp443 => return State::Closed,
        _ if outbound.mode != Mode::Mock || outbound.passthrough => return State::Live,
        Traffic::TlsOther | Traffic::TlsPassed(_) => return State::Closed,
        Traffic::Tcp | Traffic::Silent => {
            return match outbound.tcp {
                TcpPolicy::Relay => State::Relayed,
                TcpPolicy::Refuse => State::Closed,
            };
        }
        Traffic::Http(request) | Traffic::TlsHttp(request) => request,
    };
    match request {
        Ok(Tier::Exact) => State::Mocked,
        Ok(Tier::Endpoint | Tier::Fallback) => match outbound.matching {
            MatchPolicy::Lenient => State::Mocked,
            MatchPolicy::Strict => State::Miss,
        },
        Err(_) => State::Miss,
    }
}

#[cfg(test)]
mod tests;
