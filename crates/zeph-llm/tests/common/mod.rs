// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared wiremock fixtures for the Claude wire acceptance tests (#7277).

use std::fmt::Write as _;

use serde_json::{Value, json};
use wiremock::{MockServer, ResponseTemplate};
use zeph_llm::claude::ClaudeProvider;
use zeph_llm::provider::{Message, Role};

/// Claude provider pointed at the mock server (`with_base_url` takes the host base, no path).
pub fn provider(server: &MockServer, model: &str) -> ClaudeProvider {
    ClaudeProvider::new("sk-ant-test-key".to_owned(), model.to_owned(), 1024)
        .with_base_url(server.uri())
}

pub fn user(text: &str) -> Vec<Message> {
    vec![Message::from_legacy(Role::User, text)]
}

pub fn message_body(model: &str, content: &Value, stop_reason: &str) -> Value {
    json!({
        "id": "msg_test",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

pub fn json_ok(body: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

/// Parsed JSON bodies of every request the mock received, in order.
#[expect(
    clippy::expect_used,
    reason = "test helper: a failure must fail the test"
)]
pub async fn request_bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .expect("request recording is on")
        .iter()
        .map(|r| serde_json::from_slice(&r.body).expect("request body is JSON"))
        .collect()
}

/// SSE response built from event objects; the `type` field is also used as the SSE event name.
#[expect(
    clippy::expect_used,
    reason = "test helper: a failure must fail the test"
)]
pub fn sse_response(events: &[Value]) -> ResponseTemplate {
    let mut body = String::new();
    for e in events {
        let name = e["type"].as_str().expect("event has a type");
        let _ = write!(body, "event: {name}\ndata: {e}\n\n");
    }
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}
