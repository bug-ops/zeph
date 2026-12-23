// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! [`LlmProvider`] trait implementation for [`RouterProvider`].
//!
//! Forwards `chat`/`chat_stream`/`embed`/`embed_batch` and metadata queries to the
//! selected backend, applying the fallback loop, retry/backoff for embeddings, the
//! quality gate, `CoE` escalation, and ASI coherence tracking.

use std::sync::atomic::Ordering;

use parking_lot::Mutex;

use super::coe::{CoeDecision, CoeOutcome, CoePath, CoeRouter, run_coe};
use super::embed_cache::TurnEmbedCache;
use super::state::CoeEscalation;
use super::{
    QualityTarget, RouterProvider, RouterStrategy, messages_contain_image, strip_image_parts,
};
use crate::embed::owned_strs;
use crate::error::LlmError;
use crate::provider::{
    ChatExtras, ChatResponse, ChatStream, LlmFuture, LlmProvider, Message, ResponseUsage,
    ToolDefinition, ends_with_tool_result,
};
use crate::status::StatusReporter;
use zeph_common::math::cosine_similarity;

const EMBED_MAX_RETRIES: u32 = 3;
const EMBED_BASE_DELAY_MS: u64 = 500;

impl RouterProvider {
    /// Fold the shadow call's usage into the served usage as `auxiliary`.
    fn fold_shadow_usage(&self, shadow: Option<ResponseUsage>) {
        if let Some(shadow) = shadow {
            self.state.record_shadow_usage(shadow);
        }
    }

    /// Apply a [`CoeOutcome`] of the chat or tool path and return the final response.
    ///
    /// After an escalation the secondary becomes the active provider (kind, model and quality
    /// attribution), its usage becomes the served usage with the primary's tokens as
    /// `auxiliary`, the primary is demoted and the secondary credited. Otherwise the shadow
    /// usage, if any, is folded into the primary's served usage.
    fn apply_coe_outcome<R>(&self, coe: &CoeRouter, outcome: CoeOutcome<R>) -> R {
        if matches!(
            outcome.decision,
            CoeDecision::EscalateIntra | CoeDecision::EscalateInter
        ) {
            *self.state.last_active_provider.lock() = Some(coe.secondary.name().to_owned());
            *self.state.escalation.lock() = Some(CoeEscalation {
                primary: outcome.primary_name.clone(),
                secondary: coe.secondary.name().to_owned(),
            });
            self.state.record_escalated_usage(
                coe.secondary.name(),
                coe.secondary_kind,
                &coe.secondary_model,
                outcome.shadow_usage,
            );
            self.record_quality_outcome(QualityTarget::Provider(&outcome.primary_name), false);
            self.record_quality_outcome(QualityTarget::Provider(coe.secondary.name()), true);
        } else {
            self.fold_shadow_usage(outcome.shadow_usage);
        }
        outcome.response
    }
}

/// A text reply with nothing to show and no compaction summary to deliver.
fn is_blank_reply(response: &ChatResponse) -> bool {
    matches!(
        response,
        ChatResponse::Text {
            text,
            compaction: None,
            ..
        } if text.trim().is_empty()
    )
}

/// Record a provider error during the fallback loop and emit a warning log.
///
/// Shared by [`RouterProvider::chat`] and [`RouterProvider::chat_stream`] to avoid
/// duplicating error-path bookkeeping. Not part of the public API.
fn record_fallback_error(
    router: &RouterProvider,
    provider_name: &str,
    error: &LlmError,
    elapsed_ms: u64,
    status: &mut StatusReporter,
    log_msg: &'static str,
) {
    router.record_availability(provider_name, false, elapsed_ms);
    if error.is_rate_limited() {
        router.record_availability(provider_name, false, 0);
    }
    status.show(format!("router: {provider_name} failed, falling back"));
    tracing::warn!(provider = provider_name, error = %error, "{}", log_msg);
}

impl LlmProvider for RouterProvider {
    fn context_window(&self) -> Option<usize> {
        self.state
            .providers
            .first()
            .and_then(LlmProvider::context_window)
    }

