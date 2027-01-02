// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Migration step wrapper structs — one per sequential migration in [`super::MIGRATIONS`].
//!
//! Steps 1–35 are pre-existing; steps 36–38 were added for the stable-defaults flip;
//! step 39 adds optional Qdrant API key; step 40 adds MCP `max_connect_attempts`;
//! steps 41–45 add goal lifecycle, TACO compression, orchestrator provider, per-provider
//! admission control, and `GonkaGate` advisory notice; step 46 is an advisory notice for Cocoon;
//! steps 47–48 add trace metadata and five-signal SYNAPSE config; step 49 renames
//! `embed_provider` → `embedding_provider` (#4480); step 50 adds MCP
//! `startup_retry_backoff_ms` and `tool_timeout_secs` (#4004); step 51 adds
//! `embed_timeout_secs` and `compress_timeout_secs` to `[memory.fidelity]` (#4645, #4651);
//! step 52 adds `[session] persist_provider_overrides` (#4654);
//! step 53 adds `[cocoon] show_balance` advisory notice (#4649);
//! step 54 adds `[worktree]` section with defaults (#4679);
//! step 55 adds `git_timeout_secs` to `[worktree]` (#4704);
//! step 56 adds `[llm.stream_limits]` advisory notice (#4750);
//! step 57 adds `[durable]` execution-layer section (spec-064, #4949);
//! step 58 renames `eval_model` → `eval_provider` (#4987);
//! step 59 adds `[caveman]` ultra-compressed output section (#4985);
//! step 60 adds `[tools.shell]` checkpoints (#4990);
//! step 61 adds `[knowledge]` section advisory notice (spec-067, #5017);
//! step 62 adds `[deep_link]` advisory notice (spec-066, #5011);
//! step 63 adds `recall_include_imported` to `[memory.graph]` (#5015);
//! step 64 adds `policy_provider` and `utility_window` advisory comments (#5067);
//! step 65 adds `[tui.theme]` advisory block (Theme System 2.0, #5087);
//! step 66 inserts active `name`/`color_mode` defaults into `[tui.theme]` (#5091);
//! step 67 adds `[tui] delights` advisory comment;
//! step 68 adds `mouse = false` advisory comment under `[tui]` (#5103);
//! step 69 adds `default_asset_sensitivity` advisory comment under `[orchestration]` (spec-068, #3934);
//! step 70 adds session-persistence keys and a `[session.condense]` advisory block (spec-068, #5343);
//! step 71 adds a `[serve]` advisory block for `zeph serve` (spec-068 §9, #5343);
//! step 72 adds a `[security.content_isolation.nli]` advisory block (#5438);
//! step 73 adds a `[security.content_isolation.secret_masking]` advisory block (#5437);
//! step 74 adds a commented `filter_names = false` advisory to an existing
//! `[security.pii_filter]` table (#5530);
//! step 75 adds a commented `qdrant_timeout_secs = 10` advisory under `[memory]`;
//! step 76 adds a commented `high_gain_tools = []` advisory under `[tools.utility]` (#5659);
//! step 77 adds a commented `[[acp.auth_clients]]` advisory block (#5868);
//! step 78 adds a commented `[skills.registry]` advisory block (spec-045, #5869);
//! step 79 adds a commented `shared_db = false` advisory to an existing active `[durable]`
//! table (INV-8 `encryption_gate`, #5996);
//! step 80 adds a commented `require_integrity_check_on_promote = true` advisory to an
//! existing active `[skills.trust]` table (#6087);
//! step 81 adds a commented `[security.shadow_sentinel]` advisory block (spec 050, #5934);
//! step 82 adds a commented `[a2a_client]` `card_trust_policy`/`trusted_agent_keys` advisory
//! block (#5928);
//! step 83 adds commented `max_worktrees`/`disk_quota_mb`/`auto_reconcile_secs`/
//! `reconcile_on_startup` fields to an existing active `[worktree]` table (#5924);
//! step 84 drops the inert `require_tls`/`ssrf_protection` keys from an existing active
//! `[a2a]` table (#5885);
//! step 85 adds a commented `[memory.type_aware_compose]` advisory block for `MemGuard`
//! type-aware retrieval composition (spec 004-16, #6086);
//! step 86 adds a commented `[orchestration.ensemble]` advisory block for ORCH-style
//! deterministic verifier ensemble-merge (spec 073, #6232);
//! step 87 adds a commented `stale_running_after_secs = 3600` advisory to an existing active
//! `[durable.retention]` table for the crash-orphan sweep (spec-064, #6254);
//! step 88 adds a `default_idle_timeout_secs` advisory comment under `[orchestration]`
//! (spec-075-orchestration-node-control-parity, #6021);
//! step 89 adds `media_passthrough = false` to existing `[[mcp.servers]]` entries and a
//! commented `[mcp.media]` advisory block (spec-072, #6241);
//! step 90 adds a commented `max_per_call_override = 131072` advisory under
//! `[tools.overflow]` (#3079);
//! step 91 adds a commented `[orchestration.command]` advisory block for Command-style
//! dynamic task handoff (spec-080, #6363); step 92 adds a commented `[memory.store]`
//! advisory block for the generic cross-thread key-value store (spec-080, #6363); step 93
//! adds a `whole_plan_verifier_timeout_secs` advisory comment under `[orchestration]` (#6379);
//! step 94 adds a commented `[session.resume]` advisory block for the resume-visibility
//! banner and `/history` bound (spec-068 §13, §18, #6420); step 95 adds
//! `time_reminder_enabled`/`time_reminder_interval_requests` advisory comments under `[agent]`
//! (#6361); step 96 adds a `[tools.search]` advisory block for the native query-based
//! `web_search` tool (spec 006-1-web-search, #6358); step 97 inserts an active `key_id = 0`
//! into an existing `[durable]` table lacking it (AEAD payload-key rotation, #6447);
//! step 98 adds a `[plugins.reputation]` advisory block for the install-time
//! name-similarity/typosquat check (spec-043, #5864); step 99 adds a documentation-only
//! advisory comment to an existing active `[durable]` table noting that row-HMAC +
//! high-water-mark tamper-evidence (issue #6360) is unconditional, not a new opt-in toggle;
//! step 100 adds a commented `[integrity]` advisory block for vault-anchor
//! downgrade-resistance (issue #6449); step 101 adds a commented `[security.rate_limit]`
//! advisory block — purely documentary, the tool rate limiter already defaults to enabled
//! at the struct-default level (issue #6469); step 106 adds a commented
//! `panel_sizing = "auto"` advisory under `[tui]` — purely documentary, `auto` is already
//! the field's struct default (issue #6675).
//!
//! Each struct is a zero-size type that delegates to the corresponding free function in
//! `super`. They exist solely to satisfy the object-safe [`super::Migration`] trait so the
//! registry can hold `Box<dyn Migration>` values.

