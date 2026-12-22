// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Application bootstrap: config resolution, provider/memory/tool construction.

pub mod config;
pub mod health;
pub mod mcp;
pub mod oauth;
pub mod provider;
pub mod skills;

pub use config::{
    load_config_or_default, parse_vault_args, resolve_config_path, resolve_vault_paths,
};
pub use health::{health_check, warmup_provider};
pub use mcp::{create_mcp_manager_with_vault, create_mcp_registry, wire_trust_calibration};
pub use oauth::VaultCredentialStore;
pub use provider::{
    BootstrapError, build_provider_from_entry, create_named_provider, create_provider,
    create_summary_provider, resolve_index_embed_provider,
};
pub use skills::{
    create_embedding_provider, create_skill_matcher, managed_skills_dir, plugins_dir,
};

use std::path::{Path, PathBuf};
use std::sync::Arc;

use std::sync::RwLock;
use std::time::Duration;

use tokio::sync::watch;
use zeph_llm::any::AnyProvider;
use zeph_llm::provider::LlmProvider;
use zeph_memory::GraphStore;
use zeph_memory::QdrantOps;
use zeph_memory::semantic::SemanticMemory;
use zeph_skills::loader::SkillMeta;
use zeph_skills::matcher::SkillMatcherBackend;
use zeph_skills::registry::SkillRegistry;
use zeph_skills::watcher::{SkillEvent, SkillWatcher};

use url::Url;
use zeph_config::VaultBackend;
use zeph_core::config::{Config, SecretResolver};
use zeph_core::config_watcher::{ConfigEvent, ConfigWatcher};
use zeph_core::vault::EnvVaultProvider;
use zeph_core::vault::{AgeVaultProvider, Secret, VaultProvider};

/// Walk up from `$PWD` and return the first ancestor directory that contains a `.git` entry.
///
/// Returns `None` when the current directory is not inside a git repository.
pub fn find_repo_root() -> Option<std::path::PathBuf> {
    let mut dir = std::env::current_dir().ok()?;
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Return `true` if the Qdrant URL points to a local development instance.
///
/// Used to decide whether to emit a warning about a missing API key — local instances
/// typically do not require authentication.
fn is_qdrant_localhost(url: &str) -> bool {
    let host = Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned));
    // `url::Url::host_str()` preserves IPv6 brackets: `http://[::1]:6334` → `"[::1]"`.
    matches!(
        host.as_deref(),
        Some("127.0.0.1" | "localhost" | "[::1]" | "0.0.0.0" | "host.docker.internal")
    )
}

/// Build the shared production [`QdrantOps`] client from resolved config, or `None` when
/// `vector_backend` is not `Qdrant`.
///
/// Applies `memory.qdrant_timeout_secs` via [`QdrantOps::with_timeout`] — this is the single
/// site the `AppBuilder::new` bootstrap path uses, so every subsystem constructed through
/// `SemanticMemory::with_qdrant_ops` shares the operator-configured per-call timeout.
///
/// # Errors
///
/// Returns [`BootstrapError::Provider`] if `qdrant_url` fails to parse.
fn build_qdrant_ops(config: &Config) -> Result<Option<QdrantOps>, BootstrapError> {
    match config.memory.vector_backend {
        zeph_core::config::VectorBackend::Qdrant => {
            let api_key_str = config.memory.qdrant_api_key.as_ref().map(Secret::expose);
            if api_key_str.unwrap_or("").trim().is_empty()
                && !is_qdrant_localhost(&config.memory.qdrant_url)
            {
                tracing::warn!(
                    url = %config.memory.qdrant_url,
                    "qdrant_api_key is not set for non-localhost Qdrant — \
                     set ZEPH_QDRANT_API_KEY in the vault to authenticate"
                );
            }
            let ops = QdrantOps::new(&config.memory.qdrant_url, api_key_str)
                .map_err(|e| {
                    BootstrapError::Provider(format!(
                        "invalid qdrant_url '{}': {e}",
                        config.memory.qdrant_url
                    ))
                })?
                .with_timeout(Duration::from_secs(config.memory.qdrant_timeout_secs));
            Ok(Some(ops))
        }
        _ => Ok(None),
    }
}

/// Top-level builder that owns all runtime dependencies resolved at startup.
///
/// Call [`AppBuilder::new`] to load config, resolve secrets, and connect Qdrant.
/// Then call the individual `build_*` methods to construct subsystems. This staged
/// construction lets binaries (CLI, TUI, daemon, bare mode) share bootstrap logic
/// while selecting only the subsystems they need.
pub struct AppBuilder {
    config: Config,
    config_path: PathBuf,
    #[cfg_attr(
        not(any(feature = "acp", feature = "a2a", feature = "session")),
        expect(
            dead_code,
            reason = "ACP, A2A, and the session server use this provider to resolve credentials."
        )
    )]
    vault: Box<dyn VaultProvider>,
    /// Present when the vault backend is `age`. Used to pass to `create_mcp_manager_with_vault`
    /// for OAuth credential persistence across sessions.
    age_vault: Option<Arc<RwLock<AgeVaultProvider>>>,
    qdrant_ops: Option<QdrantOps>,
    /// Overlay resolved from installed plugins at startup. Available for TUI and CLI diagnostics.
    #[expect(
        dead_code,
        reason = "The resolved overlay is retained for the CLI and TUI diagnostic surface."
    )]
    resolved_overlay: zeph_plugins::ResolvedOverlay,
    /// PAAC secret mask registry, populated during `resolve_secrets_masked` when
    /// `security.content_isolation.secret_masking.enabled = true`. `None` when disabled.
    secret_registry: Option<Arc<zeph_sanitizer::secret_mask::SecretMaskRegistry>>,
    /// Calls made by providers this builder hands to subsystems; agents charge them.
    usage_queue: zeph_core::UsageQueue,
}

/// CLI-level vault arguments parsed from flags and config before the vault provider is constructed.
///
/// Collects the three knobs an operator can override: which backend to use, the path to the
/// age identity key, and the path to the age vault file. Falls back to `config.vault.backend`
/// (default [`VaultBackend::Age`]) when no `--vault`/`ZEPH_VAULT_BACKEND` override is given.
#[derive(Debug)]
pub struct VaultArgs {
    /// Which secret backend to instantiate. Defaults to [`VaultBackend::Age`].
    pub backend: VaultBackend,
    /// Path to the age identity key file (`--vault-key`). Required when `backend = age`.
    pub key_path: Option<String>,
    /// Path to the age-encrypted vault file (`--vault-path`). Required when `backend = age`.
    pub vault_path: Option<String>,
}

/// Filesystem watchers and their associated reload receivers.
///
/// Produced by [`AppBuilder::build_watchers`]. Each receiver delivers [`SkillEvent`] or
/// [`ConfigEvent`] messages when the watcher detects changes on disk. Pass the bundle to the
/// agent or runner that needs hot-reload; use [`WatcherBundle::empty`] in bare/test mode to
/// skip all filesystem monitoring.
pub struct WatcherBundle {
    /// Watches skill directories for additions/changes/deletions. `None` when unavailable.
    pub skill_watcher: Option<SkillWatcher>,
    /// Receives skill change events from the watcher (or a dead channel in bare mode).
    pub skill_reload_rx: zeph_core::instrumented_channel::InstrumentedReceiver<SkillEvent>,
    /// Watches the config file for in-place edits. `None` when unavailable.
    pub config_watcher: Option<ConfigWatcher>,
    /// Receives config change events from the watcher (or a dead channel in bare mode).
    pub config_reload_rx: zeph_core::instrumented_channel::InstrumentedReceiver<ConfigEvent>,
}

impl WatcherBundle {
    /// Create a bundle with no watchers. Used in `--bare` mode.
    pub fn empty() -> Self {
        use zeph_core::instrumented_channel::instrumented_channel;
        let (_, skill_reload_rx) = instrumented_channel(1, "skill_reload_rx_bare");
        let (_, config_reload_rx) = instrumented_channel(1, "config_reload_rx_bare");
        Self {
            skill_watcher: None,
            skill_reload_rx,
            config_watcher: None,
            config_reload_rx,
        }
    }
}

