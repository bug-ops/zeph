// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7264: a `Failed` tool output is sent to the model as an error result.
#![recursion_limit = "256"]

mod billing_common;

use billing_common::{FakeClaude, Script, cents, reply, tracker};
use serde_json::{Value, json};
use zeph_core::Agent;
use zeph_core::cost::DailyLedger;
use zeph_skills::registry::SkillRegistry;
use zeph_tools::ToolCall;
use zeph_tools::executor::{ToolError, ToolExecutor, ToolOutput, ToolStatus};
use zeph_tools::registry::{InvocationHint, ToolDef};

struct FailingTool;
impl ToolExecutor for FailingTool {
    fn execute(
        &self,
        _response: &str,
    ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Ok(None))
    }
    fn tool_definitions(&self) -> Vec<ToolDef> {
        vec![ToolDef {
            id: "probe".into(),
            description: "probe".into(),
            schema: schemars::json_schema!({"type": "object"}),
            invocation: InvocationHint::ToolCall,
            output_schema: None,
            server_id: None,
        }]
    }
    fn execute_tool_call(
        &self,
        call: &ToolCall,
    ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        let output = ToolOutput {
            tool_name: call.tool_id.clone(),
            summary: "remote tool reported an error".into(),
            blocks_executed: 1,
            status: ToolStatus::Failed,
            ..Default::default()
        };
        std::future::ready(Ok(Some(output)))
    }
    fn set_skill_env(&self, _env: Option<std::collections::HashMap<String, String>>) {}
    zeph_tools::tool_executor_no_inner_defaults!();
}

#[tokio::test]
async fn tool_loop_failed_output_is_sent_as_error_result() {
    let server = FakeClaude::start(vec![
        reply(
            &json!([{"type": "tool_use", "id": "toolu_1", "name": "probe", "input": {}}]),
            "tool_use",
        ),
        reply(&json!([{"type": "text", "text": "done"}]), "end_turn"),
    ]);
    let ledger = DailyLedger::new();
    let costs = tracker(&ledger);
    let registry = SkillRegistry::load(&[] as &[std::path::PathBuf]);
    let mut agent = Agent::new(
        server.provider(),
        Script::new(&["probe it"]),
        registry,
        None,
        5,
        FailingTool,
    )
    .with_cost_tracker(tracker(&ledger));

    agent.run().await.unwrap();

    assert_eq!(costs.current_spend(), cents(2));
    let body = server.requests().swap_remove(1);
    let result = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .find(|b| b["type"] == "tool_result")
        .expect("tool_result block");
    assert_eq!(result["is_error"], Value::Bool(true), "{result}");
}
