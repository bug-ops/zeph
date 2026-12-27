// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

pub use zeph_core::provider_factory::{BootstrapError, build_provider_from_entry};

use std::sync::Arc;

use zeph_config::{ProviderName, find_provider};
use zeph_llm::any::AnyProvider;
use zeph_llm::ollama::OllamaProvider;
use zeph_llm::provider_dyn::LlmProviderDyn;
use zeph_llm::router::cascade::ClassifierMode;
use zeph_llm::router::coe::{CoeConfig as RouterCoeConfig, shadow_budget_for};
use zeph_llm::router::triage::{ComplexityTier, TriageRouter};
use zeph_llm::router::{AsiRouterConfig, BanditRouterConfig, CascadeRouterConfig, RouterProvider};

use zeph_core::config::{Config, LlmConfig, LlmRoutingStrategy, ProviderEntry, ProviderKind};

/// Build the primary `AnyProvider` from the resolved config.
///
/// Delegates to the internal provider pool builder. Entry point for bootstrap and channel
/// initialization — call this once per startup or config reload.
///
/// # Errors
///
/// Returns `BootstrapError::Provider` when no provider in `[[llm.providers]]` can be
/// initialized.
pub fn create_provider(config: &Config) -> Result<AnyProvider, BootstrapError> {
    create_provider_from_pool(config)
}

fn build_cascade_router_config(
    cascade_cfg: &zeph_core::config::CascadeConfig,
    config: &Config,
) -> CascadeRouterConfig {
    let classifier_mode = match cascade_cfg.classifier_mode {
        zeph_core::config::CascadeClassifierMode::Judge => ClassifierMode::Judge,
        _ => ClassifierMode::Heuristic,
    };
    let quality_threshold = cascade_cfg.quality_threshold.get();
    // SEC-CASCADE-02: clamp window_size to minimum 1 to prevent silent no-op tracking.
    let window_size = cascade_cfg.window_size.max(1);
    if window_size != cascade_cfg.window_size {
        tracing::warn!(
            raw = cascade_cfg.window_size,
            "cascade window_size=0 is invalid, clamped to 1"
        );
    }
    // Build summary provider for judge mode.
    let summary_provider: Option<Arc<dyn LlmProviderDyn>> =
        if classifier_mode == ClassifierMode::Judge {
            if let Some(model_spec) = config.llm.summary_model.as_deref() {
                match create_summary_provider(model_spec, config) {
                    Ok(p) => Some(Arc::new(p) as Arc<dyn LlmProviderDyn>),
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "cascade: failed to build judge provider, falling back to heuristic"
                        );
                        None
                    }
                }
            } else {
                tracing::warn!(
                    "cascade: classifier_mode=judge requires [llm] summary_model to \
                     be configured; falling back to heuristic"
                );
                None
            }
        } else {
            None
        };
    CascadeRouterConfig {
        quality_threshold,
        max_escalations: cascade_cfg.max_escalations,
        classifier_mode,
        window_size,
        max_cascade_tokens: cascade_cfg.max_cascade_tokens,
        summary_provider,
        cost_tiers: cascade_cfg.cost_tiers.clone(),
        judge_timeout_ms: cascade_cfg.judge_timeout_ms,
    }
}

/// Attach `CoE` to a `RouterProvider` if `[llm.coe]` is configured and enabled.
///
/// Skips silently when the secondary or embed provider cannot be resolved.
fn apply_coe(router: RouterProvider, config: &Config) -> RouterProvider {
    let Some(coe_cfg) = config.llm.coe.as_ref() else {
        return router;
    };
    if !coe_cfg.enabled {
        return router;
    }
    let pool = &config.llm.providers;
    let secondary = if coe_cfg.secondary_provider.is_empty() {
        // fall back to the first non-embed provider
        pool.iter()
            .find(|e| !e.embed)
            .and_then(|e| build_provider_from_entry(e, config, None).ok())
    } else {
        find_provider(pool, coe_cfg.secondary_provider.as_str())
            .and_then(|e| build_provider_from_entry(e, config, None).ok())
    };
    let embed = if coe_cfg.embedding_provider.is_empty() {
        pool.iter()
            .find(|e| e.embed)
            .and_then(|e| build_provider_from_entry(e, config, None).ok())
    } else {
        find_provider(pool, coe_cfg.embedding_provider.as_str())
            .and_then(|e| build_provider_from_entry(e, config, None).ok())
    };
    if let (Some(sec), Some(emb)) = (secondary, embed) {
        let intra = coe_cfg.intra_threshold.get();
        let inter = coe_cfg.inter_threshold.get();
        let shadow = coe_cfg.shadow_sample_rate.get();
        let llm_timeout = std::time::Duration::from_secs(config.timeouts.llm_seconds);
        let router_coe = RouterCoeConfig {
            intra_threshold: intra,
            inter_threshold: inter,
            shadow_sample_rate: shadow,
            shadow_budget: shadow_budget_for(llm_timeout),
            request_timeout: llm_timeout,
        };
        tracing::info!("coe: enabled (intra={:.2} inter={:.2})", intra, inter);
        router.with_coe(router_coe, sec, emb)
    } else {
        tracing::warn!("coe: secondary or embed provider not resolved, CoE disabled");
        router
    }
}

/// Look up the pool's dedicated `embed = true` provider entry.
///
/// Warns when more than one entry is flagged `embed = true`: only the first (in pool
/// order) is ever used by [`apply_dedicated_embed_provider`] or `build_triage_provider`,
/// so any additional `embed = true` entry is dead configuration — it is also excluded from
/// the router's chat pool by `build_all_pool_providers`, meaning it is never dispatched to
/// at all (#5859 critic finding F3).
fn find_dedicated_embed_entry(pool: &[ProviderEntry]) -> Option<&ProviderEntry> {
    let mut embed_entries = pool.iter().filter(|e| e.embed);
    let first = embed_entries.next()?;
    let rest: Vec<String> = embed_entries.map(ProviderEntry::effective_name).collect();
    if !rest.is_empty() {
        tracing::warn!(
            used = first.effective_name(),
            unused = ?rest,
            "multiple [[llm.providers]] entries flagged embed = true; only the first is \
             used, the rest are dead configuration (never dispatched to)"
        );
    }
    Some(first)
}

