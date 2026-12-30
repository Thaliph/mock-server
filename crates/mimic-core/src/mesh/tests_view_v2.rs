//! MTL-37 and MTL-38: format 2 pod join, strict Services, `mesh: false`, bounds, determinism,
//! and `from_json` validation for `mesh::view` and `gateway::view` (spec §7.13 "The view, format 2").

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde_json::{Value, json};

use super::input::*;
use super::policy::effective;
use super::testkit::*;
use super::tls::TlsMode;
use super::view::{
    FORMAT_2, Limits, Namespace, TlsView, View, build, build_format, entries_delta, etag_for,
};
use crate::Mode;
use crate::gateway::attach::attach;
use crate::gateway::testkit::{gateway_parent, parent_gateway, parent_listener};
use crate::gateway::view::{GatewayTlsView, GatewayView, build_format as build_gateway_format};

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn pod_ep(addr: &str, ready: bool, name: &str, uid: &str) -> Endpoint {
    Endpoint {
        pod: Some(EndpointPod {
            name: name.into(),
            uid: uid.into(),
        }),
        ..ep(addr, ready)
    }
}

fn marked_pod(ns: &str, name: &str, uid: &str, created: i64, app: &str) -> Pod {
    Pod {
        namespace: ns.into(),
        name: name.into(),
        uid: uid.into(),
        created,
        application: Some(app.into()),
        receiver: true,
        owner: None,
        template_hash: None,
        rollout_hash: None,
    }
}

fn unmarked_pod(ns: &str, name: &str, uid: &str, created: i64, app: Option<&str>) -> Pod {
    Pod {
        namespace: ns.into(),
        name: name.into(),
        uid: uid.into(),
        created,
        application: app.map(Into::into),
        receiver: false,
        owner: None,
        template_hash: None,
        rollout_hash: None,
    }
}

fn strict_cfg(ns: &str, name: &str, dep: &str, plain_ports: Vec<u16>) -> Config {
    Config {
        mesh_tls: Some(MeshTlsSpec {
            mode: Some(TlsMode::Strict),
            plain_ports,
        }),
        ..cfg(ns, name, 10, &[(TargetKind::Deployment, dep)])
    }
}

#[test]
fn mtl_37_join_marked_ready_not_ready_headless_and_multi_app() {
    let mut s = snapshot();
    s.services = vec![
        http_svc("shop", "cart", "10.96.0.1"),
        svc(
            "shop",
            "headless",
            "None",
            &[(8080, Some("http"), TargetPort::Number(8080))],
        ),
    ];
    s.slices = vec![
        slice(
            "shop",
            "cart-a",
            "cart",
            1,
            8080,
            vec![
                pod_ep("10.244.1.1", true, "cart-a-1", "u-1"),
                pod_ep("10.244.1.2", false, "cart-a-2", "u-2"),
            ],
        ),
        slice(
            "shop",
            "headless-a",
            "headless",
            1,
            8080,
            vec![pod_ep("10.244.1.3", true, "worker-a-1", "u-3")],
        ),
    ];
    s.pods = vec![
        marked_pod("shop", "cart-a-1", "u-1", 10, "cart"),
        marked_pod("shop", "cart-a-2", "u-2", 11, "cart-canary"),
        marked_pod("shop", "worker-a-1", "u-3", 12, "worker"),
    ];

    let b = build_format(&s, "shop", "cart", Mode::None, &Limits::default(), FORMAT_2);
    assert_eq!(b.view.format, 2);
    assert!(b.etag.starts_with("\"2-"), "{}", b.etag);
    let ids = b.view.identities.as_ref().expect("identities in format 2");
    assert_eq!(
        ids["shop"],
        BTreeMap::from([
            (ip("10.244.1.1"), "cart".into()),
            (ip("10.244.1.2"), "cart-canary".into()),
            (ip("10.244.1.3"), "worker".into()),
        ])
    );
    assert!(b.view.pending.as_ref().expect("pending").is_empty());
    assert_eq!(
        b.view.tls,
        Some(TlsView {
            mode: "off".into(),
            plain_ports: vec![],
        })
    );
    let back = View::from_json(&b.json, &Limits::default()).expect("roundtrip");
    assert_eq!(back, b.view);
    assert_eq!(back.to_json(), b.json);
    assert_eq!(etag_for(FORMAT_2, &b.json), b.etag);
}

#[test]
fn mtl_37_unknown_pod_wrong_uid_and_missing_or_non_pod_target_ref() {
    let mut s = snapshot();
    s.services = vec![http_svc("shop", "cart", "10.96.0.1")];
    s.slices = vec![slice(
        "shop",
        "cart-a",
        "cart",
        1,
        8080,
        vec![
            pod_ep("10.244.1.1", true, "missing", "u-miss"),
            pod_ep("10.244.1.2", true, "recreated", "u-new"),
            ep("10.244.1.3", true),
            pod_ep("10.244.1.4", true, "app-only", "u-app"),
        ],
    )];
    s.pods = vec![
        marked_pod("shop", "recreated", "u-old", 10, "cart"),
        unmarked_pod("shop", "app-only", "u-app", 10, Some("cart")),
    ];

    let b = build_format(&s, "shop", "cart", Mode::None, &Limits::default(), FORMAT_2);
    let ids = b.view.identities.as_ref().expect("identities");
    let pend = b.view.pending.as_ref().expect("pending");
    assert!(ids.is_empty(), "{ids:?}");
    assert_eq!(pend["shop"], vec![ip("10.244.1.1"), ip("10.244.1.2")]);
}

