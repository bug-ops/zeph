// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! OAuth credential store backed by Zeph's age vault.

use std::sync::{Arc, RwLock};

use rmcp::transport::auth::{
    AuthError, CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use zeroize::Zeroizing;

use zeph_core::vault::AgeVaultProvider;

/// `CredentialStore` backed by Zeph's age vault.
///
/// Vault key naming: `ZEPH_MCP_OAUTH_{SERVER_ID}` (uppercased, hyphens → underscores).
/// Value: JSON-serialized `StoredCredentials`.
///
/// Uses `Arc<RwLock<AgeVaultProvider>>` directly because saving requires `&mut self`
/// (`set_secret_mut` + `save`), and the `VaultProvider` trait only exposes `&self`.
pub struct VaultCredentialStore {
    vault_key: String,
    vault: Arc<RwLock<AgeVaultProvider>>,
}

impl VaultCredentialStore {
    /// Derive vault key and create the store.
    ///
    /// Key format: `ZEPH_MCP_OAUTH_{server_id.to_uppercase().replace('-', "_")}`, derived via
    /// [`zeph_config::oauth_vault_key`] — the same helper `Config::validate_mcp_servers` uses
    /// to detect a collision, so the two can never drift apart.
    pub fn new(server_id: &str, vault: Arc<RwLock<AgeVaultProvider>>) -> Self {
        Self {
            vault_key: zeph_config::oauth_vault_key(server_id),
            vault,
        }
    }

    /// Return the vault key this store uses.
    #[must_use]
    #[expect(
        dead_code,
        reason = "vault_key is reached through feature-gated or generated integration paths rather than direct Rust calls"
    )]
    pub fn vault_key(&self) -> &str {
        &self.vault_key
    }
}

#[async_trait::async_trait]
impl CredentialStore for VaultCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let value = self
            .vault
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.vault_key)
            .map(str::to_owned);
        match value {
            None => Ok(None),
            Some(json) => {
                let creds: StoredCredentials = serde_json::from_str(&json)
                    .map_err(|e| AuthError::InternalError(format!("vault deserialize: {e}")))?;
                Ok(Some(creds))
            }
        }
    }

    /// A read-only vault cannot store a refreshed token, so the refresh is refused before the
    /// request that would spend the old refresh token.
    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        self.vault
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ensure_writable()
            .map_err(|e| AuthError::CredentialStoreError(e.to_string()))?;
        Ok(None)
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let json = serde_json::to_string(&credentials)
            .map_err(|e| AuthError::InternalError(format!("vault serialize: {e}")))?;
        let vault = Arc::clone(&self.vault);
        let key = self.vault_key.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = vault
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // OAuth credential refresh is an intentional update of the store's own managed
            // entry, not a user-facing secret set — always overwrite.
            let previous = guard
                .get(&key)
                .map(|value| Zeroizing::new(value.to_owned()));
            guard
                .set_secret_mut(key.clone(), json, true)
                .map_err(|e| AuthError::InternalError(format!("vault save: {e}")))?;
            guard.save().map_err(|e| {
                // The disk still holds the previous refresh token; keep memory in step.
                let restored = match previous {
                    Some(mut previous) => {
                        let value = std::mem::take(&mut *previous);
                        guard.set_secret_mut(key, value, true)
                    }
                    None => guard.remove_secret_mut(&key).map(drop),
                };
                if let Err(restore) = restored {
                    tracing::warn!(error = %restore, "failed to restore OAuth credentials");
                }
                AuthError::InternalError(format!("vault save: {e}"))
            })
        })
        .await
        .map_err(|e| AuthError::InternalError(format!("spawn_blocking: {e}")))?
    }

    async fn clear(&self) -> Result<(), AuthError> {
        let vault = Arc::clone(&self.vault);
        let key = self.vault_key.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = vault
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .remove_secret_mut(&key)
                .map_err(|e| AuthError::InternalError(format!("vault clear: {e}")))?;
            guard
                .save()
                .map_err(|e| AuthError::InternalError(format!("vault clear: {e}")))
        })
        .await
        .map_err(|e| AuthError::InternalError(format!("spawn_blocking: {e}")))?
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};

    use rmcp::transport::auth::{AuthError, CredentialStore as _, StoredCredentials};
    use zeph_config::oauth_vault_key;
    use zeph_core::vault::AgeVaultProvider;

    use super::VaultCredentialStore;

    fn issued_to(client_id: &str) -> StoredCredentials {
        StoredCredentials::new(client_id.into(), None, Vec::new(), None)
    }

    #[tokio::test]
    async fn failed_write_keeps_the_previous_credentials() {
        let dir = tempfile::tempdir().unwrap();
        AgeVaultProvider::init_vault(dir.path()).unwrap();
        let vault_path = dir.path().join("secrets.age");
        let vault = AgeVaultProvider::load(&dir.path().join("vault-key.txt"), &vault_path).unwrap();
        let store = VaultCredentialStore::new("srv", Arc::new(RwLock::new(vault)));
        store.save(issued_to("first")).await.unwrap();
        store.save(issued_to("second")).await.unwrap();

        // A non-empty directory in place of the vault file makes the atomic rename fail.
        std::fs::remove_file(&vault_path).unwrap();
        std::fs::create_dir(&vault_path).unwrap();
        std::fs::write(vault_path.join("occupied"), "").unwrap();

        assert!(store.save(issued_to("third")).await.is_err());
        let kept = store.load().await.unwrap().unwrap();
        assert_eq!(kept.client_id, "second");
    }

    fn store_for((key_path, vault_path): &(PathBuf, PathBuf)) -> VaultCredentialStore {
        let vault = AgeVaultProvider::load(key_path, vault_path).unwrap();
        VaultCredentialStore::new("srv", Arc::new(RwLock::new(vault)))
    }

    #[tokio::test]
    async fn token_refresh_is_refused_only_on_a_read_only_vault() {
        let classical = tempfile::tempdir().unwrap();
        let store = store_for(&crate::tests::classical_vault(classical.path(), "{}"));

        let error = store
            .acquire_refresh_guard()
            .await
            .err()
            .expect("a read-only vault must refuse the refresh");
        assert!(
            matches!(&error, AuthError::CredentialStoreError(m) if m.contains("migrate-pq")),
            "{error}"
        );

        let dir = tempfile::tempdir().unwrap();
        AgeVaultProvider::init_vault(dir.path()).unwrap();
        let store = store_for(&(
            dir.path().join("vault-key.txt"),
            dir.path().join("secrets.age"),
        ));
        assert!(store.acquire_refresh_guard().await.unwrap().is_none());
    }

    #[test]
    fn vault_key_normalization_hyphen() {
        assert_eq!(oauth_vault_key("my-server"), "ZEPH_MCP_OAUTH_MY_SERVER");
    }

    #[test]
    fn vault_key_collision_documented() {
        // "my-app" and "my_app" normalize to the same key via the shared helper —
        // `Config::validate_mcp_servers` rejects this at config-load time (see
        // zeph-config's `validate_mcp_servers_rejects_oauth_vault_key_collision` test).
        assert_eq!(oauth_vault_key("my-app"), oauth_vault_key("my_app"));
    }
}
