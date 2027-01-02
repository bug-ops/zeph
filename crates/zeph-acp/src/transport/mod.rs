// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! ACP transport layer — stdio, HTTP+SSE, and WebSocket.
//!
//! Each transport variant drives the same [`ZephAcpAgentState`] via the `agent-client-protocol`
//! JSON-RPC connection. The agent state is `Send + Sync`, so connections run on the standard
//! multi-thread tokio runtime.
//!
//! # Entry points
//!
//! | Transport | Function/Type |
//! |-----------|---------------|
//! | stdio | [`serve_stdio`], [`serve_connection`] |
//! | HTTP + SSE | `acp_router` (feature `acp-http`) |
//! | WebSocket | part of `acp_router` (feature `acp-http`) |
//!
//! [`ZephAcpAgentState`]: crate::agent::ZephAcpAgentState

#[cfg(feature = "acp-http")]
pub mod auth;
#[cfg(feature = "acp-http")]
pub mod crud;
#[cfg(feature = "acp-http")]
pub mod deep_link;
mod departure;
#[cfg(feature = "acp-http")]
pub mod discovery;
pub mod http;
pub mod router;
pub mod stdio;
pub mod ws;

#[cfg(test)]
mod tests;

pub use stdio::{serve_connection, serve_stdio};

#[cfg(feature = "acp-http")]
pub use http::AcpHttpState;
#[cfg(feature = "acp-http")]
pub use router::acp_router;

/// Startup readiness notification sent as the first stdio JSON-RPC frame.
///
/// When set in [`AcpServerConfig::ready_notification`], `serve_stdio` / `serve_connection`
/// emit a `zeph/ready` JSON-RPC notification **before** the ACP handshake so that
/// process supervisors (e.g. the Zed extension host) know the agent is alive and can
/// surface the log file path to the user.
#[derive(Clone, Debug)]
pub struct ReadyNotification {
    /// Semver version string of the running agent binary.
    pub version: String,
    /// PID of the agent process (for supervisor tracking).
    pub pid: u32,
    /// Absolute path to the log file, if file logging is configured.
    pub log_file: Option<String>,
}

/// Thread-safe, shared list of available model identifiers advertised in `new_session`.
pub type SharedAvailableModels = std::sync::Arc<parking_lot::RwLock<Vec<String>>>;

/// Reserved owner-key sentinels (#5868): the synthesized legacy `auth_token` client id, and
/// the unauthenticated/stdio owner bucket. `[[acp.auth_clients]]` entries must not use either
/// (enforced by `zeph_config::AcpConfig::validate_auth_clients`).
pub const OWNER_KEY_DEFAULT: &str = "default";
/// See [`OWNER_KEY_DEFAULT`].
pub const OWNER_KEY_LOCAL: &str = "acp-local";

/// A single named ACP HTTP/WS bearer-token credential (#5868).
///
/// Authenticates one `Authorization: Bearer <token>` value against
/// `BearerAuthLayer` (feature `acp-http`); on match, `id` becomes the request's `owner_key`
/// for ACP session-persistence scoping. Not gated behind `acp-http` itself because it lives on
/// the transport-agnostic [`AcpServerConfig`]; only the HTTP/WS transport actually
/// authenticates against it.
#[derive(Clone)]
pub struct AcpClientToken {
    /// Stable owner label surviving token rotation.
    pub id: String,
    /// The bearer token this client authenticates with.
    pub token: String,
}

impl std::fmt::Debug for AcpClientToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpClientToken")
            .field("id", &self.id)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Configuration for the ACP server, threaded through to the agent on every connection.
