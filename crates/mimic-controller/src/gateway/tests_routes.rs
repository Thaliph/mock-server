//! GW-48 and GW-50 (gateway reconciler <-> `Hub` integration): feeding accepted and refused
//! Gateways into `Hub` while skipping stubs and surviving status backoff, updating `attachedRoutes`
//! without re-applying objects, and avoiding status-write publication loops.

use std::time::Duration;

use mimic_core::gateway::view;
use mimic_core::mesh::input::{
    BackendRef, GATEWAY_GROUP, GrantFrom, GrantTo, ParentRef, ReferenceGrant, Route, RouteRule,
    Service as MeshService, ServicePort, TargetPort,
};
use serde_json::{Value, json};

use super::fake::{Rig, key, settings};
use crate::mesh::Event;

fn class_object(name: &str, controller: &str) -> Value {
    json!({"metadata": {"name": name}, "spec": {"controllerName": controller}})
}

fn gateway_object(namespace: &str, name: &str, class: &str, protocol: &str) -> Value {
    json!({
        "metadata": {"namespace": namespace, "name": name, "uid": format!("uid-{name}")},
        "spec": {
            "gatewayClassName": class,
            "listeners": [{"name": "http", "port": 80, "protocol": protocol}],
        },
    })
}

fn route_to_web(namespace: &str, name: &str) -> Route {
    Route {
        namespace: namespace.into(),
        name: name.into(),
        uid: format!("uid-{name}"),
        generation: 1,
        created: 100,
        parents: vec![ParentRef {
            group: GATEWAY_GROUP.into(),
            kind: "Gateway".into(),
            namespace: None,
            name: "web".into(),
            section_name: None,
            port: None,
        }],
        hostnames: vec![],
        rules: vec![RouteRule {
            backend_refs: vec![BackendRef {
                group: String::new(),
                kind: "Service".into(),
                namespace: None,
                name: "api".into(),
                port: Some(80),
                weight: None,
                has_filters: false,
            }],
            ..RouteRule::default()
        }],
        unknown_fields: vec![],
        oversize: false,
    }
}

fn sync_mesh(rig: &Rig) {
    let hub = &rig.hubs[0];
    hub.feed_services(Event::Init);
    hub.feed_services(Event::InitApply(
        key("shop", "api"),
        MeshService {
            namespace: "shop".into(),
            name: "api".into(),
            cluster_ips: vec!["10.96.0.10".into()],
            ports: vec![ServicePort {
                name: Some("http".into()),
                port: 80,
                target_port: TargetPort::Name("http".into()),
                app_protocol: None,
            }],
        },
    ));
    hub.feed_services(Event::InitDone);
    hub.feed_slices(Event::Init);
    hub.feed_slices(Event::InitDone);
    hub.feed_configs(Event::Init);
    hub.feed_configs(Event::InitDone);
    hub.feed_deployments(Event::Init);
    hub.feed_deployments(Event::InitDone);
    hub.feed_grants(Event::Init);
    hub.feed_grants(Event::InitDone);
    hub.feed_routes(Event::Init);
    hub.feed_routes(Event::InitDone);
}