/// Log the pool of chat providers that could be selected by the generic
/// `supports_embeddings()` scan when no dedicated `embed = true` provider is configured.
///
/// Without this, an operator running multiple providers of the same backend type (e.g. two
/// Ollama entries) has no way to tell from the logs which instance will actually serve
/// `embed()` calls, since selection happens dynamically per call from the router's ordered
/// pool (#5859 critic finding F5).
fn log_no_dedicated_embed_provider(pool: &[ProviderEntry]) {
    let candidates: Vec<String> = pool
        .iter()
        .filter(|e| !e.embed)
        .map(ProviderEntry::effective_name)
        .collect();
    tracing::info!(
        candidates = ?candidates,
        "no dedicated embed = true provider configured; embed() will use the first chat \
         provider reporting supports_embeddings() == true from this list, in router order"
    );
}

/// Attach the pool's dedicated `embed = true` provider to a `RouterProvider`, if configured.
///
/// `build_all_pool_providers` excludes `embed = true` entries from the router's chat
/// pool (they are not meant to be dispatched to for `chat`/`chat_stream`), which means the
/// generic `supports_embeddings()` scan in `RouterProvider::embed`/`embed_batch` would
/// otherwise never see them and could fall back to any chat provider of the same backend
/// type that happens to also report `supports_embeddings() == true` (#5859). Wiring the
/// dedicated provider in separately via `with_embed_provider` closes that gap without
/// admitting embed-only entries into the chat pool.
fn apply_dedicated_embed_provider(
    router: RouterProvider,
    pool: &[ProviderEntry],
    config: &Config,
) -> RouterProvider {
    let Some(entry) = find_dedicated_embed_entry(pool) else {
        log_no_dedicated_embed_provider(pool);
        return router;
    };
    match build_provider_from_entry(entry, config, None) {
        Ok(p) => router.with_embed_provider(p),
        Err(e) => {
            tracing::warn!(
                provider = entry.effective_name(),
                error = %e,
                "failed to build dedicated embed provider, generic embed selection will be used"
            );
            router
        }
    }
}

/// Attach reputation scoring to a `RouterProvider` when `[llm.router.reputation]` enables it.
///
/// Only the EMA and Thompson orderings read reputation; the other strategies ignore the section.
fn apply_reputation(router: RouterProvider, config: &Config) -> RouterProvider {
    let Some(reputation) = enabled_reputation(config) else {
        return router;
    };
    router.with_reputation(
        reputation.decay_factor.get(),
        reputation.weight.get(),
        reputation.min_observations,
        reputation.state_path.as_deref().map(std::path::Path::new),
    )
}

fn enabled_reputation(config: &Config) -> Option<&zeph_config::providers::ReputationConfig> {
    config
        .llm
        .router
        .as_ref()
        .and_then(|r| r.reputation.as_ref())
        .filter(|r| r.enabled)
}

/// Apply ASI and `quality_gate` configuration to a `RouterProvider` from `[llm.routing]` config.
fn apply_routing_signals(router: RouterProvider, config: &Config) -> RouterProvider {
    let router_cfg = config.llm.router.as_ref();
    let mut router = router;

    // ASI coherence tracking.
    if let Some(asi_cfg) = router_cfg.and_then(|r| r.asi.as_ref())
        && asi_cfg.enabled
    {
        let threshold = asi_cfg.coherence_threshold.get();
        router = router.with_asi(AsiRouterConfig {
            window: asi_cfg.window,
            coherence_threshold: threshold,
            penalty_weight: asi_cfg.penalty_weight.get(),
        });
    }

    // Quality gate.
    if let Some(threshold) = router_cfg.and_then(|r| r.quality_gate) {
        router = router.with_quality_gate(threshold.get());
    }

    // Embed concurrency semaphore.
    let embed_concurrency = router_cfg.map_or(4, |r| r.embed_concurrency);
    router = router.with_embed_concurrency(embed_concurrency);

    router
}

/// Build the `[[llm.providers]]` entry named `name`, ignoring ASCII case.
///
/// The one lookup behind every `*_provider` field (spec 001 §8a): a provider type string matches
/// only an entry without an explicit `name`, whose effective name is its type.
///
/// # Errors
///
/// Returns `BootstrapError::Provider` when no entry has that name or the entry cannot be built.
pub fn create_named_provider(
    name: impl AsRef<str>,
    config: &Config,
) -> Result<AnyProvider, BootstrapError> {
    let name = name.as_ref();
    let entry = find_provider(&config.llm.providers, name).ok_or_else(|| {
        BootstrapError::Provider(format!("provider '{name}' not found in [[llm.providers]]"))
    })?;
    build_provider_from_entry(entry, config, None)
}

/// Build the provider of an enabled security control, whose config key is `field`.
///
/// An empty `name` means the primary entry and only that entry: the fall-through of
/// [`build_single_provider_from_pool`] could hand the control to an embedding-only entry, which
/// would fail every check.
///
/// # Errors
///
/// Returns `BootstrapError::Provider`, naming `field`, when the entry is unknown or cannot be
/// built.
pub(crate) fn create_security_control_provider(
    field: &str,
    name: &ProviderName,
    config: &Config,
) -> Result<AnyProvider, BootstrapError> {
    security_control_entry(name, &config.llm.providers)
        .and_then(|entry| build_provider_from_entry(entry, config, None))
        .map_err(|e| BootstrapError::Provider(format!("{field} = {:?}: {e}", name.as_str())))
}

