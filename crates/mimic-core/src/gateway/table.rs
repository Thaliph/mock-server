//! Listener and route selection of the gateway (spec §7.10 "Listener selection", "Route
//! selection", #457): per port, the listeners in specificity order, and per listener one mesh
//! [`Table`] with the routes grouped by effective hostname. Built once per view.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use super::host::{self, ANY, Host};
use super::view::{GatewayView, ListenerView};
#[cfg(test)]
use crate::mesh::route::count_steps;
use crate::mesh::route::{RequestParts, Table};

/// The selection tables of one gateway view.
pub struct GatewayTable {
    /// Cleartext HTTP port -> its listeners, most specific first.
    ports: BTreeMap<u16, Vec<Listener>>,
    /// Configured HTTPS port -> its listeners, most specific first.
    tls_ports: BTreeMap<u16, Vec<Listener>>,
}

struct Listener {
    /// Index in `view.listeners[&port]`.
    index: usize,
    name: String,
    hostname: String,
    /// Every match of every route of the listener, in the mesh precedence.
    table: Table,
    /// The distinct route hostnames, most specific first.
    groups: Vec<Group>,
    /// `l.routes.len()`: the length of the per-request rank vector.
    routes: usize,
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

/// The HTTPS listener selected by SNI during the TLS handshake (`GW-107`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SniListener<'t> {
    /// Index in `view.listeners[&port]`.
    pub listener: usize,
    /// Stable listener name, pinned for post-handshake `select_tls` across view reloads.
    pub name: &'t str,
}

/// Result of routing a request host on a TLS listener (`GW-107`, spec §7.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsChoice<'t> {
    /// Host matched the SNI listener (`Choice::hit` is `None` when no route matches).
    Matched(Choice<'t>),
    /// Host matched a different listener on the port (`421` `misdirected`).
    Misdirected,
    /// No listener on the port matched the host (`404` `no-route`).
    NoRoute,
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
    pub fn new(view: &GatewayView) -> GatewayTable {
        GatewayTable::with_https_ports(view, &BTreeSet::new())
    }

    /// Builds selection tables against the configured TLS listener ports (`GW-107`, decision 16).
    pub fn with_https_ports(view: &GatewayView, https_ports: &BTreeSet<u16>) -> GatewayTable {
        let mut ports = BTreeMap::new();
        let mut tls_ports = BTreeMap::new();
        for (&port, raw_listeners) in &view.listeners {
            if raw_listeners.is_empty() {
                continue;
            }
            let any_certs = raw_listeners.iter().any(|l| l.certificates.is_some());
            let all_certs = raw_listeners.iter().all(|l| l.certificates.is_some());
            if any_certs != all_certs {
                // Mixed port: fail closed on both HTTP and HTTPS.
                continue;
            }
            let configured_tls = https_ports.contains(&port);
            match (configured_tls, all_certs) {
                (false, false) => {
                    ports.insert(port, sort_listeners(raw_listeners));
                }
                (true, true) => {
                    tls_ports.insert(port, sort_listeners(raw_listeners));
                }
                // Decision 16: mismatched view and configured port protocol fails closed.
                (false, true) | (true, false) => {}
            }
        }
        GatewayTable { ports, tls_ports }
    }

    /// Selects the HTTPS listener in `view.listeners[&port]` for `sni` (`GW-107`, spec §7.10).
    /// Returns `None` when no listener matches, or when `port` is not both configured and served
    /// as HTTPS.
    pub fn select_sni(&self, port: u16, sni: Option<&str>) -> Option<SniListener<'_>> {
        let listeners = self.tls_ports.get(&port)?;
        let listener = match sni_host(sni) {
            Some(host) => matching_listener(listeners, &host)?,
            None => listeners.iter().find(|l| l.hostname == ANY)?,
        };
        Some(SniListener {
            listener: listener.index,
            name: &listener.name,
        })
    }

    /// Selects a route within `sni_listener` (by pinned listener name) for `host` on a TLS port
    /// (`GW-107`, spec §7.10 "Misdirected request").
    pub fn select_tls(
        &self,
        port: u16,
        sni_listener: &str,
        host: &Host,
        req: &RequestParts,
    ) -> TlsChoice<'_> {
        let Some(listeners) = self.tls_ports.get(&port) else {
            return TlsChoice::NoRoute;
        };
        let Some(listener) = matching_listener(listeners, host) else {
            return TlsChoice::NoRoute;
        };
        if listener.name != sni_listener {
            return TlsChoice::Misdirected;
        }
        TlsChoice::Matched(select_in_listener(listener, host, req))
    }

    /// The listener of `port` that `host` selects and the entry that wins in it. `None`: no
    /// listener of the port matches the host (`404` `no-route`, no `listener` field).
    pub fn select(&self, port: u16, host: &Host, req: &RequestParts) -> Option<Choice<'_>> {
        let listener = matching_listener(self.ports.get(&port)?, host)?;
        Some(select_in_listener(listener, host, req))
    }
}