#[test]
fn mtl_37_two_pods_one_address_all_orders() {
    // 1. Marked + unknown -> pending only (in both orders).
    let pair_marked_unknown = [
        pod_ep("10.244.1.10", true, "known", "u-k"),
        pod_ep("10.244.1.10", true, "unknown", "u-x"),
    ];
    for rev in [false, true] {
        let mut s = snapshot();
        s.services = vec![http_svc("shop", "cart", "10.96.0.1")];
        let mut eps = pair_marked_unknown.to_vec();
        if rev {
            eps.reverse();
        }
        s.slices = vec![slice("shop", "cart-a", "cart", 1, 8080, eps)];
        s.pods = vec![marked_pod("shop", "known", "u-k", 10, "cart")];
        let b = build_format(&s, "shop", "cart", Mode::None, &Limits::default(), FORMAT_2);
        assert!(b.view.identities.as_ref().unwrap().is_empty());
        assert_eq!(
            b.view.pending.as_ref().unwrap()["shop"],
            vec![ip("10.244.1.10")]
        );
        assert!(View::from_json(&b.json, &Limits::default()).is_ok());
    }

    // 2. Marked + newer unmarked -> marked wins (in both orders).
    let pair_marked_unmarked = [
        pod_ep("10.244.1.11", true, "marked", "u-m"),
        pod_ep("10.244.1.11", true, "unmarked", "u-u"),
    ];
    for rev in [false, true] {
        let mut s = snapshot();
        s.services = vec![http_svc("shop", "cart", "10.96.0.1")];
        let mut eps = pair_marked_unmarked.to_vec();
        if rev {
            eps.reverse();
        }
        s.slices = vec![slice("shop", "cart-a", "cart", 1, 8080, eps)];
        s.pods = vec![
            marked_pod("shop", "marked", "u-m", 10, "cart"),
            unmarked_pod("shop", "unmarked", "u-u", 99, None),
        ];
        let b = build_format(&s, "shop", "cart", Mode::None, &Limits::default(), FORMAT_2);
        assert_eq!(
            b.view.identities.as_ref().unwrap()["shop"][&ip("10.244.1.11")],
            "cart"
        );
        assert!(b.view.pending.as_ref().unwrap().is_empty());
    }

    // 3. Two marked pods -> newest created wins; tie -> higher UID wins (both orders).
    for (p1, p2, expected_app) in [
        (
            marked_pod("shop", "p1", "u-1", 10, "old"),
            marked_pod("shop", "p2", "u-2", 20, "new"),
            "new",
        ),
        (
            marked_pod("shop", "p1", "u-a", 10, "low"),
            marked_pod("shop", "p2", "u-z", 10, "high"),
            "high",
        ),
    ] {
        for rev in [false, true] {
            let mut s = snapshot();
            s.services = vec![http_svc("shop", "cart", "10.96.0.1")];
            let mut eps = vec![
                pod_ep("10.244.1.12", true, &p1.name, &p1.uid),
                pod_ep("10.244.1.12", true, &p2.name, &p2.uid),
                ep("10.244.1.12", true), // No targetRef must never change result.
            ];
            let mut pods = vec![p1.clone(), p2.clone()];
            if rev {
                eps.reverse();
                pods.reverse();
            }
            s.slices = vec![slice("shop", "cart-a", "cart", 1, 8080, eps)];
            s.pods = pods;
            let b = build_format(&s, "shop", "cart", Mode::None, &Limits::default(), FORMAT_2);
            assert_eq!(
                b.view.identities.as_ref().unwrap()["shop"][&ip("10.244.1.12")],
                expected_app
            );
        }
    }

    // 4. Endpoint without targetRef alongside pending endpoint must never change result.
    let mut s = snapshot();
    s.services = vec![http_svc("shop", "cart", "10.96.0.1")];
    s.slices = vec![slice(
        "shop",
        "cart-a",
        "cart",
        1,
        8080,
        vec![
            ep("10.244.1.13", true),
            pod_ep("10.244.1.13", true, "unknown", "u-x"),
        ],
    )];
    let b = build_format(&s, "shop", "cart", Mode::None, &Limits::default(), FORMAT_2);
    assert_eq!(
        b.view.pending.as_ref().unwrap()["shop"],
        vec![ip("10.244.1.13")]
    );
}

