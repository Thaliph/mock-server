//! `POST /v1/workloads/<deployment>/match-breakdown` (spec §12.11 `MCK-27`, #988).

use mimic_core::mock::{MAX_BREAKDOWN_BYTES, PodMatchBreakdown};

use super::*;

pub(super) const ENDPOINT: &str = "/v1/workloads/{deployment}/match-breakdown";

/// The handler of the route, for the pod listener, the VM listener and the local listener.
pub(super) async fn route(
    State(api): State<Arc<SidecarApi>>,
    Path(deployment): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let peer = request.extensions().get::<Peer>().map(|peer| peer.0);
    let headers = request.headers().clone();
    api.match_breakdown(&deployment, &headers, peer, request.into_body())
        .await
}

impl SidecarApi {
    async fn match_breakdown(
        &self,
        deployment: &str,
        headers: &HeaderMap,
        peer: Option<std::net::IpAddr>,
        body: Body,
    ) -> Response {
        let mut caller = Caller::default();
        let outcome = self
            .store_match_breakdown(deployment, headers, peer, body, &mut caller)
            .await;
        let (result, reason) = match &outcome {
            Ok(()) => ("ok", None),
            Err(refusal) => (refusal.result.label(), refusal.reason),
        };
        self.record(ENDPOINT, &caller, result, reason);
        match outcome {
            Ok(()) => Json(json!({})).into_response(),
            Err(refusal) => refusal.into_response(),
        }
    }

    async fn store_match_breakdown(
        &self,
        deployment: &str,
        headers: &HeaderMap,
        peer: Option<std::net::IpAddr>,
        body: Body,
        caller: &mut Caller,
    ) -> Result<(), Refusal> {
        self.admit(peer)?;
        let identity = self.authenticate(headers, peer, caller).await?;
        if !valid_name(deployment) {
            return Err(invalid("deployment"));
        }
        self.name_workload(caller, deployment);
        let pod = self.authorize_caller(headers, &identity, caller)?;
        self.authorize_workload(&identity, &pod, deployment)?;

        let length = content_length(headers)?;
        caller.bytes = Some(length);
        if length > MAX_BREAKDOWN_BYTES {
            return Err(TOO_LARGE);
        }
        let _reservation = self.budget.reserve(length as u64).ok_or_else(|| {
            caller.error = Some("body budget spent".to_string());
            UNAVAILABLE
        })?;
        let bytes = read_exact(body, length).await?;
        let snap = PodMatchBreakdown::parse(&bytes).ok_or(invalid("malformed"))?;
        self.store
            .write_match_breakdown(&identity.namespace, deployment, &pod, &snap)
            .await
            .map_err(|e| match e {
                StoreError::Name => invalid("name"),
                StoreError::TooLarge => PUSH_LIMIT,
                StoreError::Deployments => DEPLOYMENT_LIMIT,
                StoreError::Unavailable => {
                    caller.error = Some("store unavailable".to_string());
                    UNAVAILABLE
                }
            })
    }
}
