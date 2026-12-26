// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Age-encrypted vault backend.
//!
//! This module provides [`AgeVaultProvider`], the primary secret storage backend, and the
//! associated [`AgeVaultError`] type. Secrets are stored as a JSON object encrypted in the
//! [age](https://age-encryption.org) format with the post-quantum hybrid recipient
//! (ML-KEM-768 + X25519). Vaults created by earlier releases use classical X25519; they are
//! read-only until converted with [`AgeVaultProvider::migrate_to_pq`].

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use crate::{SecretFuture, VaultProvider};

/// Decrypted vault content.
type Secrets = BTreeMap<String, Zeroizing<String>>;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors that can occur during age vault operations.
///
/// Each variant wraps the underlying cause so callers can match on failure type without
/// parsing error strings.
///
/// # Examples
///
/// ```
/// use zeph_vault::AgeVaultError;
///
/// let err = AgeVaultError::KeyParse("no identity line found".into());
/// assert!(err.to_string().contains("failed to parse age identity"));
/// ```
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum AgeVaultError {
    /// The key file could not be read from disk.
    #[error("failed to read key file: {0}")]
    KeyRead(std::io::Error),
    /// The key file content could not be parsed as an age identity.
    #[error("failed to parse age identity: {0}")]
    KeyParse(String),
    /// The vault file could not be read from disk.
    #[error("failed to read vault file: {0}")]
    VaultRead(std::io::Error),
    /// The age decryption step failed (wrong key, corrupted file, etc.).
    #[error("age decryption failed: {0}")]
    Decrypt(age::DecryptError),
    /// An I/O error occurred while reading plaintext from the age stream.
    #[error("I/O error during decryption: {0}")]
    Io(std::io::Error),
    /// The decrypted bytes could not be parsed as JSON.
    #[error("invalid JSON in vault: {0}")]
    Json(serde_json::Error),
    /// The age encryption step failed.
    #[error("age encryption failed: {0}")]
    Encrypt(String),
    /// The vault file (or its temporary predecessor) could not be written to disk.
    #[error("failed to write vault file: {0}")]
    VaultWrite(std::io::Error),
    /// The key file could not be written to disk.
    #[error("failed to write key file: {0}")]
    KeyWrite(std::io::Error),
    /// [`AgeVaultProvider::set_secret_mut`] was called with `overwrite: false` for a key that
    /// already exists in the vault.
    #[error("secret key already exists: {0} (pass overwrite=true to replace it)")]
    AlreadyExists(String),
    /// [`AgeVaultProvider::init_vault`] (or [`AgeVaultProvider::init_vault_at`]) found an
    /// existing `vault-key.txt` or `secrets.age` at the target location and `force` was not
    /// set.
    #[error("vault already exists at {0} (pass force=true / --force to overwrite it)")]
    VaultAlreadyExists(PathBuf),
    /// A change was refused because the vault has a recipient that is not post-quantum.
    #[error(
        "the age vault has a non-post-quantum recipient and is read-only; stop running agents \
         and run `zeph vault migrate-pq`"
    )]
    ReadOnly,
}

// ---------------------------------------------------------------------------
// Key wrap
// ---------------------------------------------------------------------------

/// Header stanza tag of age's hybrid ML-KEM-768 + X25519 recipient.
const PQ_STANZA_TAG: &[u8] = b"mlkem768x25519";
/// Tag suffix of the random stanza that age adds to headers and that no identity unwraps.
const GREASE_TAG_SUFFIX: &[u8] = b"-grease";

/// How the file key of a vault is wrapped, read from the age header.
///
/// A classically wrapped vault can be recorded today and decrypted by a future quantum
/// computer, so it is read-only, and callers use this to warn the user and to offer
/// [`AgeVaultProvider::migrate_to_pq`].
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
/// use zeph_vault::{AgeVaultProvider, KeyWrap};
///
/// let vault = AgeVaultProvider::load(Path::new("vault-key.txt"), Path::new("secrets.age"))?;
/// if vault.key_wrap() == KeyWrap::ClassicalX25519 {
///     println!("run `zeph vault migrate-pq`");
/// }
/// # Ok::<_, zeph_vault::AgeVaultError>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyWrap {
    /// Wrapped only to the hybrid ML-KEM-768 + X25519 recipient.
    PostQuantum,
    /// At least one recipient is not the hybrid one, so the vault is treated as having no
    /// post-quantum protection. Usually a classical X25519 vault; also a hybrid vault that
    /// another tool additionally wrapped to, for example, an SSH key.
    ClassicalX25519,
}

/// Outcome of [`AgeVaultProvider::migrate_to_pq`].
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
/// use zeph_vault::{AgeVaultProvider, PqMigration};
///
/// match AgeVaultProvider::migrate_to_pq(Path::new("vault-key.txt"), Path::new("secrets.age"))? {
///     PqMigration::Migrated => println!("rotate your secrets now"),
///     PqMigration::AlreadyPostQuantum => println!("nothing to do"),
/// }
/// # Ok::<_, zeph_vault::AgeVaultError>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PqMigration {
    /// The vault was re-encrypted to a post-quantum recipient.
    Migrated,
    /// The vault was already post-quantum; no file was changed.
    AlreadyPostQuantum,
}

/// One identity line of the key file.
enum VaultIdentity {
    PostQuantum(age::pq::Identity),
    ClassicalX25519(age::x25519::Identity),
}

impl VaultIdentity {
    fn parse(line: &str) -> Option<Self> {
        line.parse::<age::pq::Identity>()
            .map(Self::PostQuantum)
            .or_else(|_| line.parse().map(Self::ClassicalX25519))
            .ok()
    }

