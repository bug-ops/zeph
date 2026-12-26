// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Graph extraction configuration helpers.
//!
//! Pure functions that convert `zeph-config` graph settings into `zeph-memory` extraction
//! configs, and collect context message snapshots for background tasks.

use zeph_llm::provider::{Message, MessagePart, Role};

/// Build a [`zeph_memory::semantic::GraphExtractionConfig`] from a config section.
///
/// This is a pure field-mapping function with no side effects.
///
/// # Examples
///
/// ```no_run
/// use zeph_agent_persistence::graph::build_graph_extraction_config;
/// use zeph_config::memory::GraphConfig;
/// use zeph_memory::ConversationId;
///
/// let cfg = GraphConfig::default();
/// let extraction_cfg = build_graph_extraction_config(&cfg, Some(ConversationId(42)), 5, Some(3));
/// assert_eq!(extraction_cfg.conversation_id, Some(ConversationId(42)));
/// assert_eq!(extraction_cfg.turn_index, Some(3));
/// ```
#[must_use]
pub fn build_graph_extraction_config(
    cfg: &zeph_config::memory::GraphConfig,
    conversation_id: Option<zeph_memory::ConversationId>,
    embed_timeout_secs: u64,
    turn_index: Option<u32>,
) -> zeph_memory::semantic::GraphExtractionConfig {
    zeph_memory::semantic::GraphExtractionConfig {
        max_entities: cfg.max_entities_per_message,
        max_edges: cfg.max_edges_per_message,
        extraction_timeout_secs: cfg.extraction_timeout_secs,
        community_refresh_interval: cfg.community_refresh_interval,
        expired_edge_retention_days: cfg.expired_edge_retention_days,
        max_entities_cap: cfg.max_entities,
        community_summary_max_prompt_bytes: cfg.community_summary_max_prompt_bytes,
        community_summary_concurrency: cfg.community_summary_concurrency,
        lpa_edge_chunk_size: cfg.lpa_edge_chunk_size,
        note_linking: zeph_memory::NoteLinkingConfig {
            enabled: cfg.note_linking.enabled,
            similarity_threshold: cfg.note_linking.similarity_threshold.get(),
            top_k: cfg.note_linking.top_k,
            timeout_secs: cfg.note_linking.timeout_secs,
        },
        link_weight_decay_lambda: cfg.link_weight_decay_lambda.get(),
        link_weight_decay_interval_secs: cfg.link_weight_decay_interval_secs,
        belief_revision_enabled: cfg.belief_revision.enabled,
        belief_revision_similarity_threshold: cfg.belief_revision.similarity_threshold.get(),
        conversation_id,
        apex_mem_enabled: cfg.apex_mem.enabled,
        llm_timeout_secs: cfg.llm_timeout_secs,
        embed_timeout_secs,
        turn_index,
        write_gate_min_relevance: cfg
            .write_gate
            .enabled
            .then_some(cfg.write_gate.min_edge_relevance.get()),
        benna_fast_rate: cfg.spreading_activation.benna_fast_rate.get(),
        benna_slow_rate: cfg.spreading_activation.benna_slow_rate.get(),
        provenance: None,
        system_prompt: None,
        recall_include_imported: cfg.recall_include_imported,
    }
}

