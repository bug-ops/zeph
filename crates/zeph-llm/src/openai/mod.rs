// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `OpenAI` API backend.
//!
//! [`OpenAiProvider`] targets the `OpenAI` Chat Completions and Embeddings APIs.
//! It also serves as the foundation for [`crate::compatible::CompatibleProvider`],
//! which points the same implementation at any `OpenAI`-compatible endpoint
//! (Together AI, Fireworks, local vLLM, etc.).
//!
//! # Supported capabilities
//!
//! - Chat completion (non-streaming and SSE streaming)
//! - Native tool use (function calling)
//! - Embeddings (`text-embedding-*` family)
//! - Reasoning effort for `o*` models (`low` / `medium` / `high`)
//! - Vision via base64-encoded images in message content
//!
//! # Configuration
//!
//! ```toml
//! [[llm.providers]]
//! name = "openai"
//! type = "openai"
//! model = "gpt-4o"
//! max_tokens = 4096
//! embedding_model = "text-embedding-3-small"
//! api_key_vault = "ZEPH_OPENAI_API_KEY"
//! ```

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::error::LlmError;
use crate::tool_desc::build_tool_description;
use crate::tool_pairing::{
    downgraded_tool_result_text, downgraded_tool_use_text, unmatched_tool_result_ids,
    unmatched_tool_use_ids,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use zeph_common::ToolCallId;

/// Which token-limit field to use in the API request body.
///
/// `OpenAI` introduced `max_completion_tokens` for reasoning (`o*`) models while keeping
/// `max_tokens` for legacy ones.  The [`OpenAiProvider`] infers the correct field from the
/// model name via a prefix table, but that table cannot cover every fine-tuned or
/// newly-released variant.  Set this override when the inference would be wrong for your model.
///
/// # Examples
///
/// ```
/// use zeph_llm::openai::{CompletionTokensParam, OpenAiConfig, OpenAiProvider};
///
/// // Force max_completion_tokens for a fine-tuned reasoning model
/// // whose name does not start with "o" + digit.
/// let cfg = OpenAiConfig {
///     api_key: "sk-...".into(),
///     base_url: "https://api.openai.com/v1".into(),
///     model: "my-ft-reasoner-v1".into(),
///     max_tokens: 8192,
///     embedding_model: None,
///     reasoning_effort: None,
///     context_window: None,
///     completion_tokens_param: Some(CompletionTokensParam::MaxCompletionTokens),
///     vision: None,
/// };
/// let provider = OpenAiProvider::new(cfg);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionTokensParam {
    /// Use the legacy `max_tokens` field (standard chat models).
    MaxTokens,
    /// Use `max_completion_tokens` (required by `o*` reasoning models and `gpt-5`).
    MaxCompletionTokens,
}

/// Configuration for [`OpenAiProvider`].
///
/// Pass to [`OpenAiProvider::new`] instead of individual positional arguments to avoid
/// silent parameter transposition.
///
/// # Examples
///
/// ```
/// use zeph_llm::openai::{OpenAiConfig, OpenAiProvider};
///
/// let cfg = OpenAiConfig {
///     api_key: "sk-...".into(),
///     base_url: "https://api.openai.com/v1".into(),
///     model: "gpt-4o".into(),
///     max_tokens: 4096,
///     embedding_model: Some("text-embedding-3-small".into()),
///     reasoning_effort: None,
///     context_window: None,
///     completion_tokens_param: None,
///     vision: None,
/// };
/// let provider = OpenAiProvider::new(cfg);
/// ```
#[derive(Clone)]
pub struct OpenAiConfig {
    /// Secret API key sent in the `Authorization: Bearer` header.
    pub api_key: String,
    /// Base URL of the endpoint, e.g. `"https://api.openai.com/v1"`.
    /// Trailing slashes are stripped automatically.
    pub base_url: String,
    /// Chat model identifier, e.g. `"gpt-4o"`.
    pub model: String,
    /// Upper bound on completion tokens returned by the model.
    pub max_tokens: u32,
    /// Embedding model identifier. Set to `None` when the endpoint does not support embeddings.
    pub embedding_model: Option<String>,
    /// Reasoning effort level for `o*` models (`"low"`, `"medium"`, or `"high"`).
    /// Leave `None` for standard chat models.
    pub reasoning_effort: Option<String>,
    /// Explicit context-window size override in tokens.
    ///
    /// When set, this value is returned by [`LlmProvider::context_window`] instead of the
    /// built-in prefix-match table. Use this to supply the correct value for models that are
    /// not yet in the table (e.g. newly released or fine-tuned variants).
    pub context_window: Option<u32>,
    /// Override which token-limit parameter is used in API requests.
    ///
    /// When `None`, the provider infers the correct field from the model name via the built-in
    /// prefix table. Set explicitly for models the table does not recognise (e.g. fine-tuned
    /// reasoning models whose names do not start with `o` + digit).
    pub completion_tokens_param: Option<CompletionTokensParam>,
    /// Explicit vision-capability override.
    ///
    /// When set, this value is returned by [`LlmProvider::supports_vision`] instead of the
    /// built-in prefix-match table. Use this for models the table does not recognise (e.g.
    /// arbitrary `type = "compatible"` endpoints, whose model names carry no `OpenAI` naming
    /// convention) or to force a known table entry off.
    pub vision: Option<bool>,
}

impl fmt::Debug for OpenAiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiConfig")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field("embedding_model", &self.embedding_model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("context_window", &self.context_window)
            .field("completion_tokens_param", &self.completion_tokens_param)
            .field("vision", &self.vision)
            .finish()
    }
}

use crate::provider::ResponseUsage;
use crate::provider::{
    AgentVisible, ChatExtras, ChatResponse, ChatStream, GenerationOverrides, LlmProvider, Message,
    MessagePart, Role, ToolDefinition, ToolUseRequest,
};
use crate::retry::send_with_retry;
use crate::sse::openai_sse_to_stream;
use crate::status::StatusSender;
use crate::usage::{EmbedMeter, EmbeddingUsage, UsageTracker};

const MAX_RETRIES: u32 = 3;

/// Model cache slug of an OpenAI-shaped endpoint: its sanitized hostname, and its port when the
/// URL names one, so two servers on one host keep separate lists. A path other than `/v1` is
/// appended with every byte outside `[a-z0-9]` hex-escaped, so two APIs behind one gateway do
/// too, also on a case-insensitive file system. Userinfo is left out, because the slug is a file
/// name.
pub(crate) fn endpoint_cache_slug(base_url: &str) -> String {
    let authority = base_url
        .trim_prefix("https://")
        .trim_prefix("http://")
        .split('/')
        .next()
        .unwrap_or_default();
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host_port)| host_port);
    let mut slug: String = host_port
        .chars()
        .map(|c| if matches!(c, '.' | '-' | ':') { '_' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if slug.is_empty() {
        slug.push_str("openai");
    }
    let url = url::Url::parse(base_url).ok().filter(url::Url::has_host);
    let path = url
        .as_ref()
        .map_or("", |url| url.path().trim_end_matches('/'));
    if !matches!(path, "" | "/v1") {
        for byte in path.bytes() {
            if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
                slug.push(char::from(byte));
            } else {
                slug.extend(['_', hex_digit(byte >> 4), hex_digit(byte & 0x0f)]);
            }
        }
    }
    slug
}

fn hex_digit(nibble: u8) -> char {
    char::from_digit(u32::from(nibble), 16).unwrap_or('0')
}

