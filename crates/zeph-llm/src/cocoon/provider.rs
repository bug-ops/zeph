// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! [`CocoonProvider`]: an OpenAI-compatible LLM backend routed through the Cocoon
//! confidential compute sidecar.
//!
//! Request bodies are constructed by an inner [`OpenAiProvider`] (the sidecar
//! accepts the standard `OpenAI` wire format), then forwarded via [`CocoonClient`]
//! to the localhost sidecar which handles RA-TLS, proxy selection, and TEE routing.

use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use tracing::Instrument as _;

use crate::cocoon::client::CocoonClient;
use crate::embed::truncate_for_embed;
use crate::error::LlmError;
use crate::openai::{OpenAiProvider, check_refusal_field};
use crate::provider::ResponseUsage;
use crate::provider::{ChatResponse, ChatStream, LlmProvider, Message, ToolDefinition};
use crate::sse::openai_sse_to_stream;
use crate::status::StatusSender;
use crate::usage::{EmbedMeter, EmbeddingUsage, UsageTracker};

// ── Wire types (local copies, same pattern as gonka/provider.rs) ─────────────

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

// ── CocoonProvider ────────────────────────────────────────────────────────────

/// LLM provider that routes requests through the Cocoon confidential compute network.
///
/// Request bodies are constructed by an inner [`OpenAiProvider`] (the Cocoon sidecar
/// accepts the OpenAI-compatible wire format). [`CocoonClient`] handles the HTTP
/// transport to the localhost sidecar. The sidecar manages RA-TLS attestation,
/// proxy selection, and TON payments transparently.
///
/// # Examples
///
/// ```no_run
/// use std::sync::Arc;
/// use std::time::Duration;
/// use zeph_llm::cocoon::{CocoonClient, CocoonProvider};
///
/// let client = Arc::new(CocoonClient::new(
///     "http://localhost:10000",
///     None,
///     Duration::from_secs(30),
/// ));
/// let provider = CocoonProvider::new("Qwen/Qwen3-0.6B", 4096, None, client);
/// ```
pub struct CocoonProvider {
    /// Used only for body construction and capability flags — never called directly.
    inner: OpenAiProvider,
    /// Shared HTTP transport to the Cocoon sidecar.
    client: Arc<CocoonClient>,
    /// Embedding model name, separate from the chat model stored in `inner`.
    embedding_model: Option<String>,
    /// Shared only with [`Self::sharing_usage_clone`]; a [`Clone`] starts an empty one.
    usage: Arc<UsageTracker>,
    embed_meter: Option<EmbedMeter>,
    /// Optional TUI status sender.
    pub(crate) status_tx: Option<StatusSender>,
    /// Name reported by [`LlmProvider::name`]. Defaults to `"cocoon"`; set the TOML-configured
    /// `name` via [`with_provider_name`](Self::with_provider_name) so that router reputation
    /// tracking and provider selection can distinguish between multiple configured Cocoon
    /// instances (#5892).
    provider_name: String,
}

impl std::fmt::Debug for CocoonProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CocoonProvider")
            .field("model", &self.inner.model_identifier())
            .field("embedding_model", &self.embedding_model)
            .field("provider_name", &self.provider_name)
            .finish_non_exhaustive()
    }
}

impl Clone for CocoonProvider {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            client: Arc::clone(&self.client),
            embedding_model: self.embedding_model.clone(),
            usage: Arc::default(),
            embed_meter: self.embed_meter.clone(),
            status_tx: self.status_tx.clone(),
            provider_name: self.provider_name.clone(),
        }
    }
}

impl CocoonProvider {
    /// Construct a new `CocoonProvider`.
    ///
    /// - `model` — chat model name for request bodies (e.g. `"Qwen/Qwen3-0.6B"`).
    /// - `max_tokens` — upper bound on completion tokens.
    /// - `embedding_model` — if `Some`, enables embedding via `/v1/embeddings`.
    /// - `client` — shared `CocoonClient` (also used by doctor/TUI commands).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::sync::Arc;
    /// use std::time::Duration;
    /// use zeph_llm::cocoon::{CocoonClient, CocoonProvider};
    ///
    /// let client = Arc::new(CocoonClient::new(
    ///     "http://localhost:10000", None, Duration::from_secs(30),
    /// ));
    /// let provider = CocoonProvider::new("Qwen/Qwen3-0.6B", 4096, None, client);
    /// ```
    #[must_use]
    pub fn new(
        model: impl Into<String>,
        max_tokens: u32,
        embedding_model: Option<String>,
        client: Arc<CocoonClient>,
    ) -> Self {
        let model = model.into();
        let inner = OpenAiProvider::new(crate::openai::OpenAiConfig {
            api_key: String::new(),
            base_url: String::new(),
            model,
            max_tokens,
            embedding_model: embedding_model.clone(),
            reasoning_effort: None,
            context_window: None,
            completion_tokens_param: None,
            vision: None,
        });
        Self {
            inner,
            client,
            embedding_model,
            usage: Arc::default(),
            embed_meter: None,
            status_tx: None,
            provider_name: "cocoon".to_owned(),
        }
    }

