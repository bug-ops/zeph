// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7500: MCP quarantine rows and permission deny of each repeated call.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use std::collections::HashMap;
use std::future::ready;
use std::sync::Arc;

use zeph_tools::executor::CallAttribution;
use zeph_tools::{
    AuditConfig, AuditLogger, CheckpointActionResult, CheckpointListResult, McpToolIds,
    McpToolIdsHandle, PermissionPolicy, SkillTrustLevel, ToolCall, ToolError, ToolExecutor,
    ToolName, ToolOutput, TrustGateExecutor,
};

struct Inner;

impl ToolExecutor for Inner {
    fn execute(
        &self,
        _: &str,
    ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        ready(Ok(None))
    }

    fn execute_tool_call(
        &self,
        _: &ToolCall,
    ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        ready(Ok(None))
    }

    fn execute_tool_call_confirmed(
        &self,
        _: &ToolCall,
    ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        ready(Ok(None))
    }

    fn requires_confirmation(&self, _: &ToolCall) -> bool {
        false
    }

    fn is_tool_speculatable(&self, _: &str) -> bool {
        false
    }

    fn checkpoint_undo(&self, _: usize) -> CheckpointActionResult {
        CheckpointActionResult::unsupported()
    }

    fn checkpoint_redo(&self) -> CheckpointActionResult {
        CheckpointActionResult::unsupported()
    }

    fn checkpoint_list(&self) -> CheckpointListResult {
        CheckpointListResult::default()
    }
}

#[tokio::test]
async fn quarantined_mcp_call_is_audited_with_its_server_on_both_paths() {
    let (writer, handle) = McpToolIdsHandle::with_writer();
    let mut ids = McpToolIds::default();
    ids.insert("github_create_issue".into(), "github".into());
    writer.publish(ids);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit.jsonl");
    let config: AuditConfig = serde_json::from_value(serde_json::json!({
        "destination": path.to_str().unwrap(),
    }))
    .unwrap();
    let logger = Arc::new(AuditLogger::from_config(&config, false).await.unwrap());
    let gate = TrustGateExecutor::new(Inner, PermissionPolicy::new(HashMap::new()))
        .with_mcp_tool_ids(handle)
        .with_audit(logger);
    gate.set_effective_trust(SkillTrustLevel::Quarantined);

    let call = ToolCall {
        tool_id: ToolName::new("github_create_issue"),
        params: serde_json::Map::new(),
        context: None,
        tool_call_id: None,
        attribution: CallAttribution::for_caller("tester"),
    };
    assert!(matches!(
        gate.execute_tool_call(&call).await,
        Err(ToolError::Blocked { .. })
    ));
    assert!(matches!(
        gate.execute_tool_call_confirmed(&call).await,
        Err(ToolError::Blocked { .. })
    ));

    let text = std::fs::read_to_string(&path).unwrap();
    let rows: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row["result"]["type"], "blocked");
        assert_eq!(row["mcp_server_id"], "github");
    }
}
