//! The reset budget of an HTTP/2 client connection (spec §7.10 "Routing reserve", #816).
//!
//! A request that its client resets or breaks, or that an HTTP/1.1 pod answers before the end of
//! its body, costs the pod its connection. `hyper` counts only the streams reset before it accepts
//! them, so without this budget one client connection makes the gateway open backend connections
//! at any rate.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// The requests that a connection can use at once.
const BURST: u32 = 100;
/// The time that gives one back.
const REFILL: Duration = Duration::from_millis(100);

pub(crate) struct ResetBudget {
    state: Mutex<State>,
    spent: Notify,
}

struct State {
    left: u32,
    refilled: Instant,
}

impl ResetBudget {
    pub(crate) fn new(now: Instant) -> ResetBudget {
        ResetBudget {
            state: Mutex::new(State {
                left: BURST,
                refilled: now,
            }),
            spent: Notify::new(),
        }
    }

    /// The client wasted one request.
    pub(crate) fn reset(&self, now: Instant) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let steps = now.duration_since(state.refilled).as_millis() / REFILL.as_millis();
        let steps = u32::try_from(steps).unwrap_or(u32::MAX);
        if steps >= BURST - state.left {
            state.left = BURST;
            state.refilled = now;
        } else {
            state.left += steps;
            state.refilled += REFILL * steps;
        }
        match state.left.checked_sub(1) {
            Some(left) => state.left = left,
            None => self.spent.notify_one(),
        }
    }

    /// Waits until the client is over its budget.
    pub(crate) async fn spent(&self) {
        self.spent.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;

    use super::*;

    fn is_spent(budget: &ResetBudget) -> bool {
        budget.spent().now_or_never().is_some()
    }

    #[test]
    fn gw_138_the_reset_budget_is_100_and_ten_each_second() {
        let start = Instant::now();
        let budget = ResetBudget::new(start);
        for _ in 0..BURST {
            budget.reset(start);
        }
        assert!(!is_spent(&budget));
        let later = start + Duration::from_secs(1);
        for _ in 0..10 {
            budget.reset(later);
        }
        assert!(!is_spent(&budget));
        budget.reset(later);
        assert!(is_spent(&budget));

        // A steady rate under the refill never ends the budget.
        let budget = ResetBudget::new(start);
        for i in 0..1000 {
            budget.reset(start + REFILL * i);
        }
        assert!(!is_spent(&budget));
    }
}
