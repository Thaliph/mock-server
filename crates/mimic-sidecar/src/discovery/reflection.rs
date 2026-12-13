//! gRPC server reflection lookup in the sidecar (spec §6.5, GRP-58 to GRP-61): runs at most
//! four direct `h2c` lookups per process start against original inbound destinations, never
//! touching outbound peers, proxy listeners, or the admin listener.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Bytes;
use hyper::header;
use hyper_util::rt::{TokioExecutor, TokioIo};
use mimic_core::grpc::reflection::{Action, Answer, Lookup, LookupResult, Version};
use mimic_core::grpc::schema::{Schema, SchemaError};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use super::metrics::DiscoveryMetrics;

/// Whole-lookup deadline (spec §6.5, GRP-60).
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum ports that attempt reflection per sidecar start (spec §6.5).
const MAX_PORTS: usize = 4;
const H2_MAX_HEADER_LIST: u32 = 16 * 1024;
const H2_WINDOW: u32 = 256 * 1024;
const H2_SEND_BUF: usize = 64 * 1024;

#[derive(Clone)]
enum PortState {
    Pending,
    Loaded(Arc<Schema>),
    Failed,
}

#[derive(Default)]
struct Cache {
    attempted: usize,
    states: BTreeMap<u16, PortState>,
}

/// Answer for the recorder when an inbound `h2c` protobuf-gRPC exchange arrives.
pub(super) enum PortLookup {
    Pending,
    Loaded(Arc<Schema>),
    None,
}

/// Coordinates per-port reflection lookups on a single serial Tokio worker.
pub(super) struct Reflection {
    cache: Mutex<Cache>,
    forbidden: Vec<SocketAddr>,
    metrics: DiscoveryMetrics,
    tx: mpsc::Sender<SocketAddr>,
}

/// Transitions a `Pending` port to `Failed` if the worker drops without committing.
struct PendingGuard<'a> {
    cache: &'a Mutex<Cache>,
    port: u16,
    armed: bool,
}

impl<'a> PendingGuard<'a> {
    fn new(cache: &'a Mutex<Cache>, port: u16) -> PendingGuard<'a> {
        PendingGuard {
            cache,
            port,
            armed: true,
        }
    }

    fn commit_loaded(mut self, schema: Arc<Schema>) {
        self.armed = false;
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.states.insert(self.port, PortState::Loaded(schema));
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(cache.states.get(&self.port), Some(PortState::Pending)) {
                cache.states.insert(self.port, PortState::Failed);
            }
        }
    }
}

fn clear_pending(cache: &Mutex<Cache>, port: u16) {
    let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if matches!(cache.states.get(&port), Some(PortState::Pending)) {
        cache.states.insert(port, PortState::Failed);
    }
}

/// Rejects port 0 and any bound sidecar/admin listener address on the same port.
fn check_target(dst: SocketAddr, forbidden: &[SocketAddr]) -> bool {
    dst.port() != 0
        && !forbidden.iter().any(|b| {
            b.port() == dst.port()
                && (b.ip().is_unspecified() || b.ip().to_canonical() == dst.ip().to_canonical())
        })
}