    fn as_identity(&self) -> &dyn age::Identity {
        match self {
            Self::PostQuantum(identity) => identity,
            Self::ClassicalX25519(identity) => identity,
        }
    }
}

/// The identities of a key file; never empty.
struct KeyRing {
    first: VaultIdentity,
    rest: Vec<VaultIdentity>,
}

impl KeyRing {
    fn parse(key_str: &str) -> Result<Self, AgeVaultError> {
        let mut identities = key_str
            .lines()
            .enumerate()
            .map(|(index, line)| (index + 1, line.trim()))
            .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
            // ASSUMPTION: a line that is not an identity is an error, so a mistyped PQ line cannot
            // silently downgrade encryption. The error omits the line, which may hold key material.
            .map(|(number, line)| {
                VaultIdentity::parse(line).ok_or_else(|| {
                    AgeVaultError::KeyParse(format!("line {number} is not an age identity"))
                })
            });
        let first = identities
            .next()
            .ok_or_else(|| AgeVaultError::KeyParse("no identity line found".into()))??;
        let rest = identities.collect::<Result<_, _>>()?;
        Ok(Self { first, rest })
    }

    fn read(key_path: &Path) -> Result<Self, AgeVaultError> {
        Self::parse(&read_key_file(key_path)?)
    }

    fn identities(&self) -> impl Iterator<Item = &VaultIdentity> {
        std::iter::once(&self.first).chain(&self.rest)
    }

    fn post_quantum(&self) -> Option<&age::pq::Identity> {
        self.identities().find_map(|identity| match identity {
            VaultIdentity::PostQuantum(identity) => Some(identity),
            VaultIdentity::ClassicalX25519(_) => None,
        })
    }

    /// Encrypts to the post-quantum identity; a key ring without one cannot write.
    fn encrypt(&self, secrets: &Secrets) -> Result<Vec<u8>, AgeVaultError> {
        let identity = self.post_quantum().ok_or_else(|| {
            AgeVaultError::Encrypt("the key file has no post-quantum identity".into())
        })?;
        encrypt_secrets(identity, secrets)
    }
}

// ---------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------

/// Age-encrypted vault backend.
///
/// Secrets are stored as a JSON object (`{"KEY": "value", ...}`) in the
/// [age](https://age-encryption.org) format, wrapped as reported by
/// [`key_wrap`][AgeVaultProvider::key_wrap]. The in-memory secret values are held in
/// [`zeroize::Zeroizing`] buffers.
///
/// The key file may hold several identities: decryption tries all of them, and encryption
/// uses only the post-quantum one. A vault with a classical recipient is read-only: every
/// change is refused with [`AgeVaultError::ReadOnly`] before memory or disk is touched.
///
/// # File layout
///
/// ```text
/// <dir>/vault-key.txt   # age identities (private keys), Unix mode 0600
/// <dir>/secrets.age     # age-encrypted JSON object
/// ```
///
/// # Initialising a new vault
///
/// Use [`AgeVaultProvider::init_vault`] to generate a fresh keypair and create an empty vault:
///
/// ```no_run
/// use std::path::Path;
/// use zeph_vault::AgeVaultProvider;
///
/// AgeVaultProvider::init_vault(Path::new("/etc/zeph"))?;
/// // Produces:
/// //   /etc/zeph/vault-key.txt  (mode 0600)
/// //   /etc/zeph/secrets.age    (empty encrypted vault)
/// # Ok::<_, zeph_vault::AgeVaultError>(())
/// ```
///
/// # Atomic writes
///
/// [`save`][AgeVaultProvider::save] writes to a `.age.tmp` sibling file first, then renames it
/// atomically, so a crash during write never leaves the vault in a corrupted state.
pub struct AgeVaultProvider {
    pub(crate) secrets: Secrets,
    pub(crate) key_path: PathBuf,
    pub(crate) vault_path: PathBuf,
    key_wrap: KeyWrap,
}

impl fmt::Debug for AgeVaultProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgeVaultProvider")
            .field("secrets", &format_args!("[{} secrets]", self.secrets.len()))
            .field("key_path", &self.key_path)
            .field("vault_path", &self.vault_path)
            .field("key_wrap", &self.key_wrap)
            .finish()
    }
}

impl AgeVaultProvider {
    /// Decrypt an age-encrypted JSON secrets file.
    ///
    /// This is an alias for [`load`][Self::load] provided for ergonomic construction.
    ///
    /// # Arguments
    ///
    /// - `key_path` — path to the age identity (private key) file. Lines starting with `#`
    ///   and blank lines are ignored; every other line must be an age identity.
    /// - `vault_path` — path to the age-encrypted JSON file.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError`] on key/vault read failure, parse error, or decryption failure.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// let vault = AgeVaultProvider::new(
    ///     Path::new("/etc/zeph/vault-key.txt"),
    ///     Path::new("/etc/zeph/secrets.age"),
    /// )?;
    /// println!("{} secrets loaded", vault.list_keys().len());
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    pub fn new(key_path: &Path, vault_path: &Path) -> Result<Self, AgeVaultError> {
        Self::load(key_path, vault_path)
    }

