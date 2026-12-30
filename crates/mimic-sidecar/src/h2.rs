//! The HTTP/2 relay (spec §4.1), prior knowledge (`h2c`, gRPC included): a `hyper` server
//! connection on the client socket and a `hyper` client connection on the destination socket,
//! one for the other, with no pool and no timer. Requests are forwarded as received; the proxy
//! never routes on `Host` and never answers for a destination failure. HTTP/1 goes through the
//! codec ([`crate::http1`]). Each side is a plain TCP or a TLS [`Stream`] (the h2 streams are
//! then the decrypted ones).

use std::future::Future;
use std::io;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Frame, SizeHint};
use hyper::header::{HeaderMap, HeaderName};
use hyper::service::service_fn;
use hyper::{Request, Response, server};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::discovery::Tap;
use crate::exchange::{self, Ctx, RefusedRequest, ReqBody, Tracker};
use crate::listener::Direction;
use crate::load::{Body, Marker, Passed, mark_answer, refused, screen};
use crate::mesh::{MeshState, Slot};
use crate::mock::{self, Mock};
use crate::refuse;
use crate::transport::Stream;

const PROTOCOL: &str = "h2";

/// The client socket, replaying the bytes consumed by protocol detection first.
struct Replay {
    prefix: Vec<u8>,
    pos: usize,
    inner: Stream,
}

