// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use anthropic::error::StreamError;
use anthropic::streaming::EventStream;
use anthropic::types::beta::messages::{
    BetaContentBlockDelta, BetaContentBlockStartEventContentBlock, BetaInputTransformation,
    BetaMessageDeltaEvent, BetaMessageStreamEvent, BetaStopReason,
};
use eventsource_stream::Eventsource;
use serde::Deserialize;
use tokio_stream::StreamExt;
use zeph_common::ToolCallId;
use zeph_common::http::strip_leading_bom;
use zeph_config::{ServiceSpeed, StreamLimits};

use crate::claude::StreamUsage;
use crate::claude::reply::{lenient_transformation, refusal_details, refusal_from_json};
use crate::error::{ApiErrorDetail, LlmError, check_refusal};
use crate::gemini::UsageMetadata;
use crate::openai::{OpenAiUsage, check_refusal_field};
use crate::provider::{ChatStream, StreamChunk, ThinkingBlock, ToolUseRequest};
use crate::thinking_replay::ThinkingReplay;
use crate::usage::UsageTracker;

/// An internal SSE event emitted by `claude_events_to_tool_stream`.
///
/// Never exposed as a `StreamChunk` downstream — the drainer consumes these and
/// surfaces only `StreamChunk` variants, keeping `StreamChunk` exhaustiveness stable
/// (critic M3). `pub` so `zeph-core` can use the drainer without feature-gating.
#[non_exhaustive]
#[derive(Debug)]
pub enum ToolSseEvent {
    /// Tool block opened: id and name are now known, before any `InputJsonDelta` for this index.
    ///
    /// Emitted at `content_block_start` so the drainer can populate `tool_meta` immediately
    /// and avoid the timing gap where deltas arrive before the `ToolCallComplete` stop event.
    ToolBlockStart {
        index: usize,
        id: ToolCallId,
        name: String,
    },
    /// Incremental JSON fragment for the tool at `index`.
    InputJsonDelta { index: usize, delta: String },
    /// A tool-use block is fully received: carries the complete accumulated JSON.
    ToolCallComplete {
        index: usize,
        id: ToolCallId,
        name: String,
        full_json: String,
    },
    /// Accumulated thinking text chunk (pass-through for `StreamChunk::Thinking`).
    ThinkingChunk(String),
    /// Completed thinking block (thinking text + signature) ready for `ChatResponse`.
    ThinkingBlockDone(ThinkingBlock),
    /// A new text content block opened; the following chunks belong to it, not to the previous
    /// text block.
    TextBlockStart,
    /// Regular assistant text chunk.
    ContentChunk(String),
    /// Server-side compaction summary.
    Compaction(String),
    /// The provider dropped thinking blocks from the request (from `message_start`).
    ThinkingReplay(ThinkingReplay),
    /// Parse error.
    Error(LlmError),
}

/// A stream of internal tool SSE events, used by `SpeculativeStreamDrainer`.
pub type ToolSseStream = std::pin::Pin<Box<dyn tokio_stream::Stream<Item = ToolSseEvent> + Send>>;

/// State machine for accumulating multi-event Claude SSE blocks.
#[derive(Default)]
struct ClaudeSseState {
    /// Provider name reported in [`LlmError::Refused`].
    provider: String,
    /// When `Some`, we are accumulating a compaction block. Holds the summary text so far.
    compaction_buf: Option<String>,
    /// Tracks the current in-flight tool-use block: `(index, id, name, accumulated_json)`.
    tool_block: Option<(usize, String, String, String)>,
    /// Tracks the current in-flight thinking block: `(accumulated_thinking, accumulated_signature)`.
    thinking_block: Option<(String, String)>,
    /// `message_stop` arrived: the response ended on the provider's terminal event.
    completed: bool,
    /// `input_transformations` of a `message_start` that failed validation, read leniently.
    recovered_transformations: Vec<BetaInputTransformation>,
    /// Payload of the in-flight `redacted_thinking` block, emitted at `content_block_stop`.
    redacted_thinking: Option<String>,
    /// Set once a thinking block exceeded `max_thinking_bytes`. A truncated block fails its
    /// signature check and every later block is bound to it, so all remaining thinking in the
    /// response is dropped whole rather than truncated.
    thinking_dropped: bool,
    /// Where the usage the stream reports is recorded; `None` records nothing.
    usage: Option<Arc<UsageTracker>>,
    /// Usage reported so far by `message_start` and `message_delta`, merged.
    stream_usage: StreamUsage,
    /// Speed the request was sent with; used when the response reports none.
    speed: ServiceSpeed,
}

/// Convert a Claude event stream into a `ChatStream`.
pub(crate) fn claude_events_to_stream(
    events: EventStream<BetaMessageStreamEvent>,
    limits: &StreamLimits,
    provider: &str,
    usage: Arc<UsageTracker>,
    speed: ServiceSpeed,
) -> ChatStream {
    let limits = limits.clone();
    let provider = provider.to_owned();
    let s = async_stream::stream! {
        let mut state = ClaudeSseState { provider, usage: Some(usage), speed, ..Default::default() };
        let mut pinned = std::pin::pin!(events);
        while let Some(item) = pinned.next().await {
            match item {
                Ok(ev) => {
                    for chunk in handle_claude_event(&mut state, &ev, &limits) {
                        yield chunk;
                    }
                }
                Err(e) => {
                    match stream_error(&mut state, &e) {
                        Recovery::Stop(err) => {
                            yield Err(err);
                            return;
                        }
                        Recovery::Text(text) if !text.is_empty() => yield Ok(StreamChunk::Content(text)),
                        Recovery::Text(_) | Recovery::Continue => {}
                    }
                }
            }
        }
        if !state.completed {
            yield Err(truncated_stream());
        }
    };
    Box::pin(s)
}

/// Convert a Claude event stream into a [`ToolSseStream`].
///
/// Emits `ToolSseEvent` variants so `SpeculativeStreamDrainer` can intercept
/// `InputJsonDelta` events for early speculative dispatch, while passing other
/// events through to reconstruct a `ChatResponse` at the end.
pub(crate) fn claude_events_to_tool_stream(
    events: EventStream<BetaMessageStreamEvent>,
    limits: &StreamLimits,
    provider: &str,
    usage: Arc<UsageTracker>,
    speed: ServiceSpeed,
) -> ToolSseStream {
    let limits = limits.clone();
    let provider = provider.to_owned();
    let s = async_stream::stream! {
        let mut state = ClaudeSseState { provider, usage: Some(usage), speed, ..Default::default() };
        let mut pinned = std::pin::pin!(events);
        while let Some(item) = pinned.next().await {
            match item {
                Ok(ev) => {
                    for tool_ev in handle_claude_tool_event(&mut state, &ev, &limits) {
                        yield tool_ev;
                    }
                }
                Err(e) => {
                    match stream_error(&mut state, &e) {
                        Recovery::Stop(err) => {
                            yield ToolSseEvent::Error(err);
                            return;
                        }
                        Recovery::Text(text) if !text.is_empty() => yield ToolSseEvent::ContentChunk(text),
                        Recovery::Text(_) | Recovery::Continue => {}
                    }
                    if let Some(replay) = take_recovered_replay(&mut state) {
                        yield replay;
                    }
                }
            }
        }
        if !state.completed {
            yield ToolSseEvent::Error(truncated_stream());
        }
    };
    Box::pin(s)
}

/// What to do after a stream failure.
enum Recovery {
    /// The failure lost nothing the turn depends on; keep reading.
    Continue,
    /// The event failed validation but carried this text: forward it.
    Text(String),
    /// End the turn with this error.
    Stop(LlmError),
}

fn truncated_stream() -> LlmError {
    LlmError::SseParse("Claude stream ended before message_stop".to_owned())
}

