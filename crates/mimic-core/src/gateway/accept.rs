//! Acceptance of a GatewayClass, a Gateway and its listeners (spec §7.10 "Acceptance"). A
//! refusal is a condition, not an error. No message holds a listener hostname or an annotation
//! value: only field paths, annotation keys, protocols, class and listener names.

use std::collections::BTreeSet;

use super::host;
use super::input::{Gateway, GatewayClass, Infrastructure, Listener, ListenerTls, RouteKind};
use super::{
    ADMIN_PORT, DEFAULT_REPLICAS, MAX_CERTIFICATES, MAX_LISTENERS, MAX_NAME, REPLICAS_ANNOTATION,
    Settings,
};
use crate::condition::{Condition, bounded};
use crate::mesh::input::GATEWAY_GROUP;

/// The acceptance of one listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerAcceptance {
    pub name: String,
    pub port: u16,
    pub protocol: String,
    pub accepted: Condition,
    pub resolved_refs: Condition,
    pub conflicted: Condition,
    /// `OverlappingTLSConfig: True` when this served `HTTPS` listener overlaps another on its port.
    pub overlapping_tls: Option<Condition>,
    /// Whether this listener is served (`Accepted: True` and `certificateRefs` valid).
    pub served: bool,
    /// Empty or `[HTTPRoute]`.
    pub supported_kinds: Vec<RouteKind>,
    /// 0 until #457.
    pub attached_routes: u32,
}

/// The acceptance of a Gateway: its `Accepted` condition, every listener's, and its replicas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acceptance {
    pub accepted: Condition,
    /// One per `spec.listeners` entry, in order, also when the Gateway is refused.
    pub listeners: Vec<ListenerAcceptance>,
    pub replicas: u32,
}

impl Acceptance {
    pub fn is_accepted(&self) -> bool {
        self.accepted.ok
    }

    /// The distinct ports of the accepted listeners, ascending; empty when refused.
    pub fn ports(&self) -> Vec<u16> {
        if !self.is_accepted() {
            return vec![];
        }
        let ports: BTreeSet<u16> = self
            .listeners
            .iter()
            .filter(|l| l.served)
            .map(|l| l.port)
            .collect();
        ports.into_iter().collect()
    }
}

/// The `Accepted` condition of a mimic GatewayClass.
pub fn class(class: &GatewayClass) -> Condition {
    if class.name.chars().count() > MAX_NAME {
        // Its name is a label value of every generated object.
        return Condition::refused("Unsupported", "name longer than 63 characters".into());
    }
    if class.has_parameters_ref {
        return Condition::refused("InvalidParameters", "parametersRef is not supported".into());
    }
    Condition::ok("Accepted")
}

/// The acceptance of `gw`, of class `class`: the first case of §7.10 that applies.
pub fn gateway(gw: &Gateway, class: &GatewayClass, settings: &Settings) -> Acceptance {
    let https_enabled = settings.https_enabled;
    let mut listeners: Vec<ListenerAcceptance> = gw
        .listeners
        .iter()
        .enumerate()
        .map(|(i, l)| listener(i, l, &gw.namespace, https_enabled))
        .collect();
    if https_enabled {
        apply_https_cross_listener_rules(gw, &mut listeners);
    }
    let replicas = replicas(&gw.infrastructure, settings.max_replicas);
    // A Gateway outside the listed namespaces is not served at all (no status, §7.10): the
    // reconciler never asks for its acceptance.
    let accepted = if !self::class(class).ok {
        Condition::refused(
            "InvalidParameters",
            bounded(&format!("GatewayClass {} is not accepted", class.name)),
        )
    } else if let Some(path) = first_unsupported(gw) {
        Condition::refused("UnsupportedValue", bounded(&format!("unsupported: {path}")))
    } else if gw.has_addresses {
        Condition::refused(
            "UnsupportedAddress",
            "spec.addresses is not supported".into(),
        )
    } else if let Some(message) = invalid_parameters(&gw.infrastructure, settings.max_replicas) {
        Condition::refused("InvalidParameters", message)
    } else {
        let refused: Vec<&str> = listeners
            .iter()
            .filter(|l| !l.served)
            .map(|l| l.name.as_str())
            .collect();
        if refused.len() == listeners.len() {
            Condition::refused("ListenersNotValid", "no valid listener".into())
        } else if refused.is_empty() {
            Condition::ok("Accepted")
        } else {
            Condition {
                ok: true,
                reason: "ListenersNotValid".into(),
                message: bounded(&format!("listeners not valid: {}", refused.join(", "))),
            }
        }
    };
    Acceptance {
        accepted,
        listeners,
        replicas: replicas.unwrap_or(DEFAULT_REPLICAS.min(settings.max_replicas)),
    }
}

