// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
// Integration tests await full agent sessions; future size reflects real agent state.

use zeph_llm::any::AnyProvider;
use zeph_llm::mock::MockProvider;
use zeph_llm::provider::{Message, MessageMetadata, Role};
use zeph_memory::semantic::SemanticMemory;

use crate::agent::agent_tests::{
    MockChannel, MockToolExecutor, create_test_registry, mock_provider,
};
use crate::agent::{Agent, ShutdownLlmWork};

#[tokio::test]
async fn shutdown_summary_disabled_skips_llm() {
    let (mock, recorded) = MockProvider::default().with_recording();
    let provider = AnyProvider::Mock(mock);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let mut agent = Agent::new(provider, channel, registry, None, 5, executor)
        .with_shutdown_summary_config(false, 4, 20, 10);

    // Add enough user messages to exceed the threshold.
    for i in 0..5 {
        agent.msg.messages.push(Message {
            role: Role::User,
            content: format!("user message {i}"),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });
    }

    agent.maybe_store_shutdown_summary().await;

    // LLM must not be called when feature is disabled.
    assert!(
        recorded.lock().unwrap().is_empty(),
        "LLM must not be called when shutdown_summary is disabled"
    );
}

#[tokio::test]
async fn shutdown_summary_no_memory_skips_llm() {
    let (mock, recorded) = MockProvider::default().with_recording();
    let provider = AnyProvider::Mock(mock);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    // No .with_memory() call — memory_state.persistence.memory is None.
    let mut agent = Agent::new(provider, channel, registry, None, 5, executor)
        .with_shutdown_summary_config(true, 4, 20, 10);

    for i in 0..5 {
        agent.msg.messages.push(Message {
            role: Role::User,
            content: format!("user message {i}"),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });
    }

    agent.maybe_store_shutdown_summary().await;

    assert!(
        recorded.lock().unwrap().is_empty(),
        "LLM must not be called when no memory backend is attached"
    );
}

#[tokio::test]
async fn shutdown_summary_too_few_user_messages_skips_llm() {
    use std::sync::Arc;

    let (mock, recorded) = MockProvider::default().with_recording();
    let provider = AnyProvider::Mock(mock.clone());
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let memory = SemanticMemory::new(
        ":memory:",
        "http://127.0.0.1:1",
        None,
        AnyProvider::Mock(MockProvider::default()),
        "test-model",
    )
    .await
    .unwrap();
    let cid = memory.sqlite().create_conversation().await.unwrap();

    // min_messages=4 but we will only add 2 user messages.
    let mut agent = Agent::new(provider, channel, registry, None, 5, executor)
        .with_memory(Arc::new(memory), cid, 100, 5, 1000)
        .with_shutdown_summary_config(true, 4, 20, 10);

    // System prompt is messages[0] — skip(1) counts from index 1.
    // Add 2 user messages: below the threshold of 4.
    agent.msg.messages.push(Message {
        role: Role::User,
        content: "first user message".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    });
    agent.msg.messages.push(Message {
        role: Role::Assistant,
        content: "assistant reply".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    });
    agent.msg.messages.push(Message {
        role: Role::User,
        content: "second user message".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    });

    agent.maybe_store_shutdown_summary().await;

    assert!(
        recorded.lock().unwrap().is_empty(),
        "LLM must not be called when user message count is below min_messages"
    );
}

