// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use zeph_common::ToolCallId;
use zeph_config::providers::DEFAULT_GEMINI_MODEL;

use base64::{Engine, engine::general_purpose::STANDARD};

use crate::error::LlmError;
use crate::provider::ResponseUsage;
use crate::provider::{
    AgentVisible, ChatResponse, ChatStream, GenerationOverrides, LlmProvider, Message, MessagePart,
    Role, ToolDefinition, ToolUseRequest, TurnContextKind,
};
use crate::retry::send_with_retry;
use crate::sse::gemini_sse_to_stream;
use crate::status::StatusSender;
use crate::tool_pairing::{
    downgraded_tool_result_text, downgraded_tool_use_text, unmatched_tool_result_ids,
    unmatched_tool_use_ids,
};
use crate::usage::{EmbedMeter, EmbeddingUsage, UsageTracker};

const MAX_RETRIES: u32 = 3;
const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";

use zeph_config::GeminiThinkingLevel as ThinkingLevel;

/// Documented value that skips validation for a `functionCall` whose signature is not known.
const SKIP_SIGNATURE_VALIDATION: &str = "skip_thought_signature_validator";

/// Bounds the signature store; an evicted call is sent with [`SKIP_SIGNATURE_VALIDATION`].
const MAX_THOUGHT_SIGNATURES: usize = 512;

/// Opaque signature Gemini attaches to a `functionCall`. It has no `Debug`, so it is never logged.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
struct ThoughtSignature(String);

/// Signatures of recent function calls by tool-call id, oldest evicted first.
#[derive(Default)]
struct ThoughtSignatures(parking_lot::Mutex<VecDeque<(ToolCallId, ThoughtSignature)>>);

impl ThoughtSignatures {
    fn record(&self, id: ToolCallId, signature: ThoughtSignature) {
        let mut entries = self.0.lock();
        if entries.len() == MAX_THOUGHT_SIGNATURES {
            entries.pop_front();
        }
        entries.push_back((id, signature));
    }

    fn get(&self, id: &ToolCallId) -> Option<ThoughtSignature> {
        let entries = self.0.lock();
        let found = entries.iter().rev().find(|(known, _)| known == id);
        found.map(|(_, signature)| signature.clone())
    }
}

/// Gemini 3 and later reject a trailing model turn and an unsigned first `functionCall`. Only
/// models still served by an older generation accept both: the API redirects `gemini-2.5-pro`
/// and `gemini-2.5-flash` to Gemini 3, and unknown ids count as current.
fn accepts_prefill_and_unsigned_calls(model: &str) -> bool {
    ["gemini-1.", "gemini-2.0", "gemini-2.5-flash-lite"]
        .iter()
        .any(|prefix| model.starts_with(prefix))
}

/// The API's own call id, or a fresh one when it is missing or empty, or already taken: a repeated
/// id would replay another call's signature and tool name.
fn call_id(
    api_id: Option<ToolCallId>,
    taken: &[ToolUseRequest],
    signatures: &ThoughtSignatures,
) -> ToolCallId {
    api_id
        .filter(|id| {
            !id.as_str().is_empty()
                && taken.iter().all(|call| call.id != *id)
                && signatures.get(id).is_none()
        })
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string().into())
}

pub struct GeminiProvider {
    client: crate::http::NoRedirectClient,
    api_key: String,
    base_url: String,
    model: String,
    max_output_tokens: u32,
    embedding_model: Option<String>,
    /// Shared only with [`Self::sharing_usage_clone`]; a [`Clone`] starts an empty one.
    usage: Arc<UsageTracker>,
    embed_meter: Option<EmbedMeter>,
    generation_overrides: Option<GenerationOverrides>,
    status_tx: Option<StatusSender>,
    thinking_level: Option<ThinkingLevel>,
    thinking_budget: Option<i32>,
    include_thoughts: Option<bool>,
    /// Name reported by [`LlmProvider::name`]. Defaults to `"gemini"`; set the TOML-configured
    /// `name` via [`with_provider_name`](Self::with_provider_name) so that router reputation
    /// tracking and provider selection can distinguish between multiple configured Gemini
    /// instances (#5892).
    provider_name: String,
    /// Shared by clones, so a call recorded by one of them is replayed by all.
    thought_signatures: Arc<ThoughtSignatures>,
}

impl fmt::Debug for GeminiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiProvider")
            .field("client", &"<reqwest::Client>")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("embedding_model", &self.embedding_model)
            .field("usage", &self.usage)
            .field("embed_meter", &self.embed_meter.is_some())
            .field("generation_overrides", &self.generation_overrides)
            .field("status_tx", &self.status_tx.is_some())
            .field("thinking_level", &self.thinking_level)
            .field("thinking_budget", &self.thinking_budget)
            .field("include_thoughts", &self.include_thoughts)
            .field("provider_name", &self.provider_name)
            .field("thought_signatures", &"<redacted>")
            .finish()
    }
}

impl Clone for GeminiProvider {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            api_key: self.api_key.clone(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            max_output_tokens: self.max_output_tokens,
            embedding_model: self.embedding_model.clone(),
            usage: Arc::default(),
            embed_meter: self.embed_meter.clone(),
            generation_overrides: self.generation_overrides.clone(),
            status_tx: self.status_tx.clone(),
            thinking_level: self.thinking_level,
            thinking_budget: self.thinking_budget,
            include_thoughts: self.include_thoughts,
            provider_name: self.provider_name.clone(),
            thought_signatures: Arc::clone(&self.thought_signatures),
        }
    }
}

impl GeminiProvider {
    #[must_use]
    pub fn new(api_key: String, model: String, max_output_tokens: u32) -> Self {
        Self {
            client: crate::http::no_redirect_llm_client(600),
            api_key,
            base_url: DEFAULT_BASE_URL.to_owned(),
            model,
            max_output_tokens,
            embedding_model: None,
            usage: Arc::default(),
            embed_meter: None,
            generation_overrides: None,
            status_tx: None,
            thinking_level: None,
            thinking_budget: None,
            include_thoughts: None,
            provider_name: "gemini".to_owned(),
            thought_signatures: Arc::default(),
        }
    }

