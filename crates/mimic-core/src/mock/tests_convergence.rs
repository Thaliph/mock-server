//! MCK-07: mode convergence from the `:pulls` fields (spec §7.4).

use std::collections::BTreeMap;

use super::*;
use crate::Mode;

const NOW: u64 = 1_000_000;
const WINDOW: u64 = 10_000;

fn pulls(fields: &[(&str, &str)]) -> BTreeMap<String, String> {
    fields
        .iter()
        .map(|(pod, field)| (pod.to_string(), field.to_string()))
        .collect()
}

#[test]
fn mck_07_pods_carrying_the_effective_mode_and_the_other_one_are_counted() {
    let p = pulls(&[
        ("a", "mock 999000"),
        ("b", "mock 995000"),
        ("c", "discovery 999500"),
    ]);
    let c = convergence(Mode::Mock, &p, WINDOW, NOW);
    assert_eq!((c.pods, c.other_pods, c.unreadable), (2, 1, 0));
    let c = convergence(Mode::Discovery, &p, WINDOW, NOW);
    assert_eq!((c.pods, c.other_pods), (1, 2));
}

#[test]
fn mck_07_the_window_edge_counts_and_older_fields_are_in_neither_count() {
    let p = pulls(&[
        ("edge", "mock 990000"),
        ("old", "mock 989999"),
        ("old-other", "discovery 100"),
    ]);
    let c = convergence(Mode::Mock, &p, WINDOW, NOW);
    assert_eq!((c.pods, c.other_pods, c.unreadable), (1, 0, 0));
}

#[test]
fn mck_07_unreadable_fields_are_in_neither_count_and_reported() {
    let p = pulls(&[
        ("ok", "mock 999000"),
        ("nospace", "mock"),
        ("badmode", "turbo 999000"),
        ("badms", "mock soon"),
        ("empty", ""),
        ("future", "mock 2000000"),
    ]);
    let c = convergence(Mode::Mock, &p, WINDOW, NOW);
    assert_eq!((c.pods, c.other_pods, c.unreadable), (1, 0, 5));
}

#[test]
fn mck_07_a_little_clock_skew_ahead_still_counts() {
    let p = pulls(&[("a", "mock 1030000"), ("b", "discovery 1060000")]);
    let c = convergence(Mode::Mock, &p, WINDOW, NOW);
    assert_eq!((c.pods, c.other_pods, c.unreadable), (1, 1, 0));
}

#[test]
fn mck_07_no_fields_give_zero_counts() {
    let c = convergence(Mode::Mock, &BTreeMap::new(), WINDOW, NOW);
    assert_eq!(c, Convergence::default());
}

#[test]
fn non_02_a_none_field_counts_like_any_other_mode() {
    let p = pulls(&[
        ("a", "none 999000"),
        ("b", "none 995000"),
        ("c", "discovery 999500"),
        ("old", "none 100"),
    ]);
    let c = convergence(Mode::None, &p, WINDOW, NOW);
    assert_eq!((c.pods, c.other_pods, c.unreadable), (2, 1, 0));
    let c = convergence(Mode::Discovery, &p, WINDOW, NOW);
    assert_eq!((c.pods, c.other_pods), (1, 2));
}

#[test]
fn mav_03_sets_status_collects_in_window_deduped_sorted_and_capped() {
    let p = pulls(&[
        ("a", "mock 999000"),
        ("b", "discovery 995000"),
        ("c", "none 990000"),
        ("d", "mock 999000"),
        ("e", "mock 999000"),
        ("f", "mock 999000"),
        ("old", "mock 989999"),
        ("future", "mock 2000000"),
        ("bad", "bogus"),
    ]);
    let s = pulls(&[
        ("a", "2-zeta"),
        ("b", "\"2-alpha\""),
        ("c", "2-eta"),
        ("d", "2-beta"),
        ("e", "2-beta"),
        ("f", "2-delta"),
        ("old", "2-old"),
        ("future", "2-future"),
        ("bad", "2-badpull"),
        ("missing-pull", "2-nopull"),
    ]);
    let out = sets_status(&p, &s, WINDOW, NOW);
    assert_eq!(
        out,
        SetsStatus {
            sets: vec![
                "2-alpha".into(),
                "2-beta".into(),
                "2-delta".into(),
                "2-eta".into(),
            ],
            unreadable: 0,
        }
    );
    assert_eq!(MAX_SETS, 4);
}

#[test]
fn mav_03_sets_status_skips_and_counts_unreadable_sets_on_in_window_pods() {
    let p = pulls(&[
        ("ok", "mock 999000"),
        ("bad1", "discovery 999000"),
        ("bad2", "mock 999000"),
        ("old-bad", "mock 100"),
    ]);
    let s = pulls(&[
        ("ok", "2-valid"),
        ("bad1", "2 bad space"),
        ("bad2", ""),
        ("old-bad", "bad old"),
    ]);
    let out = sets_status(&p, &s, WINDOW, NOW);
    assert_eq!(
        out,
        SetsStatus {
            sets: vec!["2-valid".into()],
            unreadable: 2,
        }
    );
}

#[test]
fn vm_16_convergence_counts_vm_prefixed_pulls_apart_from_pods() {
    let p = pulls(&[
        ("pod-a", "mock 999000"),
        ("pod-b", "discovery 999000"),
        ("vm:vm-1", "mock 999000"),
        ("vm:vm-2", "discovery 999000"),
        ("vm:old", "mock 100"),
        ("vm:bad", "garbage"),
    ]);
    let c = convergence(Mode::Mock, &p, WINDOW, NOW);
    assert_eq!(
        (
            c.pods,
            c.other_pods,
            c.instances,
            c.other_instances,
            c.unreadable
        ),
        (1, 1, 1, 1, 1)
    );
}
