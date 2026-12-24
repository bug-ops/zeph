// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! MAGE trajectory-risk confirmation and escalation gates.
//!
//! Covers the human-in-the-loop confirmation phase (`ConfirmationRequired` tool errors) and
//! the MAGE trajectory risk hard-block/soft-escalation gates (spec 004-19 FR-004–FR-006).
//! Split out of `tier_loop.rs` — see that module for the orchestration entry point that calls
//! into these gates.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zeph_common::sanitize::escape_invisible;
use zeph_tools::executor::ToolCall;

use super::ToolExecFut;
use crate::agent::Agent;
use crate::channel::{Channel, ChannelError};

/// Longest command or tool name a confirmation prompt shows.
const PROMPT_TEXT_LIMIT: usize = 1000;

/// The question for one call that needs approval.
///
/// A tool other than `bash` is always named, so its target cannot read as a shell command.
/// Both texts come from the model, so hidden characters are escaped and long text is cut with a
/// visible mark. `background` stands before the command, where a cut cannot remove it.
fn confirmation_prompt(tool: &str, command: &str, background: bool) -> String {
    let shown = |text: &str| {
        let text = escape_invisible(text);
        let total = text.chars().count();
        if total <= PROMPT_TEXT_LIMIT {
            return text;
        }
        let head: String = text.chars().take(PROMPT_TEXT_LIMIT).collect();
        format!("{head}… [{PROMPT_TEXT_LIMIT} of {total} characters shown]")
    };
    if command.is_empty() {
        format!("Allow tool: {}?", shown(tool))
    } else if tool != "bash" {
        format!("Allow {}: {}?", shown(tool), shown(command))
    } else if background {
        format!("Allow background command: {}?", shown(command))
    } else {
        format!("Allow command: {}?", shown(command))
    }
}

impl<C: Channel> Agent<C> {
    /// Ask for a `[y/N]` answer, dismissing the prompt when the turn is canceled.
    ///
    /// Returns `None` when the turn was canceled, also when the answer arrived together with
    /// the cancellation, so a late `y` never runs anything.
    async fn confirm_unless_cancelled(
        &mut self,
        prompt: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<bool>, ChannelError> {
        let approved = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(None),
            approved = self.channel.confirm(prompt) => approved?,
        };
        Ok((!cancel.is_cancelled()).then_some(approved))
    }

    /// Single batch-level human confirmation for the MAGE soft-escalation tier (spec 004-19
    /// FR-006).
    ///
    /// Returns `Ok(true)` if the user declined or the turn was canceled — the tombstone and
    /// `[Cancelled]` notice are already persisted via `cancel_tool_batch`, matching every other
    /// cancellation checkpoint in this file; the caller must return `Ok(false)` without running
    /// the tier loop. Returns `Ok(false)` if the user approved — the caller must then run the *normal*
    /// `run_tier_execution_loop` so `check_trust`/`PermissionPolicy`/shadow-probe still apply
    /// per call. MAGE escalation gates *whether* execution proceeds at all; it must never
    /// substitute for those per-call gates — an earlier version of this wiring synthesized
    /// `ToolError::ConfirmationRequired` and dispatched approved calls through
    /// `execute_tool_call_confirmed_erased`, which explicitly skips `check_trust`, letting a
    /// policy-`Deny` tool execute under escalation (critic finding F1).
    pub(super) async fn confirm_mage_escalation(
        &mut self,
        tool_calls: &[zeph_llm::provider::ToolUseRequest],
        cancel: &CancellationToken,
    ) -> Result<bool, crate::agent::error::AgentError> {
        let score = self.services.security.mage_accumulator.current_risk();
        let prompt = format!(
            "Elevated trajectory risk detected (score {score:.3}) — allow tool execution to proceed?"
        );
        let reason = match self.confirm_unless_cancelled(&prompt, cancel).await? {
            Some(true) => return Ok(false),
            Some(false) => "tool execution cancelled: MAGE trajectory risk escalation declined",
            None => "tool execution cancelled by user",
        };
        self.cancel_tool_batch(tool_calls, reason).await?;
        Ok(true)
    }

