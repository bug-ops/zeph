// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use crate::config::{
    Config, DebugConfig, DocumentConfig, GraphConfig, LearningConfig, OrchestrationConfig,
    PersonaConfig, SecurityConfig, TimeoutConfig,
};
use crate::vault::Secret;

/// Reserve ratio for `with_context_budget`: fraction of budget reserved for LLM reply.
///
/// Extracted from the hardcoded `0.20` literal used in both `spawn_acp_agent` and `runner.rs`.
pub const CONTEXT_BUDGET_RESERVE_RATIO: f32 = 0.20;

/// All config-derived fields needed to configure an `Agent` session.
///
/// This is the single source of truth for config → agent wiring.
/// Adding a new config field requires exactly three changes:
///
/// 1. Add the field here.
/// 2. Map it in [`AgentSessionConfig::from_config`].
/// 3. Apply it in [`super::Agent::apply_session_config`] (destructure triggers a compile error if
///    you forget step 3 — see the S4 note in the critic handoff).
///
/// ## What is NOT here
///
/// - **Shared runtime objects** (`provider`, `registry`, `memory`, `mcp_manager`, etc.) — these
///   are expensive to create and shared across sessions; they stay in `SharedAgentDeps`.
/// - **ACP-specific fields** (`acp_max_sessions`, bearer token, etc.) — transport-level, not
///   agent-level.
/// - **Optional runtime providers** (`summary_provider`, `judge_provider`,
///   `quarantine_provider`) — these contain HTTP client pools (`AnyProvider`) that carry runtime
///   state; callers wire them separately via `with_summary_provider` / `with_judge_provider` /
///   `apply_quarantine_provider`.
/// - **`mcp_config`** — passed alongside runtime MCP objects in `with_mcp()`; separating it
///   from `mcp_tools` / `mcp_manager` would make the call site awkward.
/// - **Runner-only fields** (`compression`, `routing`, `autosave`, `hybrid_search`,
///   `logging_config`, `subagent`, `experiment`, `instruction`, `lsp_hooks`, `response_cache`) —
///   not used in ACP sessions; keeping them out avoids unused-field noise and
///   prevents inadvertent ACP behavior changes. Neither `disambiguation_threshold` nor
///   `trust_config` (#5920) belong in this category — both ARE used in ACP sessions, just wired
///   via their own standalone builder call (`with_skill_matching_config` /
///   `with_trust_config`) rather than through this bundle. `cost_tracker` is likewise not part
///   of the bundle: ACP attaches a display-only tracker (no daily budget) via
///   `apply_display_cost_tracker` (#7189).
/// - **Scheduler runtime objects** (`scheduler_executor`, broadcast senders) — runtime state,
///   not config-derived values.
#[derive(Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These independent flags belong to the same configuration or state object and are set or read together"
)] // independent boolean flags; bitflags or enum would obscure semantics without reducing complexity
pub struct AgentSessionConfig {
    // Tool behavior
    pub max_tool_iterations: usize,
    pub max_tool_retries: usize,
    pub max_retry_duration_secs: u64,
    pub retry_base_ms: u64,
    pub retry_max_ms: u64,
    pub parameter_reformat_provider: String,
    pub tool_repeat_threshold: usize,
    pub tool_summarization: bool,
    pub tool_call_cutoff: usize,
    pub max_tool_calls_per_session: Option<u32>,
    pub overflow_config: zeph_tools::OverflowConfig,
    pub permission_policy: zeph_tools::PermissionPolicy,

    // Model
    pub model_name: String,
    pub embed_model: String,

    // Semantic cache
    pub semantic_cache_enabled: bool,
    pub semantic_cache_threshold: f32,
    pub semantic_cache_max_candidates: u32,

    // Memory / compaction
    pub budget_tokens: usize,
    pub soft_compaction_threshold: f32,
    pub hard_compaction_threshold: f32,
    pub compaction_preserve_tail: usize,
    pub compaction_cooldown_turns: u8,
    pub prune_protect_tokens: usize,
    pub redact_credentials: bool,
    /// Write-time memory-consent gate (issue #6490, `MemGhost`).
    pub consent_gate: zeph_config::ConsentGateConfig,

    // Security
    pub security: SecurityConfig,
    pub timeouts: TimeoutConfig,

