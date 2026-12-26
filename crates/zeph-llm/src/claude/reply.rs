// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Lenient decoding of a Messages API reply from the SDK's [`BetaMessage`].
//!
//! The reply is read as [`Unvalidated`] so one malformed block never fails the whole turn:
//! blocks that do not decode are dropped with a warning, which also keeps an unusable thinking
//! block out of the next request. The one exception is a `tool_use` block the model stopped
//! for; running the turn without it would silently lose the call, so it is an error.

use anthropic::Unvalidated;
use anthropic::types::beta::messages::{
    BetaContentBlock, BetaInputTransformation, BetaIterationsUsageItem, BetaMessage, BetaSpeed,
    BetaStopDetails, BetaUsage,
};
use zeph_common::ToolCallId;

use super::types::{ApiUsage, IterationKind, ResponseSpeed, StreamUsage, UsageIteration};
use crate::error::{LlmError, StopDetails};
use crate::thinking_replay::ThinkingReplay;

const STOP_REASON_TOOL_USE: &str = "tool_use";

/// A validated content block of a reply, as far as this provider consumes it.
#[derive(Debug, Clone)]
pub(super) enum ReplyBlock {
    Text(String),
    ToolUse {
        id: ToolCallId,
        name: String,
        input: serde_json::Value,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    Compaction {
        content: Option<String>,
    },
}

/// A decoded Messages API reply in the shape the provider consumes.
#[derive(Debug)]
pub(super) struct ClaudeReply {
    pub content: Vec<ReplyBlock>,
    pub stop_reason: Option<String>,
    pub stop_details: Option<StopDetails>,
    pub usage: Option<ApiUsage>,
    pub input_transformations: Vec<BetaInputTransformation>,
}

impl ClaudeReply {
    /// Decode `raw`, dropping blocks that fail validation.
    ///
    /// # Errors
    ///
    /// [`LlmError::InvalidResponse`] when the model stopped for a tool call and a `tool_use`
    /// block was among the dropped ones, and [`LlmError::Json`] when the reply has no readable
    /// `content` array.
    pub(super) fn decode(raw: &Unvalidated<BetaMessage>, provider: &str) -> Result<Self, LlmError> {
        let stop_reason = match raw.stop_reason() {
            Ok(reason) => reason.map(|reason| reason.as_str().to_owned()),
            Err(error) => {
                tracing::warn!(%error, "claude reply stop_reason unreadable; treated as absent");
                None
            }
        };
        let (content, dropped_tool_use) = decode_blocks(raw, provider)?;
        if dropped_tool_use && stop_reason.as_deref() == Some(STOP_REASON_TOOL_USE) {
            return Err(LlmError::InvalidResponse {
                provider: provider.to_owned(),
                message: "a tool_use block of the reply could not be decoded".to_owned(),
            });
        }
        Ok(Self {
            content,
            stop_reason,
            stop_details: decode_stop_details(raw),
            usage: decode_usage(raw),
            input_transformations: decode_transformations(raw),
        })
    }

    /// The usage of a reply that could not be decoded in full, so a billed call is still recorded.
    pub(super) fn usage_of(raw: &Unvalidated<BetaMessage>) -> Option<ApiUsage> {
        decode_usage(raw)
    }

    /// Whether any thinking block was dropped from the request before the model saw it.
    pub(super) fn thinking_replay(&self) -> ThinkingReplay {
        ThinkingReplay::from_transformations(&self.input_transformations)
    }

