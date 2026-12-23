// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

// The nested `#[tracing::instrument]` async chain in spawn.rs/agent_loop.rs
// (spawn_agent_task -> run_agent_loop -> run_turn) exceeds the default Send
// auto-trait recursion limit of 128 during type-checking.
#![recursion_limit = "256"]
#![cfg_attr(not(test), warn(clippy::string_slice))]

//! Subagent management: spawning, grants, transcripts, and lifecycle hooks.
//!
//! `zeph-subagent` provides the full lifecycle of sub-agent tasks within the Zeph agent
//! framework. It covers:
//!
//! - **Definitions** ([`SubAgentDef`]) — parse YAML/TOML frontmatter from `.md` files,
//!   validate names and permissions, and load from priority-ordered directories.
//! - **Manager** ([`SubAgentManager`]) — spawn, cancel, collect, and resume sub-agent tasks
//!   against a configurable concurrency limit.
//! - **Grants** ([`PermissionGrants`]) — zero-trust TTL-bounded permission tracking for
//!   vault secrets and runtime tool grants.
//! - **Hooks** ([`fire_hooks`]) — run shell commands at `PreToolUse`, `PostToolUse`,
//!   `SubagentStart`, and `SubagentStop` lifecycle events.
//! - **Filter** ([`FilteredToolExecutor`]) — enforce per-agent [`ToolPolicy`] and denylist
//!   on every tool call before it reaches the real executor.
//! - **Transcripts** ([`TranscriptWriter`], [`TranscriptReader`]) — persist conversation
//!   history to JSONL files for session resume and auditing.
//! - **Memory** ([`ensure_memory_dir`], [`load_memory_content`]) — resolve and inject
//!   persistent `MEMORY.md` content into the sub-agent system prompt.
//! - **Commands** ([`AgentCommand`], [`AgentsCommand`]) — typed parsers for `/agent` and
//!   `/agents` slash commands.
//!
//! # Quick start
//!
//! ```rust,no_run
//! use std::sync::Arc;
//! use zeph_subagent::{SubAgentDef, SubAgentManager};
//!
//! // Parse a definition from markdown frontmatter.
//! let content = "---\nname: helper\ndescription: A helpful sub-agent\n---\nYou are a helper.\n";
//! let def = SubAgentDef::parse(content).expect("valid definition");
//! assert_eq!(def.name, "helper");
//!
//! // Create a manager with a concurrency limit of 4.
//! let _manager = SubAgentManager::new(4);
//! ```

mod agent_loop;
pub mod ask_user;
pub mod budget;
pub mod command;
pub mod cwd_guard;
pub mod def;
pub mod durable;
pub mod error;
pub mod filter;
pub mod fleet;
pub mod forward;
pub mod grants;
pub mod hooks;
pub mod manager;
pub mod memory;
pub mod peer;
pub mod resolve;
pub mod state;
pub mod transcript;

/// Internals exposed for acceptance tests only; not part of the public API.
#[doc(hidden)]
pub mod testing {
    pub use crate::agent_loop::{HistoryPins, trim_message_history_pinned as trim_message_history};
}

pub use ask_user::{AskUserQuestion, AskUserReply, SubagentAskUser};
pub use budget::{BudgetGate, DailyLimitReached, SessionSpawnBudget};
pub use command::{AgentCommand, AgentsCommand, SpawnOverrides};
pub use cwd_guard::CwdLock;
pub use def::{
    AskUserGrant, DefinitionWarning, HookEvent, MemoryScope, ModelSpec, PermissionMode,
    SkillFilter, SubAgentDef, SubAgentPermissions, ThinkingEffort, ToolListKind, ToolPolicy,
    is_valid_agent_name,
};
pub use durable::{
    DurableResolverSeat, SubagentResult, await_durable_subagent, make_durable_promise,
    resolve_durable_promise, try_replay_durable_subagent,
};
pub use error::SubAgentError;
pub use filter::{
    FilteredToolExecutor, NetworkDenyToolExecutor, PlanModeExecutor, SkillScope, filter_skills,
    normalize_tool_id,
};
pub use fleet::{FleetRegistry, FleetSessionInfo, FleetSessionStatus, SharedFleetRegistry};
pub use forward::ForwardSurfaces;
pub use grants::{Grant, GrantKind, GrantedSecret, PermissionGrants, SecretRequest};
pub use hooks::{
    HookAction, HookAgentCtx, HookAgentType, HookDef, HookError, HookMatcher, HookOutput,
    HookRunResult, McpDispatch, PostToolHookCall, PostToolUseHookInput, PreToolHookCall,
    SubagentHooks, TOOL_ARGS_JSON_LIMIT, fire_hooks, hook_if_matches, make_base_hook_env,
    matching_hooks, pre_tool_block_message,
};
pub use manager::{
    CredentialScrub, InheritedInstructions, PreExecutionVerifiers, ResumeTarget, SpawnContext,
    SpawnOrigin, SubAgentHandle, SubAgentManager, SubAgentStatus, intersect_allowlists,
};
pub use memory::{ensure_memory_dir, load_memory_content};
pub use resolve::resolve_agent_paths;
pub use state::SubAgentState;
pub use transcript::{
    TranscriptMeta, TranscriptReader, TranscriptWriter, max_message_trust, sweep_old_transcripts,
};
/// Async callback type for spawning an external ACP sub-agent by shell command.
///
/// Returns the sub-agent's text output on success or an error string on failure.
/// Installed via `AgentBuilder::with_acp_subagent_spawn_fn` when the `acp` feature is enabled.
pub type AcpSubagentSpawnFn = std::sync::Arc<
    dyn Fn(
            String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'static>,
        > + Send
        + Sync,
>;
