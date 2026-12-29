//! The inbound mesh receiver (spec §7.13 "The receiver", design `docs/design/mesh-security.md` §8):
//! which connection is a mesh connection, its handshake, and the counters and lines of the ones that
//! fail. The bytes of a connection and its end stay in `connection` and in `opaque`.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mimic_core::mesh::tls::{Reason, ReceiverDecision, TlsMode, receiver_decision};
use mimic_core::proxy::DETECT_LIMIT;
use mimic_runtime::metrics::Metrics;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use rustls::ServerConnection;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::listener::Shared;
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
    refused_log: Mutex<Option<LogWindow>>,
}

/// Shared inbound mesh receiver state: `mimic_mesh_tls_*` counters, 256 / 16 handshake slot
/// limits, and 1/s per-reason failure and refusal log throttling (MTL-18, MTL-19, MTL-22).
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
            refused_log: Mutex::new(None),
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

    pub(crate) fn count_refused(&self, direction: &'static str, peer: SocketAddr, dst: SocketAddr) {
        self.count_connection(direction, "refused");
        let mut guard = self
            .0
            .refused_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        match guard.as_mut() {
            Some(window) if now.duration_since(window.last) < LOG_INTERVAL => {
                window.suppressed = window.suppressed.saturating_add(1);
            }
            Some(window) => {
                let suppressed = window.suppressed;
                window.last = now;
                window.suppressed = 0;
                tracing::warn!(
                    target: "mesh",
                    %peer,
                    %dst,
                    suppressed,
                    "mesh plain connection refused"
                );
            }
            None => {
                *guard = Some(LogWindow {
                    last: now,
                    suppressed: 0,
                });
                tracing::warn!(
                    target: "mesh",
                    %peer,
                    %dst,
                    suppressed = 0u64,
                    "mesh plain connection refused"
                );
            }
        }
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

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How the wait for the first bytes of a client ended.
enum Heard {
    /// They say what the connection is.
    Decided(ReceiverDecision),
    /// The client closed or failed.
    Gone(io::Result<()>),
    TimedOut,
    Shutdown,
}

/// The receiver, for one inbound connection. It counts the connection one time: as the result that
/// it finds, else as `plain` when it is dropped.
pub(crate) struct Receiver<'a> {
    state: &'a ReceiverState,
    certificate: &'a CertificateState,
    mode: TlsMode,
    plain_ports: Vec<u16>,
    peer: SocketAddr,
    dst: SocketAddr,
    started: Instant,
    stall: Duration,
    counted: AtomicBool,
}

impl Drop for Receiver<'_> {
    fn drop(&mut self) {
        self.plain();
    }
}

