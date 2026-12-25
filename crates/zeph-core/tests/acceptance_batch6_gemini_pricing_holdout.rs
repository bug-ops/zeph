// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7438: the remaining Gemini rows.

use zeph_config::ServiceSpeed;
use zeph_core::cost::{CostTracker, DailyBudget};
use zeph_llm::provider::TokenUsage;

#[test]
fn gemini_preview_and_lite_models_are_priced() {
    let tracker = CostTracker::new(DailyBudget::Unlimited);
    let usage = TokenUsage {
        input: 1000,
        output: 1000,
        cache_write: 0,
        cache_read: 1000,
    };
    for (model, input, output, cache) in [
        ("gemini-3.1-pro-preview", 4.0, 18.0, 0.40),
        ("gemini-3.1-pro-preview-customtools", 4.0, 18.0, 0.40),
        ("gemini-3-flash-preview", 0.50, 3.0, 0.05),
        ("gemini-2.5-flash-lite", 0.10, 0.40, 0.01),
    ] {
        let got = tracker.price_of(model, usage, ServiceSpeed::Standard).usd() * 100.0;
        let want = (input + output + cache) / 10.0;
        assert!((got - want).abs() < 1e-9, "{model}: {got} != {want}");
    }
}
