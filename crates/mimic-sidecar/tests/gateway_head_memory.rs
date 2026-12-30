//! GW-150, GW-151 and GW-154, the memory of the HTTP/2 request heads of the gateway role (spec §7.10
//! "Header memory"): what a connection keeps after its requests, and the limit on the field lines
//! of one head. The process has the configuration of the generated pod and no route.

mod common;

use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::gateway_rig::{connect, free_port, gateway};
use common::h2_frames::{
    self, ACK, CONTINUATION, END_HEADERS, END_STREAM, Frame, GOAWAY, HEADERS, RST_STREAM, SETTINGS,
    hpack_length, hpack_line, hpack_lines, read_frame,
};
use common::{capture_logs, peak_rss, rss};

/// The most that a connection of these tests uses, inside its budget of 640 KiB (spec §7.10).
const PER_CONNECTION: u64 = 384 << 10;
const CONNECTIONS: usize = 32;
/// `:status` of the static table (RFC 7541 appendix A): 404, and the name alone.
const STATUS_404: u8 = 0x8d;
/// The value `431` in the Huffman code of RFC 7541 appendix B, with its length.
const STATUS_431: [u8; 4] = [0x83, 0x69, 0x90, 0xff];

/// `GET /` with this authority, which the client adds to the dynamic table.
fn start_of_head(authority: &str) -> Vec<u8> {
    let mut block = vec![0x82, 0x86, 0x84, 0x41];
    block.extend(hpack_length(authority.len()));
    block.extend_from_slice(authority.as_bytes());
    block
}

/// `GET /` with `fields` more field lines of different names.
fn head_with_fields(fields: usize) -> Vec<u8> {
    let mut block = start_of_head("a");
    block.extend(hpack_lines(fields, 0));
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

/// The next `HEADERS` frame. A `RST_STREAM` before it is a failure.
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

/// The next `HEADERS` frame, also after a `RST_STREAM`: `h2` resets a stream that it refuses.
/// `None` at the end of the connection.
fn next_answer(client: &mut TcpStream) -> Option<Frame> {
    loop {
        let frame = read_frame(client).ok()?;
        match frame.kind {
            HEADERS => return Some(frame),
            GOAWAY => return None,
            _ => {}
        }
    }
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
            hpack_line(&mut block, "x-big", &[b'a'; 15_000]);
            client.write_all(&request(2 * i + 1, &block)).unwrap();
            assert_eq!(answer(client).payload[0], STATUS_404, "request {i}");
        }
    });
    println!("gw_150: {} KiB for each connection", per >> 10);
    assert!(per <= PER_CONNECTION, "{} KiB", per >> 10);
}

#[test]
fn gw_151_a_head_has_at_most_128_field_lines() {
    let _logs = capture_logs();
    let port = free_port();
    let (_process, _) = gateway(&[port], POD);
    let mut client = start(port);
    client
        .write_all(&request(1, &head_with_fields(128)))
        .unwrap();
    assert_eq!(answer(&mut client).payload[0], STATUS_404);
    client
        .write_all(&request(3, &head_with_fields(129)))
        .unwrap();
    let refused = answer(&mut client);
    assert_eq!(refused.stream, 3);
    assert_eq!(refused.payload[1..5], STATUS_431);
    // The connection and its HPACK state are intact.
    client.write_all(&request(5, &head_with_fields(1))).unwrap();
    let next = loop {
        let frame = next_answer(&mut client).expect("an answer");
        if frame.stream == 5 {
            break frame;
        }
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
        for i in 0..8 {
            next_answer(client).unwrap_or_else(|| panic!("no answer {i}"));
        }
    });
    println!("gw_151: {} KiB for each connection", per >> 10);
    assert!(per <= PER_CONNECTION, "{} KiB", per >> 10);
}

