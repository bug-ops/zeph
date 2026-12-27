// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Key and vault file handling of the post-quantum migration (#7266).

#[cfg_attr(
    not(unix),
    expect(dead_code, reason = "only the unix symlink tests read the legacy key")
)]
mod pq_common;

use pq_common::{legacy_vault, temp_paths};
#[cfg(unix)]
use zeph_vault::KeyWrap;
use zeph_vault::{AgeVaultError, AgeVaultProvider};

#[test]
fn load_key_file_with_garbage_line_names_the_line_without_echoing_it() {
    let (_dir, key, vault_path) = temp_paths();
    legacy_vault(&key, &vault_path);
    let mut content = std::fs::read_to_string(&key).unwrap();
    content.push_str("not-an-identity\n");
    std::fs::write(&key, content).unwrap();

    let err = AgeVaultProvider::load(&key, &vault_path).unwrap_err();

    assert!(matches!(err, AgeVaultError::KeyParse(_)));
    let message = err.to_string();
    assert!(message.contains("line 2"), "{message}");
    assert!(!message.contains("not-an-identity"), "{message}");
}

#[cfg(unix)]
#[test]
fn migrate_to_pq_symlinked_key_file_rewrites_the_target_privately() {
    use std::os::unix::fs::PermissionsExt as _;

    let (dir, target, vault_path) = temp_paths();
    legacy_vault(&target, &vault_path);
    let link = dir.path().join("linked-key.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    AgeVaultProvider::migrate_to_pq(&link, &vault_path).unwrap();

    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(
        std::fs::read_to_string(&target)
            .unwrap()
            .contains("AGE-SECRET-KEY-PQ-1")
    );
    let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[cfg(unix)]
#[test]
fn migrate_to_pq_symlinked_vault_leaves_no_classical_ciphertext_at_the_target() {
    let (dir, key, target) = temp_paths();
    let legacy = legacy_vault(&key, &target);
    let link = dir.path().join("linked-secrets.age");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    AgeVaultProvider::migrate_to_pq(&key, &link).unwrap();

    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(!legacy.can_decrypt(&std::fs::read(&target).unwrap()));
    let vault = AgeVaultProvider::load(&key, &link).unwrap();
    assert_eq!(vault.key_wrap(), KeyWrap::PostQuantum);
}