use super::{
    MigrateError, Migration, MigrationResult, migrate_a2a_card_trust_config,
    migrate_a2a_server_remove_inert_fields, migrate_acp_auth_clients_config,
    migrate_acp_ide_mcp_config, migrate_acp_model_keys, migrate_acp_network_auto_approve,
    migrate_acp_subagents_config, migrate_agent_budget_hint, migrate_agent_retry_to_tools_retry,
    migrate_agent_time_reminder, migrate_agents_delegation_mode, migrate_agents_instructions,
    migrate_agents_max_spawns_per_session, migrate_agents_peer_messaging_config,
    migrate_autodream_config, migrate_caveman_config, migrate_claude_compaction_trigger,
    migrate_claude_speed, migrate_cocoon_provider_notice, migrate_cocoon_show_balance,
    migrate_compression_predictor_config, migrate_correction_confidence_calibration,
    migrate_database_url, migrate_deep_link_config, migrate_durable_config,
    migrate_durable_hwm_advisory, migrate_durable_key_rotation, migrate_durable_shared_db,
    migrate_durable_stale_running_after_secs, migrate_egress_config, migrate_embed_provider_rename,
    migrate_eval_model_to_provider, migrate_fidelity_timeout_defaults, migrate_five_signal_config,
    migrate_focus_auto_consolidate_min_window, migrate_forgetting_config, migrate_goals_auto_check,
    migrate_goals_config, migrate_hooks_permission_denied_config,
    migrate_hooks_turn_complete_config, migrate_integrity_config, migrate_interaction_config,
    migrate_knowledge_config, migrate_llm_stream_limits, migrate_magic_docs_config,
    migrate_mcp_elicitation_config, migrate_mcp_max_connect_attempts, migrate_mcp_media_config,
    migrate_mcp_oauth_client_config, migrate_mcp_retry_and_tool_timeout, migrate_mcp_trust_levels,
    migrate_memory_consent_gate_config, migrate_memory_context_layout, migrate_memory_graph_config,
    migrate_memory_graph_recall_include_imported, migrate_memory_hebbian_config,
    migrate_memory_hebbian_consolidation_config, migrate_memory_hebbian_spread_config,
    migrate_memory_persona_config, migrate_memory_reasoning_config,
    migrate_memory_reasoning_judge_config, migrate_memory_retrieval_config,
    migrate_memory_retrieval_query_bias, migrate_memory_store_config,
    migrate_memory_store_max_namespace_rows, migrate_memory_type_aware_compose_config,
    migrate_microcompact_config, migrate_nli_config, migrate_orchestration_asset_sensitivity,
    migrate_orchestration_command_config, migrate_orchestration_ensemble,
    migrate_orchestration_idle_timeout, migrate_orchestration_orchestrator_provider,
    migrate_orchestration_persistence, migrate_orchestration_whole_plan_verifier_timeout,
    migrate_otel_filter, migrate_overflow_max_per_call_override, migrate_pii_filter_names,
    migrate_pii_ner_max_bytes, migrate_pii_wizard_opt_out, migrate_planner_max_tokens_default,
    migrate_planner_model_to_provider, migrate_plugins_reputation_config,
    migrate_policy_provider_and_utility_window, migrate_provider_max_concurrent,
    migrate_qdrant_api_key, migrate_qdrant_timeout_secs, migrate_quality_config,
    migrate_rate_limit_advisory, migrate_retired_claude_sonnet_model, migrate_sandbox_config,
    migrate_sandbox_egress_filter, migrate_scheduler_daemon_config, migrate_search_config,
    migrate_secret_masking_config, migrate_security_provider_refs, migrate_serve_config,
    migrate_session_persist_provider_overrides, migrate_session_persistence_config,
    migrate_session_provider_persistence, migrate_session_recap_config,
    migrate_session_resume_config, migrate_shadow_sentinel_config,
    migrate_shell_checkpoints_config, migrate_shell_risk_chain_window_turns,
    migrate_shell_transactional, migrate_skill_state_config, migrate_skill_trust_require_check,
    migrate_skills_registry, migrate_stt_to_provider, migrate_supervisor_config,
    migrate_telegram_allowed_user_ids, migrate_telegram_expandable_blockquote_config,
    migrate_telemetry_config, migrate_tools_compression_config, migrate_trace_metadata,
    migrate_trajectory_inheritance_factor, migrate_trajectory_tool_pairs, migrate_tui_delights,
    migrate_tui_mouse, migrate_tui_panel_sizing, migrate_tui_theme_config,
    migrate_tui_theme_defaults, migrate_unattended_confirmation, migrate_utility_high_gain_tools,
    migrate_vigil_config, migrate_worktree_config, migrate_worktree_git_timeout,
    migrate_worktree_quota_fields,
};

// ── Wrapper structs for all 73 sequential migration steps ───────────────────────────────────────

pub(super) struct MigrateSttToProvider;
impl Migration for MigrateSttToProvider {
    fn name(&self) -> &'static str {
        "migrate_stt_to_provider"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_stt_to_provider(toml_src)
    }
}

pub(super) struct MigratePlannerModelToProvider;
impl Migration for MigratePlannerModelToProvider {
    fn name(&self) -> &'static str {
        "migrate_planner_model_to_provider"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_planner_model_to_provider(toml_src)
    }
}

pub(super) struct MigrateMcpTrustLevels;
impl Migration for MigrateMcpTrustLevels {
    fn name(&self) -> &'static str {
        "migrate_mcp_trust_levels"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_mcp_trust_levels(toml_src)
    }
}

pub(super) struct MigrateAgentRetryToToolsRetry;
impl Migration for MigrateAgentRetryToToolsRetry {
    fn name(&self) -> &'static str {
        "migrate_agent_retry_to_tools_retry"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_agent_retry_to_tools_retry(toml_src)
    }
}

pub(super) struct MigrateDatabaseUrl;
impl Migration for MigrateDatabaseUrl {
    fn name(&self) -> &'static str {
        "migrate_database_url"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_database_url(toml_src)
    }
}

pub(super) struct MigrateShellTransactional;
impl Migration for MigrateShellTransactional {
    fn name(&self) -> &'static str {
        "migrate_shell_transactional"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_shell_transactional(toml_src)
    }
}

