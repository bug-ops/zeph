// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Focus/compress internal-tool preprocessing and Acon tool-result compression.
//!
//! Covers the `start_focus`/`complete_focus`/`compress_context`/`request_compaction`
//! internal-tool preprocessing pass (`preprocess_focus_compress_calls`) and the Acon
//! tool-result compression pass applied to result parts before they enter message history
//! (`apply_acon_compression`). Split out of `tier_loop.rs` — see that module for the
//! orchestration entry point that calls into these passes.

use zeph_llm::provider::MessagePart;

use super::focus::BuiltinReply;
use crate::agent::Agent;
use crate::agent::ask_user::ASK_USER_TOOL;
use crate::agent::focus::{
    COMPLETE_FOCUS_TOOL, COMPRESS_CONTEXT_TOOL, REQUEST_COMPACTION_TOOL, START_FOCUS_TOOL,
};
use crate::agent::skill_state::SKILL_STATE_PATCH_TOOL;
use crate::channel::Channel;

pub(super) fn context_management_output(
    tool_name: zeph_common::ToolName,
    reply: BuiltinReply,
) -> zeph_tools::ToolOutput {
    zeph_tools::ToolOutput {
        tool_name,
        summary: reply.text,
        status: reply.status,
        blocks_executed: 1,
        claim_source: Some(zeph_tools::ClaimSource::ContextManagement),
        ..Default::default()
    }
}

/// Result of an `ask_user` call: typed by a person, so it is untrusted but not third-party.
pub(in crate::agent) fn user_answer_output(
    tool_name: zeph_common::ToolName,
    reply: BuiltinReply,
) -> zeph_tools::ToolOutput {
    zeph_tools::ToolOutput {
        tool_name,
        summary: reply.text,
        status: reply.status,
        blocks_executed: 1,
        claim_source: Some(zeph_tools::ClaimSource::UserAnswer),
        ..Default::default()
    }
}

fn denied_reply(name: &str) -> BuiltinReply {
    BuiltinReply::failed(format!("Error: {name} is denied by [tools.permissions]"))
}

/// Declares [`BuiltinTool`] and `BuiltinTool::ALL` from one variant list, so `ALL` cannot miss one.
macro_rules! builtin_tools {
    ($($(#[$meta:meta])* $variant:ident),+ $(,)?) => {
        /// Synthetic tools the agent loop answers itself, never reaching hooks, gates or executors.
        ///
        /// Invariant: a name that maps to `Some` always gets a result written into its slot by
        /// [`Agent::preprocess_focus_compress_calls`], so the dispatch sites may skip it safely.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(in crate::agent) enum BuiltinTool {
            $($(#[$meta])* $variant),+
        }

        impl BuiltinTool {
            /// Every built-in, the reserved native namespace.
            pub(in crate::agent) const ALL: &'static [Self] = &[$(Self::$variant),+];
        }
    };
}

builtin_tools! {
    CompressContext,
    RequestCompaction,
    /// `start_focus` / `complete_focus`; only a built-in while focus is enabled.
    Focus,
    SkillStatePatch,
    /// `ask_user`; only a built-in while `[tools.ask_user]` is enabled.
    AskUser,
}

impl BuiltinTool {
    /// Tool names this built-in answers; the single source for the reserved native names.
    pub(in crate::agent) const fn tool_names(self) -> &'static [&'static str] {
        match self {
            Self::CompressContext => &[COMPRESS_CONTEXT_TOOL],
            Self::RequestCompaction => &[REQUEST_COMPACTION_TOOL],
            Self::Focus => &[START_FOCUS_TOOL, COMPLETE_FOCUS_TOOL],
            Self::SkillStatePatch => &[SKILL_STATE_PATCH_TOOL],
            Self::AskUser => &[ASK_USER_TOOL],
        }
    }

    /// Built-in owning `name`, ignoring whether it is currently enabled.
    fn from_reserved_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|b| b.tool_names().contains(&name))
    }
}

impl<C: Channel> Agent<C> {
    /// Classify `name` as an agent built-in, or `None` for an executor-backed tool.
    pub(in crate::agent) fn builtin_tool(&self, name: &str) -> Option<BuiltinTool> {
        let builtin = BuiltinTool::from_reserved_name(name)?;
        let enabled = match builtin {
            BuiltinTool::Focus => self.services.focus.config.enabled,
            BuiltinTool::AskUser => self.runtime.ask_user.config.enabled,
            BuiltinTool::CompressContext
            | BuiltinTool::RequestCompaction
            | BuiltinTool::SkillStatePatch => true,
        };
        enabled.then_some(builtin)
    }

