// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::providers::ProviderName;
use crate::subagent::{HookDef, MemoryScope, PermissionMode, SubagentInstructions};

/// Specifies which LLM provider a sub-agent should use.
///
/// Used in `SubAgentDef.model` frontmatter field.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelSpec {
    /// Use the parent agent's active provider at spawn time.
    Inherit,
    /// Use a specific named provider from `[[llm.providers]]`.
    Named(String),
}

impl ModelSpec {
    /// Return the string representation: `"inherit"` or the provider name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            ModelSpec::Inherit => "inherit",
            ModelSpec::Named(s) => s.as_str(),
        }
    }
}

impl Serialize for ModelSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ModelSpec::Inherit => serializer.serialize_str("inherit"),
            ModelSpec::Named(s) => serializer.serialize_str(s),
        }
    }
}

impl<'de> Deserialize<'de> for ModelSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        if s == "inherit" {
            Ok(ModelSpec::Inherit)
        } else {
            Ok(ModelSpec::Named(s))
        }
    }
}

/// Controls how the parent agent's conversation history is sanitized before passing to a
/// spawned sub-agent.
///
/// Prompt injection is a documented attack vector when the parent history contains untrusted
/// content from web scrapes, tool results, or A2A messages.  `InheritSanitized` is the safe
/// default: messages pass through `ContentSanitizer` (in `zeph-sanitizer`) before injection.
///
/// # Examples
///
/// ```toml
/// [subagent]
/// parent_context_policy = "inherit_sanitized"   # default
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ParentContextPolicy {
    /// Pass the parent history verbatim — legacy behaviour, no sanitization.
    Inherit,
    /// Sanitize text parts of each message through the IPI pipeline before injection.
    #[default]
    InheritSanitized,
    /// Do not inject any parent history into the sub-agent context.
    None,
}

/// Controls how parent agent context is injected into a spawned sub-agent's task prompt.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContextInjectionMode {
    /// No parent context injected.
    None,
    /// Prepend the last assistant turn from parent history as a preamble.
    #[default]
    LastAssistantTurn,
    /// LLM-generated summary of parent context (not yet implemented in Phase 1).
    Summary,
}

/// Tri-state control over whether the main agent may spawn sub-agents, and who may trigger it
/// (spec `042-subagent-delegation-mode-parity`, issue #5857).
///
/// Orthogonal to [`SubAgentConfig::enabled`], which remains the outer kill switch: when
/// `enabled = false`, the effective mode is always [`DelegationMode::Disabled`] regardless of
/// this field's value (FR-002). Also orthogonal to [`PermissionMode`] — that governs what a
/// spawned sub-agent may *do*; this governs whether a spawn may happen *at all* and who may
/// trigger it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DelegationMode {
    /// No spawn may proceed from any code path (slash command, orchestration planner/scheduler,
    /// scheduled task). Read-only operations (`/agent list`, definition inspection, status
    /// queries) remain available.
    Disabled,
    /// Only spawns attributable to a direct, explicit user action (e.g. `/agent spawn`) are
    /// permitted; spawns originating from autonomous planner/scheduler decision-making are
    /// rejected.
    ExplicitRequestOnly,
    /// Both explicit and autonomous spawn paths are permitted, subject to the pre-existing
    /// constraints (`max_concurrent`, `max_spawn_depth`, permission grants, worktree isolation).
    /// Matches the subsystem's behavior prior to this field's introduction.
    #[default]
    Proactive,
}

impl DelegationMode {
    /// Whether a spawn/resume attempt attributable to a direct, explicit user action (e.g.
    /// `/agent spawn`, `/agent resume`, `/subagent spawn`) is permitted under this mode.
    ///
    /// Expressed as an allow-list (`Proactive` and `ExplicitRequestOnly` match; every other
    /// value, including any future `#[non_exhaustive]` variant, does not) rather than a
    /// deny-list (`self != Disabled`), so it fails closed automatically on a variant this
    /// crate doesn't yet recognize instead of silently permitting it. Shared by every
    /// origin-agnostic "is this explicit action even allowed at all" check — the ACP
    /// `/subagent spawn` gate and `SubAgentManager::resume` — so the two enforcement points
    /// cannot drift out of sync with each other. Does **not** cover `Autonomous`-origin spawns;
    /// `SubAgentManager::spawn`'s own origin-aware gate handles that distinction directly.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_config::DelegationMode;
    ///
    /// assert!(DelegationMode::Proactive.permits_explicit());
    /// assert!(DelegationMode::ExplicitRequestOnly.permits_explicit());
    /// assert!(!DelegationMode::Disabled.permits_explicit());
    /// ```
    #[must_use]
    pub fn permits_explicit(self) -> bool {
        matches!(self, Self::Proactive | Self::ExplicitRequestOnly)
    }
}

fn default_max_parent_messages() -> usize {
    20
}

fn default_summary_max_chars() -> usize {
    600
}

fn default_llm_timeout_secs() -> u64 {
    120
}

fn default_max_tool_iterations() -> usize {
    10
}

fn default_auto_update_check() -> bool {
    true
}

fn default_focus_compression_interval() -> usize {
    12
}

fn default_focus_reminder_interval() -> usize {
    15
}

