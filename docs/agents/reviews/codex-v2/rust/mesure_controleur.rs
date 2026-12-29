//! Isolated lab only. Loopback, no credentials. Bounds the rate to at most 50 requests/s.
#![forbid(unsafe_code)]
use std::{
    io::{Read, Write},
    net::TcpStream,
    thread::sleep,
    time::{Duration, Instant},
};
fn read(port: u16, path: &str) -> String {
    let mut s =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    s.take(2_000_000).read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200"));
    out.split_once("\r\n\r\n").unwrap().1.to_string()
}
fn snapshot() -> [f64; 4] {
    let out = read(18081, "/metrics");
    [
        "process_cpu_seconds_total",
        "process_resident_memory_bytes",
        "process_open_fds",
        "mimic_valkey_up",
    ]
    .map(|k| {
        out.lines()
            .find(|l| l.starts_with(&format!("{k} ")))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    })
}
fn main() {
    assert!(read(18080, "/v1/map").contains("\"nodes\":[]"));
    println!(
        "round,path,n,total_s,cpu_s,rss_before_B,rss_after_B,fd_after,valkey,p50_us,p95_us,p99_us"
    );
    for round in 0..3 {
        for idx in 0..4 {
            let path = ["idle", "/ui/map", "/v1/map", "/v1/map?format=svg"][(idx + round) % 4];
            let mut lat = vec![];
            let a = snapshot();
            let start = Instant::now();
            for _ in 0..200 {
                let t = Instant::now();
                if path != "idle" {
                    let _ = read(18080, path);
                    lat.push(t.elapsed().as_micros());
                }
                sleep(Duration::from_millis(20).saturating_sub(t.elapsed()));
            }
            let dur = start.elapsed().as_secs_f64();
            let b = snapshot();
            lat.sort_unstable();
            let val = |i: usize| lat.get(i).copied().unwrap_or(0);
            println!(
                "{round},{path},{},{dur:.3},{:.3},{},{},{},{},{},{},{}",
                lat.len(),
                b[0] - a[0],
                a[1],
                b[1],
                b[2],
                b[3],
                val(99),
                val(189),
                val(197)
            )
        }
    }
}
