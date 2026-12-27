//! Inbound mesh connection recognition and TLS 1.3 mTLS handshake (spec §7.13 "The receiver",
//! design `docs/design/mesh-security.md` §8).
//!
//! Step 7 delivers recognition, handshake, ALPN verification, peer identity extraction, server-first
//! app byte handling (connecting to the app immediately in `off` and `permissive` so banners do not
//! deadlock), and the decrypted stream for `off` and `permissive` modes. Step 8 adds the 100 ms
//! timing guarantees, late ClientHello monitoring after plain bytes leave, the 256 / 16 handshake
//! slot limits, `mimic_mesh_tls_*` metrics, and rate-limited handshake failure logs. Step 9 adds
//! `strict` ordering and `plainPorts`.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mimic_core::mesh::tls::{Reason, ReceiverDecision, TlsMode, receiver_decision};
use mimic_core::proxy::DETECT_LIMIT;
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use rustls::ServerConnection;
use rustls::time_provider::DefaultTimeProvider;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::connection::{CONNECT_TIMEOUT, could_be_h2_settings};
use crate::mesh::certificate::CertificateState;
use crate::opaque;
use crate::transport::{ServerTlsStream, Socket, Stream};

const READ_CHUNK: usize = 4096;
/// Deadline of a mesh TLS handshake, measured from the accept (spec §7.13 "The receiver").
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);
/// Maximum concurrent inbound mesh TLS handshakes across all source addresses (MTL-22).
pub const MAX_HANDSHAKES: usize = 256;
/// Maximum concurrent inbound mesh TLS handshakes from one source address (MTL-22).
pub const MAX_HANDSHAKES_PER_IP: usize = 16;
/// Minimum interval between `WARN mesh handshake failed` lines per reason (spec §9).
const LOG_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct ConnLabel {
    direction: &'static str,
    result: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct FailureLabel {
    direction: &'static str,
    reason: &'static str,
}

#[derive(Default)]
struct SlotsInner {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
}

struct LogWindow {
    last: Instant,
    suppressed: u64,
}

struct ReceiverInner {
    connections: Family<ConnLabel, Counter>,
    failures: Family<FailureLabel, Counter>,
    slots: Mutex<SlotsInner>,
    logs: Mutex<HashMap<Reason, LogWindow>>,
}

/// Shared inbound mesh receiver state: `mimic_mesh_tls_*` counters, 256 / 16 handshake slot
/// limits, and 1/s per-reason failure log throttling (MTL-18, MTL-22).
#[derive(Clone)]
pub struct ReceiverState(Arc<ReceiverInner>);

impl Default for ReceiverState {
    fn default() -> ReceiverState {
        ReceiverState::new()
    }
}

impl ReceiverState {
    pub fn new() -> ReceiverState {
        ReceiverState(Arc::new(ReceiverInner {
            connections: Family::default(),
            failures: Family::default(),
            slots: Mutex::new(SlotsInner::default()),
            logs: Mutex::new(HashMap::new()),
        }))
    }

    pub fn register(&self, metrics: &mut Metrics) {
        for direction in ["inbound", "outbound"] {
            for result in ["mtls", "plain", "refused", "failed"] {
                let _ = self
                    .0
                    .connections
                    .get_or_create(&ConnLabel { direction, result });
            }
            for reason in Reason::ALL {
                let _ = self.0.failures.get_or_create(&FailureLabel {
                    direction,
                    reason: reason.label(),
                });
            }
        }
        let registry = metrics.registry_mut();
        registry.register(
            "mesh_tls_connections",
            "Mesh connections by direction and TLS decision result",
            self.0.connections.clone(),
        );
        registry.register(
            "mesh_tls_failures",
            "Failed mesh connections by direction and reason",
            self.0.failures.clone(),
        );
    }

    pub(crate) fn count_connection(&self, direction: &'static str, result: &'static str) {
        self.0
            .connections
            .get_or_create(&ConnLabel { direction, result })
            .inc();
    }

    pub(crate) fn count_failure(&self, direction: &'static str, reason: Reason, peer: &str) {
        self.0
            .connections
            .get_or_create(&ConnLabel {
                direction,
                result: "failed",
            })
            .inc();
        self.0
            .failures
            .get_or_create(&FailureLabel {
                direction,
                reason: reason.label(),
            })
            .inc();
        let mut logs = self.0.logs.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        match logs.get_mut(&reason) {
            Some(window) if now.duration_since(window.last) < LOG_INTERVAL => {
                window.suppressed = window.suppressed.saturating_add(1);
            }
            Some(window) => {
                let suppressed = window.suppressed;
                window.last = now;
                window.suppressed = 0;
                tracing::warn!(
                    target: "mesh",
                    direction,
                    peer,
                    reason = reason.label(),
                    expected = "",
                    suppressed,
                    "mesh handshake failed"
                );
            }
            None => {
                logs.insert(
                    reason,
                    LogWindow {
                        last: now,
                        suppressed: 0,
                    },
                );
                tracing::warn!(
                    target: "mesh",
                    direction,
                    peer,
                    reason = reason.label(),
                    expected = "",
                    suppressed = 0u64,
                    "mesh handshake failed"
                );
            }
        }
    }

    fn acquire_slot(&self, peer_ip: IpAddr) -> Option<HandshakeSlot> {
        let ip = peer_ip.to_canonical();
        let mut slots = self.0.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if slots.total >= MAX_HANDSHAKES {
            return None;
        }
        let count = slots.per_ip.get(&ip).copied().unwrap_or(0);
        if count >= MAX_HANDSHAKES_PER_IP {
            return None;
        }
        slots.total += 1;
        slots.per_ip.insert(ip, count + 1);
        Some(HandshakeSlot {
            state: self.clone(),
            ip,
        })
    }
}

struct HandshakeSlot {
    state: ReceiverState,
    ip: IpAddr,
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        let mut slots = self
            .state
            .0
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        slots.total = slots.total.saturating_sub(1);
        if let Some(count) = slots.per_ip.get_mut(&self.ip) {
            if *count <= 1 {
                slots.per_ip.remove(&self.ip);
            } else {
                *count -= 1;
            }
        }
    }
}