    /// Thinking tokens count against `maxOutputTokens`, so a positive budget is added on top.
    fn cap_max_tokens(&mut self, cap: std::num::NonZeroU32) {
        let thinking = self
            .thinking_budget
            .and_then(|b| u32::try_from(b).ok())
            .unwrap_or(0);
        self.max_output_tokens = self
            .max_output_tokens
            .min(thinking.saturating_add(cap.get()));
    }

    /// Set the name reported by [`LlmProvider::name`].
    ///
    /// Populate this from the TOML-configured `name` field of the `[[llm.providers]]` entry
    /// so that router reputation tracking and generic embed-provider selection can
    /// distinguish between multiple configured Gemini instances. Without this, every
    /// `GeminiProvider` reports the same literal `"gemini"`, which corrupts per-provider
    /// availability tracking and embed routing when more than one Gemini entry is configured.
    #[must_use]
    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.provider_name = name.into();
        self
    }

    #[must_use]
    pub fn with_thinking_level(mut self, level: ThinkingLevel) -> Self {
        self.set_thinking_level(Some(level));
        self
    }

    /// Set the thinking budget (tokens) for Gemini 2.5 models.
    ///
    /// Valid values: `-1` (dynamic), `0` (disable), or `1–32768`.
    ///
    /// # Errors
    ///
    /// Returns [`LlmError::InvalidInput`] if `budget` is outside the valid range.
    pub fn with_thinking_budget(mut self, budget: i32) -> Result<Self, LlmError> {
        self.set_thinking_budget(Some(budget))?;
        Ok(self)
    }

    /// Set the thinking level at runtime, in place. Pass `None` to clear it.
    ///
    /// Mirrors [`Self::with_thinking_level`] but mutates in place instead of consuming
    /// `self`, for use by the runtime `/reasoning-effort` command.
    pub fn set_thinking_level(&mut self, level: Option<ThinkingLevel>) {
        self.thinking_level = level;
    }

    /// Set the thinking budget (tokens) at runtime, in place. Pass `None` to clear it.
    ///
    /// Mirrors [`Self::with_thinking_budget`] but mutates in place instead of consuming
    /// `self`, for use by the runtime `/think-tokens` command. Callers implementing "disable"
    /// semantics should pass `Some(0)`, not `None` — `None` means "unset, fall back to the
    /// config default", which could silently re-enable thinking.
    ///
    /// # Errors
    ///
    /// Returns [`LlmError::InvalidInput`] if `Some(budget)` is outside the valid range
    /// `-1` (dynamic), `0` (disable), `1-32768`.
    pub fn set_thinking_budget(&mut self, budget: Option<i32>) -> Result<(), LlmError> {
        if let Some(b) = budget
            && b != -1
            && !(0..=32768).contains(&b)
        {
            return Err(LlmError::InvalidInput {
                provider: "gemini".into(),
                message: format!(
                    "thinking_budget {b} is out of range; valid: -1 (dynamic), 0 (disable), 1-32768"
                ),
            });
        }
        self.thinking_budget = budget;
        Ok(())
    }

    /// Return the currently configured thinking budget (tokens), if any.
    #[must_use]
    pub fn current_thinking_budget(&self) -> Option<i32> {
        self.thinking_budget
    }

    /// Return the currently configured thinking level, if any, as a lowercase string.
    #[must_use]
    pub fn current_reasoning_effort(&self) -> Option<String> {
        self.thinking_level.map(|level| {
            // GeminiThinkingLevel is #[non_exhaustive]; fall back to "medium" rather than
            // fail to compile on a future upstream variant.
            #[expect(clippy::match_same_arms, reason = "with_include_thoughts keeps this narrowly scoped lint exception at the item that requires it")]
            match level {
                ThinkingLevel::Minimal => "minimal",
                ThinkingLevel::Low => "low",
                ThinkingLevel::Medium => "medium",
                ThinkingLevel::High => "high",
                _ => "medium",
            }
            .to_owned()
        })
    }

    #[must_use]
    pub fn with_include_thoughts(mut self, include: bool) -> Self {
        self.include_thoughts = Some(include);
        self
    }

    #[must_use]
    pub fn with_embedding_model(mut self, model: impl Into<String>) -> Self {
        self.embedding_model = Some(model.into()).filter(|s| !s.is_empty());
        self
    }

    #[must_use]
    pub fn with_status_tx(mut self, tx: StatusSender) -> Self {
        self.status_tx = Some(tx);
        self
    }

    pub fn set_status_tx(&mut self, tx: StatusSender) {
        self.status_tx = Some(tx);
    }

    /// Take the request timeout of `client` for this provider's HTTP calls.
    ///
    /// Only the timeout is used: the API key travels in a custom header that reqwest keeps across
    /// hosts, so requests always go through an own client that never follows redirects (#7286).
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_llm::gemini::GeminiProvider;
    /// use zeph_llm::http::llm_client;
    ///
    /// let provider = GeminiProvider::new("key".into(), "gemini-3.6-flash".into(), 1024)
    ///     .with_client(llm_client(60));
    /// ```
    #[must_use]
    pub fn with_client(mut self, client: crate::http::LlmHttp) -> Self {
        self.client = client.into_no_redirect();
        self
    }

    #[must_use]
    pub fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url;
        self
    }

    #[must_use]
    pub fn with_generation_overrides(mut self, overrides: GenerationOverrides) -> Self {
        if let Some(cap) = overrides.max_tokens {
            self.cap_max_tokens(cap);
        }
        self.generation_overrides = Some(overrides.merged_over(self.generation_overrides.take()));
        self
    }

    fn make_gen_config(&self) -> GenerationConfig {
        let thinking_config = if self.thinking_level.is_some()
            || self.thinking_budget.is_some()
            || self.include_thoughts.is_some()
        {
            if self.thinking_level.is_some() || self.thinking_budget.is_some() {
                tracing::debug!(
                    model = %self.model,
                    "thinking_config is set; ensure your model supports it \
                     (thinkingLevel for Gemini 3+, thinkingBudget for Gemini 2.5)"
                );
            }
            Some(GeminiThinkingConfig {
                thinking_level: self.thinking_level,
                thinking_budget: self.thinking_budget,
                include_thoughts: self.include_thoughts,
            })
        } else {
            None
        };
        GenerationConfig {
            max_output_tokens: Some(self.max_output_tokens),
            temperature: self
                .generation_overrides
                .as_ref()
                .and_then(|o| o.temperature),
            top_p: self.generation_overrides.as_ref().and_then(|o| o.top_p),
            top_k: self
                .generation_overrides
                .as_ref()
                .and_then(|o| o.top_k.and_then(|k| u32::try_from(k).ok())),
            thinking_config,
        }
    }

    /// [`convert_messages`] adjusted to what the configured model accepts.
    fn build_contents(
        &self,
        messages: &[Message],
    ) -> Result<(Option<GeminiContent>, Vec<GeminiContent>), LlmError> {
        let (system_instruction, mut contents) = convert_messages(messages);
        let current = !accepts_prefill_and_unsigned_calls(&self.model);
        if current {
            contents.pop_if(|c| c.role.as_deref() == Some("model"));
            if contents.iter().all(GeminiContent::is_blank) {
                return Err(LlmError::InvalidInput {
                    provider: "gemini".into(),
                    message: "no content to send: the request has no user turn".into(),
                });
            }
        }
        self.replay_thought_signatures(&mut contents, current);
        Ok((system_instruction, contents))
    }

    /// Put each recorded signature back on its call. Only the first call of a step is validated,
    /// so only that one gets [`SKIP_SIGNATURE_VALIDATION`] when its signature is unknown.
    fn replay_thought_signatures(&self, contents: &mut [GeminiContent], required: bool) {
        for content in contents {
            let mut first_call = true;
            for part in &mut content.parts {
                let Some(call) = &part.function_call else {
                    continue;
                };
                let recorded = call
                    .id
                    .as_ref()
                    .and_then(|id| self.thought_signatures.get(id));
                part.thought_signature = recorded.or_else(|| {
                    (first_call && required)
                        .then(|| ThoughtSignature(SKIP_SIGNATURE_VALIDATION.to_owned()))
                });
                first_call = false;
            }
        }
    }

    fn build_request(&self, messages: &[Message]) -> Result<GenerateContentRequest, LlmError> {
        let (system_instruction, contents) = self.build_contents(messages)?;
        Ok(GenerateContentRequest {
            system_instruction,
            contents,
            generation_config: Some(self.make_gen_config()),
            tools: None,
            tool_config: None,
        })
    }

    fn build_tool_request(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<GenerateContentRequest, LlmError> {
        let (system_instruction, contents) = self.build_contents(messages)?;
        let declarations = convert_tool_definitions(tools);
        let (tools_field, tool_config) = if declarations.is_empty() {
            (None, None)
        } else {
            (
                Some(vec![GeminiTools {
                    function_declarations: declarations,
                }]),
                Some(GeminiToolConfig {
                    function_calling_config: FunctionCallingConfig {
                        mode: "AUTO".to_owned(),
                    },
                }),
            )
        };
        Ok(GenerateContentRequest {
            system_instruction,
            contents,
            generation_config: Some(self.make_gen_config()),
            tools: tools_field,
            tool_config,
        })
    }

    async fn send_request(&self, messages: &[Message]) -> Result<String, LlmError> {
        let request = self.build_request(messages)?;
        // Serialize once before the retry loop — avoids re-serializing on each attempt.
        let body_bytes = serde_json::to_vec(&request)?;
        let url = format!(
            "{}/v1beta/models/{}:generateContent",
            self.base_url, self.model
        );

        let response = send_with_retry(
            "gemini",
            MAX_RETRIES,
            self.client.request_timeout(),
            self.status_tx.as_ref(),
            Some(&self.usage),
            || {
                let req = self
                    .client
                    .client()
                    .post(&url)
                    .header("x-goog-api-key", &self.api_key)
                    .header("Content-Type", "application/json")
                    .body(body_bytes.clone());
                async move { req.send().await }
            },
        )
        .await?;

        let status = response.status();
        let body = crate::http::read_body(response).await?;

        if !status.is_success() {
            return Err(parse_gemini_error(&body, status));
        }

        let resp: GenerateContentResponse = serde_json::from_str(&body)?;

        if let Some(ref u) = resp.usage_metadata {
            self.usage.record(Some(u.into()));
        }

        resp.candidates
            .first()
            .and_then(|c| {
                let mut texts = c
                    .content
                    .parts
                    .iter()
                    .filter_map(GeminiPart::answer_text)
                    .peekable();
                texts.peek().is_some().then(|| texts.collect::<String>())
            })
            .ok_or_else(|| LlmError::EmptyResponse {
                provider: "gemini".into(),
            })
    }

    async fn send_tool_request(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ChatResponse, LlmError> {
        // If tools are empty or all filtered, fall back to plain chat.
        if tools.is_empty() {
            return Ok(ChatResponse::text(self.send_request(messages).await?));
        }

        let request = self.build_tool_request(messages, tools)?;

        // If declarations were all filtered out (e.g. unsupported schemas), fall back.
        let has_tools = request
            .tools
            .as_ref()
            .and_then(|t| t.first())
            .is_some_and(|t| !t.function_declarations.is_empty());
        if !has_tools {
            return Ok(ChatResponse::text(self.send_request(messages).await?));
        }

        let body_bytes = serde_json::to_vec(&request)?;
        let url = format!(
            "{}/v1beta/models/{}:generateContent",
            self.base_url, self.model
        );

        let response = send_with_retry(
            "gemini",
            MAX_RETRIES,
            self.client.request_timeout(),
            self.status_tx.as_ref(),
            Some(&self.usage),
            || {
                let req = self
                    .client
                    .client()
                    .post(&url)
                    .header("x-goog-api-key", &self.api_key)
                    .header("Content-Type", "application/json")
                    .body(body_bytes.clone());
                async move { req.send().await }
            },
        )
        .await?;

        let status = response.status();
        let body = crate::http::read_body(response).await?;

        if !status.is_success() {
            return Err(parse_gemini_error(&body, status));
        }

        let resp: GenerateContentResponse = serde_json::from_str(&body)?;

        if let Some(ref u) = resp.usage_metadata {
            self.usage.record(Some(u.into()));
        }

        parse_tool_response(resp, &self.thought_signatures)
    }

    async fn send_stream_request(
        &self,
        messages: &[Message],
    ) -> Result<reqwest::Response, LlmError> {
        let request = self.build_request(messages)?;
        let body_bytes = serde_json::to_vec(&request)?;
        let url = format!(
            "{}/v1beta/models/{}:streamGenerateContent?alt=sse",
            self.base_url, self.model
        );

        let response = send_with_retry(
            "gemini",
            MAX_RETRIES,
            self.client.request_timeout(),
            self.status_tx.as_ref(),
            Some(&self.usage),
            || {
                let req = self
                    .client
                    .client()
                    .post(&url)
                    .header("x-goog-api-key", &self.api_key)
                    .header("Content-Type", "application/json")
                    .body(body_bytes.clone());
                async move { req.send().await }
            },
        )
        .await?;

        let status = response.status();
        if !status.is_success() {
            let body = crate::http::read_body(response).await?;
            return Err(parse_gemini_error(&body, status));
        }

        Ok(response)
    }

    /// Fetch available models from the Gemini API and update the disk cache.
    ///
    /// Only models supporting `generateContent` are included (embedding-only
    /// models like `text-embedding-004` are filtered out).
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or returns a non-success status.
    // TODO(#6935): pagination via nextPageToken can be added if the model count grows significantly.
    pub async fn list_models_remote(
        &self,
    ) -> Result<Vec<crate::model_cache::RemoteModelInfo>, LlmError> {
        let url = format!("{}/v1beta/models", self.base_url);

        let response = send_with_retry(
            "gemini",
            MAX_RETRIES,
            self.client.request_timeout(),
            self.status_tx.as_ref(),
            None,
            || {
                let req = self
                    .client
                    .client()
                    .get(&url)
                    .header("x-goog-api-key", &self.api_key);
                async move { req.send().await }
            },
        )
        .await?;

        let status = response.status();
        if !status.is_success() {
            let body = crate::http::read_body(response).await.unwrap_or_default();
            return Err(crate::http::api_failure("gemini", status, &body));
        }

        let list: GeminiModelList = crate::http::read_json(response).await?;
        let models: Vec<crate::model_cache::RemoteModelInfo> = list
            .models
            .into_iter()
            .filter(|m| {
                m.supported_generation_methods
                    .iter()
                    .any(|s| s == "generateContent")
            })
            .map(|m| {
                let id = m.name.trim_prefix("models/").to_owned();
                crate::model_cache::RemoteModelInfo {
                    display_name: m.display_name,
                    id,
                    context_window: m.input_token_limit.map(|n| n as usize),
                    created_at: None,
                }
            })
            .collect();

        let cache = crate::model_cache::ModelCache::for_slug("gemini");
        cache.save(&models).await?;
        Ok(models)
    }
}

// ---------------------------------------------------------------------------
// Error handling helper
// ---------------------------------------------------------------------------

fn parse_gemini_error(body: &str, status: reqwest::StatusCode) -> LlmError {
    if let Ok(err_resp) = serde_json::from_str::<GeminiErrorResponse>(body) {
        if err_resp.error.status == "RESOURCE_EXHAUSTED" {
            return LlmError::RateLimited;
        }
        if crate::error::body_is_context_length_error(&err_resp.error.message) {
            return LlmError::ContextLengthExceeded;
        }
    }
    crate::http::log_api_error_body("gemini", status, body);
    crate::http::map_error_response(status, body, "gemini")
}

// ---------------------------------------------------------------------------
// Tool response parsing
// ---------------------------------------------------------------------------

fn parse_tool_response(
    resp: GenerateContentResponse,
    signatures: &ThoughtSignatures,
) -> Result<ChatResponse, LlmError> {
    // Known limitation: only the first candidate is processed (issue #1640).
    // Gemini supports `candidateCount > 1`, but Zeph never requests multiple
    // candidates, so the remaining entries are unreachable in normal operation.
    if resp.candidates.len() > 1 {
        tracing::debug!(
            count = resp.candidates.len(),
            "Gemini returned multiple candidates; only the first will be used"
        );
    }
    let candidate = resp
        .candidates
        .into_iter()
        .next()
        .ok_or_else(|| LlmError::EmptyResponse {
            provider: "gemini".into(),
        })?;

    // Log non-STOP finish reasons.
    if let Some(ref reason) = candidate.finish_reason
        && reason != "STOP"
        && reason != "TOOL_CALLS"
    {
        tracing::warn!(finish_reason = %reason, "Gemini returned non-STOP finish reason");
    }

    let mut tool_calls: Vec<ToolUseRequest> = Vec::new();
    let mut text_parts: Vec<String> = Vec::new();

    for part in candidate.content.parts {
        if let Some(text) = part.answer_text().filter(|t| !t.is_empty()) {
            text_parts.push(text.to_owned());
        }
        if let Some(fc) = part.function_call {
            let id = call_id(fc.id, &tool_calls, signatures);
            if let Some(signature) = part.thought_signature {
                signatures.record(id.clone(), signature);
            }
            tool_calls.push(ToolUseRequest {
                id,
                name: fc.name.into(),
                input: fc
                    .args
                    .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::default())),
            });
        }
    }

    if tool_calls.is_empty() {
        let text = text_parts.join("");
        if text.is_empty() {
            return Err(LlmError::EmptyResponse {
                provider: "gemini".into(),
            });
        }
        return Ok(ChatResponse::text(text));
    }

    let text = if text_parts.is_empty() {
        None
    } else {
        Some(text_parts.join(""))
    };

    Ok(ChatResponse::tool_use(text, tool_calls))
}

