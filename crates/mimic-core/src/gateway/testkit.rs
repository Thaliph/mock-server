//! Builders for the gateway tests. Fixture: Gateway `shop/web` of class `mimic` with one
//! listener `http` HTTP 80; `namespaces = {shop}`, `max_replicas = 10`.

use std::collections::BTreeMap;

use proptest::prelude::*;
use serde_json::json;

use super::attach::Attached;
use super::host::{ANY, specificity, valid};
use super::input::*;
use super::view::{GatewayRouteView, GatewayView, ListenerView};
use super::{ServiceType, Settings};
use crate::mesh::input::{
    GATEWAY_GROUP, ParentGateway, ParentListener, ParentRef, RouteNamespaces,
};

pub fn listener(name: &str, protocol: &str, port: u16) -> Listener {
    Listener {
        name: name.into(),
        hostname: None,
        port,
        protocol: protocol.into(),
        allowed_from: None,
        kinds: None,
        tls: None,
        unknown_fields: vec![],
    }
}

pub fn http(name: &str, port: u16) -> Listener {
    listener(name, "HTTP", port)
}

pub fn kind(group: &str, kind: &str) -> RouteKind {
    RouteKind {
        group: group.into(),
        kind: kind.into(),
    }
}

pub fn http_route() -> RouteKind {
    kind(GATEWAY_GROUP, "HTTPRoute")
}

pub fn gw() -> Gateway {
    Gateway {
        namespace: "shop".into(),
        name: "web".into(),
        uid: "uid-web".into(),
        generation: 1,
        class: "mimic".into(),
        listeners: vec![http("http", 80)],
        has_addresses: false,
        has_tls: false,
        allowed_listeners_from: None,
        infrastructure: Infrastructure::default(),
        unknown_fields: vec![],
        oversize: false,
        observed: ObservedStatus::default(),
    }
}

pub fn class() -> GatewayClass {
    GatewayClass {
        name: "mimic".into(),
        generation: 1,
        has_parameters_ref: false,
        observed: vec![],
    }
}

pub fn settings() -> Settings {
    Settings {
        namespaces: ["shop".to_string()].into(),
        max_replicas: 10,
        service_type: ServiceType::ClusterIP,
        image: format!("registry.example/mimic-sidecar@sha256:{}", "0".repeat(64)),
        log: "info".into(),
        resources: json!({"requests": {"cpu": "100m", "memory": "128Mi"}, "limits": {"memory": "256Mi"}}),
        max_connections: 512,
        controller_url: "https://mimic-controller.mimic-system.svc:8444".into(),
    }
}

fn name_of(max: usize) -> impl Strategy<Value = String> {
    prop_oneof![
        2 => prop::sample::select(vec!["web", "a.b", "1web", "web.prod.example"]).prop_map(String::from),
        1 => prop::string::string_regex(&format!("[a-z0-9][a-z0-9.-]{{0,{}}}", max - 1))
            .expect("name regex"),
    ]
}

fn any_listener(i: usize) -> impl Strategy<Value = Listener> {
    let protocols = vec![
        "HTTP",
        "HTTP",
        "HTTP",
        "HTTPS",
        "TLS",
        "TCP",
        "UDP",
        "http",
        "example.com/proto",
    ];
    let ports = prop_oneof![
        prop::sample::select(vec![0u16, 1, 80, 8080, 15100, 65535]),
        any::<u16>(),
    ];
    let from = prop::option::of(prop::sample::select(vec![
        "Same", "All", "Selector", "None", "x",
    ]));
    let kinds = prop::option::of(prop::collection::vec(
        prop::sample::select(vec![
            http_route(),
            kind(GATEWAY_GROUP, "TCPRoute"),
            kind(GATEWAY_GROUP, "GRPCRoute"),
            kind("", "HTTPRoute"),
        ]),
        0..3,
    ));
    let unknown = prop::collection::vec(prop::sample::select(vec!["filters", "x"]), 0..2);
    (
        prop::sample::select(protocols),
        ports,
        from,
        kinds,
        prop::option::of("[a-z]{1,10}"),
        prop::bool::weighted(0.8),
        unknown,
    )
        .prop_map(
            move |(protocol, port, from, kinds, hostname, clean, unknown)| Listener {
                name: format!("l{i}"),
                hostname,
                port,
                protocol: protocol.into(),
                allowed_from: from.map(Into::into),
                kinds,
                tls: None,
                unknown_fields: if clean {
                    vec![]
                } else {
                    unknown
                        .into_iter()
                        .map(|f| format!("spec.listeners[{i}].{f}"))
                        .collect()
                },
            },
        )
}

fn any_listeners() -> impl Strategy<Value = Vec<Listener>> {
    (0usize..=70).prop_flat_map(|n| (0..n).map(any_listener).collect::<Vec<_>>())
}

