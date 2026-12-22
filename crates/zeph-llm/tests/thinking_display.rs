// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7287: thinking summaries of a text reply reach the caller.
//! Requires the `testing` feature.
#![cfg(feature = "testing")]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

#[expect(dead_code, reason = "not every shared fixture is used here")]
mod common;

use common::{json_ok, message_body, provider, user};
use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer};
use zeph_llm::provider::{ChatResponse, LlmProvider, ToolDefinition};

#[tokio::test]
async fn chat_with_tools_text_reply_carries_thinking() {
    let server = MockServer::start().await;
    let body = message_body(
        "claude-sonnet-5-6",
        &json!([
            {"type": "thinking", "thinking": "let me add", "signature": "sig"},
            {"type": "text", "text": "4"}
        ]),
        "end_turn",
    );
    Mock::given(method("POST"))
        .respond_with(json_ok(&body))
        .mount(&server)
        .await;
    let tools: [ToolDefinition; 0] = [];

    let response = provider(&server, "claude-sonnet-5-6")
        .chat_with_tools(&user("2+2"), &tools)
        .await
        .unwrap();

    let ChatResponse::Text { text, thinking, .. } = response else {
        panic!("expected a text reply");
    };
    assert_eq!(text, "4");
    assert_eq!(thinking, vec!["let me add".to_owned()]);
}