// ---------------------------------------------------------------------------
// Schema conversion pipeline
// ---------------------------------------------------------------------------

/// Resolve all `$ref` pointers against `$defs`/`definitions` in the schema.
/// Operates in-place. `depth` guards against circular references.
fn inline_refs(schema: &mut serde_json::Value, depth: u8) {
    if depth == 0 {
        // Depth limit exceeded — replace unresolvable $ref with a generic OBJECT
        // so Gemini at least accepts the schema.
        if schema.get("$ref").is_some() {
            *schema = serde_json::json!({"type": "OBJECT", "description": "recursive reference (depth exceeded)"});
        }
        return;
    }

    // Collect $defs at this level.
    let defs: HashMap<String, serde_json::Value> = {
        let mut map = HashMap::new();
        for key in &["$defs", "definitions"] {
            if let Some(serde_json::Value::Object(d)) = schema.get(*key) {
                for (k, v) in d {
                    map.insert(k.clone(), v.clone());
                }
            }
        }
        map
    };

    inline_refs_inner(schema, &defs, depth);

    // Remove $defs / definitions after inlining.
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$defs");
        obj.remove("definitions");
    }
}

fn inline_refs_inner(
    schema: &mut serde_json::Value,
    defs: &HashMap<String, serde_json::Value>,
    depth: u8,
) {
    if depth == 0 {
        if schema.get("$ref").is_some() {
            *schema = serde_json::json!({"type": "OBJECT", "description": "recursive reference (depth exceeded)"});
        }
        return;
    }

    // If this node is a $ref, resolve it.
    if let Some(ref_val) = schema
        .get("$ref")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
    {
        let name = ref_val
            .trim_prefix("#/$defs/")
            .trim_prefix("#/definitions/");
        if let Some(resolved) = defs.get(name) {
            let mut resolved = resolved.clone();
            inline_refs_inner(&mut resolved, defs, depth - 1);
            *schema = resolved;
            return;
        }
        // Unknown ref — replace with generic object.
        *schema = serde_json::json!({"type": "OBJECT", "description": "unresolved reference"});
        return;
    }

    // Recurse into object values. Depth is only decremented on $ref resolution,
    // not on structural nesting, so schemas with deep plain nesting are handled correctly.
    if let Some(obj) = schema.as_object_mut() {
        for v in obj.values_mut() {
            inline_refs_inner(v, defs, depth);
        }
    } else if let Some(arr) = schema.as_array_mut() {
        for v in arr.iter_mut() {
            inline_refs_inner(v, defs, depth);
        }
    }
}

