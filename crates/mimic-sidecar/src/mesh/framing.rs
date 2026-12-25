//! The protocol of each try, and the re-framing of a request and its response when the client and
//! the backend speak different protocols (spec §7.10 "Backend protocol and re-framing", #816).

use hyper::http::request::Parts;
use hyper::http::uri::{PathAndQuery, Scheme};
use hyper::{HeaderMap, Response, StatusCode, Uri, Version, header, header::HeaderValue};
use mimic_core::gateway::backend::{Client, speaks_h2};

use super::pool::Protocol;
use super::router::Backend;
use super::serve::strip_hop_by_hop;

/// Which protocol a try speaks to its backend.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Upstream {
    /// The one of the app (the sidecars, spec §7.9).
    AsClient(Protocol),
    /// The one of the backend (the gateway).
    PerBackend { client: Client, grpc: bool },
}

impl Upstream {
    pub(crate) fn to(self, backend: &Backend) -> Protocol {
        match self {
            Upstream::AsClient(protocol) => protocol,
            Upstream::PerBackend { client, grpc } => {
                if speaks_h2(client, grpc, backend.h2c()) {
                    Protocol::Http2
                } else {
                    Protocol::Http1
                }
            }
        }
    }
}

/// Writes `head` for `upstream`, when the client spoke the other protocol. `ended`: the request
/// has no body. `None`: no valid request comes out of it, and it must go nowhere.
pub(crate) fn request(head: &mut Parts, upstream: Protocol, ended: bool) -> Option<()> {
    match (head.version, upstream) {
        (Version::HTTP_2, Protocol::Http1) => to_http1(head, ended),
        (Version::HTTP_10 | Version::HTTP_11, Protocol::Http2) => to_http2(head),
        _ => Some(()),
    }
}

fn to_http1(head: &mut Parts, ended: bool) -> Option<()> {
    let headers = &mut head.headers;
    // hyper writes the field and no body: the backend would read the next request as the body.
    if ended
        && headers
            .get_all(header::CONTENT_LENGTH)
            .iter()
            .any(|v| v != "0")
    {
        return None;
    }
    let host = match head.uri.authority() {
        Some(authority) => HeaderValue::from_str(authority.as_str()).ok()?,
        None => headers.get(header::HOST)?.clone(),
    };
    headers.insert(header::HOST, host);
    if headers.get_all(header::COOKIE).iter().nth(1).is_some() {
        let lines: Vec<&[u8]> = headers
            .get_all(header::COOKIE)
            .iter()
            .map(HeaderValue::as_bytes)
            .collect();
        let joined = HeaderValue::from_bytes(&lines.join(&b"; "[..])).ok()?;
        headers.insert(header::COOKIE, joined);
    }
    strip_connection(headers);
    // Explicit: hyper drops a body without a length for the methods that rarely have one.
    if !ended && !headers.contains_key(header::CONTENT_LENGTH) {
        headers.insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
    }
    head.uri = Uri::from(path_and_query(&head.uri));
    head.version = Version::HTTP_11;
    Some(())
}

fn to_http2(head: &mut Parts) -> Option<()> {
    let authority = match head.headers.remove(header::HOST) {
        Some(host) => host.as_bytes().try_into().ok()?,
        None => head.uri.authority()?.clone(),
    };
    // The gateway removed the hop-by-hop fields at the edge; `te: trailers` stays (RFC 9113
    // §8.2.2).
    head.headers.remove(header::TRANSFER_ENCODING);
    let mut parts = hyper::http::uri::Parts::default();
    parts.scheme = Some(Scheme::HTTP);
    parts.authority = Some(authority);
    parts.path_and_query = Some(path_and_query(&head.uri));
    head.uri = Uri::from_parts(parts).ok()?;
    head.version = Version::HTTP_2;
    Some(())
}

fn path_and_query(uri: &Uri) -> PathAndQuery {
    uri.path_and_query()
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"))
}

/// The fields of one HTTP/1.1 connection, none of which HTTP/2 permits.
fn strip_connection(headers: &mut HeaderMap) {
    strip_hop_by_hop(headers, false);
    headers.remove(header::TRANSFER_ENCODING);
    headers.remove(header::UPGRADE);
}

