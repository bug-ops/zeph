// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::watch;
use zeph_common::SecurityEventCategory;
use zeph_common::money::Cents;

pub use zeph_llm::{ClassifierMetricsSnapshot, TaskMetricsSnapshot};
pub use zeph_memory::{CategoryScore, ProbeCategory, ProbeVerdict};

/// A single security event record for TUI display.
#[derive(Debug, Clone)]
pub struct SecurityEvent {
    /// Unix timestamp (seconds since epoch).
    pub timestamp: u64,
    pub category: SecurityEventCategory,
    /// Source that triggered the event (e.g., `web_scrape`, `mcp_response`).
    pub source: String,
    /// Short description, capped at 128 chars.
    pub detail: String,
}

impl SecurityEvent {
    #[must_use]
    pub fn new(
        category: SecurityEventCategory,
        source: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        // IMP-1: cap source at 64 chars and strip ASCII control chars.
        let source: String = source
            .into()
            .chars()
            .filter(|c| !c.is_ascii_control())
            .take(64)
            .collect();
        // CR-1: UTF-8 safe truncation using floor_char_boundary (stable since Rust 1.82).
        let detail = detail.into();
        let detail = if detail.len() > 128 {
            format!(
                "{}…",
                zeph_common::text::truncate_to_bytes_ref(
                    &detail,
                    zeph_common::text::ByteLimit::new(127)
                )
            )
        } else {
            detail
        };
        Self {
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            category,
            source,
            detail,
        }
    }
}

/// Ring buffer capacity for security events.
pub const SECURITY_EVENT_CAP: usize = 100;

impl MetricsSnapshot {
    /// Number of loaded MCP tools, derived from [`Self::mcp_tools`].
    #[must_use]
    pub fn mcp_tool_count(&self) -> usize {
        self.mcp_tools.len()
    }

    /// Append `event` to the security-event ring buffer, evicting the oldest at
    /// [`SECURITY_EVENT_CAP`].
    pub fn push_security_event(&mut self, event: SecurityEvent) {
        if self.security_events.len() >= SECURITY_EVENT_CAP {
            self.security_events.pop_front();
        }
        self.security_events.push_back(event);
    }
}

/// Lightweight snapshot of a single task row for TUI display.
///
/// Captured from the task graph on each metrics tick; kept minimal on purpose.
#[derive(Debug, Clone)]
pub struct TaskSnapshotRow {
    pub id: u32,
    pub title: String,
    /// Stringified `TaskStatus` (e.g. `"pending"`, `"running"`, `"completed"`).
    pub status: String,
    pub agent: Option<String>,
    pub duration_ms: u64,
    /// Truncated error message (first 80 chars) when the task failed.
    pub error: Option<String>,
    /// Truncated rejection reason (first 80 chars) when this task emitted a Command-style
    /// handoff (spec-080) whose `goto` was rejected by `dag::try_handoff` — mirrors
    /// `TaskNode::handoff_rejected` (issue #6390). The task itself stays `Completed`
    /// (its own output is preserved); this field surfaces that the *extra* routing intent
    /// was dropped, which previously had no display surface — only logs and the
    /// persisted-but-unsurfaced graph field.
    pub handoff_rejected: Option<String>,
}

/// Lightweight snapshot of a `TaskGraph` for TUI display.
#[derive(Debug, Clone, Default)]
pub struct TaskGraphSnapshot {
    pub graph_id: String,
    pub goal: String,
    /// Stringified `GraphStatus` (e.g. `"created"`, `"running"`, `"completed"`).
    pub status: String,
    pub tasks: Vec<TaskSnapshotRow>,
    pub completed_at: Option<std::time::Instant>,
}

impl TaskGraphSnapshot {
    /// Returns `true` if this snapshot represents a terminal plan that finished
    /// more than 30 seconds ago and should no longer be shown in the TUI.
    #[must_use]
    pub fn is_stale(&self) -> bool {
        self.completed_at
            .is_some_and(|t| t.elapsed().as_secs() > 30)
    }
}

/// Counters for the task orchestration subsystem.
///
/// Always present in [`MetricsSnapshot`]; zero-valued when orchestration is inactive.
#[derive(Debug, Clone, Default)]
pub struct OrchestrationMetrics {
    pub plans_total: u64,
    pub tasks_total: u64,
    pub tasks_completed: u64,
    pub tasks_failed: u64,
    pub tasks_skipped: u64,
    /// Number of times ensemble-verified plan verification fell back to the single-provider
    /// path because fewer than quorum members responded (spec `073-orch-ensemble-merge`).
    /// Always `0` when `[orchestration.ensemble]` is disabled.
    pub ensemble_degraded_total: u64,
    /// `agreement_ratio` from the most recent successfully merged ensemble verification.
    /// `None` until the first ensemble merge completes, or when ensemble verification is
    /// disabled. Telemetry only — never used for `should_replan` (see `MergeOutcome`).
    pub ensemble_last_agreement_ratio: Option<f64>,
    /// Per-member `(name, EMA agreement score, observation count)` snapshot from the
    /// `EnsembleTracker`, for CLI/TUI stats surfacing. Empty when ensemble verification is
    /// disabled or no member has been observed yet.
    pub ensemble_member_stats: Vec<(String, f64, u64)>,
}

#[non_exhaustive]
/// Connection status of a single MCP server for TUI display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerConnectionStatus {
    Connected,
    Failed,
}

/// Per-server MCP status snapshot for TUI display.
#[derive(Debug, Clone)]
pub struct McpServerStatus {
    pub id: String,
    pub status: McpServerConnectionStatus,
    /// Number of tools provided by this server (0 when failed).
    pub tool_count: usize,
    /// Human-readable failure reason. Empty when connected.
    pub error: String,
    /// Number of `input_schema`s dropped for exceeding the sanitizer's recursion depth cap.
    pub input_schemas_dropped: usize,
    /// Number of `output_schema`s dropped for injection or exceeding the depth cap.
    pub output_schemas_dropped: usize,
    /// Number of this server's tools shadowed by an earlier tool with the same `sanitized_id`
    /// (unreachable until the operator disambiguates the ids).
    pub shadowed_tools: usize,
}

/// Read-only, secret-free summary of a single `[[llm.providers]]` entry for the TUI
/// settings view (issue #6024).
///
/// Built by **explicit whitelist-copying** of safe fields from `ProviderEntry` — never
/// by cloning the entry and redacting afterward — so a future secret field added to
/// `ProviderEntry` cannot silently leak through this struct (NFR-002/FR-010 of
/// `/specs/061-tui-settings-editor-parity/spec.md`). Secret-bearing fields
/// (`api_key`, `cocoon_access_hash`, `candle.hf_token`) are intentionally absent.
#[derive(Debug, Clone, Default)]
pub struct ProviderSummary {
    /// Effective provider name (`ProviderEntry::effective_name`).
    pub name: String,
    /// Provider backend type as a lowercase string (e.g. `"claude"`, `"openai"`).
    pub provider_type: String,
    /// Configured model identifier, if any.
    pub model: Option<String>,
    /// API base URL with any embedded userinfo credentials redacted.
    pub base_url: Option<String>,
    /// Configured max output tokens, if any.
    pub max_tokens: Option<u32>,
    /// Configured embedding model, if any.
    pub embedding_model: Option<String>,
    /// Configured STT model, if any.
    pub stt_model: Option<String>,
    /// Whether this entry is the configured default chat provider.
    pub default: bool,
    /// Whether this entry is the currently active provider for the running agent.
    pub active: bool,
}

