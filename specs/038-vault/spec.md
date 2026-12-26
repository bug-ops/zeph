---
aliases:
  - Vault & Secret Management
  - Age Vault
  - Secret Storage
tags:
  - sdd
  - spec
  - security
  - secrets
  - vault
created: 2026-04-11
status: approved
related:
  - "[[MOC-specs]]"
  - "[[010-security/spec]]"
  - "[[010-security/010-1-vault]]"
  - "[[001-system-invariants/spec#14. Vault Backend Contract]]"
---

# Spec: Vault & Secret Management

> [!info]
> Specification for secret storage in Zeph. Defines the `VaultProvider` trait,
> supported backends (age encryption + env), configuration schema, and security guarantees.

**Scope**: Secret resolution at startup, credential management, API key storage  
**Crate**: `zeph-vault` (Layer 1)  
**Status**: Approved (shipped v0.12.0+)

---

## 1. Overview

Zeph never stores API keys, credentials, or secrets in:
- Config files (`config.toml`)
- Environment variables (except `ZEPH_*` keys resolved from vault)
- Log files or debug output

Instead, all secrets are kept in a **vault** — an age-encrypted JSON file that is decrypted at startup
and kept in memory (in `zeroize::Zeroizing` buffers that erase themselves on drop).

The vault is accessed via the `VaultProvider` trait, which abstracts multiple backend implementations.

---

## 2. VaultProvider Trait

```rust
pub trait VaultProvider: Send + Sync {
    /// Retrieve a secret by key.
    ///
    /// Returns `None` if the key does not exist.
    /// Returns `Err` if decryption or I/O fails.
    fn get_secret(
        &self,
        key: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, VaultError>> + Send + '_>>;
}
```

### 2.1 Key Contract

- **Async**: Secret retrieval is async-safe; callers can `.await` without blocking
- **Fallible**: May return I/O errors, parsing errors, or decryption failures
- **Optional**: Non-existent keys return `Ok(None)`, not an error
- **Zeroized**: All returned values are wrapped in `Secret<String>` (zeroized on drop)

### 2.2 Implementing Custom Backends

To integrate a custom secret store (HashiCorp Vault, AWS Secrets Manager, 1Password):

```rust
struct MyVaultProvider {
    client: MyVaultClient,
}

impl VaultProvider for MyVaultProvider {
    fn get_secret(
        &self,
        key: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, VaultError>> + Send + '_>> {
        let client = self.client.clone();
        let key = key.to_owned();
        Box::pin(async move {
            client.fetch(&key)
                .await
                .map_err(|e| VaultError::Backend(e.to_string()))
        })
    }
}
```

---

## 3. Age Vault Backend (Primary)

### 3.1 File Layout

```
~/.config/zeph/
├── vault-key.txt       # age identity (private key), mode 0600
└── secrets.age         # age-encrypted JSON
```

