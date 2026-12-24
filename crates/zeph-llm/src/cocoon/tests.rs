// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;
use std::time::Duration;

use tokio_stream::StreamExt;
use wiremock::matchers::{header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::cocoon::client::CocoonClient;
use crate::cocoon::provider::CocoonProvider;
use crate::cocoon::stt::CocoonSttProvider;
use crate::provider::{
    ImageData, LlmProvider, Message, MessageMetadata, MessagePart, Role, StreamChunk,
};
use crate::stt::SpeechToText as _;
use crate::testing::redirecting_servers;
use std::assert_matches;

fn make_client(base_url: &str, access_hash: Option<String>) -> Arc<CocoonClient> {
    Arc::new(CocoonClient::new(
        base_url,
        access_hash,
        Duration::from_secs(5),
    ))
}

fn make_provider(base_url: &str) -> CocoonProvider {
    CocoonProvider::new(
        "Qwen/Qwen3-0.6B",
        4096,
        Some("embed-model".into()),
        make_client(base_url, None),
    )
}

#[test]
fn name_defaults_to_cocoon() {
    let provider = make_provider("http://localhost:10000");
    assert_eq!(provider.name(), "cocoon");
}

#[test]
fn with_provider_name_overrides_name() {
    let provider = make_provider("http://localhost:10000").with_provider_name("cocoon-local");
    assert_eq!(provider.name(), "cocoon-local");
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
    r#"{"data": [{"index": 0, "embedding": [0.1, 0.2, 0.3]}], "model": "embed-model"}"#;

/// Test 1: health check success — parses `CocoonHealth` from `/stats` JSON.
#[tokio::test]
async fn cocoon_health_check_success() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/stats"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(r#"{"proxy_connected":true,"worker_count":3}"#),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = make_client(&server.uri(), None);
    let health = client.health_check().await.unwrap();
    assert!(health.proxy_connected);
    assert_eq!(health.worker_count, 3);
}

/// Test 2: health check unavailable — returns `LlmError::Unavailable` on connection refused.
#[tokio::test]
async fn cocoon_health_check_unavailable() {
    let client = make_client("http://127.0.0.1:1", None);
    let result = client.health_check().await;
    assert!(result.is_err());
}

/// Test 4: `list_models` parses `/v1/models` response.
#[tokio::test]
async fn cocoon_list_models_parses_response() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(r#"{"data":[{"id":"Qwen/Qwen3-0.6B"},{"id":"Qwen/Qwen3-1.7B"}]}"#),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = make_client(&server.uri(), None);
    let models = client.list_models().await.unwrap();
    assert_eq!(models, vec!["Qwen/Qwen3-0.6B", "Qwen/Qwen3-1.7B"]);
}

/// Test 5: post with access hash attaches `X-Access-Hash` header.
#[tokio::test]
async fn cocoon_post_with_access_hash() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header_exists("x-access-hash"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(CHAT_RESPONSE),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = make_client(&server.uri(), Some("test-hash-value".into()));
    let result = client
        .post("/v1/chat/completions", b"{\"messages\":[]}", None, None)
        .await;
    assert!(result.is_ok());
}

/// Test 6: post without access hash omits `X-Access-Hash` header.
#[tokio::test]
async fn cocoon_post_without_access_hash() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(CHAT_RESPONSE),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = make_client(&server.uri(), None);
    let result = client
        .post("/v1/chat/completions", b"{\"messages\":[]}", None, None)
        .await;
    assert!(result.is_ok());
    let reqs = server.received_requests().await.unwrap();
    assert!(
        reqs[0].headers.get("x-access-hash").is_none(),
        "X-Access-Hash must not be present when access_hash is None"
    );
}

/// Regression test for #5693: a transient 503 from the sidecar is retried and the
/// request succeeds on the next attempt, instead of failing the whole call immediately.
/// Modeled on `gonka_retry_on_endpoint_failure` in `gonka/tests.rs`.
#[tokio::test]
async fn cocoon_retry_on_transient_503_then_succeeds() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(CHAT_RESPONSE),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let result = provider.chat(&user_message("retry test")).await;
    assert!(
        result.is_ok(),
        "expected success after retry, got: {result:?}"
    );
    assert_eq!(result.unwrap(), "hello");
}

/// Regression test for #5693: once retries against a persistently unavailable sidecar
/// are exhausted, the call surfaces `LlmError::Unavailable` (per #5695's classification —
/// the last-seen status before exhaustion was 503) instead of hanging or failing on the
/// very first 503.
#[tokio::test]
async fn cocoon_retry_exhausted_returns_unavailable() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "0"))
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let result = provider.chat(&user_message("fail test")).await;
    assert_matches!(
        result,
        Err(crate::error::LlmError::Unavailable),
        "expected Unavailable after exhausting retries, got: {result:?}"
    );
}