/// Handle a stream failure. Only what is provably harmless is skipped (unknown event or block
/// kinds, lost thinking); a lost text or tool-input fragment, an undecodable terminal event or
/// anything without a recoverable value ends the turn with an error.
fn stream_error(state: &mut ClaudeSseState, error: &StreamError) -> Recovery {
    match error {
        StreamError::Decode(decode) => {
            if decode.is_too_large() {
                return Recovery::Stop(LlmError::SseParse(format!(
                    "Claude stream event exceeds the size limit: {error}"
                )));
            }
            let raw = decode
                .unvalidated::<BetaMessageStreamEvent>()
                .and_then(|event| serde_json::to_value(&event).ok());
            let Some(raw) = raw else {
                return Recovery::Stop(LlmError::SseParse(format!(
                    "Claude stream event could not be read: {error}"
                )));
            };
            tracing::warn!(%error, "claude stream event failed validation; recovering it");
            recover_undecodable(state, &raw)
        }
        StreamError::Event(event) => Recovery::Stop(LlmError::SseParse(format!(
            "Claude stream error ({}): {}",
            event.error_type().map_or("unknown", |t| t.as_str()),
            event.message().unwrap_or_default()
        ))),
        other => Recovery::Stop(LlmError::SseParse(other.to_string())),
    }
}

fn json_str<'a>(value: &'a serde_json::Value, path: &[&str]) -> Option<&'a str> {
    path.iter()
        .try_fold(value, |v, key| v.get(key))
        .and_then(serde_json::Value::as_str)
}

fn lost(what: &str) -> Recovery {
    Recovery::Stop(LlmError::SseParse(format!(
        "Claude stream lost {what}; the reply would be incomplete"
    )))
}

/// Decide the fate of an event that failed SDK validation, from its raw JSON.
fn recover_undecodable(state: &mut ClaudeSseState, raw: &serde_json::Value) -> Recovery {
    match json_str(raw, &["type"]) {
        Some("message_start") => recover_message_start(state, raw),
        Some("message_delta") => recover_message_delta(state, raw),
        Some("message_stop") => {
            state.completed = true;
            Recovery::Continue
        }
        Some("content_block_stop") => lost("a content_block_stop"),
        Some("content_block_start") => match json_str(raw, &["content_block", "type"]) {
            Some("tool_use") => poison_tool(state),
            Some("compaction") => lost("a compaction block"),
            Some("thinking" | "redacted_thinking") => {
                drop_thinking(state);
                Recovery::Continue
            }
            _ => Recovery::Continue,
        },
        Some("content_block_delta") => match json_str(raw, &["delta", "type"]) {
            Some("text_delta") => match raw.pointer("/delta/text") {
                None | Some(serde_json::Value::Null) => Recovery::Continue,
                Some(serde_json::Value::String(text)) => Recovery::Text(text.clone()),
                Some(_) => lost("a text delta"),
            },
            Some("input_json_delta") => poison_tool(state),
            Some("compaction_delta") => lost("a compaction delta"),
            Some("thinking_delta" | "signature_delta") => {
                drop_thinking(state);
                Recovery::Continue
            }
            _ => Recovery::Continue,
        },
        Some(_) => Recovery::Continue,
        None => lost("an event of unknown type"),
    }
}

/// A lost `tool_use` fragment makes the call unusable and ends the turn with an error.
fn poison_tool(state: &mut ClaudeSseState) -> Recovery {
    state.tool_block = None;
    Recovery::Stop(LlmError::InvalidResponse {
        provider: state.provider.clone(),
        message: "a tool_use block of the stream could not be decoded".to_owned(),
    })
}

fn recover_message_start(state: &mut ClaudeSseState, raw: &serde_json::Value) -> Recovery {
    let Some(message) = raw.get("message") else {
        return lost("message_start");
    };
    record_reported_usage(state, message.get("usage").map(StreamUsage::from_json));
    state.recovered_transformations = message
        .get("input_transformations")
        .and_then(serde_json::Value::as_array)
        .map_or_default(|items| items.iter().filter_map(lenient_transformation).collect());
    Recovery::Continue
}

/// Recover what `message_delta` carries (stop reason, refusal details, usage) field by field.
fn recover_message_delta(state: &mut ClaudeSseState, raw: &serde_json::Value) -> Recovery {
    let Some(stop_reason) = json_str(raw, &["delta", "stop_reason"]) else {
        return lost("the stop reason of message_delta");
    };
    record_reported_usage(state, raw.get("usage").map(StreamUsage::from_json));
    let details = raw
        .pointer("/delta/stop_details")
        .and_then(refusal_from_json);
    if let Err(refused) = check_refusal(&state.provider, Some(stop_reason), details.as_ref()) {
        return Recovery::Stop(refused);
    }
    Recovery::Continue
}

/// The thinking-replay report of a recovered `message_start`, once.
fn take_recovered_replay(state: &mut ClaudeSseState) -> Option<ToolSseEvent> {
    let transformations = std::mem::take(&mut state.recovered_transformations);
    match ThinkingReplay::from_transformations(&transformations) {
        ThinkingReplay::Intact => None,
        dropped @ ThinkingReplay::Dropped { .. } => Some(ToolSseEvent::ThinkingReplay(dropped)),
    }
}

/// Convert a Gemini streaming response into a `ChatStream`.
///
/// The `usageMetadata` of an event replaces what `usage` holds, so the last one, which carries
/// the totals, is what stays.
pub(crate) fn gemini_sse_to_stream(
    response: reqwest::Response,
    usage: Arc<UsageTracker>,
) -> ChatStream {
    let events = strip_leading_bom(response.bytes_stream()).eventsource();
    Box::pin(events.filter_map(move |event| match event {
        Ok(event) => parse_gemini_sse_event(&event.data, &usage),
        Err(e) => Some(Err(LlmError::SseParse(e.to_string()))),
    }))
}

/// Convert an `OpenAI` streaming response into a `ChatStream`.
///
/// A refusal arrives as `delta.refusal` fragments; they are collected and reported as one
/// [`LlmError::Refused`] naming `provider` when the reply ends.
///
/// With a `usage` tracker, the usage chunk of a request that asked for it is recorded there, and
/// a refusal is reported only after that chunk so a refused reply is still billed.
pub(crate) fn openai_sse_to_stream(
    response: reqwest::Response,
    provider: &str,
    usage: Option<Arc<UsageTracker>>,
) -> ChatStream {
    let mut state = OpenAiStreamState::new(provider);
    state.usage = usage;
    Box::pin(async_stream::stream! {
        let mut events = std::pin::pin!(strip_leading_bom(response.bytes_stream()).eventsource());
        while let Some(event) = events.next().await {
            match event {
                Ok(event) => {
                    if let Some(item) = parse_openai_sse_event(&event.data, &mut state) {
                        yield item;
                    }
                }
                Err(e) => {
                    yield Err(state
                        .take_refusal()
                        .err()
                        .unwrap_or_else(|| LlmError::SseParse(e.to_string())));
                }
            }
        }
        if let Err(refused) = state.take_refusal() {
            yield Err(refused);
        }
    })
}

/// What one `OpenAI` stream accumulates across its events.
struct OpenAiStreamState {
    provider: String,
    /// Refusal text collected from the deltas.
    text: String,
    /// Receives the usage chunk, when the request asked for one.
    usage: Option<Arc<UsageTracker>>,
}

impl OpenAiStreamState {
    fn new(provider: &str) -> Self {
        Self {
            provider: provider.to_owned(),
            text: String::new(),
            usage: None,
        }
    }

    fn push_refusal(&mut self, fragment: &str) {
        let remaining = ApiErrorDetail::MAX_MESSAGE_CHARS
            .saturating_mul(char::MAX_LEN_UTF8)
            .saturating_sub(self.text.len());
        self.text.push_str(zeph_common::text::truncate_to_bytes_ref(
            fragment,
            zeph_common::text::ByteLimit::new(remaining),
        ));
    }

