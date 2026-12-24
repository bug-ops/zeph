// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::provider::ImageData;
use crate::provider::MessageMetadata;
use std::assert_matches;
use tokio_stream::StreamExt;

#[test]
fn completion_tokens_details_reasoning_tokens_deserialized() {
    let json = r#"{
        "prompt_tokens": 10,
        "completion_tokens": 20,
        "completion_tokens_details": {
            "reasoning_tokens": 5
        }
    }"#;
    let usage: OpenAiUsage = serde_json::from_str(json).expect("deserialization failed");
    assert_eq!(usage.prompt_tokens, 10);
    assert_eq!(usage.completion_tokens, 20);
    let details = usage.completion_tokens_details.expect("details missing");
    assert_eq!(details.reasoning_tokens, 5);
}

fn text_content(text: &'static str) -> ApiContent<'static> {
    ApiContent::Text(text.into())
}

fn as_text<'a>(content: &'a ApiContent<'_>) -> &'a str {
    match content {
        ApiContent::Text(text) => text,
        ApiContent::Parts(parts) => panic!("expected string content, got {parts:?}"),
    }
}

fn parts<'a>(content: &'a ApiContent<'_>) -> &'a [OpenAiContentPart] {
    match content {
        ApiContent::Parts(parts) => parts,
        ApiContent::Text(text) => panic!("expected content parts, got {text:?}"),
    }
}

fn structured_text(message: &StructuredApiMessage) -> Option<&str> {
    message.content.as_ref().map(as_text)
}

fn test_provider() -> OpenAiProvider {
    OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test-key".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-5.2".into(),
        max_tokens: 4096,
        embedding_model: Some("text-embedding-3-small".into()),
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    })
}

#[test]
fn context_window_gpt4o() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.context_window(), Some(128_000));
}

#[test]
fn context_window_gpt5() {
    assert_eq!(test_provider().context_window(), Some(1_000_000));
}

#[test]
fn context_window_unknown_falls_back_to_128k() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "custom-model".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.context_window(), Some(128_000));
}

#[test]
fn context_window_override_takes_precedence() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: Some(256_000),
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.context_window(), Some(256_000));
}

#[test]
fn context_window_override_via_builder() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "custom-model".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    })
    .with_context_window(200_000);
    assert_eq!(p.context_window(), Some(200_000));
}

// --- #6411: supports_vision must not be hardcoded true ---

#[test]
fn supports_vision_true_for_known_vision_model() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(p.supports_vision());
}

#[test]
fn supports_vision_false_for_gpt35() {
    // The exact repro case from #6411: a text-only model must not be treated as vision-capable.
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-3.5-turbo".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(!p.supports_vision());
}

#[test]
fn supports_vision_false_for_unknown_model() {
    // Fail-safe default: an unrecognised model name (e.g. an arbitrary `compatible` endpoint
    // model) must not be assumed vision-capable.
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "custom-model".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(!p.supports_vision());
}

#[test]
fn supports_vision_false_for_o1_mini() {
    // Regression: o1-mini is text-only, but naively reusing starts_with_o_digit (correct for
    // the completion-tokens axis) would misreport it as vision-capable, reintroducing #6411.
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o1-mini".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(!p.supports_vision());
}

#[test]
fn supports_vision_false_for_o1_preview() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o1-preview".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(!p.supports_vision());
}

#[test]
fn supports_vision_false_for_o3_mini() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o3-mini".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(!p.supports_vision());
}

#[test]
fn supports_vision_true_for_o1() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o1".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(p.supports_vision());
}

#[test]
fn supports_vision_true_for_o3() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o3".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(p.supports_vision());
}

#[test]
fn supports_vision_true_for_o4_mini() {
    // o4-mini is a multimodal reasoning model, unlike o1-mini/o3-mini which are text-only.
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o4-mini".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(p.supports_vision());
}

#[test]
fn supports_vision_true_with_explicit_override_on_text_model() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-3.5-turbo".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: Some(true),
    });
    assert!(p.supports_vision());
}

#[test]
fn supports_vision_false_with_explicit_override_on_vision_model() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: Some(false),
    });
    assert!(!p.supports_vision());
}

#[test]
fn supports_vision_override_via_builder() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-3.5-turbo".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    })
    .with_vision(true);
    assert!(p.supports_vision());
}

fn test_provider_no_embed() -> OpenAiProvider {
    OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test-key".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-5.2".into(),
        max_tokens: 4096,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    })
}

#[test]
fn new_stores_fields() {
    let p = test_provider();
    assert_eq!(p.api_key, "sk-test-key");
    assert_eq!(p.base_url, "https://api.openai.com/v1");
    assert_eq!(p.model, "gpt-5.2");
    assert_eq!(p.max_tokens, 4096);
    assert_eq!(p.embedding_model.as_deref(), Some("text-embedding-3-small"));
    assert!(p.reasoning_effort.is_none());
}

#[test]
fn new_with_reasoning_effort() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "key".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-5.2".into(),
        max_tokens: 4096,
        embedding_model: None,
        reasoning_effort: Some("high".into()),
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn clone_preserves_fields() {
    let p = test_provider();
    let c = p.clone();
    assert_eq!(c.api_key, p.api_key);
    assert_eq!(c.base_url, p.base_url);
    assert_eq!(c.model, p.model);
    assert_eq!(c.max_tokens, p.max_tokens);
    assert_eq!(c.embedding_model, p.embedding_model);
}

#[test]
fn debug_redacts_api_key() {
    let p = test_provider();
    let debug = format!("{p:?}");
    assert!(!debug.contains("sk-test-key"));
    assert!(debug.contains("<redacted>"));
    assert!(debug.contains("gpt-5.2"));
    assert!(debug.contains("api.openai.com"));
}

#[test]
fn supports_streaming_returns_true() {
    assert!(test_provider().supports_streaming());
}

#[test]
fn supports_embeddings_with_model() {
    assert!(test_provider().supports_embeddings());
}

#[test]
fn supports_embeddings_without_model() {
    assert!(!test_provider_no_embed().supports_embeddings());
}

#[test]
fn name_returns_openai() {
    assert_eq!(test_provider().name(), "openai");
}

#[test]
fn with_provider_name_overrides_name() {
    let provider = test_provider().with_provider_name("fast-gpt");
    assert_eq!(provider.name(), "fast-gpt");
}

#[test]
fn chat_request_serialization() {
    let msgs = [ApiMessage {
        role: "user",
        content: text_content("hello"),
    }];
    let body = ChatRequest {
        model: "gpt-5.2",
        messages: &msgs,
        completion_tokens: CompletionTokens::for_model("gpt-5.2", 1024),
        stream: false,
        reasoning_effort: None,
        temperature: None,
        top_p: None,
        frequency_penalty: None,
        presence_penalty: None,
        logprobs: false,
        stream_options: None,
    };
    let json = serde_json::to_string(&body).unwrap();
    assert!(json.contains("\"model\":\"gpt-5.2\""));
    assert!(json.contains("\"max_completion_tokens\":1024"));
    assert!(!json.contains("\"max_tokens\":1024"));
    assert!(json.contains("\"role\":\"user\""));
    assert!(!json.contains("\"stream\""));
    assert!(!json.contains("\"reasoning\""));
}

#[test]
fn chat_request_serialization_non_gpt5_uses_max_tokens() {
    let msgs = [ApiMessage {
        role: "user",
        content: text_content("hello"),
    }];
    let body = ChatRequest {
        model: "gpt-4o",
        messages: &msgs,
        completion_tokens: CompletionTokens::for_model("gpt-4o", 256),
        stream: false,
        reasoning_effort: None,
        temperature: None,
        top_p: None,
        frequency_penalty: None,
        presence_penalty: None,
        logprobs: false,
        stream_options: None,
    };
    let json = serde_json::to_string(&body).unwrap();
    assert!(json.contains("\"max_tokens\":256"));
    assert!(!json.contains("\"max_completion_tokens\""));
}

#[test]
fn chat_request_with_stream_flag() {
    let msgs = [];
    let body = ChatRequest {
        model: "gpt-5.2",
        messages: &msgs,
        completion_tokens: CompletionTokens::for_model("gpt-5.2", 100),
        stream: true,
        reasoning_effort: None,
        temperature: None,
        top_p: None,
        frequency_penalty: None,
        presence_penalty: None,
        logprobs: false,
        stream_options: None,
    };
    let json = serde_json::to_string(&body).unwrap();
    assert!(json.contains("\"stream\":true"));
}

#[test]
fn chat_request_with_reasoning_effort() {
    let msgs = [];
    let body = ChatRequest {
        model: "gpt-5.2",
        messages: &msgs,
        completion_tokens: CompletionTokens::for_model("gpt-5.2", 100),
        stream: false,
        reasoning_effort: Some("medium"),
        temperature: None,
        top_p: None,
        frequency_penalty: None,
        presence_penalty: None,
        logprobs: false,
        stream_options: None,
    };
    let json = serde_json::to_string(&body).unwrap();
    assert!(json.contains("\"reasoning_effort\":\"medium\""));
    assert!(!json.contains("\"reasoning\":{"));
}

#[test]
fn debug_request_json_plain_includes_flat_reasoning_effort() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-5.2".into(),
        max_tokens: 4096,
        embedding_model: None,
        reasoning_effort: Some("medium".into()),
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message::from_legacy(Role::User, "hi")];
    let json = p.debug_request_json(&messages, &[], false).to_string();
    assert!(json.contains("\"reasoning_effort\":\"medium\""));
    assert!(!json.contains("\"reasoning\":{"));
}

#[test]
fn debug_request_json_tools_includes_flat_reasoning_effort() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-5.2".into(),
        max_tokens: 4096,
        embedding_model: None,
        reasoning_effort: Some("high".into()),
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message::from_legacy(Role::User, "hi")];
    let tools = vec![ToolDefinition {
        name: "bash".into(),
        description: "Execute a shell command".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"]
        }),
        output_schema: None,
    }];
    let json = p.debug_request_json(&messages, &tools, false).to_string();
    assert!(json.contains("\"reasoning_effort\":\"high\""));
    assert!(!json.contains("\"reasoning\":{"));
}

#[test]
fn debug_request_json_vision_includes_flat_reasoning_effort() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-5.2".into(),
        max_tokens: 4096,
        embedding_model: None,
        reasoning_effort: Some("low".into()),
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message::from_parts(
        Role::User,
        vec![
            MessagePart::Text {
                text: "describe".into(),
            },
            MessagePart::Image(Box::new(ImageData {
                data: vec![1, 2, 3],
                mime_type: "image/png".into(),
            })),
        ],
    )];
    let json = p.debug_request_json(&messages, &[], false).to_string();
    assert!(json.contains("\"reasoning_effort\":\"low\""));
    assert!(!json.contains("\"reasoning\":{"));
}

#[test]
fn vision_chat_request_serialization_uses_gpt5_completion_tokens() {
    let messages = [ApiMessage {
        role: "user",
        content: ApiContent::Parts(vec![
            OpenAiContentPart::Text {
                text: "describe".to_owned(),
            },
            OpenAiContentPart::ImageUrl {
                image_url: ImageUrlDetail {
                    url: "data:image/png;base64,abc".to_owned(),
                },
            },
        ]),
    }];
    let body = ChatRequest {
        model: "gpt-5-mini",
        messages: &messages,
        completion_tokens: CompletionTokens::for_model("gpt-5-mini", 55),
        stream: false,
        reasoning_effort: None,
        temperature: None,
        top_p: None,
        frequency_penalty: None,
        presence_penalty: None,
        logprobs: false,
        stream_options: None,
    };
    let json = serde_json::to_string(&body).unwrap();
    assert!(json.contains("\"max_completion_tokens\":55"));
    assert!(!json.contains("\"max_tokens\":55"));
}

#[test]
fn typed_chat_request_serialization_uses_gpt5_completion_tokens() {
    let msgs = [ApiMessage {
        role: "user",
        content: text_content("hello"),
    }];
    let body = TypedChatRequest {
        model: "gpt-5-mini",
        messages: &msgs,
        completion_tokens: CompletionTokens::for_model("gpt-5-mini", 88),
        response_format: ResponseFormat {
            r#type: "json_schema",
            json_schema: JsonSchemaFormat {
                name: "result",
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {"ok": {"type": "boolean"}}
                }),
                strict: true,
            },
        },
    };
    let json = serde_json::to_string(&body).unwrap();
    assert!(json.contains("\"max_completion_tokens\":88"));
    assert!(!json.contains("\"max_tokens\":88"));
}

