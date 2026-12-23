// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use tokio_util::sync::CancellationToken;
use zeph_llm::CallUsage;
use zeph_llm::provider::LlmProvider;

use super::Agent;
use super::error;
use super::scheduler_loop::SchedulerLoopEnd;
use super::subagent_commands::scrub_subagent_text;

/// How many stored plans `/plan list` and `/plan status` look at.
const STORED_PLANS_SHOWN: u32 = 10;

pub(super) fn format_plan_summary(graph: &zeph_orchestration::TaskGraph) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "Plan: \"{}\"", graph.goal);
    let _ = writeln!(out, "Tasks: {}", graph.tasks.len());
    let _ = writeln!(out);
    for (i, task) in graph.tasks.iter().enumerate() {
        let deps = if task.depends_on.is_empty() {
            String::new()
        } else {
            let ids: Vec<String> = task.depends_on.iter().map(ToString::to_string).collect();
            format!(" (after: {})", ids.join(", "))
        };
        let agent = task.agent_hint.as_deref().unwrap_or("-");
        let _ = writeln!(out, "  {}. [{}] {}{}", i + 1, agent, task.title, deps);
    }
    out
}

/// Render the `/plan status` message for an active graph: a status-specific summary line,
/// plus (issue #6390) any Command-handoff `goto` rejections recorded on
/// `TaskNode::handoff_rejected` (spec-080) — previously persisted and logged but not
/// surfaced on any CLI/TUI display, leaving an operator to log-dive or query graph state
/// manually to notice a dropped routing intent. The task itself stays `Completed` with its
/// real output preserved; this section only surfaces that the *extra* routing never fired.
pub(super) fn format_plan_status(graph: &zeph_orchestration::TaskGraph) -> String {
    use zeph_orchestration::GraphStatus;

    let base = match graph.status {
        GraphStatus::Created => {
            "A plan is awaiting confirmation. Type `/plan confirm` to execute or `/plan cancel` to abort."
        }
        GraphStatus::Running => "Plan is currently running.",
        GraphStatus::Paused => {
            "Plan is paused. Use `/plan resume` to continue or `/plan cancel` to abort."
        }
        GraphStatus::Failed => {
            "Plan failed. Use `/plan retry` to retry or `/plan cancel` to discard."
        }
        GraphStatus::Completed => "Plan completed successfully.",
        GraphStatus::Canceled => "Plan was canceled.",
        _ => "Plan is in an unknown state.",
    };
    with_rejected_handoffs(base.to_owned(), graph)
}

/// Whether a stored graph with this status can be continued with `/plan resume`.
fn is_resumable(status: &str) -> bool {
    use zeph_orchestration::GraphStatus;

    [GraphStatus::Paused, GraphStatus::Running]
        .iter()
        .any(|s| s.to_string() == status)
}

/// Append the Command-handoff rejections of `graph` to a status message.
fn with_rejected_handoffs(base: String, graph: &zeph_orchestration::TaskGraph) -> String {
    let rejected: Vec<String> = graph
        .tasks
        .iter()
        .filter_map(|t| {
            t.handoff_rejected
                .as_deref()
                .map(|reason| format!("  - Task {} \"{}\": {reason}", t.id, t.title))
        })
        .collect();
    if rejected.is_empty() {
        base
    } else {
        format!(
            "{base}\n\nRejected Command handoff(s):\n{}",
            rejected.join("\n")
        )
    }
}

/// Turn a graph whose run the daily limit stopped into a paused one that continues where it
/// stopped. `interrupted` names the tasks that were ready or running at the stop.
pub(super) fn pause_budget_stopped_graph(
    graph: &mut zeph_orchestration::TaskGraph,
    interrupted: &[zeph_orchestration::TaskId],
) {
    use zeph_orchestration::{GraphStatus, TaskStatus};

    graph.status = GraphStatus::Paused;
    graph.finished_at = None;
    for task in &mut graph.tasks {
        if task.status == TaskStatus::Canceled {
            // A task that was runnable stays `Ready`: a `Pending` `route_to` target is parked
            // again on resume and then skipped.
            task.status = if interrupted.contains(&task.id) {
                TaskStatus::Ready
            } else {
                TaskStatus::Pending
            };
            task.assigned_agent = None;
        }
    }
}

pub(super) fn collect_and_truncate_task_outputs(
    graph: &zeph_orchestration::TaskGraph,
    max_tokens: u32,
) -> String {
    use zeph_orchestration::TaskStatus;

    let char_budget = max_tokens as usize * 4;
    let mut raw = String::new();
    for task in &graph.tasks {
        if task.status == TaskStatus::Completed
            && let Some(ref result) = task.result
        {
            if !raw.is_empty() {
                raw.push('\n');
            }
            raw.push_str(&result.output);
        }
    }
    if raw.len() > char_budget {
        tracing::warn!(
            original_len = raw.len(),
            truncated_to = char_budget,
            "whole-plan verify: output truncated to verify_max_tokens * 4 chars"
        );
        raw.chars().take(char_budget).collect()
    } else {
        raw
    }
}

impl<C: crate::channel::Channel> Agent<C> {
    pub(super) fn config_for_orchestration(&self) -> &crate::config::OrchestrationConfig {
        &self.services.orchestration.orchestration_config
    }

    pub(super) async fn init_plan_cache_if_needed(&mut self) {
        let plan_cache_config = self
            .services
            .orchestration
            .orchestration_config
            .plan_cache
            .clone();
        if !plan_cache_config.enabled || self.services.orchestration.plan_cache.is_some() {
            return;
        }
        if let Some(ref memory) = self.services.memory.persistence.memory {
            let pool = memory.sqlite().pool().clone();
            let embed_model = self.services.skill.embedding_model.clone();
            match zeph_orchestration::PlanCache::new(pool, plan_cache_config, &embed_model).await {
                Ok(cache) => self.services.orchestration.plan_cache = Some(cache),
                Err(e) => {
                    tracing::warn!(error = %e, "plan cache: init failed, proceeding without cache");
                }
            }
        } else {
            tracing::warn!("plan cache: memory not configured, proceeding without cache");
        }
    }

