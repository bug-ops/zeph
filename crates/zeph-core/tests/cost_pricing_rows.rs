// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7279 (Sonnet 5.5 cache reads) and #7278 (missing `claude-opus-4-7` row).

use zeph_common::money::Cents;
use zeph_core::cost::{CostTracker, DailyBudget};
use zeph_llm::provider::TokenUsage;

fn cache_read_cost(model: &str) -> Cents {
    let tracker = CostTracker::new(DailyBudget::Unlimited);
    let usage = TokenUsage {
        cache_read: 1_000_000,
        ..TokenUsage::default()
    };
    tracker.record_usage(
        "p",
        "cloud",
        model,
        usage,
        zeph_config::ServiceSpeed::Standard,
    );
    tracker.current_spend()
}

fn assert_cents(model: &str, expected: f64) {
    let actual = cache_read_cost(model).as_f64();
    assert!(
        (actual - expected).abs() < 1e-9,
        "{model}: {actual} cents, expected {expected}"
    );
}

#[test]
fn pricing_cache_read_rates_match_the_published_ones() {
    assert_cents("claude-sonnet-5-5", 10.0);
    assert_cents("claude-opus-4-7", 50.0);
}