impl ProviderSummary {
    /// Build the whitelist-copied, secret-free summary list for the settings view.
    ///
    /// Explicitly copies only the safe field whitelist from each `ProviderEntry` rather
    /// than cloning the entry and redacting it afterward, so a future secret field added
    /// to `ProviderEntry` cannot silently leak through this struct — see the type-level
    /// doc for the full rationale. `base_url` has any embedded userinfo credentials
    /// (`https://user:pass@host`) stripped via [`zeph_db::redact_url`].
    ///
    /// `active_provider_name` should already be resolved to the effective active name
    /// (callers typically fall back to the running provider's own name when the config's
    /// `active_provider_name` field is empty, mirroring `provider_cmd.rs`'s own pattern).
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_config::ProviderEntry;
    /// use zeph_core::metrics::ProviderSummary;
    ///
    /// let entry = ProviderEntry {
    ///     name: Some("fast".to_owned()),
    ///     model: Some("gpt-4o-mini".to_owned()),
    ///     default: true,
    ///     api_key: Some("sk-should-never-appear".to_owned()),
    ///     ..ProviderEntry::default()
    /// };
    /// let summaries = ProviderSummary::build_pool(&[entry], "fast");
    /// assert_eq!(summaries[0].name, "fast");
    /// assert!(summaries[0].active);
    /// ```
    #[must_use]
    pub fn build_pool(
        pool: &[zeph_config::ProviderEntry],
        active_provider_name: &str,
    ) -> Arc<[Self]> {
        pool.iter()
            .map(|entry| {
                let name = entry.effective_name();
                let active = name.eq_ignore_ascii_case(active_provider_name);
                Self {
                    provider_type: entry.provider_type.as_str().to_owned(),
                    model: entry.model.clone(),
                    base_url: entry
                        .base_url
                        .as_ref()
                        .map(|u| zeph_db::redact_url(u).unwrap_or_else(|| u.clone())),
                    max_tokens: entry.max_tokens,
                    embedding_model: entry.embedding_model.clone(),
                    stt_model: entry.stt_model.clone(),
                    default: entry.default,
                    active,
                    name,
                }
            })
            .collect()
    }
}

/// Read-only summary of a sub-agent **definition** (template) for the TUI settings
/// view (issue #6024), distinct from a runtime spawned instance ([`SubAgentMetrics`]).
#[derive(Debug, Clone, Default)]
pub struct AgentDefSummary {
    /// Agent definition name.
    pub name: String,
    /// Human-readable description from the definition's frontmatter.
    pub description: String,
    /// Effective model spec as a string (`"inherit"` or a named provider), if any.
    pub model: Option<String>,
    /// Definition source, e.g. `"project/my-agent.md"`.
    pub source: Option<String>,
    /// Stringified memory scope (`"user"`, `"project"`, `"local"`), if any.
    pub memory_scope: Option<String>,
    /// Human-readable summary of the tool access policy (e.g. `"allow: shell, Read"`).
    pub tools_summary: String,
}

impl AgentDefSummary {
    /// Build the summary list for the settings view's Agents tab from the loaded
    /// sub-agent **definitions** (`.zeph/agents/*.md` templates), not runtime instances.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_subagent::SubAgentDef;
    /// use zeph_core::metrics::AgentDefSummary;
    ///
    /// let def = SubAgentDef::for_test("reviewer");
    /// let summaries = AgentDefSummary::build_all(&[def]);
    /// assert_eq!(summaries[0].name, "reviewer");
    /// ```
    #[must_use]
    pub fn build_all(defs: &[zeph_subagent::SubAgentDef]) -> Arc<[Self]> {
        defs.iter().map(Self::from_def).collect()
    }

    fn from_def(def: &zeph_subagent::SubAgentDef) -> Self {
        Self {
            name: def.name.clone(),
            description: def.description.clone(),
            model: def.model.as_ref().map(|m| m.as_str().to_owned()),
            source: def.source.clone(),
            memory_scope: def.memory.map(|scope| {
                match scope {
                    zeph_config::MemoryScope::User => "user",
                    zeph_config::MemoryScope::Project => "project",
                    zeph_config::MemoryScope::Local => "local",
                    // MemoryScope is #[non_exhaustive]; fall back to Debug for any future variant.
                    other => return format!("{other:?}").to_lowercase(),
                }
                .to_owned()
            }),
            tools_summary: tools_summary(&def.tools, &def.disallowed_tools),
        }
    }
}

/// Render a [`zeph_config::ToolPolicy`] plus its extra denylist as a short human-readable
/// string for the settings view (e.g. `"allow: shell, Read (except: Write)"`).
fn tools_summary(policy: &zeph_config::ToolPolicy, disallowed: &[String]) -> String {
    use std::fmt::Write as _;

    let mut summary = match policy {
        zeph_config::ToolPolicy::InheritAll => "inherit all".to_owned(),
        zeph_config::ToolPolicy::AllowList(list) => format!("allow: {}", list.join(", ")),
        zeph_config::ToolPolicy::DenyList(list) => format!("deny: {}", list.join(", ")),
        // ToolPolicy is #[non_exhaustive]; fall back to Debug for any future variant.
        other => format!("{other:?}"),
    };
    if !disallowed.is_empty() {
        let _ = write!(summary, " (except: {})", disallowed.join(", "));
    }
    summary
}

/// Bayesian confidence data for a single skill, used by TUI confidence bar.
#[derive(Debug, Clone, Default)]
pub struct SkillConfidence {
    pub name: String,
    pub posterior: f64,
    pub total_uses: u32,
}

/// Snapshot of a single sub-agent's runtime status.
#[derive(Debug, Clone, Default)]
pub struct SubAgentMetrics {
    pub id: String,
    pub name: String,
    /// Stringified `TaskState`: "working", "completed", "failed", "canceled", etc.
    pub state: String,
    pub turns_used: u32,
    pub max_turns: u32,
    pub background: bool,
    pub elapsed_secs: u64,
    /// Stringified `PermissionMode`: `"default"`, `"accept_edits"`, `"dont_ask"`,
    /// `"bypass_permissions"`, `"plan"`. Empty string when mode is `Default`.
    pub permission_mode: String,
    /// Path to the directory containing this agent's JSONL transcript file.
    /// `None` when transcript writing is disabled for this agent.
    pub transcript_dir: Option<String>,
    /// Tail of recently forwarded, sanitized display lines (issue #6359, FR-005).
    /// Empty unless `agents.forward_transcript = true` and a consumer surface (TUI/`--bare`)
    /// is active — see `SubAgentManager::forwarded_tail`.
    pub live_transcript: Vec<String>,
    /// Queued (undelivered) peer-message count for this sub-agent's mailbox (spec
    /// `087-subagent-peer-messaging`, FR-010) — see `SubAgentManager::mailbox_depth`.
    pub unread_messages: u32,
}

/// Per-turn latency breakdown for the four agent hot-path phases.
///
/// Populated with `Instant`-based measurements at each phase boundary.
/// All values are in milliseconds.
#[derive(Debug, Clone, Default)]
pub struct TurnTimings {
    pub prepare_context_ms: u64,
    pub llm_chat_ms: u64,
    pub tool_exec_ms: u64,
    pub persist_message_ms: u64,
}

