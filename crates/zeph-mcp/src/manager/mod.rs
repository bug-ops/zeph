// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex as SyncMutex, RwLock as SyncRwLock};
use tokio_util::sync::CancellationToken;

use dashmap::DashMap;
use tokio::sync::RwLock;
use tokio::sync::{mpsc, watch};

use zeph_common::secret_redact::{sanitize_upstream_text, scrub_secrets};
use zeph_common::text::{CharLimit, truncate_to_chars};
use zeph_common::types::McpServerId;
use zeph_llm::status::StatusSender;
/// Per-server trust config: (`trust_level`, `tool_allowlist`, `expected_tools`,
/// `allow_untrusted_without_allowlist`).
type ServerTrust = Arc<
    tokio::sync::RwLock<
        HashMap<McpServerId, (McpTrustLevel, Option<Vec<String>>, Vec<String>, bool)>,
    >,
>;

use rmcp::transport::auth::CredentialStore;

use crate::client::{McpClient, ToolRefreshEvent};
use crate::elicitation::ElicitationEvent;
use crate::embedding_guard::EmbeddingAnomalyGuard;
use crate::oauth::OAuthIdentity;
use crate::policy::PolicyEnforcer;
use crate::prober::DefaultMcpProber;
use crate::tool::{McpTool, ToolCollision, ToolSecurityMeta};
use crate::trust_score::TrustScoreStore;

fn default_elicitation_timeout() -> u64 {
    120
}

/// Trust level for an MCP server connection.
///
/// Controls SSRF validation and tool filtering on connect and refresh.
pub(crate) use zeph_config::McpTrustLevel;

/// Maximum number of injection penalties applied per tool registration batch.
///
/// Caps the per-registration trust penalty at `MAX * INJECTION_PENALTY` to prevent
/// a single registration with many flagged descriptions (e.g. from false positives)
/// from permanently destroying server trust.
const MAX_INJECTION_PENALTIES_PER_REGISTRATION: usize = 3;

/// Upper bound on a published connect-failure reason, in characters.
const MAX_FAILURE_REASON_CHARS: usize = 512;

/// Transport type for MCP server connections.
///
/// `Serialize` is hand-written and redacts `Stdio.env` / `Http.headers` values to
/// `"[REDACTED]"` (keys are kept for diagnostics), mirroring the `Debug` impl below;
/// `Deserialize` is derived and reads real values untouched (needed for ACP `mcp/add`).
#[non_exhaustive]
#[derive(Clone, serde::Deserialize)]
pub enum McpTransport {
    /// Stdio: spawn child process with command + args.
    Stdio {
        command: String,
        args: Vec<String>,
        env: HashMap<String, String>,
    },
    /// Streamable HTTP with optional static headers (already resolved, no vault refs).
    Http {
        url: String,
        /// Static headers injected into every request (e.g. `Authorization: Bearer <token>`).
        #[serde(default)]
        headers: HashMap<String, String>,
    },
    /// OAuth 2.1 authenticated HTTP transport.
    OAuth {
        url: String,
        scopes: Vec<String>,
        callback_port: u16,
        client_name: String,
        /// Client identity with its resolved secret. Never deserialized, so ACP `mcp/add`
        /// cannot set it, and never serialized.
        #[serde(skip)]
        identity: OAuthIdentity,
    },
}

impl std::fmt::Debug for McpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdio { command, args, env } => {
                // Env values commonly carry secrets (e.g. `GITHUB_PERSONAL_ACCESS_TOKEN`) —
                // keep var names for diagnostics, redact values.
                let redacted: HashMap<&str, &str> =
                    env.keys().map(|k| (k.as_str(), "[REDACTED]")).collect();
                f.debug_struct("Stdio")
                    .field("command", command)
                    .field("args", args)
                    .field("env", &redacted)
                    .finish()
            }
            Self::Http { url, headers } => {
                // Header values may carry vault-resolved secrets (e.g. `Authorization`)
                // resolved by `build_transport` — keep keys for diagnostics, redact values.
                let redacted: HashMap<&str, &str> =
                    headers.keys().map(|k| (k.as_str(), "[REDACTED]")).collect();
                f.debug_struct("Http")
                    .field("url", url)
                    .field("headers", &redacted)
                    .finish()
            }
            Self::OAuth {
                url,
                scopes,
                callback_port,
                client_name,
                identity,
            } => f
                .debug_struct("OAuth")
                .field("url", url)
                .field("scopes", scopes)
                .field("callback_port", callback_port)
                .field("client_name", client_name)
                .field("identity", identity)
                .finish(),
        }
    }
}

