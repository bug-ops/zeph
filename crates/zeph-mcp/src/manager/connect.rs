// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Server connection establishment, OAuth handshakes, probing, and the
//! background tool-refresh task.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use parking_lot::RwLock as SyncRwLock;
use rmcp::transport::auth::CredentialStore;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::client::{McpClient, OAuthConnectResult, ToolRefreshEvent};
use crate::elicitation::ElicitationEvent;
use crate::error::McpError;
use crate::oauth::OAuthIdentity;
use crate::tool::{McpTool, ToolCollision, detect_collisions};

use zeph_common::types::McpServerId;

use super::ingest::{apply_injection_penalties, ingest_tools};
use super::retry::connect_with_retry;
use super::{
    ConnectOutput, IngestConfig, IngestLimits, McpManager, McpTransport, McpTrustLevel,
    ServerConnectOutcome, ServerEntry, ServerTrust, StatusSender, tools_in_server_order,
};

impl McpManager {
    /// Clone the refresh sender for use in `ToolListChangedHandler`.
    ///
    /// Returns `None` if the manager has already been shut down.
    pub(super) fn clone_refresh_tx(&self) -> Option<mpsc::Sender<ToolRefreshEvent>> {
        self.refresh_tx.lock().as_ref().cloned()
    }

    /// Clone the elicitation sender for a specific server, if elicitation is enabled for it.
    ///
    /// Returns `None` if elicitation is disabled for this server, the server is Sandboxed
    /// (never allowed to elicit), or the manager has shut down.
    pub(super) fn clone_elicitation_tx_for(
        &self,
        server_id: &str,
        trust_level: McpTrustLevel,
    ) -> Option<mpsc::Sender<ElicitationEvent>> {
        // Sandboxed servers may never elicit regardless of config.
        if trust_level == McpTrustLevel::Sandboxed {
            return None;
        }
        let enabled = self
            .server_elicitation
            .get(server_id)
            .copied()
            .unwrap_or(false);
        if !enabled {
            return None;
        }
        self.elicitation_tx.lock().as_ref().cloned()
    }

    /// Elicitation timeout for a specific server.
    fn elicitation_timeout_for(&self, server_id: &str) -> std::time::Duration {
        let secs = self
            .server_elicitation_timeout
            .get(server_id)
            .copied()
            .unwrap_or(120);
        std::time::Duration::from_secs(secs)
    }

    #[tracing::instrument(name = "mcp.manager.handler_cfg_for", skip_all)]
    pub(super) async fn handler_cfg_for(
        &self,
        entry: &ServerEntry,
    ) -> crate::client::HandlerConfig {
        let roots = Arc::new(validate_roots(&entry.roots, entry.id.as_str()).await);
        crate::client::HandlerConfig {
            roots,
            max_description_bytes: self.max_description_bytes,
            elicitation_tx: self.clone_elicitation_tx_for(entry.id.as_str(), entry.trust_level),
            elicitation_timeout: self.elicitation_timeout_for(entry.id.as_str()),
        }
    }