pub(super) struct MigrateAgentBudgetHint;
impl Migration for MigrateAgentBudgetHint {
    fn name(&self) -> &'static str {
        "migrate_agent_budget_hint"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_agent_budget_hint(toml_src)
    }
}

pub(super) struct MigrateAgentTimeReminder;
impl Migration for MigrateAgentTimeReminder {
    fn name(&self) -> &'static str {
        "migrate_agent_time_reminder"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_agent_time_reminder(toml_src)
    }
}

pub(super) struct MigrateForgettingConfig;
impl Migration for MigrateForgettingConfig {
    fn name(&self) -> &'static str {
        "migrate_forgetting_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_forgetting_config(toml_src)
    }
}

pub(super) struct MigrateCompressionPredictorConfig;
impl Migration for MigrateCompressionPredictorConfig {
    fn name(&self) -> &'static str {
        "migrate_compression_predictor_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_compression_predictor_config(toml_src)
    }
}

pub(super) struct MigrateMicrocompactConfig;
impl Migration for MigrateMicrocompactConfig {
    fn name(&self) -> &'static str {
        "migrate_microcompact_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_microcompact_config(toml_src)
    }
}

pub(super) struct MigrateAutodreamConfig;
impl Migration for MigrateAutodreamConfig {
    fn name(&self) -> &'static str {
        "migrate_autodream_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_autodream_config(toml_src)
    }
}

pub(super) struct MigrateMagicDocsConfig;
impl Migration for MigrateMagicDocsConfig {
    fn name(&self) -> &'static str {
        "migrate_magic_docs_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_magic_docs_config(toml_src)
    }
}

pub(super) struct MigrateTelemetryConfig;
impl Migration for MigrateTelemetryConfig {
    fn name(&self) -> &'static str {
        "migrate_telemetry_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_telemetry_config(toml_src)
    }
}

pub(super) struct MigrateSupervisorConfig;
impl Migration for MigrateSupervisorConfig {
    fn name(&self) -> &'static str {
        "migrate_supervisor_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_supervisor_config(toml_src)
    }
}

pub(super) struct MigrateOtelFilter;
impl Migration for MigrateOtelFilter {
    fn name(&self) -> &'static str {
        "migrate_otel_filter"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_otel_filter(toml_src)
    }
}

pub(super) struct MigrateEgressConfig;
impl Migration for MigrateEgressConfig {
    fn name(&self) -> &'static str {
        "migrate_egress_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_egress_config(toml_src)
    }
}

pub(super) struct MigrateSearchConfig;
impl Migration for MigrateSearchConfig {
    fn name(&self) -> &'static str {
        "migrate_search_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_search_config(toml_src)
    }
}

pub(super) struct MigrateVigilConfig;
impl Migration for MigrateVigilConfig {
    fn name(&self) -> &'static str {
        "migrate_vigil_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_vigil_config(toml_src)
    }
}

pub(super) struct MigrateSandboxConfig;
impl Migration for MigrateSandboxConfig {
    fn name(&self) -> &'static str {
        "migrate_sandbox_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_sandbox_config(toml_src)
    }
}

pub(super) struct MigrateSandboxEgressFilter;
impl Migration for MigrateSandboxEgressFilter {
    fn name(&self) -> &'static str {
        "migrate_sandbox_egress_filter"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_sandbox_egress_filter(toml_src)
    }
}

pub(super) struct MigrateOrchestrationPersistence;
impl Migration for MigrateOrchestrationPersistence {
    fn name(&self) -> &'static str {
        "migrate_orchestration_persistence"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_orchestration_persistence(toml_src)
    }
}

pub(super) struct MigrateSessionRecapConfig;
impl Migration for MigrateSessionRecapConfig {
    fn name(&self) -> &'static str {
        "migrate_session_recap_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_session_recap_config(toml_src)
    }
}

pub(super) struct MigrateMcpElicitationConfig;
impl Migration for MigrateMcpElicitationConfig {
    fn name(&self) -> &'static str {
        "migrate_mcp_elicitation_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_mcp_elicitation_config(toml_src)
    }
}

pub(super) struct MigrateQualityConfig;
impl Migration for MigrateQualityConfig {
    fn name(&self) -> &'static str {
        "migrate_quality_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_quality_config(toml_src)
    }
}

pub(super) struct MigrateAcpSubagentsConfig;
impl Migration for MigrateAcpSubagentsConfig {
    fn name(&self) -> &'static str {
        "migrate_acp_subagents_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_acp_subagents_config(toml_src)
    }
}

pub(super) struct MigrateHooksPermissionDeniedConfig;
impl Migration for MigrateHooksPermissionDeniedConfig {
    fn name(&self) -> &'static str {
        "migrate_hooks_permission_denied_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_hooks_permission_denied_config(toml_src)
    }
}

pub(super) struct MigrateMemoryGraph;
impl Migration for MigrateMemoryGraph {
    fn name(&self) -> &'static str {
        "migrate_memory_graph_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_graph_config(toml_src)
    }
}

pub(super) struct MigrateSchedulerDaemon;
impl Migration for MigrateSchedulerDaemon {
    fn name(&self) -> &'static str {
        "migrate_scheduler_daemon_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_scheduler_daemon_config(toml_src)
    }
}

pub(super) struct MigrateMemoryRetrieval;
impl Migration for MigrateMemoryRetrieval {
    fn name(&self) -> &'static str {
        "migrate_memory_retrieval_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_retrieval_config(toml_src)
    }
}

pub(super) struct MigrateMemoryReasoning;
impl Migration for MigrateMemoryReasoning {
    fn name(&self) -> &'static str {
        "migrate_memory_reasoning_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_reasoning_config(toml_src)
    }
}

pub(super) struct MigrateMemoryReasoningJudge;
impl Migration for MigrateMemoryReasoningJudge {
    fn name(&self) -> &'static str {
        "migrate_memory_reasoning_judge_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_reasoning_judge_config(toml_src)
    }
}

pub(super) struct MigrateMemoryHebbian;
impl Migration for MigrateMemoryHebbian {
    fn name(&self) -> &'static str {
        "migrate_memory_hebbian_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_hebbian_config(toml_src)
    }
}

pub(super) struct MigrateMemoryHebbianConsolidation;
impl Migration for MigrateMemoryHebbianConsolidation {
    fn name(&self) -> &'static str {
        "migrate_memory_hebbian_consolidation_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_hebbian_consolidation_config(toml_src)
    }
}

