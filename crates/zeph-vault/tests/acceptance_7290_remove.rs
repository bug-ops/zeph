// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7290: `remove_secret_mut` reports the refusal of a read-only vault.

#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod pq_common;

use pq_common::{legacy_vault, temp_paths};
use zeph_vault::{AgeVaultError, AgeVaultProvider};

#[test]
fn remove_secret_on_a_classical_vault_is_refused_and_keeps_the_key() {
    let (_dir, key, vault_path) = temp_paths();
    legacy_vault(&key, &vault_path);
    let mut vault = AgeVaultProvider::load(&key, &vault_path).unwrap();

    let result: Result<bool, AgeVaultError> = vault.remove_secret_mut("A");

    let error = result.unwrap_err();
    assert!(error.to_string().contains("migrate-pq"), "{error}");
    assert_eq!(vault.get("A"), Some("1"));
}

#[test]
fn remove_secret_on_a_post_quantum_vault_reports_whether_the_key_existed() {
    let (dir, key, vault_path) = temp_paths();
    AgeVaultProvider::init_vault(dir.path()).unwrap();
    let mut vault = AgeVaultProvider::load(&key, &vault_path).unwrap();
    vault.set_secret_mut("A".into(), "1".into(), false).unwrap();

    assert!(vault.remove_secret_mut("A").unwrap());
    assert!(!vault.remove_secret_mut("A").unwrap());
}
