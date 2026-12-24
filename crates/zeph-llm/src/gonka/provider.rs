// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! [`GonkaProvider`]: an OpenAI-compatible LLM backend over the Gonka signed transport.
//!
//! All outgoing HTTP requests are signed with a secp256k1 key via [`RequestSigner`] and
//! routed through an [`EndpointPool`] that skips failed nodes automatically.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::embed::truncate_for_embed;
use crate::error::LlmError;
use crate::gonka::endpoints::EndpointPool;
use crate::gonka::signer::RequestSigner;
use crate::openai::{OpenAiConfig, OpenAiProvider, check_refusal_field};
use crate::provider::ResponseUsage;
use crate::provider::{ChatResponse, ChatStream, LlmProvider, Message, ToolDefinition};
use crate::sse::openai_sse_to_stream;
use crate::status::StatusSender;
use crate::usage::{EmbedMeter, EmbeddingUsage, UsageTracker};

// ──────────────────────────────────────────────────────────────────────────────
// Wire types shared with openai (local copies to avoid re-exporting private types)
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct OpenAiChatResponse {
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Deserialize)]
struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Deserialize)]
struct ChatMessage {
    // `None` for a refusal (`content: null`): the reply is billed but is not an answer.
    content: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingData>,
    #[serde(default)]
    usage: Option<EmbeddingUsage>,
}

#[derive(Deserialize)]
struct EmbeddingData {
    #[serde(default)]
    index: usize,
    embedding: Vec<f32>,
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    input: &'a str,
    model: &'a str,
}

#[derive(Serialize)]
struct EmbeddingBatchRequest<'a> {
    model: &'a str,
    input: Vec<&'a str>,
}

// ──────────────────────────────────────────────────────────────────────────────
// GonkaProvider
// ──────────────────────────────────────────────────────────────────────────────

/// Configuration for [`GonkaProvider`].
///
/// Pass to [`GonkaProvider::new`] instead of individual positional arguments to avoid
/// silent parameter transposition.
///
/// # Examples
///
/// ```no_run
/// use std::sync::Arc;
/// use std::time::Duration;
/// use zeph_llm::gonka::endpoints::{EndpointPool, GonkaEndpoint};
/// use zeph_llm::gonka::{GonkaConfig, GonkaProvider, RequestSigner};
///
/// # fn example() -> Result<(), zeph_llm::LlmError> {
/// let signer = Arc::new(RequestSigner::from_hex(
///     "0000000000000000000000000000000000000000000000000000000000000001",
///     "gonka",
/// )?);
/// let pool = Arc::new(EndpointPool::new(vec![GonkaEndpoint {
///     base_url: "https://node1.gonka.ai".into(),
///     address: "gonka1w508d6qejxtdg4y5r3zarvary0c5xw7k2gsyg6".into(),
/// }])?);
/// let cfg = GonkaConfig {
///     signer,
///     pool,
///     model: "gpt-4o".into(),
///     max_tokens: 4096,
///     embedding_model: Some("text-embedding-3-small".into()),
///     timeout: Duration::from_secs(30),
/// };
/// let provider = GonkaProvider::new(cfg);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct GonkaConfig {
    /// ECDSA request signer used to authenticate all outbound HTTP calls.
    pub signer: Arc<RequestSigner>,
    /// Pool of Gonka network endpoints; failed nodes are skipped automatically.
    pub pool: Arc<EndpointPool>,
    /// Chat model identifier sent in the request body, e.g. `"gpt-4o"`.
    pub model: String,
    /// Upper bound on completion tokens returned by the model.
    pub max_tokens: u32,
    /// Embedding model identifier. Set to `None` to disable embedding support.
    pub embedding_model: Option<String>,
    /// Per-request deadline; wraps every outbound `.await`.
    pub timeout: Duration,
}

