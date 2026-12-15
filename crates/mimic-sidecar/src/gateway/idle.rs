//! Per-request stream idle watchdog and per-connection registry for `MIMIC_GATEWAY_STREAM_IDLE_TIMEOUT`
//! (spec §7.10, `GW-58`): zero extra tasks per request.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// Tracks idle progress of one routed request from entry (waiting on `in_flight` or response
/// head) through request upload and response download.
pub(crate) struct IdleWatch {
    timeout: Duration,
    origin: Instant,
    deadline_nanos: AtomicU64,
    logged: AtomicBool,
    timed_out: AtomicBool,
    notify: Notify,
    conn_notify: Arc<Notify>,
}

impl IdleWatch {
    pub(crate) fn new(timeout: Duration, conn_notify: Arc<Notify>) -> Arc<IdleWatch> {
        let origin = Instant::now();
        let nanos = timeout.as_nanos().min(u64::MAX as u128) as u64;
        Arc::new(IdleWatch {
            timeout,
            origin,
            deadline_nanos: AtomicU64::new(nanos),
            logged: AtomicBool::new(false),
            timed_out: AtomicBool::new(false),
            notify: Notify::new(),
            conn_notify,
        })
    }

    /// Resets the stream idle deadline forward by `self.timeout`.
    pub(crate) fn touch(&self) {
        let now_off = Instant::now().saturating_duration_since(self.origin);
        let next = now_off.saturating_add(self.timeout);
        let nanos = next.as_nanos().min(u64::MAX as u128) as u64;
        self.deadline_nanos.store(nanos, Ordering::Release);
        self.notify.notify_waiters();
        self.conn_notify.notify_one();
    }

    pub(crate) fn deadline(&self) -> Instant {
        let nanos = self.deadline_nanos.load(Ordering::Acquire);
        self.origin + Duration::from_nanos(nanos)
    }

    pub(crate) fn log_timeout(&self) {
        self.timed_out.store(true, Ordering::Release);
        if !self.logged.swap(true, Ordering::AcqRel) {
            tracing::debug!(
                result = "timeout",
                timeout = "idle",
                "gateway stream idle timeout"
            );
        }
    }

    pub(crate) fn is_timed_out(&self) -> bool {
        self.timed_out.load(Ordering::Acquire)
    }

    /// Resolves once `Instant::now() >= self.deadline()` without an intervening [`Self::touch`].
    pub(crate) async fn wait(&self) {
        loop {
            let due = self.deadline();
            if Instant::now() >= due {
                self.log_timeout();
                return;
            }
            let notified = self.notify.notified();
            tokio::select! {
                () = tokio::time::sleep_until(due.into()) => {
                    if Instant::now() >= self.deadline() {
                        self.log_timeout();
                        return;
                    }
                }
                () = notified => {}
            }
        }
    }
}

/// Active [`IdleWatch`] entries on one accepted client connection so the connection driver can
/// also detect stalled client downloads without spawning per-request tasks.
#[derive(Default)]
pub(crate) struct ConnIdle {
    watches: Mutex<Vec<Arc<IdleWatch>>>,
    notify: Arc<Notify>,
}

impl ConnIdle {
    pub(crate) fn new() -> Arc<ConnIdle> {
        Arc::new(ConnIdle::default())
    }

    pub(crate) fn notify_handle(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    pub(crate) fn register(self: &Arc<Self>, watch: Arc<IdleWatch>) -> IdleReg {
        self.watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(watch.clone());
        self.notify.notify_one();
        IdleReg {
            conn: self.clone(),
            watch,
        }
    }

    pub(crate) fn earliest(&self) -> Option<(Instant, Arc<IdleWatch>)> {
        let guard = self.watches.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .iter()
            .map(|w| (w.deadline(), w.clone()))
            .min_by_key(|(d, _)| *d)
    }
}

/// Removes one [`IdleWatch`] from its [`ConnIdle`] when the request finishes or is dropped.
pub(crate) struct IdleReg {
    conn: Arc<ConnIdle>,
    watch: Arc<IdleWatch>,
}

impl Drop for IdleReg {
    fn drop(&mut self) {
        let mut guard = self
            .conn
            .watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pos) = guard.iter().position(|w| Arc::ptr_eq(w, &self.watch)) {
            guard.swap_remove(pos);
        }
        drop(guard);
        self.conn.notify.notify_one();
    }
}