pub(super) struct MigrateMemoryHebbianSpread;
impl Migration for MigrateMemoryHebbianSpread {
    fn name(&self) -> &'static str {
        "migrate_memory_hebbian_spread_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_hebbian_spread_config(toml_src)
    }
}

pub(super) struct MigrateHooksTurnComplete;
impl Migration for MigrateHooksTurnComplete {
    fn name(&self) -> &'static str {
        "migrate_hooks_turn_complete_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_hooks_turn_complete_config(toml_src)
    }
}

pub(super) struct MigrateFocusAutoConsolidateMinWindow;
impl Migration for MigrateFocusAutoConsolidateMinWindow {
    fn name(&self) -> &'static str {
        "migrate_focus_auto_consolidate_min_window"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_focus_auto_consolidate_min_window(toml_src)
    }
}

pub(super) struct MigrateSessionProviderPersistence;
impl Migration for MigrateSessionProviderPersistence {
    fn name(&self) -> &'static str {
        "migrate_session_provider_persistence"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_session_provider_persistence(toml_src)
    }
}

pub(super) struct MigrateMemoryRetrievalQueryBias;
impl Migration for MigrateMemoryRetrievalQueryBias {
    fn name(&self) -> &'static str {
        "migrate_memory_retrieval_query_bias"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_retrieval_query_bias(toml_src)
    }
}

pub(super) struct MigrateMemoryPersonaConfig;
impl Migration for MigrateMemoryPersonaConfig {
    fn name(&self) -> &'static str {
        "migrate_memory_persona_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_persona_config(toml_src)
    }
}

pub(super) struct MigrateQdrantApiKey;
impl Migration for MigrateQdrantApiKey {
    fn name(&self) -> &'static str {
        "migrate_qdrant_api_key"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_qdrant_api_key(toml_src)
    }
}

pub(super) struct MigrateMcpMaxConnectAttempts;
impl Migration for MigrateMcpMaxConnectAttempts {
    fn name(&self) -> &'static str {
        "migrate_mcp_max_connect_attempts"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_mcp_max_connect_attempts(toml_src)
    }
}

pub(super) struct MigrateGoalsConfig;
impl Migration for MigrateGoalsConfig {
    fn name(&self) -> &'static str {
        "migrate_goals_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_goals_config(toml_src)
    }
}

pub(super) struct MigrateToolsCompressionConfig;
impl Migration for MigrateToolsCompressionConfig {
    fn name(&self) -> &'static str {
        "migrate_tools_compression_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_tools_compression_config(toml_src)
    }
}

pub(super) struct MigrateOrchestratorProvider;
impl Migration for MigrateOrchestratorProvider {
    fn name(&self) -> &'static str {
        "migrate_orchestrator_provider"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_orchestration_orchestrator_provider(toml_src)
    }
}

pub(super) struct MigrateProviderMaxConcurrent;
impl Migration for MigrateProviderMaxConcurrent {
    fn name(&self) -> &'static str {
        "migrate_provider_max_concurrent"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_provider_max_concurrent(toml_src)
    }
}

pub(super) struct MigrateGonkagateToGonka;
impl Migration for MigrateGonkagateToGonka {
    fn name(&self) -> &'static str {
        "migrate_gonkagate_to_gonka"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        Ok(super::migrate_gonkagate_to_gonka(toml_src))
    }
}

pub(super) struct MigrateCocoonProviderNotice;
impl Migration for MigrateCocoonProviderNotice {
    fn name(&self) -> &'static str {
        "migrate_cocoon_provider_notice"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_cocoon_provider_notice(toml_src)
    }
}

pub(super) struct MigrateTraceMetadata;
impl Migration for MigrateTraceMetadata {
    fn name(&self) -> &'static str {
        "migrate_trace_metadata"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_trace_metadata(toml_src)
    }
}

pub(super) struct MigrateFiveSignalConfig;
impl Migration for MigrateFiveSignalConfig {
    fn name(&self) -> &'static str {
        "migrate_five_signal_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_five_signal_config(toml_src)
    }
}

pub(super) struct MigrateEmbedProviderRename;
impl Migration for MigrateEmbedProviderRename {
    fn name(&self) -> &'static str {
        "migrate_embed_provider_rename"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_embed_provider_rename(toml_src)
    }
}

pub(super) struct MigrateMcpRetryAndToolTimeout;
impl Migration for MigrateMcpRetryAndToolTimeout {
    fn name(&self) -> &'static str {
        "migrate_mcp_retry_and_tool_timeout"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_mcp_retry_and_tool_timeout(toml_src)
    }
}

pub(super) struct MigrateFidelityTimeoutDefaults;
impl Migration for MigrateFidelityTimeoutDefaults {
    fn name(&self) -> &'static str {
        "migrate_fidelity_timeout_defaults"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_fidelity_timeout_defaults(toml_src)
    }
}

pub(super) struct MigrateSessionPersistProviderOverrides;
impl Migration for MigrateSessionPersistProviderOverrides {
    fn name(&self) -> &'static str {
        "migrate_session_persist_provider_overrides"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_session_persist_provider_overrides(toml_src)
    }
}

pub(super) struct MigrateCocoonShowBalance;
impl Migration for MigrateCocoonShowBalance {
    fn name(&self) -> &'static str {
        "migrate_cocoon_show_balance"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_cocoon_show_balance(toml_src)
    }
}

pub(super) struct MigrateWorktreeConfig;
impl Migration for MigrateWorktreeConfig {
    fn name(&self) -> &'static str {
        "migrate_worktree_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_worktree_config(toml_src)
    }
}

pub(super) struct MigrateWorktreeGitTimeout;
impl Migration for MigrateWorktreeGitTimeout {
    fn name(&self) -> &'static str {
        "migrate_worktree_git_timeout"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_worktree_git_timeout(toml_src)
    }
}

pub(super) struct MigrateLlmStreamLimits;
impl Migration for MigrateLlmStreamLimits {
    fn name(&self) -> &'static str {
        "migrate_llm_stream_limits"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_llm_stream_limits(toml_src)
    }
}

pub(super) struct MigrateDurableConfig;
impl Migration for MigrateDurableConfig {
    fn name(&self) -> &'static str {
        "migrate_durable_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_durable_config(toml_src)
    }
}

pub(super) struct MigrateEvalModelToProvider;
impl Migration for MigrateEvalModelToProvider {
    fn name(&self) -> &'static str {
        "migrate_eval_model_to_provider"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_eval_model_to_provider(toml_src)
    }
}

