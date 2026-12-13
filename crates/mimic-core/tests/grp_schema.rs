//! GRP-51, GRP-53 (#462): the bounded schema reader of the reflection files, and the field
//! names of a decoded message.

use mimic_core::grpc::redact::{Direction, FieldNames};
use mimic_core::grpc::reflection::{LookupResult, MAX_FILES};
use mimic_core::grpc::schema::{
    MAX_FIELD_DECLS, MAX_MESSAGE_TYPES, MAX_METHODS, MAX_NAME_LEN, MAX_NESTING, Schema, SchemaError,
};
use mimic_core::grpc::wire::{Field, Message, Value};
use proptest::prelude::*;
use serde_json::json;

mod common;

use common::proto::{
    field, file_proto, len, message, method, service, tag, users_files, var, varint,
};

/// `TYPE_STRING` and `TYPE_MESSAGE` of `FieldDescriptorProto.Type`.
const STRING: Option<u64> = Some(9);
const MESSAGE: Option<u64> = Some(11);

fn users() -> Schema {
    let files = users_files();
    Schema::read(files.iter().map(Vec::as_slice)).expect("the fixture reads")
}

fn read(files: &[Vec<u8>]) -> Result<Schema, SchemaError> {
    Schema::read(files.iter().map(Vec::as_slice))
}

fn decoded(value: serde_json::Value) -> Message {
    Message::from_json(&value).expect("a decoded form")
}

fn expected(pairs: &[(&[u32], &str)]) -> FieldNames {
    pairs
        .iter()
        .map(|(path, name)| (path.to_vec(), name.to_string()))
        .collect()
}

#[test]
fn grp_51_the_fixture_keeps_methods_types_and_fields() {
    let schema = users();
    assert_eq!(
        (schema.services(), schema.messages(), schema.fields()),
        (1, 8, 21)
    );
    let request = decoded(json!({
        "1": "ann", "2": "x", "3": {"1": 7}, "4": {"1": "v"},
        "7": {"1": "home", "2": {"1": 7}}, "8": "a@b",
        "10": {"1": {"2": "l"}, "2": "l"}, "11": 1
    }));
    let names = schema.names("/pkg.Users/Get", Direction::Request, &request);
    assert_eq!(
        names,
        expected(&[
            (&[1], "name"),
            (&[2], "password"),
            (&[3], "address"),
            (&[3, 1], "zip"),
            (&[4], "token"),
            (&[4, 1], "value"),
            (&[7], "places"),
            (&[7, 1], "key"),
            (&[7, 2], "value"),
            (&[7, 2, 1], "zip"),
            (&[8], "email"),
            (&[10], "tree"),
            (&[10, 1], "child"),
            (&[10, 1, 2], "label"),
            (&[10, 2], "label"),
            (&[11], "status"),
        ])
    );
}

#[test]
fn grp_51_debug_shows_counts_only() {
    assert_eq!(
        format!("{:?}", users()),
        "Schema { services: 1, messages: 8, fields: 21 }"
    );
    assert_eq!(SchemaError::TooLarge.result(), LookupResult::TooLarge);
    assert_eq!(SchemaError::Invalid.result(), LookupResult::Invalid);
}

#[test]
fn grp_51_lenient_names_and_types() {
    let long = "n".repeat(MAX_NAME_LEN + 1);
    let longest = "n".repeat(MAX_NAME_LEN);
    let request = message(
        "Req",
        &[
            field("rel", 3, MESSAGE, Some("Address")),
            field("gone", 4, MESSAGE, Some(".pkg.Gone")),
            field("bad-name", 5, STRING, None),
            field("9x", 6, STRING, None),
            field(&long, 7, STRING, None),
            field(&longest, 8, STRING, None),
            // An enum (14) whose type name is a message: no type.
            field("kind", 9, Some(14), Some(".pkg.Address")),
            field("home", 10, MESSAGE, Some(".pkg.Address")),
        ],
        &[],
    );
    let address = message("Address", &[field("zip", 1, None, None)], &[]);
    let file = file_proto(
        "a.proto",
        "pkg",
        &[request, address],
        &[service("S", &[method("M", ".pkg.Missing", ".pkg.Req")])],
    );
    // The same file two times: the second is skipped.
    let schema = read(&[file.clone(), file]).expect("lenient parts do not stop the read");
    assert_eq!((schema.messages(), schema.fields()), (2, 9));
    let value = decoded(json!({
        "3": {"1": 7}, "4": {"1": 7}, "5": "a", "6": "b", "7": "c", "8": "d",
        "9": {"1": 7}, "10": {"1": 7}
    }));
    assert_eq!(
        schema.names("/pkg.S/M", Direction::Request, &value),
        FieldNames::new()
    );
    assert_eq!(
        schema.names("/pkg.S/M", Direction::Response, &value),
        expected(&[
            (&[3], "rel"),
            (&[4], "gone"),
            (&[8], &longest),
            (&[9], "kind"),
            (&[10], "home"),
            (&[10, 1], "zip"),
        ])
    );
}

