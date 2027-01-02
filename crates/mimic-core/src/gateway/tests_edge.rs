//! GW-47, GW-78: the edge checks of the gateway (spec §7.10 "Edge checks", "Strip of request
//! fields"): smuggling, ambiguous authorities and paths, `Upgrade` and `CONNECT`.

use std::net::IpAddr;

use proptest::prelude::*;

use super::edge::{EdgeRequest, LOAD_RUN_FIELD, Version, check, strip_request, strip_response};
use super::host::{Host, request_host};
use crate::mesh::reason::Reason;
use crate::mesh::route::split_target;

type Fields<'a> = [(&'a str, &'a [u8])];

fn at(
    version: Version,
    method: &str,
    target: &str,
    authority: Option<&str>,
    fields: &Fields,
) -> Result<Host, Reason> {
    check(&EdgeRequest {
        version,
        method,
        target,
        authority,
        fields,
        ended: false,
    })
}

/// An HTTP/1.1 `GET`.
fn h1(target: &str, fields: &Fields) -> Result<Host, Reason> {
    at(Version::Http11, "GET", target, None, fields)
}

/// An HTTP/2 `GET` of `/`.
fn h2(authority: Option<&str>, fields: &Fields) -> Result<Host, Reason> {
    at(Version::Http2, "GET", "/", authority, fields)
}

fn name(n: &str) -> Host {
    Host::Name(n.into())
}

const HOST: (&str, &[u8]) = ("host", b"a.example.com");
const BAD: Result<Host, Reason> = Err(Reason::InvalidRequest);

#[test]
fn gw_136_a_length_without_a_body_gives_400_on_http2() {
    let with = |version, ended, length: &'static [u8]| {
        check(&EdgeRequest {
            version,
            method: "POST",
            target: "/",
            authority: None,
            fields: &[HOST, ("Content-Length", length)],
            ended,
        })
    };
    for length in [&b"10"[..], b"0010"] {
        assert_eq!(with(Version::Http2, true, length), BAD);
        assert!(with(Version::Http2, false, length).is_ok());
        assert!(with(Version::Http11, true, length).is_ok());
    }
    assert!(with(Version::Http2, true, b"0").is_ok());
    assert!(with(Version::Http2, true, b"00").is_ok());
}

#[test]
fn gw_47_smuggling_gives_400() {
    let chunked: (&str, &[u8]) = ("Transfer-Encoding", b"chunked");
    assert_eq!(h1("/", &[HOST, ("content-length", b"5"), chunked]), BAD);
    assert_eq!(h1("/", &[HOST, chunked, ("Content-Length", b"0")]), BAD);
    assert_eq!(
        h1("/", &[HOST, ("transfer-encoding", b"gzip, chunked")]),
        BAD
    );
    assert_eq!(
        at(Version::Http10, "POST", "/", None, &[HOST, chunked]),
        BAD
    );
    // The rule behind them.
    assert_eq!(h1("/", &[HOST, chunked, chunked]), BAD);
    assert_eq!(
        h1("/", &[HOST, ("transfer-encoding", b"chunked, chunked")]),
        BAD
    );
    assert_eq!(h1("/", &[HOST, ("transfer-encoding", b"chunked;x=1")]), BAD);
    assert_eq!(h1("/", &[HOST, ("transfer-encoding", b"\"chunked\"")]), BAD);
    assert_eq!(h1("/", &[HOST, ("transfer-encoding", b"chunked,")]), BAD);
    assert_eq!(h1("/", &[HOST, ("transfer-encoding", b"identity")]), BAD);
    assert_eq!(h1("/", &[HOST, ("transfer-encoding", b"")]), BAD);
    assert_eq!(h2(Some("a.example.com"), &[chunked]), BAD);
    // Duplicate or malformed `Content-Length` is rejected even without `Transfer-Encoding`.
    assert_eq!(
        h1(
            "/",
            &[HOST, ("content-length", b"5"), ("Content-Length", b"10")]
        ),
        BAD
    );
    assert_eq!(
        h1(
            "/",
            &[HOST, ("content-length", b"5"), ("content-length", b"5")]
        ),
        BAD
    );
    assert_eq!(
        h2(
            Some("a.example.com"),
            &[("content-length", b"5"), ("content-length", b"5")]
        ),
        BAD
    );
    for bad_cl in [
        b"5, 10".as_slice(),
        b"+5",
        b"-1",
        b"abc",
        b"",
        b"   ",
        b"5 10",
        b"99999999999999999999999",
    ] {
        assert_eq!(h1("/", &[HOST, ("content-length", bad_cl)]), BAD);
        assert_eq!(
            h2(Some("a.example.com"), &[("content-length", bad_cl)]),
            BAD
        );
    }
    // One `chunked`, in any case and with OWS, passes; so does a valid `content-length` alone.
    let one = Ok(name("a.example.com"));
    assert_eq!(h1("/", &[HOST, chunked]), one);
    assert_eq!(h1("/", &[HOST, ("transfer-encoding", b" CHUNKED\t")]), one);
    assert_eq!(h1("/", &[HOST, ("content-length", b"5")]), one);
    assert_eq!(h1("/", &[HOST, ("content-length", b" 5\t")]), one);
    assert_eq!(
        at(
            Version::Http10,
            "POST",
            "/",
            None,
            &[HOST, ("content-length", b"5")]
        ),
        one
    );
}

