// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout acceptance test for #7325 (daily limit during plan orchestration). Every billed request
//! costs exactly one cent.
#![recursion_limit = "256"]
// `/plan` is wired only with the `scheduler` feature (part of the CI feature set).
#![cfg(feature = "scheduler")]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod billing_common;
#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod capture_common;

use std::future::Future;
use std::pin::Pin;

use billing_common::{FakeClaude, MODEL, reply};
use capture_common::{Capture, NoTools};
use serde_json::{Value, json};
use zeph_common::money::{Cents, CentsPer1k};
use zeph_core::Agent;
use zeph_core::config::{OrchestrationConfig, SubAgentConfig};
use zeph_core::cost::{CostTracker, DailyBudget, DailyLedger, ModelPricing};
use zeph_skills::registry::SkillRegistry;
use zeph_subagent::SubAgentManager;

fn text_reply(text: &str) -> Value {
    reply(&json!([{"type": "text", "text": text}]), "end_turn")
}

/// A planner answer with two sequential tasks, then one answer per later call.
fn replies() -> Vec<Value> {
    let plan = json!({"tasks": [
        {"task_id": "first", "title": "first", "description": "TASK-ONE"},
        {"task_id": "second", "title": "second", "description": "TASK-TWO",
         "depends_on": ["first"]},
    ]});
    vec![text_reply(&plan.to_string()), text_reply("done")]
}

fn tracker(ledger: &DailyLedger, budget: DailyBudget) -> CostTracker {
    let price = ModelPricing {
        prompt_cents_per_1k: CentsPer1k::new(100.0),
        completion_cents_per_1k: CentsPer1k::new(0.0),
        cache_read_cents_per_1k: CentsPer1k::new(0.0),
        cache_write_cents_per_1k: CentsPer1k::new(0.0),
    };
    CostTracker::with_ledger(budget, ledger.clone())
        .with_pricing("", price.clone())
        .with_pricing(MODEL, price)
}

struct Run {
    output: String,
}

/// Boxed: the agent's run future is too large for the caller's stack frame.
fn run<'a>(script: &'a [&'a str], budget: DailyBudget) -> Pin<Box<dyn Future<Output = Run> + 'a>> {
    Box::pin(run_agent(script, budget))
}

async fn run_agent(script: &[&str], budget: DailyBudget) -> Run {
    let server = FakeClaude::start(replies());
    let ledger = DailyLedger::new();
    let (channel, output) = Capture::new(script);
    let registry = SkillRegistry::load(&[] as &[std::path::PathBuf]);
    let orchestration = OrchestrationConfig {
        enabled: true,
        persistence_enabled: false,
        ..OrchestrationConfig::default()
    };
    let mut agent = Agent::new(server.provider(), channel, registry, None, 5, NoTools)
        .with_orchestration(
            orchestration,
            SubAgentConfig::default(),
            SubAgentManager::new(2),
        )
        .with_cost_tracker(tracker(&ledger, budget));
    agent.run().await.unwrap();
    agent.shutdown().await;
    let output = output.lock().unwrap().join("\n");
    Run { output }
}

fn limit(cents: f64) -> DailyBudget {
    DailyBudget::Limited(Cents::new(cents))
}

#[tokio::test]
async fn retry_of_a_budget_paused_plan_says_it_continues() {
    let run = run(&["/plan do it", "/plan confirm", "/plan retry"], limit(2.0)).await;

    assert!(!run.output.contains("Retrying 0 failed"), "{}", run.output);
    assert!(run.output.contains("continue"), "{}", run.output);
}
