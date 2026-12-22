// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "Fixture failures should fail the test immediately."
)]

//! Acceptance tests (tests-first) for the Claude SDK migration (#7277, #7276, #7275, #7034,
//! spec 114): wire behaviour against wiremock, retry policy, thinking-first replies and
//! "sampling is never sent". Requires the `testing` feature (`ClaudeProvider::with_base_url`).

mod common;

use common::{json_ok, message_body, provider, request_bodies, sse_response, user};
use serde_json::json;
use tokio_stream::StreamExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_llm::ThinkingConfig;
use zeph_llm::provider::{GenerationOverrides, LlmProvider, StreamChunk};

const SONNET_56: &str = "claude-sonnet-5-6";

async fn ok_text_server(model: &str, text: &str) -> MockServer {
    let server = MockServer::start().await;
    let body = message_body(model, &json!([{"type": "text", "text": text}]), "end_turn");
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(json_ok(&body))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn chat_sends_pinned_api_version_and_api_key() {
    let server = ok_text_server(SONNET_56, "hi").await;
    let text = provider(&server, SONNET_56)
        .chat(&user("hello"))
        .await
        .unwrap();
    assert_eq!(text, "hi");

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].headers.get("anthropic-version").unwrap(),
        "2026-10-21"
    );
    assert_eq!(reqs[0].headers.get("x-api-key").unwrap(), "sk-ant-test-key");
}

#[tokio::test]
async fn chat_never_sends_sampling_fields_even_with_overrides() {
    for model in [SONNET_56, "claude-opus-5-6", "claude-sonnet-5-5"] {
        let server = ok_text_server(model, "ok").await;
        let p = provider(&server, model).with_generation_overrides(GenerationOverrides {
            temperature: Some(0.3),
            top_p: Some(0.9),
            top_k: Some(40),
            ..GenerationOverrides::default()
        });
        p.chat(&user("hello")).await.unwrap();
        let body = &request_bodies(&server).await[0];
        for field in ["temperature", "top_p", "top_k"] {
            assert!(body.get(field).is_none(), "{model} must not send {field}");
        }
    }
}

#[tokio::test]
async fn chat_stream_never_sends_sampling_fields() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(&minimal_stream()))
        .mount(&server)
        .await;
    let p = provider(&server, SONNET_56).with_generation_overrides(GenerationOverrides {
        temperature: Some(0.3),
        top_p: Some(0.9),
        top_k: Some(40),
        ..GenerationOverrides::default()
    });
    let mut s = p.chat_stream(&user("hello")).await.unwrap();
    while let Some(chunk) = s.next().await {
        chunk.unwrap();
    }
    let body = &request_bodies(&server).await[0];
    assert_eq!(body["stream"], true);
    for field in ["temperature", "top_p", "top_k"] {
        assert!(body.get(field).is_none(), "stream must not send {field}");
    }
}

#[tokio::test]
async fn chat_sends_every_message_content_as_block_array() {
    let server = ok_text_server(SONNET_56, "ok").await;
    provider(&server, SONNET_56)
        .chat(&user("hello"))
        .await
        .unwrap();
    let body = &request_bodies(&server).await[0];
    for m in body["messages"].as_array().unwrap() {
        assert!(
            m["content"].is_array(),
            "content must be a block array: {m}"
        );
    }
}

#[tokio::test]
async fn chat_thinking_first_reply_returns_text_block() {
    let server = MockServer::start().await;
    let content = json!([
        {"type": "thinking", "thinking": "", "signature": "sig"},
        {"type": "text", "text": "the answer"}
    ]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(json_ok(&message_body(SONNET_56, &content, "end_turn")))
        .mount(&server)
        .await;
    let text = provider(&server, SONNET_56).chat(&user("q")).await.unwrap();
    assert_eq!(text, "the answer");
}

#[tokio::test]
async fn chat_sonnet_56_with_thinking_requests_summarized_display() {
    let server = ok_text_server(SONNET_56, "ok").await;
    let p = provider(&server, SONNET_56)
        .with_thinking(ThinkingConfig::Adaptive { effort: None })
        .unwrap();
    p.chat(&user("q")).await.unwrap();
    let body = &request_bodies(&server).await[0];
    assert_eq!(body["thinking"]["display"], "summarized");
}

#[tokio::test]
async fn chat_retries_429_with_retry_after_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after-ms", "1")
                .set_body_json(json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}})),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let body = message_body(
        SONNET_56,
        &json!([{"type": "text", "text": "done"}]),
        "end_turn",
    );
    Mock::given(method("POST"))
        .respond_with(json_ok(&body))
        .mount(&server)
        .await;

    let text = provider(&server, SONNET_56).chat(&user("q")).await.unwrap();
    assert_eq!(text, "done");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn chat_retries_500_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).insert_header("retry-after-ms", "1"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let body = message_body(
        SONNET_56,
        &json!([{"type": "text", "text": "done"}]),
        "end_turn",
    );
    Mock::given(method("POST"))
        .respond_with(json_ok(&body))
        .mount(&server)
        .await;

    assert_eq!(
        provider(&server, SONNET_56).chat(&user("q")).await.unwrap(),
        "done"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn chat_does_not_retry_when_server_says_x_should_retry_false() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).insert_header("x-should-retry", "false"))
        .mount(&server)
        .await;
    assert!(provider(&server, SONNET_56).chat(&user("q")).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn chat_does_not_retry_plain_400() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "bad"}}),
        ))
        .mount(&server)
        .await;
    assert!(provider(&server, SONNET_56).chat(&user("q")).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn chat_skips_invalid_content_block_and_keeps_valid_text() {
    let server = MockServer::start().await;
    let content = json!([
        {"type": "text"},
        {"type": "text", "text": "survivor"}
    ]);
    Mock::given(method("POST"))
        .respond_with(json_ok(&message_body(SONNET_56, &content, "end_turn")))
        .mount(&server)
        .await;
    assert_eq!(
        provider(&server, SONNET_56).chat(&user("q")).await.unwrap(),
        "survivor"
    );
}

#[tokio::test]
async fn chat_stream_survives_invalid_event_and_ends_ok() {
    let server = MockServer::start().await;
    let events = [
        json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant", "content": [], "model": SONNET_56, "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 10, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta"}}),
        json!({"type": "content_block_stop", "index": 0}),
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
        if let StreamChunk::Content(c) = chunk.expect("an invalid event must not end the stream") {
            text.push_str(&c);
        }
    }
    assert!(text.starts_with("Hello"), "got {text:?}");
}

fn minimal_stream() -> Vec<serde_json::Value> {
    vec![
        json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant", "content": [], "model": SONNET_56, "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 10, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "a"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ]
}