impl serde::Serialize for McpTransport {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStructVariant;
        match self {
            Self::Stdio { command, args, env } => {
                let redacted: HashMap<&str, &str> =
                    env.keys().map(|k| (k.as_str(), "[REDACTED]")).collect();
                let mut v = serializer.serialize_struct_variant("McpTransport", 0, "Stdio", 3)?;
                v.serialize_field("command", command)?;
                v.serialize_field("args", args)?;
                v.serialize_field("env", &redacted)?;
                v.end()
            }
            Self::Http { url, headers } => {
                let redacted: HashMap<&str, &str> =
                    headers.keys().map(|k| (k.as_str(), "[REDACTED]")).collect();
                let mut v = serializer.serialize_struct_variant("McpTransport", 1, "Http", 2)?;
                v.serialize_field("url", url)?;
                v.serialize_field("headers", &redacted)?;
                v.end()
            }
            Self::OAuth {
                url,
                scopes,
                callback_port,
                client_name,
                identity: _,
            } => {
                let mut v = serializer.serialize_struct_variant("McpTransport", 2, "OAuth", 4)?;
                v.serialize_field("url", url)?;
                v.serialize_field("scopes", scopes)?;
                v.serialize_field("callback_port", callback_port)?;
                v.serialize_field("client_name", client_name)?;
                v.end()
            }
        }
    }
}

/// Connection parameters for a single MCP server consumed by [`McpManager`].
///
/// Deserialized from the `[[mcp.servers]]` TOML config table or constructed
/// programmatically for tests. All fields except `id` and `transport` have
/// reasonable defaults via `#[serde(default)]`.
///
/// # Trust semantics
///
/// The combination of `trust_level`, `tool_allowlist`, `expected_tools`, and
/// `allow_untrusted_without_allowlist` controls which tools are exposed to the agent:
///
/// - `Trusted` — all tools are exposed; SSRF and data-flow checks are relaxed.
/// - `Untrusted` + no allowlist — fails closed: zero tools exposed, unless
///   `allow_untrusted_without_allowlist` is `true` (opt-in escape hatch that keeps the
///   full untrusted pipeline — SSRF, sanitization, injection detection, attestation —
///   while exposing all tools).
/// - `Untrusted` + allowlist — only listed tools are exposed.
/// - `Sandboxed` + allowlist — only listed tools; empty allowlist = no tools.
/// - `Sandboxed` + no allowlist — no tools exposed (fail closed unconditionally;
///   `allow_untrusted_without_allowlist` has no effect on `Sandboxed`).
#[expect(
    clippy::struct_excessive_bools,
    reason = "config struct — boolean flags are idiomatic for TOML-deserialized configuration"
)]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ServerEntry {
    pub id: McpServerId,
    pub transport: McpTransport,
    pub timeout: Duration,
    /// Trust level for this server. Controls SSRF validation and tool filtering.
    /// `Trusted` skips SSRF checks (for operator-controlled static config).
    #[serde(default)]
    pub trust_level: McpTrustLevel,
    /// Tool allowlist. `None` means no override (inherit from config or deny by default).
    /// `Some(vec![])` is an explicit empty list. See `McpTrustLevel` for per-level semantics.
    #[serde(default)]
    pub tool_allowlist: Option<Vec<String>>,
    /// Explicit opt-in to expose all tools for an `Untrusted` server with no
    /// `tool_allowlist` declared. Default: `false` (secure by default — fails closed).
    /// Mirrors [`McpServerConfig::allow_untrusted_without_allowlist`](zeph_config::McpServerConfig::allow_untrusted_without_allowlist).
    #[serde(default)]
    pub allow_untrusted_without_allowlist: bool,
    /// Expected tool names for attestation. When non-empty, tools outside this
    /// list are filtered (Untrusted/Sandboxed) or warned (Trusted).
    #[serde(default)]
    pub expected_tools: Vec<String>,
    /// Filesystem roots to advertise to the server via `roots/list`.
    ///
    /// `rmcp::model::Root` is deprecated by SEP-2577 but still functional — see
    /// [`crate::roots`] for the construction-helper boundary that isolates this.
    #[serde(default)]
    pub roots: Vec<McpRoot>,
    /// Per-tool security metadata overrides. Keys are tool names.
    /// When absent for a tool, metadata is inferred from the tool name via heuristics.
    #[serde(default)]
    pub tool_metadata: HashMap<String, ToolSecurityMeta>,
    /// Whether this server is allowed to send elicitation requests.
    /// Overrides the global `elicitation_enabled` config.
    /// Sandboxed servers always have elicitation disabled regardless of this flag.
    #[serde(default)]
    pub elicitation_enabled: bool,
    /// Timeout in seconds for the user to respond to an elicitation request.
    #[serde(default = "default_elicitation_timeout")]
    pub elicitation_timeout_secs: u64,
    /// When `true`, spawn this Stdio server with an isolated environment: only the minimal
    /// base env vars (`PATH`, `HOME`, etc.) plus this server's declared `env` map are passed.
    ///
    /// Default: `false` (backward compatible).
    #[serde(default)]
    pub env_isolation: bool,
    /// Opt-in: decode and attach images this server returns as native `MessagePart::Image`
    /// siblings for vision-capable providers (spec-072). Mirrors
    /// [`McpServerConfig::media_passthrough`](zeph_config::McpServerConfig::media_passthrough).
    /// Always hard-blocked when `trust_level == McpTrustLevel::Sandboxed`, regardless of
    /// this flag. Default: `false`.
    #[serde(default)]
    pub media_passthrough: bool,
}