/// Build the guardrail's provider, running `[security.guardrail] model` on the resolved entry.
///
/// An unset or blank `model` keeps the model of the entry named by `provider` (or of the primary
/// entry).
///
/// # Errors
///
/// Returns `BootstrapError::Provider` when the entry is unknown or cannot be built, or when
/// `model` is set for a `candle` entry, which takes its model from `[llm.providers.candle]`.
pub(crate) fn create_guardrail_provider(config: &Config) -> Result<AnyProvider, BootstrapError> {
    let guardrail = &config.security.guardrail;
    let Some(model) = guardrail.model.as_deref().filter(|m| !m.trim().is_empty()) else {
        return create_security_control_provider(
            "security.guardrail.provider",
            &guardrail.provider,
            config,
        );
    };
    let field_error =
        |e: String| BootstrapError::Provider(format!("security.guardrail.model = {model:?}: {e}"));
    let mut entry = security_control_entry(&guardrail.provider, &config.llm.providers)
        .map_err(|e| {
            BootstrapError::Provider(format!(
                "security.guardrail.provider = {:?}: {e}",
                guardrail.provider.as_str()
            ))
        })?
        .clone();
    if entry.provider_type == ProviderKind::Candle {
        return Err(field_error(
            "a candle entry takes its model from [llm.providers.candle]; remove the key or \
             name another provider"
                .into(),
        ));
    }
    entry.model = Some(model.to_owned());
    build_provider_from_entry(&entry, config, None).map_err(|e| field_error(e.to_string()))
}

/// The entry a security control runs on: the one named `name`, or the primary entry when empty.
fn security_control_entry<'a>(
    name: &ProviderName,
    pool: &'a [ProviderEntry],
) -> Result<&'a ProviderEntry, BootstrapError> {
    match name.as_non_empty() {
        Some(name) => find_provider(pool, name).ok_or_else(|| {
            BootstrapError::Provider(format!("provider '{name}' not found in [[llm.providers]]"))
        }),
        None => pool
            .get(primary_provider_index(pool))
            .ok_or_else(|| BootstrapError::Provider("[[llm.providers]] is empty".into())),
    }
}

/// Resolve the embedding provider for the code indexer and retriever.
///
/// Reads `config.index.embedding_provider`. When the name is non-empty and present in
/// `[[llm.providers]]`, constructs that provider. When unset, empty, or unknown, logs a
/// warning and returns `fallback` (the main agent provider).
///
/// Use this function as the single resolution point so the provider is constructed exactly
/// once and shared between the indexer and the retriever.
///
/// # Examples
///
/// ```no_run
/// use zeph_config::Config;
/// use zeph_llm::any::AnyProvider;
/// use crate::bootstrap::resolve_index_embed_provider;
///
/// # fn get_config() -> Config { unimplemented!() }
/// # fn get_fallback() -> AnyProvider { unimplemented!() }
/// let config = get_config();
/// let fallback = get_fallback();
/// // Resolved once; passed to both the indexer and the retriever/search executor.
/// let index_provider = resolve_index_embed_provider(&config, fallback);
/// ```
pub fn resolve_index_embed_provider(config: &Config, fallback: AnyProvider) -> AnyProvider {
    let Some(name) = config
        .index
        .embedding_provider
        .as_ref()
        .and_then(|p| p.as_non_empty())
    else {
        return fallback;
    };
    match create_named_provider(name, config) {
        Ok(p) => {
            tracing::info!(provider = %name, "Using dedicated embedding provider for indexer");
            p
        }
        Err(e) => {
            tracing::warn!(
                provider = %name,
                "Index embedding_provider resolution failed, using main provider: {e:#}"
            );
            fallback
        }
    }
}

/// Create an `AnyProvider` for use as the summarization provider.
///
/// `model_spec` format (set via `[llm] summary_model`), tried in this order:
/// - `<name>` — looks up a provider by name in `[[llm.providers]]`
/// - `ollama/<model>` — Ollama shorthand: uses the ollama provider from pool with model override
/// - `claude[/<model>]`, `openai[/<model>]`, `gemini[/<model>]` — type shorthand with optional model
pub fn create_summary_provider(
    model_spec: &str,
    config: &Config,
) -> Result<AnyProvider, BootstrapError> {
    // The summary provider is the one setting that also accepts the documented type shorthand.
    let pool = &config.llm.providers;
    let by_name_or_type = |spec: &str| {
        find_provider(pool, spec).or_else(|| pool.iter().find(|e| e.provider_type.as_str() == spec))
    };

    if let Some(entry) = by_name_or_type(model_spec) {
        return build_provider_from_entry(entry, config, None);
    }

    // Handle `type/model` shorthand: override the model on a matching provider.
    if let Some((entry, model)) = model_spec
        .split_once('/')
        .and_then(|(base, model)| by_name_or_type(base).map(|entry| (entry, model)))
    {
        let mut cloned = entry.clone();
        cloned.model = Some(model.to_owned());
        // Cap summary max_tokens at 4096 — summaries are short.
        cloned.max_tokens = Some(cloned.max_tokens.unwrap_or(4096).min(4096));
        return build_provider_from_entry(&cloned, config, None);
    }

    Err(BootstrapError::Provider(format!(
        "summary_model '{model_spec}' not found in [[llm.providers]]. \
         Use a provider name or 'type/model' shorthand (e.g. 'ollama/qwen3:1.7b')."
    )))
}

