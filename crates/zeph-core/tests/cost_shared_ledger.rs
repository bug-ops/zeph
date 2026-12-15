// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
#![expect(
    clippy::large_futures,
    reason = "The test exercises the concrete async path without boxing its future."
)]

//! Acceptance tests (tests-first) for #7243: trackers built on one `DailyLedger` share the
//! daily spend (and so the daily budget) while keeping per-tracker session spend, and
//! `Agent::cost_tracker` exposes the tracker an agent was built with.

use std::future::Future;

use zeph_common::money::{Cents, CentsPer1k};
use zeph_config::ServiceSpeed;
use zeph_core::Agent;
use zeph_core::channel::LoopbackChannel;
use zeph_core::cost::{CostTracker, DailyBudget, DailyLedger, ModelPricing};
use zeph_llm::any::AnyProvider;
use zeph_llm::mock::MockProvider;
use zeph_llm::provider::TokenUsage;
use zeph_skills::registry::SkillRegistry;
use zeph_tools::executor::{ToolError, ToolExecutor, ToolOutput};

const MODEL: &str = "acceptance-model";

/// One cent per 1000 prompt tokens.
fn tracker(budget: DailyBudget, ledger: &DailyLedger) -> CostTracker {
    CostTracker::with_ledger(budget, ledger.clone()).with_pricing(
        MODEL,
        ModelPricing {
            prompt_cents_per_1k: CentsPer1k::new(1.0),
            completion_cents_per_1k: CentsPer1k::new(0.0),
            cache_read_cents_per_1k: CentsPer1k::new(0.0),
            cache_write_cents_per_1k: CentsPer1k::new(0.0),
        },
    )
}

fn spend_one_cent(t: &CostTracker) {
    let usage = TokenUsage {
        input: 1_000,
        ..TokenUsage::default()
    };
    t.record_usage("p", "cloud", MODEL, usage, ServiceSpeed::Standard);
}

#[test]
fn test_with_ledger_spend_of_one_tracker_is_visible_in_current_spend_of_the_other() {
    let ledger = DailyLedger::new();
    let a = tracker(DailyBudget::Unlimited, &ledger);
    let b = tracker(DailyBudget::Unlimited, &ledger);
    spend_one_cent(&a);
    assert_eq!(a.current_spend(), Cents::new(1.0));
    assert_eq!(b.current_spend(), Cents::new(1.0));
}

#[test]
fn test_with_ledger_session_spend_stays_per_tracker() {
    let ledger = DailyLedger::new();
    let a = tracker(DailyBudget::Unlimited, &ledger);
    let b = tracker(DailyBudget::Unlimited, &ledger);
    spend_one_cent(&a);
    assert_eq!(a.session_spend(), Cents::new(1.0));
    assert_eq!(b.session_spend(), Cents::ZERO);
}

#[test]
fn test_with_ledger_provider_breakdown_and_successful_tasks_stay_per_tracker() {
    let ledger = DailyLedger::new();
    let a = tracker(DailyBudget::Unlimited, &ledger);
    let b = tracker(DailyBudget::Unlimited, &ledger);
    spend_one_cent(&a);
    a.record_successful_task();
    assert_eq!(a.provider_breakdown().len(), 1);
    assert!(b.provider_breakdown().is_empty());
    assert_eq!(a.successful_tasks(), 1);
    assert_eq!(b.successful_tasks(), 0);
}

#[test]
fn test_with_ledger_budget_exhausted_by_another_tracker_blocks_check_budget() {
    let ledger = DailyLedger::new();
    let budget = DailyBudget::Limited(Cents::new(1.0));
    let a = tracker(budget, &ledger);
    let b = tracker(budget, &ledger);
    assert!(b.check_budget().is_ok());
    spend_one_cent(&a);
    let err = b.check_budget().expect_err("shared daily budget is spent");
    assert_eq!(err.spent_cents, Cents::new(1.0));
}

#[test]
fn test_with_ledger_many_trackers_accumulate_into_one_daily_total() {
    let ledger = DailyLedger::new();
    let trackers: Vec<_> = (0..5)
        .map(|_| tracker(DailyBudget::Unlimited, &ledger))
        .collect();
    for t in &trackers {
        spend_one_cent(t);
    }
    assert_eq!(trackers[0].current_spend(), Cents::new(5.0));
}

#[test]
fn test_new_trackers_do_not_share_spend() {
    let a = CostTracker::new(DailyBudget::Unlimited);
    let b = CostTracker::new(DailyBudget::Unlimited);
    let usage = TokenUsage {
        input: 1_000,
        ..TokenUsage::default()
    };
    a.record_usage("p", "cloud", "gpt-4o", usage, ServiceSpeed::Standard);
    assert_eq!(b.current_spend(), Cents::ZERO);
}

#[test]
fn test_ledger_clone_shares_state_but_new_ledger_does_not() {
    let shared = DailyLedger::new();
    let a = tracker(DailyBudget::Unlimited, &shared);
    let b = tracker(DailyBudget::Unlimited, &shared.clone());
    let c = tracker(DailyBudget::Unlimited, &DailyLedger::new());
    spend_one_cent(&a);
    assert_eq!(b.current_spend(), Cents::new(1.0));
    assert_eq!(c.current_spend(), Cents::ZERO);
}

// ---- Agent::cost_tracker ------------------------------------------------------------------

struct NoopExecutor;
impl ToolExecutor for NoopExecutor {
    fn execute(
        &self,
        _response: &str,
    ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Ok(None))
    }
    fn set_skill_env(&self, _env: Option<std::collections::HashMap<String, String>>) {}
    zeph_tools::tool_executor_no_inner_defaults!();
}

fn agent() -> (Agent<LoopbackChannel>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = SkillRegistry::load(&[dir.path().to_path_buf()]);
    let (channel, _handle) = LoopbackChannel::pair(4);
    let agent = Agent::new(
        AnyProvider::Mock(MockProvider::default()),
        channel,
        registry,
        None,
        5,
        NoopExecutor,
    );
    (agent, dir)
}

#[test]
fn test_agent_cost_tracker_is_none_when_not_configured() {
    let (agent, _dir) = agent();
    assert!(agent.cost_tracker().is_none());
}

#[test]
fn test_agent_cost_tracker_exposes_the_configured_tracker() {
    let ledger = DailyLedger::new();
    let (agent, _dir) = agent();
    let agent = agent.with_cost_tracker(tracker(DailyBudget::Unlimited, &ledger));
    let t = agent.cost_tracker().expect("tracker configured");
    spend_one_cent(t);
    assert_eq!(t.session_spend(), Cents::new(1.0));
    let other = tracker(DailyBudget::Unlimited, &ledger);
    assert_eq!(other.current_spend(), Cents::new(1.0));
}
