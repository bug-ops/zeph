// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Regression tests for #7292 and #7297: LLM calls made outside the main turn reach the daily
//! spend and `usage_records` exactly once.

use std::sync::Arc;

use zeph_common::money::Cents;
use zeph_llm::any::AnyProvider;
use zeph_llm::mock::MockProvider;
use zeph_llm::provider::{LlmProvider as _, Message, ResponseUsage, Role};
use zeph_memory::semantic::SemanticMemory;

use crate::agent::Agent;
use crate::agent::agent_tests::*;
use crate::cost::{CostTracker, DailyBudget};

fn priced_mock() -> MockProvider {
    MockProvider::default()
        .with_model_identifier("gpt-4o")
        .with_response_usage(ResponseUsage {
            input: 100,
            output: 20,
            ..ResponseUsage::default()
        })
}

async fn billed_agent(provider: AnyProvider) -> (Agent<MockChannel>, Arc<SemanticMemory>) {
    let memory = Arc::new(
        SemanticMemory::new(
            ":memory:",
            "http://127.0.0.1:1",
            None,
            AnyProvider::Mock(MockProvider::default()),
            "test-model",
        )
        .await
        .unwrap(),
    );
    let cid = memory.sqlite().create_conversation().await.unwrap();
    let agent = Agent::new(
        provider,
        MockChannel::new(vec![]),
        create_test_registry(),
        None,
        5,
        MockToolExecutor::no_tools(),
    )
    .with_memory(Arc::clone(&memory), cid, 100, 5, 1000)
    .with_cost_tracker(CostTracker::new(DailyBudget::Limited(Cents::new(1000.0))));
    (agent, memory)
}

async fn ledger_sources(memory: &SemanticMemory) -> Vec<String> {
    zeph_db::query_scalar(zeph_db::sql!(
        "SELECT source FROM usage_records ORDER BY source"
    ))
    .fetch_all(memory.sqlite().pool())
    .await
    .unwrap()
}

#[cfg(feature = "scheduler")]
#[tokio::test]
async fn inline_subtask_loop_bills_every_request() {
    use zeph_llm::provider::{ChatResponse, ToolUseRequest};

    let (mock, _) = priced_mock().with_tool_use(vec![
        ChatResponse::tool_use(
            None,
            vec![ToolUseRequest {
                id: "call-1".to_owned().into(),
                name: "test_tool".into(),
                input: serde_json::json!({}),
            }],
        ),
        ChatResponse::text("done"),
    ]);
    let (mut agent, memory) = billed_agent(AnyProvider::Mock(mock)).await;

    agent
        .run_inline_tool_loop("run a tool", 5, None)
        .await
        .unwrap();

    assert_eq!(ledger_sources(&memory).await, vec!["orchestration"; 2]);
}

#[tokio::test]
async fn background_provider_calls_are_billed_once_when_the_queue_is_drained() {
    let (mut agent, memory) = billed_agent(AnyProvider::Mock(priced_mock())).await;
    let provider = agent.resolve_background_provider("");

    provider
        .chat(&[Message::from_legacy(Role::User, "q")])
        .await
        .unwrap();
    agent
        .record_provider_call(
            &provider,
            zeph_memory::UsageSource::Conversation,
            std::time::Instant::now(),
        )
        .await;
    agent.drain_call_usage().await;
    agent.drain_call_usage().await;

    assert_eq!(ledger_sources(&memory).await, ["background"]);
}

/// Ledger rows as `(source, provider_name, has a conversation id)`.
async fn ledger_rows(memory: &SemanticMemory) -> Vec<(String, String, bool)> {
    let rows: Vec<(String, String, Option<i64>)> = zeph_db::query_as(zeph_db::sql!(
        "SELECT source, provider_name, conversation_id FROM usage_records \
         ORDER BY source, provider_name"
    ))
    .fetch_all(memory.sqlite().pool())
    .await
    .unwrap();
    rows.into_iter()
        .map(|(source, provider, conversation)| (source, provider, conversation.is_some()))
        .collect()
}

async fn call_once(provider: &AnyProvider) {
    provider
        .chat(&[Message::from_legacy(Role::User, "q")])
        .await
        .unwrap();
}