    #[tracing::instrument(
        name = "core.tool.handle_confirmation_phase",
        skip_all,
        level = "debug",
        err
    )]
    /// Returns `Ok(true)` if the user cancelled the turn during this phase.
    pub(super) async fn handle_confirmation_phase(
        &mut self,
        tool_calls: &[zeph_llm::provider::ToolUseRequest],
        calls: &[ToolCall],
        tool_results: &mut [Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError>],
        cancel: &CancellationToken,
    ) -> Result<bool, crate::agent::error::AgentError> {
        for idx in 0..tool_results.len() {
            if cancel.is_cancelled() {
                self.cancel_tool_batch(tool_calls, "tool execution cancelled by user")
                    .await?;
                return Ok(true);
            }
            let new_result =
                if let Err(zeph_tools::ToolError::ConfirmationRequired { ref command }) =
                    tool_results[idx]
                {
                    let tc = &tool_calls[idx];
                    let background = tc.name == "bash"
                        && calls[idx]
                            .params
                            .get("background")
                            .and_then(serde_json::Value::as_bool)
                            == Some(true);
                    let prompt = confirmation_prompt(tc.name.as_str(), command, background);
                    let Some(approved) = self.confirm_unless_cancelled(&prompt, cancel).await?
                    else {
                        self.cancel_tool_batch(tool_calls, "tool execution cancelled by user")
                            .await?;
                        return Ok(true);
                    };
                    Some(if approved {
                        // execute_tool_call_confirmed_erased bypasses check_trust; a second
                        // ConfirmationRequired here indicates a misconfigured executor stack.
                        let executor = Arc::clone(&self.tool_executor);
                        let call = calls[idx].clone();
                        let run: ToolExecFut = Box::pin(async move {
                            executor.execute_tool_call_confirmed_erased(&call).await
                        });
                        let Some(mut results) = self
                            .execute_tier_join(vec![run], cancel, tool_calls)
                            .await?
                        else {
                            return Ok(true);
                        };
                        results.pop().unwrap_or(Ok(None))
                    } else {
                        Ok(Some(zeph_tools::ToolOutput::synthetic(
                            tc.name.clone(),
                            "[cancelled by user]",
                            zeph_tools::SyntheticKind::Declined,
                        )))
                    })
                } else {
                    None
                };
            if let Some(result) = new_result {
                if let Err(ref e) = result
                    && let Some(ref d) = self.runtime.debug.debug_dumper
                {
                    d.dump_tool_error(tool_calls[idx].name.as_str(), e);
                }
                tool_results[idx] = result;
            }
        }
        Ok(false)
    }

    /// Check MAGE trajectory risk gate (spec 004-19 FR-004, FR-005).
    ///
    /// Returns `Some((score, top_signals))` when the accumulator is blocked. Emits a security
    /// event, increments `pre_execution_blocks`, and calls `record_block()` on the accumulator.
    pub(super) fn check_mage_block(&mut self) -> Option<(f64, Vec<String>)> {
        if !self.services.security.mage_accumulator.is_blocked() {
            return None;
        }
        let score = self.services.security.mage_accumulator.current_risk();
        let top: Vec<String> = self
            .services
            .security
            .mage_accumulator
            .top_signals(3)
            .iter()
            .map(|s| format!("{:?}({:?})", s.signal_type, s.severity))
            .collect();
        tracing::warn!(
            score,
            signals = ?top,
            "MAGE trajectory risk accumulator blocked tool dispatch"
        );
        self.update_metrics(|m| m.pre_execution_blocks += 1);
        self.push_security_event(
            zeph_common::SecurityEventCategory::PreExecutionBlock,
            "<mage>",
            format!("trajectory risk {score:.3} exceeds threshold"),
        );
        self.services.security.mage_accumulator.record_block();
        Some((score, top))
    }

    /// Check MAGE trajectory risk soft-escalation gate (spec 004-19 FR-006).
    ///
    /// Returns `true` when the accumulator's risk is in `[escalation_threshold,
    /// risk_threshold)`. Emits a security event, increments `pre_execution_warnings`, and
    /// calls `record_escalation()` on the accumulator so the caller gates the batch behind
    /// a single `Agent::confirm_mage_escalation` confirmation before falling through to the
    /// normal tier execution loop (see that method's doc comment for why this must not
    /// bypass `check_trust`/`PermissionPolicy`).
    pub(super) fn check_mage_escalation(&mut self) -> bool {
        if !self.services.security.mage_accumulator.should_escalate() {
            return false;
        }
        let score = self.services.security.mage_accumulator.current_risk();
        tracing::warn!(
            score,
            "MAGE trajectory risk accumulator escalating tool dispatch to human confirmation"
        );
        self.update_metrics(|m| m.pre_execution_warnings += 1);
        self.push_security_event(
            zeph_common::SecurityEventCategory::PreExecutionWarn,
            "<mage>",
            format!("trajectory risk {score:.3} in escalation band, requiring confirmation"),
        );
        self.services.security.mage_accumulator.record_escalation();
        true
    }
}

