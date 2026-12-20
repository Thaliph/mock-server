//! GW-01 and GW-07 properties: generated names are valid and stable; the acceptance and the
//! objects of any converted Gateway keep their bounds and do not depend on the listener order.

use std::collections::BTreeSet;

use proptest::prelude::*;
use serde_json::{Value, json};

use super::accept::gateway;
use super::input::{CertificateRef, Gateway, Listener, ListenerTls};
use super::objects::{name, objects};
use super::testkit::{any_gateway, class, gw, settings, shuffle};
use super::{ADMIN_PORT, MAX_CERTIFICATES, MAX_LISTENERS, Settings};

/// A DNS-1035 label of at most 63 characters, written here and not taken from the
/// implementation: `[a-z]([-a-z0-9]*[a-z0-9])?`.
fn dns_1035(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && b[0].is_ascii_lowercase()
        && (b[b.len() - 1].is_ascii_lowercase() || b[b.len() - 1].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn label() -> impl Strategy<Value = String> {
    prop::string::string_regex("[a-z0-9]([a-z0-9-]{0,18}[a-z0-9])?").expect("label regex")
}

/// DNS-1123 subdomains of at most 63 characters: labels of 1 to 20 characters (digit starts
/// included), and dots around character 46, where the hashed form cuts.
fn subdomain() -> impl Strategy<Value = String> {
    prop_oneof![
        prop::collection::vec(label(), 1..6).prop_map(|labels| labels.join(".")),
        (
            prop::string::string_regex("[a-z0-9][a-z0-9-]{43,45}[a-z0-9]").expect("head regex"),
            label()
        )
            .prop_map(|(head, tail)| format!("{head}.{tail}")),
    ]
    .prop_filter("at most 63 characters", |s| s.len() <= 63)
}

proptest! {
    #[test]
    fn gw_01_any_subdomain_gives_a_stable_dns_1035_label(input in subdomain()) {
        let got = name(&input);
        prop_assert!(dns_1035(&got), "{got:?} is not a DNS-1035 label of at most 63 characters");
        prop_assert_eq!(&got, &name(&input));
    }

    #[test]
    fn gw_07_acceptance_bounds_for_any_gateway((gw, class, settings) in any_gateway()) {
        let got = gateway(&gw, &class, &settings);
        prop_assert_eq!(got.listeners.len(), gw.listeners.len());
        if got.is_accepted() {
            prop_assert!(gw.name.chars().count() <= 63);
            prop_assert!(class.name.chars().count() <= 63);
            let ports = got.ports();
            prop_assert!(ports.windows(2).all(|w| w[0] < w[1]), "ports {ports:?}");
            prop_assert!(ports.iter().all(|p| *p >= 1 && *p != ADMIN_PORT), "ports {ports:?}");
            prop_assert!(!ports.is_empty() && ports.len() <= MAX_LISTENERS);
            prop_assert!(got.replicas >= 1 && got.replicas <= settings.max_replicas);
        } else {
            prop_assert!(got.ports().is_empty());
        }
        prop_assert_eq!(&got, &gateway(&gw, &class, &settings));
    }

    #[test]
    fn gw_07_objects_for_any_gateway((gw, class, settings) in any_gateway(), seed in any::<u64>()) {
        const CA: &str = "-----BEGIN CERTIFICATE-----\nPROP\n-----END CERTIFICATE-----\n";
        let acceptance = gateway(&gw, &class, &settings);
        let got = objects(&gw, &acceptance, &settings, CA);
        prop_assert_eq!(got.is_some(), acceptance.is_accepted());
        prop_assert_eq!(objects(&gw, &acceptance, &settings, ""), None);
        prop_assert_eq!(&got, &objects(&gw, &acceptance, &settings, CA));
        if let Some(o) = got {
            let all = [&o.deployment, &o.service, &o.pod_disruption_budget];
            let name = &o.deployment["metadata"]["name"];
            prop_assert!(name.as_str().is_some_and(dns_1035), "name {name}");
            for object in all {
                prop_assert_eq!(&object["metadata"]["name"], name);
                let labels = object["metadata"]["labels"].as_object().cloned().unwrap_or_default();
                prop_assert_eq!(labels.len(), 5);
                for (key, value) in &labels {
                    prop_assert!(value.as_str().is_some_and(|v| v.len() <= 63), "label {key}");
                }
            }
            let container = &o.deployment["spec"]["template"]["spec"]["containers"][0];
            let ports: Vec<u64> = container["ports"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p.get("name").is_none())
                .filter_map(|p| p["containerPort"].as_u64())
                .collect();
            prop_assert!(ports.windows(2).all(|w| w[0] < w[1]), "ports {ports:?}");
            prop_assert!(ports.iter().all(|p| (1..=65535).contains(p) && *p != 15100));
            let service_ports: Vec<u64> = o.service["spec"]["ports"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["port"].as_u64())
                .collect();
            prop_assert_eq!(&service_ports, &ports);
            for e in container["env"].as_array().into_iter().flatten() {
                let n = e["name"].as_str().unwrap_or_default();
                prop_assert!(
                    [
                        "MIMIC_CONTROLLER_CA",
                        "MIMIC_CONTROLLER_URL",
                        "MIMIC_GATEWAY_NAME",
                        "MIMIC_GATEWAY_PORTS",
                        "MIMIC_LOG",
                        "MIMIC_MAX_CONNECTIONS",
                        "MIMIC_ROLE"
                    ]
                    .contains(&n),
                    "env {n}"
                );
            }
            let mut shuffled = gw.clone();
            shuffled.listeners = shuffle(&gw.listeners, seed);
            let again = objects(&shuffled, &gateway(&shuffled, &class, &settings), &settings, CA);
            prop_assert!(again.is_some());
            if let Some(again) = again {
                prop_assert_eq!(o.deployment.to_string(), again.deployment.to_string());
                prop_assert_eq!(o.service.to_string(), again.service.to_string());
                prop_assert_eq!(o.pod_disruption_budget.to_string(), again.pod_disruption_budget.to_string());
            }
        }
    }

    #[test]
    fn gw_105_https_objects_bounds_and_order_independence(
        (gateway_obj, s) in any_https_gateway(),
        seed in any::<u64>(),
    ) {
        const CA: &str = "-----BEGIN CERTIFICATE-----\nPROP\n-----END CERTIFICATE-----\n";
        let c = class();
        let acceptance = gateway(&gateway_obj, &c, &s);
        let got = objects(&gateway_obj, &acceptance, &s, CA);
        prop_assert_eq!(got.is_some(), acceptance.is_accepted());

        if let Some(o) = got {
            let expected_certs: BTreeSet<String> = gateway_obj
                .listeners
                .iter()
                .zip(&acceptance.listeners)
                .filter(|(_, la)| la.served && la.protocol == "HTTPS")
                .flat_map(|(l, _)| {
                    l.tls
                        .as_ref()
                        .and_then(|t| t.certificate_refs.as_deref())
                        .unwrap_or(&[])
                })
                .map(|r| r.name.clone())
                .collect();
            let pod_spec = &o.deployment["spec"]["template"]["spec"];
            let container = &pod_spec["containers"][0];
            let volumes = pod_spec["volumes"].as_array().cloned().unwrap_or_default();
            let mounts = container["volumeMounts"].as_array().cloned().unwrap_or_default();
            let cert_vols: Vec<&Value> = volumes
                .iter()
                .filter(|v| v["name"].as_str().is_some_and(|n| n.starts_with("mimic-cert-")))
                .collect();
            prop_assert!(cert_vols.len() <= MAX_CERTIFICATES);
            prop_assert_eq!(cert_vols.len(), expected_certs.len());

            let expected_sorted: Vec<&String> = expected_certs.iter().collect();
            for (idx, vol) in cert_vols.iter().enumerate() {
                let vol_name = format!("mimic-cert-{idx}");
                let ref_name = expected_sorted[idx];
                prop_assert_eq!(vol["name"].as_str(), Some(vol_name.as_str()));
                prop_assert_eq!(vol["secret"]["secretName"].as_str(), Some(ref_name.as_str()));
                prop_assert_eq!(&vol["secret"]["optional"], &json!(true));
                prop_assert_eq!(&vol["secret"]["defaultMode"], &json!(288));
                prop_assert_eq!(
                    &vol["secret"]["items"],
                    &json!([
                        {"key": "tls.crt", "path": "tls.crt"},
                        {"key": "tls.key", "path": "tls.key"}
                    ])
                );
                let matching_mounts: Vec<&Value> = mounts
                    .iter()
                    .filter(|m| m["name"].as_str() == Some(vol_name.as_str()))
                    .collect();
                prop_assert_eq!(matching_mounts.len(), 1);
                let expected_mount = format!("/var/run/mimic/certs/{ref_name}");
                prop_assert_eq!(
                    matching_mounts[0]["mountPath"].as_str(),
                    Some(expected_mount.as_str())
                );
                prop_assert_eq!(&matching_mounts[0]["readOnly"], &json!(true));
                let mount_keys: Vec<&str> = matching_mounts[0]
                    .as_object()
                    .map(|m| m.keys().map(String::as_str).collect())
                    .unwrap_or_default();
                prop_assert_eq!(mount_keys, vec!["mountPath", "name", "readOnly"]);
            }

            let has_fs_group = pod_spec["securityContext"].get("fsGroup");
            if cert_vols.is_empty() {
                prop_assert!(has_fs_group.is_none());
            } else {
                prop_assert_eq!(has_fs_group, Some(&json!(65532)));
            }

            let allowed_env = [
                "MIMIC_CONTROLLER_CA",
                "MIMIC_CONTROLLER_URL",
                "MIMIC_GATEWAY_HTTPS_PORTS",
                "MIMIC_GATEWAY_NAME",
                "MIMIC_GATEWAY_PORTS",
                "MIMIC_LOG",
                "MIMIC_MAX_CONNECTIONS",
                "MIMIC_ROLE",
            ];
            let mut has_https_env = false;
            for e in container["env"].as_array().into_iter().flatten() {
                let n = e["name"].as_str().unwrap_or_default();
                prop_assert!(allowed_env.contains(&n), "env {n}");
                if n == "MIMIC_GATEWAY_HTTPS_PORTS" {
                    has_https_env = true;
                }
            }
            prop_assert_eq!(has_https_env, !expected_certs.is_empty());

            // No label or annotation on any generated object holds a Secret name.
            for object in [&o.deployment, &o.service, &o.pod_disruption_budget] {
                for map in [
                    object["metadata"]["labels"].as_object(),
                    object["metadata"]["annotations"].as_object(),
                ]
                .into_iter()
                .flatten()
                {
                    for val in map.values() {
                        let s_val = val.as_str().unwrap_or_default();
                        for ref_name in &expected_certs {
                            prop_assert!(!s_val.contains(ref_name.as_str()));
                        }
                    }
                }
            }
            if let Some(pod_labels) = o.deployment["spec"]["template"]["metadata"]["labels"].as_object() {
                for val in pod_labels.values() {
                    let s_val = val.as_str().unwrap_or_default();
                    for ref_name in &expected_certs {
                        prop_assert!(!s_val.contains(ref_name.as_str()));
                    }
                }
            }

            // Order independence when all valid same-namespace HTTPS listeners fit within 16 Secrets.
            let candidate_secrets: BTreeSet<String> = gateway_obj
                .listeners
                .iter()
                .filter(|l| l.protocol == "HTTPS")
                .flat_map(|l| {
                    l.tls
                        .as_ref()
                        .and_then(|t| t.certificate_refs.as_deref())
                        .unwrap_or(&[])
                })
                .filter(|r| r.group.is_empty() && r.kind == "Secret" && r.namespace.is_none())
                .map(|r| r.name.clone())
                .collect();
            if candidate_secrets.len() <= MAX_CERTIFICATES {
                let mut shuffled = gateway_obj.clone();
                shuffled.listeners = shuffle(&gateway_obj.listeners, seed);
                let again = objects(&shuffled, &gateway(&shuffled, &c, &s), &s, CA)
                    .expect("shuffled Gateway must remain accepted");
                prop_assert_eq!(o.deployment.to_string(), again.deployment.to_string());
                prop_assert_eq!(o.service.to_string(), again.service.to_string());
                prop_assert_eq!(
                    o.pod_disruption_budget.to_string(),
                    again.pod_disruption_budget.to_string()
                );
            }
        }
    }
}

fn any_https_gateway() -> impl Strategy<Value = (Gateway, Settings)> {
    let ref_strategy = (
        prop_oneof![5 => Just("cert"), 1 => Just("badns")],
        0usize..20,
    )
        .prop_map(|(tag, idx)| {
            if tag == "badns" {
                CertificateRef {
                    group: String::new(),
                    kind: "Secret".into(),
                    namespace: Some("other".into()),
                    name: format!("ext-{idx}"),
                }
            } else {
                CertificateRef {
                    group: String::new(),
                    kind: "Secret".into(),
                    namespace: None,
                    name: format!("cert-{idx}"),
                }
            }
        });
    let listener_strategy = (
        prop_oneof![3 => Just("HTTPS"), 1 => Just("HTTP"), 1 => Just("TCP")],
        prop::sample::select(vec![80u16, 443, 8443, 9000, 9443, 10443, 15100]),
        prop::option::of(prop::sample::select(vec![
            "a.example.com",
            "b.example.com",
            "*.example.com",
        ])),
        prop::collection::vec(ref_strategy, 0..=3),
    );
    prop::collection::vec(listener_strategy, 1..=20).prop_map(|items| {
        let listeners = items
            .into_iter()
            .enumerate()
            .map(|(i, (protocol, port, hostname, refs))| Listener {
                name: format!("l{i}"),
                hostname: hostname.map(Into::into),
                port,
                protocol: protocol.into(),
                allowed_from: None,
                kinds: None,
                tls: if protocol == "HTTPS" {
                    Some(ListenerTls {
                        mode: Some("Terminate".into()),
                        certificate_refs: Some(refs),
                        option_keys: vec![],
                    })
                } else {
                    None
                },
                unknown_fields: vec![],
            })
            .collect();
        let mut g = gw();
        g.listeners = listeners;
        let s = Settings {
            https_enabled: true,
            ..settings()
        };
        (g, s)
    })
}
