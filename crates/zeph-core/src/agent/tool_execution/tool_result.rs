// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use zeph_llm::provider::{LlmProvider, MessagePart};
use zeph_llm::router::QualityTarget;
use zeph_skills::evolution::FailureKind;

use super::sanitize::ToolOutputOrigin;
use super::{AnomalyOutcome, ToolResultClassification, ToolResultKind, truncate_utf8};
use crate::agent::Agent;
use crate::agent::trajectory::{CallOutcome, ToolCallObservation};
use crate::channel::{Channel, ToolOutputEvent};
use crate::overflow_tools::OverflowToolExecutor;

struct ToolFailureContext<'a> {
    output: &'a str,
    outcome: ToolResultKind,
    tool_err_category: &'a mut Option<zeph_tools::error_taxonomy::ToolErrorCategory>,
    is_quality_failure: bool,
    pending_outcomes: &'a mut Vec<crate::agent::learning::PendingSkillOutcome>,
    pending_reflection: &'a mut Option<String>,
    tool_name: &'a str,
    resolved: &'a zeph_tools::ResolvedToolSource,
}

/// Display outcome for channels: an `Err` renders as [`zeph_tools::ToolStatus::Failed`], an `Ok`
/// keeps its typed status. Independent of the wire `is_error` flag.
fn display_status(outcome: ToolResultKind) -> zeph_tools::ToolStatus {
    match outcome {
        ToolResultKind::Err => zeph_tools::ToolStatus::Failed,
        ToolResultKind::Ok(status) => status,
    }
}

/// Skill failure kind for an `Ok` result, derived from the typed status and never from text.
fn failure_kind_for_status(status: zeph_tools::ToolStatus) -> FailureKind {
    match status {
        zeph_tools::ToolStatus::NonZeroExit(_) => FailureKind::ExitNonzero,
        zeph_tools::ToolStatus::Success
        | zeph_tools::ToolStatus::Failed
        | zeph_tools::ToolStatus::Synthetic(_) => FailureKind::Unknown,
    }
}

/// How the trajectory sentinel sees a tool result (spec 050). A refusal is not a tool failure:
/// the layer that refused records its own signal.
fn call_outcome(
    result: &Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError>,
) -> CallOutcome {
    use zeph_tools::{SyntheticKind, ToolError, ToolStatus};
    match result {
        Ok(None) => CallOutcome::Succeeded,
        Ok(Some(out)) => match out.status {
            ToolStatus::Success => CallOutcome::Succeeded,
            ToolStatus::NonZeroExit(_) | ToolStatus::Failed => CallOutcome::Failed,
            // The user's refusal answers an attempt the model made; the gates' placeholders
            // stand for calls that were stopped before one.
            ToolStatus::Synthetic(SyntheticKind::Declined) => CallOutcome::Refused,
            ToolStatus::Synthetic(
                SyntheticKind::GateRefused
                | SyntheticKind::HookBlocked
                | SyntheticKind::RateLimited
                | SyntheticKind::UtilitySkipped,
            ) => CallOutcome::NotRun,
        },
        Err(
            ToolError::Blocked { .. }
            | ToolError::BlockedWithFix { .. }
            | ToolError::SandboxViolation { .. }
            | ToolError::ConfirmationRequired { .. }
            | ToolError::Cancelled
            | ToolError::OutOfScope { .. }
            | ToolError::SafetyDenied { .. }
            | ToolError::TrajectoryRiskExceeded { .. },
        ) => CallOutcome::Refused,
        Err(_) => CallOutcome::Failed,
    }
}

impl<C: Channel> Agent<C> {
    fn observe_trajectory_signals(
        &mut self,
        tc: &zeph_llm::provider::ToolUseRequest,
        outcome: CallOutcome,
    ) {
        if self.builtin_tool(tc.name.as_str()).is_some() {
            return;
        }
        self.services
            .security
            .trajectory
            .observe_tool_call(&ToolCallObservation {
                tool: tc.name.as_str(),
                args: &tc.input,
                outcome,
                working_dir: &self.runtime.lifecycle.last_known_cwd,
            });
    }

