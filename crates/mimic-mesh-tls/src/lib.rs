//! The TLS of the mesh connections (spec §7.13, design `docs/design/mesh-security.md` §4 and §5),
//! shared by the processes that open or accept them: the key of a process, the check of the
//! certificate that the controller gives, the check of a peer, and the two `rustls`
//! configurations. The controller also uses the check of the certificate, on its own authority.
//!
//! There is no I/O here and no HTTP client. The time is an input: a number of Unix seconds, or the
//! clock that the caller gives to a configuration.

mod credentials;
mod key;
mod peer;
mod reason;

pub use credentials::Credentials;
pub use key::MeshKey;
pub use peer::{MAX_ROOTS, certificates, leaf_identity};
// For the fuzz target.
#[doc(hidden)]
pub use peer::Trust;
pub use reason::failure_reason;

/// The ALPN protocol name of a mesh connection.
pub const ALPN: &[u8] = b"mimic-mesh/1";
