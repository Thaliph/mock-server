//! The long-poll client of `GET /v1/workloads/<deployment>/mesh` (spec §7.9): one request at a
//! time, the token read again for each, the view validated before it replaces the one held.

use std::future::Future;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mimic_core::Mode;
use mimic_core::mesh::view::{View, etag};

use super::{MeshConfig, MeshState, retry_delay};
use crate::discovery::retry_after;
use crate::mode::{Announced, ModeState};
use crate::tls::ca::api_client;

/// After a `200` or `304` the next request waits this long: a controller that answers at once
/// every time is not hammered.
const MIN_GAP: Duration = Duration::from_millis(100);

/// What a request came to.
pub(crate) enum Fetch<T> {
    Decoded(Arc<T>, String),
    /// A `304`.
    NotModified,
    Failed(PullFailure),
}

pub(crate) struct PullFailure {
    /// The `result` label.
    pub(crate) result: &'static str,
    status: Option<u16>,
    reason: Option<String>,
    retry_after: Option<Duration>,
}

impl PullFailure {
    pub(crate) fn error(
        status: Option<u16>,
        reason: Option<String>,
        retry_after: Option<Duration>,
    ) -> Self {
        PullFailure {
            result: "error",
            status,
            reason,
            retry_after,
        }
    }

    pub(crate) fn invalid(reason: impl Into<String>) -> Self {
        PullFailure {
            result: "invalid",
            status: None,
            reason: Some(reason.into()),
            retry_after: None,
        }
    }

    pub(crate) fn older() -> Self {
        PullFailure {
            result: "older",
            status: None,
            reason: None,
            retry_after: None,
        }
    }
}

/// Why [`read_capped`] gives no body.
pub(super) enum Body {
    TooLarge,
    Error(String),
}

/// Shared view pull client for both the sidecar mesh view and the gateway view: re-reads the
/// bearer token on every request, handles gzip/cap/ETag/304, streak warnings, and jittered
/// backoff.
pub(crate) struct PullClient {
    http: reqwest::Client,
    token_file: PathBuf,
    url: String,
    max_bytes: usize,
    failures: u32,
    warned: Option<&'static str>,
}

impl PullClient {
    pub(crate) fn new(
        ca: &str,
        server_name: Option<&str>,
        token_file: PathBuf,
        url: String,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<PullClient, String> {
        Ok(PullClient {
            http: api_client(ca, server_name, timeout)?,
            token_file,
            url,
            max_bytes,
            failures: 0,
            warned: None,
        })
    }

    pub(crate) fn succeeded(&mut self) -> Duration {
        self.failures = 0;
        if self.warned.take().is_some() {
            tracing::info!(target: "mesh", "mesh view pull recovered");
        }
        MIN_GAP
    }

    pub(crate) fn failed(&mut self, failure: PullFailure) -> Duration {
        // One warning per streak of the same kind of failure.
        if self.warned != Some(failure.result) {
            self.warned = Some(failure.result);
            match failure.result {
                "invalid" => {
                    tracing::warn!(target: "mesh", reason = failure.reason, "mesh view rejected");
                }
                "older" => {
                    tracing::warn!(target: "mesh", "mesh view older than the one held, kept the held one");
                }
                _ => tracing::warn!(
                    target: "mesh",
                    status = failure.status,
                    error = failure.reason,
                    "mesh view pull failed"
                ),
            }
        }
        let delay = retry_delay(self.failures, rand::random_range(0.5..=1.0));
        self.failures = self.failures.saturating_add(1);
        delay.max(failure.retry_after.unwrap_or_default())
    }

    /// The token is read again for each request: the kubelet rotates it.
    pub(crate) async fn fetch<T: Send + Sync + 'static>(
        &self,
        current_etag: Option<String>,
        parse: impl FnOnce(&str) -> Result<T, String> + Send + 'static,
    ) -> Fetch<T> {
        self.fetch_at(&self.url, current_etag, parse).await
    }