/// Case 2: the first field the gateway cannot serve, in document order.
fn first_unsupported(gw: &Gateway) -> Option<String> {
    if gw.name.chars().count() > MAX_NAME {
        return Some("name longer than 63 characters".into());
    }
    if gw.oversize {
        return Some("gateway larger than 64 KiB".into());
    }
    let mut paths: Vec<String> = gw.unknown_fields.clone();
    if gw.has_tls {
        paths.push("spec.tls".into());
    }
    if gw
        .allowed_listeners_from
        .as_deref()
        .is_some_and(|f| f != "None")
    {
        paths.push("spec.allowedListeners.namespaces.from".into());
    }
    if gw.infrastructure.has_labels {
        paths.push("spec.infrastructure.labels".into());
    }
    paths.extend(
        gw.infrastructure
            .annotation_keys
            .iter()
            .filter(|k| *k != REPLICAS_ANNOTATION)
            .map(|k| format!("spec.infrastructure.annotations[{k}]")),
    );
    if gw.listeners.len() > MAX_LISTENERS {
        paths.push("spec.listeners".into());
    }
    first_in_order(paths)
}

/// Case 4: `parametersRef`, or a replicas value out of range. The annotation comes first in
/// document order.
fn invalid_parameters(infrastructure: &Infrastructure, max: u32) -> Option<String> {
    if infrastructure.replicas.is_some() && replicas(infrastructure, max).is_none() {
        return Some(format!(
            "spec.infrastructure.annotations[{REPLICAS_ANNOTATION}] must be 1 to {max}"
        ));
    }
    infrastructure
        .has_parameters_ref
        .then(|| "spec.infrastructure.parametersRef is not supported".into())
}

/// The replicas annotation when it is a decimal integer from 1 to `max`, without sign or
/// leading zero.
fn replicas(infrastructure: &Infrastructure, max: u32) -> Option<u32> {
    let value = infrastructure.replicas.as_deref()?;
    // Checked before the parse: `u32::from_str` takes `+3` and `03`.
    let digits = value.len() <= 3
        && value.starts_with(|c: char| ('1'..='9').contains(&c))
        && value.bytes().all(|b| b.is_ascii_digit());
    if !digits {
        return None;
    }
    value.parse::<u32>().ok().filter(|n| *n <= max)
}

fn listener(i: usize, l: &Listener, gw_namespace: &str, https_enabled: bool) -> ListenerAcceptance {
    let protocol_ok = l.protocol == "HTTP" || (https_enabled && l.protocol == "HTTPS");
    let accepted = if !protocol_ok {
        Condition::refused(
            "UnsupportedProtocol",
            bounded(&format!("protocol {} is not supported", l.protocol)),
        )
    } else if l.port == ADMIN_PORT {
        Condition::refused(
            "PortUnavailable",
            format!("port {ADMIN_PORT} is the gateway admin port"),
        )
    } else if let Some(cond) = listener_acceptance_error(i, l, https_enabled) {
        cond
    } else {
        Condition::ok("Accepted")
    };
    let http_route = RouteKind {
        group: GATEWAY_GROUP.into(),
        kind: "HTTPRoute".into(),
    };
    let (supported_kinds, kind_refs) = match l.kinds.as_deref() {
        // The Gateway API reads an empty list as unset.
        None | Some([]) => (vec![http_route], Condition::ok("ResolvedRefs")),
        Some(kinds) => {
            let supported = if kinds.contains(&http_route) {
                vec![http_route.clone()]
            } else {
                vec![]
            };
            let refs = if kinds.iter().all(|k| *k == http_route) {
                Condition::ok("ResolvedRefs")
            } else {
                Condition::refused("InvalidRouteKinds", "only HTTPRoute is supported".into())
            };
            (supported, refs)
        }
    };
    let (resolved_refs, refs_ok) = if https_enabled && l.protocol == "HTTPS" {
        match certificate_ref_error(l.tls.as_ref(), gw_namespace) {
            Some(err) => (err, false),
            None => (kind_refs, true),
        }
    } else {
        (kind_refs, true)
    };
    let served = accepted.ok && refs_ok;
    ListenerAcceptance {
        name: l.name.clone(),
        port: l.port,
        protocol: l.protocol.clone(),
        accepted,
        resolved_refs,
        conflicted: Condition {
            ok: false,
            reason: "NoConflicts".into(),
            message: String::new(),
        },
        overlapping_tls: None,
        served,
        supported_kinds,
        attached_routes: 0,
    }
}