    /// All text blocks concatenated in order; `None` when the reply carries no text.
    pub(super) fn text(&self) -> Option<String> {
        let text: String = self
            .content
            .iter()
            .filter_map(|block| match block {
                ReplyBlock::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        (!text.is_empty()).then_some(text)
    }
}

fn decode_blocks(
    raw: &Unvalidated<BetaMessage>,
    provider: &str,
) -> Result<(Vec<ReplyBlock>, bool), LlmError> {
    let blocks = raw.content().map_err(|e| LlmError::InvalidResponse {
        provider: provider.to_owned(),
        message: format!("reply has no readable content: {e}"),
    })?;
    let mut content = Vec::with_capacity(blocks.len());
    let mut dropped_tool_use = false;
    let mut dropped_thinking = false;
    for block in blocks {
        let json = serde_json::to_value(&block).unwrap_or_default();
        let kind = json
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or("unknown")
            .to_owned();
        match BetaContentBlock::try_from(block) {
            Ok(block) => content.extend(convert_block(block)),
            Err(error) => {
                tracing::warn!(kind, %error, "claude reply block dropped: it failed validation");
                dropped_tool_use |= kind == "tool_use";
                dropped_thinking |= matches!(kind.as_str(), "thinking" | "redacted_thinking");
            }
        }
    }
    if dropped_thinking {
        tracing::warn!("claude reply had an undecodable thinking block; dropping all its thinking");
        content.retain(|block| {
            !matches!(
                block,
                ReplyBlock::Thinking { .. } | ReplyBlock::RedactedThinking { .. }
            )
        });
    }
    Ok((content, dropped_tool_use))
}

fn convert_block(block: BetaContentBlock) -> Option<ReplyBlock> {
    match block {
        BetaContentBlock::Text(b) => Some(ReplyBlock::Text(b.text)),
        BetaContentBlock::Thinking(b) => Some(ReplyBlock::Thinking {
            thinking: b.thinking,
            signature: b.signature,
        }),
        BetaContentBlock::RedactedThinking(b) => {
            Some(ReplyBlock::RedactedThinking { data: b.data })
        }
        BetaContentBlock::ToolUse(b) => Some(ReplyBlock::ToolUse {
            id: ToolCallId::new(b.id),
            name: b.name,
            input: b.input,
        }),
        BetaContentBlock::Compaction(b) => Some(ReplyBlock::Compaction { content: b.content }),
        other => {
            tracing::debug!(kind = other.kind(), "claude reply block ignored");
            None
        }
    }
}

fn decode_stop_details(raw: &Unvalidated<BetaMessage>) -> Option<StopDetails> {
    let details = match raw.stop_details() {
        Ok(details) => details?,
        Err(error) => {
            tracing::warn!(%error, "claude reply stop_details unreadable; dropped");
            return None;
        }
    };
    if let Ok(typed) = BetaStopDetails::try_from(details.clone()) {
        return refusal_details(&typed);
    }
    tracing::warn!("claude reply stop_details failed validation; reading it leniently");
    serde_json::to_value(&details)
        .ok()
        .and_then(|json| refusal_from_json(&json))
}

/// The refusal category and explanation of a raw `stop_details` object; `None` for other kinds.
pub(crate) fn refusal_from_json(details: &serde_json::Value) -> Option<StopDetails> {
    (details.get("type").and_then(serde_json::Value::as_str) == Some("refusal")).then(|| {
        let text = |key: &str| {
            details
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        StopDetails {
            category: text("category"),
            explanation: text("explanation"),
        }
    })
}

fn decode_usage(raw: &Unvalidated<BetaMessage>) -> Option<ApiUsage> {
    let usage = match raw.usage() {
        Ok(usage) => usage,
        Err(error) => {
            tracing::warn!(%error, "claude reply usage unreadable; the call is not billed");
            return None;
        }
    };
    if let Ok(typed) = BetaUsage::try_from(usage.clone()) {
        return Some(api_usage(&typed));
    }
    tracing::warn!("claude reply usage failed validation; reading its counters one by one");
    let json = serde_json::to_value(&usage).ok()?;
    Some(StreamUsage::from_json(&json).to_api_usage())
}

fn decode_transformations(raw: &Unvalidated<BetaMessage>) -> Vec<BetaInputTransformation> {
    let all = match raw.input_transformations() {
        Ok(all) => all.unwrap_or_default(),
        Err(error) => {
            tracing::warn!(%error, "claude reply input_transformations unreadable; dropped");
            return Vec::new();
        }
    };
    all.into_iter()
        .filter_map(|item| match BetaInputTransformation::try_from(item.clone()) {
            Ok(typed) => Some(typed),
            Err(error) => {
                tracing::warn!(%error, "claude input transformation failed validation; reading it leniently");
                serde_json::to_value(&item)
                    .ok()
                    .and_then(|json| lenient_transformation(&json))
            }
        })
        .collect()
}

/// An `input_transformations` entry read from raw JSON, tolerating missing fields.
///
/// A `thinking_dropped` entry keeps its path and reason, with a missing path or reason replaced
/// by one that errs on the side of stripping history; every other type is rebuilt by type only.
pub(crate) fn lenient_transformation(item: &serde_json::Value) -> Option<BetaInputTransformation> {
    let text = |key: &str| item.get(key).and_then(serde_json::Value::as_str);
    let rebuilt = match text("type") {
        Some("thinking_dropped") => serde_json::json!({
            "type": "thinking_dropped",
            "path": text("path").unwrap_or_default(),
            "reason": text("reason").unwrap_or("unknown"),
        }),
        other => serde_json::json!({ "type": other.unwrap_or_default() }),
    };
    let parsed: Unvalidated<BetaInputTransformation> = rebuilt.to_string().parse().ok()?;
    BetaInputTransformation::try_from(parsed).ok()
}

/// The refusal category and explanation of `details`; `None` for any other kind.
pub(crate) fn refusal_details(details: &BetaStopDetails) -> Option<StopDetails> {
    match details {
        BetaStopDetails::Refusal(r) => Some(StopDetails {
            category: r.category.as_ref().map(|c| c.as_str().to_owned()),
            explanation: r.explanation.clone(),
        }),
        _ => None,
    }
}

pub(super) fn tokens(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn api_usage(usage: &BetaUsage) -> ApiUsage {
    ApiUsage {
        input_tokens: tokens(usage.input_tokens),
        output_tokens: tokens(usage.output_tokens),
        cache_creation_input_tokens: usage.cache_creation_input_tokens.map_or(0, tokens),
        cache_read_input_tokens: usage.cache_read_input_tokens.map_or(0, tokens),
        iterations: usage
            .iterations
            .iter()
            .flatten()
            .filter_map(iteration)
            .collect(),
        speed: usage.speed.as_ref().map(response_speed),
    }
}

pub(super) fn response_speed(speed: &BetaSpeed) -> ResponseSpeed {
    match speed {
        BetaSpeed::Standard => ResponseSpeed::Standard,
        BetaSpeed::Fast => ResponseSpeed::Fast,
        _ => ResponseSpeed::Unknown,
    }
}

pub(super) fn iteration(item: &BetaIterationsUsageItem) -> Option<UsageIteration> {
    let (kind, input, output, creation, read) = match item {
        BetaIterationsUsageItem::Message(m) => (
            IterationKind::Message,
            m.input_tokens,
            m.output_tokens,
            m.cache_creation_input_tokens,
            m.cache_read_input_tokens,
        ),
        BetaIterationsUsageItem::Compaction(c) => (
            IterationKind::Compaction,
            c.input_tokens,
            c.output_tokens,
            c.cache_creation_input_tokens,
            c.cache_read_input_tokens,
        ),
        _ => return None,
    };
    Some(UsageIteration {
        kind,
        input: tokens(input),
        output: tokens(output),
        cache_creation: tokens(creation),
        cache_read: tokens(read),
    })
}