#[test]
fn tool_chat_request_serialization_uses_gpt5_completion_tokens() {
    let msgs = [StructuredApiMessage {
        role: "user".to_owned(),
        content: Some(text_content("hello")),
        tool_calls: None,
        tool_call_id: None,
    }];
    let tools = [OpenAiTool {
        r#type: "function",
        function: OpenAiFunction {
            name: "echo",
            description: "Echo input",
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {"text": {"type": "string"}}
            })),
        },
    }];
    let body = ToolChatRequest {
        model: "gpt-5-mini",
        messages: &msgs,
        completion_tokens: CompletionTokens::for_model("gpt-5-mini", 77),
        tools: &tools,
        reasoning_effort: None,
        temperature: None,
        top_p: None,
        frequency_penalty: None,
        presence_penalty: None,
        logprobs: false,
    };
    let json = serde_json::to_string(&body).unwrap();
    assert!(json.contains("\"max_completion_tokens\":77"));
    assert!(!json.contains("\"max_tokens\":77"));
}

#[test]
fn parse_chat_response() {
    let json = r#"{"choices":[{"message":{"content":"Hello!"}}]}"#;
    let resp: OpenAiChatResponse = serde_json::from_str(json).unwrap();
    assert_eq!(resp.choices.len(), 1);
    assert_eq!(resp.choices[0].message.content.as_deref(), Some("Hello!"));
}

#[test]
fn parse_embedding_response() {
    let json = r#"{"data":[{"embedding":[0.1,0.2,0.3]}]}"#;
    let resp: EmbeddingResponse = serde_json::from_str(json).unwrap();
    assert_eq!(resp.data.len(), 1);
    assert_eq!(resp.data[0].embedding, vec![0.1, 0.2, 0.3]);
}

#[test]
fn embedding_request_serialization() {
    let body = EmbeddingRequest {
        input: "hello world",
        model: "text-embedding-3-small",
    };
    let json = serde_json::to_string(&body).unwrap();
    assert!(json.contains("\"input\":\"hello world\""));
    assert!(json.contains("\"model\":\"text-embedding-3-small\""));
}

#[test]
fn convert_messages_maps_roles() {
    let messages = vec![
        Message {
            role: Role::System,
            content: "system prompt".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        },
        Message {
            role: Role::User,
            content: "user msg".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        },
        Message {
            role: Role::Assistant,
            content: "assistant reply".into(),
            parts: vec![],
            metadata: MessageMetadata::default(),
        },
    ];
    let api_msgs = convert_messages(&messages, ImageInput::Send);
    assert_eq!(api_msgs.len(), 3);
    assert_eq!(api_msgs[0].role, "system");
    assert_eq!(as_text(&api_msgs[0].content), "system prompt");
    assert_eq!(api_msgs[1].role, "user");
    assert_eq!(api_msgs[2].role, "assistant");
}

#[tokio::test]
async fn chat_unreachable_endpoint_errors() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "key".into(),
        base_url: "http://127.0.0.1:1".into(),
        model: "model".into(),
        max_tokens: 100,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message {
        role: Role::User,
        content: "test".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];
    assert!(p.chat(&messages).await.is_err());
}

#[tokio::test]
async fn stream_unreachable_endpoint_errors() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "key".into(),
        base_url: "http://127.0.0.1:1".into(),
        model: "model".into(),
        max_tokens: 100,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message {
        role: Role::User,
        content: "test".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];
    assert!(p.chat_stream(&messages).await.is_err());
}

#[tokio::test]
async fn embed_unreachable_endpoint_errors() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "key".into(),
        base_url: "http://127.0.0.1:1".into(),
        model: "model".into(),
        max_tokens: 100,
        embedding_model: Some("embed-model".into()),
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(p.embed("test").await.is_err());
}

#[tokio::test]
async fn embed_without_model_returns_error() {
    let p = test_provider_no_embed();
    let result = p.embed("test").await;
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("embedding not supported")
    );
}

#[test]
fn base_url_strips_trailing_slash() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "key".into(),
        base_url: "https://api.openai.com/v1/".into(),
        model: "m".into(),
        max_tokens: 100,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.base_url, "https://api.openai.com/v1");
}

#[test]
fn convert_messages_empty() {
    let msgs = convert_messages(&[], ImageInput::Send);
    assert!(msgs.is_empty());
}

#[test]
fn api_message_serializes() {
    let msg = ApiMessage {
        role: "user",
        content: text_content("hello"),
    };
    let json = serde_json::to_string(&msg).unwrap();
    assert!(json.contains("\"role\":\"user\""));
    assert!(json.contains("\"content\":\"hello\""));
}

#[test]
fn chat_response_empty_choices() {
    let json = r#"{"choices":[]}"#;
    let resp: OpenAiChatResponse = serde_json::from_str(json).unwrap();
    assert!(resp.choices.is_empty());
}

#[test]
fn embedding_response_empty_data() {
    let json = r#"{"data":[]}"#;
    let resp: EmbeddingResponse = serde_json::from_str(json).unwrap();
    assert!(resp.data.is_empty());
}

#[tokio::test]
#[ignore = "requires ZEPH_OPENAI_API_KEY env var"]
async fn integration_openai_chat() {
    let api_key = std::env::var("ZEPH_OPENAI_API_KEY").expect("ZEPH_OPENAI_API_KEY must be set");
    let provider = OpenAiProvider::new(OpenAiConfig {
        api_key,
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-5.2".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });

    let messages = vec![Message {
        role: Role::User,
        content: "Reply with exactly: pong".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];

    let response = provider.chat(&messages).await.unwrap();
    assert!(response.to_lowercase().contains("pong"));
}

#[tokio::test]
#[ignore = "requires ZEPH_OPENAI_API_KEY env var"]
async fn integration_openai_chat_stream() {
    let api_key = std::env::var("ZEPH_OPENAI_API_KEY").expect("ZEPH_OPENAI_API_KEY must be set");
    let provider = OpenAiProvider::new(OpenAiConfig {
        api_key,
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-5.2".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });

    let messages = vec![Message {
        role: Role::User,
        content: "Reply with exactly: pong".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];

    let mut stream = provider.chat_stream(&messages).await.unwrap();
    let mut full_response = String::new();

    while let Some(result) = stream.next().await {
        if let crate::StreamChunk::Content(text) = result.unwrap() {
            full_response.push_str(&text);
        }
    }

    assert_ne!(full_response, "");
    assert!(full_response.to_lowercase().contains("pong"));
}

#[test]
fn context_window_o1() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o1".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.context_window(), Some(200_000));
}

#[test]
fn context_window_o1_mini() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o1-mini".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.context_window(), Some(200_000));
}

#[test]
fn context_window_o3() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o3".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.context_window(), Some(200_000));
}

#[test]
fn context_window_o3_mini() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o3-mini".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.context_window(), Some(200_000));
}

#[test]
fn context_window_o4_mini() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o4-mini".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.context_window(), Some(200_000));
}

#[test]
fn context_window_gpt35() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-3.5-turbo".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.context_window(), Some(16_385));
}

#[test]
fn context_window_gpt4_turbo() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4-turbo".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.context_window(), Some(128_000));
}

#[tokio::test]
#[ignore = "requires ZEPH_OPENAI_API_KEY env var"]
async fn integration_openai_embed() {
    let api_key = std::env::var("ZEPH_OPENAI_API_KEY").expect("ZEPH_OPENAI_API_KEY must be set");
    let provider = OpenAiProvider::new(OpenAiConfig {
        api_key,
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-5.2".into(),
        max_tokens: 256,
        embedding_model: Some("text-embedding-3-small".into()),
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });

    let embedding = provider.embed("Hello world").await.unwrap();
    assert_ne!(embedding, [] as [f32; 0]);
}

#[test]
fn supports_tool_use_returns_true() {
    assert!(test_provider().supports_tool_use());
}

#[test]
fn openai_tool_serialization() {
    let tool = OpenAiTool {
        r#type: "function",
        function: OpenAiFunction {
            name: "bash",
            description: "Execute a shell command",
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"]
            })),
        },
    };
    let json = serde_json::to_string(&tool).unwrap();
    assert!(json.contains("\"type\":\"function\""));
    assert!(json.contains("\"name\":\"bash\""));
    assert!(json.contains("\"parameters\""));
}

#[test]
fn prepare_tool_params_empty_object_returns_none() {
    let empty = serde_json::json!({"type": "object", "properties": {}});
    assert!(prepare_tool_params(&empty).is_none());
}

#[test]
fn prepare_tool_params_no_properties_key_returns_none() {
    let empty = serde_json::json!({"type": "object"});
    assert!(prepare_tool_params(&empty).is_none());
}

#[test]
fn prepare_tool_params_non_empty_normalizes_strict() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {"name": {"type": "string"}}
    });
    let result = prepare_tool_params(&schema).expect("non-empty should return Some");
    assert_eq!(result["additionalProperties"], false);
    assert!(result["required"].as_array().is_some());
}

#[test]
fn openai_tool_empty_params_omitted_in_serialization() {
    let tool = OpenAiTool {
        r#type: "function",
        function: OpenAiFunction {
            name: "list_tasks",
            description: "List all tasks",
            parameters: None,
        },
    };
    let json = serde_json::to_string(&tool).unwrap();
    assert!(!json.contains("parameters"));
}

#[test]
fn parse_tool_chat_response_with_tool_calls() {
    let json = r#"{
            "choices": [{
                "message": {
                    "content": "I'll run that",
                    "tool_calls": [{
                        "id": "call_123",
                        "type": "function",
                        "function": {
                            "name": "bash",
                            "arguments": "{\"command\":\"ls\"}"
                        }
                    }]
                }
            }]
        }"#;
    let resp: ToolChatResponse = serde_json::from_str(json).unwrap();
    assert_eq!(resp.choices.len(), 1);
    let tc = resp.choices[0].message.tool_calls.as_ref().unwrap();
    assert_eq!(tc.len(), 1);
    assert_eq!(tc[0].id, "call_123");
    assert_eq!(tc[0].function.name, "bash");
}

#[test]
fn parse_tool_chat_response_text_only() {
    let json = r#"{"choices":[{"message":{"content":"Hello!"}}]}"#;
    let resp: ToolChatResponse = serde_json::from_str(json).unwrap();
    assert!(resp.choices[0].message.tool_calls.is_none());
}

#[test]
fn parse_tool_chat_response_with_null_content_and_tool_calls() {
    let json = r#"{
            "choices": [{
                "message": {
                    "content": null,
                    "tool_calls": [{
                        "id": "call_123",
                        "type": "function",
                        "function": {
                            "name": "bash",
                            "arguments": "{\"command\":\"ls\"}"
                        }
                    }]
                }
            }]
        }"#;
    let resp: ToolChatResponse = serde_json::from_str(json).unwrap();
    assert_eq!(resp.choices[0].message.content, "");
    let tc = resp.choices[0].message.tool_calls.as_ref().unwrap();
    assert_eq!(tc.len(), 1);
    assert_eq!(tc[0].function.name, "bash");
}

#[test]
fn convert_messages_structured_with_tool_parts() {
    let messages = vec![
        Message::from_parts(
            Role::Assistant,
            vec![
                MessagePart::Text {
                    text: "Running command".into(),
                },
                MessagePart::ToolUse {
                    id: "call_1".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command": "ls"}),
                },
            ],
        ),
        Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "call_1".into(),
                content: "file1.rs".into(),
                is_error: false,
            }],
        ),
    ];
    let result = convert_messages_structured(&messages, ImageInput::Send);
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].role, "assistant");
    assert!(result[0].tool_calls.is_some());
    assert_eq!(result[1].role, "tool");
    assert_eq!(
        result[1]
            .tool_call_id
            .as_ref()
            .map(zeph_common::ToolCallId::as_str),
        Some("call_1")
    );
}

