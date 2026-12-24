// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tool execution abstraction, shell backend, web scraping, and audit logging for Zeph.
//!
//! This crate provides the [`ToolExecutor`] trait and its concrete implementations:
//!
//! - [`ShellExecutor`] — executes bash blocks from LLM responses with sandboxing, blocklists,
//!   output filtering, transactional rollback, and audit logging.
//! - [`WebScrapeExecutor`] — fetches and scrapes web pages via CSS selectors, with SSRF
//!   protection and domain policies.
//! - [`WebSearchExecutor`] — issues a natural-language query to an external search API and
//!   returns ranked results, without requiring a pre-known URL.
//! - [`CompositeExecutor`] — chains two executors with first-match-wins dispatch.
//! - [`FileExecutor`] — reads and writes local files within a sandbox.
//! - [`DiagnosticsExecutor`] — exposes agent self-diagnostics as a tool.
//!
//! # Architecture
//!
//! The primary abstraction is [`ToolExecutor`], an async trait implemented by every backend.
//! When dynamic dispatch is needed (e.g., storing heterogeneous executors in a `Vec`), use
//! [`ErasedToolExecutor`] or wrap with [`DynExecutor`].
//!
//! Tool calls originate from two paths:
//!
//! 1. **Fenced code blocks** — legacy LLM responses containing ` ```bash ` or ` ```scrape `
//!    blocks dispatched via [`ToolExecutor::execute`].
//! 2. **Structured tool calls** — modern JSON tool calls dispatched via
//!    [`ToolExecutor::execute_tool_call`].
//!
//! # Security
//!
//! Every executor enforces security controls before execution:
//!
//! - [`ShellExecutor`] checks the command against a blocklist, validates paths against an
//!   allowlist sandbox, and optionally requires user confirmation for destructive patterns.
//! - [`WebScrapeExecutor`] validates the URL scheme (HTTPS only), resolves DNS, and rejects
//!   private-network addresses (SSRF protection).
//! - [`AuditLogger`] writes a structured JSONL entry for every tool invocation.
//!
//! # Example
//!
//! ```rust,no_run
//! use zeph_tools::{ShellExecutor, ToolExecutor, ShellConfig};
//!
//! # async fn example() {
//! let config = ShellConfig::default();
//! let executor = ShellExecutor::new(&config);
//!
//! // Execute a fenced bash block from an LLM response.
//! let response = "```bash\necho hello\n```";
//! if let Ok(Some(output)) = executor.execute(response).await {
//!     println!("{}", output.summary);
//! }
//! # }
//! ```

#![cfg_attr(not(test), warn(clippy::string_slice))]
#![cfg_attr(not(test), warn(clippy::unwrap_used, clippy::expect_used))]

// TODO(#6935): post-v1.0 — re-evaluate splitting executor / web / shell into sub-crates if compile times degrade.