/// MCP filesystem root type retained for the currently supported roots protocol.
#[expect(
    deprecated,
    reason = "The MCP roots protocol still uses rmcp's deprecated Root type."
)]
pub type McpRoot = rmcp::model::Root;

/// Configurable byte caps applied during tool ingestion and server-instructions storage.
#[derive(Debug, Clone, Copy)]
struct IngestLimits {
    description_bytes: usize,
    instructions_bytes: usize,
}

/// Owned output produced by a single [`McpManager::handle_connect_result`] call.
///
/// Accumulates the data that must be inserted into shared maps after all async work
/// completes, so write guards are never held across `.await` points.
struct ConnectOutput {
    /// `Some((server_id, client))` on success, `None` on failure.
    client_entry: Option<(McpServerId, McpClient)>,
    /// `Some((server_id, tools))` on success, `None` on failure.
    tools_entry: Option<(McpServerId, Vec<McpTool>)>,
    /// Flattened tool list to extend `all_tools` (empty on failure).
    tools: Vec<McpTool>,
    /// Per-server outcome (both success and failure).
    outcome: ServerConnectOutcome,
    /// `Some((server_id, truncated_instructions))` when the server sent instructions.
    instructions: Option<(McpServerId, String)>,
    /// `Some((server_id, fingerprints))` when attestation computed fingerprints for this
    /// connection (i.e. `expected_tools` is configured for the server). `None` on failure
    /// or when attestation is unconfigured.
    fingerprints: Option<(
        McpServerId,
        HashMap<String, crate::attestation::ToolFingerprint>,
    )>,
}

/// Outcome of a single server connection attempt.
///
/// [`McpManager::connect_all`] returns one per non-OAuth server; OAuth servers report theirs
/// through [`McpManager::subscribe_deferred_outcomes`].
///
/// # Examples
///
/// ```
/// use zeph_mcp::{ConnectStatus, FailureReason, ServerConnectOutcome};
///
/// let outcome = ServerConnectOutcome {
///     id: "github".into(),
///     status: ConnectStatus::Failed {
///         reason: FailureReason::new("connection refused"),
///     },
/// };
/// assert!(!outcome.is_connected());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConnectOutcome {
    /// Server ID from [`ServerEntry::id`].
    pub id: McpServerId,
    /// Whether the attempt succeeded, with what each case can report.
    pub status: ConnectStatus,
}

