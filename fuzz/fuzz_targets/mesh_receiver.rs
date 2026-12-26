//! Fuzz target for the mesh receiver first-bytes decision (spec MTL-21, §7.13 "The receiver").
//!
//! Feeds arbitrary bytes, chunk sizes, modes, elapsed times, and app-byte states into
//! `receiver_decision`, verifying no panic, bounded buffer (`<= DETECT_LIMIT`), and that chunk
//! boundaries do not change the decision for a given buffer and state.

#![no_main]

use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use mimic_core::mesh::tls::{ReceiverDecision, TlsMode, receiver_decision};
use mimic_core::proxy::DETECT_LIMIT;

fuzz_target!(|data: &[u8]| {
    if data.len() < 5 {
        return;
    }
    let mode = match data[0] % 3 {
        0 => TlsMode::Off,
        1 => TlsMode::Permissive,
        _ => TlsMode::Strict,
    };
    let port = if data[1] & 1 == 0 { 8080 } else { 9090 };
    let plain_ports: &[u16] = if data[1] & 2 == 0 { &[] } else { &[9090] };
    let elapsed = Duration::from_millis(u64::from(data[2]));
    let app_waiting = data[3] & 1 != 0;
    let app_sent = data[3] & 2 != 0;
    let step = usize::from(data[4]).max(1);
    let payload = &data[5..];
    let capped = &payload[..payload.len().min(DETECT_LIMIT)];

    let mut acc = Vec::with_capacity(capped.len());
    let mut decided = false;
    for chunk in capped.chunks(step) {
        acc.extend_from_slice(chunk);
        assert!(acc.len() <= DETECT_LIMIT);
        let d = receiver_decision(mode, port, plain_ports, &acc, elapsed, app_waiting, app_sent);
        if !matches!(d, ReceiverDecision::Wait | ReceiverDecision::HoldApp(_)) {
            if d != ReceiverDecision::SendAppPlain {
                assert_eq!(
                    d,
                    receiver_decision(
                        mode,
                        port,
                        plain_ports,
                        capped,
                        elapsed,
                        app_waiting,
                        app_sent
                    )
                );
            }
            decided = true;
            break;
        }
    }
    if !decided {
        let final_chunked =
            receiver_decision(mode, port, plain_ports, &acc, elapsed, app_waiting, app_sent);
        let final_whole =
            receiver_decision(mode, port, plain_ports, capped, elapsed, app_waiting, app_sent);
        assert_eq!(final_chunked, final_whole);
    }
});