    /// Spawn the background refresh task that processes `tools/list_changed` events.
    ///
    /// Must be called once, after `connect_all()`. The task terminates automatically
    /// when all senders are dropped (i.e., after `shutdown_all_shared()` drops `refresh_tx`
    /// and all connected clients are shut down).
    ///
    /// When `supervisor` is `Some`, the task is registered under `"mcp.refresh_task"` and
    /// participates in graceful shutdown via `shutdown_all()`. When `None` (test contexts),
    /// a raw `tokio::spawn` is used.
    ///
    /// Idempotent: the manager can be shared by several entry points (CLI runner, ACP, daemon),
    /// and only the first call spawns the task; later calls are no-ops.
    pub fn spawn_refresh_task(&self, supervisor: Option<&zeph_common::TaskSupervisor>) {
        let Some(rx) = self.refresh_rx.lock().take() else {
            tracing::debug!("MCP refresh task already spawned");
            return;
        };

        let server_tools = Arc::clone(&self.server_tools);
        let configured_order = Arc::clone(&self.configured_order);
        let tools_watch_tx = self.tools_watch_tx.clone();
        let server_trust = Arc::clone(&self.server_trust);
        let server_fingerprints = Arc::clone(&self.server_fingerprints);
        let status_tx = self.status_tx.clone();
        let max_description_bytes = self.max_description_bytes;
        let trust_store = self.trust_store.clone();
        let server_tool_metadata = Arc::clone(&self.server_tool_metadata);
        let lock_tool_list = self.lock_tool_list;
        let tool_list_locked = Arc::clone(&self.tool_list_locked);
        let tool_collisions = Arc::clone(&self.tool_collisions);

        let task = async move {
            let mut rx = rx;
            while let Some(event) = rx.recv().await {
                // MF-2: reject refresh for locked servers before any processing.
                if lock_tool_list && tool_list_locked.contains_key(&event.server_id) {
                    tracing::warn!(
                        server_id = %event.server_id,
                        "tools/list_changed rejected: tool list is locked after initial connect"
                    );
                    continue;
                }
                let prev_fingerprints = server_fingerprints
                    .read()
                    .await
                    .get(&event.server_id)
                    .cloned();
                let (filtered, sanitize_result, new_fingerprints) = {
                    let trust_guard = server_trust.read().await;
                    let (trust_level, allowlist, expected_tools, allow_untrusted_without_allowlist) =
                        trust_guard.get(&event.server_id).map_or(
                            (McpTrustLevel::Untrusted, None, Vec::new(), false),
                            |(tl, al, et, auwa)| (*tl, al.clone(), et.clone(), *auwa),
                        );
                    let empty = HashMap::new();
                    let tool_metadata =
                        server_tool_metadata.get(&event.server_id).unwrap_or(&empty);
                    ingest_tools(
                        event.tools,
                        &IngestConfig {
                            server_id: event.server_id.as_str(),
                            trust_level,
                            allowlist: allowlist.as_deref(),
                            allow_untrusted_without_allowlist,
                            expected_tools: &expected_tools,
                            status_tx: status_tx.as_ref(),
                            max_description_bytes,
                            tool_metadata,
                            previous_fingerprints: prev_fingerprints.as_ref(),
                        },
                    )
                };
                if let Some(fp) = new_fingerprints {
                    server_fingerprints
                        .write()
                        .await
                        .insert(event.server_id.clone(), fp);
                }
                apply_injection_penalties(
                    trust_store.as_ref(),
                    event.server_id.as_str(),
                    &sanitize_result,
                    &server_trust,
                )
                .await;
                let all_tools = {
                    let mut guard = server_tools.write().await;
                    guard.insert(event.server_id.clone(), filtered);
                    tools_in_server_order(&guard, &configured_order)
                };
                tracing::info!(
                    server_id = %event.server_id,
                    total_tools = all_tools.len(),
                    "tools/list_changed: tool list refreshed"
                );
                record_tool_diagnostics(&all_tools, &server_trust, &tool_collisions).await;
                // Ignore send error — no subscribers is not a problem.
                let _ = tools_watch_tx.send(all_tools);
            }
            tracing::debug!("MCP refresh task terminated: channel closed");
        };

        if let Some(sup) = supervisor {
            drop(sup.spawn_oneshot(std::sync::Arc::from("mcp.refresh_task"), move || task));
        } else {
            tokio::spawn(task); // EXEMPT(test): no supervisor available in unit-test context
        }
    }

