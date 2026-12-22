// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "Fixture failures should fail the test immediately."
)]

//! Holdout acceptance tests for the Claude SDK migration (#7277, #7275, #7276, #7034).
//! Merge into `crates/zeph-llm/tests/` after the developer's first green run.

mod common;

use common::{json_ok, message_body, provider, request_bodies, sse_response, user};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio_stream::StreamExt;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_llm::LlmError;
use zeph_llm::provider::{LlmProvider, StreamChunk};

const SONNET_56: &str = "claude-sonnet-5-6";

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
struct Verdict {
    ok: bool,
}

#[tokio::test]
async fn chat_exhausted_429_returns_rate_limited_after_max_retries_plus_one_attempts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after-ms", "1"))
        .mount(&server)
        .await;
    let err = provider(&server, SONNET_56)
        .chat(&user("q"))
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::RateLimited), "got {err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn chat_api_version_rejection_maps_to_invalid_input_naming_the_version() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "type": "error",
            "error": {"type": "invalid_request_error", "message": "unsupported anthropic-version: 2026-10-21"}
        })))
        .mount(&server)
        .await;
    let err = provider(&server, SONNET_56)
        .chat(&user("q"))
        .await
        .unwrap_err();
    match err {
        LlmError::InvalidInput { message, .. } => {
            assert!(message.contains("2026-10-21"), "message: {message}");
        }
        other => panic!("expected InvalidInput, got {other:?}"),
    }
}

#[tokio::test]
async fn chat_typed_schema_enforcement_failed_is_resent_once_then_succeeds() {
    let server = MockServer::start().await;
    let bad = message_body(
        SONNET_56,
        &json!([{"type": "text", "text": "{\"ok\":"}]),
        "schema_enforcement_failed",
    );
    Mock::given(method("POST"))
        .respond_with(json_ok(&bad))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let content = json!([
        {"type": "thinking", "thinking": "", "signature": "s"},
        {"type": "text", "text": "ignore me"},
        {"type": "text", "text": "{\"ok\": true}"}
    ]);
    Mock::given(method("POST"))
        .respond_with(json_ok(&message_body(SONNET_56, &content, "end_turn")))
        .mount(&server)
        .await;

    let v: Verdict = provider(&server, SONNET_56)
        .chat_typed(&user("q"))
        .await
        .unwrap();
    assert_eq!(v, Verdict { ok: true });
    let bodies = request_bodies(&server).await;
    assert_eq!(bodies.len(), 2);
    assert!(
        bodies[0]["output_config"]["format"].is_object(),
        "schema must be sent"
    );
}

#[tokio::test]
async fn chat_typed_schema_enforcement_failed_twice_returns_structured_parse_error() {
    let server = MockServer::start().await;
    let bad = message_body(
        SONNET_56,
        &json!([{"type": "text", "text": "{}"}]),
        "schema_enforcement_failed",
    );
    Mock::given(method("POST"))
        .respond_with(json_ok(&bad))
        .mount(&server)
        .await;
    let err = provider(&server, SONNET_56)
        .chat_typed::<Verdict>(&user("q"))
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::StructuredParse(_)), "got {err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn chat_stream_thinking_first_events_yield_text_content() {
    let server = MockServer::start().await;
    let events = [
        json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant", "content": [], "model": SONNET_56, "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 10, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "visible"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ];
    Mock::given(method("POST"))
        .respond_with(sse_response(&events))
        .mount(&server)
        .await;
    let mut s = provider(&server, SONNET_56)
        .chat_stream(&user("q"))
        .await
        .unwrap();
    let mut text = String::new();
    while let Some(chunk) = s.next().await {
        if let StreamChunk::Content(c) = chunk.unwrap() {
            text.push_str(&c);
        }
    }
    assert_eq!(text, "visible");
}

#[tokio::test]
async fn chat_context_window_for_56_models_is_200k_by_default_and_1m_when_extended() {
    let server = MockServer::start().await;
    for model in [SONNET_56, "claude-opus-5-6"] {
        assert_eq!(
            provider(&server, model).context_window(),
            Some(200_000),
            "{model}"
        );
        let extended = provider(&server, model).with_extended_context(true);
        assert_eq!(
            extended.context_window(),
            Some(1_000_000),
            "{model} extended"
        );
    }
}