#[test]
fn gw_47_a_method_over_64_bytes_gives_400() {
    for version in [Version::Http11, Version::Http2] {
        let check = |method: &str| at(version, method, "/", Some("a.example.com"), &[HOST]);
        assert!(check(&"M".repeat(64)).is_ok(), "64 bytes");
        assert_eq!(check(&"M".repeat(65)), BAD, "65 bytes");
    }
}

#[test]
fn gw_47_ambiguous_authority_gives_400() {
    assert_eq!(h1("/", &[HOST, ("Host", b"a.example.com")]), BAD);
    assert_eq!(h1("/", &[]), BAD);
    assert_eq!(h1("/", &[("host", b"exa mple")]), BAD);
    assert_eq!(
        h1("http://a.example.com/", &[("host", b"b.example.com")]),
        BAD
    );
    assert_eq!(
        h2(Some("a.example.com"), &[("host", b"b.example.com")]),
        BAD
    );
    // Without an authority at all, or one that is not a host.
    assert_eq!(at(Version::Http10, "GET", "/", None, &[]), BAD);
    assert_eq!(h1("/", &[("host", b"u@a.com")]), BAD);
    assert_eq!(h1("/", &[("host", b"")]), BAD);
    assert_eq!(h1("/", &[("host", b"(invalid)")]), BAD);
    assert_eq!(h1("/", &[("host", b"a.example.com\xff")]), BAD);
    assert_eq!(h2(None, &[]), BAD);
    assert_eq!(h2(Some(""), &[]), BAD);
    assert_eq!(h1("http://u@a.example.com/", &[HOST]), BAD);
    assert_eq!(h1("http:///x", &[HOST]), BAD);
    // An invalid `host` field next to a valid target authority.
    assert_eq!(h1("http://a.example.com/", &[("host", b"a example")]), BAD);
    assert_eq!(h2(Some("a.example.com"), &[("host", b"")]), BAD);
}

#[test]
fn gw_47_valid_authorities_pass() {
    assert_eq!(h2(None, &[("host", b"a.com")]), Ok(name("a.com")));
    assert_eq!(h2(Some("A.com:443"), &[]), Ok(name("a.com")));
    assert_eq!(
        h1("http://A.example.com:80/", &[("host", b"a.example.com.")]),
        Ok(name("a.example.com"))
    );
    assert_eq!(
        h2(Some("a.example.com"), &[("Host", b"A.EXAMPLE.COM:8080")]),
        Ok(name("a.example.com"))
    );
    assert_eq!(
        h1("/", &[("host", b"[::1]:8080")]),
        Ok(Host::Ip("::1".parse::<IpAddr>().unwrap()))
    );
    assert_eq!(
        at(Version::Http10, "GET", "http://a.com/x", None, &[]),
        Ok(name("a.com"))
    );
    // The target authority wins over `host` only when they agree; a query is not an authority.
    assert_eq!(h1("/x?u=http://b.com/", &[HOST]), Ok(name("a.example.com")));
}

