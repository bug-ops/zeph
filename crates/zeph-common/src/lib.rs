// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared utility functions and security primitives for Zeph crates.
//!
//! This crate provides pure utility functions (text manipulation, network helpers,
//! sanitization primitives), security primitives (`Secret`, `VaultError`), and
//! strongly-typed identifiers (`ToolName`, `SessionId`) that are needed by multiple crates.
//! It has no `zeph-*` dependencies. The optional `treesitter` feature adds tree-sitter
//! query constants and helpers.

#![cfg_attr(not(test), warn(clippy::string_slice))]

pub mod anchor;
pub mod audit;
pub mod clock;
pub mod config;
pub mod deep_link;
pub mod delimiter;
pub mod error_taxonomy;
pub mod fidelity;
pub mod fs_secure;
pub mod hash;
pub mod hash_chain;
#[cfg(feature = "http")]
#[cfg_attr(docsrs, doc(cfg(feature = "http")))]
pub mod http;
#[cfg(feature = "http-middleware")]
pub mod http_middleware;
pub mod llm_response;
pub mod math;
pub mod memory;
pub mod money;
pub mod monotonic;
pub mod native_tools;
pub mod net;
pub mod path_guard;
pub mod patterns;
#[cfg(unix)]
pub mod pidfile;
pub mod policy;
pub mod quarantine;
pub mod risk;
pub mod sanitize;
pub mod secret;
pub mod secret_redact;
pub mod secrets;
pub mod security;
pub mod security_event;
pub mod spawner;
pub mod task_supervisor;
pub mod text;
pub mod timestamp;
pub mod tool_classification;
pub mod trust_level;
pub mod turn_trust_floor;
pub mod types;

/// Prefix embedded in tool output bodies when the full output was stored externally.
///
/// Format: `[full output stored — ID: {uuid} — {bytes} bytes, use read_overflow tool to retrieve]`
pub const OVERFLOW_NOTICE_PREFIX: &str = "[full output stored \u{2014} ID: ";

pub use clock::{ClockSource, FixedClock, SystemClock};
pub use fidelity::{ContextFidelity, PlannedToolHint};
pub use math::{EmbeddingVector, Normalized, Unnormalized};
pub use monotonic::monotonic_millis;
pub use policy::{PolicyLlmClient, PolicyMessage, PolicyRole};
pub use sanitize::{IdentitySanitizer, OutputSanitizer};
pub use security_event::SecurityEventCategory;
pub use spawner::BlockingSpawner;
pub use task_supervisor::{
    AbortOnDrop, BlockingError, BlockingHandle, MAX_RESTART_DELAY, RestartPolicy, TaskDescriptor,
    TaskHandle, TaskSnapshot, TaskStatus, TaskSupervisor,
};
pub use text::format_tokens;
pub use trust_level::{
    NativeToolKind, SkillTrustLevel, ToolProvenance, ToolResultSource, UntrustedTier,
};
pub use turn_trust_floor::TurnTrustFloor;
pub use types::{
    EmptyToolExecutionId, GoalId, GoalIdError, ProviderName, SessionId, SessionIdError,
    SkillCategory, SkillCategoryError, SkillName, SkillNameError, StopHint, SubgoalId, ToolCallId,
    ToolDefinition, ToolExecutionId, ToolName,
};

#[cfg(feature = "treesitter")]
pub mod treesitter;