fn default_focus_min_messages_per_focus() -> usize {
    8
}

fn default_focus_max_knowledge_tokens() -> usize {
    4096
}

fn default_focus_auto_consolidate_min_window() -> usize {
    6
}

fn default_max_tool_retries() -> usize {
    2
}

fn default_max_retry_duration_secs() -> u64 {
    30
}

fn default_tool_repeat_threshold() -> usize {
    2
}

fn default_tool_filter_top_k() -> usize {
    6
}

fn default_tool_filter_min_description_words() -> usize {
    5
}

fn default_tool_filter_always_on() -> Vec<String> {
    vec![
        "memory_search".into(),
        "memory_save".into(),
        "load_skill".into(),
        "invoke_skill".into(),
        "bash".into(),
        "read".into(),
        "edit".into(),
    ]
}

fn default_instruction_auto_detect() -> bool {
    true
}

fn default_max_concurrent() -> usize {
    5
}

fn default_max_spawns_per_session() -> usize {
    100
}

fn default_context_window_turns() -> usize {
    10
}

fn default_max_spawn_depth() -> u32 {
    3
}

fn default_transcript_enabled() -> bool {
    true
}

fn default_transcript_max_files() -> usize {
    50
}

/// Configuration for focus-based active context compression (#1850).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct FocusConfig {
    /// Enable focus tools (`start_focus` / `complete_focus`). Default: `false`.
    pub enabled: bool,
    /// Suggest focus after this many turns without one. Default: `12`.
    #[serde(default = "default_focus_compression_interval")]
    pub compression_interval: usize,
    /// Remind the agent every N turns when focus is overdue. Default: `15`.
    #[serde(default = "default_focus_reminder_interval")]
    pub reminder_interval: usize,
    /// Minimum messages required before suggesting a focus. Default: `8`.
    #[serde(default = "default_focus_min_messages_per_focus")]
    pub min_messages_per_focus: usize,
    /// Maximum tokens the Knowledge block may grow to before old entries are trimmed.
    /// Default: `4096`.
    #[serde(default = "default_focus_max_knowledge_tokens")]
    pub max_knowledge_tokens: usize,
    /// Minimum turns since the last auto-consolidation before the next one fires.
    ///
    /// Must be >= 1. `Config::validate()` rejects `0` at startup. Default: `6`.
    #[serde(default = "default_focus_auto_consolidate_min_window")]
    pub auto_consolidate_min_window: usize,
}

impl Default for FocusConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            compression_interval: default_focus_compression_interval(),
            reminder_interval: default_focus_reminder_interval(),
            min_messages_per_focus: default_focus_min_messages_per_focus(),
            max_knowledge_tokens: default_focus_max_knowledge_tokens(),
            auto_consolidate_min_window: default_focus_auto_consolidate_min_window(),
        }
    }
}

/// Dynamic tool schema filtering configuration (#2020).
///
/// When enabled, only a subset of tool definitions is sent to the LLM on each turn,
/// selected by embedding similarity between the user query and tool descriptions.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ToolFilterConfig {
    /// Enable dynamic tool schema filtering. Default: `false` (opt-in).
    pub enabled: bool,
    /// Number of top-scoring filterable tools to include per turn.
    /// Set to `0` to include all filterable tools.
    #[serde(default = "default_tool_filter_top_k")]
    pub top_k: usize,
    /// Tool IDs that are never filtered out.
    #[serde(default = "default_tool_filter_always_on")]
    pub always_on: Vec<String>,
    /// MCP tools with fewer description words than this are auto-included.
    #[serde(default = "default_tool_filter_min_description_words")]
    pub min_description_words: usize,
}

impl Default for ToolFilterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            top_k: default_tool_filter_top_k(),
            always_on: default_tool_filter_always_on(),
            min_description_words: default_tool_filter_min_description_words(),
        }
    }
}