#[test]
fn gw_47_ambiguous_paths_give_400() {
    for path in [
        "/a/../b",
        "/a/./b",
        "/..",
        "/.",
        "/a/..",
        "/a/%2e%2E/b",
        "/a/%2E/b",
        "/a/.%2e/b",
        "/a/%2e./b",
        "/a\\b",
        "/a%5cb",
        "/a%5Cb",
        "/a#b",
        "/a#?x",
        "http://a.example.com/a/../b",
        "http://a.example.com#x/b",
        "http://a.example.com#../admin",
        "http://a.example.com#frag",
    ] {
        assert_eq!(h1(path, &[HOST]), BAD, "{path:?}");
    }
    assert_eq!(
        at(
            Version::Http2,
            "GET",
            "/a/%2e%2e/b",
            Some("a.example.com"),
            &[]
        ),
        BAD
    );
    for bad_h2_path in [
        "http://other.example/admin",
        "http://a.example.com/admin",
        "",
        "relative/path",
        "*",
    ] {
        assert_eq!(
            at(
                Version::Http2,
                "GET",
                bad_h2_path,
                Some("a.example.com"),
                &[]
            ),
            BAD,
            "h2 :path {bad_h2_path:?}"
        );
    }
}

#[test]
fn gw_47_other_paths_pass_unchanged() {
    assert_eq!(
        at(Version::Http2, "OPTIONS", "*", Some("a.example.com"), &[]),
        Ok(name("a.example.com"))
    );
    for path in [
        "/a%2Fb",
        "/a//b",
        "/a/.b",
        "/a/..b",
        "/a/b.",
        "/a/...",
        "/a/%2e%2e%2e",
        "/a/%2",
        "/a/%",
        "/a?x=../b",
        "/a?x=%5c#y",
        "/é/ü",
        "/",
        "*",
        "http://a.example.com",
    ] {
        let target = path.to_string();
        let got = h1(&target, &[HOST]);
        assert_eq!(got, Ok(name("a.example.com")), "{path:?}");
        assert_eq!(target, path);
    }
}

#[test]
fn gw_78_dot_segments_with_a_parameter_give_400() {
    for path in [
        "/a/..;/b",
        "/a/.;/b",
        "/a/..;x/b",
        "/a/.;x=1/b",
        "/a/%2e%2e;x/b",
        "/a/%2E.;/b",
        "/a/..%3b/b",
        "/a/.%3Bx/b",
        "/..;",
        // The cut is at the first delimiter, `;` or `%3b`, whichever comes first.
        "/a/..;x;y/b",
        "/a/..%3bx;y/b",
        "/a/.;%3b/b",
        // `%2f` ends a segment for the dot test (#778).
        "/p/..%2fi",
        "/p/%2e%2e%2Fi",
        "/p/x%2f..%2f..%2fi",
    ] {
        assert_eq!(h1(path, &[HOST]), BAD, "{path:?}");
        assert_eq!(
            at(Version::Http2, "GET", path, Some("a.example.com"), &[]),
            BAD,
            "h2 {path:?}"
        );
    }
}

#[test]
fn gw_78_other_parameters_pass_unchanged() {
    for path in [
        "/a;v=1/b",
        "/a/b;c",
        "/a/;x/b",
        "/a/..b;c",
        "/a/...;/b",
        "/a/b?x=/..;/",
        "/a%2Fb",
        "/a/b%2fc",
    ] {
        // `check` reads the target only; GW-79 shows that the backend gets it unchanged.
        assert_eq!(h1(path, &[HOST]), Ok(name("a.example.com")), "{path:?}");
        assert_eq!(
            at(Version::Http2, "GET", path, Some("a.example.com"), &[]),
            Ok(name("a.example.com")),
            "h2 {path:?}"
        );
    }
}

#[test]
fn gw_47_upgrade_and_connect_give_501() {
    let unsupported = Err(Reason::Unsupported);
    assert_eq!(h1("/", &[HOST, ("Upgrade", b"websocket")]), unsupported);
    assert_eq!(
        h1(
            "/",
            &[
                HOST,
                ("connection", b"Upgrade, HTTP2-Settings"),
                ("upgrade", b"h2c")
            ]
        ),
        unsupported
    );
    assert_eq!(h1("/", &[HOST, ("upgrade", b"")]), unsupported);
    assert_eq!(
        at(
            Version::Http11,
            "CONNECT",
            "a.example.com:443",
            None,
            &[HOST]
        ),
        unsupported
    );
    assert_eq!(
        at(
            Version::Http2,
            "CONNECT",
            "",
            Some("a.example.com:443"),
            &[]
        ),
        unsupported
    );
    assert_eq!(
        h2(Some("a.example.com"), &[("upgrade", b"websocket")]),
        unsupported
    );
    // `connection: upgrade` alone is no upgrade; `connect` is not the method.
    assert_eq!(
        h1("/", &[HOST, ("connection", b"upgrade")]),
        Ok(name("a.example.com"))
    );
    assert_eq!(
        at(Version::Http11, "connect", "/", None, &[HOST]),
        Ok(name("a.example.com"))
    );
    // Framing comes first, then the tunnel, then the authority and the path.
    assert_eq!(
        at(
            Version::Http11,
            "CONNECT",
            "a.example.com:443",
            None,
            &[
                HOST,
                ("content-length", b"1"),
                ("transfer-encoding", b"chunked")
            ]
        ),
        BAD
    );
    assert_eq!(h1("/a/../b", &[("upgrade", b"websocket")]), unsupported);
}