pub(super) struct MigrateCavemanConfig;
impl Migration for MigrateCavemanConfig {
    fn name(&self) -> &'static str {
        "migrate_caveman_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_caveman_config(toml_src)
    }
}

pub(super) struct MigrateShellCheckpointsConfig;
impl Migration for MigrateShellCheckpointsConfig {
    fn name(&self) -> &'static str {
        "migrate_shell_checkpoints_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_shell_checkpoints_config(toml_src)
    }
}

pub(super) struct MigrateKnowledgeConfig;
impl Migration for MigrateKnowledgeConfig {
    fn name(&self) -> &'static str {
        "migrate_knowledge_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_knowledge_config(toml_src)
    }
}

pub(super) struct MigrateDeepLinkConfig;
impl Migration for MigrateDeepLinkConfig {
    fn name(&self) -> &'static str {
        "migrate_deep_link_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_deep_link_config(toml_src)
    }
}

pub(super) struct MigrateMemoryGraphRecallIncludeImported;
impl Migration for MigrateMemoryGraphRecallIncludeImported {
    fn name(&self) -> &'static str {
        "migrate_memory_graph_recall_include_imported"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_graph_recall_include_imported(toml_src)
    }
}

pub(super) struct MigratePolicyProviderAndUtilityWindow;
impl Migration for MigratePolicyProviderAndUtilityWindow {
    fn name(&self) -> &'static str {
        "migrate_policy_provider_and_utility_window"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_policy_provider_and_utility_window(toml_src)
    }
}

pub(super) struct MigrateTuiThemeConfig;
impl Migration for MigrateTuiThemeConfig {
    fn name(&self) -> &'static str {
        "migrate_tui_theme_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_tui_theme_config(toml_src)
    }
}

pub(super) struct MigrateTuiThemeDefaults;
impl Migration for MigrateTuiThemeDefaults {
    fn name(&self) -> &'static str {
        "migrate_tui_theme_defaults"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_tui_theme_defaults(toml_src)
    }
}

pub(super) struct MigrateTuiDelights;
impl Migration for MigrateTuiDelights {
    fn name(&self) -> &'static str {
        "migrate_tui_delights"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_tui_delights(toml_src)
    }
}

/// Step 68 — add `mouse = false` advisory comment under `[tui]` (#5103).
pub(super) struct MigrateTuiMouse;
impl Migration for MigrateTuiMouse {
    fn name(&self) -> &'static str {
        "migrate_tui_mouse"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_tui_mouse(toml_src)
    }
}

/// Step 69 — add `default_asset_sensitivity` advisory comment under `[orchestration]` (spec-068, #3934).
pub(super) struct MigrateOrchestrationAssetSensitivity;
impl Migration for MigrateOrchestrationAssetSensitivity {
    fn name(&self) -> &'static str {
        "migrate_orchestration_asset_sensitivity"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_orchestration_asset_sensitivity(toml_src)
    }
}

/// Step 78 — add a commented-out `[skills.registry]` advisory block (spec-045, #5869).
pub(super) struct MigrateSkillsRegistry;
impl Migration for MigrateSkillsRegistry {
    fn name(&self) -> &'static str {
        "migrate_skills_registry"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_skills_registry(toml_src)
    }
}

/// Step 70 — add session-persistence keys and a `[session.condense]` advisory block
/// (spec-068-session-persistence, #5343).
pub(super) struct MigrateSessionPersistenceConfig;
impl Migration for MigrateSessionPersistenceConfig {
    fn name(&self) -> &'static str {
        "migrate_session_persistence_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_session_persistence_config(toml_src)
    }
}

/// Step 71 — add a `[serve]` advisory block for `zeph serve` (spec-068 §9, #5343).
pub(super) struct MigrateServeConfig;
impl Migration for MigrateServeConfig {
    fn name(&self) -> &'static str {
        "migrate_serve_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_serve_config(toml_src)
    }
}

/// Step 72 — add a `[security.content_isolation.nli]` advisory block for the SONAR NLI
/// entailment check stage (#5438).
pub(super) struct MigrateNliConfig;
impl Migration for MigrateNliConfig {
    fn name(&self) -> &'static str {
        "migrate_nli_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_nli_config(toml_src)
    }
}

/// Step 73 — add a `[security.content_isolation.secret_masking]` advisory block for the PAAC
/// secret placeholder masking registry (#5437).
pub(super) struct MigrateSecretMaskingConfig;
impl Migration for MigrateSecretMaskingConfig {
    fn name(&self) -> &'static str {
        "migrate_secret_masking_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_secret_masking_config(toml_src)
    }
}

/// Step 74 — add a commented `filter_names = false` advisory to an existing active
/// `[security.pii_filter]` table (compensating name-detection heuristic for weak NER-model
/// recall, opt-in by design, #5530).
pub(super) struct MigratePiiFilterNames;
impl Migration for MigratePiiFilterNames {
    fn name(&self) -> &'static str {
        "migrate_pii_filter_names"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_pii_filter_names(toml_src)
    }
}

/// Step 75 — adds a commented `qdrant_timeout_secs = 10` advisory under `[memory]`.
pub(super) struct MigrateQdrantTimeoutSecs;
impl Migration for MigrateQdrantTimeoutSecs {
    fn name(&self) -> &'static str {
        "migrate_qdrant_timeout_secs"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_qdrant_timeout_secs(toml_src)
    }
}

/// Step 76 — adds a commented `high_gain_tools = []` advisory under `[tools.utility]` (#5659).
pub(super) struct MigrateUtilityHighGainTools;
impl Migration for MigrateUtilityHighGainTools {
    fn name(&self) -> &'static str {
        "migrate_utility_high_gain_tools"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_utility_high_gain_tools(toml_src)
    }
}

/// Step 77 — adds a commented `[[acp.auth_clients]]` advisory block (#5868).
pub(super) struct MigrateAcpAuthClientsConfig;
impl Migration for MigrateAcpAuthClientsConfig {
    fn name(&self) -> &'static str {
        "migrate_acp_auth_clients_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_acp_auth_clients_config(toml_src)
    }
}

/// Step 79 — adds a commented `shared_db = false` advisory to an existing active `[durable]`
/// table (INV-8 `encryption_gate`, #5996).
pub(super) struct MigrateDurableSharedDb;
impl Migration for MigrateDurableSharedDb {
    fn name(&self) -> &'static str {
        "migrate_durable_shared_db"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_durable_shared_db(toml_src)
    }
}