/// LLM provider that routes requests through the Gonka network via ECDSA-signed transport.
///
/// Request bodies are constructed by an inner [`OpenAiProvider`] (the Gonka gateway
/// accepts the same wire format), then signed with a secp256k1 key and sent to the
/// next healthy endpoint from an [`EndpointPool`].
pub struct GonkaProvider {
    /// Used only for body construction and capability flags — never called directly.
    inner: OpenAiProvider,
    signer: Arc<RequestSigner>,
    pool: Arc<EndpointPool>,
    client: crate::http::NoRedirectClient,
    timeout: Duration,
    /// Embedding model name, separate from the chat model stored in `inner`.
    embedding_model: Option<String>,
    /// Shared only with [`Self::sharing_usage_clone`]; a [`Clone`] starts an empty one.
    usage: Arc<UsageTracker>,
    embed_meter: Option<EmbedMeter>,
    /// Optional TUI status sender; when set, key lifecycle events are forwarded.
    pub(crate) status_tx: Option<StatusSender>,
    /// Name reported by [`LlmProvider::name`]. Defaults to `"gonka"`; set the TOML-configured
    /// `name` via [`with_provider_name`](Self::with_provider_name) so that router reputation
    /// tracking and provider selection can distinguish between multiple configured Gonka
    /// instances (#5892).
    provider_name: String,
}

impl std::fmt::Debug for GonkaProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GonkaProvider")
            .field("model", &self.inner.model_identifier())
            .field("embedding_model", &self.embedding_model)
            .field("timeout", &self.timeout)
            .field("provider_name", &self.provider_name)
            .finish_non_exhaustive()
    }
}

impl Clone for GonkaProvider {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            signer: Arc::clone(&self.signer),
            pool: Arc::clone(&self.pool),
            client: self.client.clone(),
            timeout: self.timeout,
            embedding_model: self.embedding_model.clone(),
            usage: Arc::default(),
            embed_meter: self.embed_meter.clone(),
            status_tx: self.status_tx.clone(),
            provider_name: self.provider_name.clone(),
        }
    }
}

impl GonkaProvider {
    /// Create a new provider from a [`GonkaConfig`].
    #[must_use]
    pub fn new(cfg: GonkaConfig) -> Self {
        let inner = OpenAiProvider::new(OpenAiConfig {
            api_key: String::new(),
            base_url: String::new(),
            model: cfg.model,
            max_tokens: cfg.max_tokens,
            embedding_model: cfg.embedding_model.clone(),
            reasoning_effort: None,
            context_window: None,
            completion_tokens_param: None,
            // It builds this provider's request bodies, so it must agree with `supports_vision`.
            vision: Some(false),
        });
        // HTTP client timeout is generous to avoid double-timeout with tokio::time::timeout.
        let client = crate::http::no_redirect_llm_client(cfg.timeout.as_secs().saturating_add(30));
        Self {
            inner,
            signer: cfg.signer,
            pool: cfg.pool,
            client,
            timeout: cfg.timeout,
            embedding_model: cfg.embedding_model,
            usage: Arc::default(),
            embed_meter: None,
            status_tx: None,
            provider_name: "gonka".to_owned(),
        }
    }