/// Checks listener fields in §7.10 order: base listener rules, then HTTPS rules 1–3.
fn listener_acceptance_error(i: usize, l: &Listener, https_enabled: bool) -> Option<Condition> {
    let tls_prefix = format!("spec.listeners[{i}].tls.");
    let mut base_paths = Vec::new();
    let mut tls_paths = Vec::new();
    for path in &l.unknown_fields {
        if https_enabled && l.protocol == "HTTPS" && path.starts_with(&tls_prefix) {
            tls_paths.push(path.clone());
        } else {
            base_paths.push(path.clone());
        }
    }
    if l.allowed_from
        .as_deref()
        .is_some_and(|f| f != "Same" && f != "All")
    {
        base_paths.push(format!("spec.listeners[{i}].allowedRoutes.namespaces.from"));
    }
    if l.port == 0 {
        base_paths.push(format!("spec.listeners[{i}].port"));
    }
    if https_enabled && l.protocol == "HTTP" && l.tls.is_some() {
        base_paths.push(format!("spec.listeners[{i}].tls"));
    }
    if let Some(path) = first_in_order(base_paths) {
        return Some(Condition::refused(
            "UnsupportedValue",
            bounded(&format!("unsupported: {path}")),
        ));
    }
    if https_enabled && l.protocol == "HTTPS" {
        if let Some(mode) = l.tls.as_ref().and_then(|t| t.mode.as_deref())
            && mode != "Terminate"
        {
            let message = if mode == "Passthrough" {
                "tls mode Passthrough is not supported".into()
            } else {
                format!("unsupported: spec.listeners[{i}].tls.mode")
            };
            return Some(Condition::refused("UnsupportedValue", message));
        }
        if l.tls.as_ref().is_some_and(|t| !t.option_keys.is_empty()) {
            tls_paths.push(format!("spec.listeners[{i}].tls.options"));
        }
        if let Some(path) = first_in_order(tls_paths) {
            return Some(Condition::refused(
                "UnsupportedValue",
                bounded(&format!("unsupported: {path}")),
            ));
        }
    }
    None
}

/// HTTPS rule 5: checks `tls.certificateRefs` entries in order.
fn certificate_ref_error(tls: Option<&ListenerTls>, gw_namespace: &str) -> Option<Condition> {
    let refs = tls
        .and_then(|t| t.certificate_refs.as_deref())
        .unwrap_or(&[]);
    if refs.is_empty() {
        return Some(Condition::refused(
            "InvalidCertificateRef",
            "no certificateRefs".into(),
        ));
    }
    for (j, r) in refs.iter().enumerate() {
        if !(r.group.is_empty() && r.kind == "Secret") {
            return Some(Condition::refused(
                "InvalidCertificateRef",
                format!("certificateRefs[{j}] is not a core Secret"),
            ));
        }
        if r.namespace.as_deref().is_some_and(|ns| ns != gw_namespace) {
            return Some(Condition::refused(
                "RefNotPermitted",
                format!("certificateRefs[{j}] names another namespace"),
            ));
        }
        if r.name.is_empty() || r.name.starts_with("*.") || !host::valid(&r.name) {
            return Some(Condition::refused(
                "InvalidCertificateRef",
                format!("certificateRefs[{j}] name is not valid"),
            ));
        }
    }
    None
}

