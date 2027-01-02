//! The protocol of a try from the gateway to a backend (spec §7.10 "Backend protocol and
//! re-framing", #816). Pure.

use crate::grpc::record::needs_http2;

/// How the client spoke to the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    Http1,
    /// HTTP/2 with prior knowledge on an `HTTP` listener.
    Http2Cleartext,
    /// HTTP/2 that ALPN selected on an `HTTPS` listener: it says nothing of the backend.
    Http2Tls,
}

/// Whether a try goes on HTTP/2 with prior knowledge, else on HTTP/1.1, to a Service port
/// without `appProtocol` (one with `kubernetes.io/h2c` always gets HTTP/2). `grpc`:
/// [`is_grpc`] of the request.
pub fn speaks_h2(client: Client, grpc: bool) -> bool {
    match client {
        Client::Http1 => false,
        Client::Http2Cleartext => true,
        Client::Http2Tls => grpc,
    }
}

/// Whether the `content-type` field lines of a request name gRPC: exactly one that does.
pub fn is_grpc<'a>(content_types: impl IntoIterator<Item = &'a [u8]>) -> bool {
    let mut lines = content_types.into_iter();
    matches!((lines.next(), lines.next()), (Some(value), None) if needs_http2(value))
}