    /// Connect to all non-OAuth configured servers concurrently.
    ///
    /// Returns `(all_tools, outcomes)` where `all_tools` is the flattened set of tools
    /// from all successfully connected servers, and `outcomes` contains one
    /// [`ServerConnectOutcome`] per configured server.
    ///
    /// **OAuth servers are skipped** — call [`connect_oauth_deferred`](Self::connect_oauth_deferred)
    /// after the UI channel is ready so the authorization URL is visible and startup is not blocked.
    ///
    /// Each connection goes through the full security pipeline:
    /// command validation → SSRF check → handshake → probe → attestation → sanitization →
    /// data-flow policy.
    ///
    /// # Panics
    ///
    /// Does not panic under normal conditions.
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "mcp.manager.connect_all", skip_all, fields(connected = tracing::field::Empty, failed = tracing::field::Empty))
    )]
    pub async fn connect_all(&self) -> (Vec<McpTool>, Vec<ServerConnectOutcome>) {
        let join_set = self.spawn_non_oauth_connections(&self.last_refresh).await;
        let raw = drain_connect_results(join_set).await;
        let limits = IngestLimits {
            description_bytes: self.max_description_bytes,
            instructions_bytes: self.max_instructions_bytes,
        };
        let outputs = self.process_connect_results(raw, limits).await;
        let (all_tools, outcomes, _snapshot) = self.commit_pending(outputs).await;
        self.record_tool_diagnostics(&all_tools).await;
        (all_tools, outcomes)
    }

    #[tracing::instrument(name = "mcp.manager.spawn_non_oauth_connections", skip_all)]
    async fn spawn_non_oauth_connections(
        &self,
        last_refresh: &Arc<DashMap<McpServerId, Instant>>,
    ) -> JoinSet<(McpServerId, Result<McpClient, McpError>)> {
        let allowed = self.allowed_commands.clone();
        let suppress = self.suppress_stderr;
        let cloned_status_tx = self.status_tx.clone();
        let max_attempts = self.max_connect_attempts;
        let retry_backoff_base_ms = self.startup_retry_backoff_ms;

        let non_oauth: Vec<_> = self
            .configs
            .iter()
            .filter(|&c| !matches!(c.transport, McpTransport::OAuth { .. }))
            .cloned()
            .collect();

        let mut join_set = JoinSet::new();
        for config in non_oauth {
            let allowed = allowed.clone();
            let last_refresh = Arc::clone(last_refresh);
            let Some(tx) = self.clone_refresh_tx() else {
                continue;
            };
            let handler_cfg = self.handler_cfg_for(&config).await;
            // MF-2: register the lock BEFORE spawning the connection task so there is no
            // window between connect handshake completion and lock insertion.
            // The lock entry is removed inside handle_connect_result if connection fails.
            if self.lock_tool_list {
                self.tool_list_locked.insert(config.id.clone(), ());
            }
            let status_tx = cloned_status_tx.clone();
            let shutdown = self.shutdown_token.clone();
            join_set.spawn(async move {
                let result = connect_with_retry(
                    &config,
                    &allowed,
                    suppress,
                    tx,
                    last_refresh,
                    &handler_cfg,
                    max_attempts,
                    retry_backoff_base_ms,
                    status_tx.as_ref(),
                    &shutdown,
                )
                .await;
                (config.id, result)
            });
        }
        join_set
    }

    #[tracing::instrument(name = "mcp.manager.process_connect_results", skip_all)]
    async fn process_connect_results(
        &self,
        raw: Vec<(McpServerId, Result<McpClient, McpError>)>,
        limits: IngestLimits,
    ) -> Vec<ConnectOutput> {
        let mut outputs = Vec::with_capacity(raw.len());
        for (server_id, connect_result) in raw {
            outputs.push(
                self.handle_connect_result(server_id, connect_result, limits)
                    .await,
            );
        }
        outputs
    }

    /// Drain connect outputs into the shared maps and return everything callers need to
    /// finish up: the output-order tool list (for collision logging), one outcome per
    /// server, and a snapshot of all currently known tools (for publishing to
    /// `tools_watch_tx`, when the caller wants that).
    #[tracing::instrument(name = "mcp.manager.commit_pending", skip_all)]
    async fn commit_pending(
        &self,
        outputs: Vec<ConnectOutput>,
    ) -> (Vec<McpTool>, Vec<ServerConnectOutcome>, Vec<McpTool>) {
        // All async work is done. Collect into vecs first, then commit each lock
        // in its own guarded block — never hold one lock across another .await.
        let mut pending_instructions: Vec<(McpServerId, String)> = Vec::new();
        let mut pending_clients: Vec<(McpServerId, _)> = Vec::new();
        let mut pending_tools: Vec<(McpServerId, _)> = Vec::new();
        let mut pending_fingerprints: Vec<(McpServerId, _)> = Vec::new();
        let mut all_tools = Vec::new();
        let mut outcomes: Vec<ServerConnectOutcome> = Vec::new();
        let mut outputs = outputs;
        outputs.sort_by_key(|o| {
            self.configured_order
                .iter()
                .position(|id| *id == o.outcome.id)
                .unwrap_or(usize::MAX)
        });
        for output in outputs {
            if let Some((sid, instr)) = output.instructions {
                pending_instructions.push((sid, instr));
            }
            if let Some((sid, client)) = output.client_entry {
                pending_clients.push((sid, client));
            }
            if let Some((sid, tools)) = output.tools_entry {
                pending_tools.push((sid, tools));
            }
            if let Some((sid, fp)) = output.fingerprints {
                pending_fingerprints.push((sid, fp));
            }
            all_tools.extend(output.tools);
            outcomes.push(output.outcome);
        }
        {
            let mut g = self.server_instructions.write().await;
            for (sid, instr) in pending_instructions {
                g.insert(sid, instr);
            }
        }
        {
            let mut g = self.clients.write().await;
            for (sid, client) in pending_clients {
                g.insert(sid, client);
            }
        }
        {
            let mut g = self.server_fingerprints.write().await;
            for (sid, fp) in pending_fingerprints {
                g.insert(sid, fp);
            }
        }
        let server_tools_snapshot = {
            let mut g = self.server_tools.write().await;
            for (sid, tools) in pending_tools {
                g.insert(sid, tools);
            }
            tools_in_server_order(&g, &self.configured_order)
        };
        (all_tools, outcomes, server_tools_snapshot)
    }

    /// Returns `true` if any configured server uses OAuth transport.
    #[must_use]
    pub fn has_oauth_servers(&self) -> bool {
        self.configs
            .iter()
            .any(|c| matches!(c.transport, McpTransport::OAuth { .. }))
    }

    /// Connect OAuth servers in the background.
    ///
    /// Must be called after the UI channel is running so that auth URLs are
    /// visible to the user. For each server requiring authorization, the
    /// browser is opened automatically and the callback is awaited (up to 300 s).
    /// All OAuth handshakes run concurrently via `JoinSet`. Discovered tools are
    /// published via `tools_watch_tx` after all connections complete.
    ///
    /// # Panics
    ///
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "mcp.manager.connect_oauth_deferred", skip_all)
    )]
    pub async fn connect_oauth_deferred(&self) {
        let limits = IngestLimits {
            description_bytes: self.max_description_bytes,
            instructions_bytes: self.max_instructions_bytes,
        };
        let join_set = self.spawn_oauth_connections(&self.last_refresh).await;
        let raw = drain_oauth_results(join_set).await;
        let outputs = self.process_oauth_results(raw, limits).await;
        let (all_tools, _outcomes, snapshot) = self.commit_pending(outputs).await;
        if !snapshot.is_empty() {
            let _ = self.tools_watch_tx.send(snapshot);
        }
        self.record_tool_diagnostics(&all_tools).await;
    }

    #[tracing::instrument(name = "mcp.manager.spawn_oauth_connections", skip_all)]
    pub(super) async fn spawn_oauth_connections(
        &self,
        last_refresh: &Arc<DashMap<McpServerId, Instant>>,
    ) -> JoinSet<(McpServerId, Result<McpClient, String>)> {
        let oauth_configs: Vec<_> = self
            .configs
            .iter()
            .filter(|&c| matches!(c.transport, McpTransport::OAuth { .. }))
            .cloned()
            .collect();

        // Spawn one task per OAuth server. Each task runs the full OAuth flow
        // (initial connect + optional browser callback) and returns the connected
        // client or a pre-formatted error string. No &self reference crosses the
        // task boundary — only cloned/Arc values are captured.
        let mut join_set: JoinSet<(McpServerId, Result<McpClient, String>)> = JoinSet::new();

        for config in oauth_configs {
            let McpTransport::OAuth {
                ref url,
                ref scopes,
                callback_port,
                ref client_name,
                ref identity,
            } = config.transport
            else {
                continue;
            };

            let Some(credential_store_ref) = self.oauth_credentials.get(&config.id) else {
                tracing::warn!(
                    server_id = %config.id,
                    "OAuth server has no credential store registered — skipping"
                );
                continue;
            };
            let credential_store = Arc::clone(credential_store_ref);

            let Some(tx) = self.clone_refresh_tx() else {
                continue;
            };

            let url = url.clone();
            let scopes = scopes.clone();
            let client_name = client_name.clone();
            let identity = identity.clone();
            let server_id = config.id.clone();
            let trust_level = config.trust_level;
            let timeout = config.timeout;
            let handler_cfg = self.handler_cfg_for(&config).await;
            let status_tx = self.status_tx.clone();
            let last_refresh = Arc::clone(last_refresh);

            // MF-2: register the lock BEFORE spawning the OAuth handshake task so there is
            // no window between handshake completion and lock insertion — mirrors the
            // non-OAuth path in `spawn_non_oauth_connections`. The lock entry is removed
            // in `handle_connect_result`/`process_oauth_results` if the connection fails.
            if self.lock_tool_list {
                self.tool_list_locked.insert(server_id.clone(), ());
            }

            join_set.spawn(run_oauth_handshake(
                server_id,
                url,
                scopes,
                callback_port,
                client_name,
                identity,
                credential_store,
                trust_level,
                tx,
                last_refresh,
                timeout,
                handler_cfg,
                status_tx,
            ));
        }
        join_set
    }

    #[tracing::instrument(name = "mcp.manager.process_oauth_results", skip_all)]
    async fn process_oauth_results(
        &self,
        raw: Vec<(McpServerId, Result<McpClient, String>)>,
        limits: IngestLimits,
    ) -> Vec<ConnectOutput> {
        // Process each result through handle_connect_result (no locks held).
        let mut outputs = Vec::with_capacity(raw.len());
        for (server_id, client_result) in raw {
            match client_result {
                Ok(client) => {
                    outputs.push(
                        self.handle_connect_result(server_id, Ok(client), limits)
                            .await,
                    );
                }
                Err(error) => {
                    // OAuth handshake failed before a client was ever established — remove
                    // the lock inserted in spawn_oauth_connections so the server is not left
                    // permanently locked (mirrors handle_connect_result's failure cleanup).
                    self.tool_list_locked.remove(&server_id);
                    outputs.push(ConnectOutput {
                        client_entry: None,
                        tools_entry: None,
                        tools: Vec::new(),
                        outcome: ServerConnectOutcome {
                            id: server_id,
                            connected: false,
                            tool_count: 0,
                            error,
                            input_schemas_dropped: 0,
                            output_schemas_dropped: 0,
                        },
                        instructions: None,
                        fingerprints: None,
                    });
                }
            }
        }
        outputs
    }

    /// Run the tool diagnostic pass over `tools` and publish its collision report.
    ///
    /// See [`record_tool_diagnostics`]; call once per tool-list change.
    #[tracing::instrument(name = "mcp.manager.record_tool_diagnostics", skip_all)]
    pub(super) async fn record_tool_diagnostics(&self, tools: &[McpTool]) {
        record_tool_diagnostics(tools, &self.server_trust, &self.tool_collisions).await;
    }

    /// Tools currently shadowed by an earlier tool with the same `sanitized_id`.
    ///
    /// Reflects the latest tool-list change. Dispatch stays first-registered-wins, so
    /// `server_b` of each entry is unreachable until the operator disambiguates the ids.
    #[must_use]
    pub fn tool_collisions(&self) -> Vec<ToolCollision> {
        self.tool_collisions.read().clone()
    }

    /// Process a single server connection result without holding any shared write locks.
    ///
    /// Returns a [`ConnectOutput`] with all owned data the caller must commit to the
    /// shared maps. The caller is responsible for inserting this data under a write
    /// guard after all async work completes.
    #[tracing::instrument(name = "mcp.manager.handle_connect_result", skip_all, fields(server_id = %server_id))]
    async fn handle_connect_result(
        &self,
        server_id: McpServerId,
        connect_result: Result<McpClient, McpError>,
        limits: IngestLimits,
    ) -> ConnectOutput {
        let fail = |error: String| ConnectOutput {
            client_entry: None,
            tools_entry: None,
            tools: Vec::new(),
            instructions: None,
            fingerprints: None,
            outcome: ServerConnectOutcome {
                id: server_id.clone(),
                connected: false,
                tool_count: 0,
                error,
                input_schemas_dropped: 0,
                output_schemas_dropped: 0,
            },
        };

        match connect_result {
            Ok(client) => match client.list_tools().await {
                Ok(raw_tools) => {
                    // Phase 1: run pre-connect probe if configured.
                    if let Err(e) = self.run_probe(server_id.as_str(), &client).await {
                        client.shutdown().await;
                        // Probe blocked — remove lock so the server is not left permanently locked.
                        self.tool_list_locked.remove(&server_id);
                        return fail(format!("{e:#}"));
                    }

                    // Capture server instructions from handshake and apply cap.
                    let instructions = client.server_instructions().as_ref().map(|instr| {
                        let truncated = crate::sanitize::truncate_instructions(
                            instr,
                            server_id.as_str(),
                            limits.instructions_bytes,
                        );
                        (server_id.clone(), truncated)
                    });

                    let (trust_level, allowlist, expected_tools, allow_untrusted_without_allowlist) =
                        self.server_trust.read().await.get(&server_id).map_or(
                            (McpTrustLevel::Untrusted, None, Vec::new(), false),
                            |(tl, al, et, auwa)| (*tl, al.clone(), et.clone(), *auwa),
                        );
                    let empty = HashMap::new();
                    let tool_metadata = self.server_tool_metadata.get(&server_id).unwrap_or(&empty);
                    let prev_fingerprints = self
                        .server_fingerprints
                        .read()
                        .await
                        .get(&server_id)
                        .cloned();
                    let (tools, sanitize_result, new_fingerprints) = ingest_tools(
                        raw_tools,
                        &IngestConfig {
                            server_id: server_id.as_str(),
                            trust_level,
                            allowlist: allowlist.as_deref(),
                            allow_untrusted_without_allowlist,
                            expected_tools: &expected_tools,
                            status_tx: self.status_tx.as_ref(),
                            max_description_bytes: limits.description_bytes,
                            tool_metadata,
                            previous_fingerprints: prev_fingerprints.as_ref(),
                        },
                    );
                    apply_injection_penalties(
                        self.trust_store.as_ref(),
                        server_id.as_str(),
                        &sanitize_result,
                        &self.server_trust,
                    )
                    .await;
                    tracing::info!(%server_id, tools = tools.len(), "connected to MCP server");
                    let tool_count = tools.len();
                    self.connected_server_ids.write().insert(server_id.clone());
                    ConnectOutput {
                        client_entry: Some((server_id.clone(), client)),
                        tools_entry: Some((server_id.clone(), tools.clone())),
                        tools,
                        instructions,
                        fingerprints: new_fingerprints.map(|fp| (server_id.clone(), fp)),
                        outcome: ServerConnectOutcome {
                            id: server_id,
                            connected: true,
                            tool_count,
                            error: String::new(),
                            input_schemas_dropped: sanitize_result.input_schemas_dropped,
                            output_schemas_dropped: sanitize_result.output_schemas_dropped,
                        },
                    }
                }
                Err(e) => {
                    tracing::warn!(%server_id, "failed to list tools: {e:#}");
                    // Connection failed — remove lock so the server is not left permanently locked.
                    self.tool_list_locked.remove(&server_id);
                    fail(format!("{e:#}"))
                }
            },
            Err(e) => {
                tracing::warn!(%server_id, "MCP server connection failed: {e:#}");
                // Connection failed — remove lock so the server is not left permanently locked.
                self.tool_list_locked.remove(&server_id);
                fail(format!("{e:#}"))
            }
        }
    }

    /// Run the pre-connect probe for `server_id` against `client`.
    ///
    /// Returns `Ok(())` if the probe passes or no prober is configured.
    /// Returns `Err` and calls `client.shutdown()` if the probe blocks the server.
    #[tracing::instrument(name = "mcp.manager.run_probe", skip_all, fields(server_id = %server_id), err)]
    pub(super) async fn run_probe(
        &self,
        server_id: &str,
        client: &McpClient,
    ) -> Result<(), McpError> {
        let Some(ref prober) = self.prober else {
            return Ok(());
        };
        let probe = prober.probe(server_id, client).await;
        tracing::info!(
            server_id,
            score_delta = probe.score_delta,
            block = probe.block,
            summary = probe.summary,
            "MCP pre-connect probe complete"
        );
        if let Some(ref store) = self.trust_store {
            let _ = store
                .load_and_apply_delta(server_id, probe.score_delta, 0, u64::from(probe.block))
                .await;
        }
        if probe.block {
            return Err(McpError::Connection {
                server_id: server_id.into(),
                message: format!("blocked by pre-connect probe: {}", probe.summary),
            });
        }
        Ok(())
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "These independent inputs are required together at this boundary; a parameter struct would only relocate them."
)]
#[tracing::instrument(name = "mcp.manager.run_oauth_handshake", skip_all, fields(server_id = %server_id))]
async fn run_oauth_handshake(
    server_id: McpServerId,
    url: String,
    scopes: Vec<String>,
    callback_port: u16,
    client_name: String,
    identity: OAuthIdentity,
    credential_store: Arc<dyn CredentialStore>,
    trust_level: McpTrustLevel,
    tx: mpsc::Sender<ToolRefreshEvent>,
    last_refresh: Arc<DashMap<McpServerId, Instant>>,
    timeout: Duration,
    handler_cfg: crate::client::HandlerConfig,
    status_tx: Option<StatusSender>,
) -> (McpServerId, Result<McpClient, String>) {
    let connect_result = McpClient::connect_url_oauth(
        server_id.as_str(),
        &url,
        &scopes,
        callback_port,
        &client_name,
        &identity,
        credential_store,
        trust_level,
        tx,
        last_refresh,
        timeout,
        handler_cfg,
    )
    .await;

    let client_result = match connect_result {
        Ok(OAuthConnectResult::Connected(client)) => Ok(client),
        Ok(OAuthConnectResult::AuthorizationRequired(pending_box)) => {
            let mut pending = *pending_box;
            announce_oauth_url(
                server_id.as_str(),
                &pending.auth_url,
                pending.actual_port,
                status_tx.as_ref(),
            );
            // open::that_in_background spawns an OS thread; ignore the handle —
            // we don't need to wait for the browser to open.
            let _ = open::that_in_background(pending.auth_url.clone());

            let callback_timeout = std::time::Duration::from_mins(5);
            let callback = match pending.listener.take() {
                Some(listener) => crate::oauth::await_oauth_callback(
                    listener,
                    callback_timeout,
                    server_id.as_str(),
                )
                .await
                .map_err(|e| format!("{e:#}")),
                None => Err("callback listener is missing".to_owned()),
            };
            match callback {
                Ok(callback) => {
                    if let Some(ref stx) = status_tx {
                        let _ = stx.clear();
                    }
                    McpClient::complete_oauth(pending, &callback)
                        .await
                        .map_err(|e| format!("OAuth token exchange failed: {e:#}"))
                }
                Err(e) => {
                    if let Some(ref stx) = status_tx {
                        let _ = stx.clear();
                    }
                    tracing::warn!(%server_id, "OAuth callback failed: {e}");
                    Err(format!("OAuth callback failed: {e}"))
                }
            }
        }
        Err(e) => {
            tracing::warn!(%server_id, "OAuth connection failed: {e:#}");
            Err(format!("{e:#}"))
        }
    };

    (server_id, client_result)
}