    /// Same as [`PullClient::fetch`], targeting `url` explicitly (for format negotiation).
    pub(crate) async fn fetch_at<T: Send + Sync + 'static>(
        &self,
        url: &str,
        current_etag: Option<String>,
        parse: impl FnOnce(&str) -> Result<T, String> + Send + 'static,
    ) -> Fetch<T> {
        let token = match read_token_capped(&self.token_file).await {
            Ok(token) => token,
            Err(error) => {
                return Fetch::Failed(PullFailure::error(None, Some(error), None));
            }
        };
        let mut request = self
            .http
            .get(url)
            .bearer_auth(token.trim())
            .header(reqwest::header::ACCEPT_ENCODING, "gzip");
        if let Some(ref etag) = current_etag {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        // Without the URL: it is the configured one, and nothing else is useful here.
        let response = match request.send().await {
            Ok(response) => response,
            Err(e) => {
                let error = e.without_url().to_string();
                return Fetch::Failed(PullFailure::error(None, Some(error), None));
            }
        };
        let status = response.status().as_u16();
        match status {
            200 => self.read(response, parse).await,
            304 => Fetch::NotModified,
            _ => {
                let wait = retry_after_of(&response);
                Fetch::Failed(PullFailure::error(Some(status), None, wait))
            }
        }
    }

    async fn read<T: Send + Sync + 'static>(
        &self,
        response: reqwest::Response,
        parse: impl FnOnce(&str) -> Result<T, String> + Send + 'static,
    ) -> Fetch<T> {
        let header = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        // `reqwest` may have decoded it already, and then says nothing of it.
        let gzip = response
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));
        let cap = self.max_bytes;
        let body = match read_capped(response, cap).await {
            Ok(body) => body,
            Err(Body::TooLarge) => return Fetch::Failed(PullFailure::invalid("view too large")),
            Err(Body::Error(error)) => {
                return Fetch::Failed(PullFailure::error(None, Some(error), None));
            }
        };
        // On a blocking thread: parsing a large view must not stall the proxy's workers.
        let parsed = tokio::task::spawn_blocking(move || {
            let bytes = if gzip { gunzip(&body, cap)? } else { body };
            let text = String::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())?;
            let view = parse(&text)?;
            let etag = header.unwrap_or_else(|| etag(&text));
            Ok::<_, String>((Arc::new(view), etag))
        })
        .await;
        match parsed {
            Ok(Ok((view, etag))) => Fetch::Decoded(view, etag),
            Ok(Err(reason)) => Fetch::Failed(PullFailure::invalid(reason)),
            Err(e) => Fetch::Failed(PullFailure::error(None, Some(e.to_string()), None)),
        }
    }
}

/// Follows the view of one deployment.
pub struct Follower {
    client: PullClient,
    url_v2: String,
    url_v1: String,
    format_v1_since: Option<tokio::time::Instant>,
    format_warned: bool,
    format2_retry: Duration,
    state: MeshState,
    mode: ModeState,
}

impl Follower {
    /// The client, or `None` when the mesh is off or there is no controller to ask.
    pub fn new(
        config: MeshConfig,
        state: MeshState,
        mode: ModeState,
    ) -> Result<Option<Follower>, String> {
        if !config.enabled {
            tracing::info!(target: "mesh", "mesh off: no mesh view is pulled");
            return Ok(None);
        }
        let Some(target) = config.target else {
            tracing::info!(target: "mesh", "mesh view pull disabled: no controller URL");
            return Ok(None);
        };
        let url_v2 = format!(
            "{}/v1/workloads/{}/mesh?format=2",
            target.url, target.workload
        );
        let url_v1 = format!(
            "{}/v1/workloads/{}/mesh?format=1",
            target.url, target.workload
        );
        Ok(Some(Follower {
            client: PullClient::new(
                &target.ca,
                target.server_name.as_deref(),
                target.token_file,
                url_v2.clone(),
                config.timeout,
                config.limits.max_view_bytes,
            )?,
            url_v2,
            url_v1,
            format_v1_since: None,
            format_warned: false,
            format2_retry: config.format2_retry,
            state,
            mode,
        }))
    }

    /// Follows until `stop` completes; a request in flight is abandoned.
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
        let limits = self.state.limits().clone();
        let current = self.state.etag();

        // Decide whether to probe format=2 or stay on format=1 until format2_retry elapses.
        let use_v1_remaining = self.format_v1_since.and_then(|since| {
            let elapsed = since.elapsed();
            (elapsed < self.format2_retry).then(|| self.format2_retry.saturating_sub(elapsed))
        });
        if self.format_v1_since.is_some() && use_v1_remaining.is_none() {
            self.format_v1_since = None;
        }

