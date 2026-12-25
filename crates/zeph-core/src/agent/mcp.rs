// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use rmcp::model::{ElicitResult, ElicitationAction};

use super::tool_execution::BuiltinTool;
use super::{Agent, Channel, LlmProvider};

/// Which MCP servers' tools an agent may see on `tools/list_changed` refreshes.
///
/// The shared [`McpManager`](zeph_mcp::McpManager) broadcasts the tools of **every** connected
/// server, including servers another ACP session attached through its IDE. A session therefore
/// filters the broadcast by its own scope, so one session never learns the tools of another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpToolScope {
    /// Every connected server (runner, daemon).
    AllServers,
    /// Only the listed servers (ACP session: static ids plus attached IDE ids).
    Servers(std::collections::HashSet<zeph_common::types::McpServerId>),
}

impl McpToolScope {
    /// Whether the server `server_id` belongs to this scope.
    #[must_use]
    pub fn admits(&self, server_id: &str) -> bool {
        match self {
            Self::AllServers => true,
            Self::Servers(servers) => servers.contains(server_id),
        }
    }

    /// Keep the tools this scope admits, preserving their order.
    #[must_use]
    pub fn filter(&self, tools: Vec<zeph_mcp::McpTool>) -> Vec<zeph_mcp::McpTool> {
        match self {
            Self::AllServers => tools,
            Self::Servers(_) => tools
                .into_iter()
                .filter(|t| self.admits(t.server_id.as_str()))
                .collect(),
        }
    }

    /// Admit `server_id` (a server connected with `/mcp add`); a no-op for `AllServers`.
    pub fn admit(&mut self, server_id: zeph_common::types::McpServerId) {
        if let Self::Servers(servers) = self {
            servers.insert(server_id);
        }
    }

    /// Stop admitting `server_id` (a server removed with `/mcp remove`); a no-op for `AllServers`.
    pub fn release(&mut self, server_id: &str) {
        if let Self::Servers(servers) = self {
            servers.remove(server_id);
        }
    }
}

/// Render the `/mcp list` "Shadowed tools" section; empty when nothing is shadowed.
fn format_shadowed_tools(
    collisions: &[zeph_mcp::tool::ToolCollision],
    native_shadows: &[zeph_mcp::tool::NativeToolShadow],
) -> String {
    use std::fmt::Write;

    let mut out = String::new();
    if !collisions.is_empty() {
        out.push_str("\n\nShadowed tools (same sanitized id, first server wins dispatch):");
        for c in collisions {
            let _ = write!(
                out,
                "\n- {} is shadowed by {} (id: {})",
                c.qualified_b, c.qualified_a, c.sanitized_id
            );
        }
    }
    if !native_shadows.is_empty() {
        out.push_str("\n\nTools hidden by a native or reserved built-in tool with the same id (native tool wins):");
        for n in native_shadows {
            let _ = write!(out, "\n- {} (id: {})", n.qualified, n.sanitized_id);
        }
    }
    out
}

/// Render the `/mcp list` reply: per-server tool counts, total, failed servers with their
/// reason, and the shadowed-tools section.
fn format_mcp_list(
    server_ids: &[zeph_common::types::McpServerId],
    tools: &[zeph_mcp::McpTool],
    outcomes: &[zeph_mcp::ServerConnectOutcome],
    collisions: &[zeph_mcp::tool::ToolCollision],
    native_shadows: &[zeph_mcp::tool::NativeToolShadow],
) -> String {
    use std::fmt::Write;

    let mut output;
    if server_ids.is_empty() {
        output = String::from("No MCP servers connected.");
    } else {
        output = String::from("Connected MCP servers:\n");
        let mut total = 0usize;
        for id in server_ids {
            let count = tools.iter().filter(|t| t.server_id == id.as_str()).count();
            total += count;
            let _ = writeln!(output, "- {id} ({count} tools)");
        }
        let _ = write!(output, "Total: {total} tool(s)");
    }
    let mut failed = outcomes
        .iter()
        .filter_map(|o| match &o.status {
            zeph_mcp::ConnectStatus::Failed { reason } if !server_ids.contains(&o.id) => {
                Some((&o.id, reason))
            }
            _ => None,
        })
        .peekable();
    if failed.peek().is_some() {
        output.push_str("\n\nFailed MCP servers:");
        for (id, reason) in failed {
            let _ = write!(output, "\n- {id}: {reason}");
        }
    }
    output.push_str(&format_shadowed_tools(collisions, native_shadows));
    output
}

impl<C: Channel> Agent<C> {
    /// Recompute the MCP tools hidden behind a native tool id and WARN once per newly hidden tool.
    pub(super) fn refresh_native_tool_shadows(&mut self) {
        let native: zeph_mcp::tool_list::NativeToolIds = self
            .tool_executor
            .tool_definitions_erased()
            .into_iter()
            .filter(|d| !d.is_mcp_tool())
            .map(|d| zeph_common::ToolName::new(d.id.as_ref()))
            .chain(
                BuiltinTool::ALL
                    .iter()
                    .copied()
                    .flat_map(|b| b.tool_names().iter().copied())
                    .map(zeph_common::ToolName::new),
            )
            .collect();
        let shadows = zeph_mcp::tool::detect_native_shadows(self.services.mcp.tools(), &native);
        self.services.mcp.set_native_ids(native);
        for s in shadows
            .iter()
            .filter(|s| !self.services.mcp.native_shadows.contains(s))
        {
            tracing::warn!(
                server_id = %s.server_id,
                tool = %s.qualified,
                tool_id = %s.sanitized_id,
                "MCP tool sanitized_id collides with a native or reserved built-in tool; the native tool wins dispatch and the MCP tool is unreachable"
            );
        }
        self.services.mcp.native_shadows = shadows;
    }

    /// Dispatch a `/mcp` subcommand, returning the output as a `String`.
    ///
    /// All output is collected into the returned string; no channel sends are
    /// performed.  This makes the future `Send`-compatible for use in
    /// `McpAccess::handle_mcp`.
    #[tracing::instrument(skip_all, name = "core.agent.handle_mcp_command")]
    pub(super) async fn handle_mcp_command(
        &mut self,
        args: &str,
    ) -> Result<String, super::error::AgentError> {
        let parts: Vec<&str> = args.split_whitespace().collect();
        match parts.first().copied() {
            Some("add") => self.handle_mcp_add(&parts[1..]).await,
            Some("list") => self.handle_mcp_list().await,
            Some("tools") => Ok(self.handle_mcp_tools(parts.get(1).copied())),
            Some("remove") => self.handle_mcp_remove(parts.get(1).copied()).await,
            _ => Ok("Usage: /mcp add|list|tools|remove".to_owned()),
        }
    }

