// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `_agent/mcp/*` ext-method handlers for ACP sessions.
//!
//! Groups the `_agent/mcp/list`, `_agent/mcp/add`, and `_agent/mcp/remove` handlers so the
//! MCP server-management surface is isolated from the main agent dispatch logic in
//! [`super`]. Every connection can list the servers; only the stdio connection can add and
//! remove them. Other connections start the client's `mcpServers` under an operator grant only.

use agent_client_protocol as acp;
use zeph_mcp::manager::ServerEntry;

use super::ZephAcpAgentState;

/// Whether a connection may choose which MCP servers run: add and remove them, and start
/// `mcpServers` entries of a session that have no `[acp.ide_mcp]` grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpServerChanges {
    /// The stdio connection.
    Allowed,
    /// HTTP, WebSocket and every other byte-stream connection.
    Refused,
}

#[derive(serde::Deserialize)]
struct McpRemoveParams {
    id: String,
}

impl ZephAcpAgentState {
    pub(crate) async fn ext_method_mcp(
        &self,
        args: &acp::v1::schema::ExtRequest,
    ) -> acp::Result<acp::v1::schema::ExtResponse> {
        let method = args.method.as_ref();
        match method {
            "_agent/mcp/add" | "_agent/mcp/remove"
                if self.mcp_server_changes == McpServerChanges::Refused =>
            {
                Err(acp::Error::invalid_request()
                    .data("MCP servers can be added and removed over the stdio connection only"))
            }
            "_agent/mcp/list" => {
                let Some(ref manager) = self.mcp_manager else {
                    return Err(acp::Error::internal_error().data("MCP manager not configured"));
                };
                let servers = manager.list_servers().await;
                let json = serde_json::to_string(&servers).map_err(|e| {
                    tracing::error!(error = %e, "failed to serialize MCP server list");
                    acp::Error::internal_error().data("internal error")
                })?;
                let raw: Box<serde_json::value::RawValue> =
                    serde_json::value::RawValue::from_string(json).map_err(|e| {
                        tracing::error!(error = %e, "failed to build MCP list response");
                        acp::Error::internal_error().data("internal error")
                    })?;
                Ok(acp::v1::schema::ExtResponse::new(raw.into()))
            }
            "_agent/mcp/add" => {
                let Some(ref manager) = self.mcp_manager else {
                    return Err(acp::Error::internal_error().data("MCP manager not configured"));
                };
                let entry: ServerEntry = serde_json::from_str(args.params.get())
                    .map_err(|e| acp::Error::invalid_request().data(e.to_string()))?;
                let tools = manager.add_server(&entry).await.map_err(|e| {
                    tracing::error!(error = %e, "failed to add MCP server");
                    acp::Error::internal_error().data("internal error")
                })?;
                let json = serde_json::json!({ "added": entry.id, "tools": tools.len() });
                let raw =
                    serde_json::value::RawValue::from_string(json.to_string()).map_err(|e| {
                        tracing::error!(error = %e, "failed to build MCP add response");
                        acp::Error::internal_error().data("internal error")
                    })?;
                Ok(acp::v1::schema::ExtResponse::new(raw.into()))
            }
            "_agent/mcp/remove" => {
                let Some(ref manager) = self.mcp_manager else {
                    return Err(acp::Error::internal_error().data("MCP manager not configured"));
                };
                let params: McpRemoveParams = serde_json::from_str(args.params.get())
                    .map_err(|e| acp::Error::invalid_request().data(e.to_string()))?;
                manager.remove_server(&params.id).await.map_err(|e| {
                    tracing::error!(error = %e, "failed to remove MCP server");
                    acp::Error::internal_error().data("internal error")
                })?;
                let raw = serde_json::value::RawValue::from_string(
                    serde_json::json!({ "removed": params.id }).to_string(),
                )
                .map_err(|e| {
                    tracing::error!(error = %e, "failed to build MCP remove response");
                    acp::Error::internal_error().data("internal error")
                })?;
                Ok(acp::v1::schema::ExtResponse::new(raw.into()))
            }
            _ => Ok(acp::v1::schema::ExtResponse::new(
                serde_json::value::RawValue::NULL.to_owned().into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentSpawner;

    fn state() -> ZephAcpAgentState {
        let spawner: AgentSpawner =
            std::sync::Arc::new(|_channel, _context, _session| Box::pin(async {}));
        ZephAcpAgentState::new(spawner, 4, 1800, None)
    }

    async fn error_of(state: &ZephAcpAgentState, method: &str) -> String {
        let params = serde_json::value::RawValue::from_string(r#"{"id":"x"}"#.to_owned()).unwrap();
        let request = acp::v1::schema::ExtRequest::new(method.to_owned(), params.into());
        let error = state.ext_method_mcp(&request).await.unwrap_err();
        error.data.map_or_else(String::new, |data| data.to_string())
    }

    #[tokio::test]
    async fn only_the_stdio_connection_adds_and_removes_servers() {
        let by_default = state();
        for method in ["_agent/mcp/add", "_agent/mcp/remove"] {
            assert!(error_of(&by_default, method).await.contains("stdio"));
        }
        assert!(
            error_of(&by_default, "_agent/mcp/list")
                .await
                .contains("not configured")
        );

        let stdio = state().with_mcp_server_changes(McpServerChanges::Allowed);
        for method in ["_agent/mcp/add", "_agent/mcp/remove"] {
            assert!(error_of(&stdio, method).await.contains("not configured"));
        }
    }
}