    pub(super) async fn goal_embedding_for_cache(&mut self, goal: &str) -> Option<Vec<f32>> {
        use zeph_orchestration::normalize_goal;

        self.services.orchestration.plan_cache.as_ref()?;
        let normalized = normalize_goal(goal);
        // Clone provider before .await so &self is not held across the await boundary.
        let provider = self.embedding_provider.clone();
        match provider.embed(&normalized).await {
            Ok(emb) => Some(emb),
            Err(zeph_llm::LlmError::EmbedUnsupported { .. }) => {
                tracing::debug!(
                    "plan cache: provider does not support embeddings, skipping cache lookup"
                );
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "plan cache: goal embedding failed, skipping cache");
                None
            }
        }
    }

    pub(super) async fn validate_pending_graph(
        &mut self,
        graph: zeph_orchestration::TaskGraph,
    ) -> Result<zeph_orchestration::TaskGraph, ()> {
        use zeph_orchestration::GraphStatus;

        if self.services.orchestration.subagent_manager.is_none() {
            let _ = self
                .channel
                .send(
                    "No sub-agents configured. Add sub-agent definitions to config \
                     to enable plan execution.",
                )
                .await;
            self.services.orchestration.pending_graph = Some(graph);
            return Err(());
        }

        if graph.tasks.is_empty() {
            let _ = self.channel.send("Plan has no tasks.").await;
            self.services.orchestration.pending_graph = Some(graph);
            return Err(());
        }

        if matches!(graph.status, GraphStatus::Completed | GraphStatus::Canceled) {
            let _ = self
                .channel
                .send(&format!(
                    "Cannot re-execute a {} plan. Use `/plan <goal>` to create a new one.",
                    graph.status
                ))
                .await;
            self.services.orchestration.pending_graph = Some(graph);
            return Err(());
        }

        Ok(graph)
    }

    fn build_admission_gate(&self) -> Option<zeph_orchestration::AdmissionGate> {
        let pairs: Vec<(String, usize)> = self
            .runtime
            .providers
            .provider_pool
            .iter()
            .filter_map(|e| e.max_concurrent.map(|c| (e.effective_name(), c as usize)))
            .collect();
        if pairs.is_empty() {
            None
        } else {
            Some(zeph_orchestration::AdmissionGate::new(&pairs))
        }
    }

    pub(super) fn build_dag_scheduler(
        &mut self,
        graph: zeph_orchestration::TaskGraph,
        durable_budget: Option<zeph_orchestration::durable::ReplanBudgetSnapshot>,
    ) -> Result<(zeph_orchestration::DagScheduler, usize), error::AgentError> {
        use zeph_orchestration::{DagScheduler, GraphStatus, RuleBasedRouter};

        let available_agents = self
            .services
            .orchestration
            .subagent_manager
            .as_ref()
            .map_or_default(|m| m.definitions().to_vec());

        let max_concurrent = self.services.orchestration.subagent_config.max_concurrent;
        let max_parallel = self
            .services
            .orchestration
            .orchestration_config
            .max_parallel as usize;
        if max_concurrent < max_parallel + 1 {
            tracing::warn!(
                max_concurrent,
                max_parallel,
                "max_concurrent < max_parallel + 1: orchestration tasks may be starved by \
                 planning-phase sub-agents; recommend setting max_concurrent >= {}",
                max_parallel + 1
            );
        }

        let reserved = max_parallel.min(max_concurrent.saturating_sub(1));
        if let Some(mgr) = self.services.orchestration.subagent_manager.as_mut() {
            mgr.reserve_slots(reserved);
        }

        let admission_gate = self.build_admission_gate();

        let sanitizer_arc: std::sync::Arc<dyn zeph_common::OutputSanitizer> =
            std::sync::Arc::new(self.services.security.sanitizer.clone());

        let scheduler = if graph.status == GraphStatus::Created {
            DagScheduler::new(
                graph,
                &self.services.orchestration.orchestration_config,
                Box::new(RuleBasedRouter),
                available_agents,
                admission_gate,
            )
        } else if let Some(snap) = durable_budget {
            DagScheduler::resume_from_durable(
                graph,
                &self.services.orchestration.orchestration_config,
                Box::new(RuleBasedRouter),
                available_agents,
                admission_gate,
                snap,
            )
        } else {
            DagScheduler::resume_from(
                graph,
                &self.services.orchestration.orchestration_config,
                Box::new(RuleBasedRouter),
                available_agents,
                admission_gate,
            )
        }
        .map(|s| s.with_sanitizer(sanitizer_arc))
        .map_err(|e| {
            if let Some(mgr) = self.services.orchestration.subagent_manager.as_mut() {
                mgr.release_reservation(reserved);
            }
            error::OrchestrationFailure::SchedulerInit(e.to_string())
        })?;

        let provider_names: Vec<&str> = self
            .runtime
            .providers
            .provider_pool
            .iter()
            .filter_map(|e| e.name.as_deref())
            .collect();
        scheduler
            .validate_verify_config(&provider_names)
            .map_err(|e| {
                if let Some(mgr) = self.services.orchestration.subagent_manager.as_mut() {
                    mgr.release_reservation(reserved);
                }
                error::OrchestrationFailure::VerifyConfig(e.to_string())
            })?;

        // M1: warn-only validation for orchestrator_provider (typos silently fall back at runtime).
        let op = self
            .services
            .orchestration
            .orchestration_config
            .orchestrator_provider
            .as_str();
        if !op.is_empty() && !provider_names.contains(&op) {
            tracing::warn!(
                provider = op,
                "orchestration.orchestrator_provider not found in [[llm.providers]]; \
                 will fall back to primary provider"
            );
        }

        Ok((scheduler, reserved))
    }

    /// Ensure the durable backend for P2 budget snapshots is open, initialising it lazily on
    /// the first call.  Returns `(Arc<DurableBackendEnum>, JournalWriterHandle)` or `None` when
    /// durable is disabled / not configured.
    async fn ensure_durable_backend(
        &mut self,
    ) -> Option<(
        std::sync::Arc<zeph_durable::DurableBackendEnum>,
        zeph_durable::JournalWriterHandle,
    )> {
        if self.services.orchestration.durable_backend.is_none() {
            let cfg = self.services.orchestration.durable_config.clone()?;
            if !cfg.enabled || !cfg.orchestration {
                return None;
            }
            let db_url = self.services.orchestration.durable_db_url.clone()?;
            let key_material = crate::agent::DurableKeyMaterial {
                cipher: self.services.orchestration.durable_cipher.clone(),
                hmac_key: self.services.orchestration.durable_hmac_key,
                hwm_key: self.services.orchestration.durable_hwm_key,
                previous_hmac_key: self.services.orchestration.durable_previous_hmac_key,
                previous_hwm_key: self.services.orchestration.durable_previous_hwm_key,
                integrity_sealed: self.services.orchestration.durable_integrity_sealed,
                integrity_grandfather: self
                    .services
                    .orchestration
                    .durable_integrity_grandfather
                    .clone(),
            };
            let (backend, handle, task_handle) =
                crate::agent::durable_bootstrap::open_durable_backend(
                    &self.runtime.lifecycle.task_supervisor,
                    "agent.durable.journal_writer",
                    &cfg,
                    &db_url,
                    key_material,
                )
                .await?;
            self.services.orchestration.durable_backend = Some(backend);
            self.services.orchestration.durable_writer = Some(handle);
            self.services.orchestration.durable_writer_task = Some(task_handle);
        }
        let backend = self.services.orchestration.durable_backend.clone()?;
        let writer = self.services.orchestration.durable_writer.clone()?;
        Some((backend, writer))
    }

    /// Attempt to restore the durable replan budget for a graph that is being resumed.
    ///
    /// Returns `Some(snapshot)` when durable is enabled, the graph is being resumed (not
    /// Created), and a snapshot was found in the journal. Returns `None` in all other cases
    /// so the caller falls back to zeroing counters — identical to pre-durable behaviour.
    async fn try_restore_durable_budget(
        &mut self,
        graph: &zeph_orchestration::TaskGraph,
    ) -> Option<zeph_orchestration::durable::ReplanBudgetSnapshot> {
        use zeph_orchestration::GraphStatus;

        if graph.status == GraphStatus::Created {
            return None;
        }
        if !durable_orchestration_enabled(self.services.orchestration.durable_config.as_ref()) {
            return None;
        }
        let (backend, _writer) = self.ensure_durable_backend().await?;
        let generation = graph.durable_save_generation;
        match zeph_orchestration::durable::restore_budget(&graph.id, generation, backend).await {
            Ok(snap) => snap,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    graph_id = %graph.id,
                    "P2 durable: restore_budget failed; falling back to zero counters"
                );
                None
            }
        }
    }

    /// Capture the current replan budget snapshot if durable is enabled; returns `None`
    /// when off or not configured.
    fn take_durable_budget_snapshot(
        &self,
        scheduler: &zeph_orchestration::DagScheduler,
    ) -> Option<zeph_orchestration::durable::ReplanBudgetSnapshot> {
        if !durable_orchestration_enabled(self.services.orchestration.durable_config.as_ref()) {
            return None;
        }
        Some(scheduler.budget_snapshot())
    }

    /// Journal the replan budget snapshot for a DAG that is pausing.
    /// Returns the next generation value when the journal write succeeds, so the caller can
    /// persist it onto the final `TaskGraph` snapshot before writing to disk.  Returns `None`
    /// when durable is disabled or the write fails (caller falls back to zeroing counters on
    /// the next resume — safe degraded behaviour).
    async fn journal_durable_budget(
        &mut self,
        graph: &zeph_orchestration::TaskGraph,
        snapshot: zeph_orchestration::durable::ReplanBudgetSnapshot,
    ) -> Option<u32> {
        if !durable_orchestration_enabled(self.services.orchestration.durable_config.as_ref()) {
            return None;
        }
        let cfg = self.services.orchestration.durable_config.clone()?;
        let (backend, writer) = self.ensure_durable_backend().await?;
        let generation = graph.durable_save_generation;
        if let Err(e) = zeph_orchestration::durable::journal_budget(
            &graph.id, generation, backend, writer, &cfg, snapshot,
        )
        .await
        {
            tracing::warn!(
                error = %e,
                graph_id = %graph.id,
                generation,
                "P2 durable: journal_budget failed; budget will be zeroed on next resume"
            );
            return None;
        }
        Some(generation.saturating_add(1))
    }

    pub(super) async fn handle_plan_confirm(&mut self) -> Result<(), error::AgentError> {
        let Some(graph) = self.services.orchestration.pending_graph.take() else {
            self.channel
                .send("No pending plan to confirm. Use `/plan <goal>` to create one.")
                .await?;
            return Ok(());
        };

        let Ok(graph) = self.validate_pending_graph(graph).await else {
            return Ok(());
        };

        // P2 durable: restore replan budget if durable is enabled and this is a resume.
        let durable_budget = self.try_restore_durable_budget(&graph).await;
        let (mut scheduler, reserved) = self.build_dag_scheduler(graph, durable_budget)?;

        let task_count = scheduler.graph().tasks.len();
        self.channel
            .send(&format!(
                "Confirmed. Executing plan ({task_count} tasks)..."
            ))
            .await?;

        let plan_token = self.start_plan_cancel_scope();

        let scheduler_result = self
            .run_scheduler_loop(&mut scheduler, task_count, plan_token)
            .await;
        self.services.orchestration.plan_cancel_token = None;

        if let Some(mgr) = self.services.orchestration.subagent_manager.as_mut() {
            mgr.release_reservation(reserved);
        }

        // `None` when the run was not stopped by the daily limit.
        let interrupted = match &scheduler_result {
            Ok(SchedulerLoopEnd::BudgetExhausted { interrupted }) => Some(interrupted.clone()),
            _ => None,
        };

        // P2 durable: snapshot budget before defensive save (scheduler still alive here).
        let budget_snap = self.take_durable_budget_snapshot(&scheduler);
        // Defensive save before `?` so a scheduler error still commits the last in-flight state.
        if let Some(ref persistence) = self.services.orchestration.graph_persistence {
            let mut graph = scheduler.graph().clone();
            if let Some(ref interrupted) = interrupted {
                pause_budget_stopped_graph(&mut graph, interrupted);
            }
            super::scheduler_loop::save_graph_snapshot(persistence, graph).await;
        }
        // Journal and capture next generation before consuming the scheduler.
        let next_generation = if let Some(snap) = budget_snap {
            self.journal_durable_budget(scheduler.graph(), snap).await
        } else {
            None
        };

        let final_status = match scheduler_result? {
            SchedulerLoopEnd::Finished(status) => status,
            SchedulerLoopEnd::BudgetExhausted { .. } => zeph_orchestration::GraphStatus::Paused,
        };

        let extra_task_outputs = self
            .run_whole_plan_verify(&mut scheduler, final_status)
            .await;

        let mut completed_graph = scheduler.into_graph();
        if let Some(ref interrupted) = interrupted {
            pause_budget_stopped_graph(&mut completed_graph, interrupted);
        }
        // Persist the incremented generation so the next pause uses a fresh ExecutionId.
        if let Some(gn) = next_generation {
            completed_graph.durable_save_generation = gn;
        }

        if let Some(extra_tasks) = extra_task_outputs {
            completed_graph.tasks.extend(extra_tasks);
        }

        let snapshot = crate::metrics::TaskGraphSnapshot::from(&completed_graph);
        self.update_metrics(|m| {
            m.orchestration_graph = Some(snapshot);
        });

        // Authoritative terminal save after extra_task_outputs are merged — log at ERROR on failure.
        if let Some(ref persistence) = self.services.orchestration.graph_persistence {
            let final_id = completed_graph.id.clone();
            let snapshot = completed_graph.clone();
            match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                persistence.save(&snapshot),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::error!(
                    error = %e, graph_id = %final_id,
                    "terminal graph persistence save failed — /plan list may be stale"
                ),
                Err(_) => tracing::error!(
                    graph_id = %final_id,
                    "terminal graph persistence save timed out after 5s — /plan list may be stale"
                ),
            }
        }

        let result_label = if interrupted.is_some() {
            self.finalize_plan_budget_stopped(completed_graph).await?
        } else {
            self.finalize_plan_execution(completed_graph, final_status)
                .await?
        };

        let now = std::time::Instant::now();
        self.update_metrics(|m| {
            if let Some(ref mut s) = m.orchestration_graph {
                result_label.clone_into(&mut s.status);
                s.completed_at = Some(now);
            }
        });
        Ok(())
    }

    /// The token a confirmed plan runs under. Ctrl+C reaches it the same way it reaches a turn
    /// (#7342), and `/plan cancel` through `plan_cancel_token`.
    fn start_plan_cancel_scope(&mut self) -> CancellationToken {
        let token = CancellationToken::new();
        self.wire_cancel_bridge(&token);
        self.services.orchestration.plan_cancel_token = Some(token.clone());
        token
    }

    pub(super) async fn run_whole_plan_verify(
        &mut self,
        scheduler: &mut zeph_orchestration::DagScheduler,
        final_status: zeph_orchestration::GraphStatus,
    ) -> Option<Vec<zeph_orchestration::TaskNode>> {
        use tracing::Instrument as _;
        use zeph_orchestration::GraphStatus;

        if final_status != GraphStatus::Completed
            || !self
                .services
                .orchestration
                .orchestration_config
                .verify_completeness
            || scheduler.max_replans_remaining() == 0
        {
            return None;
        }

        let threshold = scheduler.completeness_threshold();
        let max_tokens = self
            .services
            .orchestration
            .orchestration_config
            .verify_max_tokens;
        let max_tasks = self.services.orchestration.orchestration_config.max_tasks;
        let goal = scheduler.graph().goal.clone();
        let truncated_output = collect_and_truncate_task_outputs(scheduler.graph(), max_tokens);

        if truncated_output.is_empty() || self.enforce_daily_budget().await.is_err() {
            return None;
        }

        let trace_paths = self.resolve_whole_plan_trace_paths(scheduler.graph());
        let tool_trace = match trace_paths {
            Some(paths) => Self::build_whole_plan_tool_trace(paths).await,
            None => None,
        };
        if tool_trace.is_none() {
            tracing::debug!(
                "whole-plan verify: tool-trace union unavailable — at least one completed \
                 task's trace could not be resolved (e.g. a RunInline task, whose in-loop trace \
                 is never persisted, or an unreadable/partial transcript); grounding skipped for \
                 this whole-plan verify (fail-open, matches per-task behavior on an unavailable \
                 trace)"
            );
        }

        let cancel = self.runtime.lifecycle.cancel_token.clone();
        let mut verifier = self.whole_plan_verifier();
        let verification = verifier
            .verify_plan(&goal, &truncated_output, tool_trace.as_deref())
            .instrument(tracing::info_span!("core.plan.whole_plan_verify"));
        let result = cancel.run_until_cancelled(verification).await?;

        tracing::debug!(
            complete = result.complete,
            confidence = result.confidence,
            gaps = result.gaps.len(),
            threshold,
            "whole-plan verification result"
        );

        let should_replan =
            !result.complete && result.confidence < f64::from(threshold) && !result.gaps.is_empty();

        if result.complete {
            // Plan judged complete — nothing to signal, no replan.
            return None;
        }
        if !should_replan {
            // !complete but the low-confidence/gaps gate wasn't met (confidently
            // incomplete, or no actionable gaps) — #6265: surface a visible signal
            // since no replan will be attempted to resolve it.
            self.signal_plan_incomplete(&result).await;
            return None;
        }

        if self.enforce_daily_budget().await.is_err() {
            self.signal_plan_incomplete(&result).await;
            return None;
        }
        scheduler.record_whole_plan_replan();

        let next_id = u32::try_from(scheduler.graph().tasks.len()).unwrap_or(u32::MAX);
        let replan = verifier.replan_from_plan(&goal, &result.gaps, next_id, max_tasks);
        let gap_tasks = match cancel.run_until_cancelled(replan).await? {
            Ok(tasks) => tasks,
            Err(e) => {
                tracing::warn!(error = %e, "whole-plan replan_from_plan failed (fail-open)");
                self.signal_plan_incomplete(&result).await;
                return None;
            }
        };

        if gap_tasks.is_empty() {
            self.signal_plan_incomplete(&result).await;
            return None;
        }

        let repaired = self.execute_partial_replan_dag(gap_tasks, &goal).await;
        if repaired.is_none() {
            // Replan ran but produced no usable completed task — the gap is still open.
            self.signal_plan_incomplete(&result).await;
        }
        repaired
    }

    /// The verifier for the whole-plan check, billed as orchestration.
    fn whole_plan_verifier(&self) -> zeph_orchestration::PlanVerifier<zeph_llm::any::AnyProvider> {
        let verify_provider = self
            .services
            .orchestration
            .verify_provider
            .as_ref()
            .or(self.services.orchestration.orchestrator_provider.as_ref())
            .unwrap_or(&self.provider)
            .clone();
        let verify_provider =
            self.metered(verify_provider, zeph_memory::UsageSource::Orchestration);
        let verifier_sanitizer: std::sync::Arc<dyn zeph_common::OutputSanitizer> =
            std::sync::Arc::new(self.services.security.sanitizer.clone());
        zeph_orchestration::PlanVerifier::new(
            verify_provider,
            verifier_sanitizer,
            &self.services.orchestration.orchestration_config,
        )
    }

    /// #6265: emit a persistent, user-visible signal when whole-plan verification judged
    /// the plan's output incomplete and no successful replan resolved it. Fail-open —
    /// matches the surrounding `tracing::warn!` convention for verify-path hiccups.
    async fn signal_plan_incomplete(&mut self, result: &zeph_orchestration::VerificationResult) {
        let msg = format!(
            "Note: the plan output may be incomplete — verification found {} unresolved \
             gap(s) (verification confidence {:.0}%) and automatic repair did not resolve it.",
            result.gaps.len(),
            result.confidence * 100.0
        );
        if let Err(e) = self.channel.send(&msg).await {
            tracing::warn!(
                error = %e,
                "failed to send whole-plan verification-incompleteness signal"
            );
        }
    }

    /// The repair tasks the daily limit cut off are dropped, so say the output may lack them.
    async fn signal_repair_stopped(&mut self) {
        let msg = "Note: the daily limit stopped the plan repair; the plan output may be \
                   incomplete.";
        if let Err(e) = self.channel.send(msg).await {
            tracing::warn!(error = %e, "failed to send the stopped-repair signal");
        }
    }

    /// Resolve the transcript path for every completed-with-result task in `graph`, as a
    /// synchronous prerequisite step for [`Self::build_whole_plan_tool_trace`].
    ///
    /// Takes a plain `&TaskGraph` (not `&DagScheduler`) so it is testable without spinning up
    /// full scheduler machinery — the caller passes `scheduler.graph()`.
    ///
    /// Pure in-memory work (`transcript_path_for` is computed from `config` alone, no I/O and no
    /// dependence on handle residency in `SubAgentManager` — see issue #6288) — deliberately kept
    /// synchronous and `&self`-borrowing so it never needs to cross an `.await` point, which
    /// would otherwise require `Agent<C>: Sync` to keep the caller's future `Send` (spec 009 §
    /// Whole-Plan Grounding, issue #6287). Returns `None` the moment any one task's path cannot
    /// be resolved (missing `agent_id` — e.g. a `RunInline` task, whose in-loop trace is never
    /// persisted — or no `SubAgentManager`), matching the all-or-nothing availability contract.
    fn resolve_whole_plan_trace_paths(
        &self,
        graph: &zeph_orchestration::TaskGraph,
    ) -> Option<Vec<std::path::PathBuf>> {
        use zeph_orchestration::TaskStatus;

        let mut paths: Vec<std::path::PathBuf> = Vec::new();
        for task in graph
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Completed && t.result.is_some())
        {
            let Some(agent_id) = task.result.as_ref().and_then(|r| r.agent_id.as_deref()) else {
                tracing::debug!(
                    task_id = %task.id,
                    "whole-plan tool-trace union: task has no agent_id (RunInline dispatch or \
                     missing), aggregate unavailable"
                );
                return None;
            };
            let Some(mgr) = self.services.orchestration.subagent_manager.as_ref() else {
                tracing::debug!(
                    task_id = %task.id,
                    agent_id = %agent_id,
                    "whole-plan tool-trace union: no SubAgentManager configured, aggregate \
                     unavailable"
                );
                return None;
            };
            let cfg = &self.services.orchestration.subagent_config;
            paths.push(mgr.transcript_path_for(cfg, agent_id));
        }
        Some(paths)
    }

    /// Build the DAG-wide **union** of every completed task's real `tool_trace`, rebuilt from
    /// transcripts at whole-plan-verify time (spec 009 § Whole-Plan Grounding, issue #6287).
    ///
    /// Availability is all-or-nothing: returns `Some(union)` iff **every** completed task with
    /// a `result` resolves to a trace (`Some`, including `Some(vec![])` for a task that
    /// genuinely ran zero tools); returns `None` the moment any one task's trace cannot be
    /// resolved (missing `agent_id` — e.g. a `RunInline` task, whose in-loop trace is never
    /// persisted — or an unreadable/partial transcript). An incomplete union is never returned:
    /// a union missing part of the real record could false-positive an honest claim, mirroring
    /// the per-task `None`-means-unavailable contract lifted to the DAG level.
    ///
    /// Transcript path resolution ([`Self::resolve_whole_plan_trace_paths`]) happens entirely
    /// before this method's only `.await`, so `self` is never held across it — this is a free
    /// associated function taking owned `paths` rather than `&self` specifically to keep the
    /// generated future `Send` regardless of `Agent<C>`'s `Sync` bound. The actual synchronous
    /// file reads + JSON parsing (`TranscriptReader::load_strict`) are offloaded to
    /// `spawn_blocking` since this loop can run N reads back-to-back with no yield point on the
    /// async finalization path.
    async fn build_whole_plan_tool_trace(
        paths: Vec<std::path::PathBuf>,
    ) -> Option<Vec<zeph_orchestration::ToolCallSummary>> {
        if paths.is_empty() {
            return Some(Vec::new());
        }

        let read_result = tokio::task::spawn_blocking(move || {
            let mut union = Vec::new();
            for path in &paths {
                match zeph_subagent::TranscriptReader::load_strict(path) {
                    Ok(messages) => {
                        union.extend(super::scheduler_loop::tool_trace_from_messages(&messages));
                    }
                    Err(e) => return Err(format!("{}: {e}", path.display())),
                }
            }
            Ok(union)
        })
        .await;

        match read_result {
            Ok(Ok(union)) => Some(union),
            Ok(Err(e)) => {
                tracing::debug!(
                    error = %e,
                    "whole-plan tool-trace union: transcript read failed, aggregate unavailable"
                );
                None
            }
            Err(join_err) => {
                tracing::warn!(
                    error = %join_err,
                    "whole-plan tool-trace union: spawn_blocking panicked, aggregate unavailable"
                );
                None
            }
        }
    }

    pub(super) async fn execute_partial_replan_dag(
        &mut self,
        gap_tasks: Vec<zeph_orchestration::TaskNode>,
        goal: &str,
    ) -> Option<Vec<zeph_orchestration::TaskNode>> {
        use zeph_orchestration::{DagScheduler, RuleBasedRouter, TaskId, TaskStatus};

        // `replan_from_plan` assigns gap-task IDs continuing the parent graph's numbering
        // (`next_id..`, so downstream merges into `completed_graph.tasks` stay globally
        // unique), but `dag::validate` requires a freshly-constructed standalone `TaskGraph`'s
        // task IDs to be 0-based and positional (`tasks[i].id == TaskId(i)`) — otherwise
        // `DagScheduler::new` rejects the graph outright. Remap to local 0-based IDs for this
        // scheduler run, then remap back to the original global IDs on the way out. Safe
        // because whole-plan gap tasks are always independent roots with no `depends_on`
        // cross-references to fix up (see `replan_from_plan`'s doc comment).
        let base_id = gap_tasks.first().map_or(0, |t| t.id.0);
        let mut partial_graph = zeph_orchestration::TaskGraph::new(goal);
        partial_graph.tasks = gap_tasks
            .into_iter()
            .enumerate()
            .map(|(i, mut task)| {
                task.id = TaskId(u32::try_from(i).unwrap_or(u32::MAX));
                task
            })
            .collect();

        let mut partial_config = self.services.orchestration.orchestration_config.clone();
        partial_config.max_replans = 0;
        partial_config.verify_completeness = false;

        let available_agents = self
            .services
            .orchestration
            .subagent_manager
            .as_ref()
            .map_or_default(|m| m.definitions().to_vec());

        // A1 fix: replan DAG also needs admission control, same as the primary DAG.
        let partial_admission_gate = {
            let pairs: Vec<(String, usize)> = self
                .runtime
                .providers
                .provider_pool
                .iter()
                .filter_map(|e| e.max_concurrent.map(|c| (e.effective_name(), c as usize)))
                .collect();
            if pairs.is_empty() {
                None
            } else {
                Some(zeph_orchestration::AdmissionGate::new(&pairs))
            }
        };

        let partial_sanitizer: std::sync::Arc<dyn zeph_common::OutputSanitizer> =
            std::sync::Arc::new(self.services.security.sanitizer.clone());

        let mut partial_scheduler = match DagScheduler::new(
            partial_graph,
            &partial_config,
            Box::new(RuleBasedRouter),
            available_agents,
            partial_admission_gate,
        )
        .map(|s| s.with_sanitizer(partial_sanitizer))
        {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "whole-plan replan: failed to create partial DagScheduler (fail-open)"
                );
                return None;
            }
        };

        let partial_task_count = partial_scheduler.graph().tasks.len();
        let cancel_token = self.runtime.lifecycle.cancel_token.child_token();
        match self
            .run_scheduler_loop(&mut partial_scheduler, partial_task_count, cancel_token)
            .await
        {
            Ok(SchedulerLoopEnd::Finished(_)) => {}
            Ok(SchedulerLoopEnd::BudgetExhausted { .. }) => self.signal_repair_stopped().await,
            Err(e) => tracing::warn!(
                error = %e,
                "whole-plan replan: partial DAG run failed (fail-open)"
            ),
        }

        let completed: Vec<_> = partial_scheduler
            .into_graph()
            .tasks
            .into_iter()
            .filter(|t| t.status == TaskStatus::Completed)
            .map(|mut t| {
                t.id = TaskId(t.id.0 + base_id);
                t
            })
            .collect();

        if completed.is_empty() {
            None
        } else {
            Some(completed)
        }
    }

    pub(super) async fn finalize_plan_execution(
        &mut self,
        completed_graph: zeph_orchestration::TaskGraph,
        final_status: zeph_orchestration::GraphStatus,
    ) -> Result<&'static str, error::AgentError> {
        use zeph_orchestration::GraphStatus;

        // AdaptOrch: record outcome synchronously before aggregation.
        if let Some(verdict) = self.services.orchestration.last_advisor_verdict.take()
            && let Some(ref advisor) = self.services.orchestration.topology_advisor
        {
            let reward = if final_status == GraphStatus::Completed {
                1.0
            } else {
                0.0
            };
            advisor.record_outcome(verdict.class, verdict.hint, reward);
        }

        let result_label = match final_status {
            GraphStatus::Completed => self.finalize_plan_completed(completed_graph).await?,
            GraphStatus::Failed => self.finalize_plan_failed(completed_graph).await?,
            GraphStatus::Paused => {
                self.channel
                    .send(
                        "Plan paused due to a task failure (ask strategy). \
                         Use `/plan resume` to continue or `/plan retry` to retry failed tasks.",
                    )
                    .await?;
                self.services.orchestration.pending_graph = Some(completed_graph);
                "paused"
            }
            GraphStatus::Canceled => {
                let done_count = completed_graph
                    .tasks
                    .iter()
                    .filter(|t| t.status == zeph_orchestration::TaskStatus::Completed)
                    .count();
                self.update_metrics(|m| m.orchestration.tasks_completed += done_count as u64);
                let total = completed_graph.tasks.len();
                self.channel
                    .send(&format!(
                        "Plan canceled. {done_count}/{total} tasks completed before cancellation."
                    ))
                    .await?;
                self.services.orchestration.pending_goal_embedding.take();
                "canceled"
            }
            _ => {
                self.services.orchestration.pending_goal_embedding.take();
                "unknown"
            }
        };
        Ok(result_label)
    }

    /// Keep a plan the daily limit stopped as the pending graph. The advisor verdict is left in
    /// place, so the outcome is recorded once the plan finishes.
    async fn finalize_plan_budget_stopped(
        &mut self,
        graph: zeph_orchestration::TaskGraph,
    ) -> Result<&'static str, error::AgentError> {
        self.channel
            .send(
                "Plan paused: the daily limit is reached. Use `/plan retry` and then \
                 `/plan confirm` once budget is available.",
            )
            .await?;
        self.services.orchestration.pending_graph = Some(graph);
        Ok("paused")
    }

    async fn finalize_plan_completed(
        &mut self,
        completed_graph: zeph_orchestration::TaskGraph,
    ) -> Result<&'static str, error::AgentError> {
        let completed_count = completed_graph
            .tasks
            .iter()
            .filter(|t| t.status == zeph_orchestration::TaskStatus::Completed)
            .count() as u64;
        let skipped_count = completed_graph
            .tasks
            .iter()
            .filter(|t| t.status == zeph_orchestration::TaskStatus::Skipped)
            .count() as u64;
        // D3 (spec-075 FR-D-01): on a Completed graph, a Failed task can only be a
        // rerouted Mode-2 source — Mode-1 relabels Failed -> Completed, Skip relabels
        // Failed -> Skipped, and Abort/retry-exhausted-without-reroute sets the graph
        // Failed (not Completed), so this branch is never reached with an unrecovered
        // Failed task. If a future recovery mechanism ever leaves a Failed task inside
        // a Completed graph without being a rerouted source, this tally would silently
        // misclassify it as "rerouted" — re-verify the invariant before adding one.
        let rerouted_failed_count = completed_graph
            .tasks
            .iter()
            .filter(|t| t.status == zeph_orchestration::TaskStatus::Failed)
            .count() as u64;
        self.update_metrics(|m| {
            m.orchestration.tasks_completed += completed_count;
            m.orchestration.tasks_skipped += skipped_count;
            m.orchestration.tasks_failed += rerouted_failed_count;
        });

        match self.enforce_daily_budget().await {
            Ok(()) => self.aggregate_and_send(&completed_graph).await?,
            Err(e) => {
                let results = self.plan_aggregator().concatenate(&completed_graph);
                self.send_task_text(&format!(
                    "Plan completed. Budget limit reached: {e}. No summary was made; the \
                     task results follow.\n\n{results}"
                ))
                .await?;
            }
        }

        if let Some(ref cache) = self.services.orchestration.plan_cache
            && let Some(embedding) = self.services.orchestration.pending_goal_embedding.take()
        {
            let embed_model = self.services.skill.embedding_model.clone();
            if let Err(e) = cache
                .cache_plan(&completed_graph, &embedding, &embed_model)
                .await
            {
                tracing::warn!(error = %e, "plan cache: failed to cache completed plan");
            }
        }

        Ok("completed")
    }

    /// Mask secrets and PII in text built from task output, like other sub-agent text.
    fn scrub_task_text(&self, text: &str) -> String {
        scrub_subagent_text(
            text,
            self.services.security.secret_registry.as_deref(),
            &self.services.security.pii_filter,
        )
    }

    async fn send_task_text(&mut self, text: &str) -> Result<(), error::AgentError> {
        let text = self.scrub_task_text(text);
        self.channel.send(&text).await?;
        Ok(())
    }

    /// The aggregator for a finished plan: its provider has its own usage slot, and task output
    /// is sanitized (SEC-ORCH-01).
    fn plan_aggregator(&self) -> zeph_orchestration::LlmAggregator<zeph_llm::any::AnyProvider> {
        let provider = self
            .services
            .orchestration
            .orchestrator_provider
            .as_ref()
            .unwrap_or(&self.provider)
            .clone()
            .with_own_usage_slot();
        zeph_orchestration::LlmAggregator::new(
            provider,
            &self.services.orchestration.orchestration_config,
        )
        .with_sanitizer(std::sync::Arc::new(
            self.services.security.sanitizer.clone(),
        ))
    }

    /// Synthesize the task results into the plan's answer, bill the call and send the answer.
    async fn aggregate_and_send(
        &mut self,
        completed_graph: &zeph_orchestration::TaskGraph,
    ) -> Result<(), error::AgentError> {
        use tracing::Instrument as _;
        use zeph_orchestration::Aggregator as _;

        let aggregator = self.plan_aggregator();
        let aggregator_call_start = std::time::Instant::now();
        let call = aggregator
            .aggregate(completed_graph)
            .instrument(tracing::info_span!("core.plan.finalize_completed"));
        let cancel = self.runtime.lifecycle.cancel_token.clone();
        let aggregation = cancel.run_until_cancelled(call).await;
        // Whatever the outcome: a failed aggregation that reached the model is billed too.
        self.record_provider_call(
            aggregator.provider(),
            zeph_memory::UsageSource::Aggregator,
            aggregator_call_start,
        )
        .await;
        let Some(aggregation) = aggregation else {
            let results = aggregator.concatenate(completed_graph);
            self.send_task_text(&format!(
                "Summary canceled; the task results follow.\n\n{results}"
            ))
            .await?;
            return Ok(());
        };
        match aggregation {
            Ok((synthesis, aggregator_usage)) => {
                let (aggr_prompt, aggr_completion) = aggregator_usage.unwrap_or((0, 0));
                self.update_metrics(|m| {
                    m.api_calls += 1;
                    m.prompt_tokens += aggr_prompt;
                    m.completion_tokens += aggr_completion;
                    m.total_tokens = m.prompt_tokens + m.completion_tokens;
                });
                self.record_successful_task();
                self.send_task_text(&synthesis).await?;
            }
            Err(e) => {
                tracing::error!(error = %e, "aggregation failed");
                self.channel
                    .send(
                        "Plan completed but aggregation failed. \
                         Check individual task results.",
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn finalize_plan_failed(
        &mut self,
        completed_graph: zeph_orchestration::TaskGraph,
    ) -> Result<&'static str, error::AgentError> {
        use std::fmt::Write;
        use zeph_common::sanitize::OutputSanitizer as _;

        // M2 (spec-075 FR-D-01, cosmetic): a Mode-2 route_to fallback can persist in
        // TaskStatus::Dormant into a Failed graph (the Abort/retry-exhausted path sets
        // graph.status = Failed and returns before the completion sweep runs — see
        // `check_graph_completion`'s `resolve_dormant_after_terminal` doc). A Dormant
        // task is counted in none of the buckets below, so failed+cancelled+completed+
        // skipped may not sum to tasks.len() on this path. Benign: `/plan retry`
        // re-arms it if its source is reset, or the completion sweep resolves it once
        // a retried graph heads to Completed. Not treated as an error here.
        let failed_tasks: Vec<_> = completed_graph
            .tasks
            .iter()
            .filter(|t| t.status == zeph_orchestration::TaskStatus::Failed)
            .collect();
        let cancelled_tasks: Vec<_> = completed_graph
            .tasks
            .iter()
            .filter(|t| t.status == zeph_orchestration::TaskStatus::Canceled)
            .collect();
        let completed_count = completed_graph
            .tasks
            .iter()
            .filter(|t| t.status == zeph_orchestration::TaskStatus::Completed)
            .count() as u64;
        let skipped_count = completed_graph
            .tasks
            .iter()
            .filter(|t| t.status == zeph_orchestration::TaskStatus::Skipped)
            .count() as u64;
        self.update_metrics(|m| {
            m.orchestration.tasks_failed += failed_tasks.len() as u64;
            m.orchestration.tasks_completed += completed_count;
            m.orchestration.tasks_skipped += skipped_count;
        });
        let total = completed_graph.tasks.len();
        let msg = if failed_tasks.is_empty() && !cancelled_tasks.is_empty() {
            format!(
                "Plan canceled. {}/{} tasks did not run.\n\
                 Use `/plan retry` to retry or check logs for details.",
                cancelled_tasks.len(),
                total
            )
        } else if failed_tasks.is_empty() && cancelled_tasks.is_empty() {
            tracing::warn!(
                "plan finished with GraphStatus::Failed but no failed or canceled tasks"
            );
            "Plan failed. No task errors recorded; check logs for details.".to_string()
        } else {
            let mut m = if cancelled_tasks.is_empty() {
                format!(
                    "Plan failed. {}/{} tasks failed:\n",
                    failed_tasks.len(),
                    total
                )
            } else {
                format!(
                    "Plan failed. {}/{} tasks failed, {} canceled:\n",
                    failed_tasks.len(),
                    total,
                    cancelled_tasks.len()
                )
            };
            for t in &failed_tasks {
                let err = t.result.as_ref().map_or_else(
                    || "unknown error".to_owned(),
                    |r| {
                        let clean = self
                            .services
                            .security
                            .sanitizer
                            .sanitize_for_display(&r.output);
                        // Cut after masking: a secret split by the cut would not match.
                        self.scrub_task_text(&clean).chars().take(500).collect()
                    },
                );
                let _ = writeln!(m, "  - {}: {err}", t.title);
            }
            m.push_str("\nUse `/plan retry` to retry failed tasks.");
            m
        };
        self.send_task_text(&msg).await?;
        self.services.orchestration.pending_graph = Some(completed_graph);
        Ok("failed")
    }

    // ----- _as_string variants (used by AgentAccess / CommandHandler) -----

    async fn compute_topology_hint(
        &mut self,
        goal: &str,
    ) -> Option<zeph_orchestration::TopologyHint> {
        let advisor = self.services.orchestration.topology_advisor.clone()?;
        let verdict = advisor.recommend(goal).await;
        tracing::debug!(
            class = ?verdict.class,
            hint = ?verdict.hint,
            exploit = verdict.exploit,
            fallback = verdict.fallback,
            "adaptorch verdict"
        );
        let hint = verdict.hint;
        self.services.orchestration.last_advisor_verdict = Some(verdict);
        Some(hint)
    }

    /// Fold a finished planning into metrics and bill its calls; `calls` is empty when the plan
    /// came from the cache without a model call.
    async fn record_plan_metrics(
        &mut self,
        graph: &zeph_orchestration::TaskGraph,
        calls: &[CallUsage],
    ) {
        let task_count = graph.tasks.len() as u64;
        let snapshot = crate::metrics::TaskGraphSnapshot::from(graph);
        let planner_prompt: u64 = calls.iter().map(|c| c.usage.input).sum();
        let planner_completion: u64 = calls.iter().map(|c| c.usage.output).sum();
        self.update_metrics(|m| {
            // A plan counts as one call even when it came from the cache.
            m.api_calls += calls.len().max(1) as u64;
            m.prompt_tokens += planner_prompt;
            m.completion_tokens += planner_completion;
            m.total_tokens = m.prompt_tokens + m.completion_tokens;
            m.orchestration.plans_total += 1;
            m.orchestration.tasks_total += task_count;
            m.orchestration_graph = Some(snapshot);
        });
        for call in calls {
            self.record_call(call, zeph_memory::UsageSource::Planner)
                .await;
        }
        self.record_successful_task();
    }

    /// Embed, classify and plan `goal`. Returns `None` when `cancel` fired first.
    async fn plan_goal(
        &mut self,
        goal: &str,
        available_agents: &[zeph_subagent::SubAgentDef],
        cancel: &CancellationToken,
    ) -> Result<Option<(zeph_orchestration::TaskGraph, Option<Vec<f32>>)>, error::AgentError> {
        self.init_plan_cache_if_needed().await;
        let Some(goal_embedding) = cancel
            .run_until_cancelled(self.goal_embedding_for_cache(goal))
            .await
        else {
            return Ok(None);
        };
        tracing::debug!(
            cache_enabled = self
                .services
                .orchestration
                .orchestration_config
                .plan_cache
                .enabled,
            has_embedding = goal_embedding.is_some(),
            "plan cache state for goal"
        );

        let Some(topology_hint) = cancel
            .run_until_cancelled(self.compute_topology_hint(goal))
            .await
        else {
            return Ok(None);
        };

        let graph = self
            .plan_and_bill(
                goal,
                goal_embedding.as_deref(),
                available_agents,
                topology_hint,
                cancel,
            )
            .await?;
        Ok(graph.map(|graph| (graph, goal_embedding)))
    }

    /// Plan `goal` through the plan cache or the planner, and bill the model call whether planning
    /// succeeded, failed or was canceled. Returns `None` when `cancel` fired first.
    async fn plan_and_bill(
        &mut self,
        goal: &str,
        goal_embedding: Option<&[f32]>,
        available_agents: &[zeph_subagent::SubAgentDef],
        topology_hint: Option<zeph_orchestration::TopologyHint>,
        cancel: &CancellationToken,
    ) -> Result<Option<zeph_orchestration::TaskGraph>, error::AgentError> {
        use zeph_orchestration::{LlmPlanner, Planner as _, plan_with_cache};

        let cfg = &self.services.orchestration.orchestration_config;
        let capped = |provider: zeph_llm::any::AnyProvider| match cfg.planner_max_tokens {
            Some(max_tokens) => {
                provider.with_generation_overrides(zeph_llm::provider::GenerationOverrides {
                    max_tokens: Some(max_tokens),
                    ..Default::default()
                })
            }
            None => provider,
        };
        let planner = LlmPlanner::new(
            capped(
                self.services
                    .orchestration
                    .planner_provider
                    .as_ref()
                    .unwrap_or(&self.provider)
                    .clone(),
            )
            .with_own_usage_slot(),
            cfg,
        );
        let use_cache = topology_hint
            .as_ref()
            .is_none_or(|h| h.prompt_sentence().is_none());
        // Its own usage slot: a billed adaptation that turns out unusable is still seen after the
        // fallback to the planner.
        let adapter = capped(self.provider.clone()).with_own_usage_slot();
        let started = std::time::Instant::now();
        let planning = async {
            if use_cache {
                plan_with_cache(
                    &planner,
                    self.services.orchestration.plan_cache.as_ref(),
                    &adapter,
                    goal_embedding,
                    &self.services.skill.embedding_model,
                    goal,
                    available_agents,
                    cfg.max_tasks,
                    std::time::Duration::from_secs(cfg.planner_timeout_secs),
                    cfg.verify_predicate_enabled,
                )
                .await
            } else {
                planner
                    .plan_with_hint(goal, available_agents, topology_hint)
                    .await
            }
        };
        let outcome = cancel.run_until_cancelled(planning).await;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        // A plan-cache adaptation, the planner, both or neither may have been called.
        let calls: Vec<CallUsage> = [&adapter, planner.provider()]
            .into_iter()
            .flat_map(|provider| {
                provider
                    .take_discarded_usage()
                    .into_iter()
                    .chain(CallUsage::from_provider(provider, latency_ms))
            })
            .collect();
        match outcome {
            Some(Ok((graph, _))) => {
                self.record_plan_metrics(&graph, &calls).await;
                Ok(Some(graph))
            }
            unplanned => {
                for call in &calls {
                    self.record_call(call, zeph_memory::UsageSource::Planner)
                        .await;
                }
                match unplanned {
                    Some(Err(e)) => {
                        Err(error::OrchestrationFailure::PlannerError(e.to_string()).into())
                    }
                    _ => Ok(None),
                }
            }
        }
    }

    pub(super) async fn handle_plan_goal_as_string(
        &mut self,
        goal: &str,
    ) -> Result<String, error::AgentError> {
        if self.services.orchestration.pending_graph.is_some() {
            return Ok("A plan is already pending confirmation. \
                 Use /plan confirm to execute it or /plan cancel to discard."
                .to_owned());
        }

        if let Err(e) = self.enforce_daily_budget().await {
            return Ok(format!("Budget limit reached: {e}"));
        }

        let available_agents = self
            .services
            .orchestration
            .subagent_manager
            .as_ref()
            .map_or_default(|m| m.definitions().to_vec());
        let confirm_before_execute = self
            .services
            .orchestration
            .orchestration_config
            .confirm_before_execute;

        let cancel = self.start_plan_cancel_scope();
        let planned = self.plan_goal(goal, &available_agents, &cancel).await;
        self.services.orchestration.plan_cancel_token = None;
        let Some((graph, goal_embedding)) = planned? else {
            return Ok("Planning canceled.".to_owned());
        };
        self.services.orchestration.pending_goal_embedding = goal_embedding;

        let summary = format_plan_summary(&graph);
        if confirm_before_execute {
            self.services.orchestration.pending_graph = Some(graph);
            Ok(format!(
                "{summary}\nType `/plan confirm` to execute, or `/plan cancel` to abort."
            ))
        } else {
            let now = std::time::Instant::now();
            self.update_metrics(|m| {
                if let Some(ref mut s) = m.orchestration_graph {
                    "completed".clone_into(&mut s.status);
                    s.completed_at = Some(now);
                }
            });
            Ok(format!(
                "{summary}\nPlan ready. Full execution will be available in a future phase."
            ))
        }
    }

    /// `/plan status [id]`: the active plan, else what persistence holds.
    pub(super) async fn handle_plan_status_as_string(&mut self, graph_id: Option<&str>) -> String {
        if let Some(ref graph) = self.services.orchestration.pending_graph
            && graph_id.is_none_or(|id| graph.id.to_string() == id)
        {
            return format_plan_status(graph);
        }
        match graph_id {
            Some(id) => self.stored_plan_status(id).await,
            None => self.resumable_plans_status().await,
        }
    }

    async fn stored_plan_status(&mut self, id_str: &str) -> String {
        use zeph_orchestration::{GraphId, GraphStatus};

        let id = match id_str.parse::<GraphId>() {
            Ok(id) => id,
            Err(e) => return format!("Invalid graph id '{id_str}': {e}"),
        };
        let Some(ref persistence) = self.services.orchestration.graph_persistence else {
            return format!("Graph '{id_str}' is not the active plan and persistence is disabled.");
        };
        let graph = match persistence.load(&id).await {
            Ok(Some(graph)) => graph,
            Ok(None) => return format!("Graph '{id_str}' not found in persistence."),
            Err(e) => return format!("Failed to load graph '{id_str}' from persistence: {e}"),
        };
        let mut status = format!(
            "Stored plan {}: {}\nStatus: {}",
            graph.id, graph.goal, graph.status
        );
        if matches!(graph.status, GraphStatus::Paused | GraphStatus::Running) {
            status = format!("{status}\nUse `/plan resume {}` to continue.", graph.id);
        }
        with_rejected_handoffs(status, &graph)
    }

    async fn resumable_plans_status(&mut self) -> String {
        match self.stored_plan_lines(is_resumable).await {
            Ok(lines) if lines.is_empty() => "No active plan.".to_owned(),
            Ok(lines) => format!(
                "No active plan. Stored plans that can be resumed:\n{}\n\
                 Use `/plan resume <id>` to continue one.",
                lines.join("\n")
            ),
            Err(e) => format!("No active plan. {e}"),
        }
    }

    /// One line per stored plan, newest first, leaving out the active one. Resumable and other
    /// plans are limited separately. Empty when persistence is disabled.
    async fn stored_plan_lines(
        &mut self,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<Vec<String>, String> {
        let Some(ref persistence) = self.services.orchestration.graph_persistence else {
            return Ok(Vec::new());
        };
        // A limit in the query would drop older resumable plans before they are filtered.
        let stored = persistence
            .list(u32::MAX)
            .await
            .map_err(|e| format!("Stored plans could not be read: {e}"))?;
        let active = self
            .services
            .orchestration
            .pending_graph
            .as_ref()
            .map(|g| g.id.to_string());
        let mut taken = [0, 0];
        Ok(stored
            .iter()
            .filter(|g| Some(&g.id) != active.as_ref() && wanted(&g.status))
            .filter(|g| {
                let shown = &mut taken[usize::from(is_resumable(&g.status))];
                *shown += 1;
                *shown <= STORED_PLANS_SHOWN
            })
            .map(|g| {
                let goal = g.goal.lines().next().unwrap_or_default();
                let goal = zeph_common::text::truncate_chars(goal, 80);
                format!("  - {} [{}] {goal}", g.id, g.status)
            })
            .collect())
    }

    /// `/plan list`: the active plan and the stored ones.
    pub(super) async fn handle_plan_list_as_string(&mut self) -> String {
        let mut sections = Vec::new();
        if let Some(ref graph) = self.services.orchestration.pending_graph {
            let summary = format_plan_summary(graph);
            let status_label = match graph.status {
                zeph_orchestration::GraphStatus::Created => "awaiting confirmation",
                zeph_orchestration::GraphStatus::Running => "running",
                zeph_orchestration::GraphStatus::Paused => "paused",
                zeph_orchestration::GraphStatus::Failed => "failed (retryable)",
                _ => "unknown",
            };
            sections.push(format!(
                "{summary}\nId: {}\nStatus: {status_label}",
                graph.id
            ));
        }
        match self.stored_plan_lines(|_| true).await {
            Ok(lines) if lines.is_empty() => {}
            Ok(lines) => sections.push(format!(
                "Stored plans (newest first):\n{}",
                lines.join("\n")
            )),
            Err(e) => sections.push(e),
        }
        if sections.is_empty() {
            "No recent plans.".to_owned()
        } else {
            sections.join("\n\n")
        }
    }

    pub(super) fn handle_plan_cancel_as_string(&mut self, _graph_id: Option<&str>) -> String {
        if let Some(token) = self.services.orchestration.plan_cancel_token.take() {
            token.cancel();
            "Canceling plan execution...".to_owned()
        } else if self.services.orchestration.pending_graph.take().is_some() {
            let now = std::time::Instant::now();
            self.update_metrics(|m| {
                if let Some(ref mut s) = m.orchestration_graph {
                    "canceled".clone_into(&mut s.status);
                    s.completed_at = Some(now);
                }
            });
            self.services.orchestration.pending_goal_embedding = None;
            "Plan canceled.".to_owned()
        } else {
            "No active plan to cancel.".to_owned()
        }
    }

    fn resume_loaded_graph(
        &mut self,
        loaded: zeph_orchestration::TaskGraph,
        id_str: &str,
    ) -> String {
        use zeph_orchestration::{GraphStatus, TaskStatus};
        match loaded.status {
            GraphStatus::Completed => {
                format!("Plan '{id_str}' is already Completed. Use `/plan status` to view results.")
            }
            GraphStatus::Canceled => format!(
                "Plan '{id_str}' was Canceled and cannot be resumed. \
                 Start a new plan with `/plan <goal>`."
            ),
            GraphStatus::Paused => {
                let msg = format!(
                    "Resuming plan: {}\nUse `/plan confirm` to continue execution.",
                    loaded.goal
                );
                tracing::info!(graph_id = %loaded.id, "rehydrated paused graph from disk");
                self.services.orchestration.pending_graph = Some(loaded);
                msg
            }
            GraphStatus::Running => {
                // Crash recovery: reset in-flight tasks to Ready and treat as Paused.
                let mut graph = loaded;
                let running_count = graph
                    .tasks
                    .iter()
                    .filter(|t| t.status == TaskStatus::Running)
                    .count();
                for task in &mut graph.tasks {
                    if task.status == TaskStatus::Running {
                        task.status = TaskStatus::Ready;
                        task.assigned_agent = None;
                    }
                }
                graph.status = GraphStatus::Paused;
                let msg = format!(
                    "Recovered plan after interruption ({running_count} in-flight task(s) reset). \
                     Use `/plan confirm` to continue."
                );
                tracing::info!(
                    graph_id = %graph.id,
                    running_count,
                    "crash-recovery: rehydrated Running graph from disk, reset to Paused"
                );
                self.services.orchestration.pending_graph = Some(graph);
                msg
            }
            GraphStatus::Failed => {
                let msg = format!(
                    "Plan '{id_str}' is in Failed status. \
                     Use `/plan retry` to retry failed tasks or `/plan status` to inspect."
                );
                tracing::info!(graph_id = %loaded.id, "rehydrated failed graph from disk");
                self.services.orchestration.pending_graph = Some(loaded);
                msg
            }
            GraphStatus::Created => {
                let msg = format!(
                    "Plan '{id_str}' has not started executing. Use `/plan confirm` to start."
                );
                tracing::info!(graph_id = %loaded.id, "rehydrated created graph from disk");
                self.services.orchestration.pending_graph = Some(loaded);
                msg
            }
            _ => format!("Plan '{id_str}' is in an unrecognised state and cannot be resumed."),
        }
    }

    pub(super) async fn handle_plan_resume_as_string(&mut self, graph_id: Option<&str>) -> String {
        use zeph_orchestration::{GraphId, GraphStatus};

        // Path A: active pending_graph exists — use existing status-gate logic.
        if let Some(ref graph) = self.services.orchestration.pending_graph {
            if let Some(id) = graph_id
                && graph.id.to_string() != id
            {
                return format!(
                    "Graph id '{id}' does not match the active plan ({}). \
                     Use `/plan status` to see the active plan id.",
                    graph.id
                );
            }
            if graph.status != GraphStatus::Paused {
                return format!(
                    "The active plan is in '{}' status and cannot be resumed. \
                     Only Paused plans can be resumed.",
                    graph.status
                );
            }
            let graph = self
                .services
                .orchestration
                .pending_graph
                .take()
                .expect("just checked Some");
            tracing::info!(graph_id = %graph.id, "resuming paused graph");
            let msg = format!(
                "Resuming plan: {}\nUse `/plan confirm` to continue execution.",
                graph.goal
            );
            self.services.orchestration.pending_graph = Some(graph);
            return msg;
        }

        // Path B: no active pending_graph — try disk rehydration.
        let Some(id_str) = graph_id else {
            return "No paused plan to resume. Use `/plan status` to check the current state."
                .to_owned();
        };
        let graph_id_parsed = match id_str.parse::<GraphId>() {
            Ok(id) => id,
            Err(e) => return format!("Invalid graph id '{id_str}': {e}"),
        };
        let Some(ref persistence) = self.services.orchestration.graph_persistence else {
            return "Graph persistence is disabled. \
                    Set `orchestration.persistence_enabled = true` in config."
                .to_owned();
        };
        let loaded = match persistence.load(&graph_id_parsed).await {
            Ok(Some(g)) => g,
            Ok(None) => return format!("Graph '{id_str}' not found in persistence."),
            Err(e) => return format!("Failed to load graph '{id_str}' from persistence: {e}"),
        };

        self.resume_loaded_graph(loaded, id_str)
    }

    pub(super) fn handle_plan_retry_as_string(
        &mut self,
        graph_id: Option<&str>,
    ) -> Result<String, error::AgentError> {
        use zeph_orchestration::{GraphStatus, dag, topology::build_rev_adj};

        let Some(ref graph) = self.services.orchestration.pending_graph else {
            return Ok(
                "No active plan to retry. Use `/plan status` to check the current state."
                    .to_owned(),
            );
        };

        if let Some(id) = graph_id
            && graph.id.to_string() != id
        {
            return Ok(format!(
                "Graph id '{id}' does not match the active plan ({}). \
                 Use `/plan status` to see the active plan id.",
                graph.id
            ));
        }

        if graph.status != GraphStatus::Failed && graph.status != GraphStatus::Paused {
            return Ok(format!(
                "The active plan is in '{}' status. Only Failed or Paused plans can be retried.",
                graph.status
            ));
        }

        // SAFETY: `pending_graph` was verified to be `Some` at line 943 above; no other
        // code path between that check and here can set it to `None`.
        let mut graph = self
            .services
            .orchestration
            .pending_graph
            .take()
            .expect("BUG: pending_graph was Some at entry but became None before take()");

        let failed_count = graph
            .tasks
            .iter()
            .filter(|t| t.status == zeph_orchestration::TaskStatus::Failed)
            .count();

        let rev_adj = build_rev_adj(&graph.tasks);
        dag::reset_for_retry(&mut graph, &rev_adj)
            .map_err(|e| error::OrchestrationFailure::RetryReset(e.to_string()))?;

        for task in &mut graph.tasks {
            if task.status == zeph_orchestration::TaskStatus::Running {
                task.status = zeph_orchestration::TaskStatus::Ready;
                task.assigned_agent = None;
            }
        }

        tracing::info!(
            graph_id = %graph.id,
            failed_count,
            "retrying failed tasks in graph"
        );

        let action = if failed_count == 0 {
            "The plan continues where it stopped".to_owned()
        } else {
            format!("Retrying {failed_count} failed task(s) in plan")
        };
        let msg = format!("{action}: {}\nUse `/plan confirm` to execute.", graph.goal);
        self.services.orchestration.pending_graph = Some(graph);
        Ok(msg)
    }

    pub(super) async fn handle_plan_command_as_string(
        &mut self,
        cmd: zeph_orchestration::PlanCommand,
    ) -> Result<String, error::AgentError> {
        use zeph_orchestration::PlanCommand;

        if !self.config_for_orchestration().enabled {
            return Ok(
                "Task orchestration is disabled. Set `orchestration.enabled = true` in config."
                    .to_owned(),
            );
        }

        match cmd {
            PlanCommand::Goal(goal) => self.handle_plan_goal_as_string(&goal).await,
            PlanCommand::Confirm => {
                // handle_plan_confirm sends progress and result messages directly via
                // self.channel (long-running, multi-message). Empty string signals
                // CommandOutput::Silent to the registry — output is already delivered.
                self.handle_plan_confirm().await?;
                Ok(String::new())
            }
            PlanCommand::Status(id) => Ok(self.handle_plan_status_as_string(id.as_deref()).await),
            PlanCommand::List => Ok(self.handle_plan_list_as_string().await),
            PlanCommand::Cancel(id) => Ok(self.handle_plan_cancel_as_string(id.as_deref())),
            PlanCommand::Resume(id) => Ok(self.handle_plan_resume_as_string(id.as_deref()).await),
            PlanCommand::Retry(id) => self.handle_plan_retry_as_string(id.as_deref()),
            _ => Ok(String::new()),
        }
    }

    pub(super) async fn dispatch_plan_command_as_string(
        &mut self,
        trimmed: &str,
    ) -> Result<String, error::AgentError> {
        match zeph_orchestration::PlanCommand::parse(trimmed) {
            Ok(cmd) => self.handle_plan_command_as_string(cmd).await,
            Err(e) => Ok(e.to_string()),
        }
    }
}

/// Returns `true` when the P2 durable orchestration adapter is active.
///
/// Used by the no-op guard in `try_restore_durable_budget`, `take_durable_budget_snapshot`, and
/// `journal_durable_budget` so the early-return condition can be tested without constructing a
/// full `Agent<C>`.
pub(crate) fn durable_orchestration_enabled(cfg: Option<&zeph_config::DurableConfig>) -> bool {
    cfg.is_some_and(|c| c.enabled && c.orchestration)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disabled_cfg() -> zeph_config::DurableConfig {
        zeph_config::DurableConfig {
            enabled: false,
            ..zeph_config::DurableConfig::default()
        }
    }

    fn enabled_cfg() -> zeph_config::DurableConfig {
        zeph_config::DurableConfig {
            enabled: true,
            orchestration: true,
            ..zeph_config::DurableConfig::default()
        }
    }

    fn orchestration_off_cfg() -> zeph_config::DurableConfig {
        zeph_config::DurableConfig {
            enabled: true,
            orchestration: false,
            ..zeph_config::DurableConfig::default()
        }
    }

    // #6390: format_plan_status surfaces TaskNode::handoff_rejected (spec-080) — this was
    // persisted and logged but had no CLI/TUI display surface before this fix.
    #[test]
    fn format_plan_status_no_rejections_is_base_message_only() {
        use zeph_orchestration::TaskGraph;
        let graph = TaskGraph::new("goal");
        let msg = format_plan_status(&graph);
        assert!(!msg.contains("Rejected Command handoff"));
    }

    #[test]
    fn format_plan_status_includes_rejected_handoff_with_task_id_and_title() {
        use zeph_orchestration::{TaskGraph, TaskNode};
        let mut graph = TaskGraph::new("goal");
        let mut task = TaskNode::new(0, "Router", "d");
        task.handoff_rejected = Some("goto target already completed".to_string());
        graph.tasks.push(task);

        let msg = format_plan_status(&graph);
        assert!(msg.contains("Rejected Command handoff(s):"));
        assert!(msg.contains("Task 0"));
        assert!(msg.contains("Router"));
        assert!(msg.contains("goto target already completed"));
    }

    #[test]
    fn format_plan_status_lists_multiple_rejected_handoffs() {
        use zeph_orchestration::{TaskGraph, TaskNode};
        let mut graph = TaskGraph::new("goal");
        let mut t0 = TaskNode::new(0, "A", "d");
        t0.handoff_rejected = Some("reason A".to_string());
        let mut t1 = TaskNode::new(1, "B", "d");
        t1.handoff_rejected = Some("reason B".to_string());
        graph.tasks.push(t0);
        graph.tasks.push(t1);

        let msg = format_plan_status(&graph);
        assert!(msg.contains("reason A"));
        assert!(msg.contains("reason B"));
    }

    // FR-DE-13 AC: when durable is absent, disabled, or orchestration=false → no-op.
    #[test]
    fn durable_disabled_when_config_absent() {
        assert!(!durable_orchestration_enabled(None));
    }

    #[test]
    fn durable_disabled_when_enabled_false() {
        assert!(!durable_orchestration_enabled(Some(&disabled_cfg())));
    }

    #[test]
    fn durable_disabled_when_orchestration_false() {
        assert!(!durable_orchestration_enabled(Some(
            &orchestration_off_cfg()
        )));
    }

    #[test]
    fn durable_enabled_when_both_flags_true() {
        assert!(durable_orchestration_enabled(Some(&enabled_cfg())));
    }

    // --- #6287: whole-plan verifier grounding — DAG-wide tool-trace union (spec 009 §
    // Whole-Plan Grounding) ---

    /// Spawns a "worker" sub-agent via [`crate::agent::Agent`]'s `AgentCommand::Background`
    /// path — the same machinery production code and `scheduler_loop`'s
    /// `spawn_worker_and_wait_completed` use — but reuses an already-configured
    /// `SubAgentManager` across multiple calls so several agent ids stay simultaneously
    /// resolvable via `agent_transcript_dir`. Needed to build a multi-task DAG-wide trace union
    /// in these tests (the `scheduler_loop.rs` helper recreates the manager on every call,
    /// which would evict the previous spawn's id).
    async fn spawn_worker_and_wait_completed_shared(
        agent: &mut crate::agent::Agent<crate::agent::agent_tests::MockChannel>,
        tmp: &std::path::Path,
    ) -> String {
        use zeph_subagent::def::{SkillFilter, SubAgentPermissions, ToolPolicy};
        use zeph_subagent::hooks::SubagentHooks;
        use zeph_subagent::{AgentCommand, SubAgentDef, SubAgentManager, SubAgentState};

        if agent.services.orchestration.subagent_manager.is_none() {
            agent.services.orchestration.subagent_config.transcript_dir = Some(tmp.to_path_buf());
            agent
                .services
                .orchestration
                .subagent_config
                .transcript_enabled = true;

            let mut mgr = SubAgentManager::new(4);
            mgr.definitions_mut().push(SubAgentDef {
                name: "worker".into(),
                description: "A worker bot".into(),
                model: None,
                tools: ToolPolicy::InheritAll,
                disallowed_tools: vec![],
                permissions: SubAgentPermissions {
                    max_turns: 1,
                    ..SubAgentPermissions::default()
                },
                skills: SkillFilter::default(),
                system_prompt: "You are a worker.".into(),
                hooks: SubagentHooks::default(),
                memory: None,
                effort: None,
                source: None,
                file_path: None,
            });
            agent.services.orchestration.subagent_manager = Some(mgr);
        }

        let spawn_resp = agent
            .handle_agent_command(AgentCommand::Background {
                name: "worker".into(),
                prompt: "do a task".into(),
                overrides: zeph_subagent::SpawnOverrides::default(),
            })
            .await
            .expect("Background spawn must return Some");
        let short_id = spawn_resp
            .split("id: ")
            .nth(1)
            .expect("response must contain 'id: '")
            .trim_end_matches(')')
            .trim()
            .to_string();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let mgr = agent
                .services
                .orchestration
                .subagent_manager
                .as_ref()
                .unwrap();
            let statuses = mgr.statuses();
            let found = statuses.iter().find(|(id, _)| id.starts_with(&short_id));
            if let Some((id, status)) = found {
                match status.state {
                    SubAgentState::Completed => break id.clone(),
                    SubAgentState::Failed => {
                        panic!("sub-agent Failed unexpectedly: {:?}", status.last_message);
                    }
                    _ => {}
                }
            }
            assert!(
                std::time::Instant::now() <= deadline,
                "sub-agent did not complete within timeout"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Appends a real `ToolUse`("bash", `{"command": "cargo test"}`)/`ToolResult` round to the
    /// `.jsonl` transcript at `jsonl_path` (mirrors `scheduler_loop.rs`'s private helper of the
    /// same shape — duplicated here since test helpers are module-private).
    async fn append_tool_round(jsonl_path: &std::path::Path) {
        let writer = zeph_subagent::TranscriptWriter::new(jsonl_path).unwrap();
        writer
            .append(
                1000,
                &zeph_llm::provider::Message::from_parts(
                    zeph_llm::provider::Role::Assistant,
                    vec![zeph_llm::provider::MessagePart::ToolUse {
                        id: "call-1".into(),
                        name: "bash".into(),
                        input: serde_json::json!({ "command": "cargo test" }),
                    }],
                ),
            )
            .await
            .unwrap();
        writer
            .append(
                1001,
                &zeph_llm::provider::Message::from_parts(
                    zeph_llm::provider::Role::User,
                    vec![zeph_llm::provider::MessagePart::ToolResult {
                        tool_use_id: "call-1".into(),
                        content: "ok".into(),
                        is_error: false,
                    }],
                ),
            )
            .await
            .unwrap();
    }

    fn completed_task_with_agent(id: u32, agent_id: &str) -> zeph_orchestration::TaskNode {
        let mut task = zeph_orchestration::TaskNode::new(id, format!("t{id}"), "d");
        task.status = zeph_orchestration::TaskStatus::Completed;
        task.result = Some(zeph_orchestration::TaskResult {
            output: "done".to_string(),
            artifacts: vec![],
            duration_ms: 0,
            agent_id: Some(agent_id.to_string()),
            agent_def: None,
        });
        task
    }

    /// AC-13/M3 (integration-level): two completed spawn tasks with intact-but-empty
    /// transcripts (zero tool calls) resolve to an aggregate `Some(vec![])`, NOT `None` — the
    /// pitfall the critic flagged as most likely to be gotten wrong (spec 009 § Whole-Plan
    /// Grounding). An empty-but-available union is the tightest detection case, so collapsing it
    /// to `None` would silently fail the whole feature open for every pure-LLM-task plan.
    #[tokio::test]
    async fn whole_plan_trace_union_stays_some_empty_for_zero_tool_completed_tasks() {
        use crate::agent::agent_tests::*;

        let tmp = tempfile::tempdir().unwrap();
        let provider = mock_provider(vec![
            "task completed successfully".into(),
            "task completed successfully".into(),
        ]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = crate::agent::Agent::new(provider, channel, registry, None, 5, executor);

        let id1 = spawn_worker_and_wait_completed_shared(&mut agent, tmp.path()).await;
        let id2 = spawn_worker_and_wait_completed_shared(&mut agent, tmp.path()).await;

        let mut graph = zeph_orchestration::TaskGraph::new("goal");
        graph.tasks = vec![
            completed_task_with_agent(0, &id1),
            completed_task_with_agent(1, &id2),
        ];

        let paths = agent
            .resolve_whole_plan_trace_paths(&graph)
            .expect("both tasks have resolvable agent_ids/transcript dirs");
        assert_eq!(paths.len(), 2);

        let union = Agent::<MockChannel>::build_whole_plan_tool_trace(paths)
            .await
            .expect("intact-but-empty transcripts must resolve to Some(union), not None");
        assert!(
            union.is_empty(),
            "neither worker ran a tool, so the union must be Some(vec![]): {union:?}"
        );
    }

    /// AC-13 (integration-level): a real tool call recorded in ONE task's transcript is present
    /// in the DAG-wide union alongside the other (tool-free) task's contribution.
    #[tokio::test]
    async fn whole_plan_trace_union_combines_multiple_tasks() {
        use crate::agent::agent_tests::*;

        let tmp = tempfile::tempdir().unwrap();
        let provider = mock_provider(vec![
            "task completed successfully".into(),
            "task completed successfully".into(),
        ]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = crate::agent::Agent::new(provider, channel, registry, None, 5, executor);

        let id1 = spawn_worker_and_wait_completed_shared(&mut agent, tmp.path()).await;
        let id2 = spawn_worker_and_wait_completed_shared(&mut agent, tmp.path()).await;

        let dir = agent
            .services
            .orchestration
            .subagent_manager
            .as_ref()
            .unwrap()
            .agent_transcript_dir(&id1)
            .unwrap()
            .to_path_buf();
        append_tool_round(&dir.join(format!("{id1}.jsonl"))).await;

        let mut graph = zeph_orchestration::TaskGraph::new("goal");
        graph.tasks = vec![
            completed_task_with_agent(0, &id1),
            completed_task_with_agent(1, &id2),
        ];

        let paths = agent.resolve_whole_plan_trace_paths(&graph).unwrap();
        let union = Agent::<MockChannel>::build_whole_plan_tool_trace(paths)
            .await
            .expect("both transcripts are intact");
        assert!(
            union
                .iter()
                .any(|t| t.tool == "bash" && t.args_summary.as_deref() == Some("cargo test")),
            "union must include the tool call recorded on task 0's transcript: {union:?}"
        );
    }

    /// Regression test for issue #6288 (hazard found during implementation, not part of the
    /// original debugger sketch): `run_whole_plan_verify` runs strictly after `run_scheduler_loop`
    /// returns, i.e. after every per-tick `collect_finished_subagents()` call has already reaped
    /// completed spawn-dispatched handles. Before `resolve_whole_plan_trace_paths` was re-plumbed
    /// to use `transcript_path_for` (residency-independent) instead of `agent_transcript_dir`
    /// (requires the handle still resident in `mgr.agents`), wiring `collect()` into the
    /// dispatch path would have silently and permanently degraded whole-plan grounding to `None`
    /// for every plan run — this proves the union still resolves after both handles are
    /// collected, not just while they remain resident (as
    /// `whole_plan_trace_union_combines_multiple_tasks` above already covers).
    #[tokio::test]
    async fn whole_plan_trace_union_resolves_after_handles_are_collected() {
        use crate::agent::agent_tests::*;

        let tmp = tempfile::tempdir().unwrap();
        let provider = mock_provider(vec![
            "task completed successfully".into(),
            "task completed successfully".into(),
        ]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = crate::agent::Agent::new(provider, channel, registry, None, 5, executor);

        let id1 = spawn_worker_and_wait_completed_shared(&mut agent, tmp.path()).await;
        let id2 = spawn_worker_and_wait_completed_shared(&mut agent, tmp.path()).await;

        let dir = agent
            .services
            .orchestration
            .subagent_manager
            .as_ref()
            .unwrap()
            .agent_transcript_dir(&id1)
            .unwrap()
            .to_path_buf();
        append_tool_round(&dir.join(format!("{id1}.jsonl"))).await;

        let mgr = agent
            .services
            .orchestration
            .subagent_manager
            .as_mut()
            .unwrap();
        mgr.collect(&id1).await.expect("collect must succeed");
        mgr.collect(&id2).await.expect("collect must succeed");
        assert!(
            mgr.statuses().is_empty(),
            "both handles must be gone before resolving trace paths, to prove residency \
             independence"
        );

        let mut graph = zeph_orchestration::TaskGraph::new("goal");
        graph.tasks = vec![
            completed_task_with_agent(0, &id1),
            completed_task_with_agent(1, &id2),
        ];

        let paths = agent.resolve_whole_plan_trace_paths(&graph).expect(
            "trace paths must still resolve after collect() — must not degrade to None \
                 merely because the handles are no longer resident",
        );
        let union = Agent::<MockChannel>::build_whole_plan_tool_trace(paths)
            .await
            .expect("post-collection transcripts must still be readable");
        assert!(
            union
                .iter()
                .any(|t| t.tool == "bash" && t.args_summary.as_deref() == Some("cargo test")),
            "post-collection union must still include the recorded tool call: {union:?}"
        );
    }

    /// AC-15 (integration-level): a `RunInline` task anywhere in the DAG (no `agent_id`, its
    /// in-loop trace is never persisted) makes the WHOLE aggregate `None` — fail-open,
    /// reproducing today's ungrounded behavior exactly — even though another task in the same
    /// DAG has a perfectly resolvable transcript.
    #[tokio::test]
    async fn whole_plan_trace_union_none_when_any_task_is_run_inline() {
        use crate::agent::agent_tests::*;

        let tmp = tempfile::tempdir().unwrap();
        let provider = mock_provider(vec!["task completed successfully".into()]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = crate::agent::Agent::new(provider, channel, registry, None, 5, executor);

        let id1 = spawn_worker_and_wait_completed_shared(&mut agent, tmp.path()).await;

        let mut inline_task = zeph_orchestration::TaskNode::new(1, "t1", "d");
        inline_task.status = zeph_orchestration::TaskStatus::Completed;
        inline_task.result = Some(zeph_orchestration::TaskResult {
            output: "done inline".to_string(),
            artifacts: vec![],
            duration_ms: 0,
            agent_id: None, // RunInline: no agent_id, trace is ephemeral/never persisted.
            agent_def: None,
        });

        let mut graph = zeph_orchestration::TaskGraph::new("goal");
        graph.tasks = vec![completed_task_with_agent(0, &id1), inline_task];

        let paths = agent.resolve_whole_plan_trace_paths(&graph);
        assert!(
            paths.is_none(),
            "any RunInline task in the DAG must degrade the whole aggregate to None (fail-open)"
        );
    }

    /// AC-16 (empty/single-task DAG): no completed tasks in the graph means the trace-path
    /// resolution loop never runs, and the union is vacuously available (`Some(vec![])`) — the
    /// caller (`run_whole_plan_verify`) never actually reaches this path in practice since
    /// `truncated_output.is_empty()` already short-circuits first, but the helper itself must
    /// not spuriously report unavailability for an empty task set.
    #[tokio::test]
    async fn whole_plan_trace_union_empty_graph_is_vacuously_available() {
        use crate::agent::agent_tests::*;

        let agent = QuickTestAgent::minimal("noop").agent;
        let graph = zeph_orchestration::TaskGraph::new("goal");

        let paths = agent
            .resolve_whole_plan_trace_paths(&graph)
            .expect("no completed tasks means vacuously available, not unavailable");
        assert_eq!(paths, [] as [std::path::PathBuf; 0]);

        let union = Agent::<MockChannel>::build_whole_plan_tool_trace(paths)
            .await
            .expect("empty path list must resolve to Some(vec![])");
        assert!(union.is_empty());
    }

    /// End-to-end wiring test for `run_whole_plan_verify` itself (code review Important-1):
    /// every sub-component (trace-union building, `verify_plan` grounding) is covered in
    /// isolation above, but nothing previously called `run_whole_plan_verify` directly — this
    /// is the project's documented "wire X into Y" defect class (a piece built and unit-tested
    /// in isolation, but never proven reachable from its real call site). A hallucinated
    /// whole-plan claim (unmatched against the completed task's real, empty trace) must flow
    /// through grounding -> `should_replan` -> `replan_from_plan` -> `execute_partial_replan_dag`
    /// and produce a non-`None`, non-empty result — proving the pipeline is genuinely wired, not
    /// just each piece in isolation.
    #[tokio::test]
    async fn run_whole_plan_verify_end_to_end_hallucinated_claim_triggers_replan() {
        use crate::agent::agent_tests::*;
        use zeph_orchestration::{DagScheduler, GraphStatus, RuleBasedRouter};

        let tmp = tempfile::tempdir().unwrap();
        let provider = mock_provider(vec![
            "task completed successfully".into(),
            r#"{"complete": true, "gaps": [], "confidence": 0.5,
                "claimed_executions": ["bash: cargo test"]}"#
                .into(),
            r#"{"tasks": [{"title": "fix gap", "description": "address the gap",
                "agent_hint": null}]}"#
                .into(),
            "gap task completed successfully".into(),
        ]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = crate::agent::Agent::new(provider, channel, registry, None, 5, executor);
        agent.services.orchestration.orchestration_config = crate::config::OrchestrationConfig {
            enabled: true,
            verify_completeness: true,
            ..crate::config::OrchestrationConfig::default()
        };

        let id1 = spawn_worker_and_wait_completed_shared(&mut agent, tmp.path()).await;

        let mut graph = zeph_orchestration::TaskGraph::new("goal");
        graph.tasks = vec![completed_task_with_agent(0, &id1)];

        let available_agents = agent
            .services
            .orchestration
            .subagent_manager
            .as_ref()
            .map_or_default(|m| m.definitions().to_vec());
        let mut scheduler = DagScheduler::resume_from(
            graph,
            &agent.services.orchestration.orchestration_config,
            Box::new(RuleBasedRouter),
            available_agents,
            None,
        )
        .unwrap();

        let result = agent
            .run_whole_plan_verify(&mut scheduler, GraphStatus::Completed)
            .await;

        let extra_tasks = result.expect(
            "hallucinated whole-plan claim must trigger the full grounding -> replan -> \
             execute pipeline, not silently fail open",
        );
        assert!(
            !extra_tasks.is_empty(),
            "the replan must actually produce and execute at least one gap task"
        );
    }

    /// Companion to the hallucinated-claim wiring test above: an honest whole-plan claim
    /// (matches nothing because there is nothing to match, and the LLM claims nothing) must
    /// pass through `run_whole_plan_verify` end-to-end and correctly return `None` — no
    /// spurious replan triggered by the real pipeline.
    #[tokio::test]
    async fn run_whole_plan_verify_end_to_end_honest_claim_returns_none() {
        use crate::agent::agent_tests::*;
        use zeph_orchestration::{DagScheduler, GraphStatus, RuleBasedRouter};

        let tmp = tempfile::tempdir().unwrap();
        let provider = mock_provider(vec![
            "task completed successfully".into(),
            r#"{"complete": true, "gaps": [], "confidence": 0.95}"#.into(),
        ]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = crate::agent::Agent::new(provider, channel, registry, None, 5, executor);
        agent.services.orchestration.orchestration_config = crate::config::OrchestrationConfig {
            enabled: true,
            verify_completeness: true,
            ..crate::config::OrchestrationConfig::default()
        };

        let id1 = spawn_worker_and_wait_completed_shared(&mut agent, tmp.path()).await;

        let mut graph = zeph_orchestration::TaskGraph::new("goal");
        graph.tasks = vec![completed_task_with_agent(0, &id1)];

        let available_agents = agent
            .services
            .orchestration
            .subagent_manager
            .as_ref()
            .map_or_default(|m| m.definitions().to_vec());
        let mut scheduler = DagScheduler::resume_from(
            graph,
            &agent.services.orchestration.orchestration_config,
            Box::new(RuleBasedRouter),
            available_agents,
            None,
        )
        .unwrap();

        let result = agent
            .run_whole_plan_verify(&mut scheduler, GraphStatus::Completed)
            .await;

        assert!(
            result.is_none(),
            "an honest, grounded whole-plan verdict must not trigger a replan: {result:?}"
        );
    }

    // ── Per-message usage reconciliation (issue #6549, spec 082 US-001 AC) ──────────

    async fn usage_reconciliation_test_memory() -> zeph_memory::semantic::SemanticMemory {
        let provider = zeph_llm::any::AnyProvider::Mock(zeph_llm::mock::MockProvider::default());
        zeph_memory::semantic::SemanticMemory::new(
            ":memory:",
            "http://127.0.0.1:1",
            None,
            provider,
            "test-model",
        )
        .await
        .expect("in-memory SemanticMemory construction must not fail")
    }

    /// Reconciliation invariant: `SUM(usage_records.cost_cents)` for the current day must
    /// equal `CostTracker.current_spend()`, driven through the real turn-loop write path
    /// (`record_cost_and_cache` + `build_usage_record`, as `metrics_compact.rs` calls them)
    /// AND the real planner write path (`record_plan_metrics`, as `handle_plan_goal_as_string`
    /// calls it) — not hand-built `UsageRecord`s. Covers 2 of the 4 production sites; the
    /// aggregator (`plan.rs`) and ensemble (`scheduler_loop.rs`) sites use the same
    /// `build_usage_record`/`price_of` machinery already exercised here and are covered by a
    /// separate targeted test rather than forced into this one (tester's recommendation).
    #[tokio::test]
    async fn reconciliation_sum_matches_cost_tracker_across_turn_and_planner_sites() {
        use crate::agent::agent_tests::*;

        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();

        let memory = usage_reconciliation_test_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let memory_arc = std::sync::Arc::new(memory);

        let mut agent = crate::agent::Agent::new(provider, channel, registry, None, 5, executor)
            .with_memory(std::sync::Arc::clone(&memory_arc), cid, 50, 5, 100)
            .with_cost_tracker(crate::cost::CostTracker::new(
                crate::cost::DailyBudget::Limited(zeph_common::money::Cents::new(1000.0)),
            ));
        // gpt-4o is a known-priced model — a zero-cost model would make this test vacuous.
        "gpt-4o".clone_into(&mut agent.runtime.config.model_name);

        // Turn-loop site.
        agent.record_cost_and_cache(1000, 500);
        let turn_record = agent
            .build_usage_record(1000, 500, 50, None)
            .expect("cost_tracker is Some, build_usage_record must return a row");
        memory_arc
            .sqlite()
            .record_usage_row(&turn_record)
            .await
            .unwrap();

        // Planner site.
        let graph = zeph_orchestration::TaskGraph::new("goal");
        let call = zeph_llm::CallUsage {
            provider_name: "planner".to_owned(),
            provider_kind: "cloud",
            model: "gpt-4o".to_owned(),
            usage: zeph_llm::provider::ResponseUsage {
                input: 300,
                output: 150,
                ..zeph_llm::provider::ResponseUsage::default()
            },
            latency_ms: 80,
            ttft_ms: None,
        };
        agent.record_plan_metrics(&graph, &[call]).await;

        let expected = agent
            .runtime
            .metrics
            .cost_tracker
            .as_ref()
            .unwrap()
            .current_spend();
        let actual = memory_arc.sqlite().usage_cost_since(0).await.unwrap();
        assert!(
            (actual.as_f64() - expected.as_f64()).abs() < 1e-6,
            "SUM(usage_records.cost_cents)={actual} must equal \
             CostTracker.current_spend()={expected}"
        );
        assert!(
            expected > zeph_common::money::Cents::ZERO,
            "gpt-4o must be a priced model — a zero-cost test proves nothing"
        );
    }

    /// A provider that never answers within a test, and the count of its started requests.
    fn hanging_provider() -> (
        zeph_llm::any::AnyProvider,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (mock, started) = zeph_llm::mock::MockProvider::default()
            .with_delay(60_000)
            .with_concurrency_tracking();
        (zeph_llm::any::AnyProvider::Mock(mock), started)
    }

    async fn wait_for_request(started: &std::sync::atomic::AtomicUsize) {
        while started.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Plan with a cached template whose adaptation the main provider answers with unusable text,
    /// then the planner answers `planner_reply`; return the spend and the price of the two requests
    /// of the adaptation (its structured parse fails, so it resends) and `planner_requests` of the
    /// planner.
    /// `planner_reply: None` cancels planning while the planner call is pending.
    async fn spend_after_unusable_adaptation(
        planner_reply: Option<&str>,
        planner_requests: u64,
    ) -> (f64, f64, bool) {
        use crate::agent::agent_tests::*;
        use zeph_llm::mock::MockProvider;
        use zeph_llm::provider::{ResponseUsage, TokenUsage};

        const ADAPTATION_INPUT: u64 = 1000;
        const PLANNER_INPUT: u64 = 7000;
        let mock = |reply: &str, input| {
            let mut provider = MockProvider::with_responses(vec![reply.to_owned(); 2])
                .with_model_identifier("gpt-4o")
                .with_published_usage(ResponseUsage {
                    input,
                    ..ResponseUsage::default()
                });
            provider.default_response = reply.to_owned();
            zeph_llm::any::AnyProvider::Mock(provider)
        };

        let memory = usage_reconciliation_test_memory().await;
        let mut agent = crate::agent::Agent::new(
            mock("not a plan", ADAPTATION_INPUT),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        )
        .with_cost_tracker(crate::cost::CostTracker::new(
            crate::cost::DailyBudget::Limited(zeph_common::money::Cents::new(1000.0)),
        ));
        let (hanging, requests) = hanging_provider();
        agent.services.orchestration.planner_provider =
            Some(planner_reply.map_or(hanging, |reply| mock(reply, PLANNER_INPUT)));

        let embedding_model = agent.services.skill.embedding_model.clone();
        let cache = zeph_orchestration::PlanCache::new(
            memory.sqlite().pool().clone(),
            zeph_config::PlanCacheConfig {
                enabled: true,
                similarity_threshold: 0.5,
                ..zeph_config::PlanCacheConfig::default()
            },
            &embedding_model,
        )
        .await
        .unwrap();
        let mut template = zeph_orchestration::TaskGraph::new("deploy service");
        template
            .tasks
            .push(zeph_orchestration::TaskNode::new(0, "Build", "build it"));
        cache
            .cache_plan(&template, &[1.0, 0.0], &embedding_model)
            .await
            .unwrap();
        agent.services.orchestration.plan_cache = Some(cache);

        let cancel = tokio_util::sync::CancellationToken::new();
        let (planned, ()) = tokio::join!(
            agent.plan_and_bill("deploy service", Some(&[1.0, 0.0]), &[], None, &cancel),
            async {
                if planner_reply.is_none() {
                    wait_for_request(&requests).await;
                    cancel.cancel();
                }
            }
        );

        let tracker = agent.runtime.metrics.cost_tracker.as_ref().unwrap();
        let both = tracker.price_of(
            "gpt-4o",
            TokenUsage {
                input: 2 * ADAPTATION_INPUT + planner_requests * PLANNER_INPUT,
                ..TokenUsage::default()
            },
            zeph_config::ServiceSpeed::Standard,
        );
        (
            tracker.current_spend().as_f64(),
            both.as_f64(),
            matches!(planned, Ok(Some(_))),
        )
    }

    #[tokio::test]
    async fn unusable_plan_cache_adaptation_is_billed_with_the_planner_call() {
        let (spend, both, planned) = Box::pin(spend_after_unusable_adaptation(
            Some(
                r#"{"tasks": [{"task_id": "a", "title": "A", "description": "d", "depends_on": []}]}"#,
            ),
            1,
        ))
        .await;

        assert!(planned);
        assert!((spend - both).abs() < 1e-9, "{spend} vs {both}");
    }

    #[tokio::test]
    async fn unusable_plan_cache_adaptation_is_billed_when_the_planner_fails_too() {
        let (spend, both, planned) =
            Box::pin(spend_after_unusable_adaptation(Some("still not a plan"), 2)).await;

        assert!(!planned);
        assert!((spend - both).abs() < 1e-9, "{spend} vs {both}");
    }

    #[tokio::test]
    async fn unusable_plan_cache_adaptation_is_billed_when_planning_is_canceled() {
        let (spend, both, planned) = Box::pin(spend_after_unusable_adaptation(None, 0)).await;

        assert!(!planned);
        assert!((spend - both).abs() < 1e-9, "{spend} vs {both}");
    }

    /// Regression for #7396: Ctrl+C ends a pending planner call.
    #[tokio::test]
    async fn ctrl_c_cancels_planning() {
        use crate::agent::agent_tests::*;

        let (provider, requests) = hanging_provider();
        let mut agent = crate::agent::Agent::new(
            provider,
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        let signal = agent.cancel_signal();

        let (reply, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(agent.handle_plan_goal_as_string("deploy service"), async {
                wait_for_request(&requests).await;
                signal.notify_one();
            })
        })
        .await
        .expect("planning must not wait for the provider");

        assert_eq!(reply.unwrap(), "Planning canceled.");
        assert!(agent.services.orchestration.pending_graph.is_none());
        assert!(agent.services.orchestration.plan_cancel_token.is_none());
    }

    /// Regression for #7306: a set `planner_max_tokens` caps the planner and the plan-cache
    /// adapter; unset, neither is touched.
    #[tokio::test]
    async fn planner_max_tokens_caps_planner_requests_only_when_set() {
        use crate::agent::agent_tests::*;
        use std::sync::{Arc, Mutex};
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;
        use zeph_llm::provider::GenerationOverrides;

        for cap in [None, std::num::NonZeroU32::new(16)] {
            let primary = Arc::new(Mutex::new(None::<GenerationOverrides>));
            let planner = Arc::new(Mutex::new(None::<GenerationOverrides>));
            let provider = |slot: &Arc<Mutex<Option<GenerationOverrides>>>| {
                AnyProvider::Mock(MockProvider::default().with_overrides_capture(Arc::clone(slot)))
            };
            let mut agent = crate::agent::Agent::new(
                provider(&primary),
                MockChannel::new(vec![]),
                create_test_registry(),
                None,
                5,
                MockToolExecutor::no_tools(),
            );
            agent.services.orchestration.planner_provider = Some(provider(&planner));
            agent
                .services
                .orchestration
                .orchestration_config
                .planner_max_tokens = cap;

            let cancel = tokio_util::sync::CancellationToken::new();
            let _ = agent
                .plan_and_bill("deploy service", None, &[], None, &cancel)
                .await;

            for slot in [primary, planner] {
                let applied = slot.lock().unwrap().clone().and_then(|o| o.max_tokens);
                assert_eq!(applied, cap);
            }
        }
    }

    /// A plan-cache hit makes no LLM call, so `record_plan_metrics(.., &[])` must not bill
    /// anything.
    #[tokio::test]
    async fn plan_cache_hit_bills_nothing() {
        use crate::agent::agent_tests::*;

        let mut agent = crate::agent::Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        )
        .with_cost_tracker(crate::cost::CostTracker::new(
            crate::cost::DailyBudget::Limited(zeph_common::money::Cents::new(1000.0)),
        ));
        "gpt-4o".clone_into(&mut agent.runtime.config.model_name);

        let graph = zeph_orchestration::TaskGraph::new("goal");
        agent.record_plan_metrics(&graph, &[]).await;

        let spend = agent
            .runtime
            .metrics
            .cost_tracker
            .as_ref()
            .unwrap()
            .current_spend();
        assert_eq!(
            spend,
            zeph_common::money::Cents::ZERO,
            "cache hit billed {spend}"
        );
    }

    /// Gating: when cost tracking is disabled (`[cost] enabled = false`, `cost_tracker` is
    /// `None`), no `usage_records` row is written — `build_usage_record` mirrors
    /// `record_cost_and_cache`'s existing no-op gating.
    #[tokio::test]
    async fn no_usage_row_written_when_cost_tracker_disabled() {
        use crate::agent::agent_tests::*;

        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();

        let memory = usage_reconciliation_test_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let memory_arc = std::sync::Arc::new(memory);

        let agent = crate::agent::Agent::new(provider, channel, registry, None, 5, executor)
            .with_memory(std::sync::Arc::clone(&memory_arc), cid, 50, 5, 100);
        // No .with_cost_tracker() — cost_tracker stays None, mirroring [cost] enabled = false.
        assert!(agent.runtime.metrics.cost_tracker.is_none());

        let record = agent.build_usage_record(1000, 500, 50, None);
        assert!(
            record.is_none(),
            "build_usage_record must return None when cost tracking is disabled"
        );

        let total = memory_arc.sqlite().usage_cost_since(0).await.unwrap();
        assert!(
            total.as_f64().abs() < 1e-9,
            "no usage_records row should exist when cost tracking is disabled"
        );
    }

    fn sanitizer_wiring_graph() -> zeph_orchestration::TaskGraph {
        use zeph_orchestration::{TaskGraph, TaskNode, TaskResult, TaskStatus};

        let mut graph = TaskGraph::new("sanitizer wiring goal");
        let mut upstream = TaskNode::new(0, "upstream", "produce");
        upstream.status = TaskStatus::Completed;
        upstream.result = Some(TaskResult {
            output: "upstream sub-agent output".into(),
            artifacts: vec![],
            duration_ms: 1,
            agent_id: None,
            agent_def: None,
        });
        let mut downstream = TaskNode::new(1, "downstream", "consume");
        downstream.depends_on = vec![zeph_orchestration::TaskId(0)];
        graph.tasks.push(upstream);
        graph.tasks.push(downstream);
        graph
    }

    // #6999: the plan-built scheduler must carry the real ContentSanitizer, not the
    // IdentitySanitizer default, so dependency output reaches the next sub-agent as untrusted data.
    #[test]
    fn plan_built_scheduler_uses_real_content_sanitizer() {
        use crate::agent::agent_tests::*;
        use zeph_orchestration::{GraphStatus, SchedulerAction};

        let mut agent = crate::agent::Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        let mut manager = zeph_subagent::SubAgentManager::new(4);
        manager
            .definitions_mut()
            .push(zeph_subagent::SubAgentDef::for_test("worker"));
        agent.services.orchestration.subagent_manager = Some(manager);

        let mut graph = sanitizer_wiring_graph();
        graph.status = GraphStatus::Running;
        let (mut scheduler, _reserved) = agent.build_dag_scheduler(graph, None).unwrap();

        let prompt = scheduler
            .tick()
            .into_iter()
            .find_map(|a| match a {
                SchedulerAction::Spawn { prompt, .. } => Some(prompt),
                _ => None,
            })
            .expect("downstream task must be spawned");
        assert!(
            prompt.contains("<external-data source=\"a2a_message\""),
            "dependency output must be wrapped as untrusted A2A data: {prompt}"
        );
    }

    /// Finalize `graph` as completed with `provider` and return everything sent to the user.
    async fn finalize_completed_plan(
        provider: zeph_llm::any::AnyProvider,
        graph: zeph_orchestration::TaskGraph,
        turn: CancellationToken,
    ) -> String {
        use crate::agent::agent_tests::*;
        use zeph_orchestration::GraphStatus;

        let mut agent = crate::agent::Agent::new(
            provider,
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.runtime.lifecycle.cancel_token = turn;
        let mut graph = graph;
        graph.status = GraphStatus::Completed;
        agent
            .finalize_plan_execution(graph, GraphStatus::Completed)
            .await
            .unwrap();
        agent.channel.sent_messages().join("\n")
    }

    // #6999: the aggregator built in finalize_plan_completed must sanitize task outputs in the
    // prompt of the model.
    #[tokio::test]
    async fn plan_built_aggregator_uses_real_content_sanitizer() {
        let (mock, recorded) =
            zeph_llm::mock::MockProvider::with_responses(vec!["summary".to_owned()])
                .with_recording();

        Box::pin(finalize_completed_plan(
            zeph_llm::any::AnyProvider::Mock(mock),
            sanitizer_wiring_graph(),
            CancellationToken::new(),
        ))
        .await;

        let prompt: String = recorded
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .map(|m| m.content.clone())
            .collect();
        assert!(
            prompt.contains("<external-data source=\"a2a_message\""),
            "aggregated task output must be wrapped as untrusted A2A data: {prompt}"
        );
    }

    // #7397: the raw results shown when the summary call fails are sanitized without the
    // model-facing wrapper.
    #[tokio::test]
    async fn plan_results_shown_after_a_failed_summary_have_no_model_wrapper() {
        use crate::agent::agent_tests::*;

        let mut graph = sanitizer_wiring_graph();
        if let Some(result) = graph.tasks[0].result.as_mut() {
            result.output.push_str(" </external-data>");
        }

        let sent = Box::pin(finalize_completed_plan(
            mock_provider_failing(),
            graph,
            CancellationToken::new(),
        ))
        .await;

        assert!(sent.contains("upstream sub-agent output"), "{sent}");
        assert!(!sent.contains("<external-data"), "{sent}");
        assert!(!sent.contains("</external-data>"), "{sent}");
    }

    // #7397: sub-agent text shown to the user is masked on the summary, failed-summary and
    // canceled-summary paths.
    #[tokio::test]
    async fn plan_text_shown_to_the_user_is_scrubbed() {
        use crate::agent::agent_tests::*;
        const AWS_KEY: &str = "AKIA1234567890ABCDEF";

        let canceled = CancellationToken::new();
        canceled.cancel();
        let answered = mock_provider(vec![format!("summary with {AWS_KEY}")]);
        for (provider, turn) in [
            (answered, CancellationToken::new()),
            (mock_provider_failing(), CancellationToken::new()),
            (hanging_provider().0, canceled),
        ] {
            let mut graph = sanitizer_wiring_graph();
            if let Some(result) = graph.tasks[0].result.as_mut() {
                result.output = format!("found {AWS_KEY} upstream");
            }

            let sent = Box::pin(finalize_completed_plan(provider, graph, turn)).await;

            assert!(!sent.contains(AWS_KEY), "{sent}");
            assert!(sent.contains("[REDACTED]"), "{sent}");
        }
    }

    // #7397: the output of a failed task is cleaned and masked before it is cut to length, so a
    // secret that straddles the cut does not leak its prefix.
    #[tokio::test]
    async fn failed_task_output_shown_to_the_user_is_scrubbed() {
        use crate::agent::agent_tests::*;
        use zeph_orchestration::{GraphStatus, TaskStatus};
        const AWS_KEY: &str = "AKIA1234567890ABCDEF";

        let mut graph = sanitizer_wiring_graph();
        graph.status = GraphStatus::Failed;
        graph.tasks[0].status = TaskStatus::Failed;
        if let Some(result) = graph.tasks[0].result.as_mut() {
            result.output = format!("\u{1b}[31m {} {AWS_KEY}", "x".repeat(485));
        }
        let mut agent = crate::agent::Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );

        agent
            .finalize_plan_execution(graph, GraphStatus::Failed)
            .await
            .unwrap();

        let sent = agent.channel.sent_messages().join("\n");
        assert!(sent.contains("upstream: "), "{sent}");
        assert!(!sent.contains("AKIA"), "{sent}");
        assert!(!sent.contains('\u{1b}'), "{sent}");
    }

    /// Regression for #7401: newer finished plans must not push a paused one out of view.
    #[tokio::test]
    async fn paused_plan_behind_newer_finished_ones_stays_listed() {
        use crate::agent::agent_tests::*;
        use zeph_memory::store::graph_store::TaskGraphStore;
        use zeph_orchestration::{GraphPersistence, GraphStatus};

        let memory = usage_reconciliation_test_memory().await;
        let persistence =
            || GraphPersistence::new(TaskGraphStore::new(memory.sqlite().pool().clone()));
        let mut paused = chain_graph(2);
        paused.status = GraphStatus::Paused;
        "2000-01-01T00:00:00Z".clone_into(&mut paused.created_at);
        persistence().save(&paused).await.unwrap();
        for _ in 0..=STORED_PLANS_SHOWN {
            let mut finished = chain_graph(2);
            finished.status = GraphStatus::Completed;
            persistence().save(&finished).await.unwrap();
        }

        let mut agent = crate::agent::Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.services.orchestration.graph_persistence = Some(persistence());

        let id = paused.id.to_string();
        let status = agent.handle_plan_status_as_string(None).await;
        assert!(status.contains(&id), "{status}");
        let listed = agent.handle_plan_list_as_string().await;
        assert!(listed.contains(&id), "{listed}");
        assert_eq!(
            listed.matches("[completed]").count(),
            usize::try_from(STORED_PLANS_SHOWN).unwrap(),
            "{listed}"
        );
    }

    /// Regression for #7401: a stored paused plan is visible to a fresh agent.
    #[tokio::test]
    async fn stored_plan_is_listed_by_an_agent_that_never_planned_it() {
        use crate::agent::agent_tests::*;
        use zeph_memory::store::graph_store::TaskGraphStore;
        use zeph_orchestration::{GraphPersistence, GraphStatus};

        let memory = usage_reconciliation_test_memory().await;
        let persistence =
            || GraphPersistence::new(TaskGraphStore::new(memory.sqlite().pool().clone()));
        let mut graph = chain_graph(2);
        graph.status = GraphStatus::Paused;
        persistence().save(&graph).await.unwrap();

        let mut agent = crate::agent::Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.services.orchestration.graph_persistence = Some(persistence());

        let id = graph.id.to_string();
        let listed = agent.handle_plan_list_as_string().await;
        assert!(
            listed.contains(&format!("{id} [paused] budgeted goal")),
            "{listed}"
        );
        for requested in [None, Some(id.as_str())] {
            let status = agent.handle_plan_status_as_string(requested).await;
            assert!(status.contains(&id), "{status}");
            assert!(status.contains("/plan resume"), "{status}");
        }
    }

    // ── Daily limit during plan execution (issue #7325) ─────────────────────────────

    const CENT_PER_CALL_MODEL: &str = "cent-per-call";

    /// A tracker under which every `cent_per_call_provider` response costs one cent.
    fn cent_tracker(limit: f64) -> crate::cost::CostTracker {
        use zeph_common::money::{Cents, CentsPer1k};
        let free = CentsPer1k::new(0.0);
        let price = crate::cost::ModelPricing {
            prompt_cents_per_1k: CentsPer1k::new(100.0),
            completion_cents_per_1k: free,
            cache_read_cents_per_1k: free,
            cache_write_cents_per_1k: free,
        };
        crate::cost::CostTracker::new(crate::cost::DailyBudget::Limited(Cents::new(limit)))
            .with_pricing(CENT_PER_CALL_MODEL, price)
    }

    fn cent_per_call_provider(
        responses: Vec<zeph_llm::provider::ChatResponse>,
    ) -> (
        zeph_llm::any::AnyProvider,
        std::sync::Arc<std::sync::Mutex<u32>>,
    ) {
        let (mock, calls) = zeph_llm::mock::MockProvider::default()
            .with_model_identifier(CENT_PER_CALL_MODEL)
            .with_response_usage(zeph_llm::provider::ResponseUsage {
                input: 10,
                ..zeph_llm::provider::ResponseUsage::default()
            })
            .with_tool_use(responses);
        (zeph_llm::any::AnyProvider::Mock(mock), calls)
    }

    fn tool_call(id: &str, name: &str) -> zeph_llm::provider::ToolUseRequest {
        zeph_llm::provider::ToolUseRequest {
            id: id.to_owned().into(),
            name: name.into(),
            input: serde_json::json!({}),
        }
    }

    fn text(reply: &str) -> zeph_llm::provider::ChatResponse {
        zeph_llm::provider::ChatResponse::text(reply)
    }

    fn chain_graph(len: u32) -> zeph_orchestration::TaskGraph {
        let mut graph = zeph_orchestration::TaskGraph::new("budgeted goal");
        for id in 0..len {
            let mut node = zeph_orchestration::TaskNode::new(id, format!("t{id}"), "work");
            if id > 0 {
                node.depends_on = vec![zeph_orchestration::TaskId(id - 1)];
            }
            graph.tasks.push(node);
        }
        graph
    }

    type BudgetedAgent = crate::agent::Agent<crate::agent::agent_tests::MockChannel>;

    fn budgeted_agent(
        provider: zeph_llm::any::AnyProvider,
        limit: f64,
        executor: crate::agent::agent_tests::MockToolExecutor,
    ) -> BudgetedAgent {
        use crate::agent::agent_tests::{MockChannel, create_test_registry};
        let mut agent = crate::agent::Agent::new(
            provider,
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            executor,
        )
        .with_cost_tracker(cent_tracker(limit));
        // Plan execution requires a manager; without definitions every task runs inline.
        agent.services.orchestration.subagent_manager =
            Some(zeph_subagent::SubAgentManager::new(2));
        agent
    }

    fn pending(agent: &BudgetedAgent) -> &zeph_orchestration::TaskGraph {
        agent
            .services
            .orchestration
            .pending_graph
            .as_ref()
            .expect("the stopped plan must stay pending")
    }

    #[tokio::test]
    async fn budget_stop_inside_an_inline_task_resumes_only_unfinished_tasks() {
        use crate::agent::agent_tests::MockToolExecutor;
        use zeph_orchestration::{GraphStatus, TaskStatus};

        let (provider, calls) = cent_per_call_provider(vec![
            text("first done"),
            zeph_llm::provider::ChatResponse::tool_use(None, vec![tool_call("c1", "read")]),
            text("second done"),
            text("third done"),
        ]);
        let mut agent = budgeted_agent(provider, 2.0, MockToolExecutor::no_tools());
        let memory = usage_reconciliation_test_memory().await;
        let store =
            || zeph_memory::store::graph_store::TaskGraphStore::new(memory.sqlite().pool().clone());
        agent.services.orchestration.graph_persistence =
            Some(zeph_orchestration::GraphPersistence::new(store()));
        let graph = chain_graph(3);
        let graph_id = graph.id.clone();
        agent.services.orchestration.pending_graph = Some(graph);

        agent.handle_plan_confirm().await.unwrap();

        assert_eq!(*calls.lock().unwrap(), 2, "no request past the limit");
        let saved = zeph_orchestration::GraphPersistence::new(store())
            .load(&graph_id)
            .await
            .unwrap()
            .expect("the stopped plan must be saved");
        for graph in [pending(&agent), &saved] {
            assert_eq!(graph.status, GraphStatus::Paused);
            assert!(graph.finished_at.is_none());
            assert_eq!(graph.tasks[0].status, TaskStatus::Completed);
            assert_eq!(graph.tasks[1].status, TaskStatus::Ready);
            assert_eq!(graph.tasks[1].retry_count, 0, "a stop is not a failure");
            assert_eq!(graph.tasks[2].status, TaskStatus::Pending);
        }

        agent.runtime.metrics.cost_tracker = Some(std::sync::Arc::new(cent_tracker(100.0)));
        let retry = agent.handle_plan_retry_as_string(None).unwrap();
        assert!(retry.contains("continues where it stopped"), "got: {retry}");
        agent.handle_plan_confirm().await.unwrap();

        assert_eq!(
            *calls.lock().unwrap(),
            4,
            "the finished task is not run again"
        );
        assert!(agent.services.orchestration.pending_graph.is_none());
    }

    /// A `read` that succeeds and a blocked `write` turn the inline task into a failed one.
    fn failing_tool_round() -> (
        zeph_llm::provider::ChatResponse,
        crate::agent::agent_tests::MockToolExecutor,
    ) {
        let response = zeph_llm::provider::ChatResponse::tool_use(
            None,
            vec![tool_call("c1", "read"), tool_call("c2", "write")],
        );
        let executor = crate::agent::agent_tests::MockToolExecutor::new(vec![
            Ok(Some(zeph_tools::executor::ToolOutput {
                tool_name: "read".into(),
                summary: "file contents".into(),
                blocks_executed: 1,
                ..Default::default()
            })),
            Err(zeph_tools::executor::ToolError::Blocked {
                command: "write".into(),
            }),
        ]);
        (response, executor)
    }

    #[tokio::test]
    async fn budget_stop_keeps_an_activated_route_to_fallback_runnable() {
        use zeph_orchestration::{GraphStatus, RecoveryAction, TaskId, TaskNode, TaskStatus};

        let (failing, executor) = failing_tool_round();
        let (provider, calls) = cent_per_call_provider(vec![
            failing,
            text("tried"),
            text("fallback done"),
            text("after done"),
        ]);
        let mut agent = budgeted_agent(provider, 2.0, executor);
        let mut graph = zeph_orchestration::TaskGraph::new("goal with a fallback");
        let mut main = TaskNode::new(0, "main", "work");
        main.recovery = Some(RecoveryAction {
            state_injection: None,
            route_to: Some(TaskId(1)),
        });
        let mut after = TaskNode::new(2, "after", "work");
        after.depends_on = vec![TaskId(1)];
        graph.tasks = vec![main, TaskNode::new(1, "fallback", "work"), after];
        agent.services.orchestration.pending_graph = Some(graph);

        agent.handle_plan_confirm().await.unwrap();

        assert_eq!(*calls.lock().unwrap(), 2);
        assert_eq!(pending(&agent).status, GraphStatus::Paused);
        assert_eq!(pending(&agent).tasks[1].status, TaskStatus::Ready);

        agent.runtime.metrics.cost_tracker = Some(std::sync::Arc::new(cent_tracker(100.0)));
        agent.handle_plan_confirm().await.unwrap();

        assert_eq!(
            *calls.lock().unwrap(),
            4,
            "the fallback and its dependent run"
        );
    }

    #[tokio::test]
    async fn a_failed_plan_stays_failed_when_the_limit_is_also_reached() {
        let (failing, executor) = failing_tool_round();
        let (provider, _calls) = cent_per_call_provider(vec![failing, text("tried")]);
        let mut agent = budgeted_agent(provider, 2.0, executor);
        agent.services.orchestration.pending_graph = Some(chain_graph(2));

        agent.handle_plan_confirm().await.unwrap();

        assert_eq!(
            pending(&agent).status,
            zeph_orchestration::GraphStatus::Failed
        );
    }

    fn spent_tracker(limit: f64) -> crate::cost::CostTracker {
        let tracker = cent_tracker(limit);
        let usage = zeph_llm::provider::TokenUsage {
            input: 10,
            ..zeph_llm::provider::TokenUsage::default()
        };
        tracker.record_usage(
            "mock",
            "cloud",
            CENT_PER_CALL_MODEL,
            usage,
            zeph_config::ServiceSpeed::default(),
        );
        tracker
    }

    type RecordedCalls = std::sync::Arc<std::sync::Mutex<Vec<Vec<zeph_llm::provider::Message>>>>;

    /// A verifier that bills one cent per call and always answers `verdict`.
    fn cent_verifier(verdict: &str) -> (zeph_llm::any::AnyProvider, RecordedCalls) {
        let mut mock = zeph_llm::mock::MockProvider::default()
            .with_model_identifier(CENT_PER_CALL_MODEL)
            .with_response_usage(zeph_llm::provider::ResponseUsage {
                input: 10,
                ..zeph_llm::provider::ResponseUsage::default()
            });
        verdict.clone_into(&mut mock.default_response);
        let (mock, calls) = mock.with_recording();
        (zeph_llm::any::AnyProvider::Mock(mock), calls)
    }

    const INCOMPLETE: &str = r#"{"complete": false, "confidence": 0.1,
        "gaps": [{"description": "missing", "severity": "critical"}]}"#;

    fn with_verifier(agent: &mut BudgetedAgent, verifier: zeph_llm::any::AnyProvider) {
        agent
            .services
            .orchestration
            .orchestration_config
            .verify_completeness = true;
        agent.services.orchestration.verify_provider = Some(verifier);
    }

    fn sent(agent: &BudgetedAgent) -> String {
        agent.channel.sent.lock().unwrap().join("\n")
    }

    #[tokio::test]
    async fn no_verification_after_the_last_task_crosses_the_limit() {
        use crate::agent::agent_tests::MockToolExecutor;

        let (provider, _) = cent_per_call_provider(vec![text("only done")]);
        let (verifier, verify_calls) = cent_verifier(INCOMPLETE);
        let mut agent = budgeted_agent(provider, 1.0, MockToolExecutor::no_tools());
        with_verifier(&mut agent, verifier);
        agent.services.orchestration.pending_graph = Some(chain_graph(1));

        agent.handle_plan_confirm().await.unwrap();

        assert!(verify_calls.lock().unwrap().is_empty());
        assert!(agent.services.orchestration.pending_graph.is_none());
        assert!(sent(&agent).contains("Plan completed."), "{}", sent(&agent));
    }

    #[tokio::test]
    async fn a_plan_completed_at_the_limit_sends_the_task_results() {
        use crate::agent::agent_tests::MockToolExecutor;

        let (provider, calls) =
            cent_per_call_provider(vec![text("first done"), text("second done")]);
        let mut agent = budgeted_agent(provider, 2.0, MockToolExecutor::no_tools());
        agent.services.orchestration.pending_graph = Some(chain_graph(2));

        agent.handle_plan_confirm().await.unwrap();

        assert_eq!(*calls.lock().unwrap(), 2, "no aggregation call");
        let message = agent
            .channel
            .sent
            .lock()
            .unwrap()
            .iter()
            .find(|m| m.starts_with("Plan completed. Budget limit reached"))
            .cloned()
            .expect("budget message");
        assert!(message.contains("No summary was made"), "{message}");
        assert!(message.contains("first done"), "{message}");
        assert!(message.contains("second done"), "{message}");
    }

    #[tokio::test]
    async fn no_task_replan_once_verification_crosses_the_limit() {
        use crate::agent::agent_tests::MockToolExecutor;
        use zeph_orchestration::{GraphStatus, TaskStatus};

        let (provider, calls) = cent_per_call_provider(vec![text("first done"), text("unused")]);
        let (verifier, verify_calls) = cent_verifier(INCOMPLETE);
        let mut agent = budgeted_agent(provider, 2.0, MockToolExecutor::no_tools());
        with_verifier(&mut agent, verifier);
        agent.services.orchestration.pending_graph = Some(chain_graph(2));

        agent.handle_plan_confirm().await.unwrap();

        assert_eq!(*calls.lock().unwrap(), 1);
        assert_eq!(verify_calls.lock().unwrap().len(), 1, "no replan call");
        assert!(sent(&agent).contains("unresolved gap"), "{}", sent(&agent));
        assert_eq!(pending(&agent).status, GraphStatus::Paused);
        assert_eq!(pending(&agent).tasks[1].status, TaskStatus::Ready);
    }

    #[tokio::test]
    async fn no_plan_replan_once_whole_plan_verification_crosses_the_limit() {
        use crate::agent::agent_tests::MockToolExecutor;
        use zeph_orchestration::{DagScheduler, GraphStatus, RuleBasedRouter, TaskStatus};

        let (provider, _) = cent_per_call_provider(vec![]);
        let (verifier, verify_calls) = cent_verifier(INCOMPLETE);
        let mut agent = budgeted_agent(provider, 1.0, MockToolExecutor::no_tools());
        with_verifier(&mut agent, verifier);
        let mut graph = chain_graph(1);
        graph.status = GraphStatus::Running;
        graph.tasks[0].status = TaskStatus::Completed;
        graph.tasks[0].result = Some(zeph_orchestration::TaskResult {
            output: "output".to_owned(),
            artifacts: vec![],
            duration_ms: 1,
            agent_id: None,
            agent_def: None,
        });
        let mut scheduler = DagScheduler::resume_from(
            graph,
            &agent.services.orchestration.orchestration_config,
            Box::new(RuleBasedRouter),
            vec![],
            None,
        )
        .unwrap();
        let replans_left = scheduler.max_replans_remaining();

        let extra = agent
            .run_whole_plan_verify(&mut scheduler, GraphStatus::Completed)
            .await;

        assert!(extra.is_none());
        assert_eq!(verify_calls.lock().unwrap().len(), 1, "no replan call");
        assert_eq!(scheduler.max_replans_remaining(), replans_left);
    }

    /// Stop `graph` on an already spent limit, raise it and confirm again, returning the number
    /// of task requests made after the limit was raised.
    async fn stop_then_confirm(graph: zeph_orchestration::TaskGraph) -> u32 {
        use crate::agent::agent_tests::MockToolExecutor;

        let (provider, calls) = cent_per_call_provider(vec![text("one"), text("two")]);
        let mut agent = budgeted_agent(provider, 100.0, MockToolExecutor::no_tools());
        agent.runtime.metrics.cost_tracker = Some(std::sync::Arc::new(spent_tracker(1.0)));
        agent.services.orchestration.pending_graph = Some(graph);

        Box::pin(agent.handle_plan_confirm()).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), 0);

        agent.runtime.metrics.cost_tracker = Some(std::sync::Arc::new(cent_tracker(100.0)));
        Box::pin(agent.handle_plan_confirm()).await.unwrap();
        *calls.lock().unwrap()
    }

    /// Task 0 with task 1 as its `route_to` fallback, task 1 also marked as a `goto` target.
    fn fallback_graph() -> zeph_orchestration::TaskGraph {
        use zeph_orchestration::{RecoveryAction, TaskGraph, TaskId, TaskNode};

        let mut graph = TaskGraph::new("goal with a fallback");
        let mut main = TaskNode::new(0, "main", "work");
        main.recovery = Some(RecoveryAction {
            state_injection: None,
            route_to: Some(TaskId(1)),
        });
        let mut fallback = TaskNode::new(1, "fallback", "work");
        fallback.commanded_from = Some(TaskId(0));
        graph.tasks = vec![main, fallback];
        graph
    }

    #[tokio::test]
    async fn budget_stop_keeps_an_activated_goto_target_runnable() {
        use zeph_orchestration::{GraphStatus, TaskStatus};

        let mut graph = fallback_graph();
        graph.status = GraphStatus::Paused;
        graph.tasks[0].status = TaskStatus::Completed;
        graph.tasks[1].status = TaskStatus::Ready;

        assert_eq!(Box::pin(stop_then_confirm(graph)).await, 1);
    }

    #[tokio::test]
    async fn budget_stop_does_not_activate_a_parked_fallback() {
        assert_eq!(
            Box::pin(stop_then_confirm(fallback_graph())).await,
            1,
            "only the main task runs"
        );
    }

    #[tokio::test]
    async fn a_new_plan_is_not_planned_on_a_spent_limit() {
        use crate::agent::agent_tests::MockToolExecutor;

        let (provider, calls) = cent_verifier("unused");
        let mut agent = budgeted_agent(provider, 100.0, MockToolExecutor::no_tools());
        agent.runtime.metrics.cost_tracker = Some(std::sync::Arc::new(spent_tracker(1.0)));

        let reply = Box::pin(agent.handle_plan_goal_as_string("do it"))
            .await
            .unwrap();

        assert!(reply.starts_with("Budget limit reached"), "got: {reply}");
        assert!(calls.lock().unwrap().is_empty());
        assert!(agent.services.orchestration.pending_graph.is_none());
    }

    /// Confirm a plan whose first task has a predicate, on a limit that task's own call spends.
    async fn confirm_with_predicate(tasks: u32) -> (BudgetedAgent, RecordedCalls) {
        use crate::agent::agent_tests::MockToolExecutor;
        use zeph_orchestration::VerifyPredicate;

        let (provider, _) = cent_per_call_provider(vec![text("first done")]);
        let (judge, judge_calls) =
            cent_verifier(r#"{"passed": true, "confidence": 0.9, "reason": "met"}"#);
        let mut agent = budgeted_agent(provider, 1.0, MockToolExecutor::no_tools());
        agent
            .services
            .orchestration
            .orchestration_config
            .verify_predicate_enabled = true;
        agent.services.orchestration.predicate_provider = Some(judge);
        let mut graph = chain_graph(tasks);
        graph.tasks[0].verify_predicate = Some(VerifyPredicate::Natural("done".to_owned()));
        agent.services.orchestration.pending_graph = Some(graph);

        Box::pin(agent.handle_plan_confirm()).await.unwrap();
        (agent, judge_calls)
    }

    #[tokio::test]
    async fn a_predicate_refused_by_the_limit_is_evaluated_after_resume() {
        use zeph_orchestration::GraphStatus;

        let (mut agent, judge_calls) = Box::pin(confirm_with_predicate(2)).await;

        assert!(judge_calls.lock().unwrap().is_empty());
        assert_eq!(pending(&agent).status, GraphStatus::Paused);
        assert!(pending(&agent).tasks[0].predicate_outcome.is_none());

        agent.runtime.metrics.cost_tracker = Some(std::sync::Arc::new(cent_tracker(100.0)));
        Box::pin(agent.handle_plan_confirm()).await.unwrap();

        assert_eq!(judge_calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_predicate_of_the_last_task_is_skipped_without_changing_the_outcome() {
        let (agent, judge_calls) = Box::pin(confirm_with_predicate(1)).await;

        assert!(judge_calls.lock().unwrap().is_empty());
        assert!(agent.services.orchestration.pending_graph.is_none());
        assert!(sent(&agent).contains("Plan completed."), "{}", sent(&agent));
    }

    /// A sub-agent tool call that returns only once released, so its task is still running at
    /// the stop.
    #[derive(Default)]
    struct HeldExecutor(std::sync::Arc<tokio::sync::Notify>);

    impl zeph_tools::executor::ToolExecutor for HeldExecutor {
        fn execute(
            &self,
            _response: &str,
        ) -> impl std::future::Future<
            Output = Result<
                Option<zeph_tools::executor::ToolOutput>,
                zeph_tools::executor::ToolError,
            >,
        > + Send {
            std::future::ready(Ok(None))
        }

        async fn execute_tool_call(
            &self,
            _call: &zeph_tools::executor::ToolCall,
        ) -> Result<Option<zeph_tools::executor::ToolOutput>, zeph_tools::executor::ToolError>
        {
            self.0.notified().await;
            Ok(None)
        }

        fn tool_definitions(&self) -> Vec<zeph_tools::registry::ToolDef> {
            vec![zeph_tools::registry::ToolDef {
                id: "hang".into(),
                description: "never returns".into(),
                schema: schemars::Schema::default(),
                invocation: zeph_tools::registry::InvocationHint::ToolCall,
                output_schema: None,
                server_id: None,
            }]
        }

        zeph_tools::tool_executor_no_inner_defaults!();
    }

    /// Two sub-agents run at once, one is held, and the other's verification spends the limit, so
    /// the third spawn is refused.
    #[tokio::test]
    async fn budget_stop_on_spawn_cancels_running_sub_agents_and_resumes_them() {
        use crate::agent::agent_tests::{MockChannel, create_test_registry};
        use zeph_orchestration::{GraphStatus, TaskGraph, TaskNode, TaskStatus};
        use zeph_subagent::{SubAgentDef, SubAgentManager, SubAgentState};

        let (mock, _) = zeph_llm::mock::MockProvider::default().with_tool_use(vec![
            zeph_llm::provider::ChatResponse::tool_use(None, vec![tool_call("c1", "hang")]),
            text("done"),
        ]);
        let (verifier, verify_calls) =
            cent_verifier(r#"{"complete": true, "gaps": [], "confidence": 0.9}"#);
        let executor = HeldExecutor::default();
        let release = std::sync::Arc::clone(&executor.0);
        let mut agent = crate::agent::Agent::new(
            zeph_llm::any::AnyProvider::Mock(mock),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            executor,
        )
        .with_cost_tracker(cent_tracker(1.0));
        let mut manager = SubAgentManager::new(4);
        manager.definitions_mut().push(
            SubAgentDef::parse("---\nname: worker\ndescription: A worker\n---\n\nDo things.\n")
                .unwrap(),
        );
        agent.services.orchestration.subagent_manager = Some(manager);
        agent
            .services
            .orchestration
            .orchestration_config
            .max_parallel = 2;
        agent
            .services
            .orchestration
            .orchestration_config
            .verify_completeness = true;
        agent.services.orchestration.verify_provider = Some(verifier);
        let mut graph = TaskGraph::new("parallel goal");
        graph.tasks = (0..3)
            .map(|id| TaskNode::new(id, format!("t{id}"), "work"))
            .collect();
        agent.services.orchestration.pending_graph = Some(graph);

        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            Box::pin(agent.handle_plan_confirm()),
        )
        .await
        .expect("the stop must not wait for the held sub-agent")
        .unwrap();

        assert_eq!(verify_calls.lock().unwrap().len(), 1);
        let states: Vec<_> = agent
            .services
            .orchestration
            .subagent_manager
            .as_ref()
            .unwrap()
            .statuses()
            .into_iter()
            .map(|(_, status)| status.state)
            .collect();
        assert_eq!(states, [SubAgentState::Canceled]);
        let graph = agent.services.orchestration.pending_graph.as_ref().unwrap();
        assert_eq!(graph.status, GraphStatus::Paused);
        let mut statuses: Vec<_> = graph.tasks.iter().map(|t| t.status).collect();
        statuses.sort_by_key(|status| *status == TaskStatus::Ready);
        assert_eq!(
            statuses,
            [TaskStatus::Completed, TaskStatus::Ready, TaskStatus::Ready]
        );

        // A canceled sub-agent stops only once its tool call returns, and the next run waits for it.
        release.notify_one();
        agent.runtime.metrics.cost_tracker = Some(std::sync::Arc::new(cent_tracker(100.0)));
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            Box::pin(agent.handle_plan_confirm()),
        )
        .await
        .expect("the resumed plan must finish")
        .unwrap();

        assert!(agent.services.orchestration.pending_graph.is_none());
        assert_eq!(
            verify_calls.lock().unwrap().len(),
            4,
            "one per task, then the whole plan"
        );
    }

    /// Answers its first tool-loop calls with `replies`, then never in time.
    fn stalling_provider(
        replies: Vec<zeph_llm::provider::ChatResponse>,
    ) -> zeph_llm::any::AnyProvider {
        let (mock, _) = zeph_llm::mock::MockProvider::default()
            .with_delay(60_000)
            .with_tool_use(replies);
        zeph_llm::any::AnyProvider::Mock(mock)
    }

    /// Run `/plan confirm` and press Ctrl+C once it waits on a call that never returns.
    async fn confirm_then_interrupt(agent: &mut BudgetedAgent) {
        let signal = agent.cancel_signal();
        let press = async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            signal.notify_waiters();
        };
        let (confirmed, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(Box::pin(agent.handle_plan_confirm()), press)
        })
        .await
        .expect("Ctrl+C must stop the plan");
        confirmed.unwrap();
    }

    fn interruptible_agent(provider: zeph_llm::any::AnyProvider) -> BudgetedAgent {
        budgeted_agent(
            provider,
            100.0,
            crate::agent::agent_tests::MockToolExecutor::no_tools(),
        )
    }

    #[tokio::test]
    async fn ctrl_c_during_a_task_cancels_the_plan() {
        let mut agent = interruptible_agent(stalling_provider(vec![]));
        agent.services.orchestration.pending_graph = Some(chain_graph(2));

        confirm_then_interrupt(&mut agent).await;

        assert!(
            sent(&agent).contains("Plan canceled. 0/2"),
            "{}",
            sent(&agent)
        );
        assert!(agent.services.orchestration.pending_graph.is_none());
    }

    #[tokio::test]
    async fn ctrl_c_during_task_verification_cancels_the_plan() {
        let mut agent = interruptible_agent(stalling_provider(vec![text("first done")]));
        with_verifier(&mut agent, stalling_provider(vec![]));
        agent.services.orchestration.pending_graph = Some(chain_graph(2));

        confirm_then_interrupt(&mut agent).await;

        assert!(
            sent(&agent).contains("Plan canceled. 1/2"),
            "{}",
            sent(&agent)
        );
    }

    #[tokio::test]
    async fn ctrl_c_during_the_summary_sends_the_task_results() {
        let mut agent = interruptible_agent(stalling_provider(vec![text("first done")]));
        agent.services.orchestration.orchestrator_provider = Some(stalling_provider(vec![]));
        agent.services.orchestration.pending_graph = Some(chain_graph(1));

        confirm_then_interrupt(&mut agent).await;

        let sent = sent(&agent);
        assert!(sent.contains("Summary canceled"), "{sent}");
        assert!(sent.contains("first done"), "{sent}");
    }

    #[tokio::test]
    async fn ctrl_c_during_a_whole_plan_replan_cancels_its_tasks() {
        let (mock, verify_calls) = zeph_llm::mock::MockProvider::with_responses(vec![
            r#"{"complete": true, "confidence": 0.9, "gaps": []}"#.to_owned(),
            INCOMPLETE.to_owned(),
            r#"{"tasks": [{"title": "repair", "description": "close the gap"}]}"#.to_owned(),
        ])
        .with_recording();
        let mut agent = interruptible_agent(stalling_provider(vec![text("first done")]));
        with_verifier(&mut agent, zeph_llm::any::AnyProvider::Mock(mock));
        agent.services.orchestration.pending_graph = Some(chain_graph(1));

        confirm_then_interrupt(&mut agent).await;

        assert_eq!(
            verify_calls.lock().unwrap().len(),
            3,
            "the replan must have started"
        );
        assert!(
            sent(&agent).contains("Summary canceled"),
            "{}",
            sent(&agent)
        );
    }

    #[tokio::test]
    async fn a_task_that_finished_in_the_stopping_batch_is_not_run_again() {
        use zeph_orchestration::{GraphStatus, TaskGraph, TaskNode, TaskStatus};

        let (provider, calls) = cent_per_call_provider(vec![text("one done"), text("unused")]);
        let mut agent = budgeted_agent(
            provider,
            1.0,
            crate::agent::agent_tests::MockToolExecutor::no_tools(),
        );
        let mut graph = TaskGraph::new("independent goal");
        graph.tasks = (0..2)
            .map(|id| TaskNode::new(id, format!("t{id}"), "work"))
            .collect();
        agent.services.orchestration.pending_graph = Some(graph);

        agent.handle_plan_confirm().await.unwrap();

        assert_eq!(*calls.lock().unwrap(), 1);
        assert_eq!(pending(&agent).status, GraphStatus::Paused);
        assert_eq!(pending(&agent).tasks[0].status, TaskStatus::Completed);
        assert_eq!(pending(&agent).tasks[1].status, TaskStatus::Ready);
    }

    #[tokio::test]
    async fn a_repair_cut_off_by_the_limit_is_reported() {
        let (verifier, verify_calls) = zeph_llm::mock::MockProvider::with_responses(vec![
            r#"{"complete": true, "confidence": 0.9, "gaps": []}"#.to_owned(),
            INCOMPLETE.to_owned(),
            r#"{"tasks": [{"title": "a", "description": "a"}, {"title": "b", "description": "b"}]}"#
                .to_owned(),
        ])
        .with_model_identifier(CENT_PER_CALL_MODEL)
        .with_response_usage(zeph_llm::provider::ResponseUsage {
            input: 10,
            ..zeph_llm::provider::ResponseUsage::default()
        })
        .with_recording();
        // Task, two verifications, the replan and the first repair task spend the limit.
        let (provider, calls) = cent_per_call_provider(vec![
            text("first done"),
            text("repair a done"),
            text("unused"),
        ]);
        let mut agent = budgeted_agent(
            provider,
            5.0,
            crate::agent::agent_tests::MockToolExecutor::no_tools(),
        );
        with_verifier(&mut agent, zeph_llm::any::AnyProvider::Mock(verifier));
        agent.services.orchestration.pending_graph = Some(chain_graph(1));

        agent.handle_plan_confirm().await.unwrap();

        assert_eq!(verify_calls.lock().unwrap().len(), 3);
        assert_eq!(*calls.lock().unwrap(), 2);
        let sent = sent(&agent);
        assert!(sent.contains("stopped the plan repair"), "{sent}");
        assert!(sent.contains("repair a done"), "{sent}");
    }
}
