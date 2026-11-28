//! Protobuf wire encoders of the gRPC tests (#459, #462): fields, reflection answers and
//! descriptor files, written by hand so that a test controls every byte.

pub fn varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

pub fn tag(number: u32, wire: u8) -> Vec<u8> {
    varint(u64::from(number) << 3 | u64::from(wire))
}

pub fn var(number: u32, v: u64) -> Vec<u8> {
    [tag(number, 0), varint(v)].concat()
}

pub fn len(number: u32, payload: &[u8]) -> Vec<u8> {
    [
        tag(number, 2),
        varint(payload.len() as u64),
        payload.to_vec(),
    ]
    .concat()
}

/// A `ServerReflectionResponse` with a `list_services_response` of `names`, in this order.
pub fn response_services(names: &[&str]) -> Vec<u8> {
    let services: Vec<u8> = names
        .iter()
        .flat_map(|name| len(1, &len(1, name.as_bytes())))
        .collect();
    len(6, &services)
}

/// A `ServerReflectionResponse` with a `file_descriptor_response` of `files`, in this order.
pub fn response_files(files: &[&[u8]]) -> Vec<u8> {
    let list: Vec<u8> = files.iter().flat_map(|file| len(1, file)).collect();
    len(4, &list)
}

/// A `ServerReflectionResponse` with an `error_response` (`NOT_FOUND`).
pub fn response_error() -> Vec<u8> {
    len(7, &[var(1, 5), len(2, b"not found")].concat())
}

/// A `FileDescriptorProto` head: its `name` and its `dependency` list.
pub fn file(name: &str, deps: &[&str]) -> Vec<u8> {
    let mut out = len(1, name.as_bytes());
    for dep in deps {
        out.extend(len(3, dep.as_bytes()));
    }
    out
}

/// `payload` and a field 99 that brings it to exactly `size` bytes (at least 3 more than the
/// payload, below 2 MiB).
pub fn padded(payload: &[u8], size: usize) -> Vec<u8> {
    let tag = tag(99, 2);
    for prefix in 1..=3 {
        let Some(content) = size.checked_sub(payload.len() + tag.len() + prefix) else {
            continue;
        };
        if varint(content as u64).len() == prefix {
            return [payload, &len(99, &vec![b'p'; content])].concat();
        }
    }
    panic!("no padding gives {size} bytes");
}

/// A `FileDescriptorProto`: its `name`, its `package` (none when empty), its `message_type` and
/// its `service` entries.
pub fn file_proto(
    name: &str,
    package: &str,
    messages: &[Vec<u8>],
    services: &[Vec<u8>],
) -> Vec<u8> {
    let mut out = len(1, name.as_bytes());
    if !package.is_empty() {
        out.extend(len(2, package.as_bytes()));
    }
    for message in messages {
        out.extend(len(4, message));
    }
    for service in services {
        out.extend(len(6, service));
    }
    out
}

/// A `DescriptorProto`: its `name`, its `field` and its `nested_type` entries.
pub fn message(name: &str, fields: &[Vec<u8>], nested: &[Vec<u8>]) -> Vec<u8> {
    let mut out = len(1, name.as_bytes());
    for field in fields {
        out.extend(len(2, field));
    }
    for inner in nested {
        out.extend(len(3, inner));
    }
    out
}

/// A `FieldDescriptorProto`: `name`, `number`, and the `type` and `type_name` when given.
pub fn field(name: &str, number: u32, type_: Option<u64>, type_name: Option<&str>) -> Vec<u8> {
    let mut out = [len(1, name.as_bytes()), var(3, u64::from(number))].concat();
    if let Some(type_) = type_ {
        out.extend(var(5, type_));
    }
    if let Some(type_name) = type_name {
        out.extend(len(6, type_name.as_bytes()));
    }
    out
}

/// A `ServiceDescriptorProto`: its `name` and its `method` entries.
pub fn service(name: &str, methods: &[Vec<u8>]) -> Vec<u8> {
    let mut out = len(1, name.as_bytes());
    for method in methods {
        out.extend(len(2, method));
    }
    out
}

/// A `MethodDescriptorProto`: `name`, `input_type` and `output_type`.
pub fn method(name: &str, input: &str, output: &str) -> Vec<u8> {
    [
        len(1, name.as_bytes()),
        len(2, input.as_bytes()),
        len(3, output.as_bytes()),
    ]
    .concat()
}

fn read_varint(bytes: &[u8], at: &mut usize) -> u64 {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = bytes[*at];
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            break;
        }
    }
    value
}

/// The `file` entries (1) of a `FileDescriptorSet`, as their bytes.
pub fn set_files(set: &[u8]) -> Vec<Vec<u8>> {
    let mut files = Vec::new();
    let mut at = 0;
    while at < set.len() {
        let tag = read_varint(set, &mut at);
        assert_eq!(tag & 7, 2, "a set holds length-delimited fields");
        let n = usize::try_from(read_varint(set, &mut at)).expect("fits");
        if tag >> 3 == 1 {
            files.push(set[at..at + n].to_vec());
        }
        at += n;
    }
    files
}

/// The files of the schema fixture `users.binpb` (GRP-51).
pub fn users_files() -> Vec<Vec<u8>> {
    let path = format!(
        "{}/tests/fixtures/grpc-reflection/users.binpb",
        env!("CARGO_MANIFEST_DIR")
    );
    set_files(&std::fs::read(&path).expect("the fixture exists"))
}
