//! Long-poll client for `GET /v1/gateways/<gateway>/view?format=1` (spec §7.10, `GW-52`).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use mimic_core::gateway::view::GatewayView;
use mimic_core::mesh::view::Limits;

use super::config::GatewayConfig;
use super::state::GatewayState;
use crate::mesh::REQUEST_TIMEOUT;
use crate::mesh::follow::{Fetch, PullClient, PullFailure};

/// Follows the gateway view of one accepted Gateway.
pub struct GatewayFollower {
    client: PullClient,
    state: GatewayState,
}

impl GatewayFollower {
    /// Returns `None` when `MIMIC_CONTROLLER_URL` is not configured (skeleton mode).
    pub fn new(
        config: &GatewayConfig,
        state: GatewayState,
    ) -> Result<Option<GatewayFollower>, String> {
        let Some(ref target) = config.controller else {
            return Ok(None);
        };
        let url = format!(
            "{}/v1/gateways/{}/view?format=1",
            target.url, target.gateway_name
        );
        let max_bytes = Limits::default().max_view_bytes;
        Ok(Some(GatewayFollower {
            client: PullClient::new(
                &target.ca,
                target.server_name.as_deref(),
                target.token_file.clone(),
                url,
                REQUEST_TIMEOUT,
                max_bytes,
            )?,
            state,
        }))
    }

    /// Follows until `stop` resolves; in-flight pulls are aborted.
    pub async fn run(mut self, stop: impl Future<Output = ()>) {
        tokio::select! {
            () = stop => {}
            () = async {
                loop {
                    let wait = self.pull().await;
                    tokio::time::sleep(wait).await;
                }
            } => {}
        }
    }

    async fn pull(&mut self) -> Duration {
        let current = self.state.etag();
        match self
            .client
            .fetch(current.clone(), GatewayView::from_json)
            .await
        {
            Fetch::Decoded(view, etag) => {
                if current.as_deref() == Some(etag.as_str()) {
                    self.state.pull("not_modified");
                    self.state.touch();
                    self.client.succeeded()
                } else if self.state.offer(Arc::clone(&view), &etag) {
                    self.state.pull("ok");
                    self.client.succeeded()
                } else {
                    self.state.pull("older");
                    self.client.failed(PullFailure::older())
                }
            }
            Fetch::NotModified => {
                self.state.pull("not_modified");
                self.state.touch();
                self.client.succeeded()
            }
            Fetch::Failed(failure) => {
                self.state.pull(failure.result);
                self.client.failed(failure)
            }
        }
    }
}
