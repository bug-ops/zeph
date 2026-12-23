// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Anthropic SDK transport for non-streaming Claude calls.
//!
//! The SDK owns the wire protocol (pinned `anthropic-version`, redirects, response caps, retry
//! sleeping). Zeph keeps the retry decision in [`RetryPolicy`] through a per-call middleware, so
//! every provider backs off the same way, and it reports the first-byte time and a retry spinner.
//! A connection that cannot be established is not retried, as on every other provider path.
//! `list_models` carries no middleware and keeps the SDK's own retries.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use parking_lot::Mutex;
use std::time::{Duration, Instant};

use anthropic::Unvalidated;
use anthropic::error::CallError;
use anthropic::middleware::{Middleware, Next, Request, Response};
use anthropic::streaming::EventStream;
use anthropic::types::beta::AnthropicBeta;
use anthropic::types::beta::messages::{BetaMessage, BetaMessageStreamEvent, MessageCreateParams};
use anthropic::types::models::ModelListParams;
use reqwest::StatusCode;

use crate::error::LlmError;
use crate::http::{LLM_BODY_LIMIT, NoRedirectClient};
use crate::retry::{RetryDecision, RetryPolicy};
use crate::status::{StatusScope, StatusSender};
use crate::usage::UsageTracker;

/// The `anthropic-version` header value the SDK sends on every request.
pub(super) const API_VERSION: &str = anthropic::Client::API_VERSION;

/// The two SDK clients of a provider.
///
/// `keepalive` never retries and carries no middleware, so a cache-warming ping can neither
/// delay a turn nor touch usage or status state. A configuration the SDK rejects (an API key that
/// is not a valid header value) is kept as a message and reported by the first call, so building a
/// provider never fails.
#[derive(Clone)]
pub(super) struct ClaudeTransport {
    clients: Result<Clients, String>,
    max_retries: u32,
    budget: Duration,
}

#[derive(Clone)]
struct Clients {
    main: anthropic::Client,
    keepalive: anthropic::Client,
}

/// Outcome of a call that reached the API: the reply, or the status and body of an error response.
pub(super) enum Posted {
    Reply(Unvalidated<BetaMessage>),
    Rejected(StatusCode, String),
}

/// What one transport call reports back to the provider.
pub(super) struct Attempt<'a> {
    pub usage: Option<&'a Arc<UsageTracker>>,
    pub status: Option<&'a StatusSender>,
}

fn build_client(
    http: &NoRedirectClient,
    api_key: &str,
    base_url: Option<&str>,
    max_retries: u32,
) -> Result<anthropic::Client, anthropic::ConfigError> {
    let timeout = http.request_timeout();
    let mut builder = anthropic::Client::builder()
        .default_header("x-api-key", api_key)
        .http_client(http.client().clone())
        .max_retries(max_retries)
        .max_redirects(0)
        .timeout(timeout)
        .total_timeout(timeout)
        .max_response_bytes(LLM_BODY_LIMIT.get())
        .max_event_bytes(LLM_BODY_LIMIT.get());
    if let Some(url) = base_url {
        builder = builder.base_url(url);
    }
    builder.build()
}

impl ClaudeTransport {
    /// Build both SDK clients on `http`, optionally against another `base_url` (tests).
    pub(super) fn new(
        http: &NoRedirectClient,
        api_key: &str,
        base_url: Option<&str>,
        max_retries: u32,
    ) -> Self {
        let clients = build_client(http, api_key, base_url, max_retries)
            .and_then(|main| {
                Ok(Clients {
                    main,
                    keepalive: build_client(http, api_key, base_url, 0)?,
                })
            })
            .map_err(|e| format!("claude client configuration: {e}"));
        Self {
            clients,
            max_retries,
            budget: http.request_timeout(),
        }
    }

    /// The retry and reporting middleware of one call.
    fn middleware(&self, attempt: &Attempt<'_>, slot: &SpinnerSlot) -> AttemptMiddleware {
        AttemptMiddleware {
            usage: attempt.usage.cloned(),
            status: attempt.status.cloned(),
            slot: slot.clone(),
            attempts: Arc::new(AtomicU32::new(0)),
            max_retries: self.max_retries,
            deadline: Instant::now() + self.budget,
        }
    }

    fn clients(&self) -> Result<&Clients, LlmError> {
        self.clients
            .as_ref()
            .map_err(|message| LlmError::Other(message.clone()))
    }