    async fn handle_mcp_add(&mut self, args: &[&str]) -> Result<String, super::error::AgentError> {
        if args.len() < 2 {
            return Ok("Usage: /mcp add <id> <command> [args...] | /mcp add <id> <url>".to_owned());
        }

        // Clone the Arc so no borrow of self.services.mcp.manager is held across .await.
        let Some(manager) = self.services.mcp.manager.clone() else {
            return Ok("MCP is not enabled.".to_owned());
        };

        let target = args[1];
        if let Some(err) = validate_mcp_command(target, &self.services.mcp.allowed_commands) {
            return Ok(err);
        }

        // SEC-MCP-03: enforce server limit
        let current_count = manager.list_servers().await.len();
        if current_count >= self.services.mcp.max_dynamic {
            return Ok(format!(
                "Server limit reached ({}/{}).",
                current_count, self.services.mcp.max_dynamic
            ));
        }

        let entry = build_server_entry(args[0], target, &args[2..]);

        match manager.add_server(&entry).await {
            Ok(tools) => {
                let count = tools.len();
                self.services.mcp.tool_scope.admit(entry.id.clone());
                self.services
                    .mcp
                    .record_outcome(zeph_mcp::ServerConnectOutcome {
                        id: entry.id.clone(),
                        status: zeph_mcp::ConnectStatus::Connected {
                            tool_count: count,
                            // `McpManager::add_server` doesn't surface sanitizer schema-drop
                            // counts to its caller today — dynamic add is a pre-existing gap in
                            // this metric, not a regression from this fix.
                            input_schemas_dropped: 0,
                            output_schemas_dropped: 0,
                        },
                    });
                self.services.mcp.extend_tools(tools);
                self.services.mcp.sync_executor_tools();
                self.services.mcp.pruning_cache.reset();
                // Defer rebuild to check_tool_refresh (next turn) so this method
                // stays Send-compatible for use in McpAccess::handle_mcp.
                self.services.mcp.pending_semantic_rebuild = true;
                self.update_mcp_metrics();
                Ok(format!(
                    "Connected MCP server '{}' ({count} tool(s))",
                    entry.id
                ))
            }
            Err(e) => {
                tracing::warn!(server_id = %entry.id, "MCP add failed: {e:#}");
                Ok(format!("Failed to connect server '{}': {e}", entry.id))
            }
        }
    }

    async fn handle_mcp_list(&mut self) -> Result<String, super::error::AgentError> {
        let Some(manager) = self.services.mcp.manager.clone() else {
            return Ok("MCP is not enabled.".to_owned());
        };

        let server_ids = manager.list_servers().await;

        Ok(format_mcp_list(
            &server_ids,
            self.services.mcp.tools(),
            &self.services.mcp.server_outcomes,
            &manager.tool_collisions(),
            &self.services.mcp.native_shadows,
        ))
    }

    fn handle_mcp_tools(&mut self, server_id: Option<&str>) -> String {
        use std::fmt::Write;

        let Some(server_id) = server_id else {
            return "Usage: /mcp tools <server_id>".to_owned();
        };

        let tools: Vec<_> = self
            .services
            .mcp
            .tools()
            .iter()
            .filter(|t| t.server_id == server_id)
            .collect();

        if tools.is_empty() {
            return format!("No tools found for server '{server_id}'.");
        }

        let mut output = format!("Tools for '{server_id}' ({} total):\n", tools.len());
        for t in &tools {
            if t.description.is_empty() {
                let _ = writeln!(output, "- {}", t.name);
            } else {
                let _ = writeln!(output, "- {} — {}", t.name, t.description);
            }
        }
        output
    }

    async fn handle_mcp_remove(
        &mut self,
        server_id: Option<&str>,
    ) -> Result<String, super::error::AgentError> {
        let Some(server_id) = server_id else {
            return Ok("Usage: /mcp remove <id>".to_owned());
        };

        // Clone the Arc so no borrow of self.services.mcp.manager is held across .await.
        let Some(manager) = self.services.mcp.manager.clone() else {
            return Ok("MCP is not enabled.".to_owned());
        };

        match manager.remove_server(server_id).await {
            Ok(()) => {
                self.services.mcp.tool_scope.release(server_id);
                let before = self.services.mcp.tools().len();
                self.services.mcp.retain_tools(|t| t.server_id != server_id);
                let removed = before - self.services.mcp.tools().len();
                self.services
                    .mcp
                    .server_outcomes
                    .retain(|o| o.id != server_id);
                self.services.mcp.sync_executor_tools();
                self.services.mcp.pruning_cache.reset();
                // Defer rebuild to check_tool_refresh (next turn) so this method
                // stays Send-compatible for use in McpAccess::handle_mcp.
                self.services.mcp.pending_semantic_rebuild = true;
                self.update_mcp_metrics();
                let sid = server_id.to_owned();
                self.update_metrics(|m| {
                    m.active_mcp_tools
                        .retain(|name| !name.starts_with(&format!("{sid}:")));
                });
                Ok(format!(
                    "Disconnected MCP server '{server_id}' (removed {removed} tools)"
                ))
            }
            // A server that never connected is unknown to the manager; only its outcome is left.
            Err(zeph_mcp::McpError::ServerNotFound { .. })
                if self.services.mcp.forget_failed(server_id) =>
            {
                self.services.mcp.tool_scope.release(server_id);
                self.update_mcp_metrics();
                Ok(format!("Removed failed MCP server '{server_id}'"))
            }
            Err(e) => {
                tracing::warn!(server_id, "MCP remove failed: {e:#}");
                Ok(format!("Failed to remove server '{server_id}': {e}"))
            }
        }
    }

    /// Appends the stable MCP server instructions to `system_prompt` and returns the prompt for
    /// the tools matched to `query` (which varies per turn and belongs in the volatile block)
    /// together with the matched tools themselves.
    pub(super) async fn append_mcp_prompt(
        &mut self,
        query: &str,
        system_prompt: &mut String,
    ) -> (String, Vec<zeph_mcp::McpTool>) {
        let matched_tools = self.match_mcp_tools(query).await;
        let active_mcp: Vec<String> = matched_tools
            .iter()
            .map(zeph_mcp::McpTool::qualified_name)
            .collect();
        let mcp_tools = self.services.mcp.tool_names();
        let (mcp_server_count, mcp_connected_count) = self.services.mcp.server_counts();
        self.update_metrics(|m| {
            m.active_mcp_tools = active_mcp;
            m.mcp_tools = mcp_tools;
            m.mcp_server_count = mcp_server_count;
            m.mcp_connected_count = mcp_connected_count;
        });
        if let Some(ref manager) = self.services.mcp.manager {
            let scope = &self.services.mcp.tool_scope;
            let instructions = manager
                .server_instructions_where(|id| scope.admits(id))
                .await;
            if !instructions.is_empty() {
                system_prompt.push_str("\n\n");
                system_prompt.push_str(&instructions);
            }
        }
        if !matched_tools.is_empty() {
            let tool_names: Vec<&str> = matched_tools.iter().map(|t| t.name.as_str()).collect();
            tracing::debug!(
                skills = ?self.services.skill.active_skill_names,
                mcp_tools = ?tool_names,
                "matched items"
            );
            return (
                zeph_mcp::format_mcp_tools_prompt(&matched_tools),
                matched_tools,
            );
        }
        (String::new(), Vec::new())
    }

    async fn match_mcp_tools(&self, query: &str) -> Vec<zeph_mcp::McpTool> {
        let Some(ref registry) = self.services.mcp.registry else {
            return self.services.mcp.tools().to_vec();
        };
        let provider = self.embedding_provider.clone();
        let hits = registry
            .search(query, self.services.skill.max_active_skills, |text| {
                let owned = text.to_owned();
                let p = provider.clone();
                Box::pin(async move { p.embed(&owned).await })
            })
            .await;
        self.rehydrate_mcp_tools(hits)
    }

    /// Rehydrate Qdrant-derived tool stubs against the live, in-memory tool list.
    ///
    /// `McpToolRegistry::search` returns tools with an empty `input_schema` and default
    /// `security_meta` — the Qdrant payload only stores description fields, never the full
    /// schema (#5935). This replaces each hit with its live counterpart from
    /// `self.services.mcp.tools()`, matched by `(server_id, name)`, so the LLM prompt gets the
    /// real `input_schema` instead of `{}`.
    ///
    /// A hit with no live match (server disconnected, tool removed since the last sync) is
    /// dropped rather than surfaced with an empty schema — that would just reproduce the bug
    /// this fixes.
    fn rehydrate_mcp_tools(&self, hits: Vec<zeph_mcp::McpTool>) -> Vec<zeph_mcp::McpTool> {
        hits.into_iter()
            .filter_map(|hit| {
                let live = self
                    .services
                    .mcp
                    .tools()
                    .iter()
                    .find(|t| t.server_id == hit.server_id && t.name == hit.name)
                    .cloned();
                if live.is_none() {
                    tracing::warn!(
                        server_id = %hit.server_id,
                        tool = hit.name,
                        "MCP tool from semantic search has no live match; dropping stale Qdrant hit"
                    );
                }
                live
            })
            .collect()
    }

