//! The head reader between the app's socket and `hyper` (spec §4.1 "Mesh-routed HTTP", limits
//! 1 and 8): [`Gate`] is the IO `hyper` reads, and what it lets through is what
//! [`mimic_core::mesh::head::Reader`] passes. At a refused head or an `Upgrade` it reads end of
//! file, so that `hyper` answers what it holds and finishes; the sidecar then answers the
//! refusal itself or takes the socket over.

use std::io;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use mimic_core::mesh::head::{Reader, Stop};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;

use crate::transport::Stream;

const READ_SIZE: usize = 16 * 1024;

/// What the reader decided, read by whoever serves the connection once `hyper` is done.
pub(crate) type Verdict = Arc<Mutex<Option<(Stop, Vec<u8>)>>>;

/// The requests `hyper` was given and the ones it finished answering: the reader signals end of
/// file only when they are equal, because `hyper` abandons a request in flight when it reads one.
#[derive(Default)]
pub(crate) struct Progress {
    passed: AtomicUsize,
    finished: AtomicUsize,
    waker: Mutex<Option<Waker>>,
}

impl Progress {
    /// A request was answered (its response body was dropped).
    pub(crate) fn finish(&self) {
        self.finished.fetch_add(1, Ordering::AcqRel);
        let waker = self
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Whether every request given to `hyper` was answered; otherwise `waker` is woken when one is.
    fn idle(&self, waker: &Waker) -> bool {
        if self.done() {
            return true;
        }
        *self.waker.lock().unwrap_or_else(PoisonError::into_inner) = Some(waker.clone());
        // Looked at again: a request may have finished before the waker was stored.
        self.done()
    }

    fn done(&self) -> bool {
        self.finished.load(Ordering::Acquire) >= self.passed.load(Ordering::Acquire)
    }
}

pub(crate) struct Gate<S = Stream> {
    stream: S,
    reader: Reader,
    /// Whether an `Upgrade` or `CONNECT` head leaves `hyper` now (not while the mock answers).
    upgrades: Box<dyn Fn() -> bool + Send>,
    /// Bytes `hyper` may take, and how many of them it took.
    ready: Vec<u8>,
    taken: usize,
    verdict: Verdict,
    progress: Arc<Progress>,
    stopped: bool,
    in_head: Option<watch::Sender<bool>>,
}

impl Gate<Stream> {
    pub(crate) fn new(
        stream: Stream,
        upgrades: impl Fn() -> bool + Send + 'static,
        progress: Arc<Progress>,
    ) -> (Gate<Stream>, Verdict) {
        Gate::new_with(stream, Reader::new(), upgrades, progress, None)
    }

    pub(crate) fn into_stream(self) -> Stream {
        self.stream
    }
}

impl<S> Gate<S> {
    pub(crate) fn new_with(
        stream: S,
        reader: Reader,
        upgrades: impl Fn() -> bool + Send + 'static,
        progress: Arc<Progress>,
        in_head: Option<watch::Sender<bool>>,
    ) -> (Gate<S>, Verdict) {
        let verdict = Verdict::default();
        let gate = Gate {
            stream,
            reader,
            upgrades: Box::new(upgrades),
            ready: Vec::new(),
            taken: 0,
            verdict: verdict.clone(),
            progress,
            stopped: false,
            in_head,
        };
        (gate, verdict)
    }

