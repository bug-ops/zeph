// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Complexity triage routing: pre-inference classification that selects the optimal
//! provider tier based on input difficulty.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use zeph_common::text::{CharLimit, estimate_tokens, truncate_chars};

use crate::any::AnyProvider;
use crate::embed::owned_strs;
use crate::error::LlmError;
use crate::provider::{
    ChatResponse, ChatStream, LlmFuture, LlmProvider, Message, MessageMetadata, Role,
    ToolDefinition,
};
use crate::status::StatusSender;
use crate::usage::{CallUsage, UsageSink};

use super::state::{MAX_DISCARDED_CALLS, ServedUsage};
use super::{messages_contain_image, strip_image_parts};

/// Complexity tier for input classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ComplexityTier {
    #[default]
    Simple,
    Medium,
    Complex,
    Expert,
}

impl ComplexityTier {
    /// Returns the display name for this tier.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Medium => "medium",
            Self::Complex => "complex",
            Self::Expert => "expert",
        }
    }

    /// Returns the ordered index (0 = cheapest/simplest).
    #[must_use]
    pub fn index(self) -> usize {
        match self {
            Self::Simple => 0,
            Self::Medium => 1,
            Self::Complex => 2,
            Self::Expert => 3,
        }
    }

    /// Returns tiers in ascending order (Simple -> Expert).
    #[must_use]
    pub fn ascending() -> [Self; 4] {
        [Self::Simple, Self::Medium, Self::Complex, Self::Expert]
    }
}

/// Result of triage classification.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TriageVerdict {
    pub tier: ComplexityTier,
    pub reason: String,
    #[serde(default)]
    pub large_context: bool,
}

/// Metrics counters for triage routing. All counters use `AtomicU64` for lock-free async access.
#[derive(Debug, Default)]
pub struct TriageMetrics {
    pub calls: AtomicU64,
    pub tier_simple: AtomicU64,
    pub tier_medium: AtomicU64,
    pub tier_complex: AtomicU64,
    pub tier_expert: AtomicU64,
    /// Fallbacks due to triage timeout or parse failure.
    pub timeout_fallbacks: AtomicU64,
    /// Context window auto-escalations.
    pub escalations: AtomicU64,
    /// Triage call latency accumulator (microseconds, for averaging).
    pub latency_us_total: AtomicU64,
}

impl TriageMetrics {
    fn record_tier(&self, tier: ComplexityTier) {
        match tier {
            ComplexityTier::Simple => self.tier_simple.fetch_add(1, Ordering::Relaxed),
            ComplexityTier::Medium => self.tier_medium.fetch_add(1, Ordering::Relaxed),
            ComplexityTier::Complex => self.tier_complex.fetch_add(1, Ordering::Relaxed),
            ComplexityTier::Expert => self.tier_expert.fetch_add(1, Ordering::Relaxed),
        };
    }

    /// Returns a snapshot: (simple, medium, complex, expert, fallbacks, escalations).
    #[must_use]
    pub fn snapshot(&self) -> (u64, u64, u64, u64, u64, u64) {
        (
            self.tier_simple.load(Ordering::Relaxed),
            self.tier_medium.load(Ordering::Relaxed),
            self.tier_complex.load(Ordering::Relaxed),
            self.tier_expert.load(Ordering::Relaxed),
            self.timeout_fallbacks.load(Ordering::Relaxed),
            self.escalations.load(Ordering::Relaxed),
        )
    }

    /// Average latency in microseconds (0 if no calls).
    #[must_use]
    pub fn avg_latency_us(&self) -> u64 {
        let calls = self.calls.load(Ordering::Relaxed);
        if calls == 0 {
            return 0;
        }
        self.latency_us_total.load(Ordering::Relaxed) / calls
    }
}

/// Sentinel for `last_provider_idx` meaning "no request completed yet".
const NO_LAST_PROVIDER: usize = usize::MAX;

fn elapsed_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Pre-inference complexity router. Classifies each request with a cheap triage model,
/// then delegates to the appropriate tier provider.
#[derive(Clone)]
pub struct TriageRouter {
    /// Cheap/fast model for classification.
    triage_provider: AnyProvider,
    /// Ordered list: (tier, provider). Simple first, Expert last.
    tier_providers: Vec<(ComplexityTier, AnyProvider)>,
    /// Index into `tier_providers` used when triage fails.
    default_index: usize,
    /// Triage call timeout.
    triage_timeout: Duration,
    // Reserved for future use: max_triage_tokens controls triage model output budget.
    _max_triage_tokens: u32,
    /// Metrics counters.
    metrics: Arc<TriageMetrics>,
    /// Index of the last-used tier provider (for token usage delegation).
    /// Shared via `Arc` so `Clone` copies see the same last-used state.
    /// Value `NO_LAST_PROVIDER` means no request has completed yet.
    last_provider_idx: Arc<AtomicUsize>,
    /// Usage of classification calls and superseded responses, billed but never the served
    /// response. Belongs to the usage slot, like `last_provider_idx`.
    discarded: Arc<Mutex<Vec<CallUsage>>>,
    /// Usage of the served response, copied from the tier instance that made the call: a clone
    /// of a tier starts with an empty tracker. Belongs to the usage slot.
    served: Arc<Mutex<Option<ServedUsage>>>,
    /// Router display name.
    name: String,
    /// Provider explicitly flagged `embed = true` in `[[llm.providers]]`, if configured.
    ///
    /// When set, [`Self::embed`]/[`Self::embed_batch`] use it directly instead of scanning
    /// `tier_providers` for the first one reporting `supports_embeddings() == true`. Without
    /// this, a chat-only tier provider sharing a backend type with the dedicated embedding
    /// provider (e.g. an `OllamaProvider` tier alongside a dedicated Ollama embedder) can
    /// shadow it, since `supports_embeddings()` conveys no information about which instance
    /// was actually configured for embeddings (#5859).
    dedicated_embed_provider: Option<Arc<AnyProvider>>,
}

