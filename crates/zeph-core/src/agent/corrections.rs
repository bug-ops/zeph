// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use tracing::Instrument as _;
use zeph_llm::provider::Role;

use super::Agent;
use super::context;
use super::error;
use zeph_agent_feedback as feedback_detector;

/// Convert a `FeedbackVerdict` (from `LlmClassifier`) into a `CorrectionSignal`.
///
/// Mirrors `JudgeVerdict::into_signal` to keep both code paths symmetric.
pub(super) fn feedback_verdict_into_signal(
    verdict: &zeph_llm::classifier::llm::FeedbackVerdict,
    user_message: &str,
) -> Option<feedback_detector::CorrectionSignal> {
    if !verdict.is_correction {
        return None;
    }
    let confidence = verdict.confidence.clamp(0.0, 1.0);
    let kind_raw = verdict.kind.trim().to_lowercase().replace(' ', "_");
    let kind = match kind_raw.as_str() {
        "explicit_rejection" => feedback_detector::CorrectionKind::ExplicitRejection,
        "alternative_request" => feedback_detector::CorrectionKind::AlternativeRequest,
        "repetition" => feedback_detector::CorrectionKind::Repetition,
        "self_correction" => feedback_detector::CorrectionKind::SelfCorrection,
        other => {
            tracing::warn!(
                kind = other,
                "llm-classifier returned unknown correction kind, discarding"
            );
            return None;
        }
    };
    Some(feedback_detector::CorrectionSignal {
        confidence,
        kind,
        feedback_text: user_message.to_owned(),
    })
}

/// Log and persist a detected correction signal (shared by judge and llm-classifier paths).
async fn record_correction_signal(
    signal: feedback_detector::CorrectionSignal,
    assistant: &str,
    user_msg: &str,
    memory_arc: Option<std::sync::Arc<zeph_memory::semantic::SemanticMemory>>,
    conv_id: Option<zeph_memory::ConversationId>,
    skill_name: String,
    source: &str,
) {
    let is_self_correction = signal.kind == feedback_detector::CorrectionKind::SelfCorrection;
    tracing::info!(
        kind = signal.kind.as_str(),
        confidence = signal.confidence,
        source,
        is_self_correction,
        "correction signal detected"
    );
    store_correction_in_memory(
        memory_arc,
        conv_id,
        assistant,
        user_msg,
        skill_name,
        signal.kind.as_str(),
    )
    .await;
}

/// Store a correction record in memory (shared by judge and llm-classifier paths).
pub(super) async fn store_correction_in_memory(
    memory: Option<std::sync::Arc<zeph_memory::semantic::SemanticMemory>>,
    conv_id: Option<zeph_memory::ConversationId>,
    assistant_snippet: &str,
    user_msg: &str,
    skill_name: String,
    kind_str: &str,
) {
    let Some(mem) = memory else { return };
    let correction_text = context::truncate_chars(user_msg, zeph_common::text::CharLimit::new(500));
    match mem
        .sqlite()
        .store_user_correction(
            conv_id.map(|c| c.0),
            assistant_snippet,
            &correction_text,
            if skill_name.is_empty() {
                None
            } else {
                Some(skill_name.as_str())
            },
            kind_str,
        )
        .await
    {
        Ok(correction_id) => {
            if let Err(e) = mem
                .store_correction_embedding(correction_id, &correction_text)
                .await
            {
                tracing::warn!("failed to store correction embedding: {e:#}");
            }
        }
        Err(e) => {
            tracing::warn!("failed to store judge correction: {e:#}");
        }
    }
}

/// Span wrapping one feedback verdict; `verdict_id` is the join key that
/// `scripts/fit_feedback_calibration.py` uses to match hand labels to `feedback_calibration` events.
fn classify_span(
    source: &'static str,
    conv_id: Option<zeph_memory::ConversationId>,
    verdict_id: uuid::Uuid,
) -> tracing::Span {
    tracing::info_span!(
        "core.feedback.classify",
        source,
        conversation_id = ?conv_id.map(|c| c.0),
        verdict_id = %verdict_id,
    )
}

