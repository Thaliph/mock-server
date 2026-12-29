//! The mesh metrics of the sidecar (spec §7.9 "Load balancing"): requests, their durations and
//! the per-pod series, bounded by `MIMIC_METRICS_MAX_ENDPOINTS` and evicted 5 minutes after an
//! endpoint left the view.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::{Registry, Unit};

use mimic_core::mesh::reason::Reason;
use mimic_core::mesh::retry::Outcome;

use crate::red::DURATION_BUCKETS;

/// The series of an endpoint that left the view stay this long.
pub(crate) const EVICT_AFTER: Duration = Duration::from_secs(5 * 60);

/// The `backend` of a `no-route` or `no-backend` answer, and of an `invalid-backend` one.
pub(crate) const NO_BACKEND: &str = "none";
pub(crate) const INVALID_BACKEND: &str = "invalid";
/// The rule answered with a redirect (§7.10 "Redirects").
pub(crate) const REDIRECT_BACKEND: &str = "redirect";

/// The label of the endpoints past `MIMIC_METRICS_MAX_ENDPOINTS`, and of the routes past
/// [`MAX_ROUTES`].
const OTHER: &str = "other";

/// How many distinct routes have a `route` label of their own (spec §7.9 "Metrics").
const MAX_ROUTES: usize = 256;

/// Every `result` of a try and `reason` of a retry or a skipped one, to remove the series of a
/// backend that left the view.
const RESULTS: [Outcome; 7] = [
    Outcome::Ok,
    Outcome::ConnectFailed,
    Outcome::RefusedStream,
    Outcome::Reset,
    Outcome::Overloaded,
    Outcome::QueueTimeout,
    Outcome::AppRefused,
];
/// Every `result` of a copy sent to a mirror (spec §7.9 "Mirrors").
const MIRRORED: [&str; 4] = ["sent", "error", "skipped_body", "skipped_limit"];
const SKIPS: [&str; 3] = ["exhausted", "method", "buffer"];
/// Every `reason` of an ejection (spec §7.9 "Outlier detection").
const EJECTIONS: [&str; 2] = ["consecutive_failures", "consecutive_5xx"];
/// Every `cause` of a circuit breaker refusal (spec §7.9 "Circuit breaker", #1005).
const BREAKER_CAUSES: [&str; 2] = ["max_requests", "all_ejected"];
/// Every `cause` of an outlier restoration (spec §7.9 "Outlier detection", #1005).
const RESTORATION_CAUSES: [&str; 2] = ["elapsed", "max_percent"];
/// Every `kind` of a fault (spec §7.9 "Fault injection").
pub(crate) const FAULT_KINDS: [&str; 2] = ["abort", "delay"];