#[tokio::test]
async fn shared_queue_calls_are_billed_without_a_conversation() {
    let (agent, memory) = billed_agent(AnyProvider::Mock(priced_mock())).await;
    let shared_queue = crate::UsageQueue::default();
    let session_queue = crate::UsageQueue::default();
    let shared = shared_queue.meter(
        AnyProvider::Mock(priced_mock()),
        zeph_memory::UsageSource::Background,
    );
    let session = session_queue.meter(
        AnyProvider::Mock(priced_mock()),
        zeph_memory::UsageSource::Compaction,
    );
    let mut agent = agent
        .with_usage_queue(shared_queue)
        .with_session_usage_queue(session_queue);

    call_once(&shared).await;
    call_once(&session).await;
    agent.drain_call_usage().await;

    assert_eq!(
        ledger_rows(&memory).await,
        [
            ("background".to_owned(), "mock".to_owned(), false),
            ("compaction".to_owned(), "mock".to_owned(), true),
        ]
    );
}

#[cfg(feature = "scheduler")]
#[tokio::test]
async fn whole_plan_verify_call_is_billed() {
    let (mut agent, memory) = billed_agent(AnyProvider::Mock(priced_mock())).await;
    let mut verify = priced_mock();
    verify.default_response = r#"{"complete": true, "gaps": [], "confidence": 0.9}"#.to_owned();
    agent.services.orchestration.verify_provider = Some(AnyProvider::Mock(verify));
    let config = crate::config::OrchestrationConfig {
        enabled: true,
        verify_completeness: true,
        ..crate::config::OrchestrationConfig::default()
    };
    agent.services.orchestration.orchestration_config = config.clone();
    let mut node = zeph_orchestration::TaskNode::new(0, "task-0", "produce output");
    node.status = zeph_orchestration::TaskStatus::Completed;
    node.result = Some(zeph_orchestration::TaskResult {
        output: "task output".to_owned(),
        artifacts: vec![],
        duration_ms: 1,
        agent_id: None,
        agent_def: None,
    });
    let mut graph = zeph_orchestration::TaskGraph::new("goal");
    graph.tasks = vec![node];
    let mut scheduler = zeph_orchestration::DagScheduler::resume_from(
        graph,
        &config,
        Box::new(zeph_orchestration::RuleBasedRouter),
        vec![],
        None,
    )
    .unwrap();

    agent
        .run_whole_plan_verify(&mut scheduler, zeph_orchestration::GraphStatus::Completed)
        .await;
    agent.drain_call_usage().await;

    assert_eq!(ledger_sources(&memory).await, ["orchestration"]);
}

#[tokio::test]
async fn goal_supervisor_call_is_billed() {
    let mut mock = priced_mock();
    mock.default_response =
        r#"{"achieved": true, "reasoning": "done", "confidence": 0.9, "suggestions": []}"#
            .to_owned();
    let (mut agent, memory) = billed_agent(AnyProvider::Mock(mock)).await;

    agent
        .supervisor_spec()
        .resolve()
        .verify("goal", "summary", &[])
        .await
        .unwrap();
    agent.drain_call_usage().await;

    assert_eq!(ledger_sources(&memory).await, ["background"]);
}