impl AppBuilder {
    /// Resolve config, load it, create vault, resolve secrets.
    ///
    /// CLI-provided overrides take priority over environment variables and config.
    ///
    /// `safe_mode` disables plugin auto-update and plugin config overlay for this
    /// session (troubleshooting isolation, see `--safe-mode`/`ZEPH_SAFE_MODE`).
    /// Callers resolve `flag || env` before calling; `Config::load` above already
    /// applies the `ZEPH_SAFE_MODE` env overlay, so the two signals are OR'd
    /// together into `config.cli.safe_mode` rather than one silently overriding
    /// the other.
    ///
    /// `no_mcp_media` forces MCP image passthrough off for this session
    /// (`--no-mcp-media`, spec-072). OR'd into `config.cli.no_mcp_media` the same way as
    /// `safe_mode` above (no env overlay for this flag — CLI-only), so every entry point
    /// that builds its `McpToolExecutor` from `app.config()` (runner, daemon, ACP) reads a
    /// single, correctly-populated source of truth instead of each needing its own
    /// case-by-case plumbing.
    ///
    /// # Errors
    ///
    /// Returns [`BootstrapError`] if config loading, validation, vault backend parsing,
    /// vault construction, secret resolution, or Qdrant URL parsing fails.
    pub async fn new(
        config_override: Option<&Path>,
        vault_override: Option<&str>,
        vault_key_override: Option<&Path>,
        vault_path_override: Option<&Path>,
        safe_mode: bool,
        no_mcp_media: bool,
    ) -> Result<Self, BootstrapError> {
        let config_path = resolve_config_path(config_override);
        let mut config = Config::load(&config_path)?;
        config.cli.safe_mode |= safe_mode;
        config.cli.no_mcp_media |= no_mcp_media;
        config.validate()?;
        config.llm.check_legacy_format()?;

        let vault_args = parse_vault_args(
            &config,
            vault_override,
            vault_key_override,
            vault_path_override,
        )
        .map_err(BootstrapError::Provider)?;
        let (vault, age_vault): (
            Box<dyn VaultProvider>,
            Option<Arc<RwLock<AgeVaultProvider>>>,
        ) = match vault_args.backend {
            VaultBackend::Env => (Box::new(EnvVaultProvider), None),
            VaultBackend::Age => {
                let key = vault_args.key_path.ok_or_else(|| {
                    BootstrapError::Provider("--vault-key required for age backend".into())
                })?;
                let path = vault_args.vault_path.ok_or_else(|| {
                    BootstrapError::Provider("--vault-path required for age backend".into())
                })?;
                let provider = AgeVaultProvider::load_async(Path::new(&key), Path::new(&path))
                    .await
                    .map_err(BootstrapError::VaultInit)?;
                let arc = Arc::new(RwLock::new(provider));
                let boxed: Box<dyn VaultProvider> =
                    Box::new(zeph_core::vault::ArcAgeVaultProvider(Arc::clone(&arc)));
                (boxed, Some(arc))
            }
            VaultBackend::Keyring => {
                return Err(BootstrapError::Provider(
                    "keyring vault backend is not yet implemented".into(),
                ));
            }
            _ => {
                return Err(BootstrapError::Provider("unsupported vault backend".into()));
            }
        };

        let secret_registry = config
            .security
            .content_isolation
            .secret_masking
            .enabled
            .then(|| Arc::new(zeph_sanitizer::secret_mask::SecretMaskRegistry::new()));
        config
            .resolve_secrets_masked(vault.as_ref(), secret_registry.as_ref())
            .await?;

        let resolved_overlay = if config.cli.safe_mode {
            zeph_plugins::ResolvedOverlay::default()
        } else {
            run_plugin_auto_updates(&config).await;
            zeph_plugins::apply_plugin_config_overlays(&mut config, &plugins_dir())
                .map_err(|e| BootstrapError::Provider(format!("plugin overlay merge: {e}")))?
        };

        let qdrant_ops = build_qdrant_ops(&config)?;

        Ok(Self {
            config,
            config_path,
            vault,
            age_vault,
            qdrant_ops,
            resolved_overlay,
            secret_registry,
            usage_queue: zeph_core::UsageQueue::default(),
        })
    }

    /// Return the shared PAAC secret mask registry, when secret masking is enabled.
    ///
    /// The same `Arc` is shared across the outbound LLM masking boundary and the
    /// tool-dispatch unmasking boundary, so all secrets registered during vault resolution
    /// are visible everywhere the registry is passed.
    pub fn secret_registry(&self) -> Option<Arc<zeph_sanitizer::secret_mask::SecretMaskRegistry>> {
        self.secret_registry.clone()
    }

    /// Return the `QdrantOps` client if the vector backend is Qdrant.
    ///
    /// `None` when the config selects the `sqlite` vector backend.
    pub fn qdrant_ops(&self) -> Option<&QdrantOps> {
        self.qdrant_ops.as_ref()
    }

    /// Return an immutable reference to the fully-resolved runtime config.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Return a mutable reference to the runtime config.
    ///
    /// Use sparingly — most callers should read config immutably. Mutation is intended for
    /// one-time pre-build overrides (e.g. injecting test values or CLI flag overrides).
    pub fn config_mut(&mut self) -> &mut Config {
        &mut self.config
    }