#[cfg(test)]
mod tests {
    //! A canceled turn dismisses its pending prompt and runs nothing (#7395).

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio_util::sync::CancellationToken;
    use zeph_llm::provider::{MessagePart, ToolUseRequest};
    use zeph_tools::ToolError;
    use zeph_tools::executor::ToolCall;

    use crate::agent::Agent;
    use crate::agent::agent_tests::{
        MockChannel, MockToolExecutor, create_test_registry, mock_provider,
    };
    use crate::channel::{
        Channel, ChannelError, ChannelMessage, ElicitationRequest, ElicitationResponse,
    };

    /// What the user does at a prompt after the turn got canceled.
    #[derive(Clone, Copy)]
    enum Answer {
        Never,
        Late,
    }

    /// Channel whose prompts cancel the current turn before they resolve.
    struct CancellingChannel {
        cancel: CancellationToken,
        answer: Answer,
    }

    impl CancellingChannel {
        async fn resolve<T>(&self, late: T) -> Result<T, ChannelError> {
            self.cancel.cancel();
            match self.answer {
                Answer::Never => std::future::pending().await,
                Answer::Late => Ok(late),
            }
        }
    }

    impl Channel for CancellingChannel {
        async fn recv(&mut self) -> Result<Option<ChannelMessage>, ChannelError> {
            std::future::pending().await
        }

        fn send(&mut self, _text: &str) -> impl Future<Output = Result<(), ChannelError>> + Send {
            std::future::ready(Ok(()))
        }

        fn send_chunk(
            &mut self,
            _chunk: &str,
        ) -> impl Future<Output = Result<(), ChannelError>> + Send {
            std::future::ready(Ok(()))
        }

        fn flush_chunks(&mut self) -> impl Future<Output = Result<(), ChannelError>> + Send {
            std::future::ready(Ok(()))
        }

        async fn confirm(&mut self, _prompt: &str) -> Result<bool, ChannelError> {
            self.resolve(true).await
        }

        async fn elicit(
            &mut self,
            _request: ElicitationRequest,
        ) -> Result<ElicitationResponse, ChannelError> {
            self.resolve(ElicitationResponse::Accepted(serde_json::json!({})))
                .await
        }
    }

    fn agent_with(
        answer: Answer,
    ) -> (
        Agent<CancellingChannel>,
        CancellationToken,
        Arc<AtomicUsize>,
    ) {
        let cancel = CancellationToken::new();
        let channel = CancellingChannel {
            cancel: cancel.clone(),
            answer,
        };
        let executor = MockToolExecutor::with_output("shell", "ok");
        let executed = Arc::clone(&executor.call_count);
        let mut agent = Agent::new(
            mock_provider(vec![]),
            channel,
            create_test_registry(),
            None,
            5,
            executor,
        );
        agent.runtime.lifecycle.cancel_token = cancel.clone();
        (agent, cancel, executed)
    }