#[test]
fn mtl_37_two_namespaces_own_namespace_wins_and_no_consent() {
    let mut s = snapshot();
    s.services = vec![
        http_svc("shop", "cart", "10.96.0.1"),
        http_svc("pay", "billing", "10.96.1.1"),
        http_svc("secret", "vault", "10.96.2.1"),
    ];
    s.slices = vec![
        slice(
            "shop",
            "cart-a",
            "cart",
            1,
            8080,
            vec![
                pod_ep("10.244.1.1", true, "cart-1", "u-1"),
                pod_ep("10.244.1.2", true, "cart-unmarked", "u-2"),
            ],
        ),
        slice(
            "pay",
            "billing-a",
            "billing",
            1,
            8080,
            vec![
                pod_ep("10.244.1.1", true, "spoof-1", "u-s1"),
                pod_ep("10.244.1.2", true, "spoof-2", "u-s2"),
                pod_ep("10.244.2.1", true, "billing-1", "u-b1"),
            ],
        ),
        slice(
            "secret",
            "vault-a",
            "vault",
            1,
            8080,
            vec![pod_ep("10.244.9.9", true, "vault-1", "u-v1")],
        ),
    ];
    s.pods = vec![
        marked_pod("shop", "cart-1", "u-1", 10, "cart"),
        unmarked_pod("shop", "cart-unmarked", "u-2", 10, None),
        marked_pod("pay", "spoof-1", "u-s1", 99, "spoofed"),
        marked_pod("pay", "spoof-2", "u-s2", 99, "spoofed"),
        marked_pod("pay", "billing-1", "u-b1", 10, "billing"),
        marked_pod("secret", "vault-1", "u-v1", 10, "vault"),
    ];
    s.grants = Some(vec![grant("pay", "shop")]);
    s.configs = vec![dep_cfg(
        "shop",
        "c",
        1,
        "cart",
        &["pay/billing", "secret/vault"],
    )];

    let b = build_format(&s, "shop", "cart", Mode::None, &Limits::default(), FORMAT_2);
    let ids = b.view.identities.as_ref().expect("identities");
    assert_eq!(
        ids["shop"],
        BTreeMap::from([(ip("10.244.1.1"), "cart".into())])
    );
    assert_eq!(
        ids["pay"],
        BTreeMap::from([(ip("10.244.2.1"), "billing".into())])
    );
    assert!(!ids.contains_key("secret"));
    assert!(b.view.pending.as_ref().unwrap().is_empty());
    assert!(!b.json.contains("spoofed"));
    assert!(!b.json.contains("10.244.9.9"));
}

#[test]
fn mtl_38_strict_services_both_cases_and_lost_owner_ref() {
    // Case 1: cluster strict, no MimicConfig.
    let mut s = snapshot();
    s.tls_mode = TlsMode::Strict;
    s.services = vec![
        http_svc("shop", "marked", "10.96.0.1"),
        http_svc("shop", "unmarked", "10.96.0.2"),
    ];
    s.slices = vec![
        slice(
            "shop",
            "marked-a",
            "marked",
            1,
            8080,
            vec![pod_ep("10.244.1.1", true, "marked-7d9f8b6c4d-x2k9p", "u-1")],
        ),
        slice(
            "shop",
            "unmarked-a",
            "unmarked",
            1,
            8080,
            vec![pod_ep("10.244.1.2", true, "legacy-7d9f8b6c4d-x2k9p", "u-2")],
        ),
    ];
    s.pods = vec![
        marked_pod("shop", "marked-7d9f8b6c4d-x2k9p", "u-1", 10, "marked"),
        unmarked_pod("shop", "legacy-7d9f8b6c4d-x2k9p", "u-2", 10, None),
    ];
    let b = build_format(
        &s,
        "shop",
        "marked",
        Mode::None,
        &Limits::default(),
        FORMAT_2,
    );
    assert!(b.view.services["shop/marked"].strict);
    assert!(!b.view.services["shop/unmarked"].strict);
    assert!(!b.json.contains("\"strict\":false"));

    // Case 2: cluster permissive, MimicConfig sets strict with plainPorts and lost ownerRef.
    let mut s2 = snapshot();
    s2.tls_mode = TlsMode::Permissive;
    s2.services = vec![
        http_svc("shop", "cart", "10.96.0.1"),
        http_svc("shop", "other", "10.96.0.2"),
    ];
    s2.slices = vec![
        slice(
            "shop",
            "cart-a",
            "cart",
            1,
            8080,
            vec![pod_ep("10.244.1.1", true, "cart-7d9f8b6c4d-x2k9p", "u-1")],
        ),
        slice(
            "shop",
            "other-a",
            "other",
            1,
            8080,
            vec![pod_ep("10.244.1.2", true, "other-7d9f8b6c4d-x2k9p", "u-2")],
        ),
    ];
    s2.pods = vec![
        // Unmarked AND owner == None: matched by pod_of_deployment!
        unmarked_pod("shop", "cart-7d9f8b6c4d-x2k9p", "u-1", 10, None),
        marked_pod("shop", "other-7d9f8b6c4d-x2k9p", "u-2", 10, "other"),
    ];
    s2.configs = vec![strict_cfg("shop", "cart-strict", "cart", vec![9090, 8081])];
    let b2 = build_format(
        &s2,
        "shop",
        "cart",
        Mode::None,
        &Limits::default(),
        FORMAT_2,
    );
    assert!(b2.view.services["shop/cart"].strict);
    assert!(!b2.view.services["shop/other"].strict);
    assert_eq!(
        b2.view.tls,
        Some(TlsView {
            mode: "strict".into(),
            plain_ports: vec![8081, 9090],
        })
    );

    // Cluster Off overrides MimicConfig strict.
    s2.tls_mode = TlsMode::Off;
    let b_off = build_format(
        &s2,
        "shop",
        "cart",
        Mode::None,
        &Limits::default(),
        FORMAT_2,
    );
    assert!(!b_off.view.services["shop/cart"].strict);
    assert_eq!(
        b_off.view.tls,
        Some(TlsView {
            mode: "off".into(),
            plain_ports: vec![],
        })
    );
    assert!(!b_off.json.contains("plainPorts"));
}

