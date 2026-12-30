//! The inbound mesh receiver (spec §7.13 "The receiver", design `docs/design/mesh-security.md` §8):
//! which connection is a mesh connection, and its handshake. The bytes of a connection and its end stay in `connection` and in `opaque`.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mimic_core::mesh::tls::{Reason, ReceiverDecision, TlsMode, receiver_decision};
use mimic_core::proxy::DETECT_LIMIT;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_rustls::TlsAcceptor;

use crate::listener::{Direction, Shared};
use crate::mesh::certificate::CertificateState;
use crate::mesh::handshake::{MeshTlsSignals, handshake_reason};
use crate::mesh::lock;
use crate::opaque;
use crate::transport::{ServerTlsStream, Socket, Stream};

const READ_CHUNK: usize = 4096;
/// The most bytes that a mesh connection holds for a peer that does not read.
const TLS_BUFFER: usize = 16 * 1024;
/// Deadline of a mesh TLS handshake, measured from the accept (spec §7.13 "The receiver").
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);
/// Maximum concurrent inbound mesh TLS handshakes across all source addresses (MTL-22).
pub const MAX_HANDSHAKES: usize = 256;
/// Maximum concurrent inbound mesh TLS handshakes from one source address (MTL-22).
pub const MAX_HANDSHAKES_PER_IP: usize = 16;

#[derive(Default)]
struct Slots {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
}

/// The slots of the handshakes that run (MTL-22).
#[derive(Default)]
pub(crate) struct ReceiverState(Mutex<Slots>);

impl ReceiverState {
    fn acquire_slot(&self, peer_ip: IpAddr) -> Option<HandshakeSlot<'_>> {
        let ip = peer_ip.to_canonical();
        let mut slots = lock(&self.0);
        if slots.total >= MAX_HANDSHAKES {
            return None;
        }
        let count = slots.per_ip.get(&ip).copied().unwrap_or(0);
        if count >= MAX_HANDSHAKES_PER_IP {
            return None;
        }
        slots.total += 1;
        slots.per_ip.insert(ip, count + 1);
        Some(HandshakeSlot { state: self, ip })
    }
}

struct HandshakeSlot<'a> {
    state: &'a ReceiverState,
    ip: IpAddr,
}

impl Drop for HandshakeSlot<'_> {
    fn drop(&mut self) {
        let mut slots = lock(&self.state.0);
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
    signals: &'a MeshTlsSignals,
    slots: &'a ReceiverState,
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
            signals: shared.mesh_tls_signals(),
            slots: shared.mesh_receiver(),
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
    fn plain(&self) {
        if self.first_result() {
            self.signals.plain(Direction::Inbound);
        }
    }

    fn refused(&self) {
        if self.first_result() {
            self.signals
                .refused(Direction::Inbound, self.peer, self.dst);
        }
    }

    fn failed(&self, reason: Reason) {
        if self.first_result() {
            self.signals
                .failed(Direction::Inbound, reason, self.peer, "");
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
    /// connection, or the client with the bytes that it sent. `None`: there is no client to answer,
    /// and `abort` can have ended, so nobody polls it again.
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
        match heard {
            Heard::Shutdown => None,
            Heard::Decided(ReceiverDecision::MeshTls) => {
                let decrypted = self.handshake(client, hello, abort).await;
                decrypted.map(|(client, _)| client)
            }
            Heard::Decided(_) | Heard::Gone(_) | Heard::TimedOut => Some(client.with_prefix(hello)),
        }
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
        let socket = client.socket().replaying(hello);
        let done = tokio::select! {
            biased;
            () = abort => None,
            done = self.accept(socket.clone()) => Some(done),
        };
        let reason = match done {
            Some(Ok((stream, peer))) => {
                if self.first_result() {
                    self.signals.mtls(Direction::Inbound);
                }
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

    async fn accept(&self, socket: Socket) -> Result<(ServerTlsStream, String), Reason> {
        let _slot = self
            .slots
            .acquire_slot(self.peer.ip())
            .ok_or(Reason::Limit)?;
        let held = self.certificate.held().ok_or(Reason::NoCertificate)?;
        if held.credentials.validity().not_after <= unix_now() {
            return Err(Reason::Expired);
        }
        let config = held.receiver.ok_or(Reason::Protocol)?;
        let deadline = HANDSHAKE_DEADLINE.saturating_sub(self.started.elapsed());
        let accept = TlsAcceptor::from(config)
            .accept_with(socket, |conn| conn.set_buffer_limit(Some(TLS_BUFFER)));
        let (socket, conn) = tokio::time::timeout(deadline, accept)
            .await
            .map_err(|_| Reason::Timeout)?
            .map_err(|e| handshake_reason(&e))?
            .into_inner();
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
        Ok((ServerTlsStream::new_mesh(socket, conn), peer))
    }
}
