// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Claude (Anthropic) LLM provider implementation.
//!
//! [`ClaudeProvider`] wraps the Anthropic Messages API and supports:
//! - Standard chat and streaming via Server-Sent Events
//! - Native tool use (function calling)
//! - Vision (image input in messages)
//! - Extended and adaptive thinking (`claude-sonnet-5`, `claude-opus-4-8`)
//! - Prompt caching (`cache_control` blocks) for cost reduction
//! - Server-side context compaction (compact-2026-01-12 beta)
//! - Extended context window (lifts the default 200k ceiling to the model's native window)
//!
//! # Configuration
//!
//! ```toml
//! [[llm.providers]]
//! name = "claude"
//! type = "claude"
//! model = "claude-sonnet-5"
//! max_tokens = 8192
//! api_key_vault = "ZEPH_CLAUDE_API_KEY"
//! ```
//!
//! # Extended Thinking
//!
//! Enable via [`ClaudeProvider::with_thinking`]:
//!
//! ```rust,no_run
//! use zeph_llm::claude::ClaudeProvider;
//! use zeph_llm::{ThinkingConfig, ThinkingEffort};
//!
//! # fn build() -> Result<ClaudeProvider, zeph_llm::LlmError> {
//! let provider = ClaudeProvider::new("key".into(), "claude-sonnet-5".into(), 16_000)
//!     .with_thinking(ThinkingConfig::Adaptive { effort: Some(ThinkingEffort::High) })?;
//! # Ok(provider)
//! # }
//! ```

mod beta;
mod cache;
#[cfg(test)]
mod golden_tests;
mod guard;
#[cfg(test)]
mod keepalive_tests;
mod model;
#[cfg(test)]
mod prefix_tests;
pub(crate) mod reply;
mod request;
#[cfg(test)]
mod stream_fallback_tests;
#[cfg(test)]
mod stream_usage_tests;
mod structured;
#[cfg(test)]
mod tests;
mod transport;
mod types;

use std::fmt;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::error::LlmError;
use crate::provider::{CacheUsage, ResponseUsage};
use crate::tool_desc::build_tool_description;
use crate::usage::UsageTracker;

use self::reply::{ClaudeReply, ReplyBlock};
use self::transport::{Attempt, ClaudeTransport, Posted};
use crate::provider::{
    ChatResponse, ChatStream, GenerationOverrides, LlmProvider, Message, MessagePart, Role,
    ToolDefinition,
};
use crate::sse::claude_events_to_stream;
use crate::status::StatusSender;
use anthropic::Nullable;
use anthropic::streaming::EventStream;
use anthropic::types::beta::AnthropicBeta;
use anthropic::types::beta::messages::{
    BetaCompact20260112Edit, BetaContextManagementConfig, BetaContextManagementConfigEdit,
    BetaEffortLevel, BetaInputTokensTrigger, BetaJsonOutputFormat, BetaMessageContentParam,
    BetaMessageParam, BetaMessageStreamEvent, BetaOutputConfig, BetaSpeed, BetaTextBlockParam,
    BetaThinkingBlockBinding, BetaThinkingConfigAdaptive, BetaThinkingConfigEnabled,
    BetaThinkingConfigParam, BetaThinkingDisplayMode, BetaThinkingPrefixMismatchBehavior, BetaTool,
    BetaToolChoice, BetaToolChoiceAuto, BetaToolChoiceTool, BetaToolInputSchema, BetaToolUnion,
    MessageCreateParams, MessageCreateSystem,
};

use self::beta::{
    BetaFeature, BetaLatches, claude_error, is_mid_conversation_system_rejection,
    names_rejected_header, names_rejected_speed,
};
use self::cache::{
    build_cache_control, cache_control_mut, log_cache_usage, split_system_into_blocks,
    system_block, tool_cache_key,
};
use self::guard::{PrefixGuard, WireFingerprint};
use self::model::{
    CLAUDE_DEFAULT_WINDOW_CEILING, ClaudeModel, ModelCapabilities, retired_model_replacement,
};
use self::request::{
    DirectiveRendering, SplitHistory, SplitOptions, WireHistory, content_mut, parse_tool_response,
};
use crate::error::check_refusal;

use self::types::budget_to_effort;
use zeph_config::{CacheTtl, CompactionTrigger, ServiceSpeed, ThinkingConfig, ThinkingEffort};

/// Resends of a structured request whose output failed schema enforcement.
const STRUCTURED_SCHEMA_RETRIES: u8 = 1;

const ANTHROPIC_BETA_INTERLEAVED_THINKING: &str = "interleaved-thinking-2025-05-14";
const ANTHROPIC_BETA_EXTENDED_CONTEXT: &str = "context-1m-2025-08-07";
const ANTHROPIC_BETA_EXTENDED_CACHE_TTL: &str = "extended-cache-ttl-2025-04-25";
const MAX_RETRIES: u32 = 3;

use self::types::MIN_MAX_TOKENS_WITH_THINKING;
use crate::sse::claude_events_to_tool_stream;

/// The wire effort level of a configured thinking effort.
fn effort_level(effort: ThinkingEffort) -> BetaEffortLevel {
    match effort {
        ThinkingEffort::Low => BetaEffortLevel::Low,
        ThinkingEffort::High => BetaEffortLevel::High,
        // `Medium`, and the fallback `current_reasoning_effort` reports for later variants.
        _ => BetaEffortLevel::Medium,
    }
}

/// A custom tool definition as sent in `tools[]`.
fn api_tool(
    name: &str,
    description: String,
    parameters: &serde_json::Value,
) -> Result<BetaTool, LlmError> {
    let input_schema: BetaToolInputSchema = serde_json::from_value(parameters.clone())?;
    Ok(BetaTool::new(name, input_schema).description(description))
}

/// Whether `model` is a Claude id this crate classifies, legacy generations included.
///
/// An unclassified id gets conservative wire behaviour and has no built-in price, so this is the
/// signal that a newly published model needs a table entry.
///
/// # Examples
///
/// ```
/// use zeph_llm::claude::is_known_model;
///
/// assert!(is_known_model("claude-sonnet-5-6"));
/// assert!(!is_known_model("claude-nova-9"));
/// ```
#[must_use]
pub fn is_known_model(model: &str) -> bool {
    ClaudeModel::from_model_id(model) != ClaudeModel::Unknown
}

/// What the attempts of one call that were resent have been billed.
#[derive(Debug, Clone, Copy)]
struct ResentAttempts {
    billed: crate::provider::TokenUsage,
    /// Kept beside the counters, which carry none, so a fast-mode attempt is priced as one.
    speed: ServiceSpeed,
}

impl From<ResponseUsage> for ResentAttempts {
    fn from(last: ResponseUsage) -> Self {
        Self {
            billed: last.into(),
            speed: last.speed,
        }
    }
}

/// Serialized tool definitions of the last request, with the hash of the tool set.
type ToolCache = Mutex<Option<(u64, Vec<BetaToolUnion>)>>;

/// [`LlmProvider`] backend for the Anthropic Claude API.
///
/// Construct with [`ClaudeProvider::new`] and then chain optional builder methods:
/// - [`with_thinking`](Self::with_thinking) — extended or adaptive thinking
/// - [`with_server_compaction`](Self::with_server_compaction) — server-side context compaction
/// - [`with_extended_context`](Self::with_extended_context) — 1M-token context window
/// - [`with_cache_user_messages`](Self::with_cache_user_messages) — prompt caching
/// - [`with_status_tx`](Self::with_status_tx) — real-time status events for the UI
/// - [`with_generation_overrides`](Self::with_generation_overrides) — generation overrides (sampling is ignored)
#[expect(
    clippy::struct_excessive_bools,
    reason = "These independent flags belong to the same configuration or state object and are set or read together"
)] // independent boolean flags; bitflags or enum would obscure semantics without reducing complexity
pub struct ClaudeProvider {
    sdk_http: crate::http::NoRedirectClient,
    transport: ClaudeTransport,
    /// Host base the SDK sends to; `None` is the production API.
    base_url: Option<String>,
    api_key: String,
    model: String,
    max_tokens: u32,
    /// The `max_tokens` value captured at construction, before any `with_thinking`/
    /// `set_thinking` call. Immutable baseline used to recompute the effective `max_tokens`
    /// on every runtime thinking change, so enable→disable→re-enable cycles never ratchet
    /// the value upward permanently (see [`Self::set_thinking`]).
    base_max_tokens: u32,
    thinking: Option<ThinkingConfig>,
    pub(crate) status_tx: Option<StatusSender>,
    /// Whether to attach `cache_control` to user messages in multi-turn conversations.
    cache_user_messages: bool,
    usage: Arc<UsageTracker>,
    /// Cached pre-serialized tool definitions. Keyed by hash of names+schemas; invalidated when the set changes.
    tool_cache: Arc<ToolCache>,
    generation_overrides: Option<GenerationOverrides>,
    sampling_warned: Arc<std::sync::atomic::AtomicBool>,
    /// When `true`, append a compact JSON hint of the tool's output schema to its description.
    forward_output_schema: bool,
    /// Maximum bytes of the compact JSON appended as the output schema hint.
    output_schema_hint_bytes: usize,
    /// Maximum bytes of the combined description (base + hint). `usize::MAX` means no cap.
    max_tool_description_bytes: usize,
    /// Enable Claude server-side context compaction (compact-2026-01-12 beta).
    server_compaction: bool,
    /// Explicit compaction trigger; `None` derives it from the context window.
    server_compaction_trigger: Option<CompactionTrigger>,
    /// Betas the API rejected at runtime (e.g. header deprecated or unsupported by a proxy).
    /// Shared via `Arc` so clones observe the same state.
    beta_latches: Arc<BetaLatches>,
    /// Generation of `model`, parsed once at construction.
    model_kind: ClaudeModel,
    enable_extended_context: bool,
    /// Prompt cache TTL variant. `None` means default (~5 min ephemeral).
    prompt_cache_ttl: Option<CacheTtl>,
    /// Effective service speed: `Fast` only when the model supports it (see [`Self::with_speed`]).
    speed: ServiceSpeed,
    /// SSE buffer size caps (tool JSON, thinking, compaction). Sourced from config.
    stream_limits: zeph_config::StreamLimits,
    /// Name reported by [`LlmProvider::name`]. Defaults to `"claude"`; set the TOML-configured
    /// `name` via [`with_provider_name`](Self::with_provider_name) so that router reputation
    /// tracking and provider selection can distinguish between multiple configured Claude
    /// instances (#5892).
    provider_name: String,
    /// Wire-prefix fingerprints of the last successful tool-path request per conversation.
    /// Clones start empty, so a provider shared by several conversations keeps them apart by
    /// [`crate::provider::ConversationKey`] while a subagent clone never inherits the parent's.
    /// [`ClaudeProvider::attempt_clone`] shares it, as it shares `tool_cache`.
    prefix_guard: Arc<PrefixGuard>,
}

