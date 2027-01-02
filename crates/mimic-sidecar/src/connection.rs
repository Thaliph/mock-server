//! One redirected connection (spec §4.1): original destination, connect, socket options and
//! protocol detection. Opaque traffic goes to [`crate::opaque`].

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mimic_core::mock::{Opaque, OpaqueAction, opaque as opaque_action};
use mimic_core::proxy::authority::{http1_request_host, normalise_authority};
use mimic_core::proxy::tls::{ClientHello, Parsed, Reason, parse_client_hello};
use mimic_core::proxy::{DETECT_LIMIT, Detection, Detector, detect, head_ended};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpStream;

use crate::access;
use crate::exchange::{Ctx, Http1Tracker, RefusalLog};
use crate::h2;
use crate::http1::{self, Inbound};
use crate::listener::{Active, Direction, Outcome, Shared};
use crate::load::{Marker, Watch};
use crate::mesh::{self, Backend, MeshState, Scope, Serving};
use crate::mock::Mock;
use crate::opaque::{self, Early, Side};
use crate::refuse;
use crate::tls::intercept::{AcceptError, ConnectError, Origin, Plan, is_tls_error};
use crate::transport::Stream;

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(300);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_PROBES: u32 = 4;
const READ_CHUNK: usize = 4096;
/// How long a mocked-or-not connection waits for the client's first byte before it connects.
/// How long an in-scope connection waits for its client's first bytes before the byte relay
/// connects and watches for a server-first protocol (spec §7.9).
const MESH_WAIT: Duration = Duration::from_millis(50);
const MOCK_WAIT: Duration = Duration::from_secs(1);
/// Default port of a TLS server name, removed by the authority normalisation.
const TLS_PORT: u16 = 443;

/// `TCP_NODELAY` (HTTP/2 sends small frames back to back: Nagle plus a delayed ACK would add
/// ~40 ms to each exchange, PRX-32) and TCP keepalive (idle 300 s, interval 30 s, 4 probes) so
/// that a vanished peer is noticed without any idle timeout on live connections.
pub fn configure_socket(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let keepalive = TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(KEEPALIVE_PROBES);
    SockRef::from(stream).set_tcp_keepalive(&keepalive)
}

/// What the client and the destination said first.
enum First {
    /// The client's bytes so far decided the protocol.
    Client(Detection, Vec<u8>),
    /// The destination spoke first, or a side closed: an opaque tunnel with these bytes
    /// pending towards each side.
    Opaque {
        to_upstream: Vec<u8>,
        to_client: Vec<u8>,
        /// A reset, or the end of the grace, seen while reading.
        early: Option<Early>,
    },
}

