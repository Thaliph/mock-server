//! PTH-01 to PTH-05: declared paths come before the heuristics (spec §6).

use std::net::SocketAddr;
use std::sync::Arc;

use proptest::prelude::*;

use super::observed::Observation;
use super::paths::Paths;
use super::redact::Redactor;
use super::report::{Direction, Exchange, Limits, MAX_FOLDS, Outcome, Report, Via, merge};
use super::scope::ScopeKey;
use super::store::{merge_bounded, merge_bounded_json};

fn limits(max_literals: usize) -> Limits {
    Limits {
        max_literals,
        max_endpoints: 256,
        max_authorities: 64,
        sample_budget: 16 << 20,
    }
}

fn exchange(direction: Direction, path: &str) -> Exchange<'_> {
    Exchange {
        direction,
        port: 8080,
        method: "GET",
        path,
        status: 200,
        head_ms: 1,
        host: None,
        grpc: false,
        grpc_schema: None,
        observation: Observation::default(),
    }
}

fn new_report(declared: &[&str]) -> Report {
    let mut report = Report::new(None);
    report.set_paths(Arc::new(Paths::new(declared.iter().copied())));
    report
}

fn record(report: &mut Report, max: usize, path: &str) -> Outcome {
    let exchange = exchange(Direction::Inbound, path);
    report.record(&limits(max), &Redactor::default(), &exchange)
}

fn recorded(max: usize, declared: &[&str], paths: &[&str]) -> Report {
    let mut report = new_report(declared);
    for path in paths {
        record(&mut report, max, path);
    }
    report
}

fn templates(report: &Report) -> Vec<String> {
    report.endpoints().into_iter().map(|e| e.template).collect()
}

fn causes(report: &Report) -> Vec<Vec<&'static str>> {
    let endpoints = report.endpoints();
    let of = |e| report.causes(e).into_iter().map(|c| c.as_str()).collect();
    endpoints.iter().map(of).collect()
}

#[test]
fn pth_01_the_grammar_of_an_entry() {
    for good in [
        "/products/{sku}",
        "/products/product-search-1",
        "/v1/a.b_c~d+e:f=g/",
        "/42",
        "users.shop.svc:8080/users/{id}",
        "[2001:db8::1]:80/users/{id}",
    ] {
        assert!(Paths::valid(good), "{good} is an entry");
    }
    let long = format!("/{}", "a".repeat(256));
    let deep = "/a".repeat(33);
    for bad in [
        "",
        "/",
        "products",
        "users.shop.svc/users",
        "Users.shop.svc:80/users",
        "8080/users",
        "/a//b",
        "/a/{}",
        "/a/{b c}",
        "/a/x{b}",
        "/a?b=c",
        "/a/%41",
        "/a,b",
        "/a@example.com",
        // A redaction detector catches it: it is never a literal of a template.
        "/keys/AKIAIOSFODNN7EXAMPLE",
        "sk-0a1b2c3d4e5f6a7b8c9d:80/a",
        &long,
        &deep,
    ] {
        assert!(!Paths::valid(bad), "{bad} is not an entry");
    }
}

#[test]
fn pth_01_a_list_is_refused_as_a_whole_and_names_no_value() {
    assert!(Paths::parse("").unwrap().is_empty());
    let paths = Paths::parse("/b/{x},/a,/a").unwrap();
    assert_eq!(paths.entries(), ["/a", "/b/{x}"]);
    let error = Paths::parse("/a,secret").unwrap_err();
    assert!(error.contains("entry 2"));
    assert!(!error.contains("secret"));
    let many = |n: usize| (0..n).map(|i| format!("/p{i}")).collect::<Vec<_>>();
    assert!(Paths::parse(&many(64).join(",")).is_ok());
    assert!(Paths::parse(&many(65).join(",")).is_err());
    // An invalid entry of a set is left out, the others stay.
    assert_eq!(Paths::new(["/a", "secret"]).entries(), ["/a"]);
}