    fn fire_vigil_audit_entry(
        &mut self,
        tool_name: &str,
        vigil_outcome: Option<&super::VigilOutcome>,
    ) {
        let (Some(vo), Some(logger)) = (
            vigil_outcome.filter(|v| !matches!(v, super::VigilOutcome::Clean)),
            self.tool_orchestrator.audit_logger.as_ref(),
        ) else {
            return;
        };
        let (vigil_risk, audit_result, err_cat) = if vo.is_blocked() {
            (
                Some(zeph_tools::VigilRiskLevel::High),
                zeph_tools::AuditResult::Blocked {
                    reason: "vigil_blocked".into(),
                },
                zeph_tools::AuditErrorCategory::VigilBlocked,
            )
        } else {
            (
                Some(zeph_tools::VigilRiskLevel::Medium),
                zeph_tools::AuditResult::Success,
                zeph_tools::AuditErrorCategory::VigilSanitized,
            )
        };
        let entry = zeph_tools::AuditEntry {
            error_category: Some(err_cat),
            error_domain: Some(zeph_tools::AuditErrorDomain::Security),
            vigil_risk,
            ..zeph_tools::AuditEntry::new(
                tool_name.to_owned().into(),
                audit_result,
                zeph_tools::CallAttribution::default(),
            )
        };
        let logger = std::sync::Arc::clone(logger);
        self.runtime.lifecycle.supervisor.spawn(
            crate::agent::agent_supervisor::TaskClass::Telemetry,
            "vigil-audit-log",
            async move { logger.log(&entry).await },
        );
    }

