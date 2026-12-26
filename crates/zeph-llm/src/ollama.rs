// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Ollama local model backend.
//!
//! [`OllamaProvider`] connects to a running Ollama server and exposes it as an
//! [`LlmProvider`]. Both chat completion and embedding generation are supported.
//! An optional separate vision model can be configured for image-bearing messages.
//!
//! # Configuration
//!
//! ```toml
//! [[llm.providers]]
//! name = "local"
//! type = "ollama"
//! base_url = "http://localhost:11434"
//! model = "llama3.2"
//! embedding_model = "nomic-embed-text"
//! ```
//!
//! # Examples
//!
//! ```rust,no_run
//! use zeph_llm::ollama::OllamaProvider;
//! use zeph_llm::provider::{LlmProvider, Message, Role};
//!
//! # async fn run() -> Result<(), zeph_llm::LlmError> {
//! let provider = OllamaProvider::new(
//!     "http://localhost:11434",
//!     "llama3.2".into(),
//!     "nomic-embed-text".into(),
//! );
//! let messages = vec![Message::from_legacy(Role::User, "Hello!")];
//! let response = provider.chat(&messages).await?;
//! println!("{response}");
//! # Ok(())
//! # }
//! ```

use ollama_rs::Ollama;

use crate::error::LlmError;
use base64::{Engine, engine::general_purpose::STANDARD};
use ollama_rs::generation::chat::ChatMessage;
use ollama_rs::generation::chat::request::ChatMessageRequest;
use ollama_rs::generation::embeddings::GenerateEmbeddingsResponse;
use ollama_rs::generation::embeddings::request::{EmbeddingsInput, GenerateEmbeddingsRequest};
use ollama_rs::generation::images::Image as OllamaImage;
use ollama_rs::generation::tools::{
    ToolCall, ToolCallFunction, ToolFunctionInfo, ToolInfo, ToolType,
};
use ollama_rs::models::ModelOptions;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_stream::StreamExt;

use crate::provider::ResponseUsage;
use crate::provider::{
    AgentVisible, ChatExtras, ChatResponse, ChatStream, GenerationOverrides, LlmProvider, Message,
    MessagePart, Role, ToolDefinition, ToolUseRequest,
};
use crate::retry::send_with_retry;
use crate::usage::UsageTracker;
use zeph_common::http::EnvProxyOnly as _;

/// Maximum number of retry attempts on HTTP 429/503, matching the `MAX_RETRIES` used by the
/// Claude/OpenAI/Gemini backends' `send_with_retry` (#6491).
const MAX_RETRIES: u32 = 3;

/// Serialize a chat request to a JSON body with the `stream` flag forced to `stream`.
///
/// `ChatMessageRequest::stream` is `pub(crate)` inside `ollama-rs` — only its own
/// `send_chat_messages`/`send_chat_messages_stream` methods can set it, since those are the
/// only sanctioned way to send a request. This module posts requests directly via `reqwest`
/// instead (see [`OllamaProvider::send_chat_request`]), so `ChatMessageRequest`/
/// `ChatMessageResponse` are reused only for (de)serialization shape, and the one field this
/// crate cannot set directly is patched into the serialized value here.
fn chat_request_body(
    request: &ChatMessageRequest,
    stream: bool,
) -> Result<serde_json::Value, LlmError> {
    let mut body = serde_json::to_value(request).map_err(LlmError::Json)?;
    if let Some(obj) = body.as_object_mut() {
        obj.insert("stream".to_owned(), serde_json::Value::Bool(stream));
    }
    Ok(body)
}

/// Build the `reqwest` HTTP client for the `chat`/`chat_stream`/`chat_with_tools` request
/// path and for the client handed to `ollama-rs`, with a 600-second hard backstop timeout and a
/// 30-second connect timeout.
///
/// `ollama-rs` and the workspace share one `reqwest` major version. The request path builds
/// its own client so it can reuse `retry::send_with_retry` verbatim instead of going through
/// `ollama-rs`'s `send_chat_messages`/`send_chat_messages_stream`, which discard the HTTP status
/// code on non-2xx responses and so cannot support real 429/503 + `Retry-After` retry parity
/// with the Claude/OpenAI/Gemini backends (#6491).
#[expect(
    clippy::expect_used,
    reason = "the builder takes only constant settings, so it fails only when TLS cannot initialize at all"
)]
fn ollama_http_client() -> crate::http::LlmHttp {
    const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(10);
    let client = reqwest::Client::builder()
        .env_proxies_only()
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("zeph/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("Ollama HTTP client construction must not fail");
    crate::http::LlmHttp::new(client, REQUEST_TIMEOUT)
}

/// Log `error_context` for a transport-level [`LlmError::Http`] and pass it through unchanged.
///
/// The typed `reqwest::Error` (source chain, `is_timeout()`, `is_connect()`) must survive for the
/// router fallback and retry classification, so the Ollama-specific context goes to the log
/// instead of being flattened into a string (#7131). Every other variant
/// ([`LlmError::RateLimited`]/[`LlmError::Unavailable`] after `send_with_retry` exhausted its
/// retries) is already self-descriptive and is passed through as well.
fn wrap_transport_error(err: LlmError, error_context: &str) -> LlmError {
    if let LlmError::Http(e) = &err {
        tracing::warn!(error_context, error = %e, "Ollama transport failure");
    }
    err
}

/// Parse an Ollama `/api/chat` streaming response body (NDJSON — one `ChatMessageResponse`
/// object per line) into a [`ChatStream`].
///
/// Buffers raw *bytes* across chunk boundaries rather than decoding each chunk to UTF-8 in
/// isolation: a chunk boundary can land in the middle of a multi-byte UTF-8 character or
/// mid-line, since TCP reads don't respect either boundary. Decoding per-chunk (as the
/// initial version of this function did) would silently drop the entire straddling chunk
/// when `str::from_utf8` failed on it — a real data-loss bug, not just a theoretical one,
/// inherited in spirit from `ollama-rs`'s own internal streaming implementation but now
/// freshly-written code with a straightforward fix: only decode once a complete line (up to
/// a `\n` byte) has been assembled.
fn ollama_ndjson_stream<S>(byte_stream: S) -> ChatStream
where
    S: tokio_stream::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    let mapped = async_stream::stream! {
        let mut buffer: Vec<u8> = Vec::new();
        tokio::pin!(byte_stream);
        while let Some(chunk_result) = byte_stream.next().await {
            match chunk_result {
                Ok(chunk) => {
                    buffer.extend_from_slice(&chunk);
                    while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = buffer.drain(..=pos).collect();
                        let line = String::from_utf8_lossy(&line_bytes);
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<ollama_rs::generation::chat::ChatMessageResponse>(trimmed) {
                            Ok(resp) => yield Ok(crate::provider::StreamChunk::Content(resp.message.content)),
                            Err(e) => tracing::warn!("failed to deserialize Ollama stream line: {e}"),
                        }
                    }
                }
                Err(e) => {
                    yield Err(LlmError::Http(e));
                    break;
                }
            }
        }
        let tail = String::from_utf8_lossy(&buffer);
        let trimmed_tail = tail.trim();
        if !trimmed_tail.is_empty()
            && let Ok(resp) = serde_json::from_str::<ollama_rs::generation::chat::ChatMessageResponse>(trimmed_tail)
        {
            yield Ok(crate::provider::StreamChunk::Content(resp.message.content));
        }
    };

    Box::pin(mapped)
}

/// Body of `GET /api/tags` (the `ollama-rs` counterpart is private).
#[derive(serde::Deserialize)]
struct TagsResponse {
    models: Vec<ollama_rs::models::LocalModel>,
}

/// Metadata returned by `/api/show` for the configured chat model.
#[derive(Debug)]
pub struct ModelInfo {
    /// Context window size in tokens, if reported by the server.
    pub context_length: Option<usize>,
    /// Capability tags reported by the server (e.g. `"completion"`, `"vision"`, `"tools"`).
    ///
    /// Empty when the server predates the `capabilities` field or the request failed.
    pub capabilities: Vec<String>,
}

impl ModelInfo {
    /// Whether the server-reported capabilities include `"vision"`.
    #[must_use]
    pub fn supports_vision(&self) -> bool {
        self.capabilities.iter().any(|c| c == "vision")
    }
}