#[test]
fn turn_context_reaches_every_openai_conversion() {
    use crate::testing::{TURN_CONTEXT_REQUEST_TEXT, turn_context_message};

    let messages = vec![turn_context_message()];
    assert_eq!(
        as_text(&convert_messages(&messages, ImageInput::Send)[0].content),
        TURN_CONTEXT_REQUEST_TEXT
    );
    assert_eq!(
        structured_text(&convert_messages_structured(&messages, ImageInput::Send)[0]),
        Some(TURN_CONTEXT_REQUEST_TEXT)
    );
    let with_image = {
        let mut msg = turn_context_message();
        msg.parts.push(MessagePart::Image(Box::new(ImageData {
            data: vec![1, 2, 3],
            mime_type: "image/png".into(),
        })));
        msg
    };
    let with_image = [with_image];
    let vision = convert_messages(&with_image, ImageInput::Send);
    assert_matches!(
        parts(&vision[0].content),
        [OpenAiContentPart::Text { text }, OpenAiContentPart::ImageUrl { .. }]
            if text == TURN_CONTEXT_REQUEST_TEXT
    );
}

#[test]
fn convert_messages_structured_plain_messages() {
    let messages = vec![Message::from_legacy(Role::User, "hello")];
    let result = convert_messages_structured(&messages, ImageInput::Send);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].role, "user");
    assert_eq!(structured_text(&result[0]), Some("hello"));
    assert!(result[0].tool_calls.is_none());
}

#[test]
fn convert_messages_structured_assistant_tool_only_content_is_none() {
    // When assistant message has tool_calls but no text, content must be None (not "")
    // OpenAI API rejects "content": "" combined with "tool_calls" with HTTP 400.
    // A following ToolResult message keeps the pair matched so the orphan-repair pass
    // (issue #6781) does not downgrade it — see the trailing-unanswered test below for
    // that case.
    let messages = vec![
        Message::from_parts(
            Role::Assistant,
            vec![MessagePart::ToolUse {
                id: "call_1".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "ls"}),
            }],
        ),
        Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "call_1".into(),
                content: "file1.rs".into(),
                is_error: false,
            }],
        ),
    ];
    let result = convert_messages_structured(&messages, ImageInput::Send);
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].role, "assistant");
    assert!(
        result[0].content.is_none(),
        "content must be None (not \"\") for tool-only assistant messages"
    );
    assert!(result[0].tool_calls.is_some());
}

#[test]
fn convert_messages_structured_trailing_unanswered_tool_use_is_downgraded_to_text() {
    // #6781: a trailing ToolUse with no following ToolResult is orphaned — matching the
    // Claude request builder's repair (#6770/#6771), it is downgraded to text instead of
    // being sent as a dangling tool_calls entry the API can never resolve.
    let messages = vec![Message::from_parts(
        Role::Assistant,
        vec![MessagePart::ToolUse {
            id: "call_1".into(),
            name: "bash".into(),
            input: serde_json::json!({"command": "ls"}),
        }],
    )];
    let result = convert_messages_structured(&messages, ImageInput::Send);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].role, "assistant");
    assert!(
        result[0].tool_calls.is_none(),
        "the orphaned call must not survive as tool_calls"
    );
    let content = structured_text(&result[0]).expect("downgraded marker must survive as text");
    assert!(
        content.contains("bash"),
        "downgrade marker must name the tool"
    );
}

#[test]
fn convert_messages_structured_leading_unmatched_tool_result_is_downgraded_to_text() {
    // #6781: a ToolResult with no preceding matching ToolUse (e.g. after a trim boundary)
    // must not be sent as a "tool" role message — OpenAI rejects a tool_call_id with no
    // corresponding tool_calls entry earlier in the request.
    let messages = vec![Message::from_parts(
        Role::User,
        vec![MessagePart::ToolResult {
            tool_use_id: "call_orphan".into(),
            content: "leftover output".into(),
            is_error: false,
        }],
    )];
    let result = convert_messages_structured(&messages, ImageInput::Send);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].role, "user");
    assert!(
        result[0].tool_call_id.is_none(),
        "the orphaned result must not survive as a tool-role message"
    );
    let content = structured_text(&result[0]).expect("downgraded marker must survive as text");
    assert!(content.contains("leftover output"));
}

#[test]
fn convert_messages_structured_multiple_orphaned_tool_use_ids_in_one_message_are_all_downgraded() {
    // Parity with tool_pairing's own
    // multiple_consecutive_orphaned_tool_use_ids_in_one_message_are_all_stripped: a trailing
    // assistant message with several ToolUse parts and no following ToolResult message must
    // have every one of them downgraded, not just the first.
    let messages = vec![Message::from_parts(
        Role::Assistant,
        vec![
            MessagePart::ToolUse {
                id: "call_1".into(),
                name: "bash".into(),
                input: serde_json::json!({}),
            },
            MessagePart::ToolUse {
                id: "call_2".into(),
                name: "read_file".into(),
                input: serde_json::json!({}),
            },
            MessagePart::ToolUse {
                id: "call_3".into(),
                name: "grep".into(),
                input: serde_json::json!({}),
            },
        ],
    )];
    let result = convert_messages_structured(&messages, ImageInput::Send);
    assert_eq!(result.len(), 1);
    assert!(
        result[0].tool_calls.is_none(),
        "none of the three orphaned calls may survive as tool_calls"
    );
    let content =
        structured_text(&result[0]).expect("all three downgraded markers must survive as text");
    assert!(content.contains("bash"));
    assert!(content.contains("read_file"));
    assert!(content.contains("grep"));
}

#[test]
fn convert_messages_structured_dedupes_colliding_tool_call_ids() {
    // Simulates the #6501 scenario: an upstream backend re-mints a tool_call.id that
    // collides with one still present earlier in history after Focus compaction shrinks
    // the perceived context window. Unrelated messages sit between the two round trips
    // to mirror a post-compaction gap.
    let messages = vec![
        Message::from_parts(
            Role::Assistant,
            vec![MessagePart::ToolUse {
                id: "call_1".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "ls"}),
            }],
        ),
        Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "call_1".into(),
                content: "file1.rs".into(),
                is_error: false,
            }],
        ),
        Message::from_legacy(Role::Assistant, "unrelated turn in between"),
        Message::from_legacy(Role::User, "unrelated follow-up"),
        Message::from_parts(
            Role::Assistant,
            vec![MessagePart::ToolUse {
                id: "call_1".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "pwd"}),
            }],
        ),
        Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "call_1".into(),
                content: "/tmp".into(),
                is_error: false,
            }],
        ),
    ];

    let result = convert_messages_structured(&messages, ImageInput::Send);
    assert_eq!(result.len(), 6);

    // First round trip keeps its original id.
    let first_call_id = result[0].tool_calls.as_ref().unwrap()[0].id.clone();
    assert_eq!(first_call_id, "call_1");
    assert_eq!(
        result[1]
            .tool_call_id
            .as_ref()
            .map(zeph_common::ToolCallId::as_str),
        Some("call_1")
    );

    // Second round trip's colliding id must be rewritten to something unique...
    let second_call_id = result[4].tool_calls.as_ref().unwrap()[0].id.clone();
    assert_ne!(
        second_call_id, "call_1",
        "colliding tool_call.id must be rewritten"
    );
    assert_ne!(second_call_id, first_call_id);

    // ...and its paired tool-result message must carry the same rewritten id.
    assert_eq!(
        result[5]
            .tool_call_id
            .as_ref()
            .map(zeph_common::ToolCallId::as_str),
        Some(second_call_id.as_str())
    );
}

#[test]
fn convert_messages_structured_preserves_unique_tool_call_ids() {
    // No collisions in this history — ids must pass through unchanged.
    let messages = vec![
        Message::from_parts(
            Role::Assistant,
            vec![MessagePart::ToolUse {
                id: "call_1".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "ls"}),
            }],
        ),
        Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "call_1".into(),
                content: "file1.rs".into(),
                is_error: false,
            }],
        ),
        Message::from_parts(
            Role::Assistant,
            vec![MessagePart::ToolUse {
                id: "call_2".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "pwd"}),
            }],
        ),
        Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "call_2".into(),
                content: "/tmp".into(),
                is_error: false,
            }],
        ),
    ];

    let result = convert_messages_structured(&messages, ImageInput::Send);
    assert_eq!(result[0].tool_calls.as_ref().unwrap()[0].id, "call_1");
    assert_eq!(
        result[1]
            .tool_call_id
            .as_ref()
            .map(zeph_common::ToolCallId::as_str),
        Some("call_1")
    );
    assert_eq!(result[2].tool_calls.as_ref().unwrap()[0].id, "call_2");
    assert_eq!(
        result[3]
            .tool_call_id
            .as_ref()
            .map(zeph_common::ToolCallId::as_str),
        Some("call_2")
    );
}

#[test]
fn convert_messages_structured_dedupes_triple_collision_fifo() {
    // Same original id reused three times across the history (e.g. two Focus-compaction
    // resets in the same session). Each collision must mint its own fresh id, and each
    // tool-role response must pair with the correct occurrence in call order (FIFO).
    fn round_trip(cmd: &str, output: &str) -> [Message; 2] {
        [
            Message::from_parts(
                Role::Assistant,
                vec![MessagePart::ToolUse {
                    id: "call_1".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command": cmd}),
                }],
            ),
            Message::from_parts(
                Role::User,
                vec![MessagePart::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: output.into(),
                    is_error: false,
                }],
            ),
        ]
    }

    let mut messages = Vec::new();
    messages.extend(round_trip("ls", "file1.rs"));
    messages.extend(round_trip("pwd", "/tmp"));
    messages.extend(round_trip("whoami", "root"));

    let result = convert_messages_structured(&messages, ImageInput::Send);
    assert_eq!(result.len(), 6);

    let call_ids: Vec<zeph_common::ToolCallId> = (0..3)
        .map(|i| result[i * 2].tool_calls.as_ref().unwrap()[0].id.clone())
        .collect();

    // First occurrence keeps the original id; the other two must be rewritten to
    // something unique, and all three must be pairwise distinct.
    assert_eq!(call_ids[0], "call_1");
    assert_ne!(call_ids[1], "call_1");
    assert_ne!(call_ids[2], "call_1");
    assert_ne!(call_ids[1], call_ids[2]);

    // Each tool-role response must carry the id of its own round trip, in order.
    for i in 0..3 {
        assert_eq!(
            result[i * 2 + 1]
                .tool_call_id
                .as_ref()
                .map(zeph_common::ToolCallId::as_str),
            Some(call_ids[i].as_str()),
            "round trip {i} response must pair with its own call id"
        );
    }
}

#[test]
fn convert_messages_structured_dedupes_multiple_colliding_calls_in_one_message() {
    // A single assistant turn issues two tool_calls, and both individually collide with
    // distinct earlier ids. Rewriting must be per-call independent — no cross-contamination
    // between the two rewritten ids or their paired responses.
    let messages = vec![
        Message::from_parts(
            Role::Assistant,
            vec![MessagePart::ToolUse {
                id: "call_1".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "ls"}),
            }],
        ),
        Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "call_1".into(),
                content: "file1.rs".into(),
                is_error: false,
            }],
        ),
        Message::from_parts(
            Role::Assistant,
            vec![MessagePart::ToolUse {
                id: "call_2".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "pwd"}),
            }],
        ),
        Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "call_2".into(),
                content: "/tmp".into(),
                is_error: false,
            }],
        ),
        // One assistant turn re-issuing both call_1 and call_2 — both collide.
        Message::from_parts(
            Role::Assistant,
            vec![
                MessagePart::ToolUse {
                    id: "call_1".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command": "date"}),
                },
                MessagePart::ToolUse {
                    id: "call_2".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command": "whoami"}),
                },
            ],
        ),
        Message::from_parts(
            Role::User,
            vec![
                MessagePart::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "Mon Jul 20".into(),
                    is_error: false,
                },
                MessagePart::ToolResult {
                    tool_use_id: "call_2".into(),
                    content: "root".into(),
                    is_error: false,
                },
            ],
        ),
    ];

    let result = convert_messages_structured(&messages, ImageInput::Send);
    // Messages 4 and 5 are the second-round assistant turn (2 tool_calls) and the two
    // resulting tool-role response messages (7 total structured messages).
    assert_eq!(result.len(), 7);

    let second_calls = result[4].tool_calls.as_ref().unwrap();
    assert_eq!(second_calls.len(), 2);
    let rewritten_call_1 = second_calls[0].id.clone();
    let rewritten_call_2 = second_calls[1].id.clone();

    assert_ne!(rewritten_call_1, "call_1");
    assert_ne!(rewritten_call_2, "call_2");
    assert_ne!(
        rewritten_call_1, rewritten_call_2,
        "independently rewritten ids must not collide with each other"
    );

    // Responses are messages 5 and 6, in the same order as the calls that produced them.
    assert_eq!(
        result[5]
            .tool_call_id
            .as_ref()
            .map(zeph_common::ToolCallId::as_str),
        Some(rewritten_call_1.as_str()),
        "first response must pair with the rewritten call_1, not call_2's id"
    );
    assert_eq!(
        result[6]
            .tool_call_id
            .as_ref()
            .map(zeph_common::ToolCallId::as_str),
        Some(rewritten_call_2.as_str()),
        "second response must pair with the rewritten call_2, not call_1's id"
    );
}

