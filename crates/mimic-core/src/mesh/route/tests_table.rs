//! GW-81: the matcher that reads the request side once gives the results of the matcher before
//! #780 (`query_equals`, `header_equals`, `decoded_equals`), kept as test code.

use proptest::prelude::*;

use super::{MatchView, Matches, NameValue, PathView, RequestParts, RuleView, Table, route_holds};

/// Names equal in any case, and a name that no item has.
const HEADER_NAMES: [&str; 6] = ["x-a", "X-A", "x-B", "x-b", "y", "z"];
/// Decoded names of the query items, with names of 62, 63 and 100 bytes: lengths of 63 bytes
/// and more share one bit of the length set (#794).
const QUERY_NAMES: [&str; 7] = [
    "a",
    "A",
    "b",
    "a b",
    "qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqA",
    "qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq",
    "qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq",
];
/// Raw names of the request pairs: escapes, one invalid. The 62-byte name has 64 raw bytes, and
/// the last name of 100 bytes is not an item name.
const RAW_NAMES: [&str; 11] = [
    "a",
    "A",
    "b",
    "a%20b",
    "%61",
    "a+b",
    "%zz",
    "qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq%41",
    "qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq",
    "qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq",
    "rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr",
];
const VALUES: [&str; 11] = [
    ",", "+", "%41", "%4", "%zz", "", "A", "1", "2", "1,2", "2,1",
];
/// Values of the field lines: few, so that the joins of repeated names often meet an item.
const LINE_VALUES: [&str; 4] = ["", "1", "2", ","];

fn items(names: &'static [&'static str]) -> impl Strategy<Value = Vec<NameValue>> {
    prop::collection::vec(
        (
            prop::sample::select(names),
            prop::sample::select(&VALUES[..]),
        )
            .prop_map(|(n, v)| NameValue {
                name: n.into(),
                value: v.into(),
            }),
        0..=3,
    )
}

fn any_match() -> impl Strategy<Value = MatchView> {
    (
        prop::option::of((
            prop::sample::select(vec!["PathPrefix", "Exact"]),
            prop::sample::select(vec!["/", "/a", "/a/b"]),
        )),
        prop::option::of(Just("GET".to_string())),
        items(&HEADER_NAMES),
        items(&QUERY_NAMES),
    )
        .prop_map(|(path, method, headers, query_params)| MatchView {
            headers,
            method,
            path: path.map(|(kind, value)| PathView {
                kind: kind.into(),
                value: value.into(),
            }),
            query_params,
        })
}

fn any_rules() -> impl Strategy<Value = Vec<RuleView>> {
    prop::collection::vec(
        prop::collection::vec(any_match(), 1..=3).prop_map(|matches| RuleView {
            backends: vec![],
            filters: None,
            matches,
            name: None,
            timeouts: None,
        }),
        1..=3,
    )
}

/// An empty pair, a name without `=`, or `name=value`.
fn any_pair() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        prop::sample::select(&RAW_NAMES[..]).prop_map(String::from),
        (
            prop::sample::select(&RAW_NAMES[..]),
            prop::sample::select(&VALUES[..])
        )
            .prop_map(|(n, v)| format!("{n}={v}")),
    ]
}

/// Method, path, query and field lines of a request.
type Request = (
    &'static str,
    &'static str,
    Option<String>,
    Vec<(String, String)>,
);

fn any_request() -> impl Strategy<Value = Request> {
    (
        prop::sample::select(vec!["GET", "POST"]),
        prop::sample::select(vec!["/", "/a", "/a/b", "/b"]),
        any::<bool>(),
        prop::collection::vec(any_pair(), 0..=512),
        prop::collection::vec(
            (
                prop::sample::select(&HEADER_NAMES[..]),
                prop::sample::select(&LINE_VALUES[..]),
            )
                .prop_map(|(n, v)| (n.to_string(), v.to_string())),
            0..=8,
        ),
    )
        .prop_map(|(method, path, absent, pairs, headers)| {
            let query = (!absent || !pairs.is_empty()).then(|| pairs.join("&"));
            (method, path, query, headers)
        })
}

fn with_parts<T>(r: &Request, f: impl FnOnce(&RequestParts) -> T) -> T {
    let (method, path, query, headers) = r;
    let headers: Vec<(&str, &[u8])> = headers
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_bytes()))
        .collect();
    f(&RequestParts {
        method,
        path,
        query: query.as_deref(),
        headers: &headers,
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn gw_81_table_select_equals_the_matcher_before(
        routes in prop::collection::vec(any_rules(), 0..=8),
        r in any_request(),
    ) {
        let table = Table::from_rules(routes.iter().map(Vec::as_slice));
        with_parts(&r, |parts| {
            prop_assert_eq!(table.select(parts), table.select_before(parts));
            Ok(())
        })?;
    }

    #[test]
    fn gw_81_matches_first_equals_the_matcher_before(
        matches in prop::collection::vec(prop::option::of(any_match()), 0..=8),
        r in any_request(),
    ) {
        let compiled = Matches::new(matches.iter().map(Option::as_ref));
        with_parts(&r, |parts| {
            let want = matches
                .iter()
                .position(|m| m.as_ref().is_none_or(|m| route_holds(m, parts)));
            prop_assert_eq!(compiled.first(parts), want);
            Ok(())
        })?;
    }
}