#[test]
fn grp_51_invalid_inputs() {
    let address = || message("Address", &[], &[]);
    let cases: [Vec<Vec<u8>>; 5] = [
        vec![vec![0xff]],
        vec![[len(1, b"a.proto"), var(4, 1)].concat()],
        vec![len(1, &[0xff])],
        vec![
            file_proto("a.proto", "pkg", &[address()], &[]),
            file_proto("b.proto", "pkg", &[address()], &[]),
        ],
        vec![
            file_proto("x.proto", "a.b", &[message("C", &[], &[])], &[]),
            file_proto(
                "y.proto",
                "a",
                &[message("b", &[], &[message("C", &[], &[])])],
                &[],
            ),
        ],
    ];
    for (i, files) in cases.iter().enumerate() {
        assert_eq!(read(files).err(), Some(SchemaError::Invalid), "case {i}");
    }
    // A field number that is a string, a method name that is a number.
    let bad_number = message("M", &[[len(1, b"f"), len(3, b"1")].concat()], &[]);
    let bad_method = service("S", &[var(1, 1)]);
    for file in [
        file_proto("a.proto", "", &[bad_number], &[]),
        file_proto("a.proto", "", &[], &[bad_method]),
    ] {
        assert_eq!(read(&[file]).err(), Some(SchemaError::Invalid));
    }
}

/// `n` messages of `fields` fields each, in one file.
fn messages(n: usize, fields: usize) -> Vec<u8> {
    let declared: Vec<Vec<u8>> = (1..=fields)
        .map(|f| {
            field(
                &format!("f{f}"),
                u32::try_from(f).expect("small"),
                STRING,
                None,
            )
        })
        .collect();
    let all: Vec<Vec<u8>> = (0..n)
        .map(|i| message(&format!("M{i}"), &declared, &[]))
        .collect();
    file_proto("a.proto", "pkg", &all, &[])
}

/// One message nested `levels` deep.
fn nested(levels: usize) -> Vec<u8> {
    let mut inner = message("L", &[], &[]);
    for _ in 1..levels {
        inner = message("L", &[], &[inner]);
    }
    file_proto("a.proto", "pkg", &[inner], &[])
}

/// One file for each kind of name (package, file, service, method, message), that name `size`
/// bytes long.
fn named(size: usize) -> [Vec<u8>; 5] {
    let name = "n".repeat(size);
    let one = |file: &str, package: &str, service_: &str, method_: &str, message_: &str| {
        file_proto(
            file,
            package,
            &[message(message_, &[], &[])],
            &[service(service_, &[method(method_, ".p.m", ".p.m")])],
        )
    };
    [
        one("a.proto", &name, "S", "M", "m"),
        one(&name, "p", "S", "M", "m"),
        one("a.proto", "p", &name, "M", "m"),
        one("a.proto", "p", "S", &name, "m"),
        one("a.proto", "p", "S", "M", &name),
    ]
}

