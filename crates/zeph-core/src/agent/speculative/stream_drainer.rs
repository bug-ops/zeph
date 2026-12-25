// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Decoding-level speculative dispatch: `SpeculativeStreamDrainer`.
//!
//! Consumes a [`ToolSseStream`] from the Claude SSE tool-use path, fires speculative
//! dispatches via [`SpeculationEngine::try_dispatch`] as soon as all required JSON fields
//! are present in the partial input buffer, and assembles a complete [`ChatResponse`] at
//! stream end — including thinking blocks.
//!
//! Mode gate: only active when `speculative.mode` is `Decoding` or `Both`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use tokio_stream::StreamExt;
use tracing::debug;
use zeph_common::ToolName;
use zeph_llm::provider::{AssistantContentBuilder, ChatResponse, ToolDefinition, ToolUseRequest};
use zeph_llm::sse::{ToolSseEvent, ToolSseStream};
use zeph_llm::thinking_replay::ThinkingReplay;

use super::SpeculationEngine;
use super::partial_json::{PartialJsonParser, PrefixState};
use super::prediction::{Prediction, PredictionSource};
use crate::agent::turn_gate::DispatchGate;

/// Result of draining one tool stream.
#[derive(Debug)]
pub struct DrainedTurn {
    /// The assembled response, identical to what `chat_with_tools` would return.
    pub response: ChatResponse,
    /// Elapsed milliseconds to the first SSE event, `None` if the stream yielded none.
    pub ttft_ms: Option<u64>,
}

/// Required argument names of every tool offered in a request, from its input schema.
///
/// A tool that is absent is never speculated on: without its schema there is no way to tell when
/// its arguments are complete.
#[derive(Debug, Default)]
pub struct RequiredArgs(HashMap<ToolName, Vec<String>>);

impl<'a> FromIterator<&'a ToolDefinition> for RequiredArgs {
    fn from_iter<T: IntoIterator<Item = &'a ToolDefinition>>(definitions: T) -> Self {
        Self(
            definitions
                .into_iter()
                .map(|definition| {
                    let required = definition
                        .parameters
                        .get("required")
                        .and_then(serde_json::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|key| key.as_str().map(str::to_owned))
                        .collect();
                    (definition.name.clone(), required)
                })
                .collect(),
        )
    }
}

/// Drives a `ToolSseStream`, intercepts `InputJsonDelta` events for speculative dispatch,
/// and reassembles a `ChatResponse` for the normal tool-dispatch path.
///
/// `ToolBlockStart` events populate tool metadata before any `InputJsonDelta` arrives,
/// ensuring speculative dispatch can fire incrementally during streaming.
pub struct SpeculativeStreamDrainer {
    stream: ToolSseStream,
    engine: Arc<SpeculationEngine>,
    confidence_threshold: f32,
    /// Dispatch gates applied before any speculative execution: speculation obeys the same
    /// turn-set and `requires` rules as the normal path.
    gate: DispatchGate,
    required: RequiredArgs,
    /// When the request that opened `stream` was sent.
    started: Instant,
    /// Per-tool-index partial JSON parser; `None` for a call that is never speculated on.
    parsers: HashMap<usize, Option<PartialJsonParser>>,
}

impl SpeculativeStreamDrainer {
    /// Create a new drainer.
    ///
    /// `confidence_threshold` gates speculation. Trust level is enforced internally
    /// by `engine.try_dispatch`. `gate` is the snapshot taken for the current request; it is
    /// required so no caller can speculate without the turn-set, `requires`, tools-enabled and
    /// quota rules the normal path obeys. `required` comes from the tool definitions of the same
    /// request. `started` must be taken before that request was sent: time to first token is
    /// measured from it.
    #[must_use]
    pub fn new(
        stream: ToolSseStream,
        engine: Arc<SpeculationEngine>,
        confidence_threshold: f32,
        gate: DispatchGate,
        required: RequiredArgs,
        started: Instant,
    ) -> Self {
        Self {
            stream,
            engine,
            confidence_threshold,
            gate,
            required,
            started,
            parsers: HashMap::new(),
        }
    }

