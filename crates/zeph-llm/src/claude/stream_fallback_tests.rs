// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-event fallback of the SDK stream and wire fidelity of the IR-to-SDK request conversion.

use tokio_stream::StreamExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::StreamChunk;
use crate::sse::ToolSseEvent;

fn sse(events: &[(&str, &str)]) -> ResponseTemplate {
    let body = events.iter().fold(String::new(), |mut body, (name, data)| {
        use std::fmt::Write as _;
        let _ = write!(body, "event: {name}\ndata: {data}\n\n");
        body
    });
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

const START: &str = r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":"claude-sonnet-5-6","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}}"#;

async fn server_with(template: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(template)
        .mount(&server)
        .await;
    server
}

fn provider(server: &MockServer) -> ClaudeProvider {
    ClaudeProvider::new("key".into(), "claude-sonnet-5-6".into(), 1024).with_base_url(server.uri())
}

fn user_turn() -> Vec<Message> {
    vec![Message::from_legacy(Role::User, "hello")]
}

async fn tool_events(server: &MockServer) -> Vec<ToolSseEvent> {
    let tools = [ToolDefinition {
        name: "read".into(),
        description: "read a file".into(),
        parameters: serde_json::json!({"type": "object"}),
        output_schema: None,
    }];
    let mut stream = provider(server)
        .chat_with_tools_stream(&user_turn(), &tools)
        .await
        .unwrap();
    let mut events = vec![];
    while let Some(ev) = stream.next().await {
        events.push(ev);
    }
    events
}

#[tokio::test]
async fn lost_tool_json_delta_with_tool_use_stop_is_invalid_response() {
    let server = server_with(sse(&[
        ("message_start", START),
        ("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}"#),
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta"}}"#),
        ("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
        ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":3}}"#),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]))
    .await;
    let events = tool_events(&server).await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ToolSseEvent::ToolCallComplete { .. })),
        "a tool call with a lost fragment must not be completed: {events:?}"
    );
    assert!(
        events.iter().any(
            |e| matches!(e, ToolSseEvent::Error(LlmError::InvalidResponse { provider, .. }) if provider == "claude")
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn lost_thinking_delta_drops_the_thinking_block_and_keeps_the_text() {
    let server = server_with(sse(&[
        ("message_start", START),
        ("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#),
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta"}}"#),
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#),
        ("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
        ("content_block_start", r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#),
        ("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"answer"}}"#),
        ("content_block_stop", r#"{"type":"content_block_stop","index":1}"#),
        ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":3}}"#),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]))
    .await;
    let events = tool_events(&server).await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ToolSseEvent::ThinkingBlockDone(_))),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ToolSseEvent::ContentChunk(t) if t == "answer")),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, ToolSseEvent::Error(_))),
        "{events:?}"
    );
}

#[tokio::test]
async fn stream_error_event_surfaces_as_error() {
    let server = server_with(sse(&[
        ("message_start", START),
        (
            "error",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        ),
    ]))
    .await;
    let mut stream = provider(&server).chat_stream(&user_turn()).await.unwrap();
    let mut errors = vec![];
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            errors.push(e.to_string());
        }
    }
    assert!(
        errors.iter().any(|e| e.contains("overloaded")),
        "{errors:?}"
    );
}

/// Every key of the IR request survives the conversion to SDK `MessageCreateParams`.
#[tokio::test]
async fn wire_body_equals_ir_json_for_a_request_with_every_feature() {
    let server = server_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-5-6",
        "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
        "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}
    })))
    .await;
    let p = ClaudeProvider::new("key".into(), "claude-opus-5-5".into(), 1024)
        .with_base_url(server.uri())
        .with_thinking(ThinkingConfig::Adaptive {
            effort: Some(ThinkingEffort::High),
        })
        .unwrap()
        .with_cache_user_messages(true)
        .with_prompt_cache_ttl(Some(CacheTtl::OneHour))
        .with_server_compaction(true)
        .with_speed(ServiceSpeed::Fast);
    let tools = [ToolDefinition {
        name: "read".into(),
        description: "read a file".into(),
        parameters: serde_json::json!({"type": "object", "properties": {"p": {"type": "string"}}}),
        output_schema: None,
    }];
    let messages = vec![
        Message::from_legacy(Role::System, "be brief"),
        Message::from_legacy(Role::User, "hello"),
    ];
    let expected = p.debug_request_json(&messages, &tools, false);
    p.chat_with_tools(&messages, &tools).await.unwrap();

    let request = &server.received_requests().await.unwrap()[0];
    let wire: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    let mut dump = expected;
    let dumped_beta = dump
        .as_object_mut()
        .and_then(|object| object.remove("anthropic-beta"))
        .expect("the dump carries the anthropic-beta value");
    assert_eq!(wire, dump);
    let sent_beta = request
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(dumped_beta, sent_beta);
    for key in [
        "thinking",
        "output_config",
        "context_management",
        "speed",
        "tools",
        "system",
    ] {
        assert!(wire.get(key).is_some(), "request must exercise {key}");
    }
    let rendered = wire.to_string();
    assert!(rendered.contains("\"ttl\":\"1h\""), "{rendered}");
}

