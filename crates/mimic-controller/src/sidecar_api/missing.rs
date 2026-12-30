//! `POST /v1/workloads/<deployment>/missing` (spec §7.2, #1027): the calls of a pod in `mock` that
//! the recording does not have.

use mimic_core::mock::{MAX_MISSING_BYTES, MissingCalls};

use super::*;

pub(super) const ENDPOINT: &str = "/v1/workloads/{deployment}/missing";

/// The handler of the route, for the pod listener, the VM listener and the local listener.
pub(super) async fn route(
    State(api): State<Arc<SidecarApi>>,
    Path(deployment): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let peer = request.extensions().get::<Peer>().map(|peer| peer.0);
    let headers = request.headers().clone();
    api.missing(&deployment, &headers, peer, request.into_body())
        .await
}

impl SidecarApi {
    async fn missing(
        &self,
        deployment: &str,
        headers: &HeaderMap,
        peer: Option<std::net::IpAddr>,
        body: Body,
    ) -> Response {
        let mut caller = Caller::default();
        let outcome = self
            .store_missing(deployment, headers, peer, body, &mut caller)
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

    async fn store_missing(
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
        if length > MAX_MISSING_BYTES {
            return Err(TOO_LARGE);
        }
        let _reservation = self.budget.reserve(length as u64).ok_or_else(|| {
            caller.error = Some("body budget spent".to_string());
            UNAVAILABLE
        })?;
        let bytes = read_exact(body, length).await?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let list = MissingCalls::parse(&bytes, now).ok_or(invalid("malformed"))?;
        self.store
            .write_missing(&identity.namespace, deployment, &pod, &list)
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
