//! MTL-08: the renewal time and the retry delays of the mesh certificate. MTL-11: the modes. MTL-20: the names of the
//! reasons.

use std::time::Duration;

use super::tls::{
    MESH_ALPN, PERMISSIVE_HOLD, Reason, ReceiverDecision, TlsMode, receiver_decision,
    renewal_delay, retry_delay,
};
use crate::proxy::DETECT_LIMIT;
use crate::proxy::tls::Backoff;

const NOW: u64 = 1_800_000_000;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Builds a minimal well-formed TLS 1.3 ClientHello offering `alpns`.
fn client_hello(alpns: &[&str]) -> Vec<u8> {
    let mut alpn_list = Vec::new();
    for proto in alpns {
        alpn_list.push(u8::try_from(proto.len()).unwrap());
        alpn_list.extend_from_slice(proto.as_bytes());
    }
    let mut exts = Vec::new();
    if !alpns.is_empty() {
        exts.extend_from_slice(&16u16.to_be_bytes());
        let ext_len = u16::try_from(2 + alpn_list.len()).unwrap();
        exts.extend_from_slice(&ext_len.to_be_bytes());
        exts.extend_from_slice(&u16::try_from(alpn_list.len()).unwrap().to_be_bytes());
        exts.extend_from_slice(&alpn_list);
    }
    exts.extend_from_slice(&43u16.to_be_bytes());
    exts.extend_from_slice(&3u16.to_be_bytes());
    exts.push(2);
    exts.extend_from_slice(&[0x03, 0x04]);

    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]);
    body.extend_from_slice(&[0xaa; 32]);
    body.push(0);
    body.extend_from_slice(&2u16.to_be_bytes());
    body.extend_from_slice(&[0x13, 0x01]);
    body.push(1);
    body.push(0);
    body.extend_from_slice(&u16::try_from(exts.len()).unwrap().to_be_bytes());
    body.extend_from_slice(&exts);

    let mut hs = Vec::new();
    hs.push(1);
    let len = body.len();
    hs.push(((len >> 16) & 0xff) as u8);
    hs.push(((len >> 8) & 0xff) as u8);
    hs.push((len & 0xff) as u8);
    hs.extend_from_slice(&body);

    let mut rec = Vec::new();
    rec.extend_from_slice(&[0x16, 0x03, 0x01]);
    rec.extend_from_slice(&u16::try_from(hs.len()).unwrap().to_be_bytes());
    rec.extend_from_slice(&hs);
    rec
}

#[test]
fn mtl_08_the_renewal_is_between_7_and_8_parts_of_24() {
    let hour = 3600;
    for (lifetime, first, last) in [(24, 7, 8), (24 * hour, 7 * hour, 8 * hour)] {
        let delay = |random| renewal_delay(secs(NOW), NOW + lifetime, random);
        assert_eq!(delay(0.0), secs(first));
        assert_eq!(delay(0.5), secs(first + last) / 2);
        assert_eq!(delay(1.0), secs(last));
        for step in 0..=1000 {
            let d = delay(f64::from(step) / 1000.0);
            assert!(
                (secs(first)..=secs(last)).contains(&d),
                "{lifetime} {step} {d:?}"
            );
        }
        // A random value out of its range does not move the limits.
        assert_eq!(delay(-5.0), secs(first));
        assert_eq!(delay(5.0), secs(last));
    }
}

#[test]
fn mtl_08_the_lifetime_starts_at_the_receipt_and_not_at_its_second() {
    // Received 0.6 s into a second: 23.4 s are left, not 24 s.
    let received = Duration::from_millis(NOW * 1000 + 600);
    assert_eq!(
        renewal_delay(received, NOW + 24, 0.0),
        Duration::from_millis(6825)
    );
}

#[test]
fn mtl_08_a_clock_that_goes_back_gives_no_renewal_storm() {
    // The certificate comes from a clock that is behind the one of the receipt: little or no time
    // is left of it.
    for not_after in [0, NOW - 86_400, NOW, NOW + 1, NOW + 3] {
        for random in [0.0, 0.5, 1.0] {
            assert_eq!(
                renewal_delay(secs(NOW), not_after, random),
                secs(1),
                "{not_after}"
            );
        }
    }
    // No input stops the process.
    assert!(renewal_delay(Duration::ZERO, u64::MAX, 1.0) > secs(1));
    assert_eq!(renewal_delay(Duration::MAX, 0, 0.0), secs(1));
}