impl fmt::Debug for ClaudeProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeProvider")
            .field("sdk_http", &self.sdk_http)
            .field("transport", &"<anthropic::Client>")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field("base_max_tokens", &self.base_max_tokens)
            .field("thinking", &self.thinking)
            .field("status_tx", &self.status_tx.is_some())
            .field("cache_user_messages", &self.cache_user_messages)
            .field("usage", &self.usage)
            .field(
                "tool_cache",
                &self.tool_cache.lock().as_ref().map(|(hash, _)| *hash),
            )
            .field("generation_overrides", &self.generation_overrides)
            .field("sampling_warned", &self.sampling_warned)
            .field("server_compaction", &self.server_compaction)
            .field("server_compaction_trigger", &self.server_compaction_trigger)
            .field("beta_latches", &self.beta_latches)
            .field("model_kind", &self.model_kind)
            .field("enable_extended_context", &self.enable_extended_context)
            .field("prompt_cache_ttl", &self.prompt_cache_ttl)
            .field("speed", &self.speed)
            .field("stream_limits", &self.stream_limits)
            .field("forward_output_schema", &self.forward_output_schema)
            .field("output_schema_hint_bytes", &self.output_schema_hint_bytes)
            .field(
                "max_tool_description_bytes",
                &self.max_tool_description_bytes,
            )
            .field("provider_name", &self.provider_name)
            .field("prefix_guard", &self.prefix_guard)
            .finish()
    }
}

impl Clone for ClaudeProvider {
    fn clone(&self) -> Self {
        Self {
            sdk_http: self.sdk_http.clone(),
            transport: self.transport.clone(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            max_tokens: self.max_tokens,
            base_max_tokens: self.base_max_tokens,
            thinking: self.thinking.clone(),
            status_tx: self.status_tx.clone(),
            cache_user_messages: self.cache_user_messages,
            usage: Arc::new(UsageTracker::default()),
            tool_cache: Arc::default(),
            generation_overrides: self.generation_overrides.clone(),
            sampling_warned: Arc::clone(&self.sampling_warned),
            server_compaction: self.server_compaction,
            server_compaction_trigger: self.server_compaction_trigger,
            beta_latches: Arc::clone(&self.beta_latches),
            model_kind: self.model_kind,
            enable_extended_context: self.enable_extended_context,
            prompt_cache_ttl: self.prompt_cache_ttl,
            speed: self.speed,
            forward_output_schema: self.forward_output_schema,
            output_schema_hint_bytes: self.output_schema_hint_bytes,
            max_tool_description_bytes: self.max_tool_description_bytes,
            stream_limits: self.stream_limits.clone(),
            provider_name: self.provider_name.clone(),
            prefix_guard: Arc::default(),
        }
    }
}

/// How `chat_typed` makes the model answer through its submit tool.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TypedToolMode {
    /// `tool_choice` names the tool.
    Forced,
    /// `tool_choice: auto` plus an instruction; for models that reject a forced choice.
    Auto,
}

/// Thinking, sampling and effort parameters resolved for one request.
struct ThinkingRequest {
    thinking: Option<BetaThinkingConfigParam>,
    output_config: Option<BetaOutputConfig>,
}

impl ThinkingRequest {
    /// The explicit `budget_tokens` of legacy extended thinking, if requested.
    fn budget_tokens(&self) -> Option<u32> {
        match &self.thinking {
            Some(BetaThinkingConfigParam::Enabled(enabled)) => {
                u32::try_from(enabled.budget_tokens).ok()
            }
            _ => None,
        }
    }
}

/// Per-family minimum non-stale `(major, minor)` for the modern
/// `claude-<family>-<major>[-<minor>][-<date>]` scheme, plus the current
/// recommended replacement ID. Bump the numbers here (a one-line change) when a
/// family's current release moves up; this never false-positives on a model
/// NEWER than the floor, so it ages better than a hardcoded prefix literal.
const MODERN_MODEL_FLOORS: &[(&str, u32, u32, &str)] = &[
    ("sonnet", 5, 0, "claude-sonnet-5"),
    ("opus", 4, 8, "claude-opus-4-8"),
    ("haiku", 4, 5, "claude-haiku-4-5-20251001"),
    ("fable", 5, 0, "claude-fable-5"),
];

/// Returns the current recommended replacement when `model` is a recognizably
/// stale Claude identifier — either a retired `claude-3*` model or a modern
/// `claude-<family>-<version>` below its family floor. Returns `None` for
/// current, newer-than-floor, or unrecognized model strings (fail-open).
///
/// Limitation: a trailing date suffix on a version-less ID (e.g.
/// `claude-opus-4-20250514`) is misparsed as the minor version, which can
/// mask a stale warning for that exact shape. In-scope IDs use the
/// `major-minor` form and are unaffected.
fn stale_model_suggestion(model: &str) -> Option<&'static str> {
    // Legacy retired generation — preserve #1625 coverage exactly.
    if model.starts_with("claude-3") {
        return Some("claude-sonnet-5 or claude-haiku-4-5-20251001");
    }
    let rest = model.strip_prefix("claude-")?; // non-Claude → fail open
    let mut parts = rest.split('-');
    let family = parts.next()?; // "sonnet", "opus", ...
    let &(_, floor_major, floor_minor, suggestion) =
        MODERN_MODEL_FLOORS.iter().find(|(f, ..)| *f == family)?; // unknown family → fail open
    let major: u32 = parts.next()?.parse().ok()?; // non-numeric (alias) → fail open
    let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    ((major, minor) < (floor_major, floor_minor)).then_some(suggestion)
}

/// A chat history with the no-prefill gate already applied: the only input
/// [`ClaudeProvider::message_params`] accepts, so no request path can send an ungated history.
trait GatedHistory {
    /// The wire `messages[]` of this history.
    fn to_messages(&self) -> Vec<BetaMessageParam>;
}

/// A structured chat history with the no-prefill gate already applied.
///
/// The tuple field is private to this module, so this type is constructible only via the
/// module-private [`Self::new`], called by [`ClaudeProvider::structured_history`] on the
/// production path, after it has stripped trailing assistant turns.
/// [`ClaudeProvider::message_params`] takes a [`GatedHistory`], not a `Vec`, so a request path
/// that calls `request::split_messages_structured` directly and tries to send its raw `Vec`
/// fails to compile with a type mismatch (#6155, #6156, #6158).
#[derive(serde::Serialize)]
#[serde(transparent)]
pub(in crate::claude) struct GatedStructuredHistory(WireHistory);

/// Placeholder user turn prepended when a history would otherwise lead with a non-`user`
/// role, which the Claude Messages API rejects.
pub(in crate::claude) const LEADING_USER_ANCHOR: &str = "[earlier conversation context omitted]";

impl GatedStructuredHistory {
    /// Guarantees the history is empty or leads with a `user` message. An anchor is
    /// inserted instead of dropping messages, so no tool pair or compaction block is severed.
    fn new(mut wire: WireHistory) -> Self {
        if wire
            .messages()
            .first()
            .is_some_and(|m| !matches!(m, BetaMessageParam::User(_)))
        {
            tracing::debug!("claude history led with a non-user turn; inserting user anchor");
            wire.insert_front_user(LEADING_USER_ANCHOR);
        }
        Self(wire)
    }

    /// The wire entries and their mapping back to source-history indices.
    pub(in crate::claude) fn wire(&self) -> &WireHistory {
        &self.0
    }

    /// Drop thinking from every `assistant` entry at or after `from`; see
    /// [`WireHistory::drop_thinking_from`].
    fn drop_thinking_from(&mut self, from: usize) -> bool {
        self.0.drop_thinking_from(from)
    }

    /// Whether any wire entry is a mid-conversation `system` message.
    fn has_mid_conversation_system(&self) -> bool {
        self.0
            .messages()
            .iter()
            .any(|m| matches!(m, BetaMessageParam::System(_)))
    }
}

impl GatedHistory for GatedStructuredHistory {
    fn to_messages(&self) -> Vec<BetaMessageParam> {
        self.0.messages().to_vec()
    }
}

/// A plain (non-structured) chat history with the no-prefill gate already applied.
///
/// Same construction guarantee as [`GatedStructuredHistory`]: constructible only via the
/// module-private [`Self::new`], called by [`ClaudeProvider::plain_history`] on the production
/// path.
#[derive(serde::Serialize)]
#[serde(transparent)]
pub(in crate::claude) struct GatedPlainHistory(Vec<BetaMessageParam>);

impl GatedPlainHistory {
    /// Same leading-`user` guarantee as [`GatedStructuredHistory::new`].
    fn new(mut chat: Vec<BetaMessageParam>) -> Self {
        if chat
            .first()
            .is_some_and(|m| !matches!(m, BetaMessageParam::User(_)))
        {
            tracing::debug!("claude history led with a non-user turn; inserting user anchor");
            chat.insert(
                0,
                BetaMessageParam::user(vec![BetaTextBlockParam::new(LEADING_USER_ANCHOR)]),
            );
        }
        Self(chat)
    }
}

impl GatedHistory for GatedPlainHistory {
    fn to_messages(&self) -> Vec<BetaMessageParam> {
        self.0.clone()
    }
}

pub(crate) use self::types::StreamUsage;

/// Publish `usage` as the last response's usage: counters, cache counters and the compaction
/// iterations billed on top of them.
///
/// `configured` is the speed the request was sent with; it stands in when the response reports
/// no `usage.speed` or one this build does not know.
fn response_usage_from_api(usage: &types::ApiUsage, configured: ServiceSpeed) -> ResponseUsage {
    ResponseUsage {
        input: usage.input_tokens,
        output: usage.output_tokens,
        cache: Some(CacheUsage {
            creation: usage.cache_creation_input_tokens,
            read: usage.cache_read_input_tokens,
        }),
        reasoning: None,
        auxiliary: usage.auxiliary(),
        speed: usage
            .speed
            .and_then(types::ResponseSpeed::service_speed)
            .unwrap_or(configured),
    }
}