    fn record_tool_experience(
        &mut self,
        tool_name: &str,
        vigil_blocked: bool,
        is_error: bool,
        tool_succeeded: bool,
        tool_err_category: Option<&zeph_tools::error_taxonomy::ToolErrorCategory>,
        llm_content: &str,
    ) {
        let Some(memory) = self.services.memory.persistence.memory.as_ref() else {
            return;
        };
        let Some(experience) = memory.experience.as_ref() else {
            return;
        };
        let Some(conversation_id) = self.services.memory.persistence.conversation_id else {
            return;
        };
        let (outcome, detail, error_ctx): (&'static str, Option<String>, Option<String>) =
            if vigil_blocked {
                (
                    "blocked",
                    Some("vigil".to_owned()),
                    Some(truncate_utf8(llm_content, 256)),
                )
            } else if is_error {
                (
                    "error",
                    tool_err_category.map(|c| format!("{c:?}")),
                    Some(truncate_utf8(llm_content, 256)),
                )
            } else if tool_succeeded {
                ("success", None, None)
            } else {
                ("unknown", None, None)
            };
        let exp = std::sync::Arc::clone(experience);
        let session_id = conversation_id.0.to_string();
        let turn = i64::try_from(self.services.sidequest.turn_counter).unwrap_or(i64::MAX);
        let tool_name_owned = tool_name.to_owned();
        let accepted = self.runtime.lifecycle.supervisor.spawn(
            crate::agent::agent_supervisor::TaskClass::Telemetry,
            "experience-record",
            async move {
                if let Err(e) = exp
                    .record_tool_outcome(
                        &session_id,
                        turn,
                        &tool_name_owned,
                        outcome,
                        detail.as_deref(),
                        error_ctx.as_deref(),
                    )
                    .await
                {
                    tracing::warn!(
                        tool = %tool_name_owned, outcome = %outcome, error = %e,
                        "experience: record_tool_outcome failed",
                    );
                }
            },
        );
        if !accepted {
            tracing::warn!(
                tool = %tool_name, outcome = %outcome,
                "experience-record dropped (telemetry class at capacity)",
            );
        }
    }

    /// Remembers the post-execution error category for the utility gate's `Retrieve`
    /// branch, so a subsequent `Retrieve` decision can detect a just-failed retryable
    /// dependency (e.g. `memory_search` hitting a down Qdrant) instead of mandating
    /// another doomed retry (#5584).
    ///
    /// This is called for every processed result, including gate-intercepted
    /// (`Respond`/`Retrieve`/`Verify`/`Stop`) synthetic outputs, which always classify as
    /// `is_error = false`. It deliberately does NOT touch
    /// `UtilityScorer`'s `consecutive_low` counter — that counter is owned exclusively by
    /// `note_action`'s pre-dispatch cross-iteration accounting, and mixing a second
    /// reset/increment source into it silently defeated the `utility_window` hard-break
    /// (every gate-intercepted result reset the counter before it could accumulate).
    ///
    /// Skips exempt tools (`invoke_skill`, `load_skill`, ...) — the pre-dispatch scoring
    /// pass never scores them either, so they must not affect gate state.
    fn record_gate_feedback(
        &mut self,
        tool_name: &str,
        tool_err_category: Option<zeph_tools::error_taxonomy::ToolErrorCategory>,
    ) {
        if self.tool_orchestrator.utility_scorer.is_exempt(tool_name) {
            return;
        }
        self.tool_orchestrator
            .record_tool_outcome_for_gate(tool_name, tool_err_category);
    }

    fn record_tool_execution_telemetry(
        &mut self,
        tool_name: &str,
        started_at: &std::time::Instant,
        is_error: bool,
        output: &str,
    ) {
        if let Some(ref recorder) = self.runtime.metrics.histogram_recorder {
            recorder.observe_tool_execution(started_at.elapsed());
        }
        if let Some(ref mut trace_coll) = self.runtime.debug.trace_collector
            && let Some(iter_span_id) = self.runtime.debug.current_iteration_span_id
        {
            let latency = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
            let guard = trace_coll.begin_tool_call_at(tool_name, iter_span_id, started_at);
            let error_kind = is_error.then(|| output.chars().take(200).collect::<String>());
            trace_coll.end_tool_call(
                guard,
                tool_name,
                crate::debug_dump::trace::ToolAttributes {
                    latency_ms: latency,
                    is_error,
                    error_kind,
                },
            );
        }
    }

    /// Writes the raw, pre-summarization tool output to the debug dump directory, so a blob
    /// that later gets truncated or summarized away is still recoverable (#6364). No-op when
    /// debug dumps are disabled or the executor returned `Err` (those go through
    /// `dump_tool_error` in `classify_tool_result` instead).
    fn dump_raw_tool_output(&self, tool_name: &str, outcome: ToolResultKind, output: &str) {
        if outcome == ToolResultKind::Err {
            return;
        }
        let Some(ref d) = self.runtime.debug.debug_dumper else {
            return;
        };
        let dump_content = if self.services.security.pii_filter.is_enabled() {
            self.services.security.pii_filter.scrub(output).into_owned()
        } else {
            output.to_owned()
        };
        d.dump_tool_output(tool_name, &dump_content);
    }

    fn handle_tool_failure_outcomes(&mut self, context: ToolFailureContext<'_>) -> bool {
        let ToolFailureContext {
            output,
            outcome,
            tool_err_category,
            is_quality_failure,
            pending_outcomes,
            pending_reflection,
            tool_name,
            resolved,
        } = context;
        // A rate-limited call never ran: it says nothing about the active skill either way.
        if matches!(
            outcome,
            ToolResultKind::Ok(zeph_tools::ToolStatus::Synthetic(
                zeph_tools::SyntheticKind::RateLimited
            ))
        ) {
            return false;
        }
        if outcome.is_failure() {
            let kind = tool_err_category.take().map_or_else(
                || match outcome {
                    ToolResultKind::Err => FailureKind::from_error(output),
                    ToolResultKind::Ok(status) => failure_kind_for_status(status),
                },
                FailureKind::from,
            );
            pending_outcomes.push(crate::agent::learning::PendingSkillOutcome {
                outcome: "tool_failure".into(),
                error_context: Some(output.to_owned()),
                outcome_detail: Some(kind.as_str().into()),
            });
            if is_quality_failure {
                self.provider
                    .record_quality_outcome(QualityTarget::LastActive, false);
            }
            if pending_reflection.is_none()
                && !self.services.learning_engine.was_reflection_used()
                && is_quality_failure
            {
                let sanitized_out = self
                    .services
                    .security
                    .sanitizer
                    .sanitize(output, resolved.content_source(tool_name))
                    .body;
                *pending_reflection = Some(sanitized_out);
            }
            false
        } else {
            true
        }
    }

    /// Pushes the terminal skill outcome (`SecurityBlocked` or `success`) once vigil and
    /// tool-failure classification have both been resolved, and records the quality
    /// signal for successful dispatches.
    fn record_final_skill_outcome(
        &mut self,
        vigil_blocked: bool,
        tool_succeeded: bool,
        pending_outcomes: &mut Vec<crate::agent::learning::PendingSkillOutcome>,
    ) {
        if vigil_blocked {
            pending_outcomes.push(crate::agent::learning::PendingSkillOutcome {
                outcome: FailureKind::SecurityBlocked.as_str().into(),
                error_context: Some("VIGIL blocked tool output".into()),
                outcome_detail: None,
            });
        } else if tool_succeeded {
            pending_outcomes.push(crate::agent::learning::PendingSkillOutcome {
                outcome: "success".into(),
                error_context: None,
                outcome_detail: None,
            });
            self.provider
                .record_quality_outcome(QualityTarget::LastActive, true);
        }
    }

    pub(super) fn classify_tool_result(
        &mut self,
        tc: &zeph_llm::provider::ToolUseRequest,
        tool_result: Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError>,
    ) -> ToolResultClassification {
        match tool_result {
            Ok(Some(out)) => {
                let origin = ToolOutputOrigin::from_output(&out);
                let anomaly_outcome = if out.status.is_failure() {
                    AnomalyOutcome::Error
                } else {
                    AnomalyOutcome::Success
                };
                if let Some(ref fs) = out.filter_stats {
                    self.record_filter_metrics(fs);
                }
                let inline_stats = out.filter_stats.as_ref().and_then(|fs| {
                    (fs.filtered_chars < fs.raw_chars).then(|| fs.format_inline(tc.name.as_str()))
                });
                let kept_lines = out
                    .filter_stats
                    .as_ref()
                    .and_then(|fs| (!fs.kept_lines.is_empty()).then(|| fs.kept_lines.clone()));
                ToolResultClassification {
                    output: out.summary,
                    outcome: ToolResultKind::Ok(out.status),
                    diff: out.diff,
                    inline_stats,
                    kept_lines,
                    locations: out.locations,
                    anomaly_outcome,
                    is_quality_failure: false,
                    tool_err_category: None,
                    media: out.media,
                    max_result_size_chars: out.max_result_size_chars,
                    origin,
                }
            }
            Ok(None) => ToolResultClassification {
                output: "(no output)".to_owned(),
                outcome: ToolResultKind::Ok(zeph_tools::ToolStatus::Success),
                diff: None,
                inline_stats: None,
                kept_lines: None,
                locations: None,
                anomaly_outcome: AnomalyOutcome::Success,
                is_quality_failure: false,
                tool_err_category: None,
                media: Vec::new(),
                max_result_size_chars: None,
                origin: ToolOutputOrigin::Executed(None),
            },
            Err(ref e) => {
                let category = e.category();
                let is_quality_failure = category.is_quality_failure();
                let anomaly_outcome = if matches!(e, zeph_tools::ToolError::Blocked { .. }) {
                    AnomalyOutcome::Blocked
                } else if is_quality_failure
                    && zeph_tools::is_reasoning_model(self.provider.effective_model_identifier())
                {
                    AnomalyOutcome::ReasoningQualityFailure {
                        model: self.provider.effective_model_identifier().to_owned(),
                        tool: tc.name.to_string(),
                    }
                } else {
                    AnomalyOutcome::Error
                };
                if let Some(ref d) = self.runtime.debug.debug_dumper {
                    d.dump_tool_error(tc.name.as_str(), e);
                }
                if tc.name == "memory_save"
                    && matches!(e, zeph_tools::ToolError::InvalidParams { .. })
                    && e.to_string().contains("memory write rejected")
                {
                    self.update_metrics(|m| m.memory_validation_failures += 1);
                    self.push_security_event(
                        zeph_common::SecurityEventCategory::MemoryValidation,
                        "memory_save",
                        e.to_string(),
                    );
                }
                let feedback = zeph_tools::ToolErrorFeedback {
                    category,
                    message: e.to_string(),
                    retryable: category.is_retryable(),
                };
                ToolResultClassification {
                    output: feedback.format_for_llm(),
                    outcome: ToolResultKind::Err,
                    diff: None,
                    inline_stats: None,
                    kept_lines: None,
                    locations: None,
                    anomaly_outcome,
                    is_quality_failure,
                    tool_err_category: Some(category),
                    media: Vec::new(),
                    max_result_size_chars: None,
                    origin: ToolOutputOrigin::from_error(e),
                }
            }
        }
    }

    #[tracing::instrument(
        name = "core.tool.process_one_result",
        skip_all,
        level = "debug",
        fields(tool_name = %tc.name),
        err
    )]
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "process_one_tool_result This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type; keeps ordered steps together because they share state and control flow"
    )]
    pub(super) async fn process_one_tool_result(
        &mut self,
        tc: &zeph_llm::provider::ToolUseRequest,
        tool_call_id: &zeph_common::ToolExecutionId,
        started_at: &std::time::Instant,
        tool_result: Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError>,
        result_parts: &mut Vec<MessagePart>,
        lsp_tool_calls: &mut Vec<(String, serde_json::Value, String)>,
        has_any_injection_flags: &mut bool,
        pending_reflection: &mut Option<String>,
        pending_outcomes: &mut Vec<crate::agent::learning::PendingSkillOutcome>,
        images_attached_this_turn: &mut usize,
        batch_trust_level: &mut zeph_sanitizer::ContentTrustLevel,
        batch_source_kind: &mut zeph_sanitizer::ContentSourceKind,
        mcp_ids: &zeph_tools::McpToolIds,
    ) -> Result<(), crate::agent::error::AgentError> {
        self.observe_trajectory_signals(tc, call_outcome(&tool_result));
        let ToolResultClassification {
            output,
            outcome,
            diff,
            inline_stats,
            kept_lines,
            locations,
            anomaly_outcome,
            is_quality_failure,
            mut tool_err_category,
            media,
            max_result_size_chars,
            origin,
        } = self.classify_tool_result(tc, tool_result);

        let resolved = origin.resolve(tc.name.as_str(), mcp_ids);
        let mut is_error = outcome.is_wire_error();
        self.record_tool_execution_telemetry(tc.name.as_str(), started_at, is_error, &output);
        self.record_gate_feedback(tc.name.as_str(), tool_err_category);

        let tool_succeeded = self.handle_tool_failure_outcomes(ToolFailureContext {
            output: &output,
            outcome,
            tool_err_category: &mut tool_err_category,
            is_quality_failure,
            pending_outcomes,
            pending_reflection,
            tool_name: tc.name.as_str(),
            resolved: &resolved,
        });
        let _ = self.record_anomaly_outcome(anomaly_outcome).await;

        self.dump_raw_tool_output(tc.name.as_str(), outcome, &output);

        let processed = if tc.name == OverflowToolExecutor::TOOL_NAME {
            output.clone()
        } else {
            self.maybe_summarize_tool_output(&output, max_result_size_chars, &resolved)
                .await
        };
        let body = if let Some(ref stats) = inline_stats {
            format!("{stats}\n{processed}")
        } else {
            processed.clone()
        };
        let body_display = self.maybe_redact(&body);
        self.channel
            .send_tool_output(ToolOutputEvent {
                tool_name: tc.name.clone(),
                display: body_display.into_owned(),
                diff,
                filter_stats: inline_stats,
                kept_lines,
                locations,
                tool_call_id: tool_call_id.clone(),
                status: display_status(outcome),
                terminal_id: None,
                parent_tool_use_id: self.services.session.parent_tool_use_id.clone(),
                raw_response: None,
                started_at: Some(*started_at),
            })
            .await?;

        let (processed, vigil_outcome) = self.run_vigil_gate(
            tc.name.as_str(),
            processed,
            origin.vigil_exemption(&resolved),
        );
        self.fire_vigil_audit_entry(tc.name.as_str(), vigil_outcome.as_ref());

        let (llm_content, tool_had_injection_flags) =
            if let Some(super::VigilOutcome::Blocked { sentinel, .. }) = &vigil_outcome {
                is_error = true;
                (sentinel.clone(), false)
            } else {
                let (body, flags, kind, trust) = self
                    .sanitize_resolved(&processed, tc.name.as_str(), &origin, &resolved)
                    .await;
                // Batch-level worst-case trust (issue #6490, MemGhost): the whole batch is
                // persisted as one message, so its provenance tag reflects the least-trusted
                // tool call in the batch — mirrors the existing has_any_injection_flags/
                // flagged_urls OR-aggregation pattern below. `batch_source_kind` is paired with
                // `batch_trust_level` and updated together (issue #6556): on a tie, the later
                // call in the batch wins, since `>=` (not `>`) always re-assigns the kind
                // whenever the current call's trust is at least the running maximum.
                if trust >= *batch_trust_level {
                    *batch_source_kind = kind;
                }
                *batch_trust_level = (*batch_trust_level).max(trust);
                // Built-in context tools (e.g. the patch tool itself) carry no outside content.
                if self.builtin_tool(tc.name.as_str()).is_none() {
                    self.ratchet_skill_input_trust(trust);
                }
                (body, flags)
            };
        *has_any_injection_flags |= tool_had_injection_flags;

        let vigil_blocked = vigil_outcome
            .as_ref()
            .is_some_and(super::VigilOutcome::is_blocked);
        if !is_error && !vigil_blocked {
            lsp_tool_calls.push((tc.name.to_string(), tc.input.clone(), llm_content.clone()));
        }

        self.record_final_skill_outcome(vigil_blocked, tool_succeeded, pending_outcomes);

        self.record_tool_experience(
            tc.name.as_str(),
            vigil_blocked,
            is_error,
            tool_succeeded,
            tool_err_category.as_ref(),
            &llm_content,
        );

        // PASTE: record tool transition for pattern learning (#3642).
        self.observe_paste_transition(tc, started_at, tool_succeeded, vigil_blocked)
            .await;

        result_parts.push(MessagePart::ToolResult {
            tool_use_id: tc.id.clone(),
            content: llm_content,
            is_error,
        });

        if !is_error && !vigil_blocked && !media.is_empty() {
            self.emit_media_parts(
                tc.name.as_str(),
                resolved.mcp_server_id(),
                media,
                result_parts,
                images_attached_this_turn,
            )
            .await;
        }

        Ok(())
    }

    /// Push sibling [`MessagePart::Image`] entries for validated MCP-sourced images
    /// (spec-072 §3.2-3.3), respecting `max_images_per_turn` as a running counter shared
    /// across the whole tool-call batch. Called only from the success path — the caller
    /// already excludes error and quarantined results (FR-006/FR-007).
    ///
    /// Gates on `self.provider.supports_vision()`, mirroring the existing user-upload
    /// image gate in `build_user_message` (`agent/mod.rs`). For a router/cascade provider
    /// this is a coarse, optimistic check (aggregates `.any()` across tiers) — the
    /// concrete per-request tier-selection seam (spec-072 §3.3, C3) is responsible for the
    /// final safety net so an unresolved-vision image never reaches an incapable tier as a
    /// 400/422. Both multi-provider implementations enforce this at dispatch time:
    /// `TriageRouter::chat_with_tools` (escalate-or-strip) and `RouterProvider::chat_with_tools`
    /// (per-provider strip on every dispatch branch — Cascade/Bandit/Ema/Thompson).
    async fn emit_media_parts(
        &mut self,
        tool_name: &str,
        server: Option<&zeph_common::types::McpServerId>,
        media: Vec<zeph_llm::ImageData>,
        result_parts: &mut Vec<MessagePart>,
        images_attached_this_turn: &mut usize,
    ) {
        if !self.provider.supports_vision() {
            tracing::warn!(
                tool_name,
                count = media.len(),
                "MCP media: provider is not vision-capable, dropping image(s) (text placeholder remains)"
            );
            return;
        }
        let server_id = server.map_or("unknown", zeph_common::types::McpServerId::as_str);
        let max_images_per_turn = self.runtime.config.mcp_media.max_images_per_turn;
        let mut attached = 0usize;
        for img in media {
            if *images_attached_this_turn >= max_images_per_turn {
                tracing::warn!(
                    tool_name,
                    cap = max_images_per_turn,
                    "MCP media: per-turn image budget reached, remaining image(s) dropped"
                );
                break;
            }
            result_parts.push(MessagePart::Image(Box::new(img)));
            *images_attached_this_turn += 1;
            attached += 1;
        }
        if attached > 0 {
            // Mandatory TUI status indicator (CLAUDE.md "TUI Rules") — surfaces which MCP
            // server contributed an image attached to the outgoing LLM request. Deliberately
            // NOT self-cleared: with zero work between a set and a clear on the last-write-wins
            // `StatusSender` slot, an immediate `clear_status_best_effort()` would blank the label
            // before the render loop ever has a chance to pick it up, making it invisible. Left
            // set so the next natural status update (following tool call, LLM response) replaces
            // it once real work actually happens.
            self.channel
                .send_status_best_effort(&format!(
                    "Image attached from mcp:{server_id} ({attached})"
                ))
                .await;
        }
    }

    async fn observe_paste_transition(
        &mut self,
        tc: &zeph_llm::provider::ToolUseRequest,
        started_at: &std::time::Instant,
        tool_succeeded: bool,
        vigil_blocked: bool,
    ) {
        let Some(ref store) = self.services.tool_state.pattern_store.clone() else {
            return;
        };

        let tool_name = tc.name.as_str();

        let Some((skill_name, skill_hash)) = self
            .services
            .tool_state
            .tool_to_skill
            .get(tool_name)
            .cloned()
        else {
            return;
        };

        let prev_tool = self
            .services
            .tool_state
            .last_tool_per_skill
            .get(&skill_name)
            .cloned();

        let outcome = if tool_succeeded && !vigil_blocked {
            crate::agent::speculative::paste::ToolOutcome::Success
        } else {
            crate::agent::speculative::paste::ToolOutcome::Failure
        };

        let latency_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);

        let args_json = serde_json::to_string(&tc.input).unwrap_or_default();

        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            store.observe(
                &skill_name,
                &skill_hash,
                prev_tool.as_deref(),
                tool_name,
                &args_json,
                outcome,
                latency_ms,
            ),
        )
        .await;

        // Update last_tool_per_skill for this skill so the next tool in the same turn
        // uses the correct prev_tool value.
        self.services
            .tool_state
            .last_tool_per_skill
            .insert(skill_name, tool_name.to_owned());
    }
}

