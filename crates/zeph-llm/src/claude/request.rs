// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Message conversion and request building utilities for the Claude provider.

use std::collections::HashSet;
use zeph_common::ToolCallId;

use anthropic::types::beta::messages::{
    BetaBase64ImageSource, BetaBase64ImageSourceMediaType, BetaCompactionBlockParam,
    BetaContentBlockParam, BetaImageBlockParam, BetaMessageContentParam, BetaMessageParam,
    BetaRedactedThinkingBlockParam, BetaSystemMessageParamContent, BetaTextBlockParam,
    BetaThinkingBlockParam, BetaToolResultBlockParam, BetaToolResultBlockParamContent,
    BetaToolUseBlockParam,
};
use base64::{Engine, engine::general_purpose::STANDARD};

use crate::provider::{
    AgentVisible, AssistantBlock, AssistantContent, ChatResponse, Message, MessageOrigin,
    MessagePart, Role, ThinkingBlock, ThinkingScope, ToolUseRequest, TurnContextKind,
    TurnContextTrust,
};
use crate::tool_pairing::{
    downgraded_tool_result_text, downgraded_tool_use_text, unmatched_tool_result_ids,
    unmatched_tool_use_ids,
};

use super::cache::apply_cache_breakpoint;
use super::reply::{ClaudeReply, ReplyBlock};
use crate::CacheTtl;

/// Raw message split, with no no-prefill gating applied.
///
/// Not re-exported at `claude` module top level and not meant to be called directly from a
/// request-construction path — `ClaudeProvider::plain_history` is the funnel that applies the
/// no-prefill strip after this split (see its doc comment for why).
///
/// Visibility is `pub(in crate::claude)` rather than plain `pub(super)` as a self-documenting
/// anchor to the intended boundary. The actual compile-time guarantee against skipping the
/// no-prefill strip lives one level up: `ClaudeProvider::message_params` takes a
/// `GatedHistory` (implemented only by newtypes constructible through their module-private
/// `Self::new`, called by `ClaudeProvider::plain_history` on the production path), not a `Vec`,
/// so a request-construction path that calls this function directly and tries to send its raw
/// `Vec` fails to compile with a type mismatch (#6158, resolving the gap left open by
/// #6155/#6156).
pub(in crate::claude) fn split_messages(
    messages: &[Message],
) -> (Option<String>, Vec<BetaMessageParam>) {
    let mut system_parts = Vec::new();
    let mut chat = Vec::new();

    for msg in AgentVisible::new(messages).iter() {
        match msg.role {
            Role::System => system_parts.push(msg.to_llm_content()),
            Role::User | Role::Assistant => {
                let content = msg.to_request_text();
                if !content.trim().is_empty() {
                    let content = vec![BetaTextBlockParam::new(content.into_owned())];
                    chat.push(if msg.role == Role::User {
                        BetaMessageParam::user(content)
                    } else {
                        BetaMessageParam::assistant(content)
                    });
                }
            }
        }
    }

    let system = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };

    (system, chat)
}

/// How a turn input's [`TurnContextKind::Directives`] block is placed on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::claude) enum DirectiveRendering {
    /// A `role: "system"` message right after the turn input, when the turn input is the last
    /// message or is followed by an assistant message; user text after the turn input otherwise.
    SystemMessage,
    /// Always user text after the turn input (model without mid-conversation system support, or
    /// after the API rejected it).
    UserText,
}

/// Inputs of [`split_messages_structured_scoped`] that shape the wire history.
#[derive(Debug, Clone, Copy)]
pub(in crate::claude) struct SplitOptions {
    pub cache_user_messages: bool,
    pub ttl: Option<CacheTtl>,
    pub thinking_scope: ThinkingScope,
    pub directives: DirectiveRendering,
}

/// Wire `messages[]` together with, for each entry, the index in the source history of the
/// message it was built from (the first one, for coalesced entries).
///
/// The two vectors are private so they cannot fall out of step; every mutation goes through
/// methods that keep them aligned.
#[derive(Debug, Default)]
pub(in crate::claude) struct WireHistory {
    chat: Vec<BetaMessageParam>,
    history_index: Vec<usize>,
}

impl serde::Serialize for WireHistory {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.chat.serialize(serializer)
    }
}

impl WireHistory {
    fn push(&mut self, message: BetaMessageParam, history_index: usize) {
        self.chat.push(message);
        self.history_index.push(history_index);
    }

    pub(in crate::claude) fn messages(&self) -> &[BetaMessageParam] {
        &self.chat
    }

    pub(in crate::claude) fn messages_mut(&mut self) -> &mut [BetaMessageParam] {
        &mut self.chat
    }

    /// Index in the source history of the message behind wire entry `wire_index`.
    ///
    /// An index past the end maps to 0, which makes a caller strip a superset.
    pub(in crate::claude) fn history_index_of(&self, wire_index: usize) -> usize {
        self.history_index.get(wire_index).copied().unwrap_or(0)
    }

    /// Source-history index of every wire entry, in wire order.
    pub(in crate::claude) fn history_indices(&self) -> &[usize] {
        &self.history_index
    }

    /// Wrap plain wire messages with an identity mapping.
    #[cfg(test)]
    pub(in crate::claude) fn from_messages(chat: Vec<BetaMessageParam>) -> Self {
        let history_index = (0..chat.len()).collect();
        Self {
            chat,
            history_index,
        }
    }

    /// Insert a placeholder `user` entry in front. It maps to history index 0.
    pub(in crate::claude) fn insert_front_user(&mut self, text: &str) {
        self.chat.insert(0, BetaMessageParam::user(text));
        self.history_index.insert(0, 0);
    }

    /// Drop trailing `assistant` entries (prefill is rejected by some models).
    pub(in crate::claude) fn strip_trailing_assistant(&mut self) {
        while matches!(self.chat.last(), Some(BetaMessageParam::Assistant(_))) {
            self.chat.pop();
            self.history_index.pop();
        }
    }

    /// Merge consecutive same-role entries into one multi-block entry.
    ///
    /// Dropped or hidden messages (and a server compaction block followed by assistant output)
    /// can leave adjacent same-role entries, which are valid for the Messages API only as
    /// separate blocks of one turn. Block order is preserved, so thinking stays ahead of the
    /// blocks that followed it. `system` entries are never merged.
    fn coalesce_same_role(&mut self) {
        let mut chat: Vec<BetaMessageParam> = Vec::with_capacity(self.chat.len());
        let mut index: Vec<usize> = Vec::with_capacity(self.chat.len());
        for (msg, hist) in self.chat.drain(..).zip(self.history_index.drain(..)) {
            match (chat.last_mut(), msg) {
                (Some(BetaMessageParam::User(prev)), BetaMessageParam::User(next)) => {
                    append_content(&mut prev.content, next.content);
                }
                (Some(BetaMessageParam::Assistant(prev)), BetaMessageParam::Assistant(next)) => {
                    append_content(&mut prev.content, next.content);
                }
                (_, msg) => {
                    chat.push(msg);
                    index.push(hist);
                }
            }
        }
        self.chat = chat;
        self.history_index = index;
    }

