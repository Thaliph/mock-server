//! MIS-01 to MIS-03 (spec §12.64, #1027).

use super::missing::{MAX_MISSING, MAX_MISSING_BYTES, MAX_TEMPLATE_BYTES, MissingTable, merge};
use super::{Miss, Missing, MissingCall, MissingCalls};

const HOST: &str = "users.test:80";

fn call(template: &str, count: u64, last_seen: u64) -> Missing {
    Missing {
        authority: HOST.into(),
        count,
        last_seen,
        method: "GET".into(),
        reason: "no_match".into(),
        template: template.into(),
    }
}

fn list(calls: Vec<Missing>) -> MissingCalls {
    MissingCalls {
        calls,
        truncated: false,
    }
}

fn record(table: &mut MissingTable, path: &str, now: u64) {
    record_as(table, path, false, now);
}

fn record_as(table: &mut MissingTable, path: &str, grpc: bool, now: u64) {
    let call = MissingCall::new(Miss::NoMatch, HOST.into(), "GET", path, grpc);
    table.record(call.expect("a reason of the list"), now);
}

fn templates(table: &MissingTable) -> Vec<String> {
    let (_, list) = table.snapshot();
    list.calls.into_iter().map(|c| c.template).collect()
}

#[test]
fn mis_01_calls_of_one_template_are_one_entry() {
    let mut table = MissingTable::default();
    record(&mut table, "/users/1?token=canary-1", 10);
    record(&mut table, "/users/2", 12);
    record(&mut table, "/users/3", 11);
    let (_, held) = table.snapshot();
    assert_eq!(held, list(vec![call("/users/{users_id}", 3, 12)]));
}

#[test]
fn mis_01_a_full_table_drops_the_oldest_call() {
    let mut table = MissingTable::default();
    for i in 0..1000u64 {
        let word: String = i
            .to_string()
            .bytes()
            .map(|b| char::from(b - b'0' + b'a'))
            .collect();
        record(&mut table, &format!("/{word}"), i);
    }
    let (_, held) = table.snapshot();
    assert_eq!(held.calls.len(), MAX_MISSING);
    assert!(held.truncated);
    let first = held.calls.iter().map(|c| c.last_seen).min();
    assert_eq!(first, Some(1000 - MAX_MISSING as u64));
}

#[test]
fn mis_01_a_reason_that_no_recording_removes_is_not_kept() {
    let kept_as = |reason| MissingCall::new(reason, HOST.into(), "GET", "/a", false);
    for reason in [Miss::Overload, Miss::ModeUnknown] {
        assert_eq!(kept_as(reason), None);
    }
    let kept = [
        Miss::Authority,
        Miss::Endpoint,
        Miss::NoMatch,
        Miss::Connect,
        Miss::Upgrade,
    ];
    for reason in kept {
        assert!(kept_as(reason).is_some());
    }
}

#[test]
fn mis_01_a_new_entry_into_mock_empties_the_table() {
    let mut table = MissingTable::default();
    table.enter(1);
    record(&mut table, "/a", 1);
    let (before, _) = table.snapshot();
    table.enter(1);
    assert_eq!(table.snapshot().0, before);
    table.enter(3);
    let (after, held) = table.snapshot();
    assert_ne!(after, before);
    assert_eq!(held, MissingCalls::default());
}

#[test]
fn mis_02_a_secret_segment_and_a_long_path_do_not_reach_the_list() {
    let mut table = MissingTable::default();
    record(&mut table, "/reset/someone@example.test/now", 1);
    assert_eq!(templates(&table), ["/reset/{reset_id}/now"]);

    let mut table = MissingTable::default();
    record(&mut table, &format!("/{}", "word/".repeat(300)), 1);
    let held = templates(&table);
    assert_eq!(held.len(), 1);
    assert!(held[0].len() <= MAX_TEMPLATE_BYTES && held[0].ends_with("/word/..."));

    let mut table = MissingTable::default();
    record(&mut table, &format!("/{}", "é".repeat(400)), 1);
    assert_eq!(templates(&table), ["/..."]);
    let (_, held) = table.snapshot();
    assert!(MissingCalls::parse(&held.to_json(), 9).is_some());
}

#[test]
fn mis_02_the_name_of_a_grpc_method_stays() {
    // The first segment has 16 characters or more and a digit: an identifier in another path.
    const METHOD: &str = "/shop.orders.v1.OrderService/Get";
    let mut table = MissingTable::default();
    record_as(&mut table, METHOD, true, 1);
    record_as(&mut table, "/pkg.Svc/someone@example.test", true, 1);
    let held = templates(&table);
    assert_eq!(held.len(), 2);
    assert!(!held[0].contains("someone"));
    assert_eq!(held[1], METHOD);
    let (_, sent) = table.snapshot();
    assert_eq!(MissingCalls::parse(&sent.to_json(), 9), Some(sent));
}

#[test]
fn mis_02_an_escaped_address_and_a_secret_method_do_not_reach_the_list() {
    const ESCAPED: &str = "/a/bob%40x.io";
    let mut table = MissingTable::default();
    record_as(&mut table, ESCAPED, false, 1);
    record_as(&mut table, ESCAPED, true, 1);
    assert_eq!(templates(&table), ["/a/{a_id}"]);

    let key = format!("AKIA{}", "Q7".repeat(8));
    let mut table = MissingTable::default();
    let call = MissingCall::new(Miss::NoMatch, HOST.into(), &key, "/a", false);
    table.record(call.expect("a reason of the list"), 1);
    assert_eq!(table.snapshot().1.calls[0].method, "OTHER");

    let mut sent = list(vec![call_of(&key, ESCAPED)]);
    let read = MissingCalls::parse(&sent.to_json(), 9).expect("a valid list");
    sent.calls[0].method = "OTHER".into();
    sent.calls[0].template = "/a/{param2}".into();
    assert_eq!(read, sent);
}

