// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared cross-strategy state for [`crate::router::RouterProvider`].
//!
//! [`RouterState`] owns all `Arc`-wrapped signals that multiple routing strategies
//! read or mutate concurrently: the provider list, turn counter, MAR confidence,
//! reputation attribution pointer, and embed-call telemetry. Grouping these here
//! separates *what is shared* from *per-strategy configuration*, which lives on
//! [`crate::router::RouterProvider`] directly.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64};

use parking_lot::Mutex;

use crate::any::AnyProvider;
use crate::provider::LlmProvider;

/// Shared runtime signals for [`crate::router::RouterProvider`].
///
/// Every field is already `Arc`-wrapped, so cloning `RouterState` is O(1) — atomic
/// reference-count increments only. This is the same cost as the previous per-field
/// clones on `RouterProvider`, with better locality and clearer ownership.
///
/// # Cross-strategy use
///
/// | Field | Used by |
/// |---|---|
/// | `providers` / `provider_order` | all strategies |
/// | `provider_models` | Bandit (cost weight), Cascade |
/// | `last_active_provider` | RAPS reputation attribution |
/// | `last_served` | `last_response_usage` forwarding |
/// | `last_memory_confidence` | Bandit MAR signal |
/// | `turn_counter` / `asi_last_turn` | ASI debounce |
/// | `embed_call_count` / `embed_cache_hits` | observability stats |
/// | `embed_semaphore` | embed concurrency limiter |
#[derive(Debug, Clone)]
pub struct RouterState {
    /// Ordered slice of configured backend providers.
    ///
    /// `Arc<[T]>` keeps `clone()` O(1) regardless of provider count.
    pub providers: Arc<[AnyProvider]>,

    /// Maps provider name → model identifier for cost-estimation heuristics.
    ///
    /// Built once at construction from the provider list.
    pub provider_models: Arc<HashMap<String, String>>,

    /// Current EMA-sorted provider order (indices into `providers`).
    ///
    /// Updated after every successful call; shared across clones so that concurrent
    /// sub-calls within a turn observe a consistent ordering.
    pub provider_order: Arc<Mutex<Vec<usize>>>,

    /// Name of the sub-provider that served the most recent successful tool call.
    ///
    /// Written by the router after each `chat_with_tools` dispatch; read by
    /// `record_quality_outcome` to attribute the RAPS signal to the correct provider.
    pub last_active_provider: Arc<Mutex<Option<String>>>,

    /// Latest `CoE` escalation, cleared by the next dispatch that sets `last_active_provider`.
    ///
    /// `last_active_provider` then names the secondary (a pool member or not); runtime
    /// capability commands (`/think-tokens`) keep targeting the replaced primary instead.
    pub escalation: Arc<Mutex<Option<CoeEscalation>>>,

    /// Usage of the most recent successful inner response, backing `last_response_usage`.
    /// Never held across an `.await`.
    last_served: Arc<Mutex<Option<ServedUsage>>>,

    /// MAR (Memory-Augmented Routing) signal for the current turn.
    ///
    /// Set by the agent via `RouterProvider::set_memory_confidence` before each
    /// `chat` / `chat_stream` call. Read by `bandit_select_provider` to bias toward
    /// cheaper providers when memory recall confidence is high.
    ///
    /// `u32::MAX` is the sentinel for "no confidence value set" — it maps to a NaN
    /// bit pattern in IEEE 754, which is never a valid confidence value.
    pub last_memory_confidence: Arc<AtomicU32>,

    /// Monotonically increasing per-turn counter.
    ///
    /// Incremented once per top-level `chat()` call. Shared across clones so that
    /// concurrent sub-calls (tool schema fetches, embed probes) see the same `turn_id`,
    /// enabling ASI debounce and per-turn cache invalidation.
    pub turn_counter: Arc<AtomicU64>,

    /// Turn ID of the last ASI embedding update.
    ///
    /// Compared against `turn_counter` in `spawn_asi_update` to ensure only one
    /// embed call fires per turn even when `chat()` is invoked concurrently.
    pub asi_last_turn: Arc<AtomicU64>,

    /// Semaphore limiting concurrent `embed_batch` calls. `None` = unlimited.
    pub embed_semaphore: Option<Arc<tokio::sync::Semaphore>>,

    /// Total embed calls attempted via `embed_cached` this session.
    pub embed_call_count: Arc<AtomicU64>,

    /// Cache hits from `TurnEmbedCache` this session.
    pub embed_cache_hits: Arc<AtomicU64>,

    /// Provider explicitly flagged `embed = true` in `[[llm.providers]]`, if configured.
    ///
    /// When set, `RouterProvider::embed`/`embed_batch` try this provider first, ahead of
    /// the generic `supports_embeddings()` scan over `providers`. This prevents a chat-only
    /// provider that merely reports `supports_embeddings() == true` (e.g. every
    /// [`crate::ollama::OllamaProvider`], regardless of its configured `embedding_model`)
    /// from shadowing a dedicated embedding provider in the pool (#5859).
    pub dedicated_embed_provider: Option<Arc<AnyProvider>>,
}

/// Names of the providers involved in a `CoE` escalation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoeEscalation {
    /// Provider that answered first and was replaced.
    pub primary: String,
    /// Provider whose answer was served.
    pub secondary: String,
}

