//! Import of a mock asset file (spec §7.5, #709): `PUT /v1/workloads/<ns>/<dep>/assets/<sha256>`.
//! The checks run in the order of the spec and stop at the first refusal. No byte of the body is
//! read before the switch, the `MimicWorkload` gate and the `Content-Length` cap. Step 9, the
//! write, is [`write`].

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use mimic_core::asset::{AssetFile, Refusal};
use mimic_core::discovery::redact::Redactor;
use mimic_core::mock::valid_asset_digest;
use serde_json::json;
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::{Json, Ui, csrf_refusal, rfc3339};
use crate::store::{PinError, PinOutcome, Store, keys};

/// The idle deadline of the body read: no byte of the body for this long gives `408`.
pub(crate) const IDLE: Duration = Duration::from_secs(30);
/// The shortest total deadline of the body read.
const MIN_TOTAL: Duration = Duration::from_secs(60);
/// The rate at which the total deadline reads the cap.
const RATE: usize = 256 * 1024;
/// What an asset file adds to its set: the body cap is `MIMIC_SIDECAR_API_MAX_EGRESS` plus this.
const FILE_OVERHEAD: usize = 64 * 1024;

/// The total deadline of the body read: `cap` read at 256 KiB/s, rounded up to the next second,
/// and at least 60 s (spec §7.5).
pub(crate) fn total_deadline(cap: usize) -> Duration {
    let secs = u64::try_from(cap.div_ceil(RATE)).unwrap_or(u64::MAX);
    Duration::from_secs(secs).max(MIN_TOTAL)
}

/// `MIMIC_ASSET_IMPORT` and the import permit of this replica. The router reads it from a request
/// extension: without one, import is off.
pub struct Import {
    enabled: bool,
    permit: Arc<Semaphore>,
}

impl Import {
    pub fn new(enabled: bool) -> Arc<Import> {
        Arc::new(Import {
            enabled,
            permit: Arc::new(Semaphore::new(1)),
        })
    }
}

/// The `direction` and `result` of `mimic_asset_transfers_total` for an answer (spec §9). The
/// `count` layer reads it from the answer's extensions.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Transfer {
    pub direction: &'static str,
    pub result: &'static str,
}