impl Reflection {
    pub(super) fn start(
        forbidden: Vec<SocketAddr>,
        metrics: DiscoveryMetrics,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Arc<Reflection> {
        let (tx, rx) = mpsc::channel(MAX_PORTS);
        let reflection = Arc::new(Reflection {
            cache: Mutex::new(Cache::default()),
            forbidden,
            metrics,
            tx,
        });
        tokio::spawn(worker(reflection.clone(), rx, shutdown));
        reflection
    }

    pub(super) fn lookup_or_start(&self, dst: SocketAddr) -> PortLookup {
        let port = dst.port();
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = cache.states.get(&port) {
            return match state {
                PortState::Pending => PortLookup::Pending,
                PortState::Loaded(schema) => PortLookup::Loaded(schema.clone()),
                PortState::Failed => PortLookup::None,
            };
        }
        if cache.attempted >= MAX_PORTS {
            cache.states.insert(port, PortState::Failed);
            drop(cache);
            let result = LookupResult::Limit.label();
            self.metrics.grpc_reflection(result);
            tracing::info!(
                target: "discovery",
                port,
                result,
                "grpc reflection unavailable"
            );
            return PortLookup::None;
        }
        if !check_target(dst, &self.forbidden) {
            cache.states.insert(port, PortState::Failed);
            drop(cache);
            let result = LookupResult::Unavailable.label();
            self.metrics.grpc_reflection(result);
            tracing::info!(
                target: "discovery",
                port,
                result,
                "grpc reflection unavailable"
            );
            return PortLookup::None;
        }
        cache.attempted += 1;
        cache.states.insert(port, PortState::Pending);
        if self.tx.try_send(dst).is_err() {
            cache.states.insert(port, PortState::Failed);
            return PortLookup::None;
        }
        PortLookup::Pending
    }
}

enum LookupOutcome {
    Loaded(Version, Schema),
    Failed(LookupResult),
    Cancelled,
}

async fn worker(
    reflection: Arc<Reflection>,
    mut rx: mpsc::Receiver<SocketAddr>,
    shutdown: impl Future<Output = ()>,
) {
    let mut shutdown = pin!(shutdown);
    loop {
        let dst = tokio::select! {
            biased;
            _ = &mut shutdown => break,
            next = rx.recv() => match next {
                Some(dst) => dst,
                None => break,
            },
        };
        let guard = PendingGuard::new(&reflection.cache, dst.port());
        let outcome = tokio::select! {
            biased;
            _ = &mut shutdown => LookupOutcome::Cancelled,
            res = tokio::time::timeout(LOOKUP_TIMEOUT, run_rounds(dst)) => match res {
                Ok(Ok((version, schema))) => LookupOutcome::Loaded(version, schema),
                Ok(Err(err)) => LookupOutcome::Failed(err),
                Err(_) => LookupOutcome::Failed(LookupResult::Timeout),
            },
        };
        match outcome {
            LookupOutcome::Loaded(version, schema) => {
                let services = schema.services();
                let messages = schema.messages();
                let fields = schema.fields();
                guard.commit_loaded(Arc::new(schema));
                reflection
                    .metrics
                    .grpc_reflection(LookupResult::Loaded.label());
                tracing::info!(
                    target: "discovery",
                    port = dst.port(),
                    version = version.label(),
                    services,
                    messages,
                    fields,
                    "grpc reflection loaded"
                );
            }
            LookupOutcome::Failed(err) => {
                drop(guard);
                let result = err.label();
                reflection.metrics.grpc_reflection(result);
                tracing::info!(
                    target: "discovery",
                    port = dst.port(),
                    result,
                    "grpc reflection unavailable"
                );
            }
            LookupOutcome::Cancelled => {
                drop(guard);
                break;
            }
        }
    }
    rx.close();
    while let Ok(queued) = rx.try_recv() {
        clear_pending(&reflection.cache, queued.port());
    }
}

/// Polls `conn` concurrently with `fut` so `run_rounds` owns the HTTP/2 driver without a
/// detached task; cancelling `run_rounds` aborts the TCP socket immediately. Tracks `conn_done`
/// across rounds so a completed `Connection` is never polled again, and polls `fut` once when
/// `conn` finishes cleanly in case all frames are already buffered before EOF.
async fn drive<C, F, T>(conn: &mut Pin<&mut C>, conn_done: &mut bool, fut: F) -> Result<T, ()>
where
    C: Future<Output = hyper::Result<()>>,
    F: Future<Output = T>,
{
    let mut fut = pin!(fut);
    loop {
        if *conn_done {
            return std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
                std::task::Poll::Ready(out) => std::task::Poll::Ready(Ok(out)),
                std::task::Poll::Pending => std::task::Poll::Ready(Err(())),
            })
            .await;
        }
        tokio::select! {
            biased;
            res = conn.as_mut() => {
                *conn_done = true;
                if res.is_err() {
                    return Err(());
                }
            }
            out = &mut fut => return Ok(out),
        }
    }
}

