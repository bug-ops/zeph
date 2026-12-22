// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7266: post-quantum key wrap of the age vault and its migration.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

mod pq_common;

use pq_common::{legacy_vault, temp_paths};
use zeph_vault::{AgeVaultProvider, KeyWrap, PqMigration};

#[test]
fn init_vault_new_vault_is_post_quantum() {
    let (dir, _, _) = temp_paths();
    AgeVaultProvider::init_vault(dir.path()).unwrap();
    let vault = AgeVaultProvider::load(
        &dir.path().join("vault-key.txt"),
        &dir.path().join("secrets.age"),
    )
    .unwrap();
    assert_eq!(vault.key_wrap(), KeyWrap::PostQuantum);
}

#[test]
fn save_legacy_vault_stays_readable_and_is_not_migrated_implicitly() {
    let (_dir, key, vault_path) = temp_paths();
    legacy_vault(&key, &vault_path);
    let key_before = std::fs::read(&key).unwrap();

    let mut vault = AgeVaultProvider::load(&key, &vault_path).unwrap();
    assert_eq!(vault.key_wrap(), KeyWrap::ClassicalX25519);
    vault.set_secret_mut("B".into(), "2".into(), false).unwrap();
    vault.save().unwrap();

    let reloaded = AgeVaultProvider::load(&key, &vault_path).unwrap();
    assert_eq!(reloaded.key_wrap(), KeyWrap::ClassicalX25519);
    assert_eq!(reloaded.get("B"), Some("2"));
    assert_eq!(std::fs::read(&key).unwrap(), key_before);
}

#[test]
fn migrate_to_pq_keeps_secrets_and_old_identity() {
    let (_dir, key, vault_path) = temp_paths();
    let old = legacy_vault(&key, &vault_path);

    let outcome = AgeVaultProvider::migrate_to_pq(&key, &vault_path).unwrap();
    assert!(matches!(outcome, PqMigration::Migrated));

    let vault = AgeVaultProvider::load(&key, &vault_path).unwrap();
    assert_eq!(vault.key_wrap(), KeyWrap::PostQuantum);
    assert_eq!(vault.get("A"), Some("1"));

    let key_file = std::fs::read_to_string(&key).unwrap();
    assert!(key_file.contains("AGE-SECRET-KEY-PQ-1"));
    assert!(key_file.contains(&old.secret));
    assert!(
        !old.can_decrypt(&std::fs::read(&vault_path).unwrap()),
        "the migrated vault must not be wrapped to the classical recipient"
    );
}

#[test]
fn migrate_to_pq_second_run_changes_nothing() {
    let (_dir, key, vault_path) = temp_paths();
    legacy_vault(&key, &vault_path);
    AgeVaultProvider::migrate_to_pq(&key, &vault_path).unwrap();
    let before = (
        std::fs::read(&key).unwrap(),
        std::fs::read(&vault_path).unwrap(),
    );

    let outcome = AgeVaultProvider::migrate_to_pq(&key, &vault_path).unwrap();

    assert!(matches!(outcome, PqMigration::AlreadyPostQuantum));
    let after = (
        std::fs::read(&key).unwrap(),
        std::fs::read(&vault_path).unwrap(),
    );
    assert_eq!(before, after);
}