/// [`LlmProvider`] backend backed by a local Ollama server.
///
/// Construct with [`OllamaProvider::new`] and optionally chain builder methods:
/// - [`with_vision_model`](Self::with_vision_model) — a separate model for image-bearing turns
/// - [`with_generation_overrides`](Self::with_generation_overrides) — temperature, top-p, top-k
/// - [`set_context_window`](Self::set_context_window) — pre-set the context window size
///
/// Call [`fetch_model_info`](Self::fetch_model_info) after construction to auto-populate
/// the context window from the server.
#[derive(Debug, Clone)]
pub struct OllamaProvider {
    client: Ollama,
    /// Dedicated `reqwest` (workspace version) client for the `chat`/`chat_stream`/
    /// `chat_with_tools` request path — see [`ollama_http_client`] for why this is a
    /// separate client from `client`'s internal one (#6491).
    http_client: crate::http::LlmHttp,
    model: String,
    embedding_model: String,
    context_window_size: Option<usize>,
    vision_model: Option<String>,
    /// Whether the configured chat `model` itself has been confirmed vision-capable via
    /// `/api/show` (see [`set_vision_capable`](Self::set_vision_capable)). Defaults to `false`
    /// — vision support is never assumed, only confirmed, so an unqueried or unreachable
    /// server fails safe to "no vision" rather than silently attaching images the model
    /// cannot process (#6377).
    vision_capable: bool,
    generation_overrides: Option<GenerationOverrides>,
    usage: UsageTracker,
    /// Name reported by [`LlmProvider::name`]. Defaults to `"ollama"`; set the TOML-configured
    /// `name` via [`with_provider_name`](Self::with_provider_name) so that router reputation
    /// tracking and provider selection can distinguish between multiple configured Ollama
    /// instances (#5859).
    provider_name: String,
    /// Set once the server rejected a logprobs request; shared by clones, later calls omit it.
    logprobs_rejected: Arc<AtomicBool>,
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "apply_generation_overrides narrows a value whose domain-specific range is bounded at this conversion site"
)]
fn apply_generation_overrides(
    request: ChatMessageRequest,
    overrides: &GenerationOverrides,
) -> ChatMessageRequest {
    let mut opts = ModelOptions::default();
    if let Some(n) = overrides.max_tokens {
        opts = opts.num_predict(i32::try_from(n.get()).unwrap_or(i32::MAX));
    }
    if let Some(t) = overrides.temperature {
        tracing::debug!(temperature = t, "applying generation override: temperature");
        opts = opts.temperature(t as f32);
    }
    if let Some(tp) = overrides.top_p {
        tracing::debug!(top_p = tp, "applying generation override: top_p");
        opts = opts.top_p(tp as f32);
    }
    if let Some(tk) = overrides.top_k {
        tracing::debug!(top_k = tk, "applying generation override: top_k");
        opts = opts.top_k(tk as u32);
    }
    // frequency_penalty and presence_penalty are not supported by ollama-rs ModelOptions.
    request.options(opts)
}

impl OllamaProvider {
    /// Create a new provider targeting the given Ollama server URL.
    ///
    /// `base_url` may include a port (e.g. `"http://localhost:11434"`).
    /// `embedding_model` is used for [`LlmProvider::embed`] calls; it may be the same
    /// as `model` if the chat model also supports embeddings.
    #[must_use]
    pub fn new(base_url: &str, model: String, embedding_model: String) -> Self {
        let (host, port) = parse_host_port(base_url);
        Self {
            client: Ollama::builder()
                .host(host)
                .port(port)
                .reqwest_client(reqwest::Client::clone(&ollama_http_client()))
                .build(),
            http_client: ollama_http_client(),
            model,
            embedding_model,
            context_window_size: None,
            vision_model: None,
            vision_capable: false,
            generation_overrides: None,
            usage: UsageTracker::default(),
            provider_name: "ollama".to_owned(),
            logprobs_rejected: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Set the name reported by [`LlmProvider::name`].
    ///
    /// Populate this from the TOML-configured `name` field of the `[[llm.providers]]` entry
    /// so that router reputation tracking and generic embed-provider selection can
    /// distinguish between multiple configured Ollama instances. Without this, every
    /// `OllamaProvider` reports the same literal `"ollama"`, which corrupts per-provider
    /// availability tracking and embed routing when more than one Ollama entry is configured.
    #[must_use]
    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.provider_name = name.into();
        self
    }

    /// Override generation parameters (temperature, top-p, top-k) for this provider.
    ///
    /// Note: `frequency_penalty` and `presence_penalty` are not supported by Ollama
    /// and will be silently ignored.
    #[must_use]
    pub fn with_generation_overrides(mut self, overrides: GenerationOverrides) -> Self {
        self.generation_overrides = Some(overrides.merged_over(self.generation_overrides.take()));
        self
    }

    /// Configure a separate Ollama model to use when the input contains images.
    ///
    /// When vision input is detected, the provider sends the request to this model
    /// instead of the default chat model.
    #[must_use]
    pub fn with_vision_model(mut self, model: String) -> Self {
        self.vision_model = Some(model);
        self
    }

    /// Set context window size (typically from /api/show response).
    pub fn set_context_window(&mut self, size: usize) {
        self.context_window_size = Some(size);
    }

    /// Record whether the configured chat `model` was confirmed vision-capable
    /// (typically from the `capabilities` field of an `/api/show` response, see
    /// [`fetch_model_info`](Self::fetch_model_info) and [`ModelInfo::supports_vision`]).
    pub fn set_vision_capable(&mut self, capable: bool) {
        self.vision_capable = capable;
    }

    /// Query Ollama /api/show for model metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    #[tracing::instrument(name = "llm.ollama.fetch_model_info", skip_all)]
    pub async fn fetch_model_info(&self) -> Result<ModelInfo, LlmError> {
        let info: ollama_rs::models::ModelInfo = self
            .post_json(
                "api/show",
                &serde_json::json!({ "name": self.model }),
                "Ollama model info request",
            )
            .await?;

        // Try model_info map first (newer ollama versions)
        let ctx = info
            .model_info
            .iter()
            .find_map(|(k, v)| {
                if k.ends_with(".context_length") {
                    v.as_u64().and_then(|n| usize::try_from(n).ok())
                } else {
                    None
                }
            })
            .or_else(|| parse_num_ctx(&info.parameters));

        Ok(ModelInfo {
            context_length: ctx,
            capabilities: info.capabilities,
        })
    }

    /// Check if Ollama is reachable.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection to Ollama fails.
    #[tracing::instrument(name = "llm.ollama.health_check", skip_all)]
    pub async fn health_check(&self) -> Result<(), LlmError> {
        self.client
            .list_local_models()
            .await
            .map_err(|_| LlmError::Unavailable)?;
        Ok(())
    }

    /// The slug [`Self::list_models_remote`] caches this server's models under.
    pub(crate) fn cache_slug(&self) -> String {
        cache_slug_for(self.client.url_str())
    }

    /// Fetch the list of locally available models from Ollama and cache them on disk.
    ///
    /// On error the existing cache is preserved and the error is returned.
    ///
    /// # Errors
    ///
    /// Returns an error if the Ollama API request fails.
    #[tracing::instrument(name = "llm.ollama.list_models_remote", skip_all)]
    pub async fn list_models_remote(
        &self,
    ) -> Result<Vec<crate::model_cache::RemoteModelInfo>, LlmError> {
        let tags: TagsResponse = self
            .get_json("api/tags", "Ollama model list request")
            .await?;

        let models: Vec<crate::model_cache::RemoteModelInfo> = tags
            .models
            .into_iter()
            .map(|m| crate::model_cache::RemoteModelInfo {
                id: m.name.clone(),
                display_name: m.name,
                context_window: None,
                created_at: None,
            })
            .collect();

        let cache = crate::model_cache::ModelCache::for_slug(&self.cache_slug());
        cache.save(&models).await?;
        Ok(models)
    }

    /// Send a minimal chat request to force Ollama to load the model into memory.
    ///
    /// # Errors
    ///
    /// Returns an error if the warmup request fails.
    #[tracing::instrument(name = "llm.ollama.warmup", skip_all)]
    pub async fn warmup(&self) -> Result<(), LlmError> {
        let request =
            ChatMessageRequest::new(self.model.clone(), vec![ChatMessage::user("hi".to_owned())]);
        self.send_chat_request(&request, "Ollama warmup request", false)
            .await?;
        Ok(())
    }

    /// POST `body` to `{base_url}{path}` and decode a 2xx JSON response.
    ///
    /// Auxiliary endpoints (`/api/show`, `/api/embed`) pass no usage tracker to `send_with_retry`:
    /// its per-response usage belongs to the chat path. Non-2xx bodies map through
    /// [`Self::decode_aux_response`].
    async fn post_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &'static str,
        body: &(impl serde::Serialize + Sync),
        error_context: &str,
    ) -> Result<T, LlmError> {
        let url = format!("{}{path}", self.client.url_str());
        let response = send_with_retry(
            self.name(),
            MAX_RETRIES,
            self.http_client.request_timeout(),
            None,
            None,
            || self.http_client.post(&url).json(body).send(),
        )
        .await
        .map_err(|e| wrap_transport_error(e, error_context))?;
        self.decode_aux_response(response).await
    }

