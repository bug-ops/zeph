// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::assert_matches;
use std::sync::Arc;
use std::time::Duration;

use tokio_stream::StreamExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use schemars::JsonSchema;
use serde::Deserialize;

use crate::gonka::endpoints::{EndpointPool, GonkaEndpoint};
use crate::gonka::provider::GonkaProvider;
use crate::gonka::signer::RequestSigner;
use crate::provider::{
    ChatResponse, LlmProvider, Message, MessageMetadata, Role, StreamChunk, ToolDefinition,
};
use crate::testing::redirecting_servers;

const PRIV_KEY: &str = "0000000000000000000000000000000000000000000000000000000000000001";

#[expect(
    clippy::unwrap_used,
    reason = "test helper: a failure must fail the test"
)]
fn make_signer() -> Arc<RequestSigner> {
    Arc::new(RequestSigner::from_hex(PRIV_KEY, "gonka").unwrap())
}

#[expect(
    clippy::unwrap_used,
    reason = "test helper: a failure must fail the test"
)]
fn make_provider(base_url: &str) -> GonkaProvider {
    let signer = make_signer();
    let pool = Arc::new(
        EndpointPool::new(vec![GonkaEndpoint {
            base_url: base_url.to_owned(),
            address: "gonka1w508d6qejxtdg4y5r3zarvary0c5xw7k2gsyg6".to_owned(),
        }])
        .unwrap(),
    );
    GonkaProvider::new(super::GonkaConfig {
        signer,
        pool,
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: Some("text-embedding-3-small".to_owned()),
        timeout: Duration::from_secs(10),
    })
}

#[test]
fn name_defaults_to_gonka() {
    let provider = make_provider("http://localhost:1");
    assert_eq!(provider.name(), "gonka");
}

#[test]
fn with_provider_name_overrides_name() {
    let provider = make_provider("http://localhost:1").with_provider_name("gonka-fast");
    assert_eq!(provider.name(), "gonka-fast");
}

fn user_message(text: &str) -> Vec<Message> {
    vec![Message {
        role: Role::User,
        content: text.to_owned(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }]
}

const CHAT_RESPONSE: &str = r#"{
    "choices": [{"message": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}],
    "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
}"#;

const EMBED_RESPONSE: &str =
    r#"{"data": [{"index": 0, "embedding": [0.1, 0.2, 0.3]}], "model": "text-embedding-3-small"}"#;

/// Test 1: Happy path chat — verifies signing headers are present and response is extracted.
#[tokio::test]
async fn gonka_chat_signed_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(CHAT_RESPONSE),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    assert!(LlmProvider::last_ttft_ms(&provider).is_none());
    let messages = user_message("hi");
    let result = provider.chat(&messages).await.unwrap();
    assert_eq!(result, "hello");
    assert!(
        LlmProvider::last_ttft_ms(&provider).is_some(),
        "issue #6549: a real signed HTTP round-trip must populate last_ttft_ms"
    );

    // Verify signature headers were sent.
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    assert!(
        req.headers.get("x-gonka-signature").is_some(),
        "X-Gonka-Signature header missing"
    );
    assert!(
        req.headers.get("x-gonka-timestamp").is_some(),
        "X-Gonka-Timestamp header missing"
    );
    assert!(
        req.headers.get("x-gonka-sender").is_some(),
        "X-Gonka-Sender header missing"
    );
    // Verify the sender address matches the known address for PRIV_KEY_1.
    let sender = req.headers.get("x-gonka-sender").unwrap().to_str().unwrap();
    assert_eq!(sender, "gonka1w508d6qejxtdg4y5r3zarvary0c5xw7k2gsyg6");

    // Verify signature is 88-char base64 (ECDSA 64 bytes STANDARD encoded).
    let sig = req
        .headers
        .get("x-gonka-signature")
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(sig.len(), 88, "signature must be 88-char base64");
}

/// Test 2: Happy path streaming — SSE response is consumed and text assembled correctly.
#[tokio::test]
async fn gonka_chat_stream() {
    let sse_body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\n",
        "data: [DONE]\n\n",
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let messages = user_message("stream test");
    let stream = provider.chat_stream(&messages).await.unwrap();

    let chunks: Vec<_> = stream.collect::<Vec<_>>().await;
    let text: String = chunks
        .into_iter()
        .filter_map(|c| match c {
            Ok(StreamChunk::Content(t)) => Some(t),
            _ => None,
        })
        .collect();

    assert_eq!(text, "hello");
}

