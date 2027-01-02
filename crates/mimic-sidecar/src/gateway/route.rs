//! Request routing, edge enforcement, routing concurrency reserve, stream idle watchdog,
//! mesh-client execution, and observability for the gateway role (spec §7.10, `GW-53..61`).

use std::error::Error;
use std::future::pending;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyper::body::{Body, Incoming};
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::{Request, Response, StatusCode, Version as HyperVersion};
use mimic_core::gateway::backend::{Client, is_grpc, speaks_h2};
use mimic_core::gateway::edge::{EdgeRequest, Version, check, strip_request};
use mimic_core::gateway::redirect::{Received, location};
use mimic_core::gateway::table::TlsChoice;
use mimic_core::mesh::reason::Reason;
use mimic_core::mesh::route::{Pick, draw};
use mimic_core::mesh::timeout::Kind;

use super::idle::{ConnIdle, IdleWatch};
use super::serve::{Gateway, PhaseGuard};
use crate::exchange::{Ctx, Tracker};
use crate::mesh::{
    INVALID_BACKEND, MeshBody, NO_BACKEND, Protocol, REDIRECT_BACKEND, RouteExec, answer,
    count_request, execute_route, field_list, own_answer, redirect_answer, request_parts,
    strip_headers, strip_hop_by_hop,
};

const NO_ROUTE: (StatusCode, Reason) = (StatusCode::NOT_FOUND, Reason::NoRoute);

pub(crate) type BoxError = Box<dyn Error + Send + Sync + 'static>;

/// The `431` of an HTTP/2 request whose head does not fit in the share of its connection. It is not
/// a future: the head is dropped before the connection reads the next one (`GW-154`).
pub(crate) fn refuse_head(
    gateway: &Gateway,
    ctx: &Arc<Ctx>,
    req: Request<Incoming>,
    protocol: Protocol,
    mut guard: PhaseGuard,
) -> Response<MeshBody> {
    let (tracker, _req) = Tracker::start(ctx, protocol.label(), None, req);
    guard.set_request(tracker.request_count());
    let refusal = (
        StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
        Reason::InvalidRequest,
    );
    let mut res = refuse(gateway, tracker, refusal, false, Instant::now());
    res.body_mut().on_drop = Some(guard);
    res
}

/// Routes one accepted gateway request through edge checks, listener/route selection, the
/// `in_flight` reserve, the stream idle watchdog, the shared mesh client, and `GW-61` metrics/logs.
/// `admitted` is the answer of [`refuse_head`] for a request that the connection refused.
pub(crate) async fn handle(
    gateway: Arc<Gateway>,
    ctx: Arc<Ctx>,
    conn_idle: Arc<ConnIdle>,
    admitted: Result<(Request<Incoming>, PhaseGuard), Response<MeshBody>>,
    protocol: Protocol,
    dst: SocketAddr,
    sni_listener: Option<Arc<str>>,
) -> Result<Response<MeshBody>, BoxError> {
    let (req, mut guard) = match admitted {
        Ok(admitted) => admitted,
        Err(refused) => return Ok(refused),
    };
    let (tracker, req) = Tracker::start(&ctx, protocol.label(), None, req);
    guard.set_request(tracker.request_count());
    // Boxed: the futures below would else each hold a copy of its 1 KiB (GW-152).
    let tracker = Box::new(tracker);
    // Boxed: the routing state (with the mesh client's) lives on the heap only while this
    // request is being routed, so a stream task or hyper's HTTP/1 in-flight slot, which hold
    // this future from the accept on, stay small (the memory budget, §7.10).
    let mut res = Box::pin(route_inner(
        &gateway,
        &conn_idle,
        dst.port(),
        req,
        protocol,
        dst,
        sni_listener.as_deref(),
        tracker,
        &mut guard,
    ))
    .await
    .inspect_err(|_| guard.settled())?;
    res.body_mut().on_drop = Some(guard);
    Ok(res)
}

/// Counts a request that got no route in the mesh metrics (`GW-156`).
pub(super) fn count_refusal(gateway: &Gateway, status: StatusCode, reason: Reason, began: Instant) {
    let state = gateway.state();
    let installed = state.current();
    count_request(
        state.env().router(),
        installed.as_ref().map_or("none", |i| &i.view.gateway),
        "none",
        NO_BACKEND,
        status,
        Some(reason),
        began,
    );
}

/// The answer of a request that got no route.
fn refuse(
    gateway: &Gateway,
    tracker: Tracker,
    (status, reason): (StatusCode, Reason),
    close: bool,
    began: Instant,
) -> Response<MeshBody> {
    count_refusal(gateway, status, reason, began);
    tracker.synthetic(status.as_u16(), reason);
    answer(status, reason, close)
}

