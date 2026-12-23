//! The caller of the local listener (spec §7.12 "Local listener", #585).

/// The local token of a compose project.
pub struct LocalToken(());

impl LocalToken {
    /// The token that a file holds: 32 bytes in base64url with no padding.
    pub fn parse(_: &[u8]) -> Option<LocalToken> {
        Some(LocalToken(()))
    }
}