/// Live snapshot of agent metrics broadcast via a [`tokio::sync::watch`] channel.
///
/// Fields are updated at different rates: some once at startup (static), others every turn
/// (dynamic). For fields that are known at agent startup and do not change during the session,
/// use [`StaticMetricsInit`] and `AgentBuilder::with_static_metrics` instead of
/// adding a raw `send_modify` call in the runner.
#[derive(Debug, Clone, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These independent flags belong to the same configuration or state object and are set or read together"
)] // independent boolean flags; bitflags or enum would obscure semantics without reducing complexity
pub struct MetricsSnapshot {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    /// Reasoning tokens from the last turn (`OpenAI` o-series only).
    ///
    /// This is a **subset** of `completion_tokens` and must not be added to cost separately.
    pub reasoning_tokens: u64,
    pub context_tokens: u64,
    pub api_calls: u64,
    pub active_skills: Vec<String>,
    pub total_skills: usize,
    /// Total configured MCP servers (connected + failed).
    pub mcp_server_count: usize,
    /// Number of successfully connected MCP servers.
    pub mcp_connected_count: usize,
    /// Per-server connection status list.
    pub mcp_servers: Vec<McpServerStatus>,
    pub active_mcp_tools: Vec<String>,
    /// Sorted qualified names of every loaded MCP tool.
    pub mcp_tools: std::sync::Arc<[String]>,
    pub sqlite_message_count: u64,
    pub sqlite_conversation_id: Option<zeph_memory::ConversationId>,
    pub qdrant_available: bool,
    pub vector_backend: String,
    pub embeddings_generated: u64,
    pub last_llm_latency_ms: u64,
    pub uptime_seconds: u64,
    pub provider_name: String,
    pub model_name: String,
    pub summaries_count: u64,
    pub context_compactions: u64,
    /// Number of times the agent entered the Hard compaction tier, including cooldown-skipped
    /// turns. Not equal to the actual LLM summarization count — reflects pressure, not action.
    pub compaction_hard_count: u64,
    /// User-message turns elapsed after each hard compaction event.
    /// Entry i = turns between hard compaction i and hard compaction i+1 (or session end).
    /// Empty when no hard compaction occurred during the session.
    pub compaction_turns_after_hard: Vec<u64>,
    pub compression_events: u64,
    pub compression_tokens_saved: u64,
    /// Tool results compressed by Acon (#4021) this session.
    pub acon_results_compressed: u64,
    /// Tokens saved by Acon tool-result compression (#4021) this session.
    pub acon_tokens_saved: u64,
    pub tool_output_prunes: u64,
    /// Compaction probe outcomes (#1609).
    pub compaction_probe_passes: u64,
    /// Compaction probe soft failures (summary borderline — compaction proceeded with warning).
    pub compaction_probe_soft_failures: u64,
    /// Compaction probe hard failures (compaction blocked due to lossy summary).
    pub compaction_probe_failures: u64,
    /// Compaction probe errors (LLM/timeout — non-blocking, compaction proceeded).
    pub compaction_probe_errors: u64,
    /// Last compaction probe verdict. `None` before the first probe completes.
    pub last_probe_verdict: Option<zeph_memory::ProbeVerdict>,
    /// Last compaction probe score in [0.0, 1.0]. `None` before the first probe
    /// completes or after an Error verdict (errors produce no score).
    pub last_probe_score: Option<f32>,
    /// Per-category scores from the last completed probe.
    pub last_probe_category_scores: Option<Vec<zeph_memory::CategoryScore>>,
    /// Configured pass threshold for the compaction probe. Used by TUI for category color-coding.
    pub compaction_probe_threshold: f32,
    /// Configured hard-fail threshold for the compaction probe.
    pub compaction_probe_hard_fail_threshold: f32,
    pub cache_read_tokens: u64,
    /// State of the prompt-cache keepalive service.
    pub cache_keepalive: crate::cache_keepalive::KeepaliveState,
    /// Keepalive pings sent this session.
    pub cache_keepalive_pings: u64,
    /// Cost of keepalive pings this session, in cents.
    pub cache_keepalive_cost_cents: Cents,
    pub cache_creation_tokens: u64,
    pub cost_spent_cents: Cents,
    /// Effective service speed of the main provider's last call (drives the TUI `fast` marker).
    pub service_speed: zeph_config::ServiceSpeed,
    /// Cost per successful task in cents. `None` until at least one task completes.
    pub cost_cps_cents: Option<Cents>,
    /// Number of successful tasks recorded today.
    pub cost_successful_tasks: u64,
    /// Per-provider cost breakdown, sorted by cost descending.
    pub provider_cost_breakdown: Vec<(String, crate::cost::ProviderUsage)>,
    pub filter_raw_tokens: u64,
    pub filter_saved_tokens: u64,
    pub filter_applications: u64,
    pub filter_total_commands: u64,
    pub filter_filtered_commands: u64,
    pub filter_confidence_full: u64,
    pub filter_confidence_partial: u64,
    pub filter_confidence_fallback: u64,
    pub cancellations: u64,
    pub server_compaction_events: u64,
    pub sanitizer_runs: u64,
    pub sanitizer_injection_flags: u64,
    /// Injection pattern hits on `ToolResult` (local) sources — likely false positives.
    ///
    /// Counts regex hits that fired on content from `shell`, `read_file`, `search_code`, etc.
    /// These sources are user-owned and not adversarial; a non-zero value indicates a pattern
    /// that needs tightening or a source reclassification.
    pub sanitizer_injection_fp_local: u64,
    pub sanitizer_truncations: u64,
    pub quarantine_invocations: u64,
    pub quarantine_failures: u64,
    /// ML classifier hard-blocked tool outputs (`enforcement_mode=block` only).
    pub classifier_tool_blocks: u64,
    /// ML classifier suspicious tool outputs (both enforcement modes).
    pub classifier_tool_suspicious: u64,
    /// `TurnCausalAnalyzer` flags: behavioral deviation detected at tool-return boundary.
    pub causal_ipi_flags: u64,
    /// VIGIL pre-sanitizer flags: tool outputs matched injection patterns (any action).
    pub vigil_flags_total: u64,
    /// VIGIL pre-sanitizer blocks: tool outputs replaced with sentinel (`strict_mode=true`).
    pub vigil_blocks_total: u64,
    pub exfiltration_images_blocked: u64,
    pub exfiltration_tool_urls_flagged: u64,
    pub exfiltration_memory_guards: u64,
    pub pii_scrub_count: u64,
    /// Number of times the PII NER classifier timed out; input fell back to regex-only.
    pub pii_ner_timeouts: u64,
    /// Number of times the PII NER circuit breaker tripped (disabled NER for the session).
    pub pii_ner_circuit_breaker_trips: u64,
    pub memory_validation_failures: u64,
    pub rate_limit_trips: u64,
    /// Number of times `CostTracker::check_budget()` returned `BudgetExhausted`, blocking
    /// the next LLM call for the rest of the day.
    pub cost_budget_exhausted: u64,
    pub pre_execution_blocks: u64,
    pub pre_execution_warnings: u64,
    /// `true` when a guardrail filter is active for this session.
    pub guardrail_enabled: bool,
    /// `true` when guardrail is in warn-only mode (action = warn).
    pub guardrail_warn_mode: bool,
    /// `true` when the SONAR NLI entailment stage is attached for this session.
    pub nli_enabled: bool,
    /// Number of NLI entailment checks performed (excludes circuit-breaker skips).
    pub nli_checks: u64,
    /// Number of NLI checks that returned a flagged verdict (observe-only, never blocks).
    pub nli_flags: u64,
    /// `true` when the PAAC secret masking registry is active for this session.
    pub secret_masking_enabled: bool,
    /// Number of vault secrets registered for masking this session.
    pub secret_mask_registrations: u64,
    /// Number of outbound LLM chat calls (across every dispatch site, not just the primary
    /// turn-loop call) that had at least one secret masked.
    pub secret_mask_applied: u64,
    /// Number of secret placeholder tokens in tool arguments that failed to unmask (S1): the
    /// model did not reproduce a `<SECRET:...>` token byte-for-byte, so the affected tool call
    /// ran with the literal placeholder text instead of the real secret. Fail-safe (no leak),
    /// but a non-zero count indicates a legitimate tool flow silently broke.
    pub secret_unmask_misses: u64,
    pub sub_agents: Vec<SubAgentMetrics>,
    pub skill_confidence: Vec<SkillConfidence>,
    /// Scheduled task summaries: `[name, kind, mode, next_run]`.
    pub scheduled_tasks: Vec<[String; 4]>,
    /// Thompson Sampling distribution snapshots: `(provider, alpha, beta)`.
    pub router_thompson_stats: Vec<(String, f64, f64)>,
    /// Ring buffer of recent security events (cap 100, FIFO eviction).
    pub security_events: VecDeque<SecurityEvent>,
    pub orchestration: OrchestrationMetrics,
    /// Live snapshot of the currently active task graph. `None` when no plan is active.
    pub orchestration_graph: Option<TaskGraphSnapshot>,
    pub graph_community_detection_failures: u64,
    pub graph_entities_total: u64,
    pub graph_edges_total: u64,
    pub graph_communities_total: u64,
    pub graph_extraction_count: u64,
    pub graph_extraction_failures: u64,
    /// `true` when `config.llm.cloud.enable_extended_context = true`.
    /// Never set for other providers to avoid false positives.
    pub extended_context: bool,
    /// Latest compression-guidelines version (0 = no guidelines yet).
    pub guidelines_version: u32,
    /// ISO 8601 timestamp of the latest guidelines update (empty if none).
    pub guidelines_updated_at: String,
    pub tool_cache_hits: u64,
    pub tool_cache_misses: u64,
    pub tool_cache_entries: usize,
    /// Number of semantic-tier facts in memory (0 when tier promotion disabled).
    pub semantic_fact_count: u64,
    /// STT model name (e.g. "whisper-1"). `None` when STT is not configured.
    pub stt_model: Option<String>,
    /// Model used for context compaction/summarization. `None` when no summary provider is set.
    pub compaction_model: Option<String>,
    /// Temperature of the active provider when using Candle. `None` for API providers.
    pub provider_temperature: Option<f32>,
    /// Top-p of the active provider when using Candle. `None` for API providers.
    pub provider_top_p: Option<f32>,
    /// Embedding model name (e.g. `"nomic-embed-text"`). Empty when embeddings are disabled.
    pub embedding_model: String,
    /// Token budget for context window. `None` when not configured.
    pub token_budget: Option<u64>,
    /// Token threshold that triggers soft compaction. `None` when not configured.
    pub compaction_threshold: Option<u32>,
    /// Vault backend identifier: "age", "env", or "none".
    pub vault_backend: String,
    /// Active I/O channel name: `"cli"`, `"telegram"`, `"tui"`, `"discord"`, `"slack"`.
    pub active_channel: String,
    /// Background supervisor: inflight tasks across all classes.
    pub bg_inflight: u64,
    /// Background supervisor: total tasks dropped due to concurrency limit (all classes).
    pub bg_dropped: u64,
    /// Background supervisor: total tasks completed (all classes).
    pub bg_completed: u64,
    /// Background supervisor: inflight enrichment tasks.
    pub bg_enrichment_inflight: u64,
    /// Background supervisor: inflight telemetry tasks.
    pub bg_telemetry_inflight: u64,
    /// In-flight background shell runs. Empty when none are running or no `ShellExecutor` is wired.
    pub shell_background_runs: Vec<ShellBackgroundRunRow>,
    /// Whether self-learning (skill evolution) is enabled.
    pub self_learning_enabled: bool,
    /// Whether the semantic response cache is enabled.
    pub semantic_cache_enabled: bool,
    /// Whether semantic response caching is enabled (alias for `semantic_cache_enabled`).
    pub cache_enabled: bool,
    /// Whether assistant messages are auto-saved to memory.
    pub autosave_enabled: bool,
    /// Classifier p50/p95 latency metrics per task (injection, pii, feedback).
    pub classifier: ClassifierMetricsSnapshot,
    /// Latency breakdown for the most recently completed agent turn.
    pub last_turn_timings: TurnTimings,
    /// Bitmask of [`TurnTimings`] fields freshly written into `last_turn_timings` by
    /// `MetricsBridge`'s span-derived timing since the last `flush_turn_timings` call
    /// (bit `n` per `metrics_bridge::TimingField` ordinal: `prepare_context`=0, `llm_chat`=1,
    /// `tool_exec`=2, `persist_message`=3).
    ///
    /// `flush_turn_timings` consults this per-field so it only falls back to the manual
    /// `Instant::now()` timing for fields the bridge did not populate this turn, instead of
    /// unconditionally clobbering every field (#5946). Cleared (taken) on every flush. Only
    /// ever set when the `profiling` feature is compiled in.
    pub bridge_timings_written: u8,
    /// Rolling average of per-phase latency over the last 10 turns.
    pub avg_turn_timings: TurnTimings,
    /// Maximum per-phase latency observed within the rolling window (tail-latency visibility).
    ///
    /// M3: exposes `max_in_window` alongside the rolling average for operational monitoring.
    pub max_turn_timings: TurnTimings,
    /// Number of turns included in `avg_turn_timings` and `max_turn_timings` (capped at 10).
    pub timing_sample_count: u64,
    /// Total egress (outbound HTTP) requests attempted this session.
    pub egress_requests_total: u64,
    /// Egress events dropped due to bounded channel backpressure.
    pub egress_dropped_total: u64,
    /// Egress requests blocked by scheme/domain/SSRF policy.
    pub egress_blocked_total: u64,
    /// Runtime-resolved context window limit (tokens).
    ///
    /// Populated from `resolve_context_budget` after provider pool construction and refreshed on
    /// every `/provider` switch. `0` means unknown (pre-init or provider has no declared window);
    /// the TUI gauge renders `"—"` in this case to avoid divide-by-zero.
    pub context_max_tokens: u64,
    /// Token count at the time the most recent compaction was triggered. `0` = never compacted.
    pub compaction_last_before: u64,
    /// Token count after the most recent compaction completed. `0` = never compacted.
    pub compaction_last_after: u64,
    /// Unix epoch milliseconds when the most recent compaction occurred. `0` = never compacted.
    pub compaction_last_at_ms: u64,
    /// Active long-horizon goal for TUI display. `None` when no goal is active.
    pub active_goal: Option<crate::goal::GoalSnapshot>,
    /// Cocoon sidecar connection state. `None` when Cocoon is not configured.
    /// `Some(true)` = proxy connected, `Some(false)` = unreachable or disconnected.
    pub cocoon_connected: Option<bool>,
    /// Worker count reported by the Cocoon sidecar. `0` when not connected or not configured.
    pub cocoon_worker_count: u32,
    /// Number of models available through the Cocoon sidecar.
    pub cocoon_model_count: usize,
    /// TON wallet balance in TON units. `None` when unknown or Cocoon not configured.
    pub cocoon_ton_balance: Option<f64>,
    /// Secret-free summaries of configured `[[llm.providers]]` entries, for the TUI
    /// settings view's Providers tab (issue #6024). Refreshed at startup, on `/provider`
    /// switch, and on config hot-reload — never derived from `update_mcp_metrics`, whose
    /// MCP-lifecycle-only trigger would leave this stale or empty when no MCP servers are
    /// configured. `Arc<[T]>` keeps this snapshot cheap to clone on the metrics watch channel.
    pub providers: Arc<[ProviderSummary]>,
    /// Summaries of configured sub-agent **definitions** (templates), for the TUI settings
    /// view's Agents tab (issue #6024) — distinct from `sub_agents` (runtime instances).
    /// Refreshed at the same sites as `providers`.
    pub agent_definitions: Arc<[AgentDefSummary]>,
}

