// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7511: request shape for current Gemini models (no trailing model turn,
//! replayed `thoughtSignature`).

use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_llm::gemini::GeminiProvider;
use zeph_llm::provider::{
    ChatResponse, LlmProvider, Message, MessagePart, Role, ToolDefinition, ToolUseRequest,
};

const MODEL: &str = "gemini-3.6-flash";

fn reply(parts: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
    }))
}

async fn server(first: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply(&first))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(reply(&json!([{"text": "done"}])))
        .mount(&server)
        .await;
    server
}

fn provider(server: &MockServer) -> GeminiProvider {
    GeminiProvider::new("key".into(), MODEL.into(), 256).with_base_url(server.uri())
}

fn tools() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "echo".into(),
        description: "echo".into(),
        parameters: json!({"type": "object", "properties": {"v": {"type": "string"}}}),
        output_schema: None,
    }]
}

#[expect(clippy::unwrap_used, reason = "a failed fixture step fails the test")]
#[expect(
    clippy::indexing_slicing,
    reason = "a failed fixture step fails the test"
)]
async fn last_contents(server: &MockServer) -> Vec<Value> {
    let requests = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    body["contents"].as_array().unwrap().clone()
}

fn calls_of(response: ChatResponse) -> Vec<ToolUseRequest> {
    let ChatResponse::ToolUse { content, .. } = response else {
        panic!("expected tool calls, got {response:?}");
    };
    content.tool_calls().cloned().collect()
}

/// The history after `calls` were answered.
fn answered(calls: &[ToolUseRequest]) -> Vec<Message> {
    let uses = calls
        .iter()
        .map(|c| MessagePart::ToolUse {
            id: c.id.clone(),
            name: c.name.to_string(),
            input: c.input.clone(),
        })
        .collect();
    let results = calls
        .iter()
        .map(|c| MessagePart::ToolResult {
            tool_use_id: c.id.clone(),
            content: "ok".into(),
            is_error: false,
        })
        .collect();
    vec![
        Message::from_legacy(Role::User, "go"),
        Message::from_parts(Role::Assistant, uses),
        Message::from_parts(Role::User, results),
    ]
}

fn call_parts(contents: &[Value]) -> Vec<Value> {
    contents
        .iter()
        .flat_map(|c| c["parts"].as_array().cloned().unwrap_or_default())
        .filter(|p| p.get("functionCall").is_some())
        .collect()
}

#[tokio::test]
async fn chat_drops_a_trailing_model_turn() {
    let server = server(json!([{"text": "done"}])).await;
    let messages = [
        Message::from_legacy(Role::User, "go"),
        Message::from_legacy(Role::Assistant, "prefill"),
    ];

    provider(&server).chat(&messages).await.unwrap();

    let contents = last_contents(&server).await;
    assert_eq!(contents.last().unwrap()["role"], "user", "{contents:?}");
}

#[tokio::test]
async fn chat_with_tools_replays_the_thought_signature_of_a_call() {
    let server = server(json!([
        {"functionCall": {"name": "echo", "args": {"v": "1"}}, "thoughtSignature": "sig-abc"}
    ]))
    .await;
    let provider = provider(&server);
    let first = provider
        .chat_with_tools(&[Message::from_legacy(Role::User, "go")], &tools())
        .await
        .unwrap();

    provider
        .chat_with_tools(&answered(&calls_of(first)), &tools())
        .await
        .unwrap();

    let parts = call_parts(&last_contents(&server).await);
    assert_eq!(parts[0]["thoughtSignature"], "sig-abc", "{parts:?}");
}

#[tokio::test]
async fn chat_with_tools_sends_the_skip_value_for_a_call_without_a_known_signature() {
    let server = server(json!([{"text": "done"}])).await;
    let call = |id: &str| ToolUseRequest {
        id: id.to_owned().into(),
        name: "echo".into(),
        input: json!({}),
    };

    provider(&server)
        .chat_with_tools(&answered(&[call("a"), call("b")]), &tools())
        .await
        .unwrap();

    let parts = call_parts(&last_contents(&server).await);
    assert_eq!(parts.len(), 2);
    assert_eq!(
        parts[0]["thoughtSignature"], "skip_thought_signature_validator",
        "{parts:?}"
    );
    assert!(parts[1].get("thoughtSignature").is_none(), "{parts:?}");
}