    pub(crate) fn into_inner(self) -> S {
        self.stream
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Gate<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        loop {
            if this.taken < this.ready.len() {
                let n = (this.ready.len() - this.taken).min(buf.remaining());
                buf.put_slice(&this.ready[this.taken..this.taken + n]);
                this.taken += n;
                if this.taken == this.ready.len() {
                    // Freed, not cleared: a held connection keeps no drained buffer.
                    this.ready = Vec::new();
                    this.taken = 0;
                    if let Some(in_head) = &this.in_head {
                        let _ = in_head.send_if_modified(|b| {
                            let next = this.reader.pending() > 0;
                            let changed = *b != next;
                            *b = next;
                            changed
                        });
                    }
                }
                return Poll::Ready(Ok(()));
            }
            if this.stopped {
                if let Some(in_head) = &this.in_head {
                    let _ = in_head.send_if_modified(|b| std::mem::replace(b, false));
                }
                return if this.progress.idle(cx.waker()) {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                };
            }
            // On the stack, not in the gate: a connection holds no read buffer of its own
            // between reads (the memory budget, §7.10).
            let mut scratch = [MaybeUninit::<u8>::uninit(); READ_SIZE];
            let mut read = ReadBuf::uninit(&mut scratch);
            match Pin::new(&mut this.stream).poll_read(cx, &mut read) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
            let data = read.filled();
            if data.is_empty() {
                if let Some(in_head) = &this.in_head {
                    let _ = in_head.send_if_modified(|b| std::mem::replace(b, false));
                }
                return Poll::Ready(Ok(()));
            }
            let upgrades = (this.upgrades)();
            let stop = this.reader.feed(data, upgrades, &mut this.ready);
            this.progress
                .passed
                .store(this.reader.heads(), Ordering::Release);
            if let Some(in_head) = &this.in_head {
                let next = this.reader.pending() > 0 || this.taken < this.ready.len();
                let _ = in_head.send_if_modified(|b| {
                    let changed = *b != next;
                    *b = next;
                    changed
                });
            }
            if let Some(stop) = stop {
                let held = this.reader.held().to_vec();
                *this.verdict.lock().unwrap_or_else(PoisonError::into_inner) = Some((stop, held));
                this.stopped = true;
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Gate<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    /// No FIN when the sidecar still has something to write or take over the socket.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.stopped {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    use futures::task::noop_waker;
    use mimic_core::proxy::http1::{HEAD_LIMIT, Reason};
    use proptest::prelude::*;

    use super::*;

    /// A stream that gives `chunks` in order, with `Pending` before the chunks marked, then end of
    /// file. It counts the bytes it gave, and the polls that come after the gate's verdict.
    struct Script {
        chunks: VecDeque<(bool, Vec<u8>)>,
        given: Arc<AtomicUsize>,
        verdict: Arc<Mutex<Option<Verdict>>>,
        late: Arc<AtomicUsize>,
    }

    impl AsyncRead for Script {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let stopped = self
                .verdict
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|v| v.lock().unwrap().is_some());
            if stopped {
                self.late.fetch_add(1, Ordering::SeqCst);
            }
            let Some((pending, chunk)) = self.chunks.front_mut() else {
                return Poll::Ready(Ok(()));
            };
            if std::mem::take(pending) {
                return Poll::Pending;
            }
            let n = chunk.len().min(buf.remaining());
            buf.put_slice(&chunk[..n]);
            chunk.drain(..n);
            if chunk.is_empty() {
                self.chunks.pop_front();
            }
            self.given.fetch_add(n, Ordering::SeqCst);
            Poll::Ready(Ok(()))
        }
    }

    fn head(text: &str) -> Vec<u8> {
        text.as_bytes().to_vec()
    }

    /// One piece of the input: a valid request with its body, a refused head, a head that leaves
    /// `hyper`, or random bytes. No head is longer than `HEAD_LIMIT`: such a head is refused as
    /// `HeadTooLarge` by reads of at most 16 KiB but as `BadStartLine` by one feed of the whole
    /// input.
    fn segment() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            4 => Just(head("GET /a HTTP/1.1\r\nHost: x\r\n\r\n")),
            4 => proptest::collection::vec(any::<u8>(), 0..300).prop_map(|body| {
                let mut out = head(&format!(
                    "POST /b HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                ));
                out.extend(body);
                out
            }),
            3 => proptest::collection::vec(any::<u8>(), 1..200).prop_map(|body| {
                let mut out = head("POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n");
                out.extend(head(&format!("{:x}\r\n", body.len())));
                out.extend(body);
                out.extend(head("\r\n0\r\n\r\n"));
                out
            }),
            1 => Just(head("GET / HTTP/1.1\r\nHost: x\r\n folded\r\n\r\n")),
            1 => Just(head("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: gzip, chunked\r\n\r\n")),
            1 => Just(head("NOT A REQUEST\r\n\r\n")),
            1 => Just(head("GET / HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n")),
            1 => Just(head("GET /ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")),
            1 => Just(head("CONNECT a:1 HTTP/1.1\r\nHost: a:1\r\n\r\n")),
            2 => proptest::collection::vec(any::<u8>(), 0..64),
        ]
    }

    /// The chunks of `input` of the given sizes (the last one takes the rest), each with a
    /// "Pending first" flag.
    fn script(input: &[u8], cuts: &[(usize, bool)]) -> VecDeque<(bool, Vec<u8>)> {
        let mut rest = input;
        let mut chunks = VecDeque::new();
        for &(size, pending) in cuts {
            let n = size.min(rest.len());
            if n == 0 {
                break;
            }
            chunks.push_back((pending, rest[..n].to_vec()));
            rest = &rest[n..];
        }
        if !rest.is_empty() {
            chunks.push_back((false, rest.to_vec()));
        }
        chunks
    }

    /// What the driver saw: the bytes read, the verdict, and the facts the properties compare.
    struct Run {
        out: Vec<u8>,
        verdict: Option<(Stop, Vec<u8>)>,
        /// Bytes the stream had given when the verdict appeared.
        at_stop: Option<usize>,
        /// Stream polls after the verdict appeared.
        late: usize,
        given: usize,
        eof: bool,
        in_head: bool,
    }

    /// Drives a `Gate` over `input` with read buffers of the sizes of `bufs` (cycled), and, after
    /// a stop, finishes `heads` requests one by one, checking that it stays `Pending` until the
    /// last.
    fn drive(
        input: &[u8],
        cuts: &[(usize, bool)],
        bufs: &[usize],
        upgrades: bool,
        heads: usize,
    ) -> Result<Run, TestCaseError> {
        let given = Arc::new(AtomicUsize::new(0));
        let late = Arc::new(AtomicUsize::new(0));
        let watch = Arc::new(Mutex::new(None));
        let stream = Script {
            chunks: script(input, cuts),
            given: given.clone(),
            verdict: watch.clone(),
            late: late.clone(),
        };
        let progress = Arc::new(Progress::default());
        let (in_head_tx, in_head) = watch::channel(false);
        let (mut gate, verdict) = Gate::new_with(
            stream,
            Reader::new(),
            move || upgrades,
            progress.clone(),
            Some(in_head_tx),
        );
        *watch.lock().unwrap() = Some(verdict.clone());
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut run = Run {
            out: Vec::new(),
            verdict: None,
            at_stop: None,
            late: 0,
            given: 0,
            eof: false,
            in_head: true,
        };
        let mut finished = 0;
        for turn in 0..(input.len() * 2 + 100_000) {
            let mut storage = vec![0u8; bufs[turn % bufs.len()]];
            let mut buf = ReadBuf::new(&mut storage);
            let poll = Pin::new(&mut gate).poll_read(&mut cx, &mut buf);
            if run.verdict.is_none() {
                run.verdict = verdict.lock().unwrap().clone();
                if run.verdict.is_some() {
                    run.at_stop = Some(given.load(Ordering::SeqCst));
                }
            }
            match poll {
                Poll::Ready(Ok(())) if buf.filled().is_empty() => {
                    run.eof = true;
                    break;
                }
                Poll::Ready(Ok(())) => run.out.extend_from_slice(buf.filled()),
                Poll::Ready(Err(e)) => return Err(TestCaseError::fail(format!("read error: {e}"))),
                Poll::Pending if run.verdict.is_some() => {
                    prop_assert!(finished < heads, "Pending with every head finished");
                    progress.finish();
                    finished += 1;
                }
                Poll::Pending => {}
            }
        }
        run.late = late.load(Ordering::SeqCst);
        run.given = given.load(Ordering::SeqCst);
        run.in_head = *in_head.borrow();
        prop_assert_eq!(finished, if run.verdict.is_some() { heads } else { 0 });
        Ok(run)
    }

    proptest! {
        #[test]
        fn gw_74_any_reads_of_a_stream_give_the_bytes_and_verdict_of_one_feed(
            segments in proptest::collection::vec(segment(), 0..6),
            cuts in proptest::collection::vec((1usize..3000, any::<bool>()), 0..40),
            bufs in proptest::collection::vec(1usize..=16 * 1024, 1..8),
            upgrades in any::<bool>(),
        ) {
            let input = segments.concat();
            let mut whole = Reader::new();
            let mut passed = Vec::new();
            let stop = whole.feed(&input, upgrades, &mut passed);

            let run = drive(&input, &cuts, &bufs, upgrades, whole.heads())?;

            prop_assert!(run.eof, "the gate gave no end of file");
            prop_assert!(!run.in_head, "in_head is still true at the end");
            prop_assert_eq!(&run.out, &passed);
            match (&run.verdict, stop) {
                (None, None) => {
                    // End of file came after the last byte of the stream.
                    prop_assert_eq!(run.given, input.len());
                }
                (Some((got, held)), Some(want)) => {
                    prop_assert_eq!(got, &want);
                    let given = run.at_stop.unwrap();
                    // The gate saw `given` bytes: the held bytes are the whole feed's, cut there.
                    let unseen = input.len() - given;
                    prop_assert_eq!(held.as_slice(), &whole.held()[..whole.held().len() - unseen]);
                    // No read of the stream after the one that gave the stop.
                    prop_assert_eq!(run.late, 0);
                    prop_assert_eq!(run.given, given);
                }
                (got, want) => prop_assert!(false, "verdict {:?}, one feed {:?}", got, want),
            }
        }

        #[test]
        fn gw_74_a_head_over_the_limit_is_refused_for_any_reads(
            over in prop_oneof![1usize..300, 1usize..70_000],
            ended in any::<bool>(),
            tail in proptest::collection::vec(segment(), 0..3),
            cuts in proptest::collection::vec((1usize..20_000, any::<bool>()), 0..40),
            bufs in proptest::collection::vec(1usize..=16 * 1024, 1..8),
            upgrades in any::<bool>(),
        ) {
            // A first head of `HEAD_LIMIT + over` bytes before its end, with or without the end.
            let start = head("GET / HTTP/1.1\r\nHost: x\r\nX: ");
            let mut input = start.clone();
            input.extend(std::iter::repeat_n(b'a', HEAD_LIMIT + over - start.len()));
            if ended {
                input.extend(head("\r\n\r\n"));
                input.extend(tail.concat());
            }

            let run = drive(&input, &cuts, &bufs, upgrades, 0)?;

            prop_assert!(run.eof, "the gate gave no end of file");
            prop_assert!(run.out.is_empty(), "the gate passed {} bytes", run.out.len());
            let want = Stop::Refused { reason: Reason::HeadTooLarge, request: None };
            prop_assert_eq!(run.verdict.as_ref().map(|(stop, _)| stop), Some(&want));
            prop_assert_eq!(run.late, 0);
            prop_assert_eq!(run.given, run.at_stop.unwrap());
        }
    }
}