impl<C: crate::channel::Channel> Agent<C> {
    /// Spawn a background task to evaluate the user message with the LLM judge (or `LlmClassifier`)
    /// and store the correction result. Non-blocking: the task runs independently of the response
    /// pipeline.
    ///
    /// # Notes
    ///
    /// Tasks are supervised via [`BackgroundSupervisor`] (`TaskClass::Enrichment`).
    /// If the concurrency limit is reached, the correction check is silently dropped —
    /// corrections are non-critical lossy data.
    pub(super) fn spawn_judge_correction_check(
        &mut self,
        trimmed: &str,
        conv_id: Option<zeph_memory::ConversationId>,
    ) {
        let assistant_snippet = self.last_assistant_response();
        let user_msg_owned = trimmed.to_owned();
        let memory_arc = self.services.memory.persistence.memory.clone();
        let skill_name = self
            .services
            .skill
            .active_skill_names
            .first()
            .map_or_default(|n| n.as_str().to_owned());
        let conv_id_bg = conv_id;
        let verdict_id = uuid::Uuid::new_v4();
        let gate = self.services.learning_engine.config.as_ref().map_or_else(
            || {
                zeph_llm::classifier::llm::FeedbackGate::uncalibrated(
                    zeph_config::DEFAULT_CORRECTION_CONFIDENCE,
                )
            },
            |c| {
                zeph_llm::classifier::llm::FeedbackGate::new(
                    c.correction_confidence_threshold,
                    c.correction_confidence_calibration.clone(),
                )
            },
        );
        let judge_timeout = std::time::Duration::from_secs(
            self.services
                .learning_engine
                .config
                .as_ref()
                .map_or(30, |c| c.judge_llm_timeout_secs),
        );

        if let Some(llm_classifier) = self.services.feedback.llm_classifier.clone() {
            let classifier_metrics_bg = self.runtime.metrics.classifier_metrics.clone();
            let metrics_tx_bg = self.runtime.metrics.metrics_tx.clone();
            self.runtime.lifecycle.supervisor.spawn(
                super::agent_supervisor::TaskClass::Enrichment,
                "llm_classifier_correction",
                evaluate_with_llm_classifier(
                    llm_classifier,
                    user_msg_owned,
                    assistant_snippet,
                    gate,
                    judge_timeout,
                    classifier_metrics_bg,
                    metrics_tx_bg,
                    memory_arc,
                    conv_id_bg,
                    skill_name,
                )
                .instrument(classify_span(
                    "llm_classifier",
                    conv_id_bg,
                    verdict_id,
                )),
            );
        } else {
            let judge_provider = self
                .runtime
                .providers
                .judge_provider
                .clone()
                .unwrap_or_else(|| self.provider.clone());
            let judge_provider = self.metered(judge_provider, zeph_memory::UsageSource::Background);
            self.runtime.lifecycle.supervisor.spawn(
                super::agent_supervisor::TaskClass::Enrichment,
                "judge_correction",
                evaluate_with_judge(
                    judge_provider,
                    user_msg_owned,
                    assistant_snippet,
                    gate,
                    judge_timeout,
                    memory_arc,
                    conv_id_bg,
                    skill_name,
                )
                .instrument(classify_span("judge", conv_id_bg, verdict_id)),
            );
        }
    }

    /// Detect implicit corrections in the user's message and record them in the learning engine.
    ///
    /// Uses regex-based `FeedbackDetector` first. If a `JudgeDetector` is configured and the
    /// regex result is borderline, the LLM judge runs in a background task (non-blocking).
    /// When `DetectorMode::Model` and an `LlmClassifier` is attached, the LLM classifier is
    /// used instead of `JudgeDetector`, sharing the same adaptive thresholds and rate limiter.
    pub(super) async fn detect_and_record_corrections(
        &mut self,
        trimmed: &str,
        conv_id: Option<zeph_memory::ConversationId>,
    ) {
        let correction_detection_enabled = self
            .services
            .learning_engine
            .config
            .as_ref()
            .is_none_or(|c| c.correction_detection);
        if !correction_detection_enabled {
            return;
        }

        let previous_user_messages = self.collect_previous_user_messages();
        let regex_signal = if trimmed.len() > 4096 {
            let detector = self.services.feedback.detector.clone();
            let msg_owned = trimmed.to_owned();
            let prev_owned: Vec<String> = previous_user_messages
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            tokio::task::spawn_blocking(move || {
                let prev_refs: Vec<&str> = prev_owned.iter().map(String::as_str).collect();
                detector.detect(&msg_owned, &prev_refs)
            })
            .await
            .unwrap_or(None)
        } else {
            self.services
                .feedback
                .detector
                .detect(trimmed, &previous_user_messages)
        };

        let judge_should_run = self.should_run_judge(regex_signal.as_ref());

        let (signal, signal_source) = if judge_should_run {
            self.spawn_judge_correction_check(trimmed, conv_id);
            (None, "judge")
        } else {
            (regex_signal, "regex")
        };

        let Some(signal) = signal else { return };
        tracing::info!(
            kind = signal.kind.as_str(),
            confidence = signal.confidence,
            source = signal_source,
            "implicit correction detected"
        );
        let feedback_text = context::truncate_chars(
            &signal.feedback_text,
            zeph_common::text::CharLimit::new(500),
        );
        if self.is_learning_enabled()
            && signal.kind != feedback_detector::CorrectionKind::SelfCorrection
        {
            self.record_skill_outcomes(
                "user_rejection",
                Some(&feedback_text),
                Some(signal.kind.as_str()),
            )
            .await;
        }
        self.store_user_correction_inline(trimmed, conv_id, signal.kind.as_str())
            .await;
    }