    /// POST `body` to the Messages endpoint with retries and per-attempt reporting.
    ///
    /// `429` and `503` that outlast the retries become [`LlmError::RateLimited`] and
    /// [`LlmError::Unavailable`]; any other API error status is returned with its raw body so the
    /// caller can classify it (beta rejection, context length, ...).
    pub(super) async fn post(
        &self,
        params: MessageCreateParams,
        attempt: &Attempt<'_>,
    ) -> Result<Posted, LlmError> {
        if let Some(usage) = attempt.usage {
            usage.clear_response();
        }
        let slot = SpinnerSlot::default();
        let call = self
            .clients()?
            .main
            .beta()
            .messages()
            .create(params)
            .unvalidated()
            .middleware(self.middleware(attempt, &slot));
        let result = call.await;
        slot.clear();
        into_reply(result)
    }

    /// List every model the account can use, following the pagination cursor.
    ///
    /// Goes through the same no-redirect client, proxies, auth and response cap as the Messages
    /// calls. A rate-limited or unavailable API maps like a Messages call; any other API error
    /// status is returned as [`LlmError::ApiError`].
    pub(super) async fn list_models(
        &self,
    ) -> Result<Vec<crate::model_cache::RemoteModelInfo>, LlmError> {
        let models: Vec<anthropic::types::models::ModelInfo> = self
            .clients()?
            .main
            .models()
            .list(ModelListParams::new())
            .auto_pager()
            .try_collect()
            .await
            .map_err(|error| match api_failure(error) {
                Ok((status, body)) => crate::http::api_failure("claude", status, &body),
                Err(error) => error,
            })?;
        Ok(models
            .into_iter()
            .map(|model| crate::model_cache::RemoteModelInfo {
                created_at: model
                    .created_at
                    .to_system_time()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .and_then(|d| i64::try_from(d.as_secs()).ok()),
                id: model.id,
                display_name: model.display_name,
                context_window: None,
            })
            .collect())
    }

    /// One non-retried request without usage or status reporting (cache keep-alive).
    pub(super) async fn post_once(&self, params: MessageCreateParams) -> Result<Posted, LlmError> {
        let call = self
            .clients()?
            .keepalive
            .beta()
            .messages()
            .create(params)
            .unvalidated();
        into_reply(call.await)
    }
}

impl ClaudeTransport {
    /// Open a streaming request; the returned stream yields SDK events.
    ///
    /// Errors map as in [`post`](Self::post); the stream itself is not retried once it is open.
    pub(super) async fn post_stream(
        &self,
        params: MessageCreateParams,
        attempt: &Attempt<'_>,
    ) -> Result<Streamed, LlmError> {
        if let Some(usage) = attempt.usage {
            usage.clear_response();
        }
        let slot = SpinnerSlot::default();
        let call = self
            .clients()?
            .main
            .beta()
            .messages()
            .create_stream(params)
            .middleware(self.middleware(attempt, &slot));
        let result = call.await;
        slot.clear();
        match result {
            Ok(events) => Ok(Streamed::Events(Box::new(events))),
            Err(error) => api_failure(error).map(|(status, body)| Streamed::Rejected(status, body)),
        }
    }
}

/// Outcome of opening a streaming request.
pub(super) enum Streamed {
    Events(Box<EventStream<BetaMessageStreamEvent>>),
    Rejected(StatusCode, String),
}

/// Convert a serialized request body to the SDK's typed params, with `beta` as its `betas`.
///
/// # Errors
///
/// [`LlmError::Json`] when the body does not fit the SDK's request types.
pub(super) fn params(
    body: &serde_json::Value,
    beta: Option<&str>,
) -> Result<MessageCreateParams, LlmError> {
    let params: MessageCreateParams = serde_json::from_value(body.clone())?;
    Ok(match beta {
        Some(list) => params.betas(list.split(',').map(AnthropicBeta::from).collect::<Vec<_>>()),
        None => params,
    })
}