impl std::fmt::Debug for TriageRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TriageRouter")
            .field("name", &self.name)
            .field(
                "tiers",
                &self
                    .tier_providers
                    .iter()
                    .map(|(t, _)| t.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl TriageRouter {
    /// Create a new `TriageRouter`.
    ///
    /// # Panics
    ///
    /// Panics if `tier_providers` is empty.
    #[must_use]
    pub fn new(
        triage_provider: AnyProvider,
        tier_providers: Vec<(ComplexityTier, AnyProvider)>,
        triage_timeout_secs: u64,
        max_triage_tokens: u32,
    ) -> Self {
        assert!(
            !tier_providers.is_empty(),
            "TriageRouter requires at least one tier provider"
        );
        // Default: first in list (lowest tier / cheapest).
        Self {
            triage_provider,
            tier_providers,
            default_index: 0,
            triage_timeout: Duration::from_secs(triage_timeout_secs),
            _max_triage_tokens: max_triage_tokens,
            metrics: Arc::new(TriageMetrics::default()),
            last_provider_idx: Arc::new(AtomicUsize::new(NO_LAST_PROVIDER)),
            discarded: Arc::default(),
            served: Arc::default(),
            name: "triage".to_owned(),
            dedicated_embed_provider: None,
        }
    }

    /// Reset the last-used tier, so a call dropped by a timeout cannot report the previous one.
    fn forget_last_provider(&self) {
        self.last_provider_idx
            .store(NO_LAST_PROVIDER, Ordering::Relaxed);
        *self.served.lock() = None;
    }

    /// Record that tier `idx` served the call with the usage `served` reports.
    fn record_tier_call(&self, idx: usize, served: ServedUsage) {
        self.last_provider_idx.store(idx, Ordering::Relaxed);
        *self.served.lock() = Some(served);
    }

    /// Give this clone a last-used tier slot of its own, so that concurrent calls on other
    /// clones do not change which tier its usage is read from.
    pub(crate) fn with_own_usage_slot(mut self) -> Self {
        self.last_provider_idx = Arc::new(AtomicUsize::new(NO_LAST_PROVIDER));
        self.discarded = Arc::default();
        self.served = Arc::default();
        self
    }

    /// Take the usage of the classification calls and of the tiers' own discarded attempts.
    pub(crate) fn take_discarded_usage(&self) -> Vec<CallUsage> {
        let mut calls = std::mem::take(&mut *self.discarded.lock());
        for (_, provider) in &self.tier_providers {
            calls.extend(provider.take_discarded_usage());
        }
        calls
    }

    fn discard_classification(&self, provider: &AnyProvider, started: std::time::Instant) {
        provider
            .take_discarded_usage()
            .into_iter()
            .chain(CallUsage::from_provider(provider, elapsed_ms(started)))
            .for_each(|call| self.push_discarded(call));
    }

    fn push_discarded(&self, call: CallUsage) {
        let mut discarded = self.discarded.lock();
        if discarded.len() >= MAX_DISCARDED_CALLS {
            discarded.remove(0);
        }
        discarded.push(call);
    }

    /// Register the provider explicitly flagged `embed = true` in `[[llm.providers]]`.
    ///
    /// `embed()`/`embed_batch()` use this provider directly instead of scanning
    /// `tier_providers` for the first one reporting `supports_embeddings() == true`, which
    /// conveys no information about which tier instance was actually configured for
    /// embeddings (#5859).
    #[must_use]
    pub fn with_embed_provider(mut self, provider: AnyProvider) -> Self {
        self.dedicated_embed_provider = Some(Arc::new(provider));
        self
    }

    /// Apply `overrides` to every tier provider.
    pub(crate) fn override_tiers(&mut self, overrides: &crate::provider::GenerationOverrides) {
        for (_, provider) in &mut self.tier_providers {
            *provider = provider
                .clone()
                .with_generation_overrides(overrides.clone());
        }
    }

    /// Propagate a status sender to all tier providers.
    pub fn set_status_tx(&mut self, tx: &StatusSender) {
        for (_, provider) in &mut self.tier_providers {
            provider.set_status_tx(tx.clone());
        }
    }

    /// Report the embedding requests of every provider this router can embed with to `sink`.
    pub(crate) fn with_embed_usage_sink(mut self, sink: &UsageSink) -> Self {
        let metered = |p: &AnyProvider| p.clone().with_embed_usage_sink(Arc::clone(sink));
        self.triage_provider = metered(&self.triage_provider);
        for (_, provider) in &mut self.tier_providers {
            *provider = metered(provider);
        }
        self.dedicated_embed_provider =
            self.dedicated_embed_provider.map(|p| Arc::new(metered(&p)));
        self
    }

    /// Resolve the provider to use for `embed`/`embed_batch`.
    ///
    /// Prefers the dedicated `embed = true` provider, when configured via
    /// [`with_embed_provider`](Self::with_embed_provider), over the first embedding-capable
    /// tier provider, then the triage provider (the latter so that tool schema filter
    /// initialization works when `routing = "triage"` even without a dedicated embedder).
    fn select_embed_provider(&self) -> Option<AnyProvider> {
        if let Some(dedicated) = self.dedicated_embed_provider.as_deref() {
            return Some(dedicated.clone());
        }
        self.tier_providers
            .iter()
            .find(|(_, p)| p.supports_embeddings())
            .map(|(_, p)| p.clone())
            .or_else(|| {
                self.triage_provider
                    .supports_embeddings()
                    .then(|| self.triage_provider.clone())
            })
    }

    /// Name of the tier provider that served the last request, `None` before the first one.
    pub(crate) fn serving_provider_name(&self) -> Option<String> {
        let idx = self.last_provider_idx.load(Ordering::Relaxed);
        self.tier_providers
            .get(idx)
            .map(|(_, p)| p.name().to_owned())
    }

    /// Model of the tier that [`effective_model_identifier`](LlmProvider::effective_model_identifier)
    /// resolves to, looking through nested routers.
    pub(crate) fn serving_model(&self) -> Option<&str> {
        let idx = self.capability_target_index()?;
        self.tier_providers.get(idx)?.1.serving_model()
    }

    /// Returns a reference to the metrics.
    #[must_use]
    pub fn metrics(&self) -> &Arc<TriageMetrics> {
        &self.metrics
    }

    /// Resolve the pool index that runtime capability commands (`/think-tokens`,
    /// `/reasoning-effort`) target: the tier provider that served the most recent request, or
    /// `default_index` as a deterministic fallback (FR-006) when no request has completed yet
    /// this session. Returns `None` only for an empty pool (unreachable in practice — `new`
    /// panics on an empty `tier_providers`).
    fn capability_target_index(&self) -> Option<usize> {
        if self.tier_providers.is_empty() {
            return None;
        }
        let idx = self.last_provider_idx.load(Ordering::Relaxed);
        Some(if idx == NO_LAST_PROVIDER {
            self.default_index
        } else {
            idx
        })
    }

    /// Delegated implementation of [`crate::any::AnyProvider::set_thinking_budget`] for
    /// `Self::Triage`. `tier_providers` is a plain owned `Vec`, so the mutation is a direct
    /// `&mut self` index — no `Arc` rebuild dance is needed (unlike
    /// [`crate::router::RouterProvider`]).
    ///
    /// # Errors
    ///
    /// Returns [`LlmError::ModelCapabilityMismatch`] naming `"triage"` when the pool is empty,
    /// or the real inner provider's own error when it does not support a thinking-token budget.
    pub(crate) fn set_thinking_budget_delegated(
        &mut self,
        budget: Option<u32>,
    ) -> Result<(), LlmError> {
        let (idx, (_, provider)) = self
            .capability_target_index()
            .and_then(|idx| Some((idx, self.tier_providers.get_mut(idx)?)))
            .ok_or_else(|| LlmError::ModelCapabilityMismatch {
                provider: "triage".to_owned(),
                message: "triage router has no configured tier providers".into(),
            })?;
        tracing::debug!(
            target_idx = idx,
            "triage: delegating set_thinking_budget to applicable tier provider"
        );
        provider.set_thinking_budget(budget)
    }

    /// Delegated implementation of [`crate::any::AnyProvider::apply_reasoning_effort`] for
    /// `Self::Triage`.
    ///
    /// # Errors
    ///
    /// Returns [`LlmError::ModelCapabilityMismatch`] naming `"triage"` when the pool is empty,
    /// or the real inner provider's own error when it does not support a reasoning-effort level.
    pub(crate) fn apply_reasoning_effort_delegated(
        &mut self,
        effort: crate::any::ReasoningEffort,
    ) -> Result<(), LlmError> {
        let (idx, (_, provider)) = self
            .capability_target_index()
            .and_then(|idx| Some((idx, self.tier_providers.get_mut(idx)?)))
            .ok_or_else(|| LlmError::ModelCapabilityMismatch {
                provider: "triage".to_owned(),
                message: "triage router has no configured tier providers".into(),
            })?;
        tracing::debug!(
            target_idx = idx,
            "triage: delegating apply_reasoning_effort to applicable tier provider"
        );
        provider.apply_reasoning_effort(effort)
    }

    /// Delegated implementation of [`crate::any::AnyProvider::current_thinking_budget`] for
    /// `Self::Triage`.
    #[must_use]
    pub(crate) fn current_thinking_budget_delegated(&self) -> Option<u32> {
        let idx = self.capability_target_index()?;
        self.tier_providers.get(idx)?.1.current_thinking_budget()
    }

    /// Delegated implementation of [`crate::any::AnyProvider::current_reasoning_effort`] for
    /// `Self::Triage`.
    #[must_use]
    pub(crate) fn current_reasoning_effort_delegated(&self) -> Option<String> {
        let idx = self.capability_target_index()?;
        self.tier_providers.get(idx)?.1.current_reasoning_effort()
    }

    /// Delegated implementation of [`crate::any::AnyProvider::capability_delegation_advisory`]
    /// for `Self::Triage`.
    ///
    /// Returns `None` when there is at most one tier provider (unambiguous target). With more
    /// than one, per-turn classification can select a different tier provider than the one just
    /// configured — see spec `071-router-thinking-budget-delegation` §5.
    #[must_use]
    pub(crate) fn capability_delegation_advisory(&self) -> Option<String> {
        if self.tier_providers.len() <= 1 {
            return None;
        }
        let idx = self.capability_target_index()?;
        let name = self.tier_providers.get(idx)?.1.name();
        Some(format!(
            "applied to {name}; routing=triage may select a different provider on the next turn"
        ))
    }

    /// Classify the last user message and return the selected provider index into `tier_providers`.
    /// On failure (timeout, parse error), returns `default_index`.
    #[tracing::instrument(name = "llm.router.triage.classify", skip_all)]
    async fn classify(&self, messages: &[Message]) -> usize {
        let start = std::time::Instant::now();
        self.metrics.calls.fetch_add(1, Ordering::Relaxed);

        let result = self.try_classify(messages).await;

        let elapsed = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.metrics
            .latency_us_total
            .fetch_add(elapsed, Ordering::Relaxed);

        if let Some(tier) = result {
            self.metrics.record_tier(tier);
            self.select_provider_for_tier(tier)
        } else {
            self.metrics
                .timeout_fallbacks
                .fetch_add(1, Ordering::Relaxed);
            tracing::warn!("triage classification failed, falling back to default provider");
            self.default_index
        }
    }

    #[tracing::instrument(name = "llm.router.triage.try_classify", skip_all)]
    async fn try_classify(&self, messages: &[Message]) -> Option<ComplexityTier> {
        let Some(prompt) = build_triage_prompt(messages) else {
            tracing::warn!("triage: no user query message in context");
            return None;
        };
        let triage_msg = Message {
            role: Role::User,
            content: prompt,
            parts: vec![],
            metadata: MessageMetadata::default(),
        };

        let classifier = self.triage_provider.attempt_instance();
        let started = std::time::Instant::now();
        let triage_result =
            tokio::time::timeout(self.triage_timeout, classifier.chat(&[triage_msg])).await;
        self.discard_classification(&classifier, started);

        let raw = match triage_result {
            Ok(Ok(text)) => text,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "triage provider returned error");
                return None;
            }
            Err(_elapsed) => {
                tracing::warn!(
                    timeout_secs = self.triage_timeout.as_secs(),
                    "triage call timed out"
                );
                return None;
            }
        };

        parse_tier_from_response(&raw)
    }

    /// Find the best provider index for the given tier, with fallback escalation.
    /// If the exact tier is not present, escalate to the next higher tier.
    fn select_provider_for_tier(&self, tier: ComplexityTier) -> usize {
        // Try exact match first.
        if let Some(idx) = self.tier_providers.iter().position(|(t, _)| *t == tier) {
            return idx;
        }
        // Escalate: try higher tiers in ascending order.
        for candidate in ComplexityTier::ascending() {
            if candidate.index() > tier.index()
                && let Some(idx) = self
                    .tier_providers
                    .iter()
                    .position(|(t, _)| *t == candidate)
            {
                tracing::debug!(
                    tier = tier.as_str(),
                    escalated_to = candidate.as_str(),
                    "triage: tier not configured, escalating"
                );
                return idx;
            }
        }
        // Descend if no higher tier found.
        for candidate in ComplexityTier::ascending().into_iter().rev() {
            if candidate.index() < tier.index()
                && let Some(idx) = self
                    .tier_providers
                    .iter()
                    .position(|(t, _)| *t == candidate)
            {
                return idx;
            }
        }
        self.default_index
    }

    /// Apply D6 context window check: if context tokens exceed 80% of the selected
    /// provider's window, escalate to the smallest provider whose window fits.
    /// When `context_window()` returns `None`, skip the check (MF-3).
    fn maybe_escalate_for_context(&self, idx: usize, context_tokens: usize) -> usize {
        let Some((current_tier, current)) = self.tier_providers.get(idx) else {
            return idx;
        };
        let Some(window) = current.context_window() else {
            return idx;
        };
        if context_tokens <= window * 4 / 5 {
            return idx;
        }
        // Current window too small; find the smallest provider that fits.
        // tier_providers is ordered smallest→largest; first fit wins.
        let fitting = self.tier_providers.iter().enumerate().find(|(_, (_, p))| {
            p.context_window()
                .is_some_and(|w| w > window && context_tokens <= w * 4 / 5)
        });
        let Some((best, (best_tier, _))) = fitting else {
            return idx;
        };
        self.metrics.escalations.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(
            original_tier = current_tier.as_str(),
            escalated_tier = best_tier.as_str(),
            context_tokens,
            "triage: auto-escalated due to context window overflow"
        );
        best
    }

    /// Ensure the tier selected by classification supports tool use, escalating to the
    /// nearest tool-capable tier if it does not — mirroring `RouterProvider::chat_with_tools`'s
    /// `supports_tool_use()` gate. Prefers escalating to a higher tier first, falling back to a
    /// lower tier when no higher tier supports tools.
    ///
    /// Every candidate — in both scan directions — must also fit `context_tokens` within its
    /// context window (if known), using the same 80%-of-window threshold as
    /// `maybe_escalate_for_context`. Without this, escalating to a different tier for tool
    /// support could silently undo the context-fit guarantee `maybe_escalate_for_context`
    /// already established for `idx`. The check is applied uniformly to both directions rather
    /// than relying on tiers having non-decreasing context windows.
    ///
    /// Returns `None` when no configured tier supports tool use within the required context
    /// budget.
    fn escalate_for_tool_support(&self, idx: usize, context_tokens: usize) -> Option<usize> {
        let (current_tier, current) = self.tier_providers.get(idx)?;
        if current.supports_tool_use() {
            return Some(idx);
        }
        let current_tier = *current_tier;
        let fits_context = |provider: &AnyProvider| {
            provider
                .context_window()
                .is_none_or(|window| context_tokens <= window * 4 / 5)
        };
        let escalated = ComplexityTier::ascending()
            .into_iter()
            .filter(|t| t.index() > current_tier.index())
            .find_map(|t| {
                self.tier_providers
                    .iter()
                    .position(|(pt, p)| *pt == t && p.supports_tool_use() && fits_context(p))
                    .map(|i| (i, t))
            })
            .or_else(|| {
                ComplexityTier::ascending()
                    .into_iter()
                    .rev()
                    .filter(|t| t.index() < current_tier.index())
                    .find_map(|t| {
                        self.tier_providers
                            .iter()
                            .position(|(pt, p)| {
                                *pt == t && p.supports_tool_use() && fits_context(p)
                            })
                            .map(|i| (i, t))
                    })
            });
        if let Some((_, new_tier)) = escalated {
            self.metrics.escalations.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                original_tier = current_tier.as_str(),
                escalated_tier = new_tier.as_str(),
                context_tokens,
                "triage: escalated for tool-use support"
            );
        }
        escalated.map(|(i, _)| i)
    }

    /// Ensure the tier selected for a request carrying tool-result `MessagePart::Image`
    /// parts is vision-capable, escalating like [`Self::escalate_for_tool_support`] — prefers
    /// a higher tier first, falls back to a lower tier, and every candidate must also support
    /// tool use and fit `context_tokens` (spec-072 §3.3, C3).
    ///
    /// Returns `None` when no configured tier can serve the request with vision support
    /// within the required context/tool-use budget — the caller must then strip the `Image`
    /// parts before dispatch so the request never reaches an incapable tier as a 400/422.
    fn escalate_for_vision_support(&self, idx: usize, context_tokens: usize) -> Option<usize> {
        let (current_tier, current) = self.tier_providers.get(idx)?;
        if current.supports_vision() {
            return Some(idx);
        }
        let current_tier = *current_tier;
        let fits = |provider: &AnyProvider| {
            provider.supports_vision()
                && provider.supports_tool_use()
                && provider
                    .context_window()
                    .is_none_or(|window| context_tokens <= window * 4 / 5)
        };
        let escalated = ComplexityTier::ascending()
            .into_iter()
            .filter(|t| t.index() > current_tier.index())
            .find_map(|t| {
                self.tier_providers
                    .iter()
                    .position(|(pt, p)| *pt == t && fits(p))
                    .map(|i| (i, t))
            })
            .or_else(|| {
                ComplexityTier::ascending()
                    .into_iter()
                    .rev()
                    .filter(|t| t.index() < current_tier.index())
                    .find_map(|t| {
                        self.tier_providers
                            .iter()
                            .position(|(pt, p)| *pt == t && fits(p))
                            .map(|i| (i, t))
                    })
            });
        if let Some((_, new_tier)) = escalated {
            self.metrics.escalations.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                original_tier = current_tier.as_str(),
                escalated_tier = new_tier.as_str(),
                context_tokens,
                "triage: escalated for vision support"
            );
        }
        escalated.map(|(i, _)| i)
    }
}