///
/// Construct with `AcpServerConfig::default()` and override the fields you need.
///
/// # Examples
///
/// ```
/// use zeph_acp::AcpServerConfig;
///
/// let config = AcpServerConfig {
///     agent_name: "zeph".to_owned(),
///     agent_version: "1.0.0".to_owned(),
///     max_sessions: 4,
///     ..AcpServerConfig::default()
/// };
///
/// assert_eq!(config.agent_name, "zeph");
/// assert_eq!(config.max_sessions, 4);
/// ```
pub struct AcpServerConfig {
    /// Display name of the agent reported to IDEs during handshake.
    pub agent_name: String,
    /// Semver version of the agent reported to IDEs during handshake.
    pub agent_version: String,
    /// Maximum number of concurrent ACP sessions (default: 4).
    pub max_sessions: usize,
    /// Seconds of inactivity before an idle session is reaped (default: 1800).
    pub session_idle_timeout_secs: u64,
    /// Path to the TOML permission file for tool-call approval decisions.
    ///
    /// Defaults to `$XDG_CONFIG_HOME/zeph/acp-permissions.toml` when `None`.
    pub permission_file: Option<std::path::PathBuf>,
    /// Optional factory for runtime model switching via `set_session_config_option`.
    pub provider_factory: Option<crate::agent::ProviderFactory>,
    /// Available model identifiers to advertise in `new_session` `config_options`.
    pub available_models: SharedAvailableModels,
    /// What serves a session without a selected model (#7576).
    pub session_default_model: crate::agent::SessionDefaultModel,
    /// Provider name + protocol pairs from `[[llm.providers]]`, advertised via `providers/list`.
    ///
    /// Vault-resolved API keys are never passed here — only the public routing identity.
    #[cfg(feature = "unstable-llm-providers")]
    pub provider_names: Vec<(String, agent_client_protocol::v1::schema::LlmProtocol)>,
    /// Optional shared MCP manager for `ext_method` add/remove/list.
    pub mcp_manager: Option<std::sync::Arc<zeph_mcp::McpManager>>,
    /// Named bearer-token clients for HTTP and WebSocket transport authentication (#5868).
    ///
    /// When non-empty, all `/acp` and `/acp/ws` requests must include a matching token in an
    /// `Authorization: Bearer <token>` header; the matched client's `id` becomes the
    /// connection's `owner_key`. When empty, the endpoints are publicly accessible
    /// (`owner_key` falls back to [`OWNER_KEY_LOCAL`]) and a warning is logged at startup.
    pub auth_clients: Vec<AcpClientToken>,
    /// Whether to serve the `/.well-known/acp.json` discovery manifest.
    pub discovery_enabled: bool,
    /// Timeout in seconds for terminal command execution before the process is killed.
    pub terminal_timeout_secs: u64,
    /// Project rule file paths to advertise in `new_session` `_meta`.
    pub project_rules: Vec<std::path::PathBuf>,
    /// Maximum characters for auto-generated session titles (0 = no limit).
    pub title_max_chars: usize,
    /// Maximum number of sessions returned by list endpoints (0 = unlimited).
    pub max_history: usize,
    /// Path to the `SQLite` database for ACP session persistence.
    ///
    /// When set, the agent persists session events and loads conversation history
    /// from this database. When `None`, sessions are in-memory only.
    pub sqlite_path: Option<String>,
    /// Directory for durable per-session JSONL event logs (spec-068, #5343).
    ///
    /// `Some` when `[session] enabled = true`; enables `ForkEngine`-based session forking in
    /// `do_fork_session`. `None` (the default when `[session] enabled = false`) falls back to the
    /// pre-#5343 `SQLite`-only fork path (`messages`/`conversations` copy, no JSONL log).
    pub session_data_dir: Option<std::path::PathBuf>,
    /// Cancel to stop serving: [`serve_stdio`] and [`serve_connection`] close their connection
    /// and shut its sessions down, as when the client disconnects.
    ///
    /// Clones of the config share the token, so it reaches every HTTP and WebSocket connection.
    pub shutdown: tokio_util::sync::CancellationToken,
    /// Optional startup notification emitted as the first stdio JSON-RPC frame.
    pub ready_notification: Option<ReadyNotification>,
    /// Canonicalized allowlist of directories ACP clients may reference in session requests.
    pub additional_directories: Vec<zeph_core::config::AdditionalDir>,
    /// Auth methods to advertise in the `initialize` response.
    pub auth_methods: Vec<zeph_core::config::AcpAuthMethod>,
    /// Retained for config compatibility. `PromptRequest.message_id` was removed in acp 0.14.0.
    pub message_ids_enabled: bool,
    /// Per-request timeout configuration for elicitation, terminal, and MCP operations.
    ///
    /// Shared by `Arc` so the config stays one pointer wide in the (large) connection futures.
    pub timeouts: std::sync::Arc<zeph_config::AcpTimeoutsConfig>,
    /// Model-related configuration parameters (`[acp.model_config]`).
    pub model_config: zeph_config::AcpModelConfigConfig,
    /// Operator grants and per-session cap for IDE-attached MCP servers (`[acp.ide_mcp]`).
    ///
    /// Shared by `Arc` so the config stays one pointer wide in the (large) connection futures.
    pub ide_mcp: std::sync::Arc<zeph_config::AcpIdeMcpConfig>,
    /// Highest auto-approve level a client of [`serve_connection`], HTTP or WebSocket may use
    /// (`[acp] network_auto_approve`).
    pub network_auto_approve: zeph_config::AcpAutoApproveLevel,
}

