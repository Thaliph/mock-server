//! MTC-01 and MTC-06 (U): the TCP policy, the decision for opaque TCP in mock, `Mimic-Relayed`
//! and the relayed status (spec §7, §7.4, §7.7, §8, #608).

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;

use proptest::prelude::*;

use super::*;
use crate::Mode;

const NOW: u64 = 1_000_000;
const WINDOW: u64 = 10_000;

fn fields(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(pod, field)| (pod.to_string(), field.to_string()))
        .collect()
}

fn workload(mock: bool, discovery: bool, tcp: TcpPolicy) -> MockSettings {
    MockSettings {
        mock,
        discovery,
        tcp,
        ..MockSettings::default()
    }
}

fn destination(text: &str) -> Destination {
    Destination::from(text.parse::<SocketAddr>().expect("a socket address"))
}

// --- MTC-01: the policy and the effective policy ---------------------------------------

#[test]
fn mtc_01_the_policy_reads_relay_and_refuse_only() {
    assert_eq!("relay".parse(), Ok(TcpPolicy::Relay));
    assert_eq!("refuse".parse(), Ok(TcpPolicy::Refuse));
    for bad in ["drop", "RELAY", "Relay", "1", "", " relay", "refuse "] {
        assert!(bad.parse::<TcpPolicy>().is_err(), "accepted a bad value");
    }
    assert_eq!(
        (TcpPolicy::Relay.as_str(), TcpPolicy::Refuse.to_string()),
        ("relay", "refuse".to_string())
    );
    assert_eq!(TcpPolicy::default(), TcpPolicy::Relay);
}

#[test]
fn mtc_01_without_a_workload_the_policy_is_relay() {
    assert_eq!(effective([]).tcp, TcpPolicy::Relay);
    let relay = workload(true, false, TcpPolicy::Relay);
    assert_eq!(effective([&relay]).tcp, TcpPolicy::Relay);
}

#[test]
fn mtc_01_one_refuse_wins_whatever_its_mode() {
    let relay_mock = workload(true, false, TcpPolicy::Relay);
    let refuse_discovery = workload(false, true, TcpPolicy::Refuse);
    let refuse_none = workload(false, false, TcpPolicy::Refuse);
    for order in [
        vec![&relay_mock, &refuse_discovery],
        vec![&refuse_discovery, &relay_mock],
        vec![&relay_mock, &refuse_none],
    ] {
        let found = effective(order);
        assert_eq!(found.tcp, TcpPolicy::Refuse);
        // The policy changes nothing else.
        assert_eq!(found.mode(), Mode::Mock);
    }
}

#[test]
fn mtc_07_the_header_is_exactly_one_valid_value() {
    assert_eq!(parse_tcp_header(&["refuse"]), Some(TcpPolicy::Refuse));
    assert_eq!(parse_tcp_header(&["relay"]), Some(TcpPolicy::Relay));
    assert_eq!(parse_tcp_header(&[]), None);
    assert_eq!(parse_tcp_header(&["drop"]), None);
    assert_eq!(parse_tcp_header(&["relay", "relay"]), None);
}

// --- MTC-02 to MTC-04: the decision (spec §8 "Opaque TCP in mock") --------------------

#[test]
fn mtc_04_a_passthrough_ip_match_comes_before_the_policy() {
    for kind in [Opaque::Tcp, Opaque::Silent] {
        for policy in [TcpPolicy::Relay, TcpPolicy::Refuse] {
            assert_eq!(opaque(kind, true, policy), OpaqueAction::Passthrough);
        }
    }
}

#[test]
fn mtc_02_refuse_closes_a_tcp_connection_and_relay_relays_it() {
    assert_eq!(
        opaque(Opaque::Tcp, false, TcpPolicy::Refuse),
        OpaqueAction::Close
    );
    assert_eq!(
        opaque(Opaque::Tcp, false, TcpPolicy::Relay),
        OpaqueAction::Relay
    );
}

#[test]
fn mtc_03_refuse_never_connects_a_silent_connection() {
    assert_eq!(
        opaque(Opaque::Silent, false, TcpPolicy::Refuse),
        OpaqueAction::Wait
    );
    assert_eq!(
        opaque(Opaque::Silent, false, TcpPolicy::Relay),
        OpaqueAction::Relay
    );
}

// --- MTC-06: the header check (spec §7.7) ----------------------------------------------

