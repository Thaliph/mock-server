//! GRP-49, GRP-50, GRP-59 (#462): the reflection messages and the rounds of a lookup, driven
//! by a fake server without I/O.

use std::collections::{BTreeMap, BTreeSet};

use mimic_core::grpc::frame::{Parser, encode_frame};
use mimic_core::grpc::redact::{Direction, FieldNames};
use mimic_core::grpc::reflection::{
    Action, Answer, Files, Lookup, LookupResult, MAX_RESPONSE_BYTES, ReflectionError, Request,
    Response, Round, Version,
};
use mimic_core::grpc::schema::Schema;
use mimic_core::grpc::wire::{Message, Value};
use proptest::prelude::*;

mod common;

use common::proto::{
    file, len, padded, response_error, response_files, response_services, users_files, var,
};

fn fixture(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/grpc-reflection/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&path).expect("the fixture exists")
}

fn frame(payload: &[u8]) -> Vec<u8> {
    encode_frame(false, payload).expect("a small payload")
}

fn ok(body: &[u8]) -> Answer<'_> {
    Answer {
        http_status: 200,
        grpc_status: Some("0"),
        body,
    }
}

/// The text of a request value, whatever the wire reader made of its bytes.
fn text(value: &Value) -> String {
    let bytes = match value {
        Value::Str(text) => text.as_bytes().to_vec(),
        Value::Bytes(bytes) => bytes.clone(),
        Value::Message(inner) => inner.encode().expect("encodes"),
        other => panic!("a request field is length-delimited, not {other:?}"),
    };
    String::from_utf8(bytes).expect("a request names in UTF-8")
}

/// The requests of a round: the field number and the string of each frame.
fn requests(round: &Round) -> Vec<(u32, String)> {
    let mut parser = Parser::new();
    let pushed = parser.push(&round.body);
    assert_eq!(pushed.error, None);
    assert_eq!(parser.finish(), Ok(()));
    pushed
        .frames
        .iter()
        .map(|frame| {
            assert!(!frame.compressed);
            let message = Message::decode(&frame.payload).expect("a request decodes");
            assert_eq!(message.fields.len(), 1);
            (message.fields[0].number, text(&message.fields[0].value))
        })
        .collect()
}

/// A fake reflection server: the listed services, the files answered for a symbol or a file
/// name, and the names answered with an `error_response`.
#[derive(Default)]
struct World {
    services: Vec<String>,
    files: BTreeMap<String, Vec<Vec<u8>>>,
    errors: BTreeSet<String>,
}

impl World {
    fn with_services(names: &[&str]) -> World {
        World {
            services: names.iter().map(|n| n.to_string()).collect(),
            ..World::default()
        }
    }

    fn answers(mut self, name: &str, files: Vec<Vec<u8>>) -> World {
        self.files.insert(name.to_string(), files);
        self
    }
}

/// The body that answers the requests of `round`: one response frame per request.
fn serve(round: &Round, world: &World) -> Vec<u8> {
    let mut body = Vec::new();
    for (number, name) in requests(round) {
        let payload = match number {
            7 => {
                let names: Vec<&str> = world.services.iter().map(String::as_str).collect();
                response_services(&names)
            }
            3 | 4 => match world.files.get(&name) {
                Some(files) if !world.errors.contains(&name) => {
                    let files: Vec<&[u8]> = files.iter().map(Vec::as_slice).collect();
                    response_files(&files)
                }
                _ => response_error(),
            },
            other => panic!("no request has the field {other}"),
        };
        body.extend(frame(&payload));
    }
    body
}

/// Answers each round from `world` with status 200 and `grpc-status` 0, until the lookup ends.
fn drive(world: &World) -> (Vec<Round>, Result<Files, LookupResult>) {
    let mut lookup = Lookup::new();
    let mut rounds = Vec::new();
    for _ in 0..16 {
        match lookup.next() {
            Action::Send(round) => {
                let body = serve(&round, world);
                rounds.push(round);
                lookup.answer(ok(&body));
            }
            Action::Done(result) => return (rounds, result),
        }
    }
    panic!("the lookup does not end");
}

fn names(files: &Files) -> Vec<&str> {
    files.iter().map(|(name, _)| name).collect()
}

fn list_round(version: Version) -> Action {
    Action::Send(Round {
        version,
        body: frame(&[0x3a, 0]),
    })
}