/// Result of a connection attempt and tool list retrieval.
///
/// A failed server with tools and a connected server with a failure reason are unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectStatus {
    /// The handshake and the tool list retrieval succeeded.
    Connected {
        /// Number of tools registered after sanitization and trust filtering.
        tool_count: usize,
        /// Number of `input_schema`s dropped for exceeding `MAX_SCHEMA_DEPTH`.
        /// See [`crate::sanitize::SanitizeResult::input_schemas_dropped`].
        input_schemas_dropped: usize,
        /// Number of `output_schema`s dropped for injection or exceeding `MAX_SCHEMA_DEPTH`.
        /// See [`crate::sanitize::SanitizeResult::output_schemas_dropped`].
        output_schemas_dropped: usize,
    },
    /// The server is not connected.
    Failed {
        /// Why, safe to display.
        reason: FailureReason,
    },
}

/// Connect-failure reason that is safe to log and display.
///
/// It can carry server-controlled text, so the only constructor removes secret shapes and
/// control characters and bounds the length.
///
/// # Examples
///
/// ```
/// use zeph_mcp::FailureReason;
///
/// let reason = FailureReason::new("handshake failed\u{1b}[31m");
/// assert!(!reason.as_str().contains('\u{1b}'));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureReason(String);

impl FailureReason {
    /// Scrub and truncate `reason`.
    #[must_use]
    pub fn new(reason: &str) -> Self {
        let clean = sanitize_upstream_text(reason, usize::MAX);
        Self(truncate_to_chars(
            &scrub_secrets(&clean),
            CharLimit::new(MAX_FAILURE_REASON_CHARS),
        ))
    }

    /// The scrubbed text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for FailureReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl ServerConnectOutcome {
    /// Returns `true` when the server connected and listed its tools.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        matches!(self.status, ConnectStatus::Connected { .. })
    }

    fn failed(id: McpServerId, reason: &str) -> Self {
        Self {
            id,
            status: ConnectStatus::Failed {
                reason: FailureReason::new(reason),
            },
        }
    }
}

/// Order the server ids in `present` deterministically: configured servers first (in config
/// order), then every other id (dynamic or IDE-attached) ascending.
///
/// `HashMap` iteration order is unspecified, and the first server to register a sanitized tool id
/// wins dispatch, so every flattening or listing of per-server state goes through this function.
fn server_ids_in_order<'a>(
    present: impl IntoIterator<Item = &'a McpServerId>,
    configured: &[McpServerId],
) -> Vec<&'a McpServerId> {
    let present: HashSet<&McpServerId> = present.into_iter().collect();
    let mut rest: Vec<&McpServerId> = present
        .iter()
        .copied()
        .filter(|id| !configured.contains(id))
        .collect();
    rest.sort();
    configured
        .iter()
        .filter_map(|id| present.get(id).copied())
        .chain(rest)
        .collect()
}

/// Flatten per-server tool lists in [`server_ids_in_order`] order.
fn tools_in_server_order(
    tools: &HashMap<McpServerId, Vec<McpTool>>,
    configured: &[McpServerId],
) -> Vec<McpTool> {
    server_ids_in_order(tools.keys(), configured)
        .into_iter()
        .filter_map(|id| tools.get(id))
        .flatten()
        .cloned()
        .collect()
}