/// Every `status_class` value, to remove the series of an evicted endpoint.
const CLASSES: [&str; 6] = ["1xx", "2xx", "3xx", "4xx", "5xx", "none"];

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct RequestLabels {
    service: String,
    route: String,
    backend: String,
    status_class: &'static str,
    reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct DurationLabels {
    service: String,
    backend: String,
    status_class: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct EndpointLabels {
    backend: String,
    endpoint: String,
    status_class: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct InFlightLabels {
    backend: String,
    endpoint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct BackendLabels {
    backend: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ServiceLabels {
    service: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct CauseLabels {
    backend: String,
    cause: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ResultLabels {
    backend: String,
    result: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct FaultLabels {
    service: String,
    kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ReasonLabels {
    backend: String,
    reason: &'static str,
}

type Durations = Family<DurationLabels, Histogram, fn() -> Histogram>;

fn new_histogram() -> Histogram {
    Histogram::new(DURATION_BUCKETS)
}

struct Slot {
    label: Arc<str>,
    /// When the endpoint left the view; `None` while it is in it.
    left: Option<Instant>,
}

/// What a backend (Service port) has made series of, to remove them when it leaves.
#[derive(Default)]
struct Series {
    /// `<namespace>/<name>` of the backend's Service, carried explicitly for fault eviction.
    service: Option<String>,
    /// (`service`, `route`, `status_class`, `reason`) of the `mimic_mesh_requests_total` series.
    requests: BTreeSet<(String, String, &'static str, &'static str)>,
    /// When the backend left the view; `None` while it is in it.
    left: Option<Instant>,
}

/// The series of a route that has a `route` label of its own, to remove them when it has left
/// the view.
struct RouteSlot {
    /// The route's name, or `other`.
    label: String,
    /// When the route left the view; `None` while it is in it.
    left: Option<Instant>,
    /// (`service`, `backend`, `status_class`, `reason`) of its `mimic_mesh_requests_total` series.
    series: BTreeSet<RouteSeries>,
}

type RouteSeries = (String, String, &'static str, &'static str);

#[derive(Default)]
struct RouteSlots {
    /// By route name, `<namespace>/<name>`.
    map: BTreeMap<String, RouteSlot>,
    /// Slots with a label of their own.
    labelled: usize,
    /// The series counted under `other`, removed with the last route that had that label.
    other: BTreeSet<RouteSeries>,
}

#[derive(Default)]
struct Slots {
    map: BTreeMap<(String, SocketAddr), Slot>,
    /// Slots with a label of their own.
    labelled: usize,
}

pub(crate) struct MeshMetrics {
    requests: Family<RequestLabels, Counter>,
    durations: Durations,
    endpoint_requests: Family<EndpointLabels, Counter>,
    in_flight: Family<InFlightLabels, Gauge>,
    reconnects: Family<BackendLabels, Counter>,
    fallbacks: Family<BackendLabels, Counter>,
    budget_exhausted: Family<BackendLabels, Counter>,
    attempts: Family<ResultLabels, Counter>,
    retries: Family<ReasonLabels, Counter>,
    skipped: Family<ReasonLabels, Counter>,
    mirrored: Family<ResultLabels, Counter>,
    /// Ejections by backend and reason; a series exists from its first count.
    ejections: Family<ReasonLabels, Counter>,
    /// Endpoints ejected now, per backend of the view.
    ejected: Family<BackendLabels, Gauge>,
    /// Configured `circuitBreaker.maxRequests` per caller pod and Service (#1005).
    breaker_max_requests: Family<ServiceLabels, Gauge>,
    /// Circuit breaker slots currently held per caller pod and Service (#1005).
    breaker_active_slots: Family<ServiceLabels, Gauge>,
    /// Active circuit breaker slots held past the response head while streaming (#1005).
    breaker_streaming_slots: Family<ServiceLabels, Gauge>,
    /// Requests refused with `breaker-open` per backend and cause (#1005).
    breaker_refusals: Family<CauseLabels, Counter>,
    /// Endpoints restored from outlier ejection per backend and cause (#1005).
    outlier_restorations: Family<CauseLabels, Counter>,
    /// Faults injected by the Service whose policy injected them and kind; a series exists
    /// from its first count.
    faults: Family<FaultLabels, Counter>,
    /// `x-mimic-*` fields removed from app responses by the inbound side (spec §4.1).
    /// Without labels, and made by the first removal: nothing of the mesh shows until then
    /// (MSH-51).
    stripped: Family<Vec<(String, String)>, Counter>,
    /// Same as `stripped`: inbound connections closed on a response the codec cannot frame.
    unframed: Family<Vec<(String, String)>, Counter>,
    /// Same as `stripped`: inbound connections answered `503` `connect-failed`.
    inbound_refusals: Family<Vec<(String, String)>, Counter>,
    slots: Mutex<Slots>,
    routes: Mutex<RouteSlots>,
    /// Services tracked for breaker gauges, with the instant each left the view (#1005).
    breaker_services: Mutex<BTreeMap<String, Option<Instant>>>,
    /// By backend label.
    series: RwLock<BTreeMap<String, Series>>,
    max_labels: usize,
}

impl MeshMetrics {
    pub(crate) fn new(max_labels: usize) -> MeshMetrics {
        MeshMetrics {
            requests: Family::default(),
            durations: Family::new_with_constructor(new_histogram as fn() -> Histogram),
            endpoint_requests: Family::default(),
            in_flight: Family::default(),
            reconnects: Family::default(),
            fallbacks: Family::default(),
            budget_exhausted: Family::default(),
            attempts: Family::default(),
            retries: Family::default(),
            skipped: Family::default(),
            mirrored: Family::default(),
            ejections: Family::default(),
            ejected: Family::default(),
            breaker_max_requests: Family::default(),
            breaker_active_slots: Family::default(),
            breaker_streaming_slots: Family::default(),
            breaker_refusals: Family::default(),
            outlier_restorations: Family::default(),
            faults: Family::default(),
            stripped: Family::default(),
            unframed: Family::default(),
            inbound_refusals: Family::default(),
            slots: Mutex::new(Slots::default()),
            routes: Mutex::new(RouteSlots::default()),
            breaker_services: Mutex::new(BTreeMap::new()),
            series: RwLock::new(BTreeMap::new()),
            max_labels,
        }
    }

    pub(crate) fn register(&self, registry: &mut Registry) {
        registry.register(
            "mesh_requests",
            "Requests routed by the mesh, by Service, backend, status class and reason",
            self.requests.clone(),
        );
        registry.register_with_unit(
            "mesh_request_duration",
            "Time from the request to the response head of a mesh-routed request",
            Unit::Seconds,
            self.durations.clone(),
        );
        registry.register(
            "mesh_endpoint_requests",
            "Requests sent to each endpoint, by status class",
            self.endpoint_requests.clone(),
        );
        registry.register(
            "mesh_endpoint_in_flight",
            "Requests in flight to each endpoint",
            self.in_flight.clone(),
        );
        registry.register(
            "mesh_fallbacks",
            "Requests sent to the original destination instead of a pod",
            self.fallbacks.clone(),
        );
        registry.register(
            "mesh_retry_budget_exhausted",
            "Retries refused by the retry budget of the Service, by backend",
            self.budget_exhausted.clone(),
        );
        registry.register(
            "mesh_attempts",
            "Tries of mesh-routed requests, to a pod or to the original destination, by result",
            self.attempts.clone(),
        );
        registry.register(
            "mesh_retries",
            "Tries after the first of a mesh-routed request, by the reason of the retry",
            self.retries.clone(),
        );
        registry.register(
            "mesh_retries_skipped",
            "Failures of a retried kind that were not retried, by reason",
            self.skipped.clone(),
        );
        registry.register(
            "mesh_mirrored",
            "Copies of routed requests for the mirrors of the rule, by mirror Service port and result",
            self.mirrored.clone(),
        );
        registry.register(
            "mesh_ejections",
            "Endpoints ejected by outlier detection, by backend and reason",
            self.ejections.clone(),
        );
        registry.register(
            "mesh_ejected_endpoints",
            "Endpoints ejected now by outlier detection, by backend",
            self.ejected.clone(),
        );
        registry.register(
            "mesh_breaker_max_requests",
            "Configured circuitBreaker.maxRequests for this caller pod and Service",
            self.breaker_max_requests.clone(),
        );
        registry.register(
            "mesh_breaker_active_slots",
            "Circuit breaker slots currently held by this caller pod for the Service",
            self.breaker_active_slots.clone(),
        );
        registry.register(
            "mesh_breaker_streaming_slots",
            "Active circuit breaker slots held past the response head while streaming",
            self.breaker_streaming_slots.clone(),
        );
        registry.register(
            "mesh_breaker_refusals",
            "Requests refused with breaker-open by this caller pod, by backend and cause",
            self.breaker_refusals.clone(),
        );
        registry.register(
            "mesh_outlier_restorations",
            "Endpoints restored from outlier ejection by this caller pod, by backend and cause",
            self.outlier_restorations.clone(),
        );
        registry.register(
            "mesh_faults",
            "Faults injected into mesh-routed requests, by the Service whose policy injected them and kind",
            self.faults.clone(),
        );
        registry.register(
            "mesh_reconnects",
            "Requests sent again on a new connection because nothing of them was written",
            self.reconnects.clone(),
        );
        registry.register(
            "mesh_stripped_headers",
            "x-mimic-* fields removed from the responses of the app",
            self.stripped.clone(),
        );
        registry.register(
            "mesh_unframed_closes",
            "Inbound connections closed on a response of the app the codec cannot frame",
            self.unframed.clone(),
        );
        registry.register(
            "mesh_inbound_refusals",
            "Inbound connections answered 503 connect-failed because the app refused the connection",
            self.inbound_refusals.clone(),
        );
    }

    /// An inbound connection answered `503` `connect-failed` (spec §4.1).
    pub(crate) fn inbound_refusal(&self) {
        self.inbound_refusals.get_or_create(&Vec::new()).inc();
    }

    /// An inbound connection closed on a response the codec cannot frame.
    pub(crate) fn unframed_close(&self) {
        self.unframed.get_or_create(&Vec::new()).inc();
    }

    /// `n` fields removed from the response of the app.
    pub(crate) fn stripped(&self, n: usize) {
        self.stripped.get_or_create(&Vec::new()).inc_by(n as u64);
    }

    /// A request sent to the original destination instead of a pod.
    pub(crate) fn fallback(&self, backend: &str) {
        self.track_with(backend, None, None, || {
            self.fallbacks
                .get_or_create(&BackendLabels {
                    backend: backend.to_string(),
                })
                .inc();
        });
    }

    /// A retry the budget refused.
    pub(crate) fn budget_exhausted(&self, backend: &str) {
        self.track_with(backend, None, None, || {
            self.budget_exhausted
                .get_or_create(&BackendLabels {
                    backend: backend.to_string(),
                })
                .inc();
        });
    }

    /// One try of a request ended with `outcome`.
    pub(crate) fn attempt(&self, backend: &str, outcome: Outcome) {
        self.track_with(backend, None, None, || {
            self.attempts
                .get_or_create(&ResultLabels {
                    backend: backend.to_string(),
                    result: outcome.label(),
                })
                .inc();
        });
    }

    /// A try after the first, because the one before ended with `outcome`.
    pub(crate) fn retry(&self, backend: &str, outcome: Outcome) {
        self.track_with(backend, None, None, || {
            self.retries
                .get_or_create(&ReasonLabels {
                    backend: backend.to_string(),
                    reason: outcome.label(),
                })
                .inc();
        });
    }

    /// A failure of a retried kind that was not retried (`reason`: `Skip::label` or
    /// `exhausted`).
    pub(crate) fn skipped(&self, backend: &str, reason: &'static str) {
        self.track_with(backend, None, None, || {
            self.skipped
                .get_or_create(&ReasonLabels {
                    backend: backend.to_string(),
                    reason,
                })
                .inc();
        });
    }

    /// A copy of a request for a mirror of `backend` ended with `result` (one of [`MIRRORED`]).
    pub(crate) fn mirrored(&self, backend: &str, result: &'static str) {
        self.track_with(backend, None, None, || {
            self.mirrored
                .get_or_create(&ResultLabels {
                    backend: backend.to_string(),
                    result,
                })
                .inc();
        });
    }

    /// An endpoint of `backend` was ejected for `reason`.
    pub(crate) fn ejection(&self, backend: &str, reason: &'static str) {
        self.track_with(backend, None, None, || {
            self.ejections
                .get_or_create(&ReasonLabels {
                    backend: backend.to_string(),
                    reason,
                })
                .inc();
        });
    }

    /// A fault of `kind` (one of [`FAULT_KINDS`]) of the policy of `service` was injected for
    /// `backend`. Its series goes with the last port of `service` (`evict_backends`).
    pub(crate) fn fault(&self, service: &str, backend: &str, kind: &'static str) {
        debug_assert!(FAULT_KINDS.contains(&kind), "{kind}");
        self.track_with(backend, Some(service), None, || {
            self.faults
                .get_or_create(&FaultLabels {
                    service: service.to_string(),
                    kind,
                })
                .inc();
        });
    }

    /// `n` endpoints of `backend` are ejected now.
    pub(crate) fn ejected_endpoints(&self, backend: &str, n: usize) {
        self.track_with(backend, None, None, || {
            self.ejected
                .get_or_create(&BackendLabels {
                    backend: backend.to_string(),
                })
                .set(i64::try_from(n).unwrap_or(i64::MAX));
        });
    }

    /// Registers a Service's breaker gauges when it enters the view and returns lock-free handles
    /// for the request hot path (#1005).
    pub(crate) fn breaker_service_seen(
        &self,
        service: &str,
        max_requests: u32,
    ) -> (Gauge, Gauge, Gauge) {
        let mut services = self
            .breaker_services
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        services.insert(service.to_string(), None);
        let labels = ServiceLabels {
            service: service.to_string(),
        };
        let max_g = self.breaker_max_requests.get_or_create(&labels).clone();
        max_g.set(i64::from(max_requests));
        let active_g = self.breaker_active_slots.get_or_create(&labels).clone();
        let streaming_g = self.breaker_streaming_slots.get_or_create(&labels).clone();
        (max_g, active_g, streaming_g)
    }

    /// Marks an existing Service's breaker gauges as active in the current view (#1005).
    pub(crate) fn breaker_service_active(&self, service: &str) {
        let mut services = self
            .breaker_services
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        services.insert(service.to_string(), None);
    }

    /// Updates which Services are in the current view so departed breaker gauges evict after 5m.
    pub(crate) fn services_in_view(&self, names: &BTreeSet<&str>, now: Instant) {
        let mut services = self
            .breaker_services
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for (name, left) in &mut *services {
            if names.contains(name.as_str()) {
                *left = None;
            } else {
                left.get_or_insert(now);
            }
        }
    }

    /// A request refused with `breaker-open` for `backend` and `cause` (#1005).
    pub(crate) fn breaker_refusal(&self, backend: &str, cause: &'static str) {
        debug_assert!(BREAKER_CAUSES.contains(&cause), "{cause}");
        self.track_with(backend, None, None, || {
            self.breaker_refusals
                .get_or_create(&CauseLabels {
                    backend: backend.to_string(),
                    cause,
                })
                .inc();
        });
    }

    /// An endpoint of `backend` restored from outlier ejection for `cause` (#1005).
    pub(crate) fn restoration(&self, backend: &str, cause: &'static str) {
        debug_assert!(RESTORATION_CAUSES.contains(&cause), "{cause}");
        self.track_with(backend, None, None, || {
            self.outlier_restorations
                .get_or_create(&CauseLabels {
                    backend: backend.to_string(),
                    cause,
                })
                .inc();
        });
    }

    /// The series of a backend exists from the moment it is in the view, at 0.
    pub(crate) fn backend_seen(&self, service: &str, backend: &str) {
        let labels = BackendLabels {
            backend: backend.to_string(),
        };
        let mut all = self.series.write().unwrap_or_else(PoisonError::into_inner);
        let series = all.entry(backend.to_string()).or_default();
        series.left = None;
        series.service = Some(service.to_string());
        let _ = self.ejected.get_or_create(&labels);
        let _ = self.reconnects.get_or_create(&labels);
        let _ = self.fallbacks.get_or_create(&labels);
        let _ = self.budget_exhausted.get_or_create(&labels);
    }

    /// Notes that a series of `backend` exists and runs `record` while holding the `series` lock so
    /// `evict_backends` cannot remove the entry before `get_or_create` creates it. Keeps an
    /// existing `left` timestamp (so eviction stays 5 minutes after leaving), or sets `left` to now
    /// when `backend` was already absent so a late count is still evicted.
    fn track_with(
        &self,
        backend: &str,
        service: Option<&str>,
        request: Option<(String, String, &'static str, &'static str)>,
        record: impl FnOnce(),
    ) {
        {
            let all = self.series.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(series) = all.get(backend)
                && (service.is_none() || series.service.is_some())
                && request.as_ref().is_none_or(|r| series.requests.contains(r))
            {
                record();
                return;
            }
        }
        let mut all = self.series.write().unwrap_or_else(PoisonError::into_inner);
        Self::track_locked(&mut all, backend, service, request);
        record();
    }

    fn track_locked(
        all: &mut BTreeMap<String, Series>,
        backend: &str,
        service: Option<&str>,
        request: Option<(String, String, &'static str, &'static str)>,
    ) {
        let series = all.entry(backend.to_string()).or_insert_with(|| Series {
            service: service.map(str::to_string),
            requests: BTreeSet::new(),
            left: Some(Instant::now()),
        });
        if let Some(service) = service {
            series.service.get_or_insert_with(|| service.to_string());
        }
        if let Some(request) = request {
            series.requests.insert(request);
        }
    }

    /// The backend left the view at `now`.
    pub(crate) fn backend_left(&self, backend: &str, now: Instant) {
        if let Some(series) = self
            .series
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(backend)
        {
            series.left.get_or_insert(now);
        }
    }

    /// A request that was sent again on a new connection.
    pub(crate) fn reconnect(&self, backend: &str) {
        self.track_with(backend, None, None, || {
            self.reconnects
                .get_or_create(&BackendLabels {
                    backend: backend.to_string(),
                })
                .inc();
        });
    }

    /// The label of an endpoint, given when it first appears in a view: its address while a
    /// slot is free, else `other`. An endpoint back within the eviction time keeps its series.
    pub(crate) fn slot(&self, backend: &str, addr: SocketAddr) -> Arc<str> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = slots.map.get_mut(&(backend.to_string(), addr)) {
            slot.left = None;
            return slot.label.clone();
        }
        let label: Arc<str> = if slots.labelled < self.max_labels {
            slots.labelled += 1;
            Arc::from(addr.to_string())
        } else {
            Arc::from(OTHER)
        };
        slots.map.insert(
            (backend.to_string(), addr),
            Slot {
                label: label.clone(),
                left: None,
            },
        );
        label
    }

    /// The endpoint left the view at `now`.
    pub(crate) fn left(&self, backend: &str, addr: SocketAddr, now: Instant) {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = slots.map.get_mut(&(backend.to_string(), addr)) {
            slot.left.get_or_insert(now);
        }
    }

    /// Removes the series of the endpoints that left the view 5 minutes before `now`.
    pub(crate) fn evict(&self, now: Instant) {
        self.evict_backends(now);
        self.evict_routes(now);
        self.evict_services(now);
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let due: Vec<(String, SocketAddr)> = slots
            .map
            .iter()
            .filter(|(_, slot)| {
                slot.left
                    .is_some_and(|left| now.saturating_duration_since(left) >= EVICT_AFTER)
            })
            .map(|(key, _)| key.clone())
            .collect();
        // Backends that lost an endpoint labelled `other`: the series goes with the last one.
        let mut others = BTreeSet::new();
        for key in due {
            let Some(slot) = slots.map.remove(&key) else {
                continue;
            };
            if &*slot.label == OTHER {
                others.insert(key.0);
                continue;
            }
            slots.labelled -= 1;
            let (backend, endpoint) = (key.0, slot.label.to_string());
            for status_class in CLASSES {
                self.endpoint_requests.remove(&EndpointLabels {
                    backend: backend.clone(),
                    endpoint: endpoint.clone(),
                    status_class,
                });
            }
            self.in_flight.remove(&InFlightLabels { backend, endpoint });
        }
        for backend in others {
            let used = slots
                .map
                .iter()
                .any(|((b, _), slot)| *b == backend && &*slot.label == OTHER);
            if used {
                continue;
            }
            for status_class in CLASSES {
                self.endpoint_requests.remove(&EndpointLabels {
                    backend: backend.clone(),
                    endpoint: OTHER.to_string(),
                    status_class,
                });
            }
            self.in_flight.remove(&InFlightLabels {
                backend,
                endpoint: OTHER.to_string(),
            });
        }
    }

    /// Removes the breaker gauges of the Services that left the view 5 minutes before `now`.
    fn evict_services(&self, now: Instant) {
        let mut services = self
            .breaker_services
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        services.retain(|service, left| {
            let due = left.is_some_and(|at| now.saturating_duration_since(at) >= EVICT_AFTER);
            if !due {
                return true;
            }
            let labels = ServiceLabels {
                service: service.clone(),
            };
            self.breaker_max_requests.remove(&labels);
            self.breaker_active_slots.remove(&labels);
            self.breaker_streaming_slots.remove(&labels);
            false
        });
    }

    /// Removes the per-Service series of the backends that left the view 5 minutes before `now`.
    fn evict_backends(&self, now: Instant) {
        let mut all = self.series.write().unwrap_or_else(PoisonError::into_inner);
        // The Services of the backends removed: their fault series go with their last port.
        let mut gone = BTreeSet::new();
        all.retain(|backend, series| {
            let due = series
                .left
                .is_some_and(|left| now.saturating_duration_since(left) >= EVICT_AFTER);
            if !due {
                return true;
            }
            let mut services = BTreeSet::new();
            if let Some(service) = &series.service {
                gone.insert(service.clone());
                services.insert(service.clone());
            }
            for (called, route, status_class, reason) in &series.requests {
                services.insert(called.clone());
                self.requests.remove(&RequestLabels {
                    service: called.clone(),
                    route: route.clone(),
                    backend: backend.clone(),
                    status_class,
                    reason,
                });
            }
            for service in services {
                for status_class in CLASSES {
                    self.durations.remove(&DurationLabels {
                        service: service.clone(),
                        backend: backend.clone(),
                        status_class,
                    });
                }
            }
            let labels = BackendLabels {
                backend: backend.clone(),
            };
            self.reconnects.remove(&labels);
            self.fallbacks.remove(&labels);
            self.budget_exhausted.remove(&labels);
            self.ejected.remove(&labels);
            for reason in EJECTIONS {
                self.ejections.remove(&ReasonLabels {
                    backend: backend.clone(),
                    reason,
                });
            }
            for cause in BREAKER_CAUSES {
                self.breaker_refusals.remove(&CauseLabels {
                    backend: backend.clone(),
                    cause,
                });
            }
            for cause in RESTORATION_CAUSES {
                self.outlier_restorations.remove(&CauseLabels {
                    backend: backend.clone(),
                    cause,
                });
            }
            for outcome in RESULTS {
                self.attempts.remove(&ResultLabels {
                    backend: backend.clone(),
                    result: outcome.label(),
                });
                self.retries.remove(&ReasonLabels {
                    backend: backend.clone(),
                    reason: outcome.label(),
                });
            }
            for reason in SKIPS {
                self.skipped.remove(&ReasonLabels {
                    backend: backend.clone(),
                    reason,
                });
            }
            for result in MIRRORED {
                self.mirrored.remove(&ResultLabels {
                    backend: backend.clone(),
                    result,
                });
            }
            false
        });
        for service in gone {
            if all
                .values()
                .any(|series| series.service.as_deref() == Some(service.as_str()))
            {
                continue;
            }
            for kind in FAULT_KINDS {
                self.faults.remove(&FaultLabels {
                    service: service.clone(),
                    kind,
                });
            }
        }
    }

    pub(crate) fn in_flight_gauge(&self, backend: &str, endpoint: &str) -> Gauge {
        self.in_flight
            .get_or_create(&InFlightLabels {
                backend: backend.to_string(),
                endpoint: endpoint.to_string(),
            })
            .clone()
    }

    /// One mesh-routed request that got a response (or none: `status_class` `none`).
    pub(crate) fn request(&self, call: &Call<'_>, elapsed: Duration) {
        let reason = call.reason.map_or("none", Reason::as_str);
        // Lock `routes` then `series` across `get_or_create` so neither `evict_routes` nor
        // `evict_backends` can drop a tracking entry before its Prometheus series is inserted.
        let mut routes_guard = (call.route != "none")
            .then(|| self.routes.lock().unwrap_or_else(PoisonError::into_inner));
        let route = match routes_guard.as_deref_mut() {
            Some(routes) => Self::route_label_locked(routes, call, reason),
            None => "none".to_string(),
        };
        let record = |route: String| {
            self.requests
                .get_or_create(&RequestLabels {
                    service: call.service.to_string(),
                    route,
                    backend: call.backend.to_string(),
                    status_class: call.status_class,
                    reason,
                })
                .inc();
            self.durations
                .get_or_create(&DurationLabels {
                    service: call.service.to_string(),
                    backend: call.backend.to_string(),
                    status_class: call.status_class,
                })
                .observe(elapsed.as_secs_f64());
        };
        if matches!(
            call.backend,
            NO_BACKEND | INVALID_BACKEND | REDIRECT_BACKEND
        ) {
            record(route);
        } else {
            let entry = (
                call.service.to_string(),
                route.clone(),
                call.status_class,
                reason,
            );
            self.track_with(call.backend, None, Some(entry), || record(route));
        }
        drop(routes_guard);
    }

    /// The `route` label of a request: `none`, the route's name while a slot is free for it,
    /// else `other`. The series is noted under the route, to be removed with it.
    fn route_label_locked(
        routes: &mut RouteSlots,
        call: &Call<'_>,
        reason: &'static str,
    ) -> String {
        let series = (
            call.service.to_string(),
            call.backend.to_string(),
            call.status_class,
            reason,
        );
        if !routes.map.contains_key(call.route) {
            let label = if routes.labelled < MAX_ROUTES {
                routes.labelled += 1;
                call.route
            } else {
                OTHER
            };
            routes.map.insert(
                call.route.to_string(),
                RouteSlot {
                    label: label.to_string(),
                    left: None,
                    series: BTreeSet::new(),
                },
            );
        }
        let Some(slot) = routes.map.get_mut(call.route) else {
            return OTHER.to_string();
        };
        if slot.label == OTHER {
            routes.other.insert(series);
        } else {
            slot.series.insert(series);
        }
        slot.label.clone()
    }

    /// The routes of the view applied at `now`: the ones that are not in it are marked as left.
    pub(crate) fn routes_in_view(&self, names: &BTreeSet<&str>, now: Instant) {
        let mut routes = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
        for (name, slot) in &mut routes.map {
            if names.contains(name.as_str()) {
                slot.left = None;
            } else {
                slot.left.get_or_insert(now);
            }
        }
    }

    /// Removes the series of the routes that left the view 5 minutes before `now`.
    fn evict_routes(&self, now: Instant) {
        let mut routes = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
        let routes = &mut *routes;
        let due: Vec<String> = routes
            .map
            .iter()
            .filter(|(_, slot)| {
                slot.left
                    .is_some_and(|left| now.saturating_duration_since(left) >= EVICT_AFTER)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in due {
            let Some(slot) = routes.map.remove(&name) else {
                continue;
            };
            if slot.label != OTHER {
                routes.labelled -= 1;
            }
            for (service, backend, status_class, reason) in slot.series {
                self.requests.remove(&RequestLabels {
                    service,
                    route: slot.label.clone(),
                    backend,
                    status_class,
                    reason,
                });
            }
        }
        // The series of `other` go with the last route that had the label.
        if !routes.map.values().any(|slot| slot.label == OTHER) {
            for (service, backend, status_class, reason) in std::mem::take(&mut routes.other) {
                self.requests.remove(&RequestLabels {
                    service,
                    route: OTHER.to_string(),
                    backend,
                    status_class,
                    reason,
                });
            }
        }
    }

    /// One try written to the pod `endpoint`, with the `status_class` of its answer.
    pub(crate) fn endpoint_try(&self, backend: &str, endpoint: &str, status_class: &'static str) {
        self.endpoint_requests
            .get_or_create(&EndpointLabels {
                backend: backend.to_string(),
                endpoint: endpoint.to_string(),
                status_class,
            })
            .inc();
    }
}

/// What one request is counted under.
pub(crate) struct Call<'a> {
    pub service: &'a str,
    /// `<namespace>/<name>` of the route that matched, `none` when none did.
    pub route: &'a str,
    pub backend: &'a str,
    pub status_class: &'static str,
    /// The `x-mimic-error` of an answer of the sidecar or a passed trusted refusal; `none`
    /// when the answer is the pod's.
    pub reason: Option<Reason>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(metrics: &MeshMetrics) -> String {
        let mut registry = Registry::default();
        metrics.register(&mut registry);
        let mut out = String::new();
        prometheus_client::encoding::text::encode(&mut out, &registry).unwrap();
        out
    }

    fn addr(n: u8) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, n], 80))
    }

    #[test]
    fn rty_29_the_other_series_goes_with_the_last_endpoint_that_had_the_label() {
        let metrics = MeshMetrics::new(1);
        let backend = "shop/cart:80";
        assert_eq!(&*metrics.slot(backend, addr(1)), "10.0.0.1:80");
        let (b, c) = (
            metrics.slot(backend, addr(2)),
            metrics.slot(backend, addr(3)),
        );
        assert_eq!((&*b, &*c), ("other", "other"));
        metrics.endpoint_try(backend, "other", "2xx");
        let _ = metrics.in_flight_gauge(backend, "other");
        assert!(text(&metrics).contains("endpoint=\"other\""));
        let now = Instant::now();
        let after = now + EVICT_AFTER;
        // One of the two `other` endpoints left: the label is still in use.
        metrics.left(backend, addr(2), now);
        metrics.evict(after);
        assert!(text(&metrics).contains("endpoint=\"other\""));
        // The last one left.
        metrics.left(backend, addr(3), now);
        metrics.evict(after);
        assert!(
            !text(&metrics).contains("endpoint=\"other\""),
            "{}",
            text(&metrics)
        );
    }

    #[test]
    fn rty_29_a_backend_that_left_keeps_no_endpoint_series() {
        let metrics = MeshMetrics::new(10);
        let backend = "shop/cart:80";
        let label = metrics.slot(backend, addr(1));
        metrics.endpoint_try(backend, &label, "2xx");
        let _ = metrics.in_flight_gauge(backend, &label);
        metrics.backend_seen("shop/cart", backend);
        let now = Instant::now();
        metrics.backend_left(backend, now);
        metrics.left(backend, addr(1), now);
        metrics.evict(now + EVICT_AFTER);
        assert!(
            !text(&metrics).contains("10.0.0.1:80"),
            "{}",
            text(&metrics)
        );
    }

    #[test]
    fn flt_26_fault_series_live_as_long_as_a_port_of_their_service() {
        let metrics = MeshMetrics::new(10);
        metrics.backend_seen("shop/cart", "shop/cart:80");
        metrics.backend_seen("shop/cart", "shop/cart:81");
        metrics.backend_seen("shop/cart-v1", "shop/cart-v1:80");
        metrics.fault("shop/cart", "shop/cart:80", "abort");
        metrics.fault("shop/cart", "shop/cart:81", "delay");
        metrics.fault("shop/cart-v1", "shop/cart-v1:80", "abort");
        let abort = "mesh_faults_total{service=\"shop/cart\",kind=\"abort\"} 1";
        let delay = "mesh_faults_total{service=\"shop/cart\",kind=\"delay\"} 1";
        let other = "mesh_faults_total{service=\"shop/cart-v1\",kind=\"abort\"} 1";
        let has = |line: &str| text(&metrics).lines().any(|l| l == line);
        assert!(has(abort) && has(delay) && has(other), "{}", text(&metrics));
        let now = Instant::now();
        // One port left, another stays.
        metrics.backend_left("shop/cart:80", now);
        metrics.evict(now + EVICT_AFTER);
        assert!(has(abort) && has(delay), "{}", text(&metrics));
        // The last port left.
        metrics.backend_left("shop/cart:81", now);
        metrics.evict(now + EVICT_AFTER);
        assert!(!has(abort) && !has(delay), "{}", text(&metrics));
        assert!(has(other), "{}", text(&metrics));
        // A count made after the Service left is evicted 5 minutes later.
        metrics.fault("shop/cart", "shop/cart:80", "abort");
        assert!(has(abort), "{}", text(&metrics));
        metrics.evict(Instant::now() + EVICT_AFTER);
        assert!(!has(abort), "{}", text(&metrics));
        assert!(has(other), "{}", text(&metrics));
    }

    #[test]
    fn flt_26_evict_backends_uses_explicit_service_without_splitting_label() {
        let metrics = MeshMetrics::new(10);
        // Backend label intentionally omits `:port` so `rsplit_once(':')` would not yield `shop/cart`.
        metrics.backend_seen("shop/cart", "custom-backend");
        metrics.fault("shop/cart", "custom-backend", "abort");
        let abort = "mesh_faults_total{service=\"shop/cart\",kind=\"abort\"} 1";
        assert!(text(&metrics).lines().any(|l| l == abort));
        let now = Instant::now();
        metrics.backend_left("custom-backend", now);
        metrics.evict(now + EVICT_AFTER);
        assert!(
            !text(&metrics).contains("mesh_faults_total{service=\"shop/cart\""),
            "fault series must be evicted via carried service"
        );
    }

    #[test]
    fn msh_54_late_count_keeps_existing_left_time() {
        let metrics = MeshMetrics::new(10);
        metrics.backend_seen("shop/cart", "shop/cart:80");
        let left_at = Instant::now();
        metrics.backend_left("shop/cart:80", left_at);
        std::thread::sleep(Duration::from_millis(5));
        metrics.fallback("shop/cart:80");
        metrics.evict(left_at + EVICT_AFTER);
        assert!(
            !text(&metrics).contains("shop/cart:80"),
            "late count before eviction keeps original left timestamp"
        );
        // A count arriving after eviction creates a series evicted 5 minutes later.
        metrics.fallback("shop/cart:80");
        assert!(text(&metrics).contains("shop/cart:80"));
        metrics.evict(Instant::now() + EVICT_AFTER);
        assert!(
            !text(&metrics).contains("shop/cart:80"),
            "post-eviction count is evicted 5 minutes later"
        );
    }

    #[test]
    fn msh_54_track_and_get_or_create_are_atomic_across_evict() {
        let metrics = Arc::new(MeshMetrics::new(10));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_metrics = metrics.clone();
        let writer = std::thread::spawn(move || {
            for _ in 0..20_000 {
                writer_metrics.fallback("shop/cart:80");
                writer_metrics.fault("shop/cart", "shop/cart:80", "abort");
                writer_metrics.request(
                    &Call {
                        service: "shop/cart",
                        route: "shop/r",
                        backend: "shop/cart:80",
                        status_class: "2xx",
                        reason: None,
                    },
                    Duration::ZERO,
                );
            }
        });
        let evictor_metrics = metrics.clone();
        let evictor_stop = stop.clone();
        let evictor = std::thread::spawn(move || {
            let empty = BTreeSet::new();
            while !evictor_stop.load(std::sync::atomic::Ordering::Acquire) {
                let now = Instant::now();
                evictor_metrics.backend_left("shop/cart:80", now);
                evictor_metrics.routes_in_view(&empty, now);
                evictor_metrics.evict(now + EVICT_AFTER + Duration::from_secs(1));
            }
        });
        writer.join().unwrap();
        stop.store(true, std::sync::atomic::Ordering::Release);
        evictor.join().unwrap();
        let now = Instant::now();
        metrics.backend_left("shop/cart:80", now);
        metrics.routes_in_view(&BTreeSet::new(), now);
        metrics.evict(now + EVICT_AFTER + Duration::from_secs(10));
        assert!(
            !text(&metrics).contains("shop/cart"),
            "no series may be created untracked and leak past final eviction"
        );
    }

    #[test]
    fn msh_54_rwlock_fast_path_reads_existing_series_without_upgrading() {
        let metrics = Arc::new(MeshMetrics::new(10));
        let backend = "shop/cart-shadow:80";
        let call = Call {
            service: "shop/cart",
            route: "shop/r",
            backend,
            status_class: "2xx",
            reason: None,
        };
        metrics.backend_seen("shop/cart-shadow", backend);
        metrics.request(&call, Duration::ZERO);
        metrics.mirrored(backend, "sent");

        // Hold a shared read guard across concurrent `request` and `mirrored` calls: if either
        // upgraded to a write lock on the steady-state fast path, the spawned call would block.
        let _read = metrics.series.read().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader_metrics = metrics.clone();
        std::thread::spawn(move || {
            reader_metrics.mirrored(backend, "sent");
            reader_metrics.request(&call, Duration::ZERO);
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_millis(500))
            .expect("steady-state track_with and request must take read lock only");
    }

    #[test]
    fn cbr_37_breaker_and_restoration_metrics_are_bounded_and_evicted_after_leaving_view() {
        let metrics = MeshMetrics::new(10);
        let (max_g, active_g, streaming_g) = metrics.breaker_service_seen("shop/cart", 20);
        active_g.inc();
        active_g.inc();
        streaming_g.inc();
        max_g.set(20);
        metrics.backend_seen("shop/cart", "shop/cart:80");
        metrics.breaker_refusal("shop/cart:80", "max_requests");
        metrics.breaker_refusal("shop/cart:80", "all_ejected");
        metrics.restoration("shop/cart:80", "elapsed");
        metrics.restoration("shop/cart:80", "max_percent");

        let rendered = text(&metrics);
        assert!(rendered.contains("mesh_breaker_max_requests{service=\"shop/cart\"} 20"));
        assert!(rendered.contains("mesh_breaker_active_slots{service=\"shop/cart\"} 2"));
        assert!(rendered.contains("mesh_breaker_streaming_slots{service=\"shop/cart\"} 1"));
        assert!(rendered.contains(
            "mesh_breaker_refusals_total{backend=\"shop/cart:80\",cause=\"max_requests\"} 1"
        ));
        assert!(rendered.contains(
            "mesh_breaker_refusals_total{backend=\"shop/cart:80\",cause=\"all_ejected\"} 1"
        ));
        assert!(rendered.contains(
            "mesh_outlier_restorations_total{backend=\"shop/cart:80\",cause=\"elapsed\"} 1"
        ));
        assert!(rendered.contains(
            "mesh_outlier_restorations_total{backend=\"shop/cart:80\",cause=\"max_percent\"} 1"
        ));

        let now = Instant::now();
        metrics.services_in_view(&BTreeSet::new(), now);
        metrics.backend_left("shop/cart:80", now);
        metrics.evict(now + EVICT_AFTER - Duration::from_secs(1));
        assert!(
            text(&metrics).contains("mesh_breaker_max_requests{service=\"shop/cart\"}"),
            "series must remain before eviction window"
        );
        metrics.evict(now + EVICT_AFTER + Duration::from_secs(1));
        let after = text(&metrics);
        assert!(
            !after.contains("mesh_breaker_max_requests{service=\"shop/cart\"}"),
            "breaker max_requests series must be evicted"
        );
        assert!(
            !after.contains("mesh_breaker_active_slots{service=\"shop/cart\"}"),
            "breaker active_slots series must be evicted"
        );
        assert!(
            !after.contains("mesh_breaker_streaming_slots{service=\"shop/cart\"}"),
            "breaker streaming_slots series must be evicted"
        );
        assert!(
            !after.contains("mesh_breaker_refusals_total{backend=\"shop/cart:80\""),
            "breaker refusals series must be evicted"
        );
        assert!(
            !after.contains("mesh_outlier_restorations_total{backend=\"shop/cart:80\""),
            "outlier restorations series must be evicted"
        );
    }
}