/// Normalize a schema using an allowlist approach.
///
/// Keeps only: `type`, `description`, `properties`, `required`, `items`, `enum`, `nullable`.
/// Handles `anyOf`/`oneOf` Option<T> pattern: extracts the non-null variant and adds `nullable: true`.
struct GeminiNormalizeVisitor;

impl crate::schema::SchemaVisitor for GeminiNormalizeVisitor {
    fn visit(&mut self, schema: &mut serde_json::Value) -> bool {
        let Some(obj) = schema.as_object_mut() else {
            return false;
        };

        // Handle anyOf/oneOf: detect Option<T> pattern [{type: T}, {type: "null"}]
        let any_of_key = if obj.contains_key("anyOf") {
            Some("anyOf")
        } else if obj.contains_key("oneOf") {
            Some("oneOf")
        } else {
            None
        };

        if let Some(key) = any_of_key {
            if let Some(serde_json::Value::Array(variants)) = obj.get(key) {
                let variants = variants.clone();
                let non_null: Vec<&serde_json::Value> = variants
                    .iter()
                    .filter(|v| v.get("type").and_then(|t| t.as_str()) != Some("null"))
                    .collect();
                if let [only] = non_null.as_slice() {
                    // Option<T> pattern: replace node with non-null variant + nullable: true
                    let mut replacement = (*only).clone();
                    if let Some(r) = replacement.as_object_mut() {
                        r.remove("anyOf");
                        r.remove("oneOf");
                        r.insert("nullable".to_owned(), serde_json::Value::Bool(true));
                    }
                    *schema = replacement;
                    // walker will recurse into the replacement node
                    return true;
                }
            }
            // Cannot simplify — drop the anyOf/oneOf entirely (Gemini rejects it)
            obj.remove("anyOf");
            obj.remove("oneOf");
        }

        // Re-borrow after potential anyOf removal.
        let Some(obj) = schema.as_object_mut() else {
            return true;
        };

        // Allowlist: keep only known-good keys
        let allowed: &[&str] = &[
            "type",
            "description",
            "properties",
            "required",
            "items",
            "enum",
            "nullable",
        ];
        let keys_to_remove: Vec<String> = obj
            .keys()
            .filter(|k| !allowed.contains(&k.as_str()))
            .cloned()
            .collect();
        for k in keys_to_remove {
            obj.remove(&k);
        }
        true
    }
}