pub(crate) async fn handle(
    client: TcpStream,
    direction: Direction,
    shared: Arc<Shared>,
    _active: Active,
) {
    let started = Instant::now();
    let dst = match shared.original_dst(&client) {
        Ok(dst) if !shared.is_listener(dst) => dst,
        Ok(dst) => {
            shared.metrics().count(direction, Outcome::Loop);
            tracing::debug!(direction = direction.as_str(), original_dst = %dst, "loop, connection closed");
            return;
        }
        Err(e) => {
            shared.metrics().count(direction, Outcome::NoOriginalDst);
            tracing::debug!(direction = direction.as_str(), error = %e, "no original destination, connection closed");
            return;
        }
    };
    // One table read and one lookup per outbound connection, nothing per exchange (spec §7.9).
    let mut route = None;
    let mut relay_decision = None;
    if direction == Direction::Outbound {
        relay_decision = match shared.mesh() {
            None => Some(access::RouteDecision {
                path_kind: Some("relay"),
                decision_reason: Some("mesh_disabled"),
                view_etag: None,
                view_age_ms: None,
            }),
            Some(mesh) => {
                let (view_etag, view_age_ms) = mesh.view_snapshot();
                let reason = match mesh.classify(dst) {
                    Scope::Off => Some("mesh_off"),
                    Scope::Unscoped => Some(if mesh.loaded() { "unscoped" } else { "no_view" }),
                    Scope::InScope => match mesh.route(dst) {
                        Some(backend) => {
                            route = Some((mesh.clone(), backend));
                            None
                        }
                        None => Some(if mesh.is_opaque_port(dst.port()) {
                            "opaque_port"
                        } else if mesh.stale() {
                            "stale_view"
                        } else {
                            "mesh_off"
                        }),
                    },
                };
                Some(access::RouteDecision {
                    path_kind: Some("relay"),
                    decision_reason: reason,
                    view_etag,
                    view_age_ms,
                })
            }
        };
    }
    let mut abort = pin!(shared.aborted());
    let mut client = client;
    let stall = shared.detect_stall();
    // Inbound mesh recognition and mTLS handshake (spec §7.13 "The receiver", MTL steps 7-9).
    if direction == Direction::Inbound
        && let Some(cert_state) = shared.mesh_certificate()
    {
        let plain_ports = shared.mesh_plain_ports();
        match mesh::receiver::accept(
            client,
            dst,
            shared.mesh_tls(),
            &plain_ports,
            cert_state,
            shared.mesh_receiver(),
            started,
            stall,
            abort.as_mut(),
        )
        .await
        {
            mesh::receiver::Inbound::Mesh {
                client,
                peer,
                upstream,
                app_bytes,
            } => {
                handle_mesh_inbound(
                    &shared, client, peer, upstream, app_bytes, dst, started, stall, abort,
                )
                .await;
                return;
            }
            mesh::receiver::Inbound::PlainBanner {
                client: plain_client,
                upstream,
                client_bytes,
            } => {
                shared.metrics().count(direction, Outcome::Ok);
                for socket in [&plain_client, &upstream] {
                    if let Err(e) = shared.prepare_socket(socket) {
                        tracing::debug!(direction = direction.as_str(), %dst, error = %e, "cannot configure socket");
                    }
                }
                let conn = Conn {
                    shared: &shared,
                    direction,
                    dst,
                    started,
                    tls: false,
                    mesh_tls: false,
                    peer: None,
                    sni: None,
                    interception: None,
                    mock: None,
                    balanced: None,
                    counted: false,
                    traffic: "silent",
                    relayed: None,
                    decision: None,
                };
                conn.serve(
                    Served::Tunnel("tcp", client_bytes, Vec::new(), None),
                    Stream::plain(plain_client),
                    Stream::plain(upstream),
                    abort,
                )
                .await;
                return;
            }
            mesh::receiver::Inbound::Plain {
                client: plain_client,
                client_bytes,
                upstream,
                app_bytes,
            } => {
                client = plain_client;
                let upstream = match upstream {
                    Ok(upstream) => upstream,
                    Err(e) => {
                        shared.metrics().count(direction, Outcome::ConnectError);
                        tracing::debug!(direction = direction.as_str(), %dst, error = %e, "connect failed");
                        if let Some(mesh) = shared.mesh().filter(|mesh| mesh.strips()) {
                            refuse::answer(
                                Stream::plain_with_prefix(client, client_bytes),
                                dst,
                                &e,
                                mesh,
                                stall.saturating_sub(started.elapsed()),
                                abort.as_mut(),
                            )
                            .await;
                        }
                        return;
                    }
                };
                shared.metrics().count(direction, Outcome::Ok);
                for socket in [&client, &upstream] {
                    if let Err(e) = shared.prepare_socket(socket) {
                        tracing::debug!(direction = direction.as_str(), %dst, error = %e, "cannot configure socket");
                    }
                }
                let mut conn = Conn {
                    shared: &shared,
                    direction,
                    dst,
                    started,
                    tls: false,
                    mesh_tls: false,
                    peer: None,
                    sni: None,
                    interception: None,
                    mock: None,
                    balanced: None,
                    counted: false,
                    traffic: "tcp",
                    relayed: None,
                    decision: None,
                };
                let mut upstream = upstream;
                let served = if !app_bytes.is_empty() && !could_be_h2_settings(&app_bytes) {
                    conn.traffic = "silent";
                    Served::Tunnel("tcp", client_bytes, app_bytes, None)
                } else if !app_bytes.is_empty() {
                    let mut cl_stream = Stream::plain_with_prefix(client, client_bytes);
                    let found =
                        decrypted_first_bytes(&mut cl_stream, None, true, stall, abort.as_mut())
                            .await;
                    let (served, up_stream) = match found {
                        Decrypted::Found(Detection::Http1, buf) => (
                            Served::Http1(buf),
                            Stream::plain_with_prefix(upstream, app_bytes),
                        ),
                        Decrypted::Found(Detection::H2, buf) => (
                            Served::H2(buf),
                            Stream::plain_with_prefix(upstream, app_bytes),
                        ),
                        Decrypted::Found(Detection::Tls { sni }, buf) => {
                            conn.sni = sni.map(|name| normalise_authority(&name, TLS_PORT));
                            (
                                Served::Tunnel("tls", buf, Vec::new(), None),
                                Stream::plain_with_prefix(upstream, app_bytes),
                            )
                        }
                        Decrypted::Closed(buf, Some(Early::Shutdown)) => (
                            Served::Tunnel("tcp", buf, Vec::new(), Some(Early::Shutdown)),
                            Stream::plain(upstream),
                        ),
                        Decrypted::Closed(buf, _) => (
                            Served::Tunnel("tcp", buf, app_bytes, None),
                            Stream::plain(upstream),
                        ),
                        other => (
                            served_decrypted(other),
                            Stream::plain_with_prefix(upstream, app_bytes),
                        ),
                    };
                    conn.serve(served, cl_stream, up_stream, abort).await;
                    return;
                } else {
                    let first = first_bytes(
                        &mut client,
                        &mut upstream,
                        client_bytes,
                        stall,
                        abort.as_mut(),
                    )
                    .await;
                    match first {
                        First::Client(detection, buf) => match detection {
                            Detection::Http1 => Served::Http1(buf),
                            Detection::H2 => Served::H2(buf),
                            Detection::Tls { sni } => {
                                conn.sni = sni.map(|name| normalise_authority(&name, TLS_PORT));
                                Served::Tunnel("tls", buf, Vec::new(), None)
                            }
                            _ => Served::Tunnel("tcp", buf, Vec::new(), None),
                        },
                        First::Opaque {
                            to_upstream,
                            to_client,
                            early,
                        } => Served::Tunnel("tcp", to_upstream, to_client, early),
                    }
                };
                conn.serve(
                    served,
                    Stream::plain(client),
                    Stream::plain(upstream),
                    abort,
                )
                .await;
                return;
            }
            mesh::receiver::Inbound::Closed => return,
        }
    }
    // In mock mode the sidecar connects only once it knows this is not a mocked connection
    // (spec §8): what it read meanwhile is replayed to the detection below.
    let mut read = Vec::new();
    let mock = match shared.mock() {
        Some(mock) if direction == Direction::Outbound && mock.active() => Some(mock.clone()),
        _ => None,
    };
    // Whether a passthrough entry makes this connection one of discovery's.
    let mut passthrough = false;
    // When the first byte of a passthrough connection arrived: one stall from it (spec §8).
    let mut first_byte = None;
    // The kind of an opaque connection that mock relays (spec §8 "Opaque TCP in mock").
    let mut relaying = None;
    if let Some(mock) = &mock {
        match mock_first(&mut client, mock, dst, stall, MOCK_WAIT, abort.as_mut()).await {
            MockFirst::Route(route) => {
                serve_mock(&shared, mock, dst, started, client, route, abort.as_mut()).await;
                return;
            }
            MockFirst::Passthrough(buf, first) => {
                mock.connection("passthrough");
                passthrough = true;
                read = buf;
                first_byte = Some(first);
            }
            MockFirst::Other(buf) => {
                let kind = if buf.is_empty() {
                    Opaque::Silent
                } else {
                    Opaque::Tcp
                };
                // Opaque traffic carries no name: only the IP entries match it (spec §8).
                let listed = mock.passthrough().matches(None, dst.ip());
                match opaque_action(kind, listed, mock.tcp()) {
                    OpaqueAction::Passthrough => {
                        mock.connection("passthrough");
                        passthrough = true;
                        read = buf;
                    }
                    OpaqueAction::Relay => {
                        relaying = Some(if buf.is_empty() { "silent" } else { "tcp" });
                        read = buf;
                    }
                    OpaqueAction::Close => {
                        refuse_opaque(&shared, mock, dst, started, "tcp", buf.len());
                        return;
                    }
                    OpaqueAction::Wait => {
                        // Never connected: the client's first bytes decide, until the stall
                        // after the accept (30 s by default).
                        let left = stall.saturating_sub(started.elapsed());
                        match mock_first(&mut client, mock, dst, stall, left, abort.as_mut()).await
                        {
                            MockFirst::Route(route) => {
                                serve_mock(
                                    &shared,
                                    mock,
                                    dst,
                                    started,
                                    client,
                                    route,
                                    abort.as_mut(),
                                )
                                .await;
                                return;
                            }
                            MockFirst::Passthrough(buf, _) => {
                                mock.connection("passthrough");
                                passthrough = true;
                                read = buf;
                                // Silent for the 1 s of §8: the byte relay (spec §7.9).
                                route = None;
                                if let Some(d) = relay_decision.as_mut() {
                                    d.decision_reason = Some("passthrough_silent");
                                }
                            }
                            MockFirst::Other(buf) => {
                                refuse_opaque(&shared, mock, dst, started, "silent", buf.len());
                                return;
                            }
                            // Closed, or stalled in an incomplete prefix: still a refused
                            // connection, written and counted once.
                            MockFirst::Gone => {
                                refuse_opaque(&shared, mock, dst, started, "silent", 0);
                                return;
                            }
                        }
                    }
                }
            }
            MockFirst::Gone => return,
        }
    }
    // An in-scope Service is balanced (spec §7.9): what the client sends first decides, so the
    // original destination is not dialled yet. In mock only a passthrough connection is, from
    // the bytes read for §8; one silent for the 1 s of §8 keeps the byte relay ("Passthrough
    // connections in `mock`", #549).
    let route = route.filter(|_| mock.is_none() || (passthrough && !read.is_empty()));
    // Balanced per connection (spec §7.9 "L4 balancing"), and the §5 decision made on the way.
    let mut balanced = None;
    let mut decided = None;
    if let Some((mesh, backend)) = route {
        match mesh_first(
            &mut client,
            std::mem::take(&mut read),
            first_byte,
            stall,
            abort.as_mut(),
        )
        .await
        {
            MeshFirst::Http(h2, buf) => {
                let routed = Routed {
                    mesh,
                    backend,
                    dst,
                    started,
                    tls: None,
                };
                let passthrough = passthrough || listed(&shared, &buf, dst);
                let stream = Stream::plain_with_prefix(client, buf);
                serve_mesh(&shared, routed, stream, h2, passthrough, abort.as_mut()).await;
                return;
            }
            MeshFirst::Relay(buf) => {
                if let Some(d) = relay_decision.as_mut() {
                    d.decision_reason = Some("non_http");
                }
                read = buf;
            }
            MeshFirst::Other(buf) => {
                read = buf;
                match tls_decision(&shared, &read, dst) {
                    // TLS that §5 intercepts is decrypted and re-originated to the pods.
                    Some(Ok(plan)) => {
                        let routed = Routed {
                            mesh,
                            backend,
                            dst,
                            started,
                            tls: None,
                        };
                        let passthrough = passthrough || listed(&shared, &read, dst);
                        serve_mesh_tls(
                            &shared,
                            routed,
                            client,
                            read,
                            plan,
                            passthrough,
                            abort.as_mut(),
                        )
                        .await;
                        return;
                    }
                    other => {
                        decided = other;
                        balanced = Some((mesh, backend));
                    }
                }
            }
            MeshFirst::Gone => return,
        }
    }
    let mut upstream_route = None;
    let connected = match &balanced {
        Some((mesh, backend)) => match mesh.dial(backend, dst).await {
            Ok(dialed) => {
                upstream_route = Some((
                    backend.label.clone(),
                    dialed.upstream,
                    dialed.attempts,
                    dialed.hold,
                ));
                Ok(dialed.stream)
            }
            Err(e) => Err(e.to_string()),
        },
        None => match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(dst)).await {
            Ok(Ok(upstream)) => Ok(upstream),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("connect timeout".to_string()),
        },
    };
    let upstream = match connected {
        Ok(upstream) => upstream,
        Err(error) => {
            shared.metrics().count(direction, Outcome::ConnectError);
            tracing::debug!(direction = direction.as_str(), %dst, %error, "connect failed");
            // A refused app of a meshed pod answers a cleartext HTTP caller (spec §4.1).
            if direction == Direction::Inbound
                && let Some(mesh) = shared.mesh().filter(|mesh| mesh.strips())
            {
                refuse::answer(
                    Stream::plain(client),
                    dst,
                    &error,
                    mesh,
                    stall,
                    abort.as_mut(),
                )
                .await;
            }
            return;
        }
    };
    // The connection counts as a request in flight to its pod until it ends.
    let (balanced, _in_flight) = match upstream_route {
        Some((backend, upstream, attempts, hold)) => (Some((backend, upstream, attempts)), hold),
        None => (None, None),
    };
    shared.metrics().count(direction, Outcome::Ok);
    for socket in [&client, &upstream] {
        if let Err(e) = shared.prepare_socket(socket) {
            tracing::debug!(direction = direction.as_str(), %dst, error = %e, "cannot configure socket");
        }
    }
    let mut conn = Conn {
        shared: &shared,
        direction,
        dst,
        started,
        tls: false,
        mesh_tls: false,
        peer: None,
        sni: None,
        interception: None,
        mock: None,
        balanced,
        counted: false,
        traffic: "tcp",
        relayed: None,
        decision: relay_decision,
    };
    let mut upstream = upstream;
    let first = first_bytes(&mut client, &mut upstream, read, stall, abort.as_mut()).await;
    // The client spoke HTTP or TLS before the destination did: the mock answers, and the
    // destination socket is closed without a byte written to it (spec §8).
    let first = match (first, &mock) {
        (First::Client(detection, mut buf), Some(mock))
            if !passthrough
                && matches!(
                    detection,
                    Detection::Http1 | Detection::H2 | Detection::Tls { .. }
                ) =>
        {
            // With a passthrough list the first request head is read whole (within the
            // stall) to know its authority, as before connecting.
            if matches!(pick(mock, &detection, &buf, dst, true), Pick::More) {
                let deadline = tokio::time::Instant::now() + stall;
                hold_head(&mut client, &mut buf, deadline, abort.as_mut()).await;
            }
            match pick(mock, &detection, &buf, dst, false) {
                Pick::Passthrough => {
                    mock.connection("passthrough");
                    passthrough = true;
                    First::Client(detection, buf)
                }
                _ => {
                    drop(upstream);
                    let route = MockRoute::new(detection, buf);
                    serve_mock(&shared, mock, dst, started, client, route, abort.as_mut()).await;
                    return;
                }
            }
        }
        (first, _) => first,
    };
    if direction == Direction::Outbound
        && !passthrough
        && let (Some(mock), First::Client(detection, buf)) = (shared.mock(), &first)
        && !matches!(pick(mock, detection, buf, dst, false), Pick::Passthrough)
    {
        conn.mock = Some(mock.clone());
    }
    conn.traffic = match (&first, relaying) {
        (_, Some(traffic)) => traffic,
        (First::Opaque { .. }, None) => "silent",
        (First::Client(..), None) => "tcp",
    };
    let served = match first {
        First::Client(detection, buf) => {
            tracing::debug!(direction = direction.as_str(), %dst, ?detection, "protocol detected");
            match detection {
                Detection::Http1 => Served::Http1(buf),
                Detection::H2 => Served::H2(buf),
                Detection::Tls { sni } => {
                    conn.sni = sni.map(|name| normalise_authority(&name, TLS_PORT));
                    if direction == Direction::Outbound {
                        let decided = match decided.take() {
                            Some(decided) => decided,
                            None => decide_tls(&shared, &buf, dst),
                        };
                        match decided {
                            Ok(plan) => {
                                intercept(conn, client, upstream, buf, plan, abort.as_mut()).await;
                                return;
                            }
                            Err(reason) => {
                                shared.tls().count(reason.as_str());
                                conn.interception = Some(reason.as_str());
                            }
                        }
                    }
                    Served::Tunnel("tls", buf, Vec::new(), None)
                }
                _ => Served::Tunnel("tcp", buf, Vec::new(), None),
            }
        }
        First::Opaque {
            to_upstream,
            to_client,
            early,
        } => Served::Tunnel("tcp", to_upstream, to_client, early),
    };
    if let Some(mock) = &mock
        && !passthrough
        && matches!(served, Served::Tunnel(..))
    {
        mock.connection("tunnel");
        conn.relayed = Some(mock.relayed(dst, conn.traffic));
    }
    conn.serve(
        served,
        Stream::plain(client),
        Stream::plain(upstream),
        abort.as_mut(),
    )
    .await;
}