#[test]
fn pth_02_a_declared_path_comes_before_the_heuristics() {
    let seen = [
        "/products/ab",
        "/products/cd",
        "/products/product-search-1",
        "/products/ab/reviews",
        "/other/product-search-2",
        "/other/ab",
    ];
    // Without a declaration: two short values are two literals, the route is a parameter.
    assert_eq!(
        templates(&recorded(32, &[], &seen)),
        [
            "/other/ab",
            "/other/{other_id}",
            "/products/ab",
            "/products/ab/reviews",
            "/products/cd",
            "/products/{products_id}",
        ]
    );
    let declared = ["/products/{sku}", "/products/product-search-1"];
    let report = recorded(32, &declared, &seen);
    assert_eq!(
        templates(&report),
        [
            "/other/ab",
            "/other/{other_id}",
            "/products/product-search-1",
            "/products/{products_id}",
            "/products/{products_id}/reviews",
        ]
    );
    assert_eq!(
        causes(&report),
        [
            vec![],
            vec!["value"],
            vec![],
            vec!["declared"],
            vec!["declared"]
        ]
    );
}

#[test]
fn pth_02_an_empty_segment_is_not_a_declared_parameter() {
    let seen = [
        "/products/",
        "/products/ab",
        "/django/",
        "/django/ab/",
        "/products/cd",
    ];
    let declared = ["/products/{sku}", "/django/{id}/"];
    let want = [
        "/django/",
        "/django/{django_id}/",
        "/products/",
        "/products/{products_id}",
    ];
    assert_eq!(templates(&recorded(1, &declared, &seen)), want);
    // The same for a report that is stored already.
    let mut stored = recorded(32, &[], &seen);
    stored.set_paths(Arc::new(Paths::new(declared)));
    stored.apply_paths();
    assert_eq!(templates(&stored), want);
}

#[test]
fn pth_02_an_endpoint_of_a_declared_path_is_known_the_second_time() {
    let mut report = new_report(&["/products/{sku}", "/products/product-search-1"]);
    for (path, new) in [
        ("/products/ab", true),
        ("/products/cd", false),
        ("/products/product-search-1", true),
        ("/products/product-search-1", false),
    ] {
        match record(&mut report, 32, path) {
            Outcome::Recorded { new_endpoint, .. } => assert_eq!(new_endpoint, new, "{path}"),
            other => panic!("{path}: {other:?}"),
        }
    }
}

#[test]
fn pth_02_an_outbound_path_is_declared_for_one_authority() {
    let mut report = new_report(&["/products/{x}", "shop.example:80/items/{sku}"]);
    let via = Via {
        tls: false,
        sni: None,
        dst: Some(SocketAddr::from(([10, 0, 0, 1], 80))),
    };
    for (authority, path) in [
        ("shop.example:80", "/items/ab"),
        ("shop.example:80", "/products/ab"),
        ("other.example:80", "/items/ab"),
    ] {
        let key = ScopeKey::Authority(authority.into());
        let exchange = exchange(Direction::Outbound, path);
        report.record_at(key, &via, &limits(32), &Redactor::default(), &exchange);
    }
    assert_eq!(
        templates(&report),
        ["/items/ab", "/items/{items_id}", "/products/ab"]
    );
}