fn record_api_usage(tracker: &UsageTracker, usage: &types::ApiUsage, configured: ServiceSpeed) {
    tracker.record(Some(response_usage_from_api(usage, configured)));
}

/// Record the usage a streamed response has reported so far, after `message_start` and again
/// after `message_delta`; the second call carries the final counters and `iterations`.
#[tracing::instrument(name = "llm.claude.stream_usage", skip_all)]
pub(crate) fn record_stream_usage(
    tracker: &UsageTracker,
    usage: &StreamUsage,
    configured: ServiceSpeed,
) {
    let api = usage.to_api_usage();
    log_cache_usage(&api);
    record_api_usage(tracker, &api, configured);
}

/// A tool-path wire history together with what the prefix guard decided about it.
struct GuardedHistory {
    system: Option<Vec<BetaTextBlockParam>>,
    history: GatedStructuredHistory,
    guard: GuardOutcome,
}

/// Result of the prefix guard for one request, applied once the API accepted the request.
#[derive(Default)]
struct GuardOutcome {
    /// Fingerprint of the body actually sent; `None` when no [`RequestPolicy`] was stamped.
    ///
    /// [`RequestPolicy`]: crate::provider::RequestPolicy
    pending: Option<(crate::provider::ConversationKey, WireFingerprint)>,
    /// Thinking the guard removed from the wire, as a history index.
    dropped: crate::ThinkingReplay,
}

impl GuardOutcome {
    /// Remember the sent body as the latest successful request of its conversation.
    fn commit(&self, guard: &PrefixGuard) {
        if let Some((key, fingerprint)) = &self.pending {
            guard.store(*key, fingerprint.clone());
        }
    }

    /// The server's report (a wire index) in history space, combined with the guard's own drop.
    fn merged_replay(
        &self,
        server: crate::ThinkingReplay,
        wire: &WireHistory,
    ) -> crate::ThinkingReplay {
        server
            .map_index(|wire_index| wire.history_index_of(wire_index))
            .merge(self.dropped)
    }
}

/// Translate the wire index of a streamed [`ToolSseEvent::ThinkingReplay`] into a history index
/// and, when the guard dropped thinking itself, emit that first as a synthetic event; the
/// consumer keeps the lowest index.
///
/// [`ToolSseEvent::ThinkingReplay`]: crate::sse::ToolSseEvent::ThinkingReplay
fn translate_replay_events(
    events: crate::sse::ToolSseStream,
    history_indices: Vec<usize>,
    guard_dropped: crate::ThinkingReplay,
) -> crate::sse::ToolSseStream {
    use crate::sse::ToolSseEvent;
    use tokio_stream::StreamExt;

    let translated = events.map(move |event| match event {
        ToolSseEvent::ThinkingReplay(replay) => ToolSseEvent::ThinkingReplay(
            replay.map_index(|i| history_indices.get(i).copied().unwrap_or(0)),
        ),
        other => other,
    });
    match guard_dropped {
        crate::ThinkingReplay::Intact => Box::pin(translated),
        dropped @ crate::ThinkingReplay::Dropped { .. } => {
            Box::pin(tokio_stream::once(ToolSseEvent::ThinkingReplay(dropped)).chain(translated))
        }
    }
}

impl ClaudeProvider {
    const MAX_CACHE_CONTROL_BLOCKS: usize = 4;

    /// Create a new provider.
    ///
    /// Warns at runtime when `model` is a recognizably stale Claude identifier
    /// (retired `claude-3*`, or below its family's current-version floor) because
    /// those identifiers may be retired or superseded by a newer default.
    #[must_use]
    pub fn new(api_key: String, model: String, max_tokens: u32) -> Self {
        if let Some(replacement) = retired_model_replacement(&model) {
            tracing::warn!(
                model = %model,
                "configured Claude model is retired or scheduled for retirement; \
                switch to {replacement} (run --migrate-config to rewrite it)",
            );
        } else if let Some(suggestion) = stale_model_suggestion(&model) {
            tracing::warn!(
                model = %model,
                "configured Claude model is not a current release and may be retired or \
                superseded; consider upgrading to {suggestion}",
            );
        }
        let model_kind = ClaudeModel::from_model_id(&model);
        let sdk_http = crate::http::no_redirect_llm_client(600);
        let transport = ClaudeTransport::new(&sdk_http, &api_key, None, MAX_RETRIES);
        Self {
            sdk_http,
            transport,
            base_url: None,
            api_key,
            model,
            max_tokens: Self::max_tokens_without_thinking(model_kind, max_tokens),
            base_max_tokens: max_tokens,
            thinking: None,
            status_tx: None,
            cache_user_messages: true,
            usage: Arc::new(UsageTracker::default()),
            tool_cache: Arc::default(),
            generation_overrides: None,
            sampling_warned: Arc::default(),
            forward_output_schema: false,
            output_schema_hint_bytes: 1024,
            max_tool_description_bytes: usize::MAX,
            server_compaction: false,
            server_compaction_trigger: None,
            beta_latches: Arc::new(BetaLatches::default()),
            model_kind,
            enable_extended_context: false,
            prompt_cache_ttl: None,
            speed: ServiceSpeed::Standard,
            stream_limits: zeph_config::StreamLimits::default(),
            provider_name: "claude".to_owned(),
            prefix_guard: Arc::default(),
        }
    }

    /// `max_tokens` when no thinking is configured: models that think unconditionally need the
    /// same headroom as an explicit thinking setup, or the answer is starved of output tokens.
    fn max_tokens_without_thinking(kind: ClaudeModel, base: u32) -> u32 {
        if kind.capabilities().thinking_always_on {
            base.max(MIN_MAX_TOKENS_WITH_THINKING)
        } else {
            base
        }
    }

    /// Lower `max_tokens` to `cap` plus the room thinking needs; never raises it.
    fn cap_max_tokens(&mut self, cap: std::num::NonZeroU32) {
        let cap = cap.get();
        let allowed = match self.thinking {
            Some(ThinkingConfig::Extended { budget_tokens }) => budget_tokens.saturating_add(cap),
            Some(_) => cap.max(MIN_MAX_TOKENS_WITH_THINKING),
            None => Self::max_tokens_without_thinking(self.model_kind, cap),
        };
        self.max_tokens = self.max_tokens.min(allowed);
    }

    fn capabilities(&self) -> ModelCapabilities {
        self.model_kind.capabilities()
    }

