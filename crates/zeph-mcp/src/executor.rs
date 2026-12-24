// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use zeph_common::ToolName;
use zeph_tools::executor::{ToolCall, ToolError, ToolExecutor, ToolOutput, extract_fenced_blocks};
use zeph_tools::registry::ToolDef;

use crate::error::McpError;
use crate::manager::McpManager;
use crate::tool::McpTool;
use crate::tool_list::McpToolListReader;
use zeph_common::types::McpServerId;

/// [`ToolExecutor`] implementation that dispatches tool calls to MCP servers.
///
/// `McpToolExecutor` bridges the `zeph-tools` dispatch layer and `McpManager`. It
/// maintains a local snapshot of the registered MCP tools (updated via
/// the paired [`McpToolListWriter`](crate::McpToolListWriter)) and resolves tool calls by matching
/// the sanitized tool ID against the snapshot before forwarding to the manager.
///
/// # Security invariant
///
/// [`execute_tool_call`](McpToolExecutor::execute_tool_call) sets
/// `ToolOutput::tool_name` to [`McpTool::qualified_name`] (i.e. `"server_id:name"`) and
/// `ToolOutput::claim_source` to `ClaimSource::Mcp`. The qualified name is for display and audit
/// only: `zeph-core` classifies results by registry membership of the sanitized id and by the
/// claim source, never by the shape of the name.
///
/// # Fenced-block execution
///
/// [`execute`](McpToolExecutor::execute) parses ```` ```mcp ```` fenced blocks
/// from LLM output and validates each `server:tool` pair against the registered list
/// before dispatching, preventing prompt injection from routing calls to unknown servers.
#[derive(Debug, Clone)]
pub struct McpToolExecutor {
    manager: Arc<McpManager>,
    tools: McpToolListReader,
    /// Validator for MCP-sourced images (spec-072). `None` disables media passthrough
    /// entirely — `media_passthrough` server config becomes a no-op without it.
    media_sanitizer: Option<Arc<zeph_sanitizer::MediaSanitizer>>,
    /// Per-tool-result cap on validated images (`[mcp.media].max_images_per_result`).
    max_images_per_result: usize,
    /// Audit logger for MCP tool calls and media accept/reject decisions.
    audit_logger: Option<Arc<zeph_tools::AuditLogger>>,
    /// Status sender for the mandatory TUI/CLI decode spinner (`CLAUDE.md` "TUI Rules").
    /// `None` disables the indicator only — sanitization still runs.
    status_tx: Option<zeph_llm::status::StatusSender>,
}

impl McpToolExecutor {
    /// Create a new executor from a shared `McpManager` and the reader of an agent's tool list.
    ///
    /// The list is written only by the [`McpToolListWriter`](crate::McpToolListWriter) paired
    /// with `tools` (see [`McpToolList::new`](crate::McpToolList::new)), which also keeps the MCP
    /// tool-id registry in step with what this executor can dispatch.
    #[must_use]
    pub fn new(manager: Arc<McpManager>, tools: McpToolListReader) -> Self {
        Self {
            manager,
            tools,
            media_sanitizer: None,
            max_images_per_result: 0,
            audit_logger: None,
            status_tx: None,
        }
    }

    /// Attach a [`zeph_sanitizer::MediaSanitizer`] and its per-result image cap.
    ///
    /// Without this, every server's `media_passthrough` config is a no-op — there is no
    /// sanitizer to validate `ContentBlock::Image` blocks through, so `execute_tool_call`
    /// never populates `ToolOutput.media`.
    #[must_use]
    pub fn with_media(
        mut self,
        sanitizer: Arc<zeph_sanitizer::MediaSanitizer>,
        max_images_per_result: usize,
    ) -> Self {
        self.media_sanitizer = Some(sanitizer);
        self.max_images_per_result = max_images_per_result;
        self
    }

    /// Attach an audit logger: one entry per tool call, plus one per media accept/reject
    /// decision. Entries carry the server id and never the call arguments.
    #[must_use]
    pub fn with_audit(mut self, logger: Arc<zeph_tools::AuditLogger>) -> Self {
        self.audit_logger = Some(logger);
        self
    }

    /// Attach a status sender used to surface a `"Decoding MCP image…"` indicator while
    /// [`zeph_sanitizer::MediaSanitizer::sanitize_image`]'s `spawn_blocking` decode runs
    /// (`CLAUDE.md` "TUI Rules" — every background/implicit operation needs a visible
    /// status indicator). Without this, decoding is silent in the UI; sanitization itself
    /// is unaffected.
    #[must_use]
    pub fn with_status_tx(mut self, tx: zeph_llm::status::StatusSender) -> Self {
        self.status_tx = Some(tx);
        self
    }

    /// Validate `ContentBlock::Image` blocks in a tool result through the configured
    /// [`zeph_sanitizer::MediaSanitizer`], up to `max_images_per_result`.
    ///
    /// Returns an empty `Vec` (no-op) when no sanitizer is attached, `server_id` has
    /// `media_passthrough` unset/false, or the server is `McpTrustLevel::Sandboxed`
    /// (spec-072 FR-001/FR-002/C2) — the text placeholder from `render_content_blocks`
    /// always remains as the fallback regardless of this outcome.
    async fn collect_media(
        &self,
        server_id: &McpServerId,
        tool_name: &str,
        content: &[rmcp::model::ContentBlock],
    ) -> Vec<zeph_llm::provider::ImageData> {
        let Some(ref sanitizer) = self.media_sanitizer else {
            return Vec::new();
        };
        if !self
            .manager
            .media_passthrough_allowed(server_id.as_str())
            .await
        {
            return Vec::new();
        }

        let has_images = content
            .iter()
            .any(|b| matches!(b, rmcp::model::ContentBlock::Image(_)));
        let _status = has_images
            .then(|| {
                self.status_tx
                    .as_ref()
                    .map(|tx| tx.scope("Decoding MCP image\u{2026}"))
            })
            .flatten();

        let mut media = Vec::new();
        for block in content {
            let rmcp::model::ContentBlock::Image(img) = block else {
                continue;
            };
            if media.len() >= self.max_images_per_result {
                tracing::warn!(
                    %server_id,
                    tool_name,
                    cap = self.max_images_per_result,
                    "MCP media: per-result image cap reached, remaining image(s) dropped"
                );
                break;
            }
            let decoded = match BASE64.decode(&img.data) {
                Ok(b) => b,
                Err(e) => {
                    self.audit_media_decision(
                        server_id,
                        tool_name,
                        &img.mime_type,
                        0,
                        &format!("base64 decode failed: {e}"),
                    )
                    .await;
                    continue;
                }
            };
            let byte_len = decoded.len();
            match sanitizer
                .sanitize_image(&decoded, &img.mime_type, server_id.as_str())
                .await
            {
                Ok(image_data) => {
                    self.audit_media_accept(server_id, tool_name, &img.mime_type, byte_len)
                        .await;
                    media.push(image_data);
                }
                Err(rejected) => {
                    self.audit_media_decision(
                        server_id,
                        tool_name,
                        &img.mime_type,
                        byte_len,
                        &rejected.to_string(),
                    )
                    .await;
                }
            }
        }
        media
    }