/// Multi-server MCP lifecycle manager.
///
/// `McpManager` owns connections to all configured MCP servers. It drives the full
/// security pipeline (command allowlist, SSRF, attestation, sanitization, data-flow
/// policy, trust scoring, embedding anomaly detection) and exposes a single
/// `call_tool()` entry point for tool execution.
///
/// # Lifecycle
///
/// 1. Construct with [`McpManager::new`] (or [`McpManager::with_elicitation_capacity`]).
/// 2. Chain builder methods (`with_prober`, `with_trust_store`, `with_lock_tool_list`, …).
/// 3. Call [`McpManager::connect_all`] to establish connections; receives initial tool list.
/// 4. Call [`McpManager::spawn_refresh_task`] to start the background refresh handler.
/// 5. Use [`McpManager::call_tool`] to invoke tools during agent turns.
/// 6. Call [`McpManager::shutdown_all_shared`] on exit.
///
/// # Sharing across tasks
///
/// `McpManager` is cheaply cloneable via `Arc` wrapping of its internal maps, making it
/// safe to share across async tasks. Most methods take `&self`.
pub struct McpManager {
    configs: Vec<ServerEntry>,
    /// Ids of `configs` in configured order; the deterministic head of every tool flattening.
    configured_order: Arc<[McpServerId]>,
    allowed_commands: Vec<String>,
    clients: Arc<RwLock<HashMap<McpServerId, McpClient>>>,
    connected_server_ids: SyncRwLock<HashSet<McpServerId>>,
    enforcer: Arc<PolicyEnforcer>,
    suppress_stderr: bool,
    /// Per-server tool lists; updated by the refresh task.
    server_tools: Arc<RwLock<HashMap<McpServerId, Vec<McpTool>>>>,
    /// Sender half of the refresh event channel; cloned into each `ToolListChangedHandler`.
    /// Wrapped in Mutex<Option<...>> so `shutdown_all_shared()` can drop it while holding `&self`.
    /// When this sender and all handler senders are dropped, the refresh task terminates.
    /// Bounded at 16: on `TrySendError::Full` the notification is dropped — latest-wins semantics.
    refresh_tx: SyncMutex<Option<mpsc::Sender<ToolRefreshEvent>>>,
    /// Receiver half; taken once by `spawn_refresh_task()`.
    refresh_rx: SyncMutex<Option<mpsc::Receiver<ToolRefreshEvent>>>,
    /// Broadcasts the full flattened tool list after any server refresh.
    tools_watch_tx: watch::Sender<Vec<McpTool>>,
    /// Publishes the per-server outcomes of [`McpManager::connect_oauth_deferred`], which runs
    /// after the agent has been built and so cannot return them to it.
    deferred_outcomes_tx: watch::Sender<Vec<ServerConnectOutcome>>,
    /// Shared rate-limit state across all `ToolListChangedHandler` instances.
    last_refresh: Arc<DashMap<McpServerId, Instant>>,
    /// Per-server OAuth credential stores. Keyed by server ID.
    /// Set via `with_oauth_credential_store` before `connect_all()`.
    oauth_credentials: HashMap<McpServerId, Arc<dyn CredentialStore>>,
    /// Optional status sender for OAuth authorization messages.
    /// When set, the authorization URL is sent as a status message instead of
    /// (or in addition to) printing to stderr — required for TUI and Telegram modes.
    status_tx: Option<StatusSender>,
    /// Per-server trust configuration for tool filtering.
    /// Behind `Arc<RwLock>` because refresh tasks read it from spawned closures
    /// and `add_server()` writes to it.
    server_trust: ServerTrust,
    /// Tool fingerprints from each server's most recent successful connection, used to
    /// detect schema drift (the "MCP rug-pull" mitigation) on the next reconnect or
    /// `tools/list_changed` refresh. Keyed by server ID. Only populated for servers with
    /// `expected_tools` configured (attestation must be configured for drift detection
    /// to run — see [`crate::attestation::attest_tools`]).
    server_fingerprints:
        Arc<RwLock<HashMap<McpServerId, HashMap<String, crate::attestation::ToolFingerprint>>>>,
    /// Optional pre-connect prober. When set, called on every new server connection.
    prober: Option<DefaultMcpProber>,
    /// Optional persistent trust score store. When set, probe results are persisted.
    trust_store: Option<Arc<TrustScoreStore>>,
    /// Optional embedding anomaly guard. When set, called after every successful tool call.
    embedding_guard: Option<EmbeddingAnomalyGuard>,
    /// Per-server tool metadata overrides. Immutable after construction.
    server_tool_metadata: Arc<HashMap<McpServerId, HashMap<String, ToolSecurityMeta>>>,
    /// Configurable cap for tool description length (bytes). Default: 2048.
    max_description_bytes: usize,
    /// Configurable cap for server instructions length (bytes). Default: 2048.
    max_instructions_bytes: usize,
    /// Server instructions collected after handshake, keyed by server ID.
    server_instructions: Arc<RwLock<HashMap<McpServerId, String>>>,
    /// Sender half of the bounded elicitation event channel; cloned into each
    /// `ToolListChangedHandler` that has elicitation enabled.
    elicitation_tx: SyncMutex<Option<mpsc::Sender<ElicitationEvent>>>,
    /// Receiver half; taken once by `take_elicitation_rx()` and wired into the agent loop.
    elicitation_rx: SyncMutex<Option<mpsc::Receiver<ElicitationEvent>>>,
    /// Per-server elicitation enabled flags (populated from `ServerEntry`).
    server_elicitation: HashMap<McpServerId, bool>,
    /// Per-server elicitation timeout in seconds.
    server_elicitation_timeout: HashMap<McpServerId, u64>,
    /// Serializes all add/remove operations to prevent the `commit_added_server` + `remove_server` race.
    ///
    /// Without this lock a concurrent `remove_server` could remove a client from `clients` after
    /// `commit_added_server` releases the `clients` guard but before it writes to `server_trust`
    /// and `server_tools`, leaving orphaned trust/tools entries that persist until restart.
    add_remove_lock: tokio::sync::Mutex<()>,
    /// Cancellation token broadcast to all in-flight startup retry tasks.
    ///
    /// Cancelled in `shutdown_all_shared` before any other shutdown work so that retry
    /// sleeps are interrupted immediately rather than contributing tail latency.
    shutdown_token: CancellationToken,
    /// Maximum number of connection attempts per server at startup.
    ///
    /// `1` = no retry, `3` = two retries. Validated at config-parse time: `1..=10`.
    max_connect_attempts: u8,
    /// Base delay in milliseconds for exponential backoff between startup retry attempts.
    ///
    /// The actual delay is `min(startup_retry_backoff_ms * 2^(attempt-1), 8_000) ms`.
    /// Default: 1 000 ms.
    startup_retry_backoff_ms: u64,
    /// Per-call timeout applied to each `tools/call` request after connection is established.
    ///
    /// When `Some`, overrides the per-server `ServerEntry.timeout` for tool calls only.
    /// When `None`, the per-server `ServerEntry.timeout` is used for all operations.
    /// Default: `None` (uses per-server timeout).
    tool_timeout_secs: Option<u64>,
    /// When `true`, `tools/list_changed` refresh events are rejected for servers whose
    /// initial tool list has been committed (i.e. their ID is in `tool_list_locked`).
    ///
    /// This prevents a server from smuggling new tools mid-session after attestation.
    lock_tool_list: bool,
    /// Set of server IDs whose tool lists are locked. A server is added here atomically
    /// before `connect_entry` is called so the lock is in place before the server can
    /// send a `tools/list_changed` notification (MF-2: no TOCTOU window).
    tool_list_locked: Arc<DashMap<McpServerId, ()>>,
    /// Shadowed-tool report from the latest diagnostic pass; replaced on every tool-list change.
    tool_collisions: Arc<SyncRwLock<Vec<ToolCollision>>>,
}