#[test]
fn dedupe_tool_call_ids_orphaned_call_without_response_does_not_panic() {
    // A colliding tool_calls entry with no matching tool-role response anywhere in the
    // request (e.g. response was dropped by upstream compaction). Must not panic and must
    // still mint a fresh, unique id for the orphaned call.
    let mut messages = vec![
        StructuredApiMessage {
            role: "assistant".to_owned(),
            content: None,
            tool_calls: Some(vec![OpenAiToolCallOut {
                id: "call_1".to_owned().into(),
                r#type: "function".to_owned(),
                function: OpenAiFunctionCall {
                    name: "bash".to_owned(),
                    arguments: "{}".to_owned(),
                },
            }]),
            tool_call_id: None,
        },
        // Second occurrence of call_1 with no paired "tool" response message at all.
        StructuredApiMessage {
            role: "assistant".to_owned(),
            content: None,
            tool_calls: Some(vec![OpenAiToolCallOut {
                id: "call_1".to_owned().into(),
                r#type: "function".to_owned(),
                function: OpenAiFunctionCall {
                    name: "bash".to_owned(),
                    arguments: "{}".to_owned(),
                },
            }]),
            tool_call_id: None,
        },
    ];

    dedupe_tool_call_ids(&mut messages);

    assert_eq!(messages[0].tool_calls.as_ref().unwrap()[0].id, "call_1");
    let rewritten = messages[1].tool_calls.as_ref().unwrap()[0].id.clone();
    assert_ne!(rewritten, "call_1");
}

#[test]
fn dedupe_tool_call_ids_tool_message_without_pending_entry_is_unchanged() {
    // A "tool" role message whose tool_call_id never collided (no entry in `pending`)
    // must pass through unmodified rather than panicking on a missing map lookup.
    let mut messages = vec![StructuredApiMessage {
        role: "tool".to_owned(),
        content: Some(text_content("output")),
        tool_calls: None,
        tool_call_id: Some("never_collided".to_owned().into()),
    }];

    dedupe_tool_call_ids(&mut messages);

    assert_eq!(
        messages[0]
            .tool_call_id
            .as_ref()
            .map(zeph_common::ToolCallId::as_str),
        Some("never_collided"),
        "tool_call_id with no pending rewrite must be left untouched"
    );
}

#[test]
fn dedupe_tool_call_ids_empty_tool_calls_array_does_not_panic() {
    let mut messages = vec![StructuredApiMessage {
        role: "assistant".to_owned(),
        content: Some(text_content("no calls here")),
        tool_calls: Some(vec![]),
        tool_call_id: None,
    }];

    dedupe_tool_call_ids(&mut messages);

    assert!(messages[0].tool_calls.as_ref().unwrap().is_empty());
}

#[test]
fn parse_usage_with_cached_tokens() {
    let json = r#"{
            "prompt_tokens": 2006,
            "completion_tokens": 300,
            "prompt_tokens_details": {
                "cached_tokens": 1920
            }
        }"#;
    let usage: OpenAiUsage = serde_json::from_str(json).unwrap();
    assert_eq!(usage.prompt_tokens, 2006);
    assert_eq!(usage.completion_tokens, 300);
    assert_eq!(usage.prompt_tokens_details.unwrap().cached_tokens, 1920);
}

#[test]
fn parse_usage_without_cached_tokens() {
    let json = r#"{"prompt_tokens": 100, "completion_tokens": 50}"#;
    let usage: OpenAiUsage = serde_json::from_str(json).unwrap();
    assert!(usage.prompt_tokens_details.is_none());
}

#[test]
fn parse_chat_response_with_usage() {
    let json = r#"{
            "choices": [{"message": {"content": "Hello!"}}],
            "usage": {
                "prompt_tokens": 500,
                "completion_tokens": 100,
                "prompt_tokens_details": {"cached_tokens": 400}
            }
        }"#;
    let resp: OpenAiChatResponse = serde_json::from_str(json).unwrap();
    let usage = resp.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 500);
    assert_eq!(usage.prompt_tokens_details.unwrap().cached_tokens, 400);
}

#[test]
fn parse_chat_response_without_usage() {
    let json = r#"{"choices":[{"message":{"content":"Hi"}}]}"#;
    let resp: OpenAiChatResponse = serde_json::from_str(json).unwrap();
    assert!(resp.usage.is_none());
}

#[test]
fn last_cache_usage_initially_none() {
    let p = test_provider();
    assert!(
        p.last_response_usage()
            .and_then(|u| u.cache)
            .map(|c| (c.creation, c.read))
            .is_none()
    );
}

#[test]
fn last_usage_initially_none() {
    let p = test_provider();
    assert!(
        p.last_response_usage()
            .map(|u| (u.input, u.output))
            .is_none()
    );
}

#[test]
fn store_cache_usage_stores_token_counts() {
    let p = test_provider();
    let usage = OpenAiUsage {
        prompt_tokens: 1000,
        completion_tokens: 200,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    };
    p.store_cache_usage(&usage);
    let (prompt, completion) = p
        .last_response_usage()
        .map(|u| (u.input, u.output))
        .unwrap();
    assert_eq!(prompt, 1000);
    assert_eq!(completion, 200);
}

#[test]
fn clone_resets_last_usage() {
    let p = test_provider();
    let usage = OpenAiUsage {
        prompt_tokens: 500,
        completion_tokens: 100,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    };
    p.store_cache_usage(&usage);
    assert!(
        p.last_response_usage()
            .map(|u| (u.input, u.output))
            .is_some()
    );
    let cloned = p.clone();
    assert!(
        cloned
            .last_response_usage()
            .map(|u| (u.input, u.output))
            .is_none()
    );
}

#[test]
fn store_and_retrieve_cache_usage() {
    let p = test_provider();
    let usage = OpenAiUsage {
        prompt_tokens: 1000,
        completion_tokens: 200,
        prompt_tokens_details: Some(PromptTokensDetails { cached_tokens: 800 }),
        completion_tokens_details: None,
    };
    p.store_cache_usage(&usage);
    let (creation, read) = p
        .last_response_usage()
        .and_then(|u| u.cache)
        .map(|c| (c.creation, c.read))
        .unwrap();
    assert_eq!(creation, 0);
    assert_eq!(read, 800);
}

#[test]
fn store_cache_usage_zero_cached_tokens_not_stored() {
    let p = test_provider();
    let usage = OpenAiUsage {
        prompt_tokens: 100,
        completion_tokens: 50,
        prompt_tokens_details: Some(PromptTokensDetails { cached_tokens: 0 }),
        completion_tokens_details: None,
    };
    p.store_cache_usage(&usage);
    assert!(
        p.last_response_usage()
            .and_then(|u| u.cache)
            .map(|c| (c.creation, c.read))
            .is_none()
    );
}

#[test]
fn clone_resets_last_cache() {
    let p = test_provider();
    let usage = OpenAiUsage {
        prompt_tokens: 500,
        completion_tokens: 100,
        prompt_tokens_details: Some(PromptTokensDetails { cached_tokens: 400 }),
        completion_tokens_details: None,
    };
    p.store_cache_usage(&usage);
    assert!(
        p.last_response_usage()
            .and_then(|u| u.cache)
            .map(|c| (c.creation, c.read))
            .is_some()
    );
    let cloned = p.clone();
    assert!(
        cloned
            .last_response_usage()
            .and_then(|u| u.cache)
            .map(|c| (c.creation, c.read))
            .is_none()
    );
}

#[test]
fn convert_messages_vision_produces_data_uri() {
    let data = vec![0xFFu8, 0xD8, 0xFF]; // JPEG magic bytes
    let msg = Message::from_parts(
        Role::User,
        vec![
            MessagePart::Text {
                text: "describe this".into(),
            },
            MessagePart::Image(Box::new(ImageData {
                data: data.clone(),
                mime_type: "image/jpeg".into(),
            })),
        ],
    );
    let messages = [msg];
    let converted = convert_messages(&messages, ImageInput::Send);
    assert_eq!(converted.len(), 1);
    assert_eq!(converted[0].role, "user");
    // Should have text part + image_url part
    let content = parts(&converted[0].content);
    assert_eq!(content.len(), 2);
    match &content[0] {
        OpenAiContentPart::Text { text } => assert_eq!(text, "describe this"),
        OpenAiContentPart::ImageUrl { .. } => panic!("expected Text part first"),
    }
    match &content[1] {
        OpenAiContentPart::ImageUrl { image_url } => {
            use base64::{Engine, engine::general_purpose::STANDARD};
            let expected = format!("data:image/jpeg;base64,{}", STANDARD.encode(&data));
            assert_eq!(image_url.url, expected);
        }
        OpenAiContentPart::Text { .. } => panic!("expected ImageUrl part second"),
    }
}

#[test]
fn convert_messages_vision_text_only_message() {
    let msg = Message::from_legacy(Role::System, "system prompt");
    let messages = [msg];
    let converted = convert_messages(&messages, ImageInput::Send);
    assert_eq!(converted.len(), 1);
    assert_eq!(converted[0].role, "system");
    assert_eq!(as_text(&converted[0].content), "system prompt");
}

#[test]
fn convert_messages_vision_image_only_no_text_part() {
    let msg = Message::from_parts(
        Role::User,
        vec![MessagePart::Image(Box::new(ImageData {
            data: vec![1],
            mime_type: "image/png".into(),
        }))],
    );
    let messages = [msg];
    let converted = convert_messages(&messages, ImageInput::Send);
    // No text parts collected → only image_url
    assert_matches!(
        parts(&converted[0].content),
        [OpenAiContentPart::ImageUrl { .. }]
    );
}

#[test]
fn cache_slug_openai() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.cache_slug(), "api_openai_com");
}

#[test]
fn cache_slug_custom_host() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://my-llm.example.com/v1".into(),
        model: "model".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.cache_slug(), "my_llm_example_com");
}

#[test]
fn cache_slug_localhost_with_port() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "http://localhost:8080/v1".into(),
        model: "model".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert_eq!(p.cache_slug(), "localhost_8080");
}

#[test]
fn cache_slug_leaves_userinfo_out() {
    assert_eq!(
        endpoint_cache_slug("http://user:secret@llm.example.com:8000/v1"),
        "llm_example_com_8000"
    );
}

// Tests for list_models_remote JSON response parsing (inline, no HTTP server needed).
#[test]
fn list_models_response_parses_data_array() {
    let page = serde_json::json!({
        "data": [
            {"id": "gpt-4o", "created": 1_700_000_000i64},
            {"id": "gpt-3.5-turbo", "created": 1_600_000_000i64}
        ]
    });
    let models: Vec<crate::model_cache::RemoteModelInfo> = page
        .get("data")
        .and_then(|v| v.as_array())
        .map_or_default(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let id = item.get("id")?.as_str()?.to_string();
                    let created_at = item.get("created").and_then(serde_json::Value::as_i64);
                    Some(crate::model_cache::RemoteModelInfo {
                        display_name: id.clone(),
                        id,
                        context_window: None,
                        created_at,
                    })
                })
                .collect()
        });
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "gpt-4o");
    assert_eq!(models[0].created_at, Some(1_700_000_000));
    assert_eq!(models[1].id, "gpt-3.5-turbo");
}

#[test]
fn list_models_response_empty_data_array() {
    let page = serde_json::json!({"data": []});
    let models: Vec<crate::model_cache::RemoteModelInfo> = page
        .get("data")
        .and_then(|v| v.as_array())
        .map_or_default(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let id = item.get("id")?.as_str()?.to_string();
                    Some(crate::model_cache::RemoteModelInfo {
                        display_name: id.clone(),
                        id,
                        context_window: None,
                        created_at: None,
                    })
                })
                .collect()
        });
    assert_eq!(models.len(), 0);
}

