// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance test for #7366: `/status` includes the calls still waiting in the usage queue.
#![recursion_limit = "256"]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod billing_common;
#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod capture_common;

use billing_common::{FakeClaude, MODEL, tracker};
use capture_common::{Capture, NoTools};
use zeph_core::cost::DailyLedger;
use zeph_core::metrics::MetricsSnapshot;
use zeph_core::{Agent, UsageQueue};
use zeph_llm::CallUsage;
use zeph_llm::provider::ResponseUsage;
use zeph_memory::UsageSource;
use zeph_skills::registry::SkillRegistry;

#[tokio::test]
async fn status_includes_queued_background_spend() {
    let server = FakeClaude::start(vec![serde_json::json!({})]);
    let queue = UsageQueue::default();
    queue.sink(UsageSource::Background)(CallUsage {
        provider_name: "p".to_owned(),
        provider_kind: "cloud",
        model: MODEL.to_owned(),
        usage: ResponseUsage {
            input: 30,
            ..ResponseUsage::default()
        },
        latency_ms: 1,
        ttft_ms: None,
    });
    let (channel, output) = Capture::new(&["/status"]);
    let registry = SkillRegistry::load(&[] as &[std::path::PathBuf]);
    let mut agent = Agent::new(server.provider(), channel, registry, None, 5, NoTools)
        .with_metrics(tokio::sync::watch::channel(MetricsSnapshot::default()).0)
        .with_cost_tracker(tracker(&DailyLedger::new()))
        .with_session_usage_queue(queue);

    agent.run().await.unwrap();

    let sent = output.lock().unwrap().join("\n");
    assert!(sent.contains("$0.0300"), "queued spend missing: {sent}");
}