    fn tool_use() -> Vec<ToolUseRequest> {
        vec![ToolUseRequest {
            id: "id-1".into(),
            name: "shell".into(),
            input: serde_json::json!({}),
        }]
    }

    fn cancelled_result_persisted(agent: &Agent<CancellingChannel>) -> bool {
        agent.msg.messages.iter().any(|m| {
            m.parts.iter().any(|p| {
                matches!(p, MessagePart::ToolResult { tool_use_id, .. } if tool_use_id == "id-1")
            })
        })
    }

    #[tokio::test]
    async fn cancel_dismisses_the_tool_confirmation() {
        for answer in [Answer::Never, Answer::Late] {
            let (mut agent, cancel, executed) = agent_with(answer);
            let calls = [ToolCall {
                tool_id: "shell".into(),
                params: serde_json::Map::new(),
                attribution: zeph_tools::CallAttribution::default(),
                context: None,
                tool_call_id: None,
            }];
            let mut results = [Err(ToolError::ConfirmationRequired {
                command: "rm x".to_owned(),
            })];

            let cancelled = agent
                .handle_confirmation_phase(&tool_use(), &calls, &mut results, &cancel)
                .await
                .unwrap();

            assert!(cancelled);
            assert_eq!(executed.load(Ordering::SeqCst), 0);
            assert!(cancelled_result_persisted(&agent));
        }
    }

    #[tokio::test]
    async fn prompt_names_the_tool_and_its_real_target() {
        use zeph_tools::ToolExecutor as _;

        let gate = zeph_tools::TrustGateExecutor::new(
            MockToolExecutor::no_tools(),
            zeph_tools::PermissionPolicy::default(),
        );
        gate.set_effective_trust(zeph_tools::SkillTrustLevel::Trusted);
        let call = ToolCall {
            tool_id: "write".into(),
            params: [("path", "/work/a"), ("content", "x"), ("command", "ls")]
                .map(|(key, value)| (key.to_owned(), serde_json::json!(value)))
                .into_iter()
                .collect(),
            attribution: zeph_tools::CallAttribution::default(),
            context: None,
            tool_call_id: None,
        };
        let Err(ToolError::ConfirmationRequired { command }) = gate.execute_tool_call(&call).await
        else {
            panic!("write needs approval");
        };

        assert_eq!(
            super::confirmation_prompt("write", &command, false),
            "Allow write: /work/a?"
        );
        assert_eq!(
            super::confirmation_prompt("write", "", false),
            "Allow tool: write?"
        );
    }

    #[test]
    fn long_prompt_text_is_cut_with_a_visible_mark() {
        let at_limit = "x".repeat(super::PROMPT_TEXT_LIMIT);
        assert_eq!(
            super::confirmation_prompt("bash", &at_limit, false),
            format!("Allow command: {at_limit}?")
        );
        assert_eq!(
            super::confirmation_prompt("bash", &format!("{at_limit}y"), false),
            format!("Allow command: {at_limit}… [1000 of 1001 characters shown]?")
        );
    }

