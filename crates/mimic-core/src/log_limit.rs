//! The limit of the access lines of refusals (spec §9 "Refusal lines"): for each key (a pair
//! of `direction` and `reason`), a window of one second starts at the first refusal; the first
//! [`LINES`] refusals of a window write their line, the others none, and the next refusal
//! after a window with skipped lines first reports them. Pure: the caller passes the time.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::time::Duration;

/// The access lines of a window.
pub const LINES: u32 = 10;
/// The length of a window.
pub const WINDOW: Duration = Duration::from_secs(1);

/// What to do with the access line of one refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    Write,
    Skip,
    /// Write the WARN line with `suppressed`, the skipped refusals of the last window, then
    /// the access line.
    Warn {
        suppressed: u64,
    },
}

/// The windows of the keys seen so far.
#[derive(Debug)]
pub struct LogLimit<K> {
    windows: BTreeMap<K, Window>,
}

impl<K> Default for LogLimit<K> {
    fn default() -> Self {
        LogLimit {
            windows: BTreeMap::new(),
        }
    }
}

#[derive(Debug)]
struct Window {
    start: Duration,
    written: u32,
    skipped: u64,
}

impl<K: Ord> LogLimit<K> {
    /// A refusal of `key` at `now`.
    pub fn refusal(&mut self, key: K, now: Duration) -> Line {
        match self.windows.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(Window {
                    start: now,
                    written: 1,
                    skipped: 0,
                });
                Line::Write
            }
            Entry::Occupied(entry) => entry.into_mut().refusal(now),
        }
    }
}

impl Window {
    fn refusal(&mut self, now: Duration) -> Line {
        // A time before the start (`saturating_sub` gives zero) counts in this window.
        if now.saturating_sub(self.start) >= WINDOW {
            let suppressed = std::mem::take(&mut self.skipped);
            self.start = now;
            self.written = 1;
            return if suppressed == 0 {
                Line::Write
            } else {
                Line::Warn { suppressed }
            };
        }
        if self.written < LINES {
            self.written += 1;
            Line::Write
        } else {
            self.skipped = self.skipped.saturating_add(1);
            Line::Skip
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const OUT_NO_ROUTE: (&str, &str) = ("outbound", "no-route");
    const IN_NO_ROUTE: (&str, &str) = ("inbound", "no-route");
    const GW_INVALID: (&str, &str) = ("gateway", "invalid-request");

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn gw_70_a_window_writes_10_lines_then_the_next_refusal_reports_the_skipped_ones() {
        let mut limit = LogLimit::default();
        let mut got = vec![limit.refusal(OUT_NO_ROUTE, ms(0))];
        got.extend((0..24).map(|i| limit.refusal(OUT_NO_ROUTE, ms(10 + i * 37))));
        let mut want = vec![Line::Write; 10];
        want.extend([Line::Skip; 15]);
        assert_eq!(got, want);
        assert_eq!(
            limit.refusal(OUT_NO_ROUTE, ms(1000)),
            Line::Warn { suppressed: 15 }
        );
        assert_eq!(limit.refusal(OUT_NO_ROUTE, ms(1500)), Line::Write);
        assert_eq!(limit.refusal(OUT_NO_ROUTE, ms(2600)), Line::Write);
    }

    #[test]
    fn gw_70_each_pair_has_its_own_window() {
        let mut limit = LogLimit::default();
        for _ in 0..10 {
            assert_eq!(limit.refusal(OUT_NO_ROUTE, ms(0)), Line::Write);
        }
        assert_eq!(limit.refusal(OUT_NO_ROUTE, ms(1)), Line::Skip);
        for key in [IN_NO_ROUTE, GW_INVALID] {
            for _ in 0..10 {
                assert_eq!(limit.refusal(key, ms(2)), Line::Write);
            }
            assert_eq!(limit.refusal(key, ms(3)), Line::Skip);
            assert_eq!(limit.refusal(key, ms(3)), Line::Skip);
        }
        assert_eq!(
            limit.refusal(OUT_NO_ROUTE, ms(1000)),
            Line::Warn { suppressed: 1 }
        );
        assert_eq!(
            limit.refusal(IN_NO_ROUTE, ms(1002)),
            Line::Warn { suppressed: 2 }
        );
        assert_eq!(
            limit.refusal(GW_INVALID, ms(1002)),
            Line::Warn { suppressed: 2 }
        );
    }

    #[test]
    fn gw_70_a_time_before_the_window_counts_in_it_and_does_not_panic() {
        let mut limit = LogLimit::default();
        assert_eq!(limit.refusal(GW_INVALID, ms(5000)), Line::Write);
        for _ in 0..9 {
            assert_eq!(limit.refusal(GW_INVALID, ms(4000)), Line::Write);
        }
        assert_eq!(limit.refusal(GW_INVALID, Duration::ZERO), Line::Skip);
        assert_eq!(
            limit.refusal(GW_INVALID, ms(6000)),
            Line::Warn { suppressed: 1 }
        );
    }

    proptest! {
        #[test]
        fn gw_70_windows_write_at_most_10_lines_and_every_refusal_is_accounted(
            calls in prop::collection::vec((0usize..3, 0u64..6000), 0..400),
        ) {
            let keys = [OUT_NO_ROUTE, IN_NO_ROUTE, GW_INVALID];
            let mut limit = LogLimit::default();
            // Per key: refusals, lines written, `suppressed` reported, and the window as the
            // spec defines it (its start and its lines).
            let mut refusals = [0u64; 3];
            let mut written = [0u64; 3];
            let mut reported = [0u64; 3];
            let mut window: [Option<(u64, u32)>; 3] = [None; 3];
            for &(k, t) in &calls {
                let line = limit.refusal(keys[k], ms(t));
                refusals[k] += 1;
                let new = window[k].is_none_or(|(start, _)| t >= start + 1000);
                if new {
                    window[k] = Some((t, 0));
                }
                if let Line::Warn { suppressed } = line {
                    prop_assert!(new, "a warn only at the start of a window");
                    prop_assert!(suppressed > 0);
                    reported[k] += suppressed;
                }
                if line != Line::Skip {
                    written[k] += 1;
                    if let Some((_, lines)) = window[k].as_mut() {
                        *lines += 1;
                        prop_assert!(*lines <= LINES);
                    }
                } else {
                    prop_assert!(window[k].is_some_and(|(_, lines)| lines == LINES));
                }
            }
            // One more refusal of each key far later reports the skips no warn reported yet.
            for (k, key) in keys.into_iter().enumerate() {
                let unreported = match limit.refusal(key, ms(10_000)) {
                    Line::Warn { suppressed } => suppressed,
                    Line::Write => 0,
                    Line::Skip => panic!("a refusal after the window is skipped"),
                };
                prop_assert_eq!(written[k] + reported[k] + unreported, refusals[k]);
            }
        }
    }
}