        let (fetched, etag_sent) = if let Some(remaining) = use_v1_remaining {
            let url = self.url_v1.clone();
            let lim = limits.clone();
            match tokio::time::timeout(
                remaining,
                self.client.fetch_at(&url, current.clone(), move |text| {
                    View::from_json(text, &lim)
                }),
            )
            .await
            {
                Ok(res) => (res, current.clone()),
                Err(_) => {
                    // Time to re-probe format=2: end held format=1 request without counting error.
                    self.format_v1_since = None;
                    return Duration::ZERO;
                }
            }
        } else {
            let url_v2 = self.url_v2.clone();
            let lim_v2 = limits.clone();
            let res = self
                .client
                .fetch_at(&url_v2, current.clone(), move |text| {
                    View::from_json(text, &lim_v2)
                })
                .await;
            match res {
                Fetch::Failed(PullFailure {
                    status: Some(400), ..
                }) => {
                    self.format_v1_since = Some(tokio::time::Instant::now());
                    if !std::mem::replace(&mut self.format_warned, true) {
                        tracing::warn!(
                            target: "mesh",
                            "mesh view format 2 refused, using format 1"
                        );
                    }
                    // Fall back to format=1 immediately in the same pull, without If-None-Match.
                    let url_v1 = self.url_v1.clone();
                    let lim_v1 = limits;
                    match tokio::time::timeout(
                        self.format2_retry,
                        self.client
                            .fetch_at(&url_v1, None, move |text| View::from_json(text, &lim_v1)),
                    )
                    .await
                    {
                        Ok(fallback) => (fallback, None),
                        Err(_) => {
                            // Time to re-probe format=2: end held fallback without counting error.
                            self.format_v1_since = None;
                            return Duration::ZERO;
                        }
                    }
                }
                other => {
                    if matches!(other, Fetch::Decoded(_, _) | Fetch::NotModified) {
                        self.format_v1_since = None;
                        self.format_warned = false;
                    }
                    (other, current.clone())
                }
            }
        };

        match fetched {
            Fetch::Decoded(view, etag) => {
                if etag_sent.as_deref() == Some(etag.as_str()) {
                    self.state.pull("not_modified");
                    self.state.touch();
                    self.client.succeeded()
                } else if let Some(saved) = self.state.offer(view, &etag) {
                    self.state.pull("ok");
                    self.state.save(&saved).await;
                    // The mode is applied like a pulled one: saved, then switched (spec §8).
                    if let Ok(mode_val) = saved.mode.parse::<Mode>() {
                        let before = self.mode.mode();
                        self.mode
                            .observe(Announced {
                                mode: Ok(mode_val),
                                factor: None,
                                tcp: None,
                                matching: None,
                                match_headers: None,
                                discovery_until: None,
                            })
                            .await;
                        // The view has no TCP policy: the egress pull brings it at once (#608).
                        if self.mode.mode() != before {
                            self.mode.request_pull();
                        }
                    }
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

/// `body` decompressed, refused past `cap` bytes.
fn gunzip(body: &[u8], cap: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(body)
        .take(cap as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| "not gzip".to_string())?;
    if out.len() > cap {
        return Err(format!("view over {cap} bytes"));
    }
    Ok(out)
}

/// The `Retry-After` of `response`, if it is a number of seconds.
pub(super) fn retry_after_of(response: &reqwest::Response) -> Option<Duration> {
    let value = response.headers().get(reqwest::header::RETRY_AFTER)?;
    retry_after(value.to_str().ok()?)
}

/// The body of `response`, read chunk by chunk and refused as soon as it goes over `cap`.
pub(super) async fn read_capped(
    mut response: reqwest::Response,
    cap: usize,
) -> Result<Vec<u8>, Body> {
    if response
        .content_length()
        .is_some_and(|n| usize::try_from(n).map_or(true, |n| n > cap))
    {
        return Err(Body::TooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| Body::Error(e.without_url().to_string()))?
    {
        if bytes.len() + chunk.len() > cap {
            return Err(Body::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Upper bound on a projected service-account token file (kubelet tokens are a few KiB).
const MAX_TOKEN_BYTES: usize = 64 * 1024;

/// Reads a token file up to [`MAX_TOKEN_BYTES`], refusing oversized or non-UTF-8 files without
/// reading unbounded bytes into memory.
pub(super) async fn read_token_capped(path: &std::path::Path) -> Result<String, String> {
    use tokio::io::AsyncReadExt;

    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("token file: {}", e.kind()))?;
    let mut bytes = Vec::new();
    file.take(MAX_TOKEN_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| format!("token file: {}", e.kind()))?;
    if bytes.len() > MAX_TOKEN_BYTES {
        return Err("token file: too large".to_string());
    }
    String::from_utf8(bytes).map_err(|_| "token file: not UTF-8".to_string())
}