    /// The collected refusal as an error, reported once.
    fn take_refusal(&mut self) -> Result<(), LlmError> {
        check_refusal_field(&self.provider, Some(&std::mem::take(&mut self.text)))
    }
}

/// Handle one Claude event on the text-streaming path.
fn handle_claude_event(
    state: &mut ClaudeSseState,
    event: &BetaMessageStreamEvent,
    limits: &StreamLimits,
) -> Vec<Result<StreamChunk, LlmError>> {
    match event {
        BetaMessageStreamEvent::MessageStart(e) => {
            record_reported_usage(state, Some(StreamUsage::from_start(&e.message.usage)));
            vec![]
        }
        BetaMessageStreamEvent::ContentBlockStart(e) => {
            if matches!(
                e.content_block,
                BetaContentBlockStartEventContentBlock::Compaction(_)
            ) {
                tracing::debug!("Claude compaction block started");
                state.compaction_buf = Some(String::new());
            }
            vec![]
        }
        BetaMessageStreamEvent::ContentBlockStop(_) => {
            if let Some(summary) = state.compaction_buf.take().filter(|s| !s.is_empty()) {
                tracing::info!(
                    summary_len = summary.len(),
                    "Claude server-side compaction block completed in stream"
                );
                return vec![Ok(StreamChunk::Compaction(summary))];
            }
            vec![]
        }
        BetaMessageStreamEvent::MessageDelta(e) => {
            on_message_delta(state, e).map(Err).into_iter().collect()
        }
        BetaMessageStreamEvent::MessageStop(_) => {
            state.completed = true;
            vec![]
        }
        BetaMessageStreamEvent::ContentBlockDelta(e) => match &e.delta {
            BetaContentBlockDelta::Text(d) if !d.text.is_empty() => {
                vec![Ok(StreamChunk::Content(d.text.clone()))]
            }
            BetaContentBlockDelta::Compaction(d) => {
                if let (Some(buf), Some(content)) =
                    (state.compaction_buf.as_mut(), d.content.as_deref())
                {
                    append_capped(buf, content, limits.max_compaction_bytes);
                }
                vec![]
            }
            BetaContentBlockDelta::Thinking(d) if !d.thinking.is_empty() => {
                vec![Ok(StreamChunk::Thinking(d.thinking.clone()))]
            }
            BetaContentBlockDelta::Signature(_) => {
                tracing::debug!("Claude signature_delta (not emitted to stream)");
                vec![]
            }
            _ => vec![],
        },
        _ => vec![],
    }
}

/// Handle one Claude event on the tool-use streaming path.
///
/// Emits `ToolSseEvent` variants so `SpeculativeStreamDrainer` can handle
/// `InputJsonDelta` incrementally while accumulating thinking blocks for the
/// final `ChatResponse` (critic H2).
fn handle_claude_tool_event(
    state: &mut ClaudeSseState,
    event: &BetaMessageStreamEvent,
    limits: &StreamLimits,
) -> Vec<ToolSseEvent> {
    match event {
        BetaMessageStreamEvent::MessageStart(e) => {
            record_reported_usage(state, Some(StreamUsage::from_start(&e.message.usage)));
            let transformations = e
                .message
                .input_transformations
                .as_deref()
                .unwrap_or_default();
            match ThinkingReplay::from_transformations(transformations) {
                ThinkingReplay::Intact => vec![],
                dropped @ ThinkingReplay::Dropped { .. } => {
                    vec![ToolSseEvent::ThinkingReplay(dropped)]
                }
            }
        }
        BetaMessageStreamEvent::ContentBlockStart(e) => match &e.content_block {
            BetaContentBlockStartEventContentBlock::Text(_) => {
                vec![ToolSseEvent::TextBlockStart]
            }
            BetaContentBlockStartEventContentBlock::RedactedThinking(b) => {
                if !state.thinking_dropped {
                    if b.data.len() > limits.max_thinking_bytes {
                        drop_thinking_over_cap(state, limits.max_thinking_bytes);
                    } else {
                        state.redacted_thinking = Some(b.data.clone());
                    }
                }
                vec![]
            }
            BetaContentBlockStartEventContentBlock::Compaction(_) => {
                state.compaction_buf = Some(String::new());
                vec![]
            }
            BetaContentBlockStartEventContentBlock::ToolUse(b) => {
                let index = usize::try_from(e.index).unwrap_or_default();
                state.tool_block = Some((index, b.id.clone(), b.name.clone(), String::new()));
                vec![ToolSseEvent::ToolBlockStart {
                    index,
                    id: b.id.clone().into(),
                    name: b.name.clone(),
                }]
            }
            BetaContentBlockStartEventContentBlock::Thinking(_) => {
                state.thinking_block = Some((String::new(), String::new()));
                vec![]
            }
            _ => vec![],
        },
        BetaMessageStreamEvent::ContentBlockStop(_) => finish_tool_block(state),
        BetaMessageStreamEvent::ContentBlockDelta(e) => {
            handle_tool_delta(state, e.index, &e.delta, limits)
        }
        BetaMessageStreamEvent::MessageDelta(e) => on_message_delta(state, e)
            .map(ToolSseEvent::Error)
            .into_iter()
            .collect(),
        BetaMessageStreamEvent::MessageStop(_) => {
            state.completed = true;
            vec![]
        }
        _ => vec![],
    }
}

/// Close the current block and emit what it completed.
fn finish_tool_block(state: &mut ClaudeSseState) -> Vec<ToolSseEvent> {
    let mut events = vec![];
    if let Some(summary) = state.compaction_buf.take().filter(|s| !s.is_empty()) {
        tracing::info!(
            summary_len = summary.len(),
            "Claude server-side compaction block completed in tool stream"
        );
        events.push(ToolSseEvent::Compaction(summary));
    }
    if let Some((index, id, name, json)) = state.tool_block.take() {
        events.push(ToolSseEvent::ToolCallComplete {
            index,
            id: id.into(),
            name,
            full_json: json,
        });
    }
    let thinking_block = state.thinking_block.take();
    let redacted = state.redacted_thinking.take();
    if !state.thinking_dropped {
        if let Some((thinking, signature)) = thinking_block
            && (!thinking.is_empty() || !signature.is_empty())
        {
            events.push(ToolSseEvent::ThinkingBlockDone(ThinkingBlock::Thinking {
                thinking,
                signature,
            }));
        }
        if let Some(data) = redacted {
            events.push(ToolSseEvent::ThinkingBlockDone(ThinkingBlock::Redacted {
                data,
            }));
        }
    }
    events
}

fn handle_tool_delta(
    state: &mut ClaudeSseState,
    block_index: i64,
    delta: &BetaContentBlockDelta,
    limits: &StreamLimits,
) -> Vec<ToolSseEvent> {
    match delta {
        BetaContentBlockDelta::Text(d) if !d.text.is_empty() => {
            vec![ToolSseEvent::ContentChunk(d.text.clone())]
        }
        BetaContentBlockDelta::Compaction(d) => {
            if let (Some(buf), Some(content)) =
                (state.compaction_buf.as_mut(), d.content.as_deref())
            {
                append_capped(buf, content, limits.max_compaction_bytes);
            }
            vec![]
        }
        BetaContentBlockDelta::InputJson(d) if !d.partial_json.is_empty() => {
            if let Some((_, _, _, ref mut json)) = state.tool_block {
                if json.len() >= limits.max_tool_json_bytes {
                    tracing::warn!(
                        cap = limits.max_tool_json_bytes,
                        "tool JSON buffer exceeded cap; discarding excess"
                    );
                } else {
                    json.push_str(&d.partial_json);
                }
            }
            vec![ToolSseEvent::InputJsonDelta {
                index: usize::try_from(block_index).unwrap_or_default(),
                delta: d.partial_json.clone(),
            }]
        }
        BetaContentBlockDelta::Thinking(d) if !d.thinking.is_empty() => {
            if let Some((ref t, ref s)) = state.thinking_block
                && !state.thinking_dropped
            {
                if t.len() + s.len() + d.thinking.len() > limits.max_thinking_bytes {
                    drop_thinking_over_cap(state, limits.max_thinking_bytes);
                } else if let Some((ref mut t, _)) = state.thinking_block {
                    t.push_str(&d.thinking);
                }
            }
            vec![ToolSseEvent::ThinkingChunk(d.thinking.clone())]
        }
        BetaContentBlockDelta::Signature(d) if !d.signature.is_empty() => {
            if let Some((ref t, ref s)) = state.thinking_block
                && !state.thinking_dropped
            {
                if t.len() + s.len() + d.signature.len() > limits.max_thinking_bytes {
                    drop_thinking_over_cap(state, limits.max_thinking_bytes);
                } else if let Some((_, ref mut s)) = state.thinking_block {
                    s.push_str(&d.signature);
                }
            }
            vec![]
        }
        _ => vec![],
    }
}

