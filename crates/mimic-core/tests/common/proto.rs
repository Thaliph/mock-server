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
