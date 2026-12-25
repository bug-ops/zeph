// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7497: quoted and nested `dd of=` operands.
#![cfg(not(target_os = "windows"))]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use zeph_tools::{ShellConfig, ShellExecutor, ToolExecutor};

async fn run_and_check(template: &str) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let output = root.join("my out.txt");
    std::fs::write(&output, b"original").unwrap();
    let executor = ShellExecutor::new(&ShellConfig {
        transactional: true,
        auto_rollback: true,
        allowed_paths: vec![root.to_string_lossy().into_owned()],
        allowed_commands: vec!["dd if=".into()],
        ..ShellConfig::default()
    });
    let command = format!(
        "```bash\n{}\n```",
        template.replace("OUT", &output.display().to_string())
    );
    let _ = executor.execute(&command).await;
    assert_eq!(std::fs::read(&output).unwrap(), b"original", "{template}");
}

#[tokio::test]
async fn failed_dd_restores_a_quoted_output_path() {
    run_and_check("dd if=/dev/null of=\"OUT\"; exit 2").await;
    run_and_check("sh -c 'dd if=/dev/null of=\"OUT\"; exit 2'").await;
}