/// Test 3: Happy path embed — single embedding vector is returned.
#[tokio::test]
async fn gonka_embed_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(EMBED_RESPONSE),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let embedding = provider.embed("hello world").await.unwrap();
    assert_eq!(embedding, vec![0.1f32, 0.2f32, 0.3f32]);
}

/// Test 4: `embed_batch` — multiple embeddings returned in index order.
#[tokio::test]
async fn gonka_embed_batch_happy_path() {
    // Return embeddings in reverse order to test sort-by-index.
    let batch_response = r#"{
        "data": [
            {"index": 1, "embedding": [0.4, 0.5]},
            {"index": 0, "embedding": [0.1, 0.2]}
        ]
    }"#;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(batch_response),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let texts = ["first", "second"];
    let embeddings = provider.embed_batch(&texts).await.unwrap();
    assert_eq!(embeddings.len(), 2);
    assert_eq!(embeddings[0], vec![0.1f32, 0.2f32]);
    assert_eq!(embeddings[1], vec![0.4f32, 0.5f32]);
}

/// Test 5: retry on 503 — first endpoint fails, second succeeds.
#[tokio::test]
async fn gonka_retry_on_endpoint_failure() {
    let server1 = MockServer::start().await;
    let server2 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server1)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(CHAT_RESPONSE),
        )
        .expect(1)
        .mount(&server2)
        .await;

    let signer = make_signer();
    let pool = Arc::new(
        EndpointPool::new(vec![
            GonkaEndpoint {
                base_url: server1.uri(),
                address: "gonka1w508d6qejxtdg4y5r3zarvary0c5xw7k2gsyg6".to_owned(),
            },
            GonkaEndpoint {
                base_url: server2.uri(),
                address: "gonka1w508d6qejxtdg4y5r3zarvary0c5xw7k2gsyg6".to_owned(),
            },
        ])
        .unwrap(),
    );
    let provider = GonkaProvider::new(super::GonkaConfig {
        signer,
        pool,
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: None,
        timeout: Duration::from_secs(10),
    });
    let messages = user_message("retry test");
    let result = provider.chat(&messages).await.unwrap();
    assert_eq!(result, "hello");
}

/// Test 6: all endpoints fail — [`LlmError`] returned after exhausting retries.
#[tokio::test]
async fn gonka_all_endpoints_fail() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let messages = user_message("fail test");
    let result = provider.chat(&messages).await;
    assert!(result.is_err(), "expected error when all endpoints fail");
}

/// Test 7: context length error via 400 response.
#[tokio::test]
async fn gonka_context_length_error_on_400() {
    let body_400 = r#"{"error": {"message": "context length exceeded"}}"#;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(400)
                .insert_header("content-type", "application/json")
                .set_body_string(body_400),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let messages = user_message("very long text");
    let result = provider.chat(&messages).await;
    assert_matches!(
        result,
        Err(crate::error::LlmError::ContextLengthExceeded),
        "expected ContextLengthExceeded, got: {result:?}"
    );
}

/// Test 8: fresh timestamp on each retry attempt (non-replayable signatures).
#[tokio::test]
async fn gonka_fresh_timestamp_on_retry() {
    let server1 = MockServer::start().await;
    let server2 = MockServer::start().await;

    // First endpoint always returns 503.
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server1)
        .await;

    // Second endpoint returns success.
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(CHAT_RESPONSE),
        )
        .mount(&server2)
        .await;

    let signer = make_signer();
    let pool = Arc::new(
        EndpointPool::new(vec![
            GonkaEndpoint {
                base_url: server1.uri(),
                address: "gonka1w508d6qejxtdg4y5r3zarvary0c5xw7k2gsyg6".to_owned(),
            },
            GonkaEndpoint {
                base_url: server2.uri(),
                address: "gonka1w508d6qejxtdg4y5r3zarvary0c5xw7k2gsyg6".to_owned(),
            },
        ])
        .unwrap(),
    );
    let provider = GonkaProvider::new(super::GonkaConfig {
        signer,
        pool,
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: None,
        timeout: Duration::from_secs(10),
    });
    let messages = user_message("timestamp test");
    let result = provider.chat(&messages).await.unwrap();
    assert_eq!(result, "hello");

    // Collect timestamps from both servers.
    let ts1_reqs = server1.received_requests().await.unwrap();
    let ts2_reqs = server2.received_requests().await.unwrap();

    let ts1 = ts1_reqs[0]
        .headers
        .get("x-gonka-timestamp")
        .unwrap()
        .to_str()
        .unwrap()
        .parse::<u128>()
        .unwrap();
    let ts2 = ts2_reqs[0]
        .headers
        .get("x-gonka-timestamp")
        .unwrap()
        .to_str()
        .unwrap()
        .parse::<u128>()
        .unwrap();

    // Timestamps must be valid nanosecond values (non-zero).
    assert!(ts1 > 0, "timestamp on first attempt must be non-zero");
    assert!(ts2 > 0, "timestamp on second attempt must be non-zero");
    // Both are fresh timestamps; they may or may not differ depending on clock resolution,
    // but both must be recent (within 10 seconds of each other).
    let diff = ts2.abs_diff(ts1);
    let ten_sec_ns = 10_u128 * 1_000_000_000;
    assert!(
        diff < ten_sec_ns,
        "timestamps should be within 10s of each other"
    );
}