#[test]
fn mtl_38_mesh_false_keeps_identities_pending_tls_and_default_policy_services() {
    let mut s = snapshot();
    s.tls_mode = TlsMode::Permissive;
    s.services = vec![http_svc("shop", "cart", "10.96.0.1")];
    s.slices = vec![slice(
        "shop",
        "cart-a",
        "cart",
        1,
        8080,
        vec![
            pod_ep("10.244.1.1", true, "cart-7d9f8b6c4d-x2k9p", "u-1"),
            pod_ep("10.244.1.2", true, "cart-missing", "u-2"),
        ],
    )];
    s.pods = vec![marked_pod(
        "shop",
        "cart-7d9f8b6c4d-x2k9p",
        "u-1",
        10,
        "cart",
    )];
    let mut c = strict_cfg("shop", "cart-cfg", "cart", vec![9090]);
    c.mesh_enabled = Some(false);
    let mut svc_cfg = cfg("shop", "svc-cfg", 20, &[(TargetKind::Service, "cart")]);
    svc_cfg.retries = Some(0);
    s.configs = vec![c, svc_cfg];

    // Format 1 stays empty as before.
    let v1 = build(&s, "shop", "cart", Mode::None, &Limits::default());
    assert!(!v1.view.mesh);
    assert!(v1.view.services.is_empty());

    // Format 2 keeps identities, pending, tls, strict, and Services with default policy.
    let v2 = build_format(&s, "shop", "cart", Mode::None, &Limits::default(), FORMAT_2);
    assert!(!v2.view.mesh);
    assert!(v2.view.admission.is_none());
    assert_eq!(
        v2.view.identities.as_ref().unwrap()["shop"],
        BTreeMap::from([(ip("10.244.1.1"), "cart".into())])
    );
    assert_eq!(
        v2.view.pending.as_ref().unwrap()["shop"],
        vec![ip("10.244.1.2")]
    );
    assert_eq!(v2.view.services["shop/cart"].policy, effective(None));
    assert!(v2.view.services["shop/cart"].routes.is_empty());
    assert!(v2.view.services["shop/cart"].strict);
    assert_eq!(
        v2.view.tls,
        Some(TlsView {
            mode: "strict".into(),
            plain_ports: vec![9090],
        })
    );
}

#[test]
fn mtl_38_bounds_evicts_service_with_entries_counts_marked_pods_and_determinism() {
    let mut s = snapshot();
    s.services = vec![
        http_svc("shop", "a-svc", "10.96.0.1"),
        http_svc("shop", "b-svc", "10.96.0.2"),
    ];
    s.slices = vec![
        slice(
            "shop",
            "a-slice",
            "a-svc",
            1,
            8080,
            vec![pod_ep("10.244.1.1", true, "a-1", "u-1")],
        ),
        slice(
            "shop",
            "b-slice",
            "b-svc",
            1,
            8080,
            vec![
                pod_ep("10.244.2.1", true, "b-1", "u-2"),
                pod_ep("10.244.2.2", true, "b-2", "u-3"),
                pod_ep("10.244.2.3", true, "b-missing", "u-4"),
            ],
        ),
    ];
    s.pods = vec![
        marked_pod("shop", "a-1", "u-1", 10, "a"),
        marked_pod("shop", "b-1", "u-2", 10, "b"),
        marked_pod("shop", "b-2", "u-3", 10, "b"),
    ];

    // Endpoint limit allows a-svc (1 ep + 1 id = 2) but rejects b-svc (+3 ep + 2 id + 1 pend = 8 > 5).
    let limits = Limits {
        max_endpoints: 5,
        ..Limits::default()
    };
    let b = build_format(&s, "shop", "a-svc", Mode::None, &limits, FORMAT_2);
    assert_eq!(keys(&b), vec!["shop/a-svc"]);
    assert_eq!(b.truncated, 1);
    assert_eq!(b.identities_truncated, 2);
    assert_eq!(
        b.view.identities.as_ref().unwrap()["shop"],
        BTreeMap::from([(ip("10.244.1.1"), "a".into())])
    );
    assert!(b.view.pending.as_ref().unwrap().is_empty());

    // Exact byte bound: setting max_view_bytes == b.json.len() still fits a-svc and excludes b-svc.
    let byte_limits = Limits {
        max_view_bytes: b.json.len(),
        ..Limits::default()
    };
    let b_exact = build_format(&s, "shop", "a-svc", Mode::None, &byte_limits, FORMAT_2);
    assert_eq!(b_exact.json, b.json);
    assert_eq!(b_exact.identities_truncated, 2);

    // Input order determinism.
    let mut s_rev = s.clone();
    s_rev.services.reverse();
    s_rev.slices.reverse();
    for sl in &mut s_rev.slices {
        sl.endpoints.reverse();
    }
    s_rev.pods.reverse();
    let b_rev = build_format(
        &s_rev,
        "shop",
        "a-svc",
        Mode::None,
        &Limits::default(),
        FORMAT_2,
    );
    let b_full = build_format(
        &s,
        "shop",
        "a-svc",
        Mode::None,
        &Limits::default(),
        FORMAT_2,
    );
    assert_eq!(b_rev.json, b_full.json);
}

