// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Graceful shutdown: session-summary generation and orphaned tool-use flush.
//!
//! Extracted from `agent/mod.rs` (#4923). Holds the shutdown lifecycle: building a
//! structured session summary via the LLM (with plain-text fallback), persisting it,
//! and emitting tombstone `ToolResult` parts for any unpaired `ToolUse` left in history.

use std::sync::Arc;
use std::time::Instant;

use futures::FutureExt as _;
use zeph_common::task_supervisor::BlockingHandle;

use super::Agent;
use crate::channel::Channel;
use zeph_llm::provider::{LlmProvider, Message, MessageMetadata, Role};
use zeph_memory::UsageSource;

/// Whether [`Agent::shutdown_session`] may still spend LLM calls on the conversation.
///
/// State is persisted and queued usage is drained either way.
///
/// # Examples
///
/// ```
/// use zeph_core::ShutdownLlmWork;
///
/// let deleted = true;
/// let llm = if deleted { ShutdownLlmWork::Skip } else { ShutdownLlmWork::Run };
/// assert_eq!(llm, ShutdownLlmWork::Skip);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownLlmWork {
    /// Await the pending trace extraction, then store the session summary and digest.
    Run,
    /// Abort the pending trace extraction and store no summary or digest, for a conversation that
    /// is being deleted.
    Skip,
}

/// What a shutdown tears down besides the agent's own state.
#[derive(Debug, Clone, Copy)]
enum ShutdownScope {
    /// The agent owns the process: shared MCP connections and graph extraction stop too.
    Process,
    /// Other agents in this process keep using the MCP manager and the semantic memory.
    Session,
}