#[test]
fn pth_03_a_declared_literal_never_merges_with_the_others() {
    let declared = ["/a/search", "/a/export/{id}"];
    let mut report = recorded(2, &declared, &["/a/search", "/a/export/x", "/a/b", "/a/c"]);
    // Two literals that are not declared: the limit is not passed.
    assert_eq!(
        templates(&report),
        ["/a/b", "/a/c", "/a/export/{export_id}", "/a/search"]
    );
    record(&mut report, 2, "/a/d");
    record(&mut report, 2, "/a/search");
    record(&mut report, 2, "/a/e");
    assert_eq!(
        templates(&report),
        ["/a/export/{export_id}", "/a/search", "/a/{a_id}"]
    );
    assert_eq!(
        causes(&report),
        [vec!["declared"], vec![], vec!["limit"]],
        "the cause of each parameter"
    );
    // The paths are not in the JSON: what reads the report and joins its parts keeps the literal.
    let read = Report::from_json(&report.to_json().unwrap()).unwrap();
    let (inbound, outbound) = read.into_split();
    let mut joined = Report::join(Report::new(None), Some(inbound));
    if let Some(outbound) = outbound {
        joined = Report::join(joined, Some(outbound));
    }
    joined.re_redact(&Redactor::default());
    assert_eq!(templates(&joined), templates(&report));
}

#[test]
fn pth_04_paths_declared_later_apply_to_what_is_stored() {
    let seen = [
        "/products/ab/reviews/x",
        "/products/cd",
        "/products/product-search-1",
    ];
    let mut report = recorded(32, &[], &seen);
    let declared = ["/products/{sku}", "/products/{sku}/reviews/{review}"];
    report.set_paths(Arc::new(Paths::new(declared)));
    report.apply_paths();
    assert_eq!(
        templates(&report),
        [
            "/products/{products_id}",
            "/products/{products_id}/reviews/{reviews_id}"
        ]
    );
    let total: u64 = report.endpoints().iter().map(|e| e.stats.total()).sum();
    assert_eq!(total, 3);
    // Below a parameter that was there before.
    let mut deep = recorded(32, &[], &["/orders/42/items/ab", "/orders/42/items/cd"]);
    deep.set_paths(Arc::new(Paths::new(["/orders/{id}/items/{item}"])));
    deep.apply_paths();
    assert_eq!(templates(&deep), ["/orders/{orders_id}/items/{items_id}"]);
    // A place that merged before the declaration has the cause of the declaration.
    let mut merged = recorded(1, &[], &["/a/b", "/a/c"]);
    assert_eq!(causes(&merged), [["limit"]]);
    merged.set_paths(Arc::new(Paths::new(["/a/{x}"])));
    merged.apply_paths();
    assert_eq!(causes(&merged), [["declared"]]);
    // Stable: a second pass changes nothing.
    let once = report.clone();
    report.apply_paths();
    assert_eq!(report, once);
}

#[test]
fn pth_05_the_places_near_the_limit_and_merged() {
    let folds = |report: &Report, max| -> Vec<(String, usize, bool)> {
        let folds = report.folds(max).0.into_iter();
        folds.map(|f| (f.template, f.literals, f.merged)).collect()
    };
    let mut report = recorded(4, &["/a/search"], &["/a/search", "/a/b", "/a/c"]);
    assert_eq!(folds(&report, 4), []);
    record(&mut report, 4, "/a/d");
    assert_eq!(folds(&report, 4), [("/a/{a_id}".to_string(), 3, false)]);
    record(&mut report, 4, "/a/e");
    record(&mut report, 4, "/a/f");
    assert_eq!(folds(&report, 4), [("/a/{a_id}".to_string(), 0, true)]);
    // A declared parameter is a decision of the user: it is not in the list.
    report.set_paths(Arc::new(Paths::new(["/a/{x}"])));
    assert_eq!(folds(&report, 4), []);
}

