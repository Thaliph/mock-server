//! Request routing and mesh-client execution for the gateway role (spec §7.10, `GW-53..55`).

use std::error::Error;
use std::net::SocketAddr;
use std::time::Instant;

use hyper::body::{Body, Incoming};
use hyper::header::HOST;
use hyper::{Request, Response, StatusCode};
use mimic_core::gateway::host::request_host;
use mimic_core::mesh::reason::Reason;
use mimic_core::mesh::route::{Pick, draw};

use super::serve::PhaseGuard;
use super::state::GatewayState;
use crate::exchange::ReqBody;
use crate::mesh::{
    MeshBody, Protocol, RouteExec, answer, execute_route, field_list, request_parts,
};

pub(crate) type BoxError = Box<dyn Error + Send + Sync + 'static>;

/// Routes one accepted gateway request through listener selection, route matching, backend draw,
/// and the shared mesh client.
pub(crate) async fn handle(
    state: GatewayState,
    port: u16,
    req: Request<Incoming>,
    protocol: Protocol,
    dst: SocketAddr,
    guard: PhaseGuard,
) -> Result<Response<MeshBody>, BoxError> {
    let mut res = route_inner(&state, port, req, protocol, dst).await?;
    res.body_mut().on_drop = Some(guard);
    Ok(res)
}

async fn route_inner(
    state: &GatewayState,
    port: u16,
    req: Request<Incoming>,
    protocol: Protocol,
    dst: SocketAddr,
) -> Result<Response<MeshBody>, BoxError> {
    let (head, body) = req.into_parts();
    let close = protocol == Protocol::Http1 && !body.is_end_stream();
    let authority = head
        .uri
        .authority()
        .map(|a| a.as_str())
        .or_else(|| head.headers.get(HOST).and_then(|v| v.to_str().ok()));
    let Some(host) = authority.and_then(request_host) else {
        return Ok(answer(
            StatusCode::BAD_REQUEST,
            Reason::InvalidRequest,
            close,
        ));
    };

    let Some(installed) = state.current() else {
        return Ok(answer(StatusCode::NOT_FOUND, Reason::NoRoute, close));
    };

    let (hit, choice_listener) = {
        let fields = field_list(&head);
        let parts = request_parts(&head, &fields);
        let Some(choice) = installed.table.select(port, &host, &parts) else {
            return Ok(answer(StatusCode::NOT_FOUND, Reason::NoRoute, close));
        };
        let Some(hit) = choice.hit else {
            return Ok(answer(StatusCode::NOT_FOUND, Reason::NoRoute, close));
        };
        ((hit.route, hit.rule), choice.listener)
    };
    let Some(listener_view) = installed
        .view
        .listeners
        .get(&port)
        .and_then(|ls| ls.get(choice_listener))
    else {
        return Ok(answer(StatusCode::NOT_FOUND, Reason::NoRoute, close));
    };
    let Some(route_view) = listener_view.routes.get(hit.0) else {
        return Ok(answer(StatusCode::NOT_FOUND, Reason::NoRoute, close));
    };
    let Some(rule_view) = route_view.rules.get(hit.1) else {
        return Ok(answer(StatusCode::NOT_FOUND, Reason::NoRoute, close));
    };

    let env = state.env();
    let backend = match draw(&rule_view.backends, env.router().random()) {
        Pick::NoBackend => {
            return Ok(answer(
                StatusCode::INTERNAL_SERVER_ERROR,
                Reason::NoBackend,
                close,
            ));
        }
        Pick::Invalid => {
            return Ok(answer(
                StatusCode::INTERNAL_SERVER_ERROR,
                Reason::InvalidBackend,
                close,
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
                    return Ok(answer(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Reason::InvalidBackend,
                        close,
                    ));
                }
            }
        }
    };

    let original = backend.original();
    let stale_cluster_only = state.stale() && original.is_some();
    execute_route(RouteExec {
        env,
        protocol,
        origin: None,
        tracker: None,
        service_label: &installed.view.gateway,
        route: &route_view.name,
        backend,
        original,
        fallback_dst: dst,
        skip_faults_and_breaker: false,
        stale_cluster_only,
        allow_trusted_refusal: true,
        filters: rule_view.filters.as_ref(),
        timeouts: rule_view.timeouts.as_ref(),
        head,
        body: ReqBody::plain(body),
        began: Instant::now(),
    })
    .await
}
