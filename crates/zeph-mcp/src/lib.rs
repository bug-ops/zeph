// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! MCP client lifecycle, multi-server management, and Qdrant tool registry.
//!
//! `zeph-mcp` implements the [Model Context Protocol](https://spec.modelcontextprotocol.io/)
//! client for Zeph. It manages connections to multiple MCP servers simultaneously,
//! discovers and registers their tools, and executes tool calls with a layered security
//! pipeline.
//!
//! # Architecture
//!
//! ```text
//! McpManager ──► McpClient (one per server, via rmcp)
//!     │              └── ToolListChangedHandler (refresh notifications)
//!     │
//!     ├── PolicyEnforcer   (allowlists, denylists, rate limiting)
//!     ├── DefaultMcpProber (pre-connect resource/prompt injection scan)
//!     ├── TrustScoreStore  (per-server persistent score with decay)
//!     ├── EmbeddingAnomalyGuard (post-call drift detection)
//!     └── sanitize_tools() (always-on prompt injection scrubbing)
//!
//! McpToolExecutor ──► McpManager::call_tool()
//!     implements ToolExecutor for zeph-tools dispatch
//!
//! McpToolRegistry ──► Qdrant (vector search for tool discovery)
//! SemanticToolIndex ──► in-memory cosine similarity (fast, no Qdrant)
//! ```
//!
//! # Transport types
//!
//! Servers are connected via three transport types (see [`McpTransport`]):
//!
//! - **Stdio** — spawns a child process; suitable for local MCP servers (e.g. `npx`, `uvx`).
//! - **Http** — streamable HTTP with optional static headers.
//! - **OAuth** — OAuth 2.1 authenticated HTTP; performs a browser-based authorization flow.
//!
//! # Security pipeline
//!
//! Every tool definition goes through the following checks before reaching the agent:
//!
//! 1. **Command allowlist** (`security.rs`) — Stdio server commands must be on the allowlist.
//! 2. **SSRF validation** — HTTP URLs are resolved and blocked if they point to private/reserved IPs.
//! 3. **Pre-connect probing** (`prober.rs`) — scans `resources/list` and `prompts/list` for
//!    injection patterns; updates the persistent trust score.
//! 4. **Attestation** (`attestation.rs`) — compares the actual tool set against the operator's
//!    `expected_tools` list and detects schema drift between connections.
//! 5. **Sanitization** (`sanitize.rs`) — scrubs tool `name`, `description`, and `input_schema`
//!    for prompt injection patterns; always on, cannot be disabled.
//! 6. **Data-flow policy** (`policy.rs`) — blocks high-sensitivity tools on untrusted servers.
//! 7. **Embedding anomaly guard** (`embedding_guard.rs`) — post-call drift detection.
//!
//! # Trust levels
//!
//! Each server is assigned a [`McpTrustLevel`]:
//!
//! - `Trusted` — SSRF skip, all tools exposed (operator-controlled servers).
//! - `Untrusted` (default) — SSRF enforced; fails closed (no tools) when no allowlist is
//!   declared, unless `allow_untrusted_without_allowlist` is explicitly set.
//! - `Sandboxed` — strict mode; only allowlisted tools exposed; elicitation disabled.
//!
//! # Examples
//!
//! Connect to an stdio MCP server and call a tool:
//!
//! ```no_run
//! use std::collections::HashMap;
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! use zeph_mcp::{McpManager, McpTransport, ServerEntry, McpTrustLevel};
//! use zeph_mcp::policy::PolicyEnforcer;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let server = ServerEntry {
//!     id: "filesystem".into(),
//!     transport: McpTransport::Stdio {
//!         command: "npx".to_owned(),
//!         args: vec!["-y".to_owned(), "@modelcontextprotocol/server-filesystem".to_owned()],
//!         env: HashMap::new(),
//!     },
//!     timeout: Duration::from_secs(30),
//!     trust_level: McpTrustLevel::Untrusted,
//!     // No allowlist declared: with the secure default (allow_untrusted_without_allowlist =
//!     // false) this server would expose zero tools. Declare an allowlist to expose tools.
//!     tool_allowlist: Some(vec!["read_file".to_owned(), "list_directory".to_owned()]),
//!     allow_untrusted_without_allowlist: false,
//!     expected_tools: vec![],
//!     roots: vec![],
//!     tool_metadata: HashMap::new(),
//!     elicitation_enabled: false,
//!     elicitation_timeout_secs: 120,
//!     env_isolation: false,
//!     media_passthrough: false,
//! };
//!
//! let manager = McpManager::new(
//!     vec![server],
//!     vec!["npx".to_owned()],
//!     PolicyEnforcer::new(vec![]),
//! );
//!
//! let (tools, _outcomes) = manager.connect_all().await;
//! println!("Connected {} tools", tools.len());
//! # Ok(())
//! # }
//! ```

#![cfg_attr(not(test), warn(clippy::string_slice))]
#![cfg_attr(not(test), warn(clippy::unwrap_used, clippy::expect_used))]

pub mod attestation;
pub mod caller;
pub mod client;
pub mod content;
pub mod elicitation;
pub mod embedding_guard;
pub mod error;
pub mod executor;
pub mod manager;
pub mod oauth;
pub mod policy;
pub mod prober;
pub mod prompt;
pub mod pruning;
pub mod registry;
pub mod roots;
pub mod sanitize;
pub mod security;
pub mod semantic_index;
mod stdio;
pub mod tool;
pub mod tool_list;
pub mod trust_score;

#[cfg(test)]
pub mod testing;

#[cfg(feature = "mock")]
pub mod mock;

pub use attestation::{AttestationResult, ServerTrustBoundary, ToolFingerprint, attest_tools};
pub use caller::McpCaller;
pub use client::{EnvPolicy, OAuthConnectResult, OAuthPending, StderrPolicy, ToolRefreshEvent};
pub use content::{render_content_block, render_content_blocks};
pub use elicitation::ElicitationEvent;
pub use embedding_guard::{EmbeddingAnomalyGuard, EmbeddingGuardEvent, EmbeddingGuardResult};
pub use error::{CallbackStep, McpError, McpErrorCode, OAuthEndpoint, OAuthRejection, OAuthStep};
pub use executor::McpToolExecutor;
pub use manager::{
    ConnectStatus, FailureReason, McpManager, McpTransport, ServerConnectOutcome, ServerEntry,
};
#[cfg(feature = "mock")]
pub use mock::{McpCall, MockMcpCaller};
pub use oauth::{OAuthCallback, OAuthClientAuth, OAuthIdentity};
pub use policy::{DataFlowViolation, PolicyEnforcer, PolicyViolation, check_data_flow};
pub use prober::{DefaultMcpProber, ProbeResult};
pub use prompt::format_mcp_tools_prompt;
pub use pruning::{
    PruningCache, PruningError, PruningParams, content_hash, prune_tools, prune_tools_cached,
    tool_list_hash,
};
pub use registry::McpToolRegistry;
pub use sanitize::SanitizeResult;
pub use semantic_index::{
    DiscoveryParams, SemanticIndexError, SemanticToolIndex, ToolDiscoveryStrategy,
};
pub use tool::{McpTool, infer_security_meta};
pub use tool_list::{ExposedMcpTools, McpToolList, McpToolListReader, McpToolListWriter};
pub use trust_score::{ServerTrustScore, TrustScoreStore};
pub use zeph_config::mcp_security::{
    CapabilityClass, DataSensitivity, FlaggedParameter, ToolSecurityMeta,
};
pub use zeph_config::{McpPolicy, McpTrustLevel, RateLimit};
