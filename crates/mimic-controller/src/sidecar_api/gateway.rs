//! `GET /v1/gateways/<gateway>/view?format=1` (`GW-49`).

use axum::http::HeaderMap;
use axum::response::IntoResponse;

use super::*;

pub(super) const ENDPOINT: &str = "/v1/gateways/{gateway}/view";

impl SidecarApi {
    pub(super) async fn gateway_view(
        &self,
        _gateway: &str,
        _headers: &HeaderMap,
        _query: Option<&str>,
        _peer: Option<std::net::IpAddr>,
        _hold: Option<crate::tls::Hold>,
    ) -> Response {
        StatusCode::NOT_IMPLEMENTED.into_response()
    }
}
