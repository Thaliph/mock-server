//! Gateway TLS termination with bounded 4-turn cryptographic handshakes (`GW-108`, `GW-109`,
//! `GW-110`, `GW-123`, `GW-125`, spec §7.10, decision 18).
//!
//! Uses `LazyConfigAcceptor` (ClientHello read with zero turns held) followed by a manual
//! `rustls::ServerConnection` handshake loop that acquires a turn permit strictly around
//! `Accepted::into_connection` and `ServerConnection::process_new_packets` (on `spawn_blocking`),
//! releasing it before every socket read or write — including HelloRetryRequest 2nd ClientHellos.

use std::cell::Cell;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustls::crypto::CryptoProvider;
use rustls::server::{
    Accepted, AcceptedAlert, Acceptor, ResolvesServerCert, ServerSessionMemoryCache,
    StoresServerSessions,
};
use rustls::sign::CertifiedKey;
use rustls::{ServerConfig, ServerConnection};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;
use tokio_rustls::LazyConfigAcceptor;

use super::state::GatewayState;
use crate::transport::{ServerTlsStream, Socket};

/// Maximum concurrent cryptographic handshake turns across the process (decision 18, `GW-125`).
pub const HANDSHAKE_TURNS: usize = 4;

/// Maximum buffered TLS ciphertext to write per connection (spec §7.10, `GW-109`, `GW-124`).
const TLS_SEND_BUFFER_LIMIT: usize = 16 * 1024;

/// Bounded server-side session resumption cache (stateless tickets disabled via rustls default).
const SESSION_CACHE_CAPACITY: usize = 256;

/// Wrapper function injected by `GW-125` tests to instrument `SigningKey::sign`.
pub type CertWrapper = Arc<dyn Fn(Arc<CertifiedKey>) -> Arc<CertifiedKey> + Send + Sync>;

thread_local! {
    static IN_TURN: Cell<bool> = const { Cell::new(false) };
}

/// Returns `true` when the current thread holds a handshake turn permit (`GW-125`).
#[doc(hidden)]
pub fn in_handshake_turn() -> bool {
    IN_TURN.with(Cell::get)
}

/// Turn-enforcement mode used solely by `GW-125` mutant verification tests.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnMode {
    All,
    IntoConnectionOnly,
    None,
}

#[derive(Debug)]
struct NoCert;

impl ResolvesServerCert for NoCert {
    fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        None
    }
}

#[derive(Debug)]
struct FixedCert(Arc<CertifiedKey>);

impl ResolvesServerCert for FixedCert {
    fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
}

struct TurnGuard {
    _permit: Option<OwnedSemaphorePermit>,
    active: Arc<AtomicUsize>,
    prev: bool,
}