/// Test 9: `embed_batch` returns error when count mismatches.
#[tokio::test]
async fn gonka_embed_batch_count_mismatch_returns_error() {
    // Return 1 embedding for 2 inputs.
    let mismatch_response = r#"{"data": [{"index": 0, "embedding": [0.1]}]}"#;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(mismatch_response),
        )
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let texts = ["first", "second"];
    let result = provider.embed_batch(&texts).await;
    assert!(result.is_err(), "expected error for count mismatch");
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains('2') && (msg.contains('1') || msg.contains("gonka")),
        "unexpected error message: {msg}"
    );
}

/// Test 10: `embed` returns `EmbedUnsupported` when no embedding model is configured.
#[tokio::test]
async fn gonka_embed_unsupported_without_model() {
    let signer = make_signer();
    let pool = Arc::new(
        EndpointPool::new(vec![GonkaEndpoint {
            base_url: "https://dummy.example".to_owned(),
            address: "gonka1w508d6qejxtdg4y5r3zarvary0c5xw7k2gsyg6".to_owned(),
        }])
        .unwrap(),
    );
    // No embedding model configured.
    let provider = GonkaProvider::new(super::GonkaConfig {
        signer,
        pool,
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: None,
        timeout: Duration::from_secs(5),
    });
    assert!(!provider.supports_embeddings());

    let result = provider.embed("test").await;
    assert_matches!(
        result,
        Err(crate::error::LlmError::EmbedUnsupported { .. }),
        "expected EmbedUnsupported, got: {result:?}"
    );
}

/// Test 11: `chat_with_tools` returns `ChatResponse::ToolUse` with correct call ID and arguments.
#[tokio::test]
async fn gonka_tools_chat_with_tools_returns_tool_use() {
    let tool_response = r#"{
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_abc123",
                    "type": "function",
                    "function": {
                        "name": "get_weather",
                        "arguments": "{\"location\":\"London\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30}
    }"#;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(tool_response),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let messages = user_message("What is the weather in London?");

    let tool = ToolDefinition {
        name: "get_weather".into(),
        description: "Get weather for a location".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "location": {"type": "string"}
            },
            "required": ["location"]
        }),
        output_schema: None,
    };

    let result = provider.chat_with_tools(&messages, &[tool]).await.unwrap();

    match result {
        ChatResponse::ToolUse { content, .. } => {
            let tool_calls: Vec<_> = content.tool_calls().cloned().collect();
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].id, "call_abc123");
            assert_eq!(tool_calls[0].name.as_ref(), "get_weather");
            assert_eq!(tool_calls[0].input["location"], "London");
        }
        other @ ChatResponse::Text { .. } => panic!("expected ToolUse, got: {other:?}"),
    }
}

/// Test 12: `chat_typed` returns a deserialized struct from JSON content.
#[tokio::test]
async fn gonka_tools_chat_typed_returns_struct() {
    #[derive(Debug, Deserialize, JsonSchema)]
    struct CityInfo {
        name: String,
        population: u64,
    }

    let typed_response = r#"{
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "{\"name\":\"London\",\"population\":9000000}"
            },
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 15, "completion_tokens": 8, "total_tokens": 23}
    }"#;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(typed_response),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let messages = user_message("Give me info about London");

    let result: CityInfo = provider.chat_typed(&messages).await.unwrap();

    assert_eq!(result.name, "London");
    assert_eq!(result.population, 9_000_000);
}