/// A `tcp` or `silent` connection that `refuse` closes (spec §8 "Opaque TCP in mock"): nothing
/// was connected. Written with its `traffic`, and logged once per destination and mode period.
fn refuse_opaque(
    shared: &Arc<Shared>,
    mock: &Mock,
    dst: SocketAddr,
    started: Instant,
    traffic: &'static str,
    bytes_in: usize,
) {
    let conn = Conn {
        shared,
        direction: Direction::Outbound,
        dst,
        started,
        tls: false,
        mesh_tls: false,
        peer: None,
        sni: None,
        interception: None,
        mock: None,
        balanced: None,
        counted: false,
        traffic: "tcp",
        relayed: None,
        decision: None,
    };
    conn.mock_closed_as(mock, "tcp", bytes_in as u64, Some(traffic));
    mock.refused(dst, traffic);
}

/// The §5 decision for a ClientHello in `buf` sent to `dst`.
fn decide_tls(shared: &Shared, buf: &[u8], dst: SocketAddr) -> Result<Plan, Reason> {
    let hello = match parse_client_hello(buf) {
        Parsed::Hello(hello) => hello,
        _ => ClientHello::default(),
    };
    if shared.mock().is_some_and(Mock::silent) {
        Err(Reason::ModeNone)
    } else {
        shared.tls().decide(&hello, dst)
    }
}

/// The §5 decision when `buf` starts a TLS connection, `None` for anything else.
fn tls_decision(shared: &Shared, buf: &[u8], dst: SocketAddr) -> Option<Result<Plan, Reason>> {
    matches!(detect(buf), Detection::Tls { .. }).then(|| decide_tls(shared, buf, dst))
}

/// Whether `MIMIC_MOCK_PASSTHROUGH` lists the connection whose first bytes are `buf`, with the
/// key of §8: the authority of the first request, the SNI of a ClientHello (spec §7.9).
fn listed(shared: &Shared, buf: &[u8], dst: SocketAddr) -> bool {
    shared
        .mock()
        .is_some_and(|mock| matches!(pick(mock, &detect(buf), buf, dst, false), Pick::Passthrough))
}

/// An in-scope connection the mesh balances.
struct Routed {
    mesh: MeshState,
    backend: Arc<Backend>,
    dst: SocketAddr,
    started: Instant,
    /// Set when the app's TLS was intercepted: how TLS is spoken to the pods.
    tls: Option<TlsRoute>,
}

/// The TLS side of a routed connection (spec §7.9 "Intercepted TLS").
struct TlsRoute {
    origin: Arc<Origin>,
    /// The SNI the app sent, as the authority of its exchanges.
    sni: Option<String>,
}

/// Serves a connection per request over the pods of its Service (spec §7.9); `client` starts
/// with the bytes already read. `passthrough`: the connection matches `MIMIC_MOCK_PASSTHROUGH`,
/// decided once (spec §7.9 "Passthrough connections in `mock`").
async fn serve_mesh(
    shared: &Arc<Shared>,
    routed: Routed,
    client: Stream,
    h2: bool,
    passthrough: bool,
    abort: Pin<&mut (impl Future<Output = ()> + Send)>,
) {
    let direction = Direction::Outbound;
    let Routed {
        mesh,
        backend,
        dst,
        started,
        tls,
    } = routed;
    shared.metrics().count(direction, Outcome::Ok);
    if let Err(e) = shared.prepare_socket(client.socket().tcp()) {
        tracing::debug!(direction = direction.as_str(), %dst, error = %e, "cannot configure socket");
    }
    let conn = Conn {
        shared,
        direction,
        dst,
        started,
        tls: tls.is_some(),
        mesh_tls: false,
        peer: None,
        sni: tls.as_ref().and_then(|t| t.sni.clone()),
        interception: None,
        mock: None,
        balanced: None,
        counted: false,
        traffic: "tcp",
        relayed: None,
        decision: None,
    };
    let origin = tls.map(|t| t.origin);
    shared.proxy().connection(
        direction,
        if h2 { "h2" } else { "http1" },
        &conn.authority(false),
    );
    // A passthrough destination is never mocked (spec §8), as on the byte relay.
    let mock = shared.mock().filter(|_| !passthrough).cloned();
    let serving = Serving::new(
        mesh.clone(),
        backend.clone(),
        conn.ctx(),
        shared.discovery().cloned(),
        origin.clone(),
        mock,
    );
    let mut abort = abort;
    match mesh::serve(serving, client, h2, shared.stopped(), abort.as_mut()).await {
        Ok(mesh::Ended::Closed) => {}
        // An `Upgrade` or `CONNECT` request left `hyper` (spec §4.1 limit 8): a pod is chosen
        // for it and the connection goes on as the byte relay, the head as received.
        Ok(mesh::Ended::Leave { client, head }) => {
            let (upstream, hold) = match &origin {
                None => match mesh.dial(&backend, dst).await {
                    Ok(dialed) => (
                        Ok((Stream::plain(dialed.stream), dialed.upstream)),
                        dialed.hold,
                    ),
                    Err(e) => (Err(e), None),
                },
                Some(origin) => match mesh.dial_tls(&backend, dst, origin).await {
                    Ok(dialed) => (Ok((dialed.stream, dialed.upstream)), dialed.hold),
                    Err(e) => (Err(e), None),
                },
            };
            let _in_flight = hold;
            match upstream {
                Ok((upstream, at)) => {
                    mesh.router().pools.close_idle(at);
                    let conn = Conn {
                        counted: true,
                        ..conn
                    };
                    if let Err(e) = shared.prepare_socket(upstream.socket().tcp()) {
                        tracing::debug!(direction = direction.as_str(), %dst, error = %e, "cannot configure socket");
                    }
                    conn.serve(Served::Http1(head), client, upstream, abort)
                        .await;
                }
                Err(e) => {
                    // The app asked for an upgrade and gets a closed connection: said at warn.
                    tracing::warn!(
                        target: "access",
                        direction = direction.as_str(),
                        protocol = "http1",
                        %dst,
                        backend = &*backend.label,
                        upgrade = true,
                        result = "connect_error",
                        error = %e,
                        "upgrade connect failed"
                    );
                }
            }
        }
        Err(e) => {
            tracing::debug!(direction = direction.as_str(), %dst, error = %e, "mesh connection ended");
        }
    }
}

/// An in-scope connection whose TLS §5 intercepts (spec §7.9 "Intercepted TLS"): the app's
/// handshake is answered at once, with the ALPN protocol the sidecar chooses, since no pod was
/// connected yet; the decrypted requests go to the pods over TLS verified against the name
/// the app called (its SNI, else the Service name), never the IP. `passthrough` is decided by the
/// SNI, never by the decrypted bytes (spec §7.9).
async fn serve_mesh_tls(
    shared: &Arc<Shared>,
    routed: Routed,
    client: TcpStream,
    hello: Vec<u8>,
    plan: Plan,
    passthrough: bool,
    abort: Pin<&mut (impl Future<Output = ()> + Send)>,
) {
    let mut abort = abort;
    let (direction, dst) = (Direction::Outbound, routed.dst);
    let tls = shared.tls();
    let service = service_name(&routed.backend.service);
    let alpn = plan.mesh_alpn();
    let origin = match tls.origin(&plan, &service, alpn).await {
        Ok(origin) => Arc::new(origin),
        Err(e) => {
            tracing::warn!(target: "tls", %dst, error = %e, "cannot prepare the TLS to the pods");
            return;
        }
    };
    let sni = plan.sni().map(|name| normalise_authority(name, TLS_PORT));
    let conn = Conn {
        shared,
        direction,
        dst,
        started: routed.started,
        tls: true,
        mesh_tls: false,
        peer: None,
        sni: sni.clone(),
        interception: None,
        mock: None,
        balanced: None,
        counted: false,
        traffic: "tcp",
        relayed: None,
        decision: None,
    };
    let accepted = tls
        .accept(client, hello, &plan, alpn.map(<[u8]>::to_vec))
        .await;
    let client = match accepted {
        Ok(client) => client,
        Err(AcceptError::Rejected) => {
            // The client gave up on this connection; the next one is balanced untouched.
            tracing::debug!(direction = direction.as_str(), %dst, "client rejected the certificate");
            tls.passthrough(&plan, Reason::ClientRejected, dst);
            if let Some(tap) = shared.discovery() {
                tap.tunnel("tls_client_rejected", dst, false, sni, None);
            }
            return;
        }
        Err(AcceptError::Failed(e)) => {
            tracing::debug!(direction = direction.as_str(), %dst, error = %e, "handshake with the client failed");
            return;
        }
    };
    tls.count("intercepted");
    let mut client = Stream::tls(client.into());
    let routed = Routed {
        tls: Some(TlsRoute { origin, sni }),
        ..routed
    };
    if alpn == Some(b"h2") {
        serve_mesh(shared, routed, client, true, passthrough, abort.as_mut()).await;
        return;
    }
    // A client that agreed no ALPN may speak anything: what it sends first decides, and a
    // silent one is a server-first protocol (below).
    let stall = shared.detect_stall();
    let found =
        decrypted_first_bytes(&mut client, None, alpn.is_none(), stall, abort.as_mut()).await;
    match found {
        Decrypted::Found(detected @ (Detection::Http1 | Detection::H2), buf) => {
            let h2 = detected == Detection::H2;
            let stream = client.with_prefix(buf);
            serve_mesh(shared, routed, stream, h2, passthrough, abort.as_mut()).await;
        }
        found => {
            // Not HTTP: one pod, over TLS verified as above, and the bytes relayed.
            let Routed {
                mesh, backend, tls, ..
            } = routed;
            let Some(TlsRoute { origin, sni }) = tls else {
                return;
            };
            let dialed = match mesh.dial_tls(&backend, dst, &origin).await {
                Ok(dialed) => dialed,
                Err(e) => {
                    if is_tls_error(&e) {
                        tracing::warn!(upstream = %dst, tls_error = %e, "tls verification failed");
                    }
                    shared.metrics().count(direction, Outcome::ConnectError);
                    tracing::debug!(direction = direction.as_str(), %dst, error = %e, "connect failed");
                    return;
                }
            };
            shared.metrics().count(direction, Outcome::Ok);
            let _in_flight = dialed.hold;
            let mut upstream = dialed.stream;
            let found = match found {
                // The client was silent: the pod may speak first (a banner).
                Decrypted::Closed(buf, Some(Early::Failed(Side::Client, e)))
                    if buf.is_empty() && e.kind() == io::ErrorKind::TimedOut =>
                {
                    decrypted_first_bytes(
                        &mut client,
                        Some(&mut upstream),
                        false,
                        stall,
                        abort.as_mut(),
                    )
                    .await
                }
                found => found,
            };
            let conn = Conn {
                sni,
                balanced: Some((backend.label.clone(), dialed.upstream, dialed.attempts)),
                ..conn
            };
            conn.serve(served_decrypted(found), client, upstream, abort)
                .await;
        }
    }
}