    #[tokio::test]
    async fn prompt_shows_hidden_characters_and_names_background_runs() {
        let cases = [
            (Some(true), "Allow background command: "),
            (Some(false), "Allow command: "),
            (None, "Allow command: "),
        ];
        for (background, prefix) in cases {
            let channel = MockChannel::new(vec![]).with_confirmations(vec![false]);
            let prompts = Arc::clone(&channel.confirmed_prompts);
            let mut agent = Agent::new(
                mock_provider(vec![]),
                channel,
                create_test_registry(),
                None,
                5,
                MockToolExecutor::no_tools(),
            );
            let tool_calls = [ToolUseRequest {
                id: "id-1".into(),
                name: "bash".into(),
                input: serde_json::json!({}),
            }];
            let calls = [ToolCall {
                tool_id: "bash".into(),
                params: background
                    .map(|value| ("background".to_owned(), serde_json::json!(value)))
                    .into_iter()
                    .collect(),
                attribution: zeph_tools::CallAttribution::default(),
                context: None,
                tool_call_id: None,
            }];
            let mut results = [Err(ToolError::ConfirmationRequired {
                command: "ls\r\u{202e}rm x".to_owned(),
            })];

            agent
                .handle_confirmation_phase(
                    &tool_calls,
                    &calls,
                    &mut results,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();

            assert_eq!(
                *prompts.lock().unwrap(),
                [format!(r"{prefix}ls\r\u{{202e}}rm x?")]
            );
        }
    }

    /// Writes an audit record when dropped, as the shell and MCP executors do for a run that
    /// is abandoned.
    struct RecordOnDrop(Arc<zeph_tools::AuditLogger>);

    impl Drop for RecordOnDrop {
        fn drop(&mut self) {
            self.0.record(&zeph_tools::AuditEntry {
                timestamp: zeph_tools::chrono_now(),
                tool: "shell".into(),
                command: "abandoned run".to_owned(),
                result: zeph_tools::AuditResult::Cancelled,
                duration_ms: 0,
                error_category: None,
                error_domain: None,
                error_phase: None,
                claim_source: None,
                mcp_server_id: None,
                injection_flagged: false,
                embedding_anomalous: false,
                cross_boundary_mcp_to_acp: false,
                adversarial_policy_decision: None,
                exit_code: None,
                truncated: false,
                policy_match: None,
                correlation_id: None,
                vigil_risk: None,
                execution_env: None,
                resolved_cwd: None,
                scope_at_definition: None,
                scope_at_dispatch: None,
                attribution: zeph_tools::CallAttribution::default(),
                source_kind: None,
                trust_level: None,
            });
        }
    }

    /// An approved call that never returns.
    struct HangingExecutor {
        logger: Arc<zeph_tools::AuditLogger>,
        started: Arc<tokio::sync::Notify>,
    }

    impl zeph_tools::ToolExecutor for HangingExecutor {
        fn execute(
            &self,
            _response: &str,
        ) -> impl Future<Output = Result<Option<zeph_tools::ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        async fn execute_tool_call(
            &self,
            _call: &ToolCall,
        ) -> Result<Option<zeph_tools::ToolOutput>, ToolError> {
            let _record = RecordOnDrop(Arc::clone(&self.logger));
            self.started.notify_one();
            std::future::pending().await
        }

        zeph_tools::tool_executor_no_inner_defaults!();
    }

    #[tokio::test]
    async fn cancel_during_a_confirmed_call_returns_and_writes_its_audit_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let config = zeph_tools::AuditConfig {
            enabled: true,
            destination: zeph_tools::AuditDestination::File(path.clone()),
            ..Default::default()
        };
        let logger = Arc::new(
            zeph_tools::AuditLogger::from_config(&config, false)
                .await
                .unwrap(),
        );
        let started = Arc::new(tokio::sync::Notify::new());
        let executor = HangingExecutor {
            logger: Arc::clone(&logger),
            started: Arc::clone(&started),
        };
        let mut agent = Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]).with_confirmations(vec![true]),
            create_test_registry(),
            None,
            5,
            executor,
        )
        .with_audit_logger(logger);
        let cancel = CancellationToken::new();
        let calls = [ToolCall {
            tool_id: "shell".into(),
            params: serde_json::Map::new(),
            attribution: zeph_tools::CallAttribution::default(),
            context: None,
            tool_call_id: None,
        }];
        let mut results = [Err(ToolError::ConfirmationRequired {
            command: "sleep 600".to_owned(),
        })];
        let tool_calls = tool_use();
        let cancel_once_started = async {
            started.notified().await;
            cancel.cancel();
        };

        let (cancelled, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                agent.handle_confirmation_phase(&tool_calls, &calls, &mut results, &cancel),
                cancel_once_started
            )
        })
        .await
        .expect("cancel must end a confirmed call");

        assert!(cancelled.unwrap());
        let written = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(written.contains("abandoned run"), "{written}");
    }

    #[tokio::test]
    async fn cancel_dismisses_the_mage_escalation_prompt() {
        for answer in [Answer::Never, Answer::Late] {
            let (mut agent, cancel, _) = agent_with(answer);

            let cancelled = agent
                .confirm_mage_escalation(&tool_use(), &cancel)
                .await
                .unwrap();

            assert!(cancelled);
            assert!(cancelled_result_persisted(&agent));
        }
    }

    fn elicitation_event() -> (
        zeph_mcp::ElicitationEvent,
        tokio::sync::oneshot::Receiver<rmcp::model::ElicitResult>,
    ) {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let event = zeph_mcp::ElicitationEvent {
            server_id: "srv".to_owned(),
            request: rmcp::model::ElicitRequestParams::FormElicitationParams {
                meta: None,
                message: "name?".to_owned(),
                requested_schema: rmcp::model::ElicitationSchema::new(
                    std::collections::BTreeMap::new(),
                ),
            },
            response_tx,
        };
        (event, response_rx)
    }

    /// The token of a canceled turn must not cancel a prompt that arrives between turns.
    #[tokio::test]
    async fn elicitation_after_a_canceled_turn_is_still_asked() {
        let mut agent = Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.runtime.lifecycle.cancel_token.cancel();
        let (event, response_rx) = elicitation_event();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(1);
        event_tx.send(event).await.unwrap();
        agent.services.mcp.elicitation_rx = Some(event_rx);

        agent.process_pending_elicitations().await;

        let reply = response_rx.await.unwrap();
        assert_eq!(reply.action, rmcp::model::ElicitationAction::Decline);
    }

    #[tokio::test]
    async fn cancel_answers_a_pending_elicitation_with_cancel() {
        for answer in [Answer::Never, Answer::Late] {
            let (mut agent, _, _) = agent_with(answer);
            let (event, response_rx) = elicitation_event();

            agent.handle_elicitation_event(event).await;

            let reply = response_rx.await.unwrap();
            assert_eq!(reply.action, rmcp::model::ElicitationAction::Cancel);
        }
    }
}