async fn run_rounds(dst: SocketAddr) -> Result<(Version, Schema), LookupResult> {
    let mut lookup = Lookup::new();
    let files = {
        let tcp = TcpStream::connect(dst)
            .await
            .map_err(|_| LookupResult::Unavailable)?;
        tcp.set_nodelay(true)
            .map_err(|_| LookupResult::Unavailable)?;
        let (mut sender, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .adaptive_window(false)
            .initial_stream_window_size(H2_WINDOW)
            .initial_connection_window_size(H2_WINDOW)
            .max_header_list_size(H2_MAX_HEADER_LIST)
            .max_send_buf_size(H2_SEND_BUF)
            .handshake::<_, Full<Bytes>>(TokioIo::new(tcp))
            .await
            .map_err(|_| LookupResult::Unavailable)?;
        let mut conn = pin!(conn);
        let mut conn_done = false;
        let authority = match dst.ip() {
            IpAddr::V4(ip) => format!("{ip}:{}", dst.port()),
            IpAddr::V6(ip) => format!("[{ip}]:{}", dst.port()),
        };
        loop {
            match lookup.next() {
                Action::Done(Ok(files)) => break files,
                Action::Done(Err(err)) => return Err(err),
                Action::Send(round) => {
                    let ready = drive(&mut conn, &mut conn_done, sender.ready())
                        .await
                        .map_err(|()| LookupResult::Unavailable)?;
                    if ready.is_err() {
                        return Err(LookupResult::Unavailable);
                    }
                    let uri = format!("http://{authority}{}", round.version.path());
                    let req = hyper::Request::post(uri)
                        .header(header::CONTENT_TYPE, "application/grpc")
                        .header("te", "trailers")
                        .body(Full::new(Bytes::from(round.body)))
                        .map_err(|_| LookupResult::Unavailable)?;
                    let resp = drive(&mut conn, &mut conn_done, sender.send_request(req))
                        .await
                        .map_err(|()| LookupResult::Unavailable)?
                        .map_err(|_| LookupResult::Unavailable)?;
                    let http_status = resp.status().as_u16();
                    let (parts, body) = resp.into_parts();
                    let collected = drive(
                        &mut conn,
                        &mut conn_done,
                        Limited::new(body, lookup.remaining()).collect(),
                    )
                    .await
                    .map_err(|()| LookupResult::Unavailable)?;
                    let collected = match collected {
                        Ok(c) => c,
                        Err(err) => {
                            if err.downcast_ref::<LengthLimitError>().is_some() {
                                return Err(LookupResult::TooLarge);
                            }
                            return Err(LookupResult::Unavailable);
                        }
                    };
                    let grpc_status_owned = collected
                        .trailers()
                        .and_then(|t| t.get("grpc-status"))
                        .or_else(|| parts.headers.get("grpc-status"))
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let bytes = collected.to_bytes();
                    lookup.answer(Answer {
                        http_status,
                        grpc_status: grpc_status_owned.as_deref(),
                        body: &bytes,
                    });
                }
            }
        }
    };
    let version = files.version();
    let schema = Schema::read(files.iter().map(|(_, bytes)| bytes)).map_err(SchemaError::result)?;
    Ok((version, schema))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grp_61_target_guard_rejects_port_zero_listeners_and_admin_port() {
        let forbidden: Vec<SocketAddr> = vec![
            "0.0.0.0:15001".parse().unwrap(),
            "127.0.0.1:15002".parse().unwrap(),
            "[::]:15003".parse().unwrap(),
            "127.0.0.1:15100".parse().unwrap(),
        ];
        assert!(!check_target("127.0.0.1:0".parse().unwrap(), &forbidden));
        assert!(!check_target(
            "127.0.0.1:15001".parse().unwrap(),
            &forbidden
        ));
        assert!(!check_target("10.0.0.5:15001".parse().unwrap(), &forbidden));
        assert!(!check_target(
            "127.0.0.1:15002".parse().unwrap(),
            &forbidden
        ));
        assert!(!check_target(
            "127.0.0.1:15003".parse().unwrap(),
            &forbidden
        ));
        assert!(!check_target(
            "127.0.0.1:15100".parse().unwrap(),
            &forbidden
        ));
        assert!(check_target("127.0.0.1:50051".parse().unwrap(), &forbidden));
        assert!(check_target("10.0.0.5:15002".parse().unwrap(), &forbidden));
    }

    #[test]
    fn grp_60_pending_guard_clears_pending_on_drop() {
        let cache = Mutex::new(Cache::default());
        cache
            .lock()
            .unwrap()
            .states
            .insert(50051, PortState::Pending);
        {
            let _guard = PendingGuard::new(&cache, 50051);
        }
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(matches!(guard.states.get(&50051), Some(PortState::Failed)));
    }
}