enum HandshakeError {
    Shutdown,
    Reason(Reason),
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Result of inspecting the first bytes of an inbound connection.
pub(crate) enum Inbound {
    /// Authenticated mesh TLS 1.3 connection with ALPN `mimic-mesh/1`.
    Mesh {
        client: Stream,
        peer: String,
        upstream: Result<TcpStream, String>,
        app_bytes: Vec<u8>,
    },
    /// Plain connection (HTTP, h2c, app TLS, opaque TCP, or incomplete prefix at `DETECT_LIMIT`).
    Plain {
        client: TcpStream,
        client_bytes: Vec<u8>,
        upstream: Result<TcpStream, String>,
        app_bytes: Vec<u8>,
    },
    /// Server-first banner was already flushed to the plain client; hand off to an opaque tunnel
    /// without replaying `app_bytes` twice.
    PlainBanner {
        client: TcpStream,
        upstream: TcpStream,
        client_bytes: Vec<u8>,
    },
    /// Connection was reset or ended before any payload should be forwarded.
    Closed,
}

/// Connects to the app immediately in `off` and `permissive`, then reads enough client bytes
/// (bounded by `DETECT_LIMIT`) and watches for server-first app bytes. When a mesh ClientHello
/// arrives, acquires a handshake slot (256 global / 16 per source IP), completes the TLS 1.3
/// handshake, verifies ALPN explicitly (`rustls` accepts a caller offering none), and extracts
/// the peer's `<namespace>/<application>` identity.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn accept(
    mut client: TcpStream,
    dst: SocketAddr,
    mode: TlsMode,
    cert_state: &CertificateState,
    receiver: &ReceiverState,
    started: Instant,
    stall: Duration,
    abort: impl Future<Output = ()>,
) -> Inbound {
    let mut abort = pin!(abort);
    let peer_ip = client
        .peer_addr()
        .map_or(IpAddr::from([0, 0, 0, 0]), |addr| addr.ip());
    let mut upstream = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(dst)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("connect timeout".to_string()),
    };
    let mut buf = Vec::new();
    let mut app_buf = Vec::new();
    let mut app_bytes_sent = false;
    let mut chunk = [0u8; READ_CHUNK];
    let mut app_chunk = [0u8; READ_CHUNK];
    let dead_deadline = tokio::time::sleep(stall);
    let mut dead_deadline = pin!(dead_deadline);
    loop {
        // Do not hold/flush an HTTP/2 server's initial SETTINGS frame as a plain banner.
        let app_waiting = !app_bytes_sent && !app_buf.is_empty() && !could_be_h2_settings(&app_buf);
        let decision = receiver_decision(
            mode,
            dst.port(),
            &[],
            &buf,
            started.elapsed(),
            app_waiting,
            app_bytes_sent,
        );
        let hold_wait = match decision {
            ReceiverDecision::MeshTls => {
                let Some(_slot) = receiver.acquire_slot(peer_ip) else {
                    receiver.count_failure("inbound", Reason::Limit, "");
                    opaque::abort(&client);
                    return Inbound::Closed;
                };
                return handshake(
                    client,
                    buf,
                    upstream,
                    app_buf,
                    cert_state,
                    receiver,
                    started,
                    abort.as_mut(),
                )
                .await;
            }
            ReceiverDecision::Plain | ReceiverDecision::RefusePlain => {
                if mode == TlsMode::Strict {
                    receiver.count_connection("inbound", "refused");
                    opaque::abort(&client);
                    return Inbound::Closed;
                }
                receiver.count_connection("inbound", "plain");
                if app_bytes_sent && let Ok(up) = upstream {
                    return Inbound::PlainBanner {
                        client,
                        upstream: up,
                        client_bytes: buf,
                    };
                }
                return Inbound::Plain {
                    client,
                    client_bytes: buf,
                    upstream,
                    app_bytes: app_buf,
                };
            }
            ReceiverDecision::ResetLate => {
                receiver.count_failure("inbound", Reason::Late, "");
                opaque::abort(&client);
                return Inbound::Closed;
            }
            ReceiverDecision::SendAppPlain => {
                if upstream.is_err() {
                    receiver.count_connection("inbound", "plain");
                    return Inbound::Plain {
                        client,
                        client_bytes: buf,
                        upstream,
                        app_bytes: app_buf,
                    };
                }
                if client.write_all(&app_buf).await.is_err() {
                    return Inbound::Closed;
                }
                app_buf.clear();
                app_bytes_sent = true;
                // Keep monitoring client bytes for a late mesh ClientHello (MTL-18) while
                // forwarding any further server-first app bytes directly.
                None
            }
            ReceiverDecision::HoldApp(rem) => Some(rem),
            ReceiverDecision::Wait => None,
        };
        let want = READ_CHUNK.min(DETECT_LIMIT.saturating_sub(buf.len()).max(1));
        let watch_app = upstream.is_ok() && (app_bytes_sent || app_buf.is_empty());
        // Apply the detection stall to a dead upstream or a partial client prefix (half
        // ClientHello in `off`/`permissive`, MTL-22), never to a silent server-first client.
        let dead_wait = upstream.is_err() || (!buf.is_empty() && mode != TlsMode::Strict);
        tokio::select! {
            biased;
            () = &mut abort => return Inbound::Closed,
            () = async {
                match hold_wait {
                    Some(rem) => tokio::time::sleep(rem).await,
                    None => std::future::pending::<()>().await,
                }
            } => {}
            () = async {
                if dead_wait {
                    (&mut dead_deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                receiver.count_connection("inbound", "plain");
                if app_bytes_sent && let Ok(up) = upstream {
                    return Inbound::PlainBanner {
                        client,
                        upstream: up,
                        client_bytes: buf,
                    };
                }
                return Inbound::Plain {
                    client,
                    client_bytes: buf,
                    upstream,
                    app_bytes: app_buf,
                };
            }
            read = client.read(&mut chunk[..want]) => match read {
                Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                Ok(_) => {
                    return if mode == TlsMode::Strict && buf.is_empty() && app_buf.is_empty() {
                        receiver.count_connection("inbound", "refused");
                        Inbound::Closed
                    } else {
                        receiver.count_connection("inbound", "plain");
                        if app_bytes_sent && let Ok(up) = upstream {
                            Inbound::PlainBanner {
                                client,
                                upstream: up,
                                client_bytes: buf,
                            }
                        } else {
                            Inbound::Plain {
                                client,
                                client_bytes: buf,
                                upstream,
                                app_bytes: app_buf,
                            }
                        }
                    };
                }
                Err(_) => return Inbound::Closed,
            },
            read = async {
                match upstream.as_mut() {
                    Ok(up) if watch_app => up.read(&mut app_chunk).await,
                    _ => std::future::pending().await,
                }
            } => match read {
                Ok(n) if n > 0 => {
                    if app_bytes_sent {
                        if client.write_all(&app_chunk[..n]).await.is_err() {
                            return Inbound::Closed;
                        }
                    } else {
                        app_buf.extend_from_slice(&app_chunk[..n]);
                    }
                }
                Ok(_) | Err(_) => {
                    receiver.count_connection("inbound", "plain");
                    if app_bytes_sent && let Ok(up) = upstream {
                        return Inbound::PlainBanner {
                            client,
                            upstream: up,
                            client_bytes: buf,
                        };
                    }
                    return Inbound::Plain {
                        client,
                        client_bytes: buf,
                        upstream,
                        app_bytes: app_buf,
                    };
                }
            }
        }
    }
}

/// Runs the TLS 1.3 server handshake on `client`, replaying `hello` bytes already read.
#[allow(clippy::too_many_arguments)]
async fn handshake(
    client: TcpStream,
    hello: Vec<u8>,
    upstream: Result<TcpStream, String>,
    app_bytes: Vec<u8>,
    cert_state: &CertificateState,
    receiver: &ReceiverState,
    started: Instant,
    abort: impl Future<Output = ()>,
) -> Inbound {
    let Some(creds) = cert_state.current() else {
        receiver.count_failure("inbound", Reason::NoCertificate, "");
        opaque::abort(&client);
        return Inbound::Closed;
    };
    if creds.validity().not_after <= unix_now() {
        receiver.count_failure("inbound", Reason::Expired, "");
        opaque::abort(&client);
        return Inbound::Closed;
    }
    let clock = Arc::new(DefaultTimeProvider);
    let Ok(config) = creds.receiver(clock) else {
        receiver.count_failure("inbound", Reason::Protocol, "");
        opaque::abort(&client);
        return Inbound::Closed;
    };
    let Ok(mut conn) = ServerConnection::new(Arc::new(config)) else {
        receiver.count_failure("inbound", Reason::Protocol, "");
        opaque::abort(&client);
        return Inbound::Closed;
    };
    conn.set_buffer_limit(Some(16 * 1024));
    let mut socket = Socket::with_prefix(client, hello);
    let deadline = HANDSHAKE_DEADLINE.saturating_sub(started.elapsed());
    let mut abort = pin!(abort);

    let done = tokio::select! {
        biased;
        () = &mut abort => Err(HandshakeError::Shutdown),
        res = tokio::time::timeout(deadline, drive_handshake(&mut socket, &mut conn)) => match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(reason)) => Err(HandshakeError::Reason(reason)),
            Err(_) => Err(HandshakeError::Reason(Reason::Timeout)),
        }
    };
    if let Err(err) = done {
        if let HandshakeError::Reason(reason) = err {
            receiver.count_failure("inbound", reason, "");
        }
        opaque::abort(socket.tcp());
        return Inbound::Closed;
    }
    // `rustls` accepts a caller that offers no ALPN even when `alpn_protocols` is set (§7.13).
    if conn.alpn_protocol() != Some(mimic_mesh_tls::ALPN) {
        receiver.count_failure("inbound", Reason::Protocol, "");
        opaque::abort(socket.tcp());
        return Inbound::Closed;
    }
    let peer = conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .and_then(|leaf| mimic_mesh_tls::leaf_identity(leaf.as_ref()))
        .map(|id| id.application.to_string());
    let Some(peer) = peer else {
        receiver.count_failure("inbound", Reason::InvalidIdentity, "");
        opaque::abort(socket.tcp());
        return Inbound::Closed;
    };
    receiver.count_connection("inbound", "mtls");
    Inbound::Mesh {
        client: Stream::server_tls(ServerTlsStream::new_mesh(socket, conn)),
        peer,
        upstream,
        app_bytes,
    }
}