#[test]
fn gw_47_strip_names() {
    for n in [
        "X-Mimic-Error",
        "x-mimic-endpoint",
        "Mimic-Load-Run",
        "x-mimic-",
        LOAD_RUN_FIELD,
    ] {
        assert!(strip_request(n), "{n}");
    }
    for n in [
        "x-mimicry",
        "mimic-load",
        "mimic-load-run-x",
        "x-mimic",
        "xx-mimic-a",
        "host",
        "é-mimic-a",
    ] {
        assert!(!strip_request(n), "{n}");
    }
    assert!(strip_response("x-mimic-origin"));
    assert!(strip_response("X-MIMIC-ENDPOINT"));
    assert!(!strip_response("mimic-load-run"));
    assert!(!strip_response("x-mimicry"));
}

// Properties: the edge is the internet-facing input check, so it gets any input.

/// A path built from the pieces that read in two ways, judged by an oracle written here: the
/// segments (`%2f` ends one too), each cut at its first `;` or `%3b`, with each `%2e` read as
/// a dot.
fn adversarial_path() -> impl Strategy<Value = String> {
    let piece = prop::sample::select(vec![
        "", ".", "..", "%2e", "%2E", "%2e%2E", ".%2e", "%2e.", "...", "a", ".a", "a.", "..a",
        "%2F", "%2f..", "%5c", "%5C", "%5", "%", "%2", "\\", "#", "é", "a%2eb", ";", "..;", ".;x",
        "%2e%2E;", "..%3b", ".%3Bx", "a;v", "...;", "..;x;y", "..%3bx;y", ".;%3b", "..%2fi",
        "%2E.%2F", "x%2f..",
    ]);
    // A segment of 1 or 2 pieces, so that one segment can hold two delimiters.
    let segment = prop::collection::vec(piece, 1..3).prop_map(|p| p.concat());
    (
        prop::collection::vec(segment, 0..6),
        prop::option::of(prop::sample::select(vec![
            "x=../b", "x=%5c", "#y", "", "a/./b",
        ])),
    )
        .prop_map(|(pieces, query)| {
            let mut path = format!("/{}", pieces.join("/"));
            if let Some(q) = query {
                path.push('?');
                path.push_str(q);
            }
            path
        })
}

fn oracle_ambiguous(target: &str) -> bool {
    let path = target.split('?').next().unwrap_or_default();
    let lower = path.to_ascii_lowercase();
    lower.contains('\\')
        || lower.contains('#')
        || lower.contains("%5c")
        || lower
            .split('/')
            .flat_map(|s| s.split("%2f"))
            .map(|s| s.split(';').next().unwrap_or_default())
            .map(|s| {
                s.split("%3b")
                    .next()
                    .unwrap_or_default()
                    .replace("%2e", ".")
            })
            .any(|s| s == "." || s == "..")
}

fn any_field() -> impl Strategy<Value = (String, Vec<u8>)> {
    let names = prop::sample::select(vec![
        "host",
        "Host",
        "HOST",
        "content-length",
        "Content-Length",
        "transfer-encoding",
        "Transfer-Encoding",
        "upgrade",
        "Upgrade",
        "connection",
        "x-mimic-error",
        "accept",
        "te",
    ]);
    let values = prop_oneof![
        prop::sample::select(vec![
            "a.example.com",
            "b.example.com",
            "A.EXAMPLE.COM.",
            "a.example.com:80",
            "chunked",
            "Chunked",
            " chunked ",
            "gzip, chunked",
            "chunked, chunked",
            "chunked;q=1",
            "\"chunked\"",
            "",
            "5",
            "websocket",
            "u@a.com",
            "[::1]",
            "10.0.0.1",
            "(invalid)",
        ])
        .prop_map(|v| v.as_bytes().to_vec()),
        prop::collection::vec(any::<u8>(), 0..12),
    ];
    (names.prop_map(String::from), values)
}