#[allow(clippy::too_many_arguments)]
async fn route_inner(
    gateway: &Gateway,
    conn_idle: &Arc<ConnIdle>,
    port: u16,
    req: Request<crate::exchange::ReqBody>,
    protocol: Protocol,
    dst: SocketAddr,
    sni_listener: Option<&str>,
    mut tracker: Box<Tracker>,
    guard: &mut PhaseGuard,
) -> Result<Response<MeshBody>, BoxError> {
    let began = Instant::now();
    let (mut head, mut body) = req.into_parts();
    let close = protocol == Protocol::Http1 && (!body.is_end_stream() || gateway.is_closed());
    let version = if protocol == Protocol::Http2 {
        Version::Http2
    } else if head.version == HyperVersion::HTTP_10 {
        Version::Http10
    } else {
        Version::Http11
    };

    let host = {
        let fields = field_list(&head);
        let h1_abs;
        let (target, authority) = if protocol == Protocol::Http2 {
            (
                head.uri.path_and_query().map_or("", |p| p.as_str()),
                head.uri.authority().map(|a| a.as_str()),
            )
        } else {
            let target = if head.uri.scheme().is_some() || head.uri.authority().is_some() {
                h1_abs = head.uri.to_string();
                h1_abs.as_str()
            } else {
                head.uri.path_and_query().map_or("", |p| p.as_str())
            };
            (target, None)
        };
        let edge_req = EdgeRequest {
            version,
            method: head.method.as_str(),
            target,
            authority,
            fields: &fields,
            ended: body.is_end_stream(),
        };
        match check(&edge_req) {
            Ok(host) => host,
            Err(reason) => {
                let status = reason
                    .status()
                    .and_then(|s| StatusCode::from_u16(s).ok())
                    .unwrap_or(StatusCode::BAD_REQUEST);
                return Ok(refuse(
                    gateway,
                    *tracker,
                    (status, reason),
                    protocol == Protocol::Http1 || close,
                    began,
                ));
            }
        }
    };

    strip_headers(&mut head.headers, strip_request);
    if protocol == Protocol::Http1 {
        strip_hop_by_hop(&mut head.headers, true);
    }

    let state = gateway.state();
    let Some(installed) = state.current() else {
        return Ok(refuse(gateway, *tracker, NO_ROUTE, close, began));
    };

    let (hit, choice_listener) = {
        let fields = field_list(&head);
        let parts = request_parts(&head, &fields);
        let choice = if let Some(sni_name) = sni_listener {
            match installed.table.select_tls(port, sni_name, &host, &parts) {
                TlsChoice::Matched(choice) => choice,
                TlsChoice::Misdirected => {
                    return Ok(refuse(
                        gateway,
                        *tracker,
                        (StatusCode::MISDIRECTED_REQUEST, Reason::Misdirected),
                        protocol == Protocol::Http1,
                        began,
                    ));
                }
                TlsChoice::NoRoute => {
                    return Ok(refuse(gateway, *tracker, NO_ROUTE, close, began));
                }
            }
        } else {
            let Some(choice) = installed.table.select(port, &host, &parts) else {
                return Ok(refuse(gateway, *tracker, NO_ROUTE, close, began));
            };
            choice
        };
        (
            choice
                .hit
                .map(|h| (h.hostname.to_string(), h.route, h.rule)),
            choice.listener,
        )
    };
    let Some(listener_view) = installed
        .view
        .listeners
        .get(&port)
        .and_then(|ls| ls.get(choice_listener))
    else {
        return Ok(refuse(gateway, *tracker, NO_ROUTE, close, began));
    };
    tracker.set_listener(&listener_view.name);

    let Some((winning_host, route_idx, rule_idx)) = hit else {
        return Ok(refuse(gateway, *tracker, NO_ROUTE, close, began));
    };
    tracker.set_authority(&winning_host);

    let Some(route_view) = listener_view.routes.get(route_idx) else {
        return Ok(refuse(gateway, *tracker, NO_ROUTE, close, began));
    };
    let Some(rule_view) = route_view.rules.get(rule_idx) else {
        return Ok(refuse(gateway, *tracker, NO_ROUTE, close, began));
    };
    tracker.matched(&route_view.name, rule_idx);

    let env = state.env();
    let service_label = &installed.view.gateway;
    if let Some(filters) = &rule_view.filters
        && let Some(redirect) = &filters.redirect
    {
        let Some(location) = location(
            redirect,
            &rule_view.matches,
            Received {
                tls: sni_listener.is_some(),
                port,
                host: &host,
                target: head.uri.path_and_query().map_or("/", |p| p.as_str()),
            },
        ) else {
            let status = StatusCode::URI_TOO_LONG;
            return Ok(own_answer(
                env.router(),
                Some(*tracker),
                service_label,
                (&route_view.name, REDIRECT_BACKEND),
                (status, Reason::InvalidRequest),
                close,
                began,
            ));
        };
        // The view and `location` permit neither a bad status nor a byte that is no field value.
        let status = StatusCode::from_u16(redirect.status)?;
        return Ok(redirect_answer(
            env.router(),
            *tracker,
            (service_label, &route_view.name),
            (status, HeaderValue::from_str(&location)?),
            filters.response_headers.as_ref(),
            close,
            began,
        ));
    }
    let backend = match draw(&rule_view.backends, env.router().random()) {
        Pick::NoBackend => {
            return Ok(own_answer(
                env.router(),
                Some(*tracker),
                service_label,
                (&route_view.name, NO_BACKEND),
                (StatusCode::INTERNAL_SERVER_ERROR, Reason::NoBackend),
                close,
                began,
            ));
        }
        Pick::Invalid => {
            return Ok(own_answer(
                env.router(),
                Some(*tracker),
                service_label,
                (&route_view.name, INVALID_BACKEND),
                (StatusCode::INTERNAL_SERVER_ERROR, Reason::InvalidBackend),
                close,
                began,
            ));
        }
        Pick::Backend(i) => {
            let found = rule_view
                .backends
                .get(i)
                .and_then(|b| b.service.as_deref().zip(b.port))
                .and_then(|(svc, bport)| env.router().backend(svc, bport));
            match found {
                Some(backend) => backend,
                None => {
                    return Ok(own_answer(
                        env.router(),
                        Some(*tracker),
                        service_label,
                        (&route_view.name, INVALID_BACKEND),
                        (StatusCode::INTERNAL_SERVER_ERROR, Reason::InvalidBackend),
                        close,
                        began,
                    ));
                }
            }
        }
    };

    // Arm stream idle watchdog from request entry (before queueing on `in_flight`).
    let idle = IdleWatch::new(gateway.stream_idle_timeout(), conn_idle.notify_handle());
    guard.set_idle(conn_idle.register(idle.clone()));
    tracker.set_idle(idle.clone());
    body.set_idle(idle.clone());

    let req_deadline = rule_view
        .timeouts
        .as_ref()
        .and_then(|t| t.request_ms)
        .map(|ms| began + Duration::from_millis(ms));
    let req_expired = async move {
        match req_deadline {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => pending().await,
        }
    };
    let permit = tokio::select! {
        biased;
        permit = gateway.in_flight().clone().acquire_owned() => {
            permit.map_err(|_| -> BoxError { "gateway in-flight semaphore closed".into() })?
        }
        () = idle.wait() => {
            idle.log_timeout();
            return Err(h2::Error::from(h2::Reason::CANCEL).into());
        }
        () = req_expired => {
            tracker.timed_out(Kind::Request);
            return Ok(answer(StatusCode::GATEWAY_TIMEOUT, Reason::Timeout, close));
        }
    };
    guard.set_permit(permit);

    let client = match (protocol, sni_listener) {
        (Protocol::Http1, _) => Client::Http1,
        (Protocol::Http2, None) => Client::Http2Cleartext,
        (Protocol::Http2, Some(_)) => Client::Http2Tls,
    };
    let content_types = head.headers.get_all(CONTENT_TYPE).iter();
    let grpc = is_grpc(content_types.map(HeaderValue::as_bytes));
    let upstream = if speaks_h2(client, grpc) {
        Protocol::Http2
    } else {
        Protocol::Http1
    };
    let original = backend.original();
    let stale_cluster_only = state.stale() && original.is_some();
    let mut res = tokio::select! {
        biased;
        // Boxed: a request that waits for its permit does not hold the state of the mesh client.
        res = Box::pin(execute_route(RouteExec {
            env,
            protocol,
            upstream,
            origin: None,
            tracker: Some(*tracker),
            service_label,
            route: &route_view.name,
            backend,
            original,
            fallback_dst: dst,
            skip_faults_and_breaker: false,
            stale_cluster_only,
            fallback_reason: None,
            allow_trusted_refusal: true,
            strip_response_mimic: true,
            filters: rule_view.filters.as_ref(),
            timeouts: rule_view.timeouts.as_ref(),
            head,
            body,
            began,
        })) => res?,
        () = idle.wait() => {
            idle.log_timeout();
            return Err(h2::Error::from(h2::Reason::CANCEL).into());
        }
    };
    idle.touch();
    res.body_mut().arm_idle(idle);
    if protocol == Protocol::Http1 && gateway.is_closed() {
        res.headers_mut()
            .insert(hyper::header::CONNECTION, HeaderValue::from_static("close"));
    }
    Ok(res)
}
