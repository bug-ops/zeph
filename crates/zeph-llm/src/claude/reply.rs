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
    BetaStopDetails, BetaThinkingDroppedInputTransformationReason as Reason, BetaUsage,
};
use zeph_common::ToolCallId;

use super::types::{AnthropicContentBlock, ApiUsage, IterationKind, ResponseSpeed, UsageIteration};
use crate::error::{LlmError, StopDetails};
use crate::thinking_replay::{DropReason, InputTransformation, ThinkingReplay};

const STOP_REASON_TOOL_USE: &str = "tool_use";

/// A decoded Messages API reply in the shape the provider consumes.
#[derive(Debug)]
pub(super) struct ClaudeReply {
    pub content: Vec<AnthropicContentBlock>,
    pub stop_reason: Option<String>,
    pub stop_details: Option<StopDetails>,
    pub usage: Option<ApiUsage>,
    pub input_transformations: Vec<InputTransformation>,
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
        let stop_reason = raw
            .stop_reason()
            .ok()
            .flatten()
            .map(|reason| reason.as_str().to_owned());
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
            stop_details: raw.stop_details().ok().flatten().and_then(stop_details),
            usage: raw
                .usage()
                .ok()
                .and_then(|usage| BetaUsage::try_from(usage).ok())
                .map(|usage| api_usage(&usage)),
            input_transformations: raw.input_transformations().ok().flatten().map_or_default(
                |all| {
                    all.into_iter()
                        .filter_map(|t| BetaInputTransformation::try_from(t).ok())
                        .map(|t| transformation(&t))
                        .collect()
                },
            ),
        })
    }

    /// Whether any thinking block was dropped from the request before the model saw it.
    pub(super) fn thinking_replay(&self) -> ThinkingReplay {
        ThinkingReplay::from_transformations(&self.input_transformations)
    }

    /// Text of the first block that has any.
    pub(super) fn first_text(&self) -> Option<&str> {
        self.content.iter().find_map(|block| match block {
            AnthropicContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
    }
}

fn decode_blocks(
    raw: &Unvalidated<BetaMessage>,
    provider: &str,
) -> Result<(Vec<AnthropicContentBlock>, bool), LlmError> {
    let blocks = raw.content().map_err(|e| LlmError::InvalidResponse {
        provider: provider.to_owned(),
        message: format!("reply has no readable content: {e}"),
    })?;
    let mut content = Vec::with_capacity(blocks.len());
    let mut dropped_tool_use = false;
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
            }
        }
    }
    Ok((content, dropped_tool_use))
}

fn convert_block(block: BetaContentBlock) -> Option<AnthropicContentBlock> {
    match block {
        BetaContentBlock::Text(b) => Some(AnthropicContentBlock::Text {
            text: b.text,
            cache_control: None,
        }),
        BetaContentBlock::Thinking(b) => Some(AnthropicContentBlock::Thinking {
            thinking: b.thinking,
            signature: b.signature,
        }),
        BetaContentBlock::RedactedThinking(b) => {
            Some(AnthropicContentBlock::RedactedThinking { data: b.data })
        }
        BetaContentBlock::ToolUse(b) => Some(AnthropicContentBlock::ToolUse {
            id: ToolCallId::new(b.id),
            name: b.name,
            input: b.input,
        }),
        BetaContentBlock::Compaction(b) => {
            Some(AnthropicContentBlock::Compaction { content: b.content })
        }
        other => {
            tracing::debug!(kind = other.kind(), "claude reply block ignored");
            None
        }
    }
}

fn stop_details(details: Unvalidated<BetaStopDetails>) -> Option<StopDetails> {
    refusal_details(&BetaStopDetails::try_from(details).ok()?)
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

pub(crate) fn transformation(t: &BetaInputTransformation) -> InputTransformation {
    match t {
        BetaInputTransformation::ThinkingDropped(d) => InputTransformation::ThinkingDropped {
            path: d.path.clone(),
            reason: match &d.reason {
                Reason::ModelBindingMismatch => DropReason::ModelBindingMismatch,
                Reason::PrefixBindingMismatch => DropReason::PrefixBindingMismatch,
                Reason::OrganizationBindingMismatch => DropReason::OrganizationBindingMismatch,
                _ => DropReason::Unknown,
            },
        },
        BetaInputTransformation::ThinkingMismatchAllowed(_) => {
            InputTransformation::ThinkingMismatchAllowed
        }
        _ => InputTransformation::Unknown,
    }
}