#[test]
fn mtl_38_from_json_format_2_refusals_and_gateway_view_format_2() {
    let mut s = snapshot();
    s.tls_mode = TlsMode::Permissive;
    s.services = vec![http_svc("shop", "cart", "10.96.0.1")];
    s.slices = vec![slice(
        "shop",
        "cart-a",
        "cart",
        1,
        8080,
        vec![
            pod_ep("10.244.1.1", true, "cart-7d9f8b6c4d-x2k9p", "u-1"),
            pod_ep("10.244.1.2", true, "cart-miss", "u-2"),
        ],
    )];
    s.pods = vec![marked_pod(
        "shop",
        "cart-7d9f8b6c4d-x2k9p",
        "u-1",
        10,
        "cart",
    )];
    s.configs = vec![strict_cfg("shop", "cart-cfg", "cart", vec![9090])];
    let built = build_format(&s, "shop", "cart", Mode::None, &Limits::default(), FORMAT_2);
    let limits = Limits::default();
    assert!(View::from_json(&built.json, &limits).is_ok());

    let mutate = |f: fn(&mut Value)| -> String {
        let mut v: Value = serde_json::from_str(&built.json).unwrap();
        f(&mut v);
        serde_json::to_string(&v).unwrap()
    };

    let bad_cases: Vec<(&str, String)> = vec![
        (
            "top unknown field",
            mutate(|v| {
                v["extra"] = json!(1);
            }),
        ),
        (
            "tls unknown field",
            mutate(|v| {
                v["tls"]["extra"] = json!(1);
            }),
        ),
        (
            "invalid ip",
            mutate(|v| {
                v["identities"]["shop"]["not-an-ip"] = json!("cart");
            }),
        ),
        (
            "mimic_load app",
            mutate(|v| {
                v["identities"]["shop"]["10.244.1.1"] = json!("mimic_load");
            }),
        ),
        (
            "uppercase app",
            mutate(|v| {
                v["identities"]["shop"]["10.244.1.1"] = json!("Cart");
            }),
        ),
        (
            "empty app",
            mutate(|v| {
                v["identities"]["shop"]["10.244.1.1"] = json!("");
            }),
        ),
        (
            "overlap id and pending",
            mutate(|v| {
                v["pending"]["shop"] = json!(["10.244.1.1"]);
            }),
        ),
        (
            "duplicate pending ip",
            mutate(|v| {
                v["pending"]["shop"] = json!(["10.244.1.2", "10.244.1.2"]);
            }),
        ),
        (
            "unknown tls mode",
            mutate(|v| {
                v["tls"]["mode"] = json!("auto");
            }),
        ),
        (
            "port 0 in plainPorts",
            mutate(|v| {
                v["tls"]["plainPorts"] = json!([0]);
            }),
        ),
        (
            "17 plainPorts",
            mutate(|v| {
                v["tls"]["plainPorts"] = json!((1..=17).collect::<Vec<u16>>());
            }),
        ),
        (
            "dup plainPorts",
            mutate(|v| {
                v["tls"]["plainPorts"] = json!([8080, 8080]);
            }),
        ),
        (
            "missing identities",
            mutate(|v| {
                v.as_object_mut().unwrap().remove("identities");
            }),
        ),
        (
            "missing pending",
            mutate(|v| {
                v.as_object_mut().unwrap().remove("pending");
            }),
        ),
        (
            "missing tls",
            mutate(|v| {
                v.as_object_mut().unwrap().remove("tls");
            }),
        ),
    ];
    for (label, doc) in bad_cases {
        assert!(View::from_json(&doc, &limits).is_err(), "{label}: {doc}");
    }
    // Over limits (bytes and endpoints).
    assert!(
        View::from_json(
            &built.json,
            &Limits {
                max_view_bytes: built.json.len() - 1,
                ..Limits::default()
            }
        )
        .is_err()
    );
    assert!(
        View::from_json(
            &built.json,
            &Limits {
                max_endpoints: 2, // 1 svc ep + 1 id + 1 pending = 3
                ..Limits::default()
            }
        )
        .is_err()
    );

    // Gateway view format 2: mode only (no plainPorts), rejects special IPs in identities/pending.
    s.gateways = vec![parent_gateway(
        "shop",
        "web",
        vec![parent_listener("http", 80, None)],
    )];
    s.routes = vec![route_at(
        "shop",
        "r",
        1,
        vec![gateway_parent(None, "web", None, Some(80))],
        vec![to_backends(vec![backend(None, "cart", 80, None)])],
    )];
    let att = attach(&s);
    let gw = build_gateway_format(&s, &att, "shop/web", FORMAT_2).expect("gateway view");
    assert_eq!(gw.view.format, 2);
    assert!(gw.etag.starts_with("\"2-"), "{}", gw.etag);
    assert_eq!(
        gw.view.tls,
        Some(GatewayTlsView {
            mode: "permissive".into(),
        })
    );
    assert!(GatewayView::from_json(&gw.json).is_ok());

    let mut gw_val: Value = serde_json::from_str(&gw.json).unwrap();
    gw_val["tls"]["plainPorts"] = json!([9090]);
    assert!(GatewayView::from_json(&gw_val.to_string()).is_err());

    let mut gw_special: Value = serde_json::from_str(&gw.json).unwrap();
    gw_special["identities"]["shop"]["127.0.0.1"] = json!("cart");
    assert!(GatewayView::from_json(&gw_special.to_string()).is_err());
}