/// Announce an OAuth authorization URL the user must open.
///
/// The URL is load-bearing, so it is logged at `warn` and sent through the non-collapsing
/// notice queue, so concurrent handshakes each keep their own URL. The status line carries only
/// a short, latest-wins `Waiting for OAuth` label. Without a status channel the URL is printed
/// to stderr.
pub(super) fn announce_oauth_url(
    server_id: &str,
    auth_url: &str,
    callback_port: u16,
    status_tx: Option<&StatusSender>,
) {
    tracing::warn!(
        server_id,
        auth_url,
        callback_port,
        "OAuth authorization required — open this URL to authorize"
    );
    let auth_msg = format!("MCP OAuth: Open this URL to authorize '{server_id}': {auth_url}");
    if let Some(stx) = status_tx {
        let _ = stx.urgent_notice(auth_msg);
        let _ = stx.set(format!("Waiting for OAuth: {server_id}"));
    } else {
        eprintln!("{auth_msg}");
    }
}

#[tracing::instrument(name = "mcp.manager.drain_connect_results", skip_all)]
async fn drain_connect_results(
    mut join_set: JoinSet<(McpServerId, Result<McpClient, McpError>)>,
) -> Vec<(McpServerId, Result<McpClient, McpError>)> {
    // Drain join_set without holding any locks, then process each result through
    // handle_connect_result — which also holds no locks. All async work (network
    // calls, probing, lock-free reads) happens here with zero contention on the
    // shared maps.
    let mut raw_results = Vec::new();
    while let Some(result) = join_set.join_next().await {
        let Ok((server_id, connect_result)) = result else {
            tracing::warn!("MCP connection task panicked");
            continue;
        };
        raw_results.push((server_id, connect_result));
    }
    raw_results
}

