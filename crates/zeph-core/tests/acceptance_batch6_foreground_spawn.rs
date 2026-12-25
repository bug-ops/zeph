// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7446: a completed foreground `/agent spawn` replies with the whole
//! scrubbed result, once.
#![recursion_limit = "256"]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod billing_common;
#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod capture_common;

use billing_common::{FakeClaude, reply};
use capture_common::{Capture, NoTools};
use serde_json::json;
use zeph_core::Agent;
use zeph_core::config::{OrchestrationConfig, SubAgentConfig};
use zeph_skills::registry::SkillRegistry;
use zeph_subagent::{SubAgentDef, SubAgentManager};

#[tokio::test]
async fn foreground_spawn_replies_with_the_full_scrubbed_result_once() {
    let secret = "sk-ant-REDACTED";
    let answer = format!(
        "HEAD-MARKER {} TAIL-MARKER key {secret}",
        "word ".repeat(80)
    );
    let server = FakeClaude::start(vec![reply(
        &json!([{"type": "text", "text": answer}]),
        "end_turn",
    )]);
    let (channel, output) = Capture::new(&["/agent spawn helper do the task"]);
    let registry = SkillRegistry::load(&[] as &[std::path::PathBuf]);
    let mut manager = SubAgentManager::new(2);
    manager
        .definitions_mut()
        .push(SubAgentDef::parse("---\nname: helper\ndescription: helps\n---\nAnswer.\n").unwrap());
    let mut agent = Agent::new(server.provider(), channel, registry, None, 5, NoTools)
        .with_orchestration(
            OrchestrationConfig::default(),
            SubAgentConfig {
                enabled: true,
                ..SubAgentConfig::default()
            },
            manager,
        );

    Box::pin(agent.run()).await.unwrap();
    agent.shutdown().await;
    let output = output.lock().unwrap().join("\n");

    assert_eq!(output.matches("TAIL-MARKER").count(), 1, "{output}");
    assert_eq!(output.matches("HEAD-MARKER").count(), 1, "{output}");
    assert!(!output.contains(secret), "{output}");
}