#[test]
fn mtl_40_merge_format1_onto_format2_preserves_identities_pending_strict_and_mode() {
    use std::net::IpAddr;
    let limits = Limits::default();
    let v2_json = json!({
        "cluster": "local",
        "format": 2,
        "generations": {"mimicconfig/shop/cart@u1": 3},
        "identities": {"shop": {"10.1.0.7": "cart"}},
        "mesh": true,
        "mode": "mock",
        "pending": {"shop": ["10.1.0.8"]},
        "services": {
            "shop/cart": {
                "endpoints": {"80": [
                    {"ip": "10.1.0.7", "port": 8080, "ready": true},
                    {"ip": "10.1.0.8", "port": 8080, "ready": true}
                ]},
                "generations": {"endpointslice/shop/cart-x@u1": 1},
                "ips": ["10.96.0.10"],
                "policy": {
                    "circuitBreaker": {"maxConnections": 1024, "maxRequests": 1024},
                    "faults": [],
                    "loadBalancer": {"slowStartSeconds": 30},
                    "outlierDetection": {"baseEjectionSeconds": 30, "consecutive5xx": 0, "consecutiveFailures": 5, "maxEjectionPercent": 50},
                    "retries": 3,
                    "retryBudget": {"minPerSecond": 10, "percent": 20, "windowSeconds": 10}
                },
                "ports": {"80": {"targetPort": 8080}},
                "strict": true
            }
        },
        "tls": {"mode": "strict", "plainPorts": [9090]}
    })
    .to_string();
    let v2 = View::from_json(&v2_json, &limits).expect("valid v2 view");

    // Format-1 mesh:true adds a new endpoint IP (10.1.0.9) while keeping known identity & strict.
    let v1_json = json!({
        "cluster": "local",
        "format": 1,
        "generations": {"mimicconfig/shop/cart@u1": 4},
        "mesh": true,
        "mode": "discovery",
        "services": {
            "shop/cart": {
                "endpoints": {"80": [
                    {"ip": "10.1.0.7", "port": 8080, "ready": true},
                    {"ip": "10.1.0.9", "port": 8080, "ready": true}
                ]},
                "generations": {"endpointslice/shop/cart-x@u1": 2},
                "ips": ["10.96.0.10"],
                "policy": {
                    "circuitBreaker": {"maxConnections": 1024, "maxRequests": 1024},
                    "faults": [],
                    "loadBalancer": {"slowStartSeconds": 30},
                    "outlierDetection": {"baseEjectionSeconds": 30, "consecutive5xx": 0, "consecutiveFailures": 5, "maxEjectionPercent": 50},
                    "retries": 1,
                    "retryBudget": {"minPerSecond": 10, "percent": 20, "windowSeconds": 10}
                },
                "ports": {"80": {"targetPort": 8080}}
            }
        }
    })
    .to_string();
    let v1 = View::from_json(&v1_json, &limits).expect("valid v1 view");
    let merged = crate::mesh::view::merge_format1_onto_format2(&v1, &v2, &limits);
    assert_eq!(merged.format, FORMAT_2, "merged view must stay format 2");
    assert_eq!(merged.tls, v2.tls, "merged view must keep format-2 tls");
    assert_eq!(
        merged.identities, v2.identities,
        "merged view must keep format-2 identities"
    );
    let shop_pending = &merged.pending.as_ref().expect("pending present")["shop"];
    assert_eq!(
        shop_pending,
        &vec![
            "10.1.0.8".parse::<IpAddr>().unwrap(),
            "10.1.0.9".parse::<IpAddr>().unwrap()
        ],
        "unknown v1 endpoint IP must be added to pending without duplicating identities"
    );
    assert!(
        merged.services["shop/cart"].strict,
        "strict flag from v2 must be preserved on matching service"
    );
    assert_eq!(
        merged.services["shop/cart"].policy.retries, 1,
        "v1 policy updates must apply on mesh:true"
    );
    assert!(
        View::from_json(&merged.to_json(), &limits).is_ok(),
        "merged view must pass View::from_json validation"
    );

    // Format-1 mesh:false keeps v2 services/ports/endpoints/strict with default policy.
    let v1_off_json = json!({
        "cluster": "local",
        "format": 1,
        "generations": {},
        "mesh": false,
        "mode": "discovery",
        "services": {}
    })
    .to_string();
    let v1_off = View::from_json(&v1_off_json, &limits).expect("valid v1 mesh:false view");
    let merged_off = crate::mesh::view::merge_format1_onto_format2(&v1_off, &v2, &limits);
    assert_eq!(merged_off.format, FORMAT_2, "merged mesh:false stays v2");
    assert!(!merged_off.mesh, "mesh flag follows v1");
    assert_eq!(merged_off.tls, v2.tls, "tls preserved across mesh:false");
    assert!(
        merged_off.services["shop/cart"].strict,
        "service and strict flag preserved across v1 mesh:false"
    );
    assert!(
        merged_off.admission.is_none(),
        "admission must be cleared on mesh:false"
    );
    assert!(
        merged_off.services["shop/cart"].routes.is_empty(),
        "routes must be cleared on mesh:false"
    );
    assert!(
        View::from_json(&merged_off.to_json(), &limits).is_ok(),
        "merged mesh:false view must pass View::from_json"
    );
}

/// A view that holds one endpoint list for each Service, as a controller of `format` writes it.
/// Format 2 gives the application `db` to the addresses of `ids`, all of the namespace `shop`.
fn held(format: u32, services: &[(&str, Vec<String>)], ids: &[String]) -> Value {
    let services: serde_json::Map<String, Value> = services
        .iter()
        .map(|(key, ips)| {
            let endpoints: Vec<Value> = ips
                .iter()
                .map(|ip| json!({"ip": ip, "port": 80, "ready": true}))
                .collect();
            let service = json!({
                "endpoints": {"80": endpoints}, "generations": {}, "ips": ["10.96.0.10"],
                "policy": super::policy::defaults(), "ports": {"80": {"targetPort": 80}},
            });
            ((*key).to_string(), service)
        })
        .collect();
    let mut view = json!({
        "cluster": "local", "format": format, "generations": {}, "mesh": true, "mode": "discovery",
        "services": services,
    });
    if format == FORMAT_2 {
        let ids: serde_json::Map<String, Value> =
            ids.iter().map(|ip| (ip.clone(), json!("db"))).collect();
        view["identities"] = if ids.is_empty() {
            json!({})
        } else {
            json!({"shop": ids})
        };
        view["pending"] = json!({});
        view["tls"] = json!({"mode": "strict"});
    }
    view
}

