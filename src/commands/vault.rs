// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::io::{IsTerminal as _, Read};
use std::path::PathBuf;

use anyhow::Context as _;
use zeph_core::config::Config;
use zeph_core::vault::{AgeVaultError, AgeVaultProvider, PqMigration};
use zeroize::Zeroizing;

use crate::cli::VaultCommand;

pub(crate) fn default_vault_dir() -> PathBuf {
    zeph_core::vault::default_vault_dir()
}

/// Reads a secret from `input`, without its one trailing newline.
///
/// # Errors
///
/// Returns an error when `input` is not UTF-8 or holds no value. The value is never part of it.
fn read_secret(mut input: impl Read) -> anyhow::Result<Zeroizing<String>> {
    // Preallocated so that growth does not leave partial copies of the secret behind.
    let mut value = Zeroizing::new(String::with_capacity(4096));
    input
        .read_to_string(&mut value)
        .context("failed to read the value from stdin")?;
    if value.ends_with('\n') {
        let kept = value.trim_suffix('\n').trim_suffix('\r').len();
        value.truncate(kept);
    }
    anyhow::ensure!(!value.is_empty(), "no value on stdin");
    Ok(value)
}

/// Dispatch a `zeph vault` subcommand against the age vault.
///
/// Key/vault path resolution follows the same precedence as agent startup and `zeph doctor`
/// (CLI flag > `ZEPH_VAULT_KEY`/`ZEPH_VAULT_PATH` env var > default vault directory), via
/// [`crate::bootstrap::parse_vault_args`] — see #6500.
///
/// # Errors
///
/// Returns an error when `ZEPH_VAULT_BACKEND` is set to an unrecognized value, or when the
/// underlying vault operation (init/load/save) fails.
pub(crate) fn handle_vault_command(
    cmd: VaultCommand,
    config: &Config,
    key_path: Option<&std::path::Path>,
    vault_path: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let dir = default_vault_dir();
    let vault_args = crate::bootstrap::parse_vault_args(config, None, key_path, vault_path)
        .map_err(|e| anyhow::anyhow!(e))?;
    let key_path_owned = vault_args
        .key_path
        .map_or_else(|| dir.join("vault-key.txt"), PathBuf::from);
    let vault_path_owned = vault_args
        .vault_path
        .map_or_else(|| dir.join("secrets.age"), PathBuf::from);

    match cmd {
        VaultCommand::Init { force } => {
            AgeVaultProvider::init_vault_at(&key_path_owned, &vault_path_owned, force).map_err(
                |e| match e {
                    AgeVaultError::VaultAlreadyExists(path) => anyhow::anyhow!(
                        "vault already exists at {}. Re-run with --force to overwrite it.",
                        path.display()
                    ),
                    other => anyhow::anyhow!("vault init failed: {other}"),
                },
            )?;
        }
        VaultCommand::Set {
            key,
            value,
            stdin,
            force,
        } => {
            let mut value = match (value, stdin) {
                (Some(value), false) => Zeroizing::new(value),
                (None, true) => {
                    let input = std::io::stdin();
                    anyhow::ensure!(
                        !input.is_terminal(),
                        "stdin is a terminal and would show the value: pipe the value or \
                         redirect a file into --stdin"
                    );
                    read_secret(input.lock())?
                }
                _ => anyhow::bail!("give exactly one of VALUE or --stdin"),
            };
            let mut provider = AgeVaultProvider::load(&key_path_owned, &vault_path_owned)
                .map_err(|e| anyhow::anyhow!("failed to load vault: {e}"))?;
            provider
                .set_secret_mut(key.clone(), std::mem::take(&mut *value), force)
                .map_err(|e| match e {
                    AgeVaultError::AlreadyExists(_) => anyhow::anyhow!(
                        "key '{key}' already exists in the vault. Re-run with --force to \
                         overwrite it."
                    ),
                    other => anyhow::anyhow!("failed to set secret: {other}"),
                })?;
            provider
                .save()
                .map_err(|e| anyhow::anyhow!("failed to save vault: {e}"))?;
        }
        VaultCommand::Get { key } => {
            let provider = AgeVaultProvider::load(&key_path_owned, &vault_path_owned)
                .map_err(|e| anyhow::anyhow!("failed to load vault: {e}"))?;
            if let Some(val) = provider.get(&key) {
                println!("{val}"); // lgtm[rust/cleartext-logging]
            } else {
                anyhow::bail!("key not found: {key}");
            }
        }
        VaultCommand::List => {
            let provider = AgeVaultProvider::load(&key_path_owned, &vault_path_owned)
                .map_err(|e| anyhow::anyhow!("failed to load vault: {e}"))?;
            for key in provider.list_keys() {
                println!("{key}");
            }
        }
        VaultCommand::Rm { key } => {
            let mut provider = AgeVaultProvider::load(&key_path_owned, &vault_path_owned)
                .map_err(|e| anyhow::anyhow!("failed to load vault: {e}"))?;
            let removed = provider
                .remove_secret_mut(&key)
                .map_err(|e| anyhow::anyhow!("failed to remove secret: {e}"))?;
            if !removed {
                anyhow::bail!("key not found: {key}");
            }
            provider
                .save()
                .map_err(|e| anyhow::anyhow!("failed to save vault: {e}"))?;
        }
        VaultCommand::MigratePq => {
            let outcome = AgeVaultProvider::migrate_to_pq(&key_path_owned, &vault_path_owned)
                .map_err(|e| anyhow::anyhow!("vault migration failed: {e}"))?;
            match outcome {
                PqMigration::Migrated => println!(
                    "Vault re-encrypted with a post-quantum key. Rotate your secrets: copies of \
                     the old ciphertext stay exposed."
                ),
                PqMigration::AlreadyPostQuantum => println!("Vault is already post-quantum."),
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    // R-02: default_vault_dir() env var code paths
    #[expect(
        unsafe_code,
        reason = "default_vault_dir_xdg_config_home the test uses Edition 2024 environment mutation inside a controlled test fixture"
    )]
    #[test]
    #[serial]
    fn default_vault_dir_xdg_config_home() {
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", "/tmp/xdg-test");
        }
        let dir = default_vault_dir();
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        assert_eq!(dir, PathBuf::from("/tmp/xdg-test/zeph"));
    }

    #[expect(
        unsafe_code,
        reason = "default_vault_dir_appdata the test uses Edition 2024 environment mutation inside a controlled test fixture"
    )]
    #[test]
    #[serial]
    fn default_vault_dir_appdata() {
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
            std::env::set_var("APPDATA", "/tmp/appdata-test");
        }
        let dir = default_vault_dir();
        unsafe {
            std::env::remove_var("APPDATA");
        }
        assert_eq!(dir, PathBuf::from("/tmp/appdata-test/zeph"));
    }

    #[expect(
        unsafe_code,
        reason = "default_vault_dir_home_fallback the test uses Edition 2024 environment mutation inside a controlled test fixture"
    )]
    #[test]
    #[serial]
    fn default_vault_dir_home_fallback() {
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
            std::env::remove_var("APPDATA");
            std::env::set_var("HOME", "/tmp/home-test");
        }
        let dir = default_vault_dir();
        unsafe {
            std::env::remove_var("HOME");
        }
        assert_eq!(dir, PathBuf::from("/tmp/home-test/.config/zeph"));
    }

    #[test]
    fn read_secret_removes_one_trailing_newline_only() {
        for (input, want) in [
            ("v", "v"),
            ("v\n", "v"),
            ("v\r\n", "v"),
            ("v\r", "v\r"),
            (" a\nb \n\n", " a\nb \n"),
        ] {
            assert_eq!(*read_secret(input.as_bytes()).unwrap(), want, "{input:?}");
        }
    }

    #[test]
    fn read_secret_rejects_empty_and_non_utf8_input() {
        for input in [b"".as_slice(), b"\n", b"\r\n", b"\xff\xfe"] {
            assert!(read_secret(input).is_err(), "{input:?}");
        }
    }

    // R-01: handle_vault_command() dispatch branches
    #[test]
    fn handle_vault_command_set_get_list_rm() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");

        zeph_core::vault::AgeVaultProvider::init_vault(dir.path()).unwrap();

        handle_vault_command(
            VaultCommand::Set {
                key: "FOO".into(),
                value: Some("bar".into()),
                stdin: false,
                force: false,
            },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();

        handle_vault_command(
            VaultCommand::List,
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();

        handle_vault_command(
            VaultCommand::Get { key: "FOO".into() },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();

        handle_vault_command(
            VaultCommand::Rm { key: "FOO".into() },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();
    }

    // #6475: `vault init` writes to the --vault-path/--vault-key override, not the default dir.
    #[test]
    fn handle_vault_command_init_respects_path_override() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");

        handle_vault_command(
            VaultCommand::Init { force: false },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();

        assert!(
            key_path.exists(),
            "vault key must be written to the override path"
        );
        assert!(
            vault_path.exists(),
            "vault file must be written to the override path"
        );
    }

    // #6475: `vault init` refuses to silently overwrite an already-initialized vault.
    #[test]
    fn handle_vault_command_init_existing_vault_without_force_errors() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");

        handle_vault_command(
            VaultCommand::Init { force: false },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();
        let original_key = std::fs::read(&key_path).unwrap();

        let err = handle_vault_command(
            VaultCommand::Init { force: false },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap_err();
        assert!(err.to_string().contains("--force"));

        // The original vault must survive the rejected re-init attempt.
        assert_eq!(std::fs::read(&key_path).unwrap(), original_key);
    }

    // #6475: `--force` still allows a deliberate reset of an existing vault.
    #[test]
    fn handle_vault_command_init_existing_vault_with_force_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");

        handle_vault_command(
            VaultCommand::Init { force: false },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();
        let original_key = std::fs::read(&key_path).unwrap();

        handle_vault_command(
            VaultCommand::Init { force: true },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();

        assert_ne!(
            std::fs::read(&key_path).unwrap(),
            original_key,
            "--force must regenerate the keypair"
        );
    }

    #[test]
    fn handle_vault_command_migrate_pq_on_a_new_vault_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");
        zeph_core::vault::AgeVaultProvider::init_vault(dir.path()).unwrap();
        let before = std::fs::read(&vault_path).unwrap();

        handle_vault_command(
            VaultCommand::MigratePq,
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();

        assert_eq!(std::fs::read(&vault_path).unwrap(), before);
    }

    // R-04: Get/Rm missing-key error paths
    #[test]
    fn handle_vault_command_get_missing_key_errors() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");
        zeph_core::vault::AgeVaultProvider::init_vault(dir.path()).unwrap();

        let err = handle_vault_command(
            VaultCommand::Get {
                key: "NONEXISTENT".into(),
            },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap_err();
        assert!(err.to_string().contains("key not found"));
    }

    // R-05: Set refuses to silently overwrite an existing key (#5955)
    #[test]
    fn handle_vault_command_set_existing_key_without_force_errors() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");
        zeph_core::vault::AgeVaultProvider::init_vault(dir.path()).unwrap();

        handle_vault_command(
            VaultCommand::Set {
                key: "FOO".into(),
                value: Some("original".into()),
                stdin: false,
                force: false,
            },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();

        let err = handle_vault_command(
            VaultCommand::Set {
                key: "FOO".into(),
                value: Some("clobbered".into()),
                stdin: false,
                force: false,
            },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap_err();
        assert!(err.to_string().contains("--force"));

        // The original value must survive the rejected overwrite attempt.
        let provider = zeph_core::vault::AgeVaultProvider::load(&key_path, &vault_path).unwrap();
        assert_eq!(provider.get("FOO"), Some("original"));
    }

    #[test]
    fn handle_vault_command_set_existing_key_with_force_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");
        zeph_core::vault::AgeVaultProvider::init_vault(dir.path()).unwrap();

        handle_vault_command(
            VaultCommand::Set {
                key: "FOO".into(),
                value: Some("original".into()),
                stdin: false,
                force: false,
            },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();

        handle_vault_command(
            VaultCommand::Set {
                key: "FOO".into(),
                value: Some("updated".into()),
                stdin: false,
                force: true,
            },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap();

        let provider = zeph_core::vault::AgeVaultProvider::load(&key_path, &vault_path).unwrap();
        assert_eq!(provider.get("FOO"), Some("updated"));
    }

    #[test]
    fn handle_vault_command_rm_missing_key_errors() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");
        zeph_core::vault::AgeVaultProvider::init_vault(dir.path()).unwrap();

        let err = handle_vault_command(
            VaultCommand::Rm {
                key: "NONEXISTENT".into(),
            },
            &Config::default(),
            Some(&key_path),
            Some(&vault_path),
        )
        .unwrap_err();
        assert!(err.to_string().contains("key not found"));
    }

    // #6500: `ZEPH_VAULT_KEY`/`ZEPH_VAULT_PATH` env vars are honored when no CLI override is
    // given, matching the precedence `zeph doctor` and agent startup already get via
    // `parse_vault_args` — previously `handle_vault_command` ignored them and always fell back
    // to the default vault directory.
    #[expect(
        unsafe_code,
        reason = "handle_vault_command_respects_env_vars_without_cli_override isolates a narrowly scoped unsafe operation required by the platform API or test harness"
    )]
    #[test]
    #[serial]
    fn handle_vault_command_respects_env_vars_without_cli_override() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");

        zeph_core::vault::AgeVaultProvider::init_vault(dir.path()).unwrap();

        unsafe {
            std::env::set_var("ZEPH_VAULT_KEY", &key_path);
            std::env::set_var("ZEPH_VAULT_PATH", &vault_path);
        }

        let result = handle_vault_command(
            VaultCommand::Set {
                key: "FOO".into(),
                value: Some("bar".into()),
                stdin: false,
                force: false,
            },
            &Config::default(),
            None,
            None,
        );

        unsafe {
            std::env::remove_var("ZEPH_VAULT_KEY");
            std::env::remove_var("ZEPH_VAULT_PATH");
        }

        result.unwrap();

        let provider = zeph_core::vault::AgeVaultProvider::load(&key_path, &vault_path).unwrap();
        assert_eq!(provider.get("FOO"), Some("bar"));
    }
}