/// Drop the in-flight thinking block and every later one in this response.
///
/// A truncated or lost block fails its signature check and later blocks are bound to it, so the
/// whole remaining thinking is discarded rather than cut.
fn drop_thinking(state: &mut ClaudeSseState) {
    state.thinking_dropped = true;
    state.thinking_block = None;
    state.redacted_thinking = None;
}

fn drop_thinking_over_cap(state: &mut ClaudeSseState, cap: usize) {
    tracing::warn!(
        cap,
        "thinking block exceeded cap; dropping it and all later thinking in this response"
    );
    drop_thinking(state);
}

/// Merge the usage an event reports into the stream's running total and record it.
fn record_reported_usage(state: &mut ClaudeSseState, reported: Option<StreamUsage>) {
    let (Some(tracker), Some(reported)) = (state.usage.clone(), reported) else {
        return;
    };
    state.stream_usage.merge(reported);
    crate::claude::record_stream_usage(&tracker, &state.stream_usage, state.speed);
}

/// Handle a `message_delta` event: record its usage (a refused response is billed too), then
/// return [`LlmError::Refused`] when it reports a refusal.
fn on_message_delta(state: &mut ClaudeSseState, event: &BetaMessageDeltaEvent) -> Option<LlmError> {
    record_reported_usage(state, event.usage.as_ref().map(StreamUsage::from_delta));
    let stop_reason = event.delta.stop_reason.as_ref().map(BetaStopReason::as_str);
    let details = event.delta.stop_details.as_ref().and_then(refusal_details);
    if let Err(refused) = check_refusal(&state.provider, stop_reason, details.as_ref()) {
        return Some(refused);
    }
    None
}

/// Append `add` to `buf` without letting `buf` exceed `cap` bytes, cutting on a char boundary.
fn append_capped(buf: &mut String, add: &str, cap: usize) {
    let remaining = cap.saturating_sub(buf.len());
    if add.len() <= remaining {
        buf.push_str(add);
        return;
    }
    tracing::warn!(cap, "compaction buffer exceeded cap; discarding excess");
    buf.push_str(zeph_common::text::truncate_to_bytes_ref(
        add,
        zeph_common::text::ByteLimit::new(remaining),
    ));
}

fn parse_openai_sse_event(
    data: &str,
    state: &mut OpenAiStreamState,
) -> Option<Result<StreamChunk, LlmError>> {
    if data == "[DONE]" {
        return state.take_refusal().err().map(Err);
    }

    match serde_json::from_str::<OpenAiStreamChunk>(data) {
        Ok(chunk) => {
            // The usage chunk has no choices, so it is read before them.
            let reported = chunk.usage.is_some();
            if let (Some(tracker), Some(usage)) = (&state.usage, &chunk.usage) {
                tracker.record(Some(usage.into()));
            }
            let Some(choice) = chunk.choices.first() else {
                return reported
                    .then(|| state.take_refusal().err().map(Err))
                    .flatten();
            };
            if let Some(fragment) = choice.delta.refusal.as_deref() {
                state.push_refusal(fragment);
            }
            // With usage still to come, the refusal waits for it.
            if choice.finish_reason.is_some()
                && (state.usage.is_none() || reported)
                && let Err(refused) = state.take_refusal()
            {
                return Some(Err(refused));
            }
            let reasoning = choice
                .delta
                .reasoning_content
                .as_deref()
                .unwrap_or_default();
            if !reasoning.is_empty() {
                return Some(Ok(StreamChunk::Thinking(reasoning.to_owned())));
            }
            let content = choice.delta.content.as_deref().unwrap_or_default();
            if content.is_empty() {
                None
            } else {
                Some(Ok(StreamChunk::Content(content.to_owned())))
            }
        }
        Err(e) => Some(Err(LlmError::SseParse(format!(
            "failed to parse SSE data: {e}"
        )))),
    }
}

#[derive(Deserialize)]
struct OpenAiStreamChunk {
    choices: Vec<OpenAiStreamChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Deserialize)]
struct OpenAiStreamChoice {
    delta: OpenAiStreamDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct OpenAiStreamDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
}

fn parse_gemini_sse_event(
    data: &str,
    usage: &UsageTracker,
) -> Option<Result<StreamChunk, LlmError>> {
    let resp: GeminiStreamResponse = match serde_json::from_str(data) {
        Ok(r) => r,
        Err(e) => {
            return Some(Err(LlmError::SseParse(format!(
                "failed to parse Gemini SSE data: {e}"
            ))));
        }
    };

    if let Some(meta) = &resp.usage_metadata {
        usage.record(Some(meta.into()));
    }

    let parts = resp.candidates.first()?.content.as_ref()?.parts.as_slice();

    // Collect thinking, content, and function call parts separately.
    // NOTE: Gemini delivers functionCall as a complete object per SSE event (not streamed
    // incrementally like OpenAI). If this behavior changes, an accumulator similar to
    // ClaudeSseState would be needed.
    let mut thinking = String::new();
    let mut content = String::new();
    let mut tool_calls: Vec<ToolUseRequest> = Vec::new();
    for part in parts {
        if let Some(ref fc) = part.function_call {
            tool_calls.push(ToolUseRequest {
                id: uuid::Uuid::new_v4().to_string().into(),
                name: fc.name.clone().into(),
                input: fc
                    .args
                    .clone()
                    .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::default())),
            });
        } else if let Some(text) = part.text.as_deref()
            && !text.is_empty()
        {
            if part.thought == Some(true) {
                thinking.push_str(text);
            } else {
                content.push_str(text);
            }
        }
    }

    // Tool calls take priority. Text alongside tool calls is discarded (matches non-streaming
    // behavior in gemini.rs where ChatResponse::ToolUse is returned instead of Text).
    if !tool_calls.is_empty() {
        if !content.is_empty() {
            tracing::debug!(
                dropped_text_len = content.len(),
                "text dropped in favor of tool calls in Gemini SSE event"
            );
        }
        return Some(Ok(StreamChunk::ToolUse(tool_calls)));
    }

    // Prioritize thinking over content (mirrors OpenAI reasoning_content handling).
    if !thinking.is_empty() {
        Some(Ok(StreamChunk::Thinking(thinking)))
    } else if !content.is_empty() {
        Some(Ok(StreamChunk::Content(content)))
    } else {
        None
    }
}

#[derive(Deserialize)]
struct GeminiStreamResponse {
    #[serde(default, rename = "usageMetadata")]
    usage_metadata: Option<UsageMetadata>,
    #[serde(default)]
    candidates: Vec<GeminiStreamCandidate>,
}

#[derive(Deserialize)]
struct GeminiStreamCandidate {
    content: Option<GeminiStreamContent>,
}

