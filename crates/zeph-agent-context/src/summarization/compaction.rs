// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! LLM-based context compaction engine.
//!
//! Provides [`compact_context`] — the core summarization pass that drains the oldest
//! messages, invokes the LLM via [`zeph_context::summarization`] helpers, and
//! re-inserts a summary message. Focus-pinned and active-subgoal messages survive
//! compaction without being sent to the LLM.
//!
//! The caller (scheduling module) is responsible for deciding *when* to compact.
//! This module handles: archive → partition → summarize → probe → drain → reinsert → persist.

use std::collections::BTreeSet;
use std::sync::Arc;

use zeph_common::ContextFidelity;
use zeph_context::slot::cap_summary;
use zeph_context::typed_page::{
    BatchAssertions, CompactedPageRecord, PageOrigin, PageType, TypedPage, TypedPagesState,
    classify_with_role, detect_schema_hint,
};
use zeph_llm::provider::{Message, MessageMetadata, MessagePart, Role, context_floor};

use crate::compaction::SubgoalState;
use crate::error::ContextError;
use crate::state::{CompactionOutcome, ContextSummarizationView, ProbeOutcome};

/// Compact the context window using LLM summarization.
///
/// Pipeline:
/// 1. Apply pending deferred summaries (`CRIT-01`).
/// 2. Partition `messages[1..compact_end]` into pinned, active-subgoal, and to-compact.
/// 3. Call `summ.archive` to save tool output bodies before summarization (Memex #2432).
/// 4. Invoke the LLM via `summarize_messages`.
/// 5. Call `summ.probe` to validate the summary quality; abort on `HardFail`.
/// 6. Finalize: drain the range, reinsert summary + protected messages.
/// 7. Call `summ.persistence` to persist the result; bubble the Qdrant future.
///
/// Returns [`CompactionOutcome`]`::NoChange` when there is nothing to compact.
///
/// # Errors
///
/// Returns [`ContextError`] if LLM summarization fails.
#[tracing::instrument(name = "agent_context.compaction.compact_context", skip_all, err)]
#[expect(
    clippy::too_many_lines,
    reason = "compact_context keeps ordered steps together because they share state and control flow"
)]
pub(crate) async fn compact_context(
    summ: &mut ContextSummarizationView<'_>,
    max_summary_tokens: Option<usize>,
) -> Result<CompactionOutcome, ContextError> {
    use super::deferred::apply_deferred_summaries;

    // CRIT-01: force-apply pending deferred summaries before draining.
    let _ = apply_deferred_summaries(summ);

    let preserve_tail = summ.context_manager.compaction_preserve_tail;

    let floor = context_floor(summ.messages);
    if summ.messages.len() <= preserve_tail + floor {
        return Ok(CompactionOutcome::NoChange);
    }

    let compact_end = {
        let raw = summ.messages.len() - preserve_tail;
        zeph_llm::tool_pairing::pair_safe_cut(summ.messages, raw, floor)
    };

    if compact_end <= floor {
        return Ok(CompactionOutcome::NoChange);
    }

    let (pinned, active_subgoal, mut to_compact) =
        partition_messages_for_compaction(summ, compact_end);

    if to_compact.is_empty() {
        return Ok(CompactionOutcome::NoChange);
    }

    // Step 2.5: classify to_compact messages into TypedPages.
    let typed_pages_state = summ.typed_pages.clone();
    let (typed_pages_vec, batch_assertions) = if let Some(ref state) = typed_pages_state {
        let _span = tracing::info_span!(
            "context.typed_page.classify_batch",
            message_count = to_compact.len()
        )
        .entered();
        classify_to_compact_batch(&to_compact, state)
    } else {
        (Vec::new(), BatchAssertions::default())
    };

    // Step 3: archive tool outputs before summarization (Memex #2432).
    // Extract the archive pointer before .await so no &summ crosses the await boundary.
    // References are appended as a postfix AFTER the LLM call so the LLM never sees them.
    let archived_refs: Vec<String> = if let Some(archive) = summ.archive.as_ref() {
        archive.archive(&to_compact).await
    } else {
        Vec::new()
    };

    // Step 3.5: in active enforcement mode, pointer-replace SystemContext pages.
    let is_active = typed_pages_state.as_ref().is_some_and(|s| s.is_active);
    if is_active {
        let span = tracing::info_span!(
            "context.typed_page.pointer_replace",
            replaced_count = tracing::field::Empty
        )
        .entered();
        pointer_replace_system_pages(&mut to_compact, &typed_pages_vec, &span);
    }

    // Step 4: LLM summarization.
    // In active mode, if every message in to_compact was pointer-replaced (all-SystemContext
    // batch), skip the LLM call: the stubs carry no semantic content the LLM can summarize,
    // and sending only `[system-ptr:…]` lines would produce a meaningless injected summary.
    let all_stubs = is_active
        && !typed_pages_vec.is_empty()
        && typed_pages_vec
            .iter()
            .all(|p| p.page_type == PageType::SystemContext);

    // Extract deps and guidelines from summ synchronously before .await so no reference to
    // summ (which contains !Sync fields) is held across the await boundary.
    let summary = if all_stubs {
        let n = typed_pages_vec.len();
        tracing::debug!(
            n,
            "all-SystemContext batch in active mode — skipping LLM, using synthetic summary"
        );
        format!("[system context — {n} blocks pointer-replaced]")
    } else {
        let deps = summ.summarization_deps.clone();
        let guidelines = summ
            .compression_guidelines
            .as_deref()
            .unwrap_or("")
            .to_owned();
        summarize_messages(deps, &to_compact, guidelines, max_summary_tokens).await?
    };

    // Step 5: probe validation (optional).
    if let Some(probe) = summ.probe.as_mut() {
        let outcome = probe.validate(&to_compact, &summary).await;
        if outcome == ProbeOutcome::HardFail {
            return Ok(CompactionOutcome::ProbeRejected);
        }
    }

    // Step 5.5: batch assertions (observational, never blocks compaction).
    if !typed_pages_vec.is_empty() {
        let span = tracing::info_span!(
            "context.typed_page.batch_assertions",
            tool_names_checked = batch_assertions.tool_names_in_batch.len(),
            violations = tracing::field::Empty
        )
        .entered();
        let violations = batch_assertions.check(&summary);
        if !violations.is_empty() {
            tracing::warn!(
                violation_count = violations.len(),
                ?violations,
                "typed-page batch assertions failed (observational, compaction proceeds)"
            );
            span.record("violations", violations.len());
        }
    }

    let compacted_count = to_compact.len();
    // Issue #6558 follow-up: the compacted-away messages may include untrusted tool-result
    // batches tagged by `Agent::process_tool_result_batch` (`MessageMetadata::trust_level`).
    // Carry their worst-case tier onto the synthetic summary message so `Agent::
    // context_max_trust_level` does not lose the write-time memory-consent gate's context
    // tag just because the untrusted content was condensed rather than removed outright —
    // an LLM summary can still carry forward injected instructions from the source content.
    let compacted_trust_level: Option<u8> = to_compact
        .iter()
        .filter_map(|m| m.metadata.trust_level)
        .max();

    // Build archive postfix (injected after LLM summary to protect [archived:UUID] markers).
    let archive_postfix = if archived_refs.is_empty() {
        String::new()
    } else {
        let refs = archived_refs.join("\n");
        format!("\n\n[archived tool outputs — retrievable via read_overflow]\n{refs}")
    };

    let summary_content = format!(
        "[conversation summary — {compacted_count} messages compacted]\n{summary}{archive_postfix}"
    );

    // Step 6: finalize — drain + reinsert.
    // CONTRACT (S3): `finalize_compacted_messages` MUST update `*summ.cached_prompt_tokens`
    // before returning. Callers that read cached_prompt_tokens for delta computation
    // (e.g. `do_hard_compaction`'s freed-tokens calculation) rely on this update.
    finalize_compacted_messages(
        summ,
        compact_end,
        pinned,
        active_subgoal,
        summary_content.clone(),
        compacted_count,
        &summary,
        compacted_trust_level,
    );

    // Step 7: persistence (optional).
    // Extract pointer before .await so no &summ crosses the await boundary.
    let (persist_failed, qdrant_future) = if let Some(persistence) = summ.persistence.as_ref() {
        persistence
            .after_compaction(
                compacted_count,
                &summary_content,
                &summary,
                compacted_trust_level,
            )
            .await
    } else {
        (false, None)
    };

    // Step 7.5: emit audit records for classified pages (non-blocking).
    if !typed_pages_vec.is_empty()
        && let Some(state) = typed_pages_state.as_ref()
        && let Some(ref sink) = state.audit_sink
    {
        let span = tracing::info_span!(
            "context.typed_page.audit_emit",
            records_sent = tracing::field::Empty,
            dropped = tracing::field::Empty
        )
        .entered();
        let dropped_before = sink.dropped_count();
        emit_audit_records(sink, &typed_pages_vec, &summary);
        let dropped_after = sink.dropped_count();
        span.record("records_sent", typed_pages_vec.len());
        span.record("dropped", dropped_after.saturating_sub(dropped_before));
    }

    if persist_failed {
        Ok(CompactionOutcome::CompactedWithPersistError {
            qdrant_future,
            compacted_count,
        })
    } else {
        Ok(CompactionOutcome::Compacted {
            qdrant_future,
            compacted_count,
        })
    }
}