The vault stores secrets as a JSON object encrypted with [age](https://age-encryption.org):

```json
{
  "ZEPH_OPENAI_API_KEY": "sk-proj-...",
  "ZEPH_CLAUDE_API_KEY": "sk-ant-...",
  "ZEPH_GITHUB_TOKEN": "ghp_...",
  "ZEPH_QDRANT_API_KEY": "..."
}
```

### 3.2 Initialization

**First-time setup** (age vault):

1. User runs: `cargo run --features full -- --init`
2. Zeph generates an age keypair: `age-keygen > ~/.config/zeph/vault-key.txt`
3. File is created with Unix permission `0600` (owner RW only)
4. User edits `vault-key.txt` to add secrets manually, or uses `cargo run -- vault set <KEY> <VALUE>`

Alternatively:

```bash
# Generate key
age-keygen | tee ~/.config/zeph/vault-key.txt

# Add secrets (via Zeph CLI)
cargo run --features full -- vault set ZEPH_OPENAI_API_KEY sk-proj-...
```

### 3.3 AgeVaultProvider Implementation

```rust
pub struct AgeVaultProvider {
    secrets: BTreeMap<String, String>,  // decrypted on init
}

impl AgeVaultProvider {
    /// Load and decrypt the age vault from disk.
    ///
    /// # Arguments
    /// - `key_path`: Path to age identity file (e.g., ~/.config/zeph/vault-key.txt)
    /// - `vault_path`: Path to encrypted secrets file (e.g., ~/.config/zeph/secrets.age)
    ///
    /// # Errors
    /// Returns `VaultError` if decryption or parsing fails.
    pub fn new(key_path: &Path, vault_path: &Path) -> Result<Self, VaultError> {
        // 1. Read and parse age identity
        // 2. Read encrypted vault file
        // 3. Decrypt JSON via age
        // 4. Parse JSON → BTreeMap
        // 5. Return AgeVaultProvider with secrets
    }

    /// Persist a secret to the vault (atomic write).
    pub fn set_secret(&mut self, key: &str, value: &str) -> Result<(), VaultError> {
        // 1. Insert key → value into map
        // 2. Serialize to JSON
        // 3. Encrypt with age
        // 4. Write to temp file
        // 5. Rename temp → vault (atomic)
    }
}
```

### 3.4 Security Guarantees

- **Encryption**: new vaults use age `pq` (hybrid ML-KEM-768 + X25519); un-migrated x25519 vaults are read-only (§3.5)
- **At rest**: Secrets are encrypted; only the private key can decrypt them
- **In memory**: All secret values are wrapped in `zeroize::Zeroizing<String>`, which overwrites memory on drop
- **Key file permissions**: Created with `0600` (Unix) to prevent other users from reading the private key
- **Atomic writes**: Updates via temp-file-then-rename (on the symlink target, §3.5) prevent corruption on crash
- **No plaintext in logs**: Vault errors do not leak secret values

### 3.5 Post-Quantum Key Wrapping (#7266)

- New vaults are created with an age `pq` identity. `AgeVaultProvider::key_wrap() -> KeyWrap { PostQuantum, ClassicalX25519 }` is derived from the header of the loaded file
- `PostQuantum` only when the header has at least one recipient stanza (grease ignored) and every one is the `pq` hybrid tag; anything else reports `ClassicalX25519`, which therefore means "has a classical or unrecognized recipient"
- Every non-comment line of the key file must be an age identity
- Every vault write, `migrate_to_pq` included, writes through a symlinked key or vault file: the link target is replaced and the link stays; a dangling link is an error (`AgeVaultError::VaultWrite`), and `init_vault_at` checks the target before writing the key (#7303)
- An un-migrated x25519 vault is read-only (#7290): it loads and reads, with a WARN at load and in `zeph doctor` that names what is not saved. `save`, `save_async`, `set_secret_mut` and `remove_secret_mut` (`-> Result<bool, AgeVaultError>`) return `AgeVaultError::ReadOnly`, which names `migrate-pq`, before memory or files change; `ensure_writable` lets a caller ask first. This reverses the earlier "stays writable" rule: no new classical ciphertext is produced
- A caller whose write has a side effect checks writability before that effect: OAuth takes the refusal in `CredentialStore::acquire_refresh_guard` (no refresh request is sent, so the refresh token is not spent, and no login is started), `zeph durable rotate-key` and `seal-integrity` check before the config and the journal are touched, and the anchor sweep logs one WARN and does not run
- Anchors on a read-only vault are not updated. No code path removes complete events from an anchored log, and an older anchor on a longer log stays valid
- The key file may hold several identities: decryption tries all, encryption uses only the `pq` one
- `zeph vault migrate-pq` (`migrate_to_pq -> Result<PqMigration, AgeVaultError>`, `PqMigration { Migrated, AlreadyPostQuantum }`): load with the old key; atomically write the key file with the `pq` identity first and the x25519 line kept; re-encrypt; verify by decrypting in memory; atomically write the vault. A crash at any point leaves a readable vault, a re-run reuses the `pq` identity, and a concurrent writer can lose its update, so agents are stopped first
- Secrets are rotated after migration, because previously written ciphertext stays exposed
- NEVER migrate implicitly on save: older binaries cannot read a `pq` key file
- NEVER run tests or live checks of migration against the real vault files; use temporary directories

---

## 4. EnvVaultProvider (Development/Testing Only)

### 4.1 Purpose

For development and CI environments where file-based encryption is overhead,
`EnvVaultProvider` reads secrets from environment variables prefixed with `ZEPH_`.

```bash
export ZEPH_OPENAI_API_KEY="sk-proj-..."
export ZEPH_CLAUDE_API_KEY="sk-ant-..."

cargo run --features full -- --config .local/config/testing.toml
```

### 4.2 Implementation

```rust
pub struct EnvVaultProvider;

impl VaultProvider for EnvVaultProvider {
    fn get_secret(&self, key: &str) -> Pin<Box<dyn Future<...>>> {
        // Simply read from std::env::var(key)
        let value = std::env::var(key).ok();
        Box::pin(async move { Ok(value) })
    }
}
```

### 4.3 Limitations

- **Not for production**: Env vars can be leaked in process listings (`ps aux`)
- **Not secret**: Shell history may retain the value; logs might capture env var values
- **Testing only**: Use only in CI and local development

**CI Usage**:
```bash
# In .github/workflows/test.yml
env:
  ZEPH_VAULT_BACKEND: env
  ZEPH_OPENAI_API_KEY: ${{ secrets.OPENAI_KEY }}
  ZEPH_CLAUDE_API_KEY: ${{ secrets.CLAUDE_KEY }}

- run: cargo test --workspace --features full
```

---

## 5. Configuration: [vault] Section

The `[vault]` section in `config.toml` selects and configures the backend:

```toml
[vault]
backend = "age"                        # or "env"
age_identity = "~/.config/zeph/vault-key.txt"
age_recipients = ["age1..."]           # optional, for multi-recipient encrypted vaults
```

### 5.1 VaultConfig Schema

```rust
pub struct VaultConfig {
    /// Selected backend: "age" | "env"
    pub backend: String,
    
    /// Path to age identity file (only if backend == "age")
    pub age_identity: Option<PathBuf>,
    
    /// Age recipient public keys (only if backend == "age")
    /// If set, vault can be decrypted by multiple identities
    pub age_recipients: Option<Vec<String>>,
}
```

### 5.2 Default Behavior

If `[vault]` section is absent:
- Backend defaults to `"age"`
- `age_identity` defaults to `~/.config/zeph/vault-key.txt`
- `age_recipients` defaults to empty (only this machine's key can decrypt)

---

## 6. Vault Resolution at Startup

In `zeph-core`'s main initialization:

```rust
async fn initialize_vault(config: &Config) -> Result<Arc<dyn VaultProvider>, InitError> {
    match config.vault.backend.as_str() {
        "age" => {
            let identity = config.vault.age_identity
                .as_ref()
                .ok_or_else(|| InitError::Config("age_identity not set".into()))?;
            let vault = AgeVaultProvider::new(identity, VAULT_PATH)?;
            Ok(Arc::new(vault))
        },
        "env" => {
            Ok(Arc::new(EnvVaultProvider))
        },
        unknown => Err(InitError::Config(format!("unknown vault backend: {}", unknown)))
    }
}
```

All `ZEPH_*` environment variables are resolved through this vault at startup:
- `ZEPH_OPENAI_API_KEY` → `vault.get_secret("ZEPH_OPENAI_API_KEY")`
- `ZEPH_CLAUDE_API_KEY` → `vault.get_secret("ZEPH_CLAUDE_API_KEY")`
- etc.

If a key is missing, the startup fails loudly: `Error: secret ZEPH_OPENAI_API_KEY not found in vault`.

---

## 7. Secret Wrapper & Zeroization

The `Secret<T>` type from `zeph-common` wraps all secret values:

```rust
pub struct Secret<T: Zeroize> {
    value: Zeroizing<T>,
}

impl<T: Zeroize> Secret<T> {
    pub fn expose(&self) -> &T { /* ... */ }
    pub fn expose_mut(&mut self) -> &mut T { /* ... */ }
}

impl<T: Zeroize> Drop for Secret<T> {
    fn drop(&mut self) {
        // Zeroizing<T> overwrites memory with zeros on drop
    }
}
```

**Usage**:

```rust
let api_key = vault.get_secret("ZEPH_OPENAI_API_KEY").await?;
// api_key is Secret<String>, not exposed in logs
println!("{:?}", api_key);  // prints Secret(***)

// To use the value:
let key_str = api_key.expose();
// When api_key is dropped, memory is zeroed
```

---

## 8. Error Handling

The `VaultError` enum covers all failure modes:

```rust
pub enum VaultError {
    /// Age decryption failed (wrong key, corrupted file)
    Decrypt(String),
    
    /// JSON parsing failed
    Parse(String),
    
    /// File I/O error
    Io(IoError),
    
    /// Custom backend error
    Backend(String),
}

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut Formatter) -> Result {
        // Error messages never leak secret values
        match self {
            VaultError::Decrypt(msg) => write!(f, "vault decryption failed: {}", msg),
            // ...
        }
    }
}
```

---

## 9. CLI Subcommands

The binary exposes CLI commands for vault management:

```bash
# Retrieve a secret (prints to stdout)
cargo run --features full -- vault get ZEPH_OPENAI_API_KEY

# Set a secret (encrypts and writes); the value comes from stdin or from one argument
cargo run --features full -- vault set ZEPH_OPENAI_API_KEY --stdin < key-file
cargo run --features full -- vault set ZEPH_OPENAI_API_KEY sk-proj-...

# List all keys (without values)
cargo run --features full -- vault list

# Generate a new age keypair and empty vault (refuses to overwrite an existing one; see §9.2)
cargo run --features full -- vault init
# cargo run --features full -- vault init --force   # overwrite an existing vault
```

`vault set KEY (VALUE | --stdin)` takes exactly one source. `--stdin` refuses a terminal (it would echo the value), requires UTF-8, removes exactly
one trailing `\n` or `\r\n` and stores the rest unchanged; empty input leaves the vault unchanged.
The value never appears in output, logs or errors.

### 9.1 Vault Location Overrides (`--vault`, `--vault-key`, `--vault-path`)

Every vault-touching CLI path resolves the vault location with a single precedence: **CLI flag
> `ZEPH_VAULT_KEY`/`ZEPH_VAULT_PATH` env var > default vault directory**, via
`crate::bootstrap::parse_vault_args` (and its thin wrapper `crate::bootstrap::resolve_vault_paths`,
which falls back to `default_vault_dir()` gracefully rather than failing the caller).

This precedence was the intended contract from `zeph doctor` and agent startup's inception, but
several vault-key consumers bypassed it by hardcoding `default_vault_dir()` directly. As of #6610
(2026-07-20), the following gap-closure fixes made the guarantee uniformly true across the binary:
- `zeph vault init` (#6499) — previously ignored the overrides entirely, always targeting the
  default directory
- `zeph vault {get,set,list,rm,init}` env var resolution (#6522) — previously honored only the CLI
  flag, not `ZEPH_VAULT_KEY`/`ZEPH_VAULT_PATH`
- `zeph durable`'s key-material loaders (`load_write_cipher`, `load_write_hmac_key`,
  `load_write_hwm_key`, `load_integrity_seal`), `rotate-key`, and the history-chain integrity
  bootstrap (`configure_history_integrity`) (#6590) — previously hardcoded `default_vault_dir()`,
  so `zeph doctor`'s `integrity.anchor` check could report `OK` against an override vault while
  the real runtime writer silently read the default vault instead. Also fixed: `zeph serve`'s
  non-foreground detach re-exec, which previously dropped `--vault-key`/`--vault-path` entirely
  for the long-running daemon child process
- registry token resolution for `zeph skill`/`zeph plugin` `search`/`get` (#6610) — previously
  hardcoded `default_vault_dir()` for the age backend, so registry auth could resolve against a
  different vault than the rest of the command

Every vault-touching code path in the binary — init, subcommands, registry token resolution, and
durable key-material resolution — now resolves the vault location identically. A future call site
that reads vault key material without going through `bootstrap::resolve_vault_paths`/
`parse_vault_args` reopens this defect class.

### 9.2 Overwrite Guard on `vault init`

`zeph vault init` refuses to overwrite an existing vault (a `vault-key.txt` or `secrets.age`
already present at the resolved target) unless `--force` is passed (#6499). This closed a
data-loss incident where `init` unconditionally regenerated a fresh, empty keypair over a live
vault holding real secrets, silently destroying them with no recovery path.
`AgeVaultProvider::init_vault_at(key_path, vault_path, force)` is the guarded primitive;
`init_vault(dir)` (the pre-existing ~20 internal call sites) is a thin `force: false` wrapper, so
every caller gets the guard by default with no signature changes required at those call sites. A
`--force` overwrite prints an explicit "Overwriting existing vault at ..." notice, distinct from
the normal first-time "Vault initialized:" success message.

---

## 10. Key Invariants

### Always
- Secrets are **never** printed in debug output; use `Secret::expose()` with care
- Vault backend is selected at startup and does not change during runtime
- `EnvVaultProvider` is for development/CI only; production uses age
- All secret memory is zeroized on drop — no plaintext leaks
- Vault failures are fatal at startup (missing key → error, not fallback)
- Age vault key file is created with `0600` permissions on Unix
- `--vault-key`/`--vault-path` CLI overrides (and `ZEPH_VAULT_KEY`/`ZEPH_VAULT_PATH` env vars)
  resolve identically across every vault-touching path: init, subcommands, registry token
  resolution, and durable key-material loading (§9.1)
- `zeph vault init` never silently overwrites an existing vault — requires `--force` (§9.2)
- `zeph skill mine` (#7261; replaces the removed `zeph-skills-miner` binary and the `zeph-skills` `miner` feature) opens the vault through the shared `open_vault` helper (built on `parse_vault_args`, as registry token resolution does), so the backend is chosen as `--vault` > `ZEPH_VAULT_BACKEND` > config, with `--vault-key`/`--vault-path` and their env vars honored. It runs `resolve_secrets` first (a failure aborts before any GitHub request) and reads the GitHub token from the vault key `ZEPH_GITHUB_TOKEN` through the selected backend: with the `env` backend that key comes from the process environment, with `age` from the encrypted vault; the keyring backend is not implemented and errors. The value is wrapped in `Secret` and validated by `GithubToken::read_from` (at most 4096 bytes plus a line ending (`MAX_TOKEN_BYTES`), one trailing `\n` or `\r\n` stripped, empty, oversized, non-UTF-8 and control-character input rejected as `GithubTokenError`); errors name the key, never the value. Generation and embedding providers are resolved by name with `resolve_named_provider` from `[[llm.providers]]`. `SkillMiner::new` takes a `GithubToken`.

### Always (doctor, #6994)
- `zeph doctor` key/vault file-mode failures carry the real file path in the `chmod 600 <path>` fix hint, appended after `scrub_content` (the path is the user's own; masking it would leave an unusable `chmod 600 [PATH]`), in both text and JSON output

- `zeph doctor --fix` scope (#6944): a `PermissionFix` is a path plus a `FixTarget` (`File` to `0600`, `Directory` to `0700`) and nothing else. The `logging.dir_mode` check covers only the parent of `default_log_file_path()` (never a user-configured log path), skips a missing directory, and warns with a `Directory` fix on group/world bits.

### Ask First
- Using `backend = "env"` in a persistent config (should be `age` or explicit CI handling)
- Sharing the age private key across machines (use different keys per environment)
- Rotating vault secrets (requires re-encrypting entire vault)

### Never
- Store secrets in `config.toml` files
- Commit vault key files (`vault-key.txt`) to git
- Print secret values in logs or error messages
- Fallback to hardcoded defaults if a secret is missing
- Bypass the vault for ANY secret (API keys, tokens, passwords)
- Use `env::var()` directly instead of going through the vault

---

## 11. Multi-Recipient Vaults (Advanced)

For teams where multiple machines or users need to decrypt the same vault:

```toml
[vault]
backend = "age"
age_identity = "~/.config/zeph/vault-key.txt"
age_recipients = [
    "age1alice...",
    "age1bob...",
]
```

The vault is encrypted such that **any** of the listed recipients can decrypt it:

```bash
age-keygen | tee alice-key.txt  # age1alice...
age-keygen | tee bob-key.txt    # age1bob...

# Encrypt for both Alice and Bob
echo '{"SECRET": "value"}' | \
  age -r age1alice... -r age1bob... > vault.age
```

Each user keeps their own private key; both can decrypt the shared vault.

---

## 12. See Also

- [[MOC-specs]] — all specifications
- [[010-security/spec]] — security framework overview
- [[010-security/010-1-vault]] — security spec sub-document on vault
- [[001-system-invariants/spec#14. Vault Backend Contract]] — vault contract
