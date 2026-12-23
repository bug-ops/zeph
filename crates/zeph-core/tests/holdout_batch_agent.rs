// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout acceptance test for #7326.
#![recursion_limit = "256"]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

mod capture_common;

use capture_common::{Capture, FakeApi, NoTools};
use serde_json::json;
use zeph_core::Agent;
use zeph_llm::any::AnyProvider;
use zeph_llm::claude::ClaudeProvider;
use zeph_skills::registry::SkillRegistry;

const MODEL: &str = "claude-sonnet-5-6";

fn registry() -> SkillRegistry {
    SkillRegistry::load(&[] as &[std::path::PathBuf])
}

#[tokio::test]
async fn model_switch_without_a_provider_pool_reports_failure() {
    let server = FakeApi::start(json!({
        "id": "msg_test", "type": "message", "role": "assistant", "model": MODEL,
        "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
        "stop_sequence": null, "usage": {"input_tokens": 10, "output_tokens": 5}
    }));
    let provider = AnyProvider::Claude(
        ClaudeProvider::new("k".to_owned(), MODEL.to_owned(), 256)
            .with_base_url(server.uri.clone()),
    );
    let (channel, output) = Capture::new(&["/model claude-opus-4-6", "hello"]);
    let mut agent = Agent::new(provider, channel, registry(), None, 5, NoTools);

    agent.run().await.unwrap();

    let sent = output.lock().unwrap().join("\n");
    assert!(!sent.contains("Switched to model"), "{sent}");
    assert!(sent.contains("/provider"), "{sent}");
    assert_eq!(server.requests().last().unwrap()["model"], MODEL);
}