    /// Set the name reported by [`LlmProvider::name`].
    ///
    /// Populate this from the TOML-configured `name` field of the `[[llm.providers]]` entry
    /// so that router reputation tracking and generic embed-provider selection can
    /// distinguish between multiple configured Gonka instances. Without this, every
    /// `GonkaProvider` reports the same literal `"gonka"`, which corrupts per-provider
    /// availability tracking and embed routing when more than one Gonka entry is configured.
    #[must_use]
    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.provider_name = name.into();
        self
    }

    /// A clone that reads and writes this instance's usage, for a stream that reports its
    /// usage only after the call returned.
    pub(crate) fn sharing_usage_clone(&self) -> Self {
        let mut clone = self.clone();
        clone.usage = Arc::clone(&self.usage);
        clone
    }

    pub(crate) fn set_embed_meter(&mut self, meter: EmbedMeter) {
        self.embed_meter = Some(meter);
    }

    fn report_embed_usage(&self, model: &str, usage: Option<EmbeddingUsage>, started: Instant) {
        if let Some(meter) = &self.embed_meter {
            meter.report(&self.provider_name, model, usage, started);
        }
    }

    /// Set the TUI status sender; when set, key lifecycle events are forwarded to the TUI.
    pub fn set_status_tx(&mut self, tx: StatusSender) {
        self.status_tx = Some(tx);
    }

    /// Sign `body_bytes` and send a POST to `{endpoint}{path}`, retrying across pool nodes.
    ///
    /// Returns the first successful [`reqwest::Response`] (2xx or 400, which is surfaced
    /// to callers for context-length detection). All other statuses cause the endpoint to
    /// be marked failed and the loop to continue.
    async fn signed_request(
        &self,
        path: &str,
        body_bytes: &[u8],
        // `None` for embeddings, which must not overwrite the chat time-to-first-token.
        chat_usage: Option<&UsageTracker>,
    ) -> Result<reqwest::Response, LlmError> {
        let max_retries = self.pool.len().min(3);
        let mut last_err = None;

        for _ in 0..max_retries {
            let (idx, endpoint) = self.pool.next_indexed();
            let url = format!("{}{path}", endpoint.base_url);

            tracing::debug!(endpoint = %endpoint.base_url, "gonka POST {url}");
            let _status = self
                .status_tx
                .as_ref()
                .map(|tx| tx.scope(format!("Gonka: signing request to {}", endpoint.base_url)));

            // Signing is synchronous and completes before the await boundary. Each attempt
            // gets its own timestamp, so signatures are not replayable.
            let fut = self
                .signer
                .signed_post(self.client.client(), endpoint, path, body_bytes.to_vec())?
                .send();

            // TTFB proxy (issue #6549): measured around this attempt's send only, so a
            // failed/retried earlier attempt against another pool node never inflates it —
            // same principle as `retry::send_with_retry`'s per-attempt reset.
            let attempt_start = std::time::Instant::now();
            match tokio::time::timeout(self.timeout, fut).await {
                Ok(Ok(resp)) if resp.status().is_success() || resp.status().as_u16() == 400 => {
                    tracing::debug!(
                        status = resp.status().as_u16(),
                        endpoint = %endpoint.base_url,
                        "gonka response received"
                    );
                    let ms = u64::try_from(attempt_start.elapsed().as_millis()).unwrap_or(u64::MAX);
                    if let Some(usage) = chat_usage {
                        usage.record_ttft(ms);
                    }
                    return Ok(resp);
                }
                Ok(Ok(resp)) => {
                    let status = resp.status();
                    tracing::warn!(status = status.as_u16(), endpoint = %endpoint.base_url, "gonka endpoint error");
                    self.pool.mark_failed(idx, Duration::from_secs(30));
                    // A slow or oversized error body must not stall failover: the status alone
                    // still yields a typed `ApiError`.
                    let body = tokio::time::timeout(self.timeout, crate::http::read_body(resp))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or_default();
                    last_err = Some(crate::http::api_failure("gonka", status, &body));
                }
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, endpoint = %endpoint.base_url, "gonka HTTP error");
                    self.pool.mark_failed(idx, Duration::from_secs(30));
                    last_err = Some(LlmError::Http(e));
                }
                Err(_) => {
                    tracing::warn!(endpoint = %endpoint.base_url, "gonka request timed out");
                    self.pool.mark_failed(idx, Duration::from_mins(1));
                    last_err = Some(LlmError::Timeout);
                }
            }
        }

        Err(last_err.unwrap_or(LlmError::Unavailable))
    }

    /// Return a clone of this provider with generation parameter overrides applied.
    ///
    /// Delegates to the inner [`OpenAiProvider`] which carries the generation parameters.
    #[must_use]
    pub fn with_generation_overrides(
        mut self,
        overrides: crate::provider::GenerationOverrides,
    ) -> Self {
        self.inner = self.inner.with_generation_overrides(overrides);
        self
    }

    /// Record the usage of `resp` and take its answer: a refusal is billed, then reported.
    fn reply_content(&self, resp: OpenAiChatResponse) -> Result<String, LlmError> {
        if let Some(ref usage) = resp.usage {
            self.store_usage(usage);
        }
        let empty = || LlmError::EmptyResponse {
            provider: "gonka".into(),
        };
        let message = resp.choices.into_iter().next().ok_or_else(empty)?.message;
        check_refusal_field(&self.provider_name, message.refusal.as_deref())?;
        message.content.ok_or_else(empty)
    }

    fn store_usage(&self, usage: &OpenAiUsage) {
        let cached = usage
            .prompt_tokens_details
            .as_ref()
            .map_or(0, |d| d.cached_tokens);
        self.usage.record(Some(ResponseUsage::from_openai_counters(
            usage.prompt_tokens,
            usage.completion_tokens,
            cached,
            0,
        )));
        tracing::debug!(
            prompt_tokens = usage.prompt_tokens,
            cached_tokens = cached,
            completion_tokens = usage.completion_tokens,
            "gonka API usage"
        );
    }
}