    /// Load vault from disk, storing paths for subsequent write operations.
    ///
    /// Reads and decrypts the vault, then retains both paths so that
    /// [`save`][Self::save] can re-encrypt and persist changes without requiring callers to
    /// pass paths again. A classically wrapped vault loads read-only and logs a warning.
    ///
    /// This method performs blocking I/O on the calling thread. Use [`load_async`][Self::load_async]
    /// when calling from an async context to avoid stalling the tokio executor.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError`] on key/vault read failure, parse error, or decryption failure.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// let vault = AgeVaultProvider::load(
    ///     Path::new("/etc/zeph/vault-key.txt"),
    ///     Path::new("/etc/zeph/secrets.age"),
    /// )?;
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    #[tracing::instrument(name = "vault.age.load", skip_all, err)]
    pub fn load(key_path: &Path, vault_path: &Path) -> Result<Self, AgeVaultError> {
        let keys = KeyRing::read(key_path)?;
        let ciphertext = std::fs::read(vault_path).map_err(AgeVaultError::VaultRead)?;
        let (secrets, key_wrap) = decrypt_secrets(&keys, &ciphertext)?;
        if key_wrap == KeyWrap::ClassicalX25519 {
            tracing::warn!(
                "the age vault has a classical recipient, so it has no post-quantum protection \
                 and is read-only: secret changes, OAuth token refresh, durable keys and history \
                 anchors are not saved; stop running agents and run `zeph vault migrate-pq`"
            );
        }
        Ok(Self {
            secrets,
            key_path: key_path.to_owned(),
            vault_path: vault_path.to_owned(),
            key_wrap,
        })
    }

    /// Returns how the vault file was wrapped when it was loaded.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// let vault = AgeVaultProvider::load(Path::new("vault-key.txt"), Path::new("secrets.age"))?;
    /// println!("{:?}", vault.key_wrap());
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    #[must_use]
    pub fn key_wrap(&self) -> KeyWrap {
        self.key_wrap
    }

    /// Checks that the vault accepts changes.
    ///
    /// Every mutating method makes this check itself. Call it first when work done before the
    /// write cannot be taken back, such as spending an OAuth refresh token.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError::ReadOnly`] if the vault was loaded as
    /// [`KeyWrap::ClassicalX25519`]; it stays read-only until it is migrated and loaded again.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// let vault = AgeVaultProvider::load(Path::new("vault-key.txt"), Path::new("secrets.age"))?;
    /// vault.ensure_writable()?;
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    pub fn ensure_writable(&self) -> Result<(), AgeVaultError> {
        match self.key_wrap {
            KeyWrap::PostQuantum => Ok(()),
            KeyWrap::ClassicalX25519 => Err(AgeVaultError::ReadOnly),
        }
    }

    /// Re-encrypts a classically wrapped vault to a post-quantum recipient.
    ///
    /// The key file is rewritten first, with the new post-quantum identity ahead of the
    /// existing lines, and the vault second. An interruption at any point leaves a readable
    /// vault, and a second run reuses the identity already written. The old identity stays in
    /// the key file so that backups remain readable. Recipients added by other tools are
    /// dropped. Symlinked paths are followed, so the files they point to are rewritten.
    ///
    /// [`save`][Self::save] refuses a classical vault and never migrates it, because releases
    /// without post-quantum support cannot read the rewritten key file. No other process may
    /// write the vault during the migration: a concurrent update can be lost. Secrets should be
    /// rotated afterwards, since copies of the old ciphertext stay exposed.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError`] if either file cannot be read, decrypted, verified or written.
    /// The vault stays readable in every case.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// AgeVaultProvider::migrate_to_pq(Path::new("vault-key.txt"), Path::new("secrets.age"))?;
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    #[tracing::instrument(name = "vault.age.migrate_to_pq", skip_all, err)]
    pub fn migrate_to_pq(key_path: &Path, vault_path: &Path) -> Result<PqMigration, AgeVaultError> {
        let key_str = read_key_file(key_path)?;
        let mut keys = KeyRing::parse(&key_str)?;
        // A rename over a symlink would leave the classical ciphertext at its target.
        let vault_path = std::fs::canonicalize(vault_path).map_err(AgeVaultError::VaultRead)?;
        let ciphertext = std::fs::read(&vault_path).map_err(AgeVaultError::VaultRead)?;
        let (secrets, key_wrap) = decrypt_secrets(&keys, &ciphertext)?;
        if key_wrap == KeyWrap::PostQuantum {
            return Ok(PqMigration::AlreadyPostQuantum);
        }

        if keys.post_quantum().is_none() {
            keys = prepend_pq_identity(key_path, &key_str)?;
        }
        let rewrapped = keys.encrypt(&secrets)?;
        if decrypt_secrets(&keys, &rewrapped)? != (secrets, KeyWrap::PostQuantum) {
            return Err(AgeVaultError::Encrypt(
                "the re-encrypted vault failed verification".into(),
            ));
        }
        atomic_write(&vault_path, &rewrapped)?;
        Ok(PqMigration::Migrated)
    }

    /// Async variant of [`load`][Self::load] — offloads blocking I/O to a `spawn_blocking` thread.
    ///
    /// Use this when calling from an async context to avoid stalling the tokio executor.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError`] on key/vault read failure, parse error, decryption failure, or
    /// if the blocking task panics.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// # async fn example() -> Result<(), zeph_vault::AgeVaultError> {
    /// let vault = AgeVaultProvider::load_async(
    ///     Path::new("/etc/zeph/vault-key.txt"),
    ///     Path::new("/etc/zeph/secrets.age"),
    /// ).await?;
    /// # Ok(())
    /// # }
    /// ```
    #[tracing::instrument(name = "vault.age.load_async", skip_all, err)]
    pub async fn load_async(key_path: &Path, vault_path: &Path) -> Result<Self, AgeVaultError> {
        let key_path = key_path.to_owned();
        let vault_path = vault_path.to_owned();
        tokio::task::spawn_blocking(move || Self::load(&key_path, &vault_path))
            .await
            .map_err(|e| {
                AgeVaultError::Io(std::io::Error::other(format!(
                    "spawn_blocking panicked: {e}"
                )))
            })?
    }