impl AsyncRead for Replay {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.pos < this.prefix.len() {
            let n = (this.prefix.len() - this.pos).min(buf.remaining());
            buf.put_slice(&this.prefix[this.pos..this.pos + n]);
            this.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Replay {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// What the HTTP/2 service shares with [`relay`]: the destination connection, on which all
/// the streams of the client connection are multiplexed.
struct State {
    ctx: Ctx,
    tap: Option<Tap>,
    /// Taken when the connection switches to mock (spec §8 "Switching"): the destination
    /// connection ends once the streams in flight have.
    sender: Mutex<Option<hyper::client::conn::http2::SendRequest<ReqBody>>>,
    /// Outbound discovery connections only: the mock that takes the streams opened after a
    /// switch to `mock`.
    mock: Option<Mock>,
    mocked: OnceLock<Arc<mock::Conn>>,
    /// The destination connection was let go on purpose: its end is no failure.
    switched: AtomicBool,
    /// Inbound connections: the check of the load marker of every stream (spec §7.8).
    load: Option<Marker>,
    /// Inbound connections of a meshed sidecar: the `x-mimic-*` fields of the app's responses
    /// are removed (spec §4.1).
    strip: Option<MeshState>,
    /// With a load check, the destination socket stays unused (not one byte written) until
    /// the first stream is forwarded: a refused stream leaves the app with nothing.
    unopened: tokio::sync::Mutex<Option<Stream>>,
    /// The lazily opened destination connection ended.
    driver_ended: Arc<tokio::sync::Notify>,
    driver_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl State {
    /// Opens the destination connection if it is not yet (the first forwarded stream).
    async fn open(&self) -> io::Result<()> {
        let mut unopened = self.unopened.lock().await;
        let Some(upstream) = unopened.take() else {
            return Ok(());
        };
        let (sender, driver) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .handshake::<_, ReqBody>(TokioIo::new(upstream))
            .await
            .map_err(io::Error::other)?;
        *self.sender.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender);
        let ended = self.driver_ended.clone();
        let task = tokio::spawn(async move {
            let _ = driver.await;
            ended.notify_one();
        });
        *self
            .driver_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(task);
        Ok(())
    }
}

/// Ends the lazily opened destination connection with the relay.
struct Closing(Arc<State>);

impl Drop for Closing {
    fn drop(&mut self) {
        if let Some(task) = self
            .0
            .driver_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

/// Relays the HTTP/2 streams of `client` (whose first bytes, `replay`, were already read) to
/// `upstream` until one side closes. A stream the destination fails is reset alone.
pub async fn relay(
    client: Stream,
    upstream: Stream,
    replay: Vec<u8>,
    ctx: Ctx,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    relay_with(
        client,
        upstream,
        replay,
        ctx,
        (None, None, None, None),
        stop,
    )
    .await
}

/// Like [`relay`], with the exchanges also handed to the discovery `tap` (spec §6), the `mock`
/// that takes the streams opened after a switch to `mock` (outbound) and the load marker check
/// (inbound), and the mesh state of a meshed inbound side, which strips `x-mimic-*` fields.
pub(crate) async fn relay_with(
    client: Stream,
    upstream: Stream,
    replay: Vec<u8>,
    ctx: Ctx,
    (tap, mock, load, strip): (Option<Tap>, Option<Mock>, Option<Marker>, Option<MeshState>),
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    let lazy = load.is_some();
    let (sender, driver, unopened) = if lazy {
        (None, None, Some(upstream))
    } else {
        let (sender, driver) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .handshake::<_, ReqBody>(TokioIo::new(upstream))
            .await
            .map_err(io::Error::other)?;
        (Some(sender), Some(Box::pin(driver)), None)
    };
    let state = Arc::new(State {
        ctx: ctx.clone(),
        tap,
        sender: Mutex::new(sender),
        mock,
        mocked: OnceLock::new(),
        switched: AtomicBool::new(false),
        load,
        strip,
        unopened: tokio::sync::Mutex::new(unopened),
        driver_ended: Arc::default(),
        driver_task: Mutex::new(None),
    });
    let shared = state.clone();
    let _closing = Closing(state.clone());
    let left = state.mock.clone();
    let service = service_fn(move |req| forward(state.clone(), req));
    let io = TokioIo::new(Replay {
        prefix: replay,
        pos: 0,
        inner: client,
    });
    let server = server::conn::http2::Builder::new(TokioExecutor::new())
        .auto_date_header(false)
        .serve_connection(io, service);
    let mut server = pin!(server);
    // Dropped as soon as it is done: a finished client connection still holds its handle on
    // the destination socket, which would stay open.
    let mut driver = driver;

    let mut stop = pin!(stop);
    let mut stopping = false;
    let mut driver_done = false;
    let mut leaving = false;
    loop {
        if driver_done {
            driver = None;
        }
        tokio::select! {
            served = server.as_mut() => return finish(&ctx, served),
            () = &mut stop, if !stopping => {
                stopping = true;
                // Shutdown: GOAWAY, streams in flight finish.
                server.as_mut().graceful_shutdown();
            }
            () = async {
                match &left {
                    Some(mock) => mock.left().await,
                    None => std::future::pending().await,
                }
            }, if !leaving && shared.switched.load(Ordering::Acquire) => {
                leaving = true;
                // Back to discovery: the mocked streams in flight finish, then GOAWAY.
                server.as_mut().graceful_shutdown();
            }
            () = async {
                tokio::select! {
                    () = connection_done(&mut driver) => {}
                    () = shared.driver_ended.notified() => {}
                }
            }, if !driver_done => {
                driver_done = true;
                // The destination connection ended: streams in flight finish or fail, and
                // the client is told to open no new one (GOAWAY), unless it was let go of
                // because the connection continues as mocked.
                if !shared.switched.load(Ordering::Acquire) {
                    server.as_mut().graceful_shutdown();
                }
            }
        }
    }
}

/// Resolves when the destination connection ends; never when it is gone already.
async fn connection_done<F: Future + Unpin>(connection: &mut Option<F>) {
    match connection {
        Some(connection) => {
            let _ = connection.await;
        }
        None => std::future::pending().await,
    }
}

/// The end of the client connection: one the client broke at connection level (`h2` sent
/// `GOAWAY` with an error) is logged as rejected; a client that just leaves is not.
fn finish(ctx: &Ctx, served: Result<(), hyper::Error>) -> io::Result<()> {
    let Err(e) = served else {
        return Ok(());
    };
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&e);
    while let Some(err) = source {
        if let Some(h2) = err.downcast_ref::<h2::Error>()
            && h2.is_go_away()
            && !h2.is_remote()
            && h2.reason() != Some(h2::Reason::NO_ERROR)
        {
            exchange::rejected(ctx);
            break;
        }
        source = err.source();
    }
    Err(io::Error::other(e))
}

async fn forward(
    state: Arc<State>,
    req: Request<hyper::body::Incoming>,
) -> Result<Response<Body>, Box<dyn std::error::Error + Send + Sync>> {
    // A stream opened after the switch to mock is never forwarded (spec §8 "Switching").
    if let Some(mock) = state.mock.as_ref().filter(|mock| mock.active()) {
        state.switched.store(true, Ordering::Release);
        state
            .sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let conn = state
            .mocked
            .get_or_init(|| mock.switched_h2(state.ctx.clone()));
        let answered = conn.serve(req).await?;
        return Ok(answered.map(|body| body.map_err(|never| match never {}).boxed_unsync()));
    }
    // The sidecar's own time (spec §9): the request leg, then the response leg; the connection
    // setup, the wait for the stream window and the destination's time are left out.
    let began = Instant::now();
    let mut req = req;
    // A load request is checked, loses its ticket, is not discovered, and its answer is marked.
    let load_run = match &state.load {
        Some(marker) => match screen(marker, state.tap.as_ref(), req.headers_mut()) {
            Ok(run) => run,
            Err(refusal) => return Ok(refused(refusal)),
        },
        None => None,
    };
    let mut spent = began.elapsed();
    // Admission (spec §4.1 "Admission contract"), after the load marker: a `599` takes no
    // place. The wait is not the sidecar's own time.
    let slot = match state.strip.as_ref() {
        Some(mesh) => match mesh.admitter().admit().await {
            Ok(slot) => Some(slot),
            Err(refusal) => {
                if let (Some(marker), Some(_)) = (state.load.as_ref(), &load_run) {
                    marker.passed(Passed::RefusedAdmission);
                }
                let response = refuse::h2_response(refusal.reason(), state.ctx.dst, &mesh.origin());
                let request = RefusedRequest {
                    method: Some(req.method().as_str()),
                    path: Some(req.uri().path()),
                    uri_authority: req.uri().authority().map(|a| a.as_str()),
                    host: req
                        .headers()
                        .get(hyper::header::HOST)
                        .map(|host| host.to_str().unwrap_or("")),
                };
                // A load request was counted as one already.
                let tap = state.tap.as_ref().filter(|_| load_run.is_none());
                exchange::admission_refused(
                    &state.ctx,
                    PROTOCOL,
                    tap,
                    &request,
                    refusal,
                    began.elapsed(),
                );
                return Ok(response);
            }
        },
        None => None,
    };
    if let (Some(marker), Some(_)) = (state.load.as_ref(), &load_run) {
        marker.passed(Passed::Forwarded);
    }
    state.open().await?;
    let resumed = Instant::now();
    let sender = state
        .sender
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some(mut sender) = sender else {
        // The destination connection was let go of by a switch, and the mode went back to
        // discovery since: the client opens a new connection.
        return Err("destination connection closed".into());
    };
    let tap = state.tap.as_ref().filter(|_| load_run.is_none());
    let (mut tracker, req) = Tracker::start(&state.ctx, PROTOCOL, tap, req);
    let marked = load_run.is_some();
    if let Some(uid) = load_run {
        tracker.load_run(uid);
    }
    spent += resumed.elapsed();
    let sent = async {
        sender.ready().await?;
        // The open connection of the app takes the request: a connection that failed to open or
        // that ended is not a delivery. A request that waits because the app limits its streams
        // counts already: hyper does not tell when it leaves (spec §9).
        if state.ctx.direction == Direction::Inbound {
            state.ctx.proxy.delivered(true, state.ctx.mesh_tls).inc();
        }
        sender.send_request(req).await
    }
    .await;
    match sent {
        Ok(response) => {
            let resumed = Instant::now();
            let mut answered = tracker.answered(response).map(BodyExt::boxed_unsync);
            if let Some(mesh) = state.strip.as_ref().filter(|mesh| mesh.strips()) {
                mesh.stripped(strip_mimic(answered.headers_mut()));
            }
            if marked {
                mark_answer(answered.headers_mut());
            }
            spent += resumed.elapsed();
            state.ctx.proxy.overhead(state.ctx.direction, spent);
            Ok(match slot {
                Some(slot) => answered.map(|inner| {
                    SlotBody {
                        inner,
                        slot: Some(slot),
                    }
                    .boxed_unsync()
                }),
                None => answered,
            })
        }
        Err(e) => {
            tracker.failed();
            Err(e.into())
        }
    }
}

/// The response body of an admitted stream: it holds the stream's slot until it ends, at its
/// last frame, its trailers or an error, or when it is dropped (a reset stream).
struct SlotBody {
    inner: Body,
    slot: Option<Slot>,
}

impl hyper::body::Body for SlotBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        let ended = match &polled {
            Poll::Ready(None | Some(Err(_))) => true,
            Poll::Ready(Some(Ok(frame))) => frame.trailers_ref().is_some(),
            Poll::Pending => false,
        };
        if ended {
            self.slot = None;
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Removes the `x-mimic-*` fields from the headers of a response; how many fields were removed.
fn strip_mimic(headers: &mut HeaderMap) -> usize {
    let names: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("x-mimic-"))
        .cloned()
        .collect();
    names
        .iter()
        .map(|name| {
            let fields = headers.get_all(name).iter().count();
            headers.remove(name);
            fields
        })
        .sum()
}