impl<C: Channel> Agent<C> {
    /// Call the LLM to generate a structured session summary with a configurable timeout.
    ///
    /// Falls back to plain-text chat if structured output fails or times out. Returns `None` on
    /// any failure, logging a warning — callers must treat `None` as "skip storage".
    ///
    /// Each LLM attempt is bounded by `shutdown_summary_timeout_secs`; in the worst case
    /// (structured call times out and plain-text fallback also times out) this adds up to
    /// `2 * shutdown_summary_timeout_secs` of shutdown latency.
    async fn call_llm_for_session_summary(
        &mut self,
        chat_messages: &[Message],
    ) -> Option<zeph_memory::StructuredSummary> {
        let provider = self
            .resolve_background_provider(&self.services.memory.compaction.shutdown_summary_provider)
            .unmetered()
            .with_own_usage_slot();
        let timeout_dur = std::time::Duration::from_secs(
            self.services
                .memory
                .compaction
                .shutdown_summary_timeout_secs,
        );
        let started = Instant::now();
        let response = tokio::time::timeout(
            timeout_dur,
            provider.chat_typed::<zeph_memory::StructuredSummary>(chat_messages),
        )
        .await;
        // Each attempt is billed on its own, before the fallback overwrites the usage.
        self.record_provider_call(&provider, UsageSource::ShutdownSummary, started)
            .await;
        match response {
            Ok(Ok(s)) => Some(s),
            Ok(Err(e)) => {
                tracing::warn!(
                    "shutdown summary: structured LLM call failed, falling back to plain: {e:#}"
                );
                self.plain_text_summary_fallback(&provider, chat_messages, timeout_dur)
                    .await
            }
            Err(_) => {
                tracing::warn!(
                    "shutdown summary: structured LLM call timed out after {}s, falling back to plain",
                    self.services
                        .memory
                        .compaction
                        .shutdown_summary_timeout_secs
                );
                self.plain_text_summary_fallback(&provider, chat_messages, timeout_dur)
                    .await
            }
        }
    }
    async fn plain_text_summary_fallback(
        &mut self,
        provider: &zeph_llm::any::AnyProvider,
        chat_messages: &[Message],
        timeout_dur: std::time::Duration,
    ) -> Option<zeph_memory::StructuredSummary> {
        let started = Instant::now();
        let response = tokio::time::timeout(timeout_dur, provider.chat(chat_messages)).await;
        self.record_provider_call(provider, UsageSource::ShutdownSummary, started)
            .await;
        match response {
            Ok(Ok(plain)) => Some(zeph_memory::StructuredSummary {
                summary: plain,
                key_facts: vec![],
                entities: vec![],
            }),
            Ok(Err(e)) => {
                tracing::warn!("shutdown summary: plain LLM fallback failed: {e:#}");
                None
            }
            Err(_) => {
                tracing::warn!("shutdown summary: plain LLM fallback timed out");
                None
            }
        }
    }
    /// Persist tombstone `ToolResult` messages for any assistant `ToolUse` parts that were written
    /// to the DB during this session but never paired with a `ToolResult` (e.g. because stdin
    /// closed while tool execution was in progress). Without this the next session startup strips
    /// those assistant messages and emits orphan warnings.
    pub(super) async fn flush_orphaned_tool_use_on_shutdown(&mut self) {
        use zeph_llm::provider::{MessagePart, Role};

        // Walk messages in reverse: if the last assistant message (ignoring any trailing
        // system messages) has ToolUse parts and is NOT immediately followed (adjacency-scoped,
        // see zeph_llm::tool_pairing — a global scan across every following message wrongly
        // cross-pairs an orphan against an unrelated call sharing its id under Ollama-style
        // call_{i} id reuse, issue #6770) by a user message whose ToolResult ids cover those
        // ToolUse ids, persist tombstones.
        let msgs = &self.msg.messages;
        // Find last assistant message index.
        let Some(asst_idx) = msgs.iter().rposition(|m| m.role == Role::Assistant) else {
            return;
        };
        let asst_msg = &msgs[asst_idx];
        if !asst_msg
            .parts
            .iter()
            .any(|p| matches!(p, MessagePart::ToolUse { .. }))
        {
            return;
        }

        let next_msg = zeph_llm::tool_pairing::next_non_system(msgs, asst_idx);
        let unpaired_ids = zeph_llm::tool_pairing::unmatched_tool_use_ids(asst_msg, next_msg);
        if unpaired_ids.is_empty() {
            return;
        }

        let unpaired: Vec<zeph_llm::provider::ToolUseRequest> = asst_msg
            .parts
            .iter()
            .filter_map(|p| {
                if let MessagePart::ToolUse { id, name, input } = p
                    && unpaired_ids.contains(id.as_str())
                {
                    Some(zeph_llm::provider::ToolUseRequest {
                        id: id.clone(),
                        name: name.clone().into(),
                        input: input.clone(),
                    })
                } else {
                    None
                }
            })
            .collect();

        tracing::info!(
            count = unpaired.len(),
            "shutdown: persisting tombstone ToolResults for unpaired in-flight tool calls"
        );
        // Splice immediately after the orphaned assistant message rather than appending at the
        // true end: a later turn may already have appended its own message past `asst_idx` by
        // the time shutdown runs (see #5646), and appending there would still leave the ToolUse
        // not immediately followed by its ToolResult.
        self.persist_cancelled_tool_results(&unpaired, Some(asst_idx + 1))
            .await;
    }
    /// Generate and store a lightweight session summary at shutdown when no hard compaction fired.
    ///
    /// Guards:
    /// - `self.runtime.config.bare` must be `false` (#5551 — bare mode never fires shutdown LLM calls)
    /// - `shutdown_summary` config must be enabled
    /// - `conversation_id` must be set (memory must be attached)
    /// - no existing session summary in the store (primary guard — resilient to failed Qdrant writes)
    /// - at least `shutdown_summary_min_messages` user-turn messages in history
    ///
    /// All errors are logged as warnings and swallowed — shutdown must never fail.
    pub(super) async fn maybe_store_shutdown_summary(&mut self) {
        if self.runtime.config.bare {
            return;
        }
        if !self.services.memory.compaction.shutdown_summary {
            return;
        }
        let Some(memory) = self.services.memory.persistence.memory.clone() else {
            return;
        };
        let Some(conversation_id) = self.services.memory.persistence.conversation_id else {
            return;
        };

        // Primary guard: check if a summary already exists (handles failed Qdrant writes too).
        match memory.has_session_summary(conversation_id).await {
            Ok(true) => {
                tracing::debug!("shutdown summary: session already has a summary, skipping");
                return;
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!("shutdown summary: failed to check existing summary: {e:#}");
                return;
            }
        }

        // Count user-turn messages only (skip system prompt at index 0).
        let user_count = self
            .msg
            .messages
            .iter()
            .skip(1)
            .filter(|m| m.role == Role::User)
            .count();
        let min_messages = self
            .services
            .memory
            .compaction
            .shutdown_summary_min_messages;
        if user_count < min_messages {
            tracing::debug!(
                user_count,
                min = min_messages,
                "shutdown summary: too few user messages, skipping"
            );
            return;
        }

        self.channel
            .send_status_best_effort("Saving session summary...")
            .await;

        // Collect last N messages (skip system prompt at index 0).
        let max = self
            .services
            .memory
            .compaction
            .shutdown_summary_max_messages;
        if max == 0 {
            tracing::debug!("shutdown summary: max_messages=0, skipping");
            return;
        }
        let non_system: Vec<_> = self.msg.messages.iter().skip(1).collect();
        let slice = if non_system.len() > max {
            &non_system[non_system.len() - max..]
        } else {
            &non_system[..]
        };

        let msgs_for_prompt: Vec<(zeph_memory::MessageId, String, String)> = slice
            .iter()
            .map(|m| {
                let role = match m.role {
                    Role::Assistant => "assistant".to_owned(),
                    Role::System => "system".to_owned(),
                    Role::User | _ => "user".to_owned(),
                };
                (zeph_memory::MessageId(0), role, m.content.clone())
            })
            .collect();

        let prompt = zeph_memory::build_summarization_prompt(&msgs_for_prompt);
        let chat_messages = vec![Message {
            role: Role::User,
            content: prompt,
            parts: vec![],
            metadata: MessageMetadata::default(),
        }];

        let Some(structured) = self.call_llm_for_session_summary(&chat_messages).await else {
            self.channel.clear_status_best_effort().await;
            return;
        };

        if let Err(e) = memory
            .store_shutdown_summary(conversation_id, &structured.summary, &structured.key_facts)
            .await
        {
            tracing::warn!("shutdown summary: storage failed: {e:#}");
        } else {
            tracing::info!(
                conversation_id = conversation_id.0,
                "shutdown summary stored"
            );
        }

        self.channel.clear_status_best_effort().await;
    }
    /// Gracefully shut down the agent and persist state.
    ///
    /// Performs the following cleanup:
    ///
    /// 1. **Message persistence** — Deferred database writes (hide/summary operations)
    ///    are flushed to memory or disk
    /// 2. **Provider state** — LLM router state (e.g., Thompson sampling counters) is saved
    ///    to the vault
    /// 3. **Sub-agents** — All active sub-agent tasks are terminated
    /// 4. **MCP servers** — All connected Model Context Protocol servers are shut down
    /// 5. **Metrics finalization** — Compaction metrics and session metrics are recorded
    /// 6. **Memory finalization** — Vector stores and semantic indices are flushed
    /// 7. **Skill state** — Self-learning engine saves evolved skill definitions
    ///
    /// Call this before dropping the agent to ensure no data loss.
    ///
    /// A `notify_waiters` on [`Agent::cancel_signal`] (Ctrl+C) received while this runs skips the
    /// remaining LLM work (trace extraction, session summary and digest). State that needs no LLM
    /// call is persisted either way.
    pub async fn shutdown(&mut self) {
        self.shutdown_scoped(ShutdownScope::Process, ShutdownLlmWork::Run)
            .await;
    }