    /// Serialize and re-encrypt secrets to vault file using atomic write (temp + rename).
    ///
    /// Re-reads and re-parses the key file on each call. For CLI one-shot use this is
    /// acceptable; if used in a long-lived context consider caching the parsed identity.
    ///
    /// A symlinked vault file is written through: the link stays and its target is replaced.
    /// A link whose target is missing is reported as [`AgeVaultError::VaultWrite`].
    ///
    /// This method performs blocking I/O on the calling thread. Use [`save_async`][Self::save_async]
    /// when calling from an async context to avoid stalling the tokio executor.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError::ReadOnly`] for a classical vault, leaving both files unchanged,
    /// or [`AgeVaultError`] on encryption or write failure.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// let mut vault = AgeVaultProvider::load(
    ///     Path::new("/etc/zeph/vault-key.txt"),
    ///     Path::new("/etc/zeph/secrets.age"),
    /// )?;
    /// vault.set_secret_mut("MY_TOKEN".into(), "tok_abc123".into(), false)?;
    /// vault.save()?;
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    #[tracing::instrument(name = "vault.age.save", skip_all, err)]
    pub fn save(&self) -> Result<(), AgeVaultError> {
        self.ensure_writable()?;
        write_vault(&self.key_path, &self.vault_path, &self.secrets)
    }

    /// Async variant of [`save`][Self::save] — offloads blocking I/O to a `spawn_blocking` thread.
    ///
    /// Use this when calling from an async context to avoid stalling the tokio executor.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError::ReadOnly`] for a classical vault, or [`AgeVaultError`] on
    /// encryption or write failure, or if the blocking task panics.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// # async fn example() -> Result<(), zeph_vault::AgeVaultError> {
    /// let mut vault = AgeVaultProvider::load(
    ///     Path::new("/etc/zeph/vault-key.txt"),
    ///     Path::new("/etc/zeph/secrets.age"),
    /// )?;
    /// vault.set_secret_mut("MY_TOKEN".into(), "tok_abc123".into(), false)?;
    /// vault.save_async().await?;
    /// # Ok(())
    /// # }
    /// ```
    #[tracing::instrument(name = "vault.age.save_async", skip_all, err)]
    pub async fn save_async(&self) -> Result<(), AgeVaultError> {
        self.ensure_writable()?;
        let key_path = self.key_path.clone();
        let vault_path = self.vault_path.clone();
        let secrets = self.secrets.clone();
        tokio::task::spawn_blocking(move || write_vault(&key_path, &vault_path, &secrets))
            .await
            .map_err(|e| {
                AgeVaultError::Io(std::io::Error::other(format!(
                    "spawn_blocking panicked: {e}"
                )))
            })?
    }

    /// Insert or update a secret in the in-memory map.
    ///
    /// Refuses to replace an existing key unless `overwrite` is `true`, so that callers cannot
    /// silently destroy a previously-stored secret by accident — see #5955 (and the sibling
    /// incident #5874, which hit the same gap in the `zeph init` durable-execution wizard before
    /// this guard existed at the vault layer). Callers that intend an unconditional update (e.g.
    /// OAuth token refresh) pass `overwrite: true` explicitly.
    ///
    /// Call [`save`][Self::save] afterwards to persist the change to disk.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError::ReadOnly`] for a classical vault, or
    /// [`AgeVaultError::AlreadyExists`] if `key` is already present and `overwrite` is `false`.
    /// The in-memory map is left untouched in both cases.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// let mut vault = AgeVaultProvider::load(
    ///     Path::new("/etc/zeph/vault-key.txt"),
    ///     Path::new("/etc/zeph/secrets.age"),
    /// )?;
    /// vault.set_secret_mut("API_KEY".into(), "sk-...".into(), false)?;
    /// vault.save()?;
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    pub fn set_secret_mut(
        &mut self,
        key: String,
        value: String,
        overwrite: bool,
    ) -> Result<(), AgeVaultError> {
        self.ensure_writable()?;
        if !overwrite && self.secrets.contains_key(&key) {
            return Err(AgeVaultError::AlreadyExists(key));
        }
        self.secrets.insert(key, Zeroizing::new(value));
        Ok(())
    }

    /// Remove a secret from the in-memory map.
    ///
    /// Returns `true` if the key existed and was removed, `false` if it was not present.
    /// Call [`save`][Self::save] afterwards to persist the removal to disk.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError::ReadOnly`] for a classical vault, leaving the in-memory map
    /// untouched.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// let mut vault = AgeVaultProvider::load(
    ///     Path::new("/etc/zeph/vault-key.txt"),
    ///     Path::new("/etc/zeph/secrets.age"),
    /// )?;
    /// if vault.remove_secret_mut("OLD_KEY")? {
    ///     vault.save()?;
    /// }
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    pub fn remove_secret_mut(&mut self, key: &str) -> Result<bool, AgeVaultError> {
        self.ensure_writable()?;
        Ok(self.secrets.remove(key).is_some())
    }

