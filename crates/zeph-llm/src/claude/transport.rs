// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Anthropic SDK transport for non-streaming Claude calls.
//!
//! The SDK owns the wire protocol (pinned `anthropic-version`, redirects, response caps, retry
//! sleeping). Zeph keeps the retry decision in [`RetryPolicy`] through a per-call middleware, so
//! every provider backs off the same way, and it reports the first-byte time and a retry spinner.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anthropic::Unvalidated;
use anthropic::error::CallError;
use anthropic::middleware::{Middleware, Next, Request, Response};
use anthropic::streaming::EventStream;
use anthropic::types::beta::AnthropicBeta;
use anthropic::types::beta::messages::{BetaMessage, BetaMessageStreamEvent, MessageCreateParams};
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
            .middleware(AttemptMiddleware {
                usage: attempt.usage.cloned(),
                status: attempt.status.cloned(),
                slot: slot.clone(),
                attempts: Arc::new(AtomicU32::new(0)),
                max_retries: self.max_retries,
            });
        let result = call.await;
        slot.clear();
        into_reply(result)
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
            .middleware(AttemptMiddleware {
                usage: attempt.usage.cloned(),
                status: attempt.status.cloned(),
                slot: slot.clone(),
                attempts: Arc::new(AtomicU32::new(0)),
                max_retries: self.max_retries,
            });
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
        CallError::Connection(e) => {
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
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(scope);
    }

    fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

/// Per-call middleware: first-byte time, the shared retry decision and the retry spinner.
///
/// It is attached to one call, never to the client, so clones of a provider share nothing.
struct AttemptMiddleware {
    usage: Option<Arc<UsageTracker>>,
    status: Option<StatusSender>,
    slot: SpinnerSlot,
    attempts: Arc<AtomicU32>,
    max_retries: u32,
}

impl AttemptMiddleware {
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
        if let Some(tx) = &self.status {
            let msg = format!(
                "Claude request failed ({status}), retrying in {}s ({}/{})",
                delay.as_secs(),
                attempt + 1,
                self.max_retries
            );
            tracing::warn!("{msg}");
            self.slot.set(tx.scope(msg));
        }
    }
}

impl Middleware for AttemptMiddleware {
    async fn handle(&self, request: Request, next: Next) -> Result<Response, CallError> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        self.slot.clear();
        let started = Instant::now();
        let mut response = next.run(request).await?;
        if let Some(usage) = &self.usage {
            usage.record_ttft(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        }
        self.on_response(&mut response, attempt);
        Ok(response)
    }
}