/// Map a failed call to the typed error, or to the status and body of an error response the
/// caller classifies itself (beta rejection, context length, ...).
fn api_failure(error: CallError) -> Result<(StatusCode, String), LlmError> {
    match error {
        CallError::Api(e) => match e.status() {
            StatusCode::TOO_MANY_REQUESTS => Err(LlmError::RateLimited),
            StatusCode::SERVICE_UNAVAILABLE => Err(LlmError::Unavailable),
            status => Ok((status, e.raw_body().to_owned())),
        },
        CallError::Timeout(_) => Err(LlmError::Timeout),
        e if matches!(e, CallError::Connection(_))
            || e.downcast_ref::<ConnectFailed>().is_some() =>
        {
            tracing::warn!(error = %e, "claude transport failure");
            Err(LlmError::Unavailable)
        }
        e => Err(LlmError::Other(format!("claude request failed: {e}"))),
    }
}

fn into_reply(result: Result<Unvalidated<BetaMessage>, CallError>) -> Result<Posted, LlmError> {
    match result {
        Ok(message) => Ok(Posted::Reply(message)),
        Err(error) => api_failure(error).map(|(status, body)| Posted::Rejected(status, body)),
    }
}

/// Spinner held across a retry wait: set when a retry is decided, dropped when the next attempt
/// starts or the call ends.
#[derive(Clone, Default)]
struct SpinnerSlot(Arc<Mutex<Option<StatusScope>>>);

impl SpinnerSlot {
    fn set(&self, scope: StatusScope) {
        *self.0.lock() = Some(scope);
    }

    fn clear(&self) {
        self.0.lock().take();
    }
}

/// A connect-phase failure, kept as text and without a `source`: the SDK would find the
/// retryable connection error in the source chain and retry it again.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ConnectFailed(String);

/// Per-call middleware: first-byte time, the shared retry decision and the retry spinner.
///
/// It is attached to one call, never to the client, so clones of a provider share nothing.
struct AttemptMiddleware {
    usage: Option<Arc<UsageTracker>>,
    status: Option<StatusSender>,
    slot: SpinnerSlot,
    attempts: Arc<AtomicU32>,
    max_retries: u32,
    /// End of the call's total time budget; the SDK retries only while a wait still fits.
    deadline: Instant,
}

/// Shortest wait the SDK may put before retrying a transport failure.
const MIN_TRANSPORT_RETRY_WAIT: Duration = Duration::from_secs(1);

impl AttemptMiddleware {
    fn has_room_for(&self, wait: Duration) -> bool {
        self.deadline.saturating_duration_since(Instant::now()) > wait
    }

    /// Apply [`RetryPolicy`] to a response: cap the server's delay and show the spinner.
    fn on_response(&self, response: &mut Response, attempt: u32) {
        if attempt >= self.max_retries {
            return;
        }
        let status = response.status();
        let RetryDecision::Retry { delay } =
            RetryPolicy::classify(status, response.headers(), attempt, rand::random())
        else {
            return;
        };
        let headers = response.headers_mut();
        headers.remove("retry-after");
        if let Ok(value) = delay.as_millis().to_string().parse() {
            headers.insert("retry-after-ms", value);
        }
        if !self.has_room_for(delay) {
            return;
        }
        let msg = format!(
            "Claude request failed ({status}), retrying in {}s ({}/{})",
            delay.as_secs(),
            attempt + 1,
            self.max_retries
        );
        tracing::warn!("{msg}");
        if let Some(tx) = &self.status {
            self.slot.set(tx.scope(msg));
        }
    }
}

impl AttemptMiddleware {
    /// Log a transport failure the SDK may retry and show it in the status line.
    fn on_transport_error(&self, label: &str, attempt: u32) {
        if attempt >= self.max_retries || !self.has_room_for(MIN_TRANSPORT_RETRY_WAIT) {
            return;
        }
        let msg = format!(
            "Claude {label}, retrying ({}/{})",
            attempt + 1,
            self.max_retries
        );
        tracing::warn!("{msg}");
        if let Some(tx) = &self.status {
            self.slot.set(tx.scope(msg));
        }
    }
}