/// Snapshot of a single in-flight background shell run for TUI display.
///
/// Populated from [`zeph_tools::BackgroundRunSnapshot`] during the per-turn metrics update in
/// `reap_background_tasks_and_update_metrics`. The `run_id` is truncated to 8 hex chars for
/// compact TUI rendering.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ShellBackgroundRunRow {
    /// First 8 hex characters of the run's UUID, sufficient for unique identification in TUI.
    pub run_id: String,
    /// Original command, truncated to 80 characters.
    pub command: String,
    /// Wall-clock elapsed seconds since spawn.
    pub elapsed_secs: u64,
}

/// Configuration-derived fields of [`MetricsSnapshot`] that are known at agent startup and do
/// not change during the session.
///
/// Pass this struct to `AgentBuilder::with_static_metrics` immediately after
/// `AgentBuilder::with_metrics` to initialize all static fields in one place rather than
/// through scattered `send_modify` calls in the runner.
///
/// # Examples
///
/// ```no_run
/// use zeph_core::metrics::StaticMetricsInit;
///
/// let init = StaticMetricsInit {
///     active_channel: "cli".to_owned(),
///     ..StaticMetricsInit::default()
/// };
/// ```
#[derive(Debug, Default)]
pub struct StaticMetricsInit {
    /// STT model name (e.g. `"whisper-1"`). `None` when STT is not configured.
    pub stt_model: Option<String>,
    /// Model used for context compaction/summarization. `None` when no summary provider is set.
    pub compaction_model: Option<String>,
    /// Whether the semantic response cache is enabled.
    ///
    /// This value is also written to [`MetricsSnapshot::cache_enabled`] which is an alias for the
    /// same concept.
    pub semantic_cache_enabled: bool,
    /// Embedding model name (e.g. `"nomic-embed-text"`). Empty when embeddings are disabled.
    pub embedding_model: String,
    /// Whether self-learning (skill evolution) is enabled.
    pub self_learning_enabled: bool,
    /// Active I/O channel name: `"cli"`, `"telegram"`, `"tui"`, `"discord"`, `"slack"`.
    pub active_channel: String,
    /// Token budget for context window. `None` when not configured.
    pub token_budget: Option<u64>,
    /// Token threshold that triggers soft compaction. `None` when not configured.
    pub compaction_threshold: Option<u32>,
    /// Vault backend identifier: `"age"`, `"env"`, or `"none"`.
    pub vault_backend: String,
    /// Whether assistant messages are auto-saved to memory.
    pub autosave_enabled: bool,
    /// Override for the active model name. When `Some`, replaces the model name set by the
    /// builder from `runtime.model_name` (which may be a placeholder) with the effective model
    /// resolved from the LLM provider configuration.
    pub model_name_override: Option<String>,
}