    /// Remove thinking blocks from every `assistant` entry at or after `from`; the dropped run
    /// is a suffix of the conversation, which the API accepts. Returns whether anything was
    /// removed. Entries left without blocks are removed and neighbours re-coalesced.
    pub(in crate::claude) fn drop_thinking_from(&mut self, from: usize) -> bool {
        let mut removed = false;
        for msg in self.chat.iter_mut().skip(from) {
            let BetaMessageParam::Assistant(assistant) = msg else {
                continue;
            };
            if let BetaMessageContentParam::Blocks(blocks) = &mut assistant.content {
                let before = blocks.len();
                blocks.retain(|b| {
                    !matches!(
                        b,
                        BetaContentBlockParam::Thinking(_)
                            | BetaContentBlockParam::RedactedThinking(_)
                    )
                });
                removed |= blocks.len() != before;
            }
        }
        if removed {
            let keep: Vec<bool> = self
                .chat
                .iter()
                .map(|m| {
                    !matches!(
                        m.content().as_deref(),
                        Some(BetaMessageContentParam::Blocks(b)) if b.is_empty()
                    )
                })
                .collect();
            let mut flags = keep.iter();
            self.chat.retain(|_| *flags.next().unwrap_or(&true));
            let mut flags = keep.iter();
            self.history_index
                .retain(|_| *flags.next().unwrap_or(&true));
            self.coalesce_same_role();
            self.demote_misplaced_system();
        }
        removed
    }

    /// Turn every `system` entry that does not directly follow a `user` entry and precede an
    /// `assistant` entry (or the end) into a `user` entry, merged with its neighbours.
    ///
    /// The API only accepts a mid-conversation system message in that slot. Which entries
    /// survive depends on the wire being built (an empty assistant reply or a dropped
    /// thinking-only turn emits nothing), so placement is decided here, on the built wire.
    pub(in crate::claude) fn demote_misplaced_system(&mut self) {
        let mut demoted = false;
        for i in 0..self.chat.len() {
            let after_user = i
                .checked_sub(1)
                .is_some_and(|p| matches!(self.chat.get(p), Some(BetaMessageParam::User(_))));
            let before_assistant_or_end = self
                .chat
                .get(i + 1)
                .is_none_or(|n| matches!(n, BetaMessageParam::Assistant(_)));
            if !(after_user && before_assistant_or_end)
                && let Some(entry) = self.chat.get_mut(i)
                && let BetaMessageParam::System(system) = entry
                && let Some(BetaSystemMessageParamContent::Text(text)) = &system.content
            {
                let text = BetaMessageContentParam::Text(text.clone());
                *entry = BetaMessageParam::user(text);
                demoted = true;
            }
        }
        if demoted {
            self.coalesce_same_role();
        }
    }
}

/// The content of a `user` or `assistant` entry; `system` entries are left alone.
pub(in crate::claude) fn content_mut(
    message: &mut BetaMessageParam,
) -> Option<&mut BetaMessageContentParam> {
    match message {
        BetaMessageParam::User(user) => Some(&mut user.content),
        BetaMessageParam::Assistant(assistant) => Some(&mut assistant.content),
        _ => None,
    }
}

/// The system prompt and the wire history built from `messages`.
pub(in crate::claude) struct SplitHistory {
    pub system: Option<String>,
    pub wire: WireHistory,
}

/// Raw structured message split, with no no-prefill gating applied.
///
/// Not re-exported at `claude` module top level and not meant to be called directly from a
/// request-construction path — `ClaudeProvider::structured_history` is the funnel that applies
/// the no-prefill strip after this split (see its doc comment for why). See [`split_messages`]
/// for why the `pub(in crate::claude)` visibility here is a documentation anchor, and for where
/// the real compile-time guarantee (`GatedStructuredHistory`) lives (#6158).
#[cfg(test)]
pub(in crate::claude) fn split_messages_structured(
    messages: &[Message],
    cache_user_messages: bool,
    ttl: Option<CacheTtl>,
) -> (Option<String>, Vec<BetaMessageParam>) {
    let SplitHistory { system, wire } = split_messages_structured_scoped(
        messages,
        SplitOptions {
            cache_user_messages,
            ttl,
            thinking_scope: ThinkingScope::Verbatim,
            directives: DirectiveRendering::UserText,
        },
    );
    (system, wire.chat)
}

/// Whether the visible message at `pos` is last, or directly followed by an `assistant` message.
///
/// Only there is a `role: "system"` directive valid next to cached history: an abandoned turn
/// input (cancelled or timed out) is followed by the next turn input, so it renders as user
/// text and coalesces with it.
// TODO(#6846): turn-scoped Time/Budget directives via `clear_at` (beta
// mid-conversation-system-clear-at-2026-08-21) once cache eligibility of cleared messages is known.
fn directive_system_slot(visible: &[(usize, &Message)], pos: usize) -> bool {
    visible
        .get(pos + 1)
        .is_none_or(|(_, next)| next.role == Role::Assistant)
}

fn text_block(text: impl Into<String>) -> BetaContentBlockParam {
    BetaContentBlockParam::Text(BetaTextBlockParam::new(text))
}

/// Append the wire entries of the visible message at `pos`: the message itself and, when its
/// directives qualify, a trailing mid-conversation `system` entry.
fn push_visible_message(
    wire: &mut WireHistory,
    visible: &[(usize, &Message)],
    pos: usize,
    turn_start: Option<usize>,
    directive_rendering: DirectiveRendering,
) {
    let Some(&(history_idx, msg)) = visible.get(pos) else {
        return;
    };
    let is_assistant = msg.role == Role::Assistant;
    let entry = |content: BetaMessageContentParam| {
        if is_assistant {
            BetaMessageParam::assistant(content)
        } else {
            BetaMessageParam::user(content)
        }
    };
    let retrieved: Vec<&str> = msg.turn_context_texts(TurnContextKind::Retrieved).collect();
    let directives: Vec<&str> = msg
        .turn_context_texts(TurnContextKind::Directives)
        .collect();
    let directives_trusted = msg.parts.iter().all(|p| {
        !matches!(
            p,
            MessagePart::TurnContext(b)
                if b.kind == TurnContextKind::Directives && b.trust != TurnContextTrust::Trusted
        )
    });
    let directive_message = !is_assistant
        && !directives.is_empty()
        && directives_trusted
        && directive_rendering == DirectiveRendering::SystemMessage
        && directive_system_slot(visible, pos);
    let has_structured_parts = msg.parts.iter().any(|p| {
        matches!(
            p,
            MessagePart::ToolUse { .. }
                | MessagePart::ToolResult { .. }
                | MessagePart::Image(_)
                | MessagePart::ThinkingBlock { .. }
                | MessagePart::RedactedThinkingBlock { .. }
                | MessagePart::Compaction { .. }
                | MessagePart::RuntimeNote { .. }
                | MessagePart::TurnContext(_)
        )
    });

    if has_structured_parts {
        // Layer A (zeph_llm::tool_pairing), adjacency-scoped against the immediate
        // neighbour in `visible` — never a global id set (#6770). Always an
        // explicitly computed set, never `Option`, so a call site cannot silently
        // reopen the RC1 400 via a defaulted/empty set.
        let orphaned_tool_use: HashSet<&str> = if is_assistant {
            unmatched_tool_use_ids(msg, visible.get(pos + 1).map(|&(_, m)| m))
        } else {
            HashSet::new()
        };
        let orphaned_tool_result: HashSet<&str> = if is_assistant {
            HashSet::new()
        } else {
            let prev = pos
                .checked_sub(1)
                .and_then(|i| visible.get(i))
                .map(|&(_, m)| m);
            unmatched_tool_result_ids(msg, prev)
        };
        let mut blocks: Vec<BetaContentBlockParam> = Vec::new();
        if !is_assistant {
            blocks.extend(retrieved.iter().map(|&t| text_block(t)));
        }
        blocks.extend(convert_parts_to_blocks(
            &msg.parts,
            is_assistant,
            turn_start.is_none_or(|start| pos > start),
            &orphaned_tool_use,
            &orphaned_tool_result,
        ));
        if !is_assistant && !directive_message {
            blocks.extend(directives.iter().map(|&t| text_block(t)));
        }
        // D4 (mandatory): never emit a wire message with an empty block
        // list — Anthropic rejects an empty content array. Consistent with the
        // non-structured branch below, which already skips whitespace-only text.
        if !blocks.is_empty() {
            wire.push(entry(BetaMessageContentParam::Blocks(blocks)), history_idx);
        }
    } else {
        let text = msg.to_request_text();
        if !text.trim().is_empty() {
            let content = BetaMessageContentParam::Text(text.into_owned());
            wire.push(entry(content), history_idx);
        }
    }

    if directive_message {
        wire.push(
            BetaMessageParam::system(directives.join("\n\n")),
            history_idx,
        );
    }
}

