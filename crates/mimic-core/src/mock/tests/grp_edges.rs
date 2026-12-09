//! GRP-66 to GRP-68 and GRP-71 (core part): the edges of the gRPC replay (spec §8, #489).

use super::*;

/// A unary call of `media` whose answer holds `headers` and `trailers`.
fn call_with(
    media: &str,
    request: &str,
    headers: &[(&str, &str)],
    trailers: &[(&str, &str)],
) -> Ex {
    let mut c = ex("POST", "/pkg.Svc/Get", 200)
        .req_header("content-type", media)
        .resp_header("content-type", "application/grpc");
    for (name, value) in headers {
        c = c.resp_header(name, value);
    }
    c.req_body = Some(framed(request));
    c.resp_body = Some(framed(r#"{"1":"x"}"#));
    c.resp_trailers = pairs(trailers);
    c.grpc = true;
    c
}

fn answer_of_call(c: Ex) -> (Index, Response) {
    let index = index(&record(&[c]));
    let (_, response) = ask(&index, &grpc_req("/pkg.Svc/Get", None)).expect("an answer");
    (index, response)
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(n, v)| (n.to_string(), v.to_string()))
        .collect()
}

#[test]
fn grp_66_the_encoding_headers_are_not_replayed_with_an_uncompressed_frame() {
    let (_, response) = answer_of_call(call_with(
        "application/grpc",
        r#"{"1":"q"}"#,
        &[
            ("grpc-encoding", "gzip"),
            ("x-neutral", "v"),
            ("grpc-accept-encoding", "gzip"),
        ],
        &[("grpc-status", "0"), ("grpc-encoding", "gzip")],
    ));
    assert_eq!(
        response.trailers,
        pairs(&[("grpc-status", "0")]),
        "the encodings are not trailers either"
    );
    assert_eq!(header(&response, "grpc-encoding"), None);
    assert_eq!(header(&response, "grpc-accept-encoding"), None);
    assert_eq!(header(&response, "x-neutral"), Some("v"));
    // The frame is plain: flag 0, whatever the sample's server did.
    assert_eq!(response.body()[0], 0);
    assert_eq!(response.body(), framed(r#"{"1":"x"}"#));
    let names: Vec<&str> = response.headers.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "content-type",
            "x-neutral",
            "content-length",
            "x-mimic-match"
        ]
    );
}

fn family_index(media: &str, volatile: bool) -> Index {
    let mut calls = Vec::new();
    if volatile {
        // Field 2 changes at every call: the endpoint lists it as volatile.
        for n in 0..4 {
            let message = format!(r#"{{"1":"a","2":"v{n}"}}"#);
            calls.push(call_with(media, &message, &[], &[("grpc-status", "0")]));
        }
    } else {
        let mut first = call_with(media, r#"{"1":"a"}"#, &[], &[("grpc-status", "0")]);
        first.resp_body = Some(framed(r#"{"1":"first"}"#));
        let mut second = call_with(media, r#"{"1":"b"}"#, &[], &[("grpc-status", "0")]);
        second.resp_body = Some(framed(r#"{"1":"second"}"#));
        calls = vec![first, second];
    }
    index(&record(&calls))
}

fn tier_of(index: &Index, media: &str, body: &str) -> (Tier, String) {
    let mut r = grpc_req("/pkg.Svc/Get", Some(framed(body)));
    r.headers.clear();
    r = r.header("content-type", media);
    let (tier, response) = ask(index, &r).expect("an answer");
    (tier, unframed(response.body())["1"].to_string())
}

#[test]
fn grp_67_the_grpc_media_types_match_as_one() {
    for (recorded, asked) in [
        ("application/grpc", "application/grpc+proto"),
        ("application/grpc", "Application/GRPC"),
        ("application/grpc+proto", "application/grpc"),
        ("application/grpc+proto", "application/grpc; charset=x"),
    ] {
        let index = family_index(recorded, false);
        assert_eq!(
            tier_of(&index, asked, r#"{"1":"b"}"#),
            (Tier::Exact, "\"second\"".to_string()),
            "{recorded} asked as {asked}"
        );
    }
}

#[test]
fn grp_67_a_volatile_field_of_the_family_is_left_out_under_the_other_name() {
    let index = family_index("application/grpc+proto", true);
    assert_eq!(
        tier_of(&index, "application/grpc", r#"{"1":"a","2":"never-seen"}"#).0,
        Tier::Exact
    );
}

#[test]
fn grp_67_a_json_message_is_not_read() {
    let index = family_index("application/grpc", false);
    assert_eq!(
        tier_of(&index, "application/grpc+json", r#"{"1":"b"}"#).0,
        Tier::Fallback
    );
}

#[test]
fn grp_68_an_invalid_trailer_is_dropped_and_grpc_status_stays_valid() {
    let (index, response) = answer_of_call(call_with(
        "application/grpc",
        r#"{"1":"q"}"#,
        &[],
        &[("grpc-status", "5"), ("x-bad", "a\nb"), ("x-neutral", "v")],
    ));
    assert_eq!(
        response.trailers,
        pairs(&[("grpc-status", "5"), ("x-neutral", "v")])
    );
    assert_eq!(index.invalid_trailers(), ["x-bad"]);
}

#[test]
fn grp_68_an_invalid_status_gives_the_header_status_else_zero() {
    for bad in ["5\n", "abc", "12345678901", "", "+5"] {
        let (index, response) = answer_of_call(call_with(
            "application/grpc",
            r#"{"1":"q"}"#,
            &[],
            &[("grpc-status", bad)],
        ));
        assert_eq!(
            response.trailers,
            pairs(&[("grpc-status", "0")]),
            "status {bad:?}"
        );
        assert_eq!(index.invalid_trailers(), ["grpc-status"], "status {bad:?}");
    }
    // A trailers-only answer: the response header holds a valid status, the trailer is bad.
    let mut c = call_with(
        "application/grpc",
        r#"{"1":"q"}"#,
        &[],
        &[("grpc-status", "x\n")],
    );
    c.resp_body = None;
    c.resp_headers.push(("grpc-status".into(), "7".into()));
    let (_, response) = answer_of_call(c);
    assert_eq!(response.trailers, pairs(&[("grpc-status", "7")]));
}

#[test]
fn grp_68_a_set_without_an_invalid_trailer_reports_none() {
    let (index, _) = answer_of_call(call_with(
        "application/grpc",
        r#"{"1":"q"}"#,
        &[],
        &[("grpc-status", "0"), ("grpc-message", "ok")],
    ));
    assert!(index.invalid_trailers().is_empty());
}

#[test]
fn grp_71_the_offsets_of_a_stream_stop_at_300_seconds_from_the_head() {
    assert_eq!(
        latency::offsets(&[200_000, 200_000], 100),
        [200_000, 300_000]
    );
    assert_eq!(latency::offsets(&[400_000, 1], 100), [300_000, 300_000]);
}

#[test]
fn grp_70_a_mixed_case_request_content_type_still_records_the_trailers() {
    // The recorder keeps the trailers of a gRPC call only (spec §6.4): the call is told by its
    // request `content-type`, whatever its case.
    let (index, response) = answer_of_call(call_with(
        "Application/GRPC",
        r#"{"1":"q"}"#,
        &[],
        &[("grpc-status", "5"), ("x-neutral", "v")],
    ));
    assert_eq!(
        response.trailers,
        pairs(&[("grpc-status", "5"), ("x-neutral", "v")])
    );
    assert!(index.invalid_trailers().is_empty());
}