impl LlmProvider for GonkaProvider {
    fn name(&self) -> &str {
        &self.provider_name
    }

    fn model_identifier(&self) -> &str {
        self.inner.model_identifier()
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn supports_embeddings(&self) -> bool {
        self.embedding_model.is_some()
    }

    fn supports_vision(&self) -> bool {
        false
    }

    fn supports_tool_use(&self) -> bool {
        true
    }

    fn supports_structured_output(&self) -> bool {
        true
    }

    fn last_ttft_ms(&self) -> Option<u64> {
        self.usage.last_ttft_ms()
    }

    fn last_response_usage(&self) -> Option<crate::provider::ResponseUsage> {
        self.usage.last()
    }

    fn debug_request_json(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        stream: bool,
    ) -> serde_json::Value {
        self.inner.debug_request_json(messages, tools, stream)
    }

    async fn chat(&self, messages: &[Message]) -> Result<String, LlmError> {
        tracing::debug!(model = self.model_identifier(), "llm.gonka.chat start");
        self.usage.clear_response();
        let body = self.inner.debug_request_json(messages, &[], false);
        let body_bytes = serde_json::to_vec(&body)
            .map_err(|e| LlmError::Other(format!("body serialization: {e}")))?;

        let response = self
            .signed_request("/chat/completions", &body_bytes, Some(&self.usage))
            .await?;

        let status = response.status();
        let text = crate::http::read_body(response).await?;

        if !status.is_success() {
            crate::http::log_api_error_body("gonka", status, &text);
            return Err(crate::http::map_error_response(status, &text, "gonka"));
        }

        self.reply_content(serde_json::from_str(&text)?)
    }

    async fn chat_stream(&self, messages: &[Message]) -> Result<ChatStream, LlmError> {
        tracing::debug!(
            model = self.model_identifier(),
            "llm.gonka.chat_stream start"
        );
        self.usage.clear_response();
        let body = self.inner.debug_request_json(messages, &[], true);
        let body_bytes = serde_json::to_vec(&body)
            .map_err(|e| LlmError::Other(format!("body serialization: {e}")))?;

        let response = self
            .signed_request("/chat/completions", &body_bytes, Some(&self.usage))
            .await?;

        let status = response.status();
        if !status.is_success() {
            let text = crate::http::read_body(response).await?;
            crate::http::log_api_error_body("gonka", status, &text);
            return Err(crate::http::map_error_response(status, &text, "gonka"));
        }

        Ok(openai_sse_to_stream(
            response,
            "gonka",
            Some(Arc::clone(&self.usage)),
        ))
    }

    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        tracing::debug!("llm.gonka.embed start");
        let model = self
            .embedding_model
            .as_deref()
            .ok_or(LlmError::EmbedUnsupported {
                provider: "gonka".into(),
            })?;

        let text = truncate_for_embed(text);
        let body = EmbeddingRequest {
            input: &text,
            model,
        };
        let body_bytes = serde_json::to_vec(&body)
            .map_err(|e| LlmError::Other(format!("embed body serialization: {e}")))?;

        let started = Instant::now();
        let response = self
            .signed_request("/embeddings", &body_bytes, None)
            .await?;

        let status = response.status();
        let body_text = crate::http::read_body(response).await?;

        if !status.is_success() {
            crate::http::log_api_error_body("gonka", status, &body_text);
            return Err(LlmError::api_error("gonka", status.as_u16(), &body_text));
        }

        let resp: EmbeddingResponse = serde_json::from_str(&body_text)?;
        self.report_embed_usage(model, resp.usage, started);
        resp.data
            .into_iter()
            .next()
            .map(|d| d.embedding)
            .ok_or(LlmError::EmptyResponse {
                provider: "gonka".into(),
            })
    }