/// Drives a `rustls::ServerConnection` handshake to completion over a Tokio `Socket`.
async fn drive_handshake(socket: &mut Socket, conn: &mut ServerConnection) -> Result<(), Reason> {
    let mut read_buf = [0u8; READ_CHUNK];
    while conn.is_handshaking() {
        while conn.wants_write() {
            let mut out = Vec::new();
            conn.write_tls(&mut out).map_err(|_| Reason::Protocol)?;
            if !out.is_empty() {
                socket.write_all(&out).await.map_err(|_| Reason::Protocol)?;
                socket.flush().await.map_err(|_| Reason::Protocol)?;
            }
        }
        if !conn.is_handshaking() {
            break;
        }
        if conn.wants_read() {
            let n = socket
                .read(&mut read_buf)
                .await
                .map_err(|_| Reason::Protocol)?;
            if n == 0 {
                return Err(Reason::Protocol);
            }
            let mut slice = &read_buf[..n];
            while !slice.is_empty() {
                let consumed = conn.read_tls(&mut slice).map_err(|_| Reason::Protocol)?;
                if consumed == 0 {
                    return Err(Reason::Protocol);
                }
                if let Err(err) = conn.process_new_packets() {
                    let reason = mimic_mesh_tls::failure_reason(&err);
                    // Flush any fatal TLS alert generated before returning.
                    while conn.wants_write() {
                        let mut out = Vec::new();
                        if conn.write_tls(&mut out).is_ok() && !out.is_empty() {
                            let _ = socket.write_all(&out).await;
                        } else {
                            break;
                        }
                    }
                    return Err(reason);
                }
            }
        }
    }
    while conn.wants_write() {
        let mut out = Vec::new();
        conn.write_tls(&mut out).map_err(|_| Reason::Protocol)?;
        if !out.is_empty() {
            socket.write_all(&out).await.map_err(|_| Reason::Protocol)?;
            socket.flush().await.map_err(|_| Reason::Protocol)?;
        }
    }
    Ok(())
}