impl<'a> Receiver<'a> {
    /// The receiver of the connection of `peer` to `dst`; `None` with the mesh off.
    pub(crate) fn new(
        shared: &'a Shared,
        peer: io::Result<SocketAddr>,
        dst: SocketAddr,
        started: Instant,
    ) -> Option<Receiver<'a>> {
        Some(Receiver {
            state: shared.mesh_receiver(),
            certificate: shared.mesh_certificate()?,
            mode: shared.mesh_tls(),
            plain_ports: shared.mesh_plain_ports(),
            // A client that is gone already has no address.
            peer: peer.unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0))),
            dst,
            started,
            stall: shared.detect_stall(),
            counted: AtomicBool::new(false),
        })
    }

    /// The identity of the caller comes before the connection to the app.
    pub(crate) fn strict(&self) -> bool {
        self.mode == TlsMode::Strict && !self.plain_ports.contains(&self.dst.port())
    }

    fn decide(&self, bytes: &[u8], app_waiting: bool, app_sent: bool) -> ReceiverDecision {
        receiver_decision(
            self.mode,
            self.dst.port(),
            &self.plain_ports,
            bytes,
            self.started.elapsed(),
            app_waiting,
            app_sent,
        )
    }

    /// Whether `bytes`, the first ones of the client, are the ClientHello of a mesh connection.
    pub(crate) fn is_mesh(&self, bytes: &[u8]) -> bool {
        self.decide(bytes, false, false) == ReceiverDecision::MeshTls
    }

    /// How long the first bytes of the app still wait, when the client sent `bytes`.
    pub(crate) fn hold(&self, bytes: &[u8]) -> Duration {
        match self.decide(bytes, true, false) {
            ReceiverDecision::HoldApp(rest) => rest,
            _ => Duration::ZERO,
        }
    }

    /// True for the first result of the connection only.
    fn first_result(&self) -> bool {
        !self.counted.swap(true, Ordering::Relaxed)
    }

    /// The connection is a plain one.
    pub(crate) fn plain(&self) {
        if self.first_result() {
            self.state.count_connection("inbound", "plain");
        }
    }

    fn refused(&self) {
        if self.first_result() {
            self.state.count_refused("inbound", self.peer, self.dst);
        }
    }

    fn failed(&self, reason: Reason) {
        if self.first_result() {
            self.state
                .count_failure("inbound", reason, &self.peer.to_string());
        }
    }

    /// Reads the client into `hello`, for `limit` at most, until it says what the connection is.
    /// There is no app to read yet.
    async fn hear(
        &self,
        client: &mut Stream,
        hello: &mut Vec<u8>,
        limit: Duration,
        abort: impl Future<Output = ()>,
    ) -> Heard {
        let mut abort = pin!(abort);
        let mut limit = pin!(tokio::time::sleep(limit));
        let mut chunk = [0u8; READ_CHUNK];
        loop {
            match self.decide(hello, false, false) {
                ReceiverDecision::Wait => {}
                decided => return Heard::Decided(decided),
            }
            let want = READ_CHUNK.min(DETECT_LIMIT - hello.len());
            tokio::select! {
                biased;
                () = &mut abort => return Heard::Shutdown,
                () = &mut limit => return Heard::TimedOut,
                read = client.read(&mut chunk[..want]) => match read {
                    Ok(0) => return Heard::Gone(Ok(())),
                    Ok(n) => hello.extend_from_slice(&chunk[..n]),
                    Err(e) => return Heard::Gone(Err(e)),
                },
            }
        }
    }

    /// `strict`: the decrypted stream of a caller and its application, before any connection to
    /// the app. Each other client is refused, and gets no byte.
    pub(crate) async fn identify(
        &self,
        mut client: Stream,
        abort: impl Future<Output = ()>,
    ) -> Option<(Stream, String)> {
        let mut abort = pin!(abort);
        let mut hello = Vec::new();
        let limit = HANDSHAKE_DEADLINE.saturating_sub(self.started.elapsed());
        let heard = self
            .hear(&mut client, &mut hello, limit, abort.as_mut())
            .await;
        match heard {
            Heard::Decided(ReceiverDecision::MeshTls) => {
                return self.handshake(client, hello, abort).await;
            }
            Heard::TimedOut if !hello.is_empty() => self.failed(Reason::Timeout),
            Heard::Gone(Ok(())) if !hello.is_empty() => self.failed(Reason::Protocol),
            Heard::Decided(_) | Heard::TimedOut | Heard::Gone(Ok(())) => self.refused(),
            // The client or the sidecar left before the decision: nothing is counted.
            Heard::Gone(Err(_)) | Heard::Shutdown => {
                self.first_result();
            }
        }
        opaque::abort(client.socket().tcp());
        None
    }

    /// The client of an app that refused its connection: the decrypted stream of a mesh
    /// connection, or the client with the bytes that it sent.
    pub(crate) async fn unserved(
        &self,
        mut client: Stream,
        abort: impl Future<Output = ()>,
    ) -> Option<Stream> {
        let mut abort = pin!(abort);
        let mut hello = Vec::new();
        let heard = self
            .hear(&mut client, &mut hello, self.stall, abort.as_mut())
            .await;
        if let Heard::Decided(ReceiverDecision::MeshTls) = heard {
            let decrypted = self.handshake(client, hello, abort).await;
            return decrypted.map(|(client, _)| client);
        }
        Some(client.with_prefix(hello))
    }

    /// Bytes of the app left as plain: reads the client, which sent `held` until now, until its
    /// bytes cannot be a mesh ClientHello any more, and gives them back. A whole mesh ClientHello
    /// is an error: the caller of the mesh must get no plain byte, and tries another pod.
    pub(crate) async fn pass(
        &self,
        client: &mut (impl AsyncRead + Unpin),
        mut held: Vec<u8>,
        count: &AtomicU64,
    ) -> io::Result<Vec<u8>> {
        let mut chunk = [0u8; READ_CHUNK];
        loop {
            match self.decide(&held, false, true) {
                ReceiverDecision::Wait => {}
                ReceiverDecision::ResetLate => {
                    self.failed(Reason::Late);
                    return Err(io::Error::other(
                        "mesh ClientHello after plain bytes of the app",
                    ));
                }
                _ => break,
            }
            let want = READ_CHUNK.min(DETECT_LIMIT - held.len());
            tokio::select! {
                read = client.read(&mut chunk[..want]) => match read? {
                    0 => break,
                    n => {
                        count.fetch_add(n as u64, Ordering::Relaxed);
                        held.extend_from_slice(&chunk[..n]);
                    }
                },
                // The start of a record and no more: the app gets it, as without the receiver.
                () = tokio::time::sleep(self.stall), if !held.is_empty() => break,
            }
        }
        self.plain();
        Ok(held)
    }

    /// The TLS 1.3 handshake on `client`, whose ClientHello `hello` was read already: the
    /// decrypted stream and the application of the caller (`<namespace>/<application>`). A
    /// connection that fails is reset.
    pub(crate) async fn handshake(
        &self,
        client: Stream,
        hello: Vec<u8>,
        abort: impl Future<Output = ()>,
    ) -> Option<(Stream, String)> {
        let mut socket = client.socket().replaying(hello);
        let done = tokio::select! {
            biased;
            () = abort => None,
            done = self.accept(&mut socket) => Some(done),
        };
        let reason = match done {
            Some(Ok((conn, peer))) => {
                if self.first_result() {
                    self.state.count_connection("inbound", "mtls");
                }
                let stream = ServerTlsStream::new_mesh(socket, conn);
                return Some((Stream::server_tls(stream), peer));
            }
            Some(Err(reason)) => Some(reason),
            None => None,
        };
        match reason {
            Some(reason) => self.failed(reason),
            // The end of the grace: nothing is counted.
            None => {
                self.first_result();
            }
        }
        opaque::abort(socket.tcp());
        None
    }

    async fn accept(&self, socket: &mut Socket) -> Result<(ServerConnection, String), Reason> {
        let _slot = self
            .state
            .acquire_slot(self.peer.ip())
            .ok_or(Reason::Limit)?;
        let held = self.certificate.held().ok_or(Reason::NoCertificate)?;
        if held.credentials.validity().not_after <= unix_now() {
            return Err(Reason::Expired);
        }
        let config = held.receiver.ok_or(Reason::Protocol)?;
        let mut conn = ServerConnection::new(config).map_err(|_| Reason::Protocol)?;
        conn.set_buffer_limit(Some(16 * 1024));
        let deadline = HANDSHAKE_DEADLINE.saturating_sub(self.started.elapsed());
        tokio::time::timeout(deadline, drive_handshake(socket, &mut conn))
            .await
            .map_err(|_| Reason::Timeout)??;
        // `rustls` accepts a caller that offers no ALPN even when `alpn_protocols` is set (§7.13).
        if conn.alpn_protocol() != Some(mimic_mesh_tls::ALPN) {
            return Err(Reason::Protocol);
        }
        let peer = conn
            .peer_certificates()
            .and_then(|certs| certs.first())
            .and_then(|leaf| mimic_mesh_tls::leaf_identity(leaf.as_ref()))
            .ok_or(Reason::InvalidIdentity)?
            .application
            .to_string();
        Ok((conn, peer))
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