    /// Override the Messages API base URL. Test-only: points requests at a mock HTTP server
    /// (e.g. `wiremock`) so tests can assert on the wire format Claude actually receives,
    /// instead of only on the request body construction functions in isolation.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_api_url(self, url: impl Into<String>) -> Self {
        let url = url.into();
        self.with_base_url(url.trim_end_matches("/v1/messages"))
    }

    /// Override the API host base (no path), so wire tests can target a mock server.
    ///
    /// Available under `cfg(test)` and the `testing` feature.
    ///
    /// # Examples
    ///
    /// ```
    /// # #[cfg(feature = "testing")] {
    /// use zeph_llm::claude::ClaudeProvider;
    ///
    /// let _provider = ClaudeProvider::new("key".into(), "claude-sonnet-5-6".into(), 1024)
    ///     .with_base_url("http://127.0.0.1:8080");
    /// # }
    /// ```
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        let base = base_url.into().trim_end_matches('/').to_owned();
        self.base_url = Some(base);
        self.rebuild_transport();
        self
    }

    /// Set the name reported by [`LlmProvider::name`].
    ///
    /// Populate this from the TOML-configured `name` field of the `[[llm.providers]]` entry
    /// so that router reputation tracking and generic embed-provider selection can
    /// distinguish between multiple configured Claude instances. Without this, every
    /// `ClaudeProvider` reports the same literal `"claude"`, which corrupts per-provider
    /// availability tracking and embed routing when more than one Claude entry is configured.
    #[must_use]
    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.provider_name = name.into();
        self
    }

    /// Override generation parameters for this provider.
    ///
    /// Claude requests never carry sampling parameters; a set `temperature`, `top_p` or `top_k` is
    /// reported once and ignored.
    #[must_use]
    pub fn with_generation_overrides(mut self, overrides: GenerationOverrides) -> Self {
        if let Some(cap) = overrides.max_tokens {
            self.cap_max_tokens(cap);
        }
        self.generation_overrides = Some(overrides.merged_over(self.generation_overrides.take()));
        self
    }

    /// Enable forwarding of MCP tool output schemas as a description hint.
    ///
    /// When enabled, appends a compact JSON hint of the tool's `output_schema` to its description
    /// (capped at `hint_bytes`). Disabled by default to preserve Anthropic prompt-cache hit rates.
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

    /// Take the request timeout of `client` for the SDK transport.
    ///
    /// Only the timeout is used: the SDK always runs on its own non-redirecting client built with
    /// the environment proxies, so `client` is never sent through.
    #[must_use]
    pub fn with_client(mut self, client: &crate::http::LlmHttp) -> Self {
        self.sdk_http = crate::http::no_redirect_llm_client(client.request_timeout().as_secs());
        self.rebuild_transport();
        self
    }

    fn rebuild_transport(&mut self) {
        self.transport = ClaudeTransport::new(
            &self.sdk_http,
            &self.api_key,
            self.base_url.as_deref(),
            MAX_RETRIES,
        );
    }

    /// Attach a status event sender so the UI receives retry and fallback notifications.
    #[must_use]
    pub fn with_status_tx(mut self, tx: StatusSender) -> Self {
        self.status_tx = Some(tx);
        self
    }

    /// Control whether `cache_control` breakpoints are added to user messages.
    ///
    /// Enabled by default. Disabling saves a small amount of CPU at the cost of losing
    /// prompt cache hits on repeated system prompts.
    #[must_use]
    pub fn with_cache_user_messages(mut self, enabled: bool) -> Self {
        self.cache_user_messages = enabled;
        self
    }

    /// Enable server-side context compaction (Claude `compact-2026-01-12` beta).
    ///
    /// When enabled, the API automatically summarizes long conversations and returns
    /// a `compaction` content block. Client-side compaction should be skipped when
    /// this is active. Models without server compaction support (Haiku 4.5, legacy
    /// generations, unrecognised ids) keep it disabled.
    #[must_use]
    pub fn with_server_compaction(mut self, enabled: bool) -> Self {
        if enabled && !self.capabilities().server_compaction {
            tracing::warn!(
                model = %self.model,
                "server-side compaction (compact-2026-01-12) is not supported for this model — \
                disabling"
            );
            self.server_compaction = false;
            return self;
        }
        self.server_compaction = enabled;
        self
    }

    /// Set the input-token count at which server-side compaction fires.
    ///
    /// `None` (the default) derives the trigger as 70% of [`LlmProvider::context_window`],
    /// floored at the API minimum of 50 000 tokens, which keeps it below the agent's own
    /// tool-loop stop line.
    #[must_use]
    pub fn with_server_compaction_trigger(mut self, trigger: Option<CompactionTrigger>) -> Self {
        self.server_compaction_trigger = trigger;
        self
    }

    /// The compaction trigger that requests will carry: the explicit setting or the derived
    /// default.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_llm::claude::ClaudeProvider;
    ///
    /// let provider = ClaudeProvider::new("key".into(), "claude-sonnet-5".into(), 4096)
    ///     .with_server_compaction(true);
    /// assert_eq!(provider.effective_compaction_trigger().get(), 140_000);
    /// ```
    #[must_use]
    pub fn effective_compaction_trigger(&self) -> CompactionTrigger {
        self.server_compaction_trigger.unwrap_or_else(|| {
            let window = self
                .context_window()
                .and_then(|w| u32::try_from(w).ok())
                .unwrap_or(CLAUDE_DEFAULT_WINDOW_CEILING.get());
            CompactionTrigger::default_for_window(window)
        })
    }

    /// Return `true` when server-side compaction is enabled.
    #[must_use]
    pub fn server_compaction_enabled(&self) -> bool {
        self.server_compaction
    }

    /// Return `true` if the `compact-2026-01-12` beta header was rejected by the API
    /// during a previous request this session.
    #[must_use]
    pub fn is_server_compaction_rejected(&self) -> bool {
        self.beta_latches.is_rejected(BetaFeature::Compact)
    }

    fn compaction_active(&self) -> bool {
        self.server_compaction && !self.beta_latches.is_rejected(BetaFeature::Compact)
    }

    fn thinking_binding_active(&self) -> bool {
        self.capabilities().preserved_thinking
            && !self.beta_latches.is_rejected(BetaFeature::ThinkingBinding)
    }

    /// Latchable betas that are part of the next request.
    fn active_betas(&self) -> impl Iterator<Item = BetaFeature> {
        [
            self.compaction_active().then_some(BetaFeature::Compact),
            self.thinking_binding_active()
                .then_some(BetaFeature::ThinkingBinding),
        ]
        .into_iter()
        .flatten()
    }

    /// Handle a 400 that names one of the request's beta headers.
    ///
    /// Latches each named beta off for the rest of the session, warns once per beta, and returns
    /// `true` so the caller can retry without it. Returns `false` for a thinking-binding
    /// mismatch (which also mentions a header but is not a rejection) and for any 400 that names
    /// no active beta; the caller then surfaces the error. A latched beta is no longer sent, so
    /// the retry cannot loop. `variant` labels the call site in the warning; pass `""` for the
    /// plain chat call site.
    fn handle_beta_rejection(
        &self,
        status: reqwest::StatusCode,
        text: &str,
        variant: &str,
    ) -> bool {
        let mut retry = false;
        for beta in self.active_betas() {
            if names_rejected_header(status, text, beta) && self.beta_latches.reject(beta) {
                let suffix = if variant.is_empty() {
                    String::new()
                } else {
                    format!(" ({variant})")
                };
                tracing::warn!(
                    beta = beta.header(),
                    "beta header rejected by Claude API{suffix}; disabling it for this session"
                );
                retry = true;
            }
        }
        if self.speed == ServiceSpeed::Fast
            && names_rejected_speed(status, text)
            && self.beta_latches.reject_speed()
        {
            tracing::warn!(
                "speed parameter rejected by Claude API; falling back to standard speed"
            );
            retry = true;
        }
        retry
    }

    /// Lift the default 200k context-window ceiling to the model's native window.
    ///
    /// Current models have a 1M native window; without this the reported
    /// [`LlmProvider::context_window`] is capped at 200k so budgets stay conservative. Legacy
    /// Sonnet 4/4.5 additionally need the `context-1m-2025-08-07` beta, which is sent only when
    /// this is enabled. Models whose window is 200k regardless (Haiku 4.5) ignore the flag.
    #[must_use]
    pub fn with_extended_context(mut self, enabled: bool) -> Self {
        self.enable_extended_context = enabled;
        if enabled {
            let caps = self.capabilities();
            if caps.extended_window() == caps.default_window() {
                tracing::warn!(
                    model = %self.model,
                    "enable_extended_context has no effect for this model; \
                    its context window is not extendable"
                );
            } else {
                tracing::info!(model = %self.model, "Claude extended context window enabled");
            }
        }
        self
    }

    /// Set the prompt cache TTL variant for this provider.
    ///
    /// Passing `None` (the default) uses the standard ~5-minute ephemeral TTL at no extra cost.
    /// Passing `Some(CacheTtl::OneHour)` approximately doubles cache write cost in exchange for far
    /// fewer re-writes. The `extended-cache-ttl-2025-04-25` beta header is sent only to models
    /// that still require it (legacy and Haiku 4.5); newer models accept the TTL natively.
    ///
    /// # Interaction with `with_cache_user_messages`
    ///
    /// The 1-hour TTL is applied to all three cache surfaces: system blocks, the tool list, and
    /// the message-level breakpoint. If [`with_cache_user_messages`](Self::with_cache_user_messages)
    /// was called with `false`, the message-level breakpoint is never placed, so the 1-hour TTL
    /// applies only to system blocks and tools in that configuration.
    #[must_use]
    pub fn with_prompt_cache_ttl(mut self, ttl: Option<CacheTtl>) -> Self {
        if let Some(CacheTtl::OneHour) = ttl {
            tracing::info!(
                model = %self.model,
                beta_header = self.capabilities().extended_ttl_beta,
                "prompt cache TTL set to 1 hour; cache writes cost ~2× ephemeral",
            );
        }
        self.prompt_cache_ttl = ttl;
        self
    }

    /// Request a service speed tier for every message call.
    ///
    /// `Fast` is applied only when the model supports fast mode (2x price); otherwise a warning
    /// is logged once here and the provider stays at standard speed, so the `speed` field can
    /// never reach a model that does not accept it.
    #[must_use]
    pub fn with_speed(mut self, speed: ServiceSpeed) -> Self {
        self.speed = match speed {
            ServiceSpeed::Fast if !self.capabilities().supports_fast_mode => {
                tracing::warn!(
                    model = %self.model,
                    "fast mode requested but the model does not support it; using standard speed"
                );
                ServiceSpeed::Standard
            }
            other => other,
        };
        self
    }

    /// Configured speed unless the API rejected the `speed` parameter earlier this session.
    fn effective_speed(&self) -> ServiceSpeed {
        if self.beta_latches.speed_rejected() {
            ServiceSpeed::Standard
        } else {
            self.speed
        }
    }

    /// Wire `speed` member for request bodies; `None` unless fast mode is active.
    fn speed_wire(&self) -> Option<BetaSpeed> {
        match self.effective_speed() {
            ServiceSpeed::Fast => Some(BetaSpeed::Fast),
            ServiceSpeed::Standard => None,
        }
    }

    /// Override SSE streaming buffer caps (tool JSON, thinking, compaction).
    ///
    /// Call this when the config provides non-default `[llm.stream_limits]` values.
    #[must_use]
    pub fn with_stream_limits(mut self, limits: zeph_config::StreamLimits) -> Self {
        self.stream_limits = limits;
        self
    }

    /// Configure thinking mode at runtime, in place.
    ///
    /// `None` restores `max_tokens` to the value captured at construction
    /// (`base_max_tokens`), clearing any thinking-token floor — this is what makes
    /// `/think-tokens off` after `/think-tokens 8k` restore the user's originally configured
    /// `max_tokens` instead of leaving it stuck at the 16k thinking floor.
    ///
    /// `Some(_)` always recomputes the effective `max_tokens` from the immutable
    /// `base_max_tokens` baseline, never from a previously-floored `self.max_tokens` — every
    /// enable call is idempotent regardless of prior state.
    ///
    /// # Errors
    ///
    /// Returns an error if `Some(ThinkingConfig::Extended { budget_tokens })` has
    /// `budget_tokens` outside the API-allowed range `[1024, 128_000]`, or
    /// `budget_tokens >= max_tokens` after the automatic 16 000-token floor is applied.
    ///
    /// Returns [`LlmError::ModelCapabilityMismatch`] for `Some(ThinkingConfig::Adaptive { .. })`
    /// on a model without adaptive thinking. The provider is left unchanged on every error.
    pub fn set_thinking(&mut self, thinking: Option<ThinkingConfig>) -> Result<(), LlmError> {
        let Some(thinking) = thinking else {
            self.max_tokens =
                Self::max_tokens_without_thinking(self.model_kind, self.base_max_tokens);
            self.thinking = None;
            return Ok(());
        };

        if matches!(thinking, ThinkingConfig::Adaptive { .. })
            && !self.capabilities().adaptive_thinking
        {
            return Err(LlmError::ModelCapabilityMismatch {
                provider: "claude".into(),
                message: format!("model {} does not support adaptive thinking", self.model),
            });
        }

        if let ThinkingConfig::Extended { budget_tokens } = thinking {
            const MIN_BUDGET: u32 = 1_024;
            const MAX_BUDGET: u32 = 128_000;
            if !(MIN_BUDGET..=MAX_BUDGET).contains(&budget_tokens) {
                return Err(LlmError::InvalidInput {
                    provider: "claude".into(),
                    message: format!(
                        "budget_tokens {budget_tokens} is out of range [{MIN_BUDGET}, {MAX_BUDGET}]"
                    ),
                });
            }
            let max_tokens = self.base_max_tokens.max(MIN_MAX_TOKENS_WITH_THINKING);
            if budget_tokens >= max_tokens {
                return Err(LlmError::InvalidInput {
                    provider: "claude".into(),
                    message: format!(
                        "budget_tokens {budget_tokens} must be less than max_tokens {max_tokens}"
                    ),
                });
            }
            self.max_tokens = max_tokens;
        } else {
            self.max_tokens = self.base_max_tokens.max(MIN_MAX_TOKENS_WITH_THINKING);
        }
        self.thinking = Some(thinking);
        Ok(())
    }

    /// Configure thinking mode for Claude extended/adaptive thinking.
    ///
    /// # Errors
    ///
    /// Forwards errors from [`Self::set_thinking`].
    pub fn with_thinking(mut self, thinking: ThinkingConfig) -> Result<Self, LlmError> {
        self.set_thinking(Some(thinking))?;
        Ok(self)
    }

    /// Return the current Extended-thinking token budget, or `None` if thinking is disabled
    /// or set to `Adaptive`.
    #[must_use]
    pub fn current_thinking_budget(&self) -> Option<u32> {
        match self.thinking {
            Some(ThinkingConfig::Extended { budget_tokens }) => Some(budget_tokens),
            _ => None,
        }
    }

    /// Return the current Adaptive-thinking effort level as a lowercase string (`"low"`,
    /// `"medium"`, `"high"`), or `None` if thinking is disabled or set to `Extended`.
    #[must_use]
    pub fn current_reasoning_effort(&self) -> Option<String> {
        match self.thinking {
            Some(ThinkingConfig::Adaptive { effort }) => Some(
                // ThinkingEffort is #[non_exhaustive]; fall back to "medium" for any future
                // variant rather than failing to compile on an upstream addition.
                #[expect(
                    clippy::match_same_arms,
                    reason = "list_models_remote keeps this narrowly scoped lint exception at the item that requires it"
                )]
                match effort.unwrap_or_default() {
                    ThinkingEffort::Low => "low",
                    ThinkingEffort::Medium => "medium",
                    ThinkingEffort::High => "high",
                    _ => "medium",
                }
                .to_owned(),
            ),
            _ => None,
        }
    }

    /// Fetch all available Claude models from the Anthropic API and cache them.
    ///
    /// Paginates through the SDK transport until the last page. Non-success HTTP responses are
    /// returned as [`LlmError::ApiError`] without touching the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if the API request fails or returns an auth error.
    #[tracing::instrument(name = "llm.claude.list_models_remote", skip_all)]
    pub async fn list_models_remote(
        &self,
    ) -> Result<Vec<crate::model_cache::RemoteModelInfo>, LlmError> {
        let models = self.transport.list_models().await?;

        let cache = crate::model_cache::ModelCache::for_slug("claude");
        cache.save(&models).await?;
        Ok(models)
    }

    /// Build the `thinking` request parameter and the matching `effort`.
    ///
    /// Models with preserved thinking get `block_binding: drop_block` (and an explicit
    /// `adaptive` type when thinking is not configured) so a prefix change degrades to dropped
    /// reasoning instead of a 400. Unrecognised models never get an implicit thinking parameter.
    fn build_thinking_param(&self) -> (Option<BetaThinkingConfigParam>, Option<ThinkingEffort>) {
        let cap = self.capabilities();
        let drop_block = self.thinking_binding_active();
        let adaptive = || {
            let mut param = BetaThinkingConfigAdaptive::new();
            if drop_block {
                param = param.block_binding(
                    BetaThinkingBlockBinding::new()
                        .prefix_mismatch_behavior(BetaThinkingPrefixMismatchBehavior::DropBlock),
                );
            }
            if cap.summarized_thinking_display {
                param = param.display(BetaThinkingDisplayMode::Summarized);
            }
            BetaThinkingConfigParam::Adaptive(param)
        };
        match &self.thinking {
            Some(ThinkingConfig::Extended { budget_tokens }) if cap.prefers_effort => {
                let effort = budget_to_effort(*budget_tokens);
                tracing::warn!(
                    model = %self.model,
                    budget_tokens,
                    ?effort,
                    "budget_tokens is unsupported for this model; auto-converting to effort"
                );
                (Some(adaptive()), Some(effort))
            }
            Some(ThinkingConfig::Extended { budget_tokens }) => (
                Some(BetaThinkingConfigParam::Enabled(
                    BetaThinkingConfigEnabled::new(i64::from(*budget_tokens)),
                )),
                None,
            ),
            Some(ThinkingConfig::Adaptive { effort }) => (Some(adaptive()), *effort),
            // Unknown future variants: treat as no thinking.
            _ if drop_block => (Some(adaptive()), None),
            _ => (None, None),
        }
    }

    /// Thinking and effort parameters shared by every request body.
    ///
    /// Sampling overrides (`temperature`, `top_p`, `top_k`) are never sent: current Claude models
    /// reject them. A set override is reported once per provider.
    fn thinking_request(&self) -> ThinkingRequest {
        self.warn_sampling_ignored();
        let (thinking, effort) = self.build_thinking_param();
        ThinkingRequest {
            thinking,
            output_config: effort
                .map(|effort| BetaOutputConfig::new().effort(effort_level(effort))), // lgtm[rust/cleartext-logging]
        }
    }

    fn warn_sampling_ignored(&self) {
        let Some(ov) = &self.generation_overrides else {
            return;
        };
        if (ov.temperature.is_some() || ov.top_p.is_some() || ov.top_k.is_some())
            && !self
                .sampling_warned
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!(
                model = %self.model,
                "sampling overrides (temperature, top_p, top_k) are ignored: Claude requests never carry them"
            );
        }
    }

    fn beta_list(&self, has_tools: bool) -> Vec<&'static str> {
        let mut headers = Vec::new();
        let cap = self.capabilities();

        if self.enable_extended_context && cap.needs_1m_beta {
            headers.push(ANTHROPIC_BETA_EXTENDED_CONTEXT);
        }

        if self.thinking.is_some()
            && has_tools
            && cap.needs_interleaved_beta
            && matches!(self.thinking, Some(ThinkingConfig::Extended { .. }))
        {
            headers.push(ANTHROPIC_BETA_INTERLEAVED_THINKING);
        }

        headers.extend(self.active_betas().map(BetaFeature::header));

        if cap.extended_ttl_beta && matches!(self.prompt_cache_ttl, Some(CacheTtl::OneHour)) {
            headers.push(ANTHROPIC_BETA_EXTENDED_CACHE_TTL);
        }

        headers
    }

    /// The `anthropic-beta` header value of a request.
    #[cfg(test)]
    fn beta_header(&self, has_tools: bool) -> Option<String> {
        let headers = self.beta_list(has_tools);
        (!headers.is_empty()).then(|| headers.join(","))
    }

    /// Set `betas` and `speed` of `params` to the features this provider currently sends.
    fn apply_latched_features(&self, params: &mut MessageCreateParams, has_tools: bool) {
        params.speed = match self.speed_wire() {
            Some(speed) => Nullable::Some(speed),
            None => Nullable::Unset,
        };
        let betas: Vec<AnthropicBeta> = self
            .beta_list(has_tools)
            .into_iter()
            .map(AnthropicBeta::from)
            .collect();
        params.betas = (!betas.is_empty()).then_some(betas);
    }

    /// The SDK params every request path starts from: model, `max_tokens`, system, gated history,
    /// thinking, effort, speed and betas.
    fn message_params(
        &self,
        history: &impl GatedHistory,
        system: Option<Vec<BetaTextBlockParam>>,
        thinking: ThinkingRequest,
        has_tools: bool,
    ) -> MessageCreateParams {
        let mut params = MessageCreateParams::new(
            self.model.as_str(),
            history.to_messages(),
            i64::from(self.max_tokens),
        );
        params.system = system.map(MessageCreateSystem::Blocks);
        params.thinking = thinking.thinking;
        params.output_config = thinking.output_config;
        self.apply_latched_features(&mut params, has_tools);
        params
    }

    /// Build the `context_management` field for server-side compaction.
    /// Returns `None` when `server_compaction` is disabled or the beta header was rejected.
    fn context_management(&self) -> Option<BetaContextManagementConfig> {
        if !self.compaction_active() {
            return None;
        }
        let trigger = i64::from(self.effective_compaction_trigger().get());
        let edit = BetaCompact20260112Edit::new()
            .pause_after_compaction(false)
            .trigger(BetaInputTokensTrigger::new(trigger));
        Some(
            BetaContextManagementConfig::new()
                .add_edit(BetaContextManagementConfigEdit::Compact20260112(edit)),
        )
    }

    /// The wire `tools[]` of `tools`, cached per tool set, with the cache breakpoint on the last.
    ///
    /// # Errors
    ///
    /// [`LlmError::Json`] when a tool's parameters are not a schema the API accepts.
    pub(crate) fn get_or_build_api_tools(
        &self,
        tools: &[ToolDefinition],
    ) -> Result<Vec<BetaToolUnion>, LlmError> {
        let key = tool_cache_key(tools);
        let mut guard = self.tool_cache.lock();
        if let Some((cached_key, ref cached_tools)) = *guard
            && cached_key == key
        {
            return Ok(cached_tools.clone());
        }
        let mut built = tools
            .iter()
            .map(|t| {
                let description = build_tool_description(
                    &t.description,
                    t.output_schema.as_ref(),
                    self.forward_output_schema,
                    self.output_schema_hint_bytes,
                    self.max_tool_description_bytes,
                    t.name.as_str(),
                );
                api_tool(t.name.as_str(), description, &t.parameters)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(last) = built.last_mut() {
            last.cache_control = Nullable::Some(build_cache_control(self.prompt_cache_ttl));
        }
        let built: Vec<BetaToolUnion> = built.into_iter().map(BetaToolUnion::from).collect();
        *guard = Some((key, built.clone()));
        Ok(built)
    }

    fn store_cache_usage(&self, usage: &types::ApiUsage) {
        record_api_usage(&self.usage, usage, self.effective_speed());
    }

    /// Bill `earlier` (attempts of the same call that were resent) as auxiliary usage of the
    /// response now on record, so a resend never makes the first attempt vanish from cost.
    fn carry_earlier_usage(&self, earlier: Option<crate::provider::TokenUsage>) {
        let Some(earlier) = earlier else { return };
        self.usage.record(self.usage.last().map(|mut last| {
            let mut total = last.auxiliary.unwrap_or_default();
            total += earlier;
            last.auxiliary = Some(total);
            last
        }));
    }

    fn has_image_parts(messages: &[Message]) -> bool {
        messages
            .iter()
            .any(|m| m.parts.iter().any(|p| matches!(p, MessagePart::Image(_))))
    }

    fn cap_block_cache_controls(
        tool_blocks: usize,
        system_blocks: Option<&[BetaTextBlockParam]>,
        chat_messages: Option<&mut [BetaMessageParam]>,
    ) {
        let tagged_blocks = tool_blocks
            + system_blocks.map_or(0, |system| {
                system
                    .iter()
                    .filter(|block| block.cache_control.is_some())
                    .count()
            });

        if tagged_blocks >= Self::MAX_CACHE_CONTROL_BLOCKS {
            Self::clear_message_cache_controls(chat_messages);
            return;
        }

        let remaining = Self::MAX_CACHE_CONTROL_BLOCKS - tagged_blocks;
        Self::retain_last_message_cache_controls(chat_messages, remaining);
    }

    fn clear_message_cache_controls(chat_messages: Option<&mut [BetaMessageParam]>) {
        Self::retain_last_message_cache_controls(chat_messages, 0);
    }

    fn retain_last_message_cache_controls(
        chat_messages: Option<&mut [BetaMessageParam]>,
        keep: usize,
    ) {
        let mut seen = 0usize;
        if let Some(chat) = chat_messages {
            for content in chat.iter_mut().rev().filter_map(content_mut) {
                let BetaMessageContentParam::Blocks(blocks) = content else {
                    continue;
                };
                for slot in blocks.iter_mut().rev().filter_map(cache_control_mut) {
                    if slot.is_some() {
                        if seen < keep {
                            seen += 1;
                        } else {
                            *slot = Nullable::Unset;
                        }
                    }
                }
            }
        }
    }

    /// Whether the conversation must end on a non-assistant turn for this request.
    ///
    /// Sonnet 4.6+ and the Opus 4.7+/Sonnet 5 generation reject assistant prefill
    /// unconditionally (`rejects_prefill`). Opus 4.6 only rejects it while thinking is
    /// enabled, which is why that case additionally checks `prefers_effort` alongside
    /// `thinking_param`. Either way, the API returns 400 if the message history ends with
    /// an assistant turn. Shared by every request-construction path (`build_request`,
    /// `chat_with_tools`, `chat_with_tools_stream`, `chat_typed`, `debug_request_json`) so the
    /// gate cannot drift out of sync between call sites again (#5903, #6145, #6146).
    fn no_prefill(&self, thinking_param: Option<&BetaThinkingConfigParam>) -> bool {
        let cap = self.capabilities();
        cap.rejects_prefill || (cap.prefers_effort && thinking_param.is_some())
    }

    /// Strip trailing assistant messages from a structured chat history when [`Self::no_prefill`]
    /// requires the request to end on a non-assistant turn.
    fn strip_trailing_assistant_structured(no_prefill: bool, wire: &mut WireHistory) {
        if no_prefill {
            wire.strip_trailing_assistant();
        }
    }

    /// Strip trailing assistant messages from a plain (non-structured) chat history when
    /// [`Self::no_prefill`] requires the request to end on a non-assistant turn.
    fn strip_trailing_assistant_plain(no_prefill: bool, chat_messages: &mut Vec<BetaMessageParam>) {
        if !no_prefill {
            return;
        }
        while matches!(chat_messages.last(), Some(BetaMessageParam::Assistant(_))) {
            chat_messages.pop();
        }
    }

    /// Split `messages` into a system prompt and a structured chat history, ready to send:
    /// cache-control blocks are capped at Anthropic's budget and the no-prefill gate has
    /// already been applied.
    ///
    /// This is the production path that builds a [`GatedStructuredHistory`] for a request —
    /// the wrapper's tuple field is private to this module, so a raw `Vec<BetaMessageParam>`
    /// returned by calling `split_messages_structured` directly cannot reach
    /// [`Self::message_params`]. `split_messages_structured`
    /// itself is intentionally NOT imported at this module's top level (see the local `use`
    /// inside this function) to additionally keep it off autocomplete at call sites — belt and
    /// braces on top of the type-level guarantee (#5903, #6146, #6155/#6156, #6158).
    fn structured_history(
        &self,
        messages: &[Message],
        thinking_param: Option<&BetaThinkingConfigParam>,
        cache_tool_blocks: usize,
        directives: DirectiveRendering,
    ) -> (Option<Vec<BetaTextBlockParam>>, GatedStructuredHistory) {
        use self::request::split_messages_structured_scoped;
        use crate::provider::ThinkingScope;

        let thinking_scope = match Self::request_policy(messages) {
            Some(policy) => policy.thinking,
            None if self.capabilities().preserved_thinking => ThinkingScope::CurrentTurn,
            None => ThinkingScope::Verbatim,
        };
        let SplitHistory { system, mut wire } = split_messages_structured_scoped(
            messages,
            SplitOptions {
                cache_user_messages: self.cache_user_messages,
                ttl: self.prompt_cache_ttl,
                thinking_scope,
                directives,
            },
        );
        let system_blocks =
            system.map(|s| split_system_into_blocks(&s, &self.model, self.prompt_cache_ttl));
        Self::cap_block_cache_controls(
            cache_tool_blocks,
            system_blocks.as_deref(),
            Some(wire.messages_mut()),
        );
        Self::strip_trailing_assistant_structured(self.no_prefill(thinking_param), &mut wire);
        (system_blocks, GatedStructuredHistory::new(wire))
    }

    /// The policy the agent stamped on `messages[0]` for this request, if any.
    fn request_policy(messages: &[Message]) -> Option<crate::provider::RequestPolicy> {
        messages.first().and_then(|m| m.metadata.request_policy)
    }

    /// How directives are placed on the tool-path wire: as a mid-conversation system message
    /// when the model accepts it and the API has not rejected it yet, as user text otherwise.
    fn directive_rendering(&self) -> DirectiveRendering {
        if self.capabilities().mid_conversation_system
            && !self.beta_latches.mid_conversation_system_rejected()
        {
            DirectiveRendering::SystemMessage
        } else {
            DirectiveRendering::UserText
        }
    }

    /// [`Self::structured_history`] for the tool path, plus the per-conversation prefix guard.
    ///
    /// With a [`crate::provider::RequestPolicy`] on `messages[0]` the wire projection is
    /// compared with the last successful request of the same conversation. On divergence the
    /// thinking blocks from the divergence point on are dropped from the wire (a trailing run,
    /// which the API accepts) and reported through [`GuardedHistory::guard`]; the fingerprint of
    /// what is actually sent is committed only after the API accepted the request.
    fn guarded_history(
        &self,
        messages: &[Message],
        thinking_param: Option<&BetaThinkingConfigParam>,
        tools: &[ToolDefinition],
    ) -> GuardedHistory {
        let (system, mut history) =
            self.structured_history(messages, thinking_param, 1, self.directive_rendering());
        let Some(policy) = Self::request_policy(messages) else {
            return GuardedHistory {
                system,
                history,
                guard: GuardOutcome::default(),
            };
        };
        let tools_key = tool_cache_key(tools);
        let mut fingerprint =
            WireFingerprint::of(system.as_deref(), tools_key, history.wire().messages());
        let mut dropped = crate::ThinkingReplay::Intact;
        if let Some(divergence) = self
            .prefix_guard
            .previous(policy.conversation)
            .and_then(|previous| fingerprint.divergence_from(&previous))
        {
            let history_index = history.wire().history_index_of(divergence.wire_index);
            let removed = history.drop_thinking_from(divergence.wire_index);
            tracing::info_span!(
                "llm.claude.prefix_guard",
                reason = divergence.reason.as_str(),
                wire_index = divergence.wire_index,
                history_index,
                thinking_dropped = removed,
            )
            .in_scope(|| tracing::info!("request no longer extends the previous prefix"));
            if removed {
                fingerprint =
                    WireFingerprint::of(system.as_deref(), tools_key, history.wire().messages());
                dropped = crate::ThinkingReplay::Dropped {
                    first_message_index: history_index,
                };
            }
        }
        GuardedHistory {
            system,
            history,
            guard: GuardOutcome {
                pending: Some((policy.conversation, fingerprint)),
                dropped,
            },
        }
    }

    /// Whether a non-success response means the API does not take a `system` message inside
    /// `messages[]`; latches the fallback so the next attempt renders directives as user text.
    fn latch_mid_conversation_system(
        &self,
        status: reqwest::StatusCode,
        body: &str,
        history: &GatedStructuredHistory,
    ) -> bool {
        if !history.has_mid_conversation_system()
            || !is_mid_conversation_system_rejection(status, body)
        {
            return false;
        }
        if self.beta_latches.reject_mid_conversation_system() {
            tracing::warn!(
                model = %self.model,
                "API rejected a mid-conversation system message; rendering directives as user text"
            );
        }
        true
    }

    /// Split `messages` into a system prompt and a plain chat history, with the no-prefill gate
    /// already applied. Same construction guarantee as [`Self::structured_history`].
    fn plain_history(
        &self,
        messages: &[Message],
        thinking_param: Option<&BetaThinkingConfigParam>,
    ) -> (Option<Vec<BetaTextBlockParam>>, GatedPlainHistory) {
        use self::request::split_messages;

        let (system, mut chat_messages) = split_messages(messages);
        Self::strip_trailing_assistant_plain(self.no_prefill(thinking_param), &mut chat_messages);
        let system_blocks =
            system.map(|s| split_system_into_blocks(&s, &self.model, self.prompt_cache_ttl));
        (system_blocks, GatedPlainHistory::new(chat_messages))
    }

    /// Params of a tool request, as `chat_with_tools[_stream]` and the keepalive ping send it.
    fn tool_params(
        &self,
        history: &GatedStructuredHistory,
        system: Option<Vec<BetaTextBlockParam>>,
        thinking: ThinkingRequest,
        api_tools: Vec<BetaToolUnion>,
    ) -> MessageCreateParams {
        let has_tools = !api_tools.is_empty();
        let mut params = self.message_params(history, system, thinking, has_tools);
        params.tools = Some(api_tools);
        if let Some(context_management) = self.context_management() {
            params.context_management = Nullable::Some(context_management);
        }
        params
    }

    /// The params a request with `messages` and `tools` would send, for the debug dump.
    fn debug_params(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<MessageCreateParams, LlmError> {
        if tools.is_empty() {
            return Ok(self.request_params(messages));
        }
        let thinking = self.thinking_request();
        // The real request logs a prefix divergence; the dump must not log it a second time.
        let GuardedHistory {
            system, history, ..
        } = tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
            self.guarded_history(messages, thinking.thinking.as_ref(), tools)
        });
        let api_tools = self.get_or_build_api_tools(tools)?;
        Ok(self.tool_params(&history, system, thinking, api_tools))
    }

    /// Params of a `chat`/`chat_stream` request.
    fn request_params(&self, messages: &[Message]) -> MessageCreateParams {
        let thinking = self.thinking_request();

        if Self::has_image_parts(messages) {
            let (system, history) = self.structured_history(
                messages,
                thinking.thinking.as_ref(),
                0,
                DirectiveRendering::UserText,
            );
            return self.message_params(&history, system, thinking, false);
        }

        let (system, history) = self.plain_history(messages, thinking.thinking.as_ref());
        self.message_params(&history, system, thinking, false)
    }

    /// Reqwest request used by the request-shape tests.
    #[cfg(test)]
    fn build_request(&self, messages: &[Message], stream: bool) -> reqwest::RequestBuilder {
        let params = self.request_params(messages);
        let mut req = reqwest::Client::new().post("http://claude.invalid/v1/messages");
        if let Some(betas) = &params.betas {
            let list: Vec<&str> = betas.iter().map(AnthropicBeta::as_str).collect();
            req = req.header("anthropic-beta", list.join(","));
        }
        let mut body = serde_json::to_value(&params).expect("claude request serializes");
        if stream {
            body["stream"] = true.into();
        }
        req.header("content-type", "application/json").json(&body)
    }

    /// POST a non-streaming body through the SDK transport.
    async fn post_sdk(
        &self,
        params: Box<MessageCreateParams>,
    ) -> Result<Result<ClaudeReply, (reqwest::StatusCode, String)>, LlmError> {
        let posted = self
            .transport
            .post(
                params,
                &Attempt {
                    usage: Some(&self.usage),
                    status: self.status_tx.as_ref(),
                },
            )
            .await?;
        self.decode_posted(posted)
    }

    fn decode_posted(
        &self,
        posted: Posted,
    ) -> Result<Result<ClaudeReply, (reqwest::StatusCode, String)>, LlmError> {
        match posted {
            Posted::Reply(raw) => match ClaudeReply::decode(&raw, &self.provider_name) {
                Ok(reply) => Ok(Ok(reply)),
                Err(error) => {
                    if let Some(usage) = ClaudeReply::usage_of(&raw) {
                        self.store_cache_usage(&usage);
                    }
                    Err(error)
                }
            },
            Posted::Rejected(status, text) => Ok(Err((status, text))),
        }
    }

    #[tracing::instrument(name = "llm.claude.send_request", skip_all)]
    async fn send_request(&self, messages: &[Message]) -> Result<String, LlmError> {
        loop {
            let resp = match self
                .post_sdk(Box::new(self.request_params(messages)))
                .await?
            {
                Ok(resp) => resp,
                Err((status, text)) => {
                    if self.handle_beta_rejection(status, &text, "") {
                        continue;
                    }
                    crate::http::log_api_error_body("claude", status, &text);
                    return Err(claude_error(status, &text));
                }
            };
            if let Some(ref usage) = resp.usage {
                log_cache_usage(usage);
                self.store_cache_usage(usage);
            }
            check_refusal(
                &self.provider_name,
                resp.stop_reason.as_deref(),
                resp.stop_details.as_ref(),
            )?;
            return resp.text().ok_or(LlmError::EmptyResponse {
                provider: "claude".into(),
            });
        }
    }

    /// Send a streaming tool-use request and return a [`crate::sse::ToolSseStream`].
    ///
    /// Used by `SpeculativeStreamDrainer` to intercept `InputJsonDelta` events for early
    /// speculative dispatch while assembling the final `ChatResponse` at stream end.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the API returns a non-2xx status.
    #[tracing::instrument(
        name = "llm.claude.tools_stream",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier())
    )]
    pub async fn chat_with_tools_stream(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<crate::sse::ToolSseStream, LlmError> {
        let api_tools = self.get_or_build_api_tools(tools)?;
        self.usage.clear_response();

        loop {
            let thinking = self.thinking_request();
            let GuardedHistory {
                system,
                history,
                guard,
            } = self.guarded_history(messages, thinking.thinking.as_ref(), tools);
            let params = Box::new(self.tool_params(&history, system, thinking, api_tools.clone()));
            let events = match self.open_stream(params).await? {
                Ok(events) => events,
                Err((status, text)) => {
                    if self.handle_beta_rejection(status, &text, "tool stream")
                        || self.latch_mid_conversation_system(status, &text, &history)
                    {
                        continue;
                    }
                    crate::http::log_api_error_body("claude", status, &text);
                    return Err(claude_error(status, &text));
                }
            };

            let dropped = guard.dropped;
            guard.commit(&self.prefix_guard);
            let events = claude_events_to_tool_stream(
                events,
                &self.stream_limits,
                &self.provider_name,
                Arc::clone(&self.usage),
                self.effective_speed(),
            );
            return Ok(translate_replay_events(
                events,
                history.wire().history_indices().to_vec(),
                dropped,
            ));
        }
    }

    /// Send one structured-output request and return the `input` of the first `tool_use` block.
    ///
    /// Returns `Ok(None)` when the response carries no `tool_use`. In [`TypedToolMode::Auto`] the
    /// system prompt additionally instructs the model to call the tool, since `tool_choice`
    /// cannot force it.
    #[tracing::instrument(name = "llm.claude.typed_tool", skip_all)]
    async fn call_typed_tool(
        &self,
        messages: &[Message],
        tool: &ToolDefinition,
        mode: TypedToolMode,
    ) -> Result<Option<serde_json::Value>, LlmError> {
        let api_tool = api_tool(
            tool.name.as_str(),
            tool.description.clone(),
            &tool.parameters,
        )?;
        let thinking = self.thinking_request();
        let (mut system_blocks, chat_messages) = self.structured_history(
            messages,
            thinking.thinking.as_ref(),
            0,
            DirectiveRendering::UserText,
        );
        let tool_choice = match mode {
            TypedToolMode::Forced => {
                BetaToolChoice::Tool(BetaToolChoiceTool::new(tool.name.as_str()))
            }
            TypedToolMode::Auto => {
                system_blocks
                    .get_or_insert_with(Vec::new)
                    .push(system_block(
                        format!(
                            "You must answer by calling the `{}` tool exactly once; do not \
                             reply with plain text.",
                            tool.name.as_str()
                        ),
                        None,
                    ));
                BetaToolChoice::Auto(BetaToolChoiceAuto::new())
            }
        };
        let mut params =
            Box::new(self.message_params(&chat_messages, system_blocks, thinking, true));
        params.tools = Some(vec![BetaToolUnion::from(api_tool)]);
        params.tool_choice = Some(tool_choice);
        loop {
            self.apply_latched_features(&mut params, true);
            let resp = match self.post_sdk(params.clone()).await? {
                Ok(resp) => resp,
                Err((status, text)) => {
                    if self.handle_beta_rejection(status, &text, "typed") {
                        params.thinking = self.build_thinking_param().0;
                        continue;
                    }
                    crate::http::log_api_error_body("claude", status, &text);
                    return Err(claude_error(status, &text));
                }
            };
            if let Some(ref usage) = resp.usage {
                log_cache_usage(usage);
                self.store_cache_usage(usage);
            }
            check_refusal(
                &self.provider_name,
                resp.stop_reason.as_deref(),
                resp.stop_details.as_ref(),
            )?;
            return Ok(resp.content.into_iter().find_map(|block| match block {
                ReplyBlock::ToolUse { input, .. } => Some(input),
                _ => None,
            }));
        }
    }

    /// Keep resent attempts on the books when the attempt that ended the call reported nothing.
    ///
    /// A non-empty slot already carries them (see [`Self::carry_earlier_usage`]), so it is left
    /// alone.
    fn restore_resent_usage(&self, resent: Option<ResentAttempts>) {
        let Some(resent) = resent else { return };
        if self.usage.last().is_none() {
            self.usage.record(Some(ResponseUsage {
                auxiliary: Some(resent.billed),
                speed: resent.speed,
                ..ResponseUsage::default()
            }));
        }
    }

    /// Send one structured-output request and return the joined text of the response.
    ///
    /// The text is constrained by `output_config.format`, so no tool and no `tool_choice` is
    /// involved and the call works on models that forbid a forced tool choice.
    #[tracing::instrument(name = "llm.claude.structured_text", skip_all)]
    async fn call_structured_text(
        &self,
        messages: &[Message],
        schema: serde_json::Value,
    ) -> Result<String, LlmError> {
        let mut thinking = self.thinking_request();
        let (system_blocks, chat_messages) = self.structured_history(
            messages,
            thinking.thinking.as_ref(),
            0,
            DirectiveRendering::UserText,
        );
        let output_config = thinking
            .output_config
            .take()
            .unwrap_or_default()
            .format(BetaJsonOutputFormat::new(schema));
        thinking.output_config = Some(output_config);
        let params = Box::new(self.message_params(&chat_messages, system_blocks, thinking, false));
        let mut resent = None;
        let result = self.send_structured_text(params, &mut resent).await;
        self.restore_resent_usage(resent);
        result
    }

    /// Send `params` until a response passes schema enforcement or the call fails.
    ///
    /// `resent` collects what the attempts that were resent have been billed.
    async fn send_structured_text(
        &self,
        mut params: Box<MessageCreateParams>,
        resent: &mut Option<ResentAttempts>,
    ) -> Result<String, LlmError> {
        let mut schema_retries_left = STRUCTURED_SCHEMA_RETRIES;
        loop {
            self.apply_latched_features(&mut params, false);
            let resp = match self.post_sdk(params.clone()).await? {
                Ok(resp) => resp,
                Err((status, text)) => {
                    if self.handle_beta_rejection(status, &text, "structured") {
                        params.thinking = self.build_thinking_param().0;
                        continue;
                    }
                    crate::http::log_api_error_body("claude", status, &text);
                    return Err(claude_error(status, &text));
                }
            };
            if let Some(ref usage) = resp.usage {
                log_cache_usage(usage);
                self.store_cache_usage(usage);
                self.carry_earlier_usage(resent.map(|attempts| attempts.billed));
            }
            check_refusal(
                &self.provider_name,
                resp.stop_reason.as_deref(),
                resp.stop_details.as_ref(),
            )?;
            if resp.stop_reason.as_deref() == Some("schema_enforcement_failed") {
                if schema_retries_left == 0 {
                    return Err(LlmError::StructuredParse(
                        "schema_enforcement_failed".to_owned(),
                    ));
                }
                schema_retries_left -= 1;
                if let Some(last) = self.usage.last() {
                    *resent = Some(ResentAttempts::from(last));
                }
                tracing::warn!("claude structured output failed schema enforcement; resending");
                continue;
            }
            return Ok(resp
                .content
                .into_iter()
                .rev()
                .find_map(|block| match block {
                    ReplyBlock::Text(text) => Some(text),
                    _ => None,
                })
                .unwrap_or_default());
        }
    }

    #[tracing::instrument(name = "llm.claude.send_stream_request", skip_all)]
    async fn send_stream_request(
        &self,
        messages: &[Message],
    ) -> Result<EventStream<BetaMessageStreamEvent>, LlmError> {
        loop {
            match self
                .open_stream(Box::new(self.request_params(messages)))
                .await?
            {
                Ok(events) => return Ok(events),
                Err((status, text)) => {
                    if self.handle_beta_rejection(status, &text, "streaming") {
                        continue;
                    }
                    crate::http::log_api_error_body("claude", status, &text);
                    return Err(claude_error(status, &text));
                }
            }
        }
    }

    /// Open a streaming request through the SDK transport.
    async fn open_stream(
        &self,
        params: Box<MessageCreateParams>,
    ) -> Result<Result<EventStream<BetaMessageStreamEvent>, (reqwest::StatusCode, String)>, LlmError>
    {
        let streamed = self
            .transport
            .post_stream(
                params,
                &Attempt {
                    usage: Some(&self.usage),
                    status: self.status_tx.as_ref(),
                },
            )
            .await?;
        Ok(match streamed {
            transport::Streamed::Events(events) => Ok(*events),
            transport::Streamed::Rejected(status, text) => Err((status, text)),
        })
    }
}

