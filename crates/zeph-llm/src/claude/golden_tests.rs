// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Golden request bodies: the exact bytes every Claude request path puts on the wire.
//!
//! The mock answers 400 so each call sends exactly one request and returns. Each snapshot holds
//! the `anthropic-beta` header and the body as sent, so key order is part of the contract.

use std::collections::HashMap;

use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::types::AGENT_IDENTITY_PREAMBLE;
use super::*;
use crate::CacheTtl;
use crate::provider::{
    ConversationKey, ImageData, KeepaliveRequest, MessageMetadata, MessageOrigin, MessagePart,
    RequestPolicy, Role, ThinkingScope, ToolDefinition, TurnContextBlock, TurnContextKind,
    TurnContextTrust,
};

const LEGACY: &str = "claude-sonnet-4-5-20250929";

async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(400).set_body_string(r#"{"error":{"message":"rejected"}}"#),
        )
        .mount(&server)
        .await;
    server
}

fn provider(model: &str, server: &MockServer) -> ClaudeProvider {
    ClaudeProvider::new("key".into(), model.into(), 4096).with_base_url(server.uri())
}

/// The single request the server received, as `anthropic-beta` header line plus raw body.
async fn sent(server: &MockServer) -> String {
    let requests = server.received_requests().await.expect("recording enabled");
    assert_eq!(requests.len(), 1, "exactly one request expected");
    let beta = requests[0]
        .headers
        .get("anthropic-beta")
        .map_or("-", |v| v.to_str().unwrap());
    let preamble = serde_json::to_string(AGENT_IDENTITY_PREAMBLE).unwrap();
    let body = String::from_utf8(requests[0].body.clone())
        .unwrap()
        .replace(preamble.trim_matches('"'), "<PREAMBLE>");
    format!("anthropic-beta: {beta}\n{body}")
}

fn system_prompt() -> String {
    format!(
        "base prompt <!-- cache:stable --> {} <!-- cache:tools --> tail \
         <!-- cache:volatile --> volatile",
        "tool catalog ".repeat(400)
    )
}

fn user(text: &str) -> Message {
    Message::from_legacy(Role::User, text)
}

fn assistant(text: &str) -> Message {
    Message::from_legacy(Role::Assistant, text)
}

fn chat_history() -> Vec<Message> {
    vec![
        Message::from_legacy(Role::System, system_prompt()),
        user("question \"quoted\" \u{e9}"),
        assistant("answer"),
        user("follow up"),
    ]
}

fn turn_input(text: &str) -> Message {
    let mut msg = user(text);
    msg.metadata.origin = Some(MessageOrigin::TurnInput);
    msg
}

fn assistant_parts(parts: Vec<MessagePart>) -> Message {
    Message::from_parts(Role::Assistant, parts)
}

fn tool_use(id: &str, q: &str) -> MessagePart {
    MessagePart::ToolUse {
        id: id.into(),
        name: "lookup".into(),
        input: serde_json::json!({"z": q, "a": [1, 2.5, null, true], "nested": {"b": 1, "a": 2}}),
    }
}

fn tool_result(id: &str, content: &str, is_error: bool) -> MessagePart {
    MessagePart::ToolResult {
        tool_use_id: id.into(),
        content: content.into(),
        is_error,
    }
}

fn thinking(text: &str) -> MessagePart {
    MessagePart::ThinkingBlock {
        thinking: format!("thinking about {text}"),
        signature: format!("sig-{text}"),
    }
}

/// Thinking, redacted thinking, compaction, tool loops (error, empty, orphaned), runtime note,
/// hidden message, turn context and an unmatched tool use.
fn rich_history() -> Vec<Message> {
    let mut hidden = user("hidden");
    hidden.metadata = MessageMetadata::user_only();
    let mut second_turn = turn_input("second question");
    second_turn.parts = vec![
        MessagePart::Text {
            text: "second question".into(),
        },
        MessagePart::TurnContext(TurnContextBlock {
            kind: TurnContextKind::Retrieved,
            trust: TurnContextTrust::Trusted,
            keys: Vec::new(),
            text: "retrieved memory".into(),
        }),
        MessagePart::TurnContext(TurnContextBlock {
            kind: TurnContextKind::Directives,
            trust: TurnContextTrust::Trusted,
            keys: Vec::new(),
            text: "operator directive".into(),
        }),
    ];
    let mut tail = Message::from_parts(Role::User, vec![tool_result("t3", "", false)]);
    tail.append_runtime_note("<budget>3</budget>".into());
    vec![
        Message::from_legacy(Role::System, system_prompt()),
        turn_input("first question"),
        assistant_parts(vec![thinking("first"), tool_use("t1", "one")]),
        Message::from_parts(Role::User, vec![tool_result("t1", "result one", true)]),
        assistant_parts(vec![
            MessagePart::RedactedThinkingBlock {
                data: "opaque".into(),
            },
            MessagePart::Compaction {
                summary: "compacted".into(),
            },
            MessagePart::Text {
                text: "first answer".into(),
            },
        ]),
        hidden,
        second_turn,
        assistant_parts(vec![tool_use("orphan", "two")]),
        user("interleaved"),
        assistant_parts(vec![thinking("third"), tool_use("t3", "three")]),
        tail,
    ]
}

