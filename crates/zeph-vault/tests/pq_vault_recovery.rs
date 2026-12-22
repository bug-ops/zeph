// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7266: interrupted and failing migrations leave a readable vault.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

mod pq_common;

use pq_common::{legacy_vault, temp_paths};
use zeph_vault::{AgeVaultProvider, KeyWrap};

#[test]
fn migrate_to_pq_rerun_after_crash_reuses_pq_identity() {
    let (_dir, key, vault_path) = temp_paths();
    let old = legacy_vault(&key, &vault_path);
    let old_vault = std::fs::read(&vault_path).unwrap();
    AgeVaultProvider::migrate_to_pq(&key, &vault_path).unwrap();
    let key_after = std::fs::read(&key).unwrap();
    // Crash window: the key file was written, the vault was not.
    std::fs::write(&vault_path, old_vault).unwrap();
    assert!(old.can_decrypt(&std::fs::read(&vault_path).unwrap()));
    assert_eq!(
        AgeVaultProvider::load(&key, &vault_path).unwrap().get("A"),
        Some("1")
    );

    AgeVaultProvider::migrate_to_pq(&key, &vault_path).unwrap();

    assert_eq!(std::fs::read(&key).unwrap(), key_after);
    let vault = AgeVaultProvider::load(&key, &vault_path).unwrap();
    assert_eq!(vault.key_wrap(), KeyWrap::PostQuantum);
    assert_eq!(vault.get("A"), Some("1"));
}

#[test]
fn migrate_to_pq_undecryptable_vault_leaves_files_untouched() {
    let (_dir, key, vault_path) = temp_paths();
    legacy_vault(&key, &vault_path);
    let (_other, other_key, other_vault) = temp_paths();
    legacy_vault(&other_key, &other_vault);
    let before = std::fs::read(&vault_path).unwrap();
    let key_before = std::fs::read(&other_key).unwrap();

    assert!(AgeVaultProvider::migrate_to_pq(&other_key, &vault_path).is_err());

    assert_eq!(std::fs::read(&vault_path).unwrap(), before);
    assert_eq!(std::fs::read(&other_key).unwrap(), key_before);
}
