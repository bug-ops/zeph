// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7283: a billed attempt survives a failing resend.
//! Requires the `testing` feature (`ClaudeProvider::with_base_url`).
#![cfg(feature = "testing")]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

#[expect(dead_code, reason = "not every shared fixture is used here")]
mod common;

use common::{json_ok, message_body, provider, user};
use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_llm::claude::ClaudeProvider;
use zeph_llm::provider::LlmProvider;

const MODEL: &str = "claude-sonnet-5-6";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct Answer {
    #[expect(dead_code, reason = "only the schema is used")]
    ok: bool,
}

async fn resend_answered_by(second: ResponseTemplate) -> ClaudeProvider {
    let server = MockServer::start().await;
    let failed = message_body(
        MODEL,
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
    let p = provider(&server, MODEL);
    let _ = p.chat_typed::<Answer>(&user("hi")).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    p
}

#[expect(
    clippy::expect_used,
    reason = "test helper: a failure must fail the test"
)]
fn billed(p: &ClaudeProvider) -> (u64, u64) {
    let usage = p.last_response_usage().expect("billed usage is on record");
    let aux = usage.auxiliary.unwrap_or_default();
    (usage.input + aux.input, usage.output + aux.output)
}

#[tokio::test]
async fn chat_typed_resend_failing_with_status_error_keeps_first_usage() {
    let p = resend_answered_by(ResponseTemplate::new(400)).await;
    assert_eq!(billed(&p), (10, 5));
}

#[tokio::test]
async fn chat_typed_resend_succeeding_without_usage_keeps_first_usage() {
    let mut body = message_body(
        MODEL,
        &json!([{"type": "text", "text": "{\"ok\":true}"}]),
        "end_turn",
    );
    body.as_object_mut().unwrap().remove("usage");
    let p = resend_answered_by(json_ok(&body)).await;
    assert_eq!(billed(&p), (10, 5));
}
