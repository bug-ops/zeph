// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7332 (cocoon/gonka refusal) and #7334 (router fallback).
#![cfg(feature = "testing")]
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "fixture failures fail the test"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_common::ToolName;
use zeph_llm::LlmError;
use zeph_llm::any::AnyProvider;
use zeph_llm::cocoon::{CocoonClient, CocoonProvider};
use zeph_llm::mock::MockProvider;
use zeph_llm::provider::{ChatResponse, LlmProvider, Message, MessagePart, Role, ToolDefinition};
use zeph_llm::router::RouterProvider;

fn user(text: &str) -> Vec<Message> {
    vec![Message::from_legacy(Role::User, text)]
}

fn refusal_body() -> Value {
    json!({
        "id": "x", "object": "chat.completion", "model": "m",
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": null, "refusal": "I will not do that"}}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    })
}

async fn refusing_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(refusal_body()))
        .mount(&server)
        .await;
    server
}

fn cocoon(server: &MockServer) -> CocoonProvider {
    CocoonProvider::new(
        "m",
        64,
        None,
        Arc::new(CocoonClient::new(
            server.uri(),
            None,
            Duration::from_secs(5),
        )),
    )
}

#[tokio::test]
async fn cocoon_chat_refusal_is_refused_error() {
    let server = refusing_server().await;
    let err = cocoon(&server)
        .chat(&user("hi"))
        .await
        .expect_err("declined reply");
    assert!(matches!(err, LlmError::Refused { .. }), "{err:?}");
}

fn tools() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: ToolName::new("shell"),
        description: "run".into(),
        parameters: json!({"type": "object"}),
        output_schema: None,
    }]
}

fn router(replies: [&str; 2]) -> (RouterProvider, Arc<Mutex<u32>>) {
    let (first, _) = MockProvider::default()
        .with_name("first")
        .with_tool_use(vec![ChatResponse::text(replies[0])]);
    let (second, second_calls) = MockProvider::default()
        .with_name("second")
        .with_tool_use(vec![ChatResponse::text(replies[1])]);
    (
        RouterProvider::new(vec![AnyProvider::Mock(first), AnyProvider::Mock(second)]),
        second_calls,
    )
}

#[tokio::test]
async fn chat_with_tools_blank_reply_falls_back_to_next_provider() {
    let (router, second_calls) = router(["", "from second"]);
    let reply = router
        .chat_with_tools(&user("hi"), &tools())
        .await
        .expect("second provider answers");
    assert!(
        matches!(&reply, ChatResponse::Text { text, .. } if text == "from second"),
        "{reply:?}"
    );
    assert_eq!(*second_calls.lock().unwrap(), 1);

    // After a tool result a turn may end silently on purpose: no second call.
    let (router, second_calls) = self::router(["", "from second"]);
    let mut messages = user("run it");
    messages.push(Message::from_parts(
        Role::User,
        vec![MessagePart::ToolResult {
            tool_use_id: "call_1".into(),
            content: "done".into(),
            is_error: false,
        }],
    ));
    let reply = router
        .chat_with_tools(&messages, &tools())
        .await
        .expect("an intentionally silent turn is not a failure");
    assert!(
        matches!(&reply, ChatResponse::Text { text, .. } if text.is_empty()),
        "{reply:?}"
    );
    assert_eq!(*second_calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn chat_with_tools_blank_replies_everywhere_is_an_error() {
    let (router, _) = router(["", "  \n"]);
    let result = router.chat_with_tools(&user("hi"), &tools()).await;
    assert!(result.is_err(), "{result:?}");
}