    /// Return the path from which the config was loaded.
    ///
    /// Useful for status output and for setting up the config-file watcher.
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Returns the plugin config overlay resolved at startup.
    #[expect(
        dead_code,
        reason = "The overlay accessor is retained for diagnostic consumers outside the current binary path."
    )]
    pub fn resolved_overlay(&self) -> &zeph_plugins::ResolvedOverlay {
        &self.resolved_overlay
    }

    /// Returns the vault provider used for secret resolution.
    #[cfg(any(feature = "acp", feature = "a2a", feature = "session"))]
    pub fn vault(&self) -> &dyn VaultProvider {
        self.vault.as_ref()
    }

    /// Returns the shared age vault, if the backend is `age`.
    ///
    /// Pass this to `create_mcp_manager_with_vault` so OAuth tokens are persisted
    /// across sessions.
    pub fn age_vault_arc(&self) -> Option<&Arc<RwLock<AgeVaultProvider>>> {
        self.age_vault.as_ref()
    }

    /// # Errors
    ///
    /// Returns [`BootstrapError`] if provider creation or health check fails.
    pub async fn build_provider(
        &self,
    ) -> Result<
        (
            AnyProvider,
            zeph_llm::status::StatusSender,
            zeph_llm::status::StatusReceiver,
        ),
        BootstrapError,
    > {
        let mut provider = create_provider(&self.config)?;

        let (status_tx, status_rx) =
            zeph_llm::status::status_channel(zeph_llm::status::StatusSource::Agent);
        provider.set_status_tx(status_tx.with_source(zeph_llm::status::StatusSource::Provider));

        health_check(&provider).await;

        if let AnyProvider::Ollama(ref mut ollama) = provider {
            match ollama.fetch_model_info().await {
                Ok(info) => {
                    if let Some(ctx) = info.context_length {
                        ollama.set_context_window(ctx);
                        tracing::info!(
                            context_window = ctx,
                            "detected Ollama model context window"
                        );
                    }
                    let vision_capable = info.supports_vision();
                    ollama.set_vision_capable(vision_capable);
                    tracing::info!(vision_capable, "detected Ollama model vision capability");
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "failed to fetch Ollama model info; vision support assumed unavailable"
                    );
                }
            }
        }

        if let Some(ctx) = provider.context_window()
            && !matches!(provider, AnyProvider::Ollama(_))
        {
            tracing::info!(context_window = ctx, "detected provider context window");
        }

        Ok((provider, status_tx, status_rx))
    }

    /// Compute the effective context-budget token count for the given provider.
    ///
    /// When `memory.auto_budget = true` and `context_budget_tokens = 0`, the provider's
    /// reported context window is used directly. Falls back to `128 000` tokens when the
    /// window cannot be determined, to guarantee that compaction fires rather than being
    /// silently skipped.
    pub fn auto_budget_tokens(&self, provider: &AnyProvider) -> usize {
        let (tokens, source) =
            zeph_core::agent::resolve_context_budget_tokens(&self.config, provider);
        match source {
            zeph_core::agent::ContextBudgetSource::AutoDetected(ctx_size) => {
                tracing::info!(model_context = ctx_size, "auto-configured context budget");
            }
            zeph_core::agent::ContextBudgetSource::Fallback => {
                tracing::warn!(
                    "context_budget_tokens resolved to 0 — using fallback of 128000 tokens to ensure compaction runs"
                );
            }
            zeph_core::agent::ContextBudgetSource::Configured => {}
        }
        tokens
    }

    /// # Errors
    ///
    /// Returns [`BootstrapError`] if `SQLite` cannot be initialized or if `vector_backend = "Qdrant"`
    /// but `qdrant_ops` is `None` (invariant violation — should not happen if `AppBuilder::new`
    /// succeeded).
    #[expect(
        clippy::too_many_lines,
        reason = "build_memory keeps ordered steps together because they share state and control flow"
    )]
    pub async fn build_memory(
        &self,
        provider: &AnyProvider,
        supervisor: &zeph_common::TaskSupervisor,
    ) -> Result<SemanticMemory, BootstrapError> {
        let embed_model = self.embedding_model();
        let memory_provider = self.background_metered(provider.clone());
        // Resolve the database path: prefer database_url (PostgreSQL) over sqlite_path.
        let db_path: &str = self.config.memory.database_url.as_ref().map_or(
            self.config.memory.sqlite_path.as_str(),
            zeph_common::secret::Secret::expose,
        );

        if zeph_db::is_postgres_url(db_path) {
            return Err(BootstrapError::Memory(
                "database_url points to PostgreSQL but binary was compiled with the \
                 sqlite feature. Recompile with --features postgres."
                    .to_string(),
            ));
        }

        let mut memory = match self.config.memory.vector_backend {
            zeph_core::config::VectorBackend::Sqlite => {
                SemanticMemory::with_sqlite_backend_and_pool_size(
                    db_path,
                    memory_provider.clone(),
                    &embed_model,
                    self.config.memory.semantic.vector_weight,
                    self.config.memory.semantic.keyword_weight,
                    self.config.memory.sqlite_pool_size,
                )
                .await
                .map_err(|e| BootstrapError::Memory(e.to_string()))?
            }
            zeph_core::config::VectorBackend::Qdrant => {
                let ops = self
                    .qdrant_ops
                    .as_ref()
                    .ok_or_else(|| {
                        BootstrapError::Memory(
                            "qdrant_ops must be Some when vector_backend = Qdrant".into(),
                        )
                    })?
                    .clone();
                SemanticMemory::with_qdrant_ops(
                    db_path,
                    ops,
                    memory_provider.clone(),
                    &embed_model,
                    self.config.memory.semantic.vector_weight,
                    self.config.memory.semantic.keyword_weight,
                    self.config.memory.sqlite_pool_size,
                )
                .await
                .map_err(|e| BootstrapError::Memory(e.to_string()))?
            }
            _ => SemanticMemory::with_sqlite_backend_and_pool_size(
                db_path,
                memory_provider.clone(),
                &embed_model,
                self.config.memory.semantic.vector_weight,
                self.config.memory.semantic.keyword_weight,
                self.config.memory.sqlite_pool_size,
            )
            .await
            .map_err(|e| BootstrapError::Memory(e.to_string()))?,
        };

        memory = memory.with_ranking_options(
            self.config.memory.semantic.temporal_decay_enabled.into(),
            self.config.memory.semantic.temporal_decay_half_life_days,
            self.config.memory.semantic.mmr_enabled.into(),
            self.config.memory.semantic.mmr_lambda,
        );

        memory = memory.with_importance_options(
            self.config.memory.semantic.importance_enabled.into(),
            self.config.memory.semantic.importance_weight.get(),
        );

        memory = memory.with_retrieval_options(
            self.config.memory.retrieval.depth,
            &self.config.memory.retrieval.search_prompt_template,
        );

        memory = memory.with_query_bias(
            self.config.memory.retrieval.query_bias_correction.into(),
            self.config.memory.retrieval.query_bias_profile_weight.get(),
            self.config.memory.retrieval.query_bias_centroid_ttl_secs,
        );

        memory = memory.with_hebbian(
            self.config.memory.hebbian.enabled.into(),
            self.config.memory.hebbian.hebbian_lr,
        );

        memory = memory.with_hebbian_spread(self.build_hela_runtime());

        if self.config.memory.graph.query_sensitive_cost {
            memory = memory.with_query_sensitive_cost(true);
        }

        if self.config.memory.semantic.enabled && memory.is_vector_store_connected().await {
            tracing::info!("semantic memory enabled, vector store connected");
        }

        if self.config.memory.graph.enabled {
            memory = self.attach_graph_stores(memory, db_path).await?;
        }

        // Build the dedicated embed provider before attach_reasoning_memory so the
        // Qdrant collection probe uses it. The primary router excludes embed-only entries
        // (build_all_pool_providers skips `embed = true`), so passing only `provider`
        // here would fail the probe with "no providers available" (#3375).
        let embed_provider = self.build_memory_embed_provider();
        memory = self
            .attach_reasoning_memory(memory, provider, embed_provider.as_ref())
            .await;

        if self.config.memory.admission.enabled {
            memory = memory.with_admission_control(self.build_admission_control());
        }

        if self.config.memory.quality_gate.enabled {
            let gate = Arc::new(self.build_quality_gate(&memory));
            memory = memory.with_quality_gate(gate);
            tracing::info!("write quality gate enabled");
        }

        if let Some(ep) = embed_provider {
            memory = memory.with_embedding_provider(ep);
        }

        memory =
            memory.with_key_facts_dedup_threshold(self.config.memory.key_facts_dedup_threshold);

        if let Some(logger) = self.build_retrieval_failure_logger(memory.sqlite(), supervisor) {
            memory = memory.with_retrieval_failure_logger(logger);
        }

        memory =
            memory.with_summarization_timeout(self.config.memory.summarization_llm_timeout_secs);

        memory = memory.with_embed_timeout(self.config.memory.semantic.embed_timeout_secs);

        memory = self.attach_five_signal(memory);

        Ok(memory)
    }

    fn build_retrieval_failure_logger(
        &self,
        sqlite: &zeph_memory::store::SqliteStore,
        supervisor: &zeph_common::TaskSupervisor,
    ) -> Option<zeph_memory::RetrievalFailureLogger> {
        if !self.config.memory.retrieval_failures.enabled {
            return None;
        }
        let rf_cfg = &self.config.memory.retrieval_failures;
        let logger = zeph_memory::RetrievalFailureLogger::new(
            sqlite.clone(),
            rf_cfg.channel_capacity,
            rf_cfg.batch_size,
            std::time::Duration::from_millis(rf_cfg.flush_interval_ms),
            rf_cfg.retention_days,
            supervisor,
        );
        tracing::info!("retrieval failure logging enabled");
        Some(logger)
    }

    /// Attach `GraphStore` and optionally `ExperienceStore` to the in-progress `SemanticMemory`.
    ///
    /// Opens a dedicated pool for graph operations to prevent pool starvation from community
    /// detection and spreading activation. When `experience.enabled`, the pool is shared with
    /// `ExperienceStore` (both are DB-maintenance workloads on graph tables).
    ///
    /// # Errors
    ///
    /// Returns [`BootstrapError::Memory`] if the pool cannot be opened.
    async fn attach_graph_stores(
        &self,
        memory: SemanticMemory,
        db_path: &str,
    ) -> Result<SemanticMemory, BootstrapError> {
        // Open a dedicated pool — community detection can saturate the shared message pool
        // (pool_size=5), causing pool.acquire() cancellation and semaphore drift in sqlx 0.8.
        let graph_pool = zeph_db::DbConfig {
            url: db_path.to_string(),
            pool_size: self.config.memory.graph.pool_size,
        }
        .connect()
        .await
        .map_err(|e| BootstrapError::Memory(e.to_string()))?;

        // Clone the pool so ExperienceStore can share it when enabled.
        // sqlx Pool is cheaply cloneable (internally Arc-backed).
        let store = Arc::new(
            GraphStore::new(graph_pool.clone()).with_benna_rates(
                self.config
                    .memory
                    .graph
                    .spreading_activation
                    .benna_fast_rate
                    .get(),
                self.config
                    .memory
                    .graph
                    .spreading_activation
                    .benna_slow_rate
                    .get(),
            ),
        );
        let mut memory = memory.with_graph_store(store);
        tracing::info!(
            pool_size = self.config.memory.graph.pool_size,
            "graph memory enabled, GraphStore attached with dedicated pool"
        );

        if self.config.memory.graph.experience.enabled {
            let exp_store = Arc::new(zeph_memory::ExperienceStore::new(graph_pool));
            memory = memory.with_experience_store(exp_store);
            let exp_cfg = &self.config.memory.graph.experience;
            tracing::info!(
                evolution_sweep_enabled = exp_cfg.evolution_sweep_enabled,
                evolution_sweep_interval = exp_cfg.evolution_sweep_interval,
                confidence_prune_threshold = exp_cfg.confidence_prune_threshold,
                "experience memory enabled",
            );
        }

        Ok(memory)
    }

    /// Attach [`zeph_memory::ReasoningMemory`] to the `SemanticMemory` when `memory.reasoning.enabled`.
    ///
    /// Uses the main `SQLite` pool from `SemanticMemory` so no additional pool is needed.
    /// When Qdrant is configured, the `QdrantOps` is cloned and passed as the vector store
    /// for embedding-similarity retrieval. The `reasoning_strategies` collection is created
    /// at startup with the correct vector dimension probed from `embed_provider` when present,
    /// falling back to `provider`. The dedicated embed provider must be passed here because the
    /// primary router excludes `embed = true` pool entries and cannot produce embeddings (#3375).
    pub async fn attach_reasoning_memory(
        &self,
        memory: SemanticMemory,
        provider: &AnyProvider,
        embed_provider: Option<&AnyProvider>,
    ) -> SemanticMemory {
        if !self.config.memory.reasoning.enabled {
            return memory;
        }

        let pool = memory.sqlite().pool().clone();

        // Wire Qdrant vector store when available so retrieval is live (C1 fix).
        let vector_store: Option<std::sync::Arc<dyn zeph_memory::VectorStore>> = if let Some(ops) =
            &self.qdrant_ops
        {
            let ops_arc: std::sync::Arc<dyn zeph_memory::VectorStore> = Arc::new(ops.clone());

            // Use the dedicated embed provider for the dimension probe when available.
            // The primary router skips embed-only pool entries, so it cannot produce
            // embeddings when the config uses a separate embedder (#3375).
            let probe_provider = embed_provider.unwrap_or(provider);

            // Ensure the reasoning_strategies collection exists with the correct vector size.
            // Best-effort: a failure here is logged and Qdrant falls back to SQLite-only mode.
            if probe_provider.supports_embeddings() {
                match zeph_memory::probe_vector_size(probe_provider.embed("dimension probe"), None)
                    .await
                {
                    Ok(vector_size) => {
                        if let Err(e) = ops
                            .ensure_collection(
                                zeph_memory::reasoning::REASONING_COLLECTION,
                                vector_size,
                            )
                            .await
                        {
                            tracing::warn!(
                                error = %e,
                                collection = zeph_memory::reasoning::REASONING_COLLECTION,
                                "reasoning: ensure_collection failed — Qdrant retrieval disabled"
                            );
                        } else {
                            tracing::info!(
                                collection = zeph_memory::reasoning::REASONING_COLLECTION,
                                vector_size,
                                "reasoning: Qdrant collection ready"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "reasoning: embed probe failed — cannot ensure Qdrant collection"
                        );
                    }
                }
            }

            Some(ops_arc)
        } else {
            None
        };

        let reasoning = Arc::new(zeph_memory::ReasoningMemory::new(pool, vector_store));
        let mem = memory.with_reasoning(reasoning);
        tracing::info!(
            qdrant_wired = self.qdrant_ops.is_some(),
            "reasoning bank enabled, ReasoningMemory attached"
        );
        mem
    }

    /// Attach [`zeph_memory::five_signal::FiveSignalRuntime`] when `memory.five_signal.enabled`.
    ///
    /// When `memory.graph` is disabled, the causal-distance signal is effectively zero for every
    /// fact (no edges to traverse). The runtime is still created so the other four signals work.
    fn attach_five_signal(&self, memory: SemanticMemory) -> SemanticMemory {
        if !self.config.memory.five_signal.enabled {
            return memory;
        }

        let main_pool = memory.sqlite().pool().clone();

        let graph_store = if let Some(gs) = memory.graph_store.clone() {
            gs
        } else {
            tracing::warn!(
                "five_signal enabled but memory.graph is disabled — causal signal will be 0"
            );
            // Use the main pool as a stand-in; BFS will find no edges, producing score 0.
            Arc::new(zeph_memory::GraphStore::new(main_pool.clone()))
        };

        let session_start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        let session_id = uuid::Uuid::new_v4().to_string();
        let runtime = Arc::new(zeph_memory::five_signal::FiveSignalRuntime::new(
            self.config.memory.five_signal.clone(),
            main_pool,
            graph_store,
            None, // qdrant: passed via EmbeddingStore if available — see build_memory for full wiring
            session_start,
            session_id,
        ));

        tracing::info!(
            w_recency = %self.config.memory.five_signal.w_recency,
            w_relevance = %self.config.memory.five_signal.w_relevance,
            w_frequency = %self.config.memory.five_signal.w_frequency,
            w_causal = %self.config.memory.five_signal.w_causal,
            w_novelty = %self.config.memory.five_signal.w_novelty,
            "five-signal SYNAPSE retrieval enabled"
        );

        memory.with_five_signal(runtime)
    }

    /// The queue the providers built for subsystems report into. Every agent attaches it with
    /// `Agent::with_usage_queue`, or those calls are not billed.
    pub(crate) fn usage_queue(&self) -> zeph_core::UsageQueue {
        self.usage_queue.clone()
    }

    /// Meter a provider handed to a subsystem that does not bill its own calls.
    pub(crate) fn background_metered(&self, provider: AnyProvider) -> AnyProvider {
        self.usage_queue
            .meter(provider, zeph_memory::UsageSource::Background)
    }

    /// Build a minimal ephemeral memory for bare mode.
    ///
    /// Uses an in-process `SQLite` `:memory:` database with no Qdrant, no graph store,
    /// and no admission control. Avoids all file-system and network I/O at startup.
    pub async fn build_bare_memory(
        &self,
        provider: &AnyProvider,
    ) -> Result<SemanticMemory, BootstrapError> {
        let embed_model = self.embedding_model();
        SemanticMemory::with_sqlite_backend_and_pool_size(
            ":memory:",
            self.background_metered(provider.clone()),
            &embed_model,
            self.config.memory.semantic.vector_weight,
            self.config.memory.semantic.keyword_weight,
            1,
        )
        .await
        .map_err(|e| BootstrapError::Memory(e.to_string()))
    }

    /// Resolve the project's dedicated embedding provider (`[[llm.providers]]` entry with
    /// `embed = true`, referenced by `memory.semantic.embedding_provider`), distinct from the
    /// primary/chat provider. Returns `None` when unconfigured or resolution fails, in which case
    /// callers fall back to the primary provider.
    ///
    /// Shared by memory backfill and `zeph knowledge ingest`'s notes sink (#5444) — both need
    /// embedding-shaped work routed to an embedding-appropriate provider rather than whatever
    /// chat provider `build_provider()` returns.
    pub(crate) fn build_memory_embed_provider(&self) -> Option<AnyProvider> {
        let name = self
            .config
            .memory
            .semantic
            .embedding_provider
            .as_ref()
            .and_then(|p| p.as_non_empty())?;

        match create_named_provider(name, &self.config) {
            Ok(ep) => {
                tracing::info!(provider = %name, "Using dedicated embed provider");
                Some(ep)
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "Memory embedding_provider resolution failed — main provider will be used"
                );
                None
            }
        }
    }
}

