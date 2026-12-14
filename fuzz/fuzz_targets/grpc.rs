//! Fuzz target for the gRPC codec (spec GRP-10, §6.2).
//!
//! The input is read two ways. As a stream: its first four bytes pick where to cut the rest
//! (each as a fraction of its length), which is fed to the frame parser whole and in pieces:
//! the same frames and the same end whatever the cuts, and never more than a header and a
//! maximal payload held. Every frame is decoded under each encoding (the gzip inflation stays
//! within the cap). As a payload: the whole input and every decoded payload go to the wire
//! reader; what it reads writes JSON that reads back, and the encoding of that is a fixed
//! point (decode, encode and decode again give the same bytes). What it reads is also redacted
//! (GRP-18): a fixed point whose encoding decodes. As reflection answers (GRP-64): the input is a
//! response, and cut into the answers of a lookup, which ends within its rounds and its bounds.
//! As descriptor files: the input cut into files, and the files of a loaded lookup, go to the
//! schema reader; every decoded payload gets the names of the fixture schema (GRP-64).

#![no_main]

use libfuzzer_sys::fuzz_target;
use mimic_core::discovery::redact::Redactor;
use mimic_core::grpc::frame::{Encoding, Frame, FrameError, HEADER, MAX_MESSAGE, Parser, Payload};
use mimic_core::grpc::record::{Mark, bucketed, first_message, single_message, steps};
use mimic_core::grpc::redact::{Direction, FieldNames, FieldRule, GrpcRedactor};
use mimic_core::grpc::reflection::{
    Action, Answer, Lookup, MAX_FILES, MAX_RESPONSE_BYTES, Response,
};
use mimic_core::grpc::schema::{MAX_FIELD_DECLS, MAX_MESSAGE_TYPES, Schema};
use mimic_core::grpc::wire::{MAX_DEPTH, MAX_FIELDS, MAX_PAYLOAD, Message, Value};
use std::sync::OnceLock;

fn stream(parser: &mut Parser, pieces: &[&[u8]]) -> (Vec<Frame>, Option<FrameError>) {
    let mut frames = Vec::new();
    for piece in pieces {
        let pushed = parser.push(piece);
        frames.extend(pushed.frames);
        assert!(parser.buffered() <= HEADER + MAX_MESSAGE);
        if pushed.error.is_some() {
            return (frames, pushed.error);
        }
    }
    (frames, parser.finish().err())
}

/// A decoded payload redacted (GRP-18): redaction is a fixed point and its output encodes.
fn redaction(message: &Message) {
    let rule = FieldRule::new("p.S/M", Direction::Request, "1.2").expect("a rule");
    let redactor = GrpcRedactor::new(Redactor::default(), vec![rule]);
    let mut names = FieldNames::new();
    names.insert(vec![2], "password".to_string());
    names.insert(vec![1, 1], "refreshToken".to_string());
    let once = redactor
        .message("p.S/M", Direction::Request, message, &names)
        .expect("a decoded payload is within the bounds");
    let twice = redactor
        .message("p.S/M", Direction::Request, &once, &names)
        .expect("a redacted payload is within the bounds");
    assert_eq!(once, twice);
    let encoded = once.encode().expect("a redacted payload encodes");
    assert!(encoded.len() <= MAX_PAYLOAD);
    Message::decode(&encoded).expect("an encoding decodes");
}

fn payload(bytes: &[u8]) {
    assert!(bytes.len() <= MAX_PAYLOAD || Message::decode(bytes).is_err());
    let Ok(message) = Message::decode(bytes) else {
        return;
    };
    let json = message.to_json();
    let Ok(read) = Message::from_json(&json) else {
        panic!("the JSON of a decoded payload does not read back");
    };
    redaction(&message);
    names_of(&message);
    let encoded = read.encode().expect("a decoded payload encodes");
    assert!(encoded.len() <= bytes.len());
    let again = Message::decode(&encoded).expect("an encoding decodes");
    assert_eq!(again.encode().expect("encodes"), encoded);
}

/// The first message of a captured body (GRP-19): whatever the bytes and the encoding, no panic.
fn first(data: &[u8]) {
    for encoding in [None, Some("gzip"), Some("br")] {
        let _ = first_message(encoding, data);
    }
}

/// The steps of a streamed body (GRP-47): at most 63, every delay a bucket bound, whatever the
/// bytes, the encoding and the order of the marks.
fn steps_of(data: &[u8]) {
    let (head, body) = data.split_at(data.len().min(16));
    let marks: Vec<Mark> = head
        .chunks(2)
        .map(|c| Mark {
            end: usize::from(c[0]) * body.len() / 128,
            ms: u64::from(*c.get(1).unwrap_or(&0)) * 997,
        })
        .collect();
    let _ = single_message(body);
    for encoding in [None, Some("gzip"), Some("br")] {
        let found = steps(encoding, body, &marks);
        assert!(found.len() <= 63);
        for step in &found {
            assert_eq!(bucketed(step.delay_ms), step.delay_ms);
        }
        // Without marks there is no delay.
        assert!(steps(encoding, body, &[]).iter().all(|s| s.delay_ms == 0));
    }
}