fn any_version() -> impl Strategy<Value = Version> {
    prop::sample::select(vec![Version::Http10, Version::Http11, Version::Http2])
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    #[test]
    fn gw_47_any_request_is_judged_without_panic(
        version in any_version(),
        method in prop::sample::select(vec!["GET", "POST", "CONNECT", "connect", ""]),
        target in prop_oneof![adversarial_path(), any::<String>(),
            prop::sample::select(vec!["http://a.example.com/x", "http://b.example.com", "*",
                "http://u@a.example.com/", "http://", "a.example.com:443", "http://[::1]/"])
                .prop_map(String::from)],
        authority in prop::option::of(prop_oneof![
            prop::sample::select(vec!["a.example.com", "A.example.com:443", "", "u@x", "[::1]:80"])
                .prop_map(String::from),
            any::<String>(),
        ]),
        fields in prop::collection::vec(any_field(), 0..6),
        ended in any::<bool>(),
    ) {
        let lines: Vec<(&str, &[u8])> = fields.iter().map(|(n, v)| (n.as_str(), v.as_slice())).collect();
        let req = EdgeRequest { version, method, target: &target, authority: authority.as_deref(), fields: &lines, ended };
        let got = check(&req);
        let named = |n: &str| lines.iter().filter(|(name, _)| name.eq_ignore_ascii_case(n)).count();
        // Field names in another case give the same answer.
        let upper: Vec<String> = fields.iter().map(|(n, _)| n.to_ascii_uppercase()).collect();
        let upper_lines: Vec<(&str, &[u8])> =
            upper.iter().zip(&fields).map(|(n, (_, v))| (n.as_str(), v.as_slice())).collect();
        prop_assert_eq!(&got, &check(&EdgeRequest { fields: &upper_lines, ..req }));
        let framing_bad = named("transfer-encoding") > 0
            && (named("content-length") > 0 || version != Version::Http11);
        if framing_bad {
            prop_assert_eq!(&got, &Err(Reason::InvalidRequest));
        }
        match &got {
            Ok(host) => {
                prop_assert!(method != "CONNECT" && named("upgrade") == 0);
                prop_assert!(named("host") <= 1);
                prop_assert!(version != Version::Http11 || named("host") == 1);
                // The path the route match reads (`split_target`) is judged.
                prop_assert!(!oracle_ambiguous(split_target(&target).0), "{:?}", target);
                if let Some((_, te)) = lines.iter().find(|(n, _)| n.eq_ignore_ascii_case("transfer-encoding")) {
                    prop_assert_eq!(named("transfer-encoding"), 1);
                    prop_assert!(te.trim_ascii().eq_ignore_ascii_case(b"chunked"), "{:?}", te);
                }
                // The host is the one of every authority the request carries.
                if let Some((_, value)) = lines.iter().find(|(n, _)| n.eq_ignore_ascii_case("host")) {
                    let field = std::str::from_utf8(value).ok().and_then(request_host);
                    prop_assert_eq!(field.as_ref(), Some(host));
                }
                if version == Version::Http2 && let Some(a) = &authority {
                    let from_authority = request_host(a);
                    prop_assert_eq!(from_authority.as_ref(), Some(host));
                }
            }
            Err(reason) => prop_assert!(matches!(reason, Reason::InvalidRequest | Reason::Unsupported)),
        }
    }

    #[test]
    fn gw_47_the_path_rule_matches_its_oracle(path in adversarial_path()) {
        let got = h1(&path, &[HOST]);
        let want = if oracle_ambiguous(&path) { BAD } else { Ok(name("a.example.com")) };
        prop_assert_eq!(got, want, "{:?}", path);
    }

    #[test]
    fn gw_47_strip_matches_its_oracle(n in "[xXmM][-a-zA-Z]{0,16}|.{0,12}") {
        let lower = n.to_ascii_lowercase();
        let signal = lower.starts_with("x-mimic-");
        prop_assert_eq!(strip_response(&n), signal);
        prop_assert_eq!(strip_request(&n), signal || lower == "mimic-load-run");
    }
}
