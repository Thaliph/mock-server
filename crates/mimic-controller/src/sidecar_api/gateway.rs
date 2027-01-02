//! `GET /v1/gateways/<gateway>/view?format=1` (spec §7.2, GW-49): the gateway view of the
//! caller's own Gateway deployment, as a long-poll. Admission, `format=1`, authentication,
//! `valid_name`, and `pod_of_deployment` execute before any `Hub` lookup so another
//! Deployment's pod cannot probe Gateway existence.

use axum::http::HeaderMap;
use axum::http::header::IF_NONE_MATCH;
use axum::response::IntoResponse;

use super::mesh::{Answered, answer_outcome, finish_response, parse_format};
use super::*;
use crate::mesh::Hub;
use crate::tls::Hold;

pub(super) const ENDPOINT: &str = "/v1/gateways/{gateway}/view";

impl SidecarApi {
    pub(super) async fn gateway_view(
        &self,
        gateway: &str,
        headers: &HeaderMap,
        query: Option<&str>,
        peer: Option<std::net::IpAddr>,
        hold: Option<Hold>,
    ) -> Response {
        // Off: no view, and nothing read or reviewed for the request.
        let Some(hub) = self.mesh.as_ref().filter(|_| self.gateway_enabled) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let mut caller = Caller::default();
        let outcome = self
            .authorize_and_serve_gateway(hub, gateway, headers, query, peer, hold, &mut caller)
            .await;
        finish_response(self, ENDPOINT, &caller, outcome)
    }

    #[allow(clippy::too_many_arguments)]
    async fn authorize_and_serve_gateway(
        &self,
        hub: &Arc<Hub>,
        gateway: &str,
        headers: &HeaderMap,
        query: Option<&str>,
        peer: Option<std::net::IpAddr>,
        hold: Option<Hold>,
        caller: &mut Caller,
    ) -> Result<Answered, Refusal> {
        self.admit(peer)?;
        let format = parse_format(query).ok_or_else(|| invalid("format"))?;
        let identity = self.authenticate(headers, peer, caller).await?;
        if !valid_name(gateway) {
            return Err(invalid("gateway"));
        }
        caller.gateway = Some(gateway.to_string());
        let pod = identity.pod.as_deref().ok_or(FORBIDDEN)?;
        let deployment = mimic_core::gateway::objects::name(gateway);
        if !pod_of_deployment(pod, &deployment) {
            return Err(FORBIDDEN);
        }
        // Every value of every header (RFC 9110 §13.1.2).
        let held: Vec<&str> = headers
            .get_all(IF_NONE_MATCH)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        // Only an authorised caller, with a share of the watch budget, leaves the listener's cap.
        let start = || {
            if let Some(hold) = &hold {
                hold.start();
            }
        };
        let answer = hub
            .answer_gateway_format(&identity.namespace, pod, gateway, format, &held, &start)
            .await;
        answer_outcome(answer, headers, hub, caller)
    }
}