/// Build the classification prompt from the turn's user query, or `None` when the context has
/// no user query message (the caller then takes the triage-failure path).
fn build_triage_prompt(messages: &[Message]) -> Option<String> {
    let query = crate::provider::turn_query_message(messages)?;
    // Truncate to keep triage cost minimal (~120 input tokens).
    let truncated = truncate_chars(query.content.as_str(), CharLimit::new(400));

    Some(format!(
        r#"Classify the complexity of the following user request. Consider:
- Number of reasoning steps required
- Domain expertise needed
- Whether the task is well-defined or open-ended

Tiers:
- simple: greeting, factual lookup, yes/no, single-step task
- medium: multi-step but well-defined, moderate reasoning
- complex: deep analysis, multi-turn planning, creative synthesis, debugging
- expert: domain expertise, long-form generation, system architecture, research

User message:
{truncated}

Respond ONLY with JSON: {{"tier":"simple|medium|complex|expert","reason":"...","large_context":false}}"#
    ))
}

fn parse_tier_from_response(raw: &str) -> Option<ComplexityTier> {
    // Try JSON parse first.
    if let Ok(verdict) = serde_json::from_str::<TriageVerdict>(raw) {
        return Some(verdict.tier);
    }
    // Try extracting from partial/embedded JSON.
    let trimmed = raw.trim();
    if let Some(json_fragment) = zeph_common::llm_response::extract_json_object_slice(trimmed)
        && let Ok(verdict) = serde_json::from_str::<TriageVerdict>(json_fragment)
    {
        return Some(verdict.tier);
    }
    // Substring fallback: look for tier value patterns in the raw text.
    for (needle, tier) in [
        ("\"simple\"", ComplexityTier::Simple),
        ("\"medium\"", ComplexityTier::Medium),
        ("\"complex\"", ComplexityTier::Complex),
        ("\"expert\"", ComplexityTier::Expert),
    ] {
        // Only match when preceded by "tier" key to avoid false positives.
        if let Some((_, after_key)) = raw.split_once("\"tier\"") {
            if after_key.contains(needle) {
                return Some(tier);
            }
        } else if raw.contains(needle) {
            return Some(tier);
        }
    }
    None
}

impl LlmProvider for TriageRouter {
    fn name(&self) -> &str {
        &self.name
    }

    // Mirrors the `capability_target_index` read pattern already used by
    // `/think-tokens` / `/reasoning-effort` command targeting: correct as long as
    // the tool loop stays sequential per turn (no interleaving dispatch between the
    // call that sets `last_provider_idx` and this read) — same invariant
    // `record_quality_outcome`-style attribution already relies on for Router.
    fn effective_model_identifier(&self) -> &str {
        self.capability_target_index()
            .and_then(|idx| self.tier_providers.get(idx))
            .map_or("", |(_, p)| p.model_identifier())
    }

