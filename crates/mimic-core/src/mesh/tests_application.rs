//! MTL-56: the name of the application of a pod. The rows are in
//! `tests/fixtures/mesh-application.json`: the e2e (MTL-36) sends the same rows to the policy
//! `<release>-mesh-marks`, so the function and the CEL expressions of the policy agree.

use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

use super::application::{APPLICATION_LABEL, InvalidName, application_of, gateway_application};
use crate::gateway::objects;

const ROWS: &str = include_str!("../../tests/fixtures/mesh-application.json");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Row {
    name: String,
    labels: BTreeMap<String, String>,
    owner_references: Vec<OwnerReference>,
    application: Option<String>,
    /// A rule applies, and its name is not valid.
    #[serde(default)]
    invalid: bool,
    /// Names that the policy refuses for this pod.
    others: Vec<String>,
}

fn rows() -> Vec<Row> {
    serde_json::from_str(ROWS).unwrap()
}

fn pod(row: &Row) -> Pod {
    // As the API server sends it: no empty map and no empty list.
    Pod {
        metadata: ObjectMeta {
            labels: (!row.labels.is_empty()).then(|| row.labels.clone()),
            owner_references: (!row.owner_references.is_empty())
                .then(|| row.owner_references.clone()),
            ..ObjectMeta::default()
        },
        ..Pod::default()
    }
}

#[test]
fn mtl_56_the_first_rule_that_applies_gives_the_name() {
    for row in rows() {
        let want = match (&row.application, row.invalid) {
            (Some(name), false) => Ok(Some(name.clone())),
            (None, false) => Ok(None),
            (None, true) => Err(InvalidName),
            (Some(_), true) => panic!("{}: a name and invalid", row.name),
        };
        assert_eq!(application_of(&pod(&row)), want, "{}", row.name);
    }
}

#[test]
fn mtl_56_each_row_names_an_application_that_the_policy_refuses() {
    let rows = rows();
    let names: BTreeSet<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(names.len(), rows.len(), "two rows have one name");
    for row in &rows {
        assert!(!row.others.is_empty(), "{}", row.name);
        for other in &row.others {
            assert_ne!(Some(other), row.application.as_ref(), "{}", row.name);
        }
    }
}

#[test]
fn mtl_56_a_deployment_and_a_rollout_with_one_name_are_one_application() {
    let owned = |hash: &str| {
        let owner = serde_json::from_value(serde_json::json!({
            "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "cart-5d9c",
            "uid": "u", "controller": true,
        }));
        Pod {
            metadata: ObjectMeta {
                labels: Some(BTreeMap::from([(hash.to_string(), "5d9c".to_string())])),
                owner_references: Some(vec![owner.unwrap()]),
                ..ObjectMeta::default()
            },
            ..Pod::default()
        }
    };
    for hash in ["pod-template-hash", "rollouts-pod-template-hash"] {
        assert_eq!(
            application_of(&owned(hash)),
            Ok(Some("cart".into())),
            "{hash}"
        );
    }
}

#[test]
fn mtl_56_a_label_longer_than_a_label_value_is_not_valid() {
    // The API server refuses such a label, but the webhook reads the pod before this check.
    let labels = BTreeMap::from([(APPLICATION_LABEL.to_string(), "a".repeat(64))]);
    let pod = Pod {
        metadata: ObjectMeta {
            labels: Some(labels),
            ..ObjectMeta::default()
        },
        ..Pod::default()
    };
    assert_eq!(application_of(&pod), Err(InvalidName));
}

#[test]
fn mtl_57_the_application_of_a_gateway_pod_is_the_deployment_of_its_gateway() {
    let long = "g".repeat(63);
    let of = |gateway: &str, owner: &str, hash: &str| {
        gateway_application(gateway, owner, hash).map(str::to_string)
    };
    for gateway in ["web", "web.example", long.as_str()] {
        let name = objects::name(gateway);
        let owner = format!("{name}-7d9f");
        assert_eq!(of(gateway, &owner, "7d9f"), Some(name.clone()));
        // The Deployment of another Gateway, and a Deployment with the name of the Gateway.
        assert_eq!(of("other", &owner, "7d9f"), None);
        assert_eq!(of(gateway, &format!("{gateway}-7d9f"), "7d9f"), None);
        for hash in ["", "9f", "-7d9f", "5c4b"] {
            assert_eq!(of(gateway, &owner, hash), None, "{hash:?}");
        }
        assert_eq!(of(gateway, &name, "mimic"), None);
    }
}