/// Build the primary `AnyProvider` from the new `[[llm.providers]]` pool.
///
/// When `[llm] routing` is set to a non-None strategy, all providers in the pool are
/// initialized and wrapped in a `RouterProvider` with the appropriate strategy.
/// When routing is `None`, selects the provider marked `default = true` (or the first
/// entry) and falls back to subsequent entries on initialization failure.
#[expect(
    clippy::too_many_lines,
    reason = "create_provider_from_pool keeps ordered steps together because they share state and control flow"
)]
fn create_provider_from_pool(config: &Config) -> Result<AnyProvider, BootstrapError> {
    let pool = &config.llm.providers;

    // Empty pool → default Ollama on localhost.
    if pool.is_empty() {
        let base_url = config.llm.effective_base_url();
        let model = config.llm.effective_model();
        let embed = &config.llm.embedding_model;
        return Ok(AnyProvider::Ollama(OllamaProvider::new(
            base_url,
            model.to_owned(),
            embed.clone(),
        )));
    }

    if enabled_reputation(config).is_some()
        && !matches!(
            config.llm.routing,
            LlmRoutingStrategy::Ema | LlmRoutingStrategy::Thompson
        )
    {
        tracing::warn!(
            routing = ?config.llm.routing,
            "[llm.router.reputation] is enabled but only the ema and thompson strategies use it"
        );
    }

    match config.llm.routing {
        LlmRoutingStrategy::Ema => {
            let providers = build_all_pool_providers(pool, config)?;
            let alpha = config.llm.router_ema_alpha.get();
            let router =
                RouterProvider::new(providers).with_ema(alpha, config.llm.router_reorder_interval);
            let router = apply_reputation(router, config);
            let router = apply_coe(router, config);
            let router = apply_dedicated_embed_provider(router, pool, config);
            Ok(AnyProvider::Router(Box::new(apply_routing_signals(
                router, config,
            ))))
        }
        LlmRoutingStrategy::Thompson => {
            let providers = build_all_pool_providers(pool, config)?;
            let state_path = config
                .llm
                .router
                .as_ref()
                .and_then(|r| r.thompson_state_path.as_deref())
                .map(std::path::Path::new);
            let router = RouterProvider::new(providers).with_thompson(state_path);
            let router = apply_reputation(router, config);
            let router = apply_coe(router, config);
            let router = apply_dedicated_embed_provider(router, pool, config);
            Ok(AnyProvider::Router(Box::new(apply_routing_signals(
                router, config,
            ))))
        }
        LlmRoutingStrategy::Cascade => {
            let providers = build_all_pool_providers(pool, config)?;
            let cascade_cfg = config
                .llm
                .router
                .as_ref()
                .and_then(|r| r.cascade.clone())
                .unwrap_or_default();
            let router_cascade_cfg = build_cascade_router_config(&cascade_cfg, config);
            let embed_concurrency = config
                .llm
                .router
                .as_ref()
                .map_or(4, |r| r.embed_concurrency);
            let router = RouterProvider::new(providers)
                .with_cascade(router_cascade_cfg)
                .with_embed_concurrency(embed_concurrency);
            let router = apply_dedicated_embed_provider(router, pool, config);
            Ok(AnyProvider::Router(Box::new(router)))
        }
        LlmRoutingStrategy::Bandit => {
            let providers = build_all_pool_providers(pool, config)?;
            let bandit_cfg = config
                .llm
                .router
                .as_ref()
                .and_then(|r| r.bandit.clone())
                .unwrap_or_default();
            let state_path = bandit_cfg.state_path.as_deref().map(std::path::Path::new);
            let router_bandit_cfg = BanditRouterConfig {
                alpha: bandit_cfg.alpha.get(),
                dim: bandit_cfg.dim,
                cost_weight: bandit_cfg.cost_weight.get(),
                decay_factor: bandit_cfg.decay_factor,
                warmup_queries: bandit_cfg.warmup_queries.unwrap_or(0),
                embedding_timeout_ms: bandit_cfg.embedding_timeout_ms,
                cache_size: bandit_cfg.cache_size,
                memory_confidence_threshold: bandit_cfg.memory_confidence_threshold.get(),
            };
            // Resolve embedding provider for feature vectors.
            let embed_provider = if bandit_cfg.embedding_provider.is_empty() {
                None
            } else if let Some(entry) = find_provider(pool, bandit_cfg.embedding_provider.as_str())
            {
                match build_provider_from_entry(entry, config, None) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        tracing::warn!(
                            provider = %bandit_cfg.embedding_provider,
                            error = %e,
                            "bandit: embedding provider failed to init, bandit will use Thompson fallback"
                        );
                        None
                    }
                }
            } else {
                tracing::warn!(
                    provider = %bandit_cfg.embedding_provider,
                    "bandit: embedding_provider not found in [[llm.providers]], \
                     bandit will use Thompson fallback"
                );
                None
            };
            let embed_concurrency = config
                .llm
                .router
                .as_ref()
                .map_or(4, |r| r.embed_concurrency);
            let router = RouterProvider::new(providers)
                .with_bandit(router_bandit_cfg, state_path, embed_provider)
                .with_embed_concurrency(embed_concurrency);
            let router = apply_dedicated_embed_provider(router, pool, config);
            Ok(AnyProvider::Router(Box::new(router)))
        }
        LlmRoutingStrategy::Triage => build_triage_provider(pool, config),
        _ => build_single_provider_from_pool(pool, config),
    }
}

/// Initialize all providers in the pool, skipping those that fail with a warning.
/// Returns an error if no provider could be initialized.
fn build_all_pool_providers(
    pool: &[ProviderEntry],
    config: &Config,
) -> Result<Vec<AnyProvider>, BootstrapError> {
    let mut providers = Vec::new();
    for entry in pool {
        if entry.embed {
            continue;
        }
        match build_provider_from_entry(entry, config, None) {
            Ok(p) => providers.push(p),
            Err(e) => {
                tracing::warn!(
                    provider = entry.name.as_deref().unwrap_or("?"),
                    error = %e,
                    "skipping pool provider during routing initialization"
                );
            }
        }
    }
    if providers.is_empty() {
        return Err(BootstrapError::Provider(
            "routing enabled but no providers in [[llm.providers]] could be initialized".into(),
        ));
    }
    Ok(providers)
}

