// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance test for #6879: the `zeph bench skill-state` harness exists.
#![cfg(feature = "bench")]

use std::process::Command;

#[test]
fn bench_skill_state_is_a_subcommand() {
    let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path");
    let output = Command::new(bin)
        .args(["bench", "skill-state", "--help"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
