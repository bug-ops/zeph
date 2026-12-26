// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7511: a Gemini entry without `model` uses a served, priced model.

use zeph_config::{ProviderEntry, ProviderKind, ServiceSpeed};
use zeph_core::cost::{CostTracker, DailyBudget};
use zeph_llm::provider::TokenUsage;

#[test]
fn effective_model_of_a_bare_gemini_entry_is_served_and_priced() {
    let entry = ProviderEntry {
        provider_type: ProviderKind::Gemini,
        ..ProviderEntry::default()
    };
    let model = entry.effective_model();
    assert_eq!(model, "gemini-3.6-flash");
    let usage = TokenUsage {
        input: 1000,
        output: 1000,
        cache_write: 0,
        cache_read: 0,
    };
    let cost =
        CostTracker::new(DailyBudget::Unlimited).price_of(&model, usage, ServiceSpeed::Standard);
    assert!(cost.usd() > 0.0, "{model} has no built-in price");
}