// ── Private helpers ───────────────────────────────────────────────────────────

/// Partition `messages[1..compact_end]` into pinned, active-subgoal, and to-compact slices.
fn partition_messages_for_compaction(
    summ: &ContextSummarizationView<'_>,
    compact_end: usize,
) -> (Vec<Message>, Vec<Message>, Vec<Message>) {
    let floor = context_floor(summ.messages);
    let drained = || summ.messages.iter().take(compact_end).skip(floor);
    let pinned: Vec<Message> = drained()
        .filter(|m| m.metadata.focus_pinned)
        .cloned()
        .collect();

    let is_subgoal = summ
        .context_manager
        .compression
        .pruning_strategy
        .is_subgoal();

    let is_compactable = |m: &Message| {
        // INV-02: never include Placeholder messages in LLM summarizer input.
        !m.metadata.focus_pinned && m.metadata.fidelity_tag != Some(ContextFidelity::Placeholder)
    };

    if !is_subgoal {
        let to_compact = drained().filter(|m| is_compactable(m)).cloned().collect();
        return (pinned, vec![], to_compact);
    }

    let preserved = subgoal_preserved_indices(summ, compact_end);
    let active_subgoal = preserved
        .iter()
        .filter_map(|&i| summ.messages.get(i).cloned())
        .collect();
    let to_compact = summ
        .messages
        .iter()
        .enumerate()
        .take(compact_end)
        .skip(floor)
        .filter(|(i, _)| !preserved.contains(i))
        .map(|(_, m)| m)
        .filter(|m| is_compactable(m))
        .cloned()
        .collect();

    (pinned, active_subgoal, to_compact)
}