    #[expect(
        refining_impl_trait,
        reason = "to keeps this narrowly scoped lint exception at the item that requires it"
    )]
    // deliberate: erase the opaque type to break router recursion, see `LlmFuture` docs
    // `RouterProvider::chat` dispatches into `AnyProvider`, which can itself hold a
    // nested `Router`/`Triage` variant — a recursive call graph. Returning a boxed
    // `LlmFuture` instead of `impl Future + Send` erases the concrete type at this
    // boundary; an opaque RPIT return here is self-referential and overflows the
    // compiler's opaque-type auto-trait check (see `LlmFuture` docs).
    #[expect(
        clippy::too_many_lines,
        reason = "chat keeps ordered steps together because they share state and control flow"
    )] // CoE + quality-gate inline logic; extracting would obscure the control flow
    fn chat(&self, messages: &[Message]) -> LlmFuture<String> {
        let status_tx = self.status_tx.clone();
        let messages = messages.to_vec();
        let router = self.clone();
        let model = self.model_identifier().to_owned();
        // NOTE: `chat` and `chat_stream` share error-path logic via `record_fallback_error`.
        // Their success paths diverge (quality gate + CoE vs. plain stream-open), so a
        // shared loop helper would reduce clarity without removing significant duplication.
        let fut = Box::pin(async move {
            // A call dropped before any provider answers must not leave the previous usage.
            router.state.clear_served();
            let entered = tokio::time::Instant::now();
            // Increment turn counter once per top-level chat() call. All concurrent sub-calls
            // (tool schema fetches, embed probes) that re-enter chat() will see the same
            // turn_id via the shared Arc<AtomicU64>, enabling ASI debounce.
            let turn_id = router.state.turn_counter.fetch_add(1, Ordering::Relaxed);

            tracing::info!(
                strategy = ?router.strategy,
                turn_id,
                provider_count = router.state.providers.len(),
                "llm.router.select"
            );

            if router.strategy == RouterStrategy::Cascade {
                // Cascade: pass Arc slice directly — providers are sorted at construction,
                // so no Vec allocation needed on the hot path.
                return router
                    .cascade_chat(&router.state.providers, &messages, status_tx)
                    .await;
            }
            if router.strategy == RouterStrategy::Bandit {
                return router.bandit_chat(&messages, status_tx).await;
            }
            let providers = router.ordered_providers();
            let mut status = StatusReporter::new(status_tx);

            // Per-turn embedding cache: avoids re-embedding the same text across quality
            // gate and ASI update within a single chat() call.
            let turn_cache = Mutex::new(TurnEmbedCache::default());

            // Pre-compute query embedding once for quality gate (fail-open on error).
            let query_text = messages.last().map_or_default(Message::to_llm_content);
            let query_embedding = if router.quality_gate.is_some() && !query_text.is_empty() {
                router.embed_cached(query_text, &turn_cache).await.ok()
            } else {
                None
            };

            // Best response seen so far (for quality gate exhaustion fallback, M2).
            let mut best_response: Option<(f32, String)> = None;
            let mut best_idx: Option<usize> = None;
            // Preserve the most recent error across the fallback loop so an exhausted
            // loop surfaces the actionable diagnostic instead of a generic `NoProviders`.
            let mut last_err: Option<LlmError> = None;

            for (idx, p) in providers.iter().enumerate() {
                let attempt = p.attempt_instance();
                let p = attempt.as_ref();
                let start = std::time::Instant::now();
                let result = if router.coe.is_some() {
                    p.chat_with_extras(&messages).await
                } else {
                    p.chat(&messages)
                        .await
                        .map(|r| (r, crate::provider::ChatExtras::default()))
                };
                match result {
                    Ok((r, extras)) => {
                        router.state.record_served(p);
                        router.record_availability(
                            p.name(),
                            true,
                            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                        );

                        // Quality gate: check response-query embedding similarity.
                        if let (Some(threshold), Some(qemb)) =
                            (router.quality_gate, &query_embedding)
                        {
                            let resp_emb = router.embed_cached(&r, &turn_cache).await.ok();
                            let similarity = resp_emb
                                .as_ref()
                                .map_or(threshold, |e| cosine_similarity(qemb, e)); // fail-open: None → treat as passing
                            if similarity < threshold {
                                tracing::info!(
                                    provider = p.name(),
                                    score = similarity,
                                    threshold,
                                    "thompson_quality_fallback"
                                );
                                // Track best response seen so far.
                                let is_better = best_response
                                    .as_ref()
                                    .is_none_or(|(best, _)| similarity > *best);
                                if is_better {
                                    best_response = Some((similarity, r.clone()));
                                    best_idx = Some(idx);
                                }
                                // Spawn ASI update even on quality failure, reusing resp_emb.
                                router.spawn_asi_update(p.name(), r, turn_id, resp_emb);
                                continue;
                            }
                            // Pass resp_emb to ASI to avoid a redundant embed call.
                            router.spawn_asi_update(p.name(), r.clone(), turn_id, resp_emb);

                            // CoE: pass already-obtained primary result to avoid double call.
                            if let Some(ref coe_router) = router.coe {
                                let outcome = run_coe(
                                    coe_router,
                                    p.name().to_owned(),
                                    r,
                                    extras,
                                    CoePath::Chat,
                                    coe_router.config.deadline_from(entered),
                                    coe_router.secondary.chat(&messages),
                                )
                                .await;
                                return Ok(router.apply_coe_outcome(coe_router, outcome));
                            }

                            return Ok(r);
                        }

                        // Spawn ASI embedding update (fire-and-forget, no precomputed embedding).
                        router.spawn_asi_update(p.name(), r.clone(), turn_id, None);

                        // CoE: pass already-obtained primary result to avoid double call.
                        if let Some(ref coe_router) = router.coe {
                            let outcome = run_coe(
                                coe_router,
                                p.name().to_owned(),
                                r,
                                extras,
                                CoePath::Chat,
                                coe_router.config.deadline_from(entered),
                                coe_router.secondary.chat(&messages),
                            )
                            .await;
                            return Ok(router.apply_coe_outcome(coe_router, outcome));
                        }

                        return Ok(r);
                    }
                    Err(e) if e.forbids_provider_fallback() => {
                        router.state.record_served(p);
                        tracing::warn!(
                            provider = p.name(),
                            error = %e,
                            "router: error forbids provider fallback; returning it"
                        );
                        return Err(e);
                    }
                    Err(e) => {
                        router.state.record_served(p);
                        record_fallback_error(
                            &router,
                            p.name(),
                            &e,
                            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                            &mut status,
                            "router fallback",
                        );
                        last_err = Some(e);
                    }
                }
            }

            // All providers exhausted by quality gate: return best response seen (M2).
            if let Some((_, response)) = best_response {
                if let Some(i) = best_idx {
                    router.state.promote_served(&providers[i]);
                }
                return Ok(response);
            }

            if last_err.is_none() {
                router.state.clear_served();
            }
            Err(last_err.unwrap_or(LlmError::NoProviders))
        });
        Box::pin(tracing::Instrument::instrument(
            fut,
            tracing::info_span!("llm.router.chat", model = model),
        ))
    }

    #[expect(
        refining_impl_trait,
        reason = "chat_stream keeps this narrowly scoped lint exception at the item that requires it"
    )] // see `chat`'s `LlmFuture` allow above
    // See the `chat` doc comment above — same recursive-call-graph rationale applies.
    fn chat_stream(&self, messages: &[Message]) -> LlmFuture<ChatStream> {
        let status_tx = self.status_tx.clone();
        let messages = messages.to_vec();
        let router = self.clone();
        let model = self.model_identifier().to_owned();
        let fut = Box::pin(async move {
            router.state.clear_served();
            // NOTE: see DRY design decision above `chat()` — error path shared via
            // `record_fallback_error`; success paths diverge intentionally.
            if router.strategy == RouterStrategy::Cascade {
                // Cascade: pass Arc slice directly — no Vec allocation on the hot path.
                return router
                    .cascade_chat_stream(&router.state.providers, &messages, status_tx)
                    .await;
            }
            if router.strategy == RouterStrategy::Bandit {
                // Bandit stream: select provider then stream from it.
                // Reward is not recorded for streams (stream completion is async);
                // this is a known pre-1.0 limitation — same as Thompson stream mode.
                let query = messages
                    .last()
                    .map_or_default(crate::provider::Message::to_llm_content);
                let p = router
                    .bandit_select_provider(query)
                    .await
                    .ok_or(LlmError::NoProviders)
                    .inspect_err(|_| router.state.clear_served())?;
                let p = p.attempt_instance();
                let stream = p
                    .chat_stream(&messages)
                    .await
                    .inspect_err(|_| router.state.record_served(&p))?;
                router.state.record_served_stream(&p);
                return Ok(stream);
            }
            let providers = router.ordered_providers();
            let mut status = StatusReporter::new(status_tx);
            // Preserve the most recent error across the fallback loop so an exhausted
            // loop surfaces the actionable diagnostic instead of a generic `NoProviders`.
            let mut last_err: Option<LlmError> = None;
            for p in &providers {
                let attempt = p.attempt_instance();
                let p = attempt.as_ref();
                let start = std::time::Instant::now();
                match p.chat_stream(&messages).await {
                    Ok(r) => {
                        router.state.record_served_stream(p);
                        // NOTE: success is recorded at stream-open time, not on stream
                        // completion. A provider that opens the stream but then fails
                        // mid-delivery still gets alpha += 1. This is a known pre-1.0
                        // limitation: fixing it requires wrapping ChatStream to intercept
                        // the completion/error signal, which adds latency on the hot path.
                        // Tracked in the adaptive-inference epic (CRIT-2).
                        router.record_availability(
                            p.name(),
                            true,
                            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                        );
                        return Ok(r);
                    }
                    Err(e) if e.forbids_provider_fallback() => {
                        router.state.record_served(p);
                        tracing::warn!(
                            provider = p.name(),
                            error = %e,
                            "router: error forbids provider fallback; returning it"
                        );
                        return Err(e);
                    }
                    Err(e) => {
                        router.state.record_served(p);
                        record_fallback_error(
                            &router,
                            p.name(),
                            &e,
                            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                            &mut status,
                            "router stream fallback",
                        );
                        last_err = Some(e);
                    }
                }
            }
            if last_err.is_none() {
                router.state.clear_served();
            }
            Err(last_err.unwrap_or(LlmError::NoProviders))
        });
        Box::pin(tracing::Instrument::instrument(
            fut,
            tracing::info_span!("llm.router.chat_stream", model = model),
        ))
    }

    fn supports_streaming(&self) -> bool {
        self.state
            .providers
            .iter()
            .any(LlmProvider::supports_streaming)
    }

    /// Aggregate: `true` if any configured provider supports vision. This is a coarse,
    /// optimistic signal (mirrors `TriageRouter::supports_vision`'s known v1 limitation,
    /// spec-072 §7) — the concrete tool-call dispatch in [`Self::chat_with_tools`] applies
    /// the real per-provider safety net (C3) so an image is never sent to a provider that
    /// individually reports `supports_vision() == false`.
    fn supports_vision(&self) -> bool {
        self.state
            .providers
            .iter()
            .any(LlmProvider::supports_vision)
    }

    #[expect(
        refining_impl_trait,
        reason = "embed keeps this narrowly scoped lint exception at the item that requires it"
    )]
    fn embed(&self, text: &str) -> LlmFuture<Vec<f32>> {
        let providers = self.embed_candidates();
        let status_tx = self.status_tx.clone();
        let text = text.to_owned();
        let router = self.clone();
        let embed_timeout_ms = self.embed_timeout_ms;
        let model = self.model_identifier().to_owned();
        let fut = Box::pin(async move {
            let mut status = StatusReporter::new(status_tx);
            // Preserve the most recent error across the fallback loop so an exhausted
            // loop surfaces the actionable diagnostic instead of a generic `NoProviders`.
            let mut last_err: Option<LlmError> = None;
            for p in &providers {
                if !p.supports_embeddings() {
                    continue;
                }
                for attempt in 0..=EMBED_MAX_RETRIES {
                    if attempt > 0 {
                        let delay = EMBED_BASE_DELAY_MS * (1u64 << (attempt - 1));
                        tracing::warn!(
                            provider = p.name(),
                            attempt,
                            delay_ms = delay,
                            "embed: rate limited, retrying after backoff"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    }
                    let start = std::time::Instant::now();
                    // Apply per-call timeout when configured (embed_timeout_ms > 0).
                    let embed_result: Result<Vec<f32>, LlmError> = if embed_timeout_ms > 0 {
                        let timeout = std::time::Duration::from_millis(embed_timeout_ms);
                        match tokio::time::timeout(timeout, p.embed(&text)).await {
                            Ok(inner) => inner,
                            Err(_elapsed) => {
                                tracing::warn!(
                                    provider = p.name(),
                                    timeout_ms = embed_timeout_ms,
                                    "embed: provider timed out, falling back"
                                );
                                router.record_availability(
                                    p.name(),
                                    false,
                                    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                                );
                                last_err = Some(LlmError::Timeout);
                                break;
                            }
                        }
                    } else {
                        p.embed(&text).await
                    };
                    match embed_result {
                        Ok(r) => {
                            router.record_availability(
                                p.name(),
                                true,
                                u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                            );
                            return Ok(r);
                        }
                        Err(e) if e.is_invalid_input() => {
                            // The input itself is invalid — retrying on another provider
                            // would fail identically. Do not penalize provider reputation.
                            tracing::warn!(
                                provider = p.name(),
                                error = %e,
                                "embed: invalid input, not retrying on other providers"
                            );
                            return Err(e);
                        }
                        Err(e) if e.is_rate_limited() && attempt < EMBED_MAX_RETRIES => {
                            last_err = Some(e);
                        }
                        Err(e) => {
                            router.record_availability(
                                p.name(),
                                false,
                                u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                            );
                            status.show(format!("router: {} embed failed, falling back", p.name()));
                            tracing::warn!(provider = p.name(), error = %e, "router embed fallback");
                            last_err = Some(e);
                            break;
                        }
                    }
                }
                // All retries exhausted for this provider (rate-limited every time).
                if matches!(last_err, Some(ref e) if e.is_rate_limited()) {
                    router.record_availability(p.name(), false, 0);
                    status.show(format!(
                        "router: {} embed rate limited, falling back",
                        p.name()
                    ));
                    tracing::warn!(
                        provider = p.name(),
                        "embed: rate limit retries exhausted, falling back"
                    );
                }
            }
            Err(last_err.unwrap_or(LlmError::NoProviders))
        });
        Box::pin(tracing::Instrument::instrument(
            fut,
            tracing::info_span!("llm.router.embed", model = model),
        ))
    }

    #[expect(
        refining_impl_trait,
        reason = "embed_batch keeps this narrowly scoped lint exception at the item that requires it"
    )]
    // see `chat`'s `LlmFuture` allow above
    // See the `chat` doc comment above — same recursive-call-graph rationale applies.
    #[expect(
        clippy::too_many_lines,
        reason = "embed_batch keeps ordered steps together because they share state and control flow"
    )] // retry + timeout + fallback + availability tracking: splitting would break the shared `last_err` accumulator
    fn embed_batch(&self, texts: &[&str]) -> LlmFuture<Vec<Vec<f32>>> {
        let providers = self.embed_candidates();
        let status_tx = self.status_tx.clone();
        let owned = owned_strs(texts);
        let router = self.clone();
        let semaphore = self.state.embed_semaphore.clone();
        let embed_timeout_ms = self.embed_timeout_ms;
        let model = self.model_identifier().to_owned();
        let fut = Box::pin(async move {
            let mut status = StatusReporter::new(status_tx);
            // Acquire embed semaphore permit before any HTTP work to cap concurrency.
            let _permit = if let Some(ref sem) = semaphore {
                Some(sem.acquire().await.map_err(|_| LlmError::NoProviders)?)
            } else {
                None
            };
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            // Preserve the most recent error across the fallback loop so an exhausted
            // loop surfaces the actionable diagnostic instead of a generic `NoProviders`.
            let mut last_err: Option<LlmError> = None;
            for p in &providers {
                if !p.supports_embeddings() {
                    continue;
                }
                for attempt in 0..=EMBED_MAX_RETRIES {
                    if attempt > 0 {
                        let delay = EMBED_BASE_DELAY_MS * (1u64 << (attempt - 1));
                        tracing::warn!(
                            provider = p.name(),
                            attempt,
                            delay_ms = delay,
                            "embed_batch: rate limited, retrying after backoff"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    }
                    let start = std::time::Instant::now();
                    // Apply per-call timeout when configured (embed_timeout_ms > 0).
                    let embed_result: Result<Vec<Vec<f32>>, LlmError> = if embed_timeout_ms > 0 {
                        let timeout = std::time::Duration::from_millis(embed_timeout_ms);
                        match tokio::time::timeout(timeout, p.embed_batch(&refs)).await {
                            Ok(inner) => inner,
                            Err(_elapsed) => {
                                tracing::warn!(
                                    provider = p.name(),
                                    timeout_ms = embed_timeout_ms,
                                    "embed_batch: provider timed out, falling back"
                                );
                                router.record_availability(
                                    p.name(),
                                    false,
                                    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                                );
                                last_err = Some(LlmError::Timeout);
                                break;
                            }
                        }
                    } else {
                        p.embed_batch(&refs).await
                    };
                    match embed_result {
                        Ok(r) => {
                            router.record_availability(
                                p.name(),
                                true,
                                u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                            );
                            return Ok(r);
                        }
                        Err(e) if e.is_invalid_input() => {
                            tracing::warn!(
                                provider = p.name(),
                                error = %e,
                                "embed_batch: invalid input, not retrying on other providers"
                            );
                            return Err(e);
                        }
                        Err(e) if e.is_rate_limited() && attempt < EMBED_MAX_RETRIES => {
                            last_err = Some(e);
                        }
                        Err(e) => {
                            router.record_availability(
                                p.name(),
                                false,
                                u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                            );
                            status.show(format!(
                                "router: {} embed_batch failed, falling back",
                                p.name()
                            ));
                            tracing::warn!(
                                provider = p.name(),
                                error = %e,
                                "router embed_batch fallback"
                            );
                            last_err = Some(e);
                            break;
                        }
                    }
                }
                // All retries exhausted for this provider (rate-limited every time).
                if matches!(last_err, Some(ref e) if e.is_rate_limited()) {
                    router.record_availability(p.name(), false, 0);
                    status.show(format!(
                        "router: {} embed_batch rate limited, falling back",
                        p.name()
                    ));
                    tracing::warn!(
                        provider = p.name(),
                        "embed_batch: rate limit retries exhausted, falling back"
                    );
                }
            }
            Err(last_err.unwrap_or(LlmError::NoProviders))
        });
        Box::pin(tracing::Instrument::instrument(
            fut,
            tracing::info_span!("llm.router.embed_batch", model = model),
        ))
    }

    fn supports_embeddings(&self) -> bool {
        self.state
            .providers
            .iter()
            .any(LlmProvider::supports_embeddings)
    }

    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "name keeps the bound in the signature to match the surrounding trait or call contract"
    )]
    fn name(&self) -> &str {
        "router"
    }

    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "model_identifier keeps the bound in the signature to match the surrounding trait or call contract"
    )]
    fn model_identifier(&self) -> &str {
        "router"
    }

    // Names the provider that served the latest response, falling back to the tool path's
    // `last_active_provider` while no response is recorded. Concurrent dispatch on a shared
    // slot is last-writer-wins.
    fn effective_model_identifier(&self) -> &str {
        let Some(name) = self.serving_provider_name() else {
            return "router";
        };
        self.state
            .providers
            .iter()
            .find(|p| p.name() == name)
            .map(LlmProvider::model_identifier)
            .or_else(|| {
                self.coe
                    .as_ref()
                    .filter(|c| c.secondary.name() == name)
                    .map(|c| c.secondary_model.as_str())
            })
            .unwrap_or("router")
    }

    fn supports_tool_use(&self) -> bool {
        self.state
            .providers
            .iter()
            .any(LlmProvider::supports_tool_use)
    }

    fn list_models(&self) -> Vec<String> {
        self.state
            .providers
            .iter()
            .flat_map(crate::provider::LlmProvider::list_models)
            .collect()
    }

    #[expect(
        refining_impl_trait,
        reason = "chat_with_tools keeps this narrowly scoped lint exception at the item that requires it"
    )]
    // see `chat`'s `LlmFuture` allow above
    // See the `chat` doc comment above — same recursive-call-graph rationale applies.
    #[expect(
        clippy::too_many_lines,
        reason = "chat_with_tools keeps ordered steps together because they share state and control flow"
    )] // fallback loop + bandit branch + spec-072 vision safety net
    fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> LlmFuture<ChatResponse> {
        let messages = messages.to_vec();
        let tool_count = tools.len();
        let tools = tools.to_vec();
        let status_tx = self.status_tx.clone();
        let router = self.clone();
        let model = self.model_identifier().to_owned();
        let fut = Box::pin(async move {
            router.state.clear_served();
            let entered = tokio::time::Instant::now();
            let mut status = StatusReporter::new(status_tx);
            // spec-072 C3: an Image part must never reach a provider whose own
            // `supports_vision()` is `false` — computed once, applied per-provider below
            // (never per-router-aggregate) since `RouterProvider` can dispatch to any
            // configured provider regardless of strategy.
            let has_image = messages_contain_image(&messages);
            let stripped_messages = if has_image {
                Some(strip_image_parts(&messages))
            } else {
                None
            };
            let dispatch_messages_for = |p: &crate::any::AnyProvider| -> &[Message] {
                if has_image && !p.supports_vision() {
                    stripped_messages.as_deref().unwrap_or(&messages)
                } else {
                    &messages
                }
            };

            // Bandit routing for tool calls: select a single provider, no quality escalation.
            // ASSUMPTION: it has no fallback path, so a blank reply is returned to the agent loop.
            if router.strategy == RouterStrategy::Bandit {
                let query = messages
                    .last()
                    .map_or_default(crate::provider::Message::to_llm_content);
                let p = router
                    .bandit_select_provider(query)
                    .await
                    .ok_or(LlmError::NoProviders)
                    .inspect_err(|_| router.state.clear_served())?;
                if !p.supports_tool_use() {
                    router.state.clear_served();
                    return Err(LlmError::NoProviders);
                }
                if has_image && !p.supports_vision() {
                    tracing::warn!(
                        provider = p.name(),
                        "router: bandit-selected provider is not vision-capable, dropping \
                         image part(s) (text placeholder remains)"
                    );
                }
                let p = p.attempt_instance();
                let result = p.chat_with_tools(dispatch_messages_for(&p), &tools).await;
                router.state.record_served(&p);
                if result.is_ok() {
                    router.state.set_active_provider(p.name());
                }
                return result;
            }

            // Cascade is intentionally skipped for tool calls: evaluating quality of
            // a tool-call response (structured JSON with tool name + args) requires
            // different heuristics than text quality. Skipping cascade for tool calls
            // avoids inappropriate escalation based on text signals (HIGH-04).
            let providers = router.ordered_providers();
            // Preserve the most recent error across the fallback loop so an exhausted
            // loop surfaces the actionable diagnostic (e.g. `ModelCapabilityMismatch`'s
            // enriched message from #5795) instead of a generic `NoProviders`.
            let mut last_err: Option<LlmError> = None;
            // After a tool result a model may end the turn without text on purpose.
            let reply_optional = ends_with_tool_result(&messages);
            for p in &providers {
                if !p.supports_tool_use() {
                    continue;
                }
                let attempt = p.attempt_instance();
                let p = attempt.as_ref();
                if has_image && !p.supports_vision() {
                    tracing::warn!(
                        provider = p.name(),
                        "router: provider is not vision-capable, dropping image part(s) for \
                         this dispatch (text placeholder remains)"
                    );
                }
                let start = std::time::Instant::now();
                let coe = router
                    .coe
                    .as_ref()
                    .filter(|c| c.secondary.supports_tool_use());
                let result = if coe.is_some() {
                    p.chat_with_tools_extras(dispatch_messages_for(p), &tools)
                        .await
                } else {
                    p.chat_with_tools(dispatch_messages_for(p), &tools)
                        .await
                        .map(|r| (r, ChatExtras::default()))
                };
                let result = result.and_then(|(r, extras)| {
                    if !reply_optional && is_blank_reply(&r) {
                        Err(LlmError::EmptyResponse {
                            provider: p.name().to_owned(),
                        })
                    } else {
                        Ok((r, extras))
                    }
                });
                match result {
                    Ok((r, extras)) => {
                        router.record_availability(
                            p.name(),
                            true,
                            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                        );
                        // Track which sub-provider served this tool call for reputation attribution.
                        router.state.record_served(p);
                        router.state.set_active_provider(p.name());
                        if let Some(coe) = coe {
                            // spec-072 C3: the secondary gets the same vision safety net.
                            let secondary_messages =
                                if has_image && !coe.secondary.supports_vision() {
                                    stripped_messages.as_deref().unwrap_or(&messages)
                                } else {
                                    &messages
                                };
                            let outcome = run_coe(
                                coe,
                                p.name().to_owned(),
                                r,
                                extras,
                                CoePath::Tools,
                                coe.config.deadline_from(entered),
                                coe.secondary.chat_with_tools(secondary_messages, &tools),
                            )
                            .await;
                            return Ok(router.apply_coe_outcome(coe, outcome));
                        }
                        return Ok(r);
                    }
                    Err(e) => {
                        router.state.record_served(p);
                        if e.is_refusal() {
                            tracing::warn!(
                                provider = p.name(),
                                error = %e,
                                "chat_with_tools: refusal, not retrying on other providers"
                            );
                            return Err(e);
                        }
                        router.record_availability(
                            p.name(),
                            false,
                            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                        );
                        if e.is_invalid_input() {
                            tracing::warn!(
                                provider = p.name(),
                                error = %e,
                                "chat_with_tools: invalid input, not retrying on other providers"
                            );
                            return Err(e);
                        }
                        // A model capability mismatch (e.g. `reasoning_effort` + `tools` on
                        // this specific model/provider) is retryable elsewhere — the same
                        // request may succeed on a different model or provider, unlike
                        // `InvalidInput` which is malformed regardless of destination.
                        if e.is_model_capability_mismatch() {
                            tracing::warn!(
                                provider = p.name(),
                                error = %e,
                                "chat_with_tools: model capability mismatch, falling back to next provider"
                            );
                        }
                        if e.is_rate_limited() {
                            router.record_availability(p.name(), false, 0);
                        }
                        status.show(format!(
                            "router: {} tool call failed, falling back",
                            p.name()
                        ));
                        tracing::warn!(provider = p.name(), error = %e, "router tool fallback");
                        last_err = Some(e);
                    }
                }
            }
            if last_err.is_none() {
                router.state.clear_served();
            }
            Err(last_err.unwrap_or(LlmError::NoProviders))
        });
        Box::pin(tracing::Instrument::instrument(
            fut,
            tracing::info_span!(
                "llm.router.chat_with_tools",
                model = model,
                tool_count = tool_count
            ),
        ))
    }

    fn debug_request_json(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        stream: bool,
    ) -> serde_json::Value {
        let candidate = if tools.is_empty() {
            self.ordered_providers().into_iter().next()
        } else {
            self.ordered_providers()
                .into_iter()
                .find(crate::provider::LlmProvider::supports_tool_use)
        };
        candidate.map_or_else(
            || crate::provider::default_debug_request_json(messages, tools),
            |provider| provider.debug_request_json(messages, tools, stream),
        )
    }

    fn last_response_usage(&self) -> Option<crate::provider::ResponseUsage> {
        self.state.served_usage()
    }

    fn supersede_response_usage(&self) {
        self.state.supersede_served();
    }

    fn thinking_binding(&self) -> crate::provider::ThinkingBinding {
        if self
            .state
            .providers
            .iter()
            .any(|p| p.thinking_binding() == crate::provider::ThinkingBinding::PrefixBound)
        {
            crate::provider::ThinkingBinding::PrefixBound
        } else {
            crate::provider::ThinkingBinding::Unbound
        }
    }

    fn prefix_cache(&self) -> crate::provider::PrefixCache {
        self.state
            .providers
            .iter()
            .fold(crate::provider::PrefixCache::None, |acc, p| {
                acc.or(p.prefix_cache())
            })
    }

    #[expect(
        refining_impl_trait,
        reason = "to keeps this narrowly scoped lint exception at the item that requires it"
    )]
    // deliberate: erase the opaque type to break router recursion, see `LlmFuture` docs
    fn keepalive_ping(
        &self,
        req: &crate::provider::KeepaliveRequest,
    ) -> LlmFuture<crate::provider::KeepaliveOutcome> {
        let Some(backend) = self.keepalive_backend(req.target.as_ref()).cloned() else {
            return Box::pin(std::future::ready(Ok(
                crate::provider::KeepaliveOutcome::Unsupported,
            )));
        };
        let backend_req = crate::provider::KeepaliveRequest {
            provider: backend.clone(),
            ..req.clone()
        };
        Box::pin(tracing::Instrument::instrument(
            async move { backend.keepalive_ping(&backend_req).await },
            tracing::info_span!("llm.router.keepalive"),
        ))
    }
}

impl RouterProvider {
    /// Backend a keepalive ping goes to: the one named by `target`, otherwise the only backend
    /// that caches the request prefix. `None` when the choice is missing or ambiguous.
    pub(crate) fn keepalive_backend(
        &self,
        target: Option<&zeph_common::ProviderName>,
    ) -> Option<&crate::any::AnyProvider> {
        if let Some(name) = target.and_then(zeph_common::ProviderName::as_non_empty) {
            let found = self.state.providers.iter().find(|p| p.name() == name);
            if found.is_some() {
                return found;
            }
            tracing::warn!(target = name, "keepalive target is not a router backend");
        }
        let mut cacheable = self
            .state
            .providers
            .iter()
            .filter(|p| p.prefix_cache().is_prefix());
        let first = cacheable.next();
        if first.is_some() && cacheable.next().is_some() {
            tracing::warn!("several router backends cache the prefix: set keepalive_provider");
            return None;
        }
        first
    }
}