#[test]
fn mtl_08_the_retry_delays_double_to_60_s_with_a_factor_of_a_half_to_1() {
    let mut backoff = Backoff::default();
    for base in [1, 2, 4, 8, 16, 32, 60, 60, 60] {
        let delay = backoff.failure();
        assert_eq!(retry_delay(delay, 1.0, None), secs(base));
        assert_eq!(retry_delay(delay, 0.75, None), secs(base) * 3 / 4);
        assert_eq!(retry_delay(delay, 0.5, None), secs(base) / 2);
        assert_eq!(retry_delay(delay, -5.0, None), secs(base) / 2);
        assert_eq!(retry_delay(delay, 5.0, None), secs(base));
    }
    backoff.success();
    assert_eq!(retry_delay(backoff.failure(), 1.0, None), secs(1));
}

#[test]
fn mtl_08_only_a_longer_retry_after_replaces_the_delay() {
    assert_eq!(retry_delay(secs(4), 0.5, Some(secs(30))), secs(30));
    assert_eq!(retry_delay(secs(4), 0.5, Some(secs(1))), secs(2));
    assert_eq!(retry_delay(secs(4), 0.5, Some(Duration::ZERO)), secs(2));
}

#[test]
fn mtl_20_the_reasons_have_the_names_of_the_metric() {
    for (reason, name) in [
        (Reason::NoCertificate, "no_certificate"),
        (Reason::Expired, "expired"),
        (Reason::Untrusted, "untrusted"),
        (Reason::InvalidIdentity, "invalid_identity"),
        (Reason::IdentityMismatch, "identity_mismatch"),
        (Reason::Timeout, "timeout"),
        (Reason::Late, "late"),
        (Reason::Limit, "limit"),
        (Reason::Protocol, "protocol"),
    ] {
        assert_eq!(reason.label(), name);
        assert_eq!(reason.to_string(), name);
    }
    assert_eq!(Reason::ALL.len(), 9);
}

#[test]
fn mtl_11_the_modes_have_three_names() {
    assert_eq!("off".parse(), Ok(TlsMode::Off));
    assert_eq!("permissive".parse(), Ok(TlsMode::Permissive));
    assert_eq!("strict".parse(), Ok(TlsMode::Strict));
    for value in ["", "Off", "on", " off"] {
        let refused = Err("expected off, permissive or strict");
        assert_eq!(value.parse::<TlsMode>(), refused, "{value:?}");
    }
}