/// `<name>.<namespace>.svc` for the `<namespace>/<name>` key of a Service.
fn service_name(key: &str) -> String {
    match key.split_once('/') {
        Some((namespace, name)) => format!("{name}.{namespace}.svc"),
        None => key.to_string(),
    }
}

/// What the client of an in-scope connection said first.
enum MeshFirst {
    /// Cleartext HTTP the mesh balances: `true` for HTTP/2, and the bytes read.
    Http(bool, Vec<u8>),
    /// A protocol that is not cleartext HTTP (TLS, client-first TCP): balanced per connection,
    /// with the bytes read, to detect again once connected.
    Other(Vec<u8>),
    /// What stays on the byte relay to the original destination: a silent client (a
    /// server-first protocol), an incomplete prefix, a first `Upgrade` or `CONNECT`: the bytes
    /// read so far (possibly none).
    Relay(Vec<u8>),
    /// The client closed, failed or was told to stop: nothing is dialled.
    Gone,
}

/// Waits for the first bytes of the client without connecting: at most [`MESH_WAIT`] for the
/// first byte (after that the byte relay connects and detects a server-first protocol), then the usual stall of an incomplete prefix, and for
/// an HTTP/1 request until its head is whole. `buf` holds the bytes already read (§8 in mock):
/// they come first, are not read again and not dropped, and the stall runs from `first`, when
/// the first of them arrived.
async fn mesh_first(
    client: &mut (impl AsyncRead + Unpin),
    mut buf: Vec<u8>,
    first: Option<Instant>,
    stall: Duration,
    abort: impl Future<Output = ()>,
) -> MeshFirst {
    let mut abort = pin!(abort);
    let silent = tokio::time::sleep(MESH_WAIT);
    let mut silent = pin!(silent);
    let start = first.map_or_else(tokio::time::Instant::now, tokio::time::Instant::from_std);
    let deadline = tokio::time::sleep_until(start + stall);
    let mut deadline = pin!(deadline);
    // The length of `buf` when `head_kind` last looked at it (MSH-97).
    let mut scanned = 0usize;
    let mut detector = Detector::default();
    loop {
        if !buf.is_empty() {
            match detector.detect(&buf) {
                Detection::NeedMore => {}
                Detection::H2 => return MeshFirst::Http(true, buf),
                Detection::Http1 => {
                    let head = mesh::head_kind(&buf, scanned.saturating_sub(3));
                    scanned = buf.len();
                    match head {
                        mesh::Head::Partial => {}
                        mesh::Head::Relay => return MeshFirst::Relay(buf),
                        mesh::Head::Routed => return MeshFirst::Http(false, buf),
                    }
                }
                _ => return MeshFirst::Other(buf),
            }
            if buf.len() >= DETECT_LIMIT {
                return MeshFirst::Relay(buf);
            }
        }
        let mut chunk = [0u8; READ_CHUNK];
        let want = READ_CHUNK.min(DETECT_LIMIT.saturating_sub(buf.len()).max(1));
        tokio::select! {
            () = &mut silent, if buf.is_empty() => return MeshFirst::Relay(buf),
            () = &mut deadline, if !buf.is_empty() => return MeshFirst::Relay(buf),
            read = client.read(&mut chunk[..want]) => match read {
                Ok(n) if n > 0 => {
                    if buf.is_empty() {
                        deadline.as_mut().reset(tokio::time::Instant::now() + stall);
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                _ => return MeshFirst::Gone,
            },
            () = &mut abort => return MeshFirst::Gone,
        }
    }
}

/// What the mock does with a connection whose first bytes are HTTP or TLS.
enum MockRoute {
    /// An HTTP/1.x request line or the HTTP/2 preface (`true`), the bytes read, and when the
    /// first one arrived.
    Http(bool, Vec<u8>, Instant),
    /// A TLS ClientHello, with its SNI and the bytes read: answered by the mock (spec §5).
    Tls(Option<String>, Vec<u8>),
}

impl MockRoute {
    fn new(detection: Detection, buf: Vec<u8>) -> MockRoute {
        MockRoute::at(detection, buf, Instant::now())
    }

    fn at(detection: Detection, buf: Vec<u8>, first: Instant) -> MockRoute {
        match detection {
            Detection::Tls { sni } => MockRoute::Tls(sni, buf),
            detection => MockRoute::Http(detection == Detection::H2, buf, first),
        }
    }
}

/// Serves a mocked connection (HTTP or intercepted TLS), with no connection to the destination.
async fn serve_mock(
    shared: &Arc<Shared>,
    mock: &Mock,
    dst: SocketAddr,
    started: Instant,
    client: TcpStream,
    route: MockRoute,
    mut abort: Pin<&mut (impl Future<Output = ()> + Send)>,
) {
    let direction = Direction::Outbound;
    shared.metrics().count(direction, Outcome::Ok);
    if let Err(e) = shared.prepare_socket(&client) {
        tracing::debug!(direction = direction.as_str(), %dst, error = %e, "cannot configure socket");
    }
    let mut conn = Conn {
        shared,
        direction,
        dst,
        started,
        tls: false,
        mesh_tls: false,
        peer: None,
        sni: None,
        interception: None,
        mock: None,
        balanced: None,
        counted: false,
        traffic: "tcp",
        relayed: None,
        decision: None,
    };
    match route {
        MockRoute::Http(h2, buf, first) => {
            mock.connection("mocked");
            let protocol = if h2 { "h2" } else { "http1" };
            shared
                .proxy()
                .connection(direction, protocol, &dst.to_string());
            let stream = Stream::plain_with_prefix(client, buf);
            if h2 {
                mock.serve_h2(conn.ctx(), stream, shared.stopped(), abort.as_mut())
                    .await;
            } else {
                mock.serve_http1(conn.ctx(), stream, first, shared.stopped(), abort.as_mut())
                    .await;
            }
        }
        MockRoute::Tls(sni, buf) => {
            conn.sni = sni.map(|name| normalise_authority(&name, TLS_PORT));
            mock_tls(conn, mock, client, buf, abort.as_mut()).await;
        }
    }
}

/// Whether a connection whose first bytes are `detection` is mocked or passed through
/// (`MIMIC_MOCK_PASSTHROUGH`, spec §8), or needs more bytes to tell.
enum Pick {
    Mock,
    Passthrough,
    More,
}

/// With `wait_head`, an HTTP/1 connection is undecided (the caller still waits for its head).
fn pick(mock: &Mock, detection: &Detection, buf: &[u8], dst: SocketAddr, wait_head: bool) -> Pick {
    let list = mock.passthrough();
    if list.is_empty() {
        return Pick::Mock;
    }
    let matched = match detection {
        Detection::Tls { sni } => list.matches(sni.as_deref(), dst.ip()),
        Detection::Http1 => {
            if list.matches(None, dst.ip()) {
                return Pick::Passthrough;
            }
            if wait_head {
                return Pick::More;
            }
            match http1_request_host(buf) {
                Some(host) => match host.parse::<IpAddr>() {
                    Ok(ip) => list.matches(None, ip),
                    Err(_) => list.matches(Some(&host), dst.ip()),
                },
                None => false,
            }
        }
        _ => list.matches(None, dst.ip()),
    };
    if matched {
        Pick::Passthrough
    } else {
        Pick::Mock
    }
}

/// The tunnel kind of an outbound opaque connection (spec §6.1): `tls_<reason>` when §5 passed
/// it through, else `tcp`.
fn tunnel_kind(interception: Option<&str>) -> &'static str {
    match interception {
        Some("excluded") => "tls_excluded",
        Some("no_ca") => "tls_no_ca",
        Some("unsupported") => "tls_unsupported",
        Some("upstream_untrusted") => "tls_upstream_untrusted",
        Some("client_cert_requested") => "tls_client_cert_requested",
        Some("client_rejected") => "tls_client_rejected",
        _ => "tcp",
    }
}

/// Reads from `client` until `buf` holds a whole HTTP/1 request head, the detection limit is
/// reached, or `deadline` passes, the client ends or the connection is aborted.
async fn hold_head(
    client: &mut TcpStream,
    buf: &mut Vec<u8>,
    deadline: tokio::time::Instant,
    abort: impl Future<Output = ()>,
) {
    let mut abort = pin!(abort);
    let deadline = tokio::time::sleep_until(deadline);
    let mut deadline = pin!(deadline);
    let mut ended = head_ended(buf, 0);
    while !ended && buf.len() < DETECT_LIMIT {
        let mut chunk = [0u8; READ_CHUNK];
        let want = READ_CHUNK.min(DETECT_LIMIT - buf.len());
        tokio::select! {
            () = &mut deadline => return,
            read = client.read(&mut chunk[..want]) => match read {
                Ok(n) if n > 0 => {
                    let old = buf.len();
                    buf.extend_from_slice(&chunk[..n]);
                    ended = head_ended(buf, old);
                }
                _ => return,
            },
            () = &mut abort => return,
        }
    }
}

/// What the client said first on an outbound connection in mock mode, before any connection
/// to the destination.
enum MockFirst {
    /// Served by the mock.
    Route(MockRoute),
    /// Handled as in discovery (`MIMIC_MOCK_PASSTHROUGH`): the bytes read, to detect again once
    /// connected, and when the first one arrived.
    Passthrough(Vec<u8>, Instant),
    /// Anything else: the bytes read so far (possibly none), to detect again once connected.
    Other(Vec<u8>),
    /// The client closed, failed or was told to stop: nothing is dialled.
    Gone,
}

/// Waits for the first bytes of the client without connecting (spec §8): at most `wait` for
/// the first byte ([`MOCK_WAIT`] for a server-first protocol), then the usual stall of an
/// incomplete prefix.
async fn mock_first(
    client: &mut TcpStream,
    mock: &Mock,
    dst: SocketAddr,
    stall: Duration,
    wait: Duration,
    abort: impl Future<Output = ()>,
) -> MockFirst {
    let mut abort = pin!(abort);
    let mut buf = Vec::new();
    let mut first = None;
    let silent = tokio::time::sleep(wait);
    let mut silent = pin!(silent);
    // One deadline from the first byte, not one per read: a client trickling bytes is cut too.
    let deadline = tokio::time::sleep(stall);
    let mut deadline = pin!(deadline);
    let mut detector = Detector::default();
    // The end of the first head has arrived (PRX-34: searched in the new bytes only).
    let mut ended = false;
    loop {
        let mut chunk = [0u8; READ_CHUNK];
        let want = READ_CHUNK.min(DETECT_LIMIT.saturating_sub(buf.len()).max(1));
        tokio::select! {
            () = &mut silent, if buf.is_empty() => return MockFirst::Other(buf),
            () = &mut deadline, if !buf.is_empty() => {
                // An HTTP/1 head still incomplete: decided on what it holds, and the mock's own
                // header timeout deals with the rest. Any other incomplete prefix is reset.
                let detection = detect(&buf);
                if !matches!(detection, Detection::Http1) {
                    return MockFirst::Gone;
                }
                if matches!(pick(mock, &detection, &buf, dst, false), Pick::Passthrough) {
                    return MockFirst::Passthrough(buf, first.unwrap_or_else(Instant::now));
                }
                return MockFirst::Route(MockRoute::Http(
                    false,
                    buf,
                    first.unwrap_or_else(Instant::now),
                ));
            }
            read = client.read(&mut chunk[..want]) => match read {
                Ok(n) if n > 0 => {
                    if first.is_none() {
                        first = Some(Instant::now());
                        deadline.as_mut().reset(tokio::time::Instant::now() + stall);
                    }
                    let old = buf.len();
                    buf.extend_from_slice(&chunk[..n]);
                    ended |= head_ended(&buf, old);
                    let detection = detector.detect(&buf);
                    if matches!(detection, Detection::NeedMore) {
                        continue;
                    }
                    if !matches!(detection, Detection::Http1 | Detection::H2 | Detection::Tls { .. }) {
                        return MockFirst::Other(buf);
                    }
                    let wait_head = !ended && buf.len() < DETECT_LIMIT;
                    match pick(mock, &detection, &buf, dst, wait_head) {
                        Pick::More => {}
                        Pick::Passthrough => {
                            return MockFirst::Passthrough(buf, first.unwrap_or_else(Instant::now));
                        }
                        Pick::Mock => {
                            let at = first.unwrap_or_else(Instant::now);
                            return MockFirst::Route(MockRoute::at(detection, buf, at));
                        }
                    }
                }
                _ => return MockFirst::Gone,
            },
            () = &mut abort => return MockFirst::Gone,
        }
    }
}

/// What the first bytes decided, to relay.
enum Served {
    Http1(Vec<u8>),
    H2(Vec<u8>),
    /// An opaque tunnel of this protocol, with the bytes pending towards each side.
    Tunnel(&'static str, Vec<u8>, Vec<u8>, Option<Early>),
}

/// One connection being served.
struct Conn<'a> {
    shared: &'a Arc<Shared>,
    direction: Direction,
    dst: SocketAddr,
    started: Instant,
    /// The streams are the decrypted ones of an interception (spec §5).
    tls: bool,
    /// The inbound stream is decrypted by mesh mTLS (spec §7.13).
    mesh_tls: bool,
    /// Application identity of the mesh peer (`<namespace>/<application>`), when `mesh_tls`.
    peer: Option<String>,
    /// The normalised SNI of a TLS connection, when there is one.
    sni: Option<String>,
    /// Why an outbound TLS connection is not intercepted.
    interception: Option<&'static str>,
    /// Set on a forwarded outbound connection that follows a switch to mock (spec §8
    /// "Switching"); not on `MIMIC_MOCK_PASSTHROUGH` ones, nor on non-HTTP cleartext tunnels.
    mock: Option<Mock>,
    /// Balanced per connection (spec §7.9 "L4 balancing"): the Service port, where it went and
    /// the connects it took.
    balanced: Option<(Arc<str>, SocketAddr, u32)>,
    /// The connection was counted in the connection metrics already (one that left `hyper`).
    counted: bool,
    /// An opaque cleartext tunnel: `tcp` (the client spoke first) or `silent` (#608).
    traffic: &'static str,
    /// The mode period in which the tunnel was counted as a relayed connection (spec §8
    /// "Relayed connections").
    relayed: Option<u64>,
    /// Outbound routing decision when relaying outside the mesh HTTP server (#969).
    decision: Option<access::RouteDecision>,
}

impl Conn<'_> {
    /// The load marker check, on inbound connections (spec §7.8).
    fn load(&self) -> Option<&Marker> {
        self.shared
            .load()
            .filter(|_| self.direction == Direction::Inbound)
    }

    /// The mesh state when this inbound side removes the `x-mimic-*` fields of its app's
    /// responses (spec §4.1 "Mimic fields of app responses").
    fn strip(&self) -> Option<MeshState> {
        self.shared
            .mesh()
            .filter(|_| self.direction == Direction::Inbound)
            .cloned()
    }

    fn ctx(&self) -> Ctx {
        Ctx {
            direction: self.direction,
            dst: self.dst,
            tls: self.tls,
            mesh_tls: self.mesh_tls,
            peer: self.peer.clone(),
            sni: self.sni.clone(),
            proxy: self.shared.proxy().clone(),
            aborted: self.shared.abort_flag(),
            refusals: self.shared.refusals().clone(),
            decision: self.decision.clone(),
        }
    }

    /// The `authority` of the connection metrics: the SNI of a decrypted connection and of a
    /// tunnel, the destination of a clear HTTP connection (as always).
    fn authority(&self, tunnel: bool) -> String {
        match &self.sni {
            Some(sni) if tunnel || self.tls => sni.clone(),
            _ => self.dst.to_string(),
        }
    }

    async fn serve(
        &self,
        served: Served,
        mut client: Stream,
        mut upstream: Stream,
        mut abort: Pin<&mut (impl Future<Output = ()> + Send)>,
    ) {
        let (direction, dst) = (self.direction, self.dst);
        let proxy = self.shared.proxy();
        let (protocol, to_upstream, to_client, early) = match served {
            Served::Http1(buf) => {
                if !self.counted {
                    proxy.connection(direction, "http1", &self.authority(false));
                }
                // At the end of the grace the relay closes both sockets, and the exchanges
                // still open write their `shutdown` line.
                // The exchanges the deployment serves, and those it sends, decrypted or not
                // (spec §6, §6.1).
                let tap = self.shared.discovery();
                let watch = self.load().map(|marker| {
                    Watch::new(marker.clone(), tap.cloned(), self.shared.detect_stall())
                });
                let mut tracker = Http1Tracker::new(self.ctx())
                    .with_tap(tap.cloned())
                    .with_watch(watch.clone());
                let relayed = http1::relay_with(
                    &mut client,
                    &mut upstream,
                    buf,
                    tap.is_some(),
                    self.mock.clone(),
                    watch,
                    self.strip()
                        .map(|mesh| Inbound::new(mesh, RefusalLog::new(self.ctx(), tap.cloned()))),
                    self.shared.detect_stall(),
                    Some(proxy.overhead_histogram(direction)),
                    (direction == Direction::Inbound)
                        .then(|| proxy.delivered(false, self.mesh_tls).clone()),
                    |event| tracker.event(event),
                    self.shared.stopped(),
                    abort.as_mut(),
                )
                .await;
                tracker.finish(relayed.outcome, relayed.partial_body);
                if let Some(e) = &relayed.error {
                    tracing::debug!(direction = direction.as_str(), %dst, error = %e, "http relay ended");
                }
                if let Some(refused) = relayed.refused {
                    // Refused by the load marker or the admission (spec §4.1): answered by this
                    // side after the earlier answers; nothing of it reached the app, whose
                    // connection is closed with it.
                    let answer = refused.answer();
                    refuse::close_with(
                        &mut client,
                        &mut upstream,
                        answer.as_bytes(),
                        abort.as_mut(),
                    )
                    .await;
                    return;
                }
                if let Some(mock) = &self.mock {
                    if relayed.outcome == access::Outcome::MockClosed {
                        mock.connection("closed");
                    }
                    if let Some((bytes, first)) = relayed.handover {
                        // The destination connection is closed; the client's next request and
                        // all after it are the mock's (spec §8 "Switching").
                        drop(upstream);
                        mock.connection("mocked");
                        mock.serve_http1(
                            self.ctx(),
                            client.with_prefix(bytes),
                            first,
                            self.shared.stopped(),
                            abort.as_mut(),
                        )
                        .await;
                        return;
                    }
                }
                if relayed.outcome == access::Outcome::Shutdown {
                    tracing::debug!(direction = direction.as_str(), %dst, unanswered = relayed.unanswered, "http relay closed at the end of the grace");
                }
                return;
            }
            Served::H2(buf) => {
                proxy.connection(direction, "h2", &self.authority(false));
                let tap = self.shared.discovery();
                let relayed = tokio::select! {
                    r = h2::relay_with(client, upstream, buf, self.ctx(), (tap.cloned(), self.mock.clone(), self.load().cloned(), self.strip()), self.shared.stopped()) => r,
                    () = abort.as_mut() => Ok(()),
                };
                if let Err(e) = relayed {
                    tracing::debug!(direction = direction.as_str(), %dst, error = %e, "h2 relay ended");
                }
                return;
            }
            Served::Tunnel(protocol, to_upstream, to_client, early) => {
                (protocol, to_upstream, to_client, early)
            }
        };
        proxy.connection(direction, protocol, &self.authority(true));
        // Counted once its kind is decided (spec §6.1).
        if direction == Direction::Outbound
            && let Some(tap) = self.shared.discovery()
        {
            let kind = tunnel_kind(self.interception);
            tap.tunnel(kind, dst, self.tls, self.sni.clone(), None);
        }
        // TLS passed through and decrypted opaque streams are not kept by the mock; non-HTTP
        // cleartext tunnels are (spec §8 "Switching"), unless the policy is `refuse` and no
        // passthrough IP entry matches them (#608).
        let closes = self.mock.as_ref().filter(|_| protocol == "tls" || self.tls);
        let refusable = self
            .shared
            .mock()
            .filter(|_| direction == Direction::Outbound && protocol == "tcp" && !self.tls)
            .filter(|mock| !mock.passthrough().matches(None, dst.ip()));
        let tunnelled = opaque::tunnel(
            &mut client,
            &mut upstream,
            to_upstream,
            to_client,
            early,
            abort.as_mut(),
            async {
                match (closes, refusable) {
                    (Some(mock), _) => mock.entered().await,
                    (None, Some(mock)) => mock.guard_tunnel(dst, self.traffic, self.relayed).await,
                    (None, None) => std::future::pending().await,
                }
            },
        )
        .await;
        if tunnelled.outcome == access::Outcome::MockClosed
            && let Some(mock) = closes.or(refusable)
        {
            mock.connection("closed");
        }
        if let Some(e) = &tunnelled.error {
            tracing::debug!(direction = direction.as_str(), %dst, error = %e, "tunnel ended");
        }
        proxy.bytes(
            direction,
            protocol,
            tunnelled.to_upstream,
            tunnelled.to_client,
        );
        access::connection(&access::Connection {
            direction,
            protocol,
            dst,
            sni: self.sni.clone(),
            mesh_tls: self.mesh_tls,
            peer: self.peer.clone(),
            interception: self.interception,
            outcome: tunnelled.outcome,
            duration: self.started.elapsed(),
            bytes_in: tunnelled.to_upstream,
            bytes_out: tunnelled.to_client,
            backend: self
                .balanced
                .as_ref()
                .map(|(backend, ..)| backend.to_string()),
            upstream: self.balanced.as_ref().map(|(_, upstream, _)| *upstream),
            attempts: self.balanced.as_ref().map(|(.., attempts)| *attempts),
            traffic: None,
        });
    }
}