impl TurnGuard {
    fn enter(
        permit: Option<OwnedSemaphorePermit>,
        active: Arc<AtomicUsize>,
        peak: &AtomicUsize,
    ) -> TurnGuard {
        let cur = active.fetch_add(1, Ordering::AcqRel) + 1;
        peak.fetch_max(cur, Ordering::AcqRel);
        let prev = IN_TURN.with(|c| c.replace(true));
        TurnGuard {
            _permit: permit,
            active,
            prev,
        }
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        IN_TURN.with(|c| c.set(self.prev));
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared TLS configuration and 4-turn semaphore held on `Gateway`.
pub(crate) struct TlsState {
    provider: Arc<CryptoProvider>,
    sessions: Arc<dyn StoresServerSessions>,
    no_cert: Arc<ServerConfig>,
    turns: Arc<Semaphore>,
    active_turns: Arc<AtomicUsize>,
    peak_turns: Arc<AtomicUsize>,
    cert_wrapper: Mutex<Option<CertWrapper>>,
}

impl TlsState {
    pub(crate) fn new() -> TlsState {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let sessions = ServerSessionMemoryCache::new(SESSION_CACHE_CAPACITY);
        let mut no_cert = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .expect("ring supports TLS 1.3 and TLS 1.2")
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(NoCert));
        no_cert.alpn_protocols = alpn();
        no_cert.max_early_data_size = 0;
        no_cert.send_half_rtt_data = false;
        no_cert.session_storage = sessions.clone();
        TlsState {
            provider,
            sessions,
            no_cert: Arc::new(no_cert),
            turns: Arc::new(Semaphore::new(HANDSHAKE_TURNS)),
            active_turns: Arc::new(AtomicUsize::new(0)),
            peak_turns: Arc::new(AtomicUsize::new(0)),
            cert_wrapper: Mutex::new(None),
        }
    }

    pub(crate) fn set_cert_wrapper(&self, wrapper: CertWrapper) {
        *self
            .cert_wrapper
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(wrapper);
    }

    pub(crate) fn peak_turns(&self) -> usize {
        self.peak_turns.load(Ordering::Acquire)
    }

    fn maybe_wrap(&self, cert: Arc<CertifiedKey>) -> Arc<CertifiedKey> {
        let wrapper = self
            .cert_wrapper
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match wrapper {
            Some(wrap) => wrap(cert),
            None => cert,
        }
    }

    fn build_server_config(&self, cert: Arc<CertifiedKey>) -> Arc<ServerConfig> {
        let mut cfg = ServerConfig::builder_with_provider(self.provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .expect("ring supports TLS 1.3 and TLS 1.2")
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(FixedCert(cert)));
        cfg.alpn_protocols = alpn();
        cfg.max_early_data_size = 0;
        cfg.send_half_rtt_data = false;
        cfg.session_storage = self.sessions.clone();
        Arc::new(cfg)
    }
}

/// The ALPN name of HTTP/2 (RFC 9113 §3.2).
const ALPN_H2: &[u8] = b"h2";

/// The ALPN protocols of the gateway, the preferred one first (spec §7.10, #816).
fn alpn() -> Vec<Vec<u8>> {
    vec![ALPN_H2.to_vec(), b"http/1.1".to_vec()]
}

/// Completed gateway TLS handshake metadata.
pub(crate) struct HandshakeOk {
    pub(crate) stream: ServerTlsStream,
    /// ALPN selected HTTP/2; without ALPN the connection is HTTP/1.1.
    pub(crate) h2: bool,
    /// Normalised SNI (lowercase, one trailing `.` stripped; `None` without SNI or for IP literal).
    pub(crate) sni: Option<String>,
    /// Pinned name of the listener chosen by SNI for `421` misdirected checks (`GW-107`, `GW-110`).
    pub(crate) listener_name: String,
}

/// Reason a gateway TLS handshake failed (maps directly to `mimic_gateway_tls_handshakes_total`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HandshakeErr {
    NoCertificate,
    Failed,
}

/// Normalises ClientHello `server_name` per spec §7.10 (lowercase, strip one trailing `.`;
/// empty or IP literal counts as no SNI).
pub(crate) fn normalise_sni(raw: Option<&str>) -> Option<String> {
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
    Some(stripped.to_ascii_lowercase())
}

