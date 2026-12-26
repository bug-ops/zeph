// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! `vault set --stdin` must not read a secret that the terminal would show (#7518).
//! The terminal is a pty made by `script`.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::process::{Command, Stdio};

const SCRIPT: &str = r#"
"$ZEPH" --vault-key "$PWD/key" --vault-path "$PWD/vault" vault set K --stdin </dev/tty
echo $? > status
"#;

#[test]
fn vault_set_stdin_refuses_a_terminal() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("run.sh"), SCRIPT).unwrap();
    let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path");
    let mut command = Command::new("script");
    if cfg!(target_os = "macos") {
        command.args(["-q", "/dev/null", "sh", "run.sh"]);
    } else {
        command.args(["-qec", "sh run.sh", "/dev/null"]);
    }
    let output = command
        .current_dir(dir.path())
        .env("ZEPH", bin)
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_DATA_HOME", dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let screen = String::from_utf8_lossy(&output.stdout);

    assert!(screen.contains("stdin is a terminal"), "{screen}");
    let status = std::fs::read_to_string(dir.path().join("status")).unwrap();
    assert_ne!(status.trim(), "0", "{screen}");
}