/// Spawn a background task that backfills missing embeddings.
///
/// Fire-and-forget: the caller does not need to await the returned handle.
/// The task runs for at most `timeout_secs` seconds.
///
/// # Errors
///
/// The returned `JoinHandle` resolves to `()` — errors are logged internally.
pub fn spawn_embed_backfill(
    memory: Arc<SemanticMemory>,
    timeout_secs: u64,
    progress_tx: Option<
        tokio::sync::watch::Sender<Option<zeph_memory::semantic::BackfillProgress>>,
    >,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // EXEMPT(#5143): returns JoinHandle by documented public contract; doc-test depends on this signature
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            memory.embed_missing(progress_tx.clone()),
        )
        .await;
        match result {
            Ok(Ok(n)) if n > 0 => tracing::info!("backfilled {n} missing embedding(s)"),
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!("embed_missing failed: {e:#}"),
            Err(_) => tracing::warn!("embed_missing timed out after {timeout_secs}s"),
        }
        // Ensure progress signals done on timeout/error.
        if let Some(tx) = progress_tx {
            let _ = tx.send(None);
        }
    })
}

impl AppBuilder {
    fn build_admission_control(&self) -> zeph_memory::AdmissionControl {
        let w = &self.config.memory.admission.weights;
        let weights = zeph_memory::AdmissionWeights {
            future_utility: w.future_utility,
            factual_confidence: w.factual_confidence,
            semantic_novelty: w.semantic_novelty,
            temporal_recency: w.temporal_recency,
            content_type_prior: w.content_type_prior,
            goal_utility: w.goal_utility,
        };
        let mut control = zeph_memory::AdmissionControl::new(
            self.config.memory.admission.threshold.get(),
            self.config.memory.admission.fast_path_margin.get(),
            weights,
        )
        .with_embed_timeout(self.config.memory.semantic.embed_timeout_secs);
        if !self.config.memory.admission.admission_provider.is_empty() {
            match create_named_provider(
                &self.config.memory.admission.admission_provider,
                &self.config,
            ) {
                Ok(p) => {
                    tracing::info!(
                        provider = %p.name(),
                        "A-MAC admission provider configured"
                    );
                    control = control.with_provider(self.background_metered(p));
                }
                Err(e) => {
                    tracing::warn!(
                        provider = %self.config.memory.admission.admission_provider,
                        error = %e,
                        "A-MAC admission provider resolution failed — embed provider will be used as fallback"
                    );
                    // intentionally no .with_provider() — evaluate() will use fallback embed provider
                }
            }
        }

        if self.config.memory.admission.goal_conditioned_write {
            let goal_provider = if self
                .config
                .memory
                .admission
                .goal_utility_provider
                .is_empty()
            {
                None
            } else {
                match create_named_provider(
                    &self.config.memory.admission.goal_utility_provider,
                    &self.config,
                ) {
                    Ok(p) => Some(self.background_metered(p)),
                    Err(e) => {
                        tracing::warn!(
                            provider = %self.config.memory.admission.goal_utility_provider,
                            error = %e,
                            "goal_utility_provider not found, LLM refinement disabled"
                        );
                        None
                    }
                }
            };
            control = control.with_goal_gate(zeph_memory::GoalGateConfig {
                threshold: self.config.memory.admission.goal_utility_threshold,
                provider: goal_provider,
                weight: self.config.memory.admission.goal_utility_weight,
            });
            tracing::info!(
                threshold = self.config.memory.admission.goal_utility_threshold,
                weight = self.config.memory.admission.goal_utility_weight,
                "A-MAC: goal-conditioned write gate enabled"
            );
        }

        if self.config.memory.admission.admission_strategy == zeph_config::AdmissionStrategy::Rl {
            tracing::warn!(
                "admission_strategy = \"rl\" is configured but the RL model is not yet wired \
                 into the admission path — falling back to heuristic. The training write path \
                 (record_admission_training/save_rl_weights) also has no production caller yet, \
                 so no training data is being collected. See #2416/#5543."
            );
        }

        tracing::info!(
            threshold = self.config.memory.admission.threshold.get(),
            "A-MAC admission control enabled"
        );
        control
    }

    fn build_quality_gate(
        &self,
        memory: &SemanticMemory,
    ) -> zeph_memory::quality_gate::QualityGate {
        let qg_cfg = &self.config.memory.quality_gate;
        let runtime_cfg = zeph_memory::quality_gate::QualityGateConfig {
            enabled: qg_cfg.enabled,
            threshold: qg_cfg.threshold,
            recent_window: qg_cfg.recent_window,
            contradiction_grace_seconds: qg_cfg.contradiction_grace_seconds,
            information_value_weight: qg_cfg.information_value_weight,
            reference_completeness_weight: qg_cfg.reference_completeness_weight,
            contradiction_weight: qg_cfg.contradiction_weight,
            rejection_rate_alarm_ratio: qg_cfg.rejection_rate_alarm_ratio,
            llm_timeout_ms: qg_cfg.llm_timeout_ms,
            llm_weight: qg_cfg.llm_weight,
            reference_check_lang_en: qg_cfg.reference_check_lang_en,
        };
        let mut gate = zeph_memory::quality_gate::QualityGate::new(runtime_cfg)
            .with_embed_timeout(self.config.memory.semantic.embed_timeout_secs);

        if let Some(ref gs) = memory.graph_store {
            gate = gate.with_graph_store(gs.clone());
        }

        if !qg_cfg.quality_gate_provider.is_empty() {
            match create_named_provider(qg_cfg.quality_gate_provider.as_str(), &self.config) {
                Ok(p) => {
                    gate = gate.with_llm_provider(self.background_metered(p));
                    tracing::info!(
                        provider = %qg_cfg.quality_gate_provider,
                        "write quality gate: LLM scoring enabled"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        provider = %qg_cfg.quality_gate_provider,
                        "write quality gate: LLM provider resolution failed, rule-based only: {e:#}"
                    );
                }
            }
        }
        gate
    }