/// Accepts one gateway TLS connection on `port` within `deadline` (`accepted + header_timeout`).
pub(crate) async fn accept(
    tls: &TlsState,
    state: &GatewayState,
    port: u16,
    tcp: TcpStream,
    deadline: Instant,
    mut stop: watch::Receiver<bool>,
) -> Result<HandshakeOk, HandshakeErr> {
    let socket = Socket::new(tcp);

    // Stage A: read the full ClientHello with 0 turns held.
    let acceptor = LazyConfigAcceptor::new(Acceptor::default(), socket);
    let start = tokio::select! {
        res = tokio::time::timeout_at(deadline, acceptor) => match res {
            Ok(Ok(start)) => start,
            _ => return Err(HandshakeErr::Failed),
        },
        _ = stop.wait_for(|s| *s) => return Err(HandshakeErr::Failed),
    };
    let (accepted, mut io) = (start.accepted, start.io);

    // Stage B: SNI listener & certificate lookup with 0 turns held.
    let raw_sni = accepted.client_hello().server_name().map(str::to_string);
    let sni = normalise_sni(raw_sni.as_deref());
    let resolved = state.current().and_then(|installed| {
        let selected = installed.table.select_sni(port, raw_sni.as_deref())?;
        let listener_view = installed
            .view
            .listeners
            .get(&port)?
            .get(selected.listener)?;
        let certs = listener_view.certificates.as_ref()?;
        let cert = certs.iter().find_map(|name| state.certs().get(name))?;
        Some((selected.name.to_string(), cert))
    });
    let Some((listener_name, cert)) = resolved else {
        if let Err((_, alert)) = accepted.into_connection(tls.no_cert.clone()) {
            flush_alert(&mut io, alert, deadline, &mut stop).await;
        }
        return Err(HandshakeErr::NoCertificate);
    };

    let cert = tls.maybe_wrap(cert);
    let server_config = tls.build_server_config(cert);

    // Stage C: 4-turn cryptographic handshake driver (production always uses TurnMode::All).
    let stream = drive_handshake(
        tls,
        accepted,
        io,
        server_config,
        deadline,
        &mut stop,
        TurnMode::All,
    )
    .await?;

    let h2 = stream.alpn_protocol() == Some(ALPN_H2);
    Ok(HandshakeOk {
        stream,
        h2,
        sni,
        listener_name,
    })
}

async fn wait_peer_disconnect(tcp: &TcpStream) {
    let mut peek = [0u8; 1];
    match tcp.peek(&mut peek).await {
        Ok(0) | Err(_) => {}
        // Pipelined bytes (e.g., CCS or early data): do not false-trigger or spin.
        Ok(_) => std::future::pending::<()>().await,
    }
}

async fn acquire_turn(
    turns: &Arc<Semaphore>,
    deadline: Instant,
    stop: &mut watch::Receiver<bool>,
    watch_disconnect: Option<&TcpStream>,
) -> Result<OwnedSemaphorePermit, HandshakeErr> {
    tokio::select! {
        biased;
        _ = stop.wait_for(|s| *s) => Err(HandshakeErr::Failed),
        _ = async {
            match watch_disconnect {
                Some(tcp) => wait_peer_disconnect(tcp).await,
                None => std::future::pending().await,
            }
        } => Err(HandshakeErr::Failed),
        res = tokio::time::timeout_at(deadline, turns.clone().acquire_owned()) => match res {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(HandshakeErr::Failed),
        },
    }
}