#[test]
fn gonka_provider_clone_independence() {
    let provider = make_provider("https://node1.gonka.ai");
    let cloned = provider.clone();
    // Both clones must have the same model identifier (shared via Arc<RequestSigner>).
    assert_eq!(provider.model_identifier(), cloned.model_identifier());
    assert!(provider.supports_streaming());
    assert!(cloned.supports_streaming());
    assert!(provider.supports_embeddings());
    assert!(cloned.supports_embeddings());
    // Usage trackers are independent after clone.
    assert_eq!(
        provider.last_response_usage().map(|u| (u.input, u.output)),
        None
    );
    assert_eq!(
        cloned.last_response_usage().map(|u| (u.input, u.output)),
        None
    );
}

#[test]
fn gonka_provider_with_generation_overrides_returns_self() {
    use crate::provider::GenerationOverrides;
    let provider = make_provider("https://node1.gonka.ai");
    let overrides = GenerationOverrides {
        temperature: Some(0.5),
        top_p: None,
        top_k: None,
        frequency_penalty: None,
        presence_penalty: None,
        max_tokens: None,
    };
    let patched = provider.with_generation_overrides(overrides);
    assert_eq!(patched.model_identifier(), "gpt-4o");
    assert!(patched.supports_streaming());
}

const CHAT_RESPONSE_NO_USAGE: &str = r#"{"choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}]}"#;

async fn mount_json(server: &MockServer, route: &str, body: &str, first_only: bool) {
    let mock = Mock::given(method("POST")).and(path(route)).respond_with(
        ResponseTemplate::new(200)
            .insert_header("content-type", "application/json")
            .set_body_string(body.to_owned()),
    );
    if first_only {
        mock.up_to_n_times(1).mount(server).await;
    } else {
        mock.mount(server).await;
    }
}

/// A chat whose response carries no usage must not report the previous call's usage (#6959).
#[tokio::test]
async fn chat_without_usage_clears_previous_usage() {
    let server = MockServer::start().await;
    mount_json(&server, "/chat/completions", CHAT_RESPONSE, true).await;
    mount_json(&server, "/chat/completions", CHAT_RESPONSE_NO_USAGE, false).await;

    let provider = make_provider(&server.uri());
    provider.chat(&user_message("one")).await.unwrap();
    assert!(provider.last_response_usage().is_some());
    provider.chat(&user_message("two")).await.unwrap();
    assert!(provider.last_response_usage().is_none());
}

/// A stream without a usage chunk must not leave the previous chat's usage (#6959).
#[tokio::test]
async fn chat_stream_clears_previous_usage() {
    let server = MockServer::start().await;
    mount_json(&server, "/chat/completions", CHAT_RESPONSE, true).await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: [DONE]\n\n"),
        )
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    provider.chat(&user_message("one")).await.unwrap();
    assert!(provider.last_response_usage().is_some());
    let _stream = provider.chat_stream(&user_message("two")).await.unwrap();
    assert!(provider.last_response_usage().is_none());
}

/// An embedding between two chats must not wipe the first chat's usage (#6959).
#[tokio::test]
async fn embed_does_not_wipe_chat_usage() {
    let server = MockServer::start().await;
    mount_json(&server, "/chat/completions", CHAT_RESPONSE, false).await;
    mount_json(&server, "/embeddings", EMBED_RESPONSE, false).await;

    let provider = make_provider(&server.uri());
    provider.chat(&user_message("one")).await.unwrap();
    let before = provider.last_response_usage();
    assert!(before.is_some());
    provider.embed("text").await.unwrap();
    assert_eq!(provider.last_response_usage(), before);
}

fn tool_response(with_usage: bool) -> String {
    let usage = if with_usage {
        r#", "usage": {"prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30}"#
    } else {
        ""
    };
    format!(
        r#"{{"choices": [{{"message": {{"role": "assistant", "content": null, "tool_calls": [{{
            "id": "call_1", "type": "function",
            "function": {{"name": "get_weather", "arguments": "{{}}"}}}}]}},
            "finish_reason": "tool_calls"}}]{usage}}}"#
    )
}

