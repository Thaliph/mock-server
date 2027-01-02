use std::collections::BTreeSet;
use std::sync::Arc;

use super::observed::Observation;
use super::paths::Paths;
use super::redact::Redactor;
use super::report::{Direction, Exchange, Limits, Report};

fn limits(max_literals: usize, max_endpoints: usize) -> Limits {
    Limits {
        max_literals,
        max_endpoints,
        max_authorities: 64,
        sample_budget: 16 << 20,
    }
}

fn exchange<'a>(port: u16, method: &'a str, path: &'a str, grpc: bool) -> Exchange<'a> {
    Exchange {
        direction: Direction::Inbound,
        port,
        method,
        path,
        status: 200,
        head_ms: 1,
        host: None,
        grpc,
        grpc_schema: None,
        observation: Observation::default(),
    }
}

#[test]
fn m2_1106_ten_thousand_numeric_and_uuid_ids_collapse_to_one_identity() {
    let declared = ["/users/{id}", "/users/me"];
    let mut report = Report::new(None);
    report.set_paths(Arc::new(Paths::new(declared.iter().copied())));

    for i in 1..=5000 {
        report.record(
            &limits(100, 100),
            &Redactor::default(),
            &exchange(8080, "GET", &format!("/users/{}", i), false),
        );
    }

    for i in 0..5000 {
        let uuid = format!("00000000-0000-4000-8000-{i:012x}");
        report.record(
            &limits(100, 100),
            &Redactor::default(),
            &exchange(8080, "GET", &format!("/users/{}", uuid), false),
        );
    }

    report.record(
        &limits(100, 100),
        &Redactor::default(),
        &exchange(8080, "GET", "/users/me", false),
    );

    let endpoints = report.endpoints();
    let templates: BTreeSet<String> = endpoints.iter().map(|e| e.template.clone()).collect();
    assert_eq!(templates.len(), 2);
    assert!(templates.contains("/users/{users_id}"));
    assert!(templates.contains("/users/me"));

    let users_endpoint = endpoints
        .iter()
        .find(|e| e.template == "/users/{users_id}")
        .unwrap();
    let total_status_count: u64 = users_endpoint.stats.statuses.values().sum();
    assert_eq!(total_status_count, 10_000);
}

#[test]
fn m2_1106_http_and_grpc_and_methods_do_not_alias() {
    let declared = ["/orders/{id}"];
    let mut report = Report::new(None);
    report.set_paths(Arc::new(Paths::new(declared.iter().copied())));

    report.record(
        &limits(100, 100),
        &Redactor::default(),
        &exchange(8080, "GET", "/orders/1", false),
    );
    report.record(
        &limits(100, 100),
        &Redactor::default(),
        &exchange(8080, "POST", "/orders/1", false),
    );
    report.record(
        &limits(100, 100),
        &Redactor::default(),
        &exchange(9090, "POST", "/orders.Service/Get", true),
    );

    let endpoints = report.endpoints();
    assert_eq!(endpoints.len(), 3);

    let tuples: BTreeSet<(String, String, u16)> = endpoints
        .iter()
        .map(|e| (e.template.clone(), e.method.to_string(), e.port))
        .collect();

    assert!(tuples.contains(&("/orders/{orders_id}".to_string(), "GET".to_string(), 8080)));
    assert!(tuples.contains(&("/orders/{orders_id}".to_string(), "POST".to_string(), 8080)));
    assert!(tuples.contains(&("/orders.Service/Get".to_string(), "POST".to_string(), 9090)));
}

#[test]
fn m2_1106_encoded_and_empty_segments_stay_distinct_and_bounded() {
    let declared = ["/users/{id}", "/users/me"];
    let mut report = Report::new(None);
    report.set_paths(Arc::new(Paths::new(declared.iter().copied())));

    report.record(
        &limits(100, 100),
        &Redactor::default(),
        &exchange(8080, "GET", "/items/foo%20bar", false),
    );
    report.record(
        &limits(100, 100),
        &Redactor::default(),
        &exchange(8080, "GET", "/users/", false),
    );
    report.record(
        &limits(100, 100),
        &Redactor::default(),
        &exchange(8080, "GET", "/users/42", false),
    );

    let endpoints = report.endpoints();
    let templates: BTreeSet<String> = endpoints.iter().map(|e| e.template.clone()).collect();

    assert!(templates.contains("/users/{users_id}"));
    assert!(templates.contains("/users/"));

    assert!(!Paths::valid("/a/%41"));
    assert!(!Paths::valid("/a/{}"));
}

#[test]
fn m2_1106_max_endpoints_bounds_unmatched_dynamic_paths() {
    let declared = ["/alpha{index}"];
    let mut report = Report::new(None);
    report.set_paths(Arc::new(Paths::new(declared.iter().copied())));

    for i in 0..50 {
        let path = format!("/alpha{}", i);
        report.record(
            &limits(2, 8),
            &Redactor::default(),
            &exchange(8080, "GET", &path, false),
        );
    }

    let endpoints = report.endpoints();
    assert!(endpoints.len() <= 8);
}