    pub async fn build_skill_matcher(
        &self,
        provider: &AnyProvider,
        meta: &[&SkillMeta],
        memory: &SemanticMemory,
    ) -> Option<SkillMatcherBackend> {
        // Use the stable model name derived from the resolved embed provider entry so that
        // `model_has_changed` in `EmbeddingRegistry` does not trigger a collection rebuild on
        // every restart when `effective_embedding_model` returns an unstable or empty string.
        let embed_model = self.config.llm.stable_skill_embedding_model();
        create_skill_matcher(
            &self.config,
            provider,
            meta,
            memory,
            &embed_model,
            self.qdrant_ops.as_ref(),
        )
        .await
    }

    /// Provision bundled skills and load all skill directories into a [`SkillRegistry`].
    ///
    /// Bundled skills are written to the managed skills directory if missing or outdated.
    /// All paths from `skills.paths`, the managed dir, and installed plugins are scanned.
    /// When `skills.trust.scan_on_load = true`, a content scan for injection patterns runs
    /// immediately after loading.
    pub fn build_registry(&self) -> SkillRegistry {
        let managed = managed_skills_dir();
        {
            match zeph_skills::bundled::provision_bundled_skills(&managed) {
                Ok(report) => {
                    if !report.installed.is_empty() {
                        tracing::info!(
                            skills = ?report.installed,
                            "provisioned new bundled skills"
                        );
                    }
                    if !report.updated.is_empty() {
                        tracing::info!(
                            skills = ?report.updated,
                            "updated bundled skills"
                        );
                    }
                    for (name, err) in &report.failed {
                        tracing::warn!(skill = %name, error = %err, "failed to provision bundled skill");
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "bundled skill provisioning failed");
                }
            }
        }

        let skill_paths = self.skill_paths_for_registry();
        let registry = SkillRegistry::load(&skill_paths).with_hub_dirs(std::iter::once(managed));

        if self.config.skills.trust.scan_on_load {
            let findings = registry.scan_loaded();
            if findings.is_empty() {
                tracing::debug!("skill content scan: no injection patterns found");
            } else {
                tracing::warn!(
                    count = findings.len(),
                    "skill content scan complete: {} skill(s) with potential injection patterns",
                    findings.len()
                );
            }
        }

        if self.config.skills.trust.scanner.capability_escalation_check {
            // Build a trust-level mapping from all loaded skill metas.
            // Skills without a trust record default to the configured default_level.
            let default_level = self.config.skills.trust.default_level;
            let trust_levels: Vec<(String, zeph_common::SkillTrustLevel)> = registry
                .all_meta()
                .iter()
                .map(|meta| (meta.name.to_string(), default_level))
                .collect();

            let violations = registry.check_escalations(&trust_levels);
            for v in &violations {
                tracing::warn!(
                    skill = %v.skill_name,
                    denied_tools = ?v.denied_tools,
                    "capability escalation: skill declares tools exceeding its trust level"
                );
            }
            if violations.is_empty() {
                tracing::debug!("capability escalation check: no violations found");
            }
        }

        registry
    }

    /// Populate the skill-trust `SQLite` table for every loaded skill, classifying each by
    /// source kind (`Bundled`/`Hub`/`Local`) against `[skills.trust]`.
    ///
    /// Extracted from the CLI-only bootstrap path (#5920) so `daemon.rs`, `acp.rs`, and
    /// `serve/*` can seed trust rows at construction time too — previously only `runner.rs`
    /// called this, so agents built via those other entry points read an empty trust table
    /// and every skill without a pre-existing row fell back to
    /// `zeph_common::SkillTrustLevel::MISSING_ENTRY_FALLBACK` (`Trusted` — **fail-open**, not
    /// fail-closed: see the constant's own doc comment), silently ignoring the operator's
    /// configured `default_level`/`local_level`/`bundled_level` and letting un-sanitized skill
    /// bodies through with full tool access instead of the operator's intended restriction.
    ///
    /// Existing rows are preserved unless the skill's content hash changed (demoted to
    /// `hash_mismatch_level`) or its source kind changed (adopts the new source kind's initial
    /// level only when it grants *more* trust than the stored level, never overriding an
    /// explicit operator block).
    pub async fn seed_skill_trust_db(&self, all_meta: &[SkillMeta], memory: &SemanticMemory) {
        let trust_cfg = self.config.skills.trust.clone();
        let managed_dir = managed_skills_dir();

        // Step 1: collect all hashes and source classifications in a single spawn_blocking
        // to avoid blocking the async executor with synchronous FS reads.
        // Both compute_skill_hash (std::fs::read) and .bundled marker .exists() are blocking FS calls.
        let dirs: Vec<_> = all_meta.iter().map(|m| m.skill_dir.clone()).collect();
        let managed_dir_clone = managed_dir.clone();
        let bundled_names: std::collections::HashSet<String> =
            zeph_skills::bundled_skill_names().into_iter().collect();
        let per_skill: Vec<(Option<String>, zeph_memory::store::SourceKind)> =
            tokio::task::spawn_blocking(move || {
                dirs.iter()
                    .map(|dir| {
                        let hash = zeph_skills::compute_skill_hash(dir).ok();
                        // .bundled marker is written by bundled.rs for skills shipped with the binary.
                        // The allowlist check prevents a hub-installed skill with a forged .bundled
                        // marker from receiving elevated bundled trust.
                        let source_kind = if dir.starts_with(&managed_dir_clone) {
                            let skill_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
                            let has_marker = dir.join(".bundled").exists();
                            if has_marker && bundled_names.contains(skill_name) {
                                zeph_memory::store::SourceKind::Bundled
                            } else {
                                if has_marker {
                                    tracing::warn!(
                                        skill = %skill_name,
                                        "skill has .bundled marker but is not in the bundled \
                                         skill allowlist — classifying as Hub"
                                    );
                                }
                                zeph_memory::store::SourceKind::Hub
                            }
                        } else {
                            zeph_memory::store::SourceKind::Local
                        };
                        (hash, source_kind)
                    })
                    .collect()
            })
            .await
            .unwrap_or_else(|_| {
                all_meta
                    .iter()
                    .map(|_| (None, zeph_memory::store::SourceKind::Local))
                    .collect()
            });

        // Step 2: async DB calls using pre-computed hashes and source classifications.
        for (meta, (maybe_hash, source_kind)) in all_meta.iter().zip(per_skill.iter()) {
            let source_kind = source_kind.clone();
            let initial_level = match source_kind {
                zeph_memory::store::SourceKind::Bundled => &trust_cfg.bundled_level,
                zeph_memory::store::SourceKind::Local | zeph_memory::store::SourceKind::File => {
                    &trust_cfg.local_level
                }
                _ => &trust_cfg.default_level,
            };
            let Some(current_hash) = maybe_hash else {
                tracing::warn!("failed to compute hash for '{}'", meta.name);
                continue;
            };
            // Check if there's an existing record to handle hash mismatch.
            let existing = memory
                .sqlite()
                .load_skill_trust(meta.name.as_str())
                .await
                .ok()
                .flatten();
            let trust_level = if let Some(ref row) = existing {
                if row.blake3_hash != *current_hash {
                    trust_cfg.hash_mismatch_level
                } else if row.source_kind != source_kind {
                    // source_kind changed (e.g., hub → bundled on upgrade).
                    // Never override an explicit operator block. For active trust levels,
                    // adopt the source-kind initial level when it grants more trust.
                    let stored = row.trust_level;
                    if !stored.is_active() || stored.severity() <= initial_level.severity() {
                        stored
                    } else {
                        *initial_level
                    }
                } else {
                    row.trust_level
                }
            } else {
                *initial_level
            };
            let source_path = meta.skill_dir.to_str();
            if let Err(e) = memory
                .sqlite()
                .upsert_skill_trust(
                    meta.name.as_str(),
                    trust_level,
                    source_kind,
                    None,
                    source_path,
                    current_hash,
                )
                .await
            {
                tracing::warn!("failed to record trust for '{}': {e:#}", meta.name);
            }
        }
    }

    /// Returns per-plugin skill directories expanded via `PluginManager::collect_skill_dirs`.
    ///
    /// Used by [`Self::build_registry`] and by runner/daemon/acp when constructing the agent
    /// via `with_skill_reload`. Every entry points directly at a directory containing `SKILL.md`.
    pub fn skill_paths_for_registry(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self.config.skills.paths.iter().map(PathBuf::from).collect();
        let managed_dir = managed_skills_dir();
        if !paths.contains(&managed_dir) {
            paths.push(managed_dir.clone());
        }
        let plugins_dir = plugins_dir();
        let mgr = zeph_plugins::PluginManager::new(
            plugins_dir,
            managed_dir,
            self.config.mcp.allowed_commands.clone(),
            self.config.tools.shell.allowed_commands.clone(),
        );
        if let Ok(plugin_skill_dirs) = mgr.collect_skill_dirs() {
            for dir in plugin_skill_dirs {
                if !paths.contains(&dir) {
                    paths.push(dir);
                }
            }
        }
        paths
    }