fn normalize_schema(schema: &mut serde_json::Value, depth: u8) {
    crate::schema::walk_schema(schema, &mut GeminiNormalizeVisitor, depth);
}

/// Uppercase all `type` string values in a JSON Schema tree.
fn uppercase_types(schema: &mut serde_json::Value, depth: u8) {
    if depth == 0 {
        return;
    }
    match schema {
        serde_json::Value::Object(obj) => {
            if let Some(serde_json::Value::String(t)) = obj.get_mut("type") {
                *t = t.to_uppercase();
            }
            for v in obj.values_mut() {
                uppercase_types(v, depth - 1);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                uppercase_types(v, depth - 1);
            }
        }
        _ => {}
    }
}

/// Apply full schema conversion pipeline: `inline_refs` → normalize → `uppercase_types`.
fn prepare_schema(schema: &serde_json::Value) -> serde_json::Value {
    let mut s = schema.clone();
    inline_refs(&mut s, 8);
    normalize_schema(&mut s, 16);
    uppercase_types(&mut s, 32);
    s
}

// ---------------------------------------------------------------------------
// Tool definition conversion
// ---------------------------------------------------------------------------

/// Returns `true` when the schema represents an empty object (no parameters).
///
/// Matches `{"type": "OBJECT"}` with either an absent or empty `properties` map.
fn is_empty_object_schema(schema: &serde_json::Value) -> bool {
    schema["type"] == "OBJECT"
        && schema
            .get("properties")
            .is_none_or(|p| p.as_object().is_some_and(serde_json::Map::is_empty))
}