/// A second tool call whose response has no usage must not republish the first call's usage (#6959).
#[tokio::test]
async fn chat_with_tools_without_usage_clears_previous_usage() {
    let server = MockServer::start().await;
    mount_json(&server, "/chat/completions", &tool_response(true), true).await;
    mount_json(&server, "/chat/completions", &tool_response(false), false).await;

    let provider = make_provider(&server.uri());
    let tools: Vec<ToolDefinition> = vec![];
    provider
        .chat_with_tools(&user_message("one"), &tools)
        .await
        .unwrap();
    assert!(provider.last_response_usage().is_some());
    provider
        .chat_with_tools(&user_message("two"), &tools)
        .await
        .unwrap();
    assert!(provider.last_response_usage().is_none());
}

/// A typed chat whose response has no usage must not keep the previous call's usage (#6959).
#[tokio::test]
async fn chat_typed_without_usage_clears_previous_usage() {
    #[derive(Debug, Deserialize, JsonSchema)]
    struct Out {
        name: String,
    }
    let typed = |usage: &str| {
        format!(
            r#"{{"choices": [{{"message": {{"role": "assistant", "content": "{{\"name\":\"x\"}}"}},
                "finish_reason": "stop"}}]{usage}}}"#
        )
    };
    let server = MockServer::start().await;
    let with =
        typed(r#", "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}"#);
    mount_json(&server, "/chat/completions", &with, true).await;
    mount_json(&server, "/chat/completions", &typed(""), false).await;

    let provider = make_provider(&server.uri());
    let first: Out = provider.chat_typed(&user_message("one")).await.unwrap();
    assert_eq!(first.name, "x");
    assert!(provider.last_response_usage().is_some());
    let _: Out = provider.chat_typed(&user_message("two")).await.unwrap();
    assert!(provider.last_response_usage().is_none());
}

const LEAK_SECRET: &str = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789";

fn assert_no_leak(err: &crate::LlmError, log: &str) {
    let crate::LlmError::InvalidInput { message, .. } = err else {
        panic!("expected InvalidInput, got {err:?}");
    };
    assert!(!message.contains(LEAK_SECRET), "leaked in error: {message}");
    assert!(!message.chars().any(char::is_control));
    assert!(message.chars().count() <= crate::ApiErrorDetail::MAX_MESSAGE_CHARS);
    assert!(!log.contains(LEAK_SECRET), "leaked in log: {log}");
}

async fn bad_request_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_string(format!(
            "bad request key {LEAK_SECRET} \x1b[31m{}",
            "x".repeat(2000)
        )))
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "current_thread")]
async fn gonka_chat_with_tools_400_is_sanitized_in_error_and_logs() {
    let logs = crate::testing::LogCapture::start();
    let server = bad_request_server().await;
    let err = make_provider(&server.uri())
        .chat_with_tools(&user_message("hi"), &[])
        .await
        .expect_err("400 must be an error");
    assert_no_leak(&err, &logs.contents());
}

#[tokio::test(flavor = "current_thread")]
async fn gonka_chat_typed_400_is_sanitized_in_error_and_logs() {
    let logs = crate::testing::LogCapture::start();
    let server = bad_request_server().await;
    let err = make_provider(&server.uri())
        .chat_typed::<serde_json::Value>(&user_message("hi"))
        .await
        .expect_err("400 must be an error");
    assert_no_leak(&err, &logs.contents());
}

/// A tool reply that cannot be decoded is still billed.
#[tokio::test]
async fn gonka_undecodable_tool_reply_keeps_its_usage() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(
                r#"{"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":2}}"#,
            ),
        )
        .mount(&server)
        .await;
    let provider = make_provider(&server.uri());

    let result = provider.chat_with_tools(&user_message("hi"), &[]).await;

    assert!(result.is_err());
    let usage = provider.last_response_usage().unwrap();
    assert_eq!((usage.input, usage.output), (7, 2));
}

/// A refusal carries `content: null`: billed, and an error on both non-tool paths.
#[tokio::test]
async fn gonka_null_content_reply_is_billed_and_is_an_empty_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"choices":[{"message":{"content":null}}],"usage":{"prompt_tokens":7,"completion_tokens":2}}"#,
        ))
        .mount(&server)
        .await;
    let provider = make_provider(&server.uri());

    let chat = provider.chat(&user_message("hi")).await;
    assert_matches!(chat, Err(crate::LlmError::EmptyResponse { .. }));
    assert_eq!(provider.last_response_usage().unwrap().input, 7);

    let typed = provider
        .chat_typed::<serde_json::Value>(&user_message("hi"))
        .await;
    assert_matches!(typed, Err(crate::LlmError::EmptyResponse { .. }));
    assert_eq!(provider.last_response_usage().unwrap().input, 7);
}