/// An outbound TLS connection the sidecar intercepts (spec §5): the handshake with the
/// destination first, then the client's, then the decrypted streams go through the same
/// detection and relays as cleartext.
async fn intercept(
    mut conn: Conn<'_>,
    client: TcpStream,
    upstream: TcpStream,
    hello: Vec<u8>,
    plan: Plan,
    mut abort: Pin<&mut (impl Future<Output = ()> + Send)>,
) {
    let (direction, dst) = (conn.direction, conn.dst);
    let tls = conn.shared.tls();
    let upstream = match tls.connect(upstream, &plan).await {
        Ok(upstream) => upstream,
        Err(ConnectError::Reason(reason)) => {
            // Pass through: a fresh connection receives the ClientHello again, untouched.
            tls.passthrough(&plan, reason, dst);
            conn.interception = Some(reason.as_str());
            let fresh = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(dst)).await {
                Ok(Ok(fresh)) => fresh,
                _ => {
                    tracing::debug!(direction = direction.as_str(), %dst, "pass-through connect failed");
                    return;
                }
            };
            if let Err(e) = conn.shared.prepare_socket(&fresh) {
                tracing::debug!(direction = direction.as_str(), %dst, error = %e, "cannot configure socket");
            }
            let served = Served::Tunnel("tls", hello, Vec::new(), None);
            conn.serve(served, Stream::plain(client), Stream::plain(fresh), abort)
                .await;
            return;
        }
        Err(ConnectError::Io(e)) => {
            // The client sees what the destination did, and nothing is remembered.
            tracing::debug!(direction = direction.as_str(), %dst, error = %e, "handshake with the destination failed");
            opaque::abort(&client);
            return;
        }
    };
    let alpn = upstream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
    let alpn_agreed = alpn.is_some();
    let client = match tls.accept(client, hello, &plan, alpn).await {
        Ok(client) => client,
        Err(AcceptError::Rejected) => {
            // The client gave up on this connection; the next one passes through.
            tracing::debug!(direction = direction.as_str(), %dst, "client rejected the certificate");
            tls.passthrough(&plan, Reason::ClientRejected, dst);
            if let Some(tap) = conn.shared.discovery() {
                tap.tunnel("tls_client_rejected", dst, false, conn.sni.clone(), None);
            }
            return;
        }
        Err(AcceptError::Failed(e)) => {
            // A reset, a timeout: nothing is learned about the client's trust.
            tracing::debug!(direction = direction.as_str(), %dst, error = %e, "handshake with the client failed");
            return;
        }
    };
    tls.count("intercepted");
    conn.tls = true;
    let (mut client, mut upstream) = (Stream::tls(client.into()), Stream::tls(upstream.into()));
    // With an ALPN protocol agreed, the client speaks first (an h2 destination sends SETTINGS
    // at once, which is not a banner); without, a destination that speaks first is a banner
    // protocol and its bytes make an opaque tunnel.
    let banner_watch = (!alpn_agreed).then_some(&mut upstream);
    let stall = conn.shared.detect_stall();
    let found =
        decrypted_first_bytes(&mut client, banner_watch, false, stall, abort.as_mut()).await;
    conn.serve(served_decrypted(found), client, upstream, abort)
        .await;
}

