// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7497: `dd of=` is a write that transactional rollback covers.
#![cfg(not(target_os = "windows"))]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use zeph_tools::{ShellConfig, ShellExecutor, ToolExecutor};

fn executor(root: &std::path::Path) -> ShellExecutor {
    ShellExecutor::new(&ShellConfig {
        transactional: true,
        auto_rollback: true,
        allowed_paths: vec![root.to_string_lossy().into_owned()],
        allowed_commands: vec!["dd if=".into()],
        ..ShellConfig::default()
    })
}

#[tokio::test]
async fn failed_dd_restores_the_output_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let output = root.join("out.txt");
    std::fs::write(&output, b"original").unwrap();

    let command = format!(
        "```bash\ndd if=/dev/null of={}; exit 2\n```",
        output.display()
    );
    let result = executor(&root).execute(&command).await;

    assert!(result.is_ok(), "the command must run: {result:?}");
    assert_eq!(std::fs::read(&output).unwrap(), b"original");
}

/// Capturing the input operand would exceed the snapshot limit and abort the command.
#[tokio::test]
async fn failed_dd_does_not_snapshot_the_input_operand() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let input = root.join("in.bin");
    let output = root.join("out.txt");
    std::fs::write(&input, vec![0_u8; 4096]).unwrap();
    std::fs::write(&output, b"original").unwrap();
    let executor = ShellExecutor::new(&ShellConfig {
        transactional: true,
        auto_rollback: true,
        snapshot_required: true,
        max_snapshot_bytes: 1024,
        allowed_paths: vec![root.to_string_lossy().into_owned()],
        allowed_commands: vec!["dd if=".into()],
        ..ShellConfig::default()
    });

    let command = format!(
        "```bash\ndd if={} of={}; exit 2\n```",
        input.display(),
        output.display()
    );
    let result = executor.execute(&command).await;

    assert!(result.is_ok(), "the command must run: {result:?}");
    assert_eq!(std::fs::read(&output).unwrap(), b"original");
}