/// Usage of the most recent response served through the router.
#[derive(Debug, Clone)]
struct ServedUsage {
    snapshot: Option<crate::provider::ResponseUsage>,
    stream_source: Option<AnyProvider>,
}

impl RouterState {
    /// Record the sub-provider that served a dispatch and end any pending escalation marker.
    pub(crate) fn set_active_provider(&self, name: &str) {
        *self.last_active_provider.lock() = Some(name.to_owned());
        *self.escalation.lock() = None;
    }

    /// Snapshot the usage of `provider` right after it was called, successfully or not.
    ///
    /// Reads the instance that made the call: most backends keep their usage tracker by value
    /// and a clone starts empty, so the value is copied out here rather than read later. A
    /// failed call is recorded too, because the model may have billed it.
    pub(crate) fn record_served(&self, provider: &AnyProvider) {
        *self.last_served.lock() = Some(ServedUsage {
            snapshot: provider.last_response_usage(),
            stream_source: None,
        });
    }

    /// Forget the served usage: the current call reached no provider.
    pub(crate) fn clear_served(&self) {
        *self.last_served.lock() = None;
    }

    /// Give this clone a served-usage slot of its own.
    pub(crate) fn reset_usage_slot(&mut self) {
        self.last_served = Arc::new(Mutex::new(None));
    }

    /// Fold the usage of a `CoE` shadow call into the served response as `auxiliary`.
    ///
    /// The primary counters stay those of the single response that was served; the shadow
    /// call is billed but never counted toward context size. Does nothing when no response
    /// has been recorded yet.
    pub(crate) fn record_shadow_usage(&self, shadow: crate::provider::ResponseUsage) {
        let mut guard = self.last_served.lock();
        let Some(served) = guard.as_mut() else {
            return;
        };
        let snapshot = served.snapshot.get_or_insert_with(Default::default);
        let mut aux = snapshot.auxiliary.unwrap_or_default();
        aux += crate::provider::TokenUsage::from(shadow);
        snapshot.auxiliary = Some(aux);
    }

    /// Make the escalated `CoE` secondary the served response.
    ///
    /// The secondary's usage becomes the served usage; the discarded primary's tokens move to
    /// `auxiliary` because they were billed but never describe the served context.
    pub(crate) fn record_escalated_usage(&self, secondary: Option<crate::provider::ResponseUsage>) {
        let mut guard = self.last_served.lock();
        let primary = guard.as_mut().and_then(|s| s.snapshot.take());
        let Some(mut snapshot) = secondary else {
            if let Some(served) = guard.as_mut() {
                served.snapshot = primary;
            }
            return;
        };
        if let Some(primary) = primary {
            let mut aux = snapshot.auxiliary.unwrap_or_default();
            aux += crate::provider::TokenUsage::from(primary);
            snapshot.auxiliary = Some(aux);
        }
        *guard = Some(ServedUsage {
            snapshot: Some(snapshot),
            stream_source: None,
        });
    }

    /// Like [`Self::record_served`] for a stream that is still being consumed.
    ///
    /// Backends that publish usage when the stream ends (Claude) share their tracker across
    /// clones, so the kept handle sees the final value; by-value backends fall back to the
    /// snapshot taken at stream open.
    pub(crate) fn record_served_stream(&self, provider: &AnyProvider) {
        *self.last_served.lock() = Some(ServedUsage {
            snapshot: provider.last_response_usage(),
            stream_source: Some(provider.clone()),
        });
    }

    /// Usage reported for the most recent response.
    ///
    /// The slot is per router, not per call: concurrent calls overwrite each other (last writer
    /// wins). After a fully failed call it holds the usage of the last provider tried, or `None`.
    pub(crate) fn served_usage(&self) -> Option<crate::provider::ResponseUsage> {
        let served = self.last_served.lock().clone()?;
        served
            .stream_source
            .and_then(|p| p.last_response_usage())
            .or(served.snapshot)
    }

    /// Build initial state from the provider list.
    ///
    /// `turn_counter` starts at 0; `asi_last_turn` starts at `u64::MAX` so the
    /// first turn always triggers an ASI update.
    pub fn new(providers: Arc<[AnyProvider]>) -> Self {
        let n = providers.len();
        let provider_models: HashMap<String, String> = providers
            .iter()
            .map(|p| (p.name().to_owned(), p.model_identifier().to_owned()))
            .collect();
        Self {
            providers,
            provider_models: Arc::new(provider_models),
            provider_order: Arc::new(Mutex::new((0..n).collect())),
            last_active_provider: Arc::new(Mutex::new(None)),
            escalation: Arc::new(Mutex::new(None)),
            last_served: Arc::new(Mutex::new(None)),
            last_memory_confidence: Arc::new(AtomicU32::new(u32::MAX)),
            turn_counter: Arc::new(AtomicU64::new(0)),
            asi_last_turn: Arc::new(AtomicU64::new(u64::MAX)),
            embed_semaphore: None,
            embed_call_count: Arc::new(AtomicU64::new(0)),
            embed_cache_hits: Arc::new(AtomicU64::new(0)),
            dedicated_embed_provider: None,
        }
    }
}