/// Strip ASCII control characters and ANSI escape sequences from a string for safe TUI display.
///
/// Allows tab, LF, and CR; removes everything else in the `0x00–0x1F` range including full
/// ANSI CSI sequences (`ESC[...`). This prevents escape-sequence injection from LLM planner
/// output into the TUI.
fn strip_ctrl(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Consume an ANSI CSI sequence: ESC [ <params> <final-byte in 0x40–0x7E>
            if chars.peek() == Some(&'[') {
                chars.next(); // consume '['
                for inner in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&inner) {
                        break;
                    }
                }
            }
            // Drop ESC and any consumed sequence — write nothing.
        } else if c.is_control() && c != '\t' && c != '\n' && c != '\r' {
            // drop other control chars
        } else {
            out.push(c);
        }
    }
    out
}

/// Strip control chars, then truncate at 80 chars with an ellipsis (SEC-P6-01) — shared by
/// every free-text field surfaced from task-graph content (`error`, `handoff_rejected`).
fn strip_and_truncate_80(s: &str) -> String {
    let s = strip_ctrl(s);
    if s.len() > 80 {
        format!(
            "{}…",
            zeph_common::text::truncate_to_bytes_ref(&s, zeph_common::text::ByteLimit::new(79))
        )
    } else {
        s
    }
}

/// Convert a live `TaskGraph` into a lightweight snapshot for TUI display.
impl From<&zeph_orchestration::TaskGraph> for TaskGraphSnapshot {
    fn from(graph: &zeph_orchestration::TaskGraph) -> Self {
        let tasks = graph
            .tasks
            .iter()
            .map(|t| {
                let error = t
                    .result
                    .as_ref()
                    .filter(|_| t.status == zeph_orchestration::TaskStatus::Failed)
                    .and_then(|r| {
                        if r.output.is_empty() {
                            None
                        } else {
                            Some(strip_and_truncate_80(&r.output))
                        }
                    });
                let handoff_rejected = t.handoff_rejected.as_deref().map(strip_and_truncate_80);
                let duration_ms = t.result.as_ref().map_or(0, |r| r.duration_ms);
                TaskSnapshotRow {
                    id: t.id.as_u32(),
                    title: strip_ctrl(&t.title),
                    status: t.status.to_string(),
                    agent: t.assigned_agent.as_deref().map(strip_ctrl),
                    duration_ms,
                    error,
                    handoff_rejected,
                }
            })
            .collect();
        Self {
            graph_id: graph.id.to_string(),
            goal: strip_ctrl(&graph.goal),
            status: graph.status.to_string(),
            tasks,
            completed_at: None,
        }
    }
}

pub struct MetricsCollector {
    tx: watch::Sender<MetricsSnapshot>,
}

impl MetricsCollector {
    #[must_use]
    pub fn new() -> (Self, watch::Receiver<MetricsSnapshot>) {
        let (tx, rx) = watch::channel(MetricsSnapshot::default());
        (Self { tx }, rx)
    }

    pub fn update(&self, f: impl FnOnce(&mut MetricsSnapshot)) {
        self.tx.send_modify(f);
    }

    /// Publish the runtime-resolved context window limit.
    ///
    /// Call after the provider pool is constructed (builder) and on every successful
    /// `/provider` switch so the TUI context gauge reflects the active provider's window.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_core::metrics::MetricsCollector;
    ///
    /// let (collector, rx) = MetricsCollector::new();
    /// collector.set_context_max_tokens(128_000);
    /// assert_eq!(rx.borrow().context_max_tokens, 128_000);
    /// ```
    pub fn set_context_max_tokens(&self, max_tokens: u64) {
        self.tx.send_modify(|m| m.context_max_tokens = max_tokens);
    }