/// Collect recent user messages (non-tool-result) as context strings for graph extraction.
///
/// Takes the four most recent qualifying user messages, truncating each to 2048 characters.
/// Returned in reverse chronological order (most recent first).
///
/// # Examples
///
/// ```
/// use zeph_agent_persistence::graph::collect_context_messages;
/// use zeph_llm::provider::{Message, MessageMetadata, Role};
///
/// let messages = vec![
///     Message { role: Role::User, content: "hello".into(), parts: vec![], metadata: MessageMetadata::default() },
/// ];
/// let ctx = collect_context_messages(&messages);
/// assert_eq!(ctx, vec!["hello"]);
/// ```
#[must_use]
pub fn collect_context_messages(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .rev()
        .filter(|m| {
            m.role == Role::User
                && !m
                    .parts
                    .iter()
                    .any(|p| matches!(p, MessagePart::ToolResult { .. }))
        })
        .take(4)
        .map(|m| {
            zeph_common::text::truncate_to_bytes_ref(
                &m.content,
                zeph_common::text::ByteLimit::new(2048),
            )
            .to_owned()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeph_llm::provider::MessageMetadata;
    use zeph_memory::ConversationId;

    fn user_msg(content: &str) -> Message {
        Message {
            role: Role::User,
            content: content.to_owned(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }
    }

    fn assistant_msg(content: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: content.to_owned(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }
    }

    /// #5428 regression: `GraphExtractionConfig::default()` zero-sentinels `max_entities`/
    /// `max_edges` (they are only meaningful when set explicitly by a caller); this function must
    /// map them from `GraphConfig`'s real, non-zero defaults instead of leaving them at 0, or
    /// every downstream extraction call is silently truncated to empty results.
    #[test]
    fn build_graph_extraction_config_maps_non_zero_entity_and_edge_limits() {
        let cfg = zeph_config::memory::GraphConfig::default();
        let extraction_cfg = build_graph_extraction_config(&cfg, None, 5, None);

        assert_eq!(extraction_cfg.max_entities, cfg.max_entities_per_message);
        assert_eq!(extraction_cfg.max_edges, cfg.max_edges_per_message);
        assert_ne!(
            extraction_cfg.max_entities, 0,
            "max_entities must not be left at GraphExtractionConfig::default()'s 0-sentinel"
        );
        assert_ne!(
            extraction_cfg.max_edges, 0,
            "max_edges must not be left at GraphExtractionConfig::default()'s 0-sentinel"
        );
    }

    #[test]
    fn build_graph_extraction_config_threads_conversation_id_and_embed_timeout() {
        let cfg = zeph_config::memory::GraphConfig::default();
        let extraction_cfg = build_graph_extraction_config(&cfg, Some(ConversationId(7)), 42, None);

        assert_eq!(extraction_cfg.conversation_id, Some(ConversationId(7)));
        assert_eq!(extraction_cfg.embed_timeout_secs, 42);
    }

    /// #5784 regression: the live per-turn extraction path must be able to pass a real
    /// turn index through so `graph_edges.turn_index` is not always `NULL`.
    #[test]
    fn build_graph_extraction_config_threads_turn_index() {
        let cfg = zeph_config::memory::GraphConfig::default();
        let extraction_cfg =
            build_graph_extraction_config(&cfg, Some(ConversationId(7)), 5, Some(12));

        assert_eq!(extraction_cfg.turn_index, Some(12));
    }

    #[test]
    fn collect_empty_messages() {
        let ctx = collect_context_messages(&[]);
        assert_eq!(ctx, [] as [String; 0]);
    }

    #[test]
    fn collect_user_messages_only() {
        let msgs = vec![
            user_msg("first"),
            assistant_msg("reply"),
            user_msg("second"),
        ];
        let ctx = collect_context_messages(&msgs);
        // Reversed (most recent first), only user messages
        assert_eq!(ctx, vec!["second", "first"]);
    }

    #[test]
    fn collect_at_most_four_messages() {
        let msgs: Vec<_> = (0..10).map(|i| user_msg(&format!("msg {i}"))).collect();
        let ctx = collect_context_messages(&msgs);
        assert_eq!(ctx.len(), 4);
    }

    #[test]
    fn skips_tool_result_messages() {
        let tool_result_msg = Message {
            role: Role::User,
            content: String::new(),
            parts: vec![MessagePart::ToolResult {
                tool_use_id: "abc".to_owned().into(),
                content: "output".to_owned(),
                is_error: false,
            }],
            metadata: zeph_llm::provider::MessageMetadata::default(),
        };
        let msgs = vec![user_msg("real message"), tool_result_msg];
        let ctx = collect_context_messages(&msgs);
        assert_eq!(ctx, vec!["real message"]);
    }
}