/// HTTPS rules 4 (`ProtocolConflict`), 6 (16-Secret bound), and `OverlappingTLSConfig`.
fn apply_https_cross_listener_rules(gw: &Gateway, listeners: &mut [ListenerAcceptance]) {
    let mut http_ports = BTreeSet::new();
    let mut https_ports = BTreeSet::new();
    for l in listeners.iter() {
        if l.port == 0 || l.port == ADMIN_PORT {
            continue;
        }
        match l.protocol.as_str() {
            "HTTP" => {
                http_ports.insert(l.port);
            }
            "HTTPS" => {
                https_ports.insert(l.port);
            }
            _ => {}
        }
    }
    for l in listeners.iter_mut() {
        if (l.protocol == "HTTP" || l.protocol == "HTTPS")
            && http_ports.contains(&l.port)
            && https_ports.contains(&l.port)
        {
            let msg = format!("port {} has HTTP and HTTPS listeners", l.port);
            l.conflicted = Condition {
                ok: true,
                reason: "ProtocolConflict".into(),
                message: msg.clone(),
            };
            l.accepted = Condition::refused("PortUnavailable", msg);
            l.served = false;
        }
    }

    let mut seen_secrets: BTreeSet<&str> = BTreeSet::new();
    for (i, l) in listeners.iter_mut().enumerate() {
        if l.protocol != "HTTPS" || !l.served {
            continue;
        }
        let refs = gw.listeners[i]
            .tls
            .as_ref()
            .and_then(|t| t.certificate_refs.as_deref())
            .unwrap_or(&[]);
        let new_count = refs
            .iter()
            .map(|r| r.name.as_str())
            .collect::<BTreeSet<_>>()
            .difference(&seen_secrets)
            .count();
        if seen_secrets.len() + new_count > MAX_CERTIFICATES {
            l.accepted = Condition::refused(
                "UnsupportedValue",
                "more than 16 certificate Secrets in the Gateway".into(),
            );
            l.served = false;
        } else {
            for r in refs {
                seen_secrets.insert(r.name.as_str());
            }
        }
    }

    let served_https: Vec<(usize, u16, Option<&str>)> = listeners
        .iter()
        .enumerate()
        .filter(|(_, l)| l.protocol == "HTTPS" && l.served)
        .map(|(i, l)| (i, l.port, gw.listeners[i].hostname.as_deref()))
        .collect();
    for &(i, port, host_i) in &served_https {
        if let Some((j, _, _)) = served_https
            .iter()
            .find(|&&(j, p, host_j)| j != i && p == port && hostnames_overlap(host_i, host_j))
        {
            listeners[i].overlapping_tls = Some(Condition {
                ok: true,
                reason: "OverlappingHostnames".into(),
                message: bounded(&format!(
                    "hostname overlaps listener {}",
                    gw.listeners[*j].name
                )),
            });
        }
    }
}

fn hostnames_overlap(a: Option<&str>, b: Option<&str>) -> bool {
    match (a.filter(|s| !s.is_empty()), b.filter(|s| !s.is_empty())) {
        (None, _) | (_, None) => true,
        (Some(ha), Some(hb)) => !host::effective(Some(ha), &[hb.to_string()]).is_empty(),
    }
}

/// One step of a field path: `[n]` is an index, a `.`-separated name or `[key]` a key.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Segment<'a> {
    Index(usize),
    Key(&'a str),
}

/// The segments of `spec.listeners[1].filters` or `spec.infrastructure.annotations[a/b]`, so
/// that paths compare in document order (the converter walks sorted keys).
fn order(path: &str) -> Vec<Segment<'_>> {
    let mut out = vec![];
    let mut rest = path;
    while !rest.is_empty() {
        if let Some(inner) = rest.strip_prefix('[') {
            let end = inner.find(']').unwrap_or(inner.len());
            let key = &inner[..end];
            out.push(match key.parse::<usize>() {
                Ok(n) => Segment::Index(n),
                Err(_) => Segment::Key(key),
            });
            rest = inner.get(end + 1..).unwrap_or("");
        } else {
            let end = rest.find(['.', '[']).unwrap_or(rest.len());
            if end > 0 {
                out.push(Segment::Key(&rest[..end]));
            }
            rest = &rest[end..];
        }
        rest = rest.strip_prefix('.').unwrap_or(rest);
    }
    out
}

fn first_in_order(paths: Vec<String>) -> Option<String> {
    paths.into_iter().min_by(|a, b| order(a).cmp(&order(b)))
}