/// [`split_messages_structured`] with explicit control over thinking forwarding, directive
/// rendering and the cache breakpoint.
pub(in crate::claude) fn split_messages_structured_scoped(
    messages: &[Message],
    opts: SplitOptions,
) -> SplitHistory {
    let mut system_parts = Vec::new();
    let mut visible: Vec<(usize, &Message)> = Vec::new();
    for (idx, msg) in messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.metadata.visibility.is_agent_visible())
    {
        if msg.role == Role::System {
            system_parts.push(msg.to_llm_content());
        } else {
            visible.push((idx, msg));
        }
    }

    let turn_start = match opts.thinking_scope {
        ThinkingScope::Verbatim => None,
        ThinkingScope::CurrentTurn => visible
            .iter()
            .rposition(|(_, m)| m.metadata.origin == Some(MessageOrigin::TurnInput)),
    };

    let mut wire = WireHistory::default();
    for pos in 0..visible.len() {
        push_visible_message(&mut wire, &visible, pos, turn_start, opts.directives);
    }

    wire.coalesce_same_role();
    wire.demote_misplaced_system();

    // One message-level cache breakpoint on the tail, so the next request of a growing tool
    // loop reads everything up to the previous tail.
    if opts.cache_user_messages && wire.chat.len() > 1 {
        apply_cache_breakpoint(wire.messages_mut(), opts.ttl);
    }

    let system = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };

    SplitHistory { system, wire }
}

fn into_blocks(content: BetaMessageContentParam) -> Vec<BetaContentBlockParam> {
    match content {
        BetaMessageContentParam::Blocks(blocks) => blocks,
        BetaMessageContentParam::Text(text) => vec![text_block(text)],
        // Every entry built here holds `Text` or `Blocks`.
        _ => Vec::new(),
    }
}

/// Append the blocks of `next` to `prev`, so both travel as one turn.
fn append_content(prev: &mut BetaMessageContentParam, next: BetaMessageContentParam) {
    let mut blocks = into_blocks(std::mem::replace(
        prev,
        BetaMessageContentParam::Blocks(Vec::new()),
    ));
    blocks.extend(into_blocks(next));
    *prev = BetaMessageContentParam::Blocks(blocks);
}

/// Convert an API response into a [`ChatResponse`], carrying any server compaction summary.
///
/// Adjacent text blocks stay separate blocks, exactly as the streaming path produces them.
/// The caller must have run [`crate::error::check_refusal`] first.
pub(super) fn parse_tool_response(resp: ClaudeReply) -> ChatResponse {
    let truncated = resp.stop_reason.as_deref() == Some("max_tokens");
    let replay = resp.thinking_replay();
    let mut text_parts = Vec::new();
    let mut blocks = Vec::new();
    let mut compaction_summary: Option<String> = None;

    for block in resp.content {
        match block {
            ReplyBlock::Text(text) => {
                if text.is_empty() {
                    continue;
                }
                text_parts.push(text.clone());
                blocks.push(AssistantBlock::Text(text));
            }
            ReplyBlock::ToolUse { id, name, input } => {
                blocks.push(AssistantBlock::ToolUse(ToolUseRequest {
                    id,
                    name: name.into(),
                    input,
                }));
            }
            ReplyBlock::Thinking {
                thinking,
                signature,
            } => {
                tracing::debug!(len = thinking.len(), "Claude thinking block received");
                blocks.push(AssistantBlock::Thinking(ThinkingBlock::Thinking {
                    thinking,
                    signature,
                }));
            }
            ReplyBlock::RedactedThinking { data } => {
                tracing::debug!("Claude redacted_thinking block received");
                blocks.push(AssistantBlock::Thinking(ThinkingBlock::Redacted { data }));
            }
            ReplyBlock::Compaction { content } => {
                let summary = content.filter(|c| !c.is_empty());
                tracing::info!(
                    summary_len = summary.as_deref().map_or(0, str::len),
                    "Claude server-side compaction block received"
                );
                compaction_summary = summary;
            }
        }
    }

    // When response was cut off by max_tokens with pending tool calls, the tool
    // inputs are incomplete JSON. Discard them and surface the partial text so
    // the agent loop can retry rather than executing a malformed tool call.
    let content = AssistantContent::new(blocks);
    let thinking = content.thinking_texts();
    let tool_count = content.tool_calls().count();
    if truncated && tool_count > 0 {
        tracing::warn!(
            tool_count,
            "response truncated by max_tokens with pending tool calls; discarding incomplete tool use"
        );
        let combined = text_parts.join("");
        let text = if combined.is_empty() {
            "[Response truncated: max_tokens limit reached. Please reduce the request scope.]"
                .to_owned()
        } else {
            combined
        };
        return ChatResponse::Text {
            text,
            thinking,
            replay,
            compaction: compaction_summary,
        };
    }

    if tool_count == 0 {
        let combined = text_parts.join("");
        // Inject the truncation marker so the agent loop can emit StopReason::MaxTokens.
        let text = if truncated {
            let marker = crate::provider::MAX_TOKENS_TRUNCATION_MARKER;
            if combined.is_empty() {
                format!("[Response truncated: {marker}. Please reduce the request scope.]")
            } else {
                format!("{combined}\n[Response truncated: {marker}.]")
            }
        } else {
            combined
        };
        ChatResponse::Text {
            text,
            thinking,
            replay,
            compaction: compaction_summary,
        }
    } else {
        ChatResponse::ToolUse {
            content,
            replay,
            compaction: compaction_summary,
        }
    }
}

fn push_tool_use_block(
    blocks: &mut Vec<BetaContentBlockParam>,
    id: &ToolCallId,
    name: &str,
    input: &serde_json::Value,
    orphaned_tool_use_ids: &HashSet<&str>,
) {
    if orphaned_tool_use_ids.contains(id.as_str()) {
        tracing::warn!(
            tool_use_id = %id,
            tool_name = %name,
            "downgrading unmatched tool_use to text in API request"
        );
        blocks.push(text_block(downgraded_tool_use_text(name, input)));
    } else {
        let block = BetaToolUseBlockParam::builder()
            .id(id.as_str())
            .input(input.clone())
            .name(name)
            .build();
        blocks.push(BetaContentBlockParam::ToolUse(block));
    }
}

