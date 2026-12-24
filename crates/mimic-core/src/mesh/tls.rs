//! The times of the mesh certificate of a process (spec §7.13 "Identity and certificates"). The
//! clock and the random values are inputs.

use std::time::Duration;

/// How long to wait after the receipt of a certificate before its renewal: from 7/24 to 8/24 of
/// the time from `received` (since the Unix epoch) to `not_after` (Unix seconds), at `random`
/// (0 to 1), and never below 1 s.
///
/// This is a delay and not a time of day: a clock that changes later does not move the renewal.
pub fn renewal_delay(received: Duration, not_after: u64, random: f64) -> Duration {
    Duration::from_secs(not_after)
        .saturating_sub(received)
        .mul_f64((7.0 + random.clamp(0.0, 1.0)) / 24.0)
        .max(Duration::from_secs(1))
}

/// How long to wait after a failed certificate request: `base` times 0.5 to 1, at `random` (0 to
/// 1), or `retry_after` if that is longer. `base` comes from [`crate::proxy::tls::Backoff`].
pub fn retry_delay(base: Duration, random: f64, retry_after: Option<Duration>) -> Duration {
    base.mul_f64(0.5 + random.clamp(0.0, 1.0) / 2.0)
        .max(retry_after.unwrap_or_default())
}