impl Middleware for AttemptMiddleware {
    async fn handle(&self, request: Request, next: Next) -> Result<Response, CallError> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        self.slot.clear();
        let started = Instant::now();
        let mut response = match next.run(request).await {
            Ok(response) => response,
            Err(error) => {
                match &error {
                    CallError::Connection(e) if e.is_connect() => {
                        return Err(CallError::other(ConnectFailed(e.to_string())));
                    }
                    CallError::Connection(_) => {
                        self.on_transport_error("connection failed", attempt);
                    }
                    CallError::Timeout(_) => self.on_transport_error("request timed out", attempt),
                    _ => {}
                }
                return Err(error);
            }
        };
        if let Some(usage) = &self.usage {
            usage.record_ttft(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        }
        self.on_response(&mut response, attempt);
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::{StatusSource, StatusUpdate, status_channel};

    #[tokio::test]
    async fn transport_error_retry_is_logged_and_shown() {
        let (tx, mut rx) = status_channel(StatusSource::Memory);
        let middleware = AttemptMiddleware {
            usage: None,
            status: Some(tx),
            slot: SpinnerSlot::default(),
            attempts: Arc::new(AtomicU32::new(0)),
            max_retries: 3,
            deadline: Instant::now() + Duration::from_secs(600),
        };
        middleware.on_transport_error("connection failed", 0);
        let update = rx.next().await.unwrap();
        assert!(
            matches!(&update, StatusUpdate::Set(text) if text.as_str().contains("connection failed") && text.as_str().contains("1/3")),
            "{update:?}"
        );
    }

    #[test]
    fn no_status_after_the_last_retry() {
        let (tx, _rx) = status_channel(StatusSource::Memory);
        let middleware = AttemptMiddleware {
            usage: None,
            status: Some(tx),
            slot: SpinnerSlot::default(),
            attempts: Arc::new(AtomicU32::new(0)),
            max_retries: 3,
            deadline: Instant::now() + Duration::from_secs(600),
        };
        middleware.on_transport_error("connection failed", 3);
        assert!(middleware.slot.0.lock().is_none());
    }

    fn middleware(status: Option<StatusSender>) -> AttemptMiddleware {
        AttemptMiddleware {
            usage: None,
            status,
            slot: SpinnerSlot::default(),
            attempts: Arc::new(AtomicU32::new(0)),
            max_retries: 3,
            deadline: Instant::now() + Duration::from_secs(600),
        }
    }

    fn rate_limited(retry_after: &str) -> Response {
        let mut response = Response::default();
        *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
        response
            .headers_mut()
            .insert("retry-after", retry_after.parse().unwrap());
        response
    }

    #[tokio::test]
    async fn long_retry_after_is_capped_and_shown_then_cleared_on_next_attempt() {
        let (tx, mut rx) = status_channel(StatusSource::Memory);
        let middleware = middleware(Some(tx));
        let mut response = rate_limited("3600");
        middleware.on_response(&mut response, 0);

        assert_eq!(response.headers().get("retry-after-ms").unwrap(), "60000");
        assert!(response.headers().get("retry-after").is_none());
        let update = rx.next().await.unwrap();
        assert!(
            matches!(&update, StatusUpdate::Set(text) if text.as_str().contains("retrying in 60s") && text.as_str().contains("1/3")),
            "{update:?}"
        );
        assert!(middleware.slot.0.lock().is_some());

        middleware.slot.clear();
        assert!(middleware.slot.0.lock().is_none());
        assert_eq!(rx.next().await.unwrap(), StatusUpdate::Clear);
    }

    #[test]
    fn last_attempt_leaves_the_response_and_status_untouched() {
        let (tx, _rx) = status_channel(StatusSource::Memory);
        let middleware = middleware(Some(tx));
        let mut response = rate_limited("3600");
        middleware.on_response(&mut response, 3);

        assert_eq!(response.headers().get("retry-after").unwrap(), "3600");
        assert!(response.headers().get("retry-after-ms").is_none());
        assert!(middleware.slot.0.lock().is_none());
    }

    #[test]
    fn success_with_x_should_retry_shows_no_spinner() {
        let (tx, _rx) = status_channel(StatusSource::Memory);
        let middleware = middleware(Some(tx));
        let mut response = Response::default();
        response
            .headers_mut()
            .insert("x-should-retry", "true".parse().unwrap());
        middleware.on_response(&mut response, 0);
        assert!(response.headers().get("retry-after-ms").is_none());
        assert!(middleware.slot.0.lock().is_none());
    }

    #[test]
    fn no_retry_notice_when_the_budget_is_spent() {
        let (tx, _rx) = status_channel(StatusSource::Memory);
        let mut spent = middleware(Some(tx));
        spent.deadline = Instant::now();
        spent.on_transport_error("connection failed", 0);
        assert!(spent.slot.0.lock().is_none());
        let mut response = rate_limited("30");
        spent.on_response(&mut response, 0);
        assert!(spent.slot.0.lock().is_none());
    }
}