#[tokio::test]
async fn shutdown_summary_only_counts_user_role_messages() {
    use std::sync::Arc;

    let (mock, recorded) = MockProvider::default().with_recording();
    let provider = AnyProvider::Mock(mock);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let memory = SemanticMemory::new(
        ":memory:",
        "http://127.0.0.1:1",
        None,
        AnyProvider::Mock(MockProvider::default()),
        "test-model",
    )
    .await
    .unwrap();
    let cid = memory.sqlite().create_conversation().await.unwrap();

    // min_messages=4: need at least 4 user messages.
    // We add 8 assistant messages but only 3 user messages — should still skip.
    let mut agent = Agent::new(provider, channel, registry, None, 5, executor)
        .with_memory(Arc::new(memory), cid, 100, 5, 1000)
        .with_shutdown_summary_config(true, 4, 20, 10);

    for _ in 0..8 {
        agent.msg.messages.push(Message {
            role: Role::Assistant,
            content: "assistant reply".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });
    }
    for i in 0..3 {
        agent.msg.messages.push(Message {
            role: Role::User,
            content: format!("user message {i}"),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });
    }

    agent.maybe_store_shutdown_summary().await;

    assert!(
        recorded.lock().unwrap().is_empty(),
        "assistant messages must not count toward min_messages threshold"
    );
}

#[tokio::test]
async fn with_shutdown_summary_config_builder_sets_fields() {
    let provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let agent = Agent::new(provider, channel, registry, None, 5, executor)
        .with_shutdown_summary_config(false, 7, 15, 10);

    assert!(!agent.services.memory.compaction.shutdown_summary);
    assert_eq!(
        agent
            .services
            .memory
            .compaction
            .shutdown_summary_min_messages,
        7
    );
    assert_eq!(
        agent
            .services
            .memory
            .compaction
            .shutdown_summary_max_messages,
        15
    );
    assert_eq!(
        agent
            .services
            .memory
            .compaction
            .shutdown_summary_timeout_secs,
        10
    );
}

#[tokio::test]
async fn shutdown_summary_default_config_values() {
    let provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let agent = Agent::new(provider, channel, registry, None, 5, executor);

    assert!(
        agent.services.memory.compaction.shutdown_summary,
        "shutdown_summary must be enabled by default"
    );
    assert_eq!(
        agent
            .services
            .memory
            .compaction
            .shutdown_summary_min_messages,
        4,
        "default min_messages must be 4"
    );
    assert_eq!(
        agent
            .services
            .memory
            .compaction
            .shutdown_summary_max_messages,
        20,
        "default max_messages must be 20"
    );
    assert_eq!(
        agent
            .services
            .memory
            .compaction
            .shutdown_summary_timeout_secs,
        30,
        "default timeout_secs must be 30"
    );
}

// --- Doom-loop integration tests ---

/// The real doom-loop detection lives in the agent's native tool loop. This test
/// verifies that when the `MockProvider` (with `tool_use=true`) returns identical tool
/// outputs `DOOM_LOOP_WINDOW` times in a row, the agent breaks the loop and sends
/// the expected stopping message instead of running forever.
///
/// Each iteration uses different tool input args to bypass the repeat-detection
/// mechanism (which operates on `args_hash`), ensuring only the doom-loop detector
/// (which operates on output content) is exercised.
#[tokio::test]
async fn doom_loop_agent_breaks_on_identical_native_tool_outputs() {
    use crate::agent::DOOM_LOOP_WINDOW;
    use zeph_llm::mock::MockProvider;
    use zeph_llm::provider::{ChatResponse, ToolUseRequest};

    // Each ChatResponse has a unique id and different input args (to avoid
    // repeat-detection which fires on identical (name, args_hash) pairs),
    // but the tool executor always returns Ok(None) → "(no output)" each time.
    // After DOOM_LOOP_WINDOW identical last-message contents, doom-loop fires.
    let tool_responses: Vec<ChatResponse> = (0..=DOOM_LOOP_WINDOW)
        .map(|i| {
            ChatResponse::tool_use(
                None,
                vec![ToolUseRequest {
                    id: format!("toolu_{i:06}").into(),
                    name: "stub_tool".to_owned().into(),
                    // Vary the input so args_hash differs each iteration → no repeat-detect
                    input: serde_json::json!({ "iteration": i }),
                }],
            )
        })
        .collect();

    let (mock, _counter) = MockProvider::default().with_tool_use(tool_responses);
    let provider = AnyProvider::Mock(mock);
    let channel = MockChannel::new(vec!["trigger doom loop".to_owned()]);
    let registry = create_test_registry();
    // Default MockToolExecutor::execute_tool_call returns Ok(None) → "(no output)"
    let executor = MockToolExecutor::no_tools();

    let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
    let result = agent.run().await;

    assert!(
        result.is_ok(),
        "agent must not return an error on doom loop"
    );

    let sent = agent.channel.sent_messages();
    assert!(
        sent.iter()
            .any(|m| m.contains("Stopping: detected repeated identical tool outputs.")),
        "agent must send the doom-loop stopping message; got: {sent:?}"
    );
}