/// Core agent behavior configuration, nested under `[agent]` in TOML.
///
/// Controls the agent's name, tool-loop limits, instruction loading, and retry
/// behavior. All fields have sensible defaults; only `name` is typically changed
/// by end users.
///
/// # Example (TOML)
///
/// ```toml
/// [agent]
/// name = "Zeph"
/// max_tool_iterations = 15
/// max_tool_retries = 3
/// ```
#[derive(Debug, Deserialize, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These independent flags belong to the same configuration or state object and are set or read together"
)] // independent boolean flags; bitflags or enum would obscure semantics without reducing complexity
pub struct AgentConfig {
    /// Human-readable agent name surfaced in the TUI and Telegram header. Default: `"Zeph"`.
    pub name: String,
    /// Maximum number of tool-call iterations per agent turn before the loop is aborted.
    /// Must be `<= 100`. Default: `10`.
    #[serde(default = "default_max_tool_iterations")]
    pub max_tool_iterations: usize,
    /// Check for new Zeph releases at startup. Default: `true`.
    #[serde(default = "default_auto_update_check")]
    pub auto_update_check: bool,
    /// Additional instruction files to always load, regardless of provider.
    #[serde(default)]
    pub instruction_files: Vec<std::path::PathBuf>,
    /// When true, automatically detect provider-specific instruction files
    /// (e.g. `CLAUDE.md` for Claude, `AGENTS.md` for `OpenAI`).
    #[serde(default = "default_instruction_auto_detect")]
    pub instruction_auto_detect: bool,
    /// Maximum retry attempts for transient tool errors (0 to disable).
    #[serde(default = "default_max_tool_retries")]
    pub max_tool_retries: usize,
    /// Number of identical tool+args calls within the recent window to trigger repeat-detection
    /// abort (0 to disable).
    #[serde(default = "default_tool_repeat_threshold")]
    pub tool_repeat_threshold: usize,
    /// Maximum total wall-clock time (seconds) to spend on retries for a single tool call.
    #[serde(default = "default_max_retry_duration_secs")]
    pub max_retry_duration_secs: u64,
    /// Focus-based active context compression configuration (#1850).
    #[serde(default)]
    pub focus: FocusConfig,
    /// Dynamic tool schema filtering configuration (#2020).
    #[serde(default)]
    pub tool_filter: ToolFilterConfig,
    /// Inject a `<budget>` XML block into the volatile system prompt section so the LLM
    /// can self-regulate tool calls and cost. Self-suppresses when no budget data is
    /// available (#2267).
    #[serde(default = "default_budget_hint_enabled")]
    pub budget_hint_enabled: bool,
    /// Background task supervisor tuning. Controls concurrency limits and turn-boundary abort.
    #[serde(default)]
    pub supervisor: TaskSupervisorConfig,
    /// Inject a `<current_time>` reminder into the volatile system prompt block every N agent
    /// turns (#6361, spec 070 FR-003). Opt-in — defaults to `false` so existing prompt content
    /// and token budget are unaffected unless explicitly enabled (NFR-005). Complementary to
    /// the always-available `get_current_time` tool, which covers time-awareness within a
    /// single long-running turn where this per-turn injection cannot re-fire.
    #[serde(default = "default_time_reminder_enabled")]
    pub time_reminder_enabled: bool,
    /// Number of agent turns between `<current_time>` reminder injections when
    /// `time_reminder_enabled = true` (#6361, spec 070 FR-004). Named after Codex's
    /// `reminder_interval_model_requests`, but counts agent turn-cycles (`sidequest.turn_counter`)
    /// rather than individual model requests — the mandated injection hook
    /// (`rebuild_system_prompt`) runs once per turn, before the tool loop, so a literal
    /// per-model-request cadence is unreachable there.
    #[serde(default = "default_time_reminder_interval_requests")]
    pub time_reminder_interval_requests: u32,
}

fn default_budget_hint_enabled() -> bool {
    true
}

fn default_time_reminder_enabled() -> bool {
    false
}

fn default_time_reminder_interval_requests() -> u32 {
    10
}

fn default_goal_max_text_chars() -> usize {
    2000
}

fn default_goal_max_history() -> usize {
    50
}

fn default_autonomous_max_turns() -> u32 {
    20
}

fn default_verify_interval() -> u32 {
    5
}

fn default_supervisor_timeout_secs() -> u64 {
    30
}

fn default_max_stuck_count() -> u32 {
    3
}

fn default_autonomous_turn_delay_ms() -> u64 {
    500
}

fn default_autonomous_turn_timeout_secs() -> u64 {
    300
}

fn default_max_supervisor_fail_count() -> u32 {
    3
}