/// [`LlmProvider`] backend for the `OpenAI` API (and compatible endpoints).
///
/// For `OpenAI`-compatible third-party services, prefer [`crate::compatible::CompatibleProvider`]
/// which wraps this type with a named provider for logging.
///
/// Construct with [`OpenAiProvider::new`] and chain optional builder methods:
/// - [`with_generation_overrides`](Self::with_generation_overrides)
/// - [`with_status_tx`](Self::with_status_tx)
/// - [`with_context_window`](Self::with_context_window)
/// - [`with_vision`](Self::with_vision)
pub struct OpenAiProvider {
    client: crate::http::LlmHttp,
    api_key: String,
    base_url: String,
    model: String,
    max_tokens: u32,
    embedding_model: Option<String>,
    /// Reasoning effort level for `o*` models (`"low"`, `"medium"`, or `"high"`).
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) status_tx: Option<StatusSender>,
    /// Shared only with [`Self::sharing_usage_clone`]; a [`Clone`] starts an empty one.
    pub(crate) usage: Arc<UsageTracker>,
    pub(crate) embed_meter: Option<EmbedMeter>,
    generation_overrides: Option<GenerationOverrides>,
    /// When `true`, append a compact JSON hint of the tool's output schema to its description.
    forward_output_schema: bool,
    /// Maximum bytes of the compact JSON appended as the output schema hint.
    output_schema_hint_bytes: usize,
    /// Maximum bytes of the combined description (base + hint). `usize::MAX` means no cap.
    max_tool_description_bytes: usize,
    /// Explicit context-window override set via [`OpenAiConfig::context_window`] or
    /// [`OpenAiProvider::with_context_window`]. Takes precedence over the prefix-match table.
    context_window_override: Option<usize>,
    /// Override which token-limit field to use. `None` means infer from the model name prefix
    /// table via [`CompletionTokens::for_model`].
    completion_tokens_override: Option<CompletionTokensParam>,
    /// Explicit vision-capability override set via [`OpenAiConfig::vision`] or
    /// [`OpenAiProvider::with_vision`]. Takes precedence over the prefix-match table.
    vision_override: Option<bool>,
    /// Name reported by [`LlmProvider::name`]. Defaults to `"openai"`; set the TOML-configured
    /// `name` via [`with_provider_name`](Self::with_provider_name) so that router reputation
    /// tracking and provider selection can distinguish between multiple configured `OpenAI`
    /// instances (#5892).
    provider_name: String,
    /// Set once the endpoint rejected a logprobs request; shared by clones, later calls omit it.
    logprobs_rejected: Arc<AtomicBool>,
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("client", &"<reqwest::Client>")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field("embedding_model", &self.embedding_model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("status_tx", &self.status_tx.is_some())
            .field("usage", &self.usage)
            .field("embed_meter", &self.embed_meter.is_some())
            .field("generation_overrides", &self.generation_overrides)
            .field("forward_output_schema", &self.forward_output_schema)
            .field("output_schema_hint_bytes", &self.output_schema_hint_bytes)
            .field(
                "max_tool_description_bytes",
                &self.max_tool_description_bytes,
            )
            .field("context_window_override", &self.context_window_override)
            .field(
                "completion_tokens_override",
                &self.completion_tokens_override,
            )
            .field("vision_override", &self.vision_override)
            .field("provider_name", &self.provider_name)
            .field("logprobs_rejected", &self.logprobs_rejected)
            .finish()
    }
}

impl Clone for OpenAiProvider {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            api_key: self.api_key.clone(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            max_tokens: self.max_tokens,
            embedding_model: self.embedding_model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            status_tx: self.status_tx.clone(),
            usage: Arc::default(),
            embed_meter: self.embed_meter.clone(),
            generation_overrides: self.generation_overrides.clone(),
            forward_output_schema: self.forward_output_schema,
            output_schema_hint_bytes: self.output_schema_hint_bytes,
            max_tool_description_bytes: self.max_tool_description_bytes,
            context_window_override: self.context_window_override,
            completion_tokens_override: self.completion_tokens_override,
            vision_override: self.vision_override,
            provider_name: self.provider_name.clone(),
            logprobs_rejected: Arc::clone(&self.logprobs_rejected),
        }
    }
}

impl OpenAiProvider {
    /// Create a new provider from an [`OpenAiConfig`].
    #[must_use]
    pub fn new(cfg: OpenAiConfig) -> Self {
        let mut base_url = cfg.base_url;
        while base_url.ends_with('/') {
            base_url.pop();
        }
        Self {
            client: crate::http::llm_client(600),
            api_key: cfg.api_key,
            base_url,
            model: cfg.model,
            max_tokens: cfg.max_tokens,
            embedding_model: cfg.embedding_model,
            reasoning_effort: cfg.reasoning_effort,
            status_tx: None,
            usage: Arc::default(),
            embed_meter: None,
            generation_overrides: None,
            forward_output_schema: false,
            output_schema_hint_bytes: 1024,
            max_tool_description_bytes: usize::MAX,
            context_window_override: cfg.context_window.map(|v| v as usize),
            completion_tokens_override: cfg.completion_tokens_param,
            vision_override: cfg.vision,
            provider_name: "openai".to_owned(),
            logprobs_rejected: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A clone that reads and writes this instance's usage, for a stream that reports its
    /// usage only after the call returned.
    pub(crate) fn sharing_usage_clone(&self) -> Self {
        let mut clone = self.clone();
        clone.usage = Arc::clone(&self.usage);
        clone
    }

    /// Set the name reported by [`LlmProvider::name`].
    ///
    /// Populate this from the TOML-configured `name` field of the `[[llm.providers]]` entry
    /// so that router reputation tracking and generic embed-provider selection can
    /// distinguish between multiple configured `OpenAI` instances. Without this, every
    /// `OpenAiProvider` reports the same literal `"openai"`, which corrupts per-provider
    /// availability tracking and embed routing when more than one `OpenAI` entry is configured.
    #[must_use]
    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.provider_name = name.into();
        self
    }

    /// Override generation parameters (temperature, top-p, frequency/presence penalty).
    #[must_use]
    pub fn with_generation_overrides(mut self, overrides: GenerationOverrides) -> Self {
        if let Some(cap) = overrides.max_tokens {
            self.max_tokens = self.max_tokens.min(cap.get());
        }
        self.generation_overrides = Some(overrides.merged_over(self.generation_overrides.take()));
        self
    }

    /// Enable forwarding of MCP tool output schemas as a description hint.
    ///
    /// `max_description_bytes` caps the combined `base + hint` string. Pass `usize::MAX` for no cap.
    #[must_use]
    pub fn with_output_schema_forwarding(
        mut self,
        enabled: bool,
        hint_bytes: usize,
        max_description_bytes: usize,
    ) -> Self {
        self.forward_output_schema = enabled;
        self.output_schema_hint_bytes = hint_bytes;
        self.max_tool_description_bytes = max_description_bytes;
        self
    }

    /// Replace the underlying HTTP client. Mainly used in tests to inject a mock transport.
    #[must_use]
    pub fn with_client(mut self, client: crate::http::LlmHttp) -> Self {
        self.client = client;
        self
    }

    /// Attach a status event sender so the UI receives retry and fallback notifications.
    #[must_use]
    pub fn with_status_tx(mut self, tx: StatusSender) -> Self {
        self.status_tx = Some(tx);
        self
    }

    /// Override the context-window size reported by [`LlmProvider::context_window`].
    ///
    /// Use this when the model identifier is not yet in the built-in prefix table.
    /// The value takes precedence over the table and the default fallback.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_llm::openai::{OpenAiConfig, OpenAiProvider};
    /// use zeph_llm::provider::LlmProvider;
    ///
    /// let provider = OpenAiProvider::new(OpenAiConfig {
    ///     api_key: "k".into(),
    ///     base_url: "https://api.openai.com/v1".into(),
    ///     model: "custom-model-v1".into(),
    ///     max_tokens: 4096,
    ///     embedding_model: None,
    ///     reasoning_effort: None,
    ///     context_window: None,
    ///     completion_tokens_param: None,
    ///     vision: None,
    /// })
    /// .with_context_window(200_000);
    /// assert_eq!(provider.context_window(), Some(200_000));
    /// ```
    #[must_use]
    pub fn with_context_window(mut self, tokens: usize) -> Self {
        self.context_window_override = Some(tokens);
        self
    }

    /// Override which token-limit parameter is sent in API requests.
    ///
    /// Use this when the model name is not covered by the built-in prefix table and the inferred
    /// field would produce a 400 error.  Mirrors the config-level
    /// [`OpenAiConfig::completion_tokens_param`] field but can also be set after construction.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_llm::openai::{CompletionTokensParam, OpenAiConfig, OpenAiProvider};
    ///
    /// let provider = OpenAiProvider::new(OpenAiConfig {
    ///     api_key: "k".into(),
    ///     base_url: "https://api.openai.com/v1".into(),
    ///     model: "my-ft-reasoner-v1".into(),
    ///     max_tokens: 4096,
    ///     embedding_model: None,
    ///     reasoning_effort: None,
    ///     context_window: None,
    ///     completion_tokens_param: None,
    ///     vision: None,
    /// })
    /// .with_completion_tokens_param(CompletionTokensParam::MaxCompletionTokens);
    /// ```
    #[must_use]
    pub fn with_completion_tokens_param(mut self, param: CompletionTokensParam) -> Self {
        self.completion_tokens_override = Some(param);
        self
    }

    /// Override the vision-capability value reported by [`LlmProvider::supports_vision`].
    ///
    /// Use this for models the built-in prefix table does not recognise — most commonly
    /// arbitrary `type = "compatible"` endpoints, whose model names carry no `OpenAI` naming
    /// convention and therefore fail safe to `false`. Also usable to force a known table
    /// entry off. Mirrors the config-level [`OpenAiConfig::vision`] field but can also be
    /// set after construction.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_llm::openai::{OpenAiConfig, OpenAiProvider};
    /// use zeph_llm::provider::LlmProvider;
    ///
    /// let provider = OpenAiProvider::new(OpenAiConfig {
    ///     api_key: "k".into(),
    ///     base_url: "http://localhost:8000/v1".into(),
    ///     model: "my-local-vision-model".into(),
    ///     max_tokens: 4096,
    ///     embedding_model: None,
    ///     reasoning_effort: None,
    ///     context_window: None,
    ///     completion_tokens_param: None,
    ///     vision: None,
    /// })
    /// .with_vision(true);
    /// assert!(provider.supports_vision());
    /// ```
    #[must_use]
    pub fn with_vision(mut self, supported: bool) -> Self {
        self.vision_override = Some(supported);
        self
    }

    /// Apply a `reasoning_effort` override at runtime, replacing the value set at construction.
    ///
    /// Called by the restore path after a provider switch so that a persisted `reasoning_effort`
    /// value (e.g. `"high"`) is reflected in all outgoing requests for this session.
    /// Pass `None` to clear a previously-set effort level.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_llm::openai::{OpenAiConfig, OpenAiProvider};
    ///
    /// let mut provider = OpenAiProvider::new(OpenAiConfig {
    ///     api_key: "k".into(),
    ///     base_url: "https://api.openai.com/v1".into(),
    ///     model: "o3".into(),
    ///     max_tokens: 8192,
    ///     embedding_model: None,
    ///     reasoning_effort: None,
    ///     context_window: None,
    ///     completion_tokens_param: None,
    ///     vision: None,
    /// });
    /// provider.set_reasoning_effort(Some("high".into()));
    /// ```
    pub fn set_reasoning_effort(&mut self, effort: Option<String>) {
        if let Some(ref v) = effort
            && !matches!(v.as_str(), "low" | "medium" | "high")
        {
            tracing::warn!(
                value = v,
                "ignoring unknown reasoning_effort value — expected low|medium|high"
            );
            return;
        }
        self.reasoning_effort = effort;
    }

    /// Resolve which [`CompletionTokens`] variant to use for this request.
    ///
    /// Resolution order:
    /// 1. Explicit override set via [`OpenAiConfig::completion_tokens_param`] or
    ///    [`Self::with_completion_tokens_param`].
    /// 2. Built-in prefix table via [`CompletionTokens::for_model`].
    fn completion_tokens(&self) -> CompletionTokens {
        match self.completion_tokens_override {
            Some(CompletionTokensParam::MaxCompletionTokens) => {
                CompletionTokens::MaxCompletionTokens {
                    max_completion_tokens: self.max_tokens,
                }
            }
            Some(CompletionTokensParam::MaxTokens) => CompletionTokens::MaxTokens {
                max_tokens: self.max_tokens,
            },
            None => CompletionTokens::for_model(&self.model, self.max_tokens),
        }
    }

    /// Extract generation override parameters as a flat tuple.
    ///
    /// Returns `(temperature, top_p, frequency_penalty, presence_penalty)`.
    /// All values are `None` when no override is set.
    fn generation_params(&self) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
        self.generation_overrides.as_ref().map_or_default(|ov| {
            (
                ov.temperature,
                ov.top_p,
                ov.frequency_penalty,
                ov.presence_penalty,
            )
        })
    }

