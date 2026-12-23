// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! MAGE trajectory-risk confirmation and escalation gates.
//!
//! Covers the human-in-the-loop confirmation phase (`ConfirmationRequired` tool errors) and
//! the MAGE trajectory risk hard-block/soft-escalation gates (spec 004-19 FR-004–FR-006).
//! Split out of `tier_loop.rs` — see that module for the orchestration entry point that calls
//! into these gates.

use tokio_util::sync::CancellationToken;
use zeph_tools::executor::ToolCall;

use crate::agent::Agent;
use crate::channel::{Channel, ChannelError};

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
                    let prompt = if command.is_empty() {
                        format!("Allow tool: {}?", tc.name)
                    } else {
                        format!("Allow command: {command}?")
                    };
                    let Some(approved) = self.confirm_unless_cancelled(&prompt, cancel).await?
                    else {
                        self.cancel_tool_batch(tool_calls, "tool execution cancelled by user")
                            .await?;
                        return Ok(true);
                    };
                    Some(if approved {
                        // execute_tool_call_confirmed_erased bypasses check_trust; a second
                        // ConfirmationRequired here indicates a misconfigured executor stack.
                        self.tool_executor
                            .execute_tool_call_confirmed_erased(&calls[idx])
                            .await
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