/// Indices in `[1, compact_end)` of non-pinned `Active`-subgoal messages, closed over tool pairs.
///
/// A subgoal span can start on a `ToolResult` whose `ToolUse` belongs to a `Completed` span (or
/// end on a `ToolUse` whose result belongs to the next one). Preserving only one half would
/// re-insert an orphan after the drain, so the partner is pulled into the preserved set.
fn subgoal_preserved_indices(
    summ: &ContextSummarizationView<'_>,
    compact_end: usize,
) -> BTreeSet<usize> {
    let messages: &[Message] = summ.messages;
    let mut preserved: BTreeSet<usize> = messages
        .iter()
        .enumerate()
        .take(compact_end)
        .skip(context_floor(messages))
        .filter(|(_, m)| {
            !m.metadata.focus_pinned
                && matches!(
                    summ.subgoal_registry.subgoal_state(m),
                    Some(SubgoalState::Active)
                )
        })
        .map(|(i, _)| i)
        .collect();

    loop {
        let partners: Vec<usize> = preserved
            .iter()
            .filter_map(|&i| tool_pair_partner(messages, i, compact_end))
            .filter(|&p| {
                messages.get(p).is_some_and(|m| !m.metadata.focus_pinned) && !preserved.contains(&p)
            })
            .collect();
        if partners.is_empty() {
            return preserved;
        }
        tracing::debug!(
            added = partners.len(),
            "subgoal reinsertion pulled tool-pair partners into the preserved set"
        );
        preserved.extend(partners);
    }
}

/// Index of the message paired with `messages[i]` through a `ToolUse`/`ToolResult` hand-off,
/// skipping `System` messages and staying inside `[1, compact_end)`.
fn tool_pair_partner(messages: &[Message], i: usize, compact_end: usize) -> Option<usize> {
    let msg = messages.get(i)?;
    let carries = |m: &Message, want_result: bool| {
        m.parts.iter().any(|p| match p {
            MessagePart::ToolResult { .. } => want_result,
            MessagePart::ToolUse { .. } => !want_result,
            _ => false,
        })
    };
    match msg.role {
        Role::User if carries(msg, true) => {
            let (p, prev) = messages
                .iter()
                .enumerate()
                .take(i)
                .skip(1)
                .rev()
                .find(|(_, m)| m.role != Role::System)?;
            (prev.role == Role::Assistant && carries(prev, false)).then_some(p)
        }
        Role::Assistant if carries(msg, false) => {
            let (n, next) = messages
                .iter()
                .enumerate()
                .take(compact_end)
                .skip(i + 1)
                .find(|(_, m)| m.role != Role::System)?;
            (next.role == Role::User && carries(next, true)).then_some(n)
        }
        _ => None,
    }
}

/// Drain the compaction range and reinsert the summary plus protected messages.
///
/// Updates `*summ.cached_prompt_tokens` before returning (CONTRACT S3).
#[expect(
    clippy::too_many_arguments,
    reason = "finalize_compacted_messages This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type"
)]
fn finalize_compacted_messages(
    summ: &mut ContextSummarizationView<'_>,
    compact_end: usize,
    pinned: Vec<Message>,
    active_subgoal: Vec<Message>,
    summary_content: String,
    compacted_count: usize,
    summary: &str,
    compacted_trust_level: Option<u8>,
) {
    let floor = context_floor(summ.messages);
    summ.messages.drain(floor..compact_end);

    summ.messages.insert(
        floor,
        Message {
            role: Role::System,
            content: summary_content,
            parts: vec![],
            metadata: MessageMetadata {
                // Issue #6558 follow-up: propagate the compacted-away messages' worst-case
                // trust tier onto the summary so the memory-consent gate's context scan does
                // not lose it (see the call site's comment in `compact_context`).
                trust_level: compacted_trust_level,
                ..MessageMetadata::agent_only()
            },
        },
    );

    let pinned_count = pinned.len();
    for (i, pinned_msg) in pinned.into_iter().enumerate() {
        summ.messages.insert(floor + 1 + i, pinned_msg);
    }

    for (i, active_msg) in active_subgoal.into_iter().enumerate() {
        summ.messages
            .insert(floor + 1 + pinned_count + i, active_msg);
    }

    // Everything after the summary now sits behind a rewritten prefix.
    zeph_llm::provider::strip_thinking_after_edit(summ.messages, floor, summ.thinking_binding);

    // Rebuild subgoal index map after index invalidation from drain + reinsert.
    if summ
        .context_manager
        .compression
        .pruning_strategy
        .is_subgoal()
    {
        summ.subgoal_registry.prune(summ.messages);
    }

    tracing::info!(
        compacted_count,
        summary_tokens = summ.token_counter.count_tokens(summary),
        "compacted context"
    );

    // CONTRACT (S3): update cached token count after mutation so callers computing
    // freed-token deltas see the correct post-compaction value.
    *summ.cached_prompt_tokens = summ
        .messages
        .iter()
        .map(|m| summ.token_counter.count_message_tokens(m) as u64)
        .sum();
}

/// Invoke the LLM summarization path via `SummarizationDeps`.
///
/// Takes `deps` and `guidelines` by value (already extracted from `summ` by the caller)
/// so no reference to `ContextSummarizationView` (which contains `!Sync` fields) is held
/// across the `.await` boundary.
#[tracing::instrument(name = "agent_context.compaction.summarize_messages", skip_all, err)]
async fn summarize_messages(
    deps: zeph_context::summarization::SummarizationDeps,
    messages: &[Message],
    guidelines: String,
    max_summary_tokens: Option<usize>,
) -> Result<String, ContextError> {
    let cap = max_summary_tokens.unwrap_or(16_000).saturating_mul(4);

    let raw = zeph_context::summarization::summarize_with_llm(&deps, messages, &guidelines)
        .await
        .map_err(|e| ContextError::Memory(zeph_memory::MemoryError::Llm(e)))?;

    Ok(cap_summary(raw, cap))
}

// ── Typed-page helpers ────────────────────────────────────────────────────────