/// Long-horizon goal lifecycle configuration (`[goals]` TOML section).
///
/// When enabled, the agent tracks a single active goal across turns, injecting an
/// `<active_goal>` block into the volatile system-prompt region and accounting for
/// token consumption per turn.
///
/// Set `autonomous_enabled = true` to allow the agent to run multi-turn goal execution
/// without waiting for user input between turns. A supervisor LLM call periodically checks
/// whether the goal condition has been satisfied.
///
/// # Example (TOML)
///
/// ```toml
/// [goals]
/// enabled = true
/// autonomous_enabled = true
/// autonomous_max_turns = 20
/// supervisor_provider = "fast"
/// verify_interval = 5
/// supervisor_timeout_secs = 30
/// max_stuck_count = 3
/// autonomous_turn_delay_ms = 500
/// default_token_budget = 50000
/// ```
#[expect(
    clippy::struct_excessive_bools,
    reason = "GoalConfig These independent flags belong to the same configuration or state object and are set or read together"
)] // config struct — boolean flags are idiomatic for TOML-deserialized configuration
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct GoalConfig {
    /// Enable the goal lifecycle subsystem. Default: `false`.
    pub enabled: bool,
    /// Inject `<active_goal>` block into the volatile system-prompt region. Default: `true`.
    pub inject_into_system_prompt: bool,
    /// Maximum characters allowed for goal text at creation time. Default: `2000`.
    #[serde(default = "default_goal_max_text_chars")]
    pub max_text_chars: usize,
    /// Default token budget for new goals (`None` = unlimited). Default: `None`.
    pub default_token_budget: Option<u64>,
    /// Maximum number of goals to return in `/goal list`. Default: `50`.
    #[serde(default = "default_goal_max_history")]
    pub max_history: usize,
    /// Enable autonomous multi-turn execution mode (`/goal create ... --auto`). Default: `false`.
    pub autonomous_enabled: bool,
    /// Maximum number of turns the agent may run without user input per session. Default: `20`.
    #[serde(default = "default_autonomous_max_turns")]
    pub autonomous_max_turns: u32,
    /// Provider name for the supervisor verifier LLM call (references `[[llm.providers]] name`).
    /// Falls back to the main provider when `None`.
    pub supervisor_provider: Option<ProviderName>,
    /// How many turns to execute between supervisor verification checks. Default: `5`.
    #[serde(default = "default_verify_interval")]
    pub verify_interval: u32,
    /// Timeout in seconds for a single supervisor verification LLM call. Default: `30`.
    #[serde(default = "default_supervisor_timeout_secs")]
    pub supervisor_timeout_secs: u64,
    /// Maximum consecutive stuck-turn detections before the session is aborted. Default: `3`.
    #[serde(default = "default_max_stuck_count")]
    pub max_stuck_count: u32,
    /// Delay in milliseconds between autonomous turns to avoid busy-looping. Default: `500`.
    #[serde(default = "default_autonomous_turn_delay_ms")]
    pub autonomous_turn_delay_ms: u64,
    /// Maximum wall-clock time in seconds for a single autonomous LLM turn before it is
    /// cancelled and the session transitions to `Stuck`. Default: `300` (5 minutes).
    #[serde(default = "default_autonomous_turn_timeout_secs")]
    pub autonomous_turn_timeout_secs: u64,
    /// Maximum consecutive supervisor verification failures before the session is paused.
    /// Default: `3`.
    #[serde(default = "default_max_supervisor_fail_count")]
    pub max_supervisor_fail_count: u32,
    /// After a user turn that used tools while a goal is active, run one advisory background
    /// supervisor check and show the report. Requires `enabled`; costs one supervisor LLM call
    /// per such turn. Skipped on channels that cannot deliver between turns (daemon/gateway loopback,
    /// `--json`). Default: `false`.
    pub auto_check: bool,
}

impl Default for GoalConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            inject_into_system_prompt: true,
            max_text_chars: default_goal_max_text_chars(),
            default_token_budget: None,
            max_history: default_goal_max_history(),
            autonomous_enabled: false,
            autonomous_max_turns: default_autonomous_max_turns(),
            supervisor_provider: None,
            verify_interval: default_verify_interval(),
            supervisor_timeout_secs: default_supervisor_timeout_secs(),
            max_stuck_count: default_max_stuck_count(),
            autonomous_turn_delay_ms: default_autonomous_turn_delay_ms(),
            autonomous_turn_timeout_secs: default_autonomous_turn_timeout_secs(),
            max_supervisor_fail_count: default_max_supervisor_fail_count(),
            auto_check: false,
        }
    }
}

fn default_enrichment_limit() -> usize {
    4
}

fn default_telemetry_limit() -> usize {
    8
}

fn default_background_shell_limit() -> usize {
    8
}

/// Background task supervisor configuration, nested under `[agent.supervisor]` in TOML.
///
/// Controls per-class concurrency limits and turn-boundary behaviour for the
/// `BackgroundSupervisor` in `zeph-core`.
/// All fields have sensible defaults that match the Phase 1 hardcoded values; only change
/// these if you observe excessive background task drops under load.
///
/// # Example (TOML)
///
/// ```toml
/// [agent.supervisor]
/// enrichment_limit = 4
/// telemetry_limit = 8
/// abort_enrichment_on_turn = false
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct TaskSupervisorConfig {
    /// Maximum concurrent enrichment tasks (summarization, graph/persona/trajectory extraction).
    /// Default: `4`.
    #[serde(default = "default_enrichment_limit")]
    pub enrichment_limit: usize,
    /// Maximum concurrent telemetry tasks (audit log writes, graph count sync).
    /// Default: `8`.
    #[serde(default = "default_telemetry_limit")]
    pub telemetry_limit: usize,
    /// Abort all inflight enrichment tasks when a new turn starts, to prevent backlog buildup.
    /// Idle ticks never abort. Default: `false`.
    #[serde(default)]
    pub abort_enrichment_on_turn: bool,
    /// Maximum concurrent background shell runs tracked by the supervisor.
    ///
    /// Should match `tools.shell.max_background_runs` so both layers agree on capacity.
    /// Default: `8`.
    #[serde(default = "default_background_shell_limit")]
    pub background_shell_limit: usize,
}

impl Default for TaskSupervisorConfig {
    fn default() -> Self {
        Self {
            enrichment_limit: default_enrichment_limit(),
            telemetry_limit: default_telemetry_limit(),
            abort_enrichment_on_turn: false,
            background_shell_limit: default_background_shell_limit(),
        }
    }
}