#[derive(Deserialize)]
struct GeminiStreamContent {
    #[serde(default)]
    parts: Vec<GeminiStreamPart>,
}

/// SSE-specific function call part. Mirrors `GeminiFunctionCall` in `gemini.rs` but kept
/// separate to allow independent serde evolution for the streaming path.
#[derive(Deserialize)]
struct GeminiStreamFunctionCall {
    name: String,
    #[serde(default)]
    args: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct GeminiStreamPart {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    thought: Option<bool>,
    #[serde(default, rename = "functionCall")]
    function_call: Option<GeminiStreamFunctionCall>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;
    use zeph_config::StreamLimits;

    #[tokio::test]
    async fn openai_stream_accepts_a_leading_byte_order_mark() {
        let body = "\u{feff}data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
        let response = reqwest::Response::from(http::Response::new(body));
        let chunks: Vec<_> = openai_sse_to_stream(response, "openai", None)
            .collect()
            .await;
        assert_matches!(chunks.as_slice(), [Ok(StreamChunk::Content(text))] if text == "hi");
    }

    fn claude_event(data: &str, event_type: &str) -> BetaMessageStreamEvent {
        let mut value: serde_json::Value = serde_json::from_str(data).unwrap();
        value["type"] = event_type.into();
        if event_type.starts_with("content_block") && value.get("index").is_none() {
            value["index"] = 0.into();
        }
        if event_type == "content_block_start" {
            let block = &mut value["content_block"];
            let defaults = match block["type"].as_str() {
                Some("thinking") => vec![("thinking", ""), ("signature", "")],
                Some("text") => vec![("text", "")],
                _ => vec![],
            };
            for (key, default) in defaults {
                if block.get(key).is_none() {
                    block[key] = default.into();
                }
            }
            if block["type"] == "tool_use" && block.get("input").is_none() {
                block["input"] = serde_json::json!({});
            }
        }
        if event_type == "message_start" {
            let message = &mut value["message"];
            for (key, default) in [
                ("id", serde_json::json!("msg_test")),
                ("type", serde_json::json!("message")),
                ("role", serde_json::json!("assistant")),
                ("model", serde_json::json!("claude-test")),
                ("content", serde_json::json!([])),
                ("stop_reason", serde_json::Value::Null),
                ("stop_sequence", serde_json::Value::Null),
                (
                    "usage",
                    serde_json::json!({"input_tokens": 0, "output_tokens": 0}),
                ),
            ] {
                if message.get(key).is_none() {
                    message[key] = default;
                }
            }
        }
        let raw: anthropic::Unvalidated<BetaMessageStreamEvent> =
            value.to_string().parse().unwrap();
        raw.try_into().unwrap()
    }

    fn parse_claude_sse_events(
        state: &mut ClaudeSseState,
        data: &str,
        event_type: &str,
        limits: &StreamLimits,
    ) -> Vec<Result<StreamChunk, LlmError>> {
        handle_claude_event(state, &claude_event(data, event_type), limits)
    }

    fn parse_tool_delta_event(
        state: &mut ClaudeSseState,
        data: &str,
        limits: &StreamLimits,
    ) -> Vec<ToolSseEvent> {
        parse_claude_tool_sse_events(state, data, "content_block_delta", limits)
    }

    fn parse_claude_tool_sse_events(
        state: &mut ClaudeSseState,
        data: &str,
        event_type: &str,
        limits: &StreamLimits,
    ) -> Vec<ToolSseEvent> {
        handle_claude_tool_event(state, &claude_event(data, event_type), limits)
    }

    #[test]
    fn claude_parse_text_delta() {
        let mut state = ClaudeSseState::default();
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#;
        let mut results = parse_claude_sse_events(
            &mut state,
            data,
            "content_block_delta",
            &StreamLimits::default(),
        );
        assert_eq!(results.len(), 1);
        let chunk = results.remove(0).unwrap();
        assert_matches!(chunk, StreamChunk::Content(s) if s == "Hello");
    }

    #[test]
    fn claude_parse_empty_text_delta() {
        let mut state = ClaudeSseState::default();
        let data =
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":""}}"#;
        let results = parse_claude_sse_events(
            &mut state,
            data,
            "content_block_delta",
            &StreamLimits::default(),
        );
        assert!(results.is_empty());
    }

    fn parse_openai(data: &str) -> Option<Result<StreamChunk, LlmError>> {
        parse_openai_sse_event(data, &mut OpenAiStreamState::new("my-openai"))
    }

    fn assert_refused(item: Option<Result<StreamChunk, LlmError>>, expected: &str) {
        let Some(Err(LlmError::Refused {
            provider,
            explanation: Some(text),
            ..
        })) = item
        else {
            panic!("expected a refusal, got {item:?}");
        };
        assert_eq!((provider.as_str(), text.as_str()), ("my-openai", expected));
    }

    #[test]
    fn openai_refusal_deltas_become_one_refused_error() {
        let mut refusal = OpenAiStreamState::new("my-openai");
        for data in [
            r#"{"choices":[{"delta":{"role":"assistant","content":null,"refusal":""}}]}"#,
            r#"{"choices":[{"delta":{"refusal":"I can't "}}]}"#,
            r#"{"choices":[{"delta":{"refusal":"help."}}]}"#,
        ] {
            assert!(parse_openai_sse_event(data, &mut refusal).is_none());
        }
        let end = r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#;
        assert_refused(parse_openai_sse_event(end, &mut refusal), "I can't help.");
        assert!(parse_openai_sse_event("[DONE]", &mut refusal).is_none());
    }

    #[test]
    fn openai_refusal_without_finish_reason_is_reported_at_done() {
        let mut refusal = OpenAiStreamState::new("my-openai");
        let data = r#"{"choices":[{"delta":{"refusal":"no"}}]}"#;
        assert!(parse_openai_sse_event(data, &mut refusal).is_none());
        assert_refused(parse_openai_sse_event("[DONE]", &mut refusal), "no");
    }

    #[test]
    fn openai_parse_text_chunk() {
        let data = r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#;
        let result = parse_openai(data);
        let chunk = result.unwrap().unwrap();
        assert_matches!(chunk, StreamChunk::Content(s) if s == "hi");
    }

    #[test]
    fn openai_parse_done_signal() {
        let result = parse_openai("[DONE]");
        assert!(result.is_none());
    }

    #[test]
    fn openai_parse_empty_content() {
        let data = r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#;
        let result = parse_openai(data);
        assert!(result.is_none());
    }

    #[test]
    fn openai_parse_invalid_json() {
        let result = parse_openai("not json");
        let err = result.unwrap().unwrap_err();
        assert!(err.to_string().contains("failed to parse SSE data"));
    }

    #[test]
    fn claude_thinking_delta_emitted_as_thinking_chunk() {
        let mut state = ClaudeSseState::default();
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"I need to think about this"}}"#;
        let mut results = parse_claude_sse_events(
            &mut state,
            data,
            "content_block_delta",
            &StreamLimits::default(),
        );
        assert_eq!(results.len(), 1);
        let chunk = results.remove(0).unwrap();
        assert_matches!(chunk, StreamChunk::Thinking(s) if s == "I need to think about this");
    }

    #[test]
    fn claude_thinking_delta_empty_not_emitted() {
        let mut state = ClaudeSseState::default();
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}"#;
        let results = parse_claude_sse_events(
            &mut state,
            data,
            "content_block_delta",
            &StreamLimits::default(),
        );
        assert!(results.is_empty());
    }

    #[test]
    fn openai_parse_reasoning_content_chunk() {
        let data =
            r#"{"choices":[{"delta":{"reasoning_content":"Let me reason"},"finish_reason":null}]}"#;
        let result = parse_openai(data);
        let chunk = result.unwrap().unwrap();
        assert_matches!(chunk, StreamChunk::Thinking(s) if s == "Let me reason");
    }

    #[test]
    fn claude_signature_delta_not_emitted_to_stream() {
        let mut state = ClaudeSseState::default();
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"abc123"}}"#;
        let results = parse_claude_sse_events(
            &mut state,
            data,
            "content_block_delta",
            &StreamLimits::default(),
        );
        assert!(results.is_empty());
    }

    #[test]
    fn claude_compaction_block_start_sets_buf() {
        let mut state = ClaudeSseState::default();
        assert!(state.compaction_buf.is_none());
        let data = r#"{"type":"content_block_start","index":0,"content_block":{"type":"compaction","content":null}}"#;
        let results = parse_claude_sse_events(
            &mut state,
            data,
            "content_block_start",
            &StreamLimits::default(),
        );
        assert!(results.is_empty());
        assert!(state.compaction_buf.is_some());
    }

    #[test]
    fn claude_non_compaction_block_start_leaves_buf_empty() {
        let mut state = ClaudeSseState::default();
        let data =
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#;
        let results = parse_claude_sse_events(
            &mut state,
            data,
            "content_block_start",
            &StreamLimits::default(),
        );
        assert!(results.is_empty());
        assert!(state.compaction_buf.is_none());
    }

    #[test]
    fn claude_compaction_delta_accumulated_into_buf() {
        let mut state = ClaudeSseState {
            compaction_buf: Some(String::new()),
            ..Default::default()
        };
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":"Summary text"}}"#;
        let results = parse_claude_sse_events(
            &mut state,
            data,
            "content_block_delta",
            &StreamLimits::default(),
        );
        assert!(results.is_empty());
        assert_eq!(state.compaction_buf.as_deref(), Some("Summary text"));
    }

    #[test]
    fn claude_compaction_delta_does_not_emit_content_chunk() {
        let mut state = ClaudeSseState {
            compaction_buf: Some("so far".to_owned()),
            ..Default::default()
        };
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":" more"}}"#;
        let results = parse_claude_sse_events(
            &mut state,
            data,
            "content_block_delta",
            &StreamLimits::default(),
        );
        // Must not emit a Content chunk while accumulating compaction.
        assert!(results.is_empty());
        assert_eq!(state.compaction_buf.as_deref(), Some("so far more"));
    }

    #[test]
    fn claude_compaction_stop_emits_compaction_chunk() {
        let mut state = ClaudeSseState {
            compaction_buf: Some("Final summary".to_owned()),
            ..Default::default()
        };
        let mut results = parse_claude_sse_events(
            &mut state,
            "{}",
            "content_block_stop",
            &StreamLimits::default(),
        );
        assert_eq!(results.len(), 1);
        let chunk = results.remove(0).unwrap();
        assert_matches!(chunk, StreamChunk::Compaction(s) if s == "Final summary",
            "expected Compaction chunk with full summary"
        );
        assert!(state.compaction_buf.is_none());
    }

    #[test]
    fn claude_stop_without_compaction_buf_returns_none() {
        let mut state = ClaudeSseState::default();
        let results = parse_claude_sse_events(
            &mut state,
            "{}",
            "content_block_stop",
            &StreamLimits::default(),
        );
        assert!(results.is_empty());
    }

    #[test]
    fn claude_compaction_buf_capped_at_32kib() {
        let mut state = ClaudeSseState {
            compaction_buf: Some("x".repeat(32 * 1024 - 1)),
            ..Default::default()
        };
        // Two-byte push that would exceed cap.
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":"ab"}}"#;
        parse_claude_sse_events(
            &mut state,
            data,
            "content_block_delta",
            &StreamLimits::default(),
        );
        let buf = state.compaction_buf.as_ref().unwrap();
        assert!(buf.len() <= 32 * 1024, "buffer must not exceed 32 KiB");
    }

    #[test]
    fn claude_full_compaction_sequence() {
        let mut state = ClaudeSseState::default();
        // 1. block_start with compaction type
        let start = r#"{"type":"content_block_start","index":0,"content_block":{"type":"compaction","content":null}}"#;
        assert!(
            parse_claude_sse_events(
                &mut state,
                start,
                "content_block_start",
                &StreamLimits::default()
            )
            .is_empty()
        );
        // 2. delta
        let delta = r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":"Summarized context"}}"#;
        assert!(
            parse_claude_sse_events(
                &mut state,
                delta,
                "content_block_delta",
                &StreamLimits::default()
            )
            .is_empty()
        );
        // 3. stop
        let mut results = parse_claude_sse_events(
            &mut state,
            "{}",
            "content_block_stop",
            &StreamLimits::default(),
        );
        assert_eq!(results.len(), 1);
        let chunk = results.remove(0).unwrap();
        assert_matches!(chunk, StreamChunk::Compaction(s) if s == "Summarized context");
    }

    #[test]
    fn claude_tool_sse_input_json_delta_emitted() {
        let mut state = ClaudeSseState {
            tool_block: Some((0, "toolu_01".into(), "bash".into(), String::new())),
            ..Default::default()
        };
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"ls"}}"#;
        let events = parse_claude_tool_sse_events(
            &mut state,
            data,
            "content_block_delta",
            &StreamLimits::default(),
        );
        assert_eq!(events.len(), 1);
        assert_matches!(&events[0], ToolSseEvent::InputJsonDelta { index: 0, delta } if delta == r#"{"cmd":"ls"#
        );
    }

    #[test]
    fn claude_tool_sse_tool_call_complete_on_stop() {
        let mut state = ClaudeSseState {
            tool_block: Some((
                1,
                "toolu_02".into(),
                "read_file".into(),
                r#"{"path":"a.rs"}"#.into(),
            )),
            ..Default::default()
        };
        let events = parse_claude_tool_sse_events(
            &mut state,
            "{}",
            "content_block_stop",
            &StreamLimits::default(),
        );
        assert!(state.tool_block.is_none());
        assert!(
            events.iter().any(|e| matches!(e, ToolSseEvent::ToolCallComplete { index: 1, name, .. } if name == "read_file"))
        );
    }

    #[test]
    fn claude_tool_sse_thinking_block_done_on_stop() {
        let mut state = ClaudeSseState {
            thinking_block: Some(("think".into(), "sig".into())),
            ..Default::default()
        };
        let events = parse_claude_tool_sse_events(
            &mut state,
            "{}",
            "content_block_stop",
            &StreamLimits::default(),
        );
        assert!(state.thinking_block.is_none());
        assert!(
            events.iter().any(|e| matches!(e, ToolSseEvent::ThinkingBlockDone(ThinkingBlock::Thinking { thinking, .. }) if thinking == "think"))
        );
    }

    #[test]
    fn gemini_parse_text_chunk() {
        let data = r#"{"candidates":[{"content":{"parts":[{"text":"Hello"}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        assert_matches!(chunk, StreamChunk::Content(s) if s == "Hello");
    }

    #[test]
    fn gemini_parse_thinking_chunk() {
        let data =
            r#"{"candidates":[{"content":{"parts":[{"text":"Let me think","thought":true}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        assert_matches!(chunk, StreamChunk::Thinking(s) if s == "Let me think");
    }

    #[test]
    fn gemini_parse_empty_text_skipped() {
        let data = r#"{"candidates":[{"content":{"parts":[{"text":""}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        assert!(result.is_none());
    }

    #[test]
    fn gemini_parse_no_candidates_skipped() {
        let data = r#"{"candidates":[]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        assert!(result.is_none());
    }

    #[test]
    fn gemini_parse_invalid_json_error() {
        let result = parse_gemini_sse_event("not json", &UsageTracker::default());
        let err = result.unwrap().unwrap_err();
        assert!(err.to_string().contains("failed to parse Gemini SSE data"));
    }

    #[test]
    fn gemini_parse_thought_false_emitted_as_content() {
        let data = r#"{"candidates":[{"content":{"parts":[{"text":"Regular","thought":false}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        assert_matches!(chunk, StreamChunk::Content(s) if s == "Regular");
    }

    #[test]
    fn gemini_parse_multi_part_thinking_priority() {
        // Multi-part event with both thinking and content parts — thinking takes priority.
        let data = r#"{"candidates":[{"content":{"parts":[{"text":"reasoning","thought":true},{"text":"answer"}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        assert_matches!(chunk, StreamChunk::Thinking(s) if s == "reasoning");
    }

    #[test]
    fn gemini_parse_single_function_call() {
        let data = r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"get_weather","args":{"city":"Paris"}}}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        match chunk {
            StreamChunk::ToolUse(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].name, "get_weather");
                assert_eq!(calls[0].input["city"], "Paris");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn gemini_parse_multiple_function_calls() {
        let data = r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"tool_a","args":{}}},{"functionCall":{"name":"tool_b","args":{"x":1}}}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        match chunk {
            StreamChunk::ToolUse(calls) => {
                assert_eq!(calls.len(), 2);
                assert_eq!(calls[0].name, "tool_a");
                assert_eq!(calls[1].name, "tool_b");
                assert_eq!(calls[1].input["x"], 1);
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn gemini_parse_function_call_no_args() {
        // Missing `args` field — should default to empty object.
        let data = r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"ping"}}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        match chunk {
            StreamChunk::ToolUse(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].name, "ping");
                assert!(calls[0].input.is_object());
                assert_eq!(calls[0].input.as_object().unwrap().len(), 0);
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn gemini_parse_function_call_null_args() {
        // Explicit `null` args — should also default to empty object.
        let data = r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"ping","args":null}}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        match chunk {
            StreamChunk::ToolUse(calls) => {
                assert_eq!(calls.len(), 1);
                assert!(calls[0].input.is_object());
                assert_eq!(calls[0].input.as_object().unwrap().len(), 0);
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn gemini_parse_mixed_text_and_function_call() {
        // Text alongside functionCall — tool call takes priority, text is dropped.
        let data = r#"{"candidates":[{"content":{"parts":[{"text":"Let me look that up"},{"functionCall":{"name":"search","args":{"q":"rust"}}}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        match chunk {
            StreamChunk::ToolUse(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].name, "search");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn gemini_parse_function_call_with_thinking() {
        // Thinking + functionCall — tool call takes priority.
        let data = r#"{"candidates":[{"content":{"parts":[{"text":"reasoning","thought":true},{"functionCall":{"name":"calc","args":{}}}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        match chunk {
            StreamChunk::ToolUse(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].name, "calc");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn gemini_parse_function_call_empty_name() {
        // Empty name is passed through — caller is responsible for validation.
        let data =
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"","args":{}}}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        match chunk {
            StreamChunk::ToolUse(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].name, "");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn gemini_parse_text_only_unaffected() {
        // Regression: pure text events must still return Content.
        let data = r#"{"candidates":[{"content":{"parts":[{"text":"Hello world"}]}}]}"#;
        let result = parse_gemini_sse_event(data, &UsageTracker::default());
        let chunk = result.unwrap().unwrap();
        assert_matches!(chunk, StreamChunk::Content(s) if s == "Hello world");
    }

    // --- #4727: SSE buffer cap tests ---

    #[test]
    fn tool_json_buf_capped_at_4mib() {
        let mut state = ClaudeSseState {
            tool_block: Some((
                0,
                "toolu_01".into(),
                "bash".into(),
                "x".repeat(4 * 1024 * 1024),
            )),
            ..Default::default()
        };
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"OVERFLOW"}}"#;
        parse_tool_delta_event(&mut state, data, &StreamLimits::default());
        let buf_len = state.tool_block.as_ref().unwrap().3.len();
        assert_eq!(
            buf_len,
            4 * 1024 * 1024,
            "tool JSON buffer must not grow beyond 4 MiB"
        );
    }

    #[test]
    fn tool_json_buf_accepts_data_below_cap() {
        let mut state = ClaudeSseState {
            tool_block: Some((0, "toolu_01".into(), "bash".into(), String::new())),
            ..Default::default()
        };
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"k\":1}"}}"#;
        parse_tool_delta_event(&mut state, data, &StreamLimits::default());
        let buf = &state.tool_block.as_ref().unwrap().3;
        assert_eq!(buf, r#"{"k":1}"#);
    }

    fn tool_events(state: &mut ClaudeSseState, event_type: &str, data: &str) -> Vec<ToolSseEvent> {
        parse_claude_tool_sse_events(state, data, event_type, &StreamLimits::default())
    }

    fn done_blocks(events: &[ToolSseEvent]) -> Vec<&ThinkingBlock> {
        events
            .iter()
            .filter_map(|e| match e {
                ToolSseEvent::ThinkingBlockDone(b) => Some(b),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn thinking_over_cap_is_dropped_whole_with_later_blocks() {
        let mut state = ClaudeSseState::default();
        let start =
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#;
        tool_events(&mut state, "content_block_start", start);
        let big = format!(
            r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"thinking_delta","thinking":"{}"}}}}"#,
            "t".repeat(1024 * 1024)
        );
        tool_events(&mut state, "content_block_delta", &big);
        let over = r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"OVERFLOW"}}"#;
        let chunks = tool_events(&mut state, "content_block_delta", over);
        assert_eq!(chunks.len(), 1, "thinking text still streams to the UI");
        assert!(state.thinking_dropped);
        let sig = r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#;
        tool_events(&mut state, "content_block_delta", sig);
        let stop = tool_events(&mut state, "content_block_stop", "{}");
        assert!(
            done_blocks(&stop).is_empty(),
            "truncated block must not be replayed"
        );

        let start2 =
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"thinking"}}"#;
        tool_events(&mut state, "content_block_start", start2);
        let small = r#"{"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"ok"}}"#;
        tool_events(&mut state, "content_block_delta", small);
        tool_events(&mut state, "content_block_delta", sig);
        let stop2 = tool_events(&mut state, "content_block_stop", "{}");
        assert!(
            done_blocks(&stop2).is_empty(),
            "later thinking is bound to the dropped block"
        );
    }

    #[test]
    fn redacted_thinking_is_emitted_in_response_order() {
        let mut state = ClaudeSseState::default();
        let start = r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"opaque"}}"#;
        assert!(tool_events(&mut state, "content_block_start", start).is_empty());
        let stop = tool_events(&mut state, "content_block_stop", "{}");
        assert_matches!(
            done_blocks(&stop).as_slice(),
            [ThinkingBlock::Redacted { data }] if data == "opaque"
        );
    }

    #[test]
    fn thinking_block_with_signature_is_kept() {
        let mut state = ClaudeSseState::default();
        let start =
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#;
        tool_events(&mut state, "content_block_start", start);
        let sig = r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#;
        tool_events(&mut state, "content_block_delta", sig);
        let stop = tool_events(&mut state, "content_block_stop", "{}");
        assert_matches!(
            done_blocks(&stop).as_slice(),
            [ThinkingBlock::Thinking { thinking, signature }] if thinking.is_empty() && signature == "sig"
        );
    }

    #[test]
    fn compaction_delta_in_tool_stream_emits_compaction_event() {
        let mut state = ClaudeSseState::default();
        let start = r#"{"type":"content_block_start","index":0,"content_block":{"type":"compaction","content":null}}"#;
        tool_events(&mut state, "content_block_start", start);
        let delta = r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":"the summary"}}"#;
        assert!(tool_events(&mut state, "content_block_delta", delta).is_empty());
        let stop = tool_events(&mut state, "content_block_stop", "{}");
        assert_matches!(stop.as_slice(), [ToolSseEvent::Compaction(s)] if s == "the summary");
    }

    #[test]
    fn empty_compaction_emits_nothing() {
        let mut state = ClaudeSseState::default();
        let start = r#"{"type":"content_block_start","index":0,"content_block":{"type":"compaction","content":null}}"#;
        tool_events(&mut state, "content_block_start", start);
        assert!(tool_events(&mut state, "content_block_stop", "{}").is_empty());

        let mut text_state = ClaudeSseState::default();
        parse_claude_sse_events(
            &mut text_state,
            start,
            "content_block_start",
            &StreamLimits::default(),
        );
        let chunks = parse_claude_sse_events(
            &mut text_state,
            "{}",
            "content_block_stop",
            &StreamLimits::default(),
        );
        assert!(chunks.is_empty());
    }

    #[test]
    fn compaction_truncation_respects_char_boundaries() {
        let mut buf = String::new();
        // 3-byte char; a cap of 4 bytes must cut after the first char, not mid-char.
        append_capped(&mut buf, "€€", 4);
        assert_eq!(buf, "€");
        append_capped(&mut buf, "abcdef", 5);
        assert_eq!(buf, "€ab");
    }

    #[test]
    fn message_start_reports_dropped_thinking() {
        let mut state = ClaudeSseState::default();
        let data = r#"{"type":"message_start","message":{"id":"m","input_transformations":[{"type":"thinking_dropped","path":"messages.2.content.0","reason":"prefix_binding_mismatch"}]}}"#;
        let events = tool_events(&mut state, "message_start", data);
        assert_matches!(
            events.as_slice(),
            [ToolSseEvent::ThinkingReplay(ThinkingReplay::Dropped {
                first_message_index: 2
            })]
        );
    }

    #[test]
    fn message_start_without_transformations_is_silent() {
        let mut state = ClaudeSseState::default();
        let data = r#"{"type":"message_start","message":{"id":"m","input_transformations":[]}}"#;
        assert!(tool_events(&mut state, "message_start", data).is_empty());
    }

    #[test]
    fn thinking_buf_accepts_data_below_cap() {
        let mut state = ClaudeSseState {
            thinking_block: Some((String::new(), String::new())),
            ..Default::default()
        };
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"step one"}}"#;
        parse_tool_delta_event(&mut state, data, &StreamLimits::default());
        assert_eq!(state.thinking_block.as_ref().unwrap().0, "step one");
    }

    fn tool_events_with(
        state: &mut ClaudeSseState,
        limits: &StreamLimits,
        event_type: &str,
        data: &str,
    ) -> Vec<ToolSseEvent> {
        parse_claude_tool_sse_events(state, data, event_type, limits)
    }

    fn small_thinking_cap() -> StreamLimits {
        StreamLimits {
            max_thinking_bytes: 10,
            ..StreamLimits::default()
        }
    }

    #[test]
    fn signature_bytes_count_against_the_thinking_cap() {
        let limits = small_thinking_cap();
        let mut state = ClaudeSseState::default();
        let start =
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#;
        tool_events_with(&mut state, &limits, "content_block_start", start);
        let text = r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"abcd"}}"#;
        tool_events_with(&mut state, &limits, "content_block_delta", text);
        let sig = r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"0123456789ABCDEF"}}"#;
        tool_events_with(&mut state, &limits, "content_block_delta", sig);
        assert!(
            state.thinking_dropped,
            "oversized signature drops the block"
        );
        let stop = tool_events_with(&mut state, &limits, "content_block_stop", "{}");
        assert!(done_blocks(&stop).is_empty());
    }

    #[test]
    fn oversized_redacted_thinking_is_dropped_with_later_thinking() {
        let limits = small_thinking_cap();
        let mut state = ClaudeSseState::default();
        let big = r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"0123456789ABCDEF"}}"#;
        tool_events_with(&mut state, &limits, "content_block_start", big);
        assert!(state.thinking_dropped);
        let stop = tool_events_with(&mut state, &limits, "content_block_stop", "{}");
        assert!(done_blocks(&stop).is_empty());

        let small = r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"ok"}}"#;
        tool_events_with(&mut state, &limits, "content_block_start", small);
        let stop2 = tool_events_with(&mut state, &limits, "content_block_stop", "{}");
        assert!(
            done_blocks(&stop2).is_empty(),
            "later thinking is bound to the dropped block"
        );
    }

    #[test]
    fn text_block_start_is_emitted_for_each_text_block() {
        let mut state = ClaudeSseState::default();
        let start =
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#;
        let events = tool_events(&mut state, "content_block_start", start);
        assert_matches!(events.as_slice(), [ToolSseEvent::TextBlockStart]);
    }

    #[test]
    fn adjacent_text_blocks_stay_separate_in_the_streamed_content() {
        use crate::provider::{AssistantBlock, AssistantContentBuilder};

        let mut state = ClaudeSseState::default();
        let mut builder = AssistantContentBuilder::default();
        let feed = [
            (
                "content_block_start",
                r#"{"index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"index":0,"delta":{"type":"text_delta","text":"first"}}"#,
            ),
            ("content_block_stop", "{}"),
            (
                "content_block_start",
                r#"{"index":1,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"index":1,"delta":{"type":"text_delta","text":"second"}}"#,
            ),
            ("content_block_stop", "{}"),
            (
                "content_block_start",
                r#"{"index":2,"content_block":{"type":"tool_use","id":"t1","name":"bash"}}"#,
            ),
            (
                "content_block_delta",
                r#"{"index":2,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
            ),
            ("content_block_stop", "{}"),
        ];
        for (event, data) in feed {
            for ev in tool_events(&mut state, event, data) {
                match ev {
                    ToolSseEvent::TextBlockStart => builder.begin_text_block(),
                    ToolSseEvent::ContentChunk(t) => builder.push_text(&t),
                    ToolSseEvent::ToolCallComplete {
                        id,
                        name,
                        full_json,
                        ..
                    } => builder.push_tool_use(ToolUseRequest {
                        id,
                        name: name.into(),
                        input: serde_json::from_str(&full_json).unwrap(),
                    }),
                    _ => {}
                }
            }
        }
        assert_matches!(
            builder.build().blocks(),
            [
                AssistantBlock::Text(a),
                AssistantBlock::Text(b),
                AssistantBlock::ToolUse(_)
            ] if a == "first" && b == "second"
        );
    }

    const REFUSAL_DELTA: &str = r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber","explanation":"declined"}}}"#;

    #[test]
    fn text_stream_message_delta_refusal_yields_refused() {
        let mut state = ClaudeSseState::default();
        let mut out = parse_claude_sse_events(
            &mut state,
            REFUSAL_DELTA,
            "message_delta",
            &StreamLimits::default(),
        );
        assert_eq!(out.len(), 1);
        assert_matches!(
            out.remove(0),
            Err(LlmError::Refused { category: Some(c), explanation: Some(e), .. })
                if c.as_str() == "cyber" && e == "declined"
        );
    }

    #[test]
    fn tool_stream_message_delta_refusal_yields_refused() {
        let mut state = ClaudeSseState::default();
        let events = tool_events(&mut state, "message_delta", REFUSAL_DELTA);
        assert_matches!(
            events.as_slice(),
            [ToolSseEvent::Error(LlmError::Refused { .. })]
        );
    }

    #[test]
    fn message_delta_with_other_stop_reason_is_silent() {
        let mut state = ClaudeSseState::default();
        let data = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}"#;
        assert!(tool_events(&mut state, "message_delta", data).is_empty());
        assert!(
            parse_claude_sse_events(&mut state, data, "message_delta", &StreamLimits::default())
                .is_empty()
        );
    }

    #[test]
    fn refusal_carries_the_configured_provider_name() {
        let mut state = ClaudeSseState {
            provider: "my-claude".into(),
            ..Default::default()
        };
        let events = tool_events(&mut state, "message_delta", REFUSAL_DELTA);
        assert_matches!(
            events.as_slice(),
            [ToolSseEvent::Error(LlmError::Refused { provider, .. })] if provider == "my-claude"
        );
    }
}