/// Regression test for #5693: `post_multipart` also retries a transient 503, rebuilding
/// the (non-cloneable) `Form` once per attempt via the `build_form` closure.
#[tokio::test]
async fn cocoon_post_multipart_retries_and_rebuilds_form() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(r#"{"text":"hello"}"#),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = make_client(&server.uri(), None);
    let build_calls = std::sync::atomic::AtomicU32::new(0);
    let result = client
        .post_multipart("/v1/audio/transcriptions", None, || {
            build_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(reqwest::multipart::Form::new().text("model", "whisper-1"))
        })
        .await;

    assert!(
        result.is_ok(),
        "expected success after retry, got: {result:?}"
    );
    assert_eq!(
        build_calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "build_form must be invoked once per attempt"
    );
}

/// Test 7: chat happy path — returns extracted content from 200 response.
#[tokio::test]
async fn cocoon_chat_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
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
    let result = provider.chat(&user_message("hi")).await.unwrap();
    assert_eq!(result, "hello");
    assert!(
        LlmProvider::last_ttft_ms(&provider).is_some(),
        "issue #6549: a real HTTP round-trip must populate last_ttft_ms via CocoonClient::post"
    );
}

/// Test 8: `chat_stream` happy path — assembles SSE chunks into full text.
#[tokio::test]
async fn cocoon_chat_stream_happy_path() {
    let sse_body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\n",
        "data: [DONE]\n\n",
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let stream = provider.chat_stream(&user_message("stream")).await.unwrap();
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

/// Test 9: embed happy path — returns embedding vector from 200 response.
#[tokio::test]
async fn cocoon_embed_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(EMBED_RESPONSE),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let embedding = provider.embed("hello").await.unwrap();
    assert_eq!(embedding, vec![0.1f32, 0.2f32, 0.3f32]);
}

/// Test 10: embed returns `EmbedUnsupported` on 404.
#[tokio::test]
async fn cocoon_embed_returns_unsupported_on_404() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let err = provider.embed("test").await.unwrap_err();
    assert_matches!(
        err,
        crate::error::LlmError::EmbedUnsupported { .. },
        "expected EmbedUnsupported, got: {err:?}"
    );
}

/// Test 11: embed returns `EmbedUnsupported` when no embedding model configured.
#[tokio::test]
async fn cocoon_embed_unsupported_without_model() {
    let server = MockServer::start().await;
    let provider = CocoonProvider::new(
        "Qwen/Qwen3-0.6B",
        4096,
        None, // no embedding model
        make_client(&server.uri(), None),
    );
    let err = provider.embed("test").await.unwrap_err();
    assert_matches!(err, crate::error::LlmError::EmbedUnsupported { .. });
}

/// Test 12: `embed_batch` happy path — sorts by index and returns correct vectors.
#[tokio::test]
async fn cocoon_embed_batch_happy_path() {
    let batch_response = r#"{
        "data": [
            {"index": 1, "embedding": [0.4, 0.5]},
            {"index": 0, "embedding": [0.1, 0.2]}
        ]
    }"#;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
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

/// Test 13: `embed_batch` count mismatch returns error.
#[tokio::test]
async fn cocoon_embed_batch_count_mismatch() {
    let mismatch_response = r#"{"data": [{"index": 0, "embedding": [0.1, 0.2]}]}"#;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(mismatch_response),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let texts = ["first", "second", "third"];
    let err = provider.embed_batch(&texts).await.unwrap_err();
    assert_matches!(
        err,
        crate::error::LlmError::Other(_),
        "expected Other error on count mismatch, got: {err:?}"
    );
}

/// Test 14: chat returns `ContextLengthExceeded` on 400 with context error body.
#[tokio::test]
async fn cocoon_chat_context_length_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(400)
                .insert_header("content-type", "application/json")
                .set_body_string(
                    r#"{"error":{"message":"context_length_exceeded: maximum context length"}}"#,
                ),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let err = provider
        .chat(&user_message("long input"))
        .await
        .unwrap_err();
    assert_matches!(
        err,
        crate::error::LlmError::ContextLengthExceeded,
        "expected ContextLengthExceeded, got: {err:?}"
    );
}