fn read(view: &Value, limits: &Limits) -> View {
    View::from_json(&view.to_string(), limits).expect("a view that the controller can write")
}

fn addrs(from: u32, to: u32) -> Vec<String> {
    (from..=to).map(|i| format!("10.1.0.{i}")).collect()
}

#[test]
fn mtl_40_an_endpoint_that_format_2_held_as_unmarked_stays_unmarked() {
    let limits = Limits::default();
    let v2 = held(
        FORMAT_2,
        &[("shop/db", addrs(8, 9)), ("shop/web", addrs(7, 7))],
        &addrs(8, 8),
    );
    // `10.1.0.7` moves to another Service of the namespace, `10.1.0.10` is new, and the
    // namespace `pay` never held `10.1.0.9`.
    let v1 = held(
        1,
        &[
            ("pay/db", addrs(9, 9)),
            ("shop/db", addrs(7, 10)),
            ("shop/web", vec![]),
        ],
        &[],
    );
    let merged = crate::mesh::view::merge_format1_onto_format2(
        &read(&v1, &limits),
        &read(&v2, &limits),
        &limits,
    );
    assert_eq!(
        merged.pending,
        Some(BTreeMap::from([
            ("pay".to_string(), vec![ip("10.1.0.9")]),
            ("shop".to_string(), vec![ip("10.1.0.10")]),
        ])),
        "only an endpoint that the last view of format 2 does not hold is pending"
    );
}

#[test]
fn mtl_40_a_service_that_names_an_endpoint_of_a_strict_service_is_strict() {
    let limits = Limits::default();
    // `shop/db` is strict through one of its pods. `shop/web` shares `10.1.0.3` with it, and the
    // controller said that it is not strict.
    let mut v2 = held(
        FORMAT_2,
        &[("shop/db", addrs(1, 3)), ("shop/web", addrs(3, 5))],
        &addrs(1, 2),
    );
    v2["services"]["shop/db"]["strict"] = json!(true);
    let v2 = read(&v2, &limits);
    let strict = |services: &[(&str, Vec<String>)]| {
        let v1 = read(&held(1, services, &[]), &limits);
        let merged = crate::mesh::view::merge_format1_onto_format2(&v1, &v2, &limits);
        assert_eq!(merged.services.len(), services.len());
        merged
            .services
            .into_iter()
            .filter_map(|(key, service)| service.strict.then_some(key))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        strict(&[
            ("pay/db", addrs(1, 3)),
            ("shop/db", addrs(8, 9)),
            ("shop/db-ro", addrs(2, 2)),
            ("shop/other", addrs(4, 9)),
            ("shop/web", addrs(3, 5)),
        ]),
        ["shop/db", "shop/db-ro"],
        "a new Service over a pod of a strict one, in the same namespace only"
    );
    assert_eq!(
        strict(&[("shop/web", addrs(2, 5))]),
        ["shop/web"],
        "a Service that gets a pod of a strict one"
    );
}

#[test]
fn mtl_40_the_strict_services_enter_the_merged_view_first() {
    let limits = Limits {
        max_endpoints: 20,
        ..Limits::default()
    };
    let mut v2 = held(
        FORMAT_2,
        &[("shop/db", addrs(1, 5)), ("shop/api", addrs(6, 7))],
        &[],
    );
    v2["services"]["shop/db"]["strict"] = json!(true);
    // `shop/api` grew: with its new pending addresses, there is no room for the two.
    let v1 = held(
        1,
        &[("shop/db", addrs(1, 5)), ("shop/api", addrs(6, 15))],
        &[],
    );
    let merged = crate::mesh::view::merge_format1_onto_format2(
        &read(&v1, &limits),
        &read(&v2, &limits),
        &limits,
    );
    assert_eq!(merged.services.keys().collect::<Vec<_>>(), ["shop/db"]);
    assert!(merged.services["shop/db"].strict);
}

#[test]
fn mtl_40_a_merged_view_reads_back_within_the_bounds() {
    let limits = Limits {
        max_endpoints: 20,
        ..Limits::default()
    };
    let v2 = read(
        &held(FORMAT_2, &[("shop/db", addrs(1, 8))], &addrs(1, 8)),
        &limits,
    );
    // `shop/a` comes first by key, but only one of the two Services fits.
    let v1 = read(
        &held(
            1,
            &[("shop/a", addrs(20, 25)), ("shop/db", addrs(1, 9))],
            &[],
        ),
        &limits,
    );
    let merged = crate::mesh::view::merge_format1_onto_format2(&v1, &v2, &limits);
    let back = View::from_json(&merged.to_json(), &limits);
    assert_eq!(back.as_ref(), Ok(&merged), "the next start reads the file");
    assert_eq!(merged.identities, v2.identities);
    assert_eq!(merged.tls, v2.tls);
    assert_eq!(
        merged.services.keys().collect::<Vec<_>>(),
        ["shop/db"],
        "a Service of the last view of format 2 enters first"
    );
    assert_eq!(
        merged.pending,
        Some(BTreeMap::from([("shop".to_string(), vec![ip("10.1.0.9")])])),
        "a Service that is left out leaves no pending address"
    );
}

