// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7500: a call refused by the trust gate leaves one audit entry.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use std::collections::HashMap;
use std::future::ready;
use std::sync::Arc;

use zeph_tools::executor::CallAttribution;
use zeph_tools::{
    AuditConfig, AuditLogger, AutonomyLevel, CheckpointActionResult, CheckpointListResult,
    PermissionAction, PermissionPolicy, PermissionRule, SkillTrustLevel, ToolCall, ToolError,
    ToolExecutor, ToolName, ToolOutput, TrustGateExecutor,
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

fn bash(command: &str) -> ToolCall {
    let mut params = serde_json::Map::new();
    params.insert("command".into(), command.into());
    ToolCall {
        tool_id: ToolName::new("bash"),
        params,
        context: None,
        tool_call_id: None,
        attribution: CallAttribution::for_caller("tester"),
    }
}

fn rules(action: PermissionAction) -> PermissionPolicy {
    PermissionPolicy::new(HashMap::from([(
        "bash".to_owned(),
        vec![PermissionRule {
            pattern: "*denyme*".to_owned(),
            action,
        }],
    )]))
    .with_autonomy(AutonomyLevel::Supervised)
}

async fn gate(
    policy: PermissionPolicy,
    dir: &tempfile::TempDir,
) -> (TrustGateExecutor<Inner>, std::path::PathBuf) {
    let path = dir.path().join("audit.jsonl");
    let config: AuditConfig = serde_json::from_value(serde_json::json!({
        "destination": path.to_str().unwrap(),
    }))
    .unwrap();
    let logger = Arc::new(AuditLogger::from_config(&config, false).await.unwrap());
    (
        TrustGateExecutor::new(Inner, policy).with_audit(logger),
        path,
    )
}

fn entries(path: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[expect(
    clippy::indexing_slicing,
    reason = "test helper: a missing entry or key must fail the test"
)]
fn assert_one_blocked_entry(path: &std::path::Path) {
    let entries = entries(path);
    assert_eq!(entries.len(), 1, "exactly one entry: {entries:?}");
    let entry = &entries[0];
    assert_eq!(entry["tool"], "bash");
    assert_eq!(entry["result"]["type"], "blocked");
    assert_eq!(entry["error_category"], "pre_execution_block");
    assert_eq!(entry["error_domain"], "security");
    assert_eq!(entry["caller_id"], "tester");
}

#[tokio::test]
async fn permission_deny_writes_one_blocked_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (gate, path) = gate(rules(PermissionAction::Deny), &dir).await;
    let result = gate.execute_tool_call(&bash("echo denyme")).await;
    assert!(matches!(result, Err(ToolError::Blocked { .. })));
    assert_one_blocked_entry(&path);
}

#[tokio::test]
async fn blocked_trust_writes_one_entry_on_both_paths() {
    for confirmed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (gate, path) = gate(PermissionPolicy::new(HashMap::new()), &dir).await;
        gate.set_effective_trust(SkillTrustLevel::Blocked);
        let call = bash("echo hi");
        let result = if confirmed {
            gate.execute_tool_call_confirmed(&call).await
        } else {
            gate.execute_tool_call(&call).await
        };
        assert!(matches!(result, Err(ToolError::Blocked { .. })));
        assert_one_blocked_entry(&path);
    }
}

#[tokio::test]
async fn quarantine_refusal_writes_one_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (gate, path) = gate(PermissionPolicy::new(HashMap::new()), &dir).await;
    gate.set_effective_trust(SkillTrustLevel::Quarantined);
    let result = gate.execute_tool_call(&bash("echo hi")).await;
    assert!(matches!(result, Err(ToolError::Blocked { .. })));
    assert_one_blocked_entry(&path);
}

#[tokio::test]
async fn confirmation_request_and_allowed_calls_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (gate, path) = gate(rules(PermissionAction::Ask), &dir).await;
    let asked = bash("echo denyme");
    assert!(matches!(
        gate.execute_tool_call(&asked).await,
        Err(ToolError::ConfirmationRequired { .. })
    ));
    assert!(gate.requires_confirmation(&asked));
    gate.execute_tool_call_confirmed(&asked).await.unwrap();
    assert_eq!(entries(&path), Vec::<serde_json::Value>::new());
}

#[tokio::test]
async fn requires_confirmation_of_a_denied_call_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (gate, path) = gate(rules(PermissionAction::Deny), &dir).await;
    let _ = gate.requires_confirmation(&bash("echo denyme"));
    assert_eq!(entries(&path), Vec::<serde_json::Value>::new());
}