/// Classify all messages in `to_compact` and build `BatchAssertions`.
///
/// Returns `(Vec<TypedPage>, BatchAssertions)`. Index `i` in the returned vec
/// corresponds to `to_compact[i]`.
fn classify_to_compact_batch(
    to_compact: &[Message],
    _state: &TypedPagesState,
) -> (Vec<TypedPage>, BatchAssertions) {
    let mut pages = Vec::with_capacity(to_compact.len());
    let mut tool_names: Vec<String> = Vec::new();
    let mut excerpt_labels: Vec<String> = Vec::new();
    let mut has_memory_excerpt = false;

    for (i, msg) in to_compact.iter().enumerate() {
        let is_system = matches!(msg.role, Role::System);
        let body = msg.content.as_str();
        let page_type = classify_with_role(body, is_system);

        let origin = derive_origin(msg, i, page_type);
        let schema_hint = if page_type == PageType::ToolOutput {
            Some(detect_schema_hint(body, false))
        } else {
            None
        };
        let tokens = u32::try_from((body.len() / 4).min(u32::MAX as usize)).unwrap_or(u32::MAX);

        // Collect batch assertion inputs.
        match page_type {
            PageType::ToolOutput => {
                if let PageOrigin::ToolPair { ref tool_name } = origin
                    && !tool_name.is_empty()
                {
                    tool_names.push(tool_name.clone());
                }
            }
            PageType::MemoryExcerpt => {
                has_memory_excerpt = true;
                if let PageOrigin::Excerpt { ref source_label } = origin
                    && !source_label.is_empty()
                {
                    excerpt_labels.push(source_label.clone());
                }
            }
            _ => {}
        }

        pages.push(TypedPage::new(
            page_type,
            origin,
            tokens,
            Arc::from(body),
            schema_hint,
        ));
    }

    let assertions = BatchAssertions {
        tool_names_in_batch: tool_names,
        has_memory_excerpt,
        excerpt_labels,
    };
    (pages, assertions)
}

/// Derive [`PageOrigin`] for a message given its pre-computed [`PageType`].
///
/// For `ToolOutput`, prefers `MessagePart::ToolOutput.tool_name` (authoritative)
/// over content-prefix heuristics.
fn derive_origin(msg: &Message, index: usize, page_type: PageType) -> PageOrigin {
    match page_type {
        PageType::ToolOutput => {
            // Authoritative: structured part carries the tool name.
            let tool_name = extract_tool_name_from_parts(&msg.parts)
                // Heuristic fallback: content prefix.
                .or_else(|| extract_tool_name_from_content(&msg.content))
                .unwrap_or_default();
            PageOrigin::ToolPair { tool_name }
        }
        PageType::MemoryExcerpt => {
            let source_label = extract_source_label_from_content(&msg.content);
            PageOrigin::Excerpt { source_label }
        }
        PageType::SystemContext => {
            let key = extract_system_key_from_content(&msg.content)
                .unwrap_or_else(|| format!("msg_{index}"));
            PageOrigin::System { key }
        }
        _ => PageOrigin::Turn {
            message_id: index.to_string(),
        },
    }
}

/// Extract tool name from `MessagePart::ToolOutput` (primary, authoritative).
fn extract_tool_name_from_parts(parts: &[MessagePart]) -> Option<String> {
    for part in parts {
        match part {
            MessagePart::ToolOutput { tool_name, .. } => {
                return Some(tool_name.to_string());
            }
            MessagePart::ToolUse { name, .. } => {
                return Some(name.clone());
            }
            _ => {}
        }
    }
    None
}