fn convert_tool_definitions(tools: &[ToolDefinition]) -> Vec<GeminiFunctionDeclaration> {
    tools
        .iter()
        .map(|t| {
            let prepared = prepare_schema(&t.parameters);
            let parameters = if is_empty_object_schema(&prepared) {
                None
            } else {
                Some(prepared)
            };
            GeminiFunctionDeclaration {
                name: t.name.to_string(),
                description: t.description.clone(),
                parameters,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Message conversion
// ---------------------------------------------------------------------------

/// Build a lookup map from `tool_use_id` to `tool_name` by scanning all messages.
fn build_tool_name_lookup(messages: &AgentVisible<'_>) -> HashMap<ToolCallId, String> {
    let mut map = HashMap::new();
    for msg in messages.iter() {
        for part in &msg.parts {
            if let MessagePart::ToolUse { id, name, .. } = part {
                map.insert(id.clone(), name.clone());
            }
        }
    }
    map
}

/// Convert Zeph messages to Gemini `(system_instruction, contents)`.
///
/// System messages are extracted and concatenated into `system_instruction`.
/// Consecutive same-role messages are merged (Gemini requires strict alternation).
/// Handles `ToolUse` and `ToolResult` `MessagePart`s.
fn convert_messages<'a>(
    messages: impl Into<AgentVisible<'a>>,
) -> (Option<GeminiContent>, Vec<GeminiContent>) {
    let visible: AgentVisible<'a> = messages.into();
    let tool_names = build_tool_name_lookup(&visible);
    let mut system_parts: Vec<String> = Vec::new();
    let mut contents: Vec<GeminiContent> = Vec::new();

    for (i, msg) in visible.iter().enumerate() {
        match msg.role {
            Role::System => {
                let text = extract_text(msg);
                if !text.is_empty() {
                    system_parts.push(text);
                }
            }
            Role::User | Role::Assistant => {
                let role_str = match msg.role {
                    Role::User => "user",
                    Role::Assistant => "model",
                    Role::System => unreachable!(),
                };

                // Layer A (zeph_llm::tool_pairing), adjacency-scoped against the immediate
                // agent-visible neighbour — the same orphan downgrade Claude and the OpenAI
                // family apply, so Gemini never sends a `functionCall`/`functionResponse` the
                // API cannot pair.
                let orphans = if msg.role == Role::Assistant {
                    OrphanedIds::ToolUse(unmatched_tool_use_ids(msg, visible.next_non_system(i)))
                } else {
                    OrphanedIds::ToolResult(unmatched_tool_result_ids(
                        msg,
                        visible.prev_non_system(i),
                    ))
                };
                let parts = convert_message_parts(msg, &tool_names, &orphans);
                if parts.is_empty() {
                    continue;
                }

                // Merge consecutive same-role messages to satisfy Gemini alternation requirement.
                if let Some(last) = contents.last_mut()
                    && last.role.as_deref() == Some(role_str)
                {
                    last.parts.extend(parts);
                    continue;
                }
                contents.push(GeminiContent {
                    role: Some(role_str.to_owned()),
                    parts,
                });
            }
        }
    }

    // Gemini requires contents to start with a "user" message.
    if contents.first().and_then(|c| c.role.as_deref()) == Some("model") {
        contents.insert(
            0,
            GeminiContent {
                role: Some("user".to_owned()),
                parts: vec![GeminiPart {
                    text: Some(String::new()),
                    ..GeminiPart::default()
                }],
            },
        );
    }

    let system_instruction = if system_parts.is_empty() {
        None
    } else {
        let combined = system_parts.join("\n\n");
        Some(GeminiContent {
            role: None,
            parts: vec![GeminiPart {
                text: Some(combined),
                ..GeminiPart::default()
            }],
        })
    };

    (system_instruction, contents)
}

/// Ids of unmatched tool parts in one message, split by direction so a `ToolUse` id can never be
/// confused with a `ToolResult` id.
enum OrphanedIds<'a> {
    ToolUse(HashSet<&'a str>),
    ToolResult(HashSet<&'a str>),
}

impl OrphanedIds<'_> {
    fn has_tool_use(&self, id: &str) -> bool {
        matches!(self, Self::ToolUse(ids) if ids.contains(id))
    }

    fn has_tool_result(&self, id: &str) -> bool {
        matches!(self, Self::ToolResult(ids) if ids.contains(id))
    }
}

fn text_part(text: String) -> GeminiPart {
    GeminiPart {
        text: Some(text),
        ..GeminiPart::default()
    }
}

fn convert_message_parts(
    msg: &Message,
    tool_names: &HashMap<ToolCallId, String>,
    orphans: &OrphanedIds<'_>,
) -> Vec<GeminiPart> {
    if msg.parts.is_empty() {
        // Legacy message: use content field as plain text.
        let text = msg.to_request_text().into_owned();
        if text.is_empty() {
            return vec![];
        }
        return vec![text_part(text)];
    }

    let mut result: Vec<GeminiPart> = msg
        .turn_context_texts(TurnContextKind::Retrieved)
        .map(|t| text_part(t.to_owned()))
        .collect();
    for part in &msg.parts {
        match part {
            MessagePart::TurnContext(_) => {}
            MessagePart::Text { text } => {
                if !text.is_empty() {
                    result.push(text_part(text.clone()));
                }
            }
            MessagePart::ToolUse { id, name, input } if orphans.has_tool_use(id.as_str()) => {
                tracing::warn!(
                    tool_use_id = %id,
                    tool_name = %name,
                    "downgrading unmatched tool_use to text in Gemini request"
                );
                result.push(text_part(downgraded_tool_use_text(name, input)));
            }
            MessagePart::ToolResult {
                tool_use_id,
                content,
                ..
            } if orphans.has_tool_result(tool_use_id.as_str()) => {
                tracing::warn!(
                    tool_use_id = %tool_use_id,
                    "downgrading orphaned tool_result to text in Gemini request"
                );
                result.push(text_part(downgraded_tool_result_text(
                    tool_use_id.as_str(),
                    content,
                )));
            }
            MessagePart::ToolUse { id, name, input } => {
                result.push(GeminiPart {
                    function_call: Some(GeminiFunctionCall {
                        id: Some(id.clone()),
                        name: name.clone(),
                        args: Some(input.clone()),
                    }),
                    ..GeminiPart::default()
                });
            }
            MessagePart::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let name = tool_names.get(tool_use_id).cloned().unwrap_or_else(|| {
                    tracing::warn!(
                        tool_use_id = %tool_use_id,
                        "ToolResult name lookup miss — using raw ID as function name"
                    );
                    tool_use_id.to_string()
                });
                let key = if *is_error { "error" } else { "result" };
                let response = serde_json::json!({ key: content });
                result.push(GeminiPart {
                    function_response: Some(GeminiFunctionResponse {
                        id: Some(tool_use_id.clone()),
                        name,
                        response,
                    }),
                    ..GeminiPart::default()
                });
            }
            // The note joins the same merged `user` content as the `functionResponse` parts.
            MessagePart::RuntimeNote { text } => result.push(text_part(text.clone())),
            MessagePart::Image(img) => {
                result.push(GeminiPart {
                    inline_data: Some(GeminiInlineData {
                        mime_type: img.mime_type.clone(),
                        data: STANDARD.encode(&img.data),
                    }),
                    ..GeminiPart::default()
                });
            }
            // Other parts (ToolOutput, Recall, etc.) fall through to text extraction.
            other => {
                // Extract text if available (e.g. Recall, Summary, CodeContext, ToolOutput).
                let text = extract_part_text(other);
                if let Some(t) = text {
                    result.push(text_part(t));
                }
            }
        }
    }
    result.extend(
        msg.turn_context_texts(TurnContextKind::Directives)
            .map(|t| text_part(t.to_owned())),
    );
    result
}

fn extract_part_text(part: &MessagePart) -> Option<String> {
    if let MessagePart::ToolOutput {
        tool_name, body, ..
    } = part
    {
        return Some(format!("[tool output: {tool_name}]\n{body}"));
    }
    // Exclude Text (handled separately) and non-text-like parts.
    match part {
        MessagePart::Recall { .. }
        | MessagePart::Summary { .. }
        | MessagePart::CodeContext { .. }
        | MessagePart::CrossSession { .. } => part
            .as_plain_text()
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
        MessagePart::Compaction { summary } if !summary.is_empty() => Some(summary.clone()),
        _ => None,
    }
}

/// Extract plain text from a message, preferring parts over the legacy `content` field.
fn extract_text(msg: &Message) -> String {
    if !msg.parts.is_empty() {
        let mut pieces: Vec<&str> = Vec::new();
        for part in &msg.parts {
            if let MessagePart::Text { text } = part {
                pieces.push(text.as_str());
            }
            // Image / tool parts silently skipped in system extraction.
        }
        if !pieces.is_empty() {
            return pieces.join("\n");
        }
    }
    msg.content.clone()
}

// ---------------------------------------------------------------------------
// Gemini API types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateContentRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GeminiContent>,
    contents: Vec<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GenerationConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<GeminiTools>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_config: Option<GeminiToolConfig>,
}

#[derive(Serialize, Deserialize)]
struct GeminiContent {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    parts: Vec<GeminiPart>,
}

impl GeminiContent {
    /// Only empty text, like the placeholder turn [`convert_messages`] puts before a model turn.
    fn is_blank(&self) -> bool {
        self.parts.iter().all(|p| p.text.as_deref() == Some(""))
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPart {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    /// Marks `text` as a thought summary, which is not part of the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thought: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inline_data: Option<GeminiInlineData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_call: Option<GeminiFunctionCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_response: Option<GeminiFunctionResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thought_signature: Option<ThoughtSignature>,
}

impl GeminiPart {
    /// The text this part contributes to the answer; `None` for a thought summary.
    fn answer_text(&self) -> Option<&str> {
        self.text.as_deref().filter(|_| self.thought != Some(true))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiInlineData {
    mime_type: String,
    data: String,
}

#[derive(Serialize, Deserialize)]
struct GeminiFunctionCall {
    /// Sent back in the call and in its response; also the key of the call's signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<ToolCallId>,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
struct GeminiFunctionResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<ToolCallId>,
    name: String,
    response: serde_json::Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiTools {
    function_declarations: Vec<GeminiFunctionDeclaration>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiFunctionDeclaration {
    name: String,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<serde_json::Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiToolConfig {
    function_calling_config: FunctionCallingConfig,
}

#[derive(Serialize)]
struct FunctionCallingConfig {
    mode: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiThinkingConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_level: Option<ThinkingLevel>,
    /// Token budget for thinking (Gemini 2.5): 0 = disable, -1 = dynamic, 0–32768.
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_budget: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_thoughts: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_config: Option<GeminiThinkingConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GenerateContentResponse {
    #[serde(default)]
    candidates: Vec<GeminiCandidate>,
    #[serde(default)]
    usage_metadata: Option<UsageMetadata>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    content: GeminiContent,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_field_names,
    reason = "the field names mirror the Gemini wire names"
)]
pub(crate) struct UsageMetadata {
    #[serde(default)]
    prompt_token_count: u64,
    #[serde(default)]
    candidates_token_count: u64,
    /// Thinking tokens, billed at the output rate but not part of `candidatesTokenCount`.
    #[serde(default)]
    thoughts_token_count: u64,
}

impl From<&UsageMetadata> for ResponseUsage {
    fn from(meta: &UsageMetadata) -> Self {
        Self {
            input: meta.prompt_token_count,
            output: meta
                .candidates_token_count
                .saturating_add(meta.thoughts_token_count),
            reasoning: (meta.thoughts_token_count > 0).then_some(meta.thoughts_token_count),
            ..Self::default()
        }
    }
}

#[derive(Deserialize)]
struct GeminiErrorResponse {
    error: GeminiErrorDetail,
}

#[derive(Deserialize)]
struct GeminiErrorDetail {
    message: String,
    status: String,
}

// ---------------------------------------------------------------------------
// Model list API types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct GeminiModelList {
    #[serde(default)]
    models: Vec<GeminiModelEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModelEntry {
    /// e.g. "models/gemini-2.0-flash"
    name: String,
    display_name: String,
    #[serde(default)]
    input_token_limit: Option<u32>,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
}

// ---------------------------------------------------------------------------
// Embedding API types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EmbedContentRequest<'a> {
    model: String,
    content: EmbedContent<'a>,
    task_type: &'static str,
}

#[derive(Serialize)]
struct EmbedContent<'a> {
    parts: Vec<EmbedPart<'a>>,
}

#[derive(Serialize)]
struct EmbedPart<'a> {
    text: &'a str,
}

#[derive(Deserialize)]
struct EmbedContentResponse {
    embedding: EmbedValues,
    #[serde(default, rename = "usageMetadata")]
    usage_metadata: Option<UsageMetadata>,
}

#[derive(Deserialize)]
struct EmbedValues {
    values: Vec<f32>,
}

// ---------------------------------------------------------------------------
// LlmProvider impl
// ---------------------------------------------------------------------------

impl GeminiProvider {
    pub(crate) fn set_embed_meter(&mut self, meter: EmbedMeter) {
        self.embed_meter = Some(meter);
    }

    /// A clone that reads and writes this instance's usage, for a stream that reports its
    /// usage only after the call returned.
    pub(crate) fn sharing_usage_clone(&self) -> Self {
        let mut clone = self.clone();
        clone.usage = Arc::clone(&self.usage);
        clone
    }

    pub(crate) fn take_superseded_usage(&self) -> Vec<crate::provider::ResponseUsage> {
        self.usage.take_superseded()
    }
}

impl LlmProvider for GeminiProvider {
    fn supersede_response_usage(&self) {
        self.usage.supersede();
    }

    fn name(&self) -> &str {
        &self.provider_name
    }

    fn model_identifier(&self) -> &str {
        &self.model
    }

    fn context_window(&self) -> Option<usize> {
        // Gemini 1.5 Pro has 2M token context; all other Gemini models default to 1M.
        if self.model.contains("1.5-pro") || self.model.contains("gemini-1.5-pro") {
            Some(2_097_152)
        } else {
            Some(1_048_576)
        }
    }

    #[tracing::instrument(
        name = "llm.chat",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier())
    )]
    async fn chat(&self, messages: &[Message]) -> Result<String, LlmError> {
        self.send_request(messages).await
    }

    #[tracing::instrument(
        name = "llm.chat_stream",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier())
    )]
    async fn chat_stream(&self, messages: &[Message]) -> Result<ChatStream, LlmError> {
        let response = self.send_stream_request(messages).await?;
        Ok(gemini_sse_to_stream(response, Arc::clone(&self.usage)))
    }

    fn supports_streaming(&self) -> bool {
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
        self.send_tool_request(messages, tools).await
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
            .ok_or_else(|| LlmError::EmbedUnsupported {
                provider: "gemini".into(),
            })?;

        let url = format!("{}/v1beta/models/{}:embedContent", self.base_url, model);

        let text = truncate_for_embed(text);
        let body = EmbedContentRequest {
            model: format!("models/{model}"),
            content: EmbedContent {
                parts: vec![EmbedPart { text: &text }],
            },
            // TODO(#1597): use RETRIEVAL_DOCUMENT for storage paths once
            // LlmProvider::embed() supports taskType parameter.
            task_type: "RETRIEVAL_QUERY",
        };

        let body_bytes = serde_json::to_vec(&body)?;

        let started = Instant::now();
        let response = send_with_retry(
            "gemini",
            MAX_RETRIES,
            self.client.request_timeout(),
            self.status_tx.as_ref(),
            None,
            || {
                let req = self
                    .client
                    .client()
                    .post(&url)
                    .header("x-goog-api-key", &self.api_key)
                    .header("Content-Type", "application/json")
                    .body(body_bytes.clone());
                async move { req.send().await }
            },
        )
        .await?;

        let status = response.status();
        let body_text = crate::http::read_body(response).await?;

        if !status.is_success() {
            // Check for 400 before delegating to parse_gemini_error; a 400 means the
            // input itself is invalid and retrying on another provider would fail identically.
            if status == reqwest::StatusCode::BAD_REQUEST {
                return Err(LlmError::invalid_input_from_body("gemini", &body_text));
            }
            return Err(parse_gemini_error(&body_text, status));
        }

        let resp: EmbedContentResponse = serde_json::from_str(&body_text)?;
        if let Some(meter) = &self.embed_meter {
            let usage = resp
                .usage_metadata
                .map(|meta| EmbeddingUsage::new(meta.prompt_token_count));
            meter.report(&self.provider_name, model, usage, started);
        }
        if resp.embedding.values.is_empty() {
            return Err(LlmError::EmptyResponse {
                provider: "gemini".into(),
            });
        }
        Ok(resp.embedding.values)
    }

    fn supports_embeddings(&self) -> bool {
        self.embedding_model.is_some()
    }

    fn supports_vision(&self) -> bool {
        true
    }

    fn supports_tool_use(&self) -> bool {
        true
    }

    fn list_models(&self) -> Vec<String> {
        let mut models = vec![
            DEFAULT_GEMINI_MODEL.to_owned(),
            "gemini-3.8-flash".to_owned(),
            "gemini-3.5-flash-lite".to_owned(),
        ];
        if let Some(ref em) = self.embedding_model {
            models.push(em.clone());
        }
        models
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
        _stream: bool,
    ) -> serde_json::Value {
        let request = if tools.is_empty() {
            self.build_request(messages)
        } else {
            self.build_tool_request(messages, tools)
        };
        request
            .ok()
            .and_then(|request| serde_json::to_value(&request).ok())
            .unwrap_or(serde_json::Value::Null)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests;