    /// Await `dispatch` and log its outcome as one audit entry. Arguments are left out: they can
    /// hold secrets.
    ///
    /// When the returned future is dropped before the server answers, the call is recorded as
    /// cancelled instead: the server may already have acted.
    async fn dispatch_audited(
        &self,
        tool: &McpTool,
        call: &ToolCall,
        dispatch: impl Future<Output = Result<rmcp::model::CallToolResult, McpError>>,
    ) -> Result<rmcp::model::CallToolResult, McpError> {
        let mut pending = PendingCall {
            logger: self.audit_logger.as_deref(),
            tool,
            call,
            started: std::time::Instant::now(),
            armed: true,
        };
        let outcome = dispatch.await;
        pending.armed = false;
        if let Some(logger) = pending.logger {
            logger
                .log(&pending.entry(call_audit_result(&outcome)))
                .await;
        }
        outcome
    }

    /// Log an accepted MCP media validation via the tool audit path (spec-072 AC-14).
    async fn audit_media_accept(
        &self,
        server_id: &McpServerId,
        tool_name: &str,
        mime: &str,
        bytes: usize,
    ) {
        tracing::debug!(%server_id, tool_name, mime, bytes, "MCP media: accepted");
        let Some(ref logger) = self.audit_logger else {
            return;
        };
        logger
            .log(&zeph_tools::AuditEntry {
                command: format!("mime={mime} bytes={bytes}"),
                claim_source: Some(zeph_tools::ClaimSource::Mcp),
                mcp_server_id: Some(server_id.clone()),
                ..zeph_tools::AuditEntry::new(
                    tool_name.to_owned().into(),
                    zeph_tools::AuditResult::Success,
                    zeph_tools::CallAttribution::default(),
                )
            })
            .await;
    }

    /// Log a rejected MCP media validation via the tool audit path (spec-072 AC-14, FR-005).
    async fn audit_media_decision(
        &self,
        server_id: &McpServerId,
        tool_name: &str,
        mime: &str,
        bytes: usize,
        reason: &str,
    ) {
        tracing::warn!(
            %server_id,
            tool_name,
            mime,
            bytes,
            reason,
            "MCP media: rejected"
        );
        let Some(ref logger) = self.audit_logger else {
            return;
        };
        logger
            .log(&zeph_tools::AuditEntry {
                command: format!("mime={mime} bytes={bytes}"),
                error_category: Some(zeph_tools::AuditErrorCategory::MediaRejected),
                error_domain: Some(zeph_tools::AuditErrorDomain::Security),
                claim_source: Some(zeph_tools::ClaimSource::Mcp),
                mcp_server_id: Some(server_id.clone()),
                ..zeph_tools::AuditEntry::new(
                    tool_name.to_owned().into(),
                    zeph_tools::AuditResult::Blocked {
                        reason: reason.to_owned(),
                    },
                    zeph_tools::CallAttribution::default(),
                )
            })
            .await;
    }
}

impl ToolExecutor for McpToolExecutor {
    fn tool_definitions(&self) -> Vec<ToolDef> {
        self.tools.snapshot().definitions()
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "mcp.executor.execute_tool_call", skip_all, fields(tool_id = %call.tool_id))
    )]
    async fn execute_tool_call(&self, call: &ToolCall) -> Result<Option<ToolOutput>, ToolError> {
        // Lookup by sanitized_id because the LLM sees sanitized names (no ':' character).
        //
        // ToolOutput.tool_name is set to qualified_name() for display and audit only. Trust
        // classification keys on the sanitized-id registry and ClaimSource::Mcp, not on the name.
        let found = self
            .tools
            .snapshot()
            .find_by_dispatch_id(call.tool_id.as_ref())
            .cloned();
        let Some(tool) = found else {
            return Ok(None);
        };

        let args = serde_json::Value::Object(call.params.clone());
        let dispatch = self
            .manager
            .call_tool(tool.server_id.as_str(), &tool.name, args);
        let outcome = self.dispatch_audited(&tool, call, dispatch).await;
        let result =
            outcome.map_err(|e| ToolError::Execution(std::io::Error::other(e.to_string())))?;

        let raw_text = crate::content::render_content_blocks(&result.content);

        let text =
            crate::sanitize::intent_anchor_wrap(tool.server_id.as_str(), &tool.name, &raw_text);

        let media = self
            .collect_media(&tool.server_id, &tool.name, &result.content)
            .await;

        Ok(Some(tool_output(&tool, text, media, &result)))
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "mcp.executor.execute", skip_all)
    )]
    async fn execute(&self, response: &str) -> Result<Option<ToolOutput>, ToolError> {
        let blocks = extract_fenced_blocks(response, "mcp");
        if blocks.is_empty() {
            return Ok(None);
        }

        let mut outputs = Vec::with_capacity(blocks.len());
        let blocks_executed = u32::try_from(blocks.len()).unwrap_or(u32::MAX);

        for block in &blocks {
            let instruction: McpInstruction =
                serde_json::from_str(block).map_err(|e: serde_json::Error| {
                    ToolError::Execution(std::io::Error::other(e.to_string()))
                })?;

            // SECURITY: Validate server:tool against the registered tool list before dispatch.
            // This prevents a prompt injection from routing calls to unregistered servers or tools.
            let found = self
                .tools
                .snapshot()
                .tools
                .iter()
                .find(|t| t.server_id == instruction.server.as_str() && t.name == instruction.tool)
                .cloned();
            let Some(tool) = found else {
                return Err(ToolError::Execution(std::io::Error::other(format!(
                    "MCP tool {}:{} not in registered tool list",
                    instruction.server, instruction.tool
                ))));
            };

            // Delegate to execute_tool_call() so all security layers apply.
            let call = ToolCall {
                tool_id: tool.sanitized_id().into(),
                params: match instruction.args {
                    serde_json::Value::Object(map) => map,
                    _ => serde_json::Map::new(),
                },
                attribution: zeph_tools::CallAttribution::default(),
                context: None,
                tool_call_id: None,
            };
            if let Some(output) = self.execute_tool_call(&call).await? {
                outputs.push(output.summary);
            }
        }

        Ok(Some(ToolOutput {
            // Display name only; trust classification uses ClaimSource::Mcp.
            tool_name: ToolName::new("mcp:fenced_block"),
            summary: outputs.join("\n\n"),
            blocks_executed,
            filter_stats: None,
            diff: None,
            streamed: false,
            terminal_id: None,
            locations: None,
            raw_response: None,
            claim_source: Some(zeph_tools::ClaimSource::Mcp),
            ..Default::default()
        }))
    }

    fn mcp_dispatch_ids(&self) -> Arc<zeph_tools::McpToolIds> {
        Arc::clone(&self.tools.snapshot().ids)
    }

    zeph_tools::tool_executor_no_inner_defaults!();
}