    /// Record the outcome of the most recent compaction event.
    ///
    /// Sets all three `compaction_last_*` fields atomically. `at_ms` is the Unix epoch in
    /// milliseconds — obtain via `SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default().as_millis()`.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_core::metrics::MetricsCollector;
    ///
    /// let (collector, rx) = MetricsCollector::new();
    /// collector.record_compaction(50_000, 12_000, 1_700_000_000_000);
    /// let snap = rx.borrow();
    /// assert_eq!(snap.compaction_last_before, 50_000);
    /// assert_eq!(snap.compaction_last_after, 12_000);
    /// assert_eq!(snap.compaction_last_at_ms, 1_700_000_000_000);
    /// ```
    pub fn record_compaction(&self, before: u64, after: u64, at_ms: u64) {
        self.tx.send_modify(|m| {
            m.compaction_last_before = before;
            m.compaction_last_after = after;
            m.compaction_last_at_ms = at_ms;
        });
    }

    /// Returns a clone of the underlying [`watch::Sender`].
    ///
    /// Use this to pass the sender to code that requires a raw
    /// `watch::Sender<MetricsSnapshot>` while the [`MetricsCollector`] is
    /// also shared (e.g., passed to a `MetricsBridge` layer).
    #[must_use]
    pub fn sender(&self) -> watch::Sender<MetricsSnapshot> {
        self.tx.clone()
    }
}

// ---------------------------------------------------------------------------
// HistogramRecorder
// ---------------------------------------------------------------------------

/// Per-event histogram recording contract for the agent loop.
///
/// Implementors record individual latency observations into Prometheus histograms
/// (or any other backend). The trait is object-safe: the agent stores an
/// `Option<Arc<dyn HistogramRecorder>>` and calls these methods at each measurement
/// point. When `None`, recording is a no-op with zero overhead.
///
/// # Contract for implementors
///
/// - All methods must be non-blocking; they must not call async code or acquire
///   mutexes that may block.
/// - Implementations must be `Send + Sync` — the agent loop runs on the tokio
///   thread pool and the recorder may be called from multiple tasks.
///
/// # Examples
///
/// ```rust
/// use std::sync::Arc;
/// use std::time::Duration;
/// use zeph_core::metrics::HistogramRecorder;
///
/// struct NoOpRecorder;
///
/// impl HistogramRecorder for NoOpRecorder {
///     fn observe_llm_latency(&self, _: Duration) {}
///     fn observe_turn_duration(&self, _: Duration) {}
///     fn observe_tool_execution(&self, _: Duration) {}
///     fn observe_bg_task(&self, _: &str, _: Duration) {}
/// }
///
/// let recorder: Arc<dyn HistogramRecorder> = Arc::new(NoOpRecorder);
/// recorder.observe_llm_latency(Duration::from_millis(500));
/// ```
pub trait HistogramRecorder: Send + Sync {
    /// Record a single LLM API call latency observation.
    fn observe_llm_latency(&self, duration: std::time::Duration);

    /// Record a full agent turn duration observation (context prep + LLM + tools + persist).
    fn observe_turn_duration(&self, duration: std::time::Duration);

    /// Record a single tool execution latency observation.
    fn observe_tool_execution(&self, duration: std::time::Duration);

