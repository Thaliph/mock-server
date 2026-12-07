//! MSX-01, MSX-02 and MSX-05 (core part): the match policy of the lookup (spec §8, #607) and the
//! effective policy of a deployment (spec §7).

use super::*;
use crate::traffic::MatchPolicy;

/// The tier or the miss of a request under `policy`.
fn tier_as(index: &Index, r: &Req, policy: MatchPolicy) -> Result<Tier, Miss> {
    r.with(|q| index.lookup(&Redactor::default(), q, policy))
        .map(|hit| hit.tier)
}

/// A set with one `POST /lines` endpoint: three samples that differ in the item, the quantity and
/// the colour, each recorded three times so that nothing is volatile.
fn lines() -> Index {
    let sample = |status: u16, item: &str, qty: u32, color: &str| {
        repeat(
            ex("POST", "/lines", status)
                .req_json(&format!(
                    r#"{{"item":"{item}","qty":{qty},"color":"{color}"}}"#
                ))
                .resp(JSON, &format!(r#"{{"s":{status}}}"#)),
            3,
        )
    };
    index(&record(
        &[
            sample(200, "a", 1, "red"),
            sample(201, "b", 2, "red"),
            sample(202, "b", 3, "blue"),
        ]
        .concat(),
    ))
}

#[test]
fn msx_01_strict_answers_an_exact_sample_and_the_name_of_the_miss_is_no_match() {
    let set = orders();
    let index = index(&set);
    // A volatile query key, a redacted field, a placeholder field and a header value do not count.
    let r = req("POST", "/orders")
        .query("ts=9999")
        .json(r#"{"item":"b","token":"other","memo":"hi"}"#)
        .header("x-request-id", "something-else")
        .header("authorization", "Bearer nope");
    assert_eq!(tier_as(&index, &r, MatchPolicy::Strict), Ok(Tier::Exact));
    let strict = ask_as(&index, &r, MatchPolicy::Strict).expect("an answer");
    assert_eq!(strict.0, Tier::Exact);
    assert_eq!(strict.1.status, first_sample_with(&set, r#""item":"b""#));

    assert_eq!(Miss::NoMatch.as_str(), "no_match");
    let (miss, endpoint) = (Miss::NoMatch.response(), Miss::Endpoint.response());
    assert_eq!(
        (miss.status, &miss.headers),
        (endpoint.status, &endpoint.headers)
    );
    assert_eq!(miss.status, 599);
    assert!(miss.body().is_empty() && miss.trailers.is_empty());
}

#[test]
fn msx_01_a_request_that_differs_in_one_leaf_or_shares_no_field_is_a_miss_no_match() {
    let index = lines();
    // One differing leaf: the `endpoint` tier under `lenient`.
    let one = req("POST", "/lines").json(r#"{"item":"b","qty":9,"color":"blue"}"#);
    assert_eq!(
        tier_as(&index, &one, MatchPolicy::Lenient),
        Ok(Tier::Endpoint)
    );
    assert_eq!(
        tier_as(&index, &one, MatchPolicy::Strict),
        Err(Miss::NoMatch)
    );
    // No shared field: the `fallback` tier under `lenient`.
    let none = req("POST", "/lines").json(r#"{"item":"z","qty":9,"color":"green"}"#);
    assert_eq!(
        tier_as(&index, &none, MatchPolicy::Lenient),
        Ok(Tier::Fallback)
    );
    assert_eq!(
        tier_as(&index, &none, MatchPolicy::Strict),
        Err(Miss::NoMatch)
    );
    // The request of a sample is still exact.
    let same = req("POST", "/lines").json(r#"{"item":"b","qty":3,"color":"blue"}"#);
    assert_eq!(tier_as(&index, &same, MatchPolicy::Strict), Ok(Tier::Exact));
}

#[test]
fn msx_01_no_sample_with_the_most_frequent_status_is_a_miss_no_match() {
    let mut exchanges = repeat(ex("GET", "/x", 200).resp(JSON, r#"{"a":1}"#), 5);
    exchanges.push(ex("GET", "/x", 500).resp(JSON, r#"{"a":2}"#));
    let mut set = record(&exchanges);
    set.authorities
        .get_mut(AUTH)
        .expect("authority")
        .endpoints
        .iter_mut()
        .for_each(|e| e.samples.retain(|s| s.status() != 200));
    let index = index(&set);
    let r = req("GET", "/x").query("zzz=1");
    assert_eq!(
        tier_as(&index, &r, MatchPolicy::Lenient),
        Ok(Tier::Fallback)
    );
    assert_eq!(tier_as(&index, &r, MatchPolicy::Strict), Err(Miss::NoMatch));
}

#[test]
fn msx_01_the_other_misses_are_the_same_under_both_policies() {
    let index = index(&record(&[ex("GET", "/users/42", 200)]));
    let mut other = req("GET", "/users/42");
    other.target = None;
    other.sni = None;
    let empty = Index::build(EgressSet {
        authorities: SortedMap::new(),
        format: 1,
    });
    let only = self::index(&record(&repeat(ex("GET", "/ws", 101), 3)));
    for policy in [MatchPolicy::Strict, MatchPolicy::Lenient] {
        assert_eq!(
            tier_as(&empty, &req("GET", "/users/42"), policy),
            Err(Miss::Authority)
        );
        assert_eq!(tier_as(&index, &other, policy), Err(Miss::Authority));
        assert_eq!(
            tier_as(&index, &req("HEAD", "/users/42"), policy),
            Err(Miss::Endpoint)
        );
        assert_eq!(
            tier_as(&index, &req("GET", "/users"), policy),
            Err(Miss::Endpoint)
        );
        assert_eq!(
            tier_as(&only, &req("GET", "/ws"), policy),
            Err(Miss::Endpoint)
        );
    }
}

#[test]
fn msx_01_a_grpc_call_with_the_message_of_a_sample_is_exact_and_another_message_is_no_match() {
    let index = two_methods();
    let exact = Some(framed(r#"{"1":"a"}"#));
    assert_eq!(
        tier_as(
            &index,
            &grpc_req("/pkg.Svc/Get", exact),
            MatchPolicy::Strict
        ),
        Ok(Tier::Exact)
    );
    let other = Some(framed(r#"{"1":"c"}"#));
    let r = grpc_req("/pkg.Svc/Get", other);
    assert_eq!(
        tier_as(&index, &r, MatchPolicy::Lenient),
        Ok(Tier::Fallback)
    );
    assert_eq!(tier_as(&index, &r, MatchPolicy::Strict), Err(Miss::NoMatch));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(10_000))]

    #[test]
    fn msx_01_strict_gives_what_lenient_gives_for_exact_and_misses_and_no_match_for_the_rest(
        exchanges in proptest::collection::vec(arb_ex(), 0..6),
        method in prop_oneof![Just("GET"), Just("POST"), Just("HEAD")],
        path in prop_oneof![Just("/a"), Just("/a/1"), Just("/a/9"), Just("/b/x"), Just("/zz")],
        query in prop_oneof![Just(""), Just("x=1"), Just("x=2&y=3"), Just("z=9")],
        body in prop_oneof![
            Just(None),
            Just(Some(r#"{"k":1,"v":"s"}"#)),
            Just(Some(r#"{"k":2,"v":"t"}"#)),
        ],
    ) {
        let index = index(&record(&exchanges));
        let mut r = req(method, path).query(query);
        if let Some(body) = body {
            r = r.json(body);
        }
        let lenient = tier_as(&index, &r, MatchPolicy::Lenient);
        let strict = tier_as(&index, &r, MatchPolicy::Strict);
        match lenient {
            Ok(Tier::Exact) | Err(_) => prop_assert_eq!(strict, lenient),
            Ok(Tier::Endpoint | Tier::Fallback) => prop_assert_eq!(strict, Err(Miss::NoMatch)),
        }
    }
}

#[test]
fn msx_02_the_lenient_lookup_gives_the_tiers_of_mck_03() {
    let index = lines();
    let r = req("POST", "/lines").json(r#"{"item":"b","qty":9,"color":"blue"}"#);
    let (tier, response) = ask_as(&index, &r, MatchPolicy::Lenient).expect("an answer");
    assert_eq!((tier, response.status), (Tier::Endpoint, 202));
    assert_eq!(header(&response, "x-mimic-match"), Some("endpoint"));
    let r = req("POST", "/lines").json(r#"{"item":"z","qty":9,"color":"green"}"#);
    let (tier, response) = ask_as(&index, &r, MatchPolicy::Lenient).expect("an answer");
    assert_eq!((tier, response.status), (Tier::Fallback, 200));
}

// --- MSX-05: the effective policy ------------------------------------------------------------

fn matching(policy: MatchPolicy) -> MockSettings {
    MockSettings {
        matching: policy,
        ..MockSettings::default()
    }
}

#[test]
fn msx_05_the_effective_policy_is_lenient_only_when_each_workload_says_lenient() {
    let (lenient, strict) = (
        matching(MatchPolicy::Lenient),
        matching(MatchPolicy::Strict),
    );
    assert_eq!(effective([]).matching, MatchPolicy::Strict);
    assert_eq!(effective([&lenient]).matching, MatchPolicy::Lenient);
    assert_eq!(
        effective([&lenient, &lenient]).matching,
        MatchPolicy::Lenient
    );
    // A workload without `spec.mock.match` is `strict`.
    assert_eq!(MockSettings::default().matching, MatchPolicy::Strict);
    assert_eq!(
        effective([&lenient, &MockSettings::default()]).matching,
        MatchPolicy::Strict
    );
    assert_eq!(
        effective([&MockSettings::default(), &lenient]).matching,
        MatchPolicy::Strict
    );
    assert_eq!(effective([&lenient, &strict]).matching, MatchPolicy::Strict);
    assert_eq!(effective([&strict, &lenient]).matching, MatchPolicy::Strict);
    // Whatever the mode of the strict one.
    for mode in [(false, false), (true, false), (false, true)] {
        let other = MockSettings {
            mock: mode.0,
            discovery: mode.1,
            matching: MatchPolicy::Strict,
            ..MockSettings::default()
        };
        assert_eq!(
            effective([&lenient, &other]).matching,
            MatchPolicy::Strict,
            "{mode:?}"
        );
        assert_eq!(
            effective([&other, &lenient]).matching,
            MatchPolicy::Strict,
            "{mode:?}"
        );
    }
    // The policy does not change the other fields.
    let mocked = MockSettings {
        mock: true,
        factor: 50,
        matching: MatchPolicy::Lenient,
        ..MockSettings::default()
    };
    let found = effective([&mocked]);
    assert_eq!((found.mode(), found.factor), (Mode::Mock, 50));
}

#[test]
fn msx_05_the_policy_is_one_type_and_is_written_as_strict_or_lenient() {
    let same: crate::mock::MatchPolicy = crate::traffic::MatchPolicy::Strict;
    assert_eq!(same, MatchPolicy::Strict);
    assert_eq!(MatchPolicy::Strict.as_str(), "strict");
    assert_eq!(MatchPolicy::Lenient.as_str(), "lenient");
    assert_eq!(MatchPolicy::Strict.to_string(), "strict");
    assert_eq!(MatchPolicy::default(), MatchPolicy::Strict);
    assert_eq!("strict".parse::<MatchPolicy>(), Ok(MatchPolicy::Strict));
    assert_eq!("lenient".parse::<MatchPolicy>(), Ok(MatchPolicy::Lenient));
    for bad in ["Strict", "LENIENT", "", "exact", "strict,lenient"] {
        assert!(bad.parse::<MatchPolicy>().is_err());
    }
}

#[test]
fn msx_05_the_match_header_is_exactly_one_valid_value() {
    assert_eq!(parse_match_header(&["strict"]), Some(MatchPolicy::Strict));
    assert_eq!(parse_match_header(&["lenient"]), Some(MatchPolicy::Lenient));
    for bad in [
        &[][..],
        &["Strict"],
        &["LENIENT"],
        &[""],
        &["strict,lenient"],
        &["strict", "lenient"],
        &["strict", "strict"],
    ] {
        assert_eq!(parse_match_header(bad), None, "{bad:?}");
    }
}
