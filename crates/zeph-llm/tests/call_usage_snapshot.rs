// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7288/#7278: per-call usage snapshots, isolated usage slots and the
//! known-model predicate. Requires the `testing` feature.
#![cfg(feature = "testing")]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

#[expect(dead_code, reason = "not every shared fixture is used here")]
mod common;

use common::{json_ok, message_body, provider, user};
use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer};
use zeph_llm::CallUsage;
use zeph_llm::any::AnyProvider;
use zeph_llm::claude::is_known_model;
use zeph_llm::provider::LlmProvider;

#[tokio::test]
async fn with_own_usage_slot_usage_is_not_visible_through_the_original() {
    let server = MockServer::start().await;
    let body = message_body(
        "claude-sonnet-5-6",
        &json!([{"type": "text", "text": "ok"}]),
        "end_turn",
    );
    Mock::given(method("POST"))
        .respond_with(json_ok(&body))
        .mount(&server)
        .await;
    let original = AnyProvider::Claude(provider(&server, "claude-sonnet-5-6"));
    let isolated = original.clone().with_own_usage_slot();

    isolated.chat(&user("hi")).await.unwrap();

    assert!(CallUsage::from_provider(&isolated, 7).is_some());
    assert!(CallUsage::from_provider(&original, 7).is_none());
}

#[test]
fn is_known_model_is_false_only_for_unclassified_ids() {
    assert!(is_known_model("claude-sonnet-5-6"));
    assert!(is_known_model("claude-opus-4-7"));
    assert!(!is_known_model("claude-nova-9"));
}
