// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7438: built-in Gemini prices.
//!
//! USD per 1M tokens equals ten times cents per 1K tokens, so 1000 tokens cost `usd / 10` cents.

use zeph_config::ServiceSpeed;
use zeph_core::cost::{CostTracker, DailyBudget};
use zeph_llm::provider::TokenUsage;

fn cents(model: &str, input: u64, output: u64, cache_read: u64) -> f64 {
    let usage = TokenUsage {
        input,
        output,
        cache_write: 0,
        cache_read,
    };
    CostTracker::new(DailyBudget::Unlimited)
        .price_of(model, usage, ServiceSpeed::Standard)
        .usd()
        * 100.0
}

fn check(model: &str, input_usd: f64, output_usd: f64, cache_usd: f64) {
    for (got, want, what) in [
        (cents(model, 1000, 0, 0), input_usd / 10.0, "input"),
        (cents(model, 0, 1000, 0), output_usd / 10.0, "output"),
        (cents(model, 0, 0, 1000), cache_usd / 10.0, "cache read"),
    ] {
        assert!(
            (got - want).abs() < 1e-9,
            "{model} {what}: {got} != {want} cents"
        );
    }
}

#[test]
fn gemini_4_models_are_priced() {
    check("gemini-4-carbon", 4.0, 20.0, 0.20);
    check("gemini-4-neon", 3.0, 15.0, 0.15);
    check("gemini-helium", 1.5, 7.5, 0.075);
    check("gemini-4-hydrogen", 1.5, 7.5, 0.075);
}

#[test]
fn gemini_flash_models_are_priced() {
    for model in [
        "gemini-3.8-flash",
        "gemini-3.6-flash",
        "gemini-3.7-flash",
        "gemini-3.5-flash",
        "gemini-2.5-pro",
    ] {
        check(model, 1.5, 7.5, 0.15);
    }
    check("gemini-3.5-flash-lite", 0.30, 2.50, 0.03);
    check("gemini-2.5-flash", 0.30, 2.50, 0.03);
    check("gemini-3.1-flash-lite", 0.25, 1.50, 0.025);
}

#[test]
fn gemini_embedding_models_are_priced_on_input() {
    assert!((cents("gemini-embedding-001", 1000, 0, 0) - 0.015).abs() < 1e-9);
    assert!((cents("gemini-embedding-2", 1000, 0, 0) - 0.020).abs() < 1e-9);
}