fn tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "lookup".into(),
            description: "look something up".into(),
            parameters: serde_json::json!({
                "description": "schema keys in unusual order",
                "additionalProperties": false,
                "required": ["q"],
                "properties": {"q": {"type": "string"}},
                "type": "object",
                "$schema": "http://json-schema.org/draft-07/schema#",
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "untyped".into(),
            description: "schema without type".into(),
            parameters: serde_json::json!({"properties": {}}),
            output_schema: None,
        },
    ]
}

fn image_history() -> Vec<Message> {
    let image = |mime: &str| {
        MessagePart::Image(Box::new(ImageData {
            data: vec![0xFF, 0xD8, 0xFF],
            mime_type: mime.into(),
        }))
    };
    vec![
        Message::from_legacy(Role::System, "describe images"),
        Message::from_parts(
            Role::User,
            vec![
                MessagePart::Text {
                    text: "look".into(),
                },
                image("image/png"),
                image("image/bmp"),
            ],
        ),
        assistant("seen"),
        user("again"),
    ]
}

macro_rules! golden {
    ($name:ident, $model:expr, $build:expr, $method:ident $(::<$typed:ty>)? ($($arg:expr),*)) => {
        #[tokio::test]
        async fn $name() {
            let server = server().await;
            let build: fn(ClaudeProvider) -> ClaudeProvider = $build;
            let provider = build(provider($model, &server));
            let _ = provider.$method $(::<$typed>)? ($($arg),*).await;
            insta::assert_snapshot!(sent(&server).await);
        }
    };
}

fn same(p: ClaudeProvider) -> ClaudeProvider {
    p
}

fn adaptive(p: ClaudeProvider, effort: ThinkingEffort) -> ClaudeProvider {
    p.with_thinking(ThinkingConfig::Adaptive {
        effort: Some(effort),
    })
    .unwrap()
}

fn extended(p: ClaudeProvider) -> ClaudeProvider {
    p.with_thinking(ThinkingConfig::Extended {
        budget_tokens: 2048,
    })
    .unwrap()
}

golden!(plain_chat, "claude-sonnet-4-6", same, chat(&chat_history()));
golden!(
    plain_chat_preserved_thinking,
    "claude-sonnet-5-6",
    same,
    chat(&chat_history())
);
golden!(
    plain_stream,
    "claude-sonnet-4-6",
    same,
    chat_stream(&chat_history())
);
golden!(
    plain_system_only,
    "claude-sonnet-4-6",
    same,
    chat(&[Message::from_legacy(Role::System, "only system")])
);
golden!(
    plain_leading_assistant,
    "claude-sonnet-4-6",
    same,
    chat(&[assistant("earlier"), user("now")])
);
golden!(
    plain_adaptive_effort,
    "claude-opus-4-8",
    |p| adaptive(p, ThinkingEffort::High),
    chat(&chat_history())
);
golden!(
    plain_fast_mode,
    "claude-opus-5-5",
    |p| p.with_speed(ServiceSpeed::Fast),
    chat(&chat_history())
);
golden!(
    vision_chat,
    "claude-sonnet-4-6",
    same,
    chat(&image_history())
);
golden!(
    vision_stream,
    "claude-sonnet-5-6",
    same,
    chat_stream(&image_history())
);
golden!(
    tools_preserved_thinking,
    "claude-sonnet-5-6",
    same,
    chat_with_tools(&rich_history(), &tools())
);
golden!(
    tools_legacy,
    LEGACY,
    same,
    chat_with_tools(&rich_history(), &tools())
);
golden!(
    tools_stream,
    "claude-sonnet-5-6",
    same,
    chat_with_tools_stream(&rich_history(), &tools())
);
golden!(
    tools_extended_thinking_interleaved,
    LEGACY,
    |p| extended(
        p.with_extended_context(true)
            .with_prompt_cache_ttl(Some(CacheTtl::OneHour))
    ),
    chat_with_tools(&rich_history(), &tools())
);
golden!(
    tools_interleaved_beta,
    "claude-sonnet-4-6",
    extended,
    chat_with_tools(&rich_history(), &tools())
);
golden!(
    tools_compaction,
    "claude-sonnet-5-6",
    |p| p
        .with_server_compaction(true)
        .with_server_compaction_trigger(Some(CompactionTrigger::at_least_min(60_000)))
        .with_prompt_cache_ttl(Some(CacheTtl::OneHour)),
    chat_with_tools(&rich_history(), &tools())
);
golden!(
    tools_no_user_cache,
    "claude-sonnet-4-6",
    |p| p.with_cache_user_messages(false),
    chat_with_tools(&chat_history(), &tools())
);
golden!(
    tools_empty_tool_set,
    "claude-sonnet-4-6",
    same,
    chat_with_tools(&chat_history(), &[])
);