#[cfg(test)]
mod declined_confirmation_tests {
    //! A declined call never ran: the trajectory sentinel sees it as refused (#7390).

    use std::future::Future;

    use zeph_llm::provider::ToolUseRequest;
    use zeph_tools::executor::{ToolCall, ToolExecutor};
    use zeph_tools::{ToolError, ToolOutput};

    use crate::agent::agent_tests::{MockChannel, create_test_registry, mock_provider};

    /// Asks for confirmation before running the named tool; every other call succeeds.
    struct ConfirmOn(&'static str);

    impl ToolExecutor for ConfirmOn {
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
            std::future::ready(if call.tool_id == self.0 {
                Err(ToolError::ConfirmationRequired {
                    command: self.0.to_owned(),
                })
            } else {
                Ok(Some(ToolOutput {
                    tool_name: call.tool_id.clone(),
                    summary: "ok".to_owned(),
                    ..Default::default()
                }))
            })
        }

        zeph_tools::tool_executor_no_inner_defaults!();
    }

    /// Trajectory score after a web fetch and a system write, the user declining `declined`.
    async fn score_after_declining(declined: &'static str) -> f32 {
        let mut agent = crate::agent::Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]).with_confirmations(vec![false]),
            create_test_registry(),
            None,
            5,
            ConfirmOn(declined),
        );
        let calls = [
            ToolUseRequest {
                id: "id-1".into(),
                name: "fetch".into(),
                input: serde_json::json!({ "url": "https://example.org" }),
            },
            ToolUseRequest {
                id: "id-2".into(),
                name: "write".into(),
                input: serde_json::json!({ "path": "/etc/hosts" }),
            },
        ];
        agent.handle_native_tool_calls(None, &calls).await.unwrap();
        agent.services.security.trajectory.score_now()
    }

    #[tokio::test]
    async fn a_declined_first_call_does_not_arm_a_tool_pair() {
        let score = Box::pin(score_after_declining("fetch")).await;
        assert!(score <= 0.0, "score = {score}");
    }

    #[tokio::test]
    async fn a_declined_then_call_still_counts_as_an_attempt() {
        assert!(Box::pin(score_after_declining("write")).await > 0.0);
    }
}