/// The frames of a head with one field of `value` bytes, sent on `stream`.
fn head_with_field(stream: u32, value: usize) -> Vec<Vec<u8>> {
    let mut block = start_of_head("a");
    hpack_line(&mut block, "x-big", &vec![b'a'; value]);
    let last = block.chunks(16_384).count() - 1;
    let frames = block.chunks(16_384).enumerate().map(|(i, part)| {
        let end = if i == last { END_HEADERS } else { 0 };
        match i {
            0 => h2_frames::frame(HEADERS, END_STREAM | end, stream, part),
            _ => h2_frames::frame(CONTINUATION, end, stream, part),
        }
    });
    frames.collect()
}

#[test]
fn gw_151_one_field_over_the_header_list_gets_431_and_the_connection_stays() {
    let _logs = capture_logs();
    let port = free_port();
    let (_process, _) = gateway(&[port], POD);
    let mut client = start(port);
    client
        .write_all(&head_with_field(1, 60_000).concat())
        .unwrap();
    assert_eq!(answer(&mut client).payload[1..5], STATUS_431);
    client.write_all(&request(3, &head_with_fields(1))).unwrap();
    let next = loop {
        let frame = next_answer(&mut client).expect("an answer");
        if frame.stream == 3 {
            break frame;
        }
    };
    assert_eq!(next.payload[0], STATUS_404);
}

/// `h2` keeps the bytes of a field until it is complete, so their number has a limit too.
#[test]
fn gw_151_a_field_without_end_over_64_kib_closes_the_connection() {
    let _logs = capture_logs();
    let port = free_port();
    let (_process, _) = gateway(&[port], POD);
    let mut client = start(port);
    client
        .write_all(&head_with_field(1, 100_000)[..5].concat())
        .unwrap();
    loop {
        let frame = read_frame(&mut client).expect("a GOAWAY frame");
        if frame.kind == GOAWAY {
            break;
        }
    }
}

/// A head of 46 KiB on `stream`: one `HEADERS` frame and its `CONTINUATION` frames.
fn large_head(stream: u32) -> Vec<u8> {
    let mut block = start_of_head("a");
    block.extend(hpack_lines(4, 11_700));
    let mut frames = block.chunks(16_384).peekable();
    let mut out = Vec::new();
    let mut first = true;
    while let Some(part) = frames.next() {
        let end = if frames.peek().is_none() {
            END_HEADERS
        } else {
            0
        };
        out.extend(if first {
            h2_frames::frame(HEADERS, END_STREAM | end, stream, part)
        } else {
            h2_frames::frame(CONTINUATION, end, stream, part)
        });
        first = false;
    }
    out
}

#[test]
fn gw_154_refused_heads_stay_in_the_budget() {
    const CLIENTS: usize = 128;
    /// Under the 1024 refused streams at which `hyper` closes the connection.
    const HEADS: u32 = 600;
    const RUN: Duration = Duration::from_secs(6);
    let _logs = capture_logs();
    let port = free_port();
    let (process, _) = gateway(&[port], POD);
    std::thread::sleep(Duration::from_millis(300));
    let before = rss(process.pid());
    let started = Instant::now();
    let refused = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..CLIENTS {
            scope.spawn(|| {
                let mut client = start(port);
                let mut reader = client.try_clone().unwrap();
                let refused = &refused;
                scope.spawn(move || {
                    while let Some(answer) = next_answer(&mut reader) {
                        if answer.payload[0] != STATUS_404 {
                            refused.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
                for i in 0..HEADS {
                    if started.elapsed() > RUN || client.write_all(&large_head(2 * i + 1)).is_err()
                    {
                        break;
                    }
                }
                let _ = client.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    let peak = peak_rss(process.pid());
    let per = peak.saturating_sub(before) / CLIENTS as u64;
    let refused = refused.into_inner();
    println!(
        "gw_154: {} KiB for each connection at the peak, {refused} refused",
        per >> 10
    );
    assert!(
        refused >= 10 * CLIENTS,
        "{refused} refused heads test nothing"
    );
    assert!(per <= PER_CONNECTION, "{} KiB", per >> 10);
}