    /// Feed one argument fragment to the call's parser and dispatch the call once its arguments
    /// are complete; `true` when the dispatch fired.
    fn speculate(&mut self, index: usize, name: &str, delta: &str) -> bool {
        let Some(required) = self.required.0.get(name) else {
            return false;
        };
        let parser = self.parsers.entry(index).or_insert_with(|| {
            self.engine.is_speculatable(name).then(|| {
                let mut parser = PartialJsonParser::new();
                parser.set_required(required.clone());
                parser
            })
        });
        let Some(parser) = parser else {
            return false;
        };
        let PrefixState::ValidPrefix {
            known_leaves,
            missing_required,
        } = parser.push(delta)
        else {
            return false;
        };
        // Without required arguments only the closing brace says that no more are coming.
        if !missing_required.is_empty() || (required.is_empty() && !parser.is_object_closed()) {
            return false;
        }
        let prediction = Prediction {
            tool_id: name.into(),
            args: known_leaves,
            confidence: self.confidence_threshold,
            source: PredictionSource::StreamPartial,
        };
        self.engine.try_dispatch(
            &prediction,
            zeph_common::SkillTrustLevel::Trusted,
            &self.gate,
        )
    }

    /// Drain the stream, firing speculative dispatches and building the final `ChatResponse`.
    ///
    /// Returns the assembled `ChatResponse` — identical contract to
    /// `LlmProvider::chat_with_tools` — paired with the true time-to-first-token in
    /// milliseconds (issue #6549): the elapsed time from the sending of the request to the first
    /// SSE event received, `None` if the stream ended without ever yielding one. This is the
    /// only production streaming path that feeds the per-message usage ledger (speculative
    /// decoding, `SpeculationMode::Decoding`/`Both`) — capturing it here, at the actual
    /// consumption point, avoids threading a shared usage tracker through `zeph-llm`'s SSE
    /// combinators just for this one call site.
    ///
    /// # Errors
    ///
    /// Returns an `LlmError` if the SSE stream signals a parse or API error.
    pub async fn drive(mut self) -> Result<DrainedTurn, zeph_llm::LlmError> {
        let mut content = AssistantContentBuilder::default();
        let mut has_tool_calls = false;
        let mut replay = ThinkingReplay::Intact;
        let mut compaction: Option<String> = None;
        // Map from tool index → (id, name) collected from ToolCallComplete.
        let mut tool_meta: HashMap<usize, (zeph_common::ToolCallId, String)> = HashMap::new();
        // Track which tool indices have had their speculation fired.
        let mut dispatched: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let mut ttft_ms: Option<u64> = None;

        while let Some(event) = self.stream.next().await {
            if ttft_ms.is_none() {
                ttft_ms =
                    Some(u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX));
            }
            match event {
                ToolSseEvent::ToolBlockStart { index, id, name } => {
                    // Populate tool_meta immediately at block open so InputJsonDelta handlers
                    // can look up id+name before content_block_stop fires ToolCallComplete.
                    tool_meta.insert(index, (id, name));
                }
                ToolSseEvent::InputJsonDelta { index, delta } => {
                    if let Some((_llm_id, name)) = tool_meta.get(&index)
                        && !dispatched.contains(&index)
                        && self.speculate(index, name, &delta)
                    {
                        dispatched.insert(index);
                        debug!(tool = %name, index, "speculative dispatch fired from SSE delta");
                    }
                }
                ToolSseEvent::ToolCallComplete {
                    index,
                    id,
                    name,
                    full_json,
                } => {
                    // tool_meta already populated by ToolBlockStart; update in case of re-order.
                    tool_meta.insert(index, (id.clone(), name.clone()));

                    let input = serde_json::from_str(&full_json)
                        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

                    has_tool_calls = true;
                    content.push_tool_use(ToolUseRequest {
                        id,
                        name: name.into(),
                        input,
                    });
                }
                ToolSseEvent::ThinkingBlockDone(block) => {
                    content.push_thinking(block);
                }
                ToolSseEvent::ThinkingReplay(r) => {
                    replay = replay.merge(r);
                }
                ToolSseEvent::TextBlockStart => content.begin_text_block(),
                ToolSseEvent::ContentChunk(text) => {
                    content.push_text(&text);
                }
                ToolSseEvent::Compaction(summary) => {
                    compaction = Some(summary);
                }
                ToolSseEvent::Error(e) => {
                    return Err(e);
                }
                // ThinkingChunk pass-through; full block assembled via ThinkingBlockDone.
                ToolSseEvent::ThinkingChunk(_) | _ => {}
            }
        }