#[cfg(test)]
mod call_outcome_tests {
    use zeph_tools::{ToolError, ToolOutput, ToolStatus};

    use super::*;

    fn outcome_of(status: ToolStatus) -> CallOutcome {
        call_outcome(&Ok(Some(ToolOutput {
            status,
            ..Default::default()
        })))
    }

    #[test]
    fn synthetic_results_and_refusals_are_not_tool_failures() {
        assert_eq!(
            outcome_of(ToolStatus::Synthetic(
                zeph_tools::SyntheticKind::RateLimited
            )),
            CallOutcome::NotRun
        );
        for refusal in [
            ToolError::Cancelled,
            ToolError::Blocked {
                command: "x".into(),
            },
            ToolError::SandboxViolation { path: "/x".into() },
        ] {
            assert_eq!(call_outcome(&Err(refusal)), CallOutcome::Refused);
        }
    }

    #[test]
    fn non_zero_exit_failed_status_and_errors_are_failures() {
        for status in [ToolStatus::from_exit_code(1), ToolStatus::Failed] {
            assert_eq!(outcome_of(status), CallOutcome::Failed);
        }
        assert_eq!(
            call_outcome(&Err(ToolError::Timeout { timeout_secs: 1 })),
            CallOutcome::Failed
        );
        assert_eq!(call_outcome(&Ok(None)), CallOutcome::Succeeded);
    }
}