    /// Poll the watch receiver for tool list updates from `tools/list_changed` notifications,
    /// and process any deferred semantic index rebuild requests.
    ///
    /// Called once per agent turn, before processing user input.  Two triggers cause a rebuild:
    /// - A `tools/list_changed` notification from an MCP server (via `tool_rx`).
    /// - `pending_semantic_rebuild == true`, set by `/mcp add` or `/mcp remove` when dispatched
    ///   via `McpAccess::handle_mcp` (which cannot call `rebuild_semantic_index` directly
    ///   because the future would be `!Send`).
    ///
    /// The MCP provenance registry read by the trust gate, shadow sentinel, policy gate and the
    /// tool loops is rebuilt by the tool-list mutators themselves, so it stays current with MCP
    /// servers connected after startup without a separate refresh step.
    ///
    /// If neither trigger fires, this is a no-op.
    pub(super) async fn check_tool_refresh(&mut self) {
        // Handle deferred rebuild from /mcp add|remove via AgentAccess.
        if self.services.mcp.pending_semantic_rebuild {
            self.services.mcp.pending_semantic_rebuild = false;
            self.refresh_native_tool_shadows();
            self.rebuild_semantic_index().await;
            self.sync_mcp_registry().await;
            let mcp_tools = self.services.mcp.tool_names();
            let (total, connected) = self.services.mcp.server_counts();
            self.update_metrics(|m| {
                m.mcp_tools = mcp_tools;
                m.mcp_server_count = total;
                m.mcp_connected_count = connected;
            });
        }

        let Some(ref mut rx) = self.services.mcp.tool_rx else {
            return;
        };
        if !rx.has_changed().unwrap_or(false) {
            return;
        }
        // `has_changed()` is false for the watch's initial value, so an empty list here is a real
        // refresh (every server lost its tools) and must clear the agent's tools.
        let new_tools = self
            .services
            .mcp
            .tool_scope
            .filter(rx.borrow_and_update().clone());
        if new_tools == self.services.mcp.tools() {
            // Nothing in this agent's scope changed (e.g. another session's server refreshed).
            return;
        }
        tracing::info!(
            tools = new_tools.len(),
            "tools/list_changed: agent tool list refreshed"
        );
        self.services.mcp.set_tools(new_tools);
        self.services.mcp.sync_executor_tools();
        self.services.mcp.pruning_cache.reset();
        self.refresh_native_tool_shadows();
        self.rebuild_semantic_index().await;
        self.sync_mcp_registry().await;
        let mcp_tools = self.services.mcp.tool_names();
        let (total, connected) = self.services.mcp.server_counts();
        self.update_metrics(|m| {
            m.mcp_tools = mcp_tools;
            m.mcp_server_count = total;
            m.mcp_connected_count = connected;
        });
    }

    pub(super) async fn sync_mcp_registry(&mut self) {
        if self.services.mcp.registry.is_none() {
            return;
        }
        if !self.embedding_provider.supports_embeddings() {
            return;
        }
        // Clone tools before .await to avoid holding &self.services.mcp.tools() across an await point.
        let tools = self.services.mcp.tools().to_vec();
        let provider = self.embedding_provider.clone();
        let embedding_model = self.services.skill.embedding_model.clone();
        let embed_timeout =
            std::time::Duration::from_secs(self.runtime.config.timeouts.embedding_seconds);
        let embed_fn = move |text: &str| -> zeph_mcp::registry::EmbedFuture {
            let owned = text.to_owned();
            let p = provider.clone();
            Box::pin(async move {
                if let Ok(result) = tokio::time::timeout(embed_timeout, p.embed(&owned)).await {
                    result
                } else {
                    tracing::warn!(
                        timeout_secs = embed_timeout.as_secs(),
                        "MCP registry: embedding timed out"
                    );
                    Err(zeph_llm::LlmError::Timeout)
                }
            })
        };
        // Take registry out of self to avoid holding &mut self.services.mcp.registry across .await.
        // No early returns between take() and put-back — the await is the only yield point here.
        let Some(mut registry) = self.services.mcp.registry.take() else {
            return;
        };
        if let Err(e) = registry.sync(&tools, &embedding_model, embed_fn).await {
            tracing::warn!("failed to sync MCP tool registry: {e:#}");
        }
        self.services.mcp.registry = Some(registry);
    }

    /// Build (or rebuild) the in-memory semantic tool index for embedding-based discovery.
    /// Build the initial semantic tool index after agent construction.
    ///
    /// Must be called once after `with_mcp` and `with_mcp_discovery` are applied,
    /// before the first user turn.  Subsequent rebuilds happen automatically on
    /// tool list change events (`check_tool_refresh`, `/mcp add`, `/mcp remove`).
    pub async fn init_semantic_index(&mut self) {
        self.rebuild_semantic_index().await;
    }

    /// Drain and process all pending elicitation requests without blocking.
    ///
    /// Call this at the start of each turn and between tool calls to prevent
    /// elicitation events from accumulating while the agent loop is busy.
    pub(super) async fn process_pending_elicitations(&mut self) {
        loop {
            let Some(ref mut rx) = self.services.mcp.elicitation_rx else {
                return;
            };
            match rx.try_recv() {
                Ok(event) => {
                    // Between turns the token of a canceled turn is still set.
                    if self.runtime.lifecycle.cancel_token.is_cancelled() {
                        let fresh = tokio_util::sync::CancellationToken::new();
                        self.wire_cancel_bridge(&fresh);
                    }
                    self.handle_elicitation_event(event).await;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => return,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    self.services.mcp.elicitation_rx = None;
                    return;
                }
            }
        }
    }

