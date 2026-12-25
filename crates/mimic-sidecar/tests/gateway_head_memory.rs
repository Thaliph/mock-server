//! GW-150 and GW-151, the memory of the HTTP/2 request heads of the gateway role (spec §7.10
//! "Header memory"): what a connection keeps after its requests, and the limit on the field lines
//! of one head. The process has the configuration of the generated pod and no route.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use common::capture_logs;
use common::gateway_rig::{connect, free_port, gateway};
use common::h2_frames::{
    self, ACK, END_HEADERS, END_STREAM, Frame, GOAWAY, HEADERS, RST_STREAM, SETTINGS, read_frame,
};

/// The budget of one held connection (spec §7.10).
const PER_CONNECTION: u64 = 384 << 10;
const CONNECTIONS: usize = 32;
/// `:status` of the static table (RFC 7541 appendix A): 404, and the name alone.
const STATUS_404: u8 = 0x8d;

/// An HPACK integer with a prefix of 7 bits (RFC 7541 §5.1).
fn length(n: usize) -> Vec<u8> {
    let Some(mut rest) = n.checked_sub(127) else {
        return vec![n as u8];
    };
    let mut out = vec![127];
    while rest >= 128 {
        out.push((rest % 128) as u8 | 128);
        rest /= 128;
    }
    out.push(rest as u8);
    out
}

/// A literal field line without indexing.
fn line(block: &mut Vec<u8>, name: &str, value: &[u8]) {
    block.push(0x00);
    block.extend(length(name.len()));
    block.extend_from_slice(name.as_bytes());
    block.extend(length(value.len()));
    block.extend_from_slice(value);
}

/// `GET /` with this authority, which the client adds to the dynamic table.
fn start_of_head(authority: &str) -> Vec<u8> {
    let mut block = vec![0x82, 0x86, 0x84, 0x41];
    block.extend(length(authority.len()));
    block.extend_from_slice(authority.as_bytes());
    block
}

/// `GET /` with `fields` more field lines of different names.
fn head_with_fields(fields: usize) -> Vec<u8> {
    let mut block = start_of_head("a");
    for i in 0..fields {
        line(&mut block, &format!("x{i}"), b"");
    }
    block
}

fn request(stream: u32, block: &[u8]) -> Vec<u8> {
    h2_frames::frame(HEADERS, END_HEADERS | END_STREAM, stream, block)
}

fn start(port: u16) -> TcpStream {
    let mut client = connect(port);
    client.set_nodelay(true).unwrap();
    let mut bytes = h2_frames::client_start();
    bytes.extend(h2_frames::frame(SETTINGS, ACK, 0, &[]));
    client.write_all(&bytes).unwrap();
    client
}

/// The next `HEADERS` frame. The end of the connection or of a stream before it is a failure.
fn answer(client: &mut TcpStream) -> Frame {
    loop {
        let frame = read_frame(client).expect("an answer");
        match frame.kind {
            HEADERS => return frame,
            GOAWAY => panic!("GOAWAY with the code {}", frame.goaway_code()),
            RST_STREAM => panic!("RST_STREAM with the code {}", frame.rst_code()),
            _ => {}
        }
    }
}

/// `VmRSS` of `pid`, in bytes.
fn rss(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .expect("VmRSS")
        * 1024
}

const POD: &[(&str, &str)] = &[
    ("MIMIC_MAX_CONNECTIONS", "512"),
    ("MIMIC_GATEWAY_HEADER_TIMEOUT", "60s"),
    ("MIMIC_GATEWAY_IDLE_TIMEOUT", "60s"),
];

/// The growth of the process for each connection, while `serve` uses `CONNECTIONS` of them. They
/// stay open until the measure.
fn growth(serve: impl Fn(&mut TcpStream)) -> u64 {
    let port = free_port();
    let (process, _) = gateway(&[port], POD);
    std::thread::sleep(Duration::from_millis(300));
    let before = rss(process.pid());
    let open: Vec<TcpStream> = (0..CONNECTIONS)
        .map(|_| {
            let mut client = start(port);
            serve(&mut client);
            client
        })
        .collect();
    let per = rss(process.pid()).saturating_sub(before) / CONNECTIONS as u64;
    drop(open);
    per
}

#[test]
fn gw_150_a_connection_does_not_keep_the_bytes_of_its_old_heads() {
    let _logs = capture_logs();
    let per = growth(|client| {
        for i in 0..120u32 {
            let mut block = start_of_head(&format!("h{i}.example"));
            line(&mut block, "x-big", &[b'a'; 15_000]);
            client.write_all(&request(2 * i + 1, &block)).unwrap();
            assert_eq!(answer(client).payload[0], STATUS_404, "request {i}");
        }
    });
    println!("gw_150: {} KiB for each connection", per >> 10);
    assert!(per <= PER_CONNECTION, "{} KiB", per >> 10);
}

#[test]
fn gw_151_a_head_has_at_most_256_field_lines() {
    let _logs = capture_logs();
    let port = free_port();
    let (_process, _) = gateway(&[port], POD);
    let mut client = start(port);
    client
        .write_all(&request(1, &head_with_fields(256)))
        .unwrap();
    assert_eq!(answer(&mut client).payload[0], STATUS_404);
    client
        .write_all(&request(3, &head_with_fields(257)))
        .unwrap();
    let refused = answer(&mut client);
    assert_eq!(refused.stream, 3);
    // `:status` with a literal value, Huffman or not: not the 404 of the static table.
    assert_ne!(refused.payload[0], STATUS_404, "257 field lines are routed");
    // The connection and its HPACK state are intact.
    client.write_all(&request(5, &head_with_fields(1))).unwrap();
    let next = loop {
        let frame = read_frame(&mut client).expect("an answer");
        if frame.kind == HEADERS && frame.stream == 5 {
            break frame;
        }
        assert_ne!(frame.kind, GOAWAY, "the connection ended");
    };
    assert_eq!(next.payload[0], STATUS_404);
}

#[test]
fn gw_151_many_short_field_lines_stay_in_the_budget() {
    let _logs = capture_logs();
    let per = growth(|client| {
        let block = head_with_fields(1_700);
        let batch: Vec<u8> = (0..8u32).flat_map(|i| request(2 * i + 1, &block)).collect();
        client.write_all(&batch).unwrap();
        // The answers prove that the process decoded the heads.
        let mut buf = [0u8; 4096];
        let mut seen = 0;
        while seen < 8 * 9 {
            seen += client.read(&mut buf).expect("answers");
        }
    });
    println!("gw_151: {} KiB for each connection", per >> 10);
    assert!(per <= PER_CONNECTION, "{} KiB", per >> 10);
}
