//! Fuzz target for the gateway view reader, selection table, and edge checks (spec GW-62,
//! §7.10).
//!
//! Feeds both raw inputs and mutated copies of the seed gateway view to `GatewayView::from_json`,
//! verifying short error messages, canonical round-trip fixed points, and safe `GatewayTable`
//! selection, and exercises `gateway::edge::{check, strip_request, strip_response}` and
//! `gateway::host::request_host` on raw bytes without panics.

#![no_main]

use libfuzzer_sys::fuzz_target;
use mimic_core::gateway::edge::{EdgeRequest, Version, check, strip_request, strip_response};
use mimic_core::gateway::host::{Host, request_host};
use mimic_core::gateway::table::GatewayTable;
use mimic_core::gateway::view::GatewayView;
use mimic_core::mesh::route::{RequestParts, split_target};
use mimic_core::mesh::view::etag;

const SEED: &str = include_str!("../seeds/gateway/view");

fn check_view(text: &str) {
    match GatewayView::from_json(text) {
        Err(e) => assert!(e.len() <= 200, "an error message is short"),
        Ok(view) => {
            let json = view.to_json();
            let back = GatewayView::from_json(&json).expect("a gateway view reads back");
            assert_eq!(back, view);
            assert_eq!(back.to_json(), json);
            assert_eq!(etag(&json), etag(&back.to_json()));

            let table = GatewayTable::new(&view);
            let parts = RequestParts {
                method: "GET",
                path: "/",
                query: None,
                headers: &[],
            };
            let _ = table.select(8080, &Host::Name("app.example".into()), &parts);
        }
    }
}

fn check_edge(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let _ = request_host(&text);
    let _ = strip_request(&text);
    let _ = strip_response(&text);

    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or("");
    let mut first_parts = first.splitn(3, ' ');
    let method = first_parts.next().unwrap_or("GET");
    let target = first_parts.next().unwrap_or("/");
    let ver = match data.first().copied().unwrap_or(0) % 3 {
        0 => Version::Http10,
        1 => Version::Http11,
        _ => Version::Http2,
    };
    let authority = (ver == Version::Http2).then_some(first_parts.next().unwrap_or("app.example"));
    let fields: Vec<(&str, &[u8])> = lines
        .take(32)
        .filter_map(|line| line.split_once(':'))
        .map(|(n, v)| (n.trim(), v.as_bytes()))
        .collect();
    let _ = split_target(target);
    let _ = check(&EdgeRequest {
        version: ver,
        method,
        target,
        authority,
        fields: &fields,
    });
}

fuzz_target!(|data: &[u8]| {
    check_view(&String::from_utf8_lossy(data));

    let mut bytes = SEED.as_bytes().to_vec();
    for write in data.chunks_exact(3) {
        if let Some(at) = usize::from(write[0])
            .checked_mul(256)
            .and_then(|n| n.checked_add(usize::from(write[1])))
            .and_then(|n| n.checked_rem(bytes.len()))
        {
            bytes[at] = write[2];
        }
    }
    check_view(&String::from_utf8_lossy(&bytes));
    check_view(SEED);
    check_edge(data);
});