#[tokio::test]
async fn tools_stamped_request_policy() {
    let server = server().await;
    let p = provider("claude-sonnet-5-6", &server);
    let mut history = rich_history();
    history[0].metadata.request_policy = Some(RequestPolicy {
        thinking: ThinkingScope::Verbatim,
        conversation: ConversationKey(1),
    });
    let _ = p.chat_with_tools(&history, &tools()).await;
    insta::assert_snapshot!(sent(&server).await);
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[expect(dead_code, reason = "only its schema is sent")]
struct Answer {
    city: String,
}

golden!(
    typed_structured_output,
    "claude-sonnet-5-6",
    same,
    chat_typed::<Answer>(&chat_history())
);
golden!(
    typed_structured_output_effort,
    "claude-opus-4-8",
    |p| adaptive(p, ThinkingEffort::Low),
    chat_typed::<Answer>(&chat_history())
);
golden!(
    typed_tool_forced,
    "claude-sonnet-4-6",
    same,
    chat_typed::<Answer>(&chat_history())
);
golden!(
    typed_tool_auto,
    "claude-sonnet-5-6",
    same,
    chat_typed::<HashMap<String, String>>(&chat_history())
);
golden!(
    typed_tool_auto_no_system,
    "claude-sonnet-5-6",
    same,
    chat_typed::<HashMap<String, String>>(&[user("map please")])
);

#[tokio::test]
async fn keepalive() {
    let server = server().await;
    let p = provider("claude-sonnet-5-6", &server);
    let mut history = rich_history();
    history[0].content = "long system prompt ".repeat(600);
    let _ = p
        .keepalive_ping(&KeepaliveRequest {
            provider: crate::any::AnyProvider::Claude(p.clone()),
            messages: history.into(),
            tools: tools().into(),
            target: None,
        })
        .await;
    insta::assert_snapshot!(sent(&server).await);
}

/// The debug dump describes the same request as the wire, `anthropic-beta` included.
#[tokio::test]
async fn debug_dump_matches_the_wire() {
    let tools = vec![tools().swap_remove(0)];
    for (stream, history, tools) in [
        (false, chat_history(), Vec::new()),
        (true, chat_history(), Vec::new()),
        (false, image_history(), Vec::new()),
        (false, rich_history(), tools.clone()),
        (true, rich_history(), tools),
    ] {
        let server = server().await;
        let p = provider("claude-sonnet-5-6", &server);
        match (tools.is_empty(), stream) {
            (true, false) => drop(p.chat(&history).await),
            (true, true) => drop(p.chat_stream(&history).await),
            (false, false) => drop(p.chat_with_tools(&history, &tools).await),
            (false, true) => drop(p.chat_with_tools_stream(&history, &tools).await),
        }
        let requests = server.received_requests().await.unwrap();
        let mut wire: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        if let Some(beta) = requests[0].headers.get("anthropic-beta") {
            wire["anthropic-beta"] = beta.to_str().unwrap().into();
        }
        assert_eq!(p.debug_request_json(&history, &tools, stream), wire);
    }
}