    /// Derive a filesystem-safe cache slug from the provider's base URL: host, port and path.
    ///
    /// Only ASCII alphanumeric characters and underscores are kept to prevent
    /// path traversal via unusual base URLs.
    #[must_use]
    pub fn cache_slug(&self) -> String {
        endpoint_cache_slug(&self.base_url)
    }

    /// Fetch the list of available models from GET `{base_url}/models` and cache them.
    ///
    /// # Errors
    ///
    /// Returns an error if the API request fails.
    #[tracing::instrument(name = "llm.openai.list_models_remote", skip_all)]
    pub async fn list_models_remote(
        &self,
    ) -> Result<Vec<crate::model_cache::RemoteModelInfo>, LlmError> {
        let url = format!("{}/models", self.base_url);
        let resp = send_with_retry(
            "OpenAI",
            MAX_RETRIES,
            self.client.request_timeout(),
            self.status_tx.as_ref(),
            None,
            || self.client.get(&url).bearer_auth(&self.api_key).send(),
        )
        .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = crate::http::read_body(resp).await.unwrap_or_default();
            return Err(crate::http::api_failure("openai", status, &body));
        }

        let page: serde_json::Value = crate::http::read_json(resp).await?;
        let models: Vec<crate::model_cache::RemoteModelInfo> = page
            .get("data")
            .and_then(|v| v.as_array())
            .map_or_default(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let id = item.get("id")?.as_str()?.to_string();
                        let created_at = item.get("created").and_then(serde_json::Value::as_i64);
                        Some(crate::model_cache::RemoteModelInfo {
                            display_name: id.clone(),
                            id,
                            context_window: None,
                            created_at,
                        })
                    })
                    .collect()
            });

        let slug = self.cache_slug();
        let cache = crate::model_cache::ModelCache::for_slug(&slug);
        cache.save(&models).await?;
        Ok(models)
    }

    fn store_cache_usage(&self, usage: &OpenAiUsage) {
        self.usage.record(Some(usage.into()));
    }

    #[tracing::instrument(name = "llm.openai.send_request", skip_all)]
    async fn send_request_once(
        &self,
        messages: &[Message],
        logprobs: bool,
    ) -> Result<(String, Option<f64>), LlmError> {
        let reasoning_effort = self.reasoning_effort.as_deref();

        let (temperature, top_p, frequency_penalty, presence_penalty) = self.generation_params();

        let response = if has_image_parts(messages) {
            let vision_messages = convert_messages_vision(messages);
            let body = VisionChatRequest {
                model: &self.model,
                messages: vision_messages,
                completion_tokens: self.completion_tokens(),
                stream: false,
                reasoning_effort,
                temperature,
                top_p,
                frequency_penalty,
                presence_penalty,
                logprobs,
                stream_options: None,
            };
            self.post_chat_completions(&body).await?
        } else {
            let api_messages = convert_messages(messages);
            let body = ChatRequest {
                model: &self.model,
                messages: &api_messages,
                completion_tokens: self.completion_tokens(),
                stream: false,
                reasoning_effort,
                temperature,
                top_p,
                frequency_penalty,
                presence_penalty,
                logprobs,
                stream_options: None,
            };
            self.post_chat_completions(&body).await?
        };

        let text = crate::http::check_response(response, "openai").await?;

        let resp: OpenAiChatResponse = serde_json::from_str(&text)?;

        if let Some(ref usage) = resp.usage {
            self.store_cache_usage(usage);
        }

        let empty = || LlmError::EmptyResponse {
            provider: "openai".into(),
        };
        let choice = resp.choices.into_iter().next().ok_or_else(empty)?;
        let entropy = choice.logprobs.as_ref().and_then(ChatLogprobs::mean_nll);
        check_refusal_field(&self.provider_name, choice.message.refusal.as_deref())?;
        Ok((choice.message.content.ok_or_else(empty)?, entropy))
    }

    /// Sends a non-streaming chat request, optionally asking for token logprobs.
    ///
    /// When the endpoint rejects the logprobs request, retries once without it and latches
    /// the rejection so later calls skip the parameter.
    async fn send_request(
        &self,
        messages: &[Message],
        want_logprobs: bool,
    ) -> Result<(String, Option<f64>), LlmError> {
        let logprobs = want_logprobs && !self.logprobs_rejected.load(Ordering::Relaxed);
        match self.send_request_once(messages, logprobs).await {
            Err(e) if logprobs && crate::provider::is_logprobs_rejection(&e) => {
                let out = self.send_request_once(messages, false).await?;
                if !self.logprobs_rejected.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        provider = %self.provider_name,
                        "endpoint rejected logprobs; CoE intra-entropy disabled for this provider"
                    );
                }
                Ok(out)
            }
            other => other,
        }
    }

    #[tracing::instrument(name = "llm.openai.send_stream_request", skip_all)]
    async fn send_stream_request(
        &self,
        messages: &[Message],
    ) -> Result<reqwest::Response, LlmError> {
        let api_messages = convert_messages(messages);
        let reasoning_effort = self.reasoning_effort.as_deref();

        let (temperature, top_p, frequency_penalty, presence_penalty) = self.generation_params();

        let body = ChatRequest {
            model: &self.model,
            messages: &api_messages,
            completion_tokens: self.completion_tokens(),
            stream: true,
            reasoning_effort,
            temperature,
            top_p,
            frequency_penalty,
            presence_penalty,
            logprobs: false,
            stream_options: StreamOptions::for_stream(true),
        };

        let response = self.post_chat_completions(&body).await?;

        let status = response.status();

        if !status.is_success() {
            let text = crate::http::read_body(response).await?;
            crate::http::log_api_error_body("openai", status, &text);
            return Err(crate::http::map_error_response(status, &text, "openai"));
        }

        Ok(response)
    }

    /// Builds an authenticated POST request with `Content-Type: application/json`.
    fn openai_post(&self, url: String) -> reqwest::RequestBuilder {
        self.client
            .post(url)
            .bearer_auth(&self.api_key)
            .header("Content-Type", "application/json")
    }

    /// POSTs `body` to the embeddings endpoint under the shared retry policy.
    ///
    /// No usage tracker: an embedding must not clear the usage of the last chat response.
    async fn post_embeddings<B: serde::Serialize + Sync>(
        &self,
        body: &B,
    ) -> Result<reqwest::Response, LlmError> {
        send_with_retry(
            "OpenAI",
            MAX_RETRIES,
            self.client.request_timeout(),
            self.status_tx.as_ref(),
            None,
            || {
                self.openai_post(format!("{}/embeddings", self.base_url))
                    .json(body)
                    .send()
            },
        )
        .await
    }

    fn report_embed_usage(&self, model: &str, usage: Option<EmbeddingUsage>, started: Instant) {
        if let Some(meter) = &self.embed_meter {
            meter.report(&self.provider_name, model, usage, started);
        }
    }

    /// POSTs `body` to the chat-completions endpoint under the shared retry policy.
    async fn post_chat_completions<B: serde::Serialize + Sync>(
        &self,
        body: &B,
    ) -> Result<reqwest::Response, LlmError> {
        send_with_retry(
            "OpenAI",
            MAX_RETRIES,
            self.client.request_timeout(),
            self.status_tx.as_ref(),
            Some(&self.usage),
            || {
                self.openai_post(format!("{}/chat/completions", self.base_url))
                    .json(body)
                    .send()
            },
        )
        .await
    }
}