async fn drive_handshake(
    tls: &TlsState,
    accepted: Accepted,
    mut io: Socket,
    server_config: Arc<ServerConfig>,
    deadline: Instant,
    stop: &mut watch::Receiver<bool>,
    mode: TurnMode,
) -> Result<ServerTlsStream, HandshakeErr> {
    // Turn 1: process 1st ClientHello via `Accepted::into_connection`.
    // A legitimate TLS 1.2/1.3 client has not sent TCP FIN yet, so watch for peer FIN/RST
    // while queued to avoid holding connection slots or burning signing turns on dead peers.
    let conn_res = match mode {
        TurnMode::All | TurnMode::IntoConnectionOnly => {
            let permit = acquire_turn(&tls.turns, deadline, stop, Some(io.tcp())).await?;
            let active = tls.active_turns.clone();
            let peak = tls.peak_turns.clone();
            tokio::task::spawn_blocking(move || {
                let _guard = TurnGuard::enter(Some(permit), active, &peak);
                accepted.into_connection(server_config)
            })
            .await
            .map_err(|_| HandshakeErr::Failed)?
        }
        TurnMode::None => {
            tokio::task::spawn_blocking(move || accepted.into_connection(server_config))
                .await
                .map_err(|_| HandshakeErr::Failed)?
        }
    };

    let mut conn = match conn_res {
        Ok(mut conn) => {
            conn.set_buffer_limit(Some(TLS_SEND_BUFFER_LIMIT));
            conn
        }
        Err((_, alert)) => {
            flush_alert(&mut io, alert, deadline, stop).await;
            return Err(HandshakeErr::Failed);
        }
    };

    // Subsequent handshake rounds (HRR 2nd ClientHello, TLS 1.2 ClientKeyExchange, TLS 1.3 Finished).
    while conn.is_handshaking() {
        flush_tls_writes(&mut conn, &mut io, deadline, stop).await?;
        if !conn.is_handshaking() {
            break;
        }
        if conn.wants_read() {
            read_tls_once(&mut conn, &mut io, deadline, stop).await?;
        }
        let (returned, processed) = match mode {
            TurnMode::All => {
                // Keep Turn 2+ free of Ok(0) disconnect abort so pipelined Finished + HTTP + FIN works.
                let permit = acquire_turn(&tls.turns, deadline, stop, None).await?;
                let active = tls.active_turns.clone();
                let peak = tls.peak_turns.clone();
                tokio::task::spawn_blocking(move || {
                    let _guard = TurnGuard::enter(Some(permit), active, &peak);
                    let res = conn.process_new_packets().map(|_| ());
                    (conn, res)
                })
                .await
                .map_err(|_| HandshakeErr::Failed)?
            }
            TurnMode::IntoConnectionOnly | TurnMode::None => {
                tokio::task::spawn_blocking(move || {
                    let res = conn.process_new_packets().map(|_| ());
                    (conn, res)
                })
                .await
                .map_err(|_| HandshakeErr::Failed)?
            }
        };
        conn = returned;
        if processed.is_err() {
            let _ = flush_tls_writes(&mut conn, &mut io, deadline, stop).await;
            return Err(HandshakeErr::Failed);
        }
    }

    // Flush Finished / NewSessionTicket with 0 turns held.
    flush_tls_writes(&mut conn, &mut io, deadline, stop).await?;

    Ok(ServerTlsStream::new(io, conn))
}

async fn flush_alert(
    io: &mut Socket,
    mut alert: AcceptedAlert,
    deadline: Instant,
    stop: &mut watch::Receiver<bool>,
) {
    let mut buf = Vec::new();
    let _ = alert.write_all(&mut buf);
    if !buf.is_empty() {
        tokio::select! {
            _ = async {
                if tokio::time::timeout_at(deadline, io.write_all(&buf))
                    .await
                    .is_ok_and(|r| r.is_ok())
                {
                    let _ = tokio::time::timeout_at(deadline, io.flush()).await;
                }
            } => {}
            _ = stop.wait_for(|s| *s) => {}
        }
    }
}

async fn flush_tls_writes(
    conn: &mut ServerConnection,
    io: &mut Socket,
    deadline: Instant,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), HandshakeErr> {
    let mut buf = Vec::new();
    while conn.wants_write() {
        buf.clear();
        if conn.write_tls(&mut buf).is_err() {
            return Err(HandshakeErr::Failed);
        }
        if buf.is_empty() {
            break;
        }
        tokio::select! {
            res = tokio::time::timeout_at(deadline, io.write_all(&buf)) => {
                if !matches!(res, Ok(Ok(()))) {
                    return Err(HandshakeErr::Failed);
                }
            }
            _ = stop.wait_for(|s| *s) => return Err(HandshakeErr::Failed),
        }
    }
    Ok(())
}

async fn read_tls_once(
    conn: &mut ServerConnection,
    io: &mut Socket,
    deadline: Instant,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), HandshakeErr> {
    let mut buf = [0u8; 16 * 1024];
    let n = tokio::select! {
        res = tokio::time::timeout_at(deadline, io.read(&mut buf)) => match res {
            Ok(Ok(n)) if n > 0 => n,
            _ => return Err(HandshakeErr::Failed),
        },
        _ = stop.wait_for(|s| *s) => return Err(HandshakeErr::Failed),
    };
    let mut slice = &buf[..n];
    while !slice.is_empty() {
        if conn
            .read_tls(&mut slice)
            .map_err(|_| HandshakeErr::Failed)?
            == 0
        {
            break;
        }
    }
    Ok(())
}