/// Step 80 — adds a commented `require_integrity_check_on_promote = true` advisory to an
/// existing active `[skills.trust]` table (#6087).
pub(super) struct MigrateSkillTrustRequireCheck;
impl Migration for MigrateSkillTrustRequireCheck {
    fn name(&self) -> &'static str {
        "migrate_skill_trust_require_check"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_skill_trust_require_check(toml_src)
    }
}

/// Step 81 — adds a commented `[security.shadow_sentinel]` advisory block (spec 050, #5934).
pub(super) struct MigrateShadowSentinelConfig;
impl Migration for MigrateShadowSentinelConfig {
    fn name(&self) -> &'static str {
        "migrate_shadow_sentinel_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_shadow_sentinel_config(toml_src)
    }
}

/// Step 82 — adds a commented `[a2a_client]` `card_trust_policy`/`trusted_agent_keys`
/// advisory block (A2A Agent Card signature verification, #5928).
pub(super) struct MigrateA2aCardTrustConfig;
impl Migration for MigrateA2aCardTrustConfig {
    fn name(&self) -> &'static str {
        "migrate_a2a_card_trust_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_a2a_card_trust_config(toml_src)
    }
}

/// Step 83 — adds commented `max_worktrees`/`disk_quota_mb`/`auto_reconcile_secs`/
/// `reconcile_on_startup` fields to an existing active `[worktree]` table (#5924).
pub(super) struct MigrateWorktreeQuotaFields;
impl Migration for MigrateWorktreeQuotaFields {
    fn name(&self) -> &'static str {
        "migrate_worktree_quota_fields"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_worktree_quota_fields(toml_src)
    }
}

/// Step 84 — drops the inert `require_tls`/`ssrf_protection` keys from an existing active
/// `[a2a]` table (#5885).
pub(super) struct MigrateA2aServerRemoveInertFields;
impl Migration for MigrateA2aServerRemoveInertFields {
    fn name(&self) -> &'static str {
        "migrate_a2a_server_remove_inert_fields"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_a2a_server_remove_inert_fields(toml_src)
    }
}

/// Step 85 — adds a commented `[memory.type_aware_compose]` advisory block for `MemGuard`
/// type-aware retrieval composition (spec 004-16, #6086).
pub(super) struct MigrateMemoryTypeAwareCompose;
impl Migration for MigrateMemoryTypeAwareCompose {
    fn name(&self) -> &'static str {
        "migrate_memory_type_aware_compose_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_type_aware_compose_config(toml_src)
    }
}

/// Step 86 — adds a commented `[orchestration.ensemble]` advisory block for ORCH-style
/// deterministic verifier ensemble-merge (spec 073, #6232).
pub(super) struct MigrateOrchestrationEnsemble;
impl Migration for MigrateOrchestrationEnsemble {
    fn name(&self) -> &'static str {
        "migrate_orchestration_ensemble"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_orchestration_ensemble(toml_src)
    }
}

/// Step 87 — adds a commented `stale_running_after_secs = 3600` advisory to an existing active
/// `[durable.retention]` table that predates the crash-orphan sweep (spec-064, #6254).
pub(super) struct MigrateDurableStaleRunningAfterSecs;
impl Migration for MigrateDurableStaleRunningAfterSecs {
    fn name(&self) -> &'static str {
        "migrate_durable_stale_running_after_secs"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_durable_stale_running_after_secs(toml_src)
    }
}

/// Step 88 — adds a `default_idle_timeout_secs` advisory comment under `[orchestration]`
/// (spec-075-orchestration-node-control-parity, #6021).
pub(super) struct MigrateOrchestrationIdleTimeout;
impl Migration for MigrateOrchestrationIdleTimeout {
    fn name(&self) -> &'static str {
        "migrate_orchestration_idle_timeout"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_orchestration_idle_timeout(toml_src)
    }
}

/// Step 89 — adds `media_passthrough = false` to existing `[[mcp.servers]]` entries and a
/// commented `[mcp.media]` advisory block, for configs that predate MCP image passthrough
/// (spec-072, #6241).
pub(super) struct MigrateMcpMediaConfig;
impl Migration for MigrateMcpMediaConfig {
    fn name(&self) -> &'static str {
        "migrate_mcp_media_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_mcp_media_config(toml_src)
    }
}

/// Step 90 — adds a commented `max_per_call_override = 131072` advisory under
/// `[tools.overflow]` (#3079).
pub(super) struct MigrateOverflowMaxPerCallOverride;
impl Migration for MigrateOverflowMaxPerCallOverride {
    fn name(&self) -> &'static str {
        "migrate_overflow_max_per_call_override"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_overflow_max_per_call_override(toml_src)
    }
}

/// Step 91 — adds a commented `[orchestration.command]` advisory block for Command-style
/// dynamic task handoff (spec-080, #6363).
pub(super) struct MigrateOrchestrationCommandConfig;
impl Migration for MigrateOrchestrationCommandConfig {
    fn name(&self) -> &'static str {
        "migrate_orchestration_command_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_orchestration_command_config(toml_src)
    }
}

/// Step 92 — adds a commented `[memory.store]` advisory block for the generic
/// cross-thread key-value store (spec-080, #6363).
pub(super) struct MigrateMemoryStoreConfig;
impl Migration for MigrateMemoryStoreConfig {
    fn name(&self) -> &'static str {
        "migrate_memory_store_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_store_config(toml_src)
    }
}

/// Step 93 — adds a `whole_plan_verifier_timeout_secs` advisory comment under
/// `[orchestration]` (#6379).
pub(super) struct MigrateOrchestrationWholePlanVerifierTimeout;
impl Migration for MigrateOrchestrationWholePlanVerifierTimeout {
    fn name(&self) -> &'static str {
        "migrate_orchestration_whole_plan_verifier_timeout"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_orchestration_whole_plan_verifier_timeout(toml_src)
    }
}

/// Step 94 — adds a commented `[session.resume]` advisory block for the resume-visibility
/// banner and `/history` bound (spec-068 §13, §18, #6420).
pub(super) struct MigrateSessionResumeConfig;
impl Migration for MigrateSessionResumeConfig {
    fn name(&self) -> &'static str {
        "migrate_session_resume_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_session_resume_config(toml_src)
    }
}

/// Step 97 — inserts an active `key_id = 0` into an existing `[durable]` table that lacks it
/// (AEAD payload-key rotation, #6447).
pub(super) struct MigrateDurableKeyRotation;
impl Migration for MigrateDurableKeyRotation {
    fn name(&self) -> &'static str {
        "migrate_durable_key_rotation"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_durable_key_rotation(toml_src)
    }
}

