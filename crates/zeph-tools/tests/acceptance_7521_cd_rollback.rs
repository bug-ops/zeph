// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7521: transactional rollback follows a `cd` inside the command.
#![cfg(unix)]

use std::path::{Path, PathBuf};

use zeph_tools::executor::{ToolCall, ToolError, ToolExecutor};
use zeph_tools::{ExecutionContext, ShellConfig, ShellExecutor, ToolName};

#[expect(clippy::unwrap_used, reason = "a failed fixture step fails the test")]
fn root_with_sub_file() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    let file = root.join("sub/f");
    std::fs::write(&file, b"original").unwrap();
    (dir, root, file)
}

fn config(root: &Path) -> ShellConfig {
    ShellConfig {
        transactional: true,
        auto_rollback: true,
        allowed_paths: vec![root.to_string_lossy().into_owned()],
        allowed_commands: vec!["dd if=".into()],
        confirm_patterns: Vec::new(),
        ..ShellConfig::default()
    }
}

#[expect(clippy::expect_used, reason = "a failed fixture step fails the test")]
async fn run(config: ShellConfig, root: &Path, command: &str) -> Result<String, ToolError> {
    let call = ToolCall {
        tool_id: ToolName::new("bash"),
        params: [("command".to_owned(), serde_json::json!(command))]
            .into_iter()
            .collect(),
        context: Some(ExecutionContext::new().with_cwd(root)),
        ..Default::default()
    };
    ShellExecutor::new(&config)
        .execute_tool_call(&call)
        .await
        .map(|output| output.expect("bash output").summary)
}

/// A failing command restores `sub/f`.
#[expect(clippy::unwrap_used, reason = "a failed fixture step fails the test")]
async fn assert_restored(command: &str) {
    let (_dir, root, file) = root_with_sub_file();
    let summary = run(config(&root), &root, command).await.unwrap();
    assert_eq!(
        std::fs::read(&file).ok().as_deref(),
        Some(b"original".as_slice()),
        "{command:?} must be rolled back: {summary}"
    );
}

#[tokio::test]
async fn cd_then_dd_is_restored() {
    assert_restored("cd sub && dd if=/dev/null of=f; exit 2").await;
}

#[tokio::test]
async fn cd_then_rm_is_restored() {
    assert_restored("cd sub && rm f; exit 2").await;
}

#[tokio::test]
async fn cd_then_redirection_is_restored() {
    assert_restored("cd sub && echo x > f; exit 2").await;
}

#[tokio::test]
async fn cd_followed_by_semicolon_is_restored() {
    assert_restored("cd sub; rm f; exit 2").await;
}

#[tokio::test]
async fn transaction_scope_matches_the_path_after_cd() {
    let (_dir, root, file) = root_with_sub_file();
    let config = ShellConfig {
        transaction_scope: vec!["sub/**".into()],
        ..config(&root)
    };
    run(config, &root, "cd sub && rm f; exit 2").await.unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"original");
}

#[tokio::test]
async fn unknown_directory_is_reported_as_not_covered() {
    let (_dir, root, _) = root_with_sub_file();
    let summary = run(config(&root), &root, "X=sub; cd \"$X\" && rm f; exit 2")
        .await
        .unwrap();
    assert!(summary.contains("not covered by rollback"), "{summary}");
}

#[tokio::test]
async fn unknown_directory_is_refused_when_a_snapshot_is_required() {
    let (_dir, root, file) = root_with_sub_file();
    let config = ShellConfig {
        snapshot_required: true,
        ..config(&root)
    };
    let result = run(config, &root, "X=sub; cd \"$X\" && rm f").await;
    assert!(
        matches!(result, Err(ToolError::SnapshotFailed { .. })),
        "{result:?}"
    );
    assert!(file.exists(), "a refused command must not run");
}