/// What a decrypted connection is served as, once its first bytes were detected.
fn served_decrypted(found: Decrypted) -> Served {
    match found {
        Decrypted::Found(Detection::Http1, buf) => Served::Http1(buf),
        Decrypted::Found(Detection::H2, buf) => Served::H2(buf),
        Decrypted::Found(_, buf) => Served::Tunnel("tcp", buf, Vec::new(), None),
        Decrypted::Closed(buf, early) => Served::Tunnel("tcp", buf, Vec::new(), early),
        Decrypted::Upstream(buf, to_client, early) => Served::Tunnel("tcp", buf, to_client, early),
    }
}

/// Serves an authenticated inbound mesh TLS 1.3 connection (§7.13 "After the handshake", MTL-16).
#[allow(clippy::too_many_arguments)]
async fn handle_mesh_inbound(
    shared: &Arc<Shared>,
    client: Stream,
    peer: String,
    upstream: Result<TcpStream, String>,
    app_bytes: Vec<u8>,
    dst: SocketAddr,
    started: Instant,
    stall: Duration,
    mut abort: Pin<&mut (impl Future<Output = ()> + Send)>,
) {
    let direction = Direction::Inbound;
    let upstream = match upstream {
        Ok(upstream) => upstream,
        Err(error) => {
            shared.metrics().count(direction, Outcome::ConnectError);
            tracing::debug!(direction = direction.as_str(), %dst, %peer, %error, "mesh inbound connect failed");
            if let Some(mesh) = shared.mesh().filter(|mesh| mesh.strips()) {
                refuse::answer(client, dst, &error, mesh, stall, abort.as_mut()).await;
            }
            return;
        }
    };
    shared.metrics().count(direction, Outcome::Ok);
    if let Err(e) = shared.prepare_socket(client.socket().tcp()) {
        tracing::debug!(direction = direction.as_str(), %dst, error = %e, "cannot configure mesh client socket");
    }
    if let Err(e) = shared.prepare_socket(&upstream) {
        tracing::debug!(direction = direction.as_str(), %dst, error = %e, "cannot configure app socket");
    }
    let mut client = client;
    let mut conn = Conn {
        shared,
        direction,
        dst,
        started,
        tls: false,
        mesh_tls: true,
        peer: Some(peer),
        sni: None,
        interception: None,
        mock: None,
        balanced: None,
        counted: false,
        traffic: "tcp",
        relayed: None,
        decision: None,
    };
    if !app_bytes.is_empty() && !could_be_h2_settings(&app_bytes) {
        conn.traffic = "silent";
        conn.serve(
            Served::Tunnel("tcp", Vec::new(), app_bytes, None),
            client,
            Stream::plain(upstream),
            abort,
        )
        .await;
        return;
    }
    let (served, upstream) = if app_bytes.is_empty() {
        let mut upstream = upstream;
        let (found, app_bytes) =
            mesh_first_bytes(&mut client, &mut upstream, stall, abort.as_mut()).await;
        match found {
            Decrypted::Found(Detection::Tls { sni }, buf) => {
                conn.sni = sni.map(|name| normalise_authority(&name, TLS_PORT));
                let up = if app_bytes.is_empty() {
                    Stream::plain(upstream)
                } else {
                    Stream::plain_with_prefix(upstream, app_bytes)
                };
                (Served::Tunnel("tls", buf, Vec::new(), None), up)
            }
            Decrypted::Closed(buf, Some(Early::Shutdown)) => (
                Served::Tunnel("tcp", buf, Vec::new(), Some(Early::Shutdown)),
                Stream::plain(upstream),
            ),
            Decrypted::Closed(buf, _) if !app_bytes.is_empty() => (
                Served::Tunnel("tcp", buf, app_bytes, None),
                Stream::plain(upstream),
            ),
            Decrypted::Upstream(ref cbuf, ref ubuf, _) if cbuf.is_empty() && !ubuf.is_empty() => {
                conn.traffic = "silent";
                (served_decrypted(found), Stream::plain(upstream))
            }
            other => {
                let up = if app_bytes.is_empty() {
                    Stream::plain(upstream)
                } else {
                    Stream::plain_with_prefix(upstream, app_bytes)
                };
                (served_decrypted(other), up)
            }
        }
    } else {
        let found = decrypted_first_bytes(&mut client, None, true, stall, abort.as_mut()).await;
        match found {
            Decrypted::Found(Detection::Tls { sni }, buf) => {
                conn.sni = sni.map(|name| normalise_authority(&name, TLS_PORT));
                (
                    Served::Tunnel("tls", buf, Vec::new(), None),
                    Stream::plain_with_prefix(upstream, app_bytes),
                )
            }
            Decrypted::Closed(buf, Some(Early::Shutdown)) => (
                Served::Tunnel("tcp", buf, Vec::new(), Some(Early::Shutdown)),
                Stream::plain(upstream),
            ),
            Decrypted::Closed(buf, _) => (
                Served::Tunnel("tcp", buf, app_bytes, None),
                Stream::plain(upstream),
            ),
            other => (
                served_decrypted(other),
                Stream::plain_with_prefix(upstream, app_bytes),
            ),
        }
    };
    conn.serve(served, client, upstream, abort).await;
}

