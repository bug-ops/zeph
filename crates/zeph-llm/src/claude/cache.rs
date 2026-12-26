// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Prompt caching utilities for the Claude provider.

use anthropic::Nullable;
use anthropic::types::beta::messages::{
    BetaCacheControl, BetaCacheControlEphemeral, BetaCacheControlEphemeralTtl,
    BetaContentBlockParam, BetaMessageContentParam, BetaMessageParam, BetaTextBlockParam,
};
use zeph_common::text::estimate_tokens;

use crate::provider::ToolDefinition;

use super::request::content_mut;
use super::types::{
    AGENT_IDENTITY_PREAMBLE, CACHE_MARKER_STABLE, CACHE_MARKER_TOOLS, CACHE_MARKER_VOLATILE,
};
use crate::CacheTtl;

/// Build an ephemeral `cache_control` marker; the TTL is named only for the one-hour variant.
pub(super) fn build_cache_control(ttl: Option<CacheTtl>) -> BetaCacheControl {
    let ephemeral = BetaCacheControlEphemeral::new();
    BetaCacheControl::Ephemeral(match ttl {
        Some(CacheTtl::OneHour) => ephemeral.ttl(BetaCacheControlEphemeralTtl::OneHour),
        _ => ephemeral,
    })
}

pub(super) fn log_cache_usage(usage: &super::types::ApiUsage) {
    tracing::debug!(
        input_tokens = usage.input_tokens,
        output_tokens = usage.output_tokens,
        cache_creation = usage.cache_creation_input_tokens,
        cache_read = usage.cache_read_input_tokens,
        "Claude API usage"
    );
}

/// Returns the minimum token count required for caching to activate for the given model.
/// Uses `byte_len / 4` as a conservative token estimate (1 token ≈ 4 chars for English).
pub(super) fn cache_min_tokens(model: &str) -> usize {
    if model.contains("sonnet") { 2048 } else { 4096 }
}

pub(super) fn tool_cache_key(tools: &[ToolDefinition]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for t in tools {
        t.name.hash(&mut hasher);
        t.description.hash(&mut hasher);
        t.parameters.to_string().hash(&mut hasher);
        t.output_schema
            .as_ref()
            .map(std::string::ToString::to_string)
            .hash(&mut hasher);
    }
    hasher.finish()
}

pub(super) fn split_system_into_blocks(
    system: &str,
    model: &str,
    ttl: Option<CacheTtl>,
) -> Vec<BetaTextBlockParam> {
    // Split on volatile marker first: everything before is cacheable
    let (cacheable_part, volatile_part) = match system.split_once(CACHE_MARKER_VOLATILE) {
        Some((cacheable, volatile)) => (cacheable, Some(volatile)),
        None => (system, None),
    };

    let mut blocks = Vec::new();
    let cache_markers = [CACHE_MARKER_STABLE, CACHE_MARKER_TOOLS];
    let mut remaining = cacheable_part;
    let min_tokens = cache_min_tokens(model);

    let mut first_block = true;
    for marker in &cache_markers {
        if let Some((before_marker, after_marker)) = remaining.split_once(marker) {
            let before = before_marker.trim();
            if !before.is_empty() {
                // Pad Block 1 (the stable base prompt) with agent identity text
                // when it is below the cache minimum threshold. This ensures
                // the block gets cache_control and avoids silent cache misses.
                let text = if first_block {
                    let estimated = estimate_tokens(before);
                    if estimated < min_tokens {
                        tracing::debug!(
                            estimated_tokens = estimated,
                            min_tokens,
                            model,
                            "Block 1 below cache threshold, padding with agent identity preamble"
                        );
                        format!("{before}\n{AGENT_IDENTITY_PREAMBLE}")
                    } else {
                        before.to_owned()
                    }
                } else {
                    before.to_owned()
                };
                let estimated_tokens = estimate_tokens(&text);
                let cc = if estimated_tokens >= min_tokens {
                    Some(build_cache_control(ttl))
                } else {
                    tracing::debug!(
                        estimated_tokens,
                        min_tokens,
                        model,
                        "system block below cache threshold, skipping cache_control"
                    );
                    None
                };
                blocks.push(system_block(text, cc));
            }
            remaining = after_marker;
            first_block = false;
        }
    }

    let remaining = remaining.trim();
    if !remaining.is_empty() {
        // When markers were present, the trailing segment is always cached (it's the
        // last explicit cacheable block). When no markers exist, `remaining` equals the
        // full system prompt — apply the same min-token threshold as the fallback path.
        let had_markers = remaining.len() < cacheable_part.trim().len();
        let estimated_tokens = estimate_tokens(remaining);
        let cc = if had_markers || estimated_tokens >= min_tokens {
            Some(build_cache_control(ttl))
        } else {
            tracing::debug!(
                estimated_tokens,
                min_tokens,
                model,
                "fallback system block below cache threshold, skipping cache_control"
            );
            None
        };
        blocks.push(system_block(remaining, cc));
    }

    if let Some(volatile) = volatile_part {
        let volatile = volatile.trim();
        if !volatile.is_empty() {
            blocks.push(system_block(volatile, None));
        }
    }

    blocks
}

/// One `system` text block, with its cache breakpoint when `cache_control` is given.
pub(super) fn system_block(
    text: impl Into<String>,
    cache_control: Option<BetaCacheControl>,
) -> BetaTextBlockParam {
    let block = BetaTextBlockParam::new(text);
    match cache_control {
        Some(cache_control) => block.cache_control(cache_control),
        None => block,
    }
}

/// Mark the last cache-capable block of the final message that has one.
///
/// The marker sits on the conversation tail: each request of a growing tool loop then reads the
/// previous request's prefix from cache and only the new blocks are processed fresh. Thinking and
/// `tool_use` blocks cannot carry `cache_control`, so a tail message ending in one falls back to
/// its last text or `tool_result` block, and then to the previous message.
///
/// Mid-conversation `system` messages are skipped: they are cheap directives that follow the
/// turn input, so the breakpoint stays on the last conversational message and the next request
/// still reads it from cache.
pub(super) fn apply_cache_breakpoint(chat: &mut [BetaMessageParam], ttl: Option<CacheTtl>) {
    for content in chat.iter_mut().rev().filter_map(content_mut) {
        match content {
            BetaMessageContentParam::Blocks(blocks) => {
                if let Some(slot) = blocks.iter_mut().rev().find_map(cache_control_mut) {
                    *slot = Nullable::Some(build_cache_control(ttl));
                    return;
                }
            }
            BetaMessageContentParam::Text(text) => {
                let block = system_block(std::mem::take(text), Some(build_cache_control(ttl)));
                *content = BetaMessageContentParam::Blocks(vec![block.into()]);
                return;
            }
            _ => {}
        }
    }
}

/// The `cache_control` slot of a block that can carry a message-level breakpoint.
pub(super) fn cache_control_mut(
    block: &mut BetaContentBlockParam,
) -> Option<&mut Nullable<BetaCacheControl>> {
    match block {
        BetaContentBlockParam::Text(text) => Some(&mut text.cache_control),
        BetaContentBlockParam::ToolResult(result) => Some(&mut result.cache_control),
        _ => None,
    }
}