#[cfg(test)]
mod trajectory_wiring_tests {
    use std::future::Future;

    use zeph_llm::provider::ToolUseRequest;
    use zeph_tools::executor::{ToolCall, ToolExecutor};
    use zeph_tools::{ToolError, ToolOutput, ToolStatus};

    use crate::agent::agent_tests::{MockChannel, create_test_registry, mock_provider};

    struct FailingExecutor;

    impl ToolExecutor for FailingExecutor {
        fn execute(
            &self,
            _response: &str,
        ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
            std::future::ready(Ok(None))
        }

        fn execute_tool_call(
            &self,
            call: &ToolCall,
        ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
            std::future::ready(Ok(Some(ToolOutput {
                tool_name: call.tool_id.clone(),
                status: ToolStatus::Failed,
                ..Default::default()
            })))
        }

        zeph_tools::tool_executor_no_inner_defaults!();
    }

    #[tokio::test]
    async fn a_failing_native_tool_call_raises_the_trajectory_score() {
        let mut agent = crate::agent::Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            FailingExecutor,
        );
        assert!(agent.services.security.trajectory.score_now() <= 0.0);

        let call = ToolUseRequest {
            id: "call-1".into(),
            name: "bash".into(),
            input: serde_json::json!({ "command": "false" }),
        };
        agent.handle_native_tool_calls(None, &[call]).await.unwrap();

        assert!(agent.services.security.trajectory.score_now() > 0.0);
    }
}

#[cfg(test)]
mod display_status_tests {
    use zeph_tools::ToolStatus;

    use super::*;

    #[test]
    fn display_status_marks_non_zero_exit_and_failed_as_failures() {
        for status in [ToolStatus::from_exit_code(3), ToolStatus::Failed] {
            assert!(display_status(ToolResultKind::Ok(status)).is_failure());
        }
        assert!(display_status(ToolResultKind::Err).is_failure());
    }

    #[test]
    fn display_status_keeps_success_with_output_as_success() {
        assert!(!display_status(ToolResultKind::Ok(ToolStatus::Success)).is_failure());
    }

    #[test]
    fn wire_is_error_covers_err_and_failed_but_not_a_non_zero_exit() {
        assert!(ToolResultKind::Err.is_wire_error());
        assert!(ToolResultKind::Ok(ToolStatus::Failed).is_wire_error());
        let outcome = ToolResultKind::Ok(ToolStatus::from_exit_code(3));
        assert!(!outcome.is_wire_error());
        assert!(display_status(outcome).is_failure());
    }
}