/// Sub-agent pool configuration, nested under `[agents]` in TOML.
///
/// When `enabled = true`, the agent can spawn isolated sub-agent sessions from
/// SKILL.md-based agent definitions. Sub-agents inherit the parent's provider pool
/// unless overridden by `model` in their definition frontmatter.
///
/// # Example (TOML)
///
/// ```toml
/// [agents]
/// enabled = true
/// delegation_mode = "explicit_request_only"
/// max_concurrent = 3
/// max_spawn_depth = 2
/// max_spawns_per_session = 50
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These independent flags belong to the same configuration or state object and are set or read together"
)] // independent config toggles; bitflags or enum would obscure semantics without reducing complexity
pub struct SubAgentConfig {
    /// Enable the sub-agent subsystem. Default: `false`.
    ///
    /// Outer kill switch: when `false`, the effective [`delegation_mode`][Self::delegation_mode]
    /// is always [`DelegationMode::Disabled`] regardless of that field's configured value
    /// (spec `042-subagent-delegation-mode-parity` FR-002).
    pub enabled: bool,
    /// Whether the main agent may spawn sub-agents, and who may trigger it: `disabled` /
    /// `explicit_request_only` / `proactive`. Default: [`DelegationMode::Proactive`] (preserves
    /// the subsystem's unconstrained behavior prior to this field's introduction, per FR-008).
    /// Overridable via `ZEPH_AGENTS_DELEGATION_MODE` or the `--delegation-mode` CLI flag.
    #[serde(default)]
    pub delegation_mode: DelegationMode,
    /// Maximum number of sub-agents that can run concurrently.
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    /// Maximum cumulative number of sub-agents that may be spawned within a single session,
    /// independent of [`max_concurrent`][Self::max_concurrent] (in-flight limit) and
    /// [`max_spawn_depth`][Self::max_spawn_depth] (recursion limit). Guards against a shallow,
    /// low-concurrency but high-frequency sequential delegation loop that neither of those
    /// limits would catch (issue #6545). `0` = unlimited. The counter resets at session start
    /// and is shared across every spawn chokepoint (`SubAgentManager::spawn`/`resume` and the
    /// ACP `/subagent spawn` path). Default: `100`.
    #[serde(default = "default_max_spawns_per_session")]
    pub max_spawns_per_session: usize,
    /// Additional directories to search for `.agent.md` definition files.
    pub extra_dirs: Vec<PathBuf>,
    /// User-level agents directory.
    #[serde(default)]
    pub user_agents_dir: Option<PathBuf>,
    /// Default permission mode applied to sub-agents that do not specify one.
    pub default_permission_mode: Option<PermissionMode>,
    /// Global denylist applied to all sub-agents in addition to per-agent `tools.except`.
    #[serde(default)]
    pub default_disallowed_tools: Vec<String>,
    /// Allow sub-agents to use `bypass_permissions` mode.
    #[serde(default)]
    pub allow_bypass_permissions: bool,
    /// Default memory scope applied to sub-agents that do not set `memory` in their definition.
    #[serde(default)]
    pub default_memory_scope: Option<MemoryScope>,
    /// Lifecycle hooks executed when any sub-agent starts or stops.
    #[serde(default)]
    pub hooks: SubAgentLifecycleHooks,
    /// Directory where transcript JSONL files and meta sidecars are stored.
    #[serde(default)]
    pub transcript_dir: Option<PathBuf>,
    /// Enable writing JSONL transcripts for sub-agent sessions.
    #[serde(default = "default_transcript_enabled")]
    pub transcript_enabled: bool,
    /// Maximum number of `.jsonl` transcript files to keep.
    #[serde(default = "default_transcript_max_files")]
    pub transcript_max_files: usize,
    /// Forward each running sub-agent's full, untruncated per-turn text/thinking output to
    /// an active consumer surface (TUI runtime detail view and/or `--bare` stdout) as it is
    /// produced, instead of only the 120-char once-per-turn status snippet (issue #6359,
    /// spec `068-subagent-transcript-forward`). Default: `false` — disabling it (the
    /// default) preserves today's exact `SubAgentStatus`/`collect()` behavior byte-for-byte.
    /// Mirrors `CLAUDE_CODE_FORWARD_SUBAGENT_TEXT`; overridable via
    /// `ZEPH_AGENTS_FORWARD_TRANSCRIPT` or the `--forward-subagent-text` CLI flag.
    #[serde(default)]
    pub forward_transcript: bool,
    /// Number of recent parent conversation turns to pass to spawned sub-agents.
    /// Set to 0 to disable history propagation.
    #[serde(default = "default_context_window_turns")]
    pub context_window_turns: usize,
    /// Maximum nesting depth for sub-agent spawns.
    #[serde(default = "default_max_spawn_depth")]
    pub max_spawn_depth: u32,
    /// How parent context is injected into the sub-agent's task prompt.
    #[serde(default)]
    pub context_injection_mode: ContextInjectionMode,
    /// Whether to sanitize parent conversation history before passing to a spawned sub-agent.
    ///
    /// Defaults to [`ParentContextPolicy::InheritSanitized`] which runs each text message part
    /// through the IPI sanitizer, stripping prompt-injection payloads that may have entered the
    /// parent history via tool results, web scrapes, or A2A messages.
    #[serde(default)]
    pub parent_context_policy: ParentContextPolicy,
    /// Maximum number of parent messages to inject, independent of `context_window_turns`.
    ///
    /// Acts as a hard upper bound on context propagation volume to limit the blast radius
    /// of poisoned histories.  When `max_parent_messages < context_window_turns * 2` this cap
    /// wins and fewer messages are passed; otherwise `context_window_turns * 2` is the binding
    /// limit.  The tighter of the two limits always applies.
    #[serde(default = "default_max_parent_messages")]
    pub max_parent_messages: usize,
    /// Maximum count of Unicode scalar values (chars, not bytes) for the `Summary` and
    /// `LastAssistantTurn` context injection modes.
    ///
    /// When `context_injection_mode = "summary"`, the extracted summary is truncated to this
    /// many characters at a UTF-8 char boundary before being prepended to the sub-agent's task
    /// prompt. When `context_injection_mode = "last_assistant_turn"` (the default), the raw
    /// last-assistant-turn content spliced into the task prompt is capped the same way.
    /// Consistent with the `max_state_chars` naming convention.
    ///
    /// Default: `600` (≈200 tokens at 3 chars/token).
    #[serde(default = "default_summary_max_chars")]
    pub summary_max_chars: usize,
    /// Maximum wall time in seconds for a single LLM call inside a sub-agent turn.
    ///
    /// If the provider does not return a response within this window, the call is
    /// cancelled and the sub-agent turn fails with a timeout error. Default: 120.
    #[serde(default = "default_llm_timeout_secs")]
    pub llm_timeout_secs: u64,
    /// Worktree isolation settings propagated from the top-level `[worktree]` section.
    ///
    /// Passed to the subagent manager's spawn function so it can determine whether
    /// and how to create a per-agent git worktree without needing a reference to
    /// the full `Config`.
    ///
    /// # Invariant
    ///
    /// This field is always populated from `Config::worktree` in `runner.rs` bootstrap.
    /// Do not set defaults independently — changes here will not take effect in production
    /// because the bootstrap overwrites this value before passing it to `SubAgentManager`.
    #[serde(default)]
    pub worktree: crate::worktree::WorktreeConfig,
    /// Live inter-sub-agent messaging settings (spec `087-subagent-peer-messaging`).
    #[serde(default)]
    pub peer_messaging: PeerMessagingConfig,
    /// Whether sub-agents receive the parent's instruction-file blocks (CLAUDE.md, AGENTS.md,
    /// ...) in their system prompt: `inherit` (default) or `none`. Overridable per definition
    /// via `permissions.instructions` (issue #7157).
    #[serde(default)]
    pub instructions: SubagentInstructions,
}