    fn collect_previous_user_messages(&self) -> Vec<&str> {
        self.msg
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .map(|m| m.content.as_str())
            .collect()
    }

    fn should_run_judge(
        &mut self,
        regex_signal: Option<&feedback_detector::CorrectionSignal>,
    ) -> bool {
        if self.services.feedback.llm_classifier.is_some() {
            let adaptive_low = self
                .services
                .learning_engine
                .config
                .as_ref()
                .map_or(0.5, |c| c.judge_adaptive_low.get());
            let adaptive_high = self
                .services
                .learning_engine
                .config
                .as_ref()
                .map_or(0.8, |c| c.judge_adaptive_high.get());
            let rate_limit = self
                .services
                .learning_engine
                .config
                .as_ref()
                .map_or(5, |c| c.judge_rate_limit);
            let rate_window = self
                .services
                .learning_engine
                .config
                .as_ref()
                .map_or(std::time::Duration::from_mins(1), |c| {
                    std::time::Duration::from_secs(c.judge_rate_window_secs)
                });
            let should_invoke = self
                .services
                .feedback
                .judge
                .get_or_insert_with(|| {
                    feedback_detector::JudgeDetector::new(
                        adaptive_low,
                        adaptive_high,
                        rate_limit,
                        rate_window,
                    )
                })
                .should_invoke(regex_signal);
            should_invoke
                && self
                    .services
                    .feedback
                    .judge
                    .as_mut()
                    .is_some_and(feedback_detector::JudgeDetector::check_rate_limit)
        } else {
            self.services
                .feedback
                .judge
                .as_ref()
                .is_some_and(|jd| jd.should_invoke(regex_signal))
                && self
                    .services
                    .feedback
                    .judge
                    .as_mut()
                    .is_some_and(feedback_detector::JudgeDetector::check_rate_limit)
        }
    }

    async fn store_user_correction_inline(
        &self,
        trimmed: &str,
        conv_id: Option<zeph_memory::ConversationId>,
        kind_str: &str,
    ) {
        let Some(memory) = &self.services.memory.persistence.memory else {
            return;
        };
        let correction_text =
            context::truncate_chars(trimmed, zeph_common::text::CharLimit::new(500));
        match memory
            .sqlite()
            .store_user_correction(
                conv_id.map(|c| c.0),
                "",
                &correction_text,
                self.services
                    .skill
                    .active_skill_names
                    .first()
                    .map(zeph_common::SkillName::as_str),
                kind_str,
            )
            .await
        {
            Ok(correction_id) => {
                if let Err(e) = memory
                    .store_correction_embedding(correction_id, &correction_text)
                    .await
                {
                    tracing::warn!("failed to store correction embedding: {e:#}");
                }
            }
            Err(e) => tracing::warn!("failed to store user correction: {e:#}"),
        }
    }

    /// Post-dispatch learning hook called from the agent loop after a registry command sends its
    /// `Message` response. Triggers `generate_improved_skill` for `/skill reject` and `/feedback`
    /// commands — these require `&mut self` and cannot run inside the `Send` future in
    /// `agent_access_impl.rs`.
    pub(super) async fn maybe_trigger_post_command_learning(&mut self, trimmed: &str) {
        if !self.is_learning_enabled() {
            return;
        }
        let rest = if let Some(r) = trimmed.strip_prefix("/feedback ") {
            // "/feedback <skill_name> <message>" — pass "<skill_name> <message>" to split
            let r = r.trim();
            if let Some((name, feedback_rest)) = r.split_once(' ') {
                let feedback = feedback_rest.trim().trim_matches('"');
                if self
                    .services
                    .feedback
                    .detector
                    .detect(feedback, &[])
                    .is_some()
                {
                    self.generate_improved_skill(name.trim(), feedback, "", Some(feedback))
                        .await
                        .ok();
                }
            }
            return;
        } else if let Some(r) = trimmed.strip_prefix("/skill reject ") {
            r.trim()
        } else {
            return;
        };
        // "/skill reject <name> <reason>" path
        let mut parts = rest.splitn(2, ' ');
        let Some(name) = parts.next() else { return };
        let reason = parts.next().unwrap_or("").trim();
        if !reason.is_empty() {
            self.generate_improved_skill(name, reason, "", Some(reason))
                .await
                .ok();
        }
    }