/// A refusal of the import: its status and its WARN `reason`, which is also the metric `result`.
#[derive(Debug)]
pub(crate) struct Refused(StatusCode, &'static str);

/// The answer to a refusal after step 1, with its WARN line. `reason` is the `error` of the body,
/// except for the refusals that have none (spec §7.5).
fn refused(namespace: &str, deployment: &str, Refused(status, reason): Refused) -> Response {
    tracing::warn!(namespace, deployment, reason, "mock asset import refused");
    let bodiless = matches!(
        reason,
        "media_type" | "too_large" | "timeout" | "limit" | "memory" | "unavailable"
    );
    let mut response = if bodiless {
        status.into_response()
    } else {
        (status, Json(json!({ "error": reason }))).into_response()
    };
    if reason == "busy" {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    transfer(response, "import", reason)
}

/// Marks `response` with its transfer, for the `count` layer.
pub(crate) fn transfer(
    mut response: Response,
    direction: &'static str,
    result: &'static str,
) -> Response {
    response
        .extensions_mut()
        .insert(Transfer { direction, result });
    response
}

/// Step 4, from the `MimicWorkload` cache, with no call to the API server. A store without a
/// cache is not synced.
fn gate(store: &Store, namespace: &str, deployment: &str) -> Result<(), Refused> {
    let Some(cache) = store.workloads().filter(|_| store.workloads_synced()) else {
        return Err(Refused(StatusCode::SERVICE_UNAVAILABLE, "not_synced"));
    };
    if !cache.has(namespace, deployment) {
        return Err(Refused(StatusCode::NOT_FOUND, "workload"));
    }
    if !cache.effective(namespace, deployment).accepts_import {
        return Err(Refused(StatusCode::FORBIDDEN, "workload"));
    }
    Ok(())
}

// Test hook: while it is set on a thread, a growth reservation of `read` on that thread fails as
// if the allocator had refused it.
#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_GROWTH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The refusal of a body whose memory cannot be reserved. It is not the asset cap (`limit`).
fn memory() -> Refused {
    Refused(StatusCode::INSUFFICIENT_STORAGE, "memory")
}

/// Makes room for `total` bytes in `bytes` with a fallible allocation: a failure is a `507`, never
/// an abort of the process (spec §7.5 step 6).
fn reserve(bytes: &mut Vec<u8>, total: usize) -> Result<(), Refused> {
    bytes
        .try_reserve_exact(total.saturating_sub(bytes.len()))
        .map_err(|_| memory())
}

/// Reads at most `cap` bytes of `body` within the idle and total deadlines. It stops at the
/// frame that crosses the cap and pulls none after it. `declared` is the `Content-Length` that
/// passed step 5 (so at most `cap`): the buffer is reserved once from it, and else grows to `cap`
/// at most. Each growth is reserved before the copy, so the copy does not allocate.
pub(crate) async fn read(
    body: Body,
    cap: usize,
    declared: Option<usize>,
    idle: Duration,
    total: Duration,
) -> Result<Vec<u8>, Refused> {
    let end = Instant::now() + total;
    let mut frames = body.into_data_stream();
    let mut bytes = Vec::new();
    if let Some(n) = declared {
        reserve(&mut bytes, n)?;
    }
    loop {
        let deadline = end.min(Instant::now() + idle);
        match tokio::time::timeout_at(deadline, frames.next()).await {
            Err(_) => return Err(Refused(StatusCode::REQUEST_TIMEOUT, "timeout")),
            Ok(None) => return Ok(bytes),
            // A body cut short is not an asset file.
            Ok(Some(Err(_))) => return Err(Refused(StatusCode::BAD_REQUEST, "invalid")),
            Ok(Some(Ok(frame))) => {
                if bytes.len().saturating_add(frame.len()) > cap {
                    return Err(Refused(StatusCode::PAYLOAD_TOO_LARGE, "too_large"));
                }
                let needed = bytes.len() + frame.len();
                if needed > bytes.capacity() {
                    let grown = needed.max(bytes.capacity().saturating_mul(2)).min(cap);
                    #[cfg(test)]
                    if FAIL_GROWTH.get() {
                        return Err(memory());
                    }
                    reserve(&mut bytes, grown)?;
                }
                bytes.extend_from_slice(&frame);
            }
        }
    }
}

/// Why step 7 refuses a file.
enum Unfit {
    Refused(Refused),
    /// The redaction check found a change of this class.
    Redaction(&'static str),
}

/// Step 7, on a blocking thread: the file, its digests, the redaction check of the target and
/// the size of its set.
fn check(
    bytes: &[u8],
    digest: &str,
    redact: &[String],
    cap: usize,
    max_egress: usize,
) -> Result<AssetFile, Unfit> {
    let refused = |status, reason| Unfit::Refused(Refused(status, reason));
    let text =
        std::str::from_utf8(bytes).map_err(|_| refused(StatusCode::BAD_REQUEST, "invalid"))?;
    let file = AssetFile::from_json(text, cap).map_err(|refusal| match refusal {
        Refusal::TooLarge => refused(StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
        Refusal::Invalid => refused(StatusCode::BAD_REQUEST, "invalid"),
        Refusal::Digest => refused(StatusCode::UNPROCESSABLE_ENTITY, "digest"),
    })?;
    if file.asset != digest {
        return Err(refused(StatusCode::UNPROCESSABLE_ENTITY, "digest"));
    }
    let redactor = Redactor::new(redact.iter().map(String::as_str));
    if let Some(change) = file.set.redaction_change(&redactor) {
        return Err(Unfit::Redaction(change.class()));
    }
    if file.bytes.len() > max_egress {
        return Err(refused(StatusCode::INSUFFICIENT_STORAGE, "limit"));
    }
    Ok(file)
}

/// One ERROR `mock asset import failed` and a `500` with no body, for a failure inside the
/// controller.
fn failed(namespace: &str, deployment: &str, digest: &str) -> Response {
    tracing::error!(
        namespace,
        deployment,
        asset = digest,
        "mock asset import failed"
    );
    transfer(
        StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        "import",
        "error",
    )
}

/// Step 9: stores the set of `file` as the asset `file.asset` of the deployment, with its
/// `source`.
async fn write(
    store: &Store,
    namespace: &str,
    deployment: &str,
    file: &AssetFile,
    now_ms: u64,
) -> Result<PinOutcome, PinError> {
    store
        .import_asset(
            namespace,
            deployment,
            &file.asset,
            file.bytes.as_bytes(),
            now_ms,
            &file.source,
        )
        .await
}

pub(super) async fn import_asset(
    State(ui): State<Ui>,
    Path((namespace, deployment, digest)): Path<(String, String, String)>,
    import: Option<Extension<Arc<Import>>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if keys(&namespace, &deployment).is_err() || !valid_asset_digest(&digest) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let refuse = |refusal| refused(&namespace, &deployment, refusal);
    match csrf_refusal(&headers) {
        Some(StatusCode::UNSUPPORTED_MEDIA_TYPE) => {
            return refuse(Refused(StatusCode::UNSUPPORTED_MEDIA_TYPE, "media_type"));
        }
        Some(status) => return refuse(Refused(status, "csrf")),
        None => {}
    }
    let Some(Extension(import)) = import.filter(|i| i.enabled) else {
        return refuse(Refused(StatusCode::FORBIDDEN, "import_disabled"));
    };
    if let Err(refusal) = gate(&ui.store, &namespace, &deployment) {
        return refuse(refusal);
    }
    let cap = ui.max_egress.saturating_add(FILE_OVERHEAD);
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|len| len > u64::try_from(cap).unwrap_or(u64::MAX)) {
        return refuse(Refused(StatusCode::PAYLOAD_TOO_LARGE, "too_large"));
    }
    let declared = declared.and_then(|len| usize::try_from(len).ok());
    // Held to the end of the import; a slow body must not hold a render permit.
    let Ok(_permit) = import.permit.clone().try_acquire_owned() else {
        return refuse(Refused(StatusCode::SERVICE_UNAVAILABLE, "busy"));
    };
    let bytes = match read(body, cap, declared, IDLE, total_deadline(cap)).await {
        Ok(bytes) => bytes,
        Err(refusal) => return refuse(refusal),
    };
    let Ok(render) = ui.renders.clone().acquire_owned().await else {
        return failed(&namespace, &deployment, &digest);
    };
    let redact = ui.store.rules(&namespace, &deployment).1;
    let (max_egress, expected) = (ui.max_egress, digest.clone());
    let hook = ui.hook.clone();
    let checked = tokio::task::spawn_blocking(move || {
        let _render = render;
        if let Some(hook) = hook {
            hook();
        }
        check(&bytes, &expected, &redact, cap, max_egress)
    })
    .await;
    let file = match checked {
        Ok(Ok(file)) => file,
        Ok(Err(Unfit::Refused(refusal))) => return refuse(refusal),
        Ok(Err(Unfit::Redaction(class))) => {
            tracing::warn!(
                namespace,
                deployment,
                reason = "redaction",
                "mock asset import refused"
            );
            let body = Json(json!({ "error": "redaction", "class": class }));
            return transfer(
                (StatusCode::UNPROCESSABLE_ENTITY, body).into_response(),
                "import",
                "redaction",
            );
        }
        // Logged here, not in the closure: the line must reach the subscriber of this task.
        Err(_) => return failed(&namespace, &deployment, &digest),
    };
    // The read can take minutes: the `MimicWorkload`s may have changed.
    if let Err(refusal) = gate(&ui.store, &namespace, &deployment) {
        return refuse(refusal);
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let (status, pinned_at_ms, outcome, result) =
        match write(&ui.store, &namespace, &deployment, &file, now_ms).await {
            Ok(PinOutcome::Created) => (StatusCode::CREATED, now_ms, "created", "ok"),
            Ok(PinOutcome::Exists(at)) => (StatusCode::OK, at, "exists", "exists"),
            Err(PinError::Cap) => {
                return refuse(Refused(StatusCode::INSUFFICIENT_STORAGE, "limit"));
            }
            Err(PinError::Unavailable) => {
                return refuse(Refused(StatusCode::SERVICE_UNAVAILABLE, "unavailable"));
            }
            // The names and the digest passed step 1 and step 7.
            Err(PinError::Name) => return failed(&namespace, &deployment, &digest),
        };
    let bytes = file.bytes.len();
    tracing::info!(
        namespace,
        deployment,
        asset = file.asset,
        bytes,
        outcome,
        source_environment = file.source.environment.as_deref(),
        source_namespace = file.source.namespace,
        source_deployment = file.source.deployment,
        "mock asset imported"
    );
    let body = Json(json!({
        "asset": file.asset,
        "bytes": bytes,
        "pinned_at": rfc3339(pinned_at_ms),
    }));
    transfer((status, body).into_response(), "import", result)
}
