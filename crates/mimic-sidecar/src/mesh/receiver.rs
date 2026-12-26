//! Inbound mesh connection recognition and TLS 1.3 mTLS handshake (spec §7.13 "The receiver",
//! design `docs/design/mesh-security.md` §8).
//!
//! Step 7 delivers recognition, handshake, ALPN verification, peer identity extraction, server-first
//! app byte handling (connecting to the app immediately in `off` and `permissive` so banners do not
//! deadlock), and the decrypted stream for `off` and `permissive` modes. Step 8 adds the 100 ms
//! timing tests, late ClientHello monitoring after plain bytes leave, and the 256 / 16 handshake
//! slot limits. Step 9 adds `strict` ordering and `plainPorts`.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mimic_core::mesh::tls::{ReceiverDecision, TlsMode, receiver_decision};
use mimic_core::proxy::DETECT_LIMIT;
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
/// arrives, completes the TLS 1.3 handshake, verifies ALPN explicitly (`rustls` accepts a caller
/// offering none), and extracts the peer's `<namespace>/<application>` identity.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn accept(
    mut client: TcpStream,
    dst: SocketAddr,
    mode: TlsMode,
    cert_state: &CertificateState,
    started: Instant,
    stall: Duration,
    abort: impl Future<Output = ()>,
) -> Inbound {
    let mut abort = pin!(abort);
    let mut upstream = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(dst)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("connect timeout".to_string()),
    };
    let mut buf = Vec::new();
    let mut app_buf = Vec::new();
    let mut chunk = [0u8; READ_CHUNK];
    let mut app_chunk = [0u8; READ_CHUNK];
    let dead_deadline = tokio::time::sleep(stall);
    let mut dead_deadline = pin!(dead_deadline);
    loop {
        // Do not hold/flush an HTTP/2 server's initial SETTINGS frame as a plain banner.
        let app_waiting = !app_buf.is_empty() && !could_be_h2_settings(&app_buf);
        let decision = receiver_decision(
            mode,
            dst.port(),
            &[],
            &buf,
            started.elapsed(),
            app_waiting,
            false,
        );
        let hold_wait = match decision {
            ReceiverDecision::MeshTls => {
                return handshake(
                    client,
                    buf,
                    upstream,
                    app_buf,
                    cert_state,
                    started,
                    abort.as_mut(),
                )
                .await;
            }
            ReceiverDecision::Plain | ReceiverDecision::RefusePlain => {
                if mode == TlsMode::Strict {
                    opaque::abort(&client);
                    return Inbound::Closed;
                }
                return Inbound::Plain {
                    client,
                    client_bytes: buf,
                    upstream,
                    app_bytes: app_buf,
                };
            }
            ReceiverDecision::ResetLate => {
                opaque::abort(&client);
                return Inbound::Closed;
            }
            ReceiverDecision::SendAppPlain => {
                let Ok(up) = upstream else {
                    return Inbound::Plain {
                        client,
                        client_bytes: buf,
                        upstream,
                        app_bytes: app_buf,
                    };
                };
                if client.write_all(&app_buf).await.is_err() {
                    return Inbound::Closed;
                }
                app_buf.clear();
                return Inbound::PlainBanner {
                    client,
                    upstream: up,
                    client_bytes: buf,
                };
            }
            ReceiverDecision::HoldApp(rem) => Some(rem),
            ReceiverDecision::Wait => None,
        };
        let want = READ_CHUNK.min(DETECT_LIMIT.saturating_sub(buf.len()).max(1));
        let watch_app = upstream.is_ok() && app_buf.is_empty();
        let dead_wait = upstream.is_err();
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
                        Inbound::Closed
                    } else {
                        Inbound::Plain {
                            client,
                            client_bytes: buf,
                            upstream,
                            app_bytes: app_buf,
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
                Ok(n) if n > 0 => app_buf.extend_from_slice(&app_chunk[..n]),
                Ok(_) | Err(_) => {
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
async fn handshake(
    client: TcpStream,
    hello: Vec<u8>,
    upstream: Result<TcpStream, String>,
    app_bytes: Vec<u8>,
    cert_state: &CertificateState,
    started: Instant,
    abort: impl Future<Output = ()>,
) -> Inbound {
    let Some(creds) = cert_state.current() else {
        tracing::debug!(target: "mesh", "inbound mesh handshake refused: no certificate");
        opaque::abort(&client);
        return Inbound::Closed;
    };
    let clock = Arc::new(DefaultTimeProvider);
    let Ok(config) = creds.receiver(clock) else {
        opaque::abort(&client);
        return Inbound::Closed;
    };
    let Ok(mut conn) = ServerConnection::new(Arc::new(config)) else {
        opaque::abort(&client);
        return Inbound::Closed;
    };
    conn.set_buffer_limit(Some(16 * 1024));
    let mut socket = Socket::with_prefix(client, hello);
    let deadline = HANDSHAKE_DEADLINE.saturating_sub(started.elapsed());
    let mut abort = pin!(abort);

    let done = tokio::select! {
        biased;
        () = &mut abort => Err("shutdown"),
        res = tokio::time::timeout(deadline, drive_handshake(&mut socket, &mut conn)) => match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err("handshake failed"),
            Err(_) => Err("handshake timeout"),
        }
    };
    if let Err(reason) = done {
        tracing::debug!(target: "mesh", reason, "inbound mesh handshake ended");
        opaque::abort(socket.tcp());
        return Inbound::Closed;
    }
    // `rustls` accepts a caller that offers no ALPN even when `alpn_protocols` is set (§7.13).
    if conn.alpn_protocol() != Some(mimic_mesh_tls::ALPN) {
        tracing::debug!(target: "mesh", "inbound mesh handshake refused: missing ALPN");
        opaque::abort(socket.tcp());
        return Inbound::Closed;
    }
    let peer = conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .and_then(|leaf| mimic_mesh_tls::leaf_identity(leaf.as_ref()))
        .map(|id| id.application.to_string());
    let Some(peer) = peer else {
        tracing::debug!(target: "mesh", "inbound mesh handshake refused: missing peer identity");
        opaque::abort(socket.tcp());
        return Inbound::Closed;
    };
    Inbound::Mesh {
        client: Stream::server_tls(ServerTlsStream::new_mesh(socket, conn)),
        peer,
        upstream,
        app_bytes,
    }
}

/// Drives a `rustls::ServerConnection` handshake to completion over a Tokio `Socket`.
async fn drive_handshake(socket: &mut Socket, conn: &mut ServerConnection) -> std::io::Result<()> {
    let mut read_buf = [0u8; READ_CHUNK];
    while conn.is_handshaking() {
        while conn.wants_write() {
            let mut out = Vec::new();
            conn.write_tls(&mut out)?;
            if !out.is_empty() {
                socket.write_all(&out).await?;
                socket.flush().await?;
            }
        }
        if !conn.is_handshaking() {
            break;
        }
        if conn.wants_read() {
            let n = socket.read(&mut read_buf).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "peer closed during handshake",
                ));
            }
            let mut slice = &read_buf[..n];
            while !slice.is_empty() {
                let consumed = conn.read_tls(&mut slice)?;
                if consumed == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "tls handshake buffer full",
                    ));
                }
                if let Err(err) = conn.process_new_packets() {
                    // Flush any fatal TLS alert generated before returning.
                    while conn.wants_write() {
                        let mut out = Vec::new();
                        if conn.write_tls(&mut out).is_ok() && !out.is_empty() {
                            let _ = socket.write_all(&out).await;
                        } else {
                            break;
                        }
                    }
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, err));
                }
            }
        }
    }
    while conn.wants_write() {
        let mut out = Vec::new();
        conn.write_tls(&mut out)?;
        if !out.is_empty() {
            socket.write_all(&out).await?;
            socket.flush().await?;
        }
    }
    Ok(())
}