/// The actions of a lookup answered by `answers` in turn (the first one with `first_status`).
fn lookup(answers: &[&[u8]], first_status: u16) -> Vec<Action> {
    let mut lookup = Lookup::new();
    let mut actions = Vec::new();
    let mut i = 0;
    loop {
        let action = lookup.next();
        actions.push(action.clone());
        match action {
            Action::Done(Ok(files)) => {
                assert!(files.len() <= MAX_FILES);
                let held: usize = files.iter().map(|(_, bytes)| bytes.len()).sum();
                assert!(held <= MAX_RESPONSE_BYTES);
                let read: Vec<&[u8]> = files.iter().map(|(_, bytes)| bytes).collect();
                read_twice(&read);
                return actions;
            }
            Action::Done(Err(_)) => return actions,
            Action::Send(_) => assert!(i < 9, "more than 9 rounds"),
        }
        lookup.answer(Answer {
            http_status: if i == 0 { first_status } else { 200 },
            grpc_status: Some("0"),
            body: answers.get(i).copied().unwrap_or_default(),
        });
        i += 1;
    }
}

/// Reflection (GRP-64): the input as a response, then as the answers of a lookup. Its first 16
/// bytes are 8 little-endian lengths that cut the rest into 9 answers.
fn reflection(data: &[u8]) {
    assert_eq!(Response::decode(data), Response::decode(data));
    let (head, mut rest) = data.split_at(data.len().min(16));
    let mut answers = Vec::new();
    for pair in head.chunks(2) {
        let n = usize::from(u16::from_le_bytes([pair[0], *pair.get(1).unwrap_or(&0)]));
        let (answer, tail) = rest.split_at(n.min(rest.len()));
        answers.push(answer);
        rest = tail;
    }
    answers.push(rest);
    for answer in &answers {
        let _ = Response::decode(answer);
    }
    for first_status in [200, 404] {
        assert_eq!(
            lookup(&answers, first_status),
            lookup(&answers, first_status)
        );
    }
}

/// The files of a `FileDescriptorSet` (field 1 of each entry), as the schema fixture holds them.
fn set_files(mut set: &[u8]) -> Vec<&[u8]> {
    fn varint(bytes: &mut &[u8]) -> usize {
        let mut value = 0usize;
        for shift in (0..35).step_by(7) {
            let Some((&byte, rest)) = bytes.split_first() else {
                break;
            };
            *bytes = rest;
            value |= usize::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                break;
            }
        }
        value
    }
    let mut files = Vec::new();
    while !set.is_empty() {
        let _tag = varint(&mut set);
        let n = varint(&mut set).min(set.len());
        files.push(&set[..n]);
        set = &set[n..];
    }
    files
}

/// The schema of the fixture `users.binpb` (GRP-51), read once.
fn users() -> &'static Schema {
    static USERS: OnceLock<Schema> = OnceLock::new();
    USERS.get_or_init(|| {
        let set =
            include_bytes!("../../crates/mimic-core/tests/fixtures/grpc-reflection/users.binpb");
        Schema::read(set_files(set)).expect("the fixture reads")
    })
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

/// The names of a decoded payload (GRP-64): paths that the message holds, within the walk
/// bounds, the same on a second call.
fn names_of(message: &Message) {
    for method in ["/pkg.Users/Get", "/pkg.Users/List"] {
        for direction in [Direction::Request, Direction::Response] {
            let names = users().names(method, direction, message);
            assert!(names.len() <= MAX_FIELDS);
            for path in names.keys() {
                assert!(path.len() <= MAX_DEPTH);
                assert!(holds(message, path));
            }
            assert_eq!(names, users().names(method, direction, message));
        }
    }
}

/// A schema read twice gives the same result, within the bounds of §6.5.
fn read_twice(files: &[&[u8]]) {
    let once = Schema::read(files.iter().copied());
    assert_eq!(once, Schema::read(files.iter().copied()));
    if let Ok(schema) = once {
        assert!(schema.messages() <= MAX_MESSAGE_TYPES);
        assert!(schema.fields() <= MAX_FIELD_DECLS);
    }
}

/// The schema reader (GRP-64): the input cut into 1 to 4 files. Its first byte picks the count,
/// the next three the cuts.
fn schema(data: &[u8]) {
    let (head, rest) = data.split_at(data.len().min(4));
    let count = 1 + head.first().map_or(0, |b| usize::from(b % 4));
    let mut points: Vec<usize> = head
        .iter()
        .skip(1)
        .take(count - 1)
        .map(|c| usize::from(*c) * rest.len() / 256)
        .collect();
    points.sort_unstable();
    let mut files = Vec::new();
    let mut last = 0;
    for p in points {
        files.push(&rest[last..p]);
        last = p;
    }
    files.push(&rest[last..]);
    read_twice(&files);
}

fuzz_target!(|data: &[u8]| {
    payload(data);
    reflection(data);
    schema(data);
    first(data);
    steps_of(data);

    let (cuts, bytes) = data.split_at(data.len().min(4));
    let (whole, whole_end) = stream(&mut Parser::new(), &[bytes]);
    let mut points: Vec<usize> = cuts
        .iter()
        .map(|c| usize::from(*c) * bytes.len() / 256)
        .collect();
    points.sort_unstable();
    let mut pieces = Vec::new();
    let mut last = 0;
    for p in points {
        pieces.push(&bytes[last..p]);
        last = p;
    }
    pieces.push(&bytes[last..]);
    let (split, split_end) = stream(&mut Parser::new(), &pieces);
    assert_eq!((&whole, whole_end), (&split, split_end));

    for frame in &whole {
        assert!(frame.payload.len() <= MAX_MESSAGE);
        for encoding in [Encoding::Identity, Encoding::Gzip, Encoding::Other] {
            if let Ok(Payload::Bytes(inner)) = frame.decode(encoding) {
                assert!(inner.len() <= MAX_MESSAGE);
                payload(&inner);
            }
        }
    }
});