#[tokio::test]
async fn gw_48_reconciler_feeds_accepted_and_rejected_gateways_skips_stubs_and_survives_backoff() {
    let rig = Rig::new(1, &settings(&["shop"]));
    rig.api.put(
        "GatewayClass",
        class_object("mimic", mimic_core::gateway::CONTROLLER_NAME),
    );
    rig.api.put(
        "GatewayClass",
        class_object("istio", "istio.io/gateway-controller"),
    );
    rig.api
        .put("Gateway", gateway_object("shop", "web", "mimic", "HTTP"));
    rig.api
        .put("Gateway", gateway_object("shop", "bad", "mimic", "TCP"));
    rig.api
        .put("Gateway", gateway_object("shop", "edge", "istio", "HTTP"));
    rig.api
        .put("Gateway", gateway_object("other", "ext", "mimic", "HTTP"));

    // Force shop/web into retry backoff on round 1.
    rig.api
        .fail("status Gateway shop/web", "InternalError", 500);
    rig.round(0).await;

    // On a subsequent pass while shop/web is in backoff, both mimic Gateways stay in Hub.
    rig.pass(0).await;
    rig.hubs[0].publish_now();
    let published = rig.hubs[0].published();
    assert!(published.gateways_synced);
    let summary: Vec<(&str, &str, bool, usize)> = published
        .snapshot
        .gateways
        .iter()
        .map(|g| {
            (
                g.namespace.as_str(),
                g.name.as_str(),
                g.accepted,
                g.listeners.len(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![("shop", "bad", false, 0), ("shop", "web", true, 1)]
    );
}

#[tokio::test]
async fn gw_50_attached_routes_change_writes_status_only_no_object_apply() {
    let rig = Rig::new(1, &settings(&["shop"]));
    sync_mesh(&rig);
    rig.api.put(
        "GatewayClass",
        class_object("mimic", mimic_core::gateway::CONTROLLER_NAME),
    );
    rig.api
        .put("Gateway", gateway_object("shop", "web", "mimic", "HTTP"));
    rig.round(0).await;
    // Cluster watch delivers the created Deployment/Service back so objects settle.
    rig.round(0).await;
    rig.hubs[0].publish_now();
    let initial = rig.api.get("Gateway", "shop", "web").unwrap();
    assert_eq!(initial["status"]["listeners"][0]["attachedRoutes"], 0);
    rig.api.clear();

    rig.hubs[0].feed_routes(Event::Apply(key("shop", "r1"), route_to_web("shop", "r1")));
    rig.hubs[0].publish_now();
    rig.pass(0).await;

    let whats: Vec<String> = rig
        .api
        .whats()
        .into_iter()
        .filter(|w| !w.starts_with("status GatewayClass"))
        .collect();
    assert_eq!(whats, vec!["status Gateway shop/web"]);
    let updated = rig.api.get("Gateway", "shop", "web").unwrap();
    assert_eq!(updated["status"]["listeners"][0]["attachedRoutes"], 1);
}

#[tokio::test(start_paused = true)]
async fn gw_50_attached_routes_status_write_does_not_republish_hub() {
    let rig = Rig::new(1, &settings(&["shop"]));
    sync_mesh(&rig);
    rig.api.put(
        "GatewayClass",
        class_object("mimic", mimic_core::gateway::CONTROLLER_NAME),
    );
    rig.api
        .put("Gateway", gateway_object("shop", "web", "mimic", "HTTP"));
    tokio::spawn(rig.hubs[0].clone().run());
    tokio::spawn(rig.replicas[0].clone().run());

    rig.read(0);
    rig.hubs[0].feed_routes(Event::Apply(key("shop", "r1"), route_to_web("shop", "r1")));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let gw = rig.api.get("Gateway", "shop", "web").unwrap();
    assert_eq!(gw["status"]["listeners"][0]["attachedRoutes"], 1);

    let epoch = rig.hubs[0].published().epoch;
    rig.api.clear();
    // Cluster echoes the status write back through the Gateway watch with status populated.
    rig.read(0);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(rig.hubs[0].published().epoch, epoch);
    assert!(rig.api.whats().is_empty());
}

#[tokio::test(start_paused = true)]
async fn gw_51_missing_ca_gates_objects_then_ca_load_and_rotation_roll_deployment() {
    let rig = Rig::without_ca(1, &settings(&["shop"]));
    rig.api.put(
        "GatewayClass",
        class_object("mimic", mimic_core::gateway::CONTROLLER_NAME),
    );
    rig.api
        .put("Gateway", gateway_object("shop", "web", "mimic", "HTTP"));
    tokio::spawn(rig.replicas[0].clone().run());
    tokio::task::yield_now().await;

    rig.read(0);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Without CA: zero objects applied, zero errors/backoff, Gateway Accepted=True Programmed=False.
    assert!(
        !rig.api
            .whats()
            .iter()
            .any(|w| w.starts_with("apply ") || w.starts_with("get ")),
        "no objects before CA loads: {:?}",
        rig.api.whats()
    );
    let gw = rig.api.get("Gateway", "shop", "web").unwrap();
    let conds = gw["status"]["conditions"].as_array().unwrap();
    assert_eq!(
        conds.iter().find(|c| c["type"] == "Accepted").unwrap()["status"],
        "True"
    );
    assert_eq!(
        conds.iter().find(|c| c["type"] == "Programmed").unwrap()["status"],
        "False"
    );

    // Loading CA immediately wakes Reconciler and applies objects.
    let ca_one = "-----BEGIN CERTIFICATE-----\nCA-ONE\n-----END CERTIFICATE-----\n";
    rig.certs[0].set_ca_pem(ca_one.as_bytes());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let dep1 = rig
        .api
        .get("Deployment", "shop", "web-mimic")
        .expect("Deployment applied");
    let ca_val = |d: &Value| {
        d["spec"]["template"]["spec"]["containers"][0]["env"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "MIMIC_CONTROLLER_CA")
            .unwrap()["value"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(ca_val(&dep1), ca_one);

    // Setting the identical CA again does not re-apply Deployment.
    rig.read(0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    rig.api.clear();
    rig.certs[0].set_ca_pem(ca_one.as_bytes());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !rig.api
            .whats()
            .iter()
            .any(|w| w.starts_with("apply Deployment")),
        "identical CA must not re-apply: {:?}",
        rig.api.whats()
    );

    // Rotating CA wakes Reconciler and rolls Deployment with the new CA PEM.
    let ca_two = "-----BEGIN CERTIFICATE-----\nCA-TWO\n-----END CERTIFICATE-----\n";
    rig.certs[0].set_ca_pem(ca_two.as_bytes());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let dep2 = rig.api.get("Deployment", "shop", "web-mimic").unwrap();
    assert_eq!(ca_val(&dep2), ca_two);
}

fn env_value(dep: &Value, var_name: &str) -> Value {
    dep["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_array()
        .and_then(|list| list.iter().find(|e| e["name"] == var_name))
        .map(|e| e["value"].clone())
        .unwrap_or(Value::Null)
}

#[tokio::test]
async fn gw_114_controller_objects_status_and_view_for_https() {
    let rig = Rig::new(1, &settings(&["shop"]));
    sync_mesh(&rig);
    // Feed a ReferenceGrant from `other` for Secrets; GW-101/GW-114 must ignore it.
    rig.hubs[0].feed_grants(Event::Apply(
        key("other", "allow-secrets"),
        ReferenceGrant {
            namespace: "other".into(),
            from: vec![GrantFrom {
                group: GATEWAY_GROUP.into(),
                kind: "Gateway".into(),
                namespace: "shop".into(),
            }],
            to: vec![GrantTo {
                group: String::new(),
                kind: "Secret".into(),
                name: None,
            }],
        },
    ));
    rig.hubs[0].feed_routes(Event::Apply(
        key("shop", "r1"),
        Route {
            parents: vec![ParentRef {
                group: GATEWAY_GROUP.into(),
                kind: "Gateway".into(),
                namespace: None,
                name: "web".into(),
                section_name: Some("web".into()),
                port: None,
            }],
            ..route_to_web("shop", "r1")
        },
    ));
    rig.api.put(
        "GatewayClass",
        class_object("mimic", mimic_core::gateway::CONTROLLER_NAME),
    );
    let mut gw_doc = json!({
        "metadata": {"namespace": "shop", "name": "web", "uid": "uid-web", "generation": 1},
        "spec": {
            "gatewayClassName": "mimic",
            "listeners": [{
                "name": "web",
                "port": 443,
                "protocol": "HTTPS",
                "hostname": "web.example.com",
                "tls": {
                    "mode": "Terminate",
                    "certificateRefs": [{"name": "web-tls"}],
                },
            }],
        },
    });
    rig.api.put("Gateway", gw_doc.clone());

    let mut all_whats = Vec::new();
    rig.round(0).await;
    rig.hubs[0].publish_now();
    rig.round(0).await;
    all_whats.extend(rig.api.whats());

    let dep = rig
        .api
        .get("Deployment", "shop", "web-mimic")
        .expect("HTTPS Gateway Deployment applied");
    assert_eq!(env_value(&dep, "MIMIC_GATEWAY_PORTS"), json!("443"));
    assert_eq!(env_value(&dep, "MIMIC_GATEWAY_HTTPS_PORTS"), json!("443"));
    assert_eq!(
        dep["spec"]["template"]["spec"]["securityContext"]["fsGroup"],
        json!(65532)
    );
    let vols = dep["spec"]["template"]["spec"]["volumes"]
        .as_array()
        .unwrap();
    assert_eq!(vols.len(), 2);
    assert_eq!(vols[1]["name"], json!("mimic-cert-0"));
    assert_eq!(vols[1]["secret"]["secretName"], json!("web-tls"));
    assert_eq!(vols[1]["secret"]["optional"], json!(true));
    assert_eq!(vols[1]["secret"]["defaultMode"], json!(288));
    let svc = rig.api.get("Service", "shop", "web-mimic").unwrap();
    assert_eq!(
        svc["spec"]["ports"],
        json!([{"name": "https-443", "port": 443, "protocol": "TCP", "targetPort": 443}])
    );

    let gw_state = rig.api.get("Gateway", "shop", "web").unwrap();
    assert_eq!(
        gw_state["status"]["listeners"][0]["attachedRoutes"],
        json!(1)
    );
    let published = rig.hubs[0].published();
    let built = view::build(&published.snapshot, &published.attached, "shop/web")
        .expect("served view built");
    assert_eq!(built.view.listeners[&443][0].hostname, "web.example.com");
    assert_eq!(
        built.view.listeners[&443][0].certificates.as_deref(),
        Some(&["web-tls".to_string()][..])
    );

    // Changing certificateRefs triggers exactly one new Deployment apply (no Service/PDB apply).
    rig.api.clear();
    gw_doc["metadata"]["generation"] = json!(2);
    gw_doc["spec"]["listeners"][0]["tls"]["certificateRefs"] =
        json!([{"name": "web-tls"}, {"name": "new-tls"}]);
    rig.api.put("Gateway", gw_doc.clone());
    rig.round(0).await;
    rig.hubs[0].publish_now();
    rig.round(0).await;
    let ref_whats = rig.api.whats();
    all_whats.extend(ref_whats.iter().cloned());
    let dep_applies: Vec<&String> = ref_whats
        .iter()
        .filter(|w| w.starts_with("apply Deployment"))
        .collect();
    assert_eq!(dep_applies.len(), 1, "whats: {ref_whats:?}");
    assert!(
        !ref_whats
            .iter()
            .any(|w| w.starts_with("apply Service") || w.starts_with("apply PodDisruptionBudget")),
        "whats: {ref_whats:?}"
    );
    let published = rig.hubs[0].published();
    let built = view::build(&published.snapshot, &published.attached, "shop/web").unwrap();
    assert_eq!(
        built.view.listeners[&443][0].certificates.as_deref(),
        Some(&["web-tls".to_string(), "new-tls".to_string()][..])
    );

    // Changing listener hostname triggers zero object applies and updates the view.
    rig.api.clear();
    gw_doc["metadata"]["generation"] = json!(3);
    gw_doc["spec"]["listeners"][0]["hostname"] = json!("api.example.com");
    rig.api.put("Gateway", gw_doc.clone());
    rig.round(0).await;
    rig.hubs[0].publish_now();
    let host_whats = rig.api.whats();
    all_whats.extend(host_whats.iter().cloned());
    assert!(
        !host_whats.iter().any(|w| w.starts_with("apply ")),
        "hostname change must not apply objects: {host_whats:?}"
    );
    let published = rig.hubs[0].published();
    let built = view::build(&published.snapshot, &published.attached, "shop/web").unwrap();
    assert_eq!(built.view.listeners[&443][0].hostname, "api.example.com");

    // Adding a cross-namespace listener yields RefNotPermitted (even with ReferenceGrant),
    // and adds no port, no volume, and no view entry.
    rig.api.clear();
    gw_doc["metadata"]["generation"] = json!(4);
    gw_doc["spec"]["listeners"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "name": "cross",
            "port": 8443,
            "protocol": "HTTPS",
            "hostname": "cross.example.com",
            "tls": {
                "mode": "Terminate",
                "certificateRefs": [{"namespace": "other", "name": "other-tls"}],
            },
        }));
    rig.api.put("Gateway", gw_doc);
    rig.round(0).await;
    rig.hubs[0].publish_now();
    all_whats.extend(rig.api.whats());

    let gw_state = rig.api.get("Gateway", "shop", "web").unwrap();
    let cross_conds = gw_state["status"]["listeners"][1]["conditions"]
        .as_array()
        .unwrap();
    let resolved = cross_conds
        .iter()
        .find(|c| c["type"] == "ResolvedRefs")
        .unwrap();
    assert_eq!(resolved["status"], json!("False"));
    assert_eq!(resolved["reason"], json!("RefNotPermitted"));
    let dep = rig.api.get("Deployment", "shop", "web-mimic").unwrap();
    assert_eq!(env_value(&dep, "MIMIC_GATEWAY_PORTS"), json!("443"));
    assert_eq!(env_value(&dep, "MIMIC_GATEWAY_HTTPS_PORTS"), json!("443"));
    let vols = dep["spec"]["template"]["spec"]["volumes"]
        .as_array()
        .unwrap();
    assert_eq!(vols.len(), 3, "only mimic-token, web-tls, new-tls");
    assert!(!dep.to_string().contains("other-tls"));
    let published = rig.hubs[0].published();
    let built = view::build(&published.snapshot, &published.attached, "shop/web").unwrap();
    assert!(!built.view.listeners.contains_key(&8443));

    // Zero requests to `secrets` in any namespace.
    assert!(
        all_whats
            .iter()
            .all(|w| !w.to_ascii_lowercase().contains("secret")),
        "unexpected secret request: {all_whats:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn gw_11_two_replicas_that_do_not_agree_write_a_status_every_30_seconds_at_most() {
    let rig = Rig::new(2, &settings(&["shop"]));
    rig.api.put(
        "GatewayClass",
        class_object("mimic", mimic_core::gateway::CONTROLLER_NAME),
    );
    rig.api
        .put("Gateway", gateway_object("shop", "web", "mimic", "HTTP"));
    // Only the first replica knows the route: the number of attached routes is not the same.
    sync_mesh(&rig);
    rig.hubs[0].feed_routes(Event::Apply(key("shop", "r"), route_to_web("shop", "r")));
    let run = async |seconds: u64| {
        for _ in 0..seconds * 10 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            for i in [0, 1] {
                rig.round(i).await;
                rig.hubs[i].publish_now();
            }
        }
    };
    let writes = || {
        let calls = rig.api.whats();
        calls
            .iter()
            .filter(|what| *what == "status Gateway shop/web")
            .count()
    };
    run(5).await;
    rig.api.clear();
    run(300).await;
    assert!((10..=22).contains(&writes()), "{} writes", writes());
    let due = rig.replicas[0].pass(super::fake::NOW).await.unwrap();
    assert!(due <= tokio::time::Instant::now() + Duration::from_secs(30));

    // The replicas agree again: the last status stays.
    rig.hubs[0].feed_routes(Event::Delete(key("shop", "r")));
    run(31).await;
    let gateway = rig.api.get("Gateway", "shop", "web").unwrap();
    assert_eq!(gateway["status"]["listeners"][0]["attachedRoutes"], 0);
    rig.api.clear();
    run(120).await;
    assert_eq!(writes(), 0);
}