/// Test 17: clone independence — clone has independent `UsageTracker`, shares `Arc<CocoonClient>`.
#[test]
fn cocoon_provider_clone_independence() {
    let server_uri = "http://localhost:10000";
    let provider = make_provider(server_uri);
    let cloned = provider.clone();
    assert_eq!(provider.name(), cloned.name());
    assert_eq!(provider.model_identifier(), cloned.model_identifier());
    assert!(provider.supports_streaming());
    assert!(cloned.supports_streaming());
}

/// Test 18: `with_generation_overrides` preserves model identifier.
#[test]
fn cocoon_provider_with_generation_overrides() {
    let provider = make_provider("http://localhost:10000");
    let model_before = provider.model_identifier().to_owned();
    let overrides = crate::provider::GenerationOverrides {
        temperature: Some(0.5),
        top_p: None,
        top_k: None,
        frequency_penalty: None,
        presence_penalty: None,
        max_tokens: None,
    };
    let patched = provider.with_generation_overrides(overrides);
    assert_eq!(patched.model_identifier(), model_before);
}

/// Test 19: chat returns `ApiError` on 500 response.
#[tokio::test]
async fn cocoon_api_error_on_5xx() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(500)
                .insert_header("x-should-retry", "false")
                .set_body_string("internal error"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let err = provider.chat(&user_message("test")).await.unwrap_err();
    assert_matches!(
        err,
        crate::error::LlmError::ApiError { status: 500, .. },
        "expected ApiError(500), got: {err:?}"
    );
}

/// Test 20: health check ignores unknown fields in `/stats` JSON.
#[tokio::test]
async fn cocoon_health_check_unknown_fields_ignored() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/stats"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(
                    r#"{"proxy_connected":false,"worker_count":0,"unknown_field":"value","version":"1.2.3"}"#,
                ),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = make_client(&server.uri(), None);
    let health = client.health_check().await.unwrap();
    assert!(!health.proxy_connected);
    assert_eq!(health.worker_count, 0);
}

/// MINOR-2: Debug output must not expose the raw access hash value.
#[test]
fn cocoon_client_debug_redacts_access_hash() {
    let secret_hash = "super-secret-access-hash-12345";
    let client = CocoonClient::new(
        "http://localhost:10000",
        Some(secret_hash.to_owned()),
        Duration::from_secs(30),
    );
    let debug_output = format!("{client:?}");
    assert!(
        !debug_output.contains(secret_hash),
        "Debug output must not contain the raw access hash; got: {debug_output}"
    );
    assert!(
        debug_output.contains("redacted"),
        "Debug output must indicate the hash is redacted; got: {debug_output}"
    );
}

