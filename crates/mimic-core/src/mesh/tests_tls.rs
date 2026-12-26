//! MTL-08: the renewal time and the retry delays of the mesh certificate. MTL-11: the modes. MTL-20: the names of the
//! reasons.

use std::time::Duration;

use super::tls::{Reason, TlsMode, renewal_delay, retry_delay};
use crate::proxy::tls::Backoff;

const NOW: u64 = 1_800_000_000;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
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
        (Reason::Expired, "expired"),
        (Reason::Untrusted, "untrusted"),
        (Reason::InvalidIdentity, "invalid_identity"),
        (Reason::IdentityMismatch, "identity_mismatch"),
        (Reason::Protocol, "protocol"),
    ] {
        assert_eq!(reason.label(), name);
        assert_eq!(reason.to_string(), name);
    }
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