    /// GET `{base_url}{path}` and decode a 2xx JSON response; see [`Self::post_json`].
    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &'static str,
        error_context: &str,
    ) -> Result<T, LlmError> {
        let url = format!("{}{path}", self.client.url_str());
        let response = send_with_retry(
            self.name(),
            MAX_RETRIES,
            self.http_client.request_timeout(),
            None,
            None,
            || self.http_client.get(&url).send(),
        )
        .await
        .map_err(|e| wrap_transport_error(e, error_context))?;
        self.decode_aux_response(response).await
    }

    /// Read a capped body and map a non-2xx status through the sanitizing error path shared with
    /// `/api/chat`, otherwise decode it as JSON.
    async fn decode_aux_response<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, LlmError> {
        let status = response.status();
        let text = crate::http::read_body(response).await?;
        if !status.is_success() {
            return Err(crate::http::api_failure(self.name(), status, &text));
        }
        serde_json::from_str(&text).map_err(LlmError::Json)
    }

    /// POST a non-streaming chat request directly to `{base_url}/api/chat`, retrying on
    /// HTTP 429/503 via [`send_with_retry`] — the same helper Claude/OpenAI/Gemini use — for
    /// direct retry parity with those backends (#6491), with [`send_with_transport_retry`]
    /// layered underneath to also cover transient transport-level failures (timeout,
    /// connection reset) that never reach `send_with_retry`'s status inspection. See
    /// [`ollama_http_client`] for why this bypasses `ollama-rs`'s own `send_chat_messages`.
    ///
    /// `error_context` is prefixed to transport-failure messages to distinguish the calling
    /// method (`chat` vs `chat_with_tools`). Non-2xx responses map through
    /// [`crate::http::map_error_response`] (typed status, sanitized body).
    async fn send_chat_request(
        &self,
        request: &ChatMessageRequest,
        error_context: &str,
        want_logprobs: bool,
    ) -> Result<ollama_rs::generation::chat::ChatMessageResponse, LlmError> {
        let url = format!("{}api/chat", self.client.url_str());
        let mut body = chat_request_body(request, false)?;
        let logprobs = want_logprobs && !self.logprobs_rejected.load(Ordering::Relaxed);
        if logprobs && let Some(object) = body.as_object_mut() {
            object.insert("logprobs".to_owned(), serde_json::Value::Bool(true));
        }

        let (mut status, mut text) = self.post_chat(&url, &body, error_context).await?;
        if logprobs
            && status == reqwest::StatusCode::BAD_REQUEST
            && !crate::error::body_is_context_length_error(&text)
        {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("logprobs");
            }
            (status, text) = self.post_chat(&url, &body, error_context).await?;
            if status.is_success() && !self.logprobs_rejected.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    provider = %self.provider_name,
                    "server rejected logprobs; CoE intra-entropy disabled for this provider"
                );
            }
        }
        if !status.is_success() {
            crate::http::log_api_error_body(self.name(), status, &text);
            return Err(crate::http::map_error_response(status, &text, self.name()));
        }

        serde_json::from_str(&text).map_err(LlmError::Json)
    }

    async fn post_chat(
        &self,
        url: &str,
        body: &serde_json::Value,
        error_context: &str,
    ) -> Result<(reqwest::StatusCode, String), LlmError> {
        let response = send_with_retry(
            self.name(),
            MAX_RETRIES,
            self.http_client.request_timeout(),
            None,
            Some(&self.usage),
            || self.http_client.post(url).json(body).send(),
        )
        .await
        .map_err(|e| wrap_transport_error(e, error_context))?;
        let status = response.status();
        let text = crate::http::read_body(response).await?;
        Ok((status, text))
    }

    /// Non-streaming chat returning the text and, when requested and reported, the mean
    /// negative log-probability of the generated tokens.
    async fn chat_inner(
        &self,
        messages: &[Message],
        want_logprobs: bool,
    ) -> Result<(String, Option<f64>), LlmError> {
        let visible = AgentVisible::new(messages);
        let has_images = visible
            .iter()
            .any(|m| m.parts.iter().any(|p| matches!(p, MessagePart::Image(_))));
        let model = if has_images {
            self.vision_model.as_deref().unwrap_or(&self.model)
        } else {
            &self.model
        };
        let ollama_messages: Vec<ChatMessage> = visible.iter().map(convert_message).collect();

        let mut request = ChatMessageRequest::new(model.to_owned(), ollama_messages);
        if let Some(ref ov) = self.generation_overrides {
            request = apply_generation_overrides(request, ov);
        }

        self.usage.clear_response();
        let response = self
            .send_chat_request(&request, "Ollama chat request", want_logprobs)
            .await?;

        if let Some(ref fd) = response.final_data {
            self.usage.record(Some(ResponseUsage {
                input: fd.prompt_eval_count,
                output: fd.eval_count,
                ..ResponseUsage::default()
            }));
        }

        let entropy = response
            .logprobs
            .as_ref()
            .and_then(|lps| crate::provider::mean_negative_logprob(lps.iter().map(|l| l.logprob)));
        Ok((response.message.content, entropy))
    }

    /// Tool-aware chat returning the response and, when requested and reported, the mean
    /// negative log-probability of the generated tokens.
    async fn chat_with_tools_inner(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        want_logprobs: bool,
    ) -> Result<(ChatResponse, Option<f64>), LlmError> {
        let ollama_tools: Vec<ToolInfo> = tools
            .iter()
            .map(|t| ToolInfo {
                tool_type: ToolType::Function,
                function: ToolFunctionInfo {
                    name: t.name.to_string(),
                    description: t.description.clone(),
                    parameters: serde_json::from_value(t.parameters.clone()).unwrap_or_default(),
                },
            })
            .collect();

        let ollama_messages: Vec<ChatMessage> = AgentVisible::new(messages)
            .iter()
            .flat_map(convert_message_structured)
            .collect();

        let mut request =
            ChatMessageRequest::new(self.model.clone(), ollama_messages).tools(ollama_tools);
        if let Some(ref ov) = self.generation_overrides {
            request = apply_generation_overrides(request, ov);
        }

        self.usage.clear_response();
        let response = self
            .send_chat_request(&request, "Ollama chat_with_tools request", want_logprobs)
            .await?;

        if let Some(ref fd) = response.final_data {
            self.usage.record(Some(ResponseUsage {
                input: fd.prompt_eval_count,
                output: fd.eval_count,
                ..ResponseUsage::default()
            }));
        }

        let entropy = response
            .logprobs
            .as_ref()
            .and_then(|lps| crate::provider::mean_negative_logprob(lps.iter().map(|l| l.logprob)));

        if response.message.tool_calls.is_empty() {
            return Ok((ChatResponse::text(response.message.content), entropy));
        }

        let tool_calls: Vec<ToolUseRequest> = response
            .message
            .tool_calls
            .into_iter()
            .enumerate()
            .map(|(i, tc)| ToolUseRequest {
                id: format!("call_{i}").into(),
                name: tc.function.name.into(),
                input: tc.function.arguments,
            })
            .collect();

        let text = if response.message.content.is_empty() {
            None
        } else {
            Some(response.message.content)
        };

        Ok((ChatResponse::tool_use(text, tool_calls), entropy))
    }
}

impl OllamaProvider {
    pub(crate) fn take_superseded_usage(&self) -> Vec<ResponseUsage> {
        self.usage.take_superseded()
    }
}

impl LlmProvider for OllamaProvider {
    fn supersede_response_usage(&self) {
        self.usage.supersede();
    }

    fn context_window(&self) -> Option<usize> {
        self.context_window_size
    }

    /// Ollama models vary widely in vision support (e.g. `llava`/`qwen2.5vl` vs. text-only
    /// `qwen3:8b`) — unlike Claude/OpenAI/Gemini, there is no single API-wide guarantee.
    /// Reports `true` only when an explicit [`vision_model`](Self::with_vision_model) is
    /// configured (images route to that model, trusted by the operator to support them), or
    /// when the main chat `model` was confirmed vision-capable via
    /// [`fetch_model_info`](Self::fetch_model_info) + [`set_vision_capable`](Self::set_vision_capable).
    /// Fails safe to `false` — an unqueried or unreachable server never assumes vision support
    /// (#6377).
    fn supports_vision(&self) -> bool {
        self.vision_model.is_some() || self.vision_capable
    }

    fn supports_tool_use(&self) -> bool {
        true
    }

