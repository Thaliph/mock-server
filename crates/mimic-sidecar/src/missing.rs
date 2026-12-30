//! The client that sends the list of the missing calls (spec §7.2, #1027). Each body holds the
//! whole list, so a lost or repeated request changes nothing.

use std::future::Future;
use std::time::Duration;

use mimic_core::mock::{MissingCalls, PodMatchBreakdown};
use tokio::time::{sleep, timeout};

use crate::discovery::{ShipConfig, Target};
use crate::mock::Mock;
use crate::tls::ca::api_client;

/// The most that the list adds to the stop of the process.
const DRAIN: Duration = Duration::from_secs(2);

/// Sends the missing-calls list and match tier breakdown to the controller when changed, every
/// `MIMIC_DISCOVERY_PUSH_INTERVAL`.
pub struct MissingClient {
    http: reqwest::Client,
    target: Target,
    interval: Duration,
    mock: Mock,
    /// The last missing-calls revision that needs no other request.
    settled: u64,
    /// A missing-calls failure streak is under way: its warning is written.
    failing: bool,
    /// The last match-breakdown revision that needs no other request (#988).
    breakdown_settled: u64,
    /// A match-breakdown failure streak is under way: its warning is written (#988).
    breakdown_failing: bool,
}

impl MissingClient {
    /// `None` without a controller.
    pub fn new(config: ShipConfig, mock: Mock) -> Result<Option<MissingClient>, String> {
        let Some(target) = config.target else {
            return Ok(None);
        };
        Ok(Some(MissingClient {
            http: api_client(&target.ca, target.server_name.as_deref(), config.timeout)?,
            target,
            interval: config.interval,
            mock,
            settled: 0,
            failing: false,
            breakdown_settled: 0,
            breakdown_failing: false,
        }))
    }

    /// Sends until `stop` completes.
    pub async fn run(&mut self, stop: impl Future<Output = ()>) {
        tokio::select! {
            () = stop => {}
            () = self.cycle() => {}
        }
    }

    async fn cycle(&mut self) {
        // The pods of a rollout must not send together.
        let first = rand::random_range(0..=self.interval.as_millis().max(1) as u64);
        sleep(Duration::from_millis(first)).await;
        loop {
            self.send().await;
            self.send_breakdown().await;
            sleep(self.interval).await;
        }
    }

    /// The last attempt, at the stop of the process. Empty lists do not hold the stop.
    pub async fn drain(&mut self, left: Duration) {
        let has_missing = !self.mock.missing_calls().1.calls.is_empty();
        let has_breakdown = !self.mock.match_breakdown().1.by_endpoint.is_empty();
        if has_missing || has_breakdown {
            let budget = left.min(DRAIN);
            let _ = timeout(budget, async {
                if has_missing {
                    self.send().await;
                }
                if has_breakdown {
                    self.send_breakdown().await;
                }
            })
            .await;
        }
    }

    /// One attempt for what changed since the last request, within `within`.
    pub async fn flush(&mut self, within: Duration) {
        let _ = timeout(within, async {
            self.send().await;
            self.send_breakdown().await;
        })
        .await;
    }

    async fn send(&mut self) {
        let (revision, list) = self.mock.missing_calls();
        if revision == self.settled {
            return;
        }
        let (status, error) = match self.post(&list).await {
            Ok(status) => (Some(status), None),
            Err(error) => (None, Some(error)),
        };
        // A refusal does not change with a retry; a controller of an older version has no such
        // route. The next change of the list tries again.
        if matches!(status, Some(200 | 400 | 404 | 405 | 413 | 507)) {
            self.settled = revision;
        }
        match status {
            Some(200) => {
                tracing::debug!(target: "mock", calls = list.calls.len(), "missing calls sent");
                self.failing = false;
            }
            Some(404) => {
                tracing::debug!(target: "mock", "the controller does not take missing calls");
            }
            _ if !std::mem::replace(&mut self.failing, true) => {
                tracing::warn!(target: "mock", status, error, "missing calls not sent");
            }
            _ => {}
        }
    }

    async fn send_breakdown(&mut self) {
        let (revision, snap) = self.mock.match_breakdown();
        if revision == self.breakdown_settled {
            return;
        }
        let (status, error) = match self.post_breakdown(&snap).await {
            Ok(status) => (Some(status), None),
            Err(error) => (None, Some(error)),
        };
        if matches!(status, Some(200 | 400 | 404 | 405 | 413 | 507)) {
            self.breakdown_settled = revision;
        }
        match status {
            Some(200) => {
                tracing::debug!(
                    target: "mock",
                    endpoints = snap.by_endpoint.len(),
                    "match breakdown sent"
                );
                self.breakdown_failing = false;
            }
            Some(404) => {
                tracing::debug!(target: "mock", "the controller does not take match breakdown");
            }
            _ if !std::mem::replace(&mut self.breakdown_failing, true) => {
                tracing::warn!(target: "mock", status, error, "match breakdown not sent");
            }
            _ => {}
        }
    }

    /// The status of one request. The token is read again for each: the kubelet rotates it.
    async fn post(&self, list: &MissingCalls) -> Result<u16, String> {
        self.post_json("missing", list.to_json()).await
    }

    async fn post_breakdown(&self, snap: &PodMatchBreakdown) -> Result<u16, String> {
        self.post_json("match-breakdown", snap.to_json()).await
    }

    async fn post_json(&self, suffix: &str, body: Vec<u8>) -> Result<u16, String> {
        let token = tokio::fs::read_to_string(&self.target.token_file)
            .await
            .map_err(|e| format!("token file: {}", e.kind()))?;
        let url = format!(
            "{}/v1/workloads/{}/{suffix}",
            self.target.url, self.target.workload
        );
        let response = self
            .http
            .post(url)
            .bearer_auth(token.trim())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        Ok(response.status().as_u16())
    }
}
