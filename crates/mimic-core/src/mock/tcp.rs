//! Opaque TCP in mock (spec §8 "Opaque TCP in mock", #608): the TCP policy, and what the
//! sidecar does with a connection that is neither HTTP nor TLS.

use std::fmt;
use std::str::FromStr;

/// The TCP policy: `spec.mock.tcp`, `MIMIC_MOCK_TCP` and `Mimic-Mock-Tcp` (spec §7, §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum TcpPolicy {
    /// Opaque TCP is connected and relayed, as in discovery (the default).
    #[default]
    Relay,
    /// Opaque TCP is closed, and never connected.
    Refuse,
}

impl TcpPolicy {
    pub fn as_str(self) -> &'static str {
        todo!()
    }
}

impl fmt::Display for TcpPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TcpPolicy {
    type Err = String;

    /// `relay` or `refuse`, in lower case.
    fn from_str(_s: &str) -> Result<TcpPolicy, String> {
        todo!()
    }
}

/// The `Mimic-Mock-Tcp` of an answer: exactly one value, `relay` or `refuse`.
pub fn parse_tcp_header(_values: &[&str]) -> Option<TcpPolicy> {
    todo!()
}

/// A connection in mock that is neither HTTP nor TLS (spec §8 "Connections in mock").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opaque {
    /// The client sent other bytes first.
    Tcp,
    /// The client sent no byte within 1 s.
    Silent,
}

/// What the sidecar does with an opaque connection (spec §8 "Opaque TCP in mock").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpaqueAction {
    /// Its destination IP matches a passthrough IP entry: handled as in discovery
    /// (`decision="passthrough"`).
    Passthrough,
    /// Connected and relayed as an opaque tunnel (`decision="tunnel"`), a relayed connection.
    Relay,
    /// Closed at once, never connected (`decision="closed"`).
    Close,
    /// Never connected: the sidecar keeps waiting for the client's first bytes, at most 30 s
    /// after the accept.
    Wait,
}

/// The rules of spec §8 "Opaque TCP in mock", in their order: a passthrough IP match first,
/// then the policy.
pub fn opaque(_kind: Opaque, _passthrough: bool, _policy: TcpPolicy) -> OpaqueAction {
    todo!()
}
