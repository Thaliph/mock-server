//! RED metrics of the proxy (spec §9): requests and their duration per authority, connections
//! and bytes. The `authority` label is bounded per direction and metric by an
//! [`AuthorityBudget`]; the rest is counted under `(other)`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mimic_core::proxy::authority::{AuthorityBudget, status_class};
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::Unit;

use crate::listener::Direction;

/// Authorities kept per direction and metric unless configured otherwise.
pub const DEFAULT_MAX_AUTHORITIES: usize = 50;

pub(crate) const DURATION_BUCKETS: [f64; 13] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];

/// Time spent in the sidecar per exchange, upstream wait excluded: 100 µs to 100 ms.
const OVERHEAD_BUCKETS: [f64; 10] = [
    0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1,
];

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct DirectionLabel {
    direction: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct RequestLabels {
    direction: &'static str,
    protocol: &'static str,
    authority: String,
    status_class: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct DurationLabels {
    direction: &'static str,
    authority: String,
    status_class: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ConnectionLabels {
    direction: &'static str,
    protocol: &'static str,
    authority: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct BytesLabels {
    direction: &'static str,
    protocol: &'static str,
    flow: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct DeliveredLabels {
    protocol: &'static str,
    mesh_tls: &'static str,
}

/// The rows of [`ProxyMetrics::delivered`]: the protocols of an HTTP request.
const DELIVERED_PROTOCOLS: [&str; 2] = ["http1", "h2"];

type Durations = Family<DurationLabels, Histogram, fn() -> Histogram>;

fn new_histogram() -> Histogram {
    Histogram::new(DURATION_BUCKETS)
}

fn new_overhead() -> Histogram {
    Histogram::new(OVERHEAD_BUCKETS)
}

/// The proxy's request, connection and byte counters.
#[derive(Clone)]
pub struct ProxyMetrics {
    requests: Family<RequestLabels, Counter>,
    durations: Durations,
    connections: Family<ConnectionLabels, Counter>,
    bytes: Family<BytesLabels, Counter>,
    /// `mimic_inbound_delivered_total`, by protocol then by mutual TLS of the mesh. All four
    /// series exist from the start, so a 0 is a value and not a missing metric.
    delivered: [[Counter; 2]; 2],
    delivered_family: Family<DeliveredLabels, Counter>,
    /// `mimic_proxy_overhead_seconds`, one histogram per direction (inbound, outbound, gateway),
    /// held here so that an observation looks nothing up and allocates nothing.
    overhead: [Histogram; 3],
    overhead_family: Family<DirectionLabel, Histogram, fn() -> Histogram>,
    /// One budget per (metric, direction); the set restarts empty with the process.
    budgets: Arc<Mutex<BTreeMap<(&'static str, &'static str), AuthorityBudget>>>,
    max_authorities: usize,
}

impl Default for ProxyMetrics {
    fn default() -> ProxyMetrics {
        ProxyMetrics::new(DEFAULT_MAX_AUTHORITIES)
    }
}

impl ProxyMetrics {
    /// Metrics that are not exposed anywhere.
    pub fn new(max_authorities: usize) -> ProxyMetrics {
        let overhead_family = Family::new_with_constructor(new_overhead as fn() -> Histogram);
        let overhead =
            [Direction::Inbound, Direction::Outbound, Direction::Gateway].map(|direction| {
                overhead_family
                    .get_or_create(&DirectionLabel {
                        direction: direction.as_str(),
                    })
                    .clone()
            });
        let delivered_family = Family::<DeliveredLabels, Counter>::default();
        let delivered = DELIVERED_PROTOCOLS.map(|protocol| {
            ["false", "true"].map(|mesh_tls| {
                delivered_family
                    .get_or_create(&DeliveredLabels { protocol, mesh_tls })
                    .clone()
            })
        });
        ProxyMetrics {
            delivered,
            delivered_family,
            overhead,
            overhead_family,
            requests: Family::default(),
            durations: Family::new_with_constructor(new_histogram as fn() -> Histogram),
            connections: Family::default(),
            bytes: Family::default(),
            budgets: Arc::default(),
            max_authorities,
        }
    }

    pub fn register(metrics: &mut Metrics, max_authorities: usize) -> ProxyMetrics {
        let proxy = ProxyMetrics::new(max_authorities);
        proxy.register_existing(metrics);
        proxy
    }

    pub fn register_existing(&self, metrics: &mut Metrics) {
        let registry = metrics.registry_mut();
        registry.register(
            "http_requests",
            "HTTP requests relayed, by status class of the response",
            self.requests.clone(),
        );
        registry.register_with_unit(
            "http_request_duration",
            "Time from the request to the response head",
            Unit::Seconds,
            self.durations.clone(),
        );
        registry.register(
            "proxy_connections",
            "Connections handled by the proxy, by detected protocol",
            self.connections.clone(),
        );
        registry.register(
            "proxy_bytes",
            "Bytes relayed (body bytes for HTTP)",
            self.bytes.clone(),
        );
        registry.register(
            "inbound_delivered",
            "Inbound HTTP requests written to the connection of the app",
            self.delivered_family.clone(),
        );
        registry.register_with_unit(
            "proxy_overhead",
            "Time spent in the sidecar per HTTP exchange, upstream wait excluded",
            Unit::Seconds,
            self.overhead_family.clone(),
        );
    }

    /// The label to use for `authority` in `metric`, within the budget.
    fn label(&self, metric: &'static str, direction: Direction, authority: &str) -> String {
        let mut budgets = self
            .budgets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        budgets
            .entry((metric, direction.as_str()))
            .or_insert_with(|| AuthorityBudget::new(self.max_authorities))
            .label(authority)
    }

    /// One HTTP request answered (or failed, `status` `None`) after `head` time.
    pub(crate) fn request(
        &self,
        direction: Direction,
        protocol: &'static str,
        authority: &str,
        status: Option<u16>,
        head: Duration,
    ) {
        let class = status.map_or("none", status_class);
        self.requests
            .get_or_create(&RequestLabels {
                direction: direction.as_str(),
                protocol,
                authority: self.label("requests", direction, authority),
                status_class: class,
            })
            .inc();
        self.durations
            .get_or_create(&DurationLabels {
                direction: direction.as_str(),
                authority: self.label("duration", direction, authority),
                status_class: class,
            })
            .observe(head.as_secs_f64());
    }

    /// The sidecar's own time for one exchange answered with a response head (spec §9).
    pub(crate) fn overhead(&self, direction: Direction, spent: Duration) {
        self.overhead[direction.index()].observe(spent.as_secs_f64());
    }

    /// The histogram of `direction`, for a relay that observes it without the whole registry.
    pub(crate) fn overhead_histogram(&self, direction: Direction) -> Histogram {
        self.overhead[direction.index()].clone()
    }

    /// The counter of the inbound requests written to the app (spec §9 "Attempt, delivery and
    /// status"), for `protocol` `h2` or HTTP/1.
    pub(crate) fn delivered(&self, h2: bool, mesh_tls: bool) -> &Counter {
        &self.delivered[usize::from(h2)][usize::from(mesh_tls)]
    }

    /// One HTTP request that never got a response head (`status_class="none"`) and that is
    /// not timed: the duration histogram only observes exchanges with a response head.
    pub(crate) fn request_unobserved(
        &self,
        direction: Direction,
        protocol: &'static str,
        authority: &str,
    ) {
        self.requests
            .get_or_create(&RequestLabels {
                direction: direction.as_str(),
                protocol,
                authority: self.label("requests", direction, authority),
                status_class: "none",
            })
            .inc();
    }

    pub(crate) fn connection(&self, direction: Direction, protocol: &'static str, authority: &str) {
        self.connections
            .get_or_create(&ConnectionLabels {
                direction: direction.as_str(),
                protocol,
                authority: self.label("connections", direction, authority),
            })
            .inc();
    }

    pub(crate) fn bytes(
        &self,
        direction: Direction,
        protocol: &'static str,
        to_upstream: u64,
        to_client: u64,
    ) {
        for (flow, n) in [("to_upstream", to_upstream), ("to_client", to_client)] {
            self.bytes
                .get_or_create(&BytesLabels {
                    direction: direction.as_str(),
                    protocol,
                    flow,
                })
                .inc_by(n);
        }
    }
}
