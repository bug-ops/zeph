// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Accounting of a resent structured request: each billed attempt is counted exactly once and
//! keeps its speed. Requires the `testing` feature (`ClaudeProvider::with_base_url`).
#![cfg(feature = "testing")]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

#[expect(dead_code, reason = "not every shared fixture is used here")]
mod common;

use common::{json_ok, message_body, provider, user};
use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_config::ServiceSpeed;
use zeph_llm::claude::ClaudeProvider;
use zeph_llm::provider::{LlmProvider, ResponseUsage};

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct Answer {
    #[expect(dead_code, reason = "only the schema is used")]
    ok: bool,
}

#[expect(
    clippy::expect_used,
    reason = "test helper: a failure must fail the test"
)]
async fn resend_answered_by(
    model: &str,
    speed: ServiceSpeed,
    second: ResponseTemplate,
) -> ResponseUsage {
    let server = MockServer::start().await;
    let failed = message_body(
        model,
        &json!([{"type": "text", "text": ""}]),
        "schema_enforcement_failed",
    );
    Mock::given(method("POST"))
        .respond_with(json_ok(&failed))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(second)
        .mount(&server)
        .await;
    let claude: ClaudeProvider = provider(&server, model).with_speed(speed);
    let _ = claude.chat_typed::<Answer>(&user("hi")).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    claude
        .last_response_usage()
        .expect("billed usage is on record")
}

#[tokio::test]
async fn refused_resend_counts_each_attempt_once() {
    let refusal = message_body("claude-sonnet-5-6", &json!([]), "refusal");
    let usage = resend_answered_by(
        "claude-sonnet-5-6",
        ServiceSpeed::Standard,
        json_ok(&refusal),
    )
    .await;

    let aux = usage.auxiliary.unwrap_or_default();
    assert_eq!((usage.input, usage.output), (10, 5));
    assert_eq!((aux.input, aux.output), (10, 5));
}

#[tokio::test]
async fn failed_resend_keeps_the_speed_of_the_billed_attempt() {
    let usage = resend_answered_by(
        "claude-opus-5-5",
        ServiceSpeed::Fast,
        ResponseTemplate::new(400),
    )
    .await;

    let aux = usage.auxiliary.unwrap_or_default();
    assert_eq!((usage.input, usage.output), (0, 0));
    assert_eq!((aux.input, aux.output), (10, 5));
    assert_eq!(usage.speed, ServiceSpeed::Fast);
}