#[test]
fn list_models_response_missing_data_key_returns_empty() {
    let page = serde_json::json!({"error": "some error"});
    let models: Vec<crate::model_cache::RemoteModelInfo> = page
        .get("data")
        .and_then(|v| v.as_array())
        .map_or_default(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let id = item.get("id")?.as_str()?.to_string();
                    Some(crate::model_cache::RemoteModelInfo {
                        display_name: id.clone(),
                        id,
                        context_window: None,
                        created_at: None,
                    })
                })
                .collect()
        });
    assert_eq!(models.len(), 0);
}

#[tokio::test]
async fn list_models_remote_http_error_propagates() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(500).set_body_string("Internal Server Error"))
        .mount(&server)
        .await;

    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "key".into(),
        base_url: server.uri(),
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let result = p.list_models_remote().await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("500"));
}

// ------------------------------------------------------------------
// Wiremock HTTP-level tests using fixture helpers from testing module
// ------------------------------------------------------------------

#[tokio::test]
async fn chat_happy_path_wiremock() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer};

    use crate::testing::openai_chat_response;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(openai_chat_response("hello from mock"))
        .mount(&server)
        .await;

    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test".into(),
        base_url: server.uri(),
        model: "gpt-4o".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message {
        role: Role::User,
        content: "hi".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];
    let result = p.chat(&messages).await.unwrap();
    assert_eq!(result, "hello from mock");
}

#[tokio::test]
async fn chat_with_tools_handles_null_assistant_content() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let response = serde_json::json!({
        "choices": [{
            "message": {
                "content": null,
                "tool_calls": [{
                    "id": "call_123",
                    "type": "function",
                    "function": {
                        "name": "bash",
                        "arguments": "{\"command\":\"ls\"}"
                    }
                }]
            }
        }]
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .mount(&server)
        .await;

    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test".into(),
        base_url: server.uri(),
        model: "gpt-4o".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message {
        role: Role::User,
        content: "hi".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];
    let tools = vec![ToolDefinition {
        name: "bash".into(),
        description: "Execute a shell command".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"]
        }),
        output_schema: None,
    }];

    let result = p.chat_with_tools(&messages, &tools).await.unwrap();
    match result {
        ChatResponse::ToolUse { content, .. } => {
            let text = content.text();
            let tool_calls: Vec<_> = content.tool_calls().cloned().collect();
            assert_eq!(text, None);
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].id, "call_123");
            assert_eq!(tool_calls[0].name, "bash");
            assert_eq!(tool_calls[0].input, serde_json::json!({"command": "ls"}));
        }
        other @ ChatResponse::Text { .. } => panic!("expected ToolUse response, got {other:?}"),
    }
}

#[tokio::test]
async fn chat_with_tools_reasoning_effort_400_enriches_message() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let error_body = serde_json::json!({
        "error": {
            "message": "Function tools with reasoning_effort are not supported for \
                        gpt-5.4-mini in /v1/chat/completions. Please use /v1/responses instead.",
            "type": "invalid_request_error"
        }
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(error_body))
        .mount(&server)
        .await;

    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test".into(),
        base_url: server.uri(),
        model: "gpt-5.4-mini".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: Some("high".into()),
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message {
        role: Role::User,
        content: "hi".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];
    let tools = vec![ToolDefinition {
        name: "bash".into(),
        description: "Execute a shell command".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"]
        }),
        output_schema: None,
    }];

    let err = p.chat_with_tools(&messages, &tools).await.unwrap_err();
    match err {
        LlmError::ModelCapabilityMismatch { message, .. } => {
            assert!(
                message.contains("reasoning_effort"),
                "expected enriched message to mention reasoning_effort, got: {message}"
            );
            assert!(
                message.contains("Unset"),
                "expected enriched message to suggest unsetting reasoning_effort, got: {message}"
            );
        }
        other => panic!("expected ModelCapabilityMismatch, got: {other:?}"),
    }
}

#[tokio::test]
async fn chat_with_tools_reasoning_effort_none_400_passes_through_raw_message() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let raw_message = "Function tools with reasoning_effort are not supported for \
                        gpt-5.4-mini in /v1/chat/completions. Please use /v1/responses instead.";
    let error_body = serde_json::json!({
        "error": {
            "message": raw_message,
            "type": "invalid_request_error"
        }
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(error_body))
        .mount(&server)
        .await;

    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test".into(),
        base_url: server.uri(),
        model: "gpt-5.4-mini".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message {
        role: Role::User,
        content: "hi".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];
    let tools = vec![ToolDefinition {
        name: "bash".into(),
        description: "Execute a shell command".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"]
        }),
        output_schema: None,
    }];

    let err = p.chat_with_tools(&messages, &tools).await.unwrap_err();
    match err {
        LlmError::InvalidInput { message, .. } => {
            assert!(
                message.contains(raw_message),
                "expected raw passthrough message, got: {message}"
            );
            assert!(
                !message.contains("Unset"),
                "guard must not misfire when reasoning_effort is unset, got: {message}"
            );
        }
        other => panic!("expected InvalidInput, got: {other:?}"),
    }
}

// #6737: tried `start_paused = true` here (real backoff sleeps in send_with_retry made this
// test take ~7s wall-clock) — reverted. This test's client is `llm_client(600)`, which arms a
// real connect_timeout(30s) + timeout(600s); under the paused clock those become the "next
// armed timer" tokio auto-advances to whenever the wiremock response doesn't land inside a
// given zero-duration I/O poll, racing a spurious `Http`/timeout error against the intended
// `RateLimited` retry-exhaustion path. Confirmed empirically: paused, this test fails
// nondeterministically with a `ConnectError(..., TimedOut)` instead of `RateLimited`. Left on
// real time. The assertion below is still tightened (was a bare `is_err()`), which is worth
// keeping regardless.
#[tokio::test]
async fn chat_429_rate_limit_propagates() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer};

    use crate::testing::openai_rate_limit_response;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(openai_rate_limit_response())
        .mount(&server)
        .await;

    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test".into(),
        base_url: server.uri(),
        model: "gpt-4o".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message {
        role: Role::User,
        content: "hi".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];
    let result = p.chat(&messages).await;
    assert_matches!(
        result,
        Err(LlmError::RateLimited),
        "expected RateLimited (429 propagated through retry exhaustion), got: {result:?}"
    );
}

#[tokio::test]
async fn chat_401_auth_error_propagates() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer};

    use crate::testing::openai_auth_error_response;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(openai_auth_error_response())
        .mount(&server)
        .await;

    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "bad-key".into(),
        base_url: server.uri(),
        model: "gpt-4o".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message {
        role: Role::User,
        content: "hi".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];
    let result = p.chat(&messages).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn chat_500_server_error_propagates() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer};

    use crate::testing::openai_server_error_response;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(openai_server_error_response())
        .mount(&server)
        .await;

    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test".into(),
        base_url: server.uri(),
        model: "gpt-4o".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message {
        role: Role::User,
        content: "hi".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];
    let result = p.chat(&messages).await;
    assert!(result.is_err());
}

/// Spawn a minimal HTTP server that returns a fixed response for each connection in order.
/// Mirrors the mock server used in `retry.rs` and `gemini/tests.rs` to exercise real
/// retry-then-succeed behavior over the wire (wiremock has no built-in way to fail N
/// times then succeed on the same route).
async fn spawn_sequenced_mock_server(
    responses: Vec<&'static str>,
) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let handle = tokio::spawn(async move {
        for resp in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let (reader, mut writer) = stream.split();
                let mut buf_reader = BufReader::new(reader);
                let mut line = String::new();
                loop {
                    line.clear();
                    buf_reader.read_line(&mut line).await.unwrap_or(0);
                    if line == "\r\n" || line == "\n" || line.is_empty() {
                        break;
                    }
                }
                writer.write_all(resp.as_bytes()).await.ok();
            });
        }
    });

    (port, handle)
}

#[tokio::test]
async fn chat_with_tools_retries_on_429_then_succeeds() {
    let rate_limit_response =
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
    let ok_body = serde_json::json!({
        "choices": [{
            "message": {
                "content": "done",
                "tool_calls": null
            }
        }]
    })
    .to_string();
    let ok_response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        ok_body.len(),
        ok_body
    );
    let (port, _handle) = spawn_sequenced_mock_server(vec![
        rate_limit_response,
        Box::leak(ok_response.into_boxed_str()),
    ])
    .await;

    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test".into(),
        base_url: format!("http://127.0.0.1:{port}"),
        model: "gpt-4o".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let messages = vec![Message {
        role: Role::User,
        content: "hi".into(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }];
    let tools = vec![ToolDefinition {
        name: "bash".into(),
        description: "Execute a shell command".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"]
        }),
        output_schema: None,
    }];

    let result = p.chat_with_tools(&messages, &tools).await;
    assert!(
        result.is_ok(),
        "expected chat_with_tools to retry past a transient 429 and succeed, got: {result:?}"
    );
    match result.unwrap() {
        ChatResponse::Text { text, .. } => assert_eq!(text, "done"),
        other => panic!("expected Text response, got {other:?}"),
    }
}

#[test]
fn with_generation_overrides_stores_overrides() {
    let provider = OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test".into(),
        base_url: "http://localhost".into(),
        model: "gpt-4o".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(provider.generation_overrides.is_none());
    let overrides = GenerationOverrides {
        temperature: Some(0.7),
        top_p: Some(0.95),
        top_k: None,
        frequency_penalty: Some(0.1),
        presence_penalty: Some(0.2),
        max_tokens: None,
    };
    let patched = provider.with_generation_overrides(overrides);
    let ov = patched
        .generation_overrides
        .as_ref()
        .expect("overrides set");
    assert_eq!(ov.temperature, Some(0.7));
    assert_eq!(ov.top_p, Some(0.95));
    assert_eq!(ov.frequency_penalty, Some(0.1));
    assert_eq!(ov.presence_penalty, Some(0.2));
}

#[test]
fn normalize_for_openai_strict_adds_additional_properties() {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "age": {"type": "integer"}
        }
    });
    normalize_for_openai_strict(&mut schema, 8);
    assert_eq!(schema["additionalProperties"], false);
    assert!(schema["required"].as_array().is_some());
    let required = schema["required"].as_array().unwrap();
    assert!(required.iter().any(|v| v == "name"));
    assert!(required.iter().any(|v| v == "age"));
}

#[test]
fn normalize_for_openai_strict_preserves_anyof_for_option() {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "value": {"type": "string"},
            "opt": {
                "anyOf": [{"type": "string"}, {"type": "null"}]
            }
        }
    });
    normalize_for_openai_strict(&mut schema, 8);
    let required = schema["required"].as_array().unwrap();
    assert!(required.iter().any(|v| v == "opt"));
    assert!(schema["properties"]["opt"].get("anyOf").is_some());
}

#[test]
fn inline_refs_openai_resolves_defs() {
    let mut schema = serde_json::json!({
        "$defs": {
            "Foo": {"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"]}
        },
        "type": "object",
        "properties": {
            "foo": {"$ref": "#/$defs/Foo"}
        }
    });
    inline_refs_openai(&mut schema, 8);
    assert!(schema.get("$defs").is_none());
    assert!(schema["properties"]["foo"].get("$ref").is_none());
    assert_eq!(schema["properties"]["foo"]["type"], "object");
}

#[test]
fn normalize_nested_objects_get_additional_properties() {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "inner": {
                "type": "object",
                "properties": {
                    "x": {"type": "string"}
                }
            }
        }
    });
    normalize_for_openai_strict(&mut schema, 16);
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["inner"]["additionalProperties"], false);
}