impl Default for SubAgentConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            delegation_mode: DelegationMode::default(),
            max_concurrent: default_max_concurrent(),
            max_spawns_per_session: default_max_spawns_per_session(),
            extra_dirs: Vec::new(),
            user_agents_dir: None,
            default_permission_mode: None,
            default_disallowed_tools: Vec::new(),
            allow_bypass_permissions: false,
            default_memory_scope: None,
            hooks: SubAgentLifecycleHooks::default(),
            transcript_dir: None,
            transcript_enabled: default_transcript_enabled(),
            transcript_max_files: default_transcript_max_files(),
            forward_transcript: false,
            context_window_turns: default_context_window_turns(),
            max_spawn_depth: default_max_spawn_depth(),
            context_injection_mode: ContextInjectionMode::default(),
            parent_context_policy: ParentContextPolicy::default(),
            max_parent_messages: default_max_parent_messages(),
            summary_max_chars: default_summary_max_chars(),
            llm_timeout_secs: default_llm_timeout_secs(),
            worktree: crate::worktree::WorktreeConfig::default(),
            peer_messaging: PeerMessagingConfig::default(),
            instructions: SubagentInstructions::default(),
        }
    }
}

impl SubAgentConfig {
    /// Resolve [`enabled`][Self::enabled] and [`delegation_mode`][Self::delegation_mode] into
    /// the single effective mode that must be enforced at every spawn call site (spec
    /// `042-subagent-delegation-mode-parity` FR-002, issue #5857).
    ///
    /// `enabled` is the outer kill switch: `enabled = false` always resolves to
    /// [`DelegationMode::Disabled`], regardless of the configured `delegation_mode` value.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_config::{DelegationMode, SubAgentConfig};
    ///
    /// let mut cfg = SubAgentConfig {
    ///     enabled: false,
    ///     delegation_mode: DelegationMode::Proactive,
    ///     ..SubAgentConfig::default()
    /// };
    /// assert_eq!(cfg.effective_delegation_mode(), DelegationMode::Disabled);
    ///
    /// cfg.enabled = true;
    /// assert_eq!(cfg.effective_delegation_mode(), DelegationMode::Proactive);
    /// ```
    #[must_use]
    pub fn effective_delegation_mode(&self) -> DelegationMode {
        if self.enabled {
            self.delegation_mode
        } else {
            DelegationMode::Disabled
        }
    }
}

fn default_peer_messaging_enabled() -> bool {
    true
}

fn default_peer_mailbox_capacity() -> usize {
    32
}

fn default_peer_max_body_bytes() -> usize {
    8192
}

fn default_peer_max_wait_ms() -> u64 {
    30_000
}

