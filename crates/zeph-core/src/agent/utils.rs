// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::time::Instant;

use zeph_llm::any::AnyProvider;
use zeph_llm::provider::{
    CacheUsage, LlmProvider, Message, MessagePart, ResponseUsage, Role, TokenUsage,
};
use zeph_llm::{CallUsage, UsageSink};
use zeph_memory::{UsageRecord, UsageSource};

use super::{Agent, CODE_CONTEXT_PREFIX};
use crate::channel::Channel;
use crate::cost::BudgetExhausted;
use crate::metrics::{MetricsSnapshot, SecurityEvent};
use crate::usage_queue::billed_tokens;
use zeph_common::SecurityEventCategory;
use zeph_tools::FilterStats;

/// Milliseconds elapsed since `started`, saturating.
fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Who served a billed call: the provider name, its price family and the model that is priced.
///
/// Pricing and the per-provider cost breakdown follow the target, so a background or ensemble
/// call served by another provider is billed at that provider's model and speed rather than the
/// agent's primary model.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CostTarget<'a> {
    pub provider_name: &'a str,
    pub kind: &'a str,
    pub model: &'a str,
}

/// Fetch entity/edge/community counts from `store`, defaulting each to `0` on a per-metric error.
///
/// Shared by [`Agent::sync_graph_counts`] and the background graph-count-sync tasks in
/// `persistence::extract` (post-extraction refresh and the periodic count-sync task) so the
/// three call sites cannot drift apart.
pub(super) async fn fetch_graph_counts(store: &zeph_memory::graph::GraphStore) -> (u64, u64, u64) {
    let (entities, edges, communities) = tokio::join!(
        store.entity_count(),
        store.active_edge_count(),
        store.community_count()
    );
    (
        entities.unwrap_or(0).cast_unsigned(),
        edges.unwrap_or(0).cast_unsigned(),
        communities.unwrap_or(0).cast_unsigned(),
    )
}

impl<C: Channel> Agent<C> {
    /// Read the community-detection failure counter from `SemanticMemory` and update metrics.
    pub fn sync_community_detection_failures(&self) {
        if let Some(memory) = self.services.memory.persistence.memory.as_ref() {
            let failures = memory.community_detection_failures();
            self.update_metrics(|m| {
                m.graph_community_detection_failures = failures;
            });
        }
    }

    /// Sync all graph counters (extraction count/failures) from `SemanticMemory` to metrics.
    pub fn sync_graph_extraction_metrics(&self) {
        if let Some(memory) = self.services.memory.persistence.memory.as_ref() {
            let count = memory.graph_extraction_count();
            let failures = memory.graph_extraction_failures();
            self.update_metrics(|m| {
                m.graph_extraction_count = count;
                m.graph_extraction_failures = failures;
            });
        }
    }

    /// Fetch entity/edge/community counts from the graph store and write to metrics.
    pub async fn sync_graph_counts(&self) {
        let Some(memory) = self.services.memory.persistence.memory.as_ref() else {
            return;
        };
        let Some(store) = memory.graph_store.as_ref() else {
            return;
        };
        let (entities, edges, communities) = fetch_graph_counts(store).await;
        self.update_metrics(|m| {
            m.graph_entities_total = entities;
            m.graph_edges_total = edges;
            m.graph_communities_total = communities;
        });
    }

    /// Perform a real health check on the vector store and update metrics.
    pub async fn check_vector_store_health(&self, backend_name: &str) {
        let connected = match self.services.memory.persistence.memory.as_ref() {
            Some(m) => m.is_vector_store_connected().await,
            None => false,
        };
        let name = backend_name.to_owned();
        self.update_metrics(|m| {
            m.qdrant_available = connected;
            m.vector_backend = name;
        });
    }

    /// Fetch compression-guidelines metadata from `SQLite` and write to metrics.
    ///
    /// Only fetches version and `created_at`; does not load the full guidelines text.
    /// Feature-gated: compiled only when `compression-guidelines` is enabled.
    pub async fn sync_guidelines_status(&self) {
        let Some(memory) = self.services.memory.persistence.memory.as_ref() else {
            return;
        };
        let cid = self.services.memory.persistence.conversation_id;
        match memory.sqlite().load_compression_guidelines_meta(cid).await {
            Ok((version, created_at)) => {
                let version_u32 = u32::try_from(version).unwrap_or(0);
                self.update_metrics(|m| {
                    m.guidelines_version = version_u32;
                    m.guidelines_updated_at = created_at;
                });
            }
            Err(e) => {
                tracing::warn!("failed to sync guidelines status: {e:#}");
            }
        }
    }

    pub(super) fn record_filter_metrics(&mut self, fs: &FilterStats) {
        let saved = fs.estimated_tokens_saved() as u64;
        let raw = (fs.raw_chars / 4) as u64;
        let confidence = fs.confidence;
        let was_filtered = fs.filtered_chars < fs.raw_chars;
        self.update_metrics(|m| {
            m.filter_raw_tokens += raw;
            m.filter_saved_tokens += saved;
            m.filter_applications += 1;
            m.filter_total_commands += 1;
            if was_filtered {
                m.filter_filtered_commands += 1;
            }
            if let Some(c) = confidence {
                match c {
                    zeph_tools::FilterConfidence::Full => {
                        m.filter_confidence_full += 1;
                    }
                    zeph_tools::FilterConfidence::Partial => {
                        m.filter_confidence_partial += 1;
                    }
                    zeph_tools::FilterConfidence::Fallback => {
                        m.filter_confidence_fallback += 1;
                    }
                    _ => {}
                }
            }
        });
    }

    pub(super) fn update_metrics(&self, f: impl FnOnce(&mut MetricsSnapshot)) {
        if let Some(ref tx) = self.runtime.metrics.metrics_tx {
            let elapsed = self.runtime.lifecycle.start_time.elapsed().as_secs();
            tx.send_modify(|m| {
                m.uptime_seconds = elapsed;
                f(m);
            });
        }
    }

    /// Publish the effective context window limit from the active provider's budget into
    /// [`MetricsSnapshot::context_max_tokens`].
    ///
    /// Call after the provider pool is constructed (builder) and on every successful `/provider`
    /// switch so the TUI context gauge always reflects the active provider's window.
    /// When no budget is configured the field is set to `0`, which the gauge renders as `"—"`.
    pub(crate) fn publish_context_budget(&self) {
        let max_tokens = self
            .context_manager
            .budget
            .as_ref()
            .map_or(0, |b| b.max_tokens() as u64);
        self.update_metrics(|m| m.context_max_tokens = max_tokens);
    }