#[derive(Debug)]
struct HrrTriggerGroup;

struct HrrTriggerActive;

impl rustls::crypto::ActiveKeyExchange for HrrTriggerActive {
    fn complete(
        self: Box<Self>,
        _peer_pub_key: &[u8],
    ) -> Result<rustls::crypto::SharedSecret, rustls::Error> {
        Err(rustls::Error::General(
            "HRR trigger group must not complete".into(),
        ))
    }

    fn pub_key(&self) -> &[u8] {
        &[0x04; 32]
    }

    fn group(&self) -> rustls::NamedGroup {
        rustls::NamedGroup::secp521r1
    }
}

impl rustls::crypto::SupportedKxGroup for HrrTriggerGroup {
    fn start(&self) -> Result<Box<dyn rustls::crypto::ActiveKeyExchange>, rustls::Error> {
        Ok(Box::new(HrrTriggerActive))
    }

    fn name(&self) -> rustls::NamedGroup {
        rustls::NamedGroup::secp521r1
    }
}

static HRR_TRIGGER_GROUP: HrrTriggerGroup = HrrTriggerGroup;

/// Returns a client-side `SupportedKxGroup` (`secp521r1`, unsupported by `ring`) that placed
/// before `X25519` forces the server to emit a TLS 1.3 `HelloRetryRequest` (`GW-125`).
#[doc(hidden)]
pub fn hrr_trigger_kx_group() -> &'static dyn rustls::crypto::SupportedKxGroup {
    &HRR_TRIGGER_GROUP
}

/// Runs one TLS 1.3 handshake (optionally forcing a HelloRetryRequest) through `drive_handshake`
/// under `mode`, returning `peak_turns` so `GW-125` tests prove their `SigningKey` wrapper catches
/// both the no-turns mutant and the `into_connection`-only mutant.
#[doc(hidden)]
pub async fn run_mutant_handshake_check(
    cert: Arc<CertifiedKey>,
    hrr: bool,
    mode: TurnMode,
) -> Result<usize, String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;

    let mut roots = rustls::RootCertStore::empty();
    if let Some(ca) = cert.cert.last() {
        roots.add(ca.clone()).map_err(|e| e.to_string())?;
    }
    let mut client_provider = rustls::crypto::ring::default_provider();
    if hrr {
        client_provider.kx_groups = vec![
            hrr_trigger_kx_group(),
            rustls::crypto::ring::kx_group::X25519,
        ];
    }
    let mut client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(client_provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let client_cfg = Arc::new(client_cfg);

    let tls = Arc::new(TlsState::new());
    let server_cfg = tls.build_server_config(cert);
    let tls_srv = tls.clone();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let socket = Socket::new(tcp);
        let deadline = Instant::now() + Duration::from_secs(5);
        let start = tokio::time::timeout_at(
            deadline,
            LazyConfigAcceptor::new(Acceptor::default(), socket),
        )
        .await
        .map_err(|_| "client hello timeout".to_string())?
        .map_err(|e| e.to_string())?;
        let (_tx, mut stop) = watch::channel(false);
        let mut stream = drive_handshake(
            &tls_srv,
            start.accepted,
            start.io,
            server_cfg,
            deadline,
            &mut stop,
            mode,
        )
        .await
        .map_err(|e| format!("handshake failed: {e:?}"))?;
        let _ = stream.shutdown().await;
        Ok::<_, String>(())
    });

    let tcp = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    let name = rustls::pki_types::ServerName::try_from("flood.example.com".to_string())
        .map_err(|e| e.to_string())?;
    let mut client = tokio_rustls::TlsConnector::from(client_cfg)
        .connect(name, tcp)
        .await
        .map_err(|e| e.to_string())?;
    let _ = client.shutdown().await;
    server.await.map_err(|e| e.to_string())??;
    Ok(tls.peak_turns())
}