/// A lookup after round 1 listed `services`, waiting for round 2.
fn at_round_2(services: &[&str]) -> Lookup {
    let mut lookup = Lookup::new();
    lookup.next();
    lookup.answer(ok(&frame(&response_services(services))));
    assert!(matches!(lookup.next(), Action::Send(_)));
    lookup
}

#[test]
fn grp_49_requests_encode_to_the_fixtures() {
    assert_eq!(
        Request::ListServices.encode().expect("encodes"),
        fixture("list_services.binpb")
    );
    assert_eq!(
        Request::FileContainingSymbol("pkg.Users")
            .encode()
            .expect("encodes"),
        fixture("file_containing_symbol.binpb")
    );
    assert_eq!(
        Request::FileByFilename("a.proto")
            .encode()
            .expect("encodes"),
        fixture("file_by_filename.binpb")
    );
}

#[test]
fn grp_49_responses_read_back_as_the_fixtures() {
    let services = fixture("list_services_response.binpb");
    let listed = [
        "pkg.Users",
        "pkg.Admin",
        "grpc.reflection.v1.ServerReflection",
    ];
    assert_eq!(services, response_services(&listed));
    assert_eq!(
        Response::decode(&services),
        Ok(Response::Services(
            listed.iter().map(|n| n.to_string()).collect()
        ))
    );
    let a = b"\n\x07a.proto".to_vec();
    let b = b"\n\x07b.proto\x1a\x07a.proto".to_vec();
    let files = fixture("file_descriptor_response.binpb");
    assert_eq!(files, response_files(&[&a, &b]));
    assert_eq!(b, file("b.proto", &["a.proto"]));
    assert_eq!(Response::decode(&files), Ok(Response::Files(vec![a, b])));
    let error = fixture("error_response.binpb");
    assert_eq!(error, response_error());
    assert_eq!(Response::decode(&error), Ok(Response::Error));
}

#[test]
fn grp_49_unknown_fields_are_skipped() {
    let extra = [var(99, 1), len(98, b"x")].concat();
    // Fields 1 and 2 are not read: an original_request that is not a message is skipped.
    let head = [len(1, b"host"), len(2, &[0xff])].concat();
    let service = |name: &str| len(1, &[len(1, name.as_bytes()), extra.clone()].concat());
    let services = [
        head.clone(),
        len(
            6,
            &[
                service("pkg.Users"),
                extra.clone(),
                service("pkg.Admin"),
                service("grpc.reflection.v1.ServerReflection"),
            ]
            .concat(),
        ),
        extra.clone(),
    ]
    .concat();
    let files = [
        head.clone(),
        len(
            4,
            &[
                len(1, b"\n\x07a.proto"),
                extra.clone(),
                len(1, b"\n\x07b.proto\x1a\x07a.proto"),
            ]
            .concat(),
        ),
        extra.clone(),
    ]
    .concat();
    let error = [
        head.clone(),
        len(
            7,
            &[var(1, 5), extra.clone(), len(2, b"not found")].concat(),
        ),
        extra.clone(),
    ]
    .concat();
    for (with_extra, name) in [
        (services, "list_services_response.binpb"),
        (files, "file_descriptor_response.binpb"),
        (error, "error_response.binpb"),
    ] {
        let expected = Response::decode(&fixture(name)).expect("the fixture reads");
        assert_eq!(Response::decode(&with_extra), Ok(expected), "{name}");
    }
    assert_eq!(Response::decode(&extra), Ok(Response::Other));
    assert_eq!(Response::decode(&[]), Ok(Response::Other));
}

#[test]
fn grp_49_the_last_response_field_decides_and_a_repeat_appends() {
    let a = response_services(&["pkg.A"]);
    let b = response_services(&["pkg.B"]);
    assert_eq!(
        Response::decode(&[a.clone(), b].concat()),
        Ok(Response::Services(vec!["pkg.A".into(), "pkg.B".into()]))
    );
    assert_eq!(
        Response::decode(&[a.clone(), response_error()].concat()),
        Ok(Response::Error)
    );
    // Field 5 (all_extension_numbers_response) is not read: the response is another kind.
    assert_eq!(
        Response::decode(&[a, len(5, b"")].concat()),
        Ok(Response::Other)
    );
}

