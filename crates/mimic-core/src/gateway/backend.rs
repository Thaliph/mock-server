//! The protocol of a try from the gateway to a backend (spec §7.10 "Backend protocol and
//! re-framing", #816). Pure.

/// The only `appProtocol` of a Service port with an effect: HTTP/2 with prior knowledge.
pub const H2C: &str = "kubernetes.io/h2c";

/// How the client spoke to the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    Http1,
    /// HTTP/2 with prior knowledge on an `HTTP` listener.
    Http2Cleartext,
    /// HTTP/2 that ALPN selected on an `HTTPS` listener: it says nothing of the backend.
    Http2Tls,
}

/// Whether a try goes to the backend on HTTP/2 with prior knowledge, else on HTTP/1.1. `h2c`:
/// the `appProtocol` of the Service port is [`H2C`]. `grpc`: [`is_grpc`] of the request.
pub fn speaks_h2(client: Client, grpc: bool, h2c: bool) -> bool {
    h2c || match client {
        Client::Http1 => false,
        Client::Http2Cleartext => true,
        Client::Http2Tls => grpc,
    }
}

/// Whether the `content-type` field lines of a request name gRPC: exactly one, `application/grpc`
/// alone or followed by `+` or `;`. gRPC-Web is not gRPC: it works on HTTP/1.1.
pub fn is_grpc<'a>(content_types: impl IntoIterator<Item = &'a [u8]>) -> bool {
    const GRPC: &[u8] = b"application/grpc";
    let mut lines = content_types.into_iter();
    let (Some(value), None) = (lines.next(), lines.next()) else {
        return false;
    };
    value
        .split_at_checked(GRPC.len())
        .is_some_and(|(name, rest)| {
            name.eq_ignore_ascii_case(GRPC) && matches!(rest.first(), None | Some(b'+' | b';'))
        })
}