    /// Whether `[tools.permissions]` denies this built-in call.
    ///
    /// Mirrors `TrustGateExecutor::check_trust`: only a tool with explicit rules is evaluated, so
    /// unconfigured built-ins stay allowed, and `Full` autonomy ignores the rules.
    pub(in crate::agent) fn builtin_denied(&self, name: &str, input: &serde_json::Value) -> bool {
        let policy = &self.runtime.config.permission_policy;
        policy.rules().contains_key(name)
            && policy.check(name, &input.to_string()) == zeph_config::tools::PermissionAction::Deny
    }

    /// Whether `name` bypasses the security and utility gates: only `skill_state_patch`, a pure
    /// in-memory merge whose gating would break the mechanism. The tool-call quota still counts it.
    pub(in crate::agent) fn is_gate_exempt(&self, name: &str) -> bool {
        matches!(self.builtin_tool(name), Some(BuiltinTool::SkillStatePatch))
    }

    #[tracing::instrument(
        name = "core.tool.preprocess_focus_compress",
        skip_all,
        level = "debug"
    )]
    pub(super) async fn preprocess_focus_compress_calls(
        &mut self,
        tool_calls: &[zeph_llm::provider::ToolUseRequest],
        tool_results: &mut [Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError>],
    ) -> Option<zeph_llm::provider::Message> {
        let mut pending_focus_checkpoint: Option<zeph_llm::provider::Message> = None;
        for (tc, slot) in tool_calls.iter().zip(tool_results) {
            let Some(builtin) = self.builtin_tool(tc.name.as_str()) else {
                continue;
            };
            if self.builtin_denied(tc.name.as_str(), &tc.input) {
                *slot = Ok(Some(context_management_output(
                    tc.name.clone(),
                    denied_reply(tc.name.as_str()),
                )));
                continue;
            }
            let result = match builtin {
                // Answered by `preprocess_ask_user_calls`, which needs the cancel token.
                BuiltinTool::AskUser => continue,
                BuiltinTool::CompressContext => self.handle_compress_context().await,
                BuiltinTool::RequestCompaction
                    if !self
                        .services
                        .memory
                        .subsystems
                        .arc_config
                        .allow_agent_compaction =>
                {
                    BuiltinReply::failed("Error: request_compaction is disabled")
                }
                BuiltinTool::RequestCompaction => self.handle_request_compaction(&tc.input).await,
                BuiltinTool::SkillStatePatch => self.handle_skill_state_patch(&tc.input).await,
                BuiltinTool::Focus => {
                    let (text, maybe_checkpoint) =
                        self.handle_focus_tool(tc.name.as_str(), &tc.input);
                    if let Some(cp) = maybe_checkpoint {
                        pending_focus_checkpoint = Some(cp);
                    }
                    text
                }
            };
            *slot = Ok(Some(context_management_output(tc.name.clone(), result)));
        }
        pending_focus_checkpoint
    }

    /// Answer the `ask_user` calls of a batch, one at a time so questions never overlap.
    ///
    /// `blocked[idx]` marks calls the dispatch gates already refused (pre-exec block, session
    /// quota, repeat detection); those get a failed reply instead of reaching the user.
    pub(super) async fn preprocess_ask_user_calls(
        &mut self,
        tool_calls: &[zeph_llm::provider::ToolUseRequest],
        blocked: &[bool],
        cancel: &tokio_util::sync::CancellationToken,
        tool_results: &mut [Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError>],
    ) {
        for (idx, (tc, slot)) in tool_calls.iter().zip(tool_results).enumerate() {
            if self.builtin_tool(tc.name.as_str()) != Some(BuiltinTool::AskUser)
                || self.builtin_denied(tc.name.as_str(), &tc.input)
            {
                continue;
            }
            let reply = self
                .handle_ask_user(tc, blocked.get(idx).copied().unwrap_or(false), cancel)
                .await;
            *slot = Ok(Some(user_answer_output(tc.name.clone(), reply)));
        }
    }

    /// Apply Acon tool-result compression to `result_parts` in-place before the parts enter
    /// message history. No-op when `acon_config.enabled` is false or the batch is empty.
    #[tracing::instrument(name = "context.tool_result_compress", skip_all, level = "debug")]
    pub(super) fn apply_acon_compression(
        &mut self,
        tool_calls: &[zeph_llm::provider::ToolUseRequest],
        result_parts: &mut [MessagePart],
    ) {
        use zeph_context::tool_result_compress::{
            CompressionMethod, ToolResultCompressionConfig, ToolResultCompressor, ToolResultEntry,
        };

        let acon = &self.services.memory.subsystems.acon_config;
        if !acon.enabled {
            return;
        }

        let cfg = ToolResultCompressionConfig::from(acon);
        let tc = std::sync::Arc::clone(&self.runtime.metrics.token_counter);

        // Build a lookup from tool_use_id → tool_name so we can populate the trace field
        // without relying on positional correspondence between result_parts and tool_calls.
        // This is robust to future changes where process_one_tool_result emits zero or
        // multiple ToolResult parts per call.
        let id_to_name: std::collections::HashMap<&str, &str> = tool_calls
            .iter()
            .map(|tc| (tc.id.as_str(), tc.name.as_str()))
            .collect();

        // Collect (part_index, tool_name, owned_text) for each ToolResult part. Text is cloned
        // to avoid borrow conflicts when we later mutate result_parts.
        let indexed_texts: Vec<(usize, String, String)> = result_parts
            .iter()
            .enumerate()
            .filter_map(|(i, part)| {
                if let MessagePart::ToolResult {
                    content,
                    tool_use_id,
                    ..
                } = part
                {
                    let name = id_to_name
                        .get(tool_use_id.as_str())
                        .copied()
                        .unwrap_or("")
                        .to_owned();
                    Some((i, name, content.clone()))
                } else {
                    None
                }
            })
            .collect();

        if indexed_texts.is_empty() {
            return;
        }

        let entries: Vec<ToolResultEntry<'_>> = indexed_texts
            .iter()
            .map(|(part_idx, name, text)| ToolResultEntry {
                tool_name: name.as_str(),
                text: text.as_str(),
                index: *part_idx,
            })
            .collect();

        let compressed = ToolResultCompressor::compress_batch(&entries, tc.as_ref(), &cfg);

        let mut tokens_saved: usize = 0;
        let mut results_compressed: u32 = 0;

        for (result, (part_idx, _, _)) in compressed.iter().zip(indexed_texts.iter()) {
            if result.method != CompressionMethod::PassThrough
                && let Some(MessagePart::ToolResult { content, .. }) =
                    result_parts.get_mut(*part_idx)
            {
                content.clone_from(&result.text);
                tokens_saved = tokens_saved.saturating_add(
                    result
                        .original_tokens
                        .saturating_sub(result.compressed_tokens),
                );
                results_compressed += 1;
            }
        }

        if results_compressed > 0 {
            tracing::debug!(
                tokens_saved,
                results_compressed,
                "acon: tool result compression applied"
            );
            self.update_metrics(|m| {
                m.acon_tokens_saved = m
                    .acon_tokens_saved
                    .saturating_add(u64::try_from(tokens_saved).unwrap_or(u64::MAX));
                m.acon_results_compressed = m
                    .acon_results_compressed
                    .saturating_add(u64::from(results_compressed));
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tool_req(name: &str) -> zeph_llm::provider::ToolUseRequest {
        zeph_llm::provider::ToolUseRequest {
            id: format!("id_{name}").into(),
            name: name.into(),
            input: serde_json::Value::Null,
        }
    }

    fn plain_agent() -> Agent<crate::testing::MockChannel> {
        use crate::testing::{MockChannel, MockToolExecutor, mock_provider};
        use zeph_skills::registry::SkillRegistry;
        Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![] as Vec<String>),
            SkillRegistry::empty(),
            None,
            5,
            MockToolExecutor::no_tools(),
        )
    }

    #[test]
    fn every_builtin_definition_name_is_reserved() {
        let reserved: Vec<&str> = BuiltinTool::ALL
            .iter()
            .copied()
            .flat_map(|b| b.tool_names().iter().copied())
            .collect();
        let defs = crate::agent::focus::focus_tool_definitions()
            .into_iter()
            .chain([
                crate::agent::focus::compress_context_tool_definition(),
                crate::agent::focus::request_compaction_tool_definition(),
                crate::agent::ask_user::ask_user_tool_definition(),
            ]);
        for def in defs {
            assert!(reserved.contains(&def.name.as_str()), "{}", def.name);
        }
        assert!(reserved.contains(&SKILL_STATE_PATCH_TOOL));
    }

    #[test]
    fn builtin_tool_classification_follows_focus_config() {
        let mut agent = plain_agent();
        agent.services.focus.config.enabled = false;
        assert_eq!(agent.builtin_tool("start_focus"), None);
        assert_eq!(agent.builtin_tool("complete_focus"), None);
        agent.services.focus.config.enabled = true;
        assert_eq!(agent.builtin_tool("start_focus"), Some(BuiltinTool::Focus));
        assert_eq!(
            agent.builtin_tool("compress_context"),
            Some(BuiltinTool::CompressContext)
        );
        assert_eq!(
            agent.builtin_tool("request_compaction"),
            Some(BuiltinTool::RequestCompaction)
        );
        assert_eq!(
            agent.builtin_tool("skill_state_patch"),
            Some(BuiltinTool::SkillStatePatch)
        );
        assert_eq!(agent.builtin_tool("shell"), None);
    }

    #[tokio::test]
    async fn disabled_request_compaction_gets_an_error_result_not_an_empty_slot() {
        let mut agent = plain_agent();
        agent
            .services
            .memory
            .subsystems
            .arc_config
            .allow_agent_compaction = false;
        let calls = vec![make_tool_req("request_compaction")];
        let mut results = vec![Ok(None)];
        agent
            .preprocess_focus_compress_calls(&calls, &mut results)
            .await;
        let Ok(Some(out)) = &results[0] else {
            panic!("slot must hold a result, got {:?}", results[0]);
        };
        assert!(out.summary.contains("disabled"), "got {:?}", out.summary);
        assert_eq!(out.status, zeph_tools::ToolStatus::Failed);
    }

    #[tokio::test]
    async fn skill_state_patch_without_active_state_gets_an_error_result() {
        let mut agent = plain_agent();
        let calls = vec![make_tool_req("skill_state_patch")];
        let mut results = vec![Ok(None)];
        agent
            .preprocess_focus_compress_calls(&calls, &mut results)
            .await;
        let Ok(Some(out)) = &results[0] else {
            panic!("slot must hold a result, got {:?}", results[0]);
        };
        assert!(out.summary.contains("not active"), "got {:?}", out.summary);
    }

    // Gap 5: apply_acon_compression must be a no-op when acon_config.enabled = false.
    #[test]
    fn apply_acon_compression_noop_when_disabled() {
        use crate::testing::{MockChannel, MockToolExecutor, mock_provider};
        use zeph_llm::provider::MessagePart;
        use zeph_skills::registry::SkillRegistry;

        let mut agent = Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![] as Vec<String>),
            SkillRegistry::empty(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        // Disable Acon.
        agent.services.memory.subsystems.acon_config.enabled = false;

        // Build a result part with text that would be truncated if Acon were active.
        let big_content = "word ".repeat(5000);
        let mut parts = vec![MessagePart::ToolResult {
            tool_use_id: "id_shell".to_owned().into(),
            content: big_content.clone(),
            is_error: false,
        }];
        let calls = vec![make_tool_req("shell")];

        agent.apply_acon_compression(&calls, &mut parts);

        // Content must be unchanged.
        if let MessagePart::ToolResult { content, .. } = &parts[0] {
            assert_eq!(
                content.len(),
                big_content.len(),
                "content must not be modified when acon is disabled"
            );
        } else {
            panic!("expected ToolResult part");
        }
    }

    // spec-072 C5/AC-15 (T-213): pre-assembly pass safety with an interleaved Image sibling.
    // `run_causal_ipi_post_probe` and `record_shadow_event` take `result_parts`/`tool_calls`
    // by shared reference and never touch `MessagePart::Image` at all, so they cannot
    // mutate/drop it by construction. `apply_acon_compression` is the only pass that mutates
    // `result_parts` in place — this test proves its `tool_use_id`-based `ToolResult`
    // targeting is unaffected by the presence/position of a non-`ToolResult` sibling, and
    // that the `Image` part itself survives all three passes byte-for-byte.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "pre_assembly_passes_preserve_image_sibling keeps ordered steps together because they share state and control flow"
    )] // control + interleaved runs, both passes asserted
    fn pre_assembly_passes_preserve_image_sibling() {
        use crate::testing::{MockChannel, MockToolExecutor, mock_provider};
        use zeph_llm::provider::{ImageData, ToolUseRequest};
        use zeph_skills::registry::SkillRegistry;

        fn make_agent() -> Agent<MockChannel> {
            let mut agent = Agent::new(
                mock_provider(vec![]),
                MockChannel::new(vec![] as Vec<String>),
                SkillRegistry::empty(),
                None,
                5,
                MockToolExecutor::no_tools(),
            );
            // Default passthrough_threshold (2000 tokens) is well below the ~9000-token
            // bodies below, so compression actually runs (not a PassThrough no-op).
            agent.services.memory.subsystems.acon_config.enabled = true;
            agent
        }

        fn tool_result(id: &str, content: String) -> MessagePart {
            MessagePart::ToolResult {
                tool_use_id: id.to_owned().into(),
                content,
                is_error: false,
            }
        }

        let big_a = "alpha ".repeat(3000);
        let big_b = "bravo ".repeat(3000);
        let calls = vec![
            ToolUseRequest {
                id: "id_a".to_owned().into(),
                name: "read".into(),
                input: serde_json::Value::Null,
            },
            ToolUseRequest {
                id: "id_b".to_owned().into(),
                name: "read".into(),
                input: serde_json::Value::Null,
            },
        ];
        let image_bytes = vec![1u8, 2, 3, 4, 5];
        let image_mime = "image/png".to_owned();
        let image = MessagePart::Image(Box::new(ImageData {
            data: image_bytes.clone(),
            mime_type: image_mime.clone(),
        }));

        // Control run: no Image sibling at all.
        let big_a_original_len = big_a.len();
        let mut control_parts = vec![
            tool_result("id_a", big_a.clone()),
            tool_result("id_b", big_b.clone()),
        ];
        let mut control_agent = make_agent();
        control_agent.apply_acon_compression(&calls, &mut control_parts);

        // Interleaved run: Image positioned between the two ToolResult parts.
        let mut interleaved_parts = vec![
            tool_result("id_a", big_a),
            image,
            tool_result("id_b", big_b),
        ];
        let mut agent = make_agent();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            agent
                .run_causal_ipi_post_probe(None, &interleaved_parts)
                .await;
        });
        agent.record_shadow_event(&calls, "goal summary".into());
        agent.apply_acon_compression(&calls, &mut interleaved_parts);

        // (a) Compression output for both ToolResult parts is unaffected by the interleaved
        // Image sibling: identical to the control run without it.
        let MessagePart::ToolResult {
            content: control_a, ..
        } = &control_parts[0]
        else {
            panic!("expected ToolResult part in control run");
        };
        let MessagePart::ToolResult {
            content: control_b, ..
        } = &control_parts[1]
        else {
            panic!("expected ToolResult part in control run");
        };
        let MessagePart::ToolResult {
            content: interleaved_a,
            ..
        } = &interleaved_parts[0]
        else {
            panic!("expected ToolResult part at index 0");
        };
        let MessagePart::ToolResult {
            content: interleaved_b,
            ..
        } = &interleaved_parts[2]
        else {
            panic!("expected ToolResult part at index 2");
        };
        assert!(
            control_a.len() < big_a_original_len,
            "sanity: compression must actually run (control_a shorter than original)"
        );
        assert_eq!(
            control_a, interleaved_a,
            "id_a compression must be identical with/without the interleaved Image sibling"
        );
        assert_eq!(
            control_b, interleaved_b,
            "id_b compression must be identical with/without the interleaved Image sibling"
        );

        // (b) The Image part itself survives all three passes byte-for-byte.
        match &interleaved_parts[1] {
            MessagePart::Image(img) => {
                assert_eq!(img.data, image_bytes, "Image bytes must be unchanged");
                assert_eq!(
                    img.mime_type, image_mime,
                    "Image mime_type must be unchanged"
                );
            }
            other => panic!("expected Image part at index 1, got {other:?}"),
        }
    }
}