    async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, LlmError> {
        tracing::debug!(count = texts.len(), "llm.gonka.embed_batch start");
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let model = self
            .embedding_model
            .as_deref()
            .ok_or(LlmError::EmbedUnsupported {
                provider: "gonka".into(),
            })?;

        let truncated: Vec<std::borrow::Cow<'_, str>> =
            texts.iter().map(|t| truncate_for_embed(t)).collect();
        let refs: Vec<&str> = truncated.iter().map(std::convert::AsRef::as_ref).collect();

        let body = EmbeddingBatchRequest { model, input: refs };
        let body_bytes = serde_json::to_vec(&body)
            .map_err(|e| LlmError::Other(format!("embed_batch body serialization: {e}")))?;

        let started = Instant::now();
        let response = self
            .signed_request("/embeddings", &body_bytes, None)
            .await?;

        let status = response.status();
        let body_text = crate::http::read_body(response).await?;

        if !status.is_success() {
            crate::http::log_api_error_body("gonka", status, &body_text);
            return Err(LlmError::api_error("gonka", status.as_u16(), &body_text));
        }

        let resp: EmbeddingResponse = serde_json::from_str(&body_text)?;
        self.report_embed_usage(model, resp.usage, started);

        if resp.data.len() != texts.len() {
            return Err(LlmError::Other(format!(
                "gonka returned {} embeddings for {} inputs",
                resp.data.len(),
                texts.len()
            )));
        }

        let mut data = resp.data;
        data.sort_unstable_by_key(|d| d.index);

        Ok(data.into_iter().map(|d| d.embedding).collect())
    }

    async fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ChatResponse, LlmError> {
        tracing::debug!(
            model = self.model_identifier(),
            "llm.gonka.chat_with_tools start"
        );
        self.usage.clear_response();
        // Inner tracker is never cleared by send_with_retry here.
        self.inner.usage.clear_response();
        let body = serde_json::to_vec(&self.inner.debug_request_json(messages, tools, false))
            .map_err(|e| LlmError::Other(format!("body serialization: {e}")))?;

        let response = self
            .signed_request("/chat/completions", &body, Some(&self.usage))
            .await?;

        let status = response.status();
        let text = crate::http::read_body(response).await?;

        if status == reqwest::StatusCode::BAD_REQUEST {
            return Err(crate::http::map_bad_request("gonka", &text));
        }

        if !status.is_success() {
            return Err(crate::http::api_failure("gonka", status, &text));
        }

        let result = self.inner.decode_tool_chat_response(&text, "gonka");

        // Sync usage from inner tracker to our own tracker, before a decode error returns: the
        // reply is billed either way.
        self.usage.record(self.inner.last_response_usage());

        result
    }

    async fn chat_typed<T>(&self, messages: &[Message]) -> Result<T, LlmError>
    where
        T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static,
        Self: Sized,
    {
        tracing::debug!(
            model = self.model_identifier(),
            "llm.gonka.chat_typed start"
        );
        self.usage.clear_response();
        let body_bytes = self.inner.build_typed_chat_body::<T>(messages)?;

        let response = self
            .signed_request("/chat/completions", &body_bytes, Some(&self.usage))
            .await?;

        let status = response.status();
        let text = crate::http::read_body(response).await?;

        if status == reqwest::StatusCode::BAD_REQUEST {
            return Err(crate::http::map_bad_request("gonka", &text));
        }

        if !status.is_success() {
            return Err(crate::http::api_failure("gonka", status, &text));
        }

        let content = self.reply_content(serde_json::from_str(&text)?)?;

        serde_json::from_str::<T>(&content).map_err(|e| LlmError::StructuredParse(e.to_string()))
    }
}