impl LlmProvider for OpenAiProvider {
    /// Returns the context-window size for the configured model.
    ///
    /// Resolution order:
    /// 1. Explicit override set via [`OpenAiConfig::context_window`] or [`Self::with_context_window`].
    /// 2. Built-in prefix table for well-known `OpenAI` model families.
    /// 3. Default fallback of `128_000` tokens for unrecognised models, so callers always receive
    ///    a usable value rather than `None`.
    fn context_window(&self) -> Option<usize> {
        if let Some(override_size) = self.context_window_override {
            return Some(override_size);
        }
        if self.model.starts_with("gpt-4o") || self.model.starts_with("gpt-4") {
            Some(128_000)
        } else if self.model.starts_with("gpt-3.5") {
            Some(16_385)
        } else if self.model.starts_with("gpt-5") {
            Some(1_000_000)
        } else if starts_with_o_digit(&self.model) {
            Some(200_000)
        } else {
            // Unknown model: fall back to 128k so callers always get a usable budget.
            Some(128_000)
        }
    }

    #[tracing::instrument(
        name = "llm.chat",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier())
    )]
    async fn chat(&self, messages: &[Message]) -> Result<String, LlmError> {
        Ok(self.send_request(messages, false).await?.0)
    }

    async fn chat_with_extras(
        &self,
        messages: &[Message],
    ) -> Result<(String, ChatExtras), LlmError> {
        let (text, entropy) = self.send_request(messages, true).await?;
        Ok((text, ChatExtras { entropy }))
    }

    #[tracing::instrument(
        name = "llm.chat_stream",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier())
    )]
    async fn chat_stream(&self, messages: &[Message]) -> Result<ChatStream, LlmError> {
        let response = self.send_stream_request(messages).await?;
        Ok(openai_sse_to_stream(
            response,
            &self.provider_name,
            Some(Arc::clone(&self.usage)),
        ))
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    #[tracing::instrument(
        name = "llm.embed",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier())
    )]
    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        use crate::embed::truncate_for_embed;

        let model = self
            .embedding_model
            .as_deref()
            .ok_or(LlmError::EmbedUnsupported {
                provider: "openai".into(),
            })?;

        let text = truncate_for_embed(text);
        let body = EmbeddingRequest {
            input: &text,
            model,
        };

        let started = Instant::now();
        let response = self.post_embeddings(&body).await?;

        let (status, body_text) = crate::http::read_response_body(response).await?;

        if !status.is_success() {
            crate::http::log_api_error_body("openai", status, &body_text);
            if status == reqwest::StatusCode::BAD_REQUEST {
                return Err(LlmError::invalid_input_from_body("openai", &body_text));
            }
            return Err(LlmError::api_error("openai", status.as_u16(), &body_text));
        }

        let resp: EmbeddingResponse = serde_json::from_str(&body_text)?;
        self.report_embed_usage(model, resp.usage, started);

        resp.data
            .first()
            .map(|d| d.embedding.clone())
            .ok_or(LlmError::EmptyResponse {
                provider: "openai".into(),
            })
    }

    #[tracing::instrument(
        name = "llm.embed_batch",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier())
    )]
    async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, LlmError> {
        use crate::embed::truncate_for_embed;

        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let model = self
            .embedding_model
            .as_deref()
            .ok_or(LlmError::EmbedUnsupported {
                provider: "openai".into(),
            })?;

        let truncated: Vec<std::borrow::Cow<'_, str>> =
            texts.iter().map(|t| truncate_for_embed(t)).collect();
        let refs: Vec<&str> = truncated.iter().map(std::convert::AsRef::as_ref).collect();

        let body = EmbeddingBatchRequest { model, input: refs };

        let started = Instant::now();
        let response = self.post_embeddings(&body).await?;

        let (status, body_text) = crate::http::read_response_body(response).await?;

        if !status.is_success() {
            crate::http::log_api_error_body("openai", status, &body_text);
            if status == reqwest::StatusCode::BAD_REQUEST {
                return Err(LlmError::invalid_input_from_body("openai", &body_text));
            }
            return Err(LlmError::api_error("openai", status.as_u16(), &body_text));
        }

        let resp: EmbeddingResponse = serde_json::from_str(&body_text)?;
        self.report_embed_usage(model, resp.usage, started);

        if resp.data.len() != texts.len() {
            return Err(LlmError::Other(format!(
                "OpenAI returned {} embeddings for {} inputs",
                resp.data.len(),
                texts.len()
            )));
        }

        // Sort by index to guarantee order even if the API ever returns out of order.
        let mut data = resp.data;
        data.sort_unstable_by_key(|d| d.index);

        Ok(data.into_iter().map(|d| d.embedding).collect())
    }

    fn supports_embeddings(&self) -> bool {
        self.embedding_model.is_some()
    }

    fn name(&self) -> &str {
        &self.provider_name
    }

    fn model_identifier(&self) -> &str {
        &self.model
    }

    fn list_models(&self) -> Vec<String> {
        vec![self.model.clone()]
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
        let reasoning_effort = self.reasoning_effort.as_deref();
        let (temperature, top_p, frequency_penalty, presence_penalty) = self.generation_params();

        if !tools.is_empty() {
            let api_messages = convert_messages_structured(messages);
            let descriptions: Vec<String> = tools
                .iter()
                .map(|t| {
                    build_tool_description(
                        &t.description,
                        t.output_schema.as_ref(),
                        self.forward_output_schema,
                        self.output_schema_hint_bytes,
                        self.max_tool_description_bytes,
                        t.name.as_str(),
                    )
                })
                .collect();
            let api_tools: Vec<OpenAiTool<'_>> = tools
                .iter()
                .zip(descriptions.iter())
                .map(|(t, desc)| OpenAiTool {
                    r#type: "function",
                    function: OpenAiFunction {
                        name: t.name.as_str(),
                        description: desc.as_str(),
                        parameters: prepare_tool_params(&t.parameters),
                    },
                })
                .collect();
            let body = ToolChatRequest {
                model: &self.model,
                messages: &api_messages,
                completion_tokens: self.completion_tokens(),
                tools: &api_tools,
                reasoning_effort,
                temperature,
                top_p,
                frequency_penalty,
                presence_penalty,
                logprobs: false,
            };
            return serde_json::to_value(&body)
                .unwrap_or_else(|e| serde_json::json!({ "serialization_error": e.to_string() }));
        }

        if has_image_parts(messages) {
            let vision_messages = convert_messages_vision(messages);
            let body = VisionChatRequest {
                model: &self.model,
                messages: vision_messages,
                completion_tokens: self.completion_tokens(),
                stream,
                reasoning_effort,
                temperature,
                top_p,
                frequency_penalty,
                presence_penalty,
                logprobs: false,
                stream_options: StreamOptions::for_stream(stream),
            };
            return serde_json::to_value(&body)
                .unwrap_or_else(|e| serde_json::json!({ "serialization_error": e.to_string() }));
        }

        let api_messages = convert_messages(messages);
        let body = ChatRequest {
            model: &self.model,
            messages: &api_messages,
            completion_tokens: self.completion_tokens(),
            stream,
            reasoning_effort,
            temperature,
            top_p,
            frequency_penalty,
            presence_penalty,
            logprobs: false,
            stream_options: StreamOptions::for_stream(stream),
        };
        serde_json::to_value(&body)
            .unwrap_or_else(|e| serde_json::json!({ "serialization_error": e.to_string() }))
    }

    fn supports_structured_output(&self) -> bool {
        true
    }

    async fn chat_typed<T>(&self, messages: &[Message]) -> Result<T, LlmError>
    where
        T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static,
        Self: Sized,
    {
        let (raw_schema, _) = crate::provider::cached_schema::<T>()?;
        let mut schema_value = raw_schema;
        inline_refs_openai(&mut schema_value, 8);
        normalize_for_openai_strict(&mut schema_value, 16);
        let type_name = crate::provider::short_type_name::<T>();

        let api_messages = convert_messages(messages);
        let body = TypedChatRequest {
            model: &self.model,
            messages: &api_messages,
            completion_tokens: self.completion_tokens(),
            response_format: ResponseFormat {
                r#type: "json_schema",
                json_schema: JsonSchemaFormat {
                    name: type_name,
                    schema: schema_value,
                    strict: true,
                },
            },
        };

        let response = self.post_chat_completions(&body).await?;

        let text = crate::http::check_response(response, "openai").await?;

        let resp: OpenAiChatResponse = serde_json::from_str(&text)?;

        if let Some(ref usage) = resp.usage {
            self.store_cache_usage(usage);
        }

        let message = resp.choices.first().map(|c| &c.message);
        check_refusal_field(
            &self.provider_name,
            message.and_then(|m| m.refusal.as_deref()),
        )?;
        let content =
            message
                .and_then(|m| m.content.as_deref())
                .ok_or(LlmError::EmptyResponse {
                    provider: "openai".into(),
                })?;

        serde_json::from_str::<T>(content).map_err(|e| LlmError::StructuredParse(e.to_string()))
    }

    /// Returns whether the configured model accepts image input.
    ///
    /// Resolution order:
    /// 1. Explicit override set via [`OpenAiConfig::vision`] or [`Self::with_vision`].
    /// 2. Built-in prefix table for well-known vision-capable `OpenAI` model families.
    /// 3. `false` for any unrecognised model — unlike [`Self::context_window`], there is no
    ///    default-guess fallback here. An arbitrary `type = "compatible"` endpoint (Together AI,
    ///    local vLLM, etc.) has a model name with no `OpenAI` naming convention to match against,
    ///    so assuming vision support would risk silently sending an image the model cannot
    ///    process (same fail-safe philosophy as `OllamaProvider::supports_vision`, #6377/#6411).
    fn supports_vision(&self) -> bool {
        if let Some(supported) = self.vision_override {
            return supported;
        }
        model_supports_vision(&self.model)
    }

    fn supports_tool_use(&self) -> bool {
        true
    }

    #[tracing::instrument(
        name = "llm.chat_with_tools",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier(), tool_count = tools.len())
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
        fields(provider = self.name(), model = self.model_identifier(), tool_count = tools.len())
    )]
    async fn chat_with_tools_extras(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<(ChatResponse, ChatExtras), LlmError> {
        let (response, entropy) = self.chat_with_tools_inner(messages, tools, true).await?;
        Ok((response, ChatExtras { entropy }))
    }
}