/// Reads the first bytes of a decrypted mesh inbound connection while watching `upstream` for a
/// server-first banner. If `upstream` sends an HTTP/2 SETTINGS frame before the client speaks,
/// holds those bytes in the returned `Vec<u8>` and keeps waiting for the client preface so the
/// exchange stays HTTP/2 instead of falling back to an opaque tunnel.
async fn mesh_first_bytes(
    client: &mut Stream,
    upstream: &mut TcpStream,
    stall: Duration,
    abort: impl Future<Output = ()>,
) -> (Decrypted, Vec<u8>) {
    let mut abort = pin!(abort);
    let mut buf = Vec::new();
    let mut app_bytes = Vec::new();
    let mut detector = Detector::default();
    loop {
        let mut chunk = [0u8; READ_CHUNK];
        let mut banner = [0u8; READ_CHUNK];
        let want = READ_CHUNK.min(DETECT_LIMIT.saturating_sub(buf.len()).max(1));
        let watch_up = app_bytes.is_empty();
        // When `app_bytes` holds a buffered h2 SETTINGS frame, wait with `stall` like
        // `silent_closes = true` so a silent client cannot stall forever.
        let wait_stall = !buf.is_empty() || !app_bytes.is_empty();
        tokio::select! {
            biased;
            () = &mut abort => return (Decrypted::Closed(buf, Some(Early::Shutdown)), app_bytes),
            () = stalled(wait_stall, stall) => {
                let timeout = io::Error::new(io::ErrorKind::TimedOut, "stalled on a protocol prefix");
                return (
                    Decrypted::Closed(buf, Some(Early::Failed(Side::Client, timeout))),
                    app_bytes,
                );
            }
            read = client.read(&mut chunk[..want]) => match read {
                Ok(n) if n > 0 => {
                    buf.extend_from_slice(&chunk[..n]);
                    match detector.detect(&buf) {
                        Detection::NeedMore => {}
                        found => return (Decrypted::Found(found, buf), app_bytes),
                    }
                }
                Ok(_) => return (Decrypted::Closed(buf, None), app_bytes),
                Err(e) => {
                    return (
                        Decrypted::Closed(buf, Some(Early::Failed(Side::Client, e))),
                        app_bytes,
                    );
                }
            },
            read = async {
                if watch_up {
                    upstream.read(&mut banner).await
                } else {
                    std::future::pending().await
                }
            } => match read {
                Ok(n) if n > 0 => {
                    if could_be_h2_settings(&banner[..n]) {
                        app_bytes.extend_from_slice(&banner[..n]);
                    } else {
                        return (
                            Decrypted::Upstream(buf, banner[..n].to_vec(), None),
                            app_bytes,
                        );
                    }
                }
                Ok(_) => return (Decrypted::Upstream(buf, Vec::new(), None), app_bytes),
                Err(e) => {
                    return (
                        Decrypted::Upstream(
                            buf,
                            Vec::new(),
                            Some(Early::Failed(Side::Upstream, e)),
                        ),
                        app_bytes,
                    );
                }
            },
        }
    }
}

/// An outbound TLS connection in mock mode (spec §5 "Mock mode"): the leaf for the SNI is
/// issued without any handshake with the destination, and a decrypted HTTP stream is a mocked
/// connection. Whatever the mock cannot answer is closed, with no byte to the destination.
async fn mock_tls(
    mut conn: Conn<'_>,
    mock: &Mock,
    client: TcpStream,
    hello_bytes: Vec<u8>,
    mut abort: Pin<&mut (impl Future<Output = ()> + Send)>,
) {
    let (direction, dst) = (conn.direction, conn.dst);
    let shared = conn.shared;
    let tls = shared.tls();
    let hello = match parse_client_hello(&hello_bytes) {
        Parsed::Hello(hello) => hello,
        _ => ClientHello::default(),
    };
    let hello_len = hello_bytes.len() as u64;
    let plan = match tls.decide(&hello, dst) {
        Ok(plan) => plan,
        Err(reason) => {
            tls.count(reason.as_str());
            conn.interception = Some(reason.as_str());
            conn.mock_closed(mock, "tls", hello_len);
            return;
        }
    };
    let server = match tls
        .accept(client, hello_bytes, &plan, plan.mock_alpn())
        .await
    {
        Ok(server) => server,
        Err(AcceptError::Rejected) => {
            // The client does not trust the leaf: as in discovery, the next connection to this
            // destination is not intercepted.
            tracing::debug!(direction = direction.as_str(), %dst, "client rejected the certificate");
            tls.passthrough(&plan, Reason::ClientRejected, dst);
            conn.interception = Some(Reason::ClientRejected.as_str());
            conn.mock_closed(mock, "tls", hello_len);
            return;
        }
        Err(AcceptError::Failed(e)) => {
            tracing::debug!(direction = direction.as_str(), %dst, error = %e, "handshake with the client failed");
            return;
        }
    };
    tls.count("intercepted");
    conn.tls = true;
    let mut stream = Stream::tls(server.into());
    let first = Instant::now();
    let stall = shared.detect_stall();
    let detected = decrypted_first_bytes(&mut stream, None, true, stall, abort.as_mut()).await;
    let (h2, buf) = match detected {
        Decrypted::Found(Detection::H2, buf) => (true, buf),
        Decrypted::Found(Detection::Http1, buf) => (false, buf),
        Decrypted::Found(_, buf) | Decrypted::Closed(buf, _) | Decrypted::Upstream(buf, _, _) => {
            conn.mock_closed(mock, "tcp", buf.len() as u64);
            return;
        }
    };
    mock.connection("mocked");
    let protocol = if h2 { "h2" } else { "http1" };
    shared
        .proxy()
        .connection(direction, protocol, &conn.authority(false));
    let stream = stream.with_prefix(buf);
    if h2 {
        mock.serve_h2(conn.ctx(), stream, shared.stopped(), abort.as_mut())
            .await;
    } else {
        mock.serve_http1(conn.ctx(), stream, first, shared.stopped(), abort.as_mut())
            .await;
    }
}

impl Conn<'_> {
    /// A connection the mock closes (spec §8): counted and written as a `connection` line with
    /// `result: mock_closed`; nothing was sent to the destination.
    fn mock_closed(&self, mock: &Mock, protocol: &'static str, bytes_in: u64) {
        self.mock_closed_as(mock, protocol, bytes_in, None);
    }

    /// The same, with the `traffic` of a connection that the TCP policy closed (#608).
    fn mock_closed_as(
        &self,
        mock: &Mock,
        protocol: &'static str,
        bytes_in: u64,
        traffic: Option<&'static str>,
    ) {
        mock.connection("closed");
        self.shared
            .proxy()
            .connection(self.direction, protocol, &self.authority(true));
        access::connection(&access::Connection {
            direction: self.direction,
            protocol,
            dst: self.dst,
            sni: self.sni.clone(),
            mesh_tls: self.mesh_tls,
            peer: self.peer.clone(),
            interception: self.interception,
            outcome: access::Outcome::MockClosed,
            duration: self.started.elapsed(),
            bytes_in,
            bytes_out: 0,
            backend: None,
            upstream: None,
            attempts: None,
            traffic,
        });
    }
}

enum Decrypted {
    Found(Detection, Vec<u8>),
    /// The client closed or failed, or the grace ended, before a protocol was known.
    Closed(Vec<u8>, Option<Early>),
    /// The destination spoke first: the bytes read from the client so far, those from the
    /// destination, and how the destination side ended, if it did.
    Upstream(Vec<u8>, Vec<u8>, Option<Early>),
}

/// [`first_bytes`] for the decrypted client stream. The destination is read only when
/// `upstream` is given (no ALPN protocol agreed): a banner then ends the detection. With no
/// destination connected (`silent_closes`), a client silent for `stall` is closed too.
async fn decrypted_first_bytes(
    client: &mut Stream,
    mut upstream: Option<&mut Stream>,
    silent_closes: bool,
    stall: Duration,
    abort: impl Future<Output = ()>,
) -> Decrypted {
    let mut abort = pin!(abort);
    let mut buf = Vec::new();
    let mut detector = Detector::default();
    loop {
        let mut chunk = [0u8; READ_CHUNK];
        let mut banner = [0u8; READ_CHUNK];
        let want = READ_CHUNK.min(DETECT_LIMIT.saturating_sub(buf.len()).max(1));
        tokio::select! {
            () = stalled(silent_closes || !buf.is_empty(), stall) => {
                let timeout = io::Error::new(io::ErrorKind::TimedOut, "stalled on a protocol prefix");
                return Decrypted::Closed(buf, Some(Early::Failed(Side::Client, timeout)));
            }
            read = read_watch(upstream.as_deref_mut(), &mut banner) => {
                let (n, early) = match read {
                    Ok(n) => (n, None),
                    Err(e) => (0, Some(Early::Failed(Side::Upstream, e))),
                };
                return Decrypted::Upstream(buf, banner[..n].to_vec(), early);
            }
            read = client.read(&mut chunk[..want]) => match read {
                Ok(n) if n > 0 => {
                    buf.extend_from_slice(&chunk[..n]);
                    match detector.detect(&buf) {
                        Detection::NeedMore => {}
                        found => return Decrypted::Found(found, buf),
                    }
                }
                Ok(_) => return Decrypted::Closed(buf, None),
                Err(e) => {
                    return Decrypted::Closed(buf, Some(Early::Failed(Side::Client, e)));
                }
            },
            () = &mut abort => return Decrypted::Closed(buf, Some(Early::Shutdown)),
        }
    }
}