fn call_of(method: &str, template: &str) -> Missing {
    Missing {
        method: method.into(),
        ..call(template, 1, 1)
    }
}

#[test]
fn mis_02_a_list_of_a_sidecar_passes_the_check_unchanged() {
    let mut table = MissingTable::default();
    for path in [
        "",
        "/",
        "*",
        "/v1/orders/42/items/",
        "/pkg.Svc/Call",
        "/ghp/1",
        "/{ghp_x}",
    ] {
        record(&mut table, path, 5);
    }
    let (_, held) = table.snapshot();
    let mut read = MissingCalls::parse(&held.to_json(), 9).expect("a valid list");
    read.calls.sort_by(|a, b| a.template.cmp(&b.template));
    assert_eq!(read, held);
}

#[test]
fn mis_02_the_controller_applies_the_detectors_again() {
    let mut sent = list(vec![
        call("/reset/someone@example.test", 1, 1),
        call("/a/{someone@example.test}", 1, 1),
        call("/users/{users_id}", 1, 50),
    ]);
    sent.calls[2].authority = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl:80".into();
    // A host is in lower case, so this one is not a scope key.
    assert_eq!(MissingCalls::parse(&sent.to_json(), 9), None);
    sent.calls[2].authority = "sk-live1234567890:80".into();
    let read = MissingCalls::parse(&sent.to_json(), 9).expect("a valid list");
    assert_eq!(read.calls[0].authority, "<redacted>:80");
    let held: Vec<_> = read
        .calls
        .iter()
        .map(|c| (c.template.as_str(), c.last_seen))
        .collect();
    assert_eq!(
        held,
        [
            ("/users/{users_id}", 9),
            ("/reset/{param2}", 1),
            ("/a/{param2}", 1),
        ]
    );
}

#[test]
fn mis_02_a_body_that_breaks_a_rule_is_refused() {
    let refused = |change: fn(&mut Missing)| {
        let mut bad = call("/a", 1, 1);
        change(&mut bad);
        MissingCalls::parse(&list(vec![bad]).to_json(), 9).is_none()
    };
    type Change = fn(&mut Missing);
    let changes: [(u32, Change); 12] = [
        (1, |c| c.authority = "8080".into()),
        (2, |c| c.authority = "Users.test:80".into()),
        (3, |c| c.count = 0),
        (4, |c| c.reason = "overload".into()),
        (5, |c| c.reason = "other".into()),
        (6, |c| c.method = String::new()),
        (7, |c| c.method = "G T".into()),
        (8, |c| c.method = "M".repeat(33)),
        (9, |c| c.template = "a".into()),
        (10, |c| c.template = "/a?b=c".into()),
        (11, |c| c.template = "/a\nb".into()),
        (12, |c| {
            c.template = format!("/{}", "a".repeat(MAX_TEMPLATE_BYTES))
        }),
    ];
    for (case, change) in changes {
        assert!(refused(change), "case {case}");
    }
    let calls = (0..=MAX_MISSING).map(|_| call("/a", 1, 1)).collect();
    assert!(MissingCalls::parse(&list(calls).to_json(), 9).is_none());
    for (case, body) in [
        (1, "{}"),
        (2, r#"{"calls":[],"truncated":false,"more":1}"#),
        (3, "[]"),
    ] {
        let read = MissingCalls::parse(body.as_bytes(), 9);
        assert!(read.is_none(), "body {case}");
    }
    let mut large = br#"{"calls":[],"truncated":false}"#.to_vec();
    large.resize(MAX_MISSING_BYTES + 1, b' ');
    assert!(MissingCalls::parse(&large, 9).is_none());
}

#[test]
fn mis_02_a_body_keeps_its_limit_and_the_latest_calls() {
    let calls = (0..MAX_MISSING as u64)
        .map(|i| call(&format!("/{}", "\"".repeat(500)), 1, i))
        .collect();
    let json = list(calls).to_json();
    assert!(json.len() <= MAX_MISSING_BYTES);
    let read = MissingCalls::parse(&json, 100).expect("a valid list");
    assert!(read.truncated && read.calls.len() < MAX_MISSING);
    assert_eq!(read.calls[0].last_seen, MAX_MISSING as u64 - 1);
}

#[test]
fn mis_03_the_union_adds_the_counts_and_puts_the_latest_first() {
    let one = list(vec![call("/a", 2, 5), call("/a", 1, 6), call("/b", 1, 9)]);
    let two = list(vec![call("/a", 4, 7)]);
    let (merged, truncated) = merge([one, two]);
    let held: Vec<_> = merged
        .iter()
        .map(|m| {
            let c = &m.call;
            (c.template.as_str(), c.count, c.last_seen, m.pods)
        })
        .collect();
    assert_eq!(held, [("/b", 1, 9, 1), ("/a", 7, 7, 2)]);
    assert!(!truncated);

    let many = |from: usize| {
        list(
            (from..from + MAX_MISSING)
                .map(|i| call(&format!("/{i}"), 1, i as u64))
                .collect(),
        )
    };
    let (merged, truncated) = merge([many(0), many(10)]);
    assert_eq!(merged.len(), MAX_MISSING);
    assert_eq!(merged[0].call.template, format!("/{}", MAX_MISSING + 9));
    assert!(truncated);
}
