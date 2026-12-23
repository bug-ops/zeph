// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout acceptance tests for #7363.
#![expect(clippy::expect_used, reason = "fixture failures fail the test")]

use zeph_llm::ThinkingConfig;
use zeph_llm::any::{AnyProvider, ReasoningEffort};
use zeph_llm::claude::ClaudeProvider;

fn claude(model: &str) -> AnyProvider {
    AnyProvider::Claude(ClaudeProvider::new("k".to_owned(), model.to_owned(), 64))
}

#[test]
fn set_thinking_adaptive_on_legacy_model_is_rejected() {
    let mut legacy = ClaudeProvider::new("k".to_owned(), "claude-sonnet-4-5".to_owned(), 64);
    let err = legacy
        .set_thinking(Some(ThinkingConfig::Adaptive { effort: None }))
        .expect_err("sonnet 4.5 has no adaptive thinking");
    assert!(err.is_model_capability_mismatch());

    for model in ["claude-sonnet-4-6", "claude-opus-4-6", "claude-future-9"] {
        let mut supported = ClaudeProvider::new("k".to_owned(), model.to_owned(), 64);
        supported
            .set_thinking(Some(ThinkingConfig::Adaptive { effort: None }))
            .expect(model);
    }
}

#[test]
fn reasoning_effort_command_path_reports_unsupported_haiku() {
    let err = claude("claude-haiku-4-5-20251001")
        .apply_reasoning_effort(ReasoningEffort::High)
        .expect_err("effort is not applied");
    assert!(err.is_model_capability_mismatch());
}