    /// Set the name reported by [`LlmProvider::name`].
    ///
    /// Populate this from the TOML-configured `name` field of the `[[llm.providers]]` entry
    /// so that router reputation tracking and generic embed-provider selection can
    /// distinguish between multiple configured Cocoon instances. Without this, every
    /// `CocoonProvider` reports the same literal `"cocoon"`, which corrupts per-provider
    /// availability tracking and embed routing when more than one Cocoon entry is configured.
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

    /// Set the TUI status sender; lifecycle events are forwarded to the TUI when set.
    pub fn set_status_tx(&mut self, tx: StatusSender) {
        self.status_tx = Some(tx);
    }

    /// Return a clone of this provider with generation parameter overrides applied.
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
            provider: "cocoon".into(),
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
            "cocoon API usage"
        );
    }
}

impl LlmProvider for CocoonProvider {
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

    fn last_response_usage(&self) -> Option<crate::provider::ResponseUsage> {
        self.usage.last()
    }

    fn last_ttft_ms(&self) -> Option<u64> {
        self.usage.last_ttft_ms()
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
        let span = tracing::info_span!("llm.cocoon.request", op = "chat");
        async {
            tracing::debug!(model = self.model_identifier());
            let _status = self
                .status_tx
                .as_ref()
                .map(|tx| tx.scope("Cocoon: sending request..."));
            let body = self.inner.debug_request_json(messages, &[], false);
            let body_bytes = serde_json::to_vec(&body)
                .map_err(|e| LlmError::Other(format!("body serialization: {e}")))?;

            let response = self
                .client
                .post(
                    "/v1/chat/completions",
                    &body_bytes,
                    self.status_tx.as_ref(),
                    Some(&self.usage),
                )
                .await?;
            let status = response.status();
            let text = crate::http::read_body(response).await?;

            if !status.is_success() {
                return Err(crate::http::api_failure("cocoon", status, &text));
            }

            self.reply_content(serde_json::from_str(&text)?)
        }
        .instrument(span)
        .await
    }