        let content = content.build();
        let response = if has_tool_calls {
            ChatResponse::ToolUse {
                content,
                replay,
                compaction,
            }
        } else {
            ChatResponse::Text {
                text: content.text().unwrap_or_default(),
                thinking: content.thinking_texts(),
                replay,
                compaction,
            }
        };
        Ok(DrainedTurn { response, ttft_ms })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zeph_tools::{ToolCall, ToolError, ToolExecutor, ToolOutput};

    /// Counts how often it is asked whether a tool is speculatable.
    struct SpyExec {
        asked: AtomicUsize,
        speculatable: bool,
    }

    impl SpyExec {
        fn new(speculatable: bool) -> Self {
            Self {
                asked: AtomicUsize::new(0),
                speculatable,
            }
        }
    }

    impl ToolExecutor for SpyExec {
        fn execute(
            &self,
            _: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }
        fn execute_tool_call(
            &self,
            _: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }
        fn is_tool_speculatable(&self, _: &str) -> bool {
            self.asked.fetch_add(1, Ordering::Relaxed);
            self.speculatable
        }
        fn execute_tool_call_confirmed(
            &self,
            call: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            self.execute_tool_call(call)
        }
        fn checkpoint_undo(&self, _n: usize) -> zeph_tools::CheckpointActionResult {
            zeph_tools::CheckpointActionResult::unsupported()
        }
        fn checkpoint_redo(&self) -> zeph_tools::CheckpointActionResult {
            zeph_tools::CheckpointActionResult::unsupported()
        }
        fn checkpoint_list(&self) -> zeph_tools::CheckpointListResult {
            zeph_tools::CheckpointListResult::default()
        }
        fn requires_confirmation(&self, _call: &ToolCall) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn drainer_new_has_empty_parsers() {
        use std::sync::Arc;
        use zeph_config::tools::SpeculativeConfig;
        use zeph_tools::{ToolCall, ToolError, ToolExecutor, ToolOutput};

        struct NullExec;
        impl ToolExecutor for NullExec {
            fn execute(
                &self,
                _: &str,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                std::future::ready(Ok(None))
            }
            fn execute_tool_call(
                &self,
                _: &ToolCall,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                std::future::ready(Ok(None))
            }
            fn is_tool_speculatable(&self, _: &str) -> bool {
                false
            }
            fn execute_tool_call_confirmed(
                &self,
                call: &ToolCall,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                self.execute_tool_call(call)
            }
            fn checkpoint_undo(&self, _n: usize) -> zeph_tools::CheckpointActionResult {
                zeph_tools::CheckpointActionResult::unsupported()
            }
            fn checkpoint_redo(&self) -> zeph_tools::CheckpointActionResult {
                zeph_tools::CheckpointActionResult::unsupported()
            }
            fn checkpoint_list(&self) -> zeph_tools::CheckpointListResult {
                zeph_tools::CheckpointListResult::default()
            }
            fn requires_confirmation(&self, _call: &ToolCall) -> bool {
                false
            }
        }
        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(NullExec),
            SpeculativeConfig::default(),
        ));
        let drainer = SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::empty()),
            engine,
            0.8,
            DispatchGate::open(),
            RequiredArgs::default(),
            std::time::Instant::now(),
        );
        assert!(drainer.parsers.is_empty());
    }

    /// Verifies the BUG-2 fix: `ToolBlockStart` populates `tool_meta` before any
    /// `InputJsonDelta` arrives, allowing speculative dispatch to fire on the first
    /// complete-args delta rather than waiting until `ToolCallComplete` (block stop).
    #[tokio::test]
    async fn tool_block_start_enables_incremental_dispatch() {
        use std::sync::Arc;
        use zeph_config::tools::{SpeculationMode, SpeculativeConfig};

        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(SpyExec::new(true)),
            SpeculativeConfig {
                mode: SpeculationMode::Decoding,
                ..Default::default()
            },
        ));

        // Sequence: ToolBlockStart (id+name known) → InputJsonDelta (complete args) → ToolCallComplete.
        // Without the fix, tool_meta is empty when InputJsonDelta arrives → dispatch never fires.
        let events = vec![
            ToolSseEvent::ToolBlockStart {
                index: 0,
                id: "toolu_01".into(),
                name: "bash".into(),
            },
            ToolSseEvent::InputJsonDelta {
                index: 0,
                delta: r#"{"command":"ls"}"#.into(),
            },
            ToolSseEvent::ToolCallComplete {
                index: 0,
                id: "toolu_01".into(),
                name: "bash".into(),
                full_json: r#"{"command":"ls"}"#.into(),
            },
        ];

        let drainer = SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::iter(events)),
            Arc::clone(&engine),
            0.0,
            DispatchGate::open(),
            required_args("bash", &["command"]),
            std::time::Instant::now(),
        );
        let DrainedTurn {
            response: result, ..
        } = drainer.drive().await.unwrap();
        // Drainer assembled a ToolUse response.
        assert_matches!(result, ChatResponse::ToolUse { .. });
        assert!(
            !engine.cache.is_empty(),
            "dispatch should have been attempted"
        );
    }

    /// #7373: a call that is never speculated on is not parsed, and the executor is asked
    /// once per tool block.
    #[tokio::test]
    async fn partial_parser_runs_only_for_speculatable_tools() {
        use zeph_config::tools::{SpeculationMode, SpeculativeConfig};

        for speculatable in [false, true] {
            let executor = Arc::new(SpyExec::new(speculatable));
            let engine = Arc::new(super::super::SpeculationEngine::new(
                Arc::clone(&executor) as Arc<dyn zeph_tools::ErasedToolExecutor>,
                SpeculativeConfig {
                    mode: SpeculationMode::Decoding,
                    ..Default::default()
                },
            ));
            let mut drainer = SpeculativeStreamDrainer::new(
                Box::pin(tokio_stream::empty()),
                engine,
                0.0,
                DispatchGate::open(),
                required_args("test", &["command"]),
                std::time::Instant::now(),
            );
            for delta in [r#"{"comm"#, r#"and": "l"#] {
                assert!(!drainer.speculate(0, "test", delta));
            }
            assert_eq!(
                matches!(drainer.parsers.get(&0), Some(Some(_))),
                speculatable
            );
            assert_eq!(executor.asked.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn drive_empty_stream_returns_text_empty() {
        use std::sync::Arc;
        use zeph_config::tools::SpeculativeConfig;
        use zeph_tools::{ToolCall, ToolError, ToolExecutor, ToolOutput};

        struct NullExec;
        impl ToolExecutor for NullExec {
            fn execute(
                &self,
                _: &str,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                std::future::ready(Ok(None))
            }
            fn execute_tool_call(
                &self,
                _: &ToolCall,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                std::future::ready(Ok(None))
            }
            fn is_tool_speculatable(&self, _: &str) -> bool {
                false
            }
            fn execute_tool_call_confirmed(
                &self,
                call: &ToolCall,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                self.execute_tool_call(call)
            }
            fn checkpoint_undo(&self, _n: usize) -> zeph_tools::CheckpointActionResult {
                zeph_tools::CheckpointActionResult::unsupported()
            }
            fn checkpoint_redo(&self) -> zeph_tools::CheckpointActionResult {
                zeph_tools::CheckpointActionResult::unsupported()
            }
            fn checkpoint_list(&self) -> zeph_tools::CheckpointListResult {
                zeph_tools::CheckpointListResult::default()
            }
            fn requires_confirmation(&self, _call: &ToolCall) -> bool {
                false
            }
        }
        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(NullExec),
            SpeculativeConfig::default(),
        ));
        let drainer = SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::empty()),
            engine,
            0.8,
            DispatchGate::open(),
            RequiredArgs::default(),
            std::time::Instant::now(),
        );
        let DrainedTurn {
            response: result,
            ttft_ms,
            ..
        } = drainer.drive().await.unwrap();
        assert_matches!(result, ChatResponse::Text { text: s, .. } if s.is_empty());
        assert_eq!(
            ttft_ms, None,
            "issue #6549: a stream that never yields an event has no TTFT"
        );
    }

    #[tokio::test]
    async fn drive_content_chunk_returns_text() {
        use std::sync::Arc;
        use zeph_config::tools::SpeculativeConfig;
        use zeph_tools::{ToolCall, ToolError, ToolExecutor, ToolOutput};

        struct NullExec;
        impl ToolExecutor for NullExec {
            fn execute(
                &self,
                _: &str,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                std::future::ready(Ok(None))
            }
            fn execute_tool_call(
                &self,
                _: &ToolCall,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                std::future::ready(Ok(None))
            }
            fn is_tool_speculatable(&self, _: &str) -> bool {
                false
            }
            fn execute_tool_call_confirmed(
                &self,
                call: &ToolCall,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                self.execute_tool_call(call)
            }
            fn checkpoint_undo(&self, _n: usize) -> zeph_tools::CheckpointActionResult {
                zeph_tools::CheckpointActionResult::unsupported()
            }
            fn checkpoint_redo(&self) -> zeph_tools::CheckpointActionResult {
                zeph_tools::CheckpointActionResult::unsupported()
            }
            fn checkpoint_list(&self) -> zeph_tools::CheckpointListResult {
                zeph_tools::CheckpointListResult::default()
            }
            fn requires_confirmation(&self, _call: &ToolCall) -> bool {
                false
            }
        }
        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(NullExec),
            SpeculativeConfig::default(),
        ));
        let events = vec![ToolSseEvent::ContentChunk("Hello world".into())];
        let drainer = SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::iter(events)),
            engine,
            0.8,
            DispatchGate::open(),
            RequiredArgs::default(),
            std::time::Instant::now(),
        );
        let DrainedTurn {
            response: result,
            ttft_ms,
            ..
        } = drainer.drive().await.unwrap();
        assert_matches!(result, ChatResponse::Text { text: s, .. } if s == "Hello world");
        assert!(
            ttft_ms.is_some(),
            "issue #6549: a stream that yields at least one event must report a TTFT"
        );
    }

    #[tokio::test]
    async fn drive_tool_call_complete_returns_ordered_tool_use() {
        use zeph_config::tools::SpeculativeConfig;
        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(super::super::tests::AlwaysOkExecutor),
            SpeculativeConfig::default(),
        ));
        let thinking = |text: &str| zeph_llm::provider::ThinkingBlock::Thinking {
            thinking: text.into(),
            signature: "sig".into(),
        };
        let events = vec![
            ToolSseEvent::ThinkingReplay(ThinkingReplay::Dropped {
                first_message_index: 3,
            }),
            ToolSseEvent::ThinkingBlockDone(thinking("first")),
            ToolSseEvent::ContentChunk("pl".into()),
            ToolSseEvent::ContentChunk("an".into()),
            ToolSseEvent::ThinkingBlockDone(thinking("second")),
            ToolSseEvent::ToolCallComplete {
                index: 3,
                id: "toolu_01".into(),
                name: "bash".into(),
                full_json: r#"{"command":"ls"}"#.into(),
            },
        ];
        let drainer = SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::iter(events)),
            engine,
            0.8,
            DispatchGate::open(),
            RequiredArgs::default(),
            std::time::Instant::now(),
        );
        let DrainedTurn {
            response: result, ..
        } = drainer.drive().await.unwrap();
        let ChatResponse::ToolUse {
            content, replay, ..
        } = result
        else {
            panic!("expected ToolUse, got {result:?}");
        };
        assert_eq!(
            replay,
            ThinkingReplay::Dropped {
                first_message_index: 3
            }
        );
        assert_matches!(
            content.blocks(),
            [
                zeph_llm::provider::AssistantBlock::Thinking(
                    zeph_llm::provider::ThinkingBlock::Thinking { thinking: a, .. }
                ),
                zeph_llm::provider::AssistantBlock::Text(t),
                zeph_llm::provider::AssistantBlock::Thinking(
                    zeph_llm::provider::ThinkingBlock::Thinking { thinking: b, .. }
                ),
                zeph_llm::provider::AssistantBlock::ToolUse(call),
            ] if a == "first" && t == "plan" && b == "second"
                && call.id == "toolu_01" && call.name == "bash"
        );
    }

    fn required_args(tool: &str, required: &[&str]) -> RequiredArgs {
        let definition = ToolDefinition {
            name: tool.into(),
            description: String::new(),
            parameters: serde_json::json!({ "required": required }),
            output_schema: None,
        };
        std::iter::once(&definition).collect()
    }

    /// Whether streaming `deltas` for a `test` call started a speculative execution.
    async fn speculates(required: RequiredArgs, deltas: &[&str]) -> bool {
        use zeph_config::tools::{SpeculationMode, SpeculativeConfig};

        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(super::super::tests::AlwaysOkExecutor),
            SpeculativeConfig {
                mode: SpeculationMode::Decoding,
                ..Default::default()
            },
        ));
        let mut events = vec![ToolSseEvent::ToolBlockStart {
            index: 0,
            id: "toolu_01".into(),
            name: "test".into(),
        }];
        events.extend(deltas.iter().map(|delta| ToolSseEvent::InputJsonDelta {
            index: 0,
            delta: (*delta).to_owned(),
        }));
        SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::iter(events)),
            Arc::clone(&engine),
            0.0,
            DispatchGate::open(),
            required,
            std::time::Instant::now(),
        )
        .drive()
        .await
        .unwrap();
        !engine.cache.is_empty()
    }

    /// #7374: a call must not run before its required arguments are complete.
    #[tokio::test]
    async fn incomplete_required_args_are_not_dispatched() {
        let required = || required_args("test", &["path", "content"]);
        assert!(!speculates(required(), &[r#"{"path": "/tm"#]).await);
        assert!(!speculates(required(), &[r#"{"path": "/tmp/a", "content": "he"#]).await);
        assert!(speculates(required(), &[r#"{"path": "/tmp/a", "content": "he""#]).await);
    }

    #[tokio::test]
    async fn tool_without_required_args_is_dispatched_only_when_the_object_closes() {
        let required = || required_args("test", &[]);
        assert!(!speculates(required(), &["{"]).await);
        assert!(!speculates(required(), &[r#"{"path": "/tmp""#]).await);
        assert!(speculates(required(), &[r#"{"path": "/tmp""#, "}"]).await);
    }

    #[tokio::test]
    async fn tool_missing_from_the_definitions_is_never_dispatched() {
        assert!(!speculates(required_args("other", &[]), &[r#"{"path": "/tmp"}"#]).await);
    }

    fn streamed_call_events() -> Vec<ToolSseEvent> {
        vec![
            ToolSseEvent::ToolBlockStart {
                index: 0,
                id: "toolu_01".into(),
                name: "test".into(),
            },
            ToolSseEvent::InputJsonDelta {
                index: 0,
                delta: r#"{"command":"ls"}"#.into(),
            },
        ]
    }

    async fn drive_with_gate(gate: DispatchGate) -> Arc<super::super::SpeculationEngine> {
        use zeph_config::tools::{SpeculationMode, SpeculativeConfig};

        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(super::super::tests::AlwaysOkExecutor),
            SpeculativeConfig {
                mode: SpeculationMode::Decoding,
                ..Default::default()
            },
        ));
        let drainer = SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::iter(streamed_call_events())),
            Arc::clone(&engine),
            0.0,
            gate,
            required_args("test", &["command"]),
            std::time::Instant::now(),
        );
        drainer.drive().await.unwrap();
        engine
    }

    #[tokio::test]
    async fn streamed_call_is_dispatched_speculatively_when_the_gate_is_open() {
        let engine = drive_with_gate(DispatchGate::open()).await;
        assert!(
            !engine.cache.is_empty(),
            "precondition: the call is speculatable"
        );
    }

    #[tokio::test]
    async fn streamed_call_outside_the_turn_set_is_not_dispatched() {
        use crate::agent::turn_gate::{RequiresGate, TurnToolSet};

        let engine = drive_with_gate(DispatchGate::new(
            TurnToolSet::default(),
            RequiresGate::open(),
        ))
        .await;
        assert!(engine.cache.is_empty());
    }

    #[tokio::test]
    async fn streamed_call_is_not_dispatched_when_tools_are_disabled_or_quota_is_spent() {
        use crate::agent::turn_gate::DisabledReason;

        for reason in [
            DisabledReason::ToolsDisabled,
            DisabledReason::QuotaExhausted,
        ] {
            let engine = drive_with_gate(DispatchGate::disabled(reason)).await;
            assert!(engine.cache.is_empty(), "{reason:?} must block speculation");
        }
    }

    #[tokio::test]
    async fn stream_compaction_rides_on_the_response_and_only_on_that_one() {
        use zeph_config::tools::SpeculativeConfig;

        let drive = |events: Vec<ToolSseEvent>| async move {
            let engine = Arc::new(super::super::SpeculationEngine::new(
                Arc::new(super::super::tests::AlwaysOkExecutor),
                SpeculativeConfig::default(),
            ));
            SpeculativeStreamDrainer::new(
                Box::pin(tokio_stream::iter(events)),
                engine,
                0.8,
                DispatchGate::open(),
                RequiredArgs::default(),
                std::time::Instant::now(),
            )
            .drive()
            .await
            .unwrap()
            .response
        };
        let call = || ToolSseEvent::ToolCallComplete {
            index: 0,
            id: "t".into(),
            name: "bash".into(),
            full_json: "{}".into(),
        };

        let with = drive(vec![ToolSseEvent::Compaction("summary".into()), call()]).await;
        let ChatResponse::ToolUse { compaction, .. } = with else {
            panic!("expected ToolUse");
        };
        assert_eq!(compaction.as_deref(), Some("summary"));

        let without = drive(vec![call()]).await;
        let ChatResponse::ToolUse { compaction, .. } = without else {
            panic!("expected ToolUse");
        };
        assert_eq!(compaction, None, "a stream without compaction carries none");
    }

    #[tokio::test]
    async fn text_response_keeps_the_stream_thinking_replay() {
        use zeph_config::tools::SpeculativeConfig;

        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(super::super::tests::AlwaysOkExecutor),
            SpeculativeConfig::default(),
        ));
        let events = vec![
            ToolSseEvent::ThinkingReplay(ThinkingReplay::Dropped {
                first_message_index: 2,
            }),
            ToolSseEvent::ContentChunk("plain answer".into()),
        ];
        let response = SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::iter(events)),
            engine,
            0.8,
            DispatchGate::open(),
            RequiredArgs::default(),
            std::time::Instant::now(),
        )
        .drive()
        .await
        .unwrap()
        .response;

        assert_matches!(response, ChatResponse::Text { .. });
        assert_eq!(
            response.replay(),
            ThinkingReplay::Dropped {
                first_message_index: 2
            }
        );
    }

    #[tokio::test]
    async fn text_response_keeps_the_stream_compaction() {
        use zeph_config::tools::SpeculativeConfig;

        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(super::super::tests::AlwaysOkExecutor),
            SpeculativeConfig::default(),
        ));
        let events = vec![
            ToolSseEvent::Compaction("summary".into()),
            ToolSseEvent::ContentChunk("plain answer".into()),
        ];
        let response = SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::iter(events)),
            engine,
            0.8,
            DispatchGate::open(),
            RequiredArgs::default(),
            std::time::Instant::now(),
        )
        .drive()
        .await
        .unwrap()
        .response;

        let ChatResponse::Text {
            text, compaction, ..
        } = response
        else {
            panic!("expected Text");
        };
        assert_eq!(text, "plain answer");
        assert_eq!(compaction.as_deref(), Some("summary"));
    }

    #[tokio::test]
    async fn drive_error_event_propagates() {
        use std::sync::Arc;
        use zeph_config::tools::SpeculativeConfig;
        use zeph_tools::{ToolCall, ToolError, ToolExecutor, ToolOutput};

        struct NullExec;
        impl ToolExecutor for NullExec {
            fn execute(
                &self,
                _: &str,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                std::future::ready(Ok(None))
            }
            fn execute_tool_call(
                &self,
                _: &ToolCall,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                std::future::ready(Ok(None))
            }
            fn is_tool_speculatable(&self, _: &str) -> bool {
                false
            }
            fn execute_tool_call_confirmed(
                &self,
                call: &ToolCall,
            ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
            {
                self.execute_tool_call(call)
            }
            fn checkpoint_undo(&self, _n: usize) -> zeph_tools::CheckpointActionResult {
                zeph_tools::CheckpointActionResult::unsupported()
            }
            fn checkpoint_redo(&self) -> zeph_tools::CheckpointActionResult {
                zeph_tools::CheckpointActionResult::unsupported()
            }
            fn checkpoint_list(&self) -> zeph_tools::CheckpointListResult {
                zeph_tools::CheckpointListResult::default()
            }
            fn requires_confirmation(&self, _call: &ToolCall) -> bool {
                false
            }
        }
        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(NullExec),
            SpeculativeConfig::default(),
        ));
        let events = vec![ToolSseEvent::Error(zeph_llm::LlmError::SseParse(
            "boom".into(),
        ))];
        let drainer = SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::iter(events)),
            engine,
            0.8,
            DispatchGate::open(),
            RequiredArgs::default(),
            std::time::Instant::now(),
        );
        let result = drainer.drive().await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("boom"));
    }

    #[tokio::test]
    async fn drive_text_reply_carries_thinking() {
        let engine = Arc::new(super::super::SpeculationEngine::new(
            Arc::new(crate::testing::MockToolExecutor::no_tools()),
            zeph_config::tools::SpeculativeConfig::default(),
        ));
        let events = vec![
            ToolSseEvent::ThinkingBlockDone(zeph_llm::provider::ThinkingBlock::Thinking {
                thinking: "let me add".into(),
                signature: "sig".into(),
            }),
            ToolSseEvent::TextBlockStart,
            ToolSseEvent::ContentChunk("4".into()),
        ];
        let drainer = SpeculativeStreamDrainer::new(
            Box::pin(tokio_stream::iter(events)),
            engine,
            0.8,
            DispatchGate::open(),
            RequiredArgs::default(),
            std::time::Instant::now(),
        );

        let DrainedTurn { response, .. } = drainer.drive().await.unwrap();

        assert_matches!(
            response,
            ChatResponse::Text { text, thinking, .. } if text == "4" && thinking == ["let me add"]
        );
    }
}