impl OpenAiProvider {
    async fn post_tool_request(
        &self,
        body: &ToolChatRequest<'_>,
    ) -> Result<(reqwest::StatusCode, String), LlmError> {
        let response = self.post_chat_completions(body).await?;
        crate::http::read_response_body(response).await
    }

    /// Tool-aware chat returning the response and, when requested and reported, the mean
    /// negative log-probability of the generated tokens.
    ///
    /// A `logprobs` 400 that is not a context-length error is retried once without the
    /// parameter; the rejection is latched only when that retry succeeds.
    async fn chat_with_tools_inner(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        want_logprobs: bool,
    ) -> Result<(ChatResponse, Option<f64>), LlmError> {
        let api_messages = convert_messages_structured(messages);
        let reasoning_effort = self.reasoning_effort.as_deref();

        let descriptions: Vec<String> = tools
            .iter()
            .map(|t| {
                build_tool_description(
                    &t.description,
                    t.output_schema.as_ref(),
                    self.forward_output_schema,
                    self.output_schema_hint_bytes,
                    self.max_tool_description_bytes,
                    t.name.as_str(),
                )
            })
            .collect();
        let api_tools: Vec<OpenAiTool> = tools
            .iter()
            .zip(descriptions.iter())
            .map(|(t, desc)| OpenAiTool {
                r#type: "function",
                function: OpenAiFunction {
                    name: t.name.as_str(),
                    description: desc.as_str(),
                    parameters: prepare_tool_params(&t.parameters),
                },
            })
            .collect();

        let (temperature, top_p, frequency_penalty, presence_penalty) = self.generation_params();
        let mut body = ToolChatRequest {
            model: &self.model,
            messages: &api_messages,
            completion_tokens: self.completion_tokens(),
            tools: &api_tools,
            reasoning_effort,
            temperature,
            top_p,
            frequency_penalty,
            presence_penalty,
            logprobs: want_logprobs && !self.logprobs_rejected.load(Ordering::Relaxed),
        };

        let (mut status, mut text) = self.post_tool_request(&body).await?;
        if body.logprobs
            && status == reqwest::StatusCode::BAD_REQUEST
            && !crate::error::body_is_context_length_error(&text)
        {
            body.logprobs = false;
            (status, text) = self.post_tool_request(&body).await?;
            if status.is_success() && !self.logprobs_rejected.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    provider = %self.provider_name,
                    "endpoint rejected logprobs on the tool path; CoE intra-entropy disabled for this provider"
                );
            }
        }

        if status == reqwest::StatusCode::BAD_REQUEST {
            crate::http::log_api_error_body("openai", status, &text);
            let safe_text = crate::error::sanitize_provider_text(
                &text,
                crate::error::ApiErrorDetail::MAX_MESSAGE_CHARS,
            );
            if crate::error::body_is_context_length_error(&text) {
                return Err(LlmError::ContextLengthExceeded);
            }
            if self.reasoning_effort.is_some()
                && crate::error::body_is_reasoning_effort_tools_incompatible(&text)
            {
                return Err(LlmError::ModelCapabilityMismatch {
                    provider: self.name().to_owned(),
                    message: format!(
                        "model '{}' does not support `reasoning_effort` together with tool \
                         calls on the Chat Completions API (OpenAI requires the /v1/responses \
                         endpoint for this combination, which Zeph does not yet support). Unset \
                         `reasoning_effort` for this provider in config.toml, or use a different \
                         model for tool-calling turns. Original error: {safe_text}",
                        self.model
                    ),
                });
            }
            return Err(LlmError::InvalidInput {
                provider: self.name().to_owned(),
                message: safe_text,
            });
        }

        if !status.is_success() {
            crate::http::log_api_error_body("openai", status, &text);
            return Err(LlmError::api_error("openai", status.as_u16(), &text));
        }

        self.decode_tool_chat_response_with_entropy(&text, &self.provider_name)
    }

    /// Decode a raw tool-chat JSON response body into a [`ChatResponse`].
    ///
    /// Records usage via `store_cache_usage`.  Pass `provider_name` so that
    /// `EmptyResponse` errors carry the correct provider label.
    pub(crate) fn decode_tool_chat_response(
        &self,
        text: &str,
        provider_name: &str,
    ) -> Result<ChatResponse, LlmError> {
        Ok(self
            .decode_tool_chat_response_with_entropy(text, provider_name)?
            .0)
    }

    /// Like [`decode_tool_chat_response`](Self::decode_tool_chat_response), additionally
    /// returning the mean negative log-probability when the body carries `logprobs`.
    fn decode_tool_chat_response_with_entropy(
        &self,
        text: &str,
        provider_name: &str,
    ) -> Result<(ChatResponse, Option<f64>), LlmError> {
        let resp: ToolChatResponse = serde_json::from_str(text)?;

        if let Some(ref usage) = resp.usage {
            self.store_cache_usage(usage);
        }

        let choice = resp
            .choices
            .into_iter()
            .next()
            .ok_or(LlmError::EmptyResponse {
                provider: provider_name.into(),
            })?;
        let entropy = choice.logprobs.as_ref().and_then(ChatLogprobs::mean_nll);
        check_refusal_field(provider_name, choice.message.refusal.as_deref())?;

        if let Some(tool_calls) = choice.message.tool_calls
            && !tool_calls.is_empty()
        {
            let text = if choice.message.content.is_empty() {
                None
            } else {
                Some(choice.message.content)
            };
            let calls = tool_calls
                .into_iter()
                .map(|tc| {
                    let input = serde_json::from_str(&tc.function.arguments)
                        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
                    ToolUseRequest {
                        id: tc.id,
                        name: tc.function.name.into(),
                        input,
                    }
                })
                .collect();
            return Ok((ChatResponse::tool_use(text, calls), entropy));
        }

        // Inject truncation marker when finish_reason is "length" so the agent loop
        // can detect MaxTokens stop reason without touching ChatResponse structure.
        let content = if choice.finish_reason.as_deref() == Some("length") {
            let truncation_marker = crate::provider::MAX_TOKENS_TRUNCATION_MARKER;
            if choice.message.content.is_empty() {
                format!(
                    "[Response truncated: {truncation_marker}. Please reduce the request scope.]"
                )
            } else {
                format!(
                    "{}\n[Response truncated: {truncation_marker}.]",
                    choice.message.content
                )
            }
        } else {
            choice.message.content
        };
        Ok((ChatResponse::text(content), entropy))
    }

    /// Build a serialized `TypedChatRequest` body for `chat_typed`.
    ///
    /// Extracts and normalises the JSON Schema for `T`, wraps it in
    /// `response_format: json_schema`, and returns the raw bytes ready for an
    /// HTTP POST body.
    ///
    /// # Errors
    ///
    /// Returns [`LlmError::StructuredParse`] if schema extraction or serialisation fails.
    pub(crate) fn build_typed_chat_body<T>(&self, messages: &[Message]) -> Result<Vec<u8>, LlmError>
    where
        T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static,
    {
        let (raw_schema, _) = crate::provider::cached_schema::<T>()?;
        let mut schema_value = raw_schema;
        inline_refs_openai(&mut schema_value, 8);
        normalize_for_openai_strict(&mut schema_value, 16);
        let type_name = crate::provider::short_type_name::<T>();

        let api_messages = convert_messages(messages);
        let body = TypedChatRequest {
            model: &self.model,
            messages: &api_messages,
            completion_tokens: self.completion_tokens(),
            response_format: ResponseFormat {
                r#type: "json_schema",
                json_schema: JsonSchemaFormat {
                    name: type_name,
                    schema: schema_value,
                    strict: true,
                },
            },
        };

        serde_json::to_vec(&body).map_err(|e| LlmError::StructuredParse(e.to_string()))
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OpenAiContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrlDetail },
}