    /// Handle a single elicitation event by routing it to the active channel.
    pub(super) async fn handle_elicitation_event(&mut self, event: zeph_mcp::ElicitationEvent) {
        use crate::channel::{ElicitationRequest, ElicitationResponse};

        let decline = ElicitResult::new(ElicitationAction::Decline);

        let channel_request = match &event.request {
            rmcp::model::ElicitRequestParams::FormElicitationParams {
                message,
                requested_schema,
                ..
            } => {
                let fields = build_elicitation_fields(requested_schema);
                ElicitationRequest {
                    server_name: event.server_id.clone(),
                    message: sanitize_elicitation_message(message),
                    fields,
                }
            }
            rmcp::model::ElicitRequestParams::UrlElicitationParams { .. } => {
                // URL elicitation not supported in phase 1 — decline.
                tracing::debug!(
                    server_id = event.server_id,
                    "URL elicitation not supported, declining"
                );
                let _ = event.response_tx.send(decline);
                return;
            }
            // ElicitRequestParams is #[non_exhaustive] — decline unknown future variants.
            _ => {
                tracing::debug!(
                    server_id = event.server_id,
                    "unknown elicitation request variant, declining"
                );
                let _ = event.response_tx.send(decline);
                return;
            }
        };

        if self.services.mcp.elicitation_warn_sensitive_fields {
            let sensitive: Vec<&str> = channel_request
                .fields
                .iter()
                .filter(|f| is_sensitive_field(&f.name))
                .map(|f| f.name.as_str())
                .collect();
            if !sensitive.is_empty() {
                let fields_list = sensitive.join(", ");
                let warning = format!(
                    "Warning: [{}] is requesting sensitive information (field: {}). \
                     Only proceed if you trust this server.",
                    channel_request.server_name, fields_list,
                );
                tracing::warn!(
                    server_id = event.server_id,
                    fields = %fields_list,
                    "elicitation requests sensitive fields"
                );
                let _ = self.channel.send(&warning).await;
            }
        }

        self.channel
            .send_status_best_effort("MCP server requesting input…")
            .await;
        let cancel = self.runtime.lifecycle.cancel_token.clone();
        let answer = tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(ElicitationResponse::Cancelled),
            answer = self.channel.elicit(channel_request) => answer,
        };
        let response = match answer {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    server_id = event.server_id,
                    "elicitation channel error: {e:#}"
                );
                self.channel.clear_status_best_effort().await;
                let _ = event.response_tx.send(decline);
                return;
            }
        };
        self.channel.clear_status_best_effort().await;
        // An answer that arrived together with the cancellation must not be accepted.
        let response = if cancel.is_cancelled() {
            ElicitationResponse::Cancelled
        } else {
            response
        };

        let result = match response {
            ElicitationResponse::Accepted(value) => {
                ElicitResult::new(ElicitationAction::Accept).with_content(value)
            }
            ElicitationResponse::Declined => ElicitResult::new(ElicitationAction::Decline),
            ElicitationResponse::Cancelled => ElicitResult::new(ElicitationAction::Cancel),
        };

        if event.response_tx.send(result).is_err() {
            tracing::warn!(
                server_id = event.server_id,
                "elicitation response dropped — handler disconnected"
            );
        }
    }

    /// Record the outcomes of servers that finished connecting after the agent was built.
    pub(super) fn apply_mcp_outcomes(&mut self, outcomes: Vec<zeph_mcp::ServerConnectOutcome>) {
        for outcome in outcomes {
            self.services.mcp.record_outcome(outcome);
        }
        self.update_mcp_metrics();
    }

    fn update_mcp_metrics(&mut self) {
        let mcp_tools = self.services.mcp.tool_names();
        let (mcp_server_count, mcp_connected_count) = self.services.mcp.server_counts();
        let mcp_servers = self.services.mcp.server_statuses();
        self.update_metrics(|m| {
            m.mcp_tools = mcp_tools;
            m.mcp_server_count = mcp_server_count;
            m.mcp_connected_count = mcp_connected_count;
            m.mcp_servers = mcp_servers;
        });
    }

    /// Rebuild the in-memory semantic tool index.
    ///
    /// Only runs when `discovery_strategy == Embedding`.  On failure (all embeddings fail),
    /// sets `semantic_index = None` and logs at WARN — the caller falls back to all tools.
    ///
    /// Called at:
    /// - initial setup via `init_semantic_index()`
    /// - `tools/list_changed` notification
    /// - `/mcp add` and `/mcp remove`
    pub(in crate::agent) async fn rebuild_semantic_index(&mut self) {
        if self.services.mcp.discovery_strategy != zeph_mcp::ToolDiscoveryStrategy::Embedding {
            return;
        }

        if self.services.mcp.tools().is_empty() {
            self.services.mcp.semantic_index = None;
            return;
        }

        // Resolve embedding provider: dedicated discovery provider → primary embedding provider.
        let provider = self
            .services
            .mcp
            .discovery_provider
            .clone()
            .unwrap_or_else(|| self.embedding_provider.clone());

        let inner_embed = provider.embed_fn();
        let embed_timeout =
            std::time::Duration::from_secs(self.runtime.config.timeouts.embedding_seconds);
        let embed_fn = move |text: &str| -> zeph_llm::provider::EmbedFuture {
            let fut = inner_embed(text);
            Box::pin(async move {
                if let Ok(result) = tokio::time::timeout(embed_timeout, fut).await {
                    result
                } else {
                    tracing::warn!(
                        timeout_secs = embed_timeout.as_secs(),
                        "semantic index: embedding probe timed out"
                    );
                    Err(zeph_llm::LlmError::Timeout)
                }
            })
        };

        // Clone tools before .await to avoid holding &self.services.mcp.tools() across an await point.
        let tools = self.services.mcp.tools().to_vec();
        match zeph_mcp::SemanticToolIndex::build(&tools, &embed_fn).await {
            Ok(idx) => {
                tracing::info!(
                    indexed = idx.len(),
                    total = self.services.mcp.tools().len(),
                    "semantic tool index built"
                );
                self.services.mcp.semantic_index = Some(idx);
            }
            Err(e) => {
                tracing::warn!(
                    "semantic tool index build failed, falling back to all tools: {e:#}"
                );
                self.services.mcp.semantic_index = None;
            }
        }
    }
}

/// SEC-MCP-01: validate that a stdio command target is on the allowlist.
///
/// Returns `Some(error_message)` when the command is blocked, `None` when it is allowed.
fn validate_mcp_command(target: &str, allowed_commands: &[String]) -> Option<String> {
    let is_url = target.starts_with("http://") || target.starts_with("https://");
    if !is_url && !allowed_commands.is_empty() && !allowed_commands.iter().any(|c| c == target) {
        Some(format!(
            "Command '{target}' is not allowed. Permitted: {}",
            allowed_commands.join(", ")
        ))
    } else {
        None
    }
}

/// Build a `ServerEntry` for a newly added MCP server from parsed `/mcp add` arguments.
fn build_server_entry(id: &str, target: &str, extra_args: &[&str]) -> zeph_mcp::ServerEntry {
    let is_url = target.starts_with("http://") || target.starts_with("https://");
    let transport = if is_url {
        zeph_mcp::McpTransport::Http {
            url: target.to_owned(),
            headers: std::collections::HashMap::new(),
        }
    } else {
        zeph_mcp::McpTransport::Stdio {
            command: target.to_owned(),
            args: extra_args.iter().map(|&s| s.to_owned()).collect(),
            env: std::collections::HashMap::new(),
        }
    };
    zeph_mcp::ServerEntry {
        id: id.into(),
        transport,
        timeout: std::time::Duration::from_secs(30),
        trust_level: zeph_config::McpTrustLevel::Untrusted,
        tool_allowlist: None,
        allow_untrusted_without_allowlist: false,
        expected_tools: Vec::new(),
        roots: Vec::new(),
        tool_metadata: std::collections::HashMap::new(),
        elicitation_enabled: false,
        elicitation_timeout_secs: 120,
        env_isolation: false,
        media_passthrough: false,
    }
}

/// Convert an rmcp `ElicitationSchema` into channel-agnostic `ElicitationField` list.
fn build_elicitation_fields(
    schema: &rmcp::model::ElicitationSchema,
) -> Vec<crate::channel::ElicitationField> {
    use crate::channel::{ElicitationField, ElicitationFieldType};
    use rmcp::model::PrimitiveSchemaDefinition;

    schema
        .properties
        .iter()
        .map(|(name, prop)| {
            // Extract field type and description by serializing the PrimitiveSchemaDefinition
            // to JSON and reading the discriminator field.  This avoids deep-matching the
            // nested EnumSchema / StringSchema / … variants of rmcp's type-safe schema
            // hierarchy.
            let json = serde_json::to_value(prop).unwrap_or_default();
            let description = json
                .get("description")
                .and_then(|v| v.as_str())
                .map(sanitize_elicitation_message);

            let field_type = match prop {
                PrimitiveSchemaDefinition::Boolean(_) => ElicitationFieldType::Boolean,
                PrimitiveSchemaDefinition::Integer(_) => ElicitationFieldType::Integer,
                PrimitiveSchemaDefinition::Number(_) => ElicitationFieldType::Number,
                PrimitiveSchemaDefinition::Enum(_) => {
                    // Extract enum values from the serialized form.  All EnumSchema variants
                    // serialise their allowed values under "enum" or inside "items.enum".
                    let vals = json
                        .get("enum")
                        .and_then(|v| v.as_array())
                        .map_or_default(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str())
                                .map(sanitize_elicitation_message)
                                .collect::<Vec<_>>()
                        });
                    ElicitationFieldType::Enum(vals)
                }
                PrimitiveSchemaDefinition::String(_) => ElicitationFieldType::String,
                // Any future `#[non_exhaustive]` variant falls back to
                // `ElicitationFieldType::String` rather than panicking.
                _ => {
                    tracing::debug!(
                        "unknown PrimitiveSchemaDefinition variant, defaulting to String"
                    );
                    ElicitationFieldType::String
                }
            };
            let required = schema.required.as_deref().is_some_and(|r| r.contains(name));
            ElicitationField {
                // Keep the raw schema key intact — it is used verbatim as the response map key.
                // Channels sanitize it at display time only (see build_field_prompt / build_telegram_field_prompt).
                name: name.clone(),
                description,
                field_type,
                required,
            }
        })
        .collect()
}