#[test]
fn mtc_06_the_check_accepts_the_grammar_and_gives_the_canonical_form() {
    let checked = Relayed::parse("10.0.0.1:5432,[fd00::1]:6379,more").expect("a valid value");
    assert!(checked.more);
    assert_eq!(checked.destinations.len(), 2);
    assert_eq!(checked.canonical(), "10.0.0.1:5432,[fd00::1]:6379,more");
    // Sorted (IPv4 before IPv6, by number, by port), deduplicated, rewritten.
    let checked =
        Relayed::parse("[FD00:0::1]:6379,10.0.0.10:80,10.0.0.9:443,10.0.0.9:80,10.0.0.9:080")
            .expect("a valid value");
    assert!(!checked.more);
    assert_eq!(
        checked.canonical(),
        "10.0.0.9:80,10.0.0.9:443,10.0.0.10:80,[fd00::1]:6379"
    );
    let eight: Vec<String> = (1..=8).map(|i| format!("10.0.0.{i}:65535")).collect();
    let checked = Relayed::parse(&eight.join(",")).expect("8 destinations pass");
    assert_eq!(checked.destinations.len(), 8);
}

#[test]
fn mtc_06_the_check_refuses_what_spec_7_7_refuses() {
    let nine: Vec<String> = (1..=9).map(|i| format!("10.0.0.{i}:80")).collect();
    let long = format!("10.0.0.1:80,{}", "x".repeat(MAX_RELAYED_BYTES - 11));
    assert_eq!(long.len(), 513);
    let refused = [
        nine.join(","),
        "10.0.0.1:0".to_string(),
        "10.0.0.1:65536".to_string(),
        "db:5432".to_string(),
        "more,10.0.0.1:80".to_string(),
        "10.0.0.1:80,,10.0.0.2:80".to_string(),
        "10.0.0.1:80,".to_string(),
        String::new(),
        "10.0.0.1:80, 10.0.0.2:80".to_string(),
        "10.0.0.1: 80".to_string(),
        long,
        "more".to_string(),
        "10.0.0.1:80,more,more".to_string(),
        "fd00::1:6379".to_string(),
        "[10.0.0.1]:80".to_string(),
        "[fe80::1%2]:80".to_string(),
        "10.0.0.1:+80".to_string(),
        "10.0.0.1".to_string(),
        "010.0.0.1:80".to_string(),
        "10.0.0.1:80,MORE".to_string(),
    ];
    for value in refused {
        assert_eq!(Relayed::parse(&value), None, "a bad value passed");
    }
}

#[test]
fn mtc_06_the_header_of_a_set_is_its_first_8_then_more() {
    assert_eq!(relayed_header(&BTreeSet::new(), false), None);
    assert_eq!(relayed_header(&BTreeSet::new(), true), None);
    let set: BTreeSet<Destination> = ["[fd00::1]:6379", "10.0.0.2:5432", "10.0.0.2:80"]
        .into_iter()
        .map(destination)
        .collect();
    assert_eq!(
        relayed_header(&set, false).as_deref(),
        Some("10.0.0.2:80,10.0.0.2:5432,[fd00::1]:6379")
    );
    assert_eq!(
        relayed_header(&set, true).as_deref(),
        Some("10.0.0.2:80,10.0.0.2:5432,[fd00::1]:6379,more")
    );
    let nine: BTreeSet<Destination> = (1..=9)
        .map(|i| destination(&format!("10.0.0.{i}:80")))
        .collect();
    let sent = relayed_header(&nine, false).expect("a value");
    assert_eq!(sent.split(',').count(), 9);
    assert!(sent.ends_with(",10.0.0.8:80,more"));
    assert!(Relayed::parse(&sent).is_some());
}

/// A destination as a sidecar could see it, IPv4 or IPv6.
fn any_destination() -> impl Strategy<Value = Destination> {
    (any::<bool>(), any::<u128>(), 1u16..).prop_map(|(v6, bits, port)| {
        let ip = if v6 {
            std::net::IpAddr::from(bits.to_be_bytes())
        } else {
            std::net::IpAddr::from((bits as u32).to_be_bytes())
        };
        Destination::from(SocketAddr::new(ip, port))
    })
}

proptest! {
    /// What a sidecar sends always passes the check, and the check gives it back unchanged.
    #[test]
    fn mtc_06_every_header_a_sidecar_sends_passes_and_is_canonical(
        set in proptest::collection::btree_set(any_destination(), 0..20),
        full in any::<bool>(),
    ) {
        match relayed_header(&set, full) {
            None => prop_assert!(set.is_empty()),
            Some(sent) => {
                prop_assert!(sent.len() <= MAX_RELAYED_BYTES);
                let checked = Relayed::parse(&sent);
                prop_assert!(checked.is_some());
                let checked = checked.unwrap_or_default();
                prop_assert_eq!(checked.canonical(), sent);
                prop_assert_eq!(checked.more, full || set.len() > MAX_RELAYED);
                let first: BTreeSet<Destination> =
                    set.iter().copied().take(MAX_RELAYED).collect();
                prop_assert_eq!(checked.destinations, first);
            }
        }
    }

    /// The check never panics; what passes is bounded and its canonical form is a fixed point.
    #[test]
    fn mtc_06_the_check_is_total_and_its_canonical_form_is_stable(text in "[0-9a-fA-F:.,\\[\\]more ]{0,80}") {
        if let Some(checked) = Relayed::parse(&text) {
            prop_assert!((1..=MAX_RELAYED).contains(&checked.destinations.len()));
            let canonical = checked.canonical();
            prop_assert!(canonical.len() <= MAX_RELAYED_BYTES);
            prop_assert_eq!(Relayed::parse(&canonical), Some(checked));
        }
    }
}