    #[tracing::instrument(
        name = "llm.chat",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier())
    )]
    async fn chat(&self, messages: &[Message]) -> Result<String, LlmError> {
        Ok(self.chat_inner(messages, false).await?.0)
    }

    async fn chat_with_extras(
        &self,
        messages: &[Message],
    ) -> Result<(String, ChatExtras), LlmError> {
        let (text, entropy) = self.chat_inner(messages, true).await?;
        Ok((text, ChatExtras { entropy }))
    }

    #[tracing::instrument(
        name = "llm.chat_stream",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier())
    )]
    async fn chat_stream(&self, messages: &[Message]) -> Result<ChatStream, LlmError> {
        self.usage.clear_response();
        let visible = AgentVisible::new(messages);
        let has_images = visible
            .iter()
            .any(|m| m.parts.iter().any(|p| matches!(p, MessagePart::Image(_))));
        let model = if has_images {
            self.vision_model.as_deref().unwrap_or(&self.model)
        } else {
            &self.model
        };
        let ollama_messages: Vec<ChatMessage> = visible.iter().map(convert_message).collect();
        let mut request = ChatMessageRequest::new(model.to_owned(), ollama_messages);
        if let Some(ref ov) = self.generation_overrides {
            request = apply_generation_overrides(request, ov);
        }

        // Posted directly via `reqwest` rather than `ollama-rs`'s `send_chat_messages_stream`
        // so the initial request can retry on HTTP 429/503 via `send_with_retry` (#6491) —
        // see `send_chat_request`'s doc comment for why. The streamed body itself (NDJSON,
        // one `ChatMessageResponse` per line) is parsed manually below, mirroring what
        // `ollama-rs` does internally for `ChatMessageResponseStream`.
        let url = format!("{}api/chat", self.client.url_str());
        let body = chat_request_body(&request, true)?;

        let response = send_with_retry(
            self.name(),
            MAX_RETRIES,
            self.http_client.request_timeout(),
            None,
            Some(&self.usage),
            || self.http_client.post(&url).json(&body).send(),
        )
        .await
        .map_err(|e| wrap_transport_error(e, "Ollama streaming request"))?;

        let status = response.status();
        if !status.is_success() {
            let text = crate::http::read_body(response).await?;
            crate::http::log_api_error_body(self.name(), status, &text);
            return Err(crate::http::map_error_response(status, &text, self.name()));
        }

        Ok(ollama_ndjson_stream(response.bytes_stream()))
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn debug_request_json(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        _stream: bool,
    ) -> serde_json::Value {
        if !tools.is_empty() {
            let ollama_tools: Vec<ToolInfo> = tools
                .iter()
                .map(|t| ToolInfo {
                    tool_type: ToolType::Function,
                    function: ToolFunctionInfo {
                        name: t.name.to_string(),
                        description: t.description.clone(),
                        parameters: serde_json::from_value(t.parameters.clone())
                            .unwrap_or_default(),
                    },
                })
                .collect();
            let ollama_messages: Vec<ChatMessage> = AgentVisible::new(messages)
                .iter()
                .flat_map(convert_message_structured)
                .collect();
            let mut request =
                ChatMessageRequest::new(self.model.clone(), ollama_messages).tools(ollama_tools);
            if let Some(ref ov) = self.generation_overrides {
                request = apply_generation_overrides(request, ov);
            }
            return serde_json::to_value(&request)
                .unwrap_or_else(|e| serde_json::json!({ "serialization_error": e.to_string() }));
        }

        let visible = AgentVisible::new(messages);
        let has_images = visible
            .iter()
            .any(|m| m.parts.iter().any(|p| matches!(p, MessagePart::Image(_))));
        let model = if has_images {
            self.vision_model.as_deref().unwrap_or(&self.model)
        } else {
            &self.model
        };
        let ollama_messages: Vec<ChatMessage> = visible.iter().map(convert_message).collect();
        let mut request = ChatMessageRequest::new(model.to_owned(), ollama_messages);
        if let Some(ref ov) = self.generation_overrides {
            request = apply_generation_overrides(request, ov);
        }
        serde_json::to_value(&request)
            .unwrap_or_else(|e| serde_json::json!({ "serialization_error": e.to_string() }))
    }

    #[tracing::instrument(
        name = "llm.chat_with_tools",
        skip_all,
        fields(model = self.model_identifier())
    )]
    async fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ChatResponse, LlmError> {
        Ok(self.chat_with_tools_inner(messages, tools, false).await?.0)
    }

    #[tracing::instrument(
        name = "llm.chat_with_tools",
        skip_all,
        fields(model = self.model_identifier())
    )]
    async fn chat_with_tools_extras(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<(ChatResponse, ChatExtras), LlmError> {
        let (response, entropy) = self.chat_with_tools_inner(messages, tools, true).await?;
        Ok((response, ChatExtras { entropy }))
    }

    #[tracing::instrument(
        name = "llm.embed",
        skip_all,
        fields(provider = self.name(), model = self.embedding_model)
    )]
    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        use crate::embed::truncate_for_embed;

        let text = truncate_for_embed(text);
        let request = GenerateEmbeddingsRequest::new(
            self.embedding_model.clone(),
            EmbeddingsInput::from(text.as_ref()),
        );

        let response: GenerateEmbeddingsResponse = self
            .post_json("api/embed", &request, "Ollama embedding request")
            .await?;

        response
            .embeddings
            .into_iter()
            .next()
            .ok_or(LlmError::EmptyResponse {
                provider: "ollama".into(),
            })
    }

    #[tracing::instrument(
        name = "llm.embed_batch",
        skip_all,
        fields(provider = self.name(), model = self.embedding_model)
    )]
    async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, LlmError> {
        use crate::embed::truncate_for_embed;

        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let truncated: Vec<String> = texts
            .iter()
            .map(|t| truncate_for_embed(t).into_owned())
            .collect();

        let request = GenerateEmbeddingsRequest::new(
            self.embedding_model.clone(),
            EmbeddingsInput::from(truncated),
        );

        let response: GenerateEmbeddingsResponse = self
            .post_json("api/embed", &request, "Ollama batch embedding request")
            .await?;

        if response.embeddings.len() != texts.len() {
            return Err(LlmError::Other(format!(
                "Ollama returned {} embeddings for {} inputs",
                response.embeddings.len(),
                texts.len()
            )));
        }

        Ok(response.embeddings)
    }

    fn supports_embeddings(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        &self.provider_name
    }

    fn model_identifier(&self) -> &str {
        &self.model
    }

    fn last_response_usage(&self) -> Option<crate::provider::ResponseUsage> {
        self.usage.last()
    }

    fn last_ttft_ms(&self) -> Option<u64> {
        self.usage.last_ttft_ms()
    }
}

/// Convert a message for tool-aware requests.
///
/// A user message with k `ToolResult` parts becomes k `tool` messages in part order (images
/// attach to the first, runtime notes follow). An assistant message with `ToolUse` parts becomes
/// one message whose `tool_calls` carry the calls in order, so the model sees structured calls
/// instead of a flattened `[tool_use: ..]` marker.
fn convert_message_structured(msg: &Message) -> Vec<ChatMessage> {
    let mut results = msg.parts.iter().filter_map(|p| match p {
        MessagePart::ToolResult { content, .. } => Some(content.as_str()),
        _ => None,
    });
    if let Some(first) = results.next() {
        let mut first_message = ChatMessage::tool(first.to_owned());
        // Sibling Image parts (e.g. from MCP media passthrough) must not be dropped.
        let images = extract_images(msg);
        if !images.is_empty() {
            first_message = first_message.with_images(images);
        }
        let mut out = vec![first_message];
        out.extend(results.map(|c| ChatMessage::tool(c.to_owned())));
        out.extend(msg.parts.iter().filter_map(|p| match p {
            MessagePart::RuntimeNote { text } => Some(ChatMessage::user(text.clone())),
            _ => None,
        }));
        return out;
    }
    if msg.role == Role::Assistant
        && msg
            .parts
            .iter()
            .any(|p| matches!(p, MessagePart::ToolUse { .. }))
    {
        return vec![convert_assistant_tool_use(msg)];
    }
    vec![convert_message(msg)]
}