#[test]
fn grp_51_bounds_are_too_large_and_the_limits_are_read() {
    let too_large = Some(SchemaError::TooLarge);
    assert_eq!(read(&[messages(MAX_MESSAGE_TYPES + 1, 0)]).err(), too_large);
    let schema = read(&[messages(MAX_MESSAGE_TYPES, 0)]).expect("2048 messages are read");
    assert_eq!(schema.messages(), MAX_MESSAGE_TYPES);
    assert_eq!(read(&[messages(1, MAX_FIELD_DECLS + 1)]).err(), too_large);
    let schema = read(&[messages(1, MAX_FIELD_DECLS)]).expect("8192 fields are read");
    assert_eq!(schema.fields(), MAX_FIELD_DECLS);
    let methods = |n: usize| {
        let all: Vec<Vec<u8>> = (0..n)
            .map(|i| method(&format!("M{i}"), ".pkg.M0", ".pkg.M0"))
            .collect();
        file_proto("a.proto", "pkg", &[], &[service("S", &all)])
    };
    assert_eq!(read(&[methods(MAX_METHODS + 1)]).err(), too_large);
    read(&[methods(MAX_METHODS)]).expect("1024 methods are read");
    let files = |n: usize| -> Vec<Vec<u8>> {
        (0..n)
            .map(|i| file_proto(&format!("f{i}.proto"), "", &[], &[]))
            .collect()
    };
    assert_eq!(read(&files(MAX_FILES + 1)).err(), too_large);
    read(&files(MAX_FILES)).expect("256 files are read");
    assert_eq!(read(&[nested(MAX_NESTING + 1)]).err(), too_large);
    assert_eq!(
        read(&[nested(MAX_NESTING)]).map(|s| s.messages()),
        Ok(MAX_NESTING)
    );
    for (kind, file) in named(MAX_NAME_LEN + 1).into_iter().enumerate() {
        assert_eq!(read(&[file]).err(), too_large, "name kind {kind}");
    }
    for (kind, file) in named(MAX_NAME_LEN).into_iter().enumerate() {
        assert!(read(&[file]).is_ok(), "name kind {kind}");
    }
}

/// `levels` nested `nested_type` declarations, built in O(n): the length prefixes from the
/// inside out, then the bytes from the outside in.
fn deep(levels: usize) -> Vec<u8> {
    let name = len(1, b"L");
    // lengths[k] is the length of the declaration at level k + 1.
    let mut lengths = vec![0usize; levels];
    lengths[levels - 1] = name.len();
    for k in (0..levels - 1).rev() {
        let inner = lengths[k + 1];
        lengths[k] = name.len() + tag(3, 2).len() + varint(inner as u64).len() + inner;
    }
    let mut out = [len(1, b"a.proto"), len(2, b"pkg")].concat();
    out.extend(tag(4, 2));
    out.extend(varint(lengths[0] as u64));
    for k in 0..levels {
        out.extend(&name);
        if k + 1 < levels {
            out.extend(tag(3, 2));
            out.extend(varint(lengths[k + 1] as u64));
        }
    }
    out
}

#[test]
fn grp_51_200000_levels_do_not_overflow_the_stack() {
    assert_eq!(deep(3), nested(3));
    let file = deep(200_000);
    assert_eq!(read(&[file]).err(), Some(SchemaError::TooLarge));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn grp_51_no_input_panics(
        files in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..1400), 1..=3),
    ) {
        prop_assert_eq!(read(&files), read(&files));
    }
}

#[test]
fn grp_53_names_follow_the_decoded_message() {
    let schema = users();
    let request = decoded(json!({"1": "ann", "2": "x", "3": {"1": 7}}));
    let want = expected(&[
        (&[1], "name"),
        (&[2], "password"),
        (&[3], "address"),
        (&[3, 1], "zip"),
    ]);
    for path in ["/pkg.Users/Get", "pkg.Users/Get"] {
        assert_eq!(
            schema.names(path, Direction::Request, &request),
            want,
            "{path}"
        );
    }
}

#[test]
fn grp_53_the_response_uses_the_output_type() {
    let response = decoded(json!({"1": "ann", "2": "a@b"}));
    assert_eq!(
        users().names("/pkg.Users/Get", Direction::Response, &response),
        expected(&[(&[1], "name"), (&[2], "email")])
    );
}

/// A message of `levels` levels: `child` (1) `levels - 1` times, then `label` (2).
fn chain(levels: usize) -> Message {
    let mut inner = Message {
        fields: vec![Field {
            number: 2,
            value: Value::Str("l".into()),
        }],
    };
    for _ in 1..levels {
        inner = Message {
            fields: vec![Field {
                number: 1,
                value: Value::Message(inner),
            }],
        };
    }
    inner
}

#[test]
fn grp_53_a_recursive_type_stops_at_the_message() {
    let node = message(
        "Node",
        &[
            field("child", 1, MESSAGE, Some(".pkg.Node")),
            field("label", 2, STRING, None),
        ],
        &[],
    );
    let file = file_proto(
        "t.proto",
        "pkg",
        &[node],
        &[service("T", &[method("W", ".pkg.Node", ".pkg.Node")])],
    );
    let schema = read(&[file]).expect("reads");
    let names = schema.names("/pkg.T/W", Direction::Request, &chain(32));
    assert_eq!(names.len(), 32);
    assert_eq!(names.keys().map(Vec::len).max(), Some(32));
    let mut longest = vec![1; 31];
    longest.push(2);
    assert_eq!(names.get(&longest).map(String::as_str), Some("label"));
    // A message built by hand, deeper than the wire reader gives.
    let names = schema.names("/pkg.T/W", Direction::Request, &chain(40));
    assert_eq!(names.keys().map(Vec::len).max(), Some(32));
    assert_eq!(names.len(), 32);
}