#[derive(Debug, Serialize)]
struct ImageUrlDetail {
    url: String,
}

#[derive(Serialize)]
struct VisionApiMessage {
    role: String,
    content: Vec<OpenAiContentPart>,
}

#[derive(Serialize)]
struct VisionChatRequest<'a> {
    model: &'a str,
    messages: Vec<VisionApiMessage>,
    #[serde(flatten)]
    completion_tokens: CompletionTokens,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frequency_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presence_penalty: Option<f64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    logprobs: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
}

fn has_image_parts<'a>(messages: impl Into<AgentVisible<'a>>) -> bool {
    messages
        .into()
        .iter()
        .any(|m| m.parts.iter().any(|p| matches!(p, MessagePart::Image(_))))
}

fn convert_messages_vision<'a>(messages: impl Into<AgentVisible<'a>>) -> Vec<VisionApiMessage> {
    messages
        .into()
        .iter()
        .map(|msg| {
            let role = match msg.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            let has_images = msg.parts.iter().any(|p| matches!(p, MessagePart::Image(_)));
            if has_images {
                let mut parts = Vec::new();
                let text_str = msg.plain_text_with_turn_context();
                if !text_str.is_empty() {
                    parts.push(OpenAiContentPart::Text { text: text_str });
                }
                for part in &msg.parts {
                    if let Some(img) = part.as_image() {
                        let b64 = STANDARD.encode(&img.data);
                        parts.push(OpenAiContentPart::ImageUrl {
                            image_url: ImageUrlDetail {
                                url: format!("data:{};base64,{b64}", img.mime_type),
                            },
                        });
                    }
                }
                if parts.is_empty() {
                    parts.push(OpenAiContentPart::Text {
                        text: msg.to_request_text().into_owned(),
                    });
                }
                VisionApiMessage {
                    role: role.to_owned(),
                    content: parts,
                }
            } else {
                VisionApiMessage {
                    role: role.to_owned(),
                    content: vec![OpenAiContentPart::Text {
                        text: msg.to_request_text().into_owned(),
                    }],
                }
            }
        })
        .collect()
}

fn convert_messages<'a>(messages: impl Into<AgentVisible<'a>>) -> Vec<ApiMessage<'a>> {
    messages
        .into()
        .iter()
        .map(|msg| {
            let role = match msg.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            ApiMessage {
                role,
                content: msg.to_request_text(),
            }
        })
        .collect()
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [ApiMessage<'a>],
    #[serde(flatten)]
    completion_tokens: CompletionTokens,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frequency_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presence_penalty: Option<f64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    logprobs: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

impl StreamOptions {
    /// OpenAI-compatible servers report the usage of a stream only when asked.
    fn for_stream(stream: bool) -> Option<Self> {
        stream.then_some(Self {
            include_usage: true,
        })
    }
}

#[derive(Serialize)]
struct ApiMessage<'a> {
    role: &'a str,
    content: std::borrow::Cow<'a, str>,
}

#[derive(Deserialize)]
struct OpenAiChatResponse {
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Deserialize)]
pub(crate) struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
}

impl From<&OpenAiUsage> for ResponseUsage {
    fn from(usage: &OpenAiUsage) -> Self {
        let cached = usage
            .prompt_tokens_details
            .as_ref()
            .map_or(0, |d| d.cached_tokens);
        let reasoning = usage
            .completion_tokens_details
            .as_ref()
            .map_or(0, |d| d.reasoning_tokens);
        tracing::debug!(
            prompt_tokens = usage.prompt_tokens,
            cached_tokens = cached,
            completion_tokens = usage.completion_tokens,
            reasoning_tokens = reasoning,
            "OpenAI API usage"
        );
        Self::from_openai_counters(
            usage.prompt_tokens,
            usage.completion_tokens,
            cached,
            reasoning,
        )
    }
}

#[derive(Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Deserialize)]
struct CompletionTokensDetails {
    /// Reasoning tokens are a subset of `completion_tokens`; do not add to cost.
    #[serde(default)]
    reasoning_tokens: u64,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
    #[serde(default)]
    logprobs: Option<ChatLogprobs>,
}

#[derive(Deserialize)]
struct ChatLogprobs {
    #[serde(default)]
    content: Option<Vec<TokenLogprob>>,
}

#[derive(Deserialize)]
struct TokenLogprob {
    logprob: f64,
}

impl ChatLogprobs {
    fn mean_nll(&self) -> Option<f64> {
        crate::provider::mean_negative_logprob(self.content.iter().flatten().map(|t| t.logprob))
    }
}

#[derive(Deserialize)]
struct ChatMessage {
    // `None` for a refusal (`content: null`): the reply is billed but is not an answer.
    content: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
}

#[derive(Serialize)]
struct OpenAiTool<'a> {
    r#type: &'a str,
    function: OpenAiFunction<'a>,
}