impl std::fmt::Debug for McpManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpManager")
            .field("server_count", &self.configs.len())
            .finish_non_exhaustive()
    }
}

/// Configuration bundle passed to [`ingest_tools`].
///
/// Consolidates all per-server policy parameters so call sites pass a single
/// reference instead of eight positional arguments.
struct IngestConfig<'a> {
    /// Stable identifier of the MCP server being ingested.
    server_id: &'a str,
    /// Trust classification that governs allowlist and attestation enforcement.
    trust_level: McpTrustLevel,
    /// Explicit tool allow-list from operator config (`None` = not configured).
    allowlist: Option<&'a [String]>,
    /// Explicit opt-in to expose all tools for an `Untrusted` server with no `allowlist`.
    /// See [`ServerEntry::allow_untrusted_without_allowlist`].
    allow_untrusted_without_allowlist: bool,
    /// Operator-declared set of expected tool names used for attestation.
    expected_tools: &'a [String],
    /// Channel for surfacing warnings to the user-facing status bar.
    status_tx: Option<&'a StatusSender>,
    /// Maximum byte length for tool descriptions; longer descriptions are truncated.
    max_description_bytes: usize,
    /// Per-tool security metadata overrides keyed by tool name.
    tool_metadata: &'a HashMap<String, ToolSecurityMeta>,
    /// Tool fingerprints from the previous connection for this server, used for
    /// schema-drift detection on reconnect. `None` when this is the first connection
    /// or no prior fingerprints are cached.
    previous_fingerprints: Option<&'a HashMap<String, crate::attestation::ToolFingerprint>>,
}

mod builder;
mod call;
mod connect;
mod ingest;
mod retry;
mod server;

#[cfg(test)]
mod refresh_task_idempotency_tests;
#[cfg(test)]
mod server_order_tests;
#[cfg(test)]
mod tests;