    /// Returns paths for the filesystem watcher: config paths + managed dir + plugins root.
    ///
    /// Passes the plugins root (not per-plugin subdirs) so that skills added by `/plugins add`
    /// after startup are covered by the recursive watcher without re-registration.
    /// Eagerly creates the plugins root directory so [`SkillWatcher::start`] does not fail on a
    /// clean install where no plugins have been installed yet.
    pub fn skill_paths_for_watcher(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self.config.skills.paths.iter().map(PathBuf::from).collect();
        let managed_dir = managed_skills_dir();
        if !paths.contains(&managed_dir) {
            paths.push(managed_dir);
        }
        let plugins_root = plugins_dir();
        let _ = std::fs::create_dir_all(&plugins_root).map_err(|e| {
            tracing::warn!(
                path = %plugins_root.display(),
                error = %e,
                "failed to create plugins directory for watcher; skipping"
            );
        });
        if plugins_root.exists() && !paths.contains(&plugins_root) {
            paths.push(plugins_root);
        }
        paths
    }

    /// Returns a closure that resolves current per-plugin skill directories.
    ///
    /// Pass the returned closure to `AgentBuilder::with_plugin_dirs_supplier` so that
    /// `reload_skills()` picks up plugins installed after agent startup.
    ///
    /// Both `mcp.allowed_commands` and `tools.shell.allowed_commands` are
    /// captured by value at construction time. If the operator reloads
    /// config at runtime, this supplier must be rebuilt.
    pub fn plugin_dirs_supplier(
        &self,
    ) -> impl Fn() -> Vec<std::path::PathBuf> + Send + Sync + 'static {
        let plugins_dir = plugins_dir();
        let managed_dir = managed_skills_dir();
        let mcp_allowed = self.config.mcp.allowed_commands.clone();
        let base_shell_allowed = self.config.tools.shell.allowed_commands.clone();
        move || {
            let mgr = zeph_plugins::PluginManager::new(
                plugins_dir.clone(),
                managed_dir.clone(),
                mcp_allowed.clone(),
                base_shell_allowed.clone(),
            );
            mgr.collect_skill_dirs().unwrap_or_default()
        }
    }

    /// Return the managed skills directory path.
    ///
    /// This is the directory where bundled and plugin-installed skills are written by Zeph
    /// itself. It is always included in the skill watcher and registry paths.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "External bootstrap consumers use this helper to locate managed skills"
        )
    )]
    pub fn managed_skills_dir() -> PathBuf {
        managed_skills_dir()
    }

    /// Start filesystem watchers for skill directories and the config file.
    ///
    /// Returns a [`WatcherBundle`] containing the watchers and their reload receivers.
    /// On failure to start a watcher (e.g. inotify limit exceeded), it is omitted and a
    /// warning is logged — the agent continues without hot-reload for that subsystem.
    pub fn build_watchers(&self, supervisor: &Arc<zeph_common::TaskSupervisor>) -> WatcherBundle {
        use zeph_core::instrumented_channel::instrumented_channel;

        let skill_paths = self.skill_paths_for_watcher();
        let (skill_tx, skill_reload_rx) = instrumented_channel(4, "skill_reload_rx");
        let skill_watcher =
            match SkillWatcher::start(&skill_paths, skill_tx.into_inner(), supervisor) {
                Ok(w) => {
                    tracing::info!("skill watcher started");
                    Some(w)
                }
                Err(e) => {
                    tracing::warn!("skill watcher unavailable: {e:#}");
                    None
                }
            };

        let (config_tx, config_reload_rx) = instrumented_channel(4, "config_reload_rx");
        let config_watcher =
            match ConfigWatcher::start(&self.config_path, config_tx.into_inner(), supervisor) {
                Ok(w) => {
                    tracing::info!("config watcher started");
                    Some(w)
                }
                Err(e) => {
                    tracing::warn!("config watcher unavailable: {e:#}");
                    None
                }
            };

        WatcherBundle {
            skill_watcher,
            skill_reload_rx,
            config_watcher,
            config_reload_rx,
        }
    }

    /// Create a shutdown signal pair.
    ///
    /// The sender is held by the signal handler; the receiver is distributed to every
    /// subsystem that should exit cleanly when the agent shuts down.
    pub fn build_shutdown() -> (watch::Sender<bool>, watch::Receiver<bool>) {
        watch::channel(false)
    }

    /// Return the effective embedding model name for this config.
    ///
    /// Delegates to [`zeph_config::LlmConfig::effective_embedding_model`] and is the canonical source for the
    /// model name passed to skill matchers, memory backends, and the embed backfill task.
    pub fn embedding_model(&self) -> String {
        self.config.llm.effective_embedding_model()
    }

    pub fn build_summary_provider(&self) -> Option<AnyProvider> {
        // Structured config takes precedence over the string-based summary_model.
        if let Some(ref entry) = self.config.llm.summary_provider {
            return match build_provider_from_entry(entry, &self.config, None) {
                Ok(sp) => {
                    tracing::info!(
                        provider_type = ?entry.provider_type,
                        model = ?entry.model,
                        "summary provider configured via [llm.summary_provider]"
                    );
                    Some(sp)
                }
                Err(e) => {
                    tracing::warn!("failed to create summary provider: {e:#}, using primary");
                    None
                }
            };
        }
        self.config.llm.summary_model.as_ref().and_then(
            |model_spec| match create_summary_provider(model_spec, &self.config) {
                Ok(sp) => {
                    tracing::info!(model = %model_spec, "summary provider configured via llm.summary_model");
                    Some(sp)
                }
                Err(e) => {
                    tracing::warn!("failed to create summary provider: {e:#}, using primary");
                    None
                }
            },
        )
    }

    /// Build the dedicated provider of the causal IPI analyzer.
    ///
    /// Returns `Ok(None)` when the analyzer is disabled or names no provider; it then probes on
    /// the session's main provider.
    ///
    /// # Errors
    ///
    /// Returns `BootstrapError::Provider`, naming `security.causal_ipi.provider`, when the named
    /// entry is unknown or the provider cannot be built.
    pub fn build_causal_ipi_provider(&self) -> Result<Option<AnyProvider>, BootstrapError> {
        let causal = &self.config.security.causal_ipi;
        self.build_named_control_provider(
            "security.causal_ipi.provider",
            causal.enabled,
            causal.provider.as_deref(),
        )
    }

    /// Build the dedicated provider of the NLI entailment check.
    ///
    /// Returns `Ok(None)` when the check is disabled or names no provider; it then runs on the
    /// session's main provider.
    ///
    /// # Errors
    ///
    /// Returns `BootstrapError::Provider`, naming `security.content_isolation.nli.provider`, when
    /// the named entry is unknown or the provider cannot be built.
    pub fn build_nli_provider(&self) -> Result<Option<AnyProvider>, BootstrapError> {
        let nli = &self.config.security.content_isolation.nli;
        self.build_named_control_provider(
            "security.content_isolation.nli.provider",
            nli.enabled,
            nli.provider.as_non_empty(),
        )
    }

    fn build_named_control_provider(
        &self,
        field: &str,
        enabled: bool,
        name: Option<&str>,
    ) -> Result<Option<AnyProvider>, BootstrapError> {
        let Some(name) = name.filter(|name| enabled && !name.is_empty()) else {
            return Ok(None);
        };
        let provider = provider::create_security_control_provider(
            field,
            &zeph_config::ProviderName::new(name),
            &self.config,
        )?;
        tracing::info!(provider = %provider.name(), field, "security control provider configured");
        Ok(Some(provider))
    }

    /// Build the quarantine summarizer provider when `security.content_isolation.quarantine.enabled = true`.
    ///
    /// Returns `Ok(None)` only when the quarantine is disabled, so an enabled one is never
    /// dropped silently.
    ///
    /// # Errors
    ///
    /// Returns `BootstrapError::Provider`, naming `security.content_isolation.quarantine.model`,
    /// when the named entry is unknown or the provider cannot be built.
    pub fn build_quarantine_provider(
        &self,
    ) -> Result<Option<(AnyProvider, zeph_sanitizer::QuarantineConfig)>, BootstrapError> {
        let ci = &self.config.security.content_isolation;
        let qc = &ci.quarantine;
        if !qc.enabled {
            if ci.mcp_to_acp_boundary {
                tracing::warn!(
                    "mcp_to_acp_boundary is enabled but quarantine is disabled — \
                     cross-boundary MCP tool results in ACP sessions will be \
                     spotlighted but NOT quarantine-summarized; enable \
                     [security.content_isolation.quarantine] for full protection"
                );
            }
            return Ok(None);
        }
        let provider = provider::create_security_control_provider(
            "security.content_isolation.quarantine.model",
            &qc.model,
            &self.config,
        )?;
        tracing::info!(provider = %provider.name(), "quarantine provider configured");
        Ok(Some((provider, qc.clone())))
    }

    /// Build the guardrail provider and config pair for use in multi-session contexts.
    ///
    /// Returns `Ok(None)` only when the guardrail is disabled. Also checks that a filter can be
    /// constructed from the pair, so that wiring it later cannot drop the control.
    ///
    /// # Errors
    ///
    /// Returns `BootstrapError::Provider`, naming `security.guardrail.provider` or
    /// `security.guardrail.model`, when the named entry is unknown, the provider cannot be built,
    /// it is not a leaf provider, or `model` is set for a `candle` entry.
    pub fn build_guardrail_provider(
        &self,
    ) -> Result<Option<(AnyProvider, zeph_sanitizer::guardrail::GuardrailConfig)>, BootstrapError>
    {
        let gc = &self.config.security.guardrail;
        if !gc.enabled {
            return Ok(None);
        }
        let provider = provider::create_guardrail_provider(&self.config)?;
        zeph_sanitizer::guardrail::GuardrailFilter::new(provider.clone(), gc)
            .map_err(|e| BootstrapError::Provider(format!("security.guardrail.provider: {e}")))?;
        tracing::info!(provider = %provider.name(), model = ?gc.model, "guardrail provider configured");
        Ok(Some((provider, gc.clone())))
    }

    /// Build a dedicated provider for the judge detector when `detector_mode = judge`.
    ///
    /// Resolution order: `judge_provider` (named provider from `[[llm.providers]]`) →
    /// `judge_model` (named provider lookup, legacy field) → primary provider (fallback, returns `None`).
    /// Returns `None` when mode is `Regex` or both provider fields are empty.
    pub fn build_judge_provider(&self) -> Option<AnyProvider> {
        use zeph_core::config::DetectorMode;
        let learning = &self.config.skills.learning;
        if learning.detector_mode != DetectorMode::Judge {
            return None;
        }
        if !learning.judge_provider.is_empty() {
            match create_named_provider(&learning.judge_provider, &self.config) {
                Ok(jp) => {
                    tracing::info!(provider = %learning.judge_provider, "judge provider configured");
                    return Some(jp);
                }
                Err(e) => {
                    tracing::warn!(
                        provider = %learning.judge_provider,
                        "failed to create judge provider: {e:#}, falling back to judge_model"
                    );
                }
            }
        }
        if learning.judge_model.is_empty() {
            tracing::warn!(
                "detector_mode=judge but judge_provider and judge_model are empty — primary provider will be used for judging"
            );
            return None;
        }
        match create_named_provider(&learning.judge_model, &self.config) {
            Ok(jp) => {
                tracing::info!(model = %learning.judge_model, "judge provider configured");
                Some(jp)
            }
            Err(e) => {
                tracing::warn!(model = %learning.judge_model, "failed to create judge provider: {e:#}, using primary");
                None
            }
        }
    }

    /// Build an `LlmClassifier` for `detector_mode = "model"` feedback detection.
    ///
    /// Resolves `feedback_provider` from `[[llm.providers]]` registry.
    /// Pass the session's primary provider as `primary` for fallback when `feedback_provider`
    /// is empty. Returns `None` with a warning on resolution failure — never fails startup.
    pub fn build_feedback_classifier(
        &self,
        primary: &AnyProvider,
    ) -> Option<zeph_llm::classifier::llm::LlmClassifier> {
        use zeph_core::config::DetectorMode;
        let learning = &self.config.skills.learning;
        if learning.detector_mode != DetectorMode::Model {
            return None;
        }
        let provider = if learning.feedback_provider.is_empty() {
            tracing::debug!("feedback_provider empty — using primary provider for LlmClassifier");
            Some(primary.clone())
        } else {
            match crate::bootstrap::provider::create_named_provider(
                &learning.feedback_provider,
                &self.config,
            ) {
                Ok(p) => {
                    tracing::info!(
                        provider = %learning.feedback_provider,
                        "LlmClassifier feedback provider configured"
                    );
                    Some(p)
                }
                Err(e) => {
                    tracing::warn!(
                        provider = %learning.feedback_provider,
                        error = %e,
                        "feedback_provider not found in registry, degrading to regex-only"
                    );
                    None
                }
            }
        };
        if let Some(p) = provider {
            Some(zeph_llm::classifier::llm::LlmClassifier::new(
                std::sync::Arc::new(self.background_metered(p)),
            ))
        } else {
            tracing::warn!(
                "detector_mode=model but no provider available, degrading to regex-only"
            );
            None
        }
    }

    /// Build a dedicated provider for compaction probe LLM calls.
    ///
    /// Returns `None` when `probe_provider` is empty (falls back to summary provider at call site).
    /// Emits a `tracing::warn` on resolution failure (summary/primary provider used as fallback).
    pub fn build_probe_provider(&self) -> Option<AnyProvider> {
        let name = self
            .config
            .memory
            .compression
            .probe
            .probe_provider
            .as_ref()
            .and_then(|n| n.as_non_empty())?;
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "compaction probe provider configured");
                Some(p)
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "probe provider resolution failed — summary/primary provider will be used"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for `compress_context` LLM calls (#2356).
    ///
    /// Returns `None` when `compress_provider` is empty (falls back to primary provider at call site).
    /// Emits a `tracing::warn` on resolution failure (primary provider used as fallback).
    pub fn build_compress_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.memory.compression.compress_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "compress_context provider configured");
                Some(p)
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "compress_context provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for ACON compression guidelines LLM calls.
    ///
    /// Returns `None` when `guidelines_provider` is empty (falls back to primary provider at call site).
    ///
    /// # Errors (logged, not propagated)
    ///
    /// Emits a `tracing::warn` on resolution failure; primary provider is used as fallback.
    pub fn build_guidelines_provider(&self) -> Option<AnyProvider> {
        let name = self
            .config
            .memory
            .compression_guidelines
            .guidelines_provider
            .as_ref()
            .and_then(|n| n.as_non_empty())?;
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "compression guidelines provider configured");
                Some(self.background_metered(p))
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "guidelines provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for All-Mem consolidation LLM calls.
    ///
    /// Returns `None` when `consolidation_provider` is empty (falls back to primary provider at
    /// call site) or when provider resolution fails (logs a warning, fails open).
    pub fn build_consolidation_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.memory.consolidation.consolidation_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "consolidation provider configured");
                Some(self.background_metered(p))
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "consolidation provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for Hebbian cluster distillation LLM calls (HL-F4, #3345).
    ///
    /// Returns `None` when `consolidate_provider` is unset or resolution fails; the
    /// caller falls back to the primary provider.
    pub fn build_hebbian_consolidation_provider(&self) -> Option<AnyProvider> {
        let name = self.config.memory.hebbian.consolidate_provider.as_ref()?;
        match create_named_provider(name.as_str(), &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "Hebbian consolidation provider configured");
                Some(self.background_metered(p))
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "Hebbian consolidation provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for `TiMem` tree consolidation LLM calls (#2262).
    ///
    /// Returns `None` when `consolidation_provider` is empty or resolution fails.
    pub fn build_tree_consolidation_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.memory.tree.consolidation_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "tree consolidation provider configured");
                Some(self.background_metered(p))
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "tree consolidation provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for episodic-to-semantic consolidation LLM calls (#3799).
    ///
    /// Returns `None` when `consolidation_provider` is empty or resolution fails; the caller
    /// falls back to the primary provider.
    pub fn build_episodic_consolidation_provider(&self) -> Option<AnyProvider> {
        let name = &self
            .config
            .memory
            .episodic_consolidation
            .consolidation_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "episodic consolidation provider configured");
                Some(self.background_metered(p))
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "episodic consolidation provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for `ScrapMem` optical forgetting LLM calls (#3713).
    ///
    /// Returns `None` when `compress_provider` is empty (falls back to primary provider at call site)
    /// or when provider resolution fails (logs a warning, fails open).
    pub fn build_optical_forgetting_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.memory.optical_forgetting.compress_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "optical forgetting compress provider configured");
                Some(self.background_metered(p))
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "optical forgetting compress provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for `MemFlow` tiered retrieval intent classification (#3712).
    ///
    /// Returns `None` when `classifier_provider` is empty (heuristic router is used) or when
    /// resolution fails (logs a warning, fails open).
    pub fn build_tiered_retrieval_classifier_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.memory.tiered_retrieval.classifier_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "tiered retrieval classifier provider configured");
                Some(self.background_metered(p))
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "tiered retrieval classifier provider resolution failed — heuristic router will be used"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for `MemFlow` tiered retrieval evidence validation (#3712).
    ///
    /// Returns `None` when `validator_provider` is empty or resolution fails. When `None`,
    /// no validation step is performed (evidence is accepted without escalation).
    pub fn build_tiered_retrieval_validator_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.memory.tiered_retrieval.validator_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "tiered retrieval validator provider configured");
                Some(self.background_metered(p))
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "tiered retrieval validator provider resolution failed — validation step will be skipped"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for orchestration planner LLM calls.
    ///
    /// Returns `None` when `planner_provider` is empty (falls back to primary provider at call site).
    ///
    /// # Errors (logged, not propagated)
    ///
    /// Emits a `tracing::warn` on resolution failure; primary provider is used as fallback.
    pub fn build_planner_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.orchestration.planner_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "planner provider configured");
                Some(p)
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "planner provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }

    /// Build a `TopologyAdvisor` when `[orchestration.adaptorch]` is enabled.
    ///
    /// Returns `None` when disabled or when the classify provider cannot be resolved.
    pub fn build_topology_advisor(
        &self,
    ) -> Option<std::sync::Arc<zeph_orchestration::TopologyAdvisor>> {
        let cfg = &self.config.orchestration.adaptorch;
        if !cfg.enabled {
            return None;
        }
        let classify_provider = if cfg.topology_provider.is_empty() {
            match create_named_provider(
                self.config.llm.providers.first()?.effective_name(),
                &self.config,
            ) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %e, "adaptorch: cannot resolve classify provider");
                    return None;
                }
            }
        } else {
            match create_named_provider(cfg.topology_provider.as_str(), &self.config) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(
                        provider = %cfg.topology_provider.as_str(),
                        error = %e,
                        "adaptorch: classify provider resolution failed"
                    );
                    return None;
                }
            }
        };
        let state_path = if cfg.state_path.is_empty() {
            std::path::PathBuf::new()
        } else {
            std::path::PathBuf::from(&cfg.state_path)
        };
        let timeout = std::time::Duration::from_secs(cfg.classify_timeout_secs);
        tracing::info!(
            provider = %cfg.topology_provider.as_str(),
            timeout_secs = cfg.classify_timeout_secs,
            "adaptorch: topology advisor initialized"
        );
        let classify_provider = self
            .usage_queue
            .meter(classify_provider, zeph_memory::UsageSource::Orchestration);
        Some(std::sync::Arc::new(
            zeph_orchestration::TopologyAdvisor::new(
                std::sync::Arc::new(classify_provider),
                state_path,
                timeout,
            ),
        ))
    }

    /// Build the `PlanVerifier` provider from `[orchestration] verify_provider`.
    ///
    /// Returns `None` when `verify_provider` is empty (falls back to the primary provider at
    /// runtime) or when provider resolution fails (logs a warning, fails open).
    pub fn build_verify_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.orchestration.verify_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "verify provider configured");
                Some(p)
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "verify provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }
    /// Resolve `[orchestration.ensemble] members` into providers for ORCH-style deterministic
    /// verifier ensemble-merge (spec `073-orch-ensemble-merge`).
    ///
    /// Returns an empty `Vec` when `[orchestration.ensemble].enabled = false` (the default).
    /// A member name that fails to resolve is logged and excluded (log-and-continue, mirroring
    /// `build_verify_provider`) — this shrinks the effective ensemble at startup rather than
    /// failing bootstrap; the runtime quorum check in `EnsembleVerifier::verify` is what
    /// ultimately decides whether the shrunk set is still usable. This is distinct from the
    /// load-time shape validation (`members` odd/>=3/no-duplicate), which catches config
    /// defects, not provider-resolution failures.
    #[tracing::instrument(name = "orch.ensemble.resolve_members", skip(self))]
    pub fn build_ensemble_members(&self) -> Vec<(String, AnyProvider)> {
        if !self.config.orchestration.ensemble.enabled {
            return Vec::new();
        }
        let configured = &self.config.orchestration.ensemble.members;
        let resolved: Vec<(String, AnyProvider)> = configured
            .iter()
            .filter_map(|name| match create_named_provider(name, &self.config) {
                Ok(p) => {
                    tracing::info!(provider = %name, "ensemble member configured");
                    Some((name.clone(), p))
                }
                Err(e) => {
                    tracing::warn!(
                        provider = %name,
                        error = %e,
                        "ensemble member resolution failed — excluded from ensemble"
                    );
                    None
                }
            })
            .collect();

        // Informational only (critic S1): load-time validation guarantees the *configured*
        // `members` list is odd/>=3, but a resolution failure here can shrink the *effective*
        // set below that invariant. The runtime quorum/parity guard in the scheduler loop's
        // `SchedulerAction::Verify` handler is what actually prevents a degenerate effective
        // ensemble from running (and is where `ensemble_degraded` is signalled) — this warning
        // exists purely to surface the shrinkage as early as possible, at startup.
        if resolved.len() != configured.len() {
            tracing::warn!(
                configured_count = configured.len(),
                resolved_count = resolved.len(),
                "ensemble member resolution shrank the effective member count below the \
                 configured list — the scheduler loop falls back to single-provider verify \
                 unless the resolved count is still odd and >= 3"
            );
        }

        resolved
    }

    /// Build the predicate evaluation provider from `[orchestration] predicate_provider`.
    ///
    /// Returns `None` when `predicate_provider` is empty (falls back to `orchestrator_provider`
    /// then `verify_provider` then primary at runtime) or when provider resolution fails.
    pub fn build_predicate_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.orchestration.predicate_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "predicate provider configured");
                Some(p)
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "predicate provider resolution failed — orchestrator/verify/primary fallback will be used"
                );
                None
            }
        }
    }

    /// Build the scheduling-tier fallback provider from `[orchestration] orchestrator_provider`.
    ///
    /// Returns `None` when `orchestrator_provider` is empty (falls back to primary at runtime)
    /// or when provider resolution fails (logs a warning, fails open).
    pub fn build_orchestrator_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.orchestration.orchestrator_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "orchestrator provider configured");
                Some(p)
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "orchestrator provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }

    pub fn build_eval_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.experiments.eval_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(eval_provider = %name, "experiment eval provider configured");
                Some(p)
            }
            Err(e) => {
                tracing::warn!(
                    eval_provider = %name,
                    error = %e,
                    "failed to create eval provider — primary provider will be used as judge"
                );
                None
            }
        }
    }

    /// Build a dedicated provider for `MemScene` label/profile LLM generation.
    ///
    /// Returns `None` when `tiers.scene_provider` is empty (caller falls back to primary provider).
    /// Emits a `tracing::warn` on resolution failure; primary provider is used as fallback.
    pub fn build_scene_provider(&self) -> Option<AnyProvider> {
        let name = &self.config.memory.tiers.scene_provider;
        if name.is_empty() {
            return None;
        }
        match create_named_provider(name, &self.config) {
            Ok(p) => {
                tracing::info!(provider = %name, "scene consolidation provider configured");
                Some(self.background_metered(p))
            }
            Err(e) => {
                tracing::warn!(
                    provider = %name,
                    error = %e,
                    "scene provider resolution failed — primary provider will be used"
                );
                None
            }
        }
    }

    #[cfg(test)]
    pub fn for_test(config: zeph_core::config::Config) -> Self {
        Self {
            config,
            config_path: std::path::PathBuf::new(),
            vault: Box::new(zeph_core::vault::EnvVaultProvider),
            age_vault: None,
            qdrant_ops: None,
            resolved_overlay: zeph_plugins::ResolvedOverlay::default(),
            secret_registry: None,
            usage_queue: zeph_core::UsageQueue::default(),
        }
    }

    /// Build the HeLa-Mem spread runtime from config.
    fn build_hela_runtime(&self) -> zeph_memory::HelaSpreadRuntime {
        let edge_types = self.config.memory.hebbian.spread_edge_types.clone();
        zeph_memory::HelaSpreadRuntime {
            enabled: self.config.memory.hebbian.enabled
                && self.config.memory.hebbian.spreading_activation,
            depth: self.config.memory.hebbian.spread_depth.clamp(1, 6),
            max_visited: 200,
            edge_types,
            step_budget: Some(std::time::Duration::from_millis(
                self.config.memory.hebbian.step_budget_ms,
            )),
            embed_timeout: if self.config.memory.hebbian.embed_timeout_secs == 0 {
                None
            } else {
                Some(std::time::Duration::from_secs(
                    self.config.memory.hebbian.embed_timeout_secs,
                ))
            },
        }
    }
}

