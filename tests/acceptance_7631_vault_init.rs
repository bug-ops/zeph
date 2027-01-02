// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7631: `vault init` on a classical vault names the migration and never
//! advises overwriting it.

use std::path::Path;
use std::process::{Command, Output};

fn vault_init(dir: &Path) -> Output {
    let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path");
    Command::new(bin)
        .arg("--vault-key")
        .arg(dir.join("vault-key.txt"))
        .arg("--vault-path")
        .arg(dir.join("secrets.age"))
        .args(["vault", "init"])
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("XDG_DATA_HOME", dir)
        .output()
        .expect("run zeph")
}

#[test]
fn vault_init_on_a_classical_vault_names_migrate_pq_without_force() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Built at run time so that no key-shaped literal is committed.
    let classical = format!("{}-1{}\n", "AGE-SECRET-KEY", "Q".repeat(58));
    std::fs::write(dir.path().join("vault-key.txt"), &classical).expect("key");
    std::fs::write(dir.path().join("secrets.age"), b"classical vault").expect("vault");

    let output = vault_init(dir.path());
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(!output.status.success(), "{shown}");
    assert!(shown.contains("vault migrate-pq"), "{shown}");
    assert!(shown.contains("0.26"), "{shown}");
    assert!(!shown.contains("--force"), "{shown}");
    assert_eq!(
        std::fs::read(dir.path().join("secrets.age")).expect("vault"),
        b"classical vault"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("vault-key.txt")).expect("key"),
        classical
    );
}