/// Step 98 — adds a commented `[plugins.reputation]` advisory block for the install-time
/// name-similarity/typosquat check (spec-043, #5864).
pub(super) struct MigratePluginsReputationConfig;
impl Migration for MigratePluginsReputationConfig {
    fn name(&self) -> &'static str {
        "migrate_plugins_reputation_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_plugins_reputation_config(toml_src)
    }
}

/// Step 99 — adds a documentation-only advisory comment to an existing active `[durable]` table
/// noting that row-HMAC + high-water-mark tamper-evidence (issue #6360) is unconditional, not a
/// new opt-in toggle.
pub(super) struct MigrateDurableHwmAdvisory;
impl Migration for MigrateDurableHwmAdvisory {
    fn name(&self) -> &'static str {
        "migrate_durable_hwm_advisory"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_durable_hwm_advisory(toml_src)
    }
}

/// Step 100 — adds a commented `[integrity]` advisory block for vault-anchor
/// downgrade-resistance (issue #6449).
pub(super) struct MigrateIntegrityConfig;
impl Migration for MigrateIntegrityConfig {
    fn name(&self) -> &'static str {
        "migrate_integrity_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_integrity_config(toml_src)
    }
}

/// Step 101 — adds a commented `[security.rate_limit]` advisory block; purely documentary,
/// the tool rate limiter already defaults to enabled at the struct-default level (#6469).
pub(super) struct MigrateRateLimitAdvisory;
impl Migration for MigrateRateLimitAdvisory {
    fn name(&self) -> &'static str {
        "migrate_rate_limit_advisory"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_rate_limit_advisory(toml_src)
    }
}

/// Step 102 — insert an active `delegation_mode = "proactive"` value into an existing
/// `[agents]` table with `enabled = true` and no `delegation_mode` key (spec
/// `042-subagent-delegation-mode-parity` FR-010, issue #5857).
pub(super) struct MigrateAgentsDelegationMode;
impl Migration for MigrateAgentsDelegationMode {
    fn name(&self) -> &'static str {
        "migrate_agents_delegation_mode"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_agents_delegation_mode(toml_src)
    }
}

/// Step 103 — adds a commented `[memory.consent_gate]` advisory block for the write-time
/// memory-consent gate (issue #6490, `MemGhost`).
pub(super) struct MigrateMemoryConsentGateConfig;
impl Migration for MigrateMemoryConsentGateConfig {
    fn name(&self) -> &'static str {
        "migrate_memory_consent_gate_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_consent_gate_config(toml_src)
    }
}

/// Step 104 — adds an `expandable_blockquote_min_lines` advisory comment to an existing
/// active `[telegram]` table (spec 007-3-telegram-rich-text, issue #6541).
pub(super) struct MigrateTelegramExpandableBlockquoteConfig;
impl Migration for MigrateTelegramExpandableBlockquoteConfig {
    fn name(&self) -> &'static str {
        "migrate_telegram_expandable_blockquote_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_telegram_expandable_blockquote_config(toml_src)
    }
}

/// Step 105 — insert an active `max_spawns_per_session = 100` value into an existing
/// `[agents]` table with `enabled = true` and no `max_spawns_per_session` key (issue #6545).
pub(super) struct MigrateAgentsMaxSpawnsPerSession;
impl Migration for MigrateAgentsMaxSpawnsPerSession {
    fn name(&self) -> &'static str {
        "migrate_agents_max_spawns_per_session"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_agents_max_spawns_per_session(toml_src)
    }
}

/// Step 106 — add `risk_chain_window_turns` advisory comment to `[tools.shell]` for
/// `RiskChainAccumulator`'s cross-turn multi-step chain detection (issue #6603).
pub(super) struct MigrateShellRiskChainWindowTurns;
impl Migration for MigrateShellRiskChainWindowTurns {
    fn name(&self) -> &'static str {
        "migrate_shell_risk_chain_window_turns"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_shell_risk_chain_window_turns(toml_src)
    }
}

/// Step 107 — add `panel_sizing = "auto"` advisory comment under `[tui]` (issue #6675).
pub(super) struct MigrateTuiPanelSizing;
impl Migration for MigrateTuiPanelSizing {
    fn name(&self) -> &'static str {
        "migrate_tui_panel_sizing"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_tui_panel_sizing(toml_src)
    }
}

/// Step 108 — add an `[agents.peer_messaging]` advisory block for live inter-sub-agent
/// messaging (spec `087-subagent-peer-messaging`, issue #5871).
pub(super) struct MigrateAgentsPeerMessagingConfig;
impl Migration for MigrateAgentsPeerMessagingConfig {
    fn name(&self) -> &'static str {
        "migrate_agents_peer_messaging_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_agents_peer_messaging_config(toml_src)
    }
}

/// Step 109 — insert an active `max_namespace_rows = 256` value into an existing active
/// `[memory.store]` table that lacks it (issue #6774).
pub(super) struct MigrateMemoryStoreMaxNamespaceRows;
impl Migration for MigrateMemoryStoreMaxNamespaceRows {
    fn name(&self) -> &'static str {
        "migrate_memory_store_max_namespace_rows"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_store_max_namespace_rows(toml_src)
    }
}

/// Step 110 — add an advisory `server_compaction_trigger_tokens` hint to Claude provider
/// entries with `server_compaction = true`.
pub(super) struct MigrateClaudeCompactionTrigger;
impl Migration for MigrateClaudeCompactionTrigger {
    fn name(&self) -> &'static str {
        "migrate_claude_compaction_trigger"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_claude_compaction_trigger(toml_src)
    }
}

/// Step 111 — add a `[memory]` `context_layout` advisory block (spec 088, issue #6846).
pub(super) struct MigrateMemoryContextLayout;
impl Migration for MigrateMemoryContextLayout {
    fn name(&self) -> &'static str {
        "migrate_memory_context_layout"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_memory_context_layout(toml_src)
    }
}

/// Step 112 — add an advisory `[skills.state]` block (spec 086, issue #6766).
pub(super) struct MigrateSkillStateConfig;
impl Migration for MigrateSkillStateConfig {
    fn name(&self) -> &'static str {
        "migrate_skill_state_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_skill_state_config(toml_src)
    }
}

/// Step 113 — add an advisory `correction_confidence_calibration` line under `[skills.learning]`
/// (spec 054, issue #6880).
pub(super) struct MigrateCorrectionConfidenceCalibration;
impl Migration for MigrateCorrectionConfidenceCalibration {
    fn name(&self) -> &'static str {
        "migrate_correction_confidence_calibration"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_correction_confidence_calibration(toml_src)
    }
}