#[test]
fn mtl_15_receiver_decision_table_all_modes() {
    assert_eq!(MESH_ALPN, "mimic-mesh/1");
    assert_eq!(PERMISSIVE_HOLD, ms(100));

    let mesh_ch = client_hello(&[MESH_ALPN]);
    let app_h2_ch = client_hello(&["h2"]);
    let app_no_alpn_ch = client_hello(&[]);
    let http1 = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n";
    let h2_preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    let other = b"\x01\x02\x03\x04hello";

    for mode in [TlsMode::Off, TlsMode::Permissive, TlsMode::Strict] {
        assert_eq!(
            receiver_decision(mode, 8080, &[], &mesh_ch, ms(0), false, false),
            ReceiverDecision::MeshTls,
            "{mode:?} whole mesh CH"
        );
        for end in 1..mesh_ch.len() {
            assert_eq!(
                receiver_decision(mode, 8080, &[], &mesh_ch[..end], ms(0), false, false),
                ReceiverDecision::Wait,
                "{mode:?} byte {end}/{}",
                mesh_ch.len()
            );
        }
        assert_eq!(
            receiver_decision(mode, 8080, &[], &mesh_ch, ms(50), false, false),
            ReceiverDecision::MeshTls,
            "{mode:?} final byte"
        );

        let expected_plain = if mode == TlsMode::Strict {
            ReceiverDecision::RefusePlain
        } else {
            ReceiverDecision::Plain
        };
        for (name, bytes) in [
            ("tls h2", app_h2_ch.as_slice()),
            ("tls no alpn", app_no_alpn_ch.as_slice()),
            ("http1", http1.as_slice()),
            ("h2 preface", h2_preface.as_slice()),
            ("other", other.as_slice()),
        ] {
            assert_eq!(
                receiver_decision(mode, 8080, &[], bytes, ms(0), false, false),
                expected_plain,
                "{mode:?} {name}"
            );
        }
        if mode == TlsMode::Strict {
            assert_eq!(
                receiver_decision(mode, 9090, &[9090], http1, ms(0), false, false),
                ReceiverDecision::Plain
            );
            assert_eq!(
                receiver_decision(mode, 9090, &[9090], &[], ms(0), true, false),
                ReceiverDecision::HoldApp(ms(100))
            );
            assert_eq!(
                receiver_decision(mode, 9090, &[9090], &[], ms(100), true, false),
                ReceiverDecision::SendAppPlain
            );
        }
        assert_eq!(
            receiver_decision(mode, 8080, &[], &[], ms(0), false, false),
            ReceiverDecision::Wait
        );
    }

    for elapsed in [ms(0), ms(99), ms(100), ms(500)] {
        assert_eq!(
            receiver_decision(TlsMode::Off, 8080, &[], &[], elapsed, true, false),
            ReceiverDecision::SendAppPlain,
            "off app bytes at {elapsed:?}"
        );
    }

    assert_eq!(
        receiver_decision(TlsMode::Permissive, 8080, &[], &[], ms(0), true, false),
        ReceiverDecision::HoldApp(ms(100))
    );
    assert_eq!(
        receiver_decision(TlsMode::Permissive, 8080, &[], &[], ms(99), true, false),
        ReceiverDecision::HoldApp(ms(1))
    );
    assert_eq!(
        receiver_decision(TlsMode::Permissive, 8080, &[], b"ok", ms(100), false, true),
        ReceiverDecision::Plain
    );
    assert_eq!(
        receiver_decision(TlsMode::Strict, 8080, &[], b"ok", ms(0), false, false),
        ReceiverDecision::RefusePlain
    );
    assert_eq!(
        receiver_decision(TlsMode::Permissive, 8080, &[], &[], ms(100), true, false),
        ReceiverDecision::SendAppPlain
    );
    assert_eq!(
        receiver_decision(TlsMode::Permissive, 8080, &[], &[], ms(500), true, false),
        ReceiverDecision::SendAppPlain
    );

    for end in 1..mesh_ch.len() {
        assert_eq!(
            receiver_decision(
                TlsMode::Permissive,
                8080,
                &[],
                &mesh_ch[..end],
                ms(40),
                true,
                false
            ),
            ReceiverDecision::HoldApp(ms(60))
        );
    }
    assert_eq!(
        receiver_decision(
            TlsMode::Permissive,
            8080,
            &[],
            &mesh_ch,
            ms(40),
            true,
            false
        ),
        ReceiverDecision::MeshTls
    );

    for mode in [TlsMode::Off, TlsMode::Permissive] {
        assert_eq!(
            receiver_decision(mode, 8080, &[], &mesh_ch, ms(300), false, true),
            ReceiverDecision::ResetLate,
            "{mode:?} late mesh CH"
        );
    }

    let mut huge = vec![0x16, 0x03, 0x01, 0x40, 0x00, 0x01, 0x00, 0x3f, 0xfc];
    huge.resize(DETECT_LIMIT, 0);
    assert_eq!(
        receiver_decision(TlsMode::Permissive, 8080, &[], &huge, ms(0), false, false),
        ReceiverDecision::Plain
    );
    assert_eq!(
        receiver_decision(TlsMode::Strict, 8080, &[], &huge, ms(0), false, false),
        ReceiverDecision::RefusePlain
    );
}

#[test]
fn mtl_21_receiver_decision_handles_multiple_alpns_and_chunk_boundaries() {
    let multi = client_hello(&["h2", MESH_ALPN]);
    assert_eq!(
        receiver_decision(TlsMode::Permissive, 8080, &[], &multi, ms(0), false, false),
        ReceiverDecision::MeshTls
    );
    let mut acc = Vec::new();
    for chunk in multi.chunks(3) {
        acc.extend_from_slice(chunk);
        let d = receiver_decision(TlsMode::Permissive, 8080, &[], &acc, ms(0), false, false);
        if acc.len() < multi.len() {
            assert_eq!(d, ReceiverDecision::Wait);
        } else {
            assert_eq!(d, ReceiverDecision::MeshTls);
        }
    }
}