    // Feature configs
    pub learning: LearningConfig,
    pub document_config: DocumentConfig,
    pub graph_config: GraphConfig,
    pub persona_config: PersonaConfig,
    pub trajectory_config: crate::config::TrajectoryConfig,
    pub category_config: crate::config::CategoryConfig,
    pub reasoning_config: zeph_config::ReasoningConfig,
    pub memcot_config: zeph_config::MemCotConfig,
    pub tree_config: crate::config::TreeConfig,
    pub microcompact_config: crate::config::MicrocompactConfig,
    pub autodream_config: crate::config::AutoDreamConfig,
    pub magic_docs_config: crate::config::MagicDocsConfig,
    /// Acon tool-result compression configuration (#4021).
    pub acon_config: zeph_config::AconConfig,
    /// ARC agent-initiated compaction configuration (#4020).
    pub arc_config: zeph_config::ArcCompactionConfig,
    pub anomaly_config: zeph_tools::AnomalyConfig,
    pub result_cache_config: zeph_tools::ResultCacheConfig,
    pub utility_config: zeph_tools::UtilityScoringConfig,
    pub orchestration_config: OrchestrationConfig,
    /// Cross-thread store config (spec-080, `[memory.store]`, GitHub #6363). Read by
    /// `scheduler_loop.rs`'s Command-handoff produce-side seam to gate the feature and
    /// bound written-value size — `orchestration_config.command` carries the sibling
    /// `[orchestration.command]` section and is already threaded above.
    pub store_config: zeph_config::CrossThreadStoreConfig,
    pub debug_config: DebugConfig,
    pub server_compaction: bool,
    /// Explicit server-compaction trigger of the first provider that enables it, if configured.
    pub server_compaction_trigger: Option<zeph_config::CompactionTrigger>,

    /// Inject `<budget>` XML into the volatile system prompt section (#2267).
    pub budget_hint_enabled: bool,

    /// Inject a `<current_time>` reminder into the volatile system prompt every N agent turns
    /// (#6361).
    pub time_reminder_enabled: bool,
    /// Turn interval between `<current_time>` reminder injections (#6361).
    pub time_reminder_interval_requests: u32,

    /// Token budget for skill bodies injected into a sub-agent's one-shot system prompt
    /// at spawn time (#6421). See `SkillsConfig::subagent_skill_token_budget`.
    pub subagent_skill_token_budget: usize,

    /// Session recap settings (#3064).
    pub recap: zeph_config::RecapConfig,

    /// Resume-visibility banner and `/history` bound settings (spec-068 §13, §18, #6420).
    pub resume: zeph_config::ResumeConfig,

    /// Minimum allowed `/loop` tick interval in seconds. From `[cli.loop] min_interval_secs`.
    pub loop_min_interval_secs: u64,

    /// Long-horizon goal lifecycle configuration.
    pub goal_config: zeph_config::GoalConfig,

    /// Custom secrets from config.
    ///
    /// Stored as `Arc` because `Secret` intentionally does not implement `Clone` —
    /// the wrapper prevents accidental duplication. Iteration produces new `Secret`
    /// values via `Secret::new(v.expose())` on the consumption side.
    pub secrets: Arc<[(String, Secret)]>,

    /// CAM fidelity scoring configuration (#4547). `None` → scoring disabled.
    pub fidelity_config: Option<zeph_config::FidelityConfig>,

    /// Global caps for MCP image passthrough (spec-072), used by the vision-tier
    /// emission gate in `process_one_tool_result` to enforce `max_images_per_turn`.
    pub mcp_media: zeph_config::McpMediaConfig,

    /// `true` when at least one configured `[[mcp.servers]]` entry has
    /// `media_passthrough = true` (spec-072 FR-011). Gates the static untrusted-image
    /// caveat line added once at session-assembly time in `assemble_final_system_prompt`.
    pub media_passthrough_note_enabled: bool,

    /// Install-time plugin/skill name-similarity typosquat check config (spec-043, #5864).
    /// Read by the `/plugins add` slash-command handler so it applies the same
    /// `plugins.reputation` policy as `zeph plugin add` and the bootstrap auto-update path.
    pub plugins_reputation: zeph_config::plugins::ReputationConfig,
}