pub mod adversarial_gate;
pub mod adversarial_policy;
pub mod anomaly;
pub mod audit;
pub mod cache;
pub mod composite;
pub mod compression;
pub mod config;
pub mod cwd;
pub mod diagnostics;
pub mod domain_match;
pub mod error_taxonomy;
pub mod execution_context;
pub mod executor;
pub mod executor_delegate;
pub mod file;
pub mod filter;
pub mod moderation;
pub mod net;
pub mod permissions;
pub mod policy;
pub mod policy_gate;
pub mod registry;
pub mod risk_chain;
pub mod sandbox;
pub mod schema_filter;
pub mod scope;
pub mod scrape;
pub mod search;
pub mod search_code;
pub mod shadow_probe;
pub mod shell;
pub mod time;
pub mod tool_filter;
pub mod tool_id;
mod tool_source;
pub mod trust_gate;
pub mod trust_level;
pub mod utility;
pub mod verifier;
pub use adversarial_gate::AdversarialPolicyGateExecutor;
pub use adversarial_policy::{
    POLICY_REFUSAL_RESPONSE, PolicyDecision as AdversarialPolicyDecision, PolicyLlmClient,
    PolicyMessage, PolicyRole, PolicyValidator, parse_policy_lines,
};
pub use anomaly::{AnomalyDetector, AnomalySeverity, is_reasoning_model};
pub use audit::{
    AuditEntry, AuditErrorCategory, AuditErrorDomain, AuditLogger, AuditResult, EgressEvent,
    VigilRiskLevel, chrono_now, log_tool_risk_summary,
};
pub use cache::{CacheKey, ToolResultCache, is_cacheable};
pub use composite::{CompositeExecutor, OptionalExecutor};
pub use compression::{
    CompressedExecutor, CompressionError, CompressionRule, CompressionRuleStore,
    IdentityCompressor, OutputCompressor, RuleBasedCompressor, safe_compile,
};
pub use config::{build_permission_policy, validate_sandbox_denied_domains};
pub use cwd::{SetCwdExecutor, resolve_and_set_cwd};
pub use diagnostics::DiagnosticsExecutor;
pub use error_taxonomy::{
    ErrorDomain, ToolErrorCategory, ToolErrorFeedback, ToolInvocationPhase, classify_http_status,
    classify_io_error,
};
pub use execution_context::ExecutionContext;
pub use executor::{
    CallAttribution, CallerId, CheckpointActionResult, CheckpointEntryView, CheckpointListResult,
    ClaimSource, DiffData, DynExecutor, ErasedToolExecutor, ErrorKind, FilterStats,
    MAX_TOOL_OUTPUT_CHARS, SyntheticKind, TOOL_EVENT_CHANNEL_CAP, ToolCall, ToolError, ToolEvent,
    ToolEventRx, ToolEventTx, ToolExecutor, ToolOutput, ToolStatus, truncate_tool_output,
    truncate_tool_output_at,
};
pub use file::FileExecutor;
pub use filter::{
    CommandMatcher, FilterConfidence, FilterMetrics, FilterResult, OutputFilter,
    OutputFilterRegistry, sanitize_output, strip_ansi,
};
pub use moderation::{
    DeleteAllReactionsParams, DeleteReactionParams, ModerationError, ModerationExecutor,
    ReactionModerationBackend,
};
pub use net::is_private_ip;
pub use permissions::PermissionPolicy;
pub use policy::{PolicyCompileError, PolicyContext, PolicyDecision, PolicyEnforcer};
pub use policy_gate::{PolicyGateExecutor, RiskSignalQueue, TrajectoryRiskSlot};
pub use registry::{
    McpToolIds, McpToolIdsHandle, McpToolIdsWriter, ToolRegistry, sanitize_tool_id,
};
pub use risk_chain::{ChainPattern, RiskChainAccumulator, RiskChainVerdict, RiskTag};
#[cfg(target_os = "macos")]
pub use sandbox::MacosSandbox;
pub use sandbox::{
    NoopSandbox, Sandbox, SandboxError, SandboxGuard, SandboxPolicy, build_sandbox,
    build_sandbox_with_policy,
};
pub use schema_filter::{
    DependencyExclusion, InclusionReason, ToolDependencyGraph, ToolEmbedding, ToolFilterResult,
    ToolSchemaFilter,
};
pub use scope::{ScopeError, ScopeWarning, ScopedToolExecutor, ToolScope, build_scoped_executor};
pub use scrape::WebScrapeExecutor;
pub use search::{
    BraveSearchProvider, SearchBackend, SearchError, SearchProvider, SearchResult,
    WebSearchExecutor,
};
pub use search_code::{
    LspSearchBackend, SearchCodeExecutor, SearchCodeHit, SearchCodeSource, SemanticSearchBackend,
};
pub use shadow_probe::{ProbeGate, ProbeOutcome, ShadowProbeExecutor};
pub use shell::background::{BackgroundCompletion, BackgroundRunSnapshot, RunId};
pub use shell::{
    DEFAULT_BLOCKED_COMMANDS, NETWORK_COMMANDS, SHELL_INTERPRETERS, SafeFixSuggestion,
    ShellExecutor, ShellOutputEnvelope, ShellPolicyHandle, check_blocklist, deobfuscate_command,
    effective_shell_command, is_blocked_rm_worktrees,
};
pub use time::GetCurrentTimeExecutor;
pub use tool_filter::ToolFilter;
pub use tool_source::{BodyAuthor, ResolvedToolSource};
pub use trust_gate::{ToolDirectory, TrustGateExecutor};
pub use trust_level::SkillTrustLevel;
pub use utility::{
    UtilityAction, UtilityContext, UtilityScore, UtilityScorer, has_explicit_tool_request,
};
pub use verifier::{
    DestructiveCommandVerifier, FirewallVerifier, GateOutcome, InjectionPatternVerifier,
    PreDispatchBlock, PreDispatchBlockSink, PreExecutionVerifier, UrlGroundingVerifier,
    VerificationResult, VerifierWarning, evaluate_pre_dispatch, pre_execution_refusal,
};
pub use zeph_common::ToolName;
pub use zeph_common::risk::{RiskLevel, RiskSignal};
pub use zeph_config::tools::{
    AdversarialPolicyConfig, AnomalyConfig, AuditConfig, AuditDestination, AuthorizationConfig,
    DefaultEffect, DependencyConfig, EgressConfig, FileConfig, FilterConfig, OverflowConfig,
    PolicyConfig, PolicyEffect, PolicyRuleConfig, ResultCacheConfig, RetryConfig, SandboxConfig,
    SandboxProfile, ScrapeConfig, SearchConfig, SecurityFilterConfig, ShellConfig, TafcConfig,
    ToolDependency, ToolsConfig, UtilityScoringConfig,
};
pub use zeph_config::tools::{
    AutonomyLevel, PermissionAction, PermissionRule, PermissionsConfig, SpeculationMode,
    SpeculativeAllowlistConfig, SpeculativeConfig, SpeculativePatternConfig,
};
pub use zeph_config::tools::{
    DestructiveVerifierConfig, FirewallVerifierConfig, InjectionVerifierConfig,
    PreExecutionVerifierConfig, UrlGroundingVerifierConfig,
};

/// Compile a regex literal that is part of the source code.
#[expect(
    clippy::expect_used,
    reason = "only source literals reach this, and each static using it is exercised by tests"
)]
pub(crate) fn literal_regex(pattern: &'static str) -> regex::Regex {
    regex::Regex::new(pattern).expect("literal regex compiles")
}
