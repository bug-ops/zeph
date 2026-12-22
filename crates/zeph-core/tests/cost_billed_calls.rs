// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7283 and #7288: every billed request reaches the daily spend.
#![recursion_limit = "256"]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

mod billing_common;

use billing_common::{FakeClaude, Script, cents, reply, tracker};
use serde_json::json;
use zeph_core::Agent;
use zeph_core::cost::DailyLedger;
use zeph_skills::registry::SkillRegistry;
use zeph_tools::executor::{ToolError, ToolExecutor, ToolOutput};

struct NoTools;
impl ToolExecutor for NoTools {
    fn execute(
        &self,
        _response: &str,
    ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Ok(None))
    }
    fn set_skill_env(&self, _env: Option<std::collections::HashMap<String, String>>) {}
    zeph_tools::tool_executor_no_inner_defaults!();
}

#[tokio::test]
async fn record_call_refused_reply_is_billed() {
    let server = FakeClaude::start(vec![reply(&json!([]), "refusal")]);
    let ledger = DailyLedger::new();
    let costs = tracker(&ledger);
    let registry = SkillRegistry::load(&[] as &[std::path::PathBuf]);
    let mut agent = Agent::new(
        server.provider(),
        Script::new(&["hello"]),
        registry,
        None,
        5,
        NoTools,
    )
    .with_cost_tracker(tracker(&ledger));

    let _ = agent.run().await;

    let requests = server.requests().len();
    assert!(requests >= 1);
    assert_eq!(costs.current_spend(), cents(requests));
}

#[tokio::test]
async fn record_call_manual_compaction_is_billed() {
    let server = FakeClaude::start(vec![reply(
        &json!([{"type": "text", "text": "summary"}]),
        "end_turn",
    )]);
    let ledger = DailyLedger::new();
    let costs = tracker(&ledger);
    let registry = SkillRegistry::load(&[] as &[std::path::PathBuf]);
    let mut agent = Agent::new(
        server.provider(),
        Script::new(&["one", "two", "three", "/compact"]),
        registry,
        None,
        5,
        NoTools,
    )
    .with_context_budget(200_000, 0.2, 0.9, 1, 0)
    .with_cost_tracker(tracker(&ledger));

    agent.run().await.unwrap();
    agent.shutdown().await;

    let requests = server.requests().len();
    assert!(requests > 3, "/compact must call the model: {requests}");
    assert_eq!(costs.current_spend(), cents(requests));
}