/// Live inter-sub-agent messaging settings (spec `087-subagent-peer-messaging`,
/// issue #5871).
///
/// Governs the bounded mailbox every addressable agent (parent and sub-agents) is
/// registered with, and the three peer-messaging tools (`send_peer_message`,
/// `check_messages`, `list_peers`) a spawned sub-agent's tool executor exposes.
///
/// # Examples
///
/// ```toml
/// [agents.peer_messaging]
/// enabled = true          # kill switch
/// mailbox_capacity = 32   # bounded queue per agent
/// max_body_bytes = 8192   # per-message cap
/// max_wait_ms = 30000     # ceiling for check_messages(wait_ms)
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct PeerMessagingConfig {
    /// Kill switch. When `false`, no route is registered for any spawn and the three
    /// peer-messaging tools are absent from every sub-agent's tool catalog.
    #[serde(default = "default_peer_messaging_enabled")]
    pub enabled: bool,
    /// Bounded inbound message queue capacity per addressable agent.
    #[serde(default = "default_peer_mailbox_capacity")]
    pub mailbox_capacity: usize,
    /// Maximum size, in bytes, of a single message body.
    #[serde(default = "default_peer_max_body_bytes")]
    pub max_body_bytes: usize,
    /// Ceiling, in milliseconds, for the `check_messages` tool's optional `wait_ms` argument.
    #[serde(default = "default_peer_max_wait_ms")]
    pub max_wait_ms: u64,
}

impl Default for PeerMessagingConfig {
    fn default() -> Self {
        Self {
            enabled: default_peer_messaging_enabled(),
            mailbox_capacity: default_peer_mailbox_capacity(),
            max_body_bytes: default_peer_max_body_bytes(),
            max_wait_ms: default_peer_max_wait_ms(),
        }
    }
}

