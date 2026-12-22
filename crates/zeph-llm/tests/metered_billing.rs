// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every billed request of a metered provider reaches its sink exactly once, also when the
//! caller cancels the call, streams it, or the provider resends it.

#![cfg(feature = "testing")]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

#[expect(dead_code, reason = "not every shared fixture is used here")]
mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{json_ok, message_body, provider, sse_response, user};
use futures::StreamExt as _;
use parking_lot::Mutex;
use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_llm::any::AnyProvider;
use zeph_llm::mock::MockProvider;
use zeph_llm::ollama::OllamaProvider;
use zeph_llm::openai::{OpenAiConfig, OpenAiProvider};
use zeph_llm::provider::{LlmProvider, ResponseUsage};
use zeph_llm::router::RouterProvider;
use zeph_llm::router::triage::{ComplexityTier, TriageRouter};
use zeph_llm::{UsageSink, report_call_usage};

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct Answer {
    #[expect(dead_code, reason = "only the schema is used")]
    ok: bool,
}

/// A sink and the input token counts it received, one per reported call.
fn recording() -> (UsageSink, Arc<Mutex<Vec<u64>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    (
        Arc::new(move |call| sink.lock().push(call.usage.input)),
        seen,
    )
}

fn mock_publishing_usage(responses: &[&str], delays_ms: Vec<u64>) -> AnyProvider {
    AnyProvider::Mock(
        MockProvider::with_responses(responses.iter().map(|r| (*r).to_owned()).collect())
            .with_published_usage(ResponseUsage {
                input: 100,
                output: 20,
                ..ResponseUsage::default()
            })
            .with_per_call_delays(delays_ms),
    )
}

fn openai(uri: String, name: &str) -> AnyProvider {
    AnyProvider::OpenAi(
        OpenAiProvider::new(OpenAiConfig {
            api_key: "k".into(),
            base_url: uri,
            model: "gpt-4o".into(),
            max_tokens: 100,
            embedding_model: None,
            reasoning_effort: None,
            context_window: None,
            completion_tokens_param: None,
            vision: None,
        })
        .with_provider_name(name),
    )
}

fn completion(content: &serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}
    }))
}

/// A server answering `replies` in order, the last one from then on.
async fn server_replying(replies: &[&str]) -> MockServer {
    let server = MockServer::start().await;
    for (i, reply) in replies.iter().enumerate() {
        let mock = Mock::given(method("POST")).respond_with(completion(&(*reply).into()));
        if i + 1 < replies.len() {
            mock.up_to_n_times(1).mount(&server).await;
        } else {
            mock.mount(&server).await;
        }
    }
    server
}

/// A triage router whose classifier always picks its only tier.
fn triage_over(tier: AnyProvider) -> AnyProvider {
    let verdict = r#"{"tier":"simple","reason":"r"}"#.to_owned();
    AnyProvider::Triage(Box::new(TriageRouter::new(
        AnyProvider::Mock(MockProvider::with_responses(vec![verdict; 8])),
        vec![(ComplexityTier::Simple, tier)],
        5,
        100,
    )))
}

/// The input token counts a caller that bills explicitly records for `provider`'s last call.
fn explicit(provider: &AnyProvider) -> Vec<u64> {
    let (sink, seen) = recording();
    report_call_usage(Some(&sink), provider, Instant::now());
    seen.lock().clone()
}

async fn assert_resend_billed_twice(build: impl AsyncFn() -> (AnyProvider, MockServer)) {
    let (provider, _server) = build().await;
    provider.chat_typed::<Answer>(&user("hi")).await.unwrap();
    assert_eq!(explicit(&provider), [100, 100], "explicit billing");

    let (provider, _server) = build().await;
    let (sink, seen) = recording();
    let metered = provider.metered(sink);
    metered.chat_typed::<Answer>(&user("hi")).await.unwrap();
    assert_eq!(*seen.lock(), [100, 100], "metered billing");
}