    /// Return the `/feedback` command output as a `String` without sending via channel.
    ///
    /// Used by the `SkillAccess::handle_feedback_command` implementation to satisfy the
    /// `Send` bound on the returned future.
    pub(super) async fn handle_feedback_as_string(
        &mut self,
        input: &str,
    ) -> Result<String, error::AgentError> {
        let Some((name, rest)) = input.split_once(' ') else {
            return Ok("Usage: /feedback <skill_name> <message>".to_owned());
        };
        let (skill_name, feedback) = (name.trim(), rest.trim().trim_matches('"'));

        if feedback.is_empty() {
            return Ok("Usage: /feedback <skill_name> <message>".to_owned());
        }

        // Clone Arc before .await to avoid holding &self across suspension points.
        let memory = self.services.memory.persistence.memory.clone();
        let Some(memory) = memory else {
            return Ok("Memory not available.".to_owned());
        };
        let conversation_id = self.services.memory.persistence.conversation_id;

        let outcome_type = if self
            .services
            .feedback
            .detector
            .detect(feedback, &[])
            .is_some()
        {
            "user_rejection"
        } else {
            "user_approval"
        };

        memory
            .sqlite()
            .record_skill_outcome(
                skill_name,
                None,
                conversation_id,
                outcome_type,
                None,
                Some(feedback),
            )
            .await?;

        Ok(format!("Feedback recorded for \"{skill_name}\"."))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "evaluate_with_llm_classifier This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type"
)]
async fn evaluate_with_llm_classifier(
    llm_classifier: zeph_llm::classifier::llm::LlmClassifier,
    user_msg: String,
    assistant: String,
    gate: zeph_llm::classifier::llm::FeedbackGate,
    timeout: std::time::Duration,
    classifier_metrics_bg: Option<std::sync::Arc<zeph_llm::ClassifierMetrics>>,
    metrics_tx_bg: Option<tokio::sync::watch::Sender<crate::metrics::MetricsSnapshot>>,
    memory_arc: Option<std::sync::Arc<zeph_memory::semantic::SemanticMemory>>,
    conv_id: Option<zeph_memory::ConversationId>,
    skill_name: String,
) {
    let result = tokio::time::timeout(
        timeout,
        llm_classifier.classify_feedback(&user_msg, &assistant, &gate),
    )
    .await;

    match result {
        Err(_) => {
            tracing::warn!(?timeout, "llm-classifier timed out");
        }
        Ok(Err(e)) => {
            tracing::warn!("llm-classifier failed: {e:#}");
        }
        Ok(Ok(verdict)) => {
            if let (Some(ref cm), Some(ref tx)) = (classifier_metrics_bg, metrics_tx_bg) {
                let snap = cm.snapshot();
                tx.send_modify(|ms| ms.classifier = snap);
            }
            if let Some(signal) = feedback_verdict_into_signal(&verdict, &user_msg) {
                record_correction_signal(
                    signal,
                    &assistant,
                    &user_msg,
                    memory_arc,
                    conv_id,
                    skill_name,
                    "llm-classifier",
                )
                .await;
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "evaluate_with_judge This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type"
)]
async fn evaluate_with_judge(
    judge_provider: zeph_llm::any::AnyProvider,
    user_msg: String,
    assistant: String,
    gate: zeph_llm::classifier::llm::FeedbackGate,
    timeout: std::time::Duration,
    memory_arc: Option<std::sync::Arc<zeph_memory::semantic::SemanticMemory>>,
    conv_id: Option<zeph_memory::ConversationId>,
    skill_name: String,
) {
    match feedback_detector::JudgeDetector::evaluate(
        &judge_provider,
        &user_msg,
        &assistant,
        &gate,
        timeout,
    )
    .await
    {
        Ok(verdict) => {
            if let Some(signal) = verdict.into_signal(&user_msg) {
                record_correction_signal(
                    signal, &assistant, &user_msg, memory_arc, conv_id, skill_name, "judge",
                )
                .await;
            }
        }
        Err(e) => {
            tracing::warn!("judge detector failed: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use zeph_llm::any::AnyProvider;
    use zeph_llm::classifier::llm::{FeedbackGate, LlmClassifier};
    use zeph_llm::mock::MockProvider;
    use zeph_memory::semantic::SemanticMemory;

    use super::{classify_span, evaluate_with_llm_classifier};

    /// A verdict that, if not discarded by the timeout, would be recorded as a correction.
    fn correction_verdict_json() -> String {
        serde_json::json!({
            "is_correction": true,
            "kind": "explicit_rejection",
            "confidence": 0.9,
            "reasoning": "user said no"
        })
        .to_string()
    }

    async fn test_memory() -> SemanticMemory {
        let provider = AnyProvider::Mock(MockProvider::default());
        SemanticMemory::new(
            ":memory:",
            "http://127.0.0.1:1",
            None,
            provider,
            "test-model",
        )
        .await
        .unwrap()
    }

    /// Regression for #5689: an `LlmClassifier` backed by a provider that never responds in
    /// time must not hang `evaluate_with_llm_classifier` indefinitely, and must not record a
    /// correction for the (never-received) verdict. `MockProvider`'s artificial delay is kept
    /// short (well above the timeout) so this test completes quickly on real wall-clock time
    /// without needing tokio's `test-util` feature (not enabled for this crate's dev-dependencies).
    #[tokio::test]
    async fn evaluate_with_llm_classifier_timeout_skips_correction() {
        let memory = Arc::new(test_memory().await);
        let classifier = LlmClassifier::new(Arc::new(AnyProvider::Mock(
            MockProvider::with_responses(vec![correction_verdict_json()]).with_delay(300),
        )));

        evaluate_with_llm_classifier(
            classifier,
            "no that's wrong".to_owned(),
            "previous response".to_owned(),
            FeedbackGate::uncalibrated(zeph_config::DEFAULT_CORRECTION_CONFIDENCE),
            Duration::from_millis(20),
            None,
            None,
            Some(memory.clone()),
            None,
            String::new(),
        )
        .await;

        let recent = memory.sqlite().load_recent_corrections(10).await.unwrap();
        assert!(
            recent.is_empty(),
            "timed-out classifier call must not record a correction"
        );
    }

    /// Control for the test above: without a timeout in the way, the same correction verdict
    /// is recorded. Confirms the timeout test actually exercises the `Err(_)` (elapsed) branch
    /// rather than passing vacuously.
    #[tokio::test]
    async fn evaluate_with_llm_classifier_success_records_correction() {
        let memory = Arc::new(test_memory().await);
        let classifier = LlmClassifier::new(Arc::new(AnyProvider::Mock(
            MockProvider::with_responses(vec![correction_verdict_json()]),
        )));

        evaluate_with_llm_classifier(
            classifier,
            "no that's wrong".to_owned(),
            "previous response".to_owned(),
            FeedbackGate::uncalibrated(zeph_config::DEFAULT_CORRECTION_CONFIDENCE),
            Duration::from_millis(200),
            None,
            None,
            Some(memory.clone()),
            None,
            String::new(),
        )
        .await;

        let recent = memory.sqlite().load_recent_corrections(10).await.unwrap();
        assert_eq!(
            recent.len(),
            1,
            "non-timed-out classifier call with a correction verdict must record one correction"
        );
    }

    #[test]
    fn previous_user_messages_exclude_the_runtime_note() {
        use zeph_llm::provider::{Message, MessagePart, Role};

        use crate::agent::Agent;
        use crate::agent::agent_tests::{
            MockChannel, MockToolExecutor, create_test_registry, mock_provider,
        };

        let mut agent = Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        let mut tail = Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "t1".into(),
                content: "output".into(),
                is_error: false,
            }],
        );
        let collect = |agent: &Agent<MockChannel>| -> Vec<String> {
            agent
                .collect_previous_user_messages()
                .into_iter()
                .map(str::to_owned)
                .collect()
        };
        agent.msg.messages.push(tail.clone());
        let before = collect(&agent);
        agent.msg.messages.pop();
        tail.append_runtime_note("<runtime-note>NOTE-MARKER</runtime-note>".into());
        agent.msg.messages.push(tail);
        let after = collect(&agent);

        assert_eq!(before, after);
        assert!(after.iter().all(|m| !m.contains("NOTE-MARKER")));
    }

    #[tracing_test::traced_test]
    #[test]
    fn classify_span_carries_verdict_id_for_both_sources() {
        for source in ["llm_classifier", "judge"] {
            let id = uuid::Uuid::new_v4();
            classify_span(source, None, id).in_scope(|| tracing::info!("verdict"));
            assert!(logs_contain(&format!("source=\"{source}\"")));
            assert!(logs_contain(&format!("verdict_id={id}")));
        }
    }
}