/// Malformed JSON from sidecar on 200 returns a parse error.
#[tokio::test]
async fn cocoon_malformed_json_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string("not valid json {{{"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = make_provider(&server.uri());
    let err = provider.chat(&user_message("test")).await.unwrap_err();
    assert_matches!(
        err,
        crate::error::LlmError::Json(_),
        "expected Json parse error, got: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Redirect handling
// ---------------------------------------------------------------------------

fn assert_redirect_status(error: &crate::error::LlmError) {
    assert_matches!(
        error,
        crate::error::LlmError::ApiError { status: 307, .. },
        "a 3xx is an API error"
    );
}

/// Every provider path reports a `3xx` and sends nothing to the `Location` host.
#[tokio::test]
async fn cocoon_provider_does_not_follow_a_redirect() {
    let (origin, target) = redirecting_servers(307).await;
    let provider = CocoonProvider::new(
        "Qwen/Qwen3-0.6B",
        4096,
        Some("embed-model".into()),
        make_client(&origin.uri(), Some("access-hash".into())),
    );
    let messages = user_message("hi");

    assert_redirect_status(&provider.chat(&messages).await.unwrap_err());
    assert_redirect_status(&provider.chat_stream(&messages).await.err().unwrap());
    assert_redirect_status(&provider.chat_with_tools(&messages, &[]).await.unwrap_err());
    assert_redirect_status(
        &provider
            .chat_typed::<serde_json::Value>(&messages)
            .await
            .unwrap_err(),
    );
    assert_redirect_status(&provider.embed("text").await.unwrap_err());
    assert_redirect_status(&provider.embed_batch(&["a", "b"]).await.unwrap_err());

    assert!(target.received_requests().await.unwrap().is_empty());
}

/// The sidecar `GET` endpoints report a `3xx` instead of parsing its body.
#[tokio::test]
async fn cocoon_client_get_endpoints_do_not_follow_a_redirect() {
    let (origin, target) = redirecting_servers(307).await;
    let client = make_client(&origin.uri(), Some("access-hash".into()));

    assert_redirect_status(&client.health_check().await.unwrap_err());
    assert_redirect_status(&client.list_models().await.unwrap_err());

    assert!(target.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn cocoon_stt_does_not_follow_a_redirect() {
    // A multipart body cannot be replayed, so only a method-changing status is followable.
    let (origin, target) = redirecting_servers(302).await;
    let stt = CocoonSttProvider::new(
        "whisper-1",
        make_client(&origin.uri(), Some("access-hash".into())),
    );

    let error = stt.transcribe(b"audio", None).await.unwrap_err();

    assert_matches!(
        &error,
        crate::error::LlmError::TranscriptionFailed(message) if message.starts_with("302"),
        "got: {error:?}"
    );
    assert!(target.received_requests().await.unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Live integration tests — require a running Cocoon sidecar
// ---------------------------------------------------------------------------

mod integration {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio_stream::StreamExt as _;

    use crate::cocoon::client::CocoonClient;
    use crate::cocoon::provider::CocoonProvider;
    use crate::provider::{
        ChatResponse, LlmProvider, Message, MessageMetadata, Role, ToolDefinition,
    };

    fn cocoon_test_url() -> Option<String> {
        std::env::var("COCOON_TEST_URL").ok()
    }

    fn live_client(url: &str) -> Arc<CocoonClient> {
        Arc::new(CocoonClient::new(url, None, Duration::from_secs(30)))
    }

    fn live_provider(url: &str) -> CocoonProvider {
        CocoonProvider::new("Qwen/Qwen3-0.6B", 4096, None, live_client(url))
    }

    fn user_msg(text: &str) -> Vec<Message> {
        vec![Message {
            role: Role::User,
            content: text.to_owned(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        }]
    }

    #[tokio::test]
    #[ignore = "requires running Cocoon sidecar (COCOON_TEST_URL)"]
    async fn test_health_check() {
        let Some(url) = cocoon_test_url() else {
            return;
        };
        let client = live_client(&url);
        let result = client.health_check().await;
        assert!(result.is_ok(), "health_check failed: {result:?}");
        assert!(
            result.unwrap().proxy_connected,
            "expected proxy_connected == true"
        );
    }

    #[tokio::test]
    #[ignore = "requires running Cocoon sidecar (COCOON_TEST_URL)"]
    async fn test_list_models() {
        let Some(url) = cocoon_test_url() else {
            return;
        };
        let client = live_client(&url);
        let result = client.list_models().await;
        assert!(result.is_ok(), "list_models failed: {result:?}");
        assert!(!result.unwrap().is_empty(), "expected at least one model");
    }

    #[tokio::test]
    #[ignore = "requires running Cocoon sidecar (COCOON_TEST_URL)"]
    async fn test_chat_round_trip() {
        let Some(url) = cocoon_test_url() else {
            return;
        };
        let provider = live_provider(&url);
        let result = provider.chat(&user_msg("Say hi")).await;
        assert!(result.is_ok(), "chat failed: {result:?}");
        assert!(!result.unwrap().is_empty(), "expected non-empty response");
    }

    #[tokio::test]
    #[ignore = "requires running Cocoon sidecar (COCOON_TEST_URL)"]
    async fn test_chat_stream() {
        let Some(url) = cocoon_test_url() else {
            return;
        };
        let provider = live_provider(&url);
        let stream = provider
            .chat_stream(&user_msg("Say hi"))
            .await
            .expect("chat_stream failed");

        let chunks: Vec<_> = stream.collect::<Vec<_>>().await;
        let text: String = chunks
            .into_iter()
            .filter_map(|c| match c {
                Ok(crate::provider::StreamChunk::Content(t)) => Some(t),
                _ => None,
            })
            .collect();
        assert!(
            !text.is_empty(),
            "expected at least one non-empty content chunk"
        );
    }

    #[tokio::test]
    #[ignore = "requires running Cocoon sidecar (COCOON_TEST_URL)"]
    async fn test_chat_with_tools() {
        let Some(url) = cocoon_test_url() else {
            return;
        };
        let provider = live_provider(&url);

        let tool = ToolDefinition {
            name: "get_weather".parse().expect("valid tool name"),
            description: "Get current weather for a location".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "location": { "type": "string", "description": "City name" }
                },
                "required": ["location"]
            }),
            output_schema: None,
        };

        let result = provider
            .chat_with_tools(&user_msg("What is the weather in London?"), &[tool])
            .await;
        assert!(result.is_ok(), "chat_with_tools failed: {result:?}");

        match result.unwrap() {
            ChatResponse::ToolUse { content, .. } => {
                let tool_calls: Vec<_> = content.tool_calls().cloned().collect();
                eprintln!(
                    "tool test received: ToolUse with {} call(s)",
                    tool_calls.len()
                );
                assert!(
                    !tool_calls.is_empty(),
                    "expected at least one tool call in ToolUse response"
                );
                assert_eq!(
                    tool_calls[0].name.as_str(),
                    "get_weather",
                    "expected tool name 'get_weather', got '{}'",
                    tool_calls[0].name
                );
            }
            ChatResponse::Text { text, .. } => {
                eprintln!("tool test received: Text (model did not call tool): {text:?}");
                assert!(
                    !text.is_empty(),
                    "expected non-empty text response in fallback path"
                );
            }
        }
    }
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

async fn bad_request_server(route: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(400).set_body_string(format!(
            "bad request key {LEAK_SECRET} \x1b[31m{}",
            "x".repeat(2000)
        )))
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "current_thread")]
async fn chat_with_tools_400_is_sanitized_in_error_and_logs() {
    let logs = crate::testing::LogCapture::start();
    let server = bad_request_server("/v1/chat/completions").await;
    let err = make_provider(&server.uri())
        .chat_with_tools(&user_message("hi"), &[])
        .await
        .expect_err("400 must be an error");
    assert_no_leak(&err, &logs.contents());
}

#[tokio::test(flavor = "current_thread")]
async fn chat_typed_400_is_sanitized_in_error_and_logs() {
    let logs = crate::testing::LogCapture::start();
    let server = bad_request_server("/v1/chat/completions").await;
    let err = make_provider(&server.uri())
        .chat_typed::<serde_json::Value>(&user_message("hi"))
        .await
        .expect_err("400 must be an error");
    assert_no_leak(&err, &logs.contents());
}

/// A tool reply that cannot be decoded is billed, and only with its own usage.
#[tokio::test]
async fn undecodable_tool_reply_keeps_its_usage() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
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
async fn cocoon_null_content_reply_is_billed_and_is_an_empty_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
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

/// #7409: a usage chunk of a stream is recorded.
#[tokio::test]
async fn chat_stream_records_the_usage_chunk() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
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

async fn mount_route(server: &MockServer, route: &str, body: &str) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
        .mount(server)
        .await;
}

/// #7439: an embedding is not a chat call and keeps the chat usage.
#[tokio::test]
async fn embed_requests_keep_chat_usage() {
    let server = MockServer::start().await;
    mount_route(&server, "/v1/chat/completions", CHAT_RESPONSE).await;
    mount_route(&server, "/v1/embeddings", EMBED_RESPONSE).await;

    let provider = make_provider(&server.uri());
    provider.chat(&user_message("one")).await.unwrap();
    let before = provider.last_response_usage();
    assert!(before.is_some());

    provider.embed("text").await.unwrap();
    assert_eq!(provider.last_response_usage(), before, "embed");

    provider.embed_batch(&["text"]).await.unwrap();
    assert_eq!(provider.last_response_usage(), before, "embed_batch");
}

/// #7436: a stream reports usage only when the request asks for it.
#[tokio::test]
async fn only_streamed_requests_ask_for_usage() {
    let server = MockServer::start().await;
    mount_route(&server, "/v1/chat/completions", CHAT_RESPONSE).await;
    let provider = make_provider(&server.uri());
    let mut with_image = user_message("look");
    with_image[0].parts = vec![MessagePart::Image(Box::new(ImageData {
        data: vec![0x89, 0x50],
        mime_type: "image/png".to_owned(),
    }))];

    provider.chat(&user_message("one")).await.unwrap();
    let _text = provider.chat_stream(&user_message("two")).await.unwrap();
    let _image = provider.chat_stream(&with_image).await.unwrap();

    let options: Vec<serde_json::Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.body_json::<serde_json::Value>().unwrap()["stream_options"].clone())
        .collect();
    let asked = serde_json::json!({ "include_usage": true });
    assert_eq!(options, [serde_json::Value::Null, asked.clone(), asked]);
}

/// #7465/#7467: the wrapped `OpenAI` body builder sends no image to a gateway without vision.
#[tokio::test]
async fn requests_carry_no_image_parts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(CHAT_RESPONSE, "application/json"))
        .mount(&server)
        .await;
    // A model name the OpenAI vision table would accept, so only the wrapper's setting counts.
    let provider = CocoonProvider::new("gpt-4o", 4096, None, make_client(&server.uri(), None));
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