    async fn chat_stream(&self, messages: &[Message]) -> Result<ChatStream, LlmError> {
        let span = tracing::info_span!("llm.cocoon.request", op = "chat_stream");
        async {
            tracing::debug!(model = self.model_identifier());
            let _status = self
                .status_tx
                .as_ref()
                .map(|tx| tx.scope("Cocoon: streaming..."));
            let body = self.inner.debug_request_json(messages, &[], true);
            let body_bytes = serde_json::to_vec(&body)
                .map_err(|e| LlmError::Other(format!("body serialization: {e}")))?;

            let response = self
                .client
                .post(
                    "/v1/chat/completions",
                    &body_bytes,
                    self.status_tx.as_ref(),
                    Some(&self.usage),
                )
                .await?;
            let status = response.status();
            if !status.is_success() {
                let text = crate::http::read_body(response).await?;
                return Err(crate::http::api_failure("cocoon", status, &text));
            }
            Ok(openai_sse_to_stream(
                response,
                "cocoon",
                Some(Arc::clone(&self.usage)),
            ))
        }
        .instrument(span)
        .await
    }

    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        let span = tracing::info_span!("llm.cocoon.request", op = "embed");
        async {
            let model = self
                .embedding_model
                .as_deref()
                .ok_or(LlmError::EmbedUnsupported {
                    provider: "cocoon".into(),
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
                .client
                .post(
                    "/v1/embeddings",
                    &body_bytes,
                    self.status_tx.as_ref(),
                    Some(&self.usage),
                )
                .await?;
            let status = response.status();
            let body_text = crate::http::read_body(response).await?;

            if status == reqwest::StatusCode::NOT_FOUND {
                return Err(LlmError::EmbedUnsupported {
                    provider: "cocoon".into(),
                });
            }
            if !status.is_success() {
                return Err(crate::http::api_failure("cocoon", status, &body_text));
            }

            let resp: EmbeddingResponse = serde_json::from_str(&body_text)?;
            self.report_embed_usage(model, resp.usage, started);
            resp.data
                .into_iter()
                .next()
                .map(|d| d.embedding)
                .ok_or(LlmError::EmptyResponse {
                    provider: "cocoon".into(),
                })
        }
        .instrument(span)
        .await
    }

    async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, LlmError> {
        let span = tracing::info_span!(
            "llm.cocoon.request",
            op = "embed_batch",
            count = texts.len()
        );
        async {
            if texts.is_empty() {
                return Ok(Vec::new());
            }

            let model = self
                .embedding_model
                .as_deref()
                .ok_or(LlmError::EmbedUnsupported {
                    provider: "cocoon".into(),
                })?;

            let truncated: Vec<std::borrow::Cow<'_, str>> =
                texts.iter().map(|t| truncate_for_embed(t)).collect();
            let refs: Vec<&str> = truncated.iter().map(std::convert::AsRef::as_ref).collect();

            let body = EmbeddingBatchRequest { model, input: refs };
            let body_bytes = serde_json::to_vec(&body)
                .map_err(|e| LlmError::Other(format!("embed_batch body serialization: {e}")))?;

            let started = Instant::now();
            let response = self
                .client
                .post(
                    "/v1/embeddings",
                    &body_bytes,
                    self.status_tx.as_ref(),
                    Some(&self.usage),
                )
                .await?;
            let status = response.status();
            let body_text = crate::http::read_body(response).await?;

            if status == reqwest::StatusCode::NOT_FOUND {
                return Err(LlmError::EmbedUnsupported {
                    provider: "cocoon".into(),
                });
            }
            if !status.is_success() {
                return Err(crate::http::api_failure("cocoon", status, &body_text));
            }

            let resp: EmbeddingResponse = serde_json::from_str(&body_text)?;
            self.report_embed_usage(model, resp.usage, started);
            if resp.data.len() != texts.len() {
                return Err(LlmError::Other(format!(
                    "cocoon returned {} embeddings for {} inputs",
                    resp.data.len(),
                    texts.len()
                )));
            }

            let mut data = resp.data;
            data.sort_unstable_by_key(|d| d.index);
            Ok(data.into_iter().map(|d| d.embedding).collect())
        }
        .instrument(span)
        .await
    }

    async fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ChatResponse, LlmError> {
        let span = tracing::info_span!("llm.cocoon.request", op = "chat_with_tools");
        async {
            tracing::debug!(model = self.model_identifier());
            let body = serde_json::to_vec(&self.inner.debug_request_json(messages, tools, false))
                .map_err(|e| LlmError::Other(format!("body serialization: {e}")))?;

            let response = self
                .client
                .post(
                    "/v1/chat/completions",
                    &body,
                    self.status_tx.as_ref(),
                    Some(&self.usage),
                )
                .await?;
            let status = response.status();
            let text = crate::http::read_body(response).await?;

            if status == reqwest::StatusCode::BAD_REQUEST {
                return Err(crate::http::map_bad_request("cocoon", &text));
            }

            if !status.is_success() {
                return Err(crate::http::api_failure("cocoon", status, &text));
            }

            // The inner tracker is cleared first so a failed decode cannot re-bill an older
            // reply, and copied before the error returns: the reply is billed either way.
            self.inner.usage.clear_response();
            let result = self.inner.decode_tool_chat_response(&text, "cocoon");
            self.usage.record(self.inner.last_response_usage());
            result
        }
        .instrument(span)
        .await
    }

    async fn chat_typed<T>(&self, messages: &[Message]) -> Result<T, LlmError>
    where
        T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static,
        Self: Sized,
    {
        let span = tracing::info_span!("llm.cocoon.request", op = "chat_typed");
        async {
            tracing::debug!(model = self.model_identifier());
            let body_bytes = self.inner.build_typed_chat_body::<T>(messages)?;

            let response = self
                .client
                .post(
                    "/v1/chat/completions",
                    &body_bytes,
                    self.status_tx.as_ref(),
                    Some(&self.usage),
                )
                .await?;
            let status = response.status();
            let text = crate::http::read_body(response).await?;

            if status == reqwest::StatusCode::BAD_REQUEST {
                return Err(crate::http::map_bad_request("cocoon", &text));
            }

            if !status.is_success() {
                return Err(crate::http::api_failure("cocoon", status, &text));
            }

            let content = self.reply_content(serde_json::from_str(&text)?)?;

            serde_json::from_str::<T>(&content)
                .map_err(|e| LlmError::StructuredParse(e.to_string()))
        }
        .instrument(span)
        .await
    }
}