    /// [`Self::shutdown`] for one agent of a multi-session server: persists the same state but
    /// leaves the MCP manager and graph extraction, which other sessions share, running.
    ///
    /// `llm` says whether the conversation is worth further LLM calls; see [`ShutdownLlmWork`].
    pub async fn shutdown_session(&mut self, llm: ShutdownLlmWork) {
        self.shutdown_scoped(ShutdownScope::Session, llm).await;
    }

    /// Drop a cancel permit left by an earlier `notify_one`, so that it cannot cancel work nobody
    /// asked to cancel (#7432). Only for self-started work and the shutdown: a user turn whose
    /// cancel bridge is not registered yet relies on the stored permit.
    pub(super) fn drop_stale_cancel_permit(&self) {
        let _ = self
            .runtime
            .lifecycle
            .cancel_signal
            .notified()
            .now_or_never();
    }

    #[tracing::instrument(name = "core.agent.shutdown", skip_all, level = "debug")]
    #[expect(
        clippy::too_many_lines,
        reason = "shutdown keeps ordered steps together because they share state and control flow"
    )]
    async fn shutdown_scoped(&mut self, scope: ShutdownScope, llm: ShutdownLlmWork) {
        let cancel_signal = Arc::clone(&self.runtime.lifecycle.cancel_signal);
        self.drop_stale_cancel_permit();
        // Created before the first status reaches the screen, so no later Ctrl+C is lost.
        let interrupted = cancel_signal.notified();

        self.channel
            .send_status_best_effort("Shutting down...")
            .await;

        // CRIT-1: persist Thompson state accumulated during this session.
        self.provider.save_router_state().await;

        // Persist AdaptOrch Beta-arm table alongside Thompson state.
        if let Some(ref advisor) = self.services.orchestration.topology_advisor
            && let Err(e) = advisor.save().await
        {
            tracing::warn!(error = %e, "adaptorch: failed to persist state");
        }

        if let Some(ref mut mgr) = self.services.orchestration.subagent_manager {
            mgr.shutdown_all();
        }

        if matches!(scope, ShutdownScope::Process)
            && let Some(ref manager) = self.services.mcp.manager
        {
            manager.shutdown_all_shared().await;
        }

        // Anchor the session log (issue #6449): best-effort, logged rather than propagated — a
        // failed anchor put only degrades this session to #6453-level chain-only protection,
        // never data loss. Runs on every channel (CLI, TUI, Telegram, ACP, serve), since
        // `shutdown` is the one call every channel already makes before dropping the agent.
        if let Some(ref sink) = self.services.session.session_sink
            && let Err(e) = sink.finalize().await
        {
            tracing::warn!(error = %e, "session anchor finalize failed");
        }

        // Calls queued by compaction and background tasks are charged before metrics are read.
        self.drain_call_usage().await;

        // Finalize compaction trajectory: push the last open segment into the Vec.
        // This segment would otherwise only be pushed when the next hard compaction fires,
        // which never happens at session end.
        if let Some(turns) = self.context_manager.turns_since_last_hard_compaction() {
            self.update_metrics(|m| {
                m.compaction_turns_after_hard.push(turns);
            });
            self.context_manager
                .set_turns_since_last_hard_compaction(None);
        }

        if let Some(ref tx) = self.runtime.metrics.metrics_tx {
            let m = tx.borrow();
            if m.filter_applications > 0 {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "pct uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
                )]
                let pct = if m.filter_raw_tokens > 0 {
                    m.filter_saved_tokens as f64 / m.filter_raw_tokens as f64 * 100.0
                } else {
                    0.0
                };
                tracing::info!(
                    raw_tokens = m.filter_raw_tokens,
                    saved_tokens = m.filter_saved_tokens,
                    applications = m.filter_applications,
                    "tool output filtering saved ~{} tokens ({pct:.0}%)",
                    m.filter_saved_tokens,
                );
            }
            if m.compaction_hard_count > 0 {
                tracing::info!(
                    hard_compactions = m.compaction_hard_count,
                    turns_after_hard = ?m.compaction_turns_after_hard,
                    "hard compaction trajectory"
                );
            }
        }

        // Flush tombstone ToolResults for any assistant ToolUse that was persisted but never
        // paired with a ToolResult (e.g. stdin EOF mid-execution). Without this the next session
        // startup strips the orphaned ToolUse and emits warnings.
        self.flush_orphaned_tool_use_on_shutdown().await;

        // Signal the experiment CancellationToken first so the task can clean up gracefully,
        // then abort the handle to guarantee it does not outlive the agent regardless.
        if let Some(ref token) = self.services.experiments.cancel {
            token.cancel();
        }
        if let Some(h) = self.services.experiments.handle.take() {
            h.abort();
        }

        // Signal cooperative cancellation to the graph-extraction background task before the
        // hard abort below. This lets the task exit at a clean checkpoint (e.g. after the
        // community-refresh select arm fires) rather than being cut mid-write.
        if matches!(scope, ShutdownScope::Process)
            && let Some(memory) = self.services.memory.persistence.memory.as_ref()
        {
            memory.cancel_graph_extraction();
        }

        // Forcibly abort in-flight Enrichment and Telemetry tasks tracked by the supervisor.
        self.runtime.lifecycle.supervisor.abort_all();

        // Abort background task handles not tracked by BackgroundSupervisor.
        // Per the Await Discipline rule, fire-and-forget handles must be aborted on shutdown.
        if let Some(h) = self.services.compression.pending_task_goal.take() {
            h.abort();
        }
        if let Some(h) = self.services.compression.pending_sidequest_result.take() {
            h.abort();
        }
        if let Some(h) = self.services.compression.pending_subgoal.take() {
            h.abort();
        }
        self.flush_durable_writer().await;

        // Abort learning tasks (JoinSet detached at turn boundaries but not on shutdown).
        self.services.learning_engine.learning_tasks.abort_all();

        // Abort the heuristic promotion loop (periodic task; abort is safe because
        // promotion_already_evaluated ensures idempotent retry on next startup).
        if let Some(h) = self
            .services
            .learning_engine
            .heuristic_promotion_handle
            .take()
        {
            h.abort();
        }

        // Drain pending shadow sentinel DB writes before final teardown.
        if let Some(ref sentinel) = self.services.security.shadow_sentinel {
            sentinel.drain_pending().await;
        }

        let trace_extraction = self.services.learning_engine.trace_extraction_handle.take();
        let trace_abort = trace_extraction.as_ref().map(BlockingHandle::abort_handle);
        match llm {
            ShutdownLlmWork::Run => tokio::select! {
                biased;
                () = interrupted => {
                    tracing::info!("shutdown interrupted, skipping the remaining LLM work");
                    if let Some(abort) = trace_abort {
                        abort.abort();
                    }
                    self.channel.clear_status_best_effort().await;
                }
                () = self.finish_shutdown_llm_work(trace_extraction) => {}
            },
            ShutdownLlmWork::Skip => {
                if let Some(abort) = trace_abort {
                    abort.abort();
                }
            }
        }
        self.drain_call_usage().await;
        self.flush_audit_log().await;

        tracing::info!("agent shutdown complete");
    }

    /// The LLM-bound tail of shutdown: the pending trace extraction, then the session summary and
    /// digest. [`Self::shutdown`] drops it at any await point when the user interrupts.
    async fn finish_shutdown_llm_work(&mut self, trace_extraction: Option<BlockingHandle<()>>) {
        // Await the AutoSkill trace extraction task so it is not silently dropped.
        // Bounded to avoid hanging shutdown when the LLM call inside the task stalls.
        if let Some(h) = trace_extraction {
            let deadline = std::time::Duration::from_mins(2);
            match tokio::time::timeout(deadline, h.join()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("trace_extraction: task error at shutdown: {e}"),
                Err(_) => tracing::warn!(
                    "trace_extraction: timed out at shutdown ({}s), aborting",
                    deadline.as_secs()
                ),
            }
        }

        // Allow cancelled tasks to release their HTTP connections before the summary LLM call.
        // abort_all() posts cancellation signals but does not drain tasks; aborted futures only
        // observe cancellation at their next .await point. Without yielding here the summary
        // call races in-flight enrichment HTTP connections for the same API rate-limit budget.
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }

        self.maybe_store_shutdown_summary().await;
        self.maybe_store_session_digest().await;
    }

    /// Write the audit entries still queued, such as those of calls cancelled by the shutdown.
    async fn flush_audit_log(&self) {
        if let Some(ref logger) = self.tool_orchestrator.audit_logger
            && tokio::time::timeout(std::time::Duration::from_secs(2), logger.flush())
                .await
                .is_err()
        {
            tracing::warn!("audit log flush timed out on shutdown");
        }
    }

    /// Flush buffered durable journal entries, finalize the P1 agent-turn execution, then abort
    /// the writer tasks, for both the P2 (orchestration) and P1 (agent-turn, #5452) durable
    /// adapters.
    ///
    /// `flush()` has a built-in ack timeout; the outer 2 s cap ensures shutdown never
    /// hangs beyond that. Errors are logged as warnings — shutdown must not fail.
    async fn flush_durable_writer(&mut self) {
        let flush_deadline = std::time::Duration::from_secs(2);
        if let Some(ref writer) = self.services.orchestration.durable_writer {
            match tokio::time::timeout(flush_deadline, writer.flush()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "durable writer: flush on shutdown failed");
                }
                Err(_) => tracing::warn!("durable writer: flush timed out on shutdown"),
            }
        }
        if let Some(h) = self.services.orchestration.durable_writer_task.take() {
            h.abort();
        }
        if let Some(ref writer) = self.services.session.durable_writer {
            match tokio::time::timeout(flush_deadline, writer.flush()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "durable agent_turns writer: flush on shutdown failed");
                }
                Err(_) => tracing::warn!("durable agent_turns writer: flush timed out on shutdown"),
            }
        }
        // Finalize the P1 execution as Completed now that its last turn's steps are flushed. The
        // execution spans the whole conversation (keyed on ConversationId, #5452), not a single
        // turn, so this is not "the conversation is over" — it just makes the row eligible for
        // the TTL prune sweep if the conversation is never resumed. A later resume of the *same*
        // conversation reopens this row and automatically un-finalizes it back to `running`
        // (`LocalBackend::open_execution`, #6251), so nothing is lost if the user comes back.
        // Bounded by the same 2 s deadline as the flush calls above, so this doc comment's "never
        // hangs beyond that" claim stays accurate.
        if let Some(ref ctx) = self.services.session.durable_ctx {
            match tokio::time::timeout(
                flush_deadline,
                ctx.finalize(zeph_durable::ExecutionStatus::Completed),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!(
                        error = %e,
                        "durable agent_turns: failed to finalize execution on shutdown"
                    );
                }
                Err(_) => tracing::warn!("durable agent_turns: finalize timed out on shutdown"),
            }
        }
        if let Some(h) = self.services.session.durable_writer_task.take() {
            h.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ShutdownLlmWork;
    use crate::agent::agent_tests::*;

    /// An agent whose model answers after the cancel bridge of the turn has been polled, with a
    /// cancel permit stored as `session/cancel` leaves it.
    fn agent_with_stored_cancel_permit(channel: MockChannel) -> crate::agent::Agent<MockChannel> {
        let mock = zeph_llm::mock::MockProvider::with_responses(vec!["turn answer".to_owned()])
            .with_delay(200);
        let agent = crate::agent::Agent::new(
            zeph_llm::any::AnyProvider::Mock(mock),
            channel,
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.runtime.lifecycle.cancel_signal.notify_one();
        agent
    }

    /// Callers pause the clock, so the bound expires only once the runtime is idle, not under
    /// host load (#7447).
    async fn run_until_idle(agent: &mut crate::agent::Agent<MockChannel>) -> Vec<String> {
        let sent = std::sync::Arc::clone(&agent.channel.sent);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), agent.run()).await;
        sent.lock().unwrap().clone()
    }

    fn answered(sent: &[String]) -> bool {
        sent.iter().any(|m| m.contains("turn answer"))
    }

    /// #7432: the permit of an earlier cancel must not cancel a scheduled task.
    #[tokio::test(start_paused = true)]
    async fn scheduled_turn_runs_despite_a_leftover_cancel_permit() {
        let mut agent =
            agent_with_stored_cancel_permit(MockChannel::new(vec![]).blocking_when_empty());
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        agent.runtime.lifecycle.custom_task_rx = Some(rx);
        tx.send("scheduled prompt".to_owned()).await.unwrap();

        let sent = run_until_idle(&mut agent).await;

        assert!(answered(&sent), "{sent:?}");
    }

    /// #7432: the same for a `/loop` tick.
    #[tokio::test(start_paused = true)]
    async fn loop_turn_runs_despite_a_leftover_cancel_permit() {
        let mut agent =
            agent_with_stored_cancel_permit(MockChannel::new(vec![]).blocking_when_empty());
        agent.runtime.lifecycle.user_loop = Some(crate::agent::state::LoopState {
            prompt: "loop prompt".to_owned(),
            iteration: 0,
            interval: tokio::time::interval(std::time::Duration::from_hours(1)),
            cancel_tx: tokio_util::sync::CancellationToken::new(),
        });

        let sent = run_until_idle(&mut agent).await;

        assert!(answered(&sent), "{sent:?}");
    }

    /// #7432: the same for an autonomous goal turn.
    #[tokio::test(start_paused = true)]
    async fn autonomous_turn_runs_despite_a_leftover_cancel_permit() {
        let mut agent =
            agent_with_stored_cancel_permit(MockChannel::new(vec![]).blocking_when_empty());
        agent
            .services
            .autonomous
            .start_session(zeph_common::GoalId::new_v4(), "goal", 1);

        let sent = run_until_idle(&mut agent).await;

        assert!(answered(&sent), "{sent:?}");
    }

    /// A cancel that arrives before the turn of a user message registered its waiter still counts.
    #[tokio::test(start_paused = true)]
    async fn stored_cancel_permit_still_cancels_a_user_turn() {
        let mut agent = agent_with_stored_cancel_permit(
            MockChannel::new(vec!["hello".to_owned()]).blocking_when_empty(),
        );

        let sent = run_until_idle(&mut agent).await;

        assert!(!answered(&sent), "{sent:?}");
    }

    /// The drop must not swallow a cancel that targets the self-started turn itself.
    #[tokio::test]
    async fn cancel_during_a_scheduled_turn_still_cancels_it() {
        let (mock, started) =
            zeph_llm::mock::MockProvider::with_responses(vec!["turn answer".to_owned()])
                .with_delay(60_000)
                .with_concurrency_tracking();
        let mut agent = crate::agent::Agent::new(
            zeph_llm::any::AnyProvider::Mock(mock),
            MockChannel::new(vec![]).blocking_when_empty(),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        agent.runtime.lifecycle.custom_task_rx = Some(rx);
        tx.send("scheduled prompt".to_owned()).await.unwrap();
        let signal = std::sync::Arc::clone(&agent.runtime.lifecycle.cancel_signal);
        let sent = std::sync::Arc::clone(&agent.channel.sent);

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                _ = agent.run() => panic!("the loop must stay idle"),
                () = async {
                    while started.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    signal.notify_waiters();
                    signal.notify_one();
                    while !sent.lock().unwrap().iter().any(|m| m.contains("[Cancelled]")) {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                } => {}
            }
        })
        .await
        .expect("the scheduled turn must be cancelled");
    }

    fn agent_with_conversation() -> crate::agent::Agent<MockChannel> {
        let provider = mock_provider(vec!["ok".into()]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = crate::agent::Agent::new(provider, channel, registry, None, 5, executor);
        agent.services.memory.persistence.conversation_id = Some(zeph_memory::ConversationId(1));
        agent
    }

    /// #7336: closing one session of a multi-session server must not stop the MCP manager the
    /// other sessions use.
    #[tokio::test]
    async fn session_shutdown_keeps_the_shared_mcp_manager_running() {
        let manager = std::sync::Arc::new(zeph_mcp::McpManager::new(
            vec![],
            vec![],
            zeph_mcp::PolicyEnforcer::new(vec![]),
        ));
        let entry = zeph_mcp::ServerEntry {
            id: "late".into(),
            transport: zeph_mcp::McpTransport::Stdio {
                command: "nonexistent-mcp-binary".into(),
                args: Vec::new(),
                env: std::collections::HashMap::new(),
            },
            timeout: std::time::Duration::from_secs(5),
            trust_level: zeph_mcp::McpTrustLevel::Untrusted,
            tool_allowlist: None,
            allow_untrusted_without_allowlist: false,
            expected_tools: Vec::new(),
            roots: Vec::new(),
            tool_metadata: std::collections::HashMap::new(),
            elicitation_enabled: false,
            elicitation_timeout_secs: 120,
            env_isolation: false,
            media_passthrough: false,
        };
        let shutting_down = |result: &Result<_, zeph_mcp::McpError>| {
            matches!(result, Err(zeph_mcp::McpError::ManagerShuttingDown { .. }))
        };

        let mut agent = agent_with_conversation();
        agent.services.mcp.manager = Some(std::sync::Arc::clone(&manager));
        agent.shutdown_session(ShutdownLlmWork::Run).await;
        assert!(!shutting_down(&manager.add_server(&entry).await));

        agent.shutdown().await;
        assert!(shutting_down(&manager.add_server(&entry).await));
    }

    #[tokio::test]
    async fn flush_durable_writer_finalizes_the_p1_execution_as_completed() {
        // #6251: graceful shutdown must finalize the P1 agent-turn execution as `Completed`,
        // otherwise it stays `running` forever and the retention sweep can never reclaim it.
        // `:memory:` can't be re-opened from a second connection to verify this, so this test uses
        // a real file-backed sqlite db (same pattern as
        // `durable_bootstrap::tests::conversation_switch_finalizes_the_old_execution_as_completed`).
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();

        let mut agent = agent_with_conversation();
        agent.services.session.durable_agent_turns_config = Some(zeph_config::DurableConfig {
            enabled: true,
            agent_turns: true,
            ..zeph_config::DurableConfig::default()
        });
        agent.services.session.durable_agent_turns_db_url = Some(db_url.clone());

        agent.ensure_session_durable_ctx().await;
        let exec_id = agent
            .services
            .session
            .durable_ctx
            .as_ref()
            .expect("durable_ctx should be populated")
            .execution_id();

        agent.flush_durable_writer().await;

        let backend = zeph_durable::LocalBackend::open(&db_url, 1_048_576)
            .await
            .unwrap();
        let summaries = backend.list_executions(None, None, 10).await.unwrap();
        let row = summaries
            .iter()
            .find(|s| s.execution_id == exec_id)
            .expect("the execution's row must still exist");
        assert_eq!(
            row.status,
            zeph_durable::ExecutionStatus::Completed,
            "the P1 execution must finalize as Completed on graceful shutdown"
        );
    }

    #[tokio::test]
    async fn flush_durable_writer_finalize_is_bounded_by_the_2s_timeout() {
        // #6251 critic M1: the shutdown finalize call must not hang indefinitely (or for the full
        // 5s sqlite `busy_timeout`, zeph-db/src/pool.rs) when it can't immediately acquire the
        // write lock. Holds a write transaction open on a second connection to the same
        // file-backed db (BEGIN IMMEDIATE takes the write lock upfront, per
        // `zeph_db::begin_write`'s doc comment) so `ctx.finalize`'s own `begin_write` blocks, then
        // asserts `flush_durable_writer` still returns well within the 2s bound rather than
        // waiting out the 5s busy_timeout or hanging forever.
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();

        let mut agent = agent_with_conversation();
        agent.services.session.durable_agent_turns_config = Some(zeph_config::DurableConfig {
            enabled: true,
            agent_turns: true,
            ..zeph_config::DurableConfig::default()
        });
        agent.services.session.durable_agent_turns_db_url = Some(db_url.clone());

        agent.ensure_session_durable_ctx().await;
        let exec_id = agent
            .services
            .session
            .durable_ctx
            .as_ref()
            .expect("durable_ctx should be populated")
            .execution_id();

        // A second, independent connection to the same file holds the write lock throughout the
        // finalize attempt below, without ever committing or rolling back until after the timing
        // assertion.
        let lock_holder = zeph_durable::LocalBackend::open(&db_url, 1_048_576)
            .await
            .unwrap();
        let blocking_tx = zeph_db::begin_write(lock_holder.pool()).await.unwrap();

        let start = std::time::Instant::now();
        agent.flush_durable_writer().await;
        let elapsed = start.elapsed();

        drop(blocking_tx); // release the write lock

        assert!(
            elapsed < std::time::Duration::from_secs(4),
            "flush_durable_writer must return well within its 2s finalize timeout \
             (plus the writer.flush() call's own bound), not the 5s sqlite busy_timeout; took \
             {elapsed:?}"
        );

        let backend = zeph_durable::LocalBackend::open(&db_url, 1_048_576)
            .await
            .unwrap();
        let summaries = backend.list_executions(None, None, 10).await.unwrap();
        let row = summaries
            .iter()
            .find(|s| s.execution_id == exec_id)
            .expect("the execution's row must still exist");
        assert_eq!(
            row.status,
            zeph_durable::ExecutionStatus::Running,
            "finalize must not have committed while the write lock was held elsewhere"
        );

        // Sanity check: with the lock released, a direct finalize succeeds normally — proving the
        // earlier non-completion was purely lock contention, not a latent bug. (Not calling
        // `flush_durable_writer` again: its first call already aborted `durable_writer_task`, so a
        // second `writer.flush()` would just time out waiting for a reply from a dead task.)
        agent
            .services
            .session
            .durable_ctx
            .as_ref()
            .unwrap()
            .finalize(zeph_durable::ExecutionStatus::Completed)
            .await
            .unwrap();
        let summaries = backend.list_executions(None, None, 10).await.unwrap();
        let row = summaries
            .iter()
            .find(|s| s.execution_id == exec_id)
            .expect("the execution's row must still exist");
        assert_eq!(
            row.status,
            zeph_durable::ExecutionStatus::Completed,
            "finalize succeeds once the write lock is free"
        );
    }
}
