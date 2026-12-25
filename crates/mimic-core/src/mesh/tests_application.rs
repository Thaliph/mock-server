//! MTL-56: the name of the application of a pod. The rows are in
//! `tests/fixtures/mesh-application.json`: the e2e (MTL-36) sends the same rows to the policy
//! `<release>-mesh-marks`, so the function and the CEL expressions of the policy agree.

use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

use super::application::{APPLICATION_LABEL, InvalidName, application_of};
use crate::asset::subdomain;
use crate::inject::deployment_of;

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
fn mtl_56_a_name_without_the_label_is_that_of_the_deployment() {
    // The two functions read the owner in the same way.
    let mut deployments = 0;
    for mut row in rows() {
        row.labels.remove(APPLICATION_LABEL);
        if let Some(deployment) = deployment_of(&pod(&row)) {
            deployments += 1;
            let want = subdomain(&deployment)
                .then_some(Some(deployment))
                .ok_or(InvalidName);
            assert_eq!(application_of(&pod(&row)), want, "{}", row.name);
        }
    }
    assert!(deployments > 5);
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