#[test]
fn convert_messages_structured_preserves_internal_variants() {
    // Recall/CodeContext/Summary/CrossSession in tool-use messages must not be silently dropped.
    // Previously, the wildcard `_ => {}` in convert_messages_structured() dropped these variants.
    let messages = vec![
        // Assistant message with Recall + ToolUse: Recall text must appear in content
        Message::from_parts(
            Role::Assistant,
            vec![
                MessagePart::Recall {
                    text: "past context".into(),
                },
                MessagePart::ToolUse {
                    id: "call_1".into(),
                    name: "search".into(),
                    input: serde_json::json!({}),
                },
            ],
        ),
        // User message with ToolResult + CodeContext: CodeContext must not be dropped
        Message::from_parts(
            Role::User,
            vec![
                MessagePart::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "result".into(),
                    is_error: false,
                },
                MessagePart::CodeContext {
                    text: "fn main() {}".into(),
                },
            ],
        ),
    ];
    let result = convert_messages_structured(&messages, ImageInput::Send);
    // Assistant message: content must include the Recall text
    assert_eq!(result[0].role, "assistant");
    assert_eq!(structured_text(&result[0]), Some("past context"));
    assert!(result[0].tool_calls.is_some());
    // User messages: ToolResult becomes role "tool", CodeContext becomes role "user"
    let tool_msg = result
        .iter()
        .find(|m| m.role == "tool")
        .expect("tool message");
    assert_eq!(structured_text(tool_msg), Some("result"));
    let user_msg = result
        .iter()
        .find(|m| m.role == "user")
        .expect("user message");
    assert_eq!(structured_text(user_msg), Some("fn main() {}"));
}

#[tokio::test]
async fn embed_batch_no_embedding_model_returns_error() {
    let p = test_provider_no_embed();
    let result = p.embed_batch(&["hello", "world"]).await;
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("embedding not supported")
    );
}

#[tokio::test]
async fn embed_batch_empty_returns_empty_without_network() {
    // Use provider with an unreachable endpoint — empty input must return immediately.
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "key".into(),
        base_url: "http://127.0.0.1:1".into(),
        model: "gpt-4o".into(),
        max_tokens: 4096,
        embedding_model: Some("text-embedding-3-small".into()),
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let result = p.embed_batch(&[]).await.unwrap();
    assert_eq!(result, [] as [Vec<f32>; 0]);
}

#[test]
fn output_schema_forwarding_enabled_appends_hint_openai() {
    let schema = serde_json::json!({"type": "object", "properties": {"temp": {"type": "number"}}});
    let desc = build_tool_description(
        "Get the weather",
        Some(&schema),
        true,
        512,
        usize::MAX,
        "get_weather",
    );
    assert!(
        desc.contains("Expected output schema"),
        "hint must appear in description when forward_output_schema=true"
    );
}

#[test]
fn output_schema_forwarding_disabled_no_hint_openai() {
    let schema = serde_json::json!({"type": "string"});
    let desc = build_tool_description(
        "Get the weather",
        Some(&schema),
        false,
        512,
        usize::MAX,
        "get_weather",
    );
    assert!(
        !desc.contains("Expected output schema"),
        "hint must NOT appear when forward_output_schema=false"
    );
}

#[test]
fn output_schema_forwarding_truncates_large_schema_openai() {
    let large_value = "x".repeat(600);
    let schema = serde_json::json!({"description": large_value});
    let desc = build_tool_description("Base", Some(&schema), true, 64, usize::MAX, "big_tool");
    assert!(
        desc.contains("too large"),
        "oversized schema must use stub message"
    );
}

#[test]
fn output_schema_forwarding_none_schema_unchanged_description_openai() {
    let desc = build_tool_description("Clean description", None, true, 512, usize::MAX, "my_tool");
    assert_eq!(
        desc, "Clean description",
        "description must be unchanged when output_schema is None even if forwarding is enabled"
    );
}

#[test]
fn test_openai_default_output_schema_hint_bytes_is_1024() {
    // Default budget is 1024 — a schema under 1024 bytes must not trigger the stub
    let schema =
        serde_json::json!({"type": "object", "properties": {"result": {"type": "string"}}});
    let compact = serde_json::to_string(&schema).unwrap();
    assert!(
        compact.len() < 1024,
        "test schema must be under 1024 bytes for this assertion to be meaningful"
    );
    let desc = build_tool_description(
        "Do something",
        Some(&schema),
        true,
        1024,
        usize::MAX,
        "do_something",
    );
    assert!(
        desc.contains("Expected output schema"),
        "schema under 1024 bytes must be forwarded, not stubbed"
    );
    assert!(
        !desc.contains("too large"),
        "schema under 1024 bytes must not trigger stub with default budget"
    );
}

#[test]
fn test_openai_stub_used_when_schema_exceeds_1024_bytes() {
    // Schema larger than 1024 bytes must produce the stub message
    let large_value = "y".repeat(1100);
    let schema = serde_json::json!({"description": large_value});
    let desc = build_tool_description("Tool", Some(&schema), true, 1024, usize::MAX, "large_tool");
    assert!(
        desc.contains("too large"),
        "schema exceeding 1024 bytes must use stub with default budget"
    );
}

#[test]
fn completion_tokens_o_series_uses_max_completion_tokens() {
    // Covers o1, o2, o3, o4 families including sub-variants — regression for #4598/#4600/#4602.
    for model in &[
        "o1", "o1-mini", "o1-pro", "o2", "o2-mini", "o3", "o3-mini", "o4-mini",
    ] {
        let ct = CompletionTokens::for_model(model, 512);
        let json = serde_json::to_string(&ct).unwrap();
        assert!(
            json.contains("\"max_completion_tokens\":512"),
            "{model} must use max_completion_tokens"
        );
        assert!(
            !json.contains("\"max_tokens\""),
            "{model} must not use max_tokens"
        );
    }
}

#[test]
fn completion_tokens_legacy_models_use_max_tokens() {
    for model in &["gpt-4o", "gpt-4-turbo", "gpt-3.5-turbo", "claude-3-opus"] {
        let ct = CompletionTokens::for_model(model, 256);
        let json = serde_json::to_string(&ct).unwrap();
        assert!(
            json.contains("\"max_tokens\":256"),
            "{model} must use max_tokens"
        );
        assert!(
            !json.contains("\"max_completion_tokens\""),
            "{model} must not use max_completion_tokens"
        );
    }
}

#[test]
fn starts_with_o_digit_accepts_o_followed_by_digit() {
    // Regression: o2 and o2-* were not matched before the starts_with_o_digit helper was added.
    for model in &[
        "o1",
        "o2",
        "o3",
        "o4",
        "o2-mini",
        "o3-mini-deep",
        "o9-future",
    ] {
        assert!(
            starts_with_o_digit(model),
            "{model} must be detected as o-series by starts_with_o_digit"
        );
    }
}

#[test]
fn starts_with_o_digit_rejects_non_o_series() {
    for model in &["gpt-4o", "ollama-llama3", "openai-gpt", "o-one", "oX", "o"] {
        assert!(
            !starts_with_o_digit(model),
            "{model} must not be detected as o-series by starts_with_o_digit"
        );
    }
}

#[test]
fn completion_tokens_override_forces_max_completion_tokens_for_legacy_model() {
    // A gpt-4o model would normally use max_tokens; override forces max_completion_tokens.
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: Some(CompletionTokensParam::MaxCompletionTokens),
        vision: None,
    });
    let json = serde_json::to_string(&p.completion_tokens()).unwrap();
    assert!(json.contains("\"max_completion_tokens\":1024"));
    assert!(!json.contains("\"max_tokens\""));
}

#[test]
fn completion_tokens_override_forces_max_tokens_for_o_series_model() {
    // An o1 model would normally use max_completion_tokens; override forces max_tokens.
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o1-mini".into(),
        max_tokens: 512,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: Some(CompletionTokensParam::MaxTokens),
        vision: None,
    });
    let json = serde_json::to_string(&p.completion_tokens()).unwrap();
    assert!(json.contains("\"max_tokens\":512"));
    assert!(!json.contains("\"max_completion_tokens\""));
}

#[test]
fn completion_tokens_override_none_falls_back_to_prefix_table() {
    // When override is None, the prefix table still works correctly.
    let p_legacy = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let json = serde_json::to_string(&p_legacy.completion_tokens()).unwrap();
    assert!(json.contains("\"max_tokens\":256"));

    let p_o = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o3-mini".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let json = serde_json::to_string(&p_o.completion_tokens()).unwrap();
    assert!(json.contains("\"max_completion_tokens\":256"));
}

#[test]
fn with_completion_tokens_param_builder_sets_override() {
    let p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "custom-ft-model-v1".into(),
        max_tokens: 2048,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    })
    .with_completion_tokens_param(CompletionTokensParam::MaxCompletionTokens);
    let json = serde_json::to_string(&p.completion_tokens()).unwrap();
    assert!(json.contains("\"max_completion_tokens\":2048"));
}

// ── reasoning_effort restore path (#5007 Phase 2) ──────────────────────────