    /// Return sorted list of secret keys (no values exposed).
    ///
    /// Keys are returned in ascending lexicographic order. Secret values are never included.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// let vault = AgeVaultProvider::load(
    ///     Path::new("/etc/zeph/vault-key.txt"),
    ///     Path::new("/etc/zeph/secrets.age"),
    /// )?;
    /// for key in vault.list_keys() {
    ///     println!("{key}");
    /// }
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    #[must_use]
    pub fn list_keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = self.secrets.keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys
    }

    /// Look up a secret value by key, returning `None` if not present.
    ///
    /// Returns a borrowed `&str` tied to the lifetime of the vault. For async use across await
    /// points, use [`VaultProvider::get_secret`] instead, which returns an owned `String`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// let vault = AgeVaultProvider::load(
    ///     Path::new("/etc/zeph/vault-key.txt"),
    ///     Path::new("/etc/zeph/secrets.age"),
    /// )?;
    /// match vault.get("ZEPH_OPENAI_API_KEY") {
    ///     Some(key) => println!("key length: {}", key.len()),
    ///     None => println!("key not configured"),
    /// }
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.secrets.get(key).map(|v| v.as_str())
    }

    /// Generate a new post-quantum keypair, write the key file (mode 0600), and create an empty
    /// encrypted vault.
    ///
    /// Creates `dir` and all missing parent directories before writing files. Existing files
    /// are not checked — calling this on an already-initialised directory will overwrite both
    /// the key and the vault, making the old key irrecoverable.
    ///
    /// # Output files
    ///
    /// | File | Contents | Unix mode |
    /// |------|----------|-----------|
    /// | `<dir>/vault-key.txt` | ML-KEM-768 + X25519 identity, public key comment | `0600` |
    /// | `<dir>/secrets.age`   | age-encrypted empty JSON object `{}` | default |
    ///
    /// Refuses to overwrite a pre-existing vault at `dir` — see [`AgeVaultProvider::init_vault_at`]
    /// for the underlying guard and a `force` escape hatch.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError::VaultAlreadyExists`] if `vault-key.txt` or `secrets.age` already
    /// exists under `dir`, or [`AgeVaultError`] on key/vault write failure or encryption failure.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// AgeVaultProvider::init_vault(Path::new("/etc/zeph"))?;
    /// // /etc/zeph/vault-key.txt and /etc/zeph/secrets.age are now ready.
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    pub fn init_vault(dir: &Path) -> Result<(), AgeVaultError> {
        Self::init_vault_at(&dir.join("vault-key.txt"), &dir.join("secrets.age"), false)
    }

    /// Generates a fresh age keypair and an empty encrypted vault at explicit `key_path` and
    /// `vault_path` locations, mirroring [`AgeVaultProvider::load`]'s explicit-path signature.
    ///
    /// Unlike [`AgeVaultProvider::init_vault`] (which always derives the standard
    /// `vault-key.txt`/`secrets.age` filenames from a directory), this accepts arbitrary target
    /// paths — the correct entry point when the caller has resolved `--vault-key`/`--vault-path`
    /// CLI overrides that may not follow the default directory/filename convention.
    ///
    /// # Overwrite guard
    ///
    /// If either `key_path` or `vault_path` already exists and `force` is `false`, the vault is
    /// left untouched and [`AgeVaultError::VaultAlreadyExists`] is returned — a partial prior
    /// state (only one of the two files present) is treated the same as a full prior vault,
    /// since it is itself evidence of an earlier init attempt worth protecting. Pass `force:
    /// true` to regenerate the keypair and overwrite both files unconditionally.
    ///
    /// The existence check and the subsequent write are not wrapped in a single filesystem lock,
    /// so a racing concurrent call between the check and the write could still both pass the
    /// guard; this is a best-effort, not a hard mutual-exclusion guarantee.
    ///
    /// # Errors
    ///
    /// Returns [`AgeVaultError::VaultAlreadyExists`] when a vault already exists and `force` is
    /// `false`, or [`AgeVaultError`] on key/vault write failure or encryption failure.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::Path;
    /// use zeph_vault::AgeVaultProvider;
    ///
    /// AgeVaultProvider::init_vault_at(
    ///     Path::new("/etc/zeph/vault-key.txt"),
    ///     Path::new("/etc/zeph/secrets.age"),
    ///     false,
    /// )?;
    /// # Ok::<_, zeph_vault::AgeVaultError>(())
    /// ```
    pub fn init_vault_at(
        key_path: &Path,
        vault_path: &Path,
        force: bool,
    ) -> Result<(), AgeVaultError> {
        let existing = if key_path.exists() {
            Some(key_path)
        } else if vault_path.exists() {
            Some(vault_path)
        } else {
            None
        };

        if let Some(existing_path) = existing {
            if !force {
                return Err(AgeVaultError::VaultAlreadyExists(
                    existing_path.to_path_buf(),
                ));
            }
            println!("Overwriting existing vault at {}.", existing_path.display());
        }

        if let Some(parent) = key_path.parent() {
            std::fs::create_dir_all(parent).map_err(AgeVaultError::KeyWrite)?;
        }
        if let Some(parent) = vault_path.parent() {
            std::fs::create_dir_all(parent).map_err(AgeVaultError::VaultWrite)?;
        }

        // Fail before the key is written if the vault path cannot be written through.
        write_target(vault_path)?;

        let identity = age::pq::Identity::generate();
        write_private_file(key_path, key_file_entry(&identity).as_bytes())?;

        let ciphertext = encrypt_secrets(&identity, &BTreeMap::new())?;
        atomic_write(vault_path, &ciphertext)?;

        println!("Vault initialized:");
        println!("  Key:   {}", key_path.display());
        println!("  Vault: {}", vault_path.display());

        Ok(())
    }
}

impl VaultProvider for AgeVaultProvider {
    fn get_secret(&self, key: &str) -> SecretFuture<'_> {
        let result = self.secrets.get(key).map(|v| (**v).clone());
        Box::pin(async move { Ok(result) })
    }

    fn list_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.secrets.keys().cloned().collect();
        keys.sort_unstable();
        keys
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn read_key_file(key_path: &Path) -> Result<Zeroizing<String>, AgeVaultError> {
    std::fs::read_to_string(key_path)
        .map(Zeroizing::new)
        .map_err(AgeVaultError::KeyRead)
}