// Tests for filter_stats metric propagation (issue #1939).
// The normal native tool path (single tool call) must increment filter_* metrics when the
// tool returns FilterStats.

#[tokio::test]
async fn filter_stats_metrics_increment_on_normal_native_tool_path() {
    use crate::metrics::MetricsSnapshot;
    use tokio::sync::watch;
    use zeph_llm::mock::MockProvider;
    use zeph_llm::provider::{ChatResponse, ToolUseRequest};
    use zeph_tools::executor::{FilterStats, ToolCall, ToolError, ToolExecutor, ToolOutput};

    struct FilteredToolExecutor;

    impl ToolExecutor for FilteredToolExecutor {
        fn execute(
            &self,
            _response: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        fn execute_tool_call(
            &self,
            _call: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(Some(ToolOutput {
                tool_name: "shell".into(),
                summary: "filtered output".to_owned(),
                blocks_executed: 1,
                filter_stats: Some(FilterStats {
                    raw_chars: 400,
                    filtered_chars: 200,
                    raw_lines: 20,
                    filtered_lines: 10,
                    confidence: None,
                    command: None,
                    kept_lines: vec![],
                }),
                diff: None,
                streamed: false,
                terminal_id: None,
                locations: None,
                raw_response: None,
                claim_source: None,
                ..Default::default()
            })))
        }

        fn tool_definitions(&self) -> Vec<zeph_tools::registry::ToolDef> {
            vec![crate::agent::agent_tests::test_tool_def("shell")]
        }

        zeph_tools::tool_executor_no_inner_defaults!();
    }

    let (mock, _counter) = MockProvider::default().with_tool_use(vec![
        ChatResponse::tool_use(
            None,
            vec![ToolUseRequest {
                id: "call-1".to_owned().into(),
                name: "shell".to_owned().into(),
                input: serde_json::json!({"cmd": "ls"}),
            }],
        ),
        ChatResponse::text("done".to_owned()),
    ]);
    let provider = AnyProvider::Mock(mock);
    let channel = MockChannel::new(vec!["run a tool".to_owned()]);
    let registry = create_test_registry();
    let executor = FilteredToolExecutor;
    let (tx, rx) = watch::channel(MetricsSnapshot::default());

    let mut agent = Agent::new(provider, channel, registry, None, 5, executor).with_metrics(tx);
    agent.run().await.expect("agent run must succeed");

    let snap: MetricsSnapshot = rx.borrow().clone();
    assert!(
        snap.filter_applications > 0,
        "filter_applications must be > 0"
    );
    assert!(snap.filter_raw_tokens > 0, "filter_raw_tokens must be > 0");
    assert!(
        snap.filter_saved_tokens > 0,
        "filter_saved_tokens must be > 0"
    );
    assert_eq!(snap.filter_total_commands, 1);
    assert_eq!(snap.filter_filtered_commands, 1);
}

// Helper: executor used by filter_stats_metrics_recorded_in_self_reflection_remaining_tools_loop.
// tool_a returns [error] (triggers self-reflection), tool_b returns FilterStats (success).
struct TwoToolExecutor {
    call_count: std::sync::Mutex<u32>,
}