#[test]
fn set_reasoning_effort_applies_value() {
    let mut p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o3".into(),
        max_tokens: 8192,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    assert!(p.reasoning_effort.is_none(), "starts without effort");
    p.set_reasoning_effort(Some("high".into()));
    assert_eq!(p.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn set_reasoning_effort_clears_value() {
    let mut p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o3".into(),
        max_tokens: 8192,
        embedding_model: None,
        reasoning_effort: Some("medium".into()),
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    p.set_reasoning_effort(None);
    assert!(p.reasoning_effort.is_none());
}

#[test]
fn any_provider_set_reasoning_effort_delegates_to_openai() {
    use crate::any::AnyProvider;
    let inner = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o3".into(),
        max_tokens: 8192,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let mut any = AnyProvider::OpenAi(inner);
    any.set_reasoning_effort(Some("high".into()));
    let AnyProvider::OpenAi(ref p) = any else {
        panic!("variant must remain OpenAi");
    };
    assert_eq!(p.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn any_provider_set_reasoning_effort_noop_for_non_openai() {
    use crate::any::AnyProvider;
    use crate::ollama::OllamaProvider;
    let mut any = AnyProvider::Ollama(OllamaProvider::new(
        "http://localhost:11434",
        "qwen3:8b".into(),
        "nomic-embed-text".into(),
    ));
    // Must not panic; Ollama silently ignores the call.
    any.set_reasoning_effort(Some("high".into()));
}

#[test]
fn set_reasoning_effort_rejects_invalid_value() {
    let mut p = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "o3".into(),
        max_tokens: 8192,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    p.set_reasoning_effort(Some("ultra".into()));
    assert!(
        p.reasoning_effort.is_none(),
        "invalid value must be rejected and field must remain None"
    );
}

#[test]
fn openai_config_debug_redacts_api_key() {
    let cfg = OpenAiConfig {
        api_key: "sk-SUPERSECRET".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o".into(),
        max_tokens: 4096,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    };
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("sk-SUPERSECRET"));
    assert!(dbg.contains("<redacted>"));
}

// --- #6814: agent-visibility filtering ---

fn hidden(role: Role, text: &str) -> Message {
    Message {
        metadata: MessageMetadata::user_only(),
        ..Message::from_legacy(role, text)
    }
}

fn tool_use_msg(id: &str) -> Message {
    Message::from_parts(
        Role::Assistant,
        vec![MessagePart::ToolUse {
            id: id.into(),
            name: "bash".into(),
            input: serde_json::json!({}),
        }],
    )
}

fn tool_result_msg(id: &str) -> Message {
    Message::from_parts(
        Role::User,
        vec![MessagePart::ToolResult {
            tool_use_id: id.into(),
            content: "out".into(),
            is_error: false,
        }],
    )
}

fn echo_tool() -> ToolDefinition {
    ToolDefinition {
        name: "bash".to_owned().into(),
        description: "run".to_owned(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        output_schema: None,
    }
}

#[test]
fn debug_request_json_plain_omits_user_only_messages() {
    let messages = vec![
        Message::from_legacy(Role::User, "visible question"),
        hidden(Role::Assistant, "SECRET-HIDDEN-ORIGINAL"),
    ];
    let json = test_provider()
        .debug_request_json(&messages, &[], false)
        .to_string();
    assert!(json.contains("visible question"));
    assert!(!json.contains("SECRET-HIDDEN-ORIGINAL"));
}

#[test]
fn debug_request_json_tools_omits_user_only_messages() {
    let messages = vec![
        Message::from_legacy(Role::User, "visible question"),
        hidden(Role::Assistant, "SECRET-HIDDEN-ORIGINAL"),
    ];
    let json = test_provider()
        .debug_request_json(&messages, &[echo_tool()], false)
        .to_string();
    assert!(json.contains("visible question"));
    assert!(!json.contains("SECRET-HIDDEN-ORIGINAL"));
}

#[test]
fn debug_request_json_vision_omits_user_only_messages() {
    let mut with_image = Message::from_parts(
        Role::User,
        vec![
            MessagePart::Text {
                text: "look".into(),
            },
            MessagePart::Image(Box::new(ImageData {
                data: vec![1, 2, 3],
                mime_type: "image/png".into(),
            })),
        ],
    );
    with_image.metadata = MessageMetadata::default();
    let messages = vec![
        with_image,
        hidden(Role::Assistant, "SECRET-HIDDEN-ORIGINAL"),
    ];
    let json = test_provider()
        .debug_request_json(&messages, &[], false)
        .to_string();
    assert!(json.contains("data:image/png;base64"));
    assert!(!json.contains("SECRET-HIDDEN-ORIGINAL"));
}

#[test]
fn hidden_image_is_not_sent() {
    let mut img = Message::from_parts(
        Role::User,
        vec![MessagePart::Image(Box::new(ImageData {
            data: vec![9],
            mime_type: "image/png".into(),
        }))],
    );
    img.metadata = MessageMetadata::user_only();
    assert!(convert_messages(&[img], ImageInput::Send).is_empty());
}

#[test]
fn hidden_pair_with_visible_summary_is_not_misclassified_as_orphans() {
    let mut req = tool_use_msg("t1");
    req.metadata = MessageMetadata::user_only();
    let mut resp = tool_result_msg("t1");
    resp.metadata = MessageMetadata::user_only();
    let summary = Message {
        metadata: MessageMetadata::agent_only(),
        ..Message::from_parts(
            Role::Assistant,
            vec![MessagePart::Summary {
                text: "ran bash".into(),
            }],
        )
    };
    let result = convert_messages_structured(
        &[Message::from_legacy(Role::User, "go"), req, resp, summary],
        ImageInput::Send,
    );
    let json = serde_json::to_string(&result).unwrap();
    assert!(!json.contains("tool_use"), "{json}");
    assert!(!json.contains("\"tool\""), "{json}");
    assert!(json.contains("ran bash"));
}

#[test]
fn visible_pair_straddling_a_hidden_message_stays_intact() {
    let result = convert_messages_structured(
        &[
            Message::from_legacy(Role::User, "go"),
            tool_use_msg("t1"),
            hidden(Role::User, "hidden in between"),
            tool_result_msg("t1"),
        ],
        ImageInput::Send,
    );
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("\"tool_call_id\":\"t1\""), "{json}");
    assert!(!json.contains("[tool result"), "{json}");
    assert!(!json.contains("hidden in between"));
}

// --- #6786: runtime note ---

fn tail_with_note() -> Vec<Message> {
    let mut tail = tool_result_msg("t1");
    tail.append_runtime_note("<runtime-note>NOTE</runtime-note>".into());
    vec![
        Message::from_legacy(Role::User, "go"),
        tool_use_msg("t1"),
        tail,
    ]
}

#[test]
fn runtime_note_is_a_user_message_after_the_tool_messages() {
    let result = convert_messages_structured(&tail_with_note(), ImageInput::Send);
    let roles: Vec<&str> = result.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "user"]);
    assert_eq!(
        structured_text(&result[3]),
        Some("<runtime-note>NOTE</runtime-note>")
    );
}

#[test]
fn plain_openai_path_includes_the_runtime_note_text() {
    let messages = tail_with_note();
    let converted = convert_messages(&messages, ImageInput::Send);
    assert!(as_text(&converted[2].content).contains("NOTE"));
    let json = test_provider()
        .debug_request_json(&messages, &[], false)
        .to_string();
    assert!(json.contains("NOTE"));
}

fn messages_with_marker_checkpoint() -> Vec<Message> {
    vec![
        Message::from_legacy(Role::System, "system prompt"),
        Message::from_legacy(Role::User, "hello"),
        Message {
            role: Role::System,
            content: "[focus checkpoint: MARKER-ONLY-TEXT]".into(),
            parts: vec![],
            metadata: MessageMetadata::marker(),
        },
    ]
}

#[test]
fn marker_checkpoint_never_reaches_the_openai_request() {
    let p = test_provider();
    let messages = messages_with_marker_checkpoint();
    for tools in [
        vec![],
        vec![ToolDefinition {
            name: "bash".into(),
            description: "d".into(),
            parameters: serde_json::json!({"type": "object"}),
            output_schema: None,
        }],
    ] {
        let json = p.debug_request_json(&messages, &tools, false).to_string();
        assert!(!json.contains("MARKER-ONLY-TEXT"), "{json}");
        assert!(json.contains("hello"));
    }
}

fn logprobs_test_provider(base_url: String) -> OpenAiProvider {
    OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test".into(),
        base_url,
        model: "gpt-4o".into(),
        max_tokens: 256,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    })
}

fn logprobs_test_messages() -> Vec<Message> {
    vec![Message::from_legacy(crate::provider::Role::User, "hi")]
}

fn chat_response_with_logprobs(logprobs: &[f64]) -> wiremock::ResponseTemplate {
    let content: Vec<_> = logprobs
        .iter()
        .map(|lp| serde_json::json!({ "token": "t", "logprob": lp }))
        .collect();
    wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "choices": [{
            "message": { "role": "assistant", "content": "answer" },
            "logprobs": { "content": content }
        }],
        "usage": { "prompt_tokens": 4, "completion_tokens": 2 }
    }))
}

#[tokio::test]
async fn chat_with_extras_requests_logprobs_and_reports_mean_nll() {
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_partial_json(serde_json::json!({ "logprobs": true })))
        .respond_with(chat_response_with_logprobs(&[-0.5, -1.5]))
        .mount(&server)
        .await;

    let p = logprobs_test_provider(server.uri());
    let (text, extras) = p.chat_with_extras(&logprobs_test_messages()).await.unwrap();
    assert_eq!(text, "answer");
    let entropy = extras.entropy.expect("entropy from logprobs");
    assert!((entropy - 1.0).abs() < 1e-9, "{entropy}");
}

#[tokio::test]
async fn chat_never_requests_logprobs() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(crate::testing::openai_chat_response("ok"))
        .mount(&server)
        .await;

    let p = logprobs_test_provider(server.uri());
    p.chat(&logprobs_test_messages()).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert!(!String::from_utf8_lossy(&requests[0].body).contains("logprobs"));
}

#[tokio::test]
async fn logprobs_rejection_retries_once_and_latches() {
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_partial_json(serde_json::json!({ "logprobs": true })))
        .respond_with(ResponseTemplate::new(400).set_body_string("logprobs not supported"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(crate::testing::openai_chat_response("plain"))
        .mount(&server)
        .await;

    let p = logprobs_test_provider(server.uri());
    let (text, extras) = p.chat_with_extras(&logprobs_test_messages()).await.unwrap();
    assert_eq!(text, "plain");
    assert_eq!(extras.entropy, None);

    p.chat_with_extras(&logprobs_test_messages()).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        3,
        "second call must skip the rejected parameter"
    );
    assert!(!String::from_utf8_lossy(&requests[2].body).contains("logprobs"));
}

#[test]
fn logprobs_latch_is_shared_by_clones() {
    let p = logprobs_test_provider("http://localhost".into());
    let clone = p.clone();
    p.logprobs_rejected.store(true, Ordering::Relaxed);
    assert!(clone.logprobs_rejected.load(Ordering::Relaxed));
}

#[tokio::test]
async fn unrelated_bad_request_is_not_latched() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_string("bad"))
        .mount(&server)
        .await;

    let p = logprobs_test_provider(server.uri());
    p.chat_with_extras(&logprobs_test_messages())
        .await
        .unwrap_err();
    assert!(!p.logprobs_rejected.load(Ordering::Relaxed));
}

/// A refusal carries `content: null`: it is billed, but it is not an answer. A successful empty
/// reply would let compaction drop history and stop the router from falling back.
#[tokio::test]
async fn null_content_reply_is_billed_and_is_an_empty_response() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(NULL_CONTENT_REPLY))
        .mount(&server)
        .await;
    let provider = logprobs_test_provider(server.uri());
    let messages = logprobs_test_messages();
    let billed = |provider: &OpenAiProvider| {
        let usage = provider.last_response_usage().unwrap();
        assert_eq!((usage.input, usage.output), (7, 2));
    };

    let chat = provider.chat(&messages).await;
    assert_matches!(chat, Err(LlmError::EmptyResponse { .. }));
    billed(&provider);

    let extras = provider.chat_with_extras(&messages).await;
    assert_matches!(extras, Err(LlmError::EmptyResponse { .. }));
    billed(&provider);

    let typed = provider.chat_typed::<serde_json::Value>(&messages).await;
    assert_matches!(typed, Err(LlmError::EmptyResponse { .. }));
    billed(&provider);

    let router = crate::router::RouterProvider::new(vec![
        crate::any::AnyProvider::OpenAi(provider),
        crate::any::AnyProvider::Mock(crate::mock::MockProvider::with_responses(vec![
            "good answer".into(),
        ])),
    ]);
    assert_eq!(router.chat(&messages).await.unwrap(), "good answer");
}

const NULL_CONTENT_REPLY: &str = r#"{"choices":[{"message":{"role":"assistant","content":null}}],
    "usage":{"prompt_tokens":7,"completion_tokens":2}}"#;

const REFUSAL_REPLY: &str = r#"{"choices":[{"message":{"role":"assistant","content":null,"refusal":"I can't help."}}],
    "usage":{"prompt_tokens":7,"completion_tokens":2}}"#;

/// A `refusal` reply is a typed refusal on every non-streaming path: billed, shown as declined,
/// and never retried on another provider.
#[tokio::test]
async fn refusal_reply_is_billed_and_is_a_refusal_on_every_path() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(REFUSAL_REPLY))
        .mount(&server)
        .await;
    let provider = logprobs_test_provider(server.uri()).with_provider_name("my-openai");
    let messages = logprobs_test_messages();
    let tools = vec![ToolDefinition {
        name: "bash".into(),
        description: "Execute a shell command".into(),
        parameters: serde_json::json!({"type": "object"}),
        output_schema: None,
    }];
    let check = |err: LlmError| {
        assert!(
            matches!(
                &err,
                LlmError::Refused { provider, explanation: Some(text), .. }
                    if provider == "my-openai" && text == "I can't help."
            ),
            "{err:?}"
        );
        let usage = provider.last_response_usage().unwrap();
        assert_eq!((usage.input, usage.output), (7, 2));
    };

    check(provider.chat(&messages).await.unwrap_err());
    check(provider.chat_with_extras(&messages).await.unwrap_err());
    check(
        provider
            .chat_typed::<serde_json::Value>(&messages)
            .await
            .unwrap_err(),
    );
    check(
        provider
            .chat_with_tools(&messages, &tools)
            .await
            .unwrap_err(),
    );

    let router = crate::router::RouterProvider::new(vec![
        crate::any::AnyProvider::OpenAi(provider),
        crate::any::AnyProvider::Mock(crate::mock::MockProvider::with_responses(vec![
            "good answer".into(),
        ])),
    ]);
    assert_matches!(router.chat(&messages).await, Err(LlmError::Refused { .. }));
}

/// The stream is cut after the refusal delta, without `finish_reason` or `[DONE]`.
#[tokio::test]
async fn compatible_provider_stream_refusal_carries_its_name() {
    use tokio_stream::StreamExt as _;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"refusal\":\"no\"}}]}\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;
    let provider =
        crate::compatible::CompatibleProvider::new(crate::compatible::CompatibleConfig {
            provider_name: "local-vllm".into(),
            api_key: "k".into(),
            base_url: server.uri(),
            model: "m".into(),
            max_tokens: 16,
            embedding_model: None,
            completion_tokens_param: None,
            vision: None,
        });
    let items: Vec<_> = provider
        .chat_stream(&logprobs_test_messages())
        .await
        .unwrap()
        .collect()
        .await;
    assert_matches!(
        items.as_slice(),
        [Err(LlmError::Refused { provider, .. })] if provider == "local-vllm"
    );
}

fn metered_endpoint(base_url: &str) -> OpenAiProvider {
    OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: base_url.to_owned(),
        model: "gpt-4o".into(),
        max_tokens: 16,
        embedding_model: Some("text-embedding-3-small".into()),
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    })
}

fn recording_sink() -> (
    crate::UsageSink,
    Arc<parking_lot::Mutex<Vec<crate::CallUsage>>>,
) {
    let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    (Arc::new(move |call| recorded.lock().push(call)), calls)
}

