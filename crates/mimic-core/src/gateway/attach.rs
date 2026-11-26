//! Route attachment (spec §7.10 "Route attachment", #457): which `HTTPRoute`s attach to which
//! listener of the mimic Gateways, with their effective hostnames, and the `status.parents`
//! entries of the routes. Pure: the snapshot is the whole input, `now` a parameter.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::mesh::input::{Route, Snapshot};
use crate::mesh::route::{Compiled, ParentStatus};

/// A route attached to a listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedRoute {
    /// `<namespace>/<name>`.
    pub key: String,
    pub uid: String,
    pub generation: i64,
    pub created: i64,
    /// The effective hostnames on the listener: sorted, distinct, never empty.
    pub hostnames: Vec<String>,
}

/// The routes attached to one listener, oldest first, then by key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerRoutes {
    pub port: u16,
    pub hostname: Option<String>,
    pub routes: Vec<AttachedRoute>,
}

impl ListenerRoutes {
    /// `attachedRoutes` of the listener status.
    pub fn attached_routes(&self) -> u32 {
        0
    }
}

/// The attachment of one snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attached {
    /// Accepted Gateway key -> listener name -> its routes.
    pub gateways: BTreeMap<String, BTreeMap<String, ListenerRoutes>>,
    /// Route key -> the entries of its Gateway parents, in `parentRefs` order.
    pub parents: BTreeMap<String, Vec<ParentStatus>>,
    /// Route key -> its compilation, for the attached routes only.
    pub compiled: BTreeMap<String, Compiled>,
}

/// The attachment of every route of `snapshot` to its Gateways.
pub fn attach(_snapshot: &Snapshot) -> Attached {
    Attached::default()
}

/// `status.parents` holds at most this many entries in the CRD.
pub const MAX_PARENTS: usize = 32;

/// What to do with the status of one route.
#[derive(Debug, Clone, PartialEq)]
pub enum RoutePlan {
    /// The cluster holds mimic's entries already (up to `lastTransitionTime` of unchanged
    /// conditions).
    Keep,
    /// The whole `status.parents` to write.
    Write(Vec<Value>),
    /// The list would exceed the 32 entries of the CRD.
    TooMany,
}

/// Decides what to write for `route`, given mimic's `entries` (`controllerName`, conditions)
/// and the `status.parents` the cluster holds.
pub fn plan_parents(
    _route: &Route,
    _entries: &[(&str, &ParentStatus)],
    _observed: &[Value],
    _now: &str,
) -> RoutePlan {
    RoutePlan::Keep
}