/// Build a `TriageRouter`-backed `AnyProvider` from the pool.
///
/// Reads `[llm.complexity_routing]` config and constructs tier providers by name lookup.
/// If `bypass_single_provider = true` and all configured tiers resolve to the same provider,
/// returns a single provider instead of wrapping in a `TriageRouter`.
fn build_triage_provider(
    pool: &[zeph_core::config::ProviderEntry],
    config: &zeph_core::config::Config,
) -> Result<AnyProvider, BootstrapError> {
    let cr = config.llm.complexity_routing.as_ref().ok_or_else(|| {
        BootstrapError::Provider(
            "routing = \"triage\" requires [llm.complexity_routing] section".into(),
        )
    })?;

    // Resolve triage classification provider.
    let default_triage_name = pool
        .first()
        .map_or_default(zeph_core::config::ProviderEntry::effective_name);
    let triage_prov_name = cr.triage_provider.as_ref().map_or_else(
        || default_triage_name.as_str(),
        zeph_common::ProviderName::as_str,
    );
    let triage_provider = create_named_provider(triage_prov_name, config).map_err(|e| {
        BootstrapError::Provider(format!(
            "triage_provider '{triage_prov_name}' not found in [[llm.providers]]: {e}"
        ))
    })?;

    // Build tier provider list. Tiers not configured in the mapping are skipped.
    let tier_config: [(ComplexityTier, Option<&str>); 4] = [
        (ComplexityTier::Simple, cr.tiers.simple.as_deref()),
        (ComplexityTier::Medium, cr.tiers.medium.as_deref()),
        (ComplexityTier::Complex, cr.tiers.complex.as_deref()),
        (ComplexityTier::Expert, cr.tiers.expert.as_deref()),
    ];

    // Collect (tier, config_name, provider) triples.
    // Bypass detection compares config names (not provider.name()) to correctly distinguish
    // two pool entries using the same provider type (e.g., two Claude configs for Haiku + Opus).
    let mut tier_providers: Vec<(ComplexityTier, AnyProvider)> = Vec::new();
    let mut tier_config_names: Vec<&str> = Vec::new();
    for (tier, maybe_name) in &tier_config {
        let Some(name) = maybe_name else { continue };
        match create_named_provider(name, config) {
            Ok(p) => {
                tier_providers.push((*tier, p));
                tier_config_names.push(name);
            }
            Err(e) => {
                tracing::warn!(
                    tier = tier.as_str(),
                    provider = name,
                    error = %e,
                    "triage: skipping tier provider (not found in pool)"
                );
            }
        }
    }

    if tier_providers.is_empty() {
        // No tiers configured — fall through to single provider.
        tracing::warn!(
            "triage routing: no tier providers configured, \
             falling back to single provider"
        );
        return build_single_provider_from_pool(pool, config);
    }

    // bypass_single_provider: if all tiers reference the same config entry name, skip triage.
    if cr.bypass_single_provider
        && let Some(first_name) = tier_config_names
            .first()
            .copied()
            .filter(|&n| tier_config_names.iter().all(|m| *m == n))
    {
        tracing::debug!(
            provider = first_name,
            "triage routing: all tiers map to same config entry, bypassing triage"
        );
        return build_single_provider_from_pool(pool, config);
    }

    let mut router = TriageRouter::new(
        triage_provider,
        tier_providers,
        cr.triage_timeout_secs,
        cr.max_triage_tokens,
    );
    // #5859 critic F1: without this, TriageRouter::embed/embed_batch re-implement the same
    // "first supports_embeddings() == true tier wins" scan that RouterProvider used to have,
    // which can shadow a dedicated embed = true provider with a chat-only same-backend tier.
    match find_dedicated_embed_entry(pool) {
        Some(entry) => match build_provider_from_entry(entry, config, None) {
            Ok(p) => router = router.with_embed_provider(p),
            Err(e) => {
                tracing::warn!(
                    provider = entry.effective_name(),
                    error = %e,
                    "failed to build dedicated embed provider for triage routing, \
                     generic embed selection will be used"
                );
            }
        },
        None => log_no_dedicated_embed_provider(pool),
    }
    Ok(AnyProvider::Triage(Box::new(router)))
}

/// Index of the entry the main provider is built from, see [`LlmConfig::primary_index`].
fn primary_provider_index(pool: &[ProviderEntry]) -> usize {
    LlmConfig::primary_index(pool).unwrap_or(0)
}