impl zeph_tools::executor::ToolExecutor for TwoToolExecutor {
    fn execute(
        &self,
        _response: &str,
    ) -> impl std::future::Future<
        Output = Result<Option<zeph_tools::executor::ToolOutput>, zeph_tools::executor::ToolError>,
    > + Send {
        std::future::ready(Ok(None))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "execute_tool_call implements the trait-required async signature while completing synchronously"
    )]
    async fn execute_tool_call(
        &self,
        call: &zeph_tools::executor::ToolCall,
    ) -> Result<Option<zeph_tools::executor::ToolOutput>, zeph_tools::executor::ToolError> {
        let n = {
            let mut g = self.call_count.lock().unwrap();
            *g += 1;
            *g
        };
        if n == 1 || call.tool_id == "tool_a_id" {
            Ok(Some(zeph_tools::executor::ToolOutput {
                tool_name: "tool_a".into(),
                summary: "[error] command failed [exit code 1]".to_owned(),
                blocks_executed: 1,
                filter_stats: None,
                diff: None,
                streamed: false,
                terminal_id: None,
                locations: None,
                raw_response: None,
                claim_source: None,
                ..Default::default()
            }))
        } else {
            Ok(Some(zeph_tools::executor::ToolOutput {
                tool_name: "tool_b".into(),
                summary: "filtered output".to_owned(),
                blocks_executed: 1,
                filter_stats: Some(zeph_tools::executor::FilterStats {
                    raw_chars: 400,
                    filtered_chars: 200,
                    raw_lines: 20,
                    filtered_lines: 10,
                    confidence: None,
                    command: None,
                    kept_lines: vec![],
                }),
                diff: None,
                streamed: false,
                terminal_id: None,
                locations: None,
                raw_response: None,
                claim_source: None,
                ..Default::default()
            }))
        }
    }

    fn tool_definitions(&self) -> Vec<zeph_tools::registry::ToolDef> {
        ["tool_a", "tool_b"]
            .into_iter()
            .map(crate::agent::agent_tests::test_tool_def)
            .collect()
    }

    zeph_tools::tool_executor_no_inner_defaults!();
}

// Self-reflection remaining-tools path: when the first of two parallel tool calls returns
// [error] and self-reflection fires (Ok(true)), the second call's FilterStats must still
// be recorded in filter_* metrics (regression for #1939).
//
// Setup: two concurrent tool calls via native path (ToolUse response).
// tool_a returns [error], triggering self-reflection which calls chat() → Text.
// tool_b returns success with FilterStats. The remaining-tools loop processes tool_b.
#[tokio::test]
async fn filter_stats_metrics_recorded_in_self_reflection_remaining_tools_loop() {
    use crate::config::LearningConfig;
    use crate::metrics::MetricsSnapshot;
    use tokio::sync::watch;
    use zeph_llm::mock::MockProvider;
    use zeph_llm::provider::{ChatResponse, ToolUseRequest};

    // Provider: one ToolUse response (two parallel tools), then Text for self-reflection.
    // When chat_with_tools queue is exhausted, fallback to chat() which returns "ok".
    let (mock, _counter) = MockProvider::with_responses(vec!["reflection ok".to_owned()])
        .with_tool_use(vec![ChatResponse::tool_use(
            None,
            vec![
                ToolUseRequest {
                    id: "tool_a_id".to_owned().into(),
                    name: "tool_a".to_owned().into(),
                    input: serde_json::json!({}),
                },
                ToolUseRequest {
                    id: "tool_b_id".to_owned().into(),
                    name: "tool_b".to_owned().into(),
                    input: serde_json::json!({}),
                },
            ],
        )]);

    let provider = AnyProvider::Mock(mock);
    let channel = MockChannel::new(vec!["run tools".to_owned()]);
    let registry = create_test_registry();
    let executor = TwoToolExecutor {
        call_count: std::sync::Mutex::new(0),
    };
    let (tx, rx) = watch::channel(MetricsSnapshot::default());

    let mut agent = Agent::new(provider, channel, registry, None, 5, executor)
        .with_metrics(tx)
        .with_learning(LearningConfig {
            enabled: true,
            ..LearningConfig::default()
        });
    // Activate the "test-skill" created by create_test_registry() so self-reflection fires.
    agent
        .services
        .skill
        .active_skill_names
        .push(crate::agent::state::skill_name("test-skill"));
    agent.run().await.expect("agent run must succeed");

    let snap: MetricsSnapshot = rx.borrow().clone();
    assert!(
        snap.filter_applications > 0,
        "filter_applications must be > 0 after remaining-tools loop processes tool_b"
    );
    assert!(
        snap.filter_raw_tokens > 0,
        "filter_raw_tokens must be > 0 after remaining-tools loop processes tool_b"
    );
    assert!(
        snap.filter_saved_tokens > 0,
        "filter_saved_tokens must be > 0 after remaining-tools loop processes tool_b"
    );
}