/// Resolves after `stall` when `pending_bytes`; never otherwise: a connection that has sent
/// nothing may be waiting for a server-first protocol (spec §4.1).
async fn stalled(pending_bytes: bool, stall: Duration) {
    if pending_bytes {
        tokio::time::sleep(stall).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// A read of the destination, when it is watched; never ready otherwise.
async fn read_watch(upstream: Option<&mut Stream>, into: &mut [u8]) -> io::Result<usize> {
    match upstream {
        Some(upstream) => upstream.read(into).await,
        None => std::future::pending().await,
    }
}

/// Whether `bytes`, the start of what a destination wrote first, can be the header of the
/// initial SETTINGS frame of an HTTP/2 server: a length that is a multiple of 6 up to 16384,
/// type 4, no flag, stream 0.
pub(crate) fn could_be_h2_settings(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let fits = |i: usize, ok: &dyn Fn(u8) -> bool| bytes.get(i).is_none_or(|b| ok(*b));
    let length_ok = if bytes.len() >= 3 {
        let length =
            usize::from(bytes[0]) << 16 | usize::from(bytes[1]) << 8 | usize::from(bytes[2]);
        length <= 16384 && length % 6 == 0
    } else {
        fits(0, &|b| b == 0) && fits(1, &|b| b <= 0x40)
    };
    length_ok
        && fits(3, &|b| b == 4)
        && fits(4, &|b| b == 0)
        && (5..9).all(|i| fits(i, &|b| b == 0))
}

/// Reads until the protocol is known, within [`DETECT_LIMIT`] and with no timeout but the
/// stall of an incomplete prefix. The bytes
/// read are returned to be forwarded unchanged. A reset on either side is returned as such, to
/// reach the other side as a reset; the end of the grace (`abort`) ends the detection.
async fn first_bytes(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    mut buf: Vec<u8>,
    stall: Duration,
    abort: impl Future<Output = ()>,
) -> First {
    let mut abort = pin!(abort);
    let mut detector = Detector::default();
    // Bytes read before the connection to the destination existed (mock mode).
    if !buf.is_empty() {
        match detector.detect(&buf) {
            Detection::NeedMore => {}
            found => return First::Client(found, buf),
        }
    }
    let mut graced = false;
    loop {
        let mut from_client = [0u8; READ_CHUNK];
        let mut from_upstream = [0u8; READ_CHUNK];
        let want = READ_CHUNK.min(DETECT_LIMIT.saturating_sub(buf.len()).max(1));
        // The client first when both are ready: an HTTP/2 server writes its SETTINGS before
        // the client's preface, and the client's bytes are the ones that name the protocol.
        tokio::select! {
            biased;
            () = &mut abort => {
                return First::Opaque {
                    to_upstream: buf,
                    to_client: Vec::new(),
                    early: Some(Early::Shutdown),
                };
            }
            () = stalled(!buf.is_empty(), stall) => {
                let timeout = io::Error::new(io::ErrorKind::TimedOut, "stalled on a protocol prefix");
                let early = Some(Early::Failed(Side::Client, timeout));
                return First::Opaque { to_upstream: buf, to_client: Vec::new(), early };
            }
            read = client.read(&mut from_client[..want]) => match read {
                Ok(n) if n > 0 => {
                    buf.extend_from_slice(&from_client[..n]);
                    match detector.detect(&buf) {
                        Detection::NeedMore => {}
                        found => return First::Client(found, buf),
                    }
                }
                // Closed: the tunnel propagates the FIN after the pending bytes.
                Ok(_) => return First::Opaque { to_upstream: buf, to_client: Vec::new(), early: None },
                Err(e) => {
                    let early = Some(Early::Failed(Side::Client, e));
                    return First::Opaque { to_upstream: buf, to_client: Vec::new(), early };
                }
            },
            // The destination wrote first: a server-first protocol, tunnelled at once, unless it
            // wrote the SETTINGS frame of an HTTP/2 server (spec §4.1), which comes before the
            // client's preface: then the client's first bytes are waited for, as without mimic.
            _ = upstream.readable() => {
                if !graced {
                    graced = true;
                    let mut head = [0u8; 9];
                    // A reset is an answer of its own: it reaches the client as one.
                    let peeked = match upstream.peek(&mut head).await {
                        Ok(n) => n,
                        Err(e) => {
                            return First::Opaque {
                                to_upstream: buf,
                                to_client: Vec::new(),
                                early: Some(Early::Failed(Side::Upstream, e)),
                            };
                        }
                    };
                    if could_be_h2_settings(&head[..peeked]) {
                        // Bounded by the stall, and a shutdown ends the wait (spec §4.1).
                        let waited = tokio::select! {
                            biased;
                            () = &mut abort => {
                                return First::Opaque {
                                    to_upstream: buf,
                                    to_client: Vec::new(),
                                    early: Some(Early::Shutdown),
                                };
                            }
                            ready = tokio::time::timeout(stall, client.readable()) => ready.is_ok(),
                        };
                        if waited {
                            continue;
                        }
                    }
                }
                let read = upstream.read(&mut from_upstream).await;
                let (n, early) = match read {
                    Ok(n) => (n, None),
                    Err(e) => (0, Some(Early::Failed(Side::Upstream, e))),
                };
                return First::Opaque {
                    to_upstream: buf,
                    to_client: from_upstream[..n].to_vec(),
                    early,
                };
            }
        }
    }
}

#[cfg(test)]
mod settings_tests {
    use std::time::{Duration, Instant};

    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    use super::{Early, First, could_be_h2_settings, first_bytes};

    /// A connected pair: `(the end the code reads, the other end)`.
    async fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let far = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        (listener.accept().await.unwrap().0, far)
    }

    #[tokio::test]
    async fn grp_72_a_shutdown_ends_the_wait_for_the_client_after_the_settings() {
        // The destination wrote the header of its SETTINGS, the client wrote nothing, and the
        // stall is far off: only the end of the grace can end the wait, at once.
        let (mut client, _silent_client) = pair().await;
        let (mut upstream, mut server) = pair().await;
        server
            .write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        let (abort, aborted) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            first_bytes(
                &mut client,
                &mut upstream,
                Vec::new(),
                Duration::from_secs(30),
                async {
                    let _ = aborted.await;
                },
            )
            .await
        });
        // The detection reads the SETTINGS header and waits for the client.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!task.is_finished(), "the wait ended before the shutdown");
        let fired = Instant::now();
        abort.send(()).unwrap();
        let first = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("the shutdown ends the wait at once")
            .unwrap();
        assert!(fired.elapsed() < Duration::from_millis(500));
        match first {
            First::Opaque {
                to_upstream,
                to_client,
                early: Some(Early::Shutdown),
            } => assert!(to_upstream.is_empty() && to_client.is_empty()),
            _ => panic!("expected an opaque tunnel ended by the shutdown"),
        }
    }

    #[test]
    fn grp_37_only_the_header_of_a_settings_frame_is_one() {
        for ok in [
            &[0, 0, 0, 4, 0, 0, 0, 0, 0][..],
            &[0, 0, 6, 4, 0, 0, 0, 0, 0],
            &[0, 0, 18, 4, 0, 0, 0, 0, 0],
            &[0, 0, 18, 4, 0, 0, 0, 0, 0, 0, 3],
            &[0],
            &[0, 0, 6, 4],
        ] {
            assert!(could_be_h2_settings(ok), "{ok:?}");
        }
        for bad in [
            &[][..],
            &[0, 0, 0, 1, 0, 0, 0, 0, 0],
            &[0, 0, 0, 4, 1, 0, 0, 0, 0],
            &[0, 0, 0, 4, 0, 0, 0, 0, 1],
            &[0, 0, 7, 4, 0, 0, 0, 0, 0],
            &[0, 0x40, 6, 4, 0, 0, 0, 0, 0],
            &[1, 0, 0, 4, 0, 0, 0, 0, 0],
            b"220 hello\r\n",
            b"SSH-2.0-x\r\n",
            &[0x4a, 0, 0, 0, 0],
        ] {
            assert!(!could_be_h2_settings(bad), "{bad:?}");
        }
    }
}

#[cfg(test)]
mod mesh_first_tests {
    use std::collections::VecDeque;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use mimic_core::proxy::DETECT_LIMIT;
    use tokio::io::{AsyncRead, ReadBuf};

    use super::{MeshFirst, mesh_first};
    use crate::mesh::take_examined;

    /// A client whose reads give the scripted parts, one per read, then the end of the stream.
    struct Script(VecDeque<Vec<u8>>);

    impl Script {
        /// `input` cut into reads of the sizes in `sizes`, again and again.
        fn new(input: &[u8], sizes: &[usize]) -> Script {
            let mut parts = VecDeque::new();
            let mut rest = input;
            for &size in sizes.iter().cycle() {
                if rest.is_empty() {
                    break;
                }
                let (part, after) = rest.split_at(size.min(rest.len()));
                parts.push_back(part.to_vec());
                rest = after;
            }
            Script(parts)
        }
    }

    impl AsyncRead for Script {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if let Some(mut part) = self.0.pop_front() {
                let n = part.len().min(buf.remaining());
                buf.put_slice(&part[..n]);
                if n < part.len() {
                    self.0.push_front(part.split_off(n));
                }
            }
            Poll::Ready(Ok(()))
        }
    }

    /// Runs `mesh_first` on `input` cut into reads of `sizes`, and checks that the work of the
    /// head check over all the reads is at most 4 bytes per byte read (MSH-97).
    async fn first_within_bound(input: &[u8], sizes: &[usize]) -> MeshFirst {
        let mut client = Script::new(input, sizes);
        take_examined();
        let first = mesh_first(
            &mut client,
            Vec::new(),
            None,
            Duration::from_secs(30),
            std::future::pending(),
        )
        .await;
        let read = (input.len() - client.0.iter().map(Vec::len).sum::<usize>()) as u64;
        let examined = take_examined();
        assert!(
            examined <= 4 * read,
            "{sizes:?}: {examined} bytes examined for {read} bytes read"
        );
        first
    }

    /// A request line and one header line of `size` bytes in all, without its end.
    fn one_line_of(size: usize) -> Vec<u8> {
        let mut head = b"GET / HTTP/1.1\r\nX: ".to_vec();
        head.resize(size, b'a');
        head
    }

    #[tokio::test]
    async fn msh_97_a_one_line_head_of_16_kib_keeps_the_byte_relay_in_linear_work() {
        let input = one_line_of(DETECT_LIMIT);
        for sizes in [&[1][..], &[1, 2, 7]] {
            match first_within_bound(&input, sizes).await {
                MeshFirst::Relay(buf) => assert!(buf == input, "{sizes:?}: the bytes read"),
                _ => panic!("{sizes:?}: not on the byte relay"),
            }
        }
    }

    #[tokio::test]
    async fn msh_97_a_one_line_head_of_16_kib_with_its_end_is_routed_in_linear_work() {
        let next = b"GET /next HTTP/1.1\r\n";
        for end in [&b"\r\n\r\n"[..], b"\n\n"] {
            let mut input = one_line_of(DETECT_LIMIT - end.len() - next.len());
            input.extend_from_slice(end);
            let head = input.len();
            input.extend_from_slice(next);
            for sizes in [&[1][..], &[1, 2, 7], &[7, 2, 1]] {
                match first_within_bound(&input, sizes).await {
                    MeshFirst::Http(false, buf) => {
                        assert!(buf.len() >= head, "{sizes:?} {end:?}: the head is whole");
                        assert!(
                            buf.len() < head + 7,
                            "{sizes:?} {end:?}: read past the head"
                        );
                        assert!(input.starts_with(&buf), "{sizes:?} {end:?}: the bytes read");
                    }
                    _ => panic!("{sizes:?} {end:?}: not routed"),
                }
            }
        }
    }
}