#[tokio::test]
async fn rejected_api_version_is_invalid_input_on_every_path() {
    let server = server_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
        "type": "error",
        "error": {"type": "invalid_request_error", "message": "unsupported anthropic-version: 2026-10-21"}
    })))
    .await;
    let p = provider(&server);
    let tools = [ToolDefinition {
        name: "read".into(),
        description: "read a file".into(),
        parameters: serde_json::json!({"type": "object"}),
        output_schema: None,
    }];
    let is_version_error = |e: &LlmError| matches!(e, LlmError::InvalidInput { message, .. } if message.contains("2026-10-21"));
    assert!(is_version_error(&p.chat(&user_turn()).await.unwrap_err()));
    assert!(is_version_error(
        &p.chat_with_tools(&user_turn(), &tools).await.unwrap_err()
    ));
    assert!(is_version_error(
        &p.chat_stream(&user_turn()).await.err().unwrap()
    ));
    assert!(is_version_error(
        &p.chat_with_tools_stream(&user_turn(), &tools)
            .await
            .err()
            .unwrap()
    ));
}

async fn text_stream_results(template: ResponseTemplate) -> Vec<Result<StreamChunk, LlmError>> {
    let server = server_with(template).await;
    let mut stream = provider(&server).chat_stream(&user_turn()).await.unwrap();
    let mut items = vec![];
    while let Some(item) = stream.next().await {
        items.push(item);
    }
    items
}

const MESSAGE_STOP: (&str, &str) = ("message_stop", r#"{"type":"message_stop"}"#);
const TEXT_START: (&str, &str) = (
    "content_block_start",
    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
);

#[tokio::test]
async fn undecodable_refusal_message_delta_still_refuses() {
    let items = text_stream_results(sse(&[
        ("message_start", START),
        TEXT_START,
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}"#),
        ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_sequence":null,"stop_details":{"type":"refusal","category":"cyber","explanation":"no"}},"usage":{}}"#),
        MESSAGE_STOP,
    ]))
    .await;
    assert!(
        items
            .iter()
            .any(|i| matches!(i, Err(LlmError::Refused { .. }))),
        "{items:?}"
    );
}

#[tokio::test]
async fn undecodable_message_delta_without_stop_reason_is_an_error() {
    let items = text_stream_results(sse(&[
        ("message_start", START),
        TEXT_START,
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_sequence":null},"usage":{}}"#,
        ),
        MESSAGE_STOP,
    ]))
    .await;
    assert!(items.iter().any(Result::is_err), "{items:?}");
}

#[tokio::test]
async fn undecodable_message_delta_keeps_recoverable_usage() {
    let server = server_with(sse(&[
        ("message_start", START),
        TEXT_START,
        ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":null,"input_tokens":4}}"#),
        MESSAGE_STOP,
    ]))
    .await;
    let p = provider(&server);
    let mut stream = p.chat_stream(&user_turn()).await.unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }
    assert_eq!(p.last_response_usage().map(|u| u.input), Some(4));
}

#[tokio::test]
async fn lost_text_delta_with_unreadable_text_is_an_error() {
    let items = text_stream_results(sse(&[
        ("message_start", START),
        TEXT_START,
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":["x"]}}"#),
        MESSAGE_STOP,
    ]))
    .await;
    assert!(items.iter().any(Result::is_err), "{items:?}");
}

#[tokio::test]
async fn non_sse_success_body_is_an_error() {
    let items = text_stream_results(
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/html")
            .set_body_string("<html>proxy portal</html>"),
    )
    .await;
    assert!(items.iter().any(Result::is_err), "{items:?}");
}

#[tokio::test]
async fn stream_ending_before_message_stop_is_an_error() {
    let items = text_stream_results(sse(&[
        ("message_start", START),
        TEXT_START,
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"cut"}}"#),
    ]))
    .await;
    assert!(items.iter().any(Result::is_err), "{items:?}");
}

#[tokio::test]
async fn undecodable_message_start_still_reports_dropped_thinking() {
    let server = server_with(sse(&[
        ("message_start", r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":"claude-sonnet-5-6","usage":{"input_tokens":1},"input_transformations":[{"type":"thinking_dropped","path":"messages.2.content.0","reason":"prefix_binding_mismatch"}]}}"#),
        TEXT_START,
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#),
        ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":3}}"#),
        MESSAGE_STOP,
    ]))
    .await;
    let events = tool_events(&server).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ToolSseEvent::ThinkingReplay(_))),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, ToolSseEvent::Error(_))),
        "{events:?}"
    );
}