    /// Flush `metrics.pending_timings` into the rolling window and publish to the metrics snapshot.
    ///
    /// Call once per turn after all four phases have written to `pending_timings`.
    /// Resets `pending_timings` to default after flushing.
    ///
    /// When the `profiling` feature is compiled in, per-field values that `MetricsBridge`
    /// marked as freshly written this turn (`MetricsSnapshot::bridge_timings_written`) take
    /// precedence over the manual value computed here; unmarked fields keep the manual value.
    /// This avoids unconditionally clobbering the bridge's span-derived timings every turn
    /// (#5946) while still working correctly for fields the bridge does not (yet) populate.
    pub(super) fn flush_turn_timings(&mut self) {
        #[cfg_attr(
            not(feature = "profiling"),
            expect(
                unused_mut,
                reason = "The exception is needed only for this narrowly scoped test or feature configuration."
            )
        )]
        let mut timings = std::mem::take(&mut self.runtime.metrics.pending_timings);
        tracing::debug!(
            prepare_context_ms = timings.prepare_context_ms,
            llm_chat_ms = timings.llm_chat_ms,
            tool_exec_ms = timings.tool_exec_ms,
            persist_message_ms = timings.persist_message_ms,
            "turn timings"
        );

        // #5946 (critic finding S2): read the bridge's per-field "written this turn" mask,
        // reconcile it into `timings`, AND clear the mask — all inside this one `send_modify`
        // closure (via `update_metrics`), so the whole read-then-clear is atomic. A previous
        // version read the mask via a separate `borrow()` and cleared it in a later, independent
        // `update_metrics` call; a `MetricsBridge::on_close` write landing in the gap between
        // those two steps would have had its bit and value silently discarded.
        #[cfg(feature = "profiling")]
        self.update_metrics(|m| {
            let mask = m.bridge_timings_written;
            if mask & crate::metrics_bridge::TimingField::PrepareContext.bridge_bit() != 0 {
                timings.prepare_context_ms = m.last_turn_timings.prepare_context_ms;
            }
            if mask & crate::metrics_bridge::TimingField::LlmChat.bridge_bit() != 0 {
                timings.llm_chat_ms = m.last_turn_timings.llm_chat_ms;
            }
            if mask & crate::metrics_bridge::TimingField::ToolExec.bridge_bit() != 0 {
                timings.tool_exec_ms = m.last_turn_timings.tool_exec_ms;
            }
            // persist_message_ms is intentionally never bridged (#6111) — its real span fires
            // 7+ times per turn, not once, so `timings.persist_message_ms` always keeps the
            // manual `Instant::now()` value computed in `agent/mod.rs`.
            m.bridge_timings_written = 0;
            // `MetricsBridge::on_close` accumulates `llm_chat_ms` across every `chat_with_tools`
            // span closed this turn (#6275). Reset it to 0 here, now that it has been read into
            // `timings` above, so the next turn's accumulation starts fresh instead of adding
            // onto this turn's total.
            m.last_turn_timings.llm_chat_ms = 0;
        });

        if self.runtime.metrics.timing_window.len() >= 10 {
            self.runtime.metrics.timing_window.pop_front();
        }
        self.runtime
            .metrics
            .timing_window
            .push_back(timings.clone());

        let count = self.runtime.metrics.timing_window.len();
        let mut avg = crate::metrics::TurnTimings::default();
        let mut max = crate::metrics::TurnTimings::default();
        for t in &self.runtime.metrics.timing_window {
            avg.prepare_context_ms = avg.prepare_context_ms.saturating_add(t.prepare_context_ms);
            avg.llm_chat_ms = avg.llm_chat_ms.saturating_add(t.llm_chat_ms);
            avg.tool_exec_ms = avg.tool_exec_ms.saturating_add(t.tool_exec_ms);
            avg.persist_message_ms = avg.persist_message_ms.saturating_add(t.persist_message_ms);

            max.prepare_context_ms = max.prepare_context_ms.max(t.prepare_context_ms);
            max.llm_chat_ms = max.llm_chat_ms.max(t.llm_chat_ms);
            max.tool_exec_ms = max.tool_exec_ms.max(t.tool_exec_ms);
            max.persist_message_ms = max.persist_message_ms.max(t.persist_message_ms);
        }
        let n = count as u64;
        avg.prepare_context_ms /= n;
        avg.llm_chat_ms /= n;
        avg.tool_exec_ms /= n;
        avg.persist_message_ms /= n;

        let total_ms = timings
            .prepare_context_ms
            .saturating_add(timings.llm_chat_ms)
            .saturating_add(timings.tool_exec_ms)
            .saturating_add(timings.persist_message_ms);

        self.update_metrics(|m| {
            m.last_turn_timings = timings;
            m.avg_turn_timings = avg;
            m.max_turn_timings = max;
            m.timing_sample_count = n;
        });

        if let Some(ref recorder) = self.runtime.metrics.histogram_recorder {
            recorder.observe_turn_duration(std::time::Duration::from_millis(total_ms));
        }
    }

    /// Push the current classifier metrics snapshot into `MetricsSnapshot`.
    ///
    /// Call this after any classifier invocation (injection, PII, feedback) so the TUI panel
    /// reflects the latest p50/p95 values. No-op when classifier metrics are not configured.
    pub(super) fn push_classifier_metrics(&self) {
        if let Some(ref m) = self.runtime.metrics.classifier_metrics {
            let snapshot = m.snapshot();
            self.update_metrics(|ms| ms.classifier = snapshot);
        }
    }

    pub(super) fn push_security_event(
        &self,
        category: SecurityEventCategory,
        source: &str,
        detail: impl Into<String>,
    ) {
        if let Some(ref tx) = self.runtime.metrics.metrics_tx {
            let event = SecurityEvent::new(category, source, detail);
            let elapsed = self.runtime.lifecycle.start_time.elapsed().as_secs();
            tx.send_modify(|m| {
                m.uptime_seconds = elapsed;
                m.push_security_event(event);
            });
        }
    }

    pub(super) fn recompute_prompt_tokens(&mut self) {
        self.runtime.providers.cached_prompt_tokens = self
            .msg
            .messages
            .iter()
            .map(|m| self.runtime.metrics.token_counter.count_message_tokens(m) as u64)
            .sum();
    }

    pub(super) fn push_message(&mut self, msg: Message) {
        self.runtime.providers.cached_prompt_tokens +=
            self.runtime
                .metrics
                .token_counter
                .count_message_tokens(&msg) as u64;
        if msg.role == zeph_llm::provider::Role::Assistant {
            self.services.session.last_assistant_at = Some(std::time::Instant::now());
        }
        self.msg.track_single_message(msg.role, true);
        self.msg.messages.push(msg);
        // Detect MagicDoc headers in tool output after pushing the message.
        self.detect_magic_docs_in_messages();
    }

    /// Like [`Self::push_message`], but splices `msg` at `index` instead of appending it at the
    /// true end — for repairing an out-of-order shutdown-flush tombstone (see
    /// `shutdown::flush_orphaned_tool_use_on_shutdown`) where a later turn's message may already
    /// have been appended after the orphaned assistant message this tombstone must immediately
    /// follow. Token accounting and `MagicDoc` detection are position-independent, so both are
    /// shared with `push_message`.
    pub(super) fn insert_message(&mut self, index: usize, msg: Message) {
        self.runtime.providers.cached_prompt_tokens +=
            self.runtime
                .metrics
                .token_counter
                .count_message_tokens(&msg) as u64;
        if msg.role == zeph_llm::provider::Role::Assistant {
            self.services.session.last_assistant_at = Some(std::time::Instant::now());
        }
        self.msg.track_single_message(msg.role, true);
        self.msg.messages.insert(index, msg);
        self.detect_magic_docs_in_messages();
    }

    /// Folds the last call's usage into the cost tracker and billing totals.
    ///
    /// Auxiliary usage (server-side compaction iterations) is billed too, but it is never part
    /// of `input_tokens`, so it cannot inflate the context size derived from them.
    pub(crate) fn record_cost_and_cache(&self, input_tokens: u64, output_tokens: u64) {
        let usage = self.provider.last_response_usage();
        let speed = usage.map_or_else(Default::default, |u| u.speed);
        self.update_metrics(|m| m.service_speed = speed);
        self.record_cost(input_tokens, output_tokens, usage);
    }

    /// Charge one call and write its ledger row, both from the same `call`, so the two cannot
    /// disagree. The call is priced at the model of the provider that served it, auxiliary
    /// usage included.
    ///
    /// Without cost tracking nothing is charged and no row is written.
    pub(crate) async fn record_call(&mut self, call: &CallUsage, source: UsageSource) {
        if let Some(record) = self.charge_call(call, source) {
            self.write_usage_row(&record).await;
        }
    }

    /// The charge of [`Self::record_call`], returning the ledger row still to be written.
    fn charge_call(&self, call: &CallUsage, source: UsageSource) -> Option<UsageRecord> {
        self.record_cost_for(
            CostTarget {
                provider_name: &call.provider_name,
                kind: call.provider_kind,
                model: &call.model,
            },
            call.usage.input,
            call.usage.output,
            Some(call.usage),
        );
        self.usage_record(call, source, None)
    }

    /// [`Self::record_call`] for the call `provider` just served, started at `started`.
    ///
    /// Bills failed calls too: the provider holds usage whenever the model answered.
    pub(crate) async fn record_provider_call(
        &mut self,
        provider: &AnyProvider,
        source: UsageSource,
        started: Instant,
    ) {
        if provider.is_metered() {
            return;
        }
        for call in provider.take_discarded_usage() {
            self.record_call(&call, source).await;
        }
        if let Some(call) = CallUsage::from_provider(provider, elapsed_ms(started)) {
            self.record_call(&call, source).await;
        }
    }

    /// Bill the turn-loop call that just failed, from the usage the main provider still holds.
    ///
    /// Must run before any fallback request, which would overwrite that usage. The row carries no
    /// `message_id`, because a failed call persists no message.
    pub(crate) async fn record_failed_turn_call(&mut self, started: Instant) {
        let Some(usage) = self.provider.last_response_usage() else {
            return;
        };
        self.record_cost_and_cache(usage.input, usage.output);
        let record = self.build_usage_record(usage.input, usage.output, elapsed_ms(started), None);
        if let Some(record) = record {
            self.write_usage_row(&record).await;
        }
    }

    /// Sink for compaction calls made outside the turn loop's own code: it queues them for
    /// [`Self::drain_call_usage`], so that background tasks can report at any time.
    pub(crate) fn usage_sink(&self) -> UsageSink {
        self.runtime
            .metrics
            .usage_queue
            .sink(UsageSource::Compaction)
    }

    /// Return `provider` reporting its calls into the agent's queue under `source`, for code
    /// that does not bill its own calls.
    ///
    /// The calls are charged to this agent at the end of the turn and at shutdown.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn meter<C: zeph_core::channel::Channel>(
    /// #     agent: &zeph_core::agent::Agent<C>,
    /// #     provider: zeph_llm::any::AnyProvider,
    /// # ) {
    /// let provider = agent.metered(provider, zeph_memory::UsageSource::Background);
    /// assert!(provider.is_metered());
    /// # }
    /// ```
    #[must_use]
    pub fn metered(&self, provider: AnyProvider, source: UsageSource) -> AnyProvider {
        self.runtime.metrics.usage_queue.meter(provider, source)
    }

    /// Record every queued call, and the billed attempts of the main provider that were not
    /// served, since the last drain.
    pub(crate) async fn drain_call_usage(&mut self) {
        for call in self.provider.take_discarded_usage() {
            self.record_call(&call, UsageSource::Conversation).await;
        }
        let mut own = self.runtime.metrics.usage_queue.take();
        if let Some(ref session) = self.runtime.metrics.session_usage_queue {
            own.extend(session.take());
        }
        for (source, call) in own {
            self.record_call(&call, source).await;
        }
        let Some(ref shared) = self.runtime.metrics.shared_usage_queue else {
            return;
        };
        for (source, call) in shared.take() {
            if let Some(mut record) = self.charge_call(&call, source) {
                record.conversation_id = None;
                self.write_usage_row(&record).await;
            }
        }
    }

    /// Bill the queued calls, then report whether another billed call may start.
    ///
    /// Without cost tracking there is no limit. An exhausted limit is counted in the metrics.
    ///
    /// # Errors
    ///
    /// Returns [`BudgetExhausted`] once today's spend has reached `[cost] max_daily_cents`.
    pub(crate) async fn enforce_daily_budget(&mut self) -> Result<(), BudgetExhausted> {
        self.drain_call_usage().await;
        let Some(ref tracker) = self.runtime.metrics.cost_tracker else {
            return Ok(());
        };
        tracker
            .check_budget()
            .inspect_err(|_| self.update_metrics(|m| m.cost_budget_exhausted += 1))
    }

    /// Record the paid call of a reply that is never persisted: no message will claim its row.
    pub(crate) async fn record_unpaired_usage(&mut self) {
        if let Some(record) = self.runtime.metrics.pending_usage.take() {
            self.write_usage_row(&record).await;
        }
    }

    /// Append `record` to the durable usage ledger, when memory is attached.
    pub(crate) async fn write_usage_row(&mut self, record: &UsageRecord) {
        let Some(memory) = self.services.memory.persistence.memory.clone() else {
            return;
        };
        if let Err(e) = memory.sqlite().record_usage_row(record).await {
            tracing::warn!(error = %e, source = %record.source, "failed to record usage_records row");
        }
    }

    /// Name and model of the provider that served the last main-provider request: a router
    /// names the child that answered, and an ACP provider override replaces both.
    ///
    /// The configured values apply only while the provider cannot tell.
    fn main_serving(&self) -> (String, String) {
        let name = self.provider.serving_provider_name().unwrap_or_else(|| {
            if self.runtime.config.active_provider_name.is_empty() {
                self.provider.name().to_owned()
            } else {
                self.runtime.config.active_provider_name.clone()
            }
        });
        let model = match self.provider.effective_model_identifier() {
            "" | "router" => self.runtime.config.model_name.clone(),
            model => model.to_owned(),
        };
        (name, model)
    }

    fn record_cost(&self, input_tokens: u64, output_tokens: u64, usage: Option<ResponseUsage>) {
        let (provider_name, model) = self.main_serving();
        let target = CostTarget {
            provider_name: &provider_name,
            kind: self.provider.provider_kind_str(),
            model: &model,
        };
        self.record_cost_for(target, input_tokens, output_tokens, usage);
    }

    /// Fold one call's usage into the cost tracker and billing totals, attributed to `target`.
    pub(crate) fn record_cost_for(
        &self,
        target: CostTarget<'_>,
        input_tokens: u64,
        output_tokens: u64,
        usage: Option<ResponseUsage>,
    ) {
        let CacheUsage {
            creation: cache_write,
            read: cache_read,
        } = usage.and_then(|u| u.cache).unwrap_or_default();
        let auxiliary = usage.and_then(|u| u.auxiliary).unwrap_or_default();
        let speed = usage.map_or_else(Default::default, |u| u.speed);

        if let Some(ref tracker) = self.runtime.metrics.cost_tracker {
            let CostTarget {
                provider_name,
                kind,
                model,
            } = target;
            tracker.record_usage(
                provider_name,
                kind,
                model,
                TokenUsage {
                    input: input_tokens,
                    output: output_tokens,
                    cache_read,
                    cache_write,
                },
                speed,
            );
            if auxiliary != TokenUsage::default() {
                tracker.record_auxiliary_usage(provider_name, kind, model, auxiliary, speed);
            }
            let breakdown = tracker.provider_breakdown();
            self.update_metrics(|m| {
                m.cost_spent_cents = tracker.current_spend();
                m.cache_creation_tokens += cache_write + auxiliary.cache_write;
                m.cache_read_tokens += cache_read + auxiliary.cache_read;
                m.prompt_tokens += auxiliary.input;
                m.completion_tokens += auxiliary.output;
                m.total_tokens = m.prompt_tokens + m.completion_tokens;
                m.provider_cost_breakdown = breakdown;
            });
        } else if cache_write > 0 || cache_read > 0 {
            self.update_metrics(|m| {
                m.cache_creation_tokens += cache_write;
                m.cache_read_tokens += cache_read;
            });
        }
    }

    /// Build the durable ledger row of the turn-loop call the main provider just served, or
    /// `None` when cost tracking is disabled (issue #6549: rows follow the `[cost] enabled`
    /// switch).
    ///
    /// Naming and pricing resolve exactly as [`Self::record_cost_and_cache`] does, so the row
    /// costs what was charged. `message_id` is filled in once the paired `messages` row is
    /// persisted.
    ///
    /// `stream_ttft_ms` is the first-content-token time of a streamed call and takes priority
    /// over the provider's time-to-first-byte proxy (issue #6549 S1). Only it yields
    /// `tokens_per_sec`.
    pub(crate) fn build_usage_record(
        &self,
        input_tokens: u64,
        output_tokens: u64,
        latency_ms: u64,
        stream_ttft_ms: Option<u64>,
    ) -> Option<UsageRecord> {
        let (provider_name, model) = self.main_serving();
        let call = CallUsage {
            provider_name,
            provider_kind: self.provider.provider_kind_str(),
            model,
            usage: ResponseUsage {
                input: input_tokens,
                output: output_tokens,
                ..self.provider.last_response_usage().unwrap_or_default()
            },
            latency_ms,
            ttft_ms: stream_ttft_ms.or_else(|| self.provider.last_ttft_ms()),
        };
        self.usage_record(&call, UsageSource::Conversation, stream_ttft_ms)
    }

    /// The one place a ledger row is built: priced like the charge for the same counters.
    ///
    /// `first_token_ms` is a measured first-token time. `call.ttft_ms` can be a first-byte
    /// proxy, which arrives with the whole reply on a non-streaming call, so it never dates the
    /// start of generation.
    fn usage_record(
        &self,
        call: &CallUsage,
        source: UsageSource,
        first_token_ms: Option<u64>,
    ) -> Option<UsageRecord> {
        let tracker = self.runtime.metrics.cost_tracker.as_ref()?;
        let usage = call.usage;
        let total = billed_tokens(&usage);
        let tokens_per_sec = first_token_ms.and_then(|ttft| {
            if call.latency_ms <= ttft {
                return None;
            }
            #[expect(clippy::cast_precision_loss, reason = "window_secs uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract")]
            let window_secs = (call.latency_ms - ttft) as f64 / 1000.0;
            #[expect(clippy::cast_precision_loss, reason = "tokens per second is an approximate display value, where integer precision is not part of the contract")]
            Some(usage.output as f64 / window_secs)
        });
        Some(UsageRecord {
            message_id: None,
            conversation_id: self.services.memory.persistence.conversation_id,
            source,
            provider_name: call.provider_name.clone(),
            model_name: call.model.clone(),
            usage: total,
            reasoning_tokens: usage.reasoning,
            cost_cents: tracker.price_of(&call.model, total, usage.speed),
            latency_ms: call.latency_ms,
            ttft_ms: call.ttft_ms,
            tokens_per_sec,
        })
    }

    pub(crate) fn record_successful_task(&self) {
        if let Some(ref tracker) = self.runtime.metrics.cost_tracker {
            tracker.record_successful_task();
            self.update_metrics(|m| {
                m.cost_cps_cents = tracker.cps();
                m.cost_successful_tasks = tracker.successful_tasks();
            });
        }
    }

    /// Extract a redacted preview of the last assistant message.
    ///
    /// Walks `self.msg.messages` in reverse to find the most recent `Role::Assistant`
    /// message, takes up to `max_chars` Unicode scalar values from `message.content`,
    /// and applies [`crate::redact::scrub_content`] to redact any secrets.
    ///
    /// Returns an empty string when no assistant message exists in the current turn.
    pub(super) fn last_assistant_preview(&self, max_chars: usize) -> String {
        let raw = self
            .msg
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant)
            .map_or("", |m| m.content.as_str());

        if raw.is_empty() {
            return String::new();
        }

        // Truncate to max_chars before redaction to bound redaction work.
        let truncated: &str = if raw.chars().count() > max_chars {
            zeph_common::text::truncate_chars(raw, max_chars)
        } else {
            raw
        };

        crate::redact::scrub_content(truncated).into_owned()
    }

    /// Inject pre-formatted code context into the message list.
    /// The caller is responsible for retrieving and formatting the text.
    pub fn inject_code_context(&mut self, text: &str) {
        self.remove_code_context_messages();
        if text.is_empty() || self.msg.messages.len() <= 1 {
            return;
        }
        let content = format!("{CODE_CONTEXT_PREFIX}{text}");
        self.msg.track_single_message(Role::System, true);
        zeph_llm::provider::insert_at_context_floor(
            &mut self.msg.messages,
            Message::from_parts(
                Role::System,
                vec![MessagePart::CodeContext { text: content }],
            ),
        );
    }

    #[must_use]
    pub fn context_messages(&self) -> &[Message] {
        &self.msg.messages
    }

    /// Truncate stale tool result content in old messages to bound in-memory growth.
    ///
    /// After the LLM has seen and responded to tool output, the full content is no longer
    /// needed in the hot message list (it is already persisted to `SQLite`). Truncating keeps
    /// the in-process message vec small across long sessions.
    ///
    /// Skips the last 2 messages so the LLM retains full context for the next turn.
    ///
    /// Truncated variants: `MessagePart::ToolResult` (content) and `MessagePart::ToolOutput` (body).
    pub(super) fn truncate_old_tool_results(&mut self) {
        const LIMIT: usize = 2048;
        const SUFFIX: &str = "…[truncated]";

        let len = self.msg.messages.len();
        if len <= 2 {
            return;
        }
        for msg in &mut self.msg.messages[..len - 2] {
            for part in &mut msg.parts {
                match part {
                    MessagePart::ToolResult { content, .. } if content.len() > LIMIT => {
                        content.truncate(content.floor_char_boundary(LIMIT));
                        content.push_str(SUFFIX);
                    }
                    MessagePart::ToolOutput { body, .. } if body.len() > LIMIT => {
                        body.truncate(body.floor_char_boundary(LIMIT));
                        body.push_str(SUFFIX);
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::agent_tests::{
        MockChannel, MockToolExecutor, create_test_registry, mock_provider,
    };
    use super::*;
    use std::assert_matches;
    use zeph_llm::provider::{MessageMetadata, MessagePart};
    use zeph_memory::graph::GraphStore;
    use zeph_memory::graph::types::EntityType;
    use zeph_memory::store::SqliteStore;

    async fn setup_graph_store() -> GraphStore {
        let sqlite = SqliteStore::new(":memory:").await.unwrap();
        GraphStore::new(sqlite.pool().clone())
    }

    #[tokio::test]
    async fn fetch_graph_counts_empty_store_returns_zeros() {
        let store = setup_graph_store().await;
        assert_eq!(fetch_graph_counts(&store).await, (0, 0, 0));
    }

    #[tokio::test]
    async fn fetch_graph_counts_reflects_actual_counts() {
        let store = setup_graph_store().await;
        let a = store
            .upsert_entity("Alice", "Alice", EntityType::Person, None, None)
            .await
            .unwrap();
        let b = store
            .upsert_entity("Bob", "Bob", EntityType::Person, None, None)
            .await
            .unwrap();
        store
            .insert_edge(a, b, "knows", "Alice knows Bob", 1.0, None, None)
            .await
            .unwrap();
        store
            .upsert_community("cluster", "summary", &[a, b], None)
            .await
            .unwrap();

        assert_eq!(fetch_graph_counts(&store).await, (2, 1, 1));
    }

    /// #5677 follow-up: each of the 3 metrics must fall back to `0` independently on its own
    /// query error, not abort the other two — verified by breaking only `graph_communities`
    /// while `graph_entities`/`graph_edges` stay intact and populated.
    #[tokio::test]
    async fn fetch_graph_counts_falls_back_to_zero_per_field_on_error() {
        let sqlite = SqliteStore::new(":memory:").await.unwrap();
        let pool = sqlite.pool().clone();
        let store = GraphStore::new(pool.clone());
        let a = store
            .upsert_entity("Alice", "Alice", EntityType::Person, None, None)
            .await
            .unwrap();
        let b = store
            .upsert_entity("Bob", "Bob", EntityType::Person, None, None)
            .await
            .unwrap();
        store
            .insert_edge(a, b, "knows", "Alice knows Bob", 1.0, None, None)
            .await
            .unwrap();

        sqlx::query("DROP TABLE graph_communities")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(fetch_graph_counts(&store).await, (2, 1, 0));
    }

    #[test]
    fn push_message_increments_cached_tokens() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let before = agent.runtime.providers.cached_prompt_tokens;
        let msg = Message {
            role: Role::User,
            content: "hello world!!".to_string(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        };
        let expected_delta = agent
            .runtime
            .metrics
            .token_counter
            .count_message_tokens(&msg) as u64;
        agent.push_message(msg);
        assert_eq!(
            agent.runtime.providers.cached_prompt_tokens,
            before + expected_delta
        );
    }

    /// #5646: `insert_message` must splice at the given index (not append at the end) while
    /// still tracking token accounting identically to `push_message` — direct coverage of the
    /// method itself, complementing its indirect exercise via
    /// `flush_orphaned_tests::flush_orphaned_inserts_tombstone_immediately_after_orphan_not_at_end`
    /// and `focus_tests::persist_cancelled_tool_results_some_index_inserts_at_that_position`.
    #[test]
    fn insert_message_splices_at_index_and_tracks_tokens() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        agent.msg.messages.push(Message {
            role: Role::User,
            content: "first".to_string(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });
        agent.msg.messages.push(Message {
            role: Role::User,
            content: "third".to_string(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });
        let insert_idx = agent.msg.messages.len() - 1;
        let before_tokens = agent.runtime.providers.cached_prompt_tokens;

        let msg = Message {
            role: Role::User,
            content: "second".to_string(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        };
        let expected_delta = agent
            .runtime
            .metrics
            .token_counter
            .count_message_tokens(&msg) as u64;
        agent.insert_message(insert_idx, msg);

        assert_eq!(
            agent.msg.messages[insert_idx].content, "second",
            "message must be spliced at the given index"
        );
        assert_eq!(
            agent.msg.messages[insert_idx + 1].content,
            "third",
            "the message previously at insert_idx must be pushed one slot forward"
        );
        assert_eq!(
            agent.runtime.providers.cached_prompt_tokens,
            before_tokens + expected_delta,
            "insert_message must track token accounting identically to push_message"
        );
    }

    #[test]
    fn recompute_prompt_tokens_matches_sum() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        agent.msg.messages.push(Message {
            role: Role::User,
            content: "1234".to_string(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });
        agent.msg.messages.push(Message {
            role: Role::Assistant,
            content: "5678".to_string(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });

        agent.recompute_prompt_tokens();

        let expected: u64 = agent
            .msg
            .messages
            .iter()
            .map(|m| agent.runtime.metrics.token_counter.count_message_tokens(m) as u64)
            .sum();
        assert_eq!(agent.runtime.providers.cached_prompt_tokens, expected);
    }

    #[test]
    fn inject_code_context_into_messages_with_existing_content() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        // Add a user message so we have more than 1 message
        agent.push_message(Message {
            role: Role::User,
            content: "question".to_string(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });

        agent.inject_code_context("some code here");

        let found = agent.msg.messages.iter().any(|m| {
            m.parts.iter().any(|p| {
                matches!(p, MessagePart::CodeContext { text } if text.contains("some code here"))
            })
        });
        assert!(found, "code context should be injected into messages");
    }

    #[test]
    fn inject_code_context_lands_after_compaction_block() {
        let mut agent = Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent
            .msg
            .messages
            .push(Message::from_legacy(Role::System, "sys"));
        agent.msg.messages.push(Message::from_parts(
            Role::Assistant,
            vec![MessagePart::Compaction {
                summary: "s".to_string(),
            }],
        ));
        agent
            .msg
            .messages
            .push(Message::from_legacy(Role::User, "question"));

        agent.inject_code_context("some code here");

        let compaction_pos = agent
            .msg
            .messages
            .iter()
            .position(|m| matches!(m.parts.first(), Some(MessagePart::Compaction { .. })))
            .unwrap();
        assert_matches!(
            agent.msg.messages[compaction_pos + 1].parts.first(),
            Some(MessagePart::CodeContext { .. })
        );
    }

    #[test]
    fn inject_code_context_empty_text_is_noop() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        agent.push_message(Message {
            role: Role::User,
            content: "question".to_string(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });
        let count_before = agent.msg.messages.len();

        agent.inject_code_context("");

        // No code context message inserted for empty text
        assert_eq!(agent.msg.messages.len(), count_before);
    }

    #[test]
    fn inject_code_context_with_single_message_is_noop() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        // Only system prompt → len == 1 → inject should be noop
        let count_before = agent.msg.messages.len();

        agent.inject_code_context("some code");

        assert_eq!(agent.msg.messages.len(), count_before);
    }

    #[test]
    fn context_messages_returns_all_messages() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        agent.push_message(Message {
            role: Role::User,
            content: "test".to_string(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });

        assert_eq!(agent.context_messages().len(), agent.msg.messages.len());
    }

    #[test]
    fn truncate_old_tool_results_truncates_stale_content() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let big_content = "x".repeat(4096);

        // Message 0 (old) — should be truncated.
        agent.msg.messages.push(Message {
            role: Role::User,
            content: String::new(),
            parts: vec![MessagePart::ToolResult {
                tool_use_id: "id1".to_string().into(),
                content: big_content.clone(),
                is_error: false,
            }],
            metadata: MessageMetadata::default(),
        });
        // Message 1 (old) — ToolOutput should also be truncated.
        agent.msg.messages.push(Message {
            role: Role::User,
            content: String::new(),
            parts: vec![MessagePart::ToolOutput {
                tool_name: "shell".into(),
                body: big_content.clone(),
                compacted_at: None,
            }],
            metadata: MessageMetadata::default(),
        });
        // Message 2 (recent) — must NOT be truncated.
        agent.msg.messages.push(Message {
            role: Role::Assistant,
            content: "reply".to_string(),
            parts: vec![MessagePart::ToolResult {
                tool_use_id: "id3".to_string().into(),
                content: big_content.clone(),
                is_error: false,
            }],
            metadata: MessageMetadata::default(),
        });
        // Message 3 (most recent) — must NOT be truncated.
        agent.msg.messages.push(Message {
            role: Role::User,
            content: "last".to_string(),
            parts: vec![MessagePart::ToolResult {
                tool_use_id: "id4".to_string().into(),
                content: big_content.clone(),
                is_error: false,
            }],
            metadata: MessageMetadata::default(),
        });

        // Agent::new inserts a system prompt at index 0, so our messages are at 1..=4.
        let base = agent.msg.messages.len() - 4;

        agent.truncate_old_tool_results();

        // Old ToolResult truncated.
        if let MessagePart::ToolResult { content, .. } = &agent.msg.messages[base].parts[0] {
            assert!(
                content.ends_with("…[truncated]"),
                "msg[base] should be truncated"
            );
            assert!(content.len() <= 2048 + 16);
        } else {
            panic!("expected ToolResult at msg[base]");
        }

        // Old ToolOutput truncated.
        if let MessagePart::ToolOutput { body, .. } = &agent.msg.messages[base + 1].parts[0] {
            assert!(
                body.ends_with("…[truncated]"),
                "msg[base+1] should be truncated"
            );
        } else {
            panic!("expected ToolOutput at msg[base+1]");
        }

        // Recent messages untouched.
        if let MessagePart::ToolResult { content, .. } = &agent.msg.messages[base + 2].parts[0] {
            assert_eq!(content.len(), 4096, "msg[base+2] should NOT be truncated");
        } else {
            panic!("expected ToolResult at msg[base+2]");
        }
        if let MessagePart::ToolResult { content, .. } = &agent.msg.messages[base + 3].parts[0] {
            assert_eq!(content.len(), 4096, "msg[base+3] should NOT be truncated");
        } else {
            panic!("expected ToolResult at msg[base+3]");
        }
    }

    #[test]
    fn truncate_old_tool_results_noop_when_few_messages() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let big = "y".repeat(4096);
        agent.msg.messages.push(Message {
            role: Role::User,
            content: String::new(),
            parts: vec![MessagePart::ToolResult {
                tool_use_id: "id".to_string().into(),
                content: big.clone(),
                is_error: false,
            }],
            metadata: MessageMetadata::default(),
        });
        agent.msg.messages.push(Message {
            role: Role::Assistant,
            content: "ok".to_string(),
            parts: vec![MessagePart::ToolResult {
                tool_use_id: "id2".to_string().into(),
                content: big.clone(),
                is_error: false,
            }],
            metadata: MessageMetadata::default(),
        });

        // Agent::new inserts a system prompt at index 0; our messages are at 1 and 2.
        let len_before = agent.msg.messages.len();
        agent.truncate_old_tool_results();

        // Neither message truncated — both fall in the last-2 window (len=3, skip last 2).
        assert_eq!(agent.msg.messages.len(), len_before);
        if let MessagePart::ToolResult { content, .. } =
            &agent.msg.messages[len_before - 2].parts[0]
        {
            assert_eq!(
                content.len(),
                4096,
                "second-to-last should not be truncated"
            );
        } else {
            panic!("expected ToolResult");
        }
        if let MessagePart::ToolResult { content, .. } =
            &agent.msg.messages[len_before - 1].parts[0]
        {
            assert_eq!(content.len(), 4096, "last should not be truncated");
        } else {
            panic!("expected ToolResult");
        }
    }

    fn make_timings(ctx: u64, llm: u64, tool: u64, persist: u64) -> crate::metrics::TurnTimings {
        crate::metrics::TurnTimings {
            prepare_context_ms: ctx,
            llm_chat_ms: llm,
            tool_exec_ms: tool,
            persist_message_ms: persist,
        }
    }

    fn agent_with_metrics_watch() -> (
        Agent<MockChannel>,
        tokio::sync::watch::Receiver<crate::metrics::MetricsSnapshot>,
    ) {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let (tx, rx) = tokio::sync::watch::channel(crate::metrics::MetricsSnapshot::default());
        agent.runtime.metrics.metrics_tx = Some(tx);
        (agent, rx)
    }

    // T1-a: single flush — last_turn_timings equals the flushed value, count == 1.
    #[test]
    fn flush_turn_timings_single_flush() {
        let (mut agent, rx) = agent_with_metrics_watch();

        agent.runtime.metrics.pending_timings = make_timings(10, 200, 50, 5);
        agent.flush_turn_timings();

        let snap = rx.borrow();
        assert_eq!(snap.last_turn_timings.prepare_context_ms, 10);
        assert_eq!(snap.last_turn_timings.llm_chat_ms, 200);
        assert_eq!(snap.last_turn_timings.tool_exec_ms, 50);
        assert_eq!(snap.last_turn_timings.persist_message_ms, 5);
        assert_eq!(snap.timing_sample_count, 1);
        // avg == last when sample_count == 1
        assert_eq!(snap.avg_turn_timings.llm_chat_ms, 200);
    }

    // T1-b: pending_timings reset to default after flush.
    #[test]
    fn flush_turn_timings_resets_pending() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        agent.runtime.metrics.pending_timings = make_timings(10, 200, 50, 5);
        agent.flush_turn_timings();

        let p = &agent.runtime.metrics.pending_timings;
        assert_eq!(p.prepare_context_ms, 0);
        assert_eq!(p.llm_chat_ms, 0);
        assert_eq!(p.tool_exec_ms, 0);
        assert_eq!(p.persist_message_ms, 0);
    }

    // T1-c: window capped at 10; avg and max computed correctly.
    #[test]
    fn flush_turn_timings_window_capped_at_10() {
        let (mut agent, rx) = agent_with_metrics_watch();

        // Push 12 turns: llm_chat_ms = i * 10 for i in 1..=12.
        for i in 1_u64..=12 {
            agent.runtime.metrics.pending_timings = make_timings(0, i * 10, 0, 0);
            agent.flush_turn_timings();
        }

        let snap = rx.borrow();
        // Window holds last 10: turns 3..=12, llm values 30..=120.
        assert_eq!(snap.timing_sample_count, 10);
        // max = 120
        assert_eq!(snap.max_turn_timings.llm_chat_ms, 120);
        // avg of 30,40,...,120 = (30+120)*10/2/10 = 75
        assert_eq!(snap.avg_turn_timings.llm_chat_ms, 75);
    }

    // #5946: fields MetricsBridge marked as written this turn keep the bridge's span-derived
    // value instead of being clobbered by the manual `Instant::now()` value; unmarked fields
    // still fall back to manual. The bitmask is cleared (taken) after the flush.
    #[cfg(feature = "profiling")]
    #[test]
    fn flush_turn_timings_prefers_bridge_value_for_marked_fields() {
        let (mut agent, rx) = agent_with_metrics_watch();

        if let Some(tx) = agent.runtime.metrics.metrics_tx.as_ref() {
            tx.send_modify(|m| {
                m.last_turn_timings.llm_chat_ms = 999;
                m.bridge_timings_written = crate::metrics_bridge::TimingField::LlmChat.bridge_bit();
            });
        }

        agent.runtime.metrics.pending_timings = make_timings(10, 200, 50, 5);
        agent.flush_turn_timings();

        let snap = rx.borrow();
        assert_eq!(
            snap.last_turn_timings.llm_chat_ms, 999,
            "bridge-marked field must keep the bridge value, not the manual one"
        );
        assert_eq!(snap.last_turn_timings.prepare_context_ms, 10);
        assert_eq!(snap.last_turn_timings.tool_exec_ms, 50);
        assert_eq!(snap.last_turn_timings.persist_message_ms, 5);
        assert_eq!(
            snap.bridge_timings_written, 0,
            "bitmask must be cleared after flush"
        );
    }

    // #6275: `MetricsBridge::on_close` accumulates `last_turn_timings.llm_chat_ms` via
    // `saturating_add` across every `chat_with_tools` span closed in a turn. Without resetting
    // that field back to 0 once `flush_turn_timings` has read it, the next turn's accumulation
    // would start on top of the previous turn's total instead of from zero — a slow, silent
    // leak across turns rather than a one-turn glitch.
    #[cfg(feature = "profiling")]
    #[test]
    fn flush_turn_timings_resets_bridge_llm_chat_ms_across_turns() {
        let (mut agent, rx) = agent_with_metrics_watch();

        // Turn 1: bridge reports a real chat_with_tools-derived duration.
        if let Some(tx) = agent.runtime.metrics.metrics_tx.as_ref() {
            tx.send_modify(|m| {
                m.last_turn_timings.llm_chat_ms = 500;
                m.bridge_timings_written = crate::metrics_bridge::TimingField::LlmChat.bridge_bit();
            });
        }
        agent.runtime.metrics.pending_timings = make_timings(0, 0, 0, 0);
        agent.flush_turn_timings();
        assert_eq!(rx.borrow().last_turn_timings.llm_chat_ms, 500);

        // Turn 2: no chat_with_tools span closes this turn (bridge does not mark the bit).
        // `last_turn_timings.llm_chat_ms` must have been reset to 0 by turn 1's flush, so
        // `MetricsBridge::on_close`'s `saturating_add` (if it fired again) would start fresh —
        // and here, since it never fires, the field must simply read 0, not the stale 500.
        agent.runtime.metrics.pending_timings = make_timings(0, 0, 0, 0);
        agent.flush_turn_timings();

        assert_eq!(
            rx.borrow().last_turn_timings.llm_chat_ms,
            0,
            "llm_chat_ms must not leak turn 1's bridge value into turn 2 (#6275)"
        );
    }
    fn billing_agent(
        aux: Option<zeph_llm::provider::TokenUsage>,
    ) -> (
        Agent<MockChannel>,
        tokio::sync::watch::Receiver<crate::metrics::MetricsSnapshot>,
    ) {
        let mut provider = zeph_llm::mock::MockProvider::with_responses(vec![]);
        if let Some(aux) = aux {
            provider = provider.with_auxiliary_usage(aux);
        }
        let mut agent = Agent::new(
            zeph_llm::any::AnyProvider::Mock(provider),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        )
        .with_cost_tracker(crate::cost::CostTracker::new(
            crate::cost::DailyBudget::Limited(zeph_common::money::Cents::new(1000.0)),
        ));
        "claude-sonnet-5-5".clone_into(&mut agent.runtime.config.model_name);
        let (tx, rx) = tokio::sync::watch::channel(crate::metrics::MetricsSnapshot::default());
        agent.runtime.metrics.metrics_tx = Some(tx);
        (agent, rx)
    }

    #[test]
    fn auxiliary_usage_is_billed_but_never_enters_context_tokens() {
        let aux = zeph_llm::provider::TokenUsage {
            input: 4000,
            output: 600,
            cache_write: 0,
            cache_read: 0,
        };
        let (plain, plain_rx) = billing_agent(None);
        let (billed, billed_rx) = billing_agent(Some(aux));
        plain.update_metrics(|m| m.context_tokens = 1000);
        billed.update_metrics(|m| m.context_tokens = 1000);

        plain.record_cost_and_cache(1000, 200);
        billed.record_cost_and_cache(1000, 200);

        let (plain_snap, billed_snap) = (plain_rx.borrow(), billed_rx.borrow());
        assert!(billed_snap.cost_spent_cents > plain_snap.cost_spent_cents);
        assert_eq!(billed_snap.prompt_tokens, plain_snap.prompt_tokens + 4000);
        assert_eq!(
            billed_snap.completion_tokens,
            plain_snap.completion_tokens + 600
        );
        assert_eq!(billed_snap.context_tokens, 1000);
    }

    fn serving_fast_provider() -> zeph_llm::any::AnyProvider {
        zeph_llm::any::AnyProvider::Mock(
            zeph_llm::mock::MockProvider::with_responses(vec![])
                .with_model_identifier("claude-opus-5-5")
                .with_published_usage(zeph_llm::provider::ResponseUsage {
                    cache: Some(zeph_llm::provider::CacheUsage {
                        creation: 0,
                        read: 1000,
                    }),
                    speed: zeph_config::ServiceSpeed::Fast,
                    ..zeph_llm::provider::ResponseUsage::default()
                }),
        )
    }

    #[tokio::test]
    async fn background_cost_bills_serving_provider_model_speed_and_cache() {
        use zeph_llm::provider::LlmProvider as _;

        let (mut agent, rx) = billing_agent(None);
        let serving = serving_fast_provider();
        serving
            .chat(&[zeph_llm::provider::Message::from_legacy(Role::User, "q")])
            .await
            .unwrap();

        let mut call = CallUsage::from_provider(&serving, 50).expect("the call reported usage");
        (call.usage.input, call.usage.output) = (1000, 200);
        agent.record_call(&call, UsageSource::Planner).await;

        let expected = crate::cost::CostTracker::new(crate::cost::DailyBudget::Limited(
            zeph_common::money::Cents::new(1000.0),
        ))
        .price_of(
            "claude-opus-5-5",
            TokenUsage {
                input: 1000,
                output: 200,
                cache_read: 1000,
                cache_write: 0,
            },
            zeph_config::ServiceSpeed::Fast,
        );
        let snap = rx.borrow();
        assert!(
            (snap.cost_spent_cents.as_f64() - expected.as_f64()).abs() < 1e-9,
            "{} vs {expected}",
            snap.cost_spent_cents
        );
        assert_eq!(snap.cache_read_tokens, 1000);
    }

    /// A call that needed a schema resend: the ledger row costs exactly what was charged, both at
    /// the serving provider's model and including the resent tokens.
    #[tokio::test]
    async fn record_call_row_cost_equals_the_charge() {
        use zeph_llm::provider::LlmProvider as _;

        let (mut agent, rx) = billing_agent(None);
        let serving = serving_fast_provider();
        serving
            .chat(&[zeph_llm::provider::Message::from_legacy(Role::User, "q")])
            .await
            .unwrap();

        let mut call = CallUsage::from_provider(&serving, 50).expect("the call reported usage");
        (call.usage.input, call.usage.output) = (1000, 200);
        call.usage.auxiliary = Some(TokenUsage {
            input: 4000,
            output: 600,
            cache_write: 0,
            cache_read: 0,
        });

        agent.record_call(&call, UsageSource::Planner).await;
        let record = agent
            .usage_record(&call, UsageSource::Planner, None)
            .expect("cost tracker enabled");

        assert_eq!(record.model_name, "claude-opus-5-5");
        assert_eq!(record.usage.input, 5000);
        let charged = rx.borrow().cost_spent_cents.as_f64();
        assert!(
            (record.cost_cents.as_f64() - charged).abs() < 1e-9,
            "{} vs {charged}",
            record.cost_cents
        );
    }

    #[tokio::test]
    async fn tokens_per_sec_needs_a_measured_first_token() {
        let (agent, _) = billing_agent(None);
        let proxied = CallUsage {
            provider_name: "p".into(),
            provider_kind: "cloud",
            model: "gpt-4o".into(),
            usage: ResponseUsage {
                input: 10,
                output: 200,
                ..ResponseUsage::default()
            },
            latency_ms: 50,
            ttft_ms: Some(49),
        };

        let record = agent
            .usage_record(&proxied, UsageSource::Planner, None)
            .expect("cost tracker enabled");
        assert_eq!((record.ttft_ms, record.tokens_per_sec), (Some(49), None));

        let streamed = agent
            .build_usage_record(10, 200, 50, Some(10))
            .expect("cost tracker enabled");
        assert_eq!(streamed.tokens_per_sec, Some(5000.0));
    }

    #[test]
    fn usage_record_cost_includes_auxiliary_usage() {
        let aux = zeph_llm::provider::TokenUsage {
            input: 4000,
            output: 600,
            cache_write: 0,
            cache_read: 0,
        };
        let (plain, _) = billing_agent(None);
        let (billed, _) = billing_agent(Some(aux));
        let record = |agent: &Agent<MockChannel>| {
            agent
                .build_usage_record(1000, 200, 50, None)
                .expect("cost tracker enabled")
        };

        let (base, with_aux) = (record(&plain), record(&billed));

        assert!(with_aux.cost_cents > base.cost_cents);
        assert_eq!(with_aux.usage.input, base.usage.input + 4000);
        assert_eq!(with_aux.usage.output, base.usage.output + 600);
    }
}