const RESENT: [&str; 2] = ["not json", r#"{"ok":true}"#];

#[tokio::test]
async fn resent_structured_call_of_a_router_bills_both_requests() {
    assert_resend_billed_twice(async || {
        let server = server_replying(&RESENT).await;
        let router = RouterProvider::new(vec![openai(server.uri(), "a")]);
        (AnyProvider::Router(Box::new(router)), server)
    })
    .await;
}

#[tokio::test]
async fn resent_structured_call_of_a_triage_router_bills_both_requests() {
    assert_resend_billed_twice(async || {
        let server = server_replying(&RESENT).await;
        (triage_over(openai(server.uri(), "tier")), server)
    })
    .await;
}

#[tokio::test]
async fn resent_structured_call_of_ollama_bills_both_requests() {
    assert_resend_billed_twice(async || {
        let server = MockServer::start().await;
        for (i, content) in RESENT.iter().enumerate() {
            let mock = Mock::given(method("POST")).respond_with(
                ResponseTemplate::new(200).set_body_json(json!({
                    "model": "m", "created_at": "2024-01-01T00:00:00Z",
                    "message": {"role": "assistant", "content": content}, "done": true,
                    "total_duration": 1, "load_duration": 1,
                    "prompt_eval_count": 100, "prompt_eval_duration": 1,
                    "eval_count": 20, "eval_duration": 1
                })),
            );
            if i == 0 {
                mock.up_to_n_times(1).mount(&server).await;
            } else {
                mock.mount(&server).await;
            }
        }
        let ollama = OllamaProvider::new(&server.uri(), "m".into(), "e".into());
        (AnyProvider::Ollama(ollama), server)
    })
    .await;
}

#[tokio::test]
async fn resent_typed_tool_call_of_claude_bills_both_requests() {
    let model = "claude-mythos-preview";
    assert_resend_billed_twice(async || {
        let server = MockServer::start().await;
        let text = json!([{"type": "text", "text": "no tool"}]);
        let tool = json!([{"type": "tool_use", "id": "t", "name": "submit_Answer", "input": {"ok": true}}]);
        let body = |content: &serde_json::Value| {
            let mut body = message_body(model, content, "end_turn");
            body["usage"]["input_tokens"] = json!(100);
            json_ok(&body)
        };
        Mock::given(method("POST"))
            .respond_with(body(&text))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(body(&tool))
            .mount(&server)
            .await;
        (AnyProvider::Claude(provider(&server, model)), server)
    })
    .await;
}

#[tokio::test]
async fn triage_bills_the_call_of_a_tier_that_tracks_usage_per_instance() {
    let server = server_replying(&["ok"]).await;
    let triage = triage_over(openai(server.uri(), "tier"));

    triage.chat(&user("hi")).await.unwrap();
    assert_eq!(explicit(&triage), [100]);
    triage.chat_with_tools(&user("hi"), &[]).await.unwrap();
    assert_eq!(explicit(&triage), [100]);

    let (sink, seen) = recording();
    let metered = triage.metered(sink);
    metered.chat(&user("hi")).await.unwrap();
    metered.chat_with_tools(&user("hi"), &[]).await.unwrap();
    assert_eq!(*seen.lock(), [100, 100]);
}

#[tokio::test]
async fn routed_claude_stream_is_billed() {
    let model = "claude-sonnet-5-6";
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse_response(&[
            json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":model,"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":0}}}),
            json!({"type":"message_stop"}),
        ]))
        .mount(&server)
        .await;
    let claude = || AnyProvider::Claude(provider(&server, model));
    let routed = [
        AnyProvider::Router(Box::new(RouterProvider::new(vec![claude()]))),
        triage_over(claude()),
    ];
    for router in routed {
        let (sink, seen) = recording();
        let metered = router.metered(sink);

        let mut stream = metered.chat_stream(&user("hi")).await.unwrap();
        while stream.next().await.is_some() {}
        drop(stream);

        assert_eq!(*seen.lock(), [10]);
    }
}

#[tokio::test]
async fn resent_structured_call_reports_both_requests() {
    let (sink, seen) = recording();
    let metered = mock_publishing_usage(&["not json", r#"{"ok":true}"#], vec![0, 0]).metered(sink);

    metered.chat_typed::<Answer>(&user("hi")).await.unwrap();

    assert_eq!(*seen.lock(), [100, 100]);
}

#[tokio::test]
async fn single_request_is_reported_once() {
    let (sink, seen) = recording();
    let metered = mock_publishing_usage(&["a", "b"], vec![0, 0]).metered(sink);

    metered.chat(&user("hi")).await.unwrap();
    metered.chat(&user("hi")).await.unwrap();

    assert_eq!(*seen.lock(), [100, 100]);
}

#[tokio::test]
async fn call_cancelled_after_a_billed_attempt_reports_it() {
    let (sink, seen) = recording();
    let metered =
        mock_publishing_usage(&["not json", r#"{"ok":true}"#], vec![1, 5_000]).metered(sink);

    let outcome = tokio::time::timeout(
        Duration::from_millis(300),
        metered.chat_typed::<Answer>(&user("hi")),
    )
    .await;

    assert!(outcome.is_err(), "the resend outlives the timeout");
    assert_eq!(*seen.lock(), [100]);
}

#[tokio::test]
async fn router_cancelled_during_fallback_reports_the_billed_attempt() {
    let (first, second) = (MockServer::start().await, MockServer::start().await);
    Mock::given(method("POST"))
        .respond_with(completion(&serde_json::Value::Null))
        .mount(&first)
        .await;
    Mock::given(method("POST"))
        .respond_with(completion(&"ok".into()).set_delay(Duration::from_secs(5)))
        .mount(&second)
        .await;
    let router = AnyProvider::Router(Box::new(RouterProvider::new(vec![
        openai(first.uri(), "a"),
        openai(second.uri(), "b"),
    ])));
    let (sink, seen) = recording();
    let metered = router.metered(sink);

    let outcome = tokio::time::timeout(Duration::from_millis(800), metered.chat(&user("hi"))).await;

    assert!(outcome.is_err(), "the fallback outlives the timeout");
    assert_eq!(*seen.lock(), [100]);
}

#[tokio::test]
async fn metered_provider_keeps_native_tool_streaming_and_bills_the_stream() {
    let model = "claude-sonnet-5-6";
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse_response(&[
            json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":model,"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":0}}}),
            json!({"type":"message_stop"}),
        ]))
        .mount(&server)
        .await;
    let (sink, seen) = recording();
    let metered = AnyProvider::Claude(provider(&server, model)).metered(sink);

    let mut stream = metered
        .chat_with_tools_stream(&user("hi"), &[])
        .await
        .unwrap();
    while stream.next().await.is_some() {}
    assert!(
        seen.lock().is_empty(),
        "usage is final only when the stream ends"
    );
    drop(stream);

    assert_eq!(*seen.lock(), [10]);
}
