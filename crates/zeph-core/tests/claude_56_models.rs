// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance tests (tests-first) for #7276: Claude Opus 5.6 / Sonnet 5.6 pricing and the
//! retired-model replacement now pointing at `claude-sonnet-5-6`.

use zeph_common::money::Cents;
use zeph_config::ServiceSpeed;
use zeph_config::defaults::RETIRED_CLAUDE_MODELS;
use zeph_core::cost::{CostTracker, DailyBudget};
use zeph_llm::provider::TokenUsage;

fn price(model: &str, usage: TokenUsage) -> f64 {
    CostTracker::new(DailyBudget::Limited(Cents::new(1000.0)))
        .price_of(model, usage, ServiceSpeed::Standard)
        .as_f64()
}

#[test]
fn price_of_claude_56_models_charges_per_million_tokens() {
    // (model, $/MTok input, $/MTok output); 1 cent per 1k tokens = $10 per MTok.
    for (model, input, output) in [
        ("claude-sonnet-5-6", 2.0, 10.0),
        ("claude-opus-5-6", 4.0, 20.0),
    ] {
        let got = price(
            model,
            TokenUsage {
                input: 1000,
                output: 1000,
                ..TokenUsage::default()
            },
        );
        assert!(
            (got - (input + output) / 10.0).abs() < 1e-9,
            "{model}: {got}"
        );
    }
}

#[test]
fn price_of_claude_56_models_cache_read_is_five_percent_of_input() {
    for (model, expected_cents) in [("claude-sonnet-5-6", 0.01), ("claude-opus-5-6", 0.02)] {
        let got = price(
            model,
            TokenUsage {
                cache_read: 1000,
                ..TokenUsage::default()
            },
        );
        assert!((got - expected_cents).abs() < 1e-9, "{model}: {got}");
    }
}

#[test]
fn retired_claude_models_are_replaced_by_sonnet_56() {
    for (retired, replacement) in RETIRED_CLAUDE_MODELS {
        assert_eq!(
            *replacement, "claude-sonnet-5-6",
            "replacement for {retired}"
        );
    }
}