/// Any converted Gateway, its class and the settings: names up to 90 characters, 0 to 70
/// listeners of every protocol, port, `from` and kinds, every top-level fault (each rare).
pub fn any_gateway() -> impl Strategy<Value = (Gateway, GatewayClass, Settings)> {
    let infrastructure = (
        prop::bool::weighted(0.05),
        prop::collection::vec(
            prop::sample::select(vec!["example.com/x", super::REPLICAS_ANNOTATION]),
            0..2,
        ),
        prop::option::of(prop::sample::select(vec![
            "1", "2", "3", "10", "11", "100", "0", "03", "+3", "two", "",
        ])),
        prop::bool::weighted(0.05),
    )
        .prop_map(|(has_labels, keys, replicas, has_parameters_ref)| {
            let mut annotation_keys: Vec<String> = keys.into_iter().map(Into::into).collect();
            annotation_keys.sort();
            annotation_keys.dedup();
            let replicas = annotation_keys
                .iter()
                .any(|k| k == super::REPLICAS_ANNOTATION)
                .then(|| replicas.map(String::from))
                .flatten();
            Infrastructure {
                has_labels,
                annotation_keys,
                replicas,
                has_parameters_ref,
            }
        });
    let faults = (
        prop::bool::weighted(0.05),
        prop::bool::weighted(0.05),
        prop::option::of(prop::sample::select(vec!["None", "Same", "All"])),
        prop::bool::weighted(0.05),
        prop::bool::weighted(0.05),
    );
    let gateway = (
        prop_oneof![3 => Just("shop"), 1 => Just("other")],
        name_of(90),
        name_of(80),
        any_listeners(),
        infrastructure,
        faults,
    )
        .prop_map(
            |(namespace, name, class, listeners, infrastructure, faults)| {
                let (has_addresses, has_tls, allowed_from, unknown, oversize) = faults;
                Gateway {
                    namespace: namespace.into(),
                    name,
                    uid: "uid".into(),
                    generation: 1,
                    class,
                    listeners: if oversize { vec![] } else { listeners },
                    has_addresses,
                    has_tls,
                    allowed_listeners_from: allowed_from.map(Into::into),
                    infrastructure: if oversize {
                        Infrastructure::default()
                    } else {
                        infrastructure
                    },
                    unknown_fields: if unknown && !oversize {
                        vec!["spec.defaultScope".into()]
                    } else {
                        vec![]
                    },
                    oversize,
                    observed: ObservedStatus::default(),
                }
            },
        );
    (gateway, prop::bool::weighted(0.1), 1u32..=100).prop_map(|(gw, refs, max)| {
        let class = GatewayClass {
            name: gw.class.clone(),
            generation: 1,
            has_parameters_ref: refs,
            observed: vec![],
        };
        let settings = Settings {
            max_replicas: max,
            ..settings()
        };
        (gw, class, settings)
    })
}

/// Deterministic shuffle: sorts by a mixed key, so every seed is one permutation.
pub fn shuffle<T: Clone>(items: &[T], seed: u64) -> Vec<T> {
    let mix = |i: usize| {
        let mut x = seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x ^= x >> 31;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^ (x >> 29)
    };
    let mut keyed: Vec<(u64, usize)> = (0..items.len()).map(|i| (mix(i), i)).collect();
    keyed.sort();
    keyed.into_iter().map(|(_, i)| items[i].clone()).collect()
}

/// A Gateway parent of a route, with the group and kind the converter defaults (`ns` `None`:
/// the route's namespace).
pub fn gateway_parent(
    ns: Option<&str>,
    name: &str,
    section: Option<&str>,
    port: Option<u16>,
) -> ParentRef {
    ParentRef {
        group: GATEWAY_GROUP.into(),
        kind: "Gateway".into(),
        namespace: ns.map(Into::into),
        name: name.into(),
        section_name: section.map(Into::into),
        port,
    }
}

/// An accepted listener for `HTTPRoute`s of the Gateway's namespace.
pub fn parent_listener(name: &str, port: u16, hostname: Option<&str>) -> ParentListener {
    ParentListener {
        name: name.into(),
        port,
        hostname: hostname.map(Into::into),
        namespaces: RouteNamespaces::Same,
        http_route: true,
        certificates: vec![],
    }
}

/// An accepted Gateway of the attachment input, UID `uid-<name>`, generation 1.
pub fn parent_gateway(ns: &str, name: &str, listeners: Vec<ParentListener>) -> ParentGateway {
    ParentGateway {
        namespace: ns.into(),
        name: name.into(),
        uid: format!("uid-{name}"),
        generation: 1,
        accepted: true,
        listeners,
    }
}

/// The listeners of the view of `gateway` as §7.10 "Gateway view" writes them, from an
/// attachment, without Services: the views of the table properties until step 2 of #457 brings
/// `gateway::view::build`.
pub fn table_view(attached: &Attached, gateway: &str) -> GatewayView {
    let mut listeners: BTreeMap<u16, Vec<ListenerView>> = BTreeMap::new();
    for (name, l) in attached.gateways.get(gateway).into_iter().flatten() {
        let hostname = l.hostname.clone().unwrap_or_else(|| ANY.into());
        if hostname != ANY && !valid(&hostname) {
            continue;
        }
        let routes = l
            .routes
            .iter()
            .filter_map(|r| {
                Some(GatewayRouteView {
                    hostnames: r.hostnames.clone(),
                    name: r.key.clone(),
                    rules: attached.compiled.get(&r.key)?.rules().to_vec(),
                })
            })
            .collect();
        listeners.entry(l.port).or_default().push(ListenerView {
            certificates: (!l.certificates.is_empty()).then(|| l.certificates.clone()),
            hostname,
            name: name.clone(),
            routes,
        });
    }
    for list in listeners.values_mut() {
        list.sort_by(|a, b| {
            (specificity(&a.hostname), &a.name).cmp(&(specificity(&b.hostname), &b.name))
        });
    }
    GatewayView {
        format: 1,
        gateway: gateway.into(),
        generations: BTreeMap::new(),
        identities: None,
        listeners,
        pending: None,
        services: BTreeMap::new(),
        tls: None,
    }
}
