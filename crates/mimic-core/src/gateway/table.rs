//! Listener and route selection of the gateway (spec §7.10 "Listener selection", "Route
//! selection", #457): per port, the listeners in specificity order, and per listener one mesh
//! [`Table`] with the routes grouped by effective hostname. Built once per view.

use std::collections::BTreeMap;

use super::host::Host;
use super::view::GatewayView;
use crate::mesh::route::{RequestParts, Table};

#[allow(dead_code)]
fn unused(_: Listener, _: Group, _: Table) {}

/// The selection tables of one gateway view.
pub struct GatewayTable {
    /// Port -> its listeners, most specific first.
    ports: BTreeMap<u16, Vec<Listener>>,
}

struct Listener {
    /// Index in `view.listeners[&port]`.
    index: usize,
    hostname: String,
    /// Every match of every route of the listener, in the mesh precedence.
    table: Table,
    /// The distinct route hostnames, most specific first.
    groups: Vec<Group>,
}

struct Group {
    hostname: String,
    /// Sorted indexes of the routes that hold `hostname`.
    routes: Vec<u32>,
}

/// The listener a request selected, and the entry that won in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice<'t> {
    /// Index in `view.listeners[&port]`.
    pub listener: usize,
    /// `None`: no entry of the listener holds (`404` `no-route`).
    pub hit: Option<Hit<'t>>,
}

/// The winning (hostname, match) entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit<'t> {
    /// As the view writes it: the `authority` label of the request.
    pub hostname: &'t str,
    /// Index in the listener's routes.
    pub route: usize,
    /// Index in that route's rules.
    pub rule: usize,
}

impl GatewayTable {
    pub fn new(_view: &GatewayView) -> GatewayTable {
        GatewayTable {
            ports: BTreeMap::new(),
        }
    }

    /// The listener of `port` that `host` selects and the entry that wins in it. `None`: no
    /// listener of the port matches the host (`404` `no-route`, no `listener` field).
    pub fn select(&self, _port: u16, _host: &Host, _req: &RequestParts) -> Option<Choice<'_>> {
        None
    }
}
