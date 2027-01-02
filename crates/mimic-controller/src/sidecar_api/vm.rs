//! Router of the VM listener and of the local listener, and Secret-bound JWT claim extraction (spec §7.11,
//! §7.12, VM-04, VM-05, DCP-07).

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::header::ALLOW;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{any, post};
use base64::Engine;

use super::{ENDPOINT, Peer, REPORT_ENDPOINT, SidecarApi, valid_name};

/// Maximum length of the base64url-encoded JWT payload read on step 4 (§7.11).
pub(super) const MAX_JWT_PAYLOAD: usize = 8 * 1024;

/// Router for external sidecars: serves only the four routes of §7.11.
pub fn router(api: Arc<SidecarApi>) -> Router {
    Router::new()
        .route(
            ENDPOINT,
            post(
                |State(api): State<Arc<SidecarApi>>, request: axum::extract::Request| async move {
                    let peer = request.extensions().get::<Peer>().map(|peer| peer.0);
                    let headers = request.headers().clone();
                    api.intermediate(&headers, peer, request.into_body()).await
                },
            ),
        )
        .route(
            REPORT_ENDPOINT,
            post(
                |State(api): State<Arc<SidecarApi>>,
                 Path(deployment): Path<String>,
                 request: axum::extract::Request| async move {
                    let peer = request.extensions().get::<Peer>().map(|peer| peer.0);
                    let headers = request.headers().clone();
                    api.report(&deployment, &headers, peer, request.into_body())
                        .await
                },
            ),
        )
        .route(super::missing::ENDPOINT, post(super::missing::route))
        .route(super::breakdown::ENDPOINT, post(super::breakdown::route))
        .route(
            super::egress::ENDPOINT,
            any(
                |State(api): State<Arc<SidecarApi>>,
                 Path(deployment): Path<String>,
                 request: axum::extract::Request| async move {
                    if request.method() != Method::GET {
                        return (StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, "GET")]).into_response();
                    }
                    let peer = request.extensions().get::<Peer>().map(|peer| peer.0);
                    api.egress(&deployment, request.headers(), request.uri().query(), peer)
                        .await
                },
            ),
        )
        .with_state(api)
}

/// Extracts `kubernetes.io.secret.name` from the JWT payload without verifying the signature
/// (the API server `TokenReview` already verified the token at step 2).
pub(super) fn secret_instance(bearer_val: &str) -> Option<String> {
    let mut parts = bearer_val.split('.');
    let (_header, payload, _sig) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || payload.len() > MAX_JWT_PAYLOAD {
        return None;
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.as_bytes())
        .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    let name = value
        .as_object()?
        .get("kubernetes.io")?
        .as_object()?
        .get("secret")?
        .as_object()?
        .get("name")?
        .as_str()?;
    valid_name(name).then(|| name.to_string())
}