/// Writes the head of a response for a client that speaks `client`, not the protocol of the
/// backend.
pub(crate) fn response<B>(response: &mut Response<B>, client: Protocol) {
    strip_connection(response.headers_mut());
    *response.version_mut() = match client {
        Protocol::Http1 => Version::HTTP_11,
        Protocol::Http2 => Version::HTTP_2,
    };
}

/// Whether a response of the backend has no meaning in the other protocol: `101` (RFC 9113
/// §8.6).
pub(crate) fn untranslatable(status: StatusCode) -> bool {
    status == StatusCode::SWITCHING_PROTOCOLS
}

#[cfg(test)]
mod tests {
    use hyper::Request;

    use super::*;

    fn head(request: hyper::http::request::Builder) -> Parts {
        request.body(()).unwrap().into_parts().0
    }

    fn h2(method: &str, uri: &str) -> hyper::http::request::Builder {
        Request::builder()
            .method(method)
            .uri(uri)
            .version(Version::HTTP_2)
    }

    #[test]
    fn gw_134_an_http2_head_becomes_an_http1_head() {
        let mut parts = head(
            h2("GET", "https://a.example.com:8443/a//b?c=d")
                .header("host", "a.example.com:8443")
                .header("te", "trailers")
                .header("cookie", "a=1")
                .header("cookie", "b=2"),
        );
        request(&mut parts, Protocol::Http1, true).unwrap();
        assert_eq!(parts.uri.to_string(), "/a//b?c=d");
        assert_eq!(parts.version, Version::HTTP_11);
        let fields: Vec<_> = parts
            .headers
            .iter()
            .map(|(n, v)| (n.as_str(), v.to_str().unwrap()))
            .collect();
        assert_eq!(
            fields,
            [("host", "a.example.com:8443"), ("cookie", "a=1; b=2")]
        );

        let mut parts = head(h2("GET", "/only-host").header("host", "b.example.com"));
        request(&mut parts, Protocol::Http1, false).unwrap();
        assert_eq!(parts.headers["host"], "b.example.com");
        assert_eq!(parts.headers["transfer-encoding"], "chunked");
    }

    #[test]
    fn gw_134_the_asterisk_form_passes_both_ways() {
        let mut uri = hyper::http::uri::Parts::default();
        uri.scheme = Some(Scheme::HTTPS);
        uri.authority = Some("a.example.com".parse().unwrap());
        uri.path_and_query = Some(PathAndQuery::from_static("*"));
        let mut parts = head(h2("OPTIONS", "/"));
        parts.uri = Uri::from_parts(uri).unwrap();
        request(&mut parts, Protocol::Http1, true).unwrap();
        assert_eq!(parts.uri.path_and_query().unwrap().as_str(), "*");
        assert_eq!(parts.uri.authority(), None);
        request(&mut parts, Protocol::Http2, true).unwrap();
        assert_eq!(parts.uri.path_and_query().unwrap().as_str(), "*");
        assert_eq!(parts.uri.authority().unwrap(), "a.example.com");
    }

    #[test]
    fn gw_135_an_http1_head_becomes_an_http2_head() {
        let mut parts = head(
            Request::post("/x?q=1")
                .header("host", "[::1]:80")
                .header("te", "trailers")
                .header("transfer-encoding", "chunked"),
        );
        request(&mut parts, Protocol::Http2, false).unwrap();
        assert_eq!(parts.uri.to_string(), "http://[::1]:80/x?q=1");
        assert_eq!(parts.version, Version::HTTP_2);
        assert_eq!(parts.headers.len(), 1);
        assert_eq!(parts.headers["te"], "trailers");
    }

    #[test]
    fn gw_136_a_length_without_a_body_goes_nowhere() {
        for (length, goes) in [("0", true), ("10", false)] {
            let post = h2("POST", "https://a.example.com/").header("content-length", length);
            let mut parts = head(post);
            assert_eq!(
                request(&mut parts, Protocol::Http1, true).is_some(),
                goes,
                "{length}"
            );
        }
    }

    #[test]
    fn gw_134_the_same_protocol_changes_nothing() {
        let build = || head(h2("GET", "http://a/").header("te", "trailers"));
        let mut parts = build();
        request(&mut parts, Protocol::Http2, false).unwrap();
        assert_eq!(parts.headers, build().headers);
        assert_eq!(parts.uri, build().uri);
    }
}