/// The key file lines for one post-quantum identity.
fn key_file_entry(identity: &age::pq::Identity) -> Zeroizing<String> {
    use age::secrecy::ExposeSecret as _;

    Zeroizing::new(format!(
        "# public key: {}\n{}\n",
        identity.to_public(),
        identity.to_string().expose_secret()
    ))
}

/// Atomically rewrites the key file with a new post-quantum identity ahead of `existing`.
fn prepend_pq_identity(key_path: &Path, existing: &str) -> Result<KeyRing, AgeVaultError> {
    let entry = key_file_entry(&age::pq::Identity::generate());
    let content = Zeroizing::new([entry.as_str(), existing].concat());
    let keys = KeyRing::parse(&content)?;
    // A rename over a symlink would move the private keys out of the directory it points to.
    let target = std::fs::canonicalize(key_path).map_err(AgeVaultError::KeyWrite)?;
    zeph_common::fs_secure::atomic_write_private(&target, content.as_bytes())
        .map_err(AgeVaultError::KeyWrite)?;
    Ok(keys)
}

fn write_vault(key_path: &Path, vault_path: &Path, secrets: &Secrets) -> Result<(), AgeVaultError> {
    let keys = KeyRing::read(key_path)?;
    atomic_write(vault_path, &keys.encrypt(secrets)?)
}

/// Reads the key wrap from a header that age has already parsed.
///
/// age can only look a stanza up by tag, so the tags are read here: each `-> ` line before the
/// `---` MAC line opens a stanza, and stanza bodies are base64, which never starts with `->`.
fn header_key_wrap(ciphertext: &[u8]) -> KeyWrap {
    let mut tags = ciphertext
        .split(|&byte| byte == b'\n')
        .take_while(|line| !line.starts_with(b"---"))
        .filter_map(|line| line.strip_prefix(b"-> "))
        .filter_map(|stanza| stanza.split(|&byte| byte == b' ').next())
        .filter(|tag| !tag.ends_with(GREASE_TAG_SUFFIX))
        .peekable();
    if tags.peek().is_some() && tags.all(|tag| tag == PQ_STANZA_TAG) {
        KeyWrap::PostQuantum
    } else {
        KeyWrap::ClassicalX25519
    }
}

fn decrypt_secrets(keys: &KeyRing, ciphertext: &[u8]) -> Result<(Secrets, KeyWrap), AgeVaultError> {
    let decryptor = age::Decryptor::new(ciphertext).map_err(AgeVaultError::Decrypt)?;
    let key_wrap = header_key_wrap(ciphertext);
    let mut reader = decryptor
        .decrypt(keys.identities().map(VaultIdentity::as_identity))
        .map_err(AgeVaultError::Decrypt)?;
    let mut plaintext = Zeroizing::new(Vec::with_capacity(ciphertext.len()));
    reader
        .read_to_end(&mut plaintext)
        .map_err(AgeVaultError::Io)?;
    let raw: BTreeMap<String, String> =
        serde_json::from_slice(&plaintext).map_err(AgeVaultError::Json)?;
    let secrets = raw
        .into_iter()
        .map(|(k, v)| (k, Zeroizing::new(v)))
        .collect();
    Ok((secrets, key_wrap))
}

fn encrypt_secrets(
    identity: &age::pq::Identity,
    secrets: &Secrets,
) -> Result<Vec<u8>, AgeVaultError> {
    let recipient = identity.to_public();
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .map_err(|e| AgeVaultError::Encrypt(e.to_string()))?;
    let plain: BTreeMap<&str, &str> = secrets
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let json = Zeroizing::new(serde_json::to_vec(&plain).map_err(AgeVaultError::Json)?);
    let mut ciphertext = Vec::with_capacity(json.len() + 64);
    let mut writer = encryptor
        .wrap_output(&mut ciphertext)
        .map_err(|e| AgeVaultError::Encrypt(e.to_string()))?;
    writer.write_all(&json).map_err(AgeVaultError::Io)?;
    writer
        .finish()
        .map_err(|e| AgeVaultError::Encrypt(e.to_string()))?;
    Ok(ciphertext)
}

/// The file a vault write must replace: `path` itself, or the target of a symlink at `path`.
///
/// Renaming over a symlink would turn it into a regular file and leave its target stale.
/// A symlink whose target is missing is an error, so the link is never replaced.
fn write_target(path: &Path) -> Result<PathBuf, AgeVaultError> {
    match std::fs::canonicalize(path) {
        Ok(target) => Ok(target),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
            Ok(path.to_owned())
        }
        // ASSUMPTION: a dangling link is refused, not followed to create its target.
        Err(e) => Err(AgeVaultError::VaultWrite(e)),
    }
}

pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<(), AgeVaultError> {
    zeph_common::fs_secure::atomic_write_private(&write_target(path)?, data)
        .map_err(AgeVaultError::VaultWrite)
}