/// Step 114 — add an advisory `auto_check` line under `[goals]` (spec 089, issue #6881).
pub(super) struct MigrateGoalsAutoCheck;
impl Migration for MigrateGoalsAutoCheck {
    fn name(&self) -> &'static str {
        "migrate_goals_auto_check"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_goals_auto_check(toml_src)
    }
}

/// Step 115 — add advisory `allowed_user_ids` / `allowed_bot_ids` lines under `[telegram]`
/// (spec 007-channels, issue #7036).
pub(super) struct MigrateTelegramAllowedUserIds;
impl Migration for MigrateTelegramAllowedUserIds {
    fn name(&self) -> &'static str {
        "migrate_telegram_allowed_user_ids"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_telegram_allowed_user_ids(toml_src)
    }
}

/// Step 117 — adds a commented `[acp.ide_mcp]` grants and cap block (#7081, #7082).
pub(super) struct MigrateAcpIdeMcpConfig;
impl Migration for MigrateAcpIdeMcpConfig {
    fn name(&self) -> &'static str {
        "migrate_acp_ide_mcp_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_acp_ide_mcp_config(toml_src)
    }
}

/// Step 116 — add an advisory `speed` hint to Claude `[[llm.providers]]` entries
/// (spec 003-llm-providers, issue #7032).
pub(super) struct MigrateClaudeSpeed;
impl Migration for MigrateClaudeSpeed {
    fn name(&self) -> &'static str {
        "migrate_claude_speed"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_claude_speed(toml_src)
    }
}

/// Step 118 — add advisory `[tools.ask_user]` and `[llm.cache_keepalive]` blocks
/// (specs 090 / 091).
pub(super) struct MigrateInteractionConfig;
impl Migration for MigrateInteractionConfig {
    fn name(&self) -> &'static str {
        "migrate_interaction_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_interaction_config(toml_src)
    }
}

/// Step 119 — rewrite the retired `claude-sonnet-4-5-20250929` model id in Claude
/// `[[llm.providers]]` entries to `claude-sonnet-5-6` (#7094).
pub(super) struct MigrateRetiredClaudeSonnetModel;
impl Migration for MigrateRetiredClaudeSonnetModel {
    fn name(&self) -> &'static str {
        "migrate_retired_claude_sonnet_model"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_retired_claude_sonnet_model(toml_src)
    }
}

/// Step 120 — add an advisory `instructions = "inherit"` line under an active `[agents]`
/// table (#7157).
pub(super) struct MigrateAgentsInstructions;
impl Migration for MigrateAgentsInstructions {
    fn name(&self) -> &'static str {
        "migrate_agents_instructions"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_agents_instructions(toml_src)
    }
}

/// Step 121 — rewrite the guardrail, quarantine, NLI and causal IPI provider keys to
/// `[[llm.providers]]` entry names (#7270, #7301).
pub(super) struct MigrateSecurityProviderRefs;
impl Migration for MigrateSecurityProviderRefs {
    fn name(&self) -> &'static str {
        "migrate_security_provider_refs"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_security_provider_refs(toml_src)
    }
}

/// Step 122 — advertise the `[mcp.servers.oauth.client]` table to configs that use MCP OAuth
/// (#6914).
pub(super) struct MigrateMcpOauthClientConfig;
impl Migration for MigrateMcpOauthClientConfig {
    fn name(&self) -> &'static str {
        "migrate_mcp_oauth_client_config"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_mcp_oauth_client_config(toml_src)
    }
}

/// Step 123 — rewrite `[acp] available_models` prefixes from provider types to entry names (#7309).
pub(super) struct MigrateAcpModelKeys;
impl Migration for MigrateAcpModelKeys {
    fn name(&self) -> &'static str {
        "migrate_acp_model_keys"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_acp_model_keys(toml_src)
    }
}

/// Step 124 — comment out the former `[orchestration] planner_max_tokens` default (#7306).
pub(super) struct MigratePlannerMaxTokensDefault;
impl Migration for MigratePlannerMaxTokensDefault {
    fn name(&self) -> &'static str {
        "migrate_planner_max_tokens_default"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_planner_max_tokens_default(toml_src)
    }
}

/// Step 125 — advertise `[[security.trajectory.tool_pairs]]` (#7390).
pub(super) struct MigrateTrajectoryToolPairs;
impl Migration for MigrateTrajectoryToolPairs {
    fn name(&self) -> &'static str {
        "migrate_trajectory_tool_pairs"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_trajectory_tool_pairs(toml_src)
    }
}

/// Step 126 — advertise `[security] unattended_confirmation`.
pub(super) struct MigrateUnattendedConfirmation;
impl Migration for MigrateUnattendedConfirmation {
    fn name(&self) -> &'static str {
        "migrate_unattended_confirmation"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_unattended_confirmation(toml_src)
    }
}

/// Step 127 — remove `[security.trajectory] subagent_inheritance_factor` (#7391).
pub(super) struct MigrateTrajectoryInheritanceFactor;
impl Migration for MigrateTrajectoryInheritanceFactor {
    fn name(&self) -> &'static str {
        "migrate_trajectory_inheritance_factor"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_trajectory_inheritance_factor(toml_src)
    }
}

/// Step 128 — remove the wizard-written `[classifiers] pii_enabled = false` (#7516). Must run
/// before step 129, which renames the key this step recognises such a config by.
pub(super) struct MigratePiiWizardOptOut;
impl Migration for MigratePiiWizardOptOut {
    fn name(&self) -> &'static str {
        "migrate_pii_wizard_opt_out"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_pii_wizard_opt_out(toml_src)
    }
}

/// Step 129 — rename `[classifiers] pii_ner_max_chars` to `pii_ner_max_bytes` (#7053).
pub(super) struct MigratePiiNerMaxBytes;
impl Migration for MigratePiiNerMaxBytes {
    fn name(&self) -> &'static str {
        "migrate_pii_ner_max_bytes"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_pii_ner_max_bytes(toml_src)
    }
}

/// Step 130 — advertise `[acp] network_auto_approve` (#7619).
pub(super) struct MigrateAcpNetworkAutoApprove;
impl Migration for MigrateAcpNetworkAutoApprove {
    fn name(&self) -> &'static str {
        "migrate_acp_network_auto_approve"
    }

    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError> {
        migrate_acp_network_auto_approve(toml_src)
    }
}