fn sort_listeners(raw_listeners: &[ListenerView]) -> Vec<Listener> {
    let mut listeners: Vec<(Listener, &str)> = raw_listeners
        .iter()
        .enumerate()
        .map(|(index, l)| (build_listener(index, l), l.name.as_str()))
        .collect();
    listeners.sort_by(|(a, a_name), (b, b_name)| {
        (host::specificity(&a.hostname), *a_name).cmp(&(host::specificity(&b.hostname), *b_name))
    });
    listeners.into_iter().map(|(l, _)| l).collect()
}

fn matching_listener<'t>(listeners: &'t [Listener], host: &Host) -> Option<&'t Listener> {
    listeners.iter().find(|l| host::matches(&l.hostname, host))
}

fn select_in_listener<'t>(listener: &'t Listener, host: &Host, req: &RequestParts) -> Choice<'t> {
    // Rank of a route: the index of its first matching group. One scan of the entries then
    // gives the lowest (rank, position), as one `select_where` for each group did (GW-75).
    let mut matching = listener
        .groups
        .iter()
        .enumerate()
        .filter(|(_, g)| host::matches(&g.hostname, host));
    let hit = matching.next().and_then(|(first_index, first)| {
        let floor = u32::try_from(first_index).ok()?;
        let mut rank = vec![u32::MAX; listener.routes];
        for (g, group) in std::iter::once((first_index, first)).chain(matching) {
            #[cfg(test)]
            count_steps(group.routes.len());
            let Ok(g) = u32::try_from(g) else { continue };
            for &r in &group.routes {
                if let Some(slot) = rank.get_mut(r as usize).filter(|s| **s == u32::MAX) {
                    *slot = g;
                }
            }
        }
        let (route, rule, g) = listener.table.select_ranked(req, &rank, floor)?;
        Some(Hit {
            hostname: &listener.groups.get(g as usize)?.hostname,
            route,
            rule,
        })
    });
    Choice {
        listener: listener.index,
        hit,
    }
}

fn sni_host(raw: Option<&str>) -> Option<Host> {
    let raw = raw?;
    let stripped = raw.strip_suffix('.').unwrap_or(raw);
    if stripped.is_empty() {
        return None;
    }
    let unbracketed = stripped
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(stripped);
    if unbracketed.parse::<IpAddr>().is_ok() {
        return None;
    }
    Some(Host::Name(stripped.to_ascii_lowercase()))
}

fn build_listener(index: usize, l: &ListenerView) -> Listener {
    let table = Table::from_rules(l.routes.iter().map(|r| r.rules.as_slice()));
    let mut by_host: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for (route_idx, r) in l.routes.iter().enumerate() {
        let Ok(idx) = u32::try_from(route_idx) else {
            continue;
        };
        for h in &r.hostnames {
            let routes = by_host.entry(h.clone()).or_default();
            if routes.last() != Some(&idx) {
                routes.push(idx);
            }
        }
    }
    let mut groups: Vec<Group> = by_host
        .into_iter()
        .map(|(hostname, routes)| Group { hostname, routes })
        .collect();
    groups.sort_by(|a, b| {
        (host::specificity(&a.hostname), a.hostname.as_str())
            .cmp(&(host::specificity(&b.hostname), b.hostname.as_str()))
    });
    Listener {
        index,
        name: l.name.clone(),
        hostname: l.hostname.clone(),
        table,
        groups,
        routes: l.routes.len(),
    }
}