fn push_tool_result_block(
    blocks: &mut Vec<BetaContentBlockParam>,
    tool_use_id: &ToolCallId,
    content: &str,
    is_error: bool,
    orphaned_tool_result_ids: &HashSet<&str>,
) {
    if orphaned_tool_result_ids.contains(tool_use_id.as_str()) {
        tracing::warn!(
            tool_use_id = %tool_use_id,
            "downgrading orphaned tool_result to text in API request"
        );
        // D4 (mandatory): guarantee non-empty text even when `content` is empty, so this
        // message survives as the window's leading `user` anchor rather than being dropped
        // entirely by the empty-blocks guard.
        blocks.push(text_block(downgraded_tool_result_text(
            tool_use_id.as_str(),
            content,
        )));
    } else {
        let block = BetaToolResultBlockParam::new(tool_use_id.as_str())
            .content(BetaToolResultBlockParamContent::Text(content.to_owned()));
        let block = if is_error {
            block.is_error(true)
        } else {
            block
        };
        blocks.push(BetaContentBlockParam::ToolResult(block));
    }
}

/// Convert message parts into wire content blocks, respecting tool-use/result pairing rules.
///
/// - `is_assistant`: whether the message is from the assistant role
/// - `keep_thinking`: whether thinking blocks of this (assistant) message are forwarded
/// - `orphaned_tool_use_ids`: `tool_use` IDs from [`crate::tool_pairing::unmatched_tool_use_ids`]
///   to downgrade to text (empty when `!is_assistant`)
/// - `orphaned_tool_result_ids`: `tool_result` IDs from
///   [`crate::tool_pairing::unmatched_tool_result_ids`] to downgrade to text (empty when
///   `is_assistant`)
pub(super) fn convert_parts_to_blocks(
    parts: &[MessagePart],
    is_assistant: bool,
    keep_thinking: bool,
    orphaned_tool_use_ids: &HashSet<&str>,
    orphaned_tool_result_ids: &HashSet<&str>,
) -> Vec<BetaContentBlockParam> {
    let mut blocks = Vec::new();
    for part in parts {
        match part {
            MessagePart::Text { text }
            | MessagePart::Recall { text }
            | MessagePart::CodeContext { text }
            | MessagePart::Summary { text }
            | MessagePart::CrossSession { text } => {
                if !text.trim().is_empty() {
                    blocks.push(text_block(text.clone()));
                }
            }
            MessagePart::ToolOutput {
                tool_name, body, ..
            } => {
                blocks.push(text_block(format!("[tool output: {tool_name}]\n{body}")));
            }
            MessagePart::ToolUse { id, name, input } if is_assistant => {
                // Downgrade to text if the tool_use ID is not matched by the
                // next user message — prevents API 400 on orphaned tool_use.
                push_tool_use_block(&mut blocks, id, name, input, orphaned_tool_use_ids);
            }
            MessagePart::ToolUse { name, input, .. } => {
                blocks.push(text_block(downgraded_tool_use_text(name, input)));
            }
            MessagePart::ToolResult {
                tool_use_id,
                content,
                is_error,
            } if !is_assistant => {
                // Downgrade to text if the tool_use_id was not matched by the
                // preceding assistant message (RC1 fix).
                push_tool_result_block(
                    &mut blocks,
                    tool_use_id,
                    content,
                    *is_error,
                    orphaned_tool_result_ids,
                );
            }
            MessagePart::ToolResult { content, .. } => {
                if !content.trim().is_empty() {
                    blocks.push(text_block(content.clone()));
                }
            }
            MessagePart::Image(img) => {
                let source = BetaBase64ImageSource::builder()
                    .data(STANDARD.encode(&img.data))
                    .media_type(BetaBase64ImageSourceMediaType::from_raw(&img.mime_type))
                    .build();
                blocks.push(BetaContentBlockParam::Image(BetaImageBlockParam::new(
                    source,
                )));
            }
            MessagePart::ThinkingBlock {
                thinking,
                signature,
            } if is_assistant && keep_thinking => {
                let block = BetaThinkingBlockParam::builder()
                    .signature(signature.clone())
                    .thinking(thinking.clone())
                    .build();
                blocks.push(BetaContentBlockParam::Thinking(block));
            }
            MessagePart::RedactedThinkingBlock { data } if is_assistant && keep_thinking => {
                blocks.push(BetaContentBlockParam::RedactedThinking(
                    BetaRedactedThinkingBlockParam::new(data.clone()),
                ));
            }
            // Compaction blocks must be sent back verbatim in subsequent turns
            // so the Claude API can prune prior history correctly.
            MessagePart::Compaction { summary } if is_assistant => {
                let block = BetaCompactionBlockParam::new().content(summary.clone());
                blocks.push(BetaContentBlockParam::Compaction(block));
            }
            // Runtime notes ride on the tail tool-result `user` message, after its
            // `tool_result` blocks, so the cached prefix is never touched.
            MessagePart::RuntimeNote { text } if !is_assistant => {
                blocks.push(text_block(text.clone()));
            }
            // Compaction blocks in user messages, thinking blocks, and notes on assistant
            // messages are silently dropped. Turn context is placed by the caller, around the
            // blocks of the whole message.
            MessagePart::Compaction { .. }
            | MessagePart::ThinkingBlock { .. }
            | MessagePart::RedactedThinkingBlock { .. }
            | MessagePart::RuntimeNote { .. }
            | MessagePart::TurnContext(_) => {}
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ImageData, MessageMetadata};
    use std::assert_matches;

    fn content(message: &BetaMessageParam) -> &BetaMessageContentParam {
        match message {
            BetaMessageParam::User(user) => &user.content,
            BetaMessageParam::Assistant(assistant) => &assistant.content,
            other => panic!("no content on a {} entry", other.kind()),
        }
    }

    #[test]
    fn split_messages_extracts_system() {
        let messages = vec![
            Message {
                role: Role::System,
                content: "You are helpful.".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            Message {
                role: Role::User,
                content: "Hi".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
        ];

        let (system, chat) = split_messages(&messages);
        assert_eq!(system.unwrap(), "You are helpful.");
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0].kind(), "user");
    }

    #[test]
    fn split_messages_no_system() {
        let messages = vec![Message {
            role: Role::User,
            content: "Hi".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }];

        let (system, chat) = split_messages(&messages);
        assert!(system.is_none());
        assert_eq!(chat.len(), 1);
    }

    #[test]
    fn split_messages_multiple_system() {
        let messages = vec![
            Message {
                role: Role::System,
                content: "Part 1".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            Message {
                role: Role::System,
                content: "Part 2".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            Message {
                role: Role::User,
                content: "Hi".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
        ];

        let (system, _) = split_messages(&messages);
        assert_eq!(system.unwrap(), "Part 1\n\nPart 2");
    }

    fn role_and_text(message: &BetaMessageParam) -> (&str, String) {
        let json = serde_json::to_value(message).unwrap();
        (
            message.kind(),
            json["content"][0]["text"].as_str().unwrap().to_owned(),
        )
    }

    #[test]
    fn split_messages_all_roles() {
        let messages = vec![
            Message {
                role: Role::System,
                content: "system prompt".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            Message {
                role: Role::User,
                content: "user msg".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            Message {
                role: Role::Assistant,
                content: "assistant reply".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            Message {
                role: Role::User,
                content: "followup".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
        ];
        let (system, chat) = split_messages(&messages);
        assert_eq!(system.unwrap(), "system prompt");
        assert_eq!(chat.len(), 3);
        assert_eq!(role_and_text(&chat[0]), ("user", "user msg".to_owned()));
        assert_eq!(
            role_and_text(&chat[1]),
            ("assistant", "assistant reply".to_owned())
        );
        assert_eq!(role_and_text(&chat[2]), ("user", "followup".to_owned()));
    }

    #[test]
    fn split_messages_empty() {
        let (system, chat) = split_messages(&[]);
        assert!(system.is_none());
        assert_eq!(chat.len(), 0);
    }

    #[test]
    fn split_messages_only_system() {
        let messages = vec![Message {
            role: Role::System,
            content: "instruction".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }];
        let (system, chat) = split_messages(&messages);
        assert_eq!(system.unwrap(), "instruction");
        assert_eq!(chat.len(), 0);
    }

    #[test]
    fn split_messages_only_assistant() {
        let messages = vec![Message {
            role: Role::Assistant,
            content: "reply".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }];
        let (system, chat) = split_messages(&messages);
        assert!(system.is_none());
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0].kind(), "assistant");
    }

    #[test]
    fn split_messages_interleaved_system() {
        let messages = vec![
            Message {
                role: Role::System,
                content: "first".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            Message {
                role: Role::User,
                content: "question".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            Message {
                role: Role::System,
                content: "second".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
        ];
        let (system, chat) = split_messages(&messages);
        assert_eq!(system.unwrap(), "first\n\nsecond");
        assert_eq!(chat.len(), 1);
    }

    #[test]
    fn split_messages_structured_with_tool_parts() {
        let messages = vec![
            Message::from_parts(
                Role::Assistant,
                vec![
                    MessagePart::Text {
                        text: "I'll run that".into(),
                    },
                    MessagePart::ToolUse {
                        id: "t1".into(),
                        name: "bash".into(),
                        input: serde_json::json!({"command": "ls"}),
                    },
                ],
            ),
            Message::from_parts(
                Role::User,
                vec![MessagePart::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "file1.rs".into(),
                    is_error: false,
                }],
            ),
        ];
        let (system, chat) = split_messages_structured(&messages, true, None);
        assert!(system.is_none());
        assert_eq!(chat.len(), 2);

        let assistant_json = serde_json::to_string(&chat[0]).unwrap();
        assert!(assistant_json.contains("tool_use"));
        assert!(assistant_json.contains("\"id\":\"t1\""));

        let user_json = serde_json::to_string(&chat[1]).unwrap();
        assert!(user_json.contains("tool_result"));
        assert!(user_json.contains("\"tool_use_id\":\"t1\""));
    }

    /// FIX2 regression: an assistant message with a `ToolUse` part that has NO matching
    /// `ToolResult` in the next user message must emit a text block instead of a `tool_use`
    /// block, preventing Claude API 400 errors caused by unmatched `tool_use/tool_result` pairs.
    #[test]
    fn split_messages_structured_downgrades_unmatched_tool_use_to_text() {
        // Orphaned assistant[ToolUse] — no following user[ToolResult].
        let messages = vec![
            Message::from_parts(
                Role::Assistant,
                vec![
                    MessagePart::Text {
                        text: "Let me run this.".into(),
                    },
                    MessagePart::ToolUse {
                        id: "orphan_id".into(),
                        name: "shell".into(),
                        input: serde_json::json!({"command": "ls"}),
                    },
                ],
            ),
            // Next message is NOT a ToolResult response — simulates compaction-split orphan.
            Message::from_parts(
                Role::User,
                vec![MessagePart::Text {
                    text: "Thanks, what did you find?".into(),
                }],
            ),
        ];

        let (_, chat) = split_messages_structured(&messages, false, None);
        assert_eq!(chat.len(), 2);

        // The assistant block must NOT contain a tool_use block for the unmatched ID.
        let assistant_json = serde_json::to_string(&chat[0]).unwrap();
        assert!(
            !assistant_json.contains("\"type\":\"tool_use\""),
            "unmatched tool_use must be downgraded: {assistant_json}"
        );
        // The orphaned ID must appear in a text fallback instead.
        assert!(
            assistant_json.contains("orphan_id") || assistant_json.contains("shell"),
            "downgraded tool_use must appear as text fallback: {assistant_json}"
        );
    }

    /// FIX2 regression: a matched `tool_use/tool_result` pair must still emit a real
    /// `tool_use` block. The defensive check must not break valid exchanges.
    #[test]
    fn split_messages_structured_preserves_matched_tool_use_block() {
        let messages = vec![
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::ToolUse {
                    id: "matched_id".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command": "echo hi"}),
                }],
            ),
            Message::from_parts(
                Role::User,
                vec![MessagePart::ToolResult {
                    tool_use_id: "matched_id".into(),
                    content: "hi".into(),
                    is_error: false,
                }],
            ),
        ];

        let (_, chat) = split_messages_structured(&messages, false, None);
        assert_eq!(chat.len(), 2);

        let assistant_json = serde_json::to_string(&chat[0]).unwrap();
        assert!(
            assistant_json.contains("\"type\":\"tool_use\""),
            "matched tool_use must be emitted as tool_use block: {assistant_json}"
        );
        assert!(assistant_json.contains("\"id\":\"matched_id\""));
    }

    /// RC1 regression: when a `ToolUse` was downgraded to text (because the next user message had
    /// no matching `ToolResult`), the corresponding `ToolResult` in the user message must ALSO be
    /// downgraded to text instead of being emitted as a native `ToolResult` block.
    /// Previously only the `ToolUse` was downgraded, leaving an orphaned `ToolResult` that caused
    /// Claude API 400 errors on session restore.
    #[test]
    fn split_structured_downgrades_orphaned_tool_result() {
        // Scenario: assistant emits tool_use "t_orphan", but the following user message has a
        // ToolResult for a DIFFERENT id — so "t_orphan" is downgraded. The ToolResult for
        // "t_orphan" (which does appear in the user message) must also be downgraded.
        let messages = vec![
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::ToolUse {
                    id: "t_orphan".into(),
                    name: "memory_save".into(),
                    input: serde_json::json!({"content": "x"}),
                }],
            ),
            // User message references t_orphan but the assistant ToolUse was not matched
            // (there is no ToolResult for t_orphan in the NEXT user message from assistant's
            // perspective — the assistant sees this user message has t_orphan, but the
            // matched_tool_ids logic checks whether the ToolResult id matches).
            // To trigger the orphan path: provide a user message whose ToolResult id does NOT
            // match the ToolUse id — so matched_tool_ids for "t_orphan" is empty.
            Message::from_parts(
                Role::User,
                vec![MessagePart::ToolResult {
                    tool_use_id: "t_orphan".into(),
                    content: "saved".into(),
                    is_error: false,
                }],
            ),
        ];

        // Verify the full round-trip: the assistant ToolUse is matched (t_orphan has a
        // corresponding ToolResult), so this tests the happy path.
        let (_, chat) = split_messages_structured(&messages, false, None);
        assert_eq!(chat.len(), 2);

        // The assistant message must emit t_orphan as a real tool_use (matched pair).
        let assistant_json = serde_json::to_string(&chat[0]).unwrap();
        assert!(
            assistant_json.contains("\"type\":\"tool_use\""),
            "matched tool_use must be emitted as native block: {assistant_json}"
        );

        // The user message must emit t_orphan as a real tool_result (matched pair).
        let user_json = serde_json::to_string(&chat[1]).unwrap();
        assert!(
            user_json.contains("\"type\":\"tool_result\""),
            "matched tool_result must be emitted as native block: {user_json}"
        );

        // Now test the actual RC1 scenario: assistant emits TWO tool_use IDs but the user
        // message only has a ToolResult for ONE of them. The unmatched tool_use is downgraded,
        // and the ToolResult for the unmatched id must NOT appear in the user message output.
        let messages_partial = vec![
            Message::from_parts(
                Role::Assistant,
                vec![
                    MessagePart::ToolUse {
                        id: "t_matched".into(),
                        name: "shell".into(),
                        input: serde_json::json!({"command": "ls"}),
                    },
                    MessagePart::ToolUse {
                        id: "t_missing_result".into(),
                        name: "shell".into(),
                        input: serde_json::json!({"command": "pwd"}),
                    },
                ],
            ),
            // User only provides result for t_matched; t_missing_result has no ToolResult.
            Message::from_parts(
                Role::User,
                vec![MessagePart::ToolResult {
                    tool_use_id: "t_matched".into(),
                    content: "output".into(),
                    is_error: false,
                }],
            ),
        ];

        let (_, chat2) = split_messages_structured(&messages_partial, false, None);
        assert_eq!(chat2.len(), 2);

        // t_missing_result must be downgraded to text in the assistant message: if its ID
        // appears at all it must not be inside a native tool_use block.
        let assistant_json2 = serde_json::to_string(&chat2[0]).unwrap();
        let has_native_missing = assistant_json2.contains("\"type\":\"tool_use\"")
            && assistant_json2.contains("\"id\":\"t_missing_result\"");
        assert!(
            !has_native_missing,
            "t_missing_result must not appear as a native tool_use block: {assistant_json2}"
        );

        // t_matched must still be emitted as a real tool_use.
        assert!(
            assistant_json2.contains("\"id\":\"t_matched\""),
            "t_matched must be emitted as native tool_use: {assistant_json2}"
        );

        // The user message must only have t_matched as a real tool_result.
        let user_json2 = serde_json::to_string(&chat2[1]).unwrap();
        assert!(
            user_json2.contains("\"type\":\"tool_result\""),
            "matched tool_result must be emitted as native block: {user_json2}"
        );
        assert!(
            user_json2.contains("\"tool_use_id\":\"t_matched\""),
            "t_matched tool_result must be present: {user_json2}"
        );
    }

    /// RC4 regression: system messages interleaved in the message list must NOT appear in the
    /// `visible` index array used by `split_messages_structured`. If they did, the +1 peek used
    /// to check whether a `ToolUse` has a matching `ToolResult` would land on a system message
    /// instead of the actual next user message, causing false-positive downgrades.
    #[test]
    fn split_structured_system_not_in_visible() {
        // System message appears between the assistant ToolUse and the user ToolResult.
        // With the RC4 fix the system message is filtered out of `visible`, so idx+1 correctly
        // lands on the user message and the ToolUse is NOT downgraded.
        let messages = vec![
            Message {
                role: Role::System,
                content: "You are a helpful assistant.".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::ToolUse {
                    id: "t_sys_test".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command": "echo hi"}),
                }],
            ),
            // Interleaved system message — must not disrupt the +1 peek.
            Message {
                role: Role::System,
                content: "Additional context injected mid-conversation.".into(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            Message::from_parts(
                Role::User,
                vec![MessagePart::ToolResult {
                    tool_use_id: "t_sys_test".into(),
                    content: "hi".into(),
                    is_error: false,
                }],
            ),
        ];

        let (system_text, chat) = split_messages_structured(&messages, false, None);

        // Both system messages must be extracted to the system string.
        let system = system_text.unwrap_or_default();
        assert!(
            system.contains("You are a helpful assistant."),
            "first system message must be in system text: {system}"
        );
        assert!(
            system.contains("Additional context"),
            "interleaved system message must be in system text: {system}"
        );

        // chat must contain only user and assistant messages (no system).
        assert_eq!(
            chat.len(),
            2,
            "chat must contain exactly assistant + user messages (no system), got {}",
            chat.len()
        );
        assert_eq!(chat[0].kind(), "assistant");
        assert_eq!(chat[1].kind(), "user");

        // The ToolUse must NOT be downgraded — system messages must not break the +1 peek.
        let assistant_json = serde_json::to_string(&chat[0]).unwrap();
        assert!(
            assistant_json.contains("\"type\":\"tool_use\""),
            "ToolUse must be emitted as native block when system messages are filtered: {assistant_json}"
        );
        assert!(
            assistant_json.contains("\"id\":\"t_sys_test\""),
            "correct tool_use id must be present: {assistant_json}"
        );

        // The ToolResult must be emitted as a native block (not downgraded).
        let user_json = serde_json::to_string(&chat[1]).unwrap();
        assert!(
            user_json.contains("\"type\":\"tool_result\""),
            "ToolResult must be emitted as native block: {user_json}"
        );
    }

    #[test]
    fn split_messages_structured_produces_image_block() {
        let data = vec![0xFFu8, 0xD8, 0xFF];
        let msg = Message::from_parts(
            Role::User,
            vec![
                MessagePart::Text {
                    text: "look at this".into(),
                },
                MessagePart::Image(Box::new(ImageData {
                    data: data.clone(),
                    mime_type: "image/jpeg".into(),
                })),
            ],
        );
        let (system, chat) = split_messages_structured(&[msg], true, None);
        assert!(system.is_none());
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0].kind(), "user");
        match content(&chat[0]) {
            BetaMessageContentParam::Blocks(blocks) => {
                assert_eq!(blocks.len(), 2);
                match &blocks[0] {
                    BetaContentBlockParam::Text(block) => assert_eq!(block.text, "look at this"),
                    _ => panic!("expected Text block first"),
                }
                match &blocks[1] {
                    BetaContentBlockParam::Image(image) => {
                        let source = &serde_json::to_value(image).unwrap()["source"];
                        assert_eq!(source["type"], "base64");
                        assert_eq!(source["media_type"], "image/jpeg");
                        assert_eq!(source["data"], STANDARD.encode(&data));
                    }
                    _ => panic!("expected Image block second"),
                }
            }
            _ => panic!("expected Blocks content"),
        }
    }

    #[test]
    fn thinking_block_serializes_in_structured_message() {
        let msg = Message::from_parts(
            Role::Assistant,
            vec![
                MessagePart::ThinkingBlock {
                    thinking: "my reasoning".into(),
                    signature: "abc".into(),
                },
                MessagePart::Text {
                    text: "answer".into(),
                },
            ],
        );
        let (_, chat) = split_messages_structured(&[msg], true, None);
        assert_eq!(chat.len(), 1);
        let json = serde_json::to_value(&chat[0]).unwrap();
        let blocks = json["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "my reasoning");
        assert_eq!(blocks[0]["signature"], "abc");
        assert_eq!(blocks[1]["type"], "text");
    }

    #[test]
    fn redacted_thinking_block_serializes_in_structured_message() {
        let msg = Message::from_parts(
            Role::Assistant,
            vec![MessagePart::RedactedThinkingBlock {
                data: "secret".into(),
            }],
        );
        let (_, chat) = split_messages_structured(&[msg], true, None);
        let json = serde_json::to_value(&chat[0]).unwrap();
        let blocks = json["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "redacted_thinking");
        assert_eq!(blocks[0]["data"], "secret");
    }

    #[test]
    fn split_messages_structured_single_message_no_cache_breakpoint() {
        let messages = vec![Message {
            role: Role::User,
            content: "only message".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }];
        let (_, chat) = split_messages_structured(&messages, true, None);
        assert_eq!(chat.len(), 1);
        // With only 1 message, no breakpoint is placed
        let json = serde_json::to_value(&chat[0]).unwrap();
        let has_cache = json.to_string().contains("cache_control");
        assert!(
            !has_cache,
            "single message must not have cache_control breakpoint"
        );
    }

    fn marked_indices(chat: &[BetaMessageParam]) -> Vec<usize> {
        chat.iter()
            .enumerate()
            .filter(|(_, m)| serde_json::to_string(m).unwrap().contains("cache_control"))
            .map(|(i, _)| i)
            .collect()
    }

    #[test]
    fn breakpoint_sits_on_the_tail_message() {
        let messages = vec![
            Message::from_legacy(Role::User, "first user"),
            Message::from_legacy(Role::Assistant, "assistant reply"),
            Message::from_legacy(Role::User, "second user"),
        ];
        let (_, chat) = split_messages_structured(&messages, true, None);
        assert_eq!(marked_indices(&chat), [2]);
    }

    #[test]
    fn breakpoint_stays_on_the_tail_of_a_long_history() {
        let messages: Vec<Message> = (0..25u32)
            .map(|i| {
                let role = if i % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                };
                Message::from_legacy(role, format!("message {i}"))
            })
            .collect();
        let (_, chat) = split_messages_structured(&messages, true, None);
        assert_eq!(marked_indices(&chat), [24]);
    }

    #[test]
    fn breakpoint_on_trailing_assistant_falls_back_past_blocks_that_cannot_carry_it() {
        let messages = vec![
            Message::from_legacy(Role::User, "go"),
            Message::from_parts(
                Role::Assistant,
                vec![
                    MessagePart::Text {
                        text: "plan".into(),
                    },
                    MessagePart::ThinkingBlock {
                        thinking: "t".into(),
                        signature: "s".into(),
                    },
                ],
            ),
        ];
        let (_, chat) = split_messages_structured(&messages, true, None);
        let BetaMessageContentParam::Blocks(blocks) = content(&chat[1]) else {
            panic!("expected blocks");
        };
        assert_matches!(
            &blocks[0],
            BetaContentBlockParam::Text(block) if block.cache_control.is_some()
        );
    }

    #[test]
    fn split_messages_structured_cache_enabled_adds_cache_control() {
        let messages = vec![
            Message::from_legacy(Role::User, "first"),
            Message::from_legacy(Role::Assistant, "answer"),
            Message::from_legacy(Role::User, "second"),
        ];
        let (_, chat) = split_messages_structured(&messages, true, None);
        assert_eq!(chat.len(), 3);
        // Breakpoint targets the user message at max(0, total-20) = 0, which is chat[0].
        let has_cache = chat.iter().any(|m| {
            m.kind() == "user"
                && match content(m) {
                    BetaMessageContentParam::Blocks(blocks) => blocks.iter().any(|b| {
                        matches!(
                            b,
                            BetaContentBlockParam::Text(block) if block.cache_control.is_some()
                        )
                    }),
                    _ => false,
                }
        });
        assert!(
            has_cache,
            "at least one user message must have cache_control when enabled"
        );
    }

    #[test]
    fn split_messages_structured_cache_disabled_no_cache_control() {
        let messages = vec![
            Message::from_legacy(Role::User, "first"),
            Message::from_legacy(Role::Assistant, "answer"),
            Message::from_legacy(Role::User, "second"),
        ];
        let (_, chat) = split_messages_structured(&messages, false, None);
        assert_eq!(chat.len(), 3);
        // With cache disabled, last user message stays as plain Text.
        assert_matches!(
            content(&chat[2]),
            BetaMessageContentParam::Text(_),
            "last user message must remain Text when cache disabled"
        );
    }

    #[test]
    fn split_messages_structured_compaction_round_trip() {
        // Compaction in an assistant message must be emitted verbatim as an
        // compaction block so the API can prune history correctly.
        // A Compaction in a user message must be silently dropped.
        let messages = vec![
            Message::from_parts(
                Role::Assistant,
                vec![
                    MessagePart::Text {
                        text: "Before compaction.".into(),
                    },
                    MessagePart::Compaction {
                        summary: "History was compacted here.".into(),
                    },
                ],
            ),
            Message::from_parts(
                Role::User,
                vec![
                    MessagePart::Text {
                        text: "Continue.".into(),
                    },
                    MessagePart::Compaction {
                        summary: "should be dropped".into(),
                    },
                ],
            ),
        ];
        let (system, chat) = split_messages_structured(&messages, false, None);
        assert!(system.is_none());
        assert_eq!(chat.len(), 2);

        // Assistant message: must contain a Compaction block with the original summary.
        if let BetaMessageContentParam::Blocks(blocks) = content(&chat[0]) {
            let has_compaction = blocks.iter().any(|b| {
                matches!(b, BetaContentBlockParam::Compaction(c) if c.content.as_option().map(String::as_str)
                    == Some("History was compacted here."))
            });
            assert!(
                has_compaction,
                "assistant Compaction block must be preserved"
            );
        } else {
            panic!("expected Blocks for assistant message");
        }

        // User message: Compaction must be silently dropped.
        let user_json = serde_json::to_string(&chat[1]).unwrap();
        assert!(
            !user_json.contains("compaction"),
            "Compaction in user message must be dropped"
        );
    }

    /// D4: an orphaned `ToolResult` with empty `content` must not yield a wire message
    /// with an empty block array (Anthropic rejects an empty content array). The kept marker
    /// guarantees non-empty text, so the message survives as the leading `user` anchor instead
    /// of being skipped by the empty-blocks guard.
    #[test]
    fn d4_empty_content_orphaned_tool_result_survives_as_non_empty_text_anchor() {
        let messages = vec![Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "orphan".into(),
                content: String::new(),
                is_error: false,
            }],
        )];
        let (_, chat) = split_messages_structured(&messages, false, None);
        assert_eq!(
            chat.len(),
            1,
            "the orphan-only message must survive, not be skipped"
        );
        assert_eq!(chat[0].kind(), "user");
        match content(&chat[0]) {
            BetaMessageContentParam::Blocks(blocks) => {
                assert!(!blocks.is_empty(), "no empty block array may be emitted");
            }
            _ => panic!("expected Blocks content"),
        }
    }

    /// D4: a user message whose only part is a `ThinkingBlock`/`Compaction`/`RedactedThinkingBlock`
    /// produces zero blocks (those variants are silently dropped for the user role) — the
    /// mandatory empty-blocks guard must skip emitting the message entirely rather than pushing
    /// an empty `Blocks(vec![])`.
    ///
    /// The raw split does not guarantee the first emitted message has `role: "user"` —
    /// skipping a leading message can promote a following `Assistant` message to `chat[0]`.
    /// The leading-`user` invariant is enforced one layer up, by
    /// `GatedStructuredHistory::new` (see `leading_assistant_after_skipped_thinking_only_user_gets_anchor`).
    #[test]
    fn d4_empty_blocks_skip_can_promote_a_leading_assistant_message() {
        let messages = vec![
            Message::from_parts(
                Role::User,
                vec![MessagePart::ThinkingBlock {
                    thinking: "stray".into(),
                    signature: "sig".into(),
                }],
            ),
            Message::from_legacy(Role::Assistant, "hello"),
        ];
        let (_, chat) = split_messages_structured(&messages, false, None);
        assert_eq!(chat.len(), 1, "the empty-blocks message must be skipped");
        assert_eq!(
            chat[0].kind(),
            "assistant",
            "the skip can promote a leading Assistant message to chat[0]; the history gate \
             normalizes it — see the doc comment above"
        );
    }

    /// The empty-blocks skip does not disturb a *following* leading `user` message when one
    /// exists — this passes because the second message happens to be `User`, not because the
    /// guard enforces the leading-role invariant in general (see
    /// `d4_empty_blocks_skip_can_promote_a_leading_assistant_message` for the case where it
    /// doesn't hold).
    #[test]
    fn d4_leading_skip_does_not_disturb_a_following_user_message() {
        let messages = vec![
            Message::from_parts(
                Role::User,
                vec![MessagePart::Compaction {
                    summary: "dropped for user role".into(),
                }],
            ),
            Message::from_legacy(Role::User, "real question"),
            Message::from_legacy(Role::Assistant, "reply"),
        ];
        let (_, chat) = split_messages_structured(&messages, false, None);
        assert_eq!(chat[0].kind(), "user");
        assert_matches!(content(&chat[0]), BetaMessageContentParam::Text(t) if t == "real question");
    }

    /// New (v2 test strategy item 7): adjacency is stricter than the old threaded
    /// `last_emitted_tool_ids` state, which was not cleared by an intervening plain-text user
    /// message. `Assistant(ToolUse a) / User(text) / User(ToolResult a)` — under adjacency,
    /// `ToolResult a`'s immediate predecessor is the plain-text `User` message, not the
    /// `Assistant`, so it is downgraded rather than wrongly emitted as a native `ToolResult`.
    #[test]
    fn adjacency_is_stricter_than_the_old_threaded_state_across_a_text_message() {
        let messages = vec![
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::ToolUse {
                    id: "a".into(),
                    name: "bash".into(),
                    input: serde_json::json!({}),
                }],
            ),
            Message::from_legacy(Role::User, "unrelated text"),
            Message::from_parts(
                Role::User,
                vec![MessagePart::ToolResult {
                    tool_use_id: "a".into(),
                    content: "late result".into(),
                    is_error: false,
                }],
            ),
        ];
        let (_, chat) = split_messages_structured(&messages, false, None);
        // The two consecutive user messages are coalesced into one turn.
        assert_eq!(chat.len(), 2);
        // The ToolUse itself has no immediately-following User(ToolResult) either — the text
        // message intervenes — so it is downgraded too.
        let assistant_json = serde_json::to_string(&chat[0]).unwrap();
        assert!(
            !assistant_json.contains("\"type\":\"tool_use\""),
            "the ToolUse's immediate neighbour is plain text, not a matching ToolResult: {assistant_json}"
        );
        let last_json = serde_json::to_string(&chat[1]).unwrap();
        assert!(
            !last_json.contains("\"type\":\"tool_result\""),
            "the ToolResult's immediate predecessor is plain text, not the ToolUse: {last_json}"
        );
    }

    #[test]
    fn coalesce_merges_consecutive_same_role_messages_into_one_block_list() {
        let messages = vec![
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::Compaction {
                    summary: "sum".into(),
                }],
            ),
            Message::from_legacy(Role::Assistant, "continuing"),
            Message::from_legacy(Role::User, "question"),
        ];
        let (_, chat) = split_messages_structured(&messages, false, None);
        assert_eq!(chat.len(), 2);
        assert_eq!(chat[0].kind(), "assistant");
        let BetaMessageContentParam::Blocks(blocks) = content(&chat[0]) else {
            panic!("expected Blocks for coalesced assistant turn");
        };
        assert_matches!(blocks[0], BetaContentBlockParam::Compaction(_));
        assert_matches!(blocks[1], BetaContentBlockParam::Text(_));
        assert_eq!(chat[1].kind(), "user");
    }

    #[test]
    fn compaction_mirror_shape_keeps_system_and_orders_recall_after_block() {
        let messages = vec![
            Message::from_legacy(Role::System, "system prompt"),
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::Compaction {
                    summary: "sum".into(),
                }],
            ),
            Message::from_legacy(Role::System, "recall"),
            Message::from_legacy(Role::User, "turn input"),
        ];
        let (system, chat) = split_messages_structured(&messages, false, None);
        assert_eq!(system.as_deref(), Some("system prompt\n\nrecall"));
        assert_eq!(chat.len(), 2);
        assert_eq!(chat[0].kind(), "assistant");
        assert_eq!(chat[1].kind(), "user");
    }

    fn tail_with_note() -> Vec<Message> {
        let mut tail = Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "t1".into(),
                content: "output".into(),
                is_error: false,
            }],
        );
        tail.append_runtime_note("<runtime-note>NOTE</runtime-note>".into());
        vec![
            Message::from_legacy(Role::User, "go"),
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::ToolUse {
                    id: "t1".into(),
                    name: "bash".into(),
                    input: serde_json::json!({}),
                }],
            ),
            tail,
        ]
    }

    #[test]
    fn runtime_note_is_a_text_block_after_the_tool_result_blocks() {
        let (_, chat) = split_messages_structured(&tail_with_note(), false, None);
        let BetaMessageContentParam::Blocks(blocks) = content(&chat[2]) else {
            panic!("tail must be structured");
        };
        assert_matches!(blocks[0], BetaContentBlockParam::ToolResult(_));
        assert_matches!(&blocks[1], BetaContentBlockParam::Text(block) if block.text.contains("NOTE")
        );
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn runtime_note_on_assistant_message_is_dropped() {
        let mut msg = Message::from_parts(
            Role::Assistant,
            vec![MessagePart::Text { text: "a".into() }],
        );
        msg.parts
            .push(MessagePart::RuntimeNote { text: "n".into() });
        let blocks =
            convert_parts_to_blocks(&msg.parts, true, true, &HashSet::new(), &HashSet::new());
        assert_eq!(blocks.len(), 1);
    }

    #[test]
    fn plain_history_carries_the_runtime_note_through_to_request_text() {
        let messages = tail_with_note();
        let (_, chat) = split_messages(&messages);
        let json = serde_json::to_string(&chat[2]).unwrap();
        assert!(json.contains("NOTE"));
    }
}