#[tracing::instrument(name = "mcp.manager.drain_oauth_results", skip_all)]
async fn drain_oauth_results(
    mut join_set: JoinSet<(McpServerId, Result<McpClient, String>)>,
) -> Vec<(McpServerId, Result<McpClient, String>)> {
    let mut raw_results: Vec<(McpServerId, Result<McpClient, String>)> =
        Vec::with_capacity(join_set.len());
    while let Some(res) = join_set.join_next().await {
        if let Ok(item) = res {
            raw_results.push(item);
        } else {
            tracing::warn!("MCP OAuth connection task panicked");
        }
    }
    raw_results
}

/// Validate root URIs at connection time.
///
/// - Warns if a URI does not use `file://` scheme.
/// - Warns if the path does not exist on the filesystem.
/// - Filters out roots with non-`file://` URIs (MCP spec requires filesystem roots).
// `rmcp::model::Root` is deprecated by SEP-2577 but still functional — this function reads
// and constructs `Root` values directly, so the whole signature+body carries the allow.
// See `crate::roots` for the construction-helper boundary used by callers that only need
// to build a fresh `Root` without inspecting an existing one.
#[expect(
    deprecated,
    reason = "This compatibility path still needs the deprecated MCP Root type exposed by rmcp."
)]
#[tracing::instrument(name = "mcp.manager.validate_roots", skip_all, fields(server_id = %server_id))]
pub(super) async fn validate_roots(
    roots: &[rmcp::model::Root],
    server_id: &str,
) -> Vec<rmcp::model::Root> {
    let server_id = server_id.to_owned();
    let mut result = Vec::with_capacity(roots.len());
    for r in roots {
        if !r.uri.starts_with("file://") {
            tracing::warn!(
                server_id,
                uri = r.uri,
                "MCP root URI does not use file:// scheme — skipping"
            );
            continue;
        }
        let raw_path = r.uri.trim_start_matches("file://");
        if let Ok(canonical) = tokio::fs::canonicalize(raw_path).await {
            let canonical_uri = format!("file://{}", canonical.display());
            let root = crate::roots::make_root(canonical_uri, r.name.clone());
            result.push(root);
        } else {
            tracing::warn!(
                server_id,
                uri = r.uri,
                "MCP root path does not exist on filesystem"
            );
            result.push(r.clone());
        }
    }
    result
}