    /// Record a background task completion latency.
    ///
    /// `class_label` is `"enrichment"` or `"telemetry"` (from `TaskClass::name()`).
    fn observe_bg_task(&self, class_label: &str, duration: std::time::Duration);
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::field_reassign_with_default,
        reason = "The fixture overrides selected fields while retaining the other default values."
    )]

    use super::*;

    #[test]
    fn default_metrics_snapshot() {
        let m = MetricsSnapshot::default();
        assert_eq!(m.total_tokens, 0);
        assert_eq!(m.api_calls, 0);
        assert_eq!(m.active_skills, [] as [String; 0]);
        assert_eq!(m.active_mcp_tools, [] as [String; 0]);
        assert_eq!(m.mcp_tool_count(), 0);
        assert_eq!(m.mcp_server_count, 0);
        assert_eq!(m.provider_name, "");
        assert_eq!(m.summaries_count, 0);
        // Phase 2 fields
        assert!(m.stt_model.is_none());
        assert!(m.compaction_model.is_none());
        assert!(m.provider_temperature.is_none());
        assert!(m.provider_top_p.is_none());
        assert_eq!(m.active_channel, "");
        assert_eq!(m.embedding_model, "");
        assert!(m.token_budget.is_none());
        assert!(!m.self_learning_enabled);
        assert!(!m.semantic_cache_enabled);
    }

    #[test]
    fn metrics_collector_update_phase2_fields() {
        let (collector, rx) = MetricsCollector::new();
        collector.update(|m| {
            m.stt_model = Some("whisper-1".into());
            m.compaction_model = Some("haiku".into());
            m.provider_temperature = Some(0.7);
            m.provider_top_p = Some(0.95);
            m.active_channel = "tui".into();
            m.embedding_model = "nomic-embed-text".into();
            m.token_budget = Some(200_000);
            m.self_learning_enabled = true;
            m.semantic_cache_enabled = true;
        });
        let s = rx.borrow();
        assert_eq!(s.stt_model.as_deref(), Some("whisper-1"));
        assert_eq!(s.compaction_model.as_deref(), Some("haiku"));
        assert_eq!(s.provider_temperature, Some(0.7));
        assert_eq!(s.provider_top_p, Some(0.95));
        assert_eq!(s.active_channel, "tui");
        assert_eq!(s.embedding_model, "nomic-embed-text");
        assert_eq!(s.token_budget, Some(200_000));
        assert!(s.self_learning_enabled);
        assert!(s.semantic_cache_enabled);
    }

    #[test]
    fn metrics_collector_update() {
        let (collector, rx) = MetricsCollector::new();
        collector.update(|m| {
            m.api_calls = 5;
            m.total_tokens = 1000;
        });
        let snapshot = rx.borrow().clone();
        assert_eq!(snapshot.api_calls, 5);
        assert_eq!(snapshot.total_tokens, 1000);
    }

    #[test]
    fn metrics_collector_multiple_updates() {
        let (collector, rx) = MetricsCollector::new();
        collector.update(|m| m.api_calls = 1);
        collector.update(|m| m.api_calls += 1);
        assert_eq!(rx.borrow().api_calls, 2);
    }

    #[test]
    fn metrics_snapshot_clone() {
        let mut m = MetricsSnapshot::default();
        m.provider_name = "ollama".into();
        let cloned = m.clone();
        assert_eq!(cloned.provider_name, "ollama");
    }

    #[test]
    fn filter_metrics_tracking() {
        let (collector, rx) = MetricsCollector::new();
        collector.update(|m| {
            m.filter_raw_tokens += 250;
            m.filter_saved_tokens += 200;
            m.filter_applications += 1;
        });
        collector.update(|m| {
            m.filter_raw_tokens += 100;
            m.filter_saved_tokens += 80;
            m.filter_applications += 1;
        });
        let s = rx.borrow();
        assert_eq!(s.filter_raw_tokens, 350);
        assert_eq!(s.filter_saved_tokens, 280);
        assert_eq!(s.filter_applications, 2);
    }

    #[test]
    fn filter_confidence_and_command_metrics() {
        let (collector, rx) = MetricsCollector::new();
        collector.update(|m| {
            m.filter_total_commands += 1;
            m.filter_filtered_commands += 1;
            m.filter_confidence_full += 1;
        });
        collector.update(|m| {
            m.filter_total_commands += 1;
            m.filter_confidence_partial += 1;
        });
        let s = rx.borrow();
        assert_eq!(s.filter_total_commands, 2);
        assert_eq!(s.filter_filtered_commands, 1);
        assert_eq!(s.filter_confidence_full, 1);
        assert_eq!(s.filter_confidence_partial, 1);
        assert_eq!(s.filter_confidence_fallback, 0);
    }

    #[test]
    fn summaries_count_tracks_summarizations() {
        let (collector, rx) = MetricsCollector::new();
        collector.update(|m| m.summaries_count += 1);
        collector.update(|m| m.summaries_count += 1);
        assert_eq!(rx.borrow().summaries_count, 2);
    }

    #[test]
    fn cancellations_counter_increments() {
        let (collector, rx) = MetricsCollector::new();
        assert_eq!(rx.borrow().cancellations, 0);
        collector.update(|m| m.cancellations += 1);
        collector.update(|m| m.cancellations += 1);
        assert_eq!(rx.borrow().cancellations, 2);
    }

    #[test]
    fn security_event_detail_exact_128_not_truncated() {
        let s = "a".repeat(128);
        let ev = SecurityEvent::new(SecurityEventCategory::InjectionFlag, "src", s.clone());
        assert_eq!(ev.detail, s, "128-char string must not be truncated");
    }

    #[test]
    fn security_event_detail_129_is_truncated() {
        let s = "a".repeat(129);
        let ev = SecurityEvent::new(SecurityEventCategory::InjectionFlag, "src", s);
        assert!(
            ev.detail.ends_with('…'),
            "129-char string must end with ellipsis"
        );
        assert!(
            ev.detail.len() <= 130,
            "truncated detail must be at most 130 bytes"
        );
    }

    #[test]
    fn security_event_detail_multibyte_utf8_no_panic() {
        // Each '中' is 3 bytes. 43 chars = 129 bytes — triggers truncation at a multi-byte boundary.
        let s = "中".repeat(43);
        let ev = SecurityEvent::new(SecurityEventCategory::InjectionFlag, "src", s);
        assert!(ev.detail.ends_with('…'));
    }

    #[test]
    fn security_event_source_capped_at_64_chars() {
        let long_source = "x".repeat(200);
        let ev = SecurityEvent::new(SecurityEventCategory::InjectionFlag, long_source, "detail");
        assert_eq!(ev.source.len(), 64);
    }

    #[test]
    fn security_event_source_strips_control_chars() {
        let source = "tool\x00name\x1b[31m";
        let ev = SecurityEvent::new(SecurityEventCategory::InjectionFlag, source, "detail");
        assert!(!ev.source.contains('\x00'));
        assert!(!ev.source.contains('\x1b'));
    }

    #[test]
    fn security_event_category_as_str() {
        assert_eq!(SecurityEventCategory::InjectionFlag.as_str(), "injection");
        assert_eq!(SecurityEventCategory::ExfiltrationBlock.as_str(), "exfil");
        assert_eq!(SecurityEventCategory::Quarantine.as_str(), "quarantine");
        assert_eq!(SecurityEventCategory::Truncation.as_str(), "truncation");
        assert_eq!(
            SecurityEventCategory::CrossBoundaryMcpToAcp.as_str(),
            "cross_boundary_mcp_to_acp"
        );
    }

    #[test]
    fn ring_buffer_respects_cap_via_update() {
        let (collector, rx) = MetricsCollector::new();
        for i in 0..110u64 {
            let event = SecurityEvent::new(
                SecurityEventCategory::InjectionFlag,
                "src",
                format!("event {i}"),
            );
            collector.update(|m| {
                m.push_security_event(event);
            });
        }
        let snap = rx.borrow();
        assert_eq!(snap.security_events.len(), SECURITY_EVENT_CAP);
        // FIFO: earliest events evicted, last one present
        assert!(snap.security_events.back().unwrap().detail.contains("109"));
    }

    #[test]
    fn security_events_empty_by_default() {
        let m = MetricsSnapshot::default();
        assert!(m.security_events.is_empty());
    }

    #[test]
    fn orchestration_metrics_default_zero() {
        let m = OrchestrationMetrics::default();
        assert_eq!(m.plans_total, 0);
        assert_eq!(m.tasks_total, 0);
        assert_eq!(m.tasks_completed, 0);
        assert_eq!(m.tasks_failed, 0);
        assert_eq!(m.tasks_skipped, 0);
    }

    #[test]
    fn metrics_snapshot_includes_orchestration_default_zero() {
        let m = MetricsSnapshot::default();
        assert_eq!(m.orchestration.plans_total, 0);
        assert_eq!(m.orchestration.tasks_total, 0);
        assert_eq!(m.orchestration.tasks_completed, 0);
    }

    #[test]
    fn orchestration_metrics_update_via_collector() {
        let (collector, rx) = MetricsCollector::new();
        collector.update(|m| {
            m.orchestration.plans_total += 1;
            m.orchestration.tasks_total += 5;
            m.orchestration.tasks_completed += 3;
            m.orchestration.tasks_failed += 1;
            m.orchestration.tasks_skipped += 1;
        });
        let s = rx.borrow();
        assert_eq!(s.orchestration.plans_total, 1);
        assert_eq!(s.orchestration.tasks_total, 5);
        assert_eq!(s.orchestration.tasks_completed, 3);
        assert_eq!(s.orchestration.tasks_failed, 1);
        assert_eq!(s.orchestration.tasks_skipped, 1);
    }

    #[test]
    fn strip_ctrl_removes_escape_sequences() {
        let input = "hello\x1b[31mworld\x00end";
        let result = strip_ctrl(input);
        assert_eq!(result, "helloworldend");
    }

    #[test]
    fn strip_ctrl_allows_tab_lf_cr() {
        let input = "a\tb\nc\rd";
        let result = strip_ctrl(input);
        assert_eq!(result, "a\tb\nc\rd");
    }

    #[test]
    fn task_graph_snapshot_is_stale_after_30s() {
        let mut snap = TaskGraphSnapshot::default();
        // Not stale if no completed_at.
        assert!(!snap.is_stale());
        // Not stale if just completed.
        snap.completed_at = Some(std::time::Instant::now());
        assert!(!snap.is_stale());
        // Stale if completed more than 30s ago.
        snap.completed_at = Some(
            std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(31))
                .unwrap(),
        );
        assert!(snap.is_stale());
    }

    // T1: From<&TaskGraph> correctly maps fields including duration_ms and error truncation.
    #[test]
    fn task_graph_snapshot_from_task_graph_maps_fields() {
        use zeph_orchestration::{GraphStatus, TaskGraph, TaskNode, TaskResult, TaskStatus};

        let mut graph = TaskGraph::new("My goal");
        let mut task = TaskNode::new(0, "Do work", "description");
        task.status = TaskStatus::Failed;
        task.assigned_agent = Some("agent-1".into());
        task.result = Some(TaskResult {
            output: "error occurred here".into(),
            artifacts: vec![],
            duration_ms: 1234,
            agent_id: None,
            agent_def: None,
        });
        graph.tasks.push(task);
        graph.status = GraphStatus::Failed;

        let snap = TaskGraphSnapshot::from(&graph);
        assert_eq!(snap.goal, "My goal");
        assert_eq!(snap.status, "failed");
        assert_eq!(snap.tasks.len(), 1);
        let row = &snap.tasks[0];
        assert_eq!(row.title, "Do work");
        assert_eq!(row.status, "failed");
        assert_eq!(row.agent.as_deref(), Some("agent-1"));
        assert_eq!(row.duration_ms, 1234);
        assert!(row.error.as_deref().unwrap().contains("error occurred"));
    }

    // T2: From impl compiles with orchestration feature active.
    #[test]
    fn task_graph_snapshot_from_compiles_with_feature() {
        use zeph_orchestration::TaskGraph;
        let graph = TaskGraph::new("feature flag test");
        let snap = TaskGraphSnapshot::from(&graph);
        assert_eq!(snap.goal, "feature flag test");
        assert!(snap.tasks.is_empty());
        assert!(!snap.is_stale());
    }

    // T1-extra: long error is truncated with ellipsis.
    #[test]
    fn task_graph_snapshot_error_truncated_at_80_chars() {
        use zeph_orchestration::{TaskGraph, TaskNode, TaskResult, TaskStatus};

        let mut graph = TaskGraph::new("goal");
        let mut task = TaskNode::new(0, "t", "d");
        task.status = TaskStatus::Failed;
        task.result = Some(TaskResult {
            output: "e".repeat(100),
            artifacts: vec![],
            duration_ms: 0,
            agent_id: None,
            agent_def: None,
        });
        graph.tasks.push(task);

        let snap = TaskGraphSnapshot::from(&graph);
        let err = snap.tasks[0].error.as_ref().unwrap();
        assert!(err.ends_with('…'), "truncated error must end with ellipsis");
        assert!(
            err.len() <= 83,
            "truncated error must not exceed 80 chars + ellipsis"
        );
    }

    // SEC-P6-01: control chars in task title are stripped.
    #[test]
    fn task_graph_snapshot_strips_control_chars_from_title() {
        use zeph_orchestration::{TaskGraph, TaskNode};

        let mut graph = TaskGraph::new("goal\x1b[31m");
        let task = TaskNode::new(0, "title\x00injected", "d");
        graph.tasks.push(task);

        let snap = TaskGraphSnapshot::from(&graph);
        assert!(!snap.goal.contains('\x1b'), "goal must not contain escape");
        assert!(
            !snap.tasks[0].title.contains('\x00'),
            "title must not contain null byte"
        );
    }

    // #6390: handoff_rejected is mapped, stripped, and truncated the same way error is.
    #[test]
    fn task_graph_snapshot_maps_handoff_rejected() {
        use zeph_orchestration::{TaskGraph, TaskNode, TaskStatus};

        let mut graph = TaskGraph::new("goal");
        let mut task = TaskNode::new(0, "Router", "d");
        task.status = TaskStatus::Completed;
        task.handoff_rejected = Some("goto target already completed\x00".to_string());
        graph.tasks.push(task);

        let snap = TaskGraphSnapshot::from(&graph);
        let rejected = snap.tasks[0].handoff_rejected.as_ref().unwrap();
        assert!(rejected.contains("goto target already completed"));
        assert!(!rejected.contains('\x00'), "control chars must be stripped");
    }

    #[test]
    fn task_graph_snapshot_handoff_rejected_none_by_default() {
        use zeph_orchestration::{TaskGraph, TaskNode};

        let mut graph = TaskGraph::new("goal");
        graph.tasks.push(TaskNode::new(0, "Router", "d"));

        let snap = TaskGraphSnapshot::from(&graph);
        assert!(snap.tasks[0].handoff_rejected.is_none());
    }

    #[test]
    fn graph_metrics_default_zero() {
        let m = MetricsSnapshot::default();
        assert_eq!(m.graph_entities_total, 0);
        assert_eq!(m.graph_edges_total, 0);
        assert_eq!(m.graph_communities_total, 0);
        assert_eq!(m.graph_extraction_count, 0);
        assert_eq!(m.graph_extraction_failures, 0);
    }

    #[test]
    fn graph_metrics_update_via_collector() {
        let (collector, rx) = MetricsCollector::new();
        collector.update(|m| {
            m.graph_entities_total = 5;
            m.graph_edges_total = 10;
            m.graph_communities_total = 2;
            m.graph_extraction_count = 7;
            m.graph_extraction_failures = 1;
        });
        let snapshot = rx.borrow().clone();
        assert_eq!(snapshot.graph_entities_total, 5);
        assert_eq!(snapshot.graph_edges_total, 10);
        assert_eq!(snapshot.graph_communities_total, 2);
        assert_eq!(snapshot.graph_extraction_count, 7);
        assert_eq!(snapshot.graph_extraction_failures, 1);
    }

    #[test]
    fn histogram_recorder_trait_is_object_safe() {
        use std::sync::Arc;
        use std::time::Duration;

        struct NoOpRecorder;
        impl HistogramRecorder for NoOpRecorder {
            fn observe_llm_latency(&self, _: Duration) {}
            fn observe_turn_duration(&self, _: Duration) {}
            fn observe_tool_execution(&self, _: Duration) {}
            fn observe_bg_task(&self, _: &str, _: Duration) {}
        }

        // Verify the trait can be used as a trait object (object-safe).
        let recorder: Arc<dyn HistogramRecorder> = Arc::new(NoOpRecorder);
        recorder.observe_llm_latency(Duration::from_millis(500));
        recorder.observe_turn_duration(Duration::from_secs(3));
        recorder.observe_tool_execution(Duration::from_millis(100));
    }

    // ── ProviderSummary / AgentDefSummary whitelist-copy (issue #6024) ─────────────

    #[test]
    fn provider_summary_never_carries_secret_fields() {
        // SC-003: seed a provider with every secret-bearing field and assert none of
        // their values are reachable anywhere on the resulting ProviderSummary — the
        // struct has no fields that could hold them, by construction.
        let entry = zeph_config::ProviderEntry {
            name: Some("leaky".to_owned()),
            api_key: Some("sk-SUPERSECRET".to_owned()),
            cocoon_access_hash: Some("hash-SUPERSECRET".to_owned()),
            candle: Some(zeph_config::CandleInlineConfig {
                hf_token: Some("hf_SUPERSECRET".to_owned()),
                ..Default::default()
            }),
            ..zeph_config::ProviderEntry::default()
        };
        let summaries = ProviderSummary::build_pool(&[entry], "leaky");
        assert_eq!(summaries.len(), 1);
        let debug = format!("{:?}", summaries[0]);
        assert!(!debug.contains("SUPERSECRET"));
    }

    #[test]
    fn provider_summary_marks_active_case_insensitively() {
        let entry = zeph_config::ProviderEntry {
            name: Some("Fast".to_owned()),
            ..zeph_config::ProviderEntry::default()
        };
        let summaries = ProviderSummary::build_pool(&[entry], "fast");
        assert!(summaries[0].active);
    }

    #[test]
    fn provider_summary_redacts_base_url_userinfo() {
        let entry = zeph_config::ProviderEntry {
            name: Some("compat".to_owned()),
            base_url: Some("https://user:secret@example.com/v1".to_owned()),
            ..zeph_config::ProviderEntry::default()
        };
        let summaries = ProviderSummary::build_pool(&[entry], "compat");
        let base_url = summaries[0].base_url.as_deref().unwrap_or_default();
        assert!(!base_url.contains("secret"));
        assert!(base_url.contains("example.com"));
    }

    #[test]
    fn provider_summary_empty_pool_produces_empty_slice() {
        let summaries = ProviderSummary::build_pool(&[], "");
        assert!(summaries.is_empty());
    }

    #[test]
    fn agent_def_summary_maps_definition_fields() {
        let def = zeph_subagent::SubAgentDef::for_test("reviewer");
        let summaries = AgentDefSummary::build_all(&[def]);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].name, "reviewer");
        assert_eq!(summaries[0].tools_summary, "inherit all");
    }
}
