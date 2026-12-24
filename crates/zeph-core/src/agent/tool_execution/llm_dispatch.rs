// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use tracing::Instrument;
use zeph_llm::provider::{ChatResponse, LlmProvider, ToolDefinition};

use crate::agent::Agent;
use crate::agent::speculative::stream_drainer::DrainedTurn;
use crate::channel::Channel;

impl<C: Channel> Agent<C> {
    #[tracing::instrument(
        name = "core.tool.chat_retry",
        skip_all,
        level = "debug",
        fields(max_attempts),
        err(level = "debug")
    )]
    pub(super) async fn call_chat_with_tools_retry(
        &mut self,
        tool_defs: &[ToolDefinition],
        max_attempts: usize,
    ) -> Result<Option<ChatResponse>, crate::agent::error::AgentError> {
        let mut thinking_stripped = false;
        for attempt in 0..max_attempts {
            match self.call_chat_with_tools(tool_defs).await {
                Ok(result) => return Ok(result),
                Err(e)
                    if e.is_thinking_binding_mismatch()
                        && !thinking_stripped
                        && attempt + 1 < max_attempts =>
                {
                    // Recovery when `drop_block` is unavailable (beta latched off, unknown model)
                    // or a history rewrite escaped the seam: drop all thinking, retry once.
                    tracing::warn!(
                        attempt,
                        "thinking binding mismatch; stripping thinking from history and retrying"
                    );
                    zeph_llm::provider::strip_thinking_from(&mut self.msg.messages, 0);
                    thinking_stripped = true;
                }
                Err(e) if e.is_context_length_error() && attempt + 1 < max_attempts => {
                    tracing::warn!(
                        attempt,
                        "chat_with_tools context length exceeded, compacting and retrying"
                    );
                    self.channel
                        .send_status_best_effort("context too long, compacting...")
                        .await;
                    let _ = self.compact_context().await?;
                    self.channel.clear_status_best_effort().await;
                }
                Err(e) if e.is_beta_header_rejected() && attempt + 1 < max_attempts => {
                    // SEC-COMPACT-03: the compact-2026-01-12 beta header was rejected by the API.
                    // The provider already set its internal flag; disable client-side gate and
                    // retry so this turn is not lost.
                    tracing::warn!(
                        attempt,
                        "server compaction beta header rejected; \
                        falling back to client-side compaction and retrying"
                    );
                    self.runtime.providers.server_compaction_active = false;
                    self.channel
                        .send_status_best_effort(
                            "server compaction unavailable, falling back to client-side...",
                        )
                        .await;
                    self.channel.clear_status_best_effort().await;
                }
                Err(crate::agent::error::AgentError::Llm(e)) if e.is_refusal() => {
                    return self.surface_refusal(&e).await;
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!("loop covers all attempts")
    }

    #[tracing::instrument(
        name = "core.tool.call_chat",
        skip_all,
        level = "debug",
        err(level = "debug")
    )]
    pub(super) async fn call_chat_with_tools(
        &mut self,
        tool_defs: &[ToolDefinition],
    ) -> Result<Option<ChatResponse>, crate::agent::error::AgentError> {
        if let Err(e) = self.enforce_daily_budget().await {
            self.channel
                .send(&format!("Budget limit reached: {e}"))
                .await?;
            return Ok(None);
        }

        self.prepare_request_state();

        tracing::debug!(
            tool_count = tool_defs.len(),
            provider_name = self.provider.name(),
            "call_chat_with_tools"
        );
        let llm_timeout = std::time::Duration::from_secs(self.runtime.config.timeouts.llm_seconds);
        let start = std::time::Instant::now();

        let memcot_state_for_dump =
            match self.services.memory.extraction.memcot_accumulator.as_ref() {
                Some(acc) => acc.current_state().await,
                None => None,
            };

        // RuntimeLayer before_chat hooks (MVP: empty vec = zero iterations).
        if let Some(sc) = self.run_before_chat_layers(tool_defs).await? {
            return Ok(Some(sc));
        }

        // CR-01: open LLM span before the call.
        let trace_guard = self.runtime.debug.trace_collector.as_ref().and_then(|tc| {
            self.runtime
                .debug
                .current_iteration_span_id
                .map(|id| tc.begin_llm_request(id))
        });

        let llm_span = tracing::info_span!(
            "llm.turn_call",
            model = %self.runtime.config.model_name,
            provider = self.provider.name(),
        );

        // PAAC secret masking (#5437) is a structural choke point at the provider boundary
        // (`AnyProvider::masked`/`MaskedProvider` in `zeph-llm`), not a per-call-site concern —
        // `self.provider` masks registered secrets from `messages` transparently before every
        // `chat*`/`debug_request_json` call, so no explicit masking step is needed here.
        let dump_id = self.prepare_chat_debug_dump(tool_defs, memcot_state_for_dump.as_deref());

        // A request is leaving: a keepalive ping still in flight is pointless now.
        self.keepalive_mark_activity();
        let Some(mut result) = self
            .dispatch_chat_with_tools(tool_defs, llm_timeout, llm_span)
            .await?
        else {
            return Ok(None);
        };

        // Captured before compaction can rewrite the history: this is the exact request the
        // provider just accepted. Every successful response counts, tool-use ones included:
        // the wait that follows a tool-use response is the long tool run the cache must survive.
        self.keepalive_capture(tool_defs);
        self.sync_secret_mask_metric();
        self.record_chat_metrics_and_compact(start, &mut result)
            .await?;

        // Accumulate LLM chat latency into the per-turn timing accumulator (#2820).
        let llm_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.runtime.metrics.pending_timings.llm_chat_ms = self
            .runtime
            .metrics
            .pending_timings
            .llm_chat_ms
            .saturating_add(llm_ms);

        // CR-01: close LLM span after the call completes.
        self.record_llm_trace_span_close(trace_guard, start);

        self.runtime.debug.write_chat_debug_dump(
            dump_id,
            &result,
            &self.services.security.pii_filter,
        );

        // RuntimeLayer after_chat hooks (MVP: empty vec = zero iterations).
        self.run_after_chat_layers(&result).await;

        Ok(Some(result))
    }

    #[tracing::instrument(
        name = "core.tool.dispatch_chat",
        skip_all,
        level = "debug",
        err(level = "debug")
    )]
    async fn dispatch_chat_with_tools(
        &mut self,
        tool_defs: &[ToolDefinition],
        llm_timeout: std::time::Duration,
        llm_span: tracing::Span,
    ) -> Result<Option<ChatResponse>, crate::agent::error::AgentError> {
        let streaming_engine = self.streaming_speculation_engine();

        // Taken before the request is sent, so time to first token and failed-call latency include
        // opening the stream.
        let started = std::time::Instant::now();
        let opened_stream = if streaming_engine.is_some() {
            match self
                .provider
                .chat_with_tools_stream(&self.msg.messages, tool_defs)
                .await
            {
                Ok(stream) => Some(stream),
                Err(e) => {
                    tracing::warn!(error = %e, "speculative SSE stream failed to open, falling back");
                    self.channel
                        .send_status_best_effort(
                            "stream failed, retrying without streaming\u{2026}",
                        )
                        .await;
                    None
                }
            }
        } else {
            None
        };

        if let (Some(stream), Some(engine)) = (opened_stream, streaming_engine) {
            let threshold = engine.confidence_threshold();
            let drainer = crate::agent::speculative::stream_drainer::SpeculativeStreamDrainer::new(
                stream,
                std::sync::Arc::clone(&engine),
                threshold,
                self.speculative_dispatch_gate(),
                tool_defs.iter().collect(),
                started,
            );
            let drain_fut = tokio::time::timeout(llm_timeout, drainer.drive().instrument(llm_span));
            let timeout_result = tokio::select! {
                r = drain_fut => r,
                () = self.runtime.lifecycle.cancel_token.cancelled() => {
                    tracing::info!("chat_with_tools (streaming) cancelled by user");
                    engine.cancel_pending();
                    self.update_metrics(|m| m.cancellations += 1);
                    self.channel.send("[Cancelled]").await?;
                    return Ok(None);
                }
            };
            // Billed here, before the non-streaming fallback overwrites the provider's usage.
            if !matches!(timeout_result, Ok(Ok(_))) {
                self.record_failed_turn_call(started).await;
            }
            return self
                .finish_stream_drain(timeout_result, &engine, tool_defs, llm_timeout)
                .await;
        }
        // Provider does not support tool streaming or speculative mode is off — normal path.
        self.call_non_streaming(tool_defs, llm_timeout, llm_span)
            .await
    }

    /// Turn the outcome of a speculative stream drain into the chat result, cancelling in-flight
    /// speculation and falling back to exactly one non-streaming call when the stream failed.
    pub(super) async fn finish_stream_drain(
        &mut self,
        timeout_result: Result<
            Result<DrainedTurn, zeph_llm::LlmError>,
            tokio::time::error::Elapsed,
        >,
        engine: &crate::agent::speculative::SpeculationEngine,
        tool_defs: &[ToolDefinition],
        llm_timeout: std::time::Duration,
    ) -> Result<Option<ChatResponse>, crate::agent::error::AgentError> {
        match timeout_result {
            Ok(Ok(DrainedTurn {
                response: resp,
                ttft_ms,
            })) => {
                // Issue #6549: true TTFT from the speculative stream, consumed by the
                // next build_usage_record call in record_chat_metrics_and_compact.
                self.runtime.metrics.stream_ttft_ms = ttft_ms;
                Ok(Some(resp))
            }
            Ok(Err(e)) if e.is_refusal() => {
                engine.cancel_pending();
                self.surface_refusal(&e).await
            }
            Ok(Err(e)) => {
                engine.cancel_pending();
                tracing::warn!(error = %e, "speculative SSE stream failed, falling back");
                self.channel
                    .send_status_best_effort("stream failed, retrying without streaming\u{2026}")
                    .await;
                self.call_non_streaming(tool_defs, llm_timeout, tracing::Span::none())
                    .await
            }
            Err(_) => {
                engine.cancel_pending();
                self.channel
                    .send("LLM request timed out. Please try again.")
                    .await?;
                Ok(None)
            }
        }
    }

    /// Dispatch a single non-streaming `chat_with_tools` call under a timeout, racing
    /// cancellation. `llm_span` instruments the chat future; pass `tracing::Span::none()`
    /// (a documented no-op for `.instrument()`) when no outer span should wrap the call,
    /// e.g. the speculative-stream fallback path which is not part of the main LLM span.
    async fn call_non_streaming(
        &mut self,
        tool_defs: &[ToolDefinition],
        llm_timeout: std::time::Duration,
        llm_span: tracing::Span,
    ) -> Result<Option<ChatResponse>, crate::agent::error::AgentError> {
        let started = std::time::Instant::now();
        let chat_fut = tokio::time::timeout(
            llm_timeout,
            self.provider
                .chat_with_tools(&self.msg.messages, tool_defs)
                .instrument(llm_span),
        );
        let timeout_result = tokio::select! {
            r = chat_fut => r,
            () = self.runtime.lifecycle.cancel_token.cancelled() => {
                tracing::info!("chat_with_tools cancelled by user");
                self.update_metrics(|m| m.cancellations += 1);
                self.channel.send("[Cancelled]").await?;
                return Ok(None);
            }
        };
        if matches!(timeout_result, Ok(Err(_))) {
            self.record_failed_turn_call(started).await;
        }
        match timeout_result {
            Ok(Ok(r)) => Ok(Some(r)),
            Ok(Err(e)) if e.is_refusal() => self.surface_refusal(&e).await,
            Ok(Err(e)) => Err(e.into()),
            Err(_) => {
                self.channel
                    .send("LLM request timed out. Please try again.")
                    .await?;
                Ok(None)
            }
        }
    }

    /// Tell the user the model declined and end the turn without persisting anything.
    ///
    /// A refusal is a policy decision of the provider: it is never retried and never reaches
    /// history.
    async fn surface_refusal(
        &mut self,
        error: &zeph_llm::LlmError,
    ) -> Result<Option<ChatResponse>, crate::agent::error::AgentError> {
        tracing::warn!(error = %error, "model refused the request");
        let message = match error {
            zeph_llm::LlmError::Refused {
                category: Some(category),
                ..
            } => format!("The model declined this request (category: {category})."),
            _ => "The model declined this request.".to_owned(),
        };
        self.discard_refused_turn().await;
        self.channel.send(&message).await?;
        Ok(None)
    }

    /// Drop the current user turn (its input and everything after) from memory and soft-delete the
    /// persisted rows, so the refused prompt is not re-sent on every later request or after a
    /// restart. Skipped outside a user turn and in nested calls (self-reflection) so older turns stay intact.
    async fn discard_refused_turn(&mut self) {
        let lifecycle = &self.runtime.lifecycle;
        if lifecycle.user_turn_scope.depth() == 0 || lifecycle.response_depth.depth() != 1 {
            return;
        }
        let Some(start) =
            self.msg.messages.iter().rposition(|m| {
                m.metadata.origin == Some(zeph_llm::provider::MessageOrigin::TurnInput)
            })
        else {
            return;
        };
        let ids: Vec<zeph_memory::types::MessageId> = self
            .msg
            .messages
            .split_off(start)
            .iter()
            .filter_map(|m| m.metadata.db_id)
            .map(zeph_memory::types::MessageId)
            .collect();
        self.msg.recompute_non_system_count();
        self.recompute_prompt_tokens();
        let Some(memory) = self.services.memory.persistence.memory.clone() else {
            return;
        };
        if let Err(e) = memory.sqlite().soft_delete_messages(&ids).await {
            tracing::warn!(error = %e, "failed to soft-delete refused turn from the database");
        }
    }

    /// Update the `secret_mask_applied` metric from the primary provider's running total
    /// (#5437). Masking is a structural choke point at the provider boundary now
    /// (`AnyProvider::masked_call_count`), so this mirrors that counter into the metrics
    /// snapshot rather than incrementing per-call-site — `masked_call_count` returns `None`
    /// for an unwrapped (unmasked) provider, in which case the metric stays at 0.
    pub(crate) fn sync_secret_mask_metric(&mut self) {
        if let Some(count) = self.provider.masked_call_count() {
            self.update_metrics(|m| m.secret_mask_applied = count);
        }
    }

    /// The speculation engine when its mode sends the tool request as a stream.
    fn streaming_speculation_engine(
        &self,
    ) -> Option<std::sync::Arc<crate::agent::speculative::SpeculationEngine>> {
        self.services
            .speculation_engine
            .as_ref()
            .filter(|e| {
                matches!(
                    e.mode(),
                    zeph_config::tools::SpeculationMode::Decoding
                        | zeph_config::tools::SpeculationMode::Both
                )
            })
            .map(std::sync::Arc::clone)
    }

    fn prepare_chat_debug_dump(
        &self,
        tool_defs: &[ToolDefinition],
        memcot_state: Option<&str>,
    ) -> Option<u32> {
        // `self.provider.debug_request_json` masks registered secrets internally when wrapped
        // via `AnyProvider::masked` (#5437) — but `RequestDebugDump.messages` is ALSO serialized
        // directly by `json_dump`/`raw_dump` (independent of `provider_request`, for providers
        // whose wire format doesn't carry a full messages array or for the JSON dump's own
        // "messages" field), so it needs its own masked view; the provider abstraction can't
        // cover this since it's a local file-serialization concern, not an outbound wire call.
        // Computed lazily inside the `debug_dumper.is_some()` branch below — `debug_dumper` is
        // `None` in ordinary production runs, and `mask_messages` is not free even with its own
        // non-cloning pre-scan (it still walks every message's text), so this must not run on
        // every dispatch when there is no dump to build.
        self.runtime
            .debug
            .debug_dumper
            .as_ref()
            .map(|d: &crate::debug_dump::DebugDumper| {
                let masked_for_dump = self
                    .services
                    .security
                    .secret_registry
                    .as_deref()
                    .and_then(|r| zeph_llm::mask_messages(r, &self.msg.messages));
                let messages_for_dump = masked_for_dump.as_deref().unwrap_or(&self.msg.messages);
                // Skip expensive serialization when Trace format returns early without using it.
                let provider_request = if d.is_trace_format() {
                    serde_json::Value::Null
                } else {
                    self.provider.debug_request_json(
                        messages_for_dump,
                        tool_defs,
                        self.streaming_speculation_engine().is_some(),
                    ) // lgtm[rust/cleartext-logging]
                };
                d.dump_request(&crate::debug_dump::RequestDebugDump {
                    model_name: &self.runtime.config.model_name,
                    messages: messages_for_dump,
                    tools: tool_defs,
                    provider_request,
                    memcot_state,
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::sync::Arc;
    use std::time::Duration;

    use zeph_config::tools::{SpeculationMode, SpeculativeConfig};
    use zeph_llm::any::AnyProvider;
    use zeph_llm::claude::ClaudeProvider;
    use zeph_llm::provider::{Message, Role, ToolDefinition};

    use crate::agent::Agent;
    use crate::agent::agent_tests::{MockChannel, MockToolExecutor, create_test_registry};
    use crate::agent::speculative::SpeculationEngine;

    const OPEN_DELAY: Duration = Duration::from_millis(300);

    /// Serves one Claude SSE reply whose response headers arrive only after `OPEN_DELAY`.
    fn delayed_claude_endpoint() -> String {
        const EVENTS: [(&str, &str); 6] = [
            (
                "message_start",
                r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-sonnet-5","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":0}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            (
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":1}}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ];

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut reader = BufReader::new(listener.accept().unwrap().0);
            let mut length = 0;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            std::thread::sleep(OPEN_DELAY);
            let body = EVENTS
                .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
                .concat();
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(reply.as_bytes()).unwrap();
        });
        base_url
    }

    /// #7410: the time to first token starts when the request is sent, not when draining starts.
    #[tokio::test]
    async fn speculative_ttft_includes_the_stream_open() {
        let provider = ClaudeProvider::new("k".into(), "claude-sonnet-5".into(), 1024)
            .with_base_url(delayed_claude_endpoint());
        let engine = SpeculationEngine::new(
            Arc::new(MockToolExecutor::no_tools()),
            SpeculativeConfig {
                mode: SpeculationMode::Decoding,
                ..SpeculativeConfig::default()
            },
        );
        let mut agent = Agent::new(
            AnyProvider::Claude(provider),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        )
        .with_speculation_engine(Some(Arc::new(engine)));
        agent
            .msg
            .messages
            .push(Message::from_legacy(Role::User, "hi"));
        let tools = [ToolDefinition {
            name: "read".into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            output_schema: None,
        }];

        let response = agent
            .dispatch_chat_with_tools(&tools, Duration::from_secs(30), tracing::Span::none())
            .await
            .unwrap();

        assert!(response.is_some());
        let ttft = agent.runtime.metrics.stream_ttft_ms.expect("streamed");
        assert!(u128::from(ttft) >= OPEN_DELAY.as_millis(), "{ttft}");
    }
}