impl Clone for AcpServerConfig {
    fn clone(&self) -> Self {
        Self {
            agent_name: self.agent_name.clone(),
            agent_version: self.agent_version.clone(),
            max_sessions: self.max_sessions,
            session_idle_timeout_secs: self.session_idle_timeout_secs,
            permission_file: self.permission_file.clone(),
            provider_factory: self.provider_factory.clone(),
            available_models: self.available_models.clone(),
            session_default_model: self.session_default_model,
            #[cfg(feature = "unstable-llm-providers")]
            provider_names: self.provider_names.clone(),
            mcp_manager: self.mcp_manager.clone(),
            auth_clients: self.auth_clients.clone(),
            discovery_enabled: self.discovery_enabled,
            terminal_timeout_secs: self.terminal_timeout_secs,
            project_rules: self.project_rules.clone(),
            title_max_chars: self.title_max_chars,
            max_history: self.max_history,
            sqlite_path: self.sqlite_path.clone(),
            session_data_dir: self.session_data_dir.clone(),
            shutdown: self.shutdown.clone(),
            ready_notification: self.ready_notification.clone(),
            additional_directories: self.additional_directories.clone(),
            auth_methods: self.auth_methods.clone(),
            message_ids_enabled: self.message_ids_enabled,
            timeouts: std::sync::Arc::clone(&self.timeouts),
            model_config: self.model_config.clone(),
            ide_mcp: std::sync::Arc::clone(&self.ide_mcp),
            network_auto_approve: self.network_auto_approve,
        }
    }
}

impl Default for AcpServerConfig {
    fn default() -> Self {
        Self {
            agent_name: String::new(),
            agent_version: String::new(),
            max_sessions: 4,
            session_idle_timeout_secs: 1800,
            permission_file: None,
            provider_factory: None,
            available_models: std::sync::Arc::new(parking_lot::RwLock::new(Vec::new())),
            session_default_model: crate::agent::SessionDefaultModel::default(),
            #[cfg(feature = "unstable-llm-providers")]
            provider_names: Vec::new(),
            mcp_manager: None,
            auth_clients: Vec::new(),
            discovery_enabled: true,
            terminal_timeout_secs: 120,
            project_rules: Vec::new(),
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            session_data_dir: None,
            shutdown: tokio_util::sync::CancellationToken::new(),
            ready_notification: None,
            additional_directories: Vec::new(),
            auth_methods: vec![zeph_core::config::AcpAuthMethod::Agent],
            message_ids_enabled: true,
            timeouts: std::sync::Arc::new(zeph_config::AcpTimeoutsConfig::default()),
            model_config: zeph_config::AcpModelConfigConfig::default(),
            ide_mcp: std::sync::Arc::new(zeph_config::AcpIdeMcpConfig::default()),
            network_auto_approve: zeph_config::AcpAutoApproveLevel::default(),
        }
    }
}