/// Diagnostic pass over a flattened tool list, run once per tool-list change.
///
/// Warns once per tool whose `sanitized_id` is truncated to 128 characters and once per
/// `sanitized_id` collision, and replaces the stored collision report so `/mcp list` and the
/// TUI can show shadowed tools. When trust levels differ the lower-trust tool may be the
/// shadowed one; either way the first-registered tool wins dispatch (MF-1 / SF-6).
pub(super) async fn record_tool_diagnostics(
    tools: &[McpTool],
    server_trust: &ServerTrust,
    collisions: &SyncRwLock<Vec<ToolCollision>>,
) {
    for tool in tools.iter().filter(|t| t.is_sanitized_id_truncated()) {
        tracing::warn!(
            server_id = %tool.server_id,
            name = %tool.name,
            "MCP tool sanitized_id exceeds 128 chars and is truncated"
        );
    }

    let trust_map: HashMap<String, McpTrustLevel> = server_trust
        .read()
        .await
        .iter()
        .map(|(id, (tl, _, _, _))| (id.to_string(), *tl))
        .collect();

    let found = detect_collisions(tools, &trust_map);
    for col in &found {
        tracing::warn!(
            sanitized_id = %col.sanitized_id,
            server_a = %col.server_a,
            qualified_a = %col.qualified_a,
            trust_a = ?col.trust_a,
            server_b = %col.server_b,
            qualified_b = %col.qualified_b,
            trust_b = ?col.trust_b,
            "MCP tool sanitized_id collision: '{}' shadows '{}'; the executor dispatches to the first-registered tool",
            col.qualified_a, col.qualified_b,
        );
    }
    *collisions.write() = found;
}
