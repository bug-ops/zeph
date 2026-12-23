// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7363 (adaptive thinking capability), #7352 (connect failures fail
//! fast) and #7343 (cascade usage isolation).
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "fixture failures fail the test"
)]

#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod common;

use std::time::Duration;

use common::{json_ok, message_body, provider, request_bodies, user};
use serde_json::json;
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_llm::any::AnyProvider;
use zeph_llm::claude::ClaudeProvider;
use zeph_llm::provider::LlmProvider;
use zeph_llm::router::{CascadeRouterConfig, RouterProvider};
use zeph_llm::status::{StatusSource, StatusUpdate, status_channel};
use zeph_llm::{LlmError, ThinkingConfig};

const HAIKU: &str = "claude-haiku-4-5-20251001";

fn adaptive() -> ThinkingConfig {
    ThinkingConfig::Adaptive { effort: None }
}

async fn server_with_text(model: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(json_ok(&message_body(
            model,
            &json!([{"type": "text", "text": "ok"}]),
            "end_turn",
        )))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn set_thinking_adaptive_on_haiku_is_a_capability_mismatch() {
    let server = server_with_text(HAIKU).await;
    let mut claude = provider(&server, HAIKU);

    let err = claude
        .set_thinking(Some(adaptive()))
        .expect_err("haiku rejects adaptive");
    assert!(err.is_model_capability_mismatch(), "{err:?}");

    claude.chat(&user("hi")).await.unwrap();
    let body = &request_bodies(&server).await[0];
    assert!(body.get("thinking").is_none(), "{body}");
    assert!(body.get("output_config").is_none(), "{body}");
}

#[tokio::test]
async fn closed_port_fails_fast_without_retry() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let (tx, mut rx) = status_channel(StatusSource::Mcp);
    let claude = ClaudeProvider::new("k".to_owned(), HAIKU.to_owned(), 64)
        .with_base_url(format!("http://127.0.0.1:{port}"))
        .with_status_tx(tx);
    let seen = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(update) = rx.next().await {
            if let StatusUpdate::Set(text) = update {
                seen.push(text.into_string());
            }
        }
        seen
    });

    let err = claude.chat(&user("hi")).await.expect_err("nothing listens");
    drop(claude);
    let seen = tokio::time::timeout(Duration::from_secs(5), seen)
        .await
        .expect("status channel closes")
        .unwrap();

    assert!(matches!(err, LlmError::Unavailable), "{err:?}");
    assert!(
        !seen.iter().any(|s| s.contains("retrying")),
        "connect failures must not be retried: {seen:?}"
    );
}

#[tokio::test]
async fn cascade_attempts_read_only_their_own_usage() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("slow"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"type": "error", "error": {"type": "invalid_request_error", "message": "no"}}))
                .set_delay(Duration::from_millis(500)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("fast"))
        .respond_with(json_ok(&message_body(
            HAIKU,
            &json!([{"type": "text", "text": "a sufficiently detailed and complete answer."}]),
            "end_turn",
        )))
        .mount(&server)
        .await;

    let router = AnyProvider::Router(Box::new(
        RouterProvider::new(vec![AnyProvider::Claude(provider(&server, HAIKU))])
            .with_cascade(CascadeRouterConfig::default()),
    ));
    let slow = router.clone().with_own_usage_slot();
    let fast = router.with_own_usage_slot();

    let slow_prompt = user("slow");
    let fast_prompt = user("fast");
    let slow_call = slow.chat(&slow_prompt);
    let fast_call = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        fast.chat(&fast_prompt).await
    };
    let (slow_result, fast_result) = tokio::join!(slow_call, fast_call);

    assert!(slow_result.is_err());
    fast_result.unwrap();
    assert!(
        slow.last_response_usage().is_none(),
        "the failed call must not report another call's usage: {:?}",
        slow.last_response_usage()
    );
    assert_eq!(fast.last_response_usage().map(|u| u.input), Some(10));
}