// --- MTC-06: the relayed status (spec §7.4) --------------------------------------------

#[test]
fn mtc_06_the_status_is_the_union_of_the_counted_pods_in_address_order() {
    let pulls = fields(&[
        ("a", "mock 999000"),
        ("b", "mock 995000"),
        ("c", "discovery 999500"),
        ("old", "mock 100"),
        ("bad", "turbo 999000"),
        ("none", "mock 999000"),
    ]);
    let relayed = fields(&[
        ("a", "10.0.0.2:5432,[fd00::1]:6379"),
        ("b", "10.0.0.2:5432,10.0.0.1:80"),
        ("c", "10.0.0.3:80"),
        ("old", "10.0.0.4:80"),
        ("bad", "10.0.0.5:80"),
        ("ghost", "10.0.0.6:80"),
    ]);
    let found = relayed_status(Mode::Mock, &pulls, &relayed, WINDOW, NOW);
    assert_eq!(
        found,
        RelayedStatus {
            relayed: vec![
                "10.0.0.1:80".into(),
                "10.0.0.2:5432".into(),
                "[fd00::1]:6379".into()
            ],
            truncated: false,
            unreadable: 0,
        }
    );
}

#[test]
fn mtc_06_nine_destinations_or_a_field_with_more_truncate() {
    let pulls = fields(&[("a", "mock 999000"), ("b", "mock 999000")]);
    let first: Vec<String> = (1..=5).map(|i| format!("10.0.0.{i}:80")).collect();
    let second: Vec<String> = (5..=9).map(|i| format!("10.0.0.{i}:80")).collect();
    let relayed = fields(&[("a", &first.join(",")), ("b", &second.join(","))]);
    let found = relayed_status(Mode::Mock, &pulls, &relayed, WINDOW, NOW);
    assert_eq!(found.relayed.len(), 8);
    assert_eq!(
        (found.relayed[0].as_str(), found.relayed[7].as_str()),
        ("10.0.0.1:80", "10.0.0.8:80")
    );
    assert!(found.truncated);
    // Eight in the union: not truncated.
    let relayed = fields(&[("a", &first.join(",")), ("b", &second[..4].join(","))]);
    let found = relayed_status(Mode::Mock, &pulls, &relayed, WINDOW, NOW);
    assert_eq!((found.relayed.len(), found.truncated), (8, false));
    // One field that ends with `more`.
    let relayed = fields(&[("a", "10.0.0.1:80,more")]);
    let found = relayed_status(Mode::Mock, &pulls, &relayed, WINDOW, NOW);
    assert_eq!(
        (found.relayed, found.truncated),
        (vec!["10.0.0.1:80".to_string()], true)
    );
}

#[test]
fn mtc_06_unreadable_fields_are_not_used_and_counted() {
    let pulls = fields(&[("a", "mock 999000"), ("b", "mock 999000")]);
    let relayed = fields(&[("a", "10.0.0.1:80"), ("b", "db:5432,more")]);
    let found = relayed_status(Mode::Mock, &pulls, &relayed, WINDOW, NOW);
    assert_eq!(
        found,
        RelayedStatus {
            relayed: vec!["10.0.0.1:80".into()],
            truncated: false,
            unreadable: 1,
        }
    );
}

#[test]
fn mtc_06_outside_mock_or_with_an_empty_union_both_fields_are_absent() {
    let pulls = fields(&[("a", "discovery 999000"), ("b", "none 999000")]);
    let relayed = fields(&[("a", "10.0.0.1:80,more"), ("b", "10.0.0.2:80,more")]);
    for mode in [Mode::Discovery, Mode::None] {
        let found = relayed_status(mode, &pulls, &relayed, WINDOW, NOW);
        assert_eq!(found, RelayedStatus::default());
    }
    let pulls = fields(&[("a", "mock 999000")]);
    let found = relayed_status(Mode::Mock, &pulls, &BTreeMap::new(), WINDOW, NOW);
    assert_eq!(found, RelayedStatus::default());
}
