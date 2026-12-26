// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7518: `zeph vault set KEY (VALUE | --stdin)`.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use zeph_core::vault::AgeVaultProvider;

fn zeph(dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path");
    let mut child = Command::new(bin)
        .arg("--vault-key")
        .arg(dir.join("vault-key.txt"))
        .arg("--vault-path")
        .arg(dir.join("secrets.age"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("XDG_DATA_HOME", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A process that rejects its arguments may exit before reading.
    let _ = child.stdin.take().unwrap().write_all(stdin);
    child.wait_with_output().unwrap()
}

fn new_vault() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    AgeVaultProvider::init_vault(dir.path()).unwrap();
    dir
}

fn stored(dir: &Path, key: &str) -> Option<String> {
    AgeVaultProvider::load(&dir.join("vault-key.txt"), &dir.join("secrets.age"))
        .unwrap()
        .get(key)
        .map(str::to_owned)
}

fn shown(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn set_from_stdin(input: &[u8]) -> Option<String> {
    let dir = new_vault();
    let output = zeph(dir.path(), &["vault", "set", "K", "--stdin"], input);
    assert!(output.status.success(), "{}", shown(&output));
    stored(dir.path(), "K")
}

#[test]
fn vault_set_stdin_removes_the_trailing_newline_and_never_prints_the_value() {
    let dir = new_vault();
    let output = zeph(
        dir.path(),
        &["vault", "set", "K", "--stdin"],
        b"s3cret-value-x9\n",
    );
    assert!(output.status.success(), "{}", shown(&output));
    assert_eq!(stored(dir.path(), "K").as_deref(), Some("s3cret-value-x9"));
    assert!(
        !shown(&output).contains("s3cret-value-x9"),
        "{}",
        shown(&output)
    );
}

#[test]
fn vault_set_stdin_removes_exactly_one_newline() {
    assert_eq!(set_from_stdin(b" a\nb \n\n").as_deref(), Some(" a\nb \n"));
}

#[test]
fn vault_set_stdin_rejects_empty_input_and_leaves_the_vault_unchanged() {
    let dir = new_vault();
    let before = std::fs::read(dir.path().join("secrets.age")).unwrap();

    let output = zeph(dir.path(), &["vault", "set", "K", "--stdin"], b"\n");

    assert!(!output.status.success(), "{}", shown(&output));
    assert_eq!(
        std::fs::read(dir.path().join("secrets.age")).unwrap(),
        before
    );
    // The option itself must exist: the refusal is about the input.
    assert!(
        !shown(&output).contains("unexpected argument"),
        "{}",
        shown(&output)
    );
}