#[test]
fn grp_49_malformed_responses_are_errors() {
    let malformed: [Vec<u8>; 5] = [
        vec![0xff],
        vec![0x30, 0x01],
        len(6, &len(1, &var(1, 1))),
        len(7, &len(1, b"")),
        len(6, &len(1, &len(1, &[0xff]))),
    ];
    for bytes in &malformed {
        assert_eq!(
            Response::decode(bytes),
            Err(ReflectionError::Malformed),
            "{bytes:02x?}"
        );
    }
    let listed = response_services(&["pkg.A"]);
    let over = padded(&listed, MAX_RESPONSE_BYTES + 1);
    assert_eq!(over.len(), MAX_RESPONSE_BYTES + 1);
    assert_eq!(Response::decode(&over), Err(ReflectionError::TooLarge));
    let exact = padded(&listed, MAX_RESPONSE_BYTES);
    assert_eq!(exact.len(), MAX_RESPONSE_BYTES);
    assert_eq!(
        Response::decode(&exact),
        Ok(Response::Services(vec!["pkg.A".into()]))
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn grp_49_no_input_panics(bytes in proptest::collection::vec(any::<u8>(), 0..4096)) {
        prop_assert_eq!(Response::decode(&bytes), Response::decode(&bytes));
    }
}

#[test]
fn grp_49_labels_and_paths() {
    assert_eq!(
        Version::V1.path(),
        "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo"
    );
    assert_eq!(
        Version::V1Alpha.path(),
        "/grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo"
    );
    assert_eq!(
        (Version::V1.label(), Version::V1Alpha.label()),
        ("v1", "v1alpha")
    );
    let labels = [
        LookupResult::Loaded,
        LookupResult::Unavailable,
        LookupResult::Timeout,
        LookupResult::TooLarge,
        LookupResult::Invalid,
        LookupResult::Limit,
    ]
    .map(LookupResult::label);
    assert_eq!(
        labels,
        [
            "loaded",
            "unavailable",
            "timeout",
            "too_large",
            "invalid",
            "limit"
        ]
    );
}

#[test]
fn grp_50_round_1_asks_list_services_on_v1() {
    assert_eq!(Lookup::new().next(), list_round(Version::V1));
    assert_eq!(Lookup::new().remaining(), MAX_RESPONSE_BYTES);
}

#[test]
fn grp_59_v1alpha_after_unimplemented_or_404() {
    let unimplemented = Answer {
        http_status: 200,
        grpc_status: Some("12"),
        body: b"",
    };
    let not_found = Answer {
        http_status: 404,
        grpc_status: None,
        body: b"<html>",
    };
    for first in [unimplemented, not_found] {
        let mut lookup = Lookup::new();
        lookup.next();
        lookup.answer(first);
        assert_eq!(lookup.next(), list_round(Version::V1Alpha));
        assert_eq!(lookup.remaining(), MAX_RESPONSE_BYTES - first.body.len());
        lookup.answer(unimplemented);
        assert_eq!(lookup.next(), Action::Done(Err(LookupResult::Unavailable)));
    }
    // The fallback version is kept by the files.
    let mut lookup = Lookup::new();
    lookup.next();
    lookup.answer(unimplemented);
    lookup.next();
    lookup.answer(ok(&frame(&response_services(&["pkg.A"]))));
    let Action::Send(round) = lookup.next() else {
        panic!("round 2 is sent");
    };
    assert_eq!(round.version, Version::V1Alpha);
    lookup.answer(ok(&frame(&response_files(&[&file("a.proto", &[])]))));
    let Action::Done(Ok(files)) = lookup.next() else {
        panic!("the lookup loads");
    };
    assert_eq!(files.version(), Version::V1Alpha);
}

#[test]
fn grp_50_failures_map_to_their_results() {
    let listed = frame(&response_services(&["pkg.A"]));
    let round_1 = |answer: Answer<'_>| {
        let mut lookup = Lookup::new();
        lookup.next();
        lookup.answer(answer);
        lookup.next()
    };
    let with = |http_status, grpc_status, body| Answer {
        http_status,
        grpc_status,
        body,
    };
    let compressed = encode_frame(true, &response_services(&["pkg.A"])).expect("small");
    let cases: [(Answer<'_>, LookupResult); 7] = [
        (with(500, Some("0"), &listed), LookupResult::Unavailable),
        (with(200, Some("13"), &listed), LookupResult::Unavailable),
        (with(200, None, &listed), LookupResult::Unavailable),
        (
            with(200, Some("0"), &[2, 0, 0, 0, 0]),
            LookupResult::Invalid,
        ),
        (
            with(200, Some("0"), &listed[..listed.len() - 1]),
            LookupResult::Invalid,
        ),
        (with(200, Some("0"), &compressed), LookupResult::Invalid),
        // A frame announcing 1 MiB + 1 byte.
        (
            with(200, Some("0"), &[0, 0, 0x10, 0, 1]),
            LookupResult::TooLarge,
        ),
    ];
    for (answer, result) in cases {
        assert_eq!(round_1(answer), Action::Done(Err(result)), "{answer:?}");
    }
    let mut lookup = at_round_2(&["pkg.A"]);
    lookup.answer(with(200, Some("12"), b""));
    assert_eq!(lookup.next(), Action::Done(Err(LookupResult::Unavailable)));
    let mut lookup = at_round_2(&["pkg.A"]);
    lookup.answer(ok(&frame(&response_files(&[&[0xff]]))));
    assert_eq!(lookup.next(), Action::Done(Err(LookupResult::Invalid)));
}

#[test]
fn grp_50_a_frame_over_256_kib_is_read() {
    // The reflection parser takes frames up to the budget, not the 256 KiB of a message.
    let payload = padded(&response_files(&[&file("a.proto", &[])]), 300 * 1024);
    let mut body = vec![0];
    body.extend(u32::try_from(payload.len()).expect("fits").to_be_bytes());
    body.extend(&payload);
    let mut lookup = at_round_2(&["pkg.A"]);
    lookup.answer(ok(&body));
    let Action::Done(Ok(files)) = lookup.next() else {
        panic!("the lookup loads");
    };
    assert_eq!(names(&files), ["a.proto"]);
}

#[test]
fn grp_50_round_2_asks_each_service_in_byte_order_without_reflection() {
    let world = World::with_services(&[
        "z.Z",
        "grpc.reflection.v1.ServerReflection",
        "grpc.reflection.v1alpha.ServerReflection",
        "a.A",
        "m.M",
        "a.A",
    ]);
    let (rounds, result) = drive(&world);
    assert_eq!(rounds.len(), 2);
    assert_eq!(rounds[1].version, Version::V1);
    assert_eq!(
        requests(&rounds[1]),
        [(4, "a.A".into()), (4, "m.M".into()), (4, "z.Z".into())]
    );
    // Every service answered with an error: nothing is held, and that is not a failure.
    assert_eq!(result.map(|files| files.len()), Ok(0));
}

#[test]
fn grp_50_round_2_asks_the_first_64_of_65_services() {
    let services: Vec<String> = (0..65).rev().map(|i| format!("s{i:02}")).collect();
    let listed: Vec<&str> = services.iter().map(String::as_str).collect();
    let (rounds, _) = drive(&World::with_services(&listed));
    let expected: Vec<(u32, String)> = (0..64).map(|i| (4, format!("s{i:02}"))).collect();
    assert_eq!(requests(&rounds[1]), expected);
}

#[test]
fn grp_50_round_3_asks_only_missing_imports() {
    let a = file("a.proto", &[]);
    let a_other = [file("a.proto", &[]), len(2, b"other")].concat();
    let world = World::with_services(&["pkg.S"])
        .answers(
            "pkg.S",
            vec![file("f0", &["a.proto", "b.proto"]), a.clone()],
        )
        .answers("b.proto", vec![file("b.proto", &[]), a_other]);
    let (rounds, result) = drive(&world);
    assert_eq!(rounds.len(), 3);
    assert_eq!(requests(&rounds[2]), [(3, "b.proto".into())]);
    let files = result.expect("the lookup loads");
    assert_eq!(names(&files), ["a.proto", "b.proto", "f0"]);
    let held: BTreeMap<&str, &[u8]> = files.iter().collect();
    assert_eq!(held["a.proto"], a.as_slice());
}

#[test]
fn grp_50_an_import_chain_stops_after_6_dependency_rounds() {
    let mut world = World::with_services(&["pkg.S"]).answers("pkg.S", vec![file("f0", &["f1"])]);
    for i in 1..=8 {
        let next = format!("f{}", i + 1);
        let deps: Vec<&str> = if i < 8 { vec![next.as_str()] } else { vec![] };
        world = world.answers(&format!("f{i}"), vec![file(&format!("f{i}"), &deps)]);
    }
    let (rounds, result) = drive(&world);
    assert_eq!(rounds.len(), 8);
    for (k, round) in rounds[2..].iter().enumerate() {
        assert_eq!(requests(round), [(3, format!("f{}", k + 1))]);
    }
    let files = result.expect("the lookup keeps the files received");
    assert_eq!(names(&files), ["f0", "f1", "f2", "f3", "f4", "f5", "f6"]);
}

#[test]
fn grp_50_an_error_response_leaves_the_service_out() {
    let mut world = World::with_services(&["pkg.A", "pkg.B"])
        .answers("pkg.A", vec![file("a.proto", &[])])
        .answers("pkg.B", vec![file("b.proto", &[])]);
    world.errors.insert("pkg.B".into());
    let (rounds, result) = drive(&world);
    assert_eq!(rounds.len(), 2);
    let files = result.expect("an error response is not a failure");
    assert_eq!(names(&files), ["a.proto"]);
}

#[test]
fn grp_50_257_files_are_too_large() {
    let distinct: Vec<Vec<u8>> = (0..257).map(|i| file(&format!("f{i:03}"), &[])).collect();
    let world = World::with_services(&["pkg.A"]).answers("pkg.A", distinct.clone());
    assert_eq!(drive(&world).1, Err(LookupResult::TooLarge));
    // 256 distinct names and a second copy of one: the copy is not counted.
    let mut at_bound = distinct[..256].to_vec();
    at_bound.push(distinct[0].clone());
    let world = World::with_services(&["pkg.A"]).answers("pkg.A", at_bound);
    let files = drive(&world).1.expect("256 files are read");
    assert_eq!(files.len(), 256);
}

/// A round 2 body of exactly `total` bytes: one file, then responses of padding, every frame
/// at most 256 KiB.
fn budget_body(total: usize) -> Vec<u8> {
    const FRAMES: usize = 5;
    let payloads = total - 5 * FRAMES;
    let each = payloads / FRAMES;
    let mut body = Vec::new();
    for i in 0..FRAMES {
        let size = if i == FRAMES - 1 {
            payloads - each * (FRAMES - 1)
        } else {
            each
        };
        let base = if i == 0 {
            response_files(&[&file("f.proto", &[])])
        } else {
            Vec::new()
        };
        body.extend(frame(&padded(&base, size)));
    }
    assert_eq!(body.len(), total);
    body
}

#[test]
fn grp_50_the_budget_is_1_mib_of_answered_bytes() {
    for (extra, expected) in [(1, None), (0, Some(1))] {
        let mut lookup = Lookup::new();
        lookup.next();
        let listed = frame(&response_services(&["pkg.A"]));
        lookup.answer(ok(&listed));
        assert_eq!(lookup.remaining(), MAX_RESPONSE_BYTES - listed.len());
        assert!(matches!(lookup.next(), Action::Send(_)));
        let body = budget_body(lookup.remaining() + extra);
        lookup.answer(ok(&body));
        match (lookup.next(), expected) {
            (Action::Done(Err(LookupResult::TooLarge)), None) => {}
            (Action::Done(Ok(files)), Some(n)) => {
                assert_eq!(files.len(), n);
                assert_eq!(lookup.remaining(), 0);
            }
            (other, _) => panic!("{extra} byte(s) over the budget: {other:?}"),
        }
    }
}

#[test]
fn grp_50_done_is_final() {
    let listed = frame(&response_services(&["pkg.A"]));
    // An answer with no round waiting changes nothing.
    let mut lookup = Lookup::new();
    lookup.answer(ok(&listed));
    assert_eq!(lookup.remaining(), MAX_RESPONSE_BYTES);
    assert_eq!(lookup.next(), list_round(Version::V1));
    lookup.answer(ok(&[2, 0, 0, 0, 0]));
    let done = Action::Done(Err(LookupResult::Invalid));
    assert_eq!(lookup.next(), done);
    lookup.answer(ok(&listed));
    assert_eq!(lookup.next(), done);
    assert_eq!(lookup.next(), done);
}

#[test]
fn grp_50_files_debug_shows_no_name() {
    let world = World::with_services(&["pkg.A"]).answers("pkg.A", vec![file("secret.proto", &[])]);
    let files = drive(&world).1.expect("loads");
    let debug = format!("{files:?}");
    assert_eq!(debug, "Files { version: V1, files: 1 }");
}

#[test]
fn grp_50_the_methods_of_an_error_service_have_no_names() {
    let mut world =
        World::with_services(&["pkg.Users", "pkg.Gone"]).answers("pkg.Users", users_files());
    world.errors.insert("pkg.Gone".into());
    let files = drive(&world).1.expect("an error response is not a failure");
    let schema = Schema::read(files.iter().map(|(_, bytes)| bytes)).expect("the files read");
    let call = Message::from_json(&serde_json::json!({"1": "ann"})).expect("a decoded form");
    assert_eq!(
        schema.names("/pkg.Gone/Call", Direction::Request, &call),
        FieldNames::new()
    );
    assert_eq!(
        schema.names("/pkg.Users/Get", Direction::Request, &call),
        FieldNames::from([(vec![1], "name".to_string())])
    );
}

#[test]
fn grp_50_imports_are_capped_and_overlong_deps_skipped() {
    // 260 distinct dependencies + one >128-byte dependency: at most MAX_FILES (256) asked in
    // byte order, overlong name skipped, and Round.body <= 64 KiB.
    let too_long = format!("{}.proto", "x".repeat(128));
    let deps_owned: Vec<String> = (0..260).map(|i| format!("d{i:03}.proto")).collect();
    let mut dep_refs: Vec<&str> = deps_owned.iter().map(String::as_str).collect();
    dep_refs.push(&too_long);
    let root = file("root.proto", &dep_refs);

    let mut world = World::with_services(&["pkg.A"]).answers("pkg.A", vec![root]);
    for d in &deps_owned {
        world.errors.insert(d.clone());
    }
    let (rounds, result) = drive(&world);
    assert!(result.is_ok());
    assert_eq!(rounds.len(), 3);
    assert!(rounds[2].body.len() <= 64 * 1024);

    let mut asked = Vec::new();
    let mut parser = Parser::with_max(MAX_RESPONSE_BYTES);
    for frame in parser.push(&rounds[2].body).frames {
        let msg = Message::decode(&frame.payload).expect("request decodes");
        if let Some(Value::Str(name)) = msg.fields.first().map(|f| &f.value) {
            asked.push(name.clone());
        }
    }
    assert_eq!(asked.len(), 256);
    assert_eq!(asked.first().map(String::as_str), Some("d000.proto"));
    assert_eq!(asked.last().map(String::as_str), Some("d255.proto"));
    assert!(!asked.contains(&too_long));
}

/// One answer of the property test: random bytes, a 404, or a response of the small world.
fn answer_strategy() -> impl Strategy<Value = (u16, Vec<u8>)> {
    let name = proptest::sample::select(vec!["a", "b", "c", "d"]);
    prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..64).prop_map(|b| (200, b)),
        Just((404, Vec::new())),
        proptest::collection::vec(name.clone(), 0..4)
            .prop_map(|names| (200, frame(&response_services(&names)))),
        proptest::collection::vec((name.clone(), proptest::collection::vec(name, 0..3)), 0..4)
            .prop_map(|files| {
                let files: Vec<Vec<u8>> = files.iter().map(|(n, deps)| file(n, deps)).collect();
                let refs: Vec<&[u8]> = files.iter().map(Vec::as_slice).collect();
                (200, frame(&response_files(&refs)))
            }),
    ]
}

fn run(answers: &[(u16, Vec<u8>)]) -> Vec<Action> {
    let mut lookup = Lookup::new();
    let mut actions = Vec::new();
    let mut answers = answers.iter().cycle();
    loop {
        let action = lookup.next();
        actions.push(action.clone());
        if let Action::Done(_) = action {
            return actions;
        }
        assert!(actions.len() <= 9, "more than 9 rounds");
        let (status, body) = answers.next().expect("cycled");
        lookup.answer(Answer {
            http_status: *status,
            grpc_status: Some("0"),
            body,
        });
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn grp_49_any_answers_end_within_9_rounds(
        answers in proptest::collection::vec(answer_strategy(), 1..10),
    ) {
        let actions = run(&answers);
        prop_assert!(actions.iter().filter(|a| matches!(a, Action::Send(_))).count() <= 9);
        prop_assert_eq!(&actions, &run(&answers));
    }
}
