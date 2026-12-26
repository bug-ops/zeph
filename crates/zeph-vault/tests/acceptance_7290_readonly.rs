// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7290: an unmigrated x25519 vault can be read, never written.

#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod pq_common;

use pq_common::{legacy_vault, temp_paths};
use zeph_vault::{AgeVaultError, AgeVaultProvider, KeyWrap};

fn assert_read_only(error: &AgeVaultError) {
    assert!(error.to_string().contains("migrate-pq"), "{error}");
}

#[test]
fn set_secret_on_a_classical_vault_is_refused_before_memory_changes() {
    let (_dir, key, vault_path) = temp_paths();
    legacy_vault(&key, &vault_path);
    let mut vault = AgeVaultProvider::load(&key, &vault_path).unwrap();
    assert_eq!(vault.key_wrap(), KeyWrap::ClassicalX25519);

    let error = vault
        .set_secret_mut("B".into(), "2".into(), false)
        .unwrap_err();
    assert_read_only(&error);
    assert_eq!(vault.get("B"), None);

    let error = vault
        .set_secret_mut("A".into(), "9".into(), true)
        .unwrap_err();
    assert_read_only(&error);
    assert_eq!(vault.get("A"), Some("1"));
}

#[test]
fn save_on_a_classical_vault_is_refused_and_leaves_both_files_unchanged() {
    let (_dir, key, vault_path) = temp_paths();
    legacy_vault(&key, &vault_path);
    let before = (
        std::fs::read(&key).unwrap(),
        std::fs::read(&vault_path).unwrap(),
    );
    let vault = AgeVaultProvider::load(&key, &vault_path).unwrap();

    assert_read_only(&vault.save().unwrap_err());

    let after = (
        std::fs::read(&key).unwrap(),
        std::fs::read(&vault_path).unwrap(),
    );
    assert_eq!(before, after);
}