#[test]
fn mtl_40_a_merged_view_holds_no_route_to_a_service_that_it_left_out() {
    let limits = Limits {
        max_endpoints: 20,
        ..Limits::default()
    };
    let v2 = read(
        &held(FORMAT_2, &[("shop/db", addrs(1, 8))], &addrs(1, 8)),
        &limits,
    );
    let route = |name: &str, to: &str| json!({"name": name, "rules": [{"backends": [{"port": 80, "service": to, "weight": 1}], "matches": []}]});
    let mirror = json!({"name": "shop/copy", "rules": [{
        "backends": [{"port": 80, "service": "shop/db", "weight": 1}],
        "matches": [],
        "filters": {"mirrors": [{"denominator": 100, "numerator": 1, "port": 80, "service": "shop/a"}]},
    }]});
    let mut v1 = held(
        1,
        &[("shop/a", addrs(20, 25)), ("shop/db", addrs(1, 8))],
        &[],
    );
    v1["services"]["shop/db"]["routes"] = json!([
        route("shop/away", "shop/a"),
        mirror,
        route("shop/stay", "shop/db")
    ]);
    v1["services"]["shop/db"]["generations"] = json!({
        "httproute/shop/away@u1": 1, "httproute/shop/copy@u2": 1, "httproute/shop/stay@u3": 1,
    });
    let merged = crate::mesh::view::merge_format1_onto_format2(&read(&v1, &limits), &v2, &limits);
    let db = &merged.services["shop/db"];
    assert_eq!(
        db.routes.iter().map(|r| &r.name).collect::<Vec<_>>(),
        ["shop/stay"]
    );
    assert_eq!(
        db.generations.keys().collect::<Vec<_>>(),
        ["httproute/shop/stay@u3"]
    );
    assert_eq!(View::from_json(&merged.to_json(), &limits), Ok(merged));
}

#[test]
fn mtl_40_a_merged_view_counts_its_bytes_exactly() {
    let limits = Limits::default();
    let v2 = read(
        &held(FORMAT_2, &[("shop/db", addrs(1, 8))], &addrs(1, 7)),
        &limits,
    );
    let on = read(
        &held(
            1,
            &[
                ("pay/a", addrs(1, 2)),
                ("shop/db", addrs(1, 9)),
                ("shop/web", addrs(9, 12)),
            ],
            &[],
        ),
        &limits,
    );
    let mut off = on.clone();
    off.mesh = false;
    off.services.clear();
    for (case, v1) in [("mesh on", on), ("mesh off", off)] {
        let merge = |max_view_bytes| {
            let limits = Limits {
                max_view_bytes,
                ..Limits::default()
            };
            crate::mesh::view::merge_format1_onto_format2(&v1, &v2, &limits)
        };
        let whole = merge(limits.max_view_bytes);
        let size = whole.to_json().len();
        assert_eq!(merge(size), whole, "{case}: a view of {size} bytes fits");
        let less = merge(size - 1);
        assert_eq!(less.services.len(), whole.services.len() - 1, "{case}");
        assert!(less.to_json().len() < size, "{case}");
        assert_eq!(less.tls, v2.tls, "{case}");
    }
}

#[test]
fn mtl_38_a_service_that_does_not_fit_costs_only_the_room_that_is_left() {
    let looked = std::cell::Cell::new(0);
    let delta = |room, held: fn(&usize) -> bool| {
        looked.set(0);
        let entries = (0..1000).inspect(|_| looked.set(looked.get() + 1));
        let ns = Namespace {
            name: "shop",
            exists: false,
            first: true,
        };
        entries_delta(entries, held, |_| 10, ns, room)
    };
    assert_eq!(delta(5, |_| false), None);
    assert_eq!(looked.get(), 6, "it stops at the first entry over the room");
    // `"shop":{` and `}`, then ten bytes for each entry and 999 commas.
    assert_eq!(delta(1000, |_| false), Some((9 + 10_000 + 999, 1000)));
    assert_eq!(
        delta(1, |n| *n != 700),
        Some((19, 1)),
        "an entry of the view costs nothing"
    );
}

#[test]
fn mtl_38_many_services_of_the_same_pods_do_not_multiply_the_cost() {
    // Each Service names the same unknown pods, which nearly fill the view.
    let mut snapshot = snapshot();
    for i in 0..10 {
        let name = format!("s{i}");
        let mut s = slice("shop", &name, &name, 1, 80, vec![]);
        s.endpoints = (0..9_900_u32)
            .map(|n| {
                let addr = IpAddr::from([10, 1, (n >> 8) as u8, n as u8]);
                pod_ep(&addr.to_string(), false, &format!("p{n}"), "u")
            })
            .collect();
        snapshot.services.push(http_svc("shop", &name, "10.96.0.1"));
        snapshot.slices.push(s);
    }
    // The shortest of three builds: the other programs of the machine only make a build longer.
    let time = |format| {
        let build = |_| {
            let started = std::time::Instant::now();
            let limits = Limits::default();
            let built = build_format(&snapshot, "shop", "x", Mode::Discovery, &limits, format);
            assert_eq!(built.truncated, 0);
            started.elapsed()
        };
        (0..3).map(build).min().unwrap()
    };
    let (one, two) = (time(1), time(FORMAT_2));
    assert!(two < one * 300, "format 1 {one:?}, format 2 {two:?}");
}