impl AgentSessionConfig {
    /// Build from a resolved [`Config`] snapshot and a pre-computed `budget_tokens`.
    ///
    /// `budget_tokens` is passed as a parameter because its computation (`auto_budget_tokens`)
    /// depends on the active provider and must happen before `AgentSessionConfig` is constructed.
    #[must_use]
    pub fn from_config(config: &Config, budget_tokens: usize) -> Self {
        Self {
            max_tool_iterations: config.agent.max_tool_iterations,
            max_tool_retries: config.tools.retry.max_attempts,
            max_retry_duration_secs: config.tools.retry.budget_secs,
            retry_base_ms: config.tools.retry.base_ms,
            retry_max_ms: config.tools.retry.max_ms,
            parameter_reformat_provider: config.tools.retry.parameter_reformat_provider.to_string(),
            tool_repeat_threshold: config.agent.tool_repeat_threshold,
            tool_summarization: config.tools.summarize_output,
            tool_call_cutoff: config.memory.tool_call_cutoff,
            max_tool_calls_per_session: config.tools.max_tool_calls_per_session,
            overflow_config: config.tools.overflow.clone(),
            permission_policy: zeph_tools::build_permission_policy(
                &config.tools,
                config.security.autonomy_level,
            ),
            model_name: config.llm.effective_model().to_owned(),
            embed_model: config.llm.stable_skill_embedding_model(),
            semantic_cache_enabled: config.llm.semantic_cache_enabled,
            semantic_cache_threshold: config.llm.semantic_cache_threshold.get(),
            semantic_cache_max_candidates: config.llm.semantic_cache_max_candidates,
            budget_tokens,
            soft_compaction_threshold: config.memory.soft_compaction_threshold.get(),
            hard_compaction_threshold: config.memory.hard_compaction_threshold.get(),
            compaction_preserve_tail: config.memory.compaction_preserve_tail,
            compaction_cooldown_turns: config.memory.compaction_cooldown_turns,
            prune_protect_tokens: config.memory.prune_protect_tokens,
            redact_credentials: config.memory.redact_credentials,
            consent_gate: config.memory.consent_gate.clone(),
            security: config.security.clone(),
            timeouts: config.timeouts,
            learning: config.skills.learning.clone(),
            document_config: config.memory.documents.clone(),
            graph_config: config.memory.graph.clone(),
            persona_config: config.memory.persona.clone(),
            trajectory_config: config.memory.trajectory.clone(),
            category_config: config.memory.category.clone(),
            reasoning_config: config.memory.reasoning.clone(),
            memcot_config: config.memory.memcot.clone(),
            tree_config: config.memory.tree.clone(),
            microcompact_config: config.memory.microcompact.clone(),
            autodream_config: config.memory.autodream.clone(),
            magic_docs_config: config.magic_docs.clone(),
            acon_config: config.memory.compression.acon.clone(),
            arc_config: config.memory.compression.arc.clone(),
            anomaly_config: config.tools.anomaly.clone(),
            result_cache_config: config.tools.result_cache.clone(),
            utility_config: config.tools.utility.clone(),
            orchestration_config: config.orchestration.clone(),
            store_config: config.memory.store.clone(),
            debug_config: config.debug.clone(),
            server_compaction: config.llm.providers.iter().any(|e| e.server_compaction),
            server_compaction_trigger: config
                .llm
                .providers
                .iter()
                .filter(|e| e.server_compaction)
                .find_map(|e| e.server_compaction_trigger_tokens),
            budget_hint_enabled: config.agent.budget_hint_enabled,
            time_reminder_enabled: config.agent.time_reminder_enabled,
            time_reminder_interval_requests: config.agent.time_reminder_interval_requests,
            subagent_skill_token_budget: config.skills.subagent_skill_token_budget.get(),
            secrets: config
                .secrets
                .custom
                .iter()
                .map(|(k, v)| (k.clone(), Secret::new(v.expose().to_owned())))
                .collect::<Vec<_>>()
                .into(),
            recap: config.session.recap.clone(),
            resume: config.session.resume.clone(),
            loop_min_interval_secs: config.cli.loop_.min_interval_secs,
            goal_config: config.goals.clone(),
            fidelity_config: {
                let fc = config.memory.fidelity.clone();
                if let Some(ref cfg) = fc
                    && let Err(e) = cfg.validate()
                {
                    tracing::warn!("fidelity config invalid, scoring disabled: {e}");
                }
                fc
            },
            mcp_media: config.mcp.media.clone(),
            media_passthrough_note_enabled: config.mcp.servers.iter().any(|s| s.media_passthrough),
            plugins_reputation: config.plugins.reputation.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "from_config_maps_all_fields keeps ordered steps together because they share state and control flow"
    )]
    fn from_config_maps_all_fields() {
        let config = Config::default();
        let budget = 100_000;
        let sc = AgentSessionConfig::from_config(&config, budget);

        assert_eq!(sc.max_tool_iterations, config.agent.max_tool_iterations);
        assert_eq!(sc.max_tool_retries, config.tools.retry.max_attempts);
        assert_eq!(sc.max_retry_duration_secs, config.tools.retry.budget_secs);
        assert_eq!(sc.retry_base_ms, config.tools.retry.base_ms);
        assert_eq!(sc.retry_max_ms, config.tools.retry.max_ms);
        assert_eq!(
            sc.parameter_reformat_provider,
            config.tools.retry.parameter_reformat_provider.as_str()
        );
        assert_eq!(sc.tool_repeat_threshold, config.agent.tool_repeat_threshold);
        assert_eq!(sc.tool_summarization, config.tools.summarize_output);
        assert_eq!(sc.tool_call_cutoff, config.memory.tool_call_cutoff);
        assert_eq!(sc.model_name, config.llm.effective_model());
        assert_eq!(sc.embed_model, config.llm.stable_skill_embedding_model());
        assert_eq!(sc.semantic_cache_enabled, config.llm.semantic_cache_enabled);
        assert!(
            (sc.semantic_cache_threshold - config.llm.semantic_cache_threshold.get()).abs()
                < f32::EPSILON
        );
        assert_eq!(
            sc.semantic_cache_max_candidates,
            config.llm.semantic_cache_max_candidates
        );
        assert_eq!(sc.budget_tokens, budget);
        assert!(
            (sc.soft_compaction_threshold - config.memory.soft_compaction_threshold.get()).abs()
                < f32::EPSILON
        );
        assert!(
            (sc.hard_compaction_threshold - config.memory.hard_compaction_threshold.get()).abs()
                < f32::EPSILON
        );
        assert_eq!(
            sc.compaction_preserve_tail,
            config.memory.compaction_preserve_tail
        );
        assert_eq!(
            sc.compaction_cooldown_turns,
            config.memory.compaction_cooldown_turns
        );
        assert_eq!(sc.prune_protect_tokens, config.memory.prune_protect_tokens);
        assert_eq!(sc.redact_credentials, config.memory.redact_credentials);
        assert_eq!(sc.graph_config.enabled, config.memory.graph.enabled);
        assert_eq!(
            sc.orchestration_config.enabled,
            config.orchestration.enabled
        );
        assert_eq!(
            sc.orchestration_config.max_tasks,
            config.orchestration.max_tasks
        );
        assert_eq!(sc.store_config.enabled, config.memory.store.enabled);
        assert_eq!(
            sc.store_config.max_value_bytes,
            config.memory.store.max_value_bytes
        );
        assert_eq!(sc.anomaly_config.enabled, config.tools.anomaly.enabled);
        assert_eq!(
            sc.result_cache_config.enabled,
            config.tools.result_cache.enabled
        );
        assert_eq!(
            sc.result_cache_config.ttl_secs,
            config.tools.result_cache.ttl_secs
        );
        assert_eq!(sc.debug_config.enabled, config.debug.enabled);
        assert_eq!(
            sc.document_config.rag_enabled,
            config.memory.documents.rag_enabled
        );
        assert_eq!(
            sc.overflow_config.threshold,
            config.tools.overflow.threshold
        );
        assert_eq!(
            sc.permission_policy.autonomy_level(),
            config.security.autonomy_level
        );
        assert_eq!(sc.security.autonomy_level, config.security.autonomy_level);
        assert_eq!(sc.timeouts.llm_seconds, config.timeouts.llm_seconds);
        assert_eq!(sc.learning.enabled, config.skills.learning.enabled);
        assert_eq!(
            sc.server_compaction,
            config.llm.providers.iter().any(|e| e.server_compaction)
        );
        assert_eq!(sc.secrets.len(), config.secrets.custom.len());
        assert_eq!(sc.recap.on_resume, config.session.recap.on_resume);
        assert_eq!(sc.recap.max_tokens, config.session.recap.max_tokens);
        assert_eq!(sc.goal_config.enabled, config.goals.enabled);
        assert_eq!(sc.goal_config.max_text_chars, config.goals.max_text_chars);
        assert_eq!(
            sc.fidelity_config.is_some(),
            config.memory.fidelity.is_some()
        );
        assert_eq!(
            sc.subagent_skill_token_budget,
            config.skills.subagent_skill_token_budget.get()
        );
        assert_eq!(
            sc.plugins_reputation.enabled,
            config.plugins.reputation.enabled
        );
        assert!(
            (sc.plugins_reputation.similarity_threshold.get()
                - config.plugins.reputation.similarity_threshold.get())
            .abs()
                < f32::EPSILON
        );
    }
}