/// Pick the default (or first) provider from the pool with fallback on failure.
pub(crate) fn build_single_provider_from_pool(
    pool: &[ProviderEntry],
    config: &Config,
) -> Result<AnyProvider, BootstrapError> {
    let primary_idx = primary_provider_index(pool);
    let primary = pool
        .get(primary_idx)
        .ok_or_else(|| BootstrapError::Provider("no LLM provider configured".to_owned()))?;
    match build_provider_from_entry(primary, config, None) {
        Ok(p) => Ok(p),
        Err(e) => {
            let name = primary.name.as_deref().unwrap_or("primary");
            tracing::warn!(provider = name, error = %e, "primary provider failed, trying next");
            for (i, entry) in pool.iter().enumerate() {
                if i == primary_idx {
                    continue;
                }
                match build_provider_from_entry(entry, config, None) {
                    Ok(p) => return Ok(p),
                    Err(e2) => {
                        tracing::warn!(
                            provider = entry.name.as_deref().unwrap_or("?"),
                            error = %e2,
                            "fallback provider failed"
                        );
                    }
                }
            }
            Err(BootstrapError::Provider(format!(
                "all providers in [[llm.providers]] failed to initialize; first error: {e}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::path::Path;

    use zeph_core::config::{Config, ProviderEntry, ProviderKind};
    use zeph_llm::any::AnyProvider;

    use super::build_all_pool_providers;

    #[test]
    fn excludes_embed_only_entry() {
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.llm.providers = vec![
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("chat".into()),
                model: Some("qwen3:8b".into()),
                embed: false,
                ..ProviderEntry::default()
            },
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("embedder".into()),
                model: Some("nomic-embed-text".into()),
                embed: true,
                ..ProviderEntry::default()
            },
        ];
        let providers = build_all_pool_providers(&config.llm.providers, &config).unwrap();
        assert_eq!(providers.len(), 1);
    }

    #[test]
    fn includes_all_non_embed_entries() {
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.llm.providers = vec![
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("chat1".into()),
                model: Some("qwen3:8b".into()),
                embed: false,
                ..ProviderEntry::default()
            },
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("chat2".into()),
                model: Some("qwen3:1.7b".into()),
                embed: false,
                ..ProviderEntry::default()
            },
        ];
        let providers = build_all_pool_providers(&config.llm.providers, &config).unwrap();
        assert_eq!(providers.len(), 2);
    }

    #[test]
    fn errors_when_all_providers_are_embed_only() {
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.llm.providers = vec![ProviderEntry {
            provider_type: ProviderKind::Ollama,
            name: Some("embedder".into()),
            model: Some("nomic-embed-text".into()),
            embed: true,
            ..ProviderEntry::default()
        }];
        let result = build_all_pool_providers(&config.llm.providers, &config);
        assert!(result.is_err());
    }

    #[test]
    fn build_single_provider_skips_embed_only_first_entry() {
        use super::build_single_provider_from_pool;

        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.llm.providers = vec![
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("embedder".into()),
                model: Some("nomic-embed-text".into()),
                embed: true,
                ..ProviderEntry::default()
            },
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("chat".into()),
                model: Some("qwen3:8b".into()),
                embed: false,
                ..ProviderEntry::default()
            },
        ];
        // build_single_provider_from_pool must select the non-embed entry (index 1) as primary.
        // For Ollama, provider construction succeeds without a live server.
        let result = build_single_provider_from_pool(&config.llm.providers, &config);
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
    }

    // ── one resolver (#7270) ─────────────────────────────────────────────────

    fn ollama_entry(name: &str, model: &str) -> ProviderEntry {
        ProviderEntry {
            provider_type: ProviderKind::Ollama,
            name: Some(name.into()),
            model: Some(model.into()),
            ..ProviderEntry::default()
        }
    }

    fn config_with(providers: Vec<ProviderEntry>) -> Config {
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.llm.providers = providers;
        config
    }

    fn unbuildable_entry(name: &str) -> ProviderEntry {
        ProviderEntry {
            provider_type: ProviderKind::Claude,
            name: Some(name.into()),
            ..ProviderEntry::default()
        }
    }

    #[test]
    fn named_provider_lookup_ignores_case_and_never_matches_a_type_string() {
        let config = config_with(vec![ollama_entry("fast", "qwen3:8b")]);
        assert!(super::create_named_provider("Fast", &config).is_ok());
        assert!(super::create_named_provider("ollama", &config).is_err());
    }

    #[test]
    fn summary_provider_accepts_a_name_or_the_type_shorthand() {
        let config = config_with(vec![ollama_entry("fast", "qwen3:8b")]);
        for spec in ["FAST", "ollama", "ollama/qwen3:1.7b", "Fast/qwen3:1.7b"] {
            assert!(
                super::create_summary_provider(spec, &config).is_ok(),
                "{spec}"
            );
        }
        assert!(super::create_summary_provider("claude", &config).is_err());
    }

    #[test]
    fn security_control_uses_the_named_entry() {
        use zeph_config::ProviderName;
        use zeph_llm::provider::LlmProvider as _;

        let config = config_with(vec![
            ollama_entry("main", "main-model"),
            ollama_entry("guard", "guard-model"),
        ]);
        let provider = super::create_security_control_provider(
            "security.guardrail.provider",
            &ProviderName::new("Guard"),
            &config,
        )
        .unwrap();
        assert_eq!(provider.effective_model_identifier(), "guard-model");
    }

    #[test]
    fn security_control_without_a_name_uses_the_primary_entry_as_a_leaf_under_routing() {
        use zeph_config::ProviderName;
        use zeph_llm::provider::LlmProvider as _;

        let mut config = config_with(vec![
            ollama_entry("first", "first-model"),
            ProviderEntry {
                default: true,
                ..ollama_entry("primary", "primary-model")
            },
        ]);
        config.llm.routing = zeph_core::config::LlmRoutingStrategy::Ema;
        let provider = super::create_security_control_provider(
            "security.guardrail.provider",
            &ProviderName::default(),
            &config,
        )
        .unwrap();
        assert!(!matches!(provider, AnyProvider::Router(_)));
        assert_eq!(provider.effective_model_identifier(), "primary-model");
    }

    #[test]
    fn security_control_names_its_field_for_an_unknown_entry() {
        use zeph_config::ProviderName;

        let config = config_with(vec![ollama_entry("fast", "qwen3:8b")]);
        let err = super::create_security_control_provider(
            "security.content_isolation.quarantine.model",
            &ProviderName::new("ollama"),
            &config,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("security.content_isolation.quarantine.model"),
            "{err}"
        );
    }

    #[test]
    fn security_control_does_not_fall_through_when_the_primary_cannot_be_built() {
        use zeph_config::ProviderName;

        let config = config_with(vec![
            unbuildable_entry("primary"),
            ollama_entry("other", "qwen3:8b"),
        ]);
        let err = super::create_security_control_provider(
            "security.guardrail.provider",
            &ProviderName::default(),
            &config,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("security.guardrail.provider"),
            "{err}"
        );
    }

    /// #7291: `[security.guardrail] model` must reach the provider that classifies.
    #[test]
    fn guardrail_model_overrides_the_resolved_entry_model() {
        use zeph_llm::provider::LlmProvider as _;

        let mut config = config_with(vec![
            ollama_entry("main", "main-model"),
            ollama_entry("guard", "guard-model"),
        ]);
        config.security.guardrail.model = Some("llama-guard-3:1b".into());
        for (provider, expected_name) in [("", "main"), ("guard", "guard")] {
            config.security.guardrail.provider = provider.into();
            let built = super::create_guardrail_provider(&config).unwrap();
            assert_eq!(built.effective_model_identifier(), "llama-guard-3:1b");
            assert_eq!(built.name(), expected_name);
        }
    }

    #[test]
    fn blank_guardrail_model_keeps_the_entry_model() {
        use zeph_llm::provider::LlmProvider as _;

        let mut config = config_with(vec![ollama_entry("main", "main-model")]);
        config.security.guardrail.model = Some("  ".into());
        let built = super::create_guardrail_provider(&config).unwrap();
        assert_eq!(built.effective_model_identifier(), "main-model");
    }

    #[test]
    fn guardrail_model_on_a_candle_entry_is_rejected() {
        let mut config = config_with(vec![ProviderEntry {
            provider_type: ProviderKind::Candle,
            name: Some("local".into()),
            ..ProviderEntry::default()
        }]);
        config.security.guardrail.model = Some("llama-guard-3:1b".into());
        let err = super::create_guardrail_provider(&config).unwrap_err();
        assert!(
            err.to_string().contains("security.guardrail.model"),
            "{err}"
        );
    }

    // ── resolve_index_embed_provider ─────────────────────────────────────────

    fn make_fallback() -> AnyProvider {
        use zeph_llm::ollama::OllamaProvider;
        AnyProvider::Ollama(OllamaProvider::new(
            "http://127.0.0.1:1",
            "fallback".into(),
            "fallback-embed".into(),
        ))
    }

    #[test]
    fn resolve_index_embed_provider_empty_returns_fallback() {
        use super::resolve_index_embed_provider;
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        // IndexConfig.embedding_provider defaults to None — empty path.
        let result = resolve_index_embed_provider(&config, make_fallback());
        assert_matches!(
            result,
            AnyProvider::Ollama(_),
            "expected fallback Ollama provider"
        );
    }

    #[test]
    fn resolve_index_embed_provider_unknown_name_returns_fallback() {
        use super::resolve_index_embed_provider;
        use zeph_common::ProviderName;
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.index.embedding_provider = Some(ProviderName::from("does-not-exist"));
        // No matching entry in llm.providers — should warn and return fallback.
        let result = resolve_index_embed_provider(&config, make_fallback());
        assert_matches!(
            result,
            AnyProvider::Ollama(_),
            "expected fallback Ollama provider on unknown name"
        );
    }

    #[test]
    fn resolve_index_embed_provider_known_name_resolves() {
        use super::resolve_index_embed_provider;
        use zeph_common::ProviderName;
        use zeph_llm::provider::LlmProvider as _;
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.llm.providers = vec![ProviderEntry {
            provider_type: ProviderKind::Ollama,
            name: Some("index-embed".into()),
            model: Some("nomic-embed-text".into()),
            embed: true,
            ..ProviderEntry::default()
        }];
        config.index.embedding_provider = Some(ProviderName::from("index-embed"));
        let result = resolve_index_embed_provider(&config, make_fallback());
        // model_identifier() proves the resolved provider was constructed, not the fallback returned.
        assert_ne!(
            result.model_identifier(),
            "fallback",
            "should not return the fallback"
        );
        assert_eq!(
            result.model_identifier(),
            "nomic-embed-text",
            "should use configured model"
        );
    }

    // ── apply_dedicated_embed_provider / embed routing (#5859) ────────────────

    #[tokio::test]
    async fn configured_reputation_reaches_the_router() {
        use zeph_core::config::LlmRoutingStrategy;
        use zeph_llm::router::QualityTarget;

        for routing in [LlmRoutingStrategy::Ema, LlmRoutingStrategy::Thompson] {
            for enabled in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let state = dir.path().join("reputation.json");
                let mut config = Config::load(Path::new("/nonexistent")).unwrap();
                config.llm.routing = routing;
                let mut router: zeph_config::RouterConfig = toml::from_str("").unwrap();
                router.thompson_state_path = Some(
                    dir.path()
                        .join("thompson.json")
                        .to_string_lossy()
                        .into_owned(),
                );
                router.reputation = Some(
                    toml::from_str(&format!(
                        "enabled = {enabled}\nstate_path = '{}'",
                        state.display()
                    ))
                    .unwrap(),
                );
                config.llm.router = Some(router);
                config.llm.providers = vec![ProviderEntry {
                    provider_type: ProviderKind::Ollama,
                    name: Some("chat".into()),
                    model: Some("qwen3:8b".into()),
                    ..ProviderEntry::default()
                }];

                let provider = super::create_provider_from_pool(&config).unwrap();
                provider.record_quality_outcome(QualityTarget::Provider("chat"), false);
                provider.save_router_state().await;

                assert_eq!(state.exists(), enabled, "{routing:?} enabled={enabled}");
                if enabled {
                    assert!(std::fs::read_to_string(&state).unwrap().contains("chat"));
                }
            }
        }
    }

    /// End-to-end regression for #5859 symptom 1: `build_all_pool_providers` excludes
    /// `embed = true` entries from the router's chat pool, so without
    /// `apply_dedicated_embed_provider` wiring the dedicated embedding entry, `embed()`
    /// falls through to whichever chat-only provider happens to also report
    /// `supports_embeddings() == true` (every `OllamaProvider`, unconditionally).
    ///
    /// The chat-only entry here points at an unreachable address, so if the router ever
    /// fell back to it for embedding, the call would fail instead of returning the mock
    /// server's fixed vector — a network-observable proxy for provider selection.
    #[tokio::test]
    async fn create_provider_from_pool_ema_routes_embed_to_dedicated_entry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeph_core::config::LlmRoutingStrategy;
        use zeph_llm::provider::LlmProvider as _;

        use super::create_provider_from_pool;

        let embed_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/embed"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "embeddings": [[4.2, 4.2]] })),
            )
            .mount(&embed_server)
            .await;

        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.llm.routing = LlmRoutingStrategy::Ema;
        config.llm.providers = vec![
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("embedder".into()),
                base_url: Some(embed_server.uri()),
                model: Some("nomic-embed-text".into()),
                embed: true,
                ..ProviderEntry::default()
            },
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("chat".into()),
                base_url: Some("http://127.0.0.1:1".into()),
                model: Some("qwen3:8b".into()),
                embed: false,
                ..ProviderEntry::default()
            },
        ];

        let provider =
            create_provider_from_pool(&config).expect("router construction must succeed");
        assert_matches!(
            provider,
            AnyProvider::Router(_),
            "Ema routing must produce a Router-wrapped provider"
        );

        let result = provider.embed("hello").await;
        assert_eq!(
            result.unwrap(),
            vec![4.2, 4.2],
            "embed() must route to the embed=true entry via the dedicated-embed-provider \
             side channel, not the unreachable chat-only entry"
        );
    }

    /// Same regression as above under the Cascade strategy, whose provider pool and
    /// `apply_dedicated_embed_provider` wiring path (`create_provider_from_pool`'s
    /// `LlmRoutingStrategy::Cascade` arm) is independent of the Ema arm.
    #[tokio::test]
    async fn create_provider_from_pool_cascade_routes_embed_to_dedicated_entry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeph_core::config::LlmRoutingStrategy;
        use zeph_llm::provider::LlmProvider as _;

        use super::create_provider_from_pool;

        let embed_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/embed"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "embeddings": [[1.5, 2.5]] })),
            )
            .mount(&embed_server)
            .await;

        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.llm.routing = LlmRoutingStrategy::Cascade;
        config.llm.providers = vec![
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("embedder".into()),
                base_url: Some(embed_server.uri()),
                model: Some("nomic-embed-text".into()),
                embed: true,
                ..ProviderEntry::default()
            },
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("chat".into()),
                base_url: Some("http://127.0.0.1:1".into()),
                model: Some("qwen3:8b".into()),
                embed: false,
                ..ProviderEntry::default()
            },
        ];

        let provider =
            create_provider_from_pool(&config).expect("router construction must succeed");
        assert_matches!(
            provider,
            AnyProvider::Router(_),
            "Cascade routing must produce a Router-wrapped provider"
        );

        let result = provider.embed("hello").await;
        assert_eq!(
            result.unwrap(),
            vec![1.5, 2.5],
            "embed() must route to the embed=true entry via the dedicated-embed-provider \
             side channel, not the unreachable chat-only entry"
        );
    }

    /// End-to-end regression for #5859 critic finding F1 under `routing = "triage"`:
    /// `build_triage_provider` wires the pool's `embed = true` entry into
    /// `TriageRouter::with_embed_provider` so `embed()` uses it directly instead of
    /// `TriageRouter::select_embed_provider`'s fallback scan for the first tier reporting
    /// `supports_embeddings() == true` — a scan that would otherwise be shadowed by an
    /// unrelated chat-only Ollama tier, exactly like the original `RouterProvider` bug.
    /// The `triage.rs` unit tests prove the `TriageRouter` selection logic in isolation;
    /// this test proves the bootstrap wiring (`find_dedicated_embed_entry` →
    /// `build_provider_from_entry` → `with_embed_provider`) is actually invoked.
    #[tokio::test]
    async fn build_triage_provider_routes_embed_to_dedicated_entry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeph_config::{ComplexityRoutingConfig, TierMapping};
        use zeph_core::config::LlmRoutingStrategy;
        use zeph_llm::provider::LlmProvider as _;

        use super::create_provider_from_pool;

        let embed_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/embed"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "embeddings": [[7.0, 8.0]] })),
            )
            .mount(&embed_server)
            .await;

        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.llm.routing = LlmRoutingStrategy::Triage;
        config.llm.providers = vec![
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("chat".into()),
                base_url: Some("http://127.0.0.1:1".into()),
                model: Some("qwen3:8b".into()),
                embed: false,
                ..ProviderEntry::default()
            },
            ProviderEntry {
                provider_type: ProviderKind::Ollama,
                name: Some("embedder".into()),
                base_url: Some(embed_server.uri()),
                model: Some("nomic-embed-text".into()),
                embed: true,
                ..ProviderEntry::default()
            },
        ];
        // bypass_single_provider = false: a single "simple" tier mapped to the sole
        // non-embed entry would otherwise be collapsed to build_single_provider_from_pool,
        // which does not exercise the TriageRouter/with_embed_provider path at all.
        config.llm.complexity_routing = Some(ComplexityRoutingConfig {
            triage_provider: None,
            bypass_single_provider: false,
            tiers: TierMapping {
                simple: Some("chat".into()),
                ..TierMapping::default()
            },
            max_triage_tokens: 50,
            triage_timeout_secs: 5,
            fallback_strategy: None,
        });

        let provider =
            create_provider_from_pool(&config).expect("triage router construction must succeed");
        assert_matches!(
            provider,
            AnyProvider::Triage(_),
            "routing = \"triage\" must produce a Triage-wrapped provider"
        );

        let result = provider.embed("hello").await;
        assert_eq!(
            result.unwrap(),
            vec![7.0, 8.0],
            "embed() must route to the embed=true entry via the dedicated-embed-provider \
             side channel, not the first tier reporting supports_embeddings() == true"
        );
    }
}