pub(crate) fn write_private_file(path: &Path, data: &[u8]) -> Result<(), AgeVaultError> {
    zeph_common::fs_secure::write_private(path, data).map_err(AgeVaultError::KeyWrite)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;
    use tempfile::tempdir;

    fn init_temp_vault(dir: &Path) -> (PathBuf, PathBuf) {
        AgeVaultProvider::init_vault(dir).expect("init_vault failed");
        (dir.join("vault-key.txt"), dir.join("secrets.age"))
    }

    /// An age v1 header with one stanza per tag, plus the payload bytes that follow it.
    fn header_with(tags: &[&str]) -> Vec<u8> {
        let mut header = String::from("age-encryption.org/v1\n");
        for tag in tags {
            header.push_str("-> ");
            header.push_str(tag);
            header.push_str(" YXJn\nYm9keQ\n");
        }
        header.push_str("--- AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n");
        let mut bytes = header.into_bytes();
        bytes.extend_from_slice(&[0; 32]);
        bytes
    }

    #[test]
    fn key_wrap_is_post_quantum_only_without_any_other_recipient() {
        assert_eq!(
            header_key_wrap(&header_with(&["mlkem768x25519", "a1-grease"])),
            KeyWrap::PostQuantum
        );
        for extra in ["X25519", "ssh-ed25519", "ssh-rsa", "p256tagv2", "piv-p256"] {
            let header = header_with(&["mlkem768x25519", extra, "a1-grease"]);
            assert!(age::Decryptor::new(header.as_slice()).is_ok(), "{extra}");
            assert_eq!(
                header_key_wrap(&header),
                KeyWrap::ClassicalX25519,
                "{extra}"
            );
        }
        assert_eq!(
            header_key_wrap(&header_with(&["a1-grease"])),
            KeyWrap::ClassicalX25519
        );
    }

    #[test]
    fn round_trip() {
        let dir = tempdir().unwrap();
        let (key_path, vault_path) = init_temp_vault(dir.path());

        let mut vault = AgeVaultProvider::new(&key_path, &vault_path).unwrap();
        vault
            .set_secret_mut("KEY".into(), "val".into(), false)
            .unwrap();
        vault.save().unwrap();

        let loaded = AgeVaultProvider::load(&key_path, &vault_path).unwrap();
        assert_eq!(loaded.get("KEY"), Some("val"));
    }

    #[test]
    fn remove_secret() {
        let dir = tempdir().unwrap();
        let (key_path, vault_path) = init_temp_vault(dir.path());

        let mut vault = AgeVaultProvider::new(&key_path, &vault_path).unwrap();
        vault
            .set_secret_mut("KEY".into(), "val".into(), false)
            .unwrap();

        assert!(vault.remove_secret_mut("KEY").unwrap());
        assert!(!vault.remove_secret_mut("KEY").unwrap());
        assert_eq!(vault.get("KEY"), None);
    }

    #[test]
    fn init_vault_creates_files() {
        let dir = tempdir().unwrap();
        AgeVaultProvider::init_vault(dir.path()).unwrap();

        assert!(dir.path().join("vault-key.txt").exists());
        assert!(dir.path().join("secrets.age").exists());
    }

    #[test]
    fn init_vault_refuses_to_overwrite_existing_vault() {
        let dir = tempdir().unwrap();
        AgeVaultProvider::init_vault(dir.path()).unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");
        let original_key = std::fs::read(&key_path).unwrap();

        let err = AgeVaultProvider::init_vault(dir.path()).unwrap_err();
        assert_matches!(err, AgeVaultError::VaultAlreadyExists(_));

        // Neither file was touched by the rejected re-init.
        assert_eq!(std::fs::read(&key_path).unwrap(), original_key);
        let _ = vault_path; // existence already implied by init_vault_creates_files
    }

    #[test]
    fn init_vault_at_force_overwrites_existing_vault() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");
        AgeVaultProvider::init_vault_at(&key_path, &vault_path, false).unwrap();
        let original_key = std::fs::read(&key_path).unwrap();

        AgeVaultProvider::init_vault_at(&key_path, &vault_path, true).unwrap();
        let new_key = std::fs::read(&key_path).unwrap();

        assert_ne!(original_key, new_key, "force must regenerate the keypair");
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_through_a_symlinked_vault() {
        let dir = tempdir().unwrap();
        let (key_path, vault_path) = init_temp_vault(dir.path());
        let synced = dir.path().join("synced");
        std::fs::create_dir(&synced).unwrap();
        let target = synced.join("secrets.age");
        std::fs::rename(&vault_path, &target).unwrap();
        std::os::unix::fs::symlink("synced/secrets.age", &vault_path).unwrap();

        let mut vault = AgeVaultProvider::load(&key_path, &vault_path).unwrap();
        vault
            .set_secret_mut("KEY".into(), "val".into(), false)
            .unwrap();
        vault.save().unwrap();

        assert!(vault_path.is_symlink(), "the link must survive a save");
        let stored = AgeVaultProvider::load(&key_path, &target).unwrap();
        assert_eq!(stored.get("KEY"), Some("val"));
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_vault_symlink_is_never_replaced() {
        let dir = tempdir().unwrap();
        let (key_path, vault_path) = init_temp_vault(dir.path());
        let mut vault = AgeVaultProvider::load(&key_path, &vault_path).unwrap();
        vault
            .set_secret_mut("KEY".into(), "val".into(), false)
            .unwrap();
        std::fs::remove_file(&vault_path).unwrap();
        std::os::unix::fs::symlink("unmounted/secrets.age", &vault_path).unwrap();

        assert_matches!(vault.save(), Err(AgeVaultError::VaultWrite(_)));
        assert!(
            vault_path.is_symlink(),
            "the link must survive a failed save"
        );

        let fresh_key = dir.path().join("fresh-key.txt");
        assert_matches!(
            AgeVaultProvider::init_vault_at(&fresh_key, &vault_path, false),
            Err(AgeVaultError::VaultWrite(_))
        );
        assert!(!fresh_key.exists(), "no key may be left without its vault");
    }

    #[test]
    fn init_vault_at_respects_explicit_non_default_paths() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join("custom-key.txt");
        let vault_path = dir.path().join("custom-vault.age");

        AgeVaultProvider::init_vault_at(&key_path, &vault_path, false).unwrap();

        assert!(key_path.exists());
        assert!(vault_path.exists());
        // The standard default-named files must not have been created as a side effect.
        assert!(!dir.path().join("vault-key.txt").exists());
        assert!(!dir.path().join("secrets.age").exists());
    }

    #[test]
    fn init_vault_at_guards_when_only_vault_file_present() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");
        // Simulate a partial prior state: only `secrets.age` exists, `vault-key.txt` does not
        // (e.g. an interrupted write, or a corrupted/incomplete prior init).
        std::fs::write(&vault_path, b"not a real age file").unwrap();

        let err = AgeVaultProvider::init_vault_at(&key_path, &vault_path, false).unwrap_err();
        match err {
            AgeVaultError::VaultAlreadyExists(path) => assert_eq!(path, vault_path),
            other => panic!("expected VaultAlreadyExists, got {other:?}"),
        }
        // Neither the guard nor the refused init may have created/touched the key file.
        assert!(!key_path.exists());
        assert_eq!(std::fs::read(&vault_path).unwrap(), b"not a real age file");
    }

    #[test]
    fn init_vault_at_creates_independent_parent_dirs_for_key_and_vault() {
        let dir = tempdir().unwrap();
        // key_path and vault_path live under two entirely separate, not-yet-existing nested
        // parent directories — proves each parent is created independently rather than the two
        // calls collapsing into a no-op because they happen to share an already-existing parent.
        let key_path = dir.path().join("keys/sub/vault-key.txt");
        let vault_path = dir.path().join("secrets/sub/secrets.age");

        AgeVaultProvider::init_vault_at(&key_path, &vault_path, false).unwrap();

        assert!(
            key_path.exists(),
            "key file must exist under its own parent chain"
        );
        assert!(
            vault_path.exists(),
            "vault file must exist under its own, separate parent chain"
        );
        assert!(dir.path().join("keys/sub").is_dir());
        assert!(dir.path().join("secrets/sub").is_dir());
    }

    #[test]
    fn load_missing_vault_errors() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");

        let result = AgeVaultProvider::load(&key_path, &vault_path);
        assert!(result.is_err());
    }

    #[test]
    #[cfg(unix)]
    fn key_file_has_restricted_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().unwrap();
        let (key_path, _) = init_temp_vault(dir.path());

        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "vault-key.txt must have mode 0600, got {mode:o}"
        );
    }

    #[test]
    fn load_blank_key_returns_key_parse_error() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join("vault-key.txt");
        let vault_path = dir.path().join("secrets.age");

        // Key file with only comments and blank lines — no valid identity line.
        std::fs::write(&key_path, "# comment\n\n# another comment\n").unwrap();
        // Vault file must exist so the error comes from key parsing, not vault read.
        std::fs::write(&vault_path, b"").unwrap();

        let result = AgeVaultProvider::load(&key_path, &vault_path);
        assert_matches!(
            result,
            Err(AgeVaultError::KeyParse(_)),
            "expected KeyParse, got {result:?}",
        );
    }

    #[test]
    fn decrypt_corrupted_ciphertext_returns_decrypt_error() {
        let dir = tempdir().unwrap();
        let (key_path, vault_path) = init_temp_vault(dir.path());

        // Overwrite the encrypted vault with random garbage.
        std::fs::write(&vault_path, b"not valid age ciphertext at all").unwrap();

        let result = AgeVaultProvider::load(&key_path, &vault_path);
        assert_matches!(
            result,
            Err(AgeVaultError::Decrypt(_)),
            "expected Decrypt, got {result:?}",
        );
    }

    #[test]
    fn save_leaves_no_tmp_file() {
        let dir = tempdir().unwrap();
        let (key_path, vault_path) = init_temp_vault(dir.path());

        let mut vault = AgeVaultProvider::new(&key_path, &vault_path).unwrap();
        vault
            .set_secret_mut("TMP_TEST".into(), "value".into(), false)
            .unwrap();
        vault.save().unwrap();

        let tmp_path = vault_path.with_added_extension("tmp");
        assert!(!tmp_path.exists(), ".age.tmp must not exist after save()");
        assert!(vault_path.exists(), "secrets.age must exist after save()");
    }

    /// Regression for #5955: `set_secret_mut` must refuse to replace an existing key when
    /// `overwrite` is `false`, and must leave the previous value untouched.
    #[test]
    fn set_secret_mut_rejects_overwrite_when_not_requested() {
        let dir = tempdir().unwrap();
        let (key_path, vault_path) = init_temp_vault(dir.path());

        let mut vault = AgeVaultProvider::new(&key_path, &vault_path).unwrap();
        vault
            .set_secret_mut("KEY".into(), "original".into(), false)
            .unwrap();

        let result = vault.set_secret_mut("KEY".into(), "clobbered".into(), false);
        assert_matches!(result, Err(AgeVaultError::AlreadyExists(ref k)) if k == "KEY",
            "expected AlreadyExists(\"KEY\"), got {result:?}",
        );
        assert_eq!(vault.get("KEY"), Some("original"));
    }

    /// Regression for #5955: `overwrite: true` must replace an existing value.
    #[test]
    fn set_secret_mut_replaces_when_overwrite_requested() {
        let dir = tempdir().unwrap();
        let (key_path, vault_path) = init_temp_vault(dir.path());

        let mut vault = AgeVaultProvider::new(&key_path, &vault_path).unwrap();
        vault
            .set_secret_mut("KEY".into(), "original".into(), false)
            .unwrap();
        vault
            .set_secret_mut("KEY".into(), "updated".into(), true)
            .unwrap();

        assert_eq!(vault.get("KEY"), Some("updated"));
    }
}