#[test]
fn pth_05_the_list_of_places_has_a_limit_and_leaves_out_the_empty_ones() {
    // A place without an endpoint, as a push can write it: `absorbing` with nothing below.
    let empty: Vec<String> = (0..500)
        .map(|i| {
            format!(r#""e{i}":{{"literals":{{}},"param":null,"absorbing":true,"endpoints":{{}}}}"#)
        })
        .collect();
    let mut value: serde_json::Value =
        serde_json::from_str(&recorded(1, &[], &["/a/b", "/a/c"]).to_json().unwrap()).unwrap();
    let root = &mut value["scopes"]["inbound"]["8080"]["root"];
    let added = serde_json::from_str(&format!("{{{}}}", empty.join(","))).unwrap();
    let serde_json::Value::Object(added) = added else {
        unreachable!()
    };
    root["literals"].as_object_mut().unwrap().extend(added);
    let report = Report::parse_checked(&value.to_string(), 256, 64).unwrap();
    let (folds, truncated) = report.folds(1000);
    let templates: Vec<_> = folds.iter().map(|f| f.template.as_str()).collect();
    assert_eq!((templates, truncated), (vec!["/a/{a_id}"], false));

    // The node has an endpoint, and the place below it is empty.
    let mut value: serde_json::Value =
        serde_json::from_str(&recorded(1, &[], &["/a"]).to_json().unwrap()).unwrap();
    value["scopes"]["inbound"]["8080"]["root"]["literals"]["a"]["absorbing"] = true.into();
    let report = Report::parse_checked(&value.to_string(), 256, 64).unwrap();
    assert_eq!(report.folds(1000), (vec![], false));

    // More places with an endpoint than the limit.
    let paths: Vec<String> = (0..70)
        .flat_map(|i| [format!("/p/k{i}x/a"), format!("/p/k{i}x/b")])
        .collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let report = recorded(100, &[], &paths);
    let (folds, truncated) = report.folds(2);
    assert_eq!((folds.len(), truncated), (MAX_FOLDS, true));
}

const DECLARED: [&str; 6] = [
    "/a/{x}",
    "/a/b",
    "/a/{x}/c/{y}",
    "/b/c",
    "/{x}/b/c",
    "/c/product-search-1/a",
];

fn path() -> impl Strategy<Value = String> {
    let segment = prop_oneof![
        Just("a"),
        Just("b"),
        Just("c"),
        Just("d"),
        Just("7"),
        Just("product-search-1"),
        Just(""),
    ];
    proptest::collection::vec(segment, 1..5).prop_map(|s| format!("/{}", s.join("/")))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(5_000))]

    #[test]
    fn pth_01_any_text_is_read_without_a_panic(text in "[a-z0-9/{}:.,\\[\\]\u{e9}-]{0,40}|.{0,40}") {
        if let Ok(paths) = Paths::parse(&text) {
            let again = Paths::parse(&paths.entries().join(","));
            prop_assert_eq!(again, Ok(paths));
        }
    }

    #[test]
    fn pth_03_the_result_does_not_depend_on_the_order(
        seen in proptest::collection::vec(path(), 0..24),
        parts in proptest::collection::vec(0usize..3, 24),
        declared in proptest::sample::subsequence(DECLARED.to_vec(), 0..=6),
        max in 1usize..4,
    ) {
        let of = |paths: &[String]| {
            let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
            recorded(max, &declared, &paths)
        };
        let l = limits(max);
        let whole = of(&seen);
        let mut reversed = seen.clone();
        reversed.reverse();
        prop_assert_eq!(&of(&reversed), &whole);
        let mut groups: [Vec<String>; 3] = Default::default();
        for (i, path) in seen.iter().enumerate() {
            groups[parts[i]].push(path.clone());
        }
        let [a, b, c] = groups.map(|g| of(&g));
        let left = merge(merge(a.clone(), b.clone(), &l), c.clone(), &l);
        let right = merge(a.clone(), merge(c.clone(), b.clone(), &l), &l);
        prop_assert_eq!(&left, &right);
        prop_assert_eq!(&left, &whole);
        // The merge that reads JSON gives the same report, and the paths change nothing more.
        let parsed = merge_bounded_json(a.clone(), &b.to_json().unwrap(), &l).unwrap();
        prop_assert_eq!(parsed.report, merge_bounded(a, b, &l).report);
        let mut again = whole.clone();
        again.apply_paths();
        prop_assert_eq!(again, whole);
    }
}