#[derive(Serialize)]
struct OpenAiFunction<'a> {
    name: &'a str,
    description: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct ToolChatRequest<'a> {
    model: &'a str,
    messages: &'a [StructuredApiMessage],
    #[serde(flatten)]
    completion_tokens: CompletionTokens,
    tools: &'a [OpenAiTool<'a>],
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frequency_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presence_penalty: Option<f64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    logprobs: bool,
}

#[derive(Serialize)]
struct StructuredApiMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OpenAiToolCallOut>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<ToolCallId>,
}

#[derive(Serialize)]
struct OpenAiToolCallOut {
    id: ToolCallId,
    r#type: String,
    function: OpenAiFunctionCall,
}

#[derive(Serialize)]
struct OpenAiFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
struct ToolChatResponse {
    choices: Vec<ToolChatChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Deserialize)]
struct ToolChatChoice {
    message: ToolChatMessage,
    #[serde(default)]
    finish_reason: Option<String>,
    #[serde(default)]
    logprobs: Option<ChatLogprobs>,
}

#[derive(Deserialize)]
struct ToolChatMessage {
    #[serde(default, deserialize_with = "deserialize_null_string_as_default")]
    content: String,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAiToolCall>>,
}

#[derive(Deserialize)]
struct OpenAiToolCall {
    id: ToolCallId,
    function: OpenAiToolCallFunction,
}

#[derive(Deserialize)]
struct OpenAiToolCallFunction {
    name: String,
    arguments: String,
}

/// Turn a non-empty `refusal` field into [`LlmError::Refused`], so a declined reply is not read
/// as an empty or partial answer. Call it after recording usage: a refused reply is billed.
pub(crate) fn check_refusal_field(provider: &str, refusal: Option<&str>) -> Result<(), LlmError> {
    let Some(text) = refusal.filter(|t| !t.is_empty()) else {
        return Ok(());
    };
    Err(LlmError::Refused {
        provider: provider.to_owned(),
        category: None,
        explanation: Some(crate::error::sanitize_provider_text(
            text,
            crate::error::ApiErrorDetail::MAX_MESSAGE_CHARS,
        )),
    })
}

fn deserialize_null_string_as_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// Convert an assistant message's parts into a single `StructuredApiMessage`, downgrading any
/// `ToolUse` part whose id is in `orphaned_tool_use` to a text marker instead of a `tool_calls`
/// entry (issue #6781 — mirrors the Claude request builder's `push_tool_use_block`). A single
/// ordered pass over `msg.parts` preserves relative order between downgraded-orphan text and
/// genuine text content.
fn convert_assistant_tool_message(
    msg: &Message,
    orphaned_tool_use: &HashSet<&str>,
) -> StructuredApiMessage {
    let mut text_content = String::new();
    let mut tool_calls: Vec<OpenAiToolCallOut> = Vec::new();
    for part in &msg.parts {
        match part {
            MessagePart::ToolUse { id, name, input } if orphaned_tool_use.contains(id.as_str()) => {
                tracing::warn!(
                    tool_use_id = %id,
                    tool_name = %name,
                    "downgrading unmatched tool_use to text in OpenAI request"
                );
                text_content.push_str(&downgraded_tool_use_text(name, input));
            }
            MessagePart::ToolUse { id, name, input } => {
                tool_calls.push(OpenAiToolCallOut {
                    id: id.clone(),
                    r#type: "function".to_owned(),
                    function: OpenAiFunctionCall {
                        name: name.clone(),
                        arguments: serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned()),
                    },
                });
            }
            other => {
                if let Some(text) = other.as_plain_text() {
                    text_content.push_str(text);
                }
            }
        }
    }

    StructuredApiMessage {
        role: "assistant".to_owned(),
        content: if text_content.is_empty() {
            None
        } else {
            Some(text_content)
        },
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        },
        tool_call_id: None,
    }
}

/// Convert a user message's parts into zero or more `StructuredApiMessage` entries pushed onto
/// `result`: each `ToolResult` becomes a `role: "tool"` message unless its id is in
/// `orphaned_tool_result`, in which case it is downgraded to a plain `role: "user"` text message
/// (issue #6781 — mirrors the Claude request builder's `push_tool_result_block`) instead of a
/// `tool_call_id` the API can never resolve. Non-tool text parts pass through as `"user"`
/// messages, matching the pre-#6781 behaviour.
fn push_user_tool_messages(
    result: &mut Vec<StructuredApiMessage>,
    msg: &Message,
    orphaned_tool_result: &HashSet<&str>,
) {
    for part in &msg.parts {
        match part {
            MessagePart::ToolResult {
                tool_use_id,
                content,
                ..
            } if orphaned_tool_result.contains(tool_use_id.as_str()) => {
                tracing::warn!(
                    tool_use_id = %tool_use_id,
                    "downgrading orphaned tool_result to text in OpenAI request"
                );
                result.push(StructuredApiMessage {
                    role: "user".to_owned(),
                    content: Some(downgraded_tool_result_text(tool_use_id.as_str(), content)),
                    tool_calls: None,
                    tool_call_id: None,
                });
            }
            MessagePart::ToolResult {
                tool_use_id,
                content,
                ..
            } => {
                result.push(StructuredApiMessage {
                    role: "tool".to_owned(),
                    content: Some(content.clone()),
                    tool_calls: None,
                    tool_call_id: Some(tool_use_id.clone()),
                });
            }
            // A runtime note is a `user` message after the `tool` messages: OpenAI-family
            // endpoints require tool messages to directly follow the assistant tool call.
            MessagePart::RuntimeNote { text } => {
                result.push(StructuredApiMessage {
                    role: "user".to_owned(),
                    content: Some(text.clone()),
                    tool_calls: None,
                    tool_call_id: None,
                });
            }
            other => {
                if let Some(text) = other.as_plain_text().filter(|t| !t.is_empty()) {
                    result.push(StructuredApiMessage {
                        role: "user".to_owned(),
                        content: Some(text.to_owned()),
                        tool_calls: None,
                        tool_call_id: None,
                    });
                }
            }
        }
    }
}

fn convert_messages_structured<'a>(
    messages: impl Into<AgentVisible<'a>>,
) -> Vec<StructuredApiMessage> {
    let visible: AgentVisible<'a> = messages.into();
    let mut result = Vec::new();

    for (i, msg) in visible.iter().enumerate() {
        let has_tool_parts = msg.parts.iter().any(|p| {
            matches!(
                p,
                MessagePart::ToolUse { .. } | MessagePart::ToolResult { .. }
            )
        });

        if has_tool_parts {
            // Layer A (zeph_llm::tool_pairing), adjacency-scoped against the immediate
            // neighbour in the agent-visible projection — never a global id set (issue #6781,
            // matching the Claude request builder's #6770 fix). Emission and classification
            // share the same `AgentVisible` view, so a pair straddling a hidden message is
            // classified exactly as it is emitted. `System` messages are skipped by the shared
            // `next_non_system`/`prev_non_system` helpers rather than a raw `idx + 1`/`idx - 1`.
            if msg.role == Role::Assistant {
                result.push(convert_assistant_tool_message(
                    msg,
                    &unmatched_tool_use_ids(msg, visible.next_non_system(i)),
                ));
            } else {
                push_user_tool_messages(
                    &mut result,
                    msg,
                    &unmatched_tool_result_ids(msg, visible.prev_non_system(i)),
                );
            }
        } else {
            let role = match msg.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            result.push(StructuredApiMessage {
                role: role.to_owned(),
                content: Some(msg.to_request_text().into_owned()),
                tool_calls: None,
                tool_call_id: None,
            });
        }
    }

    dedupe_tool_call_ids(&mut result);
    result
}

