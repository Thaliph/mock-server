//! The opaque tunnel (spec §4.1): bytes are relayed unchanged in both directions, with no idle
//! timeout. Each side is a plain TCP or a TLS [`Stream`] (an opaque decrypted tunnel). A FIN on one side reaches the other as a FIN; a reset (or any socket failure) on one
//! side reaches the other as a reset (`SO_LINGER` 0), also after a FIN. The bytes relayed and the
//! side that failed are recorded for the access line and the metrics.

use std::future::Future;
use std::io;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest};
use tokio::net::TcpStream;

use crate::access::Outcome;
use crate::mesh::receiver::Receiver;
use crate::transport::Stream;

const CHUNK: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq)]
pub enum Side {
    Client,
    Upstream,
}

/// How a tunnel ended.
pub struct Tunnelled {
    /// Bytes read from the client, including those read by detection.
    pub to_upstream: u64,
    /// Bytes read from the destination, including those read by detection.
    pub to_client: u64,
    pub outcome: Outcome,
    pub error: Option<io::Error>,
}

/// Writes `data` and pushes it out (a TLS stream buffers until flushed).
async fn send(to: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> io::Result<()> {
    to.write_all(data).await?;
    to.flush().await
}

/// Copies `from` to `to` until `from` sends a FIN, which is passed on as a FIN (`close_notify`
/// first over TLS). A failure is returned with the side it happened on.
async fn copy(
    from: &mut (impl AsyncRead + Unpin),
    from_side: Side,
    to: &mut (impl AsyncWrite + Unpin),
    to_side: Side,
    count: &AtomicU64,
) -> Result<(), (Side, io::Error)> {
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = from.read(&mut buf).await.map_err(|e| (from_side, e))?;
        if n == 0 {
            return to.shutdown().await.map_err(|e| (to_side, e));
        }
        count.fetch_add(n as u64, Ordering::Relaxed);
        send(to, &buf[..n]).await.map_err(|e| (to_side, e))?;
    }
}

/// Resolves when the socket has a pending error (a reset, also after a FIN was read).
pub(crate) async fn failed(s: &TcpStream, side: Side) -> (Side, io::Error) {
    loop {
        if let Err(e) = s.ready(Interest::ERROR).await {
            return (side, e);
        }
        match s.take_error() {
            Ok(Some(e)) => return (side, e),
            Err(e) => return (side, e),
            // Ready without an error: nothing to report, do not spin.
            Ok(None) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// Makes the close of `s` a reset.
pub(crate) fn abort(s: &TcpStream) {
    let _ = SockRef::from(s).set_linger(Some(Duration::ZERO));
}

/// What detection learned before the tunnel starts.
pub enum Early {
    /// A side failed (a reset) while the first bytes were read.
    Failed(Side, io::Error),
    /// The grace ended during detection.
    Shutdown,
}

/// Why a tunnel ended other than by both sides finishing.
enum Ended {
    Failed(Side, io::Error),
    Shutdown,
    /// The mode switched to mock, which does not keep this tunnel (spec §8 "Switching").
    MockClosed,
}

/// Writes the bytes read during detection to their side, then relays until both sides are done,
/// a side fails (the other one gets a reset), `abort` resolves (both are closed) or
/// `mock_close` resolves (both are closed, outcome `MockClosed`). With `receiver`, the client did
/// not say yet that it is a plain one: its first bytes wait for that ([`Receiver::pass`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn tunnel(
    client: &mut Stream,
    upstream: &mut Stream,
    to_upstream: Vec<u8>,
    to_client: Vec<u8>,
    early: Option<Early>,
    receiver: Option<&Receiver<'_>>,
    abort_signal: impl Future<Output = ()>,
    mock_close: impl Future<Output = ()>,
) -> Tunnelled {
    let (client_socket, upstream_socket) = (client.socket(), upstream.socket());
    let mut mock_close = pin!(mock_close);
    let mut abort_signal = pin!(abort_signal);
    // A close already due (a switch during detection) wins before any byte is written to
    // either side (#608).
    let closed = tokio::select! {
        biased;
        () = &mut mock_close => true,
        () = std::future::ready(()) => false,
    };
    let (up, down) = if closed {
        (0, 0)
    } else {
        (to_upstream.len() as u64, to_client.len() as u64)
    };
    let up_count = AtomicU64::new(up);
    let down_count = AtomicU64::new(down);
    let result = match early {
        _ if closed => Err(Ended::MockClosed),
        Some(Early::Shutdown) => Err(Ended::Shutdown),
        early => {
            let (to_upstream, held) = match receiver.filter(|_| early.is_none()) {
                Some(receiver) => (Vec::new(), Some((receiver, to_upstream))),
                None => (to_upstream, None),
            };
            let (up, down) = tokio::join!(send(upstream, &to_upstream), send(client, &to_client));
            match (up, down, early) {
                (Err(e), _, _) => Err(Ended::Failed(Side::Upstream, e)),
                (_, Err(e), _) => Err(Ended::Failed(Side::Client, e)),
                (_, _, Some(Early::Failed(side, e))) => Err(Ended::Failed(side, e)),
                _ => {
                    let (mut client_read, mut client_write) = tokio::io::split(&mut *client);
                    let (mut upstream_read, mut upstream_write) = tokio::io::split(&mut *upstream);
                    // The close is polled first: no further copy once it is due.
                    tokio::select! {
                        biased;
                        () = &mut mock_close => Err(Ended::MockClosed),
                        () = &mut abort_signal => Err(Ended::Shutdown),
                        r = async {
                            tokio::try_join!(
                                async {
                                    if let Some((receiver, held)) = held {
                                        let passed = receiver.pass(&mut client_read, held, &up_count).await.map_err(|e| (Side::Client, e))?;
                                        send(&mut upstream_write, &passed).await.map_err(|e| (Side::Upstream, e))?;
                                    }
                                    copy(&mut client_read, Side::Client, &mut upstream_write, Side::Upstream, &up_count).await
                                },
                                copy(&mut upstream_read, Side::Upstream, &mut client_write, Side::Client, &down_count),
                            )
                        } => r.map(|_| ()).map_err(|(side, e)| Ended::Failed(side, e)),
                        (side, e) = failed(client_socket.tcp(), Side::Client) => Err(Ended::Failed(side, e)),
                        (side, e) = failed(upstream_socket.tcp(), Side::Upstream) => Err(Ended::Failed(side, e)),
                    }
                }
            }
        }
    };
    let (outcome, error) = match result {
        Ok(()) => (Outcome::Ok, None),
        Err(Ended::Shutdown) => (Outcome::Shutdown, None),
        Err(Ended::MockClosed) => (Outcome::MockClosed, None),
        Err(Ended::Failed(side, e)) => {
            // The other side sees what this one did: a reset.
            match side {
                Side::Upstream => {
                    abort(client_socket.tcp());
                    (Outcome::UpstreamReset, Some(e))
                }
                Side::Client => {
                    // Also the client: it can be one that this side gave up.
                    abort(client_socket.tcp());
                    abort(upstream_socket.tcp());
                    (Outcome::ClientAbort, Some(e))
                }
            }
        }
    };
    Tunnelled {
        to_upstream: up_count.load(Ordering::Relaxed),
        to_client: down_count.load(Ordering::Relaxed),
        outcome,
        error,
    }
}