/// Run a one-task graph whose task has just completed through the scheduler loop.
#[cfg(feature = "scheduler")]
async fn run_completed_task(
    agent: &mut Agent<MockChannel>,
    config: crate::config::OrchestrationConfig,
    predicate: Option<zeph_orchestration::VerifyPredicate>,
) {
    let mut graph = zeph_orchestration::TaskGraph::new("goal");
    let mut node = zeph_orchestration::TaskNode::new(0, "task-0", "produce output");
    node.status = zeph_orchestration::TaskStatus::Running;
    node.assigned_agent = Some("handle-1".to_owned());
    node.verify_predicate = predicate;
    graph.tasks.push(node);
    graph.status = zeph_orchestration::GraphStatus::Running;
    let mut scheduler = zeph_orchestration::DagScheduler::resume_from(
        graph,
        &config,
        Box::new(zeph_orchestration::RuleBasedRouter),
        vec![],
        None,
    )
    .unwrap();
    scheduler
        .event_sender()
        .try_send(zeph_orchestration::TaskEvent {
            task_id: zeph_orchestration::TaskId(0),
            agent_handle_id: "handle-1".to_owned(),
            outcome: zeph_orchestration::TaskOutcome::Completed {
                output: "task output".into(),
                artifacts: vec![],
                tool_trace: None,
            },
        })
        .unwrap();
    agent.services.orchestration.orchestration_config = config;

    agent
        .run_scheduler_loop(
            &mut scheduler,
            1,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    agent.drain_call_usage().await;
}

#[cfg(feature = "scheduler")]
#[tokio::test]
async fn per_task_verify_call_is_billed() {
    let (mut agent, memory) = billed_agent(mock_provider(vec![])).await;
    let mut verify = priced_mock();
    verify.default_response = r#"{"complete": true, "gaps": [], "confidence": 0.9}"#.to_owned();
    agent.services.orchestration.verify_provider = Some(AnyProvider::Mock(verify));
    let config = crate::config::OrchestrationConfig {
        enabled: true,
        verify_completeness: true,
        ..crate::config::OrchestrationConfig::default()
    };

    run_completed_task(&mut agent, config, None).await;

    assert_eq!(ledger_sources(&memory).await, ["orchestration"]);
}

#[cfg(feature = "scheduler")]
#[tokio::test]
async fn predicate_evaluation_call_is_billed() {
    let (mut agent, memory) = billed_agent(mock_provider(vec![])).await;
    let mut judge = priced_mock();
    judge.default_response =
        r#"{"passed": true, "confidence": 0.9, "reason": "criterion met"}"#.to_owned();
    agent.services.orchestration.predicate_provider = Some(AnyProvider::Mock(judge));
    let config = crate::config::OrchestrationConfig {
        enabled: true,
        verify_completeness: false,
        verify_predicate_enabled: true,
        ..crate::config::OrchestrationConfig::default()
    };
    let predicate = zeph_orchestration::VerifyPredicate::Natural("output exists".to_owned());

    run_completed_task(&mut agent, config, Some(predicate)).await;

    assert_eq!(ledger_sources(&memory).await, ["orchestration"]);
}

/// Members that miss quorum, fail to parse or time out were still billed by their provider.
#[cfg(feature = "scheduler")]
#[tokio::test]
async fn ensemble_without_quorum_bills_every_member_request() {
    let (mut agent, memory) = billed_agent(mock_provider(vec![
        r#"{"complete": true, "gaps": [], "confidence": 0.9}"#.into(),
    ]))
    .await;
    let member = |name: &str, responses: &[&str], delays_ms: Vec<u64>| {
        let mock =
            MockProvider::with_responses(responses.iter().map(|r| (*r).to_owned()).collect())
                .with_model_identifier("gpt-4o")
                .with_published_usage(ResponseUsage {
                    input: 100,
                    output: 20,
                    ..ResponseUsage::default()
                })
                .with_per_call_delays(delays_ms);
        (name.to_owned(), AnyProvider::Mock(mock))
    };
    let valid = r#"{"complete": true, "gaps": [], "confidence": 0.9}"#;
    agent.services.orchestration.ensemble_members = vec![
        member("m1", &[valid], vec![0]),
        member("m2", &["nope", "nope"], vec![0, 0]),
        member("m3", &["nope", valid], vec![0, 60_000]),
    ];
    let config = crate::config::OrchestrationConfig {
        enabled: true,
        verify_completeness: true,
        ensemble: zeph_config::EnsembleConfig {
            enabled: true,
            verify: true,
            members: vec!["m1".into(), "m2".into(), "m3".into()],
            member_timeout_secs: 1,
            ..zeph_config::EnsembleConfig::default()
        },
        ..crate::config::OrchestrationConfig::default()
    };

    run_completed_task(&mut agent, config, None).await;

    let billed: Vec<String> = ledger_rows(&memory)
        .await
        .into_iter()
        .filter(|(source, ..)| source == "ensemble_member")
        .map(|(_, provider, _)| provider)
        .collect();
    assert_eq!(billed, ["m1", "m2", "m2", "m3"]);
}