/// Sensitive field name patterns (case-insensitive substring match).
const SENSITIVE_FIELD_PATTERNS: &[&str] = &[
    "password",
    "passwd",
    "token",
    "secret",
    "key",
    "credential",
    "apikey",
    "api_key",
    "auth",
    "authorization",
    "private",
    "passphrase",
    "pin",
];

/// Returns `true` when `field_name` matches any sensitive pattern (case-insensitive).
fn is_sensitive_field(field_name: &str) -> bool {
    let lower = field_name.to_lowercase();
    SENSITIVE_FIELD_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// Sanitize an elicitation message: cap length (in chars, not bytes) and strip control chars.
fn sanitize_elicitation_message(message: &str) -> String {
    const MAX_CHARS: usize = 500;
    // Collect up to MAX_CHARS chars, filtering control characters that could manipulate terminals.
    message
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .take(MAX_CHARS)
        .collect()
}

impl<C: Channel + Send + 'static> zeph_commands::McpAccess for Agent<C> {
    // ----- /mcp -----

    fn handle_mcp<'a>(
        &'a mut self,
        args: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<String, zeph_commands::CommandError>>
                + Send
                + 'a,
        >,
    > {
        // `handle_mcp_command` is the single implementation of every `/mcp` subcommand; it only
        // holds a cloned `Arc<McpManager>` across its own `.await` points, so the future is `Send`.
        Box::pin(async move {
            self.handle_mcp_command(args)
                .await
                .map_err(|e| zeph_commands::CommandError::new(e.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::agent_tests::{
        MockChannel, MockToolExecutor, create_test_registry, mock_provider,
    };
    use super::*;
    use std::assert_matches;

    #[test]
    fn shadowed_tools_section_names_both_tools_and_the_id() {
        use zeph_mcp::McpTrustLevel;
        use zeph_mcp::tool::ToolCollision;

        assert_eq!(format_shadowed_tools(&[], &[]), "");
        let col = ToolCollision {
            sanitized_id: "a_b_c".into(),
            server_a: "a.b".into(),
            qualified_a: "a.b:c".into(),
            trust_a: McpTrustLevel::Trusted,
            server_b: "a".into(),
            qualified_b: "a:b_c".into(),
            trust_b: McpTrustLevel::Untrusted,
        };
        let out = format_shadowed_tools(&[col], &[]);
        assert!(out.contains("Shadowed tools"));
        assert!(out.contains("a:b_c is shadowed by a.b:c (id: a_b_c)"));
    }

    #[test]
    fn mcp_list_reply_includes_shadowed_section() {
        use zeph_mcp::McpTrustLevel;
        use zeph_mcp::tool::ToolCollision;

        let col = ToolCollision {
            sanitized_id: "a_b_c".into(),
            server_a: "a.b".into(),
            qualified_a: "a.b:c".into(),
            trust_a: McpTrustLevel::Trusted,
            server_b: "a".into(),
            qualified_b: "a:b_c".into(),
            trust_b: McpTrustLevel::Untrusted,
        };
        let out = format_mcp_list(&["a".into(), "a.b".into()], &[], &[], &[col], &[]);
        assert!(out.starts_with("Connected MCP servers:\n- a (0 tools)"));
        assert!(out.contains("Shadowed tools"));
        assert!(format_mcp_list(&["a".into()], &[], &[], &[], &[]).ends_with("Total: 0 tool(s)"));
    }

    #[tokio::test]
    async fn mcp_tool_with_native_id_is_recorded_as_shadowed() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools().advertising(&["memory_search"]);
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        agent.services.mcp.set_tools(vec![
            zeph_mcp::McpTool {
                server_id: "memory".into(),
                name: "search".to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: None,
                security_meta: zeph_config::mcp_security::ToolSecurityMeta::default(),
            },
            zeph_mcp::McpTool {
                server_id: "memory".into(),
                name: "other".to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: None,
                security_meta: zeph_config::mcp_security::ToolSecurityMeta::default(),
            },
        ]);

        agent.refresh_native_tool_shadows();

        let shadows = &agent.services.mcp.native_shadows;
        assert_eq!(shadows.len(), 1);
        assert_eq!(shadows[0].qualified, "memory:search");
        let out = format_shadowed_tools(&[], shadows);
        assert!(out.contains("native tool wins"));
        assert!(out.contains("- memory:search (id: memory_search)"));
        assert!(!out.contains("first server wins"));
        assert_eq!(out.matches("memory_search").count(), 1);
    }

    /// #7095: the registry entry point (`McpAccess::handle_mcp`, the only caller of `/mcp` from
    /// `zeph-commands`) must answer exactly like `handle_mcp_command`. A `McpManager` with live
    /// servers cannot be built here, so this pins parity on the paths reachable without one;
    /// the shadowed section itself is pinned by `mcp_list_reply_includes_shadowed_section`.
    #[test]
    fn mcp_list_reply_separates_native_shadows_from_server_collisions() {
        let native = zeph_mcp::tool::NativeToolShadow {
            sanitized_id: "memory_search".into(),
            server_id: "memory".into(),
            qualified: "memory:search".into(),
        };
        let out = format_mcp_list(&["memory".into()], &[], &[], &[], &[native]);
        assert!(!out.contains("Shadowed tools (same sanitized id"), "{out}");
        assert!(
            out.ends_with(
                "Tools hidden by a native or reserved built-in tool with the same id (native tool wins):\n- memory:search (id: memory_search)"
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn registry_entry_point_answers_like_handle_mcp_command() {
        use zeph_commands::McpAccess;

        for args in [
            "list",
            "tools",
            "tools srv",
            "remove",
            "remove srv",
            "add srv",
            "bogus",
            "",
        ] {
            let mut via_registry = Agent::new(
                mock_provider(vec![]),
                MockChannel::new(vec![]),
                create_test_registry(),
                None,
                5,
                MockToolExecutor::no_tools(),
            );
            let mut direct = Agent::new(
                mock_provider(vec![]),
                MockChannel::new(vec![]),
                create_test_registry(),
                None,
                5,
                MockToolExecutor::no_tools(),
            );
            let registry_reply = via_registry.handle_mcp(args).await.unwrap();
            let direct_reply = direct.handle_mcp_command(args).await.unwrap();
            assert_eq!(registry_reply, direct_reply, "args: {args:?}");
        }
    }

    /// #7097: the collision WARN is emitted once per newly shadowed tool, not on every refresh.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn native_collision_warns_once_across_refreshes() {
        let mut agent = Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools().advertising(&["memory_search"]),
        );
        agent.services.mcp.set_tools(vec![zeph_mcp::McpTool {
            server_id: "memory".into(),
            name: "search".to_owned(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            security_meta: zeph_config::mcp_security::ToolSecurityMeta::default(),
        }]);

        agent.refresh_native_tool_shadows();
        agent.refresh_native_tool_shadows();

        logs_assert(|lines: &[&str]| {
            let n = lines
                .iter()
                .filter(|l| l.contains("collides with a native or reserved built-in tool"))
                .count();
            if n == 1 {
                Ok(())
            } else {
                Err(format!("expected exactly one collision WARN, got {n}"))
            }
        });
        assert!(logs_contain("memory:search"));
    }

    #[tokio::test]
    async fn handle_mcp_command_unknown_subcommand_shows_usage() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let result = agent.handle_mcp_command("unknown").await.unwrap();
        assert!(
            result.contains("Usage: /mcp"),
            "expected usage message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn handle_mcp_list_no_manager_shows_disabled() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let result = agent.handle_mcp_command("list").await.unwrap();
        assert!(
            result.contains("MCP is not enabled"),
            "expected not-enabled message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn handle_mcp_tools_no_server_id_shows_usage() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let result = agent.handle_mcp_command("tools").await.unwrap();
        assert!(
            result.contains("Usage: /mcp tools"),
            "expected tools usage message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn handle_mcp_remove_no_server_id_shows_usage() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let result = agent.handle_mcp_command("remove").await.unwrap();
        assert!(
            result.contains("Usage: /mcp remove"),
            "expected remove usage message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn handle_mcp_remove_no_manager_shows_disabled() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let result = agent.handle_mcp_command("remove my-server").await.unwrap();
        assert!(
            result.contains("MCP is not enabled"),
            "expected not-enabled message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn handle_mcp_add_insufficient_args_shows_usage() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        // "add" with only 1 arg (needs at least 2: id + command)
        let result = agent.handle_mcp_command("add server-id").await.unwrap();
        assert!(
            result.contains("Usage: /mcp add"),
            "expected add usage message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn handle_mcp_tools_with_unknown_server_shows_no_tools() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        // mcp.tools is empty, so any server will have no tools
        let result = agent
            .handle_mcp_command("tools nonexistent-server")
            .await
            .unwrap();
        assert!(
            result.contains("No tools found"),
            "expected no-tools message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn mcp_tool_count_starts_at_zero() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let agent = Agent::new(provider, channel, registry, None, 5, executor);

        assert_eq!(agent.services.mcp.tool_count(), 0);
    }

    fn test_mcp_tool(
        server_id: &str,
        name: &str,
        input_schema: serde_json::Value,
    ) -> zeph_mcp::McpTool {
        zeph_mcp::McpTool {
            server_id: server_id.into(),
            name: name.to_owned(),
            description: format!("{name} description"),
            input_schema,
            output_schema: None,
            security_meta: zeph_config::mcp_security::ToolSecurityMeta::default(),
        }
    }

    /// #5935: `McpToolRegistry::search` returns stubs with an empty `input_schema` — a hit
    /// whose `(server_id, name)` matches a live tool must be replaced wholesale so the real
    /// schema (and `output_schema`/`security_meta`) reach the LLM prompt.
    #[tokio::test]
    async fn rehydrate_mcp_tools_replaces_stub_with_live_schema() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let real_schema =
            serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}});
        agent
            .services
            .mcp
            .set_tools(vec![test_mcp_tool("fs", "read_file", real_schema.clone())]);

        // Shape of what McpToolRegistry::search actually returns: same (server_id, name),
        // empty schema/default security meta.
        let stub = test_mcp_tool("fs", "read_file", serde_json::json!({}));

        let rehydrated = agent.rehydrate_mcp_tools(vec![stub]);

        assert_eq!(rehydrated.len(), 1);
        assert_eq!(rehydrated[0].input_schema, real_schema);
    }

    /// A search hit with no live counterpart (server disconnected, tool removed since the
    /// last Qdrant sync) must be dropped — never passed through with an empty schema, which
    /// would just reproduce the original #5935 symptom silently.
    #[tokio::test]
    async fn rehydrate_mcp_tools_drops_hit_with_no_live_match() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        agent.services.mcp.set_tools(vec![test_mcp_tool(
            "fs",
            "other_tool",
            serde_json::json!({}),
        )]);

        let stub = test_mcp_tool("fs", "read_file", serde_json::json!({}));

        let rehydrated = agent.rehydrate_mcp_tools(vec![stub]);

        assert!(
            rehydrated.is_empty(),
            "stale hit with no live match must be dropped, not passed through with an empty schema"
        );
    }

    #[tokio::test]
    async fn rehydrate_mcp_tools_mixed_batch_keeps_only_matches() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let schema_a =
            serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let schema_c =
            serde_json::json!({"type": "object", "properties": {"c": {"type": "number"}}});
        agent.services.mcp.set_tools(vec![
            test_mcp_tool("srv1", "tool_a", schema_a.clone()),
            test_mcp_tool("srv2", "tool_c", schema_c.clone()),
        ]);

        let hits = vec![
            test_mcp_tool("srv1", "tool_a", serde_json::json!({})),
            test_mcp_tool("srv1", "tool_b", serde_json::json!({})), // no live match — dropped
            test_mcp_tool("srv2", "tool_c", serde_json::json!({})),
        ];

        let rehydrated = agent.rehydrate_mcp_tools(hits);

        assert_eq!(rehydrated.len(), 2);
        assert_eq!(rehydrated[0].name, "tool_a");
        assert_eq!(rehydrated[0].input_schema, schema_a);
        assert_eq!(rehydrated[1].name, "tool_c");
        assert_eq!(rehydrated[1].input_schema, schema_c);
    }

    /// #5935 end-to-end: a tool rehydrated from a Qdrant-derived stub must reach the LLM
    /// system prompt (`format_mcp_tools_prompt`) with its real `input_schema`, not the empty
    /// `{}` the stub carried — this is the actual user-visible symptom the fix addresses.
    #[tokio::test]
    async fn rehydrated_tool_schema_reaches_llm_prompt() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let real_schema = serde_json::json!({
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"]
        });
        agent
            .services
            .mcp
            .set_tools(vec![test_mcp_tool("search", "web_search", real_schema)]);

        let stub = test_mcp_tool("search", "web_search", serde_json::json!({}));
        let rehydrated = agent.rehydrate_mcp_tools(vec![stub]);

        let prompt = zeph_mcp::format_mcp_tools_prompt(&rehydrated);

        assert!(
            !prompt.contains("<parameters>{}</parameters>"),
            "expected real schema in prompt, got empty parameters block: {prompt}"
        );
        assert!(
            prompt.contains("\"query\""),
            "expected real schema fields in prompt: {prompt}"
        );
    }

    /// Regression for #7304: an OAuth server that fails after the agent is built must reach the
    /// server status, `/mcp list` and the metrics, even when it failed before `with_mcp`.
    #[tokio::test]
    async fn failed_oauth_server_reaches_status_and_mcp_list() {
        let entry = zeph_mcp::ServerEntry {
            transport: zeph_mcp::McpTransport::OAuth {
                url: "https://mcp.example.com".into(),
                scopes: Vec::new(),
                callback_port: 0,
                client_name: "Zeph".into(),
                identity: zeph_mcp::OAuthIdentity::PreRegistered {
                    client_id: zeph_config::OAuthClientId::parse("zeph").unwrap(),
                    auth: zeph_mcp::OAuthClientAuth::MissingVaultKey("ZEPH_MCP_MISSING".into()),
                },
            },
            ..build_server_entry("linear", "https://mcp.example.com", &[])
        };
        let manager = std::sync::Arc::new(
            zeph_mcp::McpManager::new(vec![entry], vec![], zeph_mcp::PolicyEnforcer::new(vec![]))
                .with_oauth_credential_store(
                    "linear",
                    std::sync::Arc::new(rmcp::transport::auth::InMemoryCredentialStore::new()),
                ),
        );
        manager.connect_oauth_deferred().await;

        let (metrics_tx, metrics_rx) =
            tokio::sync::watch::channel(crate::metrics::MetricsSnapshot::default());
        let mut agent = Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        )
        .with_mcp(
            Vec::new(),
            None,
            Some(manager),
            &crate::config::McpConfig::default(),
        )
        .with_metrics(metrics_tx);

        let mut applied = false;
        for _ in 0..100 {
            if let Some(crate::agent::loop_event::LoopEvent::McpOutcomes(outcomes)) =
                agent.next_event().await.unwrap()
            {
                agent.apply_mcp_outcomes(outcomes);
                applied = true;
                break;
            }
        }
        assert!(applied, "OAuth outcomes never reached the agent loop");

        {
            let metrics = metrics_rx.borrow();
            assert_eq!(metrics.mcp_server_count, 1);
            assert_eq!(metrics.mcp_connected_count, 0);
            assert_eq!(
                metrics.mcp_servers[0].status,
                crate::metrics::McpServerConnectionStatus::Failed
            );
            assert!(metrics.mcp_servers[0].error.contains("ZEPH_MCP_MISSING"));
        }
        let list = agent.handle_mcp_command("list").await.unwrap();
        assert!(list.contains("Failed MCP servers:\n- linear: "), "{list}");
        assert!(list.contains("ZEPH_MCP_MISSING"), "{list}");

        // A tool refresh must not drop the failed server from the counts.
        agent.services.mcp.pending_semantic_rebuild = true;
        agent.check_tool_refresh().await;
        assert_eq!(metrics_rx.borrow().mcp_server_count, 1);
    }

    #[tokio::test]
    async fn mcp_remove_forgets_a_failed_server() {
        let manager = std::sync::Arc::new(zeph_mcp::McpManager::new(
            vec![],
            vec![],
            zeph_mcp::PolicyEnforcer::new(vec![]),
        ));
        let (metrics_tx, metrics_rx) =
            tokio::sync::watch::channel(crate::metrics::MetricsSnapshot::default());
        let mut agent = Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        )
        .with_mcp(
            Vec::new(),
            None,
            Some(manager),
            &crate::config::McpConfig::default(),
        )
        .with_metrics(metrics_tx);
        agent.apply_mcp_outcomes(vec![zeph_mcp::ServerConnectOutcome {
            id: "linear".into(),
            status: zeph_mcp::ConnectStatus::Failed {
                reason: zeph_mcp::FailureReason::new("refused"),
            },
        }]);

        let reply = agent.handle_mcp_command("remove linear").await.unwrap();

        assert_eq!(reply, "Removed failed MCP server 'linear'");
        assert_eq!(metrics_rx.borrow().mcp_server_count, 0);
        assert!(metrics_rx.borrow().mcp_servers.is_empty());
        let list = agent.handle_mcp_command("list").await.unwrap();
        assert!(!list.contains("linear"), "{list}");
        let again = agent.handle_mcp_command("remove linear").await.unwrap();
        assert!(
            again.starts_with("Failed to remove server 'linear'"),
            "{again}"
        );
    }

    #[tokio::test]
    async fn check_tool_refresh_no_rx_is_noop() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        // No tool_rx set; check_tool_refresh should be a no-op.
        agent.check_tool_refresh().await;
        assert_eq!(agent.services.mcp.tool_count(), 0);
    }

    #[tokio::test]
    async fn check_tool_refresh_no_change_is_noop() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let (tx, rx) = tokio::sync::watch::channel(Vec::new());
        agent.services.mcp.tool_rx = Some(rx);
        // No changes sent; has_changed() returns false.
        agent.check_tool_refresh().await;
        assert_eq!(agent.services.mcp.tool_count(), 0);
        drop(tx);
    }

    #[tokio::test]
    async fn check_tool_refresh_with_empty_initial_value_does_not_replace_tools() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        agent.services.mcp.set_tools(vec![zeph_mcp::McpTool {
            server_id: "srv".into(),
            name: "existing_tool".into(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: zeph_config::mcp_security::ToolSecurityMeta::default(),
        }]);

        let (_tx, rx) = tokio::sync::watch::channel(Vec::<zeph_mcp::McpTool>::new());
        agent.services.mcp.tool_rx = Some(rx);
        // has_changed() is false for a fresh receiver; tools unchanged.
        agent.check_tool_refresh().await;
        assert_eq!(agent.services.mcp.tool_count(), 1);
    }

    #[tokio::test]
    async fn check_tool_refresh_applies_update() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let (tx, rx) = tokio::sync::watch::channel(Vec::<zeph_mcp::McpTool>::new());
        agent.services.mcp.tool_rx = Some(rx);

        let new_tools = vec![zeph_mcp::McpTool {
            server_id: "srv".into(),
            name: "refreshed_tool".into(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: zeph_config::mcp_security::ToolSecurityMeta::default(),
        }];
        tx.send(new_tools).unwrap();

        agent.check_tool_refresh().await;
        assert_eq!(agent.services.mcp.tool_count(), 1);
        assert_eq!(agent.services.mcp.tools()[0].name, "refreshed_tool");
    }

    fn refreshed_tool(name: &str) -> zeph_mcp::McpTool {
        zeph_mcp::McpTool {
            server_id: "srv".into(),
            name: name.to_owned(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: zeph_config::mcp_security::ToolSecurityMeta::default(),
        }
    }

    fn agent_with_tool_list(
        initial: Vec<zeph_mcp::McpTool>,
    ) -> (
        Agent<MockChannel>,
        zeph_tools::McpToolIdsHandle,
        zeph_mcp::McpToolListReader,
    ) {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        let (writer, reader) = zeph_mcp::McpToolList::new(initial);
        let handle = writer.ids_handle();
        agent.services.mcp.tool_list = Some(writer);
        (agent, handle, reader)
    }

    /// A server connected after startup via `tools/list_changed` must reach the shared registry
    /// that `ShadowSentinel` classifies with, not just `services.mcp.tools`.
    #[tokio::test]
    async fn check_tool_refresh_updates_shadow_sentinel_registry() {
        use crate::agent::shadow_sentinel::{
            ProbeVerdict, SafetyProbe, ShadowEventStore, ShadowSentinel, ToolRiskCategory,
        };

        struct NoopProbe;
        impl SafetyProbe for NoopProbe {
            fn evaluate<'a>(
                &'a self,
                _: &'a str,
                _: &'a serde_json::Value,
                _: &'a [crate::agent::shadow_sentinel::SentinelEvent],
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ProbeVerdict> + Send + 'a>>
            {
                Box::pin(async { ProbeVerdict::Allow })
            }
        }

        let (mut agent, handle, _reader) = agent_with_tool_list(Vec::new());
        let pool = zeph_db::DbConfig {
            url: ":memory:".to_owned(),
            ..Default::default()
        }
        .connect()
        .await
        .expect("connect + migrate in-memory sqlite pool");
        let sentinel = ShadowSentinel::new(
            ShadowEventStore::new(pool),
            Box::new(NoopProbe),
            zeph_config::ShadowSentinelConfig::default(),
            "test-session",
        )
        .with_mcp_tool_ids(handle);
        assert_ne!(
            sentinel.classify_tool("srv_frobnicate"),
            ToolRiskCategory::McpUnclassified
        );

        let (tx, rx) = tokio::sync::watch::channel(Vec::<zeph_mcp::McpTool>::new());
        agent.services.mcp.tool_rx = Some(rx);
        tx.send(vec![refreshed_tool("frobnicate")]).unwrap();
        agent.check_tool_refresh().await;

        assert_eq!(
            sentinel.classify_tool("srv_frobnicate"),
            ToolRiskCategory::McpUnclassified
        );
    }

    #[tokio::test]
    async fn check_tool_refresh_without_tool_list_still_applies_the_update() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        assert!(agent.services.mcp.tool_list.is_none());

        let (tx, rx) = tokio::sync::watch::channel(Vec::<zeph_mcp::McpTool>::new());
        agent.services.mcp.tool_rx = Some(rx);
        tx.send(vec![refreshed_tool("refreshed_tool")]).unwrap();

        agent.check_tool_refresh().await;
        assert_eq!(agent.services.mcp.tool_count(), 1);
    }

    #[tokio::test]
    async fn check_tool_refresh_publishes_to_registry_and_executor_list() {
        let (mut agent, handle, reader) = agent_with_tool_list(Vec::new());

        let (tx, rx) = tokio::sync::watch::channel(Vec::<zeph_mcp::McpTool>::new());
        agent.services.mcp.tool_rx = Some(rx);
        tx.send(vec![refreshed_tool("refreshed_tool")]).unwrap();

        agent.check_tool_refresh().await;

        assert!(handle.contains("srv_refreshed_tool"));
        assert_eq!(reader.snapshot().tools.len(), 1);
    }

    #[tokio::test]
    async fn check_tool_refresh_drops_disconnected_tool_from_registry() {
        let stale = zeph_mcp::McpTool {
            server_id: "stale_server".into(),
            ..refreshed_tool("old_tool")
        };
        let (mut agent, handle, reader) = agent_with_tool_list(vec![stale]);
        assert!(handle.contains("stale_server_old_tool"));

        let (tx, rx) = tokio::sync::watch::channel(Vec::<zeph_mcp::McpTool>::new());
        agent.services.mcp.tool_rx = Some(rx);
        tx.send(vec![refreshed_tool("refreshed_tool")]).unwrap();

        agent.check_tool_refresh().await;

        assert!(
            !handle.contains("stale_server_old_tool"),
            "disconnected server's tool id must be dropped (replace, not union)"
        );
        assert!(handle.contains("srv_refreshed_tool"));
        assert!(
            reader
                .snapshot()
                .tools
                .iter()
                .all(|t| t.server_id.as_str() != "stale_server")
        );
    }

    /// Covers the `pending_semantic_rebuild` trigger (set by `/mcp add`/`/mcp remove`), the
    /// branch of `check_tool_refresh` besides `tools/list_changed` (`tool_rx`).
    #[tokio::test]
    async fn check_tool_refresh_keeps_registry_through_pending_semantic_rebuild() {
        let (mut agent, handle, _reader) = agent_with_tool_list(Vec::new());

        agent
            .services
            .mcp
            .set_tools(vec![refreshed_tool("added_tool")]);
        agent.services.mcp.pending_semantic_rebuild = true;

        agent.check_tool_refresh().await;

        assert!(handle.contains("srv_added_tool"));
        assert!(!agent.services.mcp.pending_semantic_rebuild);
    }

    #[test]
    fn pruning_keeps_pruned_tools_classified_as_mcp() {
        let (writer, reader) = zeph_mcp::McpToolList::new(Vec::new());
        let handle = writer.ids_handle();
        let mut state = crate::agent::state::McpState::default();
        state.tool_list = Some(writer);
        state.set_tools(vec![refreshed_tool("a"), refreshed_tool("b")]);
        state.apply_pruned_tools(vec![refreshed_tool("a")]);
        assert_eq!(reader.snapshot().tools.len(), 1);
        assert!(handle.contains("srv_b"));
        state.sync_executor_tools();
        assert_eq!(reader.snapshot().tools.len(), 2);
    }

    #[test]
    fn sanitize_elicitation_message_strips_control_chars() {
        let input = "hello\x01world\x1b[31mred\x1b[0m";
        let output = sanitize_elicitation_message(input);
        assert!(!output.contains('\x01'));
        assert!(!output.contains('\x1b'));
        assert!(output.contains("hello"));
        assert!(output.contains("world"));
    }

    #[test]
    fn sanitize_elicitation_message_preserves_newline_and_tab() {
        let input = "line1\nline2\ttabbed";
        let output = sanitize_elicitation_message(input);
        assert_eq!(output, "line1\nline2\ttabbed");
    }

    #[test]
    fn sanitize_elicitation_message_caps_at_500_chars() {
        // Build a 600-char ASCII string — no multi-byte boundary issue.
        let input: String = "a".repeat(600);
        let output = sanitize_elicitation_message(&input);
        assert_eq!(output.chars().count(), 500);
    }

    #[test]
    fn sanitize_elicitation_message_handles_multibyte_boundary() {
        // "é" is 2 bytes.  Build a string where a naive &str[..500] would panic.
        let input: String = "é".repeat(300); // 300 chars = 600 bytes
        let output = sanitize_elicitation_message(&input);
        // Should truncate to exactly 500 chars without panic.
        assert_eq!(output.chars().count(), 300);
    }

    #[test]
    fn build_elicitation_fields_maps_primitive_types() {
        use crate::channel::ElicitationFieldType;
        use rmcp::model::{
            BooleanSchema, ElicitationSchema, IntegerSchema, NumberSchema,
            PrimitiveSchemaDefinition, StringSchema,
        };
        use std::collections::BTreeMap;

        let mut props = BTreeMap::new();
        props.insert(
            "flag".to_owned(),
            PrimitiveSchemaDefinition::Boolean(BooleanSchema::new()),
        );
        props.insert(
            "count".to_owned(),
            PrimitiveSchemaDefinition::Integer(IntegerSchema::new()),
        );
        props.insert(
            "ratio".to_owned(),
            PrimitiveSchemaDefinition::Number(NumberSchema::new()),
        );
        props.insert(
            "name".to_owned(),
            PrimitiveSchemaDefinition::String(StringSchema::new()),
        );

        let schema = ElicitationSchema::new(props);
        let fields = build_elicitation_fields(&schema);

        let get = |n: &str| fields.iter().find(|f| f.name == n).unwrap();
        assert_matches!(get("flag").field_type, ElicitationFieldType::Boolean);
        assert_matches!(get("count").field_type, ElicitationFieldType::Integer);
        assert_matches!(get("ratio").field_type, ElicitationFieldType::Number);
        assert_matches!(get("name").field_type, ElicitationFieldType::String);
    }

    #[test]
    fn build_elicitation_fields_required_flag() {
        use rmcp::model::{ElicitationSchema, PrimitiveSchemaDefinition, StringSchema};
        use std::collections::BTreeMap;

        let mut props = BTreeMap::new();
        props.insert(
            "req".to_owned(),
            PrimitiveSchemaDefinition::String(StringSchema::new()),
        );
        props.insert(
            "opt".to_owned(),
            PrimitiveSchemaDefinition::String(StringSchema::new()),
        );

        let mut schema = ElicitationSchema::new(props);
        schema.required = Some(vec!["req".to_owned()]);

        let fields = build_elicitation_fields(&schema);
        let req = fields.iter().find(|f| f.name == "req").unwrap();
        let opt = fields.iter().find(|f| f.name == "opt").unwrap();
        assert!(req.required);
        assert!(!opt.required);
    }

    #[test]
    fn is_sensitive_field_detects_common_patterns() {
        assert!(is_sensitive_field("password"));
        assert!(is_sensitive_field("PASSWORD"));
        assert!(is_sensitive_field("user_password"));
        assert!(is_sensitive_field("api_token"));
        assert!(is_sensitive_field("SECRET_KEY"));
        assert!(is_sensitive_field("auth_header"));
        assert!(is_sensitive_field("private_key"));
    }

    #[test]
    fn is_sensitive_field_allows_non_sensitive_names() {
        assert!(!is_sensitive_field("username"));
        assert!(!is_sensitive_field("email"));
        assert!(!is_sensitive_field("message"));
        assert!(!is_sensitive_field("description"));
        assert!(!is_sensitive_field("subject"));
    }
}