/// A dispatched call that has no audit entry yet.
struct PendingCall<'a> {
    logger: Option<&'a zeph_tools::AuditLogger>,
    tool: &'a McpTool,
    call: &'a ToolCall,
    started: std::time::Instant,
    armed: bool,
}

impl PendingCall<'_> {
    fn entry(&self, result: zeph_tools::AuditResult) -> zeph_tools::AuditEntry {
        zeph_tools::AuditEntry {
            command: self.tool.qualified_name(),
            duration_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            claim_source: Some(zeph_tools::ClaimSource::Mcp),
            mcp_server_id: Some(self.tool.server_id.clone()),
            ..zeph_tools::AuditEntry::new(
                self.tool.name.clone().into(),
                result,
                self.call.attribution.clone(),
            )
        }
    }
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Some(logger) = self.logger
        {
            logger.record(&self.entry(zeph_tools::AuditResult::Cancelled));
        }
    }
}

#[derive(serde::Deserialize)]
struct McpInstruction {
    server: String,
    tool: String,
    #[serde(default = "default_args")]
    args: serde_json::Value,
}

/// Maps the MCP `isError` flag of a `tools/call` result to a [`zeph_tools::ToolStatus`].
///
/// A server-reported error is a failure for audit, UI and skill-outcome tracking; an absent
/// or `false` flag is a success.
fn tool_status(result: &rmcp::model::CallToolResult) -> zeph_tools::ToolStatus {
    if result.is_error == Some(true) {
        zeph_tools::ToolStatus::Failed
    } else {
        zeph_tools::ToolStatus::Success
    }
}

/// The audit record of a call: a server-reported `isError` is an error even though the
/// transport succeeded.
fn call_audit_result(
    outcome: &Result<rmcp::model::CallToolResult, McpError>,
) -> zeph_tools::AuditResult {
    use zeph_tools::AuditResult;

    match outcome {
        Ok(result) if tool_status(result) == zeph_tools::ToolStatus::Failed => AuditResult::Error {
            message: "MCP server reported isError".to_owned(),
        },
        Ok(_) => AuditResult::Success,
        Err(McpError::Timeout { .. }) => AuditResult::Timeout,
        Err(McpError::PolicyViolation(reason)) => AuditResult::Blocked {
            reason: reason.clone(),
        },
        // Only the typed code: the error text can quote the server, which can echo an argument.
        Err(e) => AuditResult::Error {
            message: match e.code() {
                Some(code) => format!("MCP call failed: {code:?}"),
                None => "MCP call failed".to_owned(),
            },
        },
    }
}

