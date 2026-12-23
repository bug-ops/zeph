// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout acceptance tests for #7332.
#![cfg(feature = "gonka")]
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "fixture failures fail the test"
)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_llm::LlmError;
use zeph_llm::gonka::endpoints::{EndpointPool, GonkaEndpoint};
use zeph_llm::gonka::{GonkaConfig, GonkaProvider, RequestSigner};
use zeph_llm::provider::{LlmProvider, Message, Role};

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[expect(dead_code, reason = "only the schema matters")]
struct Typed {
    value: String,
}

async fn refusing_gonka() -> (MockServer, GonkaProvider) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "x", "object": "chat.completion", "model": "m",
            "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": null, "refusal": "no"}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        })))
        .mount(&server)
        .await;
    let signer = Arc::new(
        RequestSigner::from_hex(
            "0101010101010101010101010101010101010101010101010101010101010101",
            "gonka",
        )
        .expect("valid key"),
    );
    let pool = Arc::new(
        EndpointPool::new(vec![GonkaEndpoint {
            base_url: server.uri(),
            address: "gonka1w508d6qejxtdg4y5r3zarvary0c5xw7k2gsyg6".into(),
        }])
        .unwrap(),
    );
    let provider = GonkaProvider::new(GonkaConfig {
        signer,
        pool,
        model: "m".into(),
        max_tokens: 64,
        embedding_model: None,
        timeout: Duration::from_secs(5),
    });
    (server, provider)
}

fn user() -> Vec<Message> {
    vec![Message::from_legacy(Role::User, "hi")]
}

#[tokio::test]
async fn gonka_chat_refusal_is_refused_error() {
    let (_server, gonka) = refusing_gonka().await;
    let err = gonka.chat(&user()).await.expect_err("declined reply");
    assert!(matches!(err, LlmError::Refused { .. }), "{err:?}");
}

#[tokio::test]
async fn gonka_chat_typed_refusal_is_refused_error() {
    let (_server, gonka) = refusing_gonka().await;
    let err = gonka
        .chat_typed::<Typed>(&user())
        .await
        .expect_err("declined reply");
    assert!(matches!(err, LlmError::Refused { .. }), "{err:?}");
}