/// Build a [`VaultProvider`] from pre-parsed [`VaultArgs`], returning `None` for unknown backends.
///
/// Used by commands that need vault access before [`AppBuilder`] is constructed.
#[cfg(feature = "bench")]
#[must_use]
pub fn build_vault_provider(args: &VaultArgs) -> Option<Box<dyn VaultProvider>> {
    match args.backend {
        VaultBackend::Env => Some(Box::new(EnvVaultProvider)),
        VaultBackend::Age => {
            let key = args.key_path.as_deref()?;
            let path = args.vault_path.as_deref()?;
            let provider =
                AgeVaultProvider::new(std::path::Path::new(key), std::path::Path::new(path))
                    .ok()?;
            let arc = Arc::new(RwLock::new(provider));
            Some(Box::new(zeph_core::vault::ArcAgeVaultProvider(arc)))
        }
        _ => None,
    }
}

/// Run `check_auto_updates` for all installed plugins with `auto_update = true`.
///
/// Called during [`AppBuilder::new`] before the plugin overlay and skill registry are built,
/// so that any updated skills are available in the current session.
///
/// All failures are logged as warnings — this function never aborts startup.
async fn run_plugin_auto_updates(config: &zeph_core::config::Config) {
    use tracing::Instrument as _;
    use zeph_plugins::{AutoUpdateStatus, PluginManager};

    // Same reputation check as `plugin add` (spec-043, #5864) — the auto-update path must not
    // silently skip the typosquat check while a fresh install enforces it (#5401 parity).
    let mgr = PluginManager::new(
        plugins_dir(),
        managed_skills_dir(),
        config.mcp.allowed_commands.clone(),
        config.tools.shell.allowed_commands.clone(),
    )
    .with_reputation_config(&config.plugins.reputation, false);

    let results = tokio::time::timeout(
        std::time::Duration::from_mins(2),
        mgr.check_auto_updates()
            .instrument(tracing::info_span!("bootstrap.auto_update_plugins")),
    )
    .await;

    let Ok(results) = results else {
        tracing::warn!("plugin auto-update check timed out after 120s");
        return;
    };

    for result in &results {
        for warning in &result.warnings {
            tracing::warn!(plugin = %result.name, %warning, "plugin auto-update warning");
        }
        match &result.status {
            AutoUpdateStatus::Updated {
                old_version,
                new_version,
            } => {
                tracing::info!(
                    plugin = %result.name,
                    %old_version,
                    %new_version,
                    "plugin auto-updated"
                );
            }
            AutoUpdateStatus::UpToDate => {
                tracing::debug!(plugin = %result.name, "plugin auto-update: already up to date");
            }
            AutoUpdateStatus::NoSource => {
                tracing::debug!(plugin = %result.name, "plugin auto-update: no source URL, skipping");
            }
            AutoUpdateStatus::Failed(reason) => {
                tracing::warn!(plugin = %result.name, %reason, "plugin auto-update failed");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
