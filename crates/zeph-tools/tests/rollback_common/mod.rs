// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

#![expect(clippy::expect_used, reason = "a failed fixture step fails the test")]

//! Runs one shell command in a fresh directory under transactional rollback.

use std::path::Path;

use zeph_tools::executor::{ToolCall, ToolError, ToolExecutor};
use zeph_tools::{ExecutionContext, ShellConfig, ShellExecutor, ToolName};

const NOT_COVERED: &str = "not covered by rollback";

async fn run(snapshot_required: bool, command: &str) -> (Result<String, ToolError>, Vec<u8>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical");
    std::fs::write(root.join("f"), b"original").expect("fixture");
    let config = ShellConfig {
        transactional: true,
        auto_rollback: true,
        snapshot_required,
        allowed_paths: vec![root.to_string_lossy().into_owned()],
        confirm_patterns: Vec::new(),
        ..ShellConfig::default()
    };
    let call = ToolCall {
        tool_id: ToolName::new("bash"),
        params: [("command".to_owned(), serde_json::json!(command))]
            .into_iter()
            .collect(),
        context: Some(ExecutionContext::new().with_cwd(&root)),
        ..Default::default()
    };
    let result = ShellExecutor::new(&config)
        .execute_tool_call(&call)
        .await
        .map(|output| output.expect("bash output").summary);
    (result, content(&root))
}

fn content(root: &Path) -> Vec<u8> {
    std::fs::read(root.join("f")).unwrap_or_default()
}

/// With a required snapshot the command does not run at all.
pub async fn assert_refused(command: &str) {
    let (result, file) = run(true, command).await;
    assert!(
        matches!(result, Err(ToolError::SnapshotFailed { .. })),
        "{command:?} must be refused: {result:?}"
    );
    assert_eq!(file, b"original", "{command:?} must not run");
}

/// Without that requirement the output says what rollback leaves out.
pub async fn assert_covered(command: &str) {
    let (result, _) = run(false, command).await;
    let shown = shown(result);
    assert!(shown.contains(NOT_COVERED), "{command:?}: {shown}");
}

/// The command is neither refused nor reported; it may still fail on its own.
pub async fn assert_silent(command: &str) {
    let (result, _) = run(true, command).await;
    assert!(
        !matches!(result, Err(ToolError::SnapshotFailed { .. })),
        "{command:?} must run: {result:?}"
    );
    let shown = shown(result);
    assert!(!shown.contains(NOT_COVERED), "{command:?}: {shown}");
}

fn shown(result: Result<String, ToolError>) -> String {
    result.unwrap_or_else(|e| format!("{e:?}"))
}

/// The file survives a failing command.
pub async fn assert_restored_or_refused(command: &str) {
    let (result, file) = run(true, command).await;
    assert_eq!(file, b"original", "{command:?}: {result:?}");
}