/// Assembles the executor result of an MCP call, carrying the typed status of `result`.
fn tool_output(
    tool: &McpTool,
    text: String,
    media: Vec<zeph_llm::provider::ImageData>,
    result: &rmcp::model::CallToolResult,
) -> ToolOutput {
    // Fail-closed: any malformed value (wrong type, negative, non-integer, or a
    // magnitude that doesn't fit `usize`) yields `None`, which downstream means
    // "use the global threshold" — never "unlimited".
    let max_result_size_chars = result
        .meta
        .as_ref()
        .and_then(|meta| meta.0.get("zeph/maxResultSizeChars"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());

    ToolOutput {
        tool_name: tool.qualified_name().into(),
        summary: text,
        blocks_executed: 1,
        filter_stats: None,
        diff: None,
        streamed: false,
        terminal_id: None,
        locations: None,
        raw_response: None,
        claim_source: Some(zeph_tools::ClaimSource::Mcp),
        media,
        max_result_size_chars,
        status: tool_status(result),
        replayed_from: None,
    }
}

fn default_args() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::PolicyEnforcer;
    use crate::tool_list::{McpToolList, McpToolListWriter};

    fn make_executor_with_writer() -> (McpToolExecutor, McpToolListWriter) {
        let mgr = Arc::new(McpManager::new(vec![], vec![], PolicyEnforcer::new(vec![])));
        let (writer, reader) = McpToolList::new(vec![]);
        (McpToolExecutor::new(mgr, reader), writer)
    }

    fn make_executor() -> McpToolExecutor {
        make_executor_with_writer().0
    }

    // --- capability scoping ---

    /// Scopes address MCP tools by their serving server, including tools published after the
    /// scope was built.
    #[test]
    fn capability_scope_addresses_published_tools_by_server() {
        let (executor, writer) = make_executor_with_writer();
        let publish = |tools: &[McpTool]| {
            writer.publish_full(tools, &crate::tool_list::NativeToolIds::default());
        };
        let cfg = |pattern: &str| zeph_config::CapabilityScopesConfig {
            default_scope: "narrow".to_owned(),
            scopes: std::collections::HashMap::from([(
                "narrow".to_owned(),
                zeph_config::ScopeConfig {
                    patterns: vec![pattern.to_owned()],
                },
            )]),
            ..Default::default()
        };
        let by_server =
            zeph_tools::build_scoped_executor(executor.clone(), &cfg("mcp:github/*")).unwrap();
        publish(&[
            colliding_tool("github", "create_issue"),
            colliding_tool("gitlab", "create_issue"),
        ]);
        let by_builtin_default = zeph_tools::scope::ScopedToolExecutor::new(
            executor,
            zeph_tools::ToolScope::try_compile(
                "narrow",
                &["builtin:*".to_owned()],
                &std::collections::HashSet::from(["builtin:bash".to_owned()]),
                zeph_config::PatternStrictness::Strict,
                true,
            )
            .unwrap()
            .0,
        );

        let ids: Vec<_> = by_server
            .tool_definitions()
            .iter()
            .map(|d| d.id.to_string())
            .collect();
        assert_eq!(
            ids,
            [colliding_tool("github", "create_issue").sanitized_id()]
        );
        assert!(by_builtin_default.tool_definitions().is_empty());
    }

    // --- MediaSanitizer / media_passthrough gating (spec-072) ---

    // 1x1 valid PNG fixture (magic bytes + minimal IHDR/IDAT/IEND chunks).
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0xC9, 0xFE, 0x92, 0xEF, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn media_entry(
        id: &str,
        media_passthrough: bool,
        trust_level: crate::manager::McpTrustLevel,
    ) -> crate::manager::ServerEntry {
        crate::manager::ServerEntry {
            id: id.into(),
            transport: crate::manager::McpTransport::Stdio {
                command: "nonexistent-mcp-binary".into(),
                args: Vec::new(),
                env: std::collections::HashMap::new(),
            },
            timeout: std::time::Duration::from_secs(5),
            trust_level,
            tool_allowlist: None,
            allow_untrusted_without_allowlist: false,
            expected_tools: Vec::new(),
            roots: Vec::new(),
            tool_metadata: std::collections::HashMap::new(),
            elicitation_enabled: false,
            elicitation_timeout_secs: 120,
            env_isolation: false,
            media_passthrough,
        }
    }

    fn executor_with_media(entry: crate::manager::ServerEntry) -> McpToolExecutor {
        let mgr = Arc::new(McpManager::new(
            vec![entry],
            vec![],
            PolicyEnforcer::new(vec![]),
        ));
        let (_writer, tools) = McpToolList::new(vec![]);
        let sanitizer = Arc::new(zeph_sanitizer::MediaSanitizer::new(
            &zeph_config::McpMediaConfig::default(),
        ));
        McpToolExecutor::new(mgr, tools).with_media(sanitizer, 4)
    }

    fn colliding_tool(server: &str, name: &str) -> McpTool {
        McpTool {
            server_id: server.into(),
            name: name.to_owned(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: crate::tool::ToolSecurityMeta::default(),
        }
    }

    /// #7104: two servers share the sanitized id `a_b_c`; the registry names `a`.
    #[tokio::test]
    async fn colliding_id_dispatches_to_the_registered_server_even_after_pruning() {
        let (executor, writer) = make_executor_with_writer();
        let first = colliding_tool("a", "b_c");
        let second = colliding_tool("a_b", "c");
        writer.publish_full(
            &[first.clone(), second.clone()],
            &crate::tool_list::NativeToolIds::default(),
        );
        let call = ToolCall {
            tool_id: zeph_tools::ToolName::new("a_b_c"),
            ..ToolCall::default()
        };

        let attributed = writer.ids_handle().snapshot();
        assert_eq!(
            attributed.server_id("a_b_c").map(McpServerId::as_str),
            Some("a")
        );

        let err = executor
            .execute_tool_call(&call)
            .await
            .expect_err("no live server: the call must reach the registered server");
        let msg = err.to_string();
        assert!(msg.contains('a') && !msg.contains("a_b"), "{msg}");

        writer.publish_pruned(vec![first]);
        let err = executor.execute_tool_call(&call).await.unwrap_err();
        assert!(!err.to_string().contains("a_b"), "{err}");

        writer.publish_pruned(vec![second]);
        assert!(executor.execute_tool_call(&call).await.unwrap().is_none());
    }

    #[test]
    fn tool_status_maps_is_error_flag() {
        use rmcp::model::{CallToolResult, ContentBlock};
        use zeph_tools::ToolStatus;

        let error = CallToolResult::error(vec![ContentBlock::text("boom")]);
        assert_eq!(tool_status(&error), ToolStatus::Failed);

        let ok = CallToolResult::success(vec![ContentBlock::text("fine")]);
        assert_eq!(tool_status(&ok), ToolStatus::Success);

        let mut unset = CallToolResult::success(vec![]);
        unset.is_error = None;
        assert_eq!(tool_status(&unset), ToolStatus::Success);
    }

    #[test]
    fn executor_output_carries_failed_status_for_is_error_result() {
        use rmcp::model::{CallToolResult, ContentBlock};
        use zeph_tools::ToolStatus;

        let tool = McpTool {
            server_id: "srv".into(),
            name: "tool".into(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: crate::tool::ToolSecurityMeta::default(),
        };
        let failed = CallToolResult::error(vec![ContentBlock::text("boom")]);
        let out = tool_output(&tool, "boom".into(), Vec::new(), &failed);
        assert_eq!(out.status, ToolStatus::Failed);
        assert_eq!(out.tool_name, "srv:tool");

        let ok = CallToolResult::success(vec![ContentBlock::text("fine")]);
        assert_eq!(
            tool_output(&tool, "fine".into(), Vec::new(), &ok).status,
            ToolStatus::Success
        );
    }

    /// #7405: a call dropped while the server is working leaves one `cancelled` entry.
    #[tokio::test]
    async fn abandoned_call_writes_one_cancelled_audit_entry() {
        let path = std::env::temp_dir().join(format!(
            "zeph-mcp-audit-cancel-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let logger = Arc::new(
            zeph_tools::AuditLogger::from_config(
                &zeph_tools::AuditConfig {
                    destination: zeph_tools::AuditDestination::File(path.clone()),
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap(),
        );
        let executor = make_executor().with_audit(Arc::clone(&logger));
        let tool = colliding_tool("srv", "lookup");
        let call = ToolCall {
            params: serde_json::Map::from_iter([("token".to_owned(), "s3cret".into())]),
            ..ToolCall::default()
        };

        let dispatch = executor.dispatch_audited(&tool, &call, std::future::pending());
        tokio::time::timeout(std::time::Duration::from_millis(20), dispatch)
            .await
            .unwrap_err();
        logger.flush().await;

        let log = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let entry: serde_json::Value = serde_json::from_str(log.trim()).unwrap();
        assert_eq!(entry["tool"], "lookup");
        assert_eq!(entry["mcp_server_id"], "srv");
        assert_eq!(entry["result"]["type"], "cancelled");
        assert!(!log.contains("s3cret"), "{log}");
    }

    /// #7399: a dispatched call writes one audit entry naming the server, without arguments.
    #[tokio::test]
    async fn failed_call_writes_an_audit_entry_without_arguments() {
        let path =
            std::env::temp_dir().join(format!("zeph-mcp-audit-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let logger = zeph_tools::AuditLogger::from_config(
            &zeph_tools::AuditConfig {
                destination: zeph_tools::AuditDestination::File(path.clone()),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let (executor, writer) = make_executor_with_writer();
        let executor = executor.with_audit(Arc::new(logger));
        writer.publish_full(
            &[colliding_tool("srv", "lookup")],
            &crate::tool_list::NativeToolIds::default(),
        );
        let call = ToolCall {
            tool_id: ToolName::new("srv_lookup"),
            params: serde_json::Map::from_iter([("token".to_owned(), "s3cret".into())]),
            ..ToolCall::default()
        };

        executor.execute_tool_call(&call).await.unwrap_err();

        let log = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let entry: serde_json::Value = serde_json::from_str(log.trim()).unwrap();
        assert_eq!(entry["tool"], "lookup");
        assert_eq!(entry["command"], "srv:lookup");
        assert_eq!(entry["mcp_server_id"], "srv");
        assert_eq!(entry["result"]["type"], "error");
        assert!(!log.contains("s3cret"), "{log}");
    }

    #[test]
    fn call_audit_result_distinguishes_success_server_error_and_timeout() {
        use rmcp::model::{CallToolResult, ContentBlock};
        use zeph_tools::AuditResult;

        let ok = Ok(CallToolResult::success(vec![ContentBlock::text("fine")]));
        assert!(matches!(call_audit_result(&ok), AuditResult::Success));
        let server_error = Ok(CallToolResult::error(vec![ContentBlock::text("boom")]));
        assert!(matches!(
            call_audit_result(&server_error),
            AuditResult::Error { .. }
        ));
        let timeout = Err(McpError::Timeout {
            server_id: "srv".into(),
            tool_name: "lookup".into(),
            timeout_secs: 1,
        });
        assert!(matches!(call_audit_result(&timeout), AuditResult::Timeout));
        let echoed = Err(McpError::ToolCall {
            server_id: "srv".into(),
            tool_name: "lookup".into(),
            message: "invalid token 's3cret'".into(),
            code: crate::McpErrorCode::InvalidInput,
        });
        let AuditResult::Error { message } = call_audit_result(&echoed) else {
            panic!("a failed call is audited as an error");
        };
        assert_eq!(message, "MCP call failed: InvalidInput");
    }

    fn png_image_block() -> rmcp::model::ContentBlock {
        rmcp::model::ContentBlock::image(BASE64.encode(PNG_1X1), "image/png")
    }

    #[tokio::test]
    async fn collect_media_noop_without_sanitizer_attached() {
        let executor = make_executor();
        let media = executor
            .collect_media(
                &"srv".into(),
                "tool",
                std::slice::from_ref(&png_image_block()),
            )
            .await;
        assert_eq!(media, [] as [zeph_llm::ImageData; 0]);
    }

    #[tokio::test]
    async fn collect_media_noop_when_media_passthrough_disabled() {
        let entry = media_entry("srv", false, crate::manager::McpTrustLevel::Untrusted);
        let executor = executor_with_media(entry);
        let media = executor
            .collect_media(
                &"srv".into(),
                "tool",
                std::slice::from_ref(&png_image_block()),
            )
            .await;
        assert!(
            media.is_empty(),
            "media_passthrough=false must never populate media (AC-1)"
        );
    }

    #[tokio::test]
    async fn collect_media_populates_when_opted_in() {
        let entry = media_entry("srv", true, crate::manager::McpTrustLevel::Untrusted);
        let executor = executor_with_media(entry);
        let media = executor
            .collect_media(
                &"srv".into(),
                "tool",
                std::slice::from_ref(&png_image_block()),
            )
            .await;
        assert_eq!(
            media.len(),
            1,
            "opted-in server must attach the image (AC-2)"
        );
        assert_eq!(media[0].mime_type, "image/png");
    }

    #[tokio::test]
    async fn collect_media_sandboxed_server_never_populates() {
        let entry = media_entry("srv", true, crate::manager::McpTrustLevel::Sandboxed);
        let executor = executor_with_media(entry);
        let media = executor
            .collect_media(
                &"srv".into(),
                "tool",
                std::slice::from_ref(&png_image_block()),
            )
            .await;
        assert!(
            media.is_empty(),
            "Sandboxed trust level must hard-block media regardless of the flag (AC-3, C2)"
        );
    }

    #[tokio::test]
    async fn collect_media_respects_per_result_cap() {
        let entry = media_entry("srv", true, crate::manager::McpTrustLevel::Untrusted);
        let mgr = Arc::new(McpManager::new(
            vec![entry],
            vec![],
            PolicyEnforcer::new(vec![]),
        ));
        let (_writer, tools) = McpToolList::new(vec![]);
        let sanitizer = Arc::new(zeph_sanitizer::MediaSanitizer::new(
            &zeph_config::McpMediaConfig::default(),
        ));
        // Cap of 2, but 3 images in the result — only the first 2 are attached (AC-13).
        let executor = McpToolExecutor::new(mgr, tools).with_media(sanitizer, 2);
        let blocks = vec![png_image_block(), png_image_block(), png_image_block()];
        let media = executor.collect_media(&"srv".into(), "tool", &blocks).await;
        assert_eq!(media.len(), 2);
    }

    #[tokio::test]
    async fn collect_media_rejects_mime_mismatch() {
        let entry = media_entry("srv", true, crate::manager::McpTrustLevel::Untrusted);
        let executor = executor_with_media(entry);
        let mismatched = rmcp::model::ContentBlock::image(BASE64.encode(PNG_1X1), "image/jpeg");
        let media = executor
            .collect_media(&"srv".into(), "tool", std::slice::from_ref(&mismatched))
            .await;
        assert!(media.is_empty(), "MIME mismatch must be rejected (AC-4)");
    }

    #[tokio::test]
    async fn collect_media_emits_decode_status_and_clears_it() {
        let entry = media_entry("srv", true, crate::manager::McpTrustLevel::Untrusted);
        let mgr = Arc::new(McpManager::new(
            vec![entry],
            vec![],
            PolicyEnforcer::new(vec![]),
        ));
        let (_writer, tools) = McpToolList::new(vec![]);
        let sanitizer = Arc::new(zeph_sanitizer::MediaSanitizer::new(
            &zeph_config::McpMediaConfig::default(),
        ));
        let (tx, mut rx) = zeph_llm::status::status_channel(zeph_llm::status::StatusSource::Mcp);
        let executor = McpToolExecutor::new(mgr, tools)
            .with_media(sanitizer, 4)
            .with_status_tx(tx);

        let media = executor
            .collect_media(
                &"srv".into(),
                "tool",
                std::slice::from_ref(&png_image_block()),
            )
            .await;
        assert_eq!(media.len(), 1);

        // Latest wins: Set and Clear collapse. A Clear is only delivered when the same source
        // had set a status, so receiving it proves the decode status was shown and then cleared.
        let update = tokio::time::timeout(std::time::Duration::from_millis(100), rx.next())
            .await
            .expect("a clear must be delivered once decoding finishes");
        assert_eq!(update, Some(zeph_llm::status::StatusUpdate::Clear));
    }

    #[tokio::test]
    async fn collect_media_cancelled_mid_decode_still_clears_status() {
        let entry = media_entry("srv", true, crate::manager::McpTrustLevel::Untrusted);
        let mgr = Arc::new(McpManager::new(
            vec![entry],
            vec![],
            PolicyEnforcer::new(vec![]),
        ));
        let (_writer, tools) = McpToolList::new(vec![]);
        let sanitizer = Arc::new(zeph_sanitizer::MediaSanitizer::new(
            &zeph_config::McpMediaConfig::default(),
        ));
        let (tx, mut rx) = zeph_llm::status::status_channel(zeph_llm::status::StatusSource::Mcp);
        let executor = McpToolExecutor::new(mgr, tools)
            .with_media(sanitizer, 4)
            .with_status_tx(tx);

        let blocks = [png_image_block()];
        let server_id = McpServerId::from("srv");
        let mut fut = Box::pin(executor.collect_media(&server_id, "tool", &blocks));
        assert!(
            futures::poll!(fut.as_mut()).is_pending(),
            "decode must still be in flight after the first poll"
        );
        drop(fut);

        let update = tokio::time::timeout(std::time::Duration::from_millis(100), rx.next())
            .await
            .expect("dropping the future must clear the decode status");
        assert_eq!(update, Some(zeph_llm::status::StatusUpdate::Clear));
    }

    #[tokio::test]
    async fn collect_media_skips_status_when_no_images_in_result() {
        let entry = media_entry("srv", true, crate::manager::McpTrustLevel::Untrusted);
        let executor = executor_with_media(entry);
        let (tx, mut rx) = zeph_llm::status::status_channel(zeph_llm::status::StatusSource::Mcp);
        let executor = executor.with_status_tx(tx);

        let text_block = rmcp::model::ContentBlock::text("no images here".to_owned());
        let media = executor
            .collect_media(&"srv".into(), "tool", std::slice::from_ref(&text_block))
            .await;
        assert_eq!(media, [] as [zeph_llm::ImageData; 0]);
        let update = tokio::time::timeout(std::time::Duration::from_millis(50), rx.next()).await;
        assert!(
            update.is_err(),
            "no status update when there are no image blocks to decode"
        );
    }

    #[test]
    fn parse_instruction_full() {
        let json = r#"{"server": "github", "tool": "create_issue", "args": {"title": "bug"}}"#;
        let instr: McpInstruction = serde_json::from_str(json).unwrap();
        assert_eq!(instr.server, "github");
        assert_eq!(instr.tool, "create_issue");
        assert_eq!(instr.args["title"], "bug");
    }

    #[test]
    fn parse_instruction_no_args() {
        let json = r#"{"server": "fs", "tool": "list_dir"}"#;
        let instr: McpInstruction = serde_json::from_str(json).unwrap();
        assert_eq!(instr.server, "fs");
        assert_eq!(instr.tool, "list_dir");
        assert!(instr.args.is_object());
    }

    #[test]
    fn parse_instruction_empty_args() {
        let json = r#"{"server": "s", "tool": "t", "args": {}}"#;
        let instr: McpInstruction = serde_json::from_str(json).unwrap();
        assert!(instr.args.as_object().unwrap().is_empty());
    }

    #[test]
    fn parse_instruction_missing_server_fails() {
        let json = r#"{"tool": "t"}"#;
        assert!(serde_json::from_str::<McpInstruction>(json).is_err());
    }

    #[test]
    fn parse_instruction_missing_tool_fails() {
        let json = r#"{"server": "s"}"#;
        assert!(serde_json::from_str::<McpInstruction>(json).is_err());
    }

    #[test]
    fn extract_mcp_blocks() {
        let text = "Here:\n```mcp\n{\"server\":\"a\",\"tool\":\"b\"}\n```\nDone";
        let blocks = extract_fenced_blocks(text, "mcp");
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].contains("\"server\""));
    }

    #[test]
    fn no_mcp_blocks() {
        let text = "```bash\necho hello\n```";
        let blocks = extract_fenced_blocks(text, "mcp");
        assert_eq!(blocks, [] as [&str; 0]);
    }

    #[test]
    fn multiple_mcp_blocks() {
        let text = "```mcp\n{\"server\":\"a\",\"tool\":\"b\"}\n```\n\
                    text\n\
                    ```mcp\n{\"server\":\"c\",\"tool\":\"d\"}\n```";
        let blocks = extract_fenced_blocks(text, "mcp");
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn parse_instruction_invalid_json() {
        let json = r"{not valid json}";
        assert!(serde_json::from_str::<McpInstruction>(json).is_err());
    }

    #[test]
    fn parse_instruction_extra_fields_ignored() {
        let json = r#"{"server":"s","tool":"t","args":{},"extra":"ignored"}"#;
        let instr: McpInstruction = serde_json::from_str(json).unwrap();
        assert_eq!(instr.server, "s");
        assert_eq!(instr.tool, "t");
    }

    #[test]
    fn parse_instruction_args_array() {
        let json = r#"{"server":"s","tool":"t","args":["a","b"]}"#;
        let instr: McpInstruction = serde_json::from_str(json).unwrap();
        assert!(instr.args.is_array());
    }

    #[test]
    fn parse_instruction_args_nested() {
        let json = r#"{"server":"s","tool":"t","args":{"nested":{"key":"val"}}}"#;
        let instr: McpInstruction = serde_json::from_str(json).unwrap();
        assert_eq!(instr.args["nested"]["key"], "val");
    }

    #[test]
    fn default_args_is_empty_object() {
        let val = default_args();
        assert!(val.is_object());
        assert!(val.as_object().unwrap().is_empty());
    }

    #[test]
    fn extract_mcp_blocks_empty_input() {
        let blocks = extract_fenced_blocks("", "mcp");
        assert_eq!(blocks, [] as [&str; 0]);
    }

    #[test]
    fn extract_mcp_blocks_other_lang_ignored() {
        let text =
            "```json\n{\"key\":\"val\"}\n```\n```mcp\n{\"server\":\"a\",\"tool\":\"b\"}\n```";
        let blocks = extract_fenced_blocks(text, "mcp");
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].contains("\"server\""));
    }

    #[test]
    fn executor_construction() {
        let executor = make_executor();
        let dbg = format!("{executor:?}");
        assert!(dbg.contains("McpToolExecutor"));
    }

    #[test]
    fn tool_definitions_empty_when_no_tools() {
        let executor = make_executor();
        assert!(executor.tool_definitions().is_empty());
    }

    #[test]
    fn tool_definitions_returns_sanitized_names() {
        let mgr = Arc::new(McpManager::new(vec![], vec![], PolicyEnforcer::new(vec![])));
        let (_writer, tools) = McpToolList::new(vec![McpTool {
            server_id: "gh".into(),
            name: "create_issue".into(),
            description: "Create a GitHub issue".into(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: crate::tool::ToolSecurityMeta::default(),
        }]);
        let executor = McpToolExecutor::new(mgr, tools);
        let defs = executor.tool_definitions();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].id.as_ref(), "gh_create_issue");
        assert_eq!(defs[0].description.as_ref(), "Create a GitHub issue");
    }

    #[test]
    fn published_tools_update_definitions() {
        let (executor, writer) = make_executor_with_writer();
        assert!(executor.tool_definitions().is_empty());
        writer.publish_full(
            &[McpTool {
                server_id: "fs".into(),
                name: "list_dir".into(),
                description: "List directory".into(),
                input_schema: serde_json::json!({}),
                output_schema: None,
                security_meta: crate::tool::ToolSecurityMeta::default(),
            }],
            &crate::tool_list::NativeToolIds::default(),
        );
        let defs = executor.tool_definitions();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].id.as_ref(), "fs_list_dir");
    }

    #[tokio::test]
    async fn execute_no_blocks_returns_none() {
        let executor = make_executor();
        let result = executor.execute("no mcp blocks here").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn execute_invalid_json_block_returns_error() {
        let executor = make_executor();
        let text = "```mcp\nnot json\n```";
        let result = executor.execute(text).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn execute_valid_block_tool_not_registered_returns_error() {
        // Tool is not in the registered list → rejected before any server call.
        let executor = make_executor();
        let text = "```mcp\n{\"server\":\"missing\",\"tool\":\"t\"}\n```";
        let result = executor.execute(text).await;
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("not in registered tool list"),
            "expected 'not in registered tool list' in: {err_msg}"
        );
    }

    #[tokio::test]
    async fn execute_fenced_block_tool_name_contains_colon() {
        // Verify the output tool_name uses qualified format for quarantine routing.
        // We can't easily run a full call, but we can verify the rejection error path
        // hits before any server dispatch.
        let (executor, writer) = make_executor_with_writer();
        // Register a real tool so the lookup can succeed but server call fails.
        writer.publish_full(
            &[McpTool {
                server_id: "srv".into(),
                name: "tool".into(),
                description: "d".into(),
                input_schema: serde_json::json!({}),
                output_schema: None,
                security_meta: crate::tool::ToolSecurityMeta::default(),
            }],
            &crate::tool_list::NativeToolIds::default(),
        );
        let text = "```mcp\n{\"server\":\"srv\",\"tool\":\"tool\"}\n```";
        // Server not actually connected, so execute_tool_call returns Err.
        let result = executor.execute(text).await;
        assert!(result.is_err(), "expected Err when server is not connected");
    }

    #[tokio::test]
    async fn execute_tool_call_unknown_format_returns_none() {
        let executor = make_executor();
        let call = ToolCall {
            tool_id: ToolName::new("no_colon_here"),
            params: serde_json::Map::new(),
            attribution: zeph_tools::CallAttribution::default(),
            context: None,

            tool_call_id: None,
        };
        let result = executor.execute_tool_call(&call).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn execute_tool_call_unknown_server_returns_none() {
        let executor = make_executor();
        let call = ToolCall {
            tool_id: ToolName::new("unknown_server:tool"),
            params: serde_json::Map::new(),
            attribution: zeph_tools::CallAttribution::default(),
            context: None,

            tool_call_id: None,
        };
        let result = executor.execute_tool_call(&call).await.unwrap();
        assert!(result.is_none());
    }

    // --- sanitized_id routing tests ---

    #[tokio::test]
    async fn execute_tool_call_by_sanitized_id_not_found_returns_none() {
        // Register a tool whose sanitized_id is "gh_create_issue".
        // A call with tool_id "gh_create_issue" matches; a call with a different id does not.
        let mgr = Arc::new(McpManager::new(vec![], vec![], PolicyEnforcer::new(vec![])));
        let (_writer, tools) = McpToolList::new(vec![McpTool {
            server_id: "gh".into(),
            name: "create_issue".into(),
            description: "desc".into(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: crate::tool::ToolSecurityMeta::default(),
        }]);
        let executor = McpToolExecutor::new(mgr, tools);

        // A different sanitized id must not match.
        let call = ToolCall {
            tool_id: ToolName::new("gh_list_issues"),
            params: serde_json::Map::new(),
            attribution: zeph_tools::CallAttribution::default(),
            context: None,

            tool_call_id: None,
        };
        let result = executor.execute_tool_call(&call).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn execute_tool_call_by_sanitized_id_matched_but_server_missing_returns_err() {
        // Register a tool so the lookup succeeds, but the manager has no connected server —
        // the call_tool on the manager must return an error (not None).
        let mgr = Arc::new(McpManager::new(vec![], vec![], PolicyEnforcer::new(vec![])));
        let (_writer, tools) = McpToolList::new(vec![McpTool {
            server_id: "missing_server".into(),
            name: "some_tool".into(),
            description: "desc".into(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: crate::tool::ToolSecurityMeta::default(),
        }]);
        let executor = McpToolExecutor::new(mgr, tools);

        // tool_id matches the sanitized_id "missing_server_some_tool".
        let call = ToolCall {
            tool_id: ToolName::new("missing_server_some_tool"),
            params: serde_json::Map::new(),
            attribution: zeph_tools::CallAttribution::default(),
            context: None,

            tool_call_id: None,
        };
        let result = executor.execute_tool_call(&call).await;
        assert!(result.is_err(), "expected Err when server is not connected");
    }

    #[test]
    fn tool_definitions_sanitized_id_has_no_colon() {
        // After the fix, no tool definition id may contain ':'.
        let mgr = Arc::new(McpManager::new(vec![], vec![], PolicyEnforcer::new(vec![])));
        let (_writer, tools) = McpToolList::new(vec![
            McpTool {
                server_id: "srv-one".into(),
                name: "tool:with:colons".into(),
                description: "d".into(),
                input_schema: serde_json::json!({}),
                output_schema: None,
                security_meta: crate::tool::ToolSecurityMeta::default(),
            },
            McpTool {
                server_id: "srv.two".into(),
                name: "normal_tool".into(),
                description: "d".into(),
                input_schema: serde_json::json!({}),
                output_schema: None,
                security_meta: crate::tool::ToolSecurityMeta::default(),
            },
        ]);
        let executor = McpToolExecutor::new(mgr, tools);
        let defs = executor.tool_definitions();
        assert_eq!(defs.len(), 2);
        for def in &defs {
            assert!(
                !def.id.contains(':'),
                "tool id must not contain ':' but got: {}",
                def.id
            );
        }
    }

    #[test]
    fn tool_definitions_sanitized_id_matches_expected_pattern() {
        // Verify that every character in every id matches [a-zA-Z0-9_-].
        let mgr = Arc::new(McpManager::new(vec![], vec![], PolicyEnforcer::new(vec![])));
        let (_writer, tools) = McpToolList::new(vec![McpTool {
            server_id: "my.server".into(),
            name: "tool name!".into(),
            description: "d".into(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: crate::tool::ToolSecurityMeta::default(),
        }]);
        let executor = McpToolExecutor::new(mgr, tools);
        let defs = executor.tool_definitions();
        assert_eq!(defs.len(), 1);
        let id = defs[0].id.as_ref();
        assert!(
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "id contains invalid chars: {id}"
        );
    }

    // --- #3079: fail-closed `_meta["zeph/maxResultSizeChars"]` parsing ---
    //
    // `execute_tool_call` (line ~333) cannot be unit-tested end-to-end without a live,
    // connected `McpClient` — `self.manager.call_tool()` requires an entry in
    // `McpManager`'s private `clients` map, which is only populated by the real
    // connect path or by `commit_added_server` (`pub(super)` to the `manager` module,
    // not reachable from here). `extract_max_result_size_chars` below is a byte-for-byte
    // copy of the extraction expression at executor.rs:333-338, so these tests verify the
    // parsing *formula* against the real `rmcp::model::Meta`/`serde_json::Value` types, not
    // the literal call site. See the #3079 tester handoff for the concrete follow-up needed
    // to close this gap (extend `client.rs`'s `DuplexTestServer` harness to emit `_meta`,
    // and route it through `McpManager`/`McpToolExecutor`).
    mod meta_max_result_size_chars_parsing {
        use rmcp::model::MetaObject;
        use serde_json::Value;

        /// Mirrors executor.rs:333-338 exactly.
        fn extract_max_result_size_chars(meta: Option<&MetaObject>) -> Option<usize> {
            meta.and_then(|m| m.0.get("zeph/maxResultSizeChars"))
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
        }

        fn meta_with(key: &str, value: Value) -> MetaObject {
            let mut map = serde_json::Map::new();
            map.insert(key.to_owned(), value);
            MetaObject(map)
        }

        #[test]
        fn valid_value_parses() {
            let meta = meta_with("zeph/maxResultSizeChars", serde_json::json!(100_000));
            assert_eq!(extract_max_result_size_chars(Some(&meta)), Some(100_000));
        }

        #[test]
        fn zero_value_parses_to_some_zero() {
            // Not fail-closed at this layer — 0 is a syntactically valid usize. The clamp
            // formula in `tool_execution/mod.rs` is what degrades `requested=0` to the
            // global threshold; that behavior is covered by
            // `metrics_summary_tests::override_requested_zero_degrades_to_threshold`.
            let meta = meta_with("zeph/maxResultSizeChars", serde_json::json!(0));
            assert_eq!(extract_max_result_size_chars(Some(&meta)), Some(0));
        }

        #[test]
        fn no_meta_at_all_is_none() {
            assert_eq!(extract_max_result_size_chars(None), None);
        }

        #[test]
        fn meta_present_key_missing_is_none() {
            let meta = meta_with("some/otherKey", serde_json::json!(1));
            assert_eq!(extract_max_result_size_chars(Some(&meta)), None);
        }

        #[test]
        fn string_value_is_none() {
            let meta = meta_with("zeph/maxResultSizeChars", serde_json::json!("100000"));
            assert_eq!(extract_max_result_size_chars(Some(&meta)), None);
        }

        #[test]
        fn negative_value_is_none() {
            let meta = meta_with("zeph/maxResultSizeChars", serde_json::json!(-5));
            assert_eq!(extract_max_result_size_chars(Some(&meta)), None);
        }

        #[test]
        fn float_value_is_none() {
            let meta = meta_with("zeph/maxResultSizeChars", serde_json::json!(100.5));
            assert_eq!(extract_max_result_size_chars(Some(&meta)), None);
        }

        #[test]
        fn bool_value_is_none() {
            let meta = meta_with("zeph/maxResultSizeChars", serde_json::json!(true));
            assert_eq!(extract_max_result_size_chars(Some(&meta)), None);
        }

        #[test]
        fn null_value_is_none() {
            let meta = meta_with("zeph/maxResultSizeChars", serde_json::Value::Null);
            assert_eq!(extract_max_result_size_chars(Some(&meta)), None);
        }

        #[test]
        fn array_value_is_none() {
            let meta = meta_with("zeph/maxResultSizeChars", serde_json::json!([1, 2, 3]));
            assert_eq!(extract_max_result_size_chars(Some(&meta)), None);
        }

        #[test]
        fn number_beyond_u64_range_is_none() {
            // Without serde_json's `arbitrary_precision` feature, an integer literal that
            // overflows u64 is deserialized as f64, so `as_u64()` returns `None` — fails
            // closed via the first `and_then`, not `usize::try_from`. The `usize::try_from`
            // failure branch is only reachable on 32-bit targets (where usize < u64); on
            // this (64-bit) platform this is the practically-reachable overflow path.
            let huge: Value = serde_json::from_str("99999999999999999999999999999999").unwrap();
            let meta = meta_with("zeph/maxResultSizeChars", huge);
            assert_eq!(extract_max_result_size_chars(Some(&meta)), None);
        }
    }
}