// Regression test for issue #1910: corrections must be stored in user_corrections even when
// LearningConfig::enabled = false (skill auto-improvement is disabled).
#[tokio::test]
async fn correction_stored_when_learning_disabled() {
    use crate::config::LearningConfig;
    use std::sync::Arc;
    use zeph_llm::any::AnyProvider;
    use zeph_llm::mock::MockProvider;
    use zeph_memory::semantic::SemanticMemory;

    let mock = MockProvider::default();
    let provider = AnyProvider::Mock(mock);
    let memory: SemanticMemory = SemanticMemory::new(
        ":memory:",
        "http://127.0.0.1:1",
        None,
        provider,
        "test-model",
    )
    .await
    .expect("in-memory SQLite must init");
    let memory = Arc::new(memory);

    let agent_provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let conv_id = memory.sqlite().create_conversation().await.unwrap();

    let mut agent = Agent::new(agent_provider, channel, registry, None, 5, executor)
        .with_learning(LearningConfig {
            enabled: false,
            correction_detection: true,
            ..LearningConfig::default()
        })
        .with_memory(Arc::clone(&memory), conv_id, 20, 5, 10);

    // "no that's wrong" triggers ExplicitRejection (confidence 0.85 > default threshold 0.6)
    agent
        .detect_and_record_corrections("no that's wrong", Some(conv_id))
        .await;

    let rows = memory.sqlite().load_recent_corrections(10).await.unwrap();
    assert_eq!(
        rows.len(),
        1,
        "correction must be stored even when learning is disabled"
    );
    assert_eq!(rows[0].correction_kind, "explicit_rejection");
    assert_eq!(rows[0].correction_text, "no that's wrong");
}

#[test]
fn test_scheduled_task_injection_format() {
    let prompt = "bash -c 'echo hello'";
    let text = format!("{}{prompt}", crate::agent::SCHEDULED_TASK_PREFIX);
    assert!(text.starts_with(crate::agent::SCHEDULED_TASK_PREFIX));
    assert!(text.contains(prompt));
}

#[test]
fn with_compaction_provider_builder_sets_field() {
    let provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let agent =
        Agent::new(provider, channel, registry, None, 5, executor).with_compaction_provider("fast");

    assert_eq!(
        agent.services.memory.compaction.compaction_provider_name, "fast",
        "with_compaction_provider must store the provider name"
    );
}

#[test]
fn with_compaction_provider_empty_string_stores_empty() {
    let provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let agent =
        Agent::new(provider, channel, registry, None, 5, executor).with_compaction_provider("");

    assert_eq!(
        agent.services.memory.compaction.compaction_provider_name, "",
        "empty compaction_provider_name must be stored as-is (triggers primary fallback)"
    );
}

