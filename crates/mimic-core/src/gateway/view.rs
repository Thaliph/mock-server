//! The gateway view (spec §7.10 "Gateway view", #457): what the controller sends to the pods of
//! one accepted Gateway. Its listeners in specificity order, their attached routes with their
//! effective hostnames, and the Services those routes name. Step 2 of #457 adds `build` and
//! `from_json`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::mesh::route::RuleView;
use crate::mesh::view::ServiceView;

/// Field order is alphabetical in every struct below: the JSON is canonical (sorted keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayView {
    /// `mesh::view::FORMAT`.
    pub format: u32,
    /// `<namespace>/<name>`.
    pub gateway: String,
    pub generations: BTreeMap<String, i64>,
    /// Per port, the listeners in specificity order.
    pub listeners: BTreeMap<u16, Vec<ListenerView>>,
    /// Mesh Services; `routes` always empty.
    pub services: BTreeMap<String, ServiceView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListenerView {
    /// `*`: the listener has no `hostname`.
    pub hostname: String,
    pub name: String,
    /// Oldest first, then by key.
    pub routes: Vec<GatewayRouteView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayRouteView {
    /// The effective hostnames on the listener, sorted.
    pub hostnames: Vec<String>,
    /// `<namespace>/<name>`.
    pub name: String,
    pub rules: Vec<RuleView>,
}