impl ClaudeProvider {
    /// A clone that reads and writes this instance's usage, for a stream that reports its
    /// usage only after the call returned.
    pub(crate) fn sharing_usage_clone(&self) -> Self {
        let mut clone = self.clone();
        clone.usage = Arc::clone(&self.usage);
        clone
    }

    /// The instance one router dispatch attempt calls: the tool cache and prefix guard stay
    /// shared, the usage tracker is its own, so concurrent calls never read each other's usage.
    pub(crate) fn attempt_clone(&self) -> Self {
        Self {
            tool_cache: Arc::clone(&self.tool_cache),
            prefix_guard: Arc::clone(&self.prefix_guard),
            ..self.clone()
        }
    }

    pub(crate) fn take_superseded_usage(&self) -> Vec<crate::provider::ResponseUsage> {
        self.usage.take_superseded()
    }
}

impl LlmProvider for ClaudeProvider {
    fn supersede_response_usage(&self) {
        self.usage.supersede();
    }

    fn context_window(&self) -> Option<usize> {
        let cap = self.capabilities();
        let window = if self.enable_extended_context {
            cap.extended_window()
        } else {
            cap.default_window()
        };
        window.map(|w| w.get() as usize)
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
        self.usage.clear_response();
        let events = self.send_stream_request(messages).await?;
        Ok(claude_events_to_stream(
            events,
            &self.stream_limits,
            &self.provider_name,
            Arc::clone(&self.usage),
            self.effective_speed(),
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
    async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
        Err(LlmError::EmbedUnsupported {
            provider: "claude".into(),
        })
    }

    fn supports_embeddings(&self) -> bool {
        false
    }

    fn name(&self) -> &str {
        &self.provider_name
    }

    fn model_identifier(&self) -> &str {
        &self.model
    }

    fn supports_structured_output(&self) -> bool {
        true
    }

    async fn chat_typed<T>(&self, messages: &[Message]) -> Result<T, LlmError>
    where
        T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static,
        Self: Sized,
    {
        let (schema_value, _) = crate::provider::cached_schema::<T>()?;
        let type_name = crate::provider::short_type_name::<T>();
        if self.capabilities().structured_outputs
            && let Some(schema) = structured::claude_structured_schema(&schema_value)
        {
            let text = self.call_structured_text(messages, schema).await?;
            return serde_json::from_str::<T>(&text)
                .map_err(|e| LlmError::StructuredParse(e.to_string()));
        }
        let tool = ToolDefinition {
            name: format!("submit_{type_name}").into(),
            description: format!("Submit the structured {type_name} result"),
            parameters: schema_value,
            output_schema: None,
        };
        let mode = if self.capabilities().forbids_forced_tool_choice {
            TypedToolMode::Auto
        } else {
            TypedToolMode::Forced
        };
        let no_tool_use = || LlmError::StructuredParse("no tool_use block in response".into());

        let mut input = self.call_typed_tool(messages, &tool, mode).await?;
        if input.is_none() && mode == TypedToolMode::Auto {
            let mut nudged = messages.to_vec();
            nudged.push(Message::from_legacy(
                Role::User,
                format!(
                    "Respond by calling the `{}` tool with the result.",
                    tool.name.as_str()
                ),
            ));
            self.supersede_response_usage();
            input = self.call_typed_tool(&nudged, &tool, mode).await?;
        }
        let input = input.ok_or_else(no_tool_use)?;
        serde_json::from_value::<T>(input).map_err(|e| LlmError::StructuredParse(e.to_string()))
    }
    fn supports_vision(&self) -> bool {
        true
    }

    fn supports_tool_use(&self) -> bool {
        true
    }

    fn last_response_usage(&self) -> Option<crate::provider::ResponseUsage> {
        self.usage.last()
    }

    fn last_ttft_ms(&self) -> Option<u64> {
        self.usage.last_ttft_ms()
    }

    fn thinking_binding(&self) -> crate::provider::ThinkingBinding {
        if self.capabilities().preserved_thinking {
            crate::provider::ThinkingBinding::PrefixBound
        } else {
            crate::provider::ThinkingBinding::Unbound
        }
    }

    fn prefix_cache(&self) -> crate::provider::PrefixCache {
        if self.cache_user_messages {
            crate::provider::PrefixCache::Prefix {
                ttl: Some(self.prompt_cache_ttl.unwrap_or_default().duration()),
            }
        } else {
            crate::provider::PrefixCache::None
        }
    }

    fn debug_request_json(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        stream: bool,
    ) -> serde_json::Value {
        let params = self.debug_params(messages, tools);
        let dump = params.and_then(|params| {
            let mut body = serde_json::to_value(&params)?;
            if let Some(object) = body.as_object_mut() {
                if stream {
                    object.insert("stream".to_owned(), true.into());
                }
                if let Some(betas) = &params.betas {
                    let list: Vec<&str> = betas.iter().map(AnthropicBeta::as_str).collect();
                    object.insert("anthropic-beta".to_owned(), list.join(",").into());
                }
            }
            Ok(body)
        });
        dump.unwrap_or_else(|e| serde_json::json!({ "serialization_error": e.to_string() }))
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
        let api_tools = self.get_or_build_api_tools(tools)?;

        loop {
            let thinking = self.thinking_request();
            let GuardedHistory {
                system,
                history,
                guard,
            } = self.guarded_history(messages, thinking.thinking.as_ref(), tools);
            let params = Box::new(self.tool_params(&history, system, thinking, api_tools.clone()));
            let resp = match self.post_sdk(params).await? {
                Ok(resp) => resp,
                Err((status, text)) => {
                    if self.handle_beta_rejection(status, &text, "tool use")
                        || self.latch_mid_conversation_system(status, &text, &history)
                    {
                        continue;
                    }
                    crate::http::log_api_error_body("claude", status, &text);
                    return Err(claude_error(status, &text));
                }
            };
            tracing::debug!(
                stop_reason = ?resp.stop_reason,
                content_blocks = resp.content.len(),
                "Claude chat_with_tools response"
            );
            if let Some(ref usage) = resp.usage {
                log_cache_usage(usage);
                self.store_cache_usage(usage);
            }
            if let crate::ThinkingReplay::Dropped {
                first_message_index,
            } = resp.thinking_replay()
            {
                tracing::warn!(
                    first_message_index,
                    "Claude dropped thinking blocks whose prefix changed"
                );
            }
            check_refusal(
                &self.provider_name,
                resp.stop_reason.as_deref(),
                resp.stop_details.as_ref(),
            )?;
            let mut parsed = parse_tool_response(resp);
            parsed.set_replay(guard.merged_replay(parsed.replay(), history.wire()));
            guard.commit(&self.prefix_guard);
            tracing::debug!(summary = %parsed.log_summary(), "parsed ChatResponse");
            return Ok(parsed);
        }
    }

    #[tracing::instrument(
        name = "llm.claude.keepalive",
        skip_all,
        fields(provider = self.name(), model = self.model_identifier(), tool_count = req.tools.len())
    )]
    async fn keepalive_ping(
        &self,
        req: &crate::provider::KeepaliveRequest,
    ) -> Result<crate::provider::KeepaliveOutcome, LlmError> {
        use crate::provider::{KeepaliveOutcome, KeepaliveSkip};

        let api_tools = self.get_or_build_api_tools(&req.tools)?;
        let thinking = self.thinking_request();
        let max_tokens = crate::provider::keepalive_output_cap(thinking.budget_tokens());
        let GuardedHistory {
            system, history, ..
        } = self.guarded_history(&req.messages, thinking.thinking.as_ref(), &req.tools);
        let mut params = Box::new(self.tool_params(&history, system, thinking, api_tools));
        params.max_tokens = i64::from(max_tokens);
        // Same conservative estimate as `cache_min_tokens` (1 token ~ 4 bytes).
        let estimated_tokens = serde_json::to_vec(&params).map_or(0, |b| b.len() / 4);
        if estimated_tokens < cache::cache_min_tokens(&self.model) {
            return Ok(KeepaliveOutcome::Skipped(KeepaliveSkip::BelowMinCacheable));
        }
        // No usage tracker, status channel or retries: a ping must leave no trace on the
        // provider and the service owns back-off.
        let posted = self.transport.post_once(params).await?;
        let resp = match self.decode_posted(posted)? {
            Ok(resp) => resp,
            Err((status, text)) => {
                crate::http::log_api_error_body("claude", status, &text);
                return Err(claude_error(status, &text));
            }
        };
        let usage = resp
            .usage
            .as_ref()
            .map_or_default(|u| response_usage_from_api(u, self.effective_speed()));
        Ok(KeepaliveOutcome::Pinged(usage))
    }
}