    fn context_window(&self) -> Option<usize> {
        // Return the largest context window across all tier providers.
        self.tier_providers
            .iter()
            .filter_map(|(_, p)| p.context_window())
            .max()
    }

    fn supports_streaming(&self) -> bool {
        self.tier_providers
            .iter()
            .any(|(_, p)| p.supports_streaming())
    }

    fn supports_embeddings(&self) -> bool {
        self.tier_providers
            .iter()
            .any(|(_, p)| p.supports_embeddings())
            || self.triage_provider.supports_embeddings()
    }

    fn supports_structured_output(&self) -> bool {
        false
    }

    fn supports_vision(&self) -> bool {
        self.tier_providers.iter().any(|(_, p)| p.supports_vision())
    }

    fn supports_tool_use(&self) -> bool {
        self.tier_providers
            .iter()
            .any(|(_, p)| p.supports_tool_use())
    }

    // `TriageRouter::chat`/`embed`* dispatch into `AnyProvider`, which can itself hold
    // a nested `Router`/`Triage` variant — a recursive call graph. Returning a boxed
    // `LlmFuture` instead of `impl Future + Send` erases the concrete type at this
    // boundary; an opaque RPIT return here is self-referential and overflows the
    // compiler's opaque-type auto-trait check (see `LlmFuture` docs).
    #[expect(
        refining_impl_trait_reachable,
        reason = "embed keeps this narrowly scoped lint exception at the item that requires it"
    )]
    fn embed(&self, text: &str) -> LlmFuture<Vec<f32>> {
        let embed_provider = self.select_embed_provider();

        let name = self.name.clone();
        let text = text.to_owned();
        Box::pin(async move {
            match embed_provider {
                Some(p) => p.embed(&text).await,
                None => Err(LlmError::EmbedUnsupported { provider: name }),
            }
        })
    }

    // See the `embed` doc comment above — same recursive-call-graph rationale applies.
    #[expect(
        refining_impl_trait_reachable,
        reason = "embed_batch keeps this narrowly scoped lint exception at the item that requires it"
    )]
    fn embed_batch(&self, texts: &[&str]) -> LlmFuture<Vec<Vec<f32>>> {
        let embed_provider = self.select_embed_provider();

        let name = self.name.clone();
        let owned = owned_strs(texts);
        Box::pin(async move {
            match embed_provider {
                Some(p) => {
                    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
                    p.embed_batch(&refs).await
                }
                None => Err(LlmError::EmbedUnsupported { provider: name }),
            }
        })
    }

    /// Classify + delegate: each method independently performs triage (MF-2).
    // See the `embed` doc comment above — same recursive-call-graph rationale applies.
    #[expect(
        refining_impl_trait_reachable,
        reason = "chat keeps this narrowly scoped lint exception at the item that requires it"
    )]
    fn chat(&self, messages: &[Message]) -> LlmFuture<String> {
        let router = self.clone();
        let messages = messages.to_vec();
        Box::pin(async move {
            router.forget_last_provider();
            let context_tokens: usize = messages.iter().map(|m| estimate_tokens(&m.content)).sum();
            let idx = router.classify(&messages).await;
            let idx = router.maybe_escalate_for_context(idx, context_tokens);
            let Some((tier, provider)) = router.tier_providers.get(idx) else {
                return Err(LlmError::NoProviders);
            };
            tracing::debug!(
                tier = tier.as_str(),
                provider = provider.name(),
                "triage routing: chat"
            );
            let started = std::time::Instant::now();
            let result = provider.chat(&messages).await;
            router.record_tier_call(idx, ServedUsage::of(provider, elapsed_ms(started)));
            result
        })
    }

    /// Classify + delegate: each method independently performs triage (MF-2).
    // See the `embed` doc comment above — same recursive-call-graph rationale applies.
    #[expect(
        refining_impl_trait_reachable,
        reason = "chat_stream keeps this narrowly scoped lint exception at the item that requires it"
    )]
    fn chat_stream(&self, messages: &[Message]) -> LlmFuture<ChatStream> {
        let router = self.clone();
        let messages = messages.to_vec();
        Box::pin(async move {
            router.forget_last_provider();
            let context_tokens: usize = messages.iter().map(|m| estimate_tokens(&m.content)).sum();
            let idx = router.classify(&messages).await;
            let idx = router.maybe_escalate_for_context(idx, context_tokens);
            let Some((tier, provider)) = router.tier_providers.get(idx) else {
                return Err(LlmError::NoProviders);
            };
            tracing::debug!(
                tier = tier.as_str(),
                provider = provider.name(),
                "triage routing: chat_stream"
            );
            let started = std::time::Instant::now();
            let result = provider.chat_stream(&messages).await;
            router.record_tier_call(idx, ServedUsage::of_stream(provider, elapsed_ms(started)));
            result
        })
    }

    /// Classify + delegate: each method independently performs triage (MF-2).
    ///
    /// When `messages` carries a tool-result `MessagePart::Image` sibling (spec-072), the
    /// selected tier is additionally escalated to guarantee vision support; if no tier can
    /// serve the request with vision support, the `Image` part(s) are stripped before dispatch
    /// so the request never reaches an incapable tier as a 400/422 (C3, AC-6) — the text
    /// placeholder remains as the guaranteed fallback.
    // See the `embed` doc comment above — same recursive-call-graph rationale applies.
    #[expect(
        refining_impl_trait_reachable,
        reason = "chat_with_tools keeps this narrowly scoped lint exception at the item that requires it"
    )]
    fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> LlmFuture<ChatResponse> {
        let router = self.clone();
        let messages = messages.to_vec();
        let tools = tools.to_vec();
        Box::pin(async move {
            router.forget_last_provider();
            let context_tokens: usize = messages.iter().map(|m| estimate_tokens(&m.content)).sum();
            let idx = router.classify(&messages).await;
            let idx = router.maybe_escalate_for_context(idx, context_tokens);
            let Some(idx) = router.escalate_for_tool_support(idx, context_tokens) else {
                tracing::warn!("triage: no tier provider supports tool use");
                return Err(LlmError::NoProviders);
            };

            let (idx, messages) = if !messages_contain_image(&messages) {
                (idx, messages)
            } else if let Some(vision_idx) = router.escalate_for_vision_support(idx, context_tokens)
            {
                (vision_idx, messages)
            } else {
                tracing::warn!(
                    "triage: no vision-capable tier available for image-bearing request, \
                     dropping image part(s) (text placeholder remains)"
                );
                (idx, strip_image_parts(&messages))
            };

            let Some((tier, provider)) = router.tier_providers.get(idx) else {
                return Err(LlmError::NoProviders);
            };
            tracing::debug!(
                tier = tier.as_str(),
                provider = provider.name(),
                "triage routing: chat_with_tools"
            );
            let started = std::time::Instant::now();
            let result = provider.chat_with_tools(&messages, &tools).await;
            router.record_tier_call(idx, ServedUsage::of(provider, elapsed_ms(started)));
            result
        })
    }

    fn thinking_binding(&self) -> crate::provider::ThinkingBinding {
        if self
            .tier_providers
            .iter()
            .any(|(_, p)| p.thinking_binding() == crate::provider::ThinkingBinding::PrefixBound)
        {
            crate::provider::ThinkingBinding::PrefixBound
        } else {
            crate::provider::ThinkingBinding::Unbound
        }
    }

    fn prefix_cache(&self) -> crate::provider::PrefixCache {
        self.tier_providers
            .iter()
            .fold(crate::provider::PrefixCache::None, |acc, (_, p)| {
                acc.or(p.prefix_cache())
            })
    }

    fn last_response_usage(&self) -> Option<crate::provider::ResponseUsage> {
        self.served.lock().as_ref()?.usage()
    }

    fn supersede_response_usage(&self) {
        let served = self.served.lock().take();
        if let Some(call) = served.and_then(ServedUsage::into_call) {
            self.push_discarded(call);
        }
    }

    fn last_ttft_ms(&self) -> Option<u64> {
        self.served.lock().as_ref()?.ttft_ms()
    }

    fn debug_request_json(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        stream: bool,
    ) -> serde_json::Value {
        // Use the last-selected tier provider when available; fall back to the first tier.
        let idx = self.last_provider_idx.load(Ordering::Relaxed);
        let provider = if idx == NO_LAST_PROVIDER {
            self.tier_providers.first().map(|(_, p)| p)
        } else {
            self.tier_providers.get(idx).map(|(_, p)| p)
        };
        provider.map_or(serde_json::Value::Null, |p| {
            p.debug_request_json(messages, tools, stream)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockProvider;
    use std::assert_matches;

    fn mock_provider(name: &str) -> AnyProvider {
        let mut p = MockProvider::default();
        p.name_override = Some(name.to_owned());
        AnyProvider::Mock(p)
    }

    /// A call dropped by an outer timeout must not leave the previous tier's usage readable.
    #[tokio::test]
    async fn triage_cancelled_call_does_not_report_the_previous_usage() {
        let usage = crate::provider::ResponseUsage {
            input: 5,
            output: 6,
            ..crate::provider::ResponseUsage::default()
        };
        // A router tier shares its usage slot with the per-call clone, so it is readable here.
        let tier = AnyProvider::Router(Box::new(crate::router::RouterProvider::new(vec![
            AnyProvider::Mock(
                MockProvider::with_responses(vec!["ok".into()]).with_published_usage(usage),
            ),
        ])));
        // The second classification hangs, so the call is dropped before it reaches a tier.
        let classifier = MockProvider::with_responses(vec![r#"{"tier": "simple"}"#.into()])
            .with_per_call_delays(vec![0, 200]);
        let router = TriageRouter::new(
            AnyProvider::Mock(classifier),
            vec![(ComplexityTier::Simple, tier)],
            5,
            100,
        );
        let msgs = vec![make_user_msg("q")];

        router.chat(&msgs).await.unwrap();
        assert_eq!(router.last_response_usage(), Some(usage));
        let short = std::time::Duration::from_millis(10);
        assert!(
            tokio::time::timeout(short, router.chat(&msgs))
                .await
                .is_err()
        );
        assert_eq!(router.last_response_usage(), None);
    }

    fn triage_mock(response: &str) -> AnyProvider {
        AnyProvider::Mock(MockProvider::with_responses(vec![response.to_owned()]))
    }

    fn make_user_msg(text: &str) -> Message {
        Message {
            role: Role::User,
            content: text.to_owned(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }
    }

    // ── #5883: capability delegation (/think-tokens, /reasoning-effort) ────

    #[test]
    fn triage_capability_target_falls_back_to_default_index_before_first_call() {
        let router = TriageRouter::new(
            mock_provider("triage-model"),
            vec![
                (ComplexityTier::Simple, mock_provider("simple")),
                (ComplexityTier::Expert, mock_provider("expert")),
            ],
            5,
            100,
        );
        assert_eq!(router.capability_target_index(), Some(0));
    }

    #[test]
    fn triage_set_thinking_budget_delegates_to_last_provider_idx() {
        let mut router = TriageRouter::new(
            mock_provider("triage-model"),
            vec![
                (ComplexityTier::Simple, mock_provider("simple")),
                (
                    ComplexityTier::Expert,
                    AnyProvider::Claude(crate::claude::ClaudeProvider::new(
                        "k".into(),
                        "m".into(),
                        1024,
                    )),
                ),
            ],
            5,
            100,
        );
        router.last_provider_idx.store(1, Ordering::Relaxed);

        router.set_thinking_budget_delegated(Some(2048)).unwrap();

        assert_eq!(
            router.tier_providers[1].1.current_thinking_budget(),
            Some(2048)
        );
        // The un-targeted tier provider must be untouched.
        assert_eq!(router.tier_providers[0].1.current_thinking_budget(), None);
    }

    #[test]
    fn triage_set_thinking_budget_names_real_inner_provider_on_mismatch() {
        // Mock does not support a thinking-token budget — FR-005: the error must name the
        // real inner provider, not the generic "triage" string.
        let mut router = TriageRouter::new(
            mock_provider("triage-model"),
            vec![(ComplexityTier::Simple, mock_provider("simple"))],
            5,
            100,
        );
        let err = router
            .set_thinking_budget_delegated(Some(1024))
            .unwrap_err();
        match err {
            LlmError::ModelCapabilityMismatch { provider, .. } => {
                assert_eq!(provider, "simple");
            }
            other => panic!("expected ModelCapabilityMismatch naming simple, got {other:?}"),
        }
    }

    #[test]
    fn triage_capability_delegation_advisory_present_for_multi_tier_pool() {
        let router = TriageRouter::new(
            mock_provider("triage-model"),
            vec![
                (ComplexityTier::Simple, mock_provider("simple")),
                (ComplexityTier::Expert, mock_provider("expert")),
            ],
            5,
            100,
        );
        let advisory = router.capability_delegation_advisory();
        assert!(advisory.is_some());
        assert!(advisory.unwrap().contains("simple"));
    }

    #[test]
    fn triage_capability_delegation_advisory_absent_for_single_tier_pool() {
        let router = TriageRouter::new(
            mock_provider("triage-model"),
            vec![(ComplexityTier::Simple, mock_provider("simple"))],
            5,
            100,
        );
        assert_eq!(router.capability_delegation_advisory(), None);
    }

    // ── #6183: effective_model_identifier resolves the real dispatched tier provider ──
    //
    // `model_identifier()` returns `""` (trait default, never overridden by `TriageRouter`),
    // which never matches an `is_reasoning_model` pattern — reasoning-quality detection was
    // permanently unreachable for triage-routed calls. `effective_model_identifier()` reuses
    // `capability_target_index()` (the same seam already used by `/think-tokens` delegation)
    // to resolve the tier provider that actually served the last dispatch.

    #[test]
    fn triage_effective_model_identifier_falls_back_to_default_index_before_first_call() {
        let router = TriageRouter::new(
            mock_provider("triage-model"),
            vec![
                (
                    ComplexityTier::Simple,
                    AnyProvider::Mock(
                        MockProvider::default()
                            .with_name("simple")
                            .with_model_identifier("gpt-4o-mini"),
                    ),
                ),
                (
                    ComplexityTier::Expert,
                    AnyProvider::Mock(
                        MockProvider::default()
                            .with_name("expert")
                            .with_model_identifier("o3"),
                    ),
                ),
            ],
            5,
            100,
        );
        // default_index == 0 (Simple) — no dispatch has happened yet.
        assert_eq!(router.effective_model_identifier(), "gpt-4o-mini");
    }

    #[test]
    fn triage_effective_model_identifier_resolves_last_provider_idx() {
        let router = TriageRouter::new(
            mock_provider("triage-model"),
            vec![
                (
                    ComplexityTier::Simple,
                    AnyProvider::Mock(
                        MockProvider::default()
                            .with_name("simple")
                            .with_model_identifier("gpt-4o-mini"),
                    ),
                ),
                (
                    ComplexityTier::Expert,
                    AnyProvider::Mock(
                        MockProvider::default()
                            .with_name("expert")
                            .with_model_identifier("deepseek-r1"),
                    ),
                ),
            ],
            5,
            100,
        );
        router.last_provider_idx.store(1, Ordering::Relaxed);

        assert_eq!(router.effective_model_identifier(), "deepseek-r1");
    }

    #[test]
    fn triage_effective_model_identifier_resolves_last_provider_idx_non_reasoning() {
        let router = TriageRouter::new(
            mock_provider("triage-model"),
            vec![
                (
                    ComplexityTier::Simple,
                    AnyProvider::Mock(
                        MockProvider::default()
                            .with_name("simple")
                            .with_model_identifier("gpt-4o-mini"),
                    ),
                ),
                (
                    ComplexityTier::Expert,
                    AnyProvider::Mock(
                        MockProvider::default()
                            .with_name("expert")
                            .with_model_identifier("gpt-4o"),
                    ),
                ),
            ],
            5,
            100,
        );
        router.last_provider_idx.store(1, Ordering::Relaxed);

        assert_eq!(router.effective_model_identifier(), "gpt-4o");
    }

    /// End-to-end: drive a real `chat_with_tools` dispatch through triage classification
    /// (not a direct `last_provider_idx` poke) and verify `effective_model_identifier()`
    /// resolves the tier provider that actually served it.
    #[tokio::test]
    async fn triage_effective_model_identifier_resolves_via_real_dispatch() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"expert","reason":"architecture decision"}"#),
            vec![
                (
                    ComplexityTier::Simple,
                    AnyProvider::Mock(
                        MockProvider::default()
                            .with_name("simple")
                            .with_model_identifier("gpt-4o-mini"),
                    ),
                ),
                (
                    ComplexityTier::Expert,
                    AnyProvider::Mock(
                        MockProvider::default()
                            .with_name("expert")
                            .with_model_identifier("o3"),
                    ),
                ),
            ],
            5,
            100,
        );
        let msgs = vec![make_user_msg("design a distributed consensus protocol")];

        router.chat_with_tools(&msgs, &[]).await.unwrap();

        assert_eq!(router.effective_model_identifier(), "o3");
    }

    #[test]
    fn parse_tier_json() {
        let raw = r#"{"tier":"simple","reason":"greeting","large_context":false}"#;
        assert_eq!(parse_tier_from_response(raw), Some(ComplexityTier::Simple));
    }

    #[test]
    fn parse_tier_inverted_braces_does_not_panic() {
        assert_eq!(parse_tier_from_response("no} verdict {"), None);
        assert_eq!(parse_tier_from_response("вердикт} нет {ответа"), None);
    }

    #[test]
    fn parse_tier_complex() {
        let raw = r#"{"tier":"complex","reason":"deep analysis"}"#;
        assert_eq!(parse_tier_from_response(raw), Some(ComplexityTier::Complex));
    }

    #[test]
    fn parse_tier_regex_fallback() {
        let raw = r#"here is the json: {"tier": "expert","reason":"architecture"}"#;
        assert_eq!(parse_tier_from_response(raw), Some(ComplexityTier::Expert));
    }

    #[test]
    fn parse_tier_regex_only() {
        // Only regex can extract — no JSON braces
        let raw = r#"the tier is "tier": "medium" I think"#;
        assert_eq!(parse_tier_from_response(raw), Some(ComplexityTier::Medium));
    }

    #[test]
    fn parse_tier_garbage_returns_none() {
        assert_eq!(parse_tier_from_response("hello world"), None);
    }

    #[test]
    fn select_provider_exact_tier() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"medium"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider("simple-p")),
                (ComplexityTier::Medium, mock_provider("medium-p")),
            ],
            5,
            50,
        );
        let idx = router.select_provider_for_tier(ComplexityTier::Medium);
        assert_eq!(idx, 1);
    }

    #[test]
    fn select_provider_escalates_to_higher() {
        // Simple tier not configured; should escalate to medium.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Medium, mock_provider("medium-p")),
                (ComplexityTier::Expert, mock_provider("expert-p")),
            ],
            5,
            50,
        );
        let idx = router.select_provider_for_tier(ComplexityTier::Simple);
        assert_eq!(idx, 0); // medium-p is the lowest available
    }

    #[test]
    fn complexity_tier_index_ordering() {
        assert!(ComplexityTier::Simple.index() < ComplexityTier::Medium.index());
        assert!(ComplexityTier::Medium.index() < ComplexityTier::Complex.index());
        assert!(ComplexityTier::Complex.index() < ComplexityTier::Expert.index());
    }

    #[test]
    fn build_triage_prompt_contains_last_user_message() {
        let messages = vec![
            Message {
                role: Role::System,
                content: "You are helpful".to_owned(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            make_user_msg("explain quantum entanglement"),
        ];
        let prompt = build_triage_prompt(&messages).unwrap();
        assert!(prompt.contains("explain quantum entanglement"));
        assert!(prompt.contains("simple|medium|complex|expert"));
    }

    #[test]
    fn build_triage_prompt_mid_loop_uses_turn_input_not_tool_output() {
        use crate::provider::{MessageOrigin, MessagePart};

        let mut query = make_user_msg("refactor the parser");
        query.metadata.origin = Some(MessageOrigin::TurnInput);
        let mut tool_result = Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "t1".into(),
                content: "TOOL-OUTPUT-MARKER".into(),
                is_error: false,
            }],
        );
        tool_result.append_runtime_note("<runtime-note>NOTE-MARKER</runtime-note>".into());
        let messages = vec![
            query,
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::ToolUse {
                    id: "t1".into(),
                    name: "bash".into(),
                    input: serde_json::json!({}),
                }],
            ),
            tool_result,
        ];

        let prompt = build_triage_prompt(&messages).unwrap();

        assert!(prompt.contains("refactor the parser"));
        assert!(!prompt.contains("TOOL-OUTPUT-MARKER"));
        assert!(!prompt.contains("NOTE-MARKER"));
    }

    #[test]
    fn build_triage_prompt_without_a_user_query_is_none() {
        use crate::provider::MessagePart;

        let messages = vec![Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "t1".into(),
                content: "output".into(),
                is_error: false,
            }],
        )];
        assert!(build_triage_prompt(&messages).is_none());
    }

    #[test]
    fn tier_as_str() {
        assert_eq!(ComplexityTier::Simple.as_str(), "simple");
        assert_eq!(ComplexityTier::Expert.as_str(), "expert");
    }

    #[tokio::test]
    async fn triage_router_chat_delegates_to_correct_tier() {
        let simple_response = "simple answer";
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple","reason":"greeting"}"#),
            vec![
                (
                    ComplexityTier::Simple,
                    AnyProvider::Mock(MockProvider::with_responses(vec![
                        simple_response.to_owned(),
                    ])),
                ),
                (
                    ComplexityTier::Complex,
                    AnyProvider::Mock(MockProvider::with_responses(vec![
                        "complex answer".to_owned(),
                    ])),
                ),
            ],
            5,
            50,
        );
        let messages = vec![make_user_msg("hi")];
        let result = router.chat(&messages).await.unwrap();
        assert_eq!(result, simple_response);
    }

    #[tokio::test]
    async fn triage_router_fallback_on_timeout() {
        // Triage provider that sleeps for 60 seconds → timeout fallback to default (index 0).
        let slow_triage = AnyProvider::Mock(MockProvider::default().with_delay(60_000)); // 60 000 ms
        let router = TriageRouter::new(
            slow_triage,
            vec![(
                ComplexityTier::Simple,
                AnyProvider::Mock(MockProvider::with_responses(vec![
                    "default-answer".to_owned(),
                ])),
            )],
            1, // 1 second timeout
            50,
        );
        let messages = vec![make_user_msg("test")];
        let result = router.chat(&messages).await.unwrap();
        assert_eq!(result, "default-answer");
        assert_eq!(router.metrics.timeout_fallbacks.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn metrics_snapshot_default() {
        let m = TriageMetrics::default();
        let snap = m.snapshot();
        assert_eq!(snap, (0, 0, 0, 0, 0, 0));
    }

    // ── maybe_escalate_for_context tests ─────────────────────────────────────

    fn mock_no_window() -> AnyProvider {
        AnyProvider::Mock(MockProvider::default())
    }

    fn ollama_with_window(context_window: usize) -> AnyProvider {
        let mut p = crate::ollama::OllamaProvider::new(
            "http://localhost:11434",
            "llama3".to_owned(),
            String::new(),
        );
        p.set_context_window(context_window);
        AnyProvider::Ollama(p)
    }

    #[test]
    fn escalate_skips_when_context_window_none() {
        // Provider with no context_window (MockProvider default) → escalation must be skipped.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, mock_no_window())],
            5,
            50,
        );
        let idx = router.maybe_escalate_for_context(0, 999_999);
        assert_eq!(
            idx, 0,
            "should not escalate when context_window returns None"
        );
        assert_eq!(
            router.metrics.escalations.load(Ordering::Relaxed),
            0,
            "escalation counter must not increment"
        );
    }

    #[test]
    fn escalate_no_op_within_80_percent() {
        // 800 tokens, 1000-token window → 80% exactly, no escalation.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, ollama_with_window(1000))],
            5,
            50,
        );
        let idx = router.maybe_escalate_for_context(0, 800);
        assert_eq!(idx, 0);
        assert_eq!(router.metrics.escalations.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn escalate_triggers_above_80_percent() {
        // 900 tokens, 1000-token window → above 80%, must escalate to larger provider.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, ollama_with_window(1000)),
                (ComplexityTier::Expert, ollama_with_window(10_000)),
            ],
            5,
            50,
        );
        let idx = router.maybe_escalate_for_context(0, 900);
        assert_eq!(idx, 1, "should escalate to the large provider");
        assert_eq!(
            router.metrics.escalations.load(Ordering::Relaxed),
            1,
            "escalation counter must increment"
        );
    }

    #[test]
    fn escalate_no_larger_provider_keeps_original() {
        // Only one provider, context exceeds 80% — cannot escalate, stay put.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, ollama_with_window(100))],
            5,
            50,
        );
        // 99 tokens out of 100 window → above 80% (>= 80 threshold), but no larger provider
        let idx = router.maybe_escalate_for_context(0, 99);
        assert_eq!(idx, 0);
    }

    // ── last_usage delegation ─────────────────────────────────────────────────

    #[test]
    fn last_usage_none_before_any_call() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, mock_provider("p"))],
            5,
            50,
        );
        assert_eq!(
            router.last_response_usage().map(|u| (u.input, u.output)),
            None
        );
        assert_eq!(
            router
                .last_response_usage()
                .and_then(|u| u.cache)
                .map(|c| (c.creation, c.read)),
            None
        );
    }

    // ── embed delegation through tier providers ───────────────────────────────

    fn mock_with_embedding(embedding: Vec<f32>) -> AnyProvider {
        let mut p = MockProvider::default();
        p.supports_embeddings = true;
        p.embedding = embedding;
        AnyProvider::Mock(p)
    }

    #[test]
    fn supports_embeddings_false_when_no_tier_supports_it() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider("a")),
                (ComplexityTier::Expert, mock_provider("b")),
            ],
            5,
            50,
        );
        assert!(!router.supports_embeddings());
    }

    #[test]
    fn supports_embeddings_true_when_tier_supports_it() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider("no-embed")),
                (ComplexityTier::Expert, mock_with_embedding(vec![0.1, 0.2])),
            ],
            5,
            50,
        );
        assert!(router.supports_embeddings());
    }

    #[tokio::test]
    async fn embed_delegates_to_first_embedding_capable_tier() {
        let expected = vec![1.0_f32, 2.0, 3.0];
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider("no-embed")),
                (
                    ComplexityTier::Expert,
                    mock_with_embedding(expected.clone()),
                ),
            ],
            5,
            50,
        );
        let result = router.embed("test query").await.unwrap();
        assert_eq!(result, expected);
    }

    // ── dedicated embed provider (#5859 critic F1) ────────────────────────────

    #[tokio::test]
    async fn embed_prefers_dedicated_provider_over_embedding_capable_tier() {
        // A chat-only tier that merely reports supports_embeddings() == true must not
        // shadow an explicitly configured dedicated embed provider.
        let tier_embedding = vec![1.0_f32, 2.0, 3.0];
        let dedicated_embedding = vec![9.0_f32, 9.0, 9.0];
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, mock_with_embedding(tier_embedding))],
            5,
            50,
        )
        .with_embed_provider(mock_with_embedding(dedicated_embedding.clone()));
        let result = router.embed("test query").await.unwrap();
        assert_eq!(result, dedicated_embedding);
    }

    #[tokio::test]
    async fn embed_batch_prefers_dedicated_provider_over_embedding_capable_tier() {
        let tier_embedding = vec![1.0_f32, 2.0, 3.0];
        let dedicated_embedding = vec![9.0_f32, 9.0, 9.0];
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, mock_with_embedding(tier_embedding))],
            5,
            50,
        )
        .with_embed_provider(mock_with_embedding(dedicated_embedding.clone()));
        let result = router.embed_batch(&["a", "b"]).await.unwrap();
        assert_eq!(
            result,
            vec![dedicated_embedding.clone(), dedicated_embedding]
        );
    }

    #[tokio::test]
    async fn embed_falls_back_to_tier_scan_without_dedicated_provider() {
        let expected = vec![4.0_f32, 5.0, 6.0];
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(
                ComplexityTier::Simple,
                mock_with_embedding(expected.clone()),
            )],
            5,
            50,
        );
        let result = router.embed("test query").await.unwrap();
        assert_eq!(result, expected);
    }

    #[tokio::test]
    async fn embed_returns_error_when_no_tier_supports_embeddings() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, mock_provider("no-embed"))],
            5,
            50,
        );
        let err = router.embed("test").await.unwrap_err();
        assert!(err.to_string().contains("embedding not supported"));
    }

    // ── supports_streaming any-tier ───────────────────────────────────────────

    #[test]
    fn supports_streaming_true_if_any_tier_supports_it() {
        let no_streaming = MockProvider::default(); // streaming: false
        let mut streaming = MockProvider::default();
        streaming.streaming = true;
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, AnyProvider::Mock(no_streaming)),
                (ComplexityTier::Expert, AnyProvider::Mock(streaming)),
            ],
            5,
            50,
        );
        assert!(router.supports_streaming());
    }

    #[test]
    fn supports_streaming_false_if_no_tier_supports_it() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (
                    ComplexityTier::Simple,
                    AnyProvider::Mock(MockProvider::default()),
                ),
                (
                    ComplexityTier::Expert,
                    AnyProvider::Mock(MockProvider::default()),
                ),
            ],
            5,
            50,
        );
        assert!(!router.supports_streaming());
    }

    // ── debug_request_json reflects last-selected provider (#2229) ────────────

    fn ollama_with_model(model: &str) -> AnyProvider {
        AnyProvider::Ollama(crate::ollama::OllamaProvider::new(
            "http://localhost:11434",
            model.to_owned(),
            String::new(),
        ))
    }

    #[tokio::test]
    async fn debug_request_json_reflects_last_provider_after_chat() {
        // Triage classifies as "expert" → router selects index 1 (expert-model).
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"expert","reason":"architecture"}"#),
            vec![
                (ComplexityTier::Simple, ollama_with_model("simple-model")),
                (
                    ComplexityTier::Expert,
                    AnyProvider::Mock(MockProvider::with_responses(vec![
                        "expert answer".to_owned(),
                    ])),
                ),
            ],
            5,
            50,
        );
        // Before any chat: falls back to first provider (simple-model via ollama).
        let json_before = router.debug_request_json(&[], &[], false);
        assert_eq!(json_before["model"].as_str().unwrap_or(""), "simple-model");

        // After chat routed to expert tier (index 1): should reflect mock provider (model: null).
        let messages = vec![make_user_msg("design a distributed system")];
        router.chat(&messages).await.unwrap();

        let json_after = router.debug_request_json(&messages, &[], false);
        // Expert tier is MockProvider → debug_request_json returns default (model: null).
        // Simple tier is OllamaProvider → would return model: "simple-model".
        // If the fix is correct, json_after must NOT contain "simple-model".
        assert_ne!(json_after["model"].as_str().unwrap_or(""), "simple-model");
    }

    // ── chat_with_tools tool-support escalation (#5688) ───────────────────────

    fn mock_provider_no_tools(name: &str) -> AnyProvider {
        let mut p = MockProvider::default().without_tool_use();
        p.name_override = Some(name.to_owned());
        AnyProvider::Mock(p)
    }

    #[test]
    fn escalate_for_tool_support_no_op_when_supported() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, mock_provider("p"))],
            5,
            50,
        );
        assert_eq!(router.escalate_for_tool_support(0, 0), Some(0));
        assert_eq!(router.metrics.escalations.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn escalate_for_tool_support_prefers_higher_tier() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider_no_tools("simple-p")),
                (ComplexityTier::Medium, mock_provider_no_tools("medium-p")),
                (ComplexityTier::Complex, mock_provider("complex-p")),
            ],
            5,
            50,
        );
        assert_eq!(router.escalate_for_tool_support(0, 0), Some(2));
        assert_eq!(router.metrics.escalations.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn escalate_for_tool_support_prefers_higher_over_lower_when_both_qualify() {
        // Medium (current, lacks support) is sandwiched between Simple and Complex, both of
        // which support tools. Must pick Complex (higher), not Simple (lower).
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"medium"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider("simple-p")),
                (ComplexityTier::Medium, mock_provider_no_tools("medium-p")),
                (ComplexityTier::Complex, mock_provider("complex-p")),
            ],
            5,
            50,
        );
        assert_eq!(router.escalate_for_tool_support(1, 0), Some(2));
        assert_eq!(router.metrics.escalations.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn escalate_for_tool_support_falls_back_to_lower_tier() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"expert"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider("simple-p")),
                (ComplexityTier::Expert, mock_provider_no_tools("expert-p")),
            ],
            5,
            50,
        );
        assert_eq!(router.escalate_for_tool_support(1, 0), Some(0));
        assert_eq!(router.metrics.escalations.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn escalate_for_tool_support_none_when_no_tier_supports_tools() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, mock_provider_no_tools("simple-p"))],
            5,
            50,
        );
        assert_eq!(router.escalate_for_tool_support(0, 0), None);
    }

    #[test]
    fn escalate_for_tool_support_lower_tier_fallback_respects_context_fit() {
        // Expert (current, lacks support) has no higher tier to escalate to. Simple supports
        // tools but its context window (100) can't fit context_tokens (99, > 80% of 100), so it
        // must be rejected — must NOT undo the context-fit guarantee `maybe_escalate_for_context`
        // established when it originally escalated up to Expert.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"expert"}"#),
            vec![
                (ComplexityTier::Simple, ollama_with_window(100)),
                (ComplexityTier::Expert, mock_provider_no_tools("expert-p")),
            ],
            5,
            50,
        );
        assert_eq!(router.escalate_for_tool_support(1, 99), None);
    }

    #[test]
    fn escalate_for_tool_support_lower_tier_fallback_accepts_fitting_context() {
        // Same shape as above, but context_tokens (10) comfortably fits Simple's window (100).
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"expert"}"#),
            vec![
                (ComplexityTier::Simple, ollama_with_window(100)),
                (ComplexityTier::Expert, mock_provider_no_tools("expert-p")),
            ],
            5,
            50,
        );
        assert_eq!(router.escalate_for_tool_support(1, 10), Some(0));
    }

    #[tokio::test]
    async fn chat_with_tools_errors_when_no_tier_supports_tools() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, mock_provider_no_tools("simple-p"))],
            5,
            50,
        );
        let messages = vec![make_user_msg("hi")];
        let result = router.chat_with_tools(&messages, &[]).await;
        assert_matches!(result, Err(LlmError::NoProviders));
    }

    #[tokio::test]
    async fn chat_with_tools_escalates_to_tool_capable_tier() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider_no_tools("simple-p")),
                (
                    ComplexityTier::Expert,
                    AnyProvider::Mock(MockProvider::with_responses(vec![
                        "expert answer".to_owned(),
                    ])),
                ),
            ],
            5,
            50,
        );
        let messages = vec![make_user_msg("hi")];
        let result = router.chat_with_tools(&messages, &[]).await.unwrap();
        assert_matches!(result, ChatResponse::Text { text: t, .. } if t == "expert answer");
    }

    #[tokio::test]
    async fn chat_with_tools_combines_context_and_tool_support_escalation() {
        // Simple's tiny window forces `maybe_escalate_for_context` to move to Medium. Medium's
        // provider has plenty of context room but lacks tool support, forcing a second
        // escalation via `escalate_for_tool_support` up to Complex. Exercises both escalation
        // stages composed inside the real `chat_with_tools` path, not just the isolated helpers.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, ollama_with_window(100)),
                (
                    ComplexityTier::Medium,
                    AnyProvider::Mock(
                        MockProvider::default()
                            .without_tool_use()
                            .with_context_window(10_000),
                    ),
                ),
                (
                    ComplexityTier::Complex,
                    AnyProvider::Mock(MockProvider::with_responses(vec![
                        "complex answer".to_owned(),
                    ])),
                ),
            ],
            5,
            50,
        );
        // ~100 estimated tokens (400 chars / 4): exceeds Simple's 80-token (80% of 100) threshold.
        let messages = vec![make_user_msg(&"a".repeat(400))];
        let result = router.chat_with_tools(&messages, &[]).await.unwrap();
        assert_matches!(result, ChatResponse::Text { text: t, .. } if t == "complex answer");
    }

    #[tokio::test]
    async fn chat_with_tools_rejects_when_context_escalated_tier_lacks_tools_and_lower_tier_misfits()
     {
        // Simple's tiny window forces `maybe_escalate_for_context` to actively move the
        // selection up to Medium to fit the large message. Medium lacks tool support and no
        // higher tier is configured, so `escalate_for_tool_support` falls back toward Simple —
        // but Simple's window is exactly what stage one already determined is too small for
        // this message. The composed path must reject with `NoProviders`, not silently
        // dispatch back to the tier stage one moved away from.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, ollama_with_window(100)),
                (
                    ComplexityTier::Medium,
                    AnyProvider::Mock(
                        MockProvider::default()
                            .without_tool_use()
                            .with_context_window(10_000),
                    ),
                ),
            ],
            5,
            50,
        );
        // ~100 estimated tokens: exceeds Simple's 80-token (80% of 100) threshold, which is why
        // maybe_escalate_for_context moves off Simple in the first place.
        let messages = vec![make_user_msg(&"a".repeat(400))];
        let result = router.chat_with_tools(&messages, &[]).await;
        assert_matches!(result, Err(LlmError::NoProviders));
    }

    #[tokio::test]
    async fn chat_with_tools_lower_tier_fallback_rejects_context_misfit_end_to_end() {
        // Expert (the only tier classified, no higher tier configured) lacks tool support.
        // Simple supports tools but its context window is too small for the actual
        // context_tokens computed by chat_with_tools — the composed path must fail with
        // NoProviders rather than silently selecting Simple and reintroducing a context-window
        // overflow that `maybe_escalate_for_context` exists to prevent.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"expert","reason":"long task"}"#),
            vec![
                (ComplexityTier::Simple, ollama_with_window(100)),
                (ComplexityTier::Expert, mock_provider_no_tools("expert-p")),
            ],
            5,
            50,
        );
        // ~100 estimated tokens: exceeds Simple's 80-token (80% of 100) threshold.
        let messages = vec![make_user_msg(&"a".repeat(400))];
        let result = router.chat_with_tools(&messages, &[]).await;
        assert_matches!(result, Err(LlmError::NoProviders));
    }

    #[tokio::test]
    async fn chat_with_tools_lower_tier_fallback_accepts_context_fit_end_to_end() {
        // Same shape as above, but the message is short enough that Simple's window (still
        // `Some(100)`, exercising the same fits_context branch) comfortably fits — the
        // lower-tier fallback must succeed and dispatch to Simple.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"expert","reason":"short task"}"#),
            vec![
                (
                    ComplexityTier::Simple,
                    AnyProvider::Mock(
                        MockProvider::with_responses(vec!["simple answer".to_owned()])
                            .with_context_window(100),
                    ),
                ),
                (ComplexityTier::Expert, mock_provider_no_tools("expert-p")),
            ],
            5,
            50,
        );
        let messages = vec![make_user_msg("hi")];
        let result = router.chat_with_tools(&messages, &[]).await.unwrap();
        assert_matches!(result, ChatResponse::Text { text: t, .. } if t == "simple answer");
    }

    // ── build_triage_prompt has no context size metadata (#2228) ─────────────

    #[test]
    fn build_triage_prompt_has_no_context_size_metadata() {
        let messages = vec![
            make_user_msg("first message"),
            Message {
                role: Role::Assistant,
                content: "reply".to_owned(),
                parts: vec![],
                metadata: MessageMetadata::default(),
            },
            make_user_msg("second message"),
            make_user_msg("third message"),
        ];
        let prompt = build_triage_prompt(&messages).unwrap();
        assert!(
            !prompt.contains("messages"),
            "prompt must not contain 'messages' context metadata"
        );
        assert!(
            !prompt.contains("tokens"),
            "prompt must not contain 'tokens' context metadata"
        );
    }

    // ── spec-072: vision-tier routing (C3, AC-6) ──────────────────────────────

    fn image_msg() -> Message {
        Message {
            role: Role::User,
            content: String::new(),
            parts: vec![crate::provider::MessagePart::Image(Box::new(
                crate::provider::ImageData {
                    data: vec![1, 2, 3],
                    mime_type: "image/png".into(),
                },
            ))],
            metadata: MessageMetadata::default(),
        }
    }

    #[test]
    fn messages_contain_image_detects_sibling_part() {
        assert!(messages_contain_image(&[image_msg()]));
        assert!(!messages_contain_image(&[make_user_msg("hi")]));
    }

    #[test]
    fn strip_image_parts_removes_image_keeps_other_parts() {
        let mut msg = image_msg();
        msg.parts.push(crate::provider::MessagePart::Text {
            text: "placeholder".into(),
        });
        let stripped = strip_image_parts(&[msg]);
        assert!(!messages_contain_image(&stripped));
        assert_eq!(stripped[0].parts.len(), 1);
    }

    #[test]
    fn escalate_for_vision_support_no_op_when_current_tier_supports_it() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(
                ComplexityTier::Simple,
                AnyProvider::Mock(MockProvider::default().with_vision()),
            )],
            5,
            50,
        );
        assert_eq!(router.escalate_for_vision_support(0, 0), Some(0));
        assert_eq!(router.metrics.escalations.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn escalate_for_vision_support_escalates_to_higher_tier() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider("simple-p")),
                (
                    ComplexityTier::Expert,
                    AnyProvider::Mock(MockProvider::default().with_vision()),
                ),
            ],
            5,
            50,
        );
        assert_eq!(router.escalate_for_vision_support(0, 0), Some(1));
        assert_eq!(router.metrics.escalations.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn escalate_for_vision_support_none_when_no_tier_supports_vision() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, mock_provider("simple-p"))],
            5,
            50,
        );
        assert_eq!(router.escalate_for_vision_support(0, 0), None);
    }

    #[tokio::test]
    async fn chat_with_tools_escalates_to_vision_capable_tier_for_image_bearing_request() {
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider("simple-p")),
                (
                    ComplexityTier::Expert,
                    AnyProvider::Mock(
                        MockProvider::with_responses(vec!["vision answer".to_owned()])
                            .with_vision(),
                    ),
                ),
            ],
            5,
            50,
        );
        let messages = vec![make_user_msg("describe this screenshot"), image_msg()];
        let result = router.chat_with_tools(&messages, &[]).await.unwrap();
        assert_matches!(result, ChatResponse::Text { text: t, .. } if t == "vision answer");
    }

    #[tokio::test]
    async fn chat_with_tools_drops_image_when_no_tier_is_vision_capable() {
        // Neither tier supports vision — the image must be stripped before dispatch so the
        // request never reaches a 400/422; the tool-capable simple tier still answers using
        // just the text placeholder (AC-6, C3).
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(
                ComplexityTier::Simple,
                AnyProvider::Mock(MockProvider::with_responses(vec![
                    "text-only answer".to_owned(),
                ])),
            )],
            5,
            50,
        );
        let messages = vec![make_user_msg("describe this screenshot"), image_msg()];
        let result = router.chat_with_tools(&messages, &[]).await.unwrap();
        assert_matches!(result, ChatResponse::Text { text: t, .. } if t == "text-only answer");
    }

    #[test]
    fn chat_with_tools_never_sends_image_to_incapable_tier_regression() {
        // Automated regression complementing the mandatory live cascade session test (AC-6):
        // for every configured tier lacking vision support, escalate_for_vision_support must
        // never select it when an Image part is present.
        let router = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, mock_provider("text-only")),
                (ComplexityTier::Medium, mock_provider("also-text-only")),
            ],
            5,
            50,
        );
        assert_eq!(router.escalate_for_vision_support(0, 0), None);
        assert_eq!(router.escalate_for_vision_support(1, 0), None);
    }

    #[test]
    fn thinking_binding_is_prefix_bound_if_any_tier_is() {
        use crate::mock::MockProvider;
        use crate::provider::ThinkingBinding::{PrefixBound, Unbound};

        let tier =
            |binding| AnyProvider::Mock(MockProvider::default().with_thinking_binding(binding));
        let mixed = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![
                (ComplexityTier::Simple, tier(Unbound)),
                (ComplexityTier::Expert, tier(PrefixBound)),
            ],
            5,
            50,
        );
        assert_eq!(mixed.thinking_binding(), PrefixBound);

        let none = TriageRouter::new(
            triage_mock(r#"{"tier":"simple"}"#),
            vec![(ComplexityTier::Simple, tier(Unbound))],
            5,
            50,
        );
        assert_eq!(none.thinking_binding(), Unbound);
    }
}