/// Extract tool name from content prefix (heuristic fallback).
///
/// Recognises `[tool:name]` and `[tool_output] <name>` patterns.
/// Returns `None` if content does not match or first word looks like metadata
/// (e.g. `exit_code`, `exit_status`, `status`).
fn extract_tool_name_from_content(content: &str) -> Option<String> {
    // Avoid misclassifying raw output fields as tool names.
    const METADATA_WORDS: &[&str] = &["exit_code", "exit_status", "exit:", "status:", "rc:"];

    let trimmed = content.trim_start();
    if let Some(rest) = trimmed.strip_prefix("[tool:")
        && let Some((name, _)) = rest.split_once(']')
    {
        return Some(name.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("[tool_output] ") {
        let first_word = rest.split_whitespace().next().unwrap_or("");
        let looks_like_metadata = METADATA_WORDS
            .iter()
            .any(|m| first_word == *m || first_word.starts_with(m.trim_end_matches(':')));
        if !first_word.is_empty() && !looks_like_metadata {
            return Some(first_word.to_string());
        }
    }
    None
}

/// Extract source label from memory-excerpt content prefix.
fn extract_source_label_from_content(content: &str) -> String {
    let trimmed = content.trim_start();
    if trimmed.starts_with("[cross-session context]") {
        return "cross_session".into();
    }
    if trimmed.starts_with("[semantic recall]") {
        return "semantic_recall".into();
    }
    if trimmed.starts_with("[known facts]") {
        return "graph_facts".into();
    }
    if trimmed.starts_with("[conversation summaries]") {
        return "summaries".into();
    }
    if trimmed.starts_with("[past corrections]") {
        return "corrections".into();
    }
    if trimmed.starts_with("## Relevant documents") {
        return "document_rag".into();
    }
    "unknown".into()
}

/// Extract a logical key from a system-context content prefix.
fn extract_system_key_from_content(content: &str) -> Option<String> {
    const KNOWN: &[(&str, &str)] = &[
        ("[Persona context]", "persona"),
        ("[Past experience]", "past_experience"),
        ("[Memory summary]", "memory_summary"),
        ("[system", "system"),
        ("[skill", "skill"),
        ("[persona", "persona"),
        ("[digest", "digest"),
        ("[compression", "compression"),
    ];
    let trimmed = content.trim_start();
    for (prefix, key) in KNOWN {
        if trimmed.starts_with(prefix) {
            return Some((*key).to_string());
        }
    }
    None
}

/// In `active` enforcement mode, replace `SystemContext` pages in `to_compact` with pointer stubs.
///
/// The original message content is replaced with `[system-ptr:{page_id}]` so the LLM never
/// paraphrases system instructions.
fn pointer_replace_system_pages(
    to_compact: &mut [Message],
    typed_pages: &[TypedPage],
    span: &tracing::span::EnteredSpan,
) {
    use zeph_context::typed_page::SYSTEM_POINTER_PREFIX;

    let mut replaced = 0usize;
    for (msg, page) in to_compact.iter_mut().zip(typed_pages.iter()) {
        if page.page_type == PageType::SystemContext {
            msg.content = format!("{SYSTEM_POINTER_PREFIX}{}]", page.page_id.0);
            replaced += 1;
        }
    }
    span.record("replaced_count", replaced);
    if replaced > 0 {
        tracing::debug!(
            replaced,
            "pointer-replaced SystemContext pages before LLM compaction"
        );
    }
}

/// Emit audit records for all classified pages to the sink (non-blocking `try_send`).
fn emit_audit_records(
    sink: &zeph_context::typed_page::CompactionAuditSink,
    typed_pages: &[TypedPage],
    summary: &str,
) {
    let ts = chrono::Utc::now().to_rfc3339();
    let turn_id = "batch".to_string();
    let compacted_tokens =
        u32::try_from((summary.len() / 4).min(u32::MAX as usize)).unwrap_or(u32::MAX);

    for page in typed_pages {
        let record = CompactedPageRecord {
            ts: ts.clone(),
            turn_id: turn_id.clone(),
            page_id: page.page_id.0.clone(),
            page_type: page.page_type,
            origin: page.origin.clone(),
            original_tokens: page.tokens,
            compacted_tokens,
            fidelity_level: "batch_summary_v1".to_string(),
            invariant_version: 1,
            provider_name: "batch".to_string(),
            violations: vec![],
            classification_fallback: matches!(page.page_type, PageType::ConversationTurn)
                && !page.body.starts_with('['),
        };
        sink.send(record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeph_common::ContextFidelity;
    use zeph_llm::provider::{Message, MessageMetadata, MessagePart, Role};

    fn make_msg(role: Role, content: &str) -> Message {
        Message {
            role,
            content: content.into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }
    }

    fn make_tool_use_msg() -> Message {
        Message {
            role: Role::Assistant,
            content: String::new(),
            parts: vec![MessagePart::ToolUse {
                id: "t1".into(),
                name: "shell".into(),
                input: serde_json::json!({}),
            }],
            metadata: MessageMetadata::default(),
        }
    }

    #[test]
    fn pair_safe_cut_skips_tool_use() {
        let messages = vec![
            make_msg(Role::System, "system"),
            make_msg(Role::User, "hello"),
            make_tool_use_msg(),
        ];
        // raw = 3 would split at the ToolUse message — must walk back to 2.
        let adjusted = zeph_llm::tool_pairing::pair_safe_cut(&messages, 3, 1);
        assert_eq!(adjusted, 2);
    }

    #[test]
    fn pair_safe_cut_no_change_when_not_tool_use() {
        let messages = vec![
            make_msg(Role::System, "system"),
            make_msg(Role::User, "hello"),
            make_msg(Role::Assistant, "world"),
        ];
        let adjusted = zeph_llm::tool_pairing::pair_safe_cut(&messages, 3, 1);
        assert_eq!(adjusted, 3);
    }

    #[test]
    fn pair_safe_cut_stops_at_floor() {
        let mut messages = vec![make_msg(Role::System, "system")];
        // Fill with tool-use messages so the loop must stop.
        for _ in 0..5 {
            messages.push(make_tool_use_msg());
        }
        let adjusted = zeph_llm::tool_pairing::pair_safe_cut(&messages, 6, 1);
        assert_eq!(adjusted, 1);
    }

    // AC-06: Placeholder messages must never appear in compact input (INV-02).
    #[test]
    fn placeholder_messages_excluded_from_to_compact() {
        fn make_placeholder(role: Role, content: &str) -> Message {
            let mut m = make_msg(role, content);
            m.metadata.fidelity_tag = Some(ContextFidelity::Placeholder);
            m
        }

        let messages = [
            make_msg(Role::System, "system"),
            make_msg(Role::User, "real user msg"),
            make_placeholder(Role::Assistant, "[placeholder: role=assistant, ...]"),
            make_msg(Role::User, "another real msg"),
            make_placeholder(Role::Assistant, "[placeholder: role=assistant, ...]"),
        ];

        // Filter manually as partition_messages_for_compaction would.
        let to_compact: Vec<&Message> = messages[1..messages.len()]
            .iter()
            .filter(|m| {
                !m.metadata.focus_pinned
                    && m.metadata.fidelity_tag != Some(ContextFidelity::Placeholder)
            })
            .collect();

        for msg in &to_compact {
            assert_ne!(
                msg.metadata.fidelity_tag,
                Some(ContextFidelity::Placeholder),
                "Placeholder message must not appear in compaction input"
            );
        }
        assert_eq!(
            to_compact.len(),
            2,
            "only 2 non-placeholder messages should remain"
        );
    }

    /// Issue #6558 follow-up: compaction must not silently drop the write-time
    /// memory-consent gate's context tag (`MessageMetadata::trust_level`) when it condenses
    /// an untrusted tool-result batch into a synthetic summary message.
    mod trust_level_propagation_tests {
        use std::assert_matches;
        use std::time::Duration;

        use tokio_util::sync::CancellationToken;
        use zeph_common::task_supervisor::{BlockingHandle, TaskSupervisor};
        use zeph_context::manager::ContextManager;
        use zeph_context::summarization::{MessageTokenCounter, SummarizationDeps};
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;
        use zeph_memory::TokenCounter;

        use super::*;
        use crate::compaction::{SubgoalExtractionResult, SubgoalRegistry};
        use crate::memory_backend::TokenCounterAdapter;

        fn make_counter() -> Arc<TokenCounter> {
            Arc::new(TokenCounter::default())
        }

        /// Owns every field `ContextSummarizationView` borrows — mirrors
        /// `service.rs`'s `prune_token_bookkeeping_tests::Fixture`.
        struct Fixture {
            messages: Vec<Message>,
            deferred_db_hide_ids: Vec<i64>,
            deferred_db_summaries: Vec<String>,
            deferred_db_trust_levels: Vec<Option<u8>>,
            cached_prompt_tokens: u64,
            context_manager: ContextManager,
            subgoal_registry: SubgoalRegistry,
            pending_task_goal: Option<BlockingHandle<Option<String>>>,
            pending_subgoal: Option<BlockingHandle<Option<SubgoalExtractionResult>>>,
            current_task_goal: Option<String>,
            task_goal_user_msg_hash: Option<u64>,
            subgoal_user_msg_hash: Option<u64>,
            token_counter: Arc<TokenCounter>,
            task_supervisor: Arc<TaskSupervisor>,
            provider_responses: Vec<String>,
        }

        impl Fixture {
            fn new(messages: Vec<Message>) -> Self {
                Self {
                    messages,
                    deferred_db_hide_ids: Vec::new(),
                    deferred_db_summaries: Vec::new(),
                    deferred_db_trust_levels: Vec::new(),
                    cached_prompt_tokens: 0,
                    context_manager: ContextManager::new(),
                    subgoal_registry: SubgoalRegistry::default(),
                    pending_task_goal: None,
                    pending_subgoal: None,
                    current_task_goal: None,
                    task_goal_user_msg_hash: None,
                    subgoal_user_msg_hash: None,
                    token_counter: make_counter(),
                    task_supervisor: Arc::new(TaskSupervisor::new(CancellationToken::new())),
                    provider_responses: vec!["summary of compacted content".to_owned()],
                }
            }

            fn view(&mut self) -> ContextSummarizationView<'_> {
                let token_counter_adapter: Arc<dyn MessageTokenCounter> =
                    Arc::new(TokenCounterAdapter::new(Arc::clone(&self.token_counter)));
                ContextSummarizationView {
                    messages: &mut self.messages,
                    deferred_db_hide_ids: &mut self.deferred_db_hide_ids,
                    deferred_db_summaries: &mut self.deferred_db_summaries,
                    deferred_db_trust_levels: &mut self.deferred_db_trust_levels,
                    cached_prompt_tokens: &mut self.cached_prompt_tokens,
                    context_manager: &mut self.context_manager,
                    server_compaction_active: false,
                    token_counter: Arc::clone(&self.token_counter),
                    summarization_deps: SummarizationDeps {
                        provider: AnyProvider::Mock(MockProvider::with_responses(
                            self.provider_responses.clone(),
                        )),
                        llm_timeout: Duration::from_secs(30),
                        token_counter: token_counter_adapter,
                        structured_summaries: false,
                        on_anchored_summary: None,
                        on_usage: None,
                    },
                    task_supervisor: Arc::clone(&self.task_supervisor),
                    memory: None,
                    conversation_id: None,
                    tool_call_cutoff: 100,
                    subgoal_registry: &mut self.subgoal_registry,
                    pending_task_goal: &mut self.pending_task_goal,
                    pending_subgoal: &mut self.pending_subgoal,
                    current_task_goal: &mut self.current_task_goal,
                    task_goal_user_msg_hash: &mut self.task_goal_user_msg_hash,
                    subgoal_user_msg_hash: &mut self.subgoal_user_msg_hash,
                    status_tx: None,
                    scrub: |s| std::borrow::Cow::Borrowed(s),
                    compression_guidelines: None,
                    probe: None,
                    archive: None,
                    persistence: None,
                    metrics: None,
                    typed_pages: None,
                    fidelity_config: None,
                    fidelity_semantic_provider: None,
                    fidelity_compress_provider: None,
                    current_query: String::new(),
                    thinking_binding: zeph_llm::provider::ThinkingBinding::Unbound,
                    soft_tier_gate: crate::state::SoftTierGate::Open,
                }
            }
        }

        fn plain_msg(role: Role, content: &str) -> Message {
            Message {
                role,
                content: content.to_owned(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            }
        }

        fn tagged_msg(content: &str, trust: u8) -> Message {
            let mut m = plain_msg(Role::User, content);
            m.metadata.trust_level = Some(trust);
            m
        }

        #[tokio::test]
        async fn compact_context_propagates_worst_case_trust_level_onto_summary() {
            let preserve_tail = ContextManager::new().compaction_preserve_tail;
            let mut messages = vec![plain_msg(Role::System, "system")];
            // ExternalUntrusted (2) — simulates a web_scrape-derived tool-result batch
            // message tagged by `Agent::process_tool_result_batch` (zeph-core).
            messages.push(tagged_msg("scraped content", 2));
            for i in 0..(preserve_tail + 5) {
                messages.push(plain_msg(Role::User, &format!("filler {i}")));
            }

            let mut fixture = Fixture::new(messages);
            let mut view = fixture.view();

            let outcome = compact_context(&mut view, None).await.unwrap();
            assert_matches!(
                outcome,
                CompactionOutcome::Compacted { .. },
                "expected compaction to run: {outcome:?}"
            );

            assert_eq!(
                view.messages[1].metadata.trust_level,
                Some(2),
                "summary message must carry forward the worst-case trust tier of the \
                 messages it replaced, not silently drop it"
            );
        }

        #[tokio::test]
        async fn compact_context_summary_untagged_when_no_compacted_message_was_tagged() {
            let preserve_tail = ContextManager::new().compaction_preserve_tail;
            let mut messages = vec![plain_msg(Role::System, "system")];
            messages.push(plain_msg(Role::User, "trusted content"));
            for i in 0..(preserve_tail + 5) {
                messages.push(plain_msg(Role::User, &format!("filler {i}")));
            }

            let mut fixture = Fixture::new(messages);
            let mut view = fixture.view();

            let outcome = compact_context(&mut view, None).await.unwrap();
            assert_matches!(outcome, CompactionOutcome::Compacted { .. });

            assert_eq!(
                view.messages[1].metadata.trust_level, None,
                "compacting only trusted messages must not spuriously tag the summary"
            );
        }

        fn compaction_block() -> Message {
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::Compaction {
                    summary: "server summary".to_owned(),
                }],
            )
        }

        #[tokio::test]
        async fn compact_context_never_drains_or_reorders_the_server_compaction_block() {
            let preserve_tail = ContextManager::new().compaction_preserve_tail;
            let mut messages = vec![
                plain_msg(Role::System, "system"),
                compaction_block(),
                plain_msg(Role::User, "turn input"),
            ];
            for i in 0..(preserve_tail + 5) {
                messages.push(plain_msg(Role::User, &format!("filler {i}")));
            }

            let mut fixture = Fixture::new(messages);
            let mut view = fixture.view();

            let outcome = compact_context(&mut view, None).await.unwrap();
            assert_matches!(outcome, CompactionOutcome::Compacted { .. });

            assert_eq!(context_floor(view.messages), 2);
            assert_matches!(
                view.messages[1].parts.first(),
                Some(MessagePart::Compaction { .. })
            );
            assert_eq!(
                view.messages[2].role,
                Role::System,
                "the new summary must land right after the compaction block"
            );
        }

        fn tool_use_msg(id: &str) -> Message {
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::ToolUse {
                    id: id.to_owned().into(),
                    name: "shell".to_owned(),
                    input: serde_json::json!({}),
                }],
            )
        }

        fn tool_result_msg(id: &str) -> Message {
            Message::from_parts(
                Role::User,
                vec![MessagePart::ToolResult {
                    tool_use_id: id.to_owned().into(),
                    content: "ok".to_owned(),
                    is_error: false,
                }],
            )
        }

        fn assert_no_orphans(messages: &[Message]) {
            let mut clone = messages.to_vec();
            let report = zeph_llm::tool_pairing::repair_tool_pairs(
                &mut clone,
                zeph_llm::tool_pairing::OrphanAction::Delete,
            );
            assert_eq!(report.parts_repaired, 0, "compaction left an orphan");
        }

        fn subgoal_fixture(messages: Vec<Message>) -> Fixture {
            let mut fixture = Fixture::new(messages);
            fixture.context_manager.compression.pruning_strategy =
                zeph_config::PruningStrategy::Subgoal;
            fixture
        }

        fn filler_tail(messages: &mut Vec<Message>) {
            let preserve_tail = ContextManager::new().compaction_preserve_tail;
            for i in 0..(preserve_tail + 3) {
                messages.push(plain_msg(Role::User, &format!("filler {i}")));
            }
        }

        fn tag_span(
            fixture: &mut Fixture,
            description: &str,
            range: std::ops::Range<usize>,
        ) -> crate::compaction::SubgoalId {
            let id = fixture.subgoal_registry.push_active(description.to_owned());
            SubgoalRegistry::tag_untagged(&mut fixture.messages, range, id);
            id
        }

        fn carries_tool(m: &Message, id: &str) -> bool {
            m.parts.iter().any(|p| match p {
                MessagePart::ToolUse { id: i, .. }
                | MessagePart::ToolResult { tool_use_id: i, .. } => i == id,
                _ => false,
            })
        }

        #[tokio::test]
        async fn subgoal_compaction_keeps_tool_use_for_active_span_starting_on_tool_result() {
            let mut messages = vec![
                plain_msg(Role::System, "system"),
                plain_msg(Role::User, "question"),
                tool_use_msg("t1"),
                tool_result_msg("t1"),
            ];
            filler_tail(&mut messages);

            let mut fixture = subgoal_fixture(messages);
            tag_span(&mut fixture, "first", 1..3);
            tag_span(&mut fixture, "second", 3..4);

            let mut view = fixture.view();
            let outcome = compact_context(&mut view, None).await.unwrap();
            assert_matches!(outcome, CompactionOutcome::Compacted { .. });

            assert!(
                view.messages.iter().any(|m| m
                    .parts
                    .iter()
                    .any(|p| matches!(p, MessagePart::ToolUse { id, .. } if id == "t1"))),
                "the ToolUse paired with the preserved ToolResult must survive"
            );
            assert_no_orphans(&view.messages[1..]);
        }

        /// History with a deferred t0 pair inserted at `position` among `[q, t1, t1r, t2, t2r]`.
        fn deferred_pair_messages(position: usize) -> Vec<Message> {
            let mut resp0 = tool_result_msg("t0");
            resp0.metadata.deferred_summary = Some("ran t0".to_owned());
            let mut rest = vec![
                plain_msg(Role::User, "question"),
                tool_use_msg("t1"),
                tool_result_msg("t1"),
                tool_use_msg("t2"),
                tool_result_msg("t2"),
            ];
            let tail = rest.split_off(position.min(rest.len()));
            let mut messages = vec![plain_msg(Role::System, "system")];
            messages.append(&mut rest);
            messages.extend([tool_use_msg("t0"), resp0]);
            messages.extend(tail);
            filler_tail(&mut messages);
            messages
        }

        /// The deferred pair is inserted before, inside, or after the Active span tagged on the
        /// t2 pair; span membership must stay exact and the summary must inherit the response's
        /// subgoal.
        fn run_deferred_case(position: usize, pair_in_span: bool) {
            let mut fixture = subgoal_fixture(deferred_pair_messages(position));
            let start_of =
                |msgs: &[Message], id: &str| msgs.iter().position(|m| carries_tool(m, id)).unwrap();
            let t2 = start_of(&fixture.messages, "t2");
            let id = tag_span(&mut fixture, "g", t2..t2 + 2);
            if pair_in_span {
                let t0 = start_of(&fixture.messages, "t0");
                SubgoalRegistry::tag_untagged(&mut fixture.messages, t0..t0 + 2, id);
            }

            let mut view = fixture.view();
            let applied = crate::summarization::deferred::apply_deferred_summaries(&mut view);
            assert_eq!(applied, 1);

            let t2_tags: Vec<bool> = view
                .messages
                .iter()
                .filter(|m| carries_tool(m, "t2"))
                .map(|m| m.metadata.subgoal_id == Some(id))
                .collect();
            assert_eq!(t2_tags, vec![true, true], "span membership drifted");
            let summary = view
                .messages
                .iter()
                .find(|m| m.content.starts_with("[tool summary]"))
                .expect("summary inserted");
            assert_eq!(
                summary.metadata.subgoal_id,
                pair_in_span.then_some(id),
                "summary must copy the response's subgoal"
            );
        }

        #[test]
        fn deferred_summary_before_active_span_keeps_membership() {
            run_deferred_case(0, false);
        }

        #[test]
        fn deferred_summary_inside_active_span_inherits_subgoal() {
            run_deferred_case(3, true);
        }

        #[test]
        fn deferred_summary_after_active_span_keeps_membership() {
            run_deferred_case(5, false);
        }

        #[tokio::test]
        async fn subgoal_compaction_keeps_pairs_atomic_after_deferred_summary_shift() {
            let mut resp0 = tool_result_msg("t0");
            resp0.metadata.deferred_summary = Some("ran t0".to_owned());
            let mut messages = vec![
                plain_msg(Role::System, "system"),
                plain_msg(Role::User, "question"),
                tool_use_msg("t0"),
                resp0,
                tool_use_msg("t1"),
                tool_result_msg("t1"),
            ];
            filler_tail(&mut messages);

            // The deferred-summary insertion `compact_context` applies first shifts every
            // later index; membership must not depend on them.
            let mut fixture = subgoal_fixture(messages);
            tag_span(&mut fixture, "first", 1..5);
            tag_span(&mut fixture, "second", 5..6);

            let mut view = fixture.view();
            let outcome = compact_context(&mut view, None).await.unwrap();
            assert_matches!(outcome, CompactionOutcome::Compacted { .. });

            assert_no_orphans(&view.messages[1..]);
            assert_eq!(
                view.messages
                    .iter()
                    .filter(|m| carries_tool(m, "t1"))
                    .count(),
                2
            );
        }

        #[tokio::test]
        async fn non_monotone_finalize_keeps_membership_and_prunes_dead_subgoals() {
            let mut messages = vec![
                plain_msg(Role::System, "system"),
                plain_msg(Role::User, "old question"),
                plain_msg(Role::Assistant, "old answer"),
                tool_use_msg("t1"),
                tool_result_msg("t1"),
            ];
            let mut pinned = plain_msg(Role::System, "[pinned]");
            pinned.metadata.focus_pinned = true;
            messages.insert(2, pinned);
            filler_tail(&mut messages);

            let mut fixture = subgoal_fixture(messages);
            let done = tag_span(&mut fixture, "done", 1..3);
            let active = tag_span(&mut fixture, "active", 3..6);

            let mut view = fixture.view();
            let outcome = compact_context(&mut view, None).await.unwrap();
            assert_matches!(outcome, CompactionOutcome::Compacted { .. });

            assert!(
                view.messages
                    .iter()
                    .filter(|m| m.metadata.subgoal_id == Some(active))
                    .count()
                    >= 2,
                "active span messages survive with their tag"
            );
            assert!(
                view.messages
                    .iter()
                    .all(|m| m.metadata.subgoal_id != Some(done))
            );
            let ids: Vec<_> = view
                .subgoal_registry
                .subgoals
                .iter()
                .map(|s| s.id)
                .collect();
            assert!(
                !ids.contains(&done),
                "completed span without messages is pruned"
            );
            assert!(ids.contains(&active));
            assert_no_orphans(&view.messages[1..]);
        }

        #[test]
        fn head_inject_remove_churn_never_changes_membership() {
            let mut registry = SubgoalRegistry::default();
            let mut messages = vec![
                plain_msg(Role::System, "system"),
                plain_msg(Role::User, "a"),
                plain_msg(Role::Assistant, "b"),
            ];
            let id = registry.push_active("g".to_owned());
            SubgoalRegistry::tag_untagged(&mut messages, 0..3, id);

            for round in 0..3 {
                zeph_llm::provider::insert_at_context_floor(
                    &mut messages,
                    plain_msg(Role::System, &format!("recall {round}")),
                );
                let len = messages.len();
                registry.extend_active(&mut messages, 0..len);
                messages.remove(1);
            }

            assert_eq!(messages[1].metadata.subgoal_id, Some(id));
            assert_eq!(messages[2].metadata.subgoal_id, Some(id));
            assert_eq!(
                registry.subgoal_state(&messages[1]),
                Some(crate::compaction::SubgoalState::Active)
            );
        }
    }
}