#[test]
fn grp_53_unknown_parts_give_no_name() {
    let schema = users();
    let undeclared = decoded(json!({"1": "ann", "99": 1}));
    assert_eq!(
        schema.names("/pkg.Users/Get", Direction::Request, &undeclared),
        expected(&[(&[1], "name")])
    );
    let not_a_message = decoded(json!({"3": "x", "4": "x"}));
    assert_eq!(
        schema.names("/pkg.Users/Get", Direction::Request, &not_a_message),
        expected(&[(&[3], "address"), (&[4], "token")])
    );
    for path in ["/pkg.Users/Nope", "/nope", ""] {
        assert_eq!(
            schema.names(path, Direction::Request, &undeclared),
            FieldNames::new(),
            "{path}"
        );
    }
}

#[test]
fn grp_53_8192_fields_and_duplicates() {
    // 8192 field declarations in reverse order with a duplicate for field 1: first declaration
    // wins, and walking a 4096-field message finishes cleanly.
    let mut fields: Vec<Vec<u8>> = (1..=8191)
        .rev()
        .map(|n| field(&format!("f{n}"), n, STRING, None))
        .collect();
    fields.push(field("shadow", 1, STRING, None));
    let big = message("Big", &fields, &[]);
    let proto = file_proto(
        "big.proto",
        "pkg",
        &[big],
        &[service("S", &[method("M", ".pkg.Big", ".pkg.Big")])],
    );
    let schema = read(&[proto]).expect("8192 fields read");
    let decoded_msg = Message {
        fields: (1..=4096)
            .map(|n| Field {
                number: n,
                value: Value::Str("v".into()),
            })
            .collect(),
    };
    let names = schema.names("/pkg.S/M", Direction::Request, &decoded_msg);
    assert_eq!(names.len(), 4096);
    assert_eq!(names.get(&vec![1]).map(String::as_str), Some("f1"));
    assert_eq!(names.get(&vec![4096]).map(String::as_str), Some("f4096"));
}

#[test]
fn grp_53_a_repeated_field_gives_one_entry() {
    let request = decoded(json!({"7": [{"1": "a"}, {"1": "b", "2": {"1": 1}}]}));
    assert_eq!(
        users().names("/pkg.Users/Get", Direction::Request, &request),
        expected(&[
            (&[7], "places"),
            (&[7, 1], "key"),
            (&[7, 2], "value"),
            (&[7, 2, 1], "zip"),
        ])
    );
}

/// True when `message` holds a field at `path`.
fn holds(message: &Message, path: &[u32]) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return true;
    };
    message.fields.iter().any(|f| {
        f.number == *first
            && match (&f.value, rest.is_empty()) {
                (_, true) => true,
                (Value::Message(inner), false) => holds(inner, rest),
                _ => false,
            }
    })
}

fn fields_of(fields: Vec<(u32, Value)>) -> Message {
    Message {
        fields: fields
            .into_iter()
            .map(|(number, value)| Field { number, value })
            .collect(),
    }
}

fn message_strategy() -> impl Strategy<Value = Message> {
    let leaf = prop_oneof![
        any::<u64>().prop_map(Value::Varint),
        "[a-z]{0,4}".prop_map(Value::Str),
    ];
    let value = leaf.prop_recursive(6, 64, 6, |inner| {
        proptest::collection::vec((1u32..12, inner), 0..6)
            .prop_map(|fields| Value::Message(fields_of(fields)))
    });
    proptest::collection::vec((1u32..12, value), 0..8).prop_map(fields_of)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn grp_53_names_are_stable_and_the_message_is_unchanged(message in message_strategy()) {
        let schema = users();
        let copy = message.clone();
        for direction in [Direction::Request, Direction::Response] {
            let names = schema.names("/pkg.Users/Get", direction, &message);
            prop_assert!(names.len() <= 4096);
            for path in names.keys() {
                prop_assert!(path.len() <= 32);
                prop_assert!(holds(&message, path), "a path that the message does not hold");
            }
            prop_assert_eq!(&names, &schema.names("/pkg.Users/Get", direction, &message));
        }
        prop_assert_eq!(message, copy);
    }
}