#[test]
fn compaction_provider_name_default_is_empty() {
    let provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let agent = Agent::new(provider, channel, registry, None, 5, executor);

    assert_eq!(
        agent.services.memory.compaction.compaction_provider_name, "",
        "compaction_provider_name must default to empty string"
    );
}

#[test]
fn with_shutdown_summary_provider_builder_sets_field() {
    let provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let agent = Agent::new(provider, channel, registry, None, 5, executor)
        .with_shutdown_summary_provider("quality");

    assert_eq!(
        agent.services.memory.compaction.shutdown_summary_provider, "quality",
        "with_shutdown_summary_provider must store the provider name"
    );
}

#[test]
fn shutdown_summary_provider_default_is_empty() {
    let provider = mock_provider(vec![]);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    let agent = Agent::new(provider, channel, registry, None, 5, executor);

    assert_eq!(
        agent.services.memory.compaction.shutdown_summary_provider, "",
        "shutdown_summary_provider must default to empty string"
    );
}

#[test]
fn providers_compaction_falls_back_to_primary_when_name_empty() {
    use zeph_llm::LlmProvider as _;
    use zeph_llm::mock::MockProvider;

    let mut mock = MockProvider::default();
    mock.name_override = Some("primary-mock".into());
    let primary = AnyProvider::Mock(mock);
    let channel = MockChannel::new(vec![]);
    let registry = create_test_registry();
    let executor = MockToolExecutor::no_tools();

    // No with_compaction_provider call → name stays empty → falls back to primary.
    let agent = Agent::new(primary, channel, registry, None, 5, executor);
    let handles = agent.providers();

    assert_eq!(
        handles.compaction.name(),
        "primary-mock",
        "compaction must fall back to primary when compaction_provider_name is empty"
    );
}

/// Regression test for #7288: the structured summary attempt, its plain-text fallback and the
/// session digest each reach the daily spend and the usage ledger.
#[tokio::test]
async fn shutdown_summary_and_session_digest_calls_are_billed() {
    use std::sync::Arc;
    use zeph_llm::provider::{ResponseUsage, TokenUsage};

    const INPUT: u64 = 1000;

    // Plain text for every request: the structured attempt cannot parse it and falls back.
    let mut mock = MockProvider::default()
        .with_model_identifier("gpt-4o")
        .with_published_usage(ResponseUsage {
            input: INPUT,
            ..ResponseUsage::default()
        });
    mock.default_response = "not json".into();

    let memory = SemanticMemory::new(
        ":memory:",
        "http://127.0.0.1:1",
        None,
        AnyProvider::Mock(MockProvider::default()),
        "test-model",
    )
    .await
    .unwrap();
    let cid = memory.sqlite().create_conversation().await.unwrap();
    let memory = Arc::new(memory);

    let mut agent = Agent::new(
        AnyProvider::Mock(mock),
        MockChannel::new(vec![]),
        create_test_registry(),
        None,
        5,
        MockToolExecutor::no_tools(),
    )
    .with_memory(Arc::clone(&memory), cid, 100, 5, 1000)
    .with_shutdown_summary_config(true, 1, 20, 10)
    .with_cost_tracker(crate::cost::CostTracker::new(
        crate::cost::DailyBudget::Limited(zeph_common::money::Cents::new(1000.0)),
    ));
    agent.services.memory.compaction.digest_config.enabled = true;
    agent.msg.messages.push(Message {
        role: Role::User,
        content: "remember the deployment plan".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    });

    agent.shutdown().await;

    let rows: Vec<(String, i64)> = zeph_db::query_as(zeph_db::sql!(
        "SELECT source, input_tokens FROM usage_records"
    ))
    .fetch_all(memory.sqlite().pool())
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![("shutdown_summary".to_owned(), 1000); 4],
        "structured attempt and its resend, plain fallback and session digest"
    );
    let tracker = agent.runtime.metrics.cost_tracker.as_ref().unwrap();
    let expected = tracker.price_of(
        "gpt-4o",
        TokenUsage {
            input: 4 * INPUT,
            ..TokenUsage::default()
        },
        zeph_config::ServiceSpeed::Standard,
    );
    let spend = tracker.current_spend().as_f64();
    assert!(expected.as_f64() > 0.0);
    assert!(
        (spend - expected.as_f64()).abs() < 1e-9,
        "{spend} vs {expected}"
    );
}