/// Config-level lifecycle hooks fired when any sub-agent starts or stops.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SubAgentLifecycleHooks {
    /// Hooks run after a sub-agent is spawned (fire-and-forget).
    pub start: Vec<HookDef>,
    /// Hooks run after a sub-agent finishes or is cancelled (fire-and-forget).
    pub stop: Vec<HookDef>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_config_defaults() {
        let cfg = SubAgentConfig::default();
        assert_eq!(cfg.context_window_turns, 10);
        assert_eq!(cfg.max_spawn_depth, 3);
        assert_eq!(
            cfg.context_injection_mode,
            ContextInjectionMode::LastAssistantTurn
        );
        assert_eq!(
            cfg.parent_context_policy,
            ParentContextPolicy::InheritSanitized
        );
        assert_eq!(cfg.max_parent_messages, 20);
        assert!(
            !cfg.forward_transcript,
            "forward_transcript must default to false (NFR-003)"
        );
    }

    #[test]
    fn peer_messaging_config_defaults() {
        let cfg = PeerMessagingConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.mailbox_capacity, 32);
        assert_eq!(cfg.max_body_bytes, 8192);
        assert_eq!(cfg.max_wait_ms, 30_000);
    }

    #[test]
    fn peer_messaging_config_omitted_key_defaults_to_enabled() {
        let toml_str = "enabled = true\n";
        let cfg: SubAgentConfig = toml::from_str(toml_str).unwrap();
        assert!(cfg.peer_messaging.enabled);
        assert_eq!(cfg.peer_messaging.mailbox_capacity, 32);
    }

    #[test]
    fn subagent_config_max_spawns_per_session_default_direct() {
        // Direct-Default assertion (distinct from the serde round-trip below): catches a
        // forgotten `impl Default` entry, which the per-field serde attribute would otherwise
        // mask on every serde-loaded path while every non-serde caller silently got `0`.
        assert_eq!(SubAgentConfig::default().max_spawns_per_session, 100);
    }

    #[test]
    fn subagent_config_max_spawns_per_session_omitted_key_defaults_100() {
        // Serde round-trip: a present `[agents]` section with the key absent must not
        // silently resolve to `0` (unlimited) — that would recreate the exact "safety net
        // ships disabled" defect class #6469/PR #6528 fixed for the tool-call/cost guardrails.
        let toml_str = "enabled = true\nmax_concurrent = 3";
        let cfg: SubAgentConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.max_spawns_per_session, 100);
    }

    #[test]
    fn subagent_config_deserialize_max_spawns_per_session() {
        let toml_str = "max_spawns_per_session = 50";
        let cfg: SubAgentConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.max_spawns_per_session, 50);
    }

    #[test]
    fn subagent_config_delegation_mode_defaults_proactive() {
        let cfg = SubAgentConfig::default();
        assert_eq!(cfg.delegation_mode, DelegationMode::Proactive);
    }

    #[test]
    fn subagent_config_deserialize_delegation_mode() {
        let toml_str = "enabled = true\ndelegation_mode = \"explicit_request_only\"";
        let cfg: SubAgentConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.delegation_mode, DelegationMode::ExplicitRequestOnly);
    }

    #[test]
    fn subagent_config_delegation_mode_omitted_defaults_proactive() {
        let toml_str = "enabled = true";
        let cfg: SubAgentConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.delegation_mode, DelegationMode::Proactive);
    }

    #[test]
    fn subagent_config_delegation_mode_rejects_unknown_value() {
        let toml_str = "delegation_mode = \"sometimes\"";
        let result: Result<SubAgentConfig, _> = toml::from_str(toml_str);
        assert!(result.is_err(), "unrecognized value must fail to parse");
    }

    #[test]
    fn permits_explicit_allow_list() {
        assert!(DelegationMode::Proactive.permits_explicit());
        assert!(DelegationMode::ExplicitRequestOnly.permits_explicit());
        assert!(!DelegationMode::Disabled.permits_explicit());
    }

    #[test]
    fn effective_delegation_mode_disabled_when_not_enabled() {
        let cfg = SubAgentConfig {
            enabled: false,
            delegation_mode: DelegationMode::Proactive,
            ..SubAgentConfig::default()
        };
        assert_eq!(cfg.effective_delegation_mode(), DelegationMode::Disabled);
    }

    #[test]
    fn effective_delegation_mode_passes_through_when_enabled() {
        for mode in [
            DelegationMode::Disabled,
            DelegationMode::ExplicitRequestOnly,
            DelegationMode::Proactive,
        ] {
            let cfg = SubAgentConfig {
                enabled: true,
                delegation_mode: mode,
                ..SubAgentConfig::default()
            };
            assert_eq!(cfg.effective_delegation_mode(), mode);
        }
    }

    #[test]
    fn subagent_config_deserialize_forward_transcript() {
        let toml_str = "forward_transcript = true";
        let cfg: SubAgentConfig = toml::from_str(toml_str).unwrap();
        assert!(cfg.forward_transcript);
    }

    #[test]
    fn subagent_config_forward_transcript_omitted_defaults_false() {
        let toml_str = "enabled = true";
        let cfg: SubAgentConfig = toml::from_str(toml_str).unwrap();
        assert!(!cfg.forward_transcript);
    }

    #[test]
    fn subagent_config_deserialize_new_fields() {
        let toml_str = r#"
            enabled = true
            context_window_turns = 5
            max_spawn_depth = 2
            context_injection_mode = "none"
        "#;
        let cfg: SubAgentConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.context_window_turns, 5);
        assert_eq!(cfg.max_spawn_depth, 2);
        assert_eq!(cfg.context_injection_mode, ContextInjectionMode::None);
    }

    #[test]
    fn subagent_config_deserialize_parent_context_policy() {
        let toml_str = r#"
            parent_context_policy = "none"
            max_parent_messages = 10
        "#;
        let cfg: SubAgentConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.parent_context_policy, ParentContextPolicy::None);
        assert_eq!(cfg.max_parent_messages, 10);
    }

    #[test]
    fn subagent_config_deserialize_parent_context_policy_inherit_sanitized() {
        let toml_str = r#"
            parent_context_policy = "inherit_sanitized"
        "#;
        let cfg: SubAgentConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(
            cfg.parent_context_policy,
            ParentContextPolicy::InheritSanitized
        );
    }

    #[test]
    fn model_spec_deserialize_inherit() {
        let spec: ModelSpec = serde_json::from_str("\"inherit\"").unwrap();
        assert_eq!(spec, ModelSpec::Inherit);
    }

    #[test]
    fn model_spec_deserialize_named() {
        let spec: ModelSpec = serde_json::from_str("\"fast\"").unwrap();
        assert_eq!(spec, ModelSpec::Named("fast".to_owned()));
    }

    #[test]
    fn model_spec_as_str() {
        assert_eq!(ModelSpec::Inherit.as_str(), "inherit");
        assert_eq!(ModelSpec::Named("x".to_owned()).as_str(), "x");
    }

    #[test]
    fn focus_config_auto_consolidate_min_window_default_is_six() {
        let cfg = FocusConfig::default();
        assert_eq!(cfg.auto_consolidate_min_window, 6);
    }

    #[test]
    fn focus_config_auto_consolidate_min_window_deserializes() {
        let toml_str = "auto_consolidate_min_window = 10";
        let cfg: FocusConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.auto_consolidate_min_window, 10);
    }

    #[test]
    fn goal_config_new_field_defaults() {
        let cfg = GoalConfig::default();
        assert_eq!(cfg.autonomous_turn_timeout_secs, 300);
        assert_eq!(cfg.max_supervisor_fail_count, 3);
    }

    #[test]
    fn goal_config_new_fields_deserialize() {
        let toml_str = r"
            autonomous_turn_timeout_secs = 120
            max_supervisor_fail_count = 5
        ";
        let cfg: GoalConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.autonomous_turn_timeout_secs, 120);
        assert_eq!(cfg.max_supervisor_fail_count, 5);
    }

    #[test]
    fn goal_config_auto_check_defaults_off_and_deserializes() {
        assert!(!GoalConfig::default().auto_check);
        let cfg: GoalConfig = toml::from_str("enabled = true\nauto_check = true").unwrap();
        assert!(cfg.auto_check);
        assert!(
            !toml::from_str::<GoalConfig>("enabled = true")
                .unwrap()
                .auto_check
        );
    }

    #[test]
    fn goal_config_omitted_new_fields_use_defaults() {
        let toml_str = "enabled = true";
        let cfg: GoalConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.autonomous_turn_timeout_secs, 300);
        assert_eq!(cfg.max_supervisor_fail_count, 3);
    }
}