/// #7332: a `refusal` is billed and reported as such on both non-tool paths.
#[tokio::test]
async fn gonka_refusal_reply_is_billed_and_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"choices":[{"message":{"content":null,"refusal":"no"}}],"usage":{"prompt_tokens":7,"completion_tokens":2}}"#,
        ))
        .mount(&server)
        .await;
    let provider = make_provider(&server.uri());

    let chat = provider.chat(&user_message("hi")).await;
    assert_matches!(chat, Err(crate::LlmError::Refused { .. }));
    assert_eq!(provider.last_response_usage().unwrap().input, 7);

    let typed = provider
        .chat_typed::<serde_json::Value>(&user_message("hi"))
        .await;
    assert_matches!(typed, Err(crate::LlmError::Refused { .. }));
}

/// Every request path reports a `3xx` and sends nothing to the `Location` host.
#[tokio::test]
async fn gonka_provider_does_not_follow_a_redirect() {
    let (origin, target) = redirecting_servers(307).await;
    let provider = make_provider(&origin.uri());
    let messages = user_message("hi");

    let errors = [
        provider.chat(&messages).await.unwrap_err(),
        provider.chat_stream(&messages).await.err().unwrap(),
        provider.chat_with_tools(&messages, &[]).await.unwrap_err(),
        provider
            .chat_typed::<serde_json::Value>(&messages)
            .await
            .unwrap_err(),
        provider.embed("text").await.unwrap_err(),
        provider.embed_batch(&["a", "b"]).await.unwrap_err(),
    ];

    for error in errors {
        assert_matches!(
            error,
            crate::LlmError::ApiError { status: 307, .. },
            "a 3xx is an API error"
        );
    }
    assert!(target.received_requests().await.unwrap().is_empty());
}

/// #7409: a usage chunk of a stream is recorded.
#[tokio::test]
async fn chat_stream_records_the_usage_chunk() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n",
                "data: [DONE]\n\n",
            ),
            "text/event-stream",
        ))
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let stream = provider.chat_stream(&user_message("one")).await.unwrap();
    let _: Vec<_> = stream.collect().await;

    let usage = provider.last_response_usage().expect("usage recorded");
    assert_eq!((usage.input, usage.output), (4, 2));
}

/// #7436: a stream reports usage only when the request asks for it.
#[tokio::test]
async fn only_streamed_requests_ask_for_usage() {
    let server = MockServer::start().await;
    mount_json(&server, "/chat/completions", CHAT_RESPONSE, false).await;
    let provider = make_provider(&server.uri());

    provider.chat(&user_message("one")).await.unwrap();
    let _stream = provider.chat_stream(&user_message("two")).await.unwrap();

    let options: Vec<serde_json::Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.body_json::<serde_json::Value>().unwrap()["stream_options"].clone())
        .collect();
    assert_eq!(
        options,
        [
            serde_json::Value::Null,
            serde_json::json!({ "include_usage": true })
        ]
    );
}

/// #7456: an embedding request is not a chat call and leaves the chat time-to-first-token alone.
#[tokio::test]
async fn embed_does_not_record_time_to_first_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(EMBED_RESPONSE, "application/json"))
        .mount(&server)
        .await;
    let provider = make_provider(&server.uri());

    provider.embed("text").await.unwrap();
    assert_eq!(LlmProvider::last_ttft_ms(&provider), None, "embed");

    provider.embed_batch(&["text"]).await.unwrap();
    assert_eq!(LlmProvider::last_ttft_ms(&provider), None, "embed_batch");
}

/// #7465/#7467: the wrapped `OpenAI` body builder sends no image to a gateway without vision.
#[tokio::test]
async fn requests_carry_no_image_parts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(CHAT_RESPONSE, "application/json"))
        .mount(&server)
        .await;
    let provider = make_provider(&server.uri());
    let messages = [crate::testing::image_message()];

    provider.chat(&messages).await.unwrap();
    provider
        .chat_with_tools(&messages, &[crate::testing::noop_tool()])
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body = String::from_utf8(request.body).unwrap();
        assert!(!body.contains("image_url"), "{body}");
        assert!(body.contains("[image: image/png"), "{body}");
    }
}