/// Rewrites colliding `tool_calls[].id` values so every id is unique within the outgoing request.
///
/// Zeph does not mint `tool_call.id` values itself — it replays whatever the upstream model
/// returned as message history on every subsequent turn. Some `OpenAI`-compatible backends
/// derive their id counters relative to their perceived context window; after Focus-based
/// context compaction shrinks what Zeph sends, the backend's counter can reset and re-mint an
/// id that collides with one still present earlier in the still-serialized history (#6501),
/// which the backend then rejects outright. This pass walks the request in order and mints a
/// fresh id for any `tool_calls[].id` that repeats one already seen, then rewrites the matching
/// `tool`-role message's `tool_call_id` (matched in FIFO order per original id) so call/response
/// pairing stays intact. Ids that never collide are left untouched.
fn dedupe_tool_call_ids(messages: &mut [StructuredApiMessage]) {
    let mut seen_ids: HashSet<ToolCallId> = HashSet::new();
    let mut pending: HashMap<ToolCallId, VecDeque<ToolCallId>> = HashMap::new();

    for msg in messages.iter_mut() {
        if let Some(tool_calls) = msg.tool_calls.as_mut() {
            for call in tool_calls.iter_mut() {
                if seen_ids.insert(call.id.clone()) {
                    continue;
                }

                let original_id = call.id.clone();
                let mut new_id = ToolCallId::new(format!("{original_id}-{}", uuid::Uuid::new_v4()));
                while !seen_ids.insert(new_id.clone()) {
                    new_id = ToolCallId::new(format!("{original_id}-{}", uuid::Uuid::new_v4()));
                }
                pending
                    .entry(original_id)
                    .or_default()
                    .push_back(new_id.clone());
                call.id = new_id;
            }
        } else if msg.role == "tool"
            && let Some(original_id) = msg.tool_call_id.clone()
            && let Some(queue) = pending.get_mut(&original_id)
            && let Some(new_id) = queue.pop_front()
        {
            if queue.is_empty() {
                pending.remove(&original_id);
            }
            msg.tool_call_id = Some(new_id);
        }
    }
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    input: &'a str,
    model: &'a str,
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
struct EmbeddingBatchRequest<'a> {
    model: &'a str,
    input: Vec<&'a str>,
}

#[derive(Serialize)]
struct TypedChatRequest<'a> {
    model: &'a str,
    messages: &'a [ApiMessage<'a>],
    #[serde(flatten)]
    completion_tokens: CompletionTokens,
    response_format: ResponseFormat<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum CompletionTokens {
    MaxTokens { max_tokens: u32 },
    MaxCompletionTokens { max_completion_tokens: u32 },
}

impl CompletionTokens {
    fn for_model(model: &str, max_tokens: u32) -> Self {
        // o-series models (o1, o2, o3, o4-mini, …) and gpt-5 require max_completion_tokens;
        // all other models use the legacy max_tokens field.
        if model.starts_with("gpt-5") || starts_with_o_digit(model) {
            Self::MaxCompletionTokens {
                max_completion_tokens: max_tokens,
            }
        } else {
            Self::MaxTokens { max_tokens }
        }
    }
}

fn starts_with_o_digit(model: &str) -> bool {
    let mut chars = model.chars();
    chars.next() == Some('o') && chars.next().is_some_and(|c| c.is_ascii_digit())
}

/// Built-in prefix table of `OpenAI` model families known to accept image input.
///
/// Not exhaustive by design (#6411): fine-tunes and newly-released variants may be missed,
/// in which case [`OpenAiConfig::vision`] / [`OpenAiProvider::with_vision`] is the documented
/// escape hatch. `gpt-3.5*` deliberately does not match — it is text-only.
///
/// Unlike [`CompletionTokens::for_model`], vision support is not uniform across the whole
/// `o`+digit reasoning family: `o1-mini`, `o1-preview`, and `o3-mini` are text-only, while
/// `o1`, `o3`, and `o4-mini` accept images. Reusing [`starts_with_o_digit`] wholesale here
/// would reintroduce the #6411 bug for those three text-only variants, so they are excluded
/// explicitly before falling back to the shared prefix check.
fn model_supports_vision(model: &str) -> bool {
    if model.starts_with("gpt-4o")
        || model.starts_with("gpt-4-turbo")
        || model.starts_with("gpt-4-vision")
        || model.starts_with("gpt-4.1")
        || model.starts_with("gpt-5")
    {
        return true;
    }
    if is_text_only_o_series(model) {
        return false;
    }
    starts_with_o_digit(model)
}

/// `o`+digit reasoning models confirmed text-only (no image input), unlike the rest of the
/// `o`-series family. See [`model_supports_vision`] for why this exclusion exists.
fn is_text_only_o_series(model: &str) -> bool {
    model.starts_with("o1-mini") || model.starts_with("o1-preview") || model.starts_with("o3-mini")
}

#[derive(Serialize)]
struct ResponseFormat<'a> {
    r#type: &'a str,
    json_schema: JsonSchemaFormat<'a>,
}

#[derive(Serialize)]
struct JsonSchemaFormat<'a> {
    name: &'a str,
    schema: serde_json::Value,
    strict: bool,
}

/// Inline all `$ref` references from `$defs` into the schema tree.
fn inline_refs_openai(schema: &mut serde_json::Value, depth: u8) {
    if depth == 0 {
        return;
    }
    let defs = if let Some(obj) = schema.as_object() {
        obj.get("$defs")
            .or_else(|| obj.get("definitions"))
            .cloned()
            .unwrap_or(serde_json::Value::Object(serde_json::Map::default()))
    } else {
        serde_json::Value::Object(serde_json::Map::default())
    };
    inline_refs_openai_inner(schema, &defs, depth);
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$defs");
        obj.remove("definitions");
    }
}

fn inline_refs_openai_inner(schema: &mut serde_json::Value, defs: &serde_json::Value, depth: u8) {
    if depth == 0 {
        return;
    }
    if let Some(obj) = schema.as_object()
        && let Some(ref_val) = obj.get("$ref").and_then(|v| v.as_str())
    {
        let name = ref_val
            .trim_prefix("#/$defs/")
            .trim_prefix("#/definitions/");
        if let Some(resolved) = defs.get(name) {
            let mut resolved = resolved.clone();
            inline_refs_openai_inner(&mut resolved, defs, depth - 1);
            *schema = resolved;
            return;
        }
        *schema = serde_json::json!({"type": "object"});
        return;
    }
    if let Some(obj) = schema.as_object_mut() {
        for v in obj.values_mut() {
            inline_refs_openai_inner(v, defs, depth - 1);
        }
    } else if let Some(arr) = schema.as_array_mut() {
        for v in arr.iter_mut() {
            inline_refs_openai_inner(v, defs, depth - 1);
        }
    }
}

/// Returns `true` when the schema represents an object with no parameters.
///
/// Matches `{"type": "object"}` with absent or empty `properties`.
fn is_empty_params_schema(schema: &serde_json::Value) -> bool {
    schema.get("type").and_then(|t| t.as_str()) == Some("object")
        && schema
            .get("properties")
            .and_then(|p| p.as_object())
            .is_none_or(serde_json::Map::is_empty)
}

/// Prepare tool parameters schema for the `OpenAI` API.
///
/// Returns `None` for empty-parameter tools so the `parameters` field is
/// omitted entirely, avoiding strict-mode 400 errors.  For non-empty schemas,
/// inlines `$ref` definitions and normalizes for strict mode.
fn prepare_tool_params(params: &serde_json::Value) -> Option<serde_json::Value> {
    if is_empty_params_schema(params) {
        return None;
    }
    let mut schema = params.clone();
    inline_refs_openai(&mut schema, 8);
    normalize_for_openai_strict(&mut schema, 16);
    Some(schema)
}

struct OpenAiStrictVisitor;

impl crate::schema::SchemaVisitor for OpenAiStrictVisitor {
    fn visit(&mut self, schema: &mut serde_json::Value) -> bool {
        let Some(obj) = schema.as_object_mut() else {
            return false;
        };
        let remove_keys: &[&str] = &["$schema", "title", "format", "default", "examples", "$id"];
        for key in remove_keys {
            obj.remove(*key);
        }
        let is_object = obj.get("type").and_then(|t| t.as_str()) == Some("object");
        if is_object {
            obj.insert(
                "additionalProperties".to_owned(),
                serde_json::Value::Bool(false),
            );
            let prop_keys: Vec<String> = obj
                .get("properties")
                .and_then(|p| p.as_object())
                .map_or_default(|p| p.keys().cloned().collect());
            if !prop_keys.is_empty() {
                obj.insert(
                    "required".to_owned(),
                    serde_json::Value::Array(
                        prop_keys
                            .into_iter()
                            .map(serde_json::Value::String)
                            .collect(),
                    ),
                );
            }
        }
        true
    }
}

/// Normalize a JSON Schema for `OpenAI` structured output strict mode.
///
/// Requirements:
/// - `additionalProperties: false` on every object
/// - All properties listed in `required`
/// - No `$schema`, `title`, or other non-strict keys at top level
fn normalize_for_openai_strict(schema: &mut serde_json::Value, depth: u8) {
    crate::schema::walk_schema(schema, &mut OpenAiStrictVisitor, depth);
}

#[cfg(test)]
mod message_scrub_tests;
#[cfg(test)]
mod tests;