async fn embeddings_server() -> wiremock::MockServer {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"index": 0, "embedding": [0.5]}],
            "usage": {"prompt_tokens": 7, "total_tokens": 7}
        })))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn embedding_usage_reaches_the_sink_through_wrappers() {
    let server = embeddings_server().await;
    let (sink, calls) = recording_sink();
    let provider = crate::any::AnyProvider::OpenAi(metered_endpoint(&server.uri()))
        .metered(Arc::new(|_| panic!("an embedding is not a chat call")))
        .with_embed_usage_sink(sink);

    provider.embed("hello").await.unwrap();
    provider.clone().embed_batch(&["hello"]).await.unwrap();

    let calls = calls.lock();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].model, "text-embedding-3-small");
    assert_eq!(calls[0].provider_kind, "cloud");
    assert_eq!((calls[0].usage.input, calls[0].usage.output), (7, 0));
}

#[tokio::test]
async fn embedding_usage_reaches_the_sink_through_a_router() {
    let server = embeddings_server().await;
    let (sink, calls) = recording_sink();
    let embedder = crate::any::AnyProvider::OpenAi(metered_endpoint(&server.uri()));
    let router =
        crate::router::RouterProvider::new(vec![embedder.clone()]).with_embed_provider(embedder);
    let provider = crate::any::AnyProvider::Router(Box::new(router)).with_embed_usage_sink(sink);

    provider.embed("hello").await.unwrap();

    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn embed_retries_a_rate_limited_request() {
    let body = r#"{"data":[{"index":0,"embedding":[0.5]}]}"#;
    let ok = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let limited = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
    let (port, _handle) = spawn_sequenced_mock_server(vec![
        limited,
        Box::leak(ok.clone().into_boxed_str()),
        limited,
        Box::leak(ok.into_boxed_str()),
    ])
    .await;
    let provider = metered_endpoint(&format!("http://127.0.0.1:{port}"));

    assert_eq!(provider.embed("a").await.unwrap(), vec![0.5]);
    assert_eq!(provider.embed_batch(&["a"]).await.unwrap().len(), 1);
}

async fn streaming_server(events: &[&str]) -> wiremock::MockServer {
    use std::fmt::Write as _;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let body = events.iter().fold(String::new(), |mut body, event| {
        let _ = write!(body, "data: {event}\n\n");
        body
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_partial_json(serde_json::json!({
            "stream_options": {"include_usage": true}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;
    server
}

const STREAM_USAGE_CHUNK: &str =
    r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3}}"#;

#[tokio::test]
async fn streamed_reply_records_the_trailing_usage_chunk() {
    use tokio_stream::StreamExt as _;

    let server = streaming_server(&[
        r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}],"usage":null}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":null}"#,
        STREAM_USAGE_CHUNK,
        "[DONE]",
    ])
    .await;
    let (sink, calls) = recording_sink();
    let openai = crate::any::AnyProvider::OpenAi(metered_endpoint(&server.uri()));
    let router =
        crate::any::AnyProvider::Router(Box::new(crate::router::RouterProvider::new(vec![
            openai.clone(),
        ])));

    for provider in [openai.clone().metered(sink), openai, router] {
        let items: Vec<_> = provider
            .chat_stream(&logprobs_test_messages())
            .await
            .unwrap()
            .collect()
            .await;
        assert_eq!(items.len(), 1, "{items:?}");
        if !provider.is_metered() {
            let usage = provider.last_response_usage().expect("usage reported");
            assert_eq!((usage.input, usage.output), (11, 3));
        }
    }
    assert_eq!(calls.lock().len(), 1);
    assert_eq!(calls.lock()[0].usage.input, 11);
}

#[tokio::test]
async fn refused_stream_is_billed_before_the_refusal_is_reported() {
    use tokio_stream::StreamExt as _;

    let server = streaming_server(&[
        r#"{"choices":[{"delta":{"refusal":"no"},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        STREAM_USAGE_CHUNK,
        "[DONE]",
    ])
    .await;
    let provider = metered_endpoint(&server.uri());

    let mut stream = provider
        .chat_stream(&logprobs_test_messages())
        .await
        .unwrap();
    assert_matches!(stream.next().await, Some(Err(LlmError::Refused { .. })));

    assert_eq!(provider.last_response_usage().map(|u| u.input), Some(11));
}

#[tokio::test]
async fn list_models_retries_a_rate_limited_request() {
    let body = r#"{"data":[{"id":"retried-model","object":"model"}]}"#;
    let ok = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let limited = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
    let (port, _handle) =
        spawn_sequenced_mock_server(vec![limited, Box::leak(ok.into_boxed_str())]).await;
    let provider = metered_endpoint(&format!("http://127.0.0.1:{port}"));

    let models = provider.list_models_remote().await;
    crate::model_cache::ModelCache::for_slug(&provider.cache_slug()).invalidate();

    assert_eq!(models.unwrap()[0].id, "retried-model");
}

/// #7411: base URLs that differ only in path keep separate model lists.
#[test]
fn cache_slug_separates_base_url_paths() {
    let urls = [
        "https://gw.example/v1",
        "https://gw.example/a-b/v1",
        "https://gw.example/a/b/v1",
        "https://gw.example/A/b/v1",
    ];
    let slugs: std::collections::HashSet<_> =
        urls.iter().map(|url| endpoint_cache_slug(url)).collect();

    assert_eq!(slugs.len(), urls.len(), "{slugs:?}");
}

/// The path is appended only when it names something other than the default API root.
#[test]
fn cache_slug_keeps_the_host_form_for_the_default_path() {
    for url in [
        "https://gw.example",
        "https://gw.example/",
        "https://gw.example/v1",
        "https://gw.example/v1/?key=value#part",
    ] {
        assert_eq!(endpoint_cache_slug(url), "gw_example", "{url}");
    }
}

/// The slug a config reader computes is the one the provider writes, and names one file.
#[test]
fn cache_slug_of_a_path_url_is_shared_by_reader_and_writer() {
    let url = "http://user:secret@gw.example:8000/Team.a/v1/";
    let provider = OpenAiProvider::new(OpenAiConfig {
        api_key: "k".into(),
        base_url: url.into(),
        model: "model".into(),
        max_tokens: 1024,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: None,
    });
    let slug = provider.cache_slug();

    assert_eq!(
        crate::model_cache::writer_slug(zeph_config::ProviderKind::Compatible, Some(url)),
        Some(slug.clone())
    );
    assert!(
        slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "{slug}"
    );
    assert!(!slug.contains("secret"), "{slug}");
}

// --- #7465 / #7467: every request path sends the image parts ---

const IMAGE_DATA_URI: &str = "data:image/png;base64,AQID";

fn vision_provider(base_url: String, vision: bool) -> OpenAiProvider {
    OpenAiProvider::new(OpenAiConfig {
        api_key: "test-key".into(),
        base_url,
        model: "gpt-4o".into(),
        max_tokens: 64,
        embedding_model: None,
        reasoning_effort: None,
        context_window: None,
        completion_tokens_param: None,
        vision: Some(vision),
    })
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct Answer {
    #[expect(dead_code, reason = "only deserialization of the reply matters")]
    ok: bool,
}

/// Run every chat entry point once and return the `messages` array each one sent.
async fn sent_messages(vision: bool, messages: &[Message]) -> Vec<serde_json::Value> {
    use tokio_stream::StreamExt as _;
    use wiremock::{Mock, MockServer};

    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(crate::testing::openai_chat_response("{\"ok\":true}"))
        .mount(&server)
        .await;
    let p = vision_provider(server.uri(), vision);

    p.chat(messages).await.unwrap();
    let _: Vec<_> = p.chat_stream(messages).await.unwrap().collect().await;
    p.chat_with_tools(messages, &[crate::testing::noop_tool()])
        .await
        .unwrap();
    p.chat_typed::<Answer>(messages).await.unwrap();

    let mut sent: Vec<serde_json::Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.body_json::<serde_json::Value>().unwrap()["messages"].take())
        .collect();
    sent.push(
        serde_json::from_slice::<serde_json::Value>(
            &p.build_typed_chat_body::<Answer>(messages).unwrap(),
        )
        .unwrap()["messages"]
            .take(),
    );
    sent
}

#[tokio::test]
async fn every_request_path_sends_image_parts() {
    let expected = serde_json::json!([{
        "role": "user",
        "content": [
            {"type": "text", "text": "look"},
            {"type": "image_url", "image_url": {"url": IMAGE_DATA_URI}},
        ],
    }]);

    let sent = sent_messages(true, &[crate::testing::image_message()]).await;

    assert_eq!(sent.len(), 5);
    for messages in sent {
        assert_eq!(messages, expected);
    }
}

#[tokio::test]
async fn provider_without_vision_sends_the_text_placeholder() {
    let expected = serde_json::json!([
        {"role": "user", "content": "look[image: image/png, 3 bytes]"}
    ]);

    let sent = sent_messages(false, &[crate::testing::image_message()]).await;

    assert_eq!(sent.len(), 5);
    for messages in sent {
        assert_eq!(messages, expected);
    }
}

fn noop_use(id: &str) -> MessagePart {
    MessagePart::ToolUse {
        id: id.into(),
        name: "noop".into(),
        input: serde_json::json!({}),
    }
}

fn noop_result(id: &str) -> MessagePart {
    MessagePart::ToolResult {
        tool_use_id: id.into(),
        content: format!("out {id}"),
        is_error: false,
    }
}

fn png_part() -> MessagePart {
    MessagePart::Image(Box::new(ImageData {
        data: vec![1, 2, 3],
        mime_type: "image/png".into(),
    }))
}

/// MCP images are siblings of their `tool_result`; `tool` messages must stay adjacent to the
/// assistant call, so the images follow them in one `user` message.
#[tokio::test]
async fn tool_result_images_follow_all_tool_messages() {
    let mut results = Message::from_parts(
        Role::User,
        vec![noop_result("a"), png_part(), noop_result("b"), png_part()],
    );
    results.append_runtime_note("note".into());
    let messages = [
        Message::from_legacy(Role::User, "go"),
        Message::from_parts(Role::Assistant, vec![noop_use("a"), noop_use("b")]),
        results,
    ];
    let image_url = serde_json::json!({"type": "image_url", "image_url": {"url": IMAGE_DATA_URI}});

    let sent =
        serde_json::to_value(convert_messages_structured(&messages, ImageInput::Send)).unwrap();

    let tail = &sent.as_array().unwrap()[2..];
    assert_eq!(
        serde_json::Value::from(tail.to_vec()),
        serde_json::json!([
            {"role": "tool", "content": "out a", "tool_call_id": "a"},
            {"role": "tool", "content": "out b", "tool_call_id": "b"},
            {"role": "user", "content": [image_url, image_url]},
            {"role": "user", "content": "note"},
        ])
    );

    // The request without tools keeps the tool output next to the images.
    let plain = serde_json::to_value(convert_messages(&messages, ImageInput::Send)).unwrap();
    let text = plain[2]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("out a") && text.contains("out b") && text.ends_with("note"));
    assert!(!text.contains("[image:"));
}

/// #7492: an image next to a `tool_result` leaves its placeholder when it is not sent.
#[tokio::test]
async fn provider_without_vision_keeps_the_placeholder_next_to_a_tool_result() {
    const PLACEHOLDER: &str = "[image: image/png, 3 bytes]";
    let messages = [
        Message::from_legacy(Role::User, "go"),
        Message::from_parts(Role::Assistant, vec![noop_use("a")]),
        Message::from_parts(Role::User, vec![noop_result("a"), png_part()]),
    ];

    let sent = sent_messages(false, &messages).await;

    assert_eq!(sent.len(), 5);
    for request in &sent {
        let json = request.to_string();
        assert!(json.contains(PLACEHOLDER), "{json}");
        assert!(!json.contains("image_url"), "{json}");
    }
    let structured =
        serde_json::to_value(convert_messages_structured(&messages, ImageInput::Omit)).unwrap();
    assert_eq!(
        serde_json::Value::from(structured.as_array().unwrap()[2..].to_vec()),
        serde_json::json!([
            {"role": "tool", "content": "out a", "tool_call_id": "a"},
            {"role": "user", "content": PLACEHOLDER},
        ])
    );
}