/// #7415: a deleted conversation is neither summarized nor digested.
#[tokio::test]
async fn shutdown_session_skip_makes_no_llm_call() {
    let (mock, recorded) = MockProvider::default().with_recording();
    let memory = SemanticMemory::new(
        ":memory:",
        "http://127.0.0.1:1",
        None,
        AnyProvider::Mock(MockProvider::default()),
        "test-model",
    )
    .await
    .unwrap();
    let cid = memory.sqlite().create_conversation().await.unwrap();
    let mut agent = Agent::new(
        AnyProvider::Mock(mock),
        MockChannel::new(vec![]),
        create_test_registry(),
        None,
        5,
        MockToolExecutor::no_tools(),
    )
    .with_memory(std::sync::Arc::new(memory), cid, 100, 5, 1000)
    .with_shutdown_summary_config(true, 4, 20, 10);
    agent.services.memory.compaction.digest_config.enabled = true;
    for i in 0..5 {
        agent.msg.messages.push(Message {
            role: Role::User,
            content: format!("user message {i}"),
            parts: vec![],
            metadata: MessageMetadata::default(),
        });
    }

    agent.shutdown_session(ShutdownLlmWork::Skip).await;
    assert_eq!(recorded.lock().unwrap().len(), 0);

    agent.shutdown_session(ShutdownLlmWork::Run).await;
    assert_ne!(
        recorded.lock().unwrap().len(),
        0,
        "the setup reaches the LLM"
    );
}

/// #7415: `run` starts its end-of-session work before the shutdown, so it needs the token.
#[tokio::test]
async fn a_discarded_run_leaves_out_autodream() {
    let mut agent = Agent::new(
        mock_provider(vec![]),
        MockChannel::new(vec![]),
        create_test_registry(),
        None,
        5,
        MockToolExecutor::no_tools(),
    );
    agent.services.memory.subsystems.autodream_config.enabled = true;
    let discard = tokio_util::sync::CancellationToken::new();
    discard.cancel();
    let sessions = |agent: &Agent<MockChannel>| {
        agent
            .services
            .memory
            .subsystems
            .autodream
            .sessions_since_consolidation
    };

    Box::pin(agent.run_with_discard(&discard)).await.unwrap();
    assert_eq!(sessions(&agent), 0);

    Box::pin(agent.run()).await.unwrap();
    assert_eq!(sessions(&agent), 1);
}

/// #7405: an entry queued by a caller that cannot await, such as a drop guard, reaches the file
/// at shutdown.
#[tokio::test]
async fn shutdown_writes_queued_audit_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit.jsonl");
    let config = zeph_tools::AuditConfig {
        enabled: true,
        destination: zeph_tools::AuditDestination::File(path.clone()),
        ..Default::default()
    };
    let logger = std::sync::Arc::new(
        zeph_tools::AuditLogger::from_config(&config, false)
            .await
            .unwrap(),
    );
    let mut agent = Agent::new(
        mock_provider(vec![]),
        MockChannel::new(vec![]),
        create_test_registry(),
        None,
        5,
        MockToolExecutor::no_tools(),
    )
    .with_audit_logger(std::sync::Arc::clone(&logger));
    logger.record(&zeph_tools::AuditEntry::new(
        zeph_tools::ToolName::new("bash"),
        zeph_tools::AuditResult::Cancelled,
        zeph_tools::CallAttribution::default(),
    ));

    Box::pin(agent.shutdown()).await;

    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.contains("bash"), "{content}");
}