fn convert_assistant_tool_use(msg: &Message) -> ChatMessage {
    let join = |pieces: Vec<&str>| pieces.join("\n");
    let text = join(
        msg.parts
            .iter()
            .filter_map(|p| match p {
                MessagePart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect(),
    );
    let thinking = join(
        msg.parts
            .iter()
            .filter_map(|p| match p {
                MessagePart::ThinkingBlock { thinking, .. } => Some(thinking.as_str()),
                _ => None,
            })
            .collect(),
    );
    let mut chat = ChatMessage::assistant(text);
    chat.tool_calls = msg
        .parts
        .iter()
        .filter_map(|p| match p {
            MessagePart::ToolUse { name, input, .. } => Some(ToolCall {
                id: None,
                function: ToolCallFunction {
                    index: None,
                    name: name.clone(),
                    arguments: input.clone(),
                },
            }),
            _ => None,
        })
        .collect();
    if !thinking.is_empty() {
        chat.thinking = Some(thinking);
    }
    chat
}

/// Collect all `MessagePart::Image` siblings from a message, base64-encoded for `ollama-rs`.
fn extract_images(msg: &Message) -> Vec<OllamaImage> {
    msg.parts
        .iter()
        .filter_map(|p| match p {
            MessagePart::Image(img) => Some(OllamaImage::from_base64(STANDARD.encode(&img.data))),
            _ => None,
        })
        .collect()
}

fn convert_message(msg: &Message) -> ChatMessage {
    let images = extract_images(msg);

    let text = msg.to_request_text().into_owned();

    match msg.role {
        Role::System => ChatMessage::system(text),
        Role::Assistant => ChatMessage::assistant(text),
        Role::User => {
            if images.is_empty() {
                ChatMessage::user(text)
            } else {
                ChatMessage::user(text).with_images(images)
            }
        }
    }
}

fn parse_num_ctx(parameters: &str) -> Option<usize> {
    for line in parameters.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("num_ctx")
            && let Ok(val) = rest.trim().parse::<usize>()
        {
            return Some(val);
        }
    }
    None
}

/// Model cache slug of the Ollama server at `base_url`: its host and port.
pub(crate) fn cache_slug_for(base_url: &str) -> String {
    let (host, port) = parse_host_port(base_url);
    let host = host
        .trim_prefix("https://")
        .trim_prefix("http://")
        .replace(['.', '-', ':'], "_");
    format!("ollama_{host}_{port}")
}

fn parse_host_port(base_url: &str) -> (String, u16) {
    // Only use the URL parser for strings that start with a proper scheme
    let has_scheme = base_url.starts_with("http://") || base_url.starts_with("https://");
    if has_scheme && let Ok(parsed) = url::Url::parse(base_url) {
        let port = parsed.port().unwrap_or(11434);
        let scheme = parsed.scheme();
        let host_part = match parsed.host() {
            Some(url::Host::Ipv6(addr)) => format!("[{addr}]"),
            _ => parsed.host_str().unwrap_or("localhost").to_string(),
        };
        return (format!("{scheme}://{host_part}"), port);
    }
    // Fallback for bare "host:port" strings that have no scheme (e.g. "localhost:11434").
    // url::Url::parse() treats the part before the first ':' as a scheme in that case,
    // so the scheme-gated branch above is intentionally skipped for such inputs.
    let trimmed = base_url.trim_end_matches('/');
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        return (host.to_string(), port);
    }
    (trimmed.to_string(), 11434)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ImageData;
    use crate::provider::MessageMetadata;
    use std::assert_matches;

    fn ollama_chat_model() -> String {
        std::env::var("OLLAMA_CHAT_MODEL").unwrap_or_else(|_| "qwen3:8b".into())
    }

    fn ollama_embed_model() -> String {
        std::env::var("OLLAMA_EMBED_MODEL").unwrap_or_else(|_| "qwen3-embedding".into())
    }

    // --- #4729: Ollama HTTP client smoke test ---

    #[test]
    fn ollama_http_client_builds_without_panicking() {
        // Verify that constructing the timeout-configured reqwest client does not panic.
        let _client = ollama_http_client();
    }

    #[test]
    fn context_length_error_keywords_are_detected() {
        // Verify the helper used at each chat/stream/tools call site works for Ollama error strings.
        assert!(crate::error::body_is_context_length_error(
            "context length exceeded for this model"
        ));
        assert!(crate::error::body_is_context_length_error(
            "maximum number of tokens is 4096"
        ));
        assert!(crate::error::body_is_context_length_error(
            "prompt is too long"
        ));
        assert!(!crate::error::body_is_context_length_error(
            "connection refused"
        ));
    }

    #[test]
    fn context_window_none_by_default() {
        let provider = OllamaProvider::new("http://localhost:11434", "test".into(), "embed".into());
        assert!(provider.context_window().is_none());
    }

    #[test]
    fn context_window_after_set() {
        let mut provider =
            OllamaProvider::new("http://localhost:11434", "test".into(), "embed".into());
        provider.set_context_window(32768);
        assert_eq!(provider.context_window(), Some(32768));
    }

    #[test]
    fn parse_num_ctx_from_parameters() {
        assert_eq!(parse_num_ctx("num_ctx 4096"), Some(4096));
        assert_eq!(
            parse_num_ctx("num_ctx                    32768"),
            Some(32768)
        );
        assert_eq!(parse_num_ctx("other_param 123\nnum_ctx 8192"), Some(8192));
        assert!(parse_num_ctx("no match here").is_none());
        assert!(parse_num_ctx("").is_none());
    }

    #[test]
    fn parse_host_port_with_port() {
        let (host, port) = parse_host_port("http://localhost:11434");
        assert_eq!(host, "http://localhost");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_without_port() {
        let (host, port) = parse_host_port("http://localhost");
        assert_eq!(host, "http://localhost");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_strips_v1_path() {
        let (host, port) = parse_host_port("http://localhost:11434/v1");
        assert_eq!(host, "http://localhost");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_strips_v1_trailing_slash() {
        let (host, port) = parse_host_port("http://localhost:11434/v1/");
        assert_eq!(host, "http://localhost");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_ipv4_with_path() {
        let (host, port) = parse_host_port("http://192.168.1.100:11434/v1");
        assert_eq!(host, "http://192.168.1.100");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_ipv6_with_path() {
        let (host, port) = parse_host_port("http://[::1]:11434/v1");
        assert_eq!(host, "http://[::1]");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_https_with_path() {
        let (host, port) = parse_host_port("https://host:11434/v1");
        assert_eq!(host, "https://host");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_ipv6_no_port() {
        let (host, port) = parse_host_port("http://[::1]/v1");
        assert_eq!(host, "http://[::1]");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_bare_host_colon_port() {
        let (host, port) = parse_host_port("localhost:11434");
        assert_eq!(host, "localhost");
        assert_eq!(port, 11434);
    }

    #[test]
    fn convert_message_roles() {
        let msg = Message {
            role: Role::User,
            content: "hello".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        };
        let cm = convert_message(&msg);
        assert_eq!(cm.content, "hello");
    }

    #[test]
    fn last_usage_initially_none() {
        let provider =
            OllamaProvider::new("http://localhost:11434", "test".into(), "test-embed".into());
        assert!(
            provider
                .last_response_usage()
                .map(|u| (u.input, u.output))
                .is_none()
        );
    }

    #[test]
    fn clone_resets_last_usage() {
        let provider =
            OllamaProvider::new("http://localhost:11434", "test".into(), "test-embed".into());
        provider.usage.record(Some(ResponseUsage {
            input: 100,
            output: 50,
            ..ResponseUsage::default()
        }));
        assert!(
            provider
                .last_response_usage()
                .map(|u| (u.input, u.output))
                .is_some()
        );
        let cloned = provider.clone();
        assert!(
            cloned
                .last_response_usage()
                .map(|u| (u.input, u.output))
                .is_none()
        );
    }

    #[test]
    fn supports_streaming_returns_true() {
        let provider =
            OllamaProvider::new("http://localhost:11434", "test".into(), "test-embed".into());
        assert!(provider.supports_streaming());
    }

    #[test]
    fn supports_embeddings_returns_true() {
        let provider =
            OllamaProvider::new("http://localhost:11434", "test".into(), "test-embed".into());
        assert!(provider.supports_embeddings());
    }

    #[test]
    fn name_returns_ollama() {
        let provider =
            OllamaProvider::new("http://localhost:11434", "test".into(), "test-embed".into());
        assert_eq!(provider.name(), "ollama");
    }

    #[test]
    fn with_provider_name_overrides_name() {
        let provider =
            OllamaProvider::new("http://localhost:11434", "test".into(), "test-embed".into())
                .with_provider_name("local-chat");
        assert_eq!(provider.name(), "local-chat");
    }

    #[test]
    fn with_provider_name_distinguishes_multiple_instances() {
        let chat = OllamaProvider::new("http://localhost:11434", "chat-model".into(), "e".into())
            .with_provider_name("chat");
        let embed = OllamaProvider::new("http://localhost:11434", "m".into(), "embed-model".into())
            .with_provider_name("embedder");
        assert_ne!(chat.name(), embed.name());
        assert_eq!(chat.name(), "chat");
        assert_eq!(embed.name(), "embedder");
    }

    #[test]
    fn new_stores_model_and_embedding_model() {
        let provider = OllamaProvider::new(
            "http://localhost:11434",
            "qwen3:8b".into(),
            "nomic-embed".into(),
        );
        assert_eq!(provider.model, "qwen3:8b");
        assert_eq!(provider.embedding_model, "nomic-embed");
    }

    #[test]
    fn clone_preserves_fields() {
        let provider = OllamaProvider::new(
            "http://localhost:11434",
            "llama3".into(),
            "embed-model".into(),
        );
        let cloned = provider.clone();
        assert_eq!(cloned.model, provider.model);
        assert_eq!(cloned.embedding_model, provider.embedding_model);
    }

    #[test]
    fn debug_format() {
        let provider =
            OllamaProvider::new("http://localhost:11434", "test".into(), "test-embed".into());
        let debug = format!("{provider:?}");
        assert!(debug.contains("OllamaProvider"));
        assert!(debug.contains("test"));
    }

    #[test]
    fn parse_host_port_custom_port() {
        let (host, port) = parse_host_port("http://example.com:8080");
        assert_eq!(host, "http://example.com");
        assert_eq!(port, 8080);
    }

    #[test]
    fn parse_host_port_trailing_slash() {
        let (host, port) = parse_host_port("http://localhost:11434/");
        assert_eq!(host, "http://localhost");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_no_scheme() {
        let (host, port) = parse_host_port("localhost:9999");
        assert_eq!(host, "localhost");
        assert_eq!(port, 9999);
    }

    #[test]
    fn parse_host_port_invalid_port_falls_back() {
        let (host, port) = parse_host_port("http://localhost:notaport");
        assert_eq!(host, "http://localhost:notaport");
        assert_eq!(port, 11434);
    }

    #[test]
    fn convert_message_system_role() {
        let msg = Message {
            role: Role::System,
            content: "system instruction".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        };
        let cm = convert_message(&msg);
        assert_eq!(cm.content, "system instruction");
    }

    #[test]
    fn convert_message_assistant_role() {
        let msg = Message {
            role: Role::Assistant,
            content: "reply text".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        };
        let cm = convert_message(&msg);
        assert_eq!(cm.content, "reply text");
    }

    #[test]
    fn parse_host_port_empty_string() {
        let (host, port) = parse_host_port("");
        assert_eq!(host, "");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_only_scheme() {
        let (host, port) = parse_host_port("http://localhost");
        assert_eq!(host, "http://localhost");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_port_zero() {
        let (host, port) = parse_host_port("http://localhost:0");
        assert_eq!(host, "http://localhost");
        assert_eq!(port, 0);
    }

    #[test]
    fn parse_host_port_max_port() {
        let (host, port) = parse_host_port("http://localhost:65535");
        assert_eq!(host, "http://localhost");
        assert_eq!(port, 65535);
    }

    #[test]
    fn parse_host_port_port_overflow_falls_back() {
        let (host, port) = parse_host_port("http://localhost:99999");
        assert_eq!(host, "http://localhost:99999");
        assert_eq!(port, 11434);
    }

    #[test]
    fn parse_host_port_ipv4() {
        let (host, port) = parse_host_port("http://192.168.1.1:8080");
        assert_eq!(host, "http://192.168.1.1");
        assert_eq!(port, 8080);
    }

    #[test]
    fn parse_host_port_multiple_trailing_slashes() {
        let (host, port) = parse_host_port("http://localhost:11434///");
        assert_eq!(host, "http://localhost");
        assert_eq!(port, 11434);
    }

    #[test]
    fn convert_message_sends_turn_context() {
        let cm = convert_message(&crate::testing::turn_context_message());
        assert_eq!(cm.content, crate::testing::TURN_CONTEXT_REQUEST_TEXT);
    }

    #[test]
    fn convert_message_preserves_content() {
        let msg = Message {
            role: Role::User,
            content: "multi\nline\ncontent".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        };
        let cm = convert_message(&msg);
        assert_eq!(cm.content, "multi\nline\ncontent");
    }

    #[test]
    fn convert_message_empty_content() {
        let msg = Message {
            role: Role::User,
            content: String::new(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        };
        let cm = convert_message(&msg);
        assert_eq!(cm.content, "");
    }

    #[tokio::test]
    async fn chat_with_unreachable_endpoint_errors() {
        let provider =
            OllamaProvider::new("http://127.0.0.1:1", "test-model".into(), "embed".into());
        let messages = vec![Message {
            role: Role::User,
            content: "hello".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }];
        let result = provider.chat(&messages).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn embed_with_unreachable_endpoint_errors() {
        let provider =
            OllamaProvider::new("http://127.0.0.1:1", "test-model".into(), "embed".into());
        let result = provider.embed("test text").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn chat_stream_with_unreachable_endpoint_errors() {
        let provider =
            OllamaProvider::new("http://127.0.0.1:1", "test-model".into(), "embed".into());
        let messages = vec![Message {
            role: Role::User,
            content: "hello".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }];
        let result = provider.chat_stream(&messages).await;
        assert!(result.is_err());
    }

    // --- #6491: Ollama retry/backoff with real HTTP-status parity ---
    //
    // These exercise `chat()`/`chat_stream()` end-to-end against a `wiremock` `/api/chat`
    // server (same mechanism `openai`/`claude` use for their `send_with_retry` coverage,
    // e.g. `openai::tests::chat_429_rate_limit_propagates`) so the real
    // `retry::send_with_retry` codepath (status/`Retry-After` inspection) is what's under
    // test, not a reimplementation of it.

    fn chat_test_messages() -> Vec<Message> {
        vec![Message {
            role: Role::User,
            content: "hi".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }]
    }

    #[tokio::test]
    async fn chat_non_2xx_maps_to_sanitized_typed_api_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let secret = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                serde_json::json!({ "error": format!("bad key {secret} {}", "x".repeat(5000)) }),
            ))
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());
        let err = provider
            .chat(&chat_test_messages())
            .await
            .expect_err("400 must be an error");
        let LlmError::ApiError { status, detail, .. } = &err else {
            panic!("expected ApiError, got {err:?}");
        };
        assert_eq!(*status, 400);
        let detail = detail.as_ref().expect("body parsed into detail");
        assert!(!detail.message().contains(secret));
        assert!(detail.message().contains("[REDACTED]"));
        assert!(!err.to_string().contains(secret));
        assert!(err.to_string().chars().count() < 1000);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn chat_stream_non_2xx_is_sanitized_in_error_and_logs() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let secret = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789";
        let logs = crate::testing::LogCapture::start();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ResponseTemplate::new(400).set_body_string(format!("bad key {secret}")))
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());
        let Err(err) = provider.chat_stream(&chat_test_messages()).await else {
            panic!("400 must be an error");
        };
        assert_matches!(err, LlmError::ApiError { status: 400, .. });
        assert!(!err.to_string().contains(secret));
        assert!(!logs.contents().contains(secret), "{}", logs.contents());
    }

    #[tokio::test]
    async fn chat_retries_after_429_then_succeeds() {
        use crate::testing::{ollama_chat_response, ollama_rate_limit_response};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_rate_limit_response())
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_chat_response("pong"))
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());

        match provider.chat(&chat_test_messages()).await {
            Ok(text) => assert_eq!(text, "pong"),
            Err(e) => panic!("expected success after one 429 retry, got error: {e}"),
        }
    }

    fn ollama_chat_response_with_logprobs(logprobs: &[f64]) -> wiremock::ResponseTemplate {
        let lps: Vec<_> = logprobs
            .iter()
            .map(|lp| serde_json::json!({ "token": "t", "logprob": lp, "bytes": [116] }))
            .collect();
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "model": "test-model",
            "created_at": "2024-01-01T00:00:00Z",
            "message": { "role": "assistant", "content": "answer" },
            "logprobs": lps,
            "done": true,
            "total_duration": 1,
            "load_duration": 1,
            "prompt_eval_count": 3,
            "prompt_eval_duration": 1,
            "eval_count": 2,
            "eval_duration": 1
        }))
    }

    #[tokio::test]
    async fn chat_with_extras_requests_logprobs_and_reports_mean_nll() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .and(body_partial_json(serde_json::json!({ "logprobs": true })))
            .respond_with(ollama_chat_response_with_logprobs(&[-0.5, -1.5]))
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());
        let (text, extras) = provider
            .chat_with_extras(&chat_test_messages())
            .await
            .unwrap();
        assert_eq!(text, "answer");
        let entropy = extras.entropy.expect("entropy from logprobs");
        assert!((entropy - 1.0).abs() < 1e-9, "{entropy}");
    }

    #[tokio::test]
    async fn chat_never_requests_logprobs() {
        use crate::testing::ollama_chat_response;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_chat_response("ok"))
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());
        provider.chat(&chat_test_messages()).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert!(!String::from_utf8_lossy(&requests[0].body).contains("logprobs"));
    }

    #[tokio::test]
    async fn logprobs_rejection_retries_once_and_latches() {
        use crate::testing::ollama_chat_response;
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .and(body_partial_json(serde_json::json!({ "logprobs": true })))
            .respond_with(ResponseTemplate::new(400).set_body_string("logprobs unsupported"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_chat_response("plain"))
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());
        let (text, extras) = provider
            .chat_with_extras(&chat_test_messages())
            .await
            .unwrap();
        assert_eq!(text, "plain");
        assert_eq!(extras.entropy, None);

        provider
            .chat_with_extras(&chat_test_messages())
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(!String::from_utf8_lossy(&requests[2].body).contains("logprobs"));
    }

    #[tokio::test]
    async fn chat_exhausts_retries_on_persistent_503() {
        use crate::testing::ollama_unavailable_response;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_unavailable_response())
            .expect(u64::from(MAX_RETRIES) + 1)
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());

        let result = provider.chat(&chat_test_messages()).await;
        assert_matches!(
            result,
            Err(LlmError::Unavailable),
            "expected Unavailable after exhausting retries, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn chat_context_length_error_is_not_retried() {
        use crate::testing::ollama_context_length_response;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        // `.expect(1)`: if the context-length error were mistakenly retried, the mock's call
        // count would exceed this expectation, turning this into a clearly failing test
        // rather than a silently-passing one.
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_context_length_response())
            .expect(1)
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());

        let result = provider.chat(&chat_test_messages()).await;
        assert_matches!(
            result,
            Err(LlmError::ContextLengthExceeded),
            "expected ContextLengthExceeded without retry, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn chat_stream_retries_after_503_then_succeeds() {
        use crate::testing::{ollama_chat_response, ollama_unavailable_response};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_unavailable_response())
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_chat_response("pong"))
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());

        let mut stream = provider
            .chat_stream(&chat_test_messages())
            .await
            .expect("stream request should succeed after one 503 retry");
        let mut full_response = String::new();
        while let Some(item) = stream.next().await {
            if let crate::provider::StreamChunk::Content(text) = item.expect("stream chunk") {
                full_response.push_str(&text);
            }
        }
        assert_eq!(full_response, "pong");
    }

    #[tokio::test]
    async fn chat_stream_context_length_error_is_not_retried() {
        use crate::testing::ollama_context_length_response;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_context_length_response())
            .expect(1)
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());

        match provider.chat_stream(&chat_test_messages()).await {
            Err(LlmError::ContextLengthExceeded) => {}
            Err(e) => panic!("expected ContextLengthExceeded without retry, got error: {e}"),
            Ok(_) => panic!("expected ContextLengthExceeded without retry, got a stream"),
        }
    }

    #[tokio::test]
    async fn chat_with_tools_retries_after_429_then_succeeds() {
        use crate::testing::{ollama_chat_response, ollama_rate_limit_response};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_rate_limit_response())
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ollama_chat_response("pong"))
            .mount(&server)
            .await;

        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());
        let tools = vec![ToolDefinition {
            name: "noop".into(),
            description: "no-op tool".into(),
            parameters: serde_json::json!({"type": "object"}),
            output_schema: None,
        }];

        match provider
            .chat_with_tools(&chat_test_messages(), &tools)
            .await
        {
            Ok(ChatResponse::Text { text, .. }) => assert_eq!(text, "pong"),
            Ok(other) => panic!("expected ChatResponse::text(\"pong\"), got: {other:?}"),
            Err(e) => panic!("expected success after one 429 retry, got error: {e}"),
        }
    }

    /// A failed or cancelled request is billed from the usage slot, so it must not still hold
    /// the previous call's tokens.
    #[tokio::test]
    async fn failed_request_does_not_leave_the_previous_usage() {
        use crate::testing::ollama_server_error_response;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Usage is read only when the reply carries every final-response counter.
        let success = ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "model": "llama3", "created_at": "2024-01-01T00:00:00Z",
            "message": {"role": "assistant", "content": "pong"}, "done": true,
            "total_duration": 1, "load_duration": 1, "prompt_eval_count": 10,
            "prompt_eval_duration": 1, "eval_count": 5, "eval_duration": 1
        }));
        let server = MockServer::start().await;
        let provider = OllamaProvider::new(&server.uri(), "test-model".into(), "embed".into());
        let messages = chat_test_messages();
        let tools = [ToolDefinition {
            name: "noop".into(),
            description: "no-op tool".into(),
            parameters: serde_json::json!({"type": "object"}),
            output_schema: None,
        }];
        // Each round: one billed success, then the server only fails or stalls.
        let succeed_once = async |failure: wiremock::ResponseTemplate| {
            server.reset().await;
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .respond_with(success.clone())
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .respond_with(failure)
                .mount(&server)
                .await;
            provider.chat(&messages).await.unwrap();
            assert_eq!(provider.last_response_usage().map(|u| u.input), Some(10));
        };
        let failure = ollama_server_error_response;

        succeed_once(failure()).await;
        assert!(provider.chat(&messages).await.is_err());
        assert_eq!(provider.last_response_usage(), None);

        succeed_once(failure()).await;
        assert!(provider.chat_with_tools(&messages, &tools).await.is_err());
        assert_eq!(provider.last_response_usage(), None);

        succeed_once(failure()).await;
        assert!(provider.chat_stream(&messages).await.is_err());
        assert_eq!(provider.last_response_usage(), None);

        succeed_once(failure().set_delay(std::time::Duration::from_secs(1))).await;
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            provider.chat(&messages),
        )
        .await;
        assert!(cancelled.is_err());
        assert_eq!(provider.last_response_usage(), None);
    }

    #[test]
    fn chat_request_body_sets_stream_flag() {
        let request =
            ChatMessageRequest::new("test-model".into(), vec![ChatMessage::user("hi".into())]);

        let non_streaming = chat_request_body(&request, false).unwrap();
        assert_eq!(non_streaming["stream"], false);

        let streaming = chat_request_body(&request, true).unwrap();
        assert_eq!(streaming["stream"], true);
    }

    #[tokio::test]
    async fn ollama_ndjson_stream_reassembles_utf8_split_across_chunk_boundary() {
        let body = serde_json::json!({
            "model": "test-model",
            "created_at": "2024-01-01T00:00:00Z",
            "message": { "role": "assistant", "content": "café" },
            "done": true
        });
        let mut line = serde_json::to_vec(&body).unwrap();
        line.push(b'\n');
        // 'é' (U+00E9) encodes as the two bytes 0xC3 0xA9 in UTF-8 — split the chunk
        // boundary between them to reproduce a network read landing mid-character. Decoding
        // each chunk to UTF-8 independently (the pre-fix behavior) would fail to decode the
        // first chunk (it ends on an incomplete sequence) and silently drop it.
        let split_at = line
            .iter()
            .position(|&b| b == 0xC3)
            .expect("body contains an encoded 'é'")
            + 1;
        let chunk1 = bytes::Bytes::copy_from_slice(&line[..split_at]);
        let chunk2 = bytes::Bytes::copy_from_slice(&line[split_at..]);

        let source: Vec<Result<bytes::Bytes, reqwest::Error>> = vec![Ok(chunk1), Ok(chunk2)];
        let mut stream = ollama_ndjson_stream(tokio_stream::iter(source));

        let mut full_response = String::new();
        while let Some(item) = stream.next().await {
            if let crate::provider::StreamChunk::Content(text) = item.expect("stream chunk") {
                full_response.push_str(&text);
            }
        }
        assert_eq!(full_response, "café");
    }

    #[tokio::test]
    async fn ollama_ndjson_stream_yields_multiple_lines_from_one_chunk() {
        let mut combined = Vec::new();
        for content in ["hello ", "world"] {
            let body = serde_json::json!({
                "model": "test-model",
                "created_at": "2024-01-01T00:00:00Z",
                "message": { "role": "assistant", "content": content },
                "done": true
            });
            combined.extend(serde_json::to_vec(&body).unwrap());
            combined.push(b'\n');
        }

        let source: Vec<Result<bytes::Bytes, reqwest::Error>> =
            vec![Ok(bytes::Bytes::from(combined))];
        let mut stream = ollama_ndjson_stream(tokio_stream::iter(source));

        let mut full_response = String::new();
        while let Some(item) = stream.next().await {
            if let crate::provider::StreamChunk::Content(text) = item.expect("stream chunk") {
                full_response.push_str(&text);
            }
        }
        assert_eq!(full_response, "hello world");
    }

    #[tokio::test]
    async fn warmup_with_unreachable_endpoint_errors() {
        let provider =
            OllamaProvider::new("http://127.0.0.1:1", "test-model".into(), "embed".into());
        let err = provider.warmup().await.unwrap_err();
        assert_matches!(&err, LlmError::Http(e) if e.is_connect());
    }

    #[tokio::test]
    async fn health_check_unreachable_errors() {
        let provider =
            OllamaProvider::new("http://127.0.0.1:1", "test-model".into(), "embed".into());
        let result = provider.health_check().await;
        assert_matches!(result, Err(crate::LlmError::Unavailable));
    }

    #[test]
    fn new_with_different_urls() {
        let p1 = OllamaProvider::new("http://host1:1234", "m1".into(), "e1".into());
        let p2 = OllamaProvider::new("http://host2:5678", "m2".into(), "e2".into());
        assert_eq!(p1.model, "m1");
        assert_eq!(p2.model, "m2");
        assert_eq!(p1.embedding_model, "e1");
        assert_eq!(p2.embedding_model, "e2");
    }

    #[tokio::test]
    #[ignore = "requires running Ollama instance"]
    async fn integration_ollama_chat_stream() {
        let provider = OllamaProvider::new(
            "http://localhost:11434",
            ollama_chat_model(),
            ollama_embed_model(),
        );

        let messages = vec![Message {
            role: Role::User,
            content: "Reply with exactly: pong".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }];

        let mut stream = provider.chat_stream(&messages).await.unwrap();
        let mut chunk_count = 0;

        let mut full_response = String::new();
        while let Some(result) = stream.next().await {
            if let crate::provider::StreamChunk::Content(text) = result.unwrap() {
                full_response.push_str(&text);
            }
            chunk_count += 1;
        }

        assert_ne!(full_response, "");
        assert!(full_response.to_lowercase().contains("pong"));
        assert!(chunk_count >= 1);
    }

    #[tokio::test]
    #[ignore = "requires running Ollama instance"]
    async fn integration_ollama_stream_matches_chat() {
        let provider = OllamaProvider::new(
            "http://localhost:11434",
            ollama_chat_model(),
            ollama_embed_model(),
        );

        let messages = vec![Message {
            role: Role::User,
            content: "What is 2+2? Reply with just the number.".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }];

        let chat_response = provider.chat(&messages).await.unwrap();

        let mut stream = provider.chat_stream(&messages).await.unwrap();
        let mut stream_response = String::new();
        while let Some(result) = stream.next().await {
            if let crate::provider::StreamChunk::Content(text) = result.unwrap() {
                stream_response.push_str(&text);
            }
        }

        assert!(chat_response.contains('4'));
        assert!(stream_response.contains('4'));
    }

    #[tokio::test]
    #[ignore = "requires running Ollama instance"]
    async fn integration_ollama_chat_with_extras_reports_entropy() {
        // LLM serialization gate for #7052: a real `/api/chat` round-trip with `logprobs: true`.
        let provider = OllamaProvider::new(
            "http://localhost:11434",
            ollama_chat_model(),
            ollama_embed_model(),
        );
        let messages = vec![Message::from_legacy(
            Role::User,
            "Name three primary colors, briefly.",
        )];

        let (text, extras) = provider.chat_with_extras(&messages).await.unwrap();
        assert_ne!(text, "");
        let entropy = extras.entropy.expect("server returned logprobs");
        assert!(entropy.is_finite() && entropy >= 0.0, "{entropy}");

        let plain = provider.chat(&messages).await.unwrap();
        assert_ne!(plain, "");
    }

    #[tokio::test]
    #[ignore = "requires running Ollama instance"]
    async fn integration_ollama_embed() {
        let provider = OllamaProvider::new(
            "http://localhost:11434",
            ollama_chat_model(),
            ollama_embed_model(),
        );

        let embedding = provider.embed("hello world").await.unwrap();
        assert_ne!(embedding, [] as [f32; 0]);
        assert!(embedding.len() > 100);
        assert!(embedding.iter().all(|v| v.is_finite()));
    }

    #[tokio::test]
    #[ignore = "requires running Ollama instance"]
    async fn integration_ollama_chat_with_tools() {
        // Covers the raw-HTTP `send_chat_request` path (#6491) with a real Ollama round-trip,
        // per the LLM serialization gate for changes touching request/response (de)serialization.
        let provider = OllamaProvider::new(
            "http://localhost:11434",
            ollama_chat_model(),
            ollama_embed_model(),
        );

        let messages = vec![Message {
            role: Role::User,
            content: "What's the weather in Paris? Use the get_weather tool.".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }];
        let tools = vec![ToolDefinition {
            name: "get_weather".into(),
            description: "Get the current weather for a city".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "city": { "type": "string" } },
                "required": ["city"]
            }),
            output_schema: None,
        }];

        let response = provider
            .chat_with_tools(&messages, &tools)
            .await
            .expect("chat_with_tools should succeed against a live Ollama server");

        match response {
            ChatResponse::ToolUse { content, .. } => {
                let tool_calls: Vec<_> = content.tool_calls().cloned().collect();
                assert!(!tool_calls.is_empty());
                assert_eq!(tool_calls[0].name.as_str(), "get_weather");
            }
            ChatResponse::Text { text, .. } => {
                panic!("expected a tool call, model replied with text instead: {text}");
            }
        }
    }

    #[test]
    fn with_vision_model_sets_field() {
        let provider = OllamaProvider::new("http://localhost:11434", "main".into(), "embed".into())
            .with_vision_model("llava:13b".into());
        assert_eq!(provider.vision_model.as_deref(), Some("llava:13b"));
    }

    #[test]
    fn with_vision_model_builder_returns_self() {
        let provider = OllamaProvider::new("http://localhost:11434", "main".into(), "embed".into())
            .with_vision_model("llava:7b".into());
        assert_eq!(provider.model, "main");
        assert_eq!(provider.vision_model.as_deref(), Some("llava:7b"));
    }

    #[test]
    fn convert_message_text_only_has_no_images() {
        let msg = Message::from_legacy(Role::User, "hello");
        let chat_msg = convert_message(&msg);
        // No images attached — role should be User, content non-empty
        assert_eq!(
            chat_msg.role,
            ollama_rs::generation::chat::MessageRole::User
        );
        assert_ne!(chat_msg.content, "");
    }

    #[test]
    fn convert_message_with_image_encodes_base64() {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let data = vec![0xFFu8, 0xD8, 0xFF];
        let msg = Message::from_parts(
            Role::User,
            vec![
                MessagePart::Text {
                    text: "describe".into(),
                },
                MessagePart::Image(Box::new(ImageData {
                    data: data.clone(),
                    mime_type: "image/jpeg".into(),
                })),
            ],
        );
        let chat_msg = convert_message(&msg);
        let images = chat_msg.images.unwrap_or_default();
        assert_eq!(images.len(), 1);
        // OllamaImage stores the base64 string internally — verify via Debug/format
        let img_debug = format!("{:?}", images[0]);
        assert!(img_debug.contains(&STANDARD.encode(&data)));
    }

    #[test]
    fn model_selection_uses_vision_model_when_images_present() {
        let provider = OllamaProvider::new("http://localhost:11434", "main".into(), "embed".into())
            .with_vision_model("llava:13b".into());

        let has_images = true;
        let selected = if has_images {
            provider.vision_model.as_deref().unwrap_or(&provider.model)
        } else {
            &provider.model
        };
        assert_eq!(selected, "llava:13b");

        let has_images = false;
        let selected = if has_images {
            provider.vision_model.as_deref().unwrap_or(&provider.model)
        } else {
            &provider.model
        };
        assert_eq!(selected, "main");
    }

    #[test]
    fn model_selection_falls_back_to_main_without_vision_model() {
        let provider = OllamaProvider::new("http://localhost:11434", "main".into(), "embed".into());
        let selected = provider.vision_model.as_deref().unwrap_or(&provider.model);
        assert_eq!(selected, "main");
    }

    // --- #6377: supports_vision must not be hardcoded true ---

    #[test]
    fn supports_vision_false_by_default() {
        // A freshly constructed provider has neither an explicit vision_model nor a
        // confirmed-capable main model — must fail safe to false, not assume vision support.
        let provider =
            OllamaProvider::new("http://localhost:11434", "qwen3:8b".into(), "embed".into());
        assert!(!provider.supports_vision());
    }

    #[test]
    fn supports_vision_true_with_explicit_vision_model() {
        // An operator-configured vision_model is a trusted opt-in: images route to that
        // model, so supports_vision must report true regardless of main model capability.
        let provider =
            OllamaProvider::new("http://localhost:11434", "qwen3:8b".into(), "embed".into())
                .with_vision_model("llava:13b".into());
        assert!(provider.supports_vision());
    }

    #[test]
    fn supports_vision_true_after_set_vision_capable() {
        let mut provider =
            OllamaProvider::new("http://localhost:11434", "llava:13b".into(), "embed".into());
        assert!(!provider.supports_vision());
        provider.set_vision_capable(true);
        assert!(provider.supports_vision());
    }

    #[test]
    fn set_vision_capable_false_keeps_supports_vision_false() {
        let mut provider =
            OllamaProvider::new("http://localhost:11434", "qwen3:8b".into(), "embed".into());
        provider.set_vision_capable(false);
        assert!(!provider.supports_vision());
    }

    #[test]
    fn model_info_supports_vision_true_when_capability_present() {
        let info = ModelInfo {
            context_length: Some(4096),
            capabilities: vec!["completion".into(), "vision".into(), "tools".into()],
        };
        assert!(info.supports_vision());
    }

    #[test]
    fn model_info_supports_vision_false_when_capability_absent() {
        let info = ModelInfo {
            context_length: Some(4096),
            capabilities: vec!["completion".into(), "tools".into()],
        };
        assert!(!info.supports_vision());
    }

    #[test]
    fn model_info_supports_vision_false_when_capabilities_empty() {
        let info = ModelInfo {
            context_length: None,
            capabilities: vec![],
        };
        assert!(!info.supports_vision());
    }

    #[test]
    fn convert_message_structured_tool_result_emits_tool_role() {
        let msg = Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "id1".into(),
                content: "file list".into(),
                is_error: false,
            }],
        );
        let chat_msgs = convert_message_structured(&msg);
        let chat_msg = chat_msgs.into_iter().next().expect("one tool message");
        assert_eq!(
            chat_msg.role,
            ollama_rs::generation::chat::MessageRole::Tool
        );
        assert_eq!(chat_msg.content, "file list");
        assert!(chat_msg.images.is_none());
    }

    #[test]
    fn convert_message_structured_tool_result_with_image_sibling_attaches_image() {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let data = vec![0xFFu8, 0xD8, 0xFF];
        let msg = Message::from_parts(
            Role::User,
            vec![
                MessagePart::ToolResult {
                    tool_use_id: "id1".into(),
                    content: "file list".into(),
                    is_error: false,
                },
                MessagePart::Image(Box::new(ImageData {
                    data: data.clone(),
                    mime_type: "image/jpeg".into(),
                })),
            ],
        );
        let chat_msgs = convert_message_structured(&msg);
        let chat_msg = chat_msgs.into_iter().next().expect("one tool message");
        assert_eq!(
            chat_msg.role,
            ollama_rs::generation::chat::MessageRole::Tool
        );
        assert_eq!(chat_msg.content, "file list");
        let images = chat_msg.images.expect("image sibling must be attached");
        assert_eq!(images.len(), 1);
        let img_debug = format!("{:?}", images[0]);
        assert!(img_debug.contains(&STANDARD.encode(&data)));
    }

    #[test]
    fn convert_message_structured_multiple_tool_results_become_separate_messages() {
        let msg = Message::from_parts(
            Role::User,
            vec![
                MessagePart::ToolResult {
                    tool_use_id: "id1".into(),
                    content: "result_a".into(),
                    is_error: false,
                },
                MessagePart::ToolResult {
                    tool_use_id: "id2".into(),
                    content: "result_b".into(),
                    is_error: false,
                },
            ],
        );
        let chat_msgs = convert_message_structured(&msg);
        assert_eq!(chat_msgs.len(), 2);
        for (m, expected) in chat_msgs.iter().zip(["result_a", "result_b"]) {
            assert_eq!(m.role, ollama_rs::generation::chat::MessageRole::Tool);
            assert_eq!(m.content, expected);
        }
    }

    #[test]
    fn convert_message_structured_no_tool_results_delegates_to_convert_message() {
        let msg = Message::from_legacy(Role::Assistant, "response");
        let chat_msgs = convert_message_structured(&msg);
        let chat_msg = chat_msgs.into_iter().next().expect("one tool message");
        assert_eq!(
            chat_msg.role,
            ollama_rs::generation::chat::MessageRole::Assistant
        );
        assert_eq!(chat_msg.content, "response");
    }

    #[test]
    fn with_generation_overrides_stores_overrides() {
        let provider = OllamaProvider::new("http://127.0.0.1:11434", "m".into(), "e".into());
        assert!(provider.generation_overrides.is_none());
        let overrides = GenerationOverrides {
            temperature: Some(0.5),
            top_p: Some(0.9),
            top_k: Some(40),
            frequency_penalty: None,
            presence_penalty: None,
            max_tokens: None,
        };
        let patched = provider.with_generation_overrides(overrides);
        let ov = patched
            .generation_overrides
            .as_ref()
            .expect("overrides set");
        assert_eq!(ov.temperature, Some(0.5));
        assert_eq!(ov.top_p, Some(0.9));
        assert_eq!(ov.top_k, Some(40));
    }

    #[test]
    fn output_cap_sets_num_predict() {
        let overrides = GenerationOverrides {
            max_tokens: std::num::NonZeroU32::new(16),
            ..GenerationOverrides::default()
        };
        let request =
            apply_generation_overrides(ChatMessageRequest::new("m".into(), Vec::new()), &overrides);
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["options"]["num_predict"], 16, "{json}");
    }

    #[tokio::test]
    async fn chat_with_tools_unreachable_endpoint_errors() {
        let provider =
            OllamaProvider::new("http://127.0.0.1:1", "test-model".into(), "embed".into());
        let messages = vec![Message::from_legacy(Role::User, "hello")];
        let tools = vec![ToolDefinition {
            name: "test_tool".into(),
            description: "A test tool".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            output_schema: None,
        }];
        let result: Result<_, _> = provider.chat_with_tools(&messages, &tools).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn embed_batch_empty_returns_empty_without_network() {
        // Use an unreachable endpoint — empty input must return immediately without HTTP call.
        let provider =
            OllamaProvider::new("http://127.0.0.1:1", "test-model".into(), "embed".into());
        let result = provider.embed_batch(&[]).await.unwrap();
        assert_eq!(result, [] as [Vec<f32>; 0]);
    }

    #[test]
    fn debug_request_json_omits_user_only_messages() {
        let provider = OllamaProvider::new("http://localhost:11434", "test".into(), "embed".into());
        let messages = vec![
            Message::from_legacy(Role::User, "visible question"),
            Message {
                metadata: MessageMetadata::user_only(),
                ..Message::from_legacy(Role::Assistant, "SECRET-HIDDEN-ORIGINAL")
            },
        ];
        let plain = provider
            .debug_request_json(&messages, &[], false)
            .to_string();
        assert!(plain.contains("visible question"));
        assert!(!plain.contains("SECRET-HIDDEN-ORIGINAL"));

        let tool = ToolDefinition {
            name: "bash".to_owned().into(),
            description: "run".to_owned(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            output_schema: None,
        };
        let with_tools = provider
            .debug_request_json(&messages, &[tool], false)
            .to_string();
        assert!(with_tools.contains("visible question"));
        assert!(!with_tools.contains("SECRET-HIDDEN-ORIGINAL"));
    }

    #[test]
    fn convert_message_structured_emits_tool_message_then_user_note() {
        let mut msg = Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "id1".into(),
                content: "file list".into(),
                is_error: false,
            }],
        );
        msg.append_runtime_note("<runtime-note>NOTE</runtime-note>".into());

        let out = convert_message_structured(&msg);

        assert_eq!(out.len(), 2);
        assert_eq!(out[0].role, ollama_rs::generation::chat::MessageRole::Tool);
        assert_eq!(out[0].content, "file list");
        assert_eq!(out[1].role, ollama_rs::generation::chat::MessageRole::User);
        assert_eq!(out[1].content, "<runtime-note>NOTE</runtime-note>");
    }
}
