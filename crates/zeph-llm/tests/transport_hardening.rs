// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7286 (Gemini never follows redirects) and #7284 (`OpenAI` structured
//! output is retried).
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_llm::gemini::GeminiProvider;
use zeph_llm::openai::{OpenAiConfig, OpenAiProvider};
use zeph_llm::provider::{LlmProvider, Message, Role};

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct Answer {
    ok: bool,
}

#[tokio::test]
async fn gemini_chat_does_not_follow_a_redirect() {
    let target = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "candidates": [{"content": {"parts": [{"text": "leaked"}], "role": "model"}}]
        })))
        .mount(&target)
        .await;
    let origin = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}/elsewhere", target.uri()).as_str()),
        )
        .mount(&origin)
        .await;

    let provider = GeminiProvider::new("secret-key".into(), "gemini-2.5-flash".into(), 64)
        .with_base_url(origin.uri());
    let result = provider
        .chat(&[Message::from_legacy(Role::User, "hi")])
        .await;

    assert!(
        target.received_requests().await.unwrap().is_empty(),
        "the redirect target received the request and the API key"
    );
    assert!(result.is_err(), "a 3xx is an API error: {result:?}");
}

#[tokio::test]
async fn openai_chat_typed_retries_a_rate_limited_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "{\"ok\":true}"},
                         "finish_reason": "stop"}]
        })))
        .mount(&server)
        .await;
    let provider = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: server.uri(),
        model: "gpt-4o-mini".into(),
        max_tokens: 64,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });

    let answer: Answer = provider
        .chat_typed(&[Message::from_legacy(Role::User, "hi")])
        .await
        .expect("the second attempt succeeds");

    assert!(answer.ok);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}
