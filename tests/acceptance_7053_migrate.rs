// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance test for #7053: `migrate-config` renames `classifiers.pii_ner_max_chars`.

use std::process::Command;

#[test]
fn migrate_config_renames_pii_ner_max_chars_and_keeps_the_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[classifiers]\npii_ner_max_chars = 1234\n").unwrap();
    let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path");
    let run = || {
        let status = Command::new(&bin)
            .args(["migrate-config", "--in-place", "--config"])
            .arg(&path)
            .env("HOME", dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::read_to_string(&path).unwrap()
    };

    let once = run();
    let doc: toml::Table = toml::from_str(&once).unwrap();
    let classifiers = doc["classifiers"].as_table().unwrap();
    assert_eq!(
        classifiers
            .get("pii_ner_max_bytes")
            .and_then(toml::Value::as_integer),
        Some(1234),
        "{once}"
    );
    assert!(!classifiers.contains_key("pii_ner_max_chars"), "{once}");
    assert_eq!(run(), once, "the step must be idempotent");
}
