// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::provider::{MessageMetadata, Role};
use std::assert_matches;

fn msg(role: Role, content: &str) -> Message {
    Message {
        role,
        content: content.to_owned(),
        parts: vec![],
        metadata: MessageMetadata::default(),
    }
}

#[test]
fn gemini_name() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    assert_eq!(p.name(), "gemini");
}

#[test]
fn gemini_with_provider_name_overrides_name() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_provider_name("fast-gemini");
    assert_eq!(p.name(), "fast-gemini");
}

// Regression guard for #5909: `GeminiProvider` was missing a `model_identifier()` override,
// so it fell back to the trait default (`""`), which broke any caller keying model-specific
// heuristics (e.g. `is_reasoning_model()`) off the model string instead of the instance name.
#[test]
fn gemini_model_identifier_returns_model_not_name() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_provider_name("fast-gemini");
    assert_eq!(p.model_identifier(), "gemini-2.0-flash");
    assert_ne!(p.model_identifier(), p.name());
}

#[test]
fn gemini_supports_streaming_true() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    assert!(p.supports_streaming());
}

#[test]
fn gemini_supports_embeddings_false() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    assert!(!p.supports_embeddings());
}

#[test]
fn gemini_supports_vision_true() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    assert!(p.supports_vision());
}

#[test]
fn gemini_context_window_1_5_pro() {
    let p = GeminiProvider::new("key".into(), "gemini-1.5-pro".into(), 1024);
    assert_eq!(p.context_window(), Some(2_097_152));
}

#[test]
fn gemini_context_window_2_0_flash() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    assert_eq!(p.context_window(), Some(1_048_576));
}

#[test]
fn gemini_context_window_default() {
    let p = GeminiProvider::new("key".into(), "gemini-unknown-model".into(), 1024);
    assert_eq!(p.context_window(), Some(1_048_576));
}

#[test]
fn test_system_instruction_extraction() {
    let messages = vec![
        msg(Role::System, "You are a helpful assistant."),
        msg(Role::User, "Hello"),
    ];
    let (system, contents) = convert_messages(&messages);
    let sys = system.expect("system instruction should be Some");
    assert_eq!(
        sys.parts[0].text.as_deref(),
        Some("You are a helpful assistant.")
    );
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0].role.as_deref(), Some("user"));
}

#[test]
fn turn_context_is_sent_around_the_user_text() {
    let (_, contents) = convert_messages(&[crate::testing::turn_context_message()]);
    let texts: Vec<_> = contents[0]
        .parts
        .iter()
        .filter_map(|p| p.text.as_deref())
        .collect();
    assert_eq!(texts, ["retrieved", "question", "directives"]);
}

#[test]
fn test_empty_system_omitted() {
    let messages = vec![msg(Role::System, ""), msg(Role::User, "Hello")];
    let (system, _) = convert_messages(&messages);
    assert!(system.is_none(), "empty system prompt must yield None");
}

#[test]
fn test_consecutive_role_merging() {
    let messages = vec![
        msg(Role::User, "First"),
        msg(Role::User, "Second"),
        msg(Role::Assistant, "Reply"),
    ];
    let (_, contents) = convert_messages(&messages);
    assert_eq!(
        contents.len(),
        2,
        "consecutive user messages must be merged"
    );
    assert_eq!(contents[0].role.as_deref(), Some("user"));
    assert_eq!(contents[0].parts.len(), 2);
    assert_eq!(contents[1].role.as_deref(), Some("model"));
}

#[test]
fn test_consecutive_assistant_merging() {
    let messages = vec![
        msg(Role::User, "Q"),
        msg(Role::Assistant, "A1"),
        msg(Role::Assistant, "A2"),
    ];
    let (_, contents) = convert_messages(&messages);
    assert_eq!(
        contents.len(),
        2,
        "consecutive assistant messages must be merged"
    );
    assert_eq!(contents[1].role.as_deref(), Some("model"));
    assert_eq!(contents[1].parts.len(), 2);
}

#[test]
fn test_request_serialization() {
    let messages = vec![msg(Role::System, "Be helpful"), msg(Role::User, "Say hi")];
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 2048);
    let json = p.debug_request_json(&messages, &[], false);
    assert!(json.get("systemInstruction").is_some());
    assert!(json.get("contents").is_some());
    assert!(json.get("generationConfig").is_some());
}

#[test]
fn test_request_no_system_instruction_when_empty() {
    let messages = vec![msg(Role::User, "Hello")];
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 2048);
    let json = p.debug_request_json(&messages, &[], false);
    assert!(
        json.get("systemInstruction").is_none() || json["systemInstruction"].is_null(),
        "systemInstruction must be absent when no system messages"
    );
}

#[test]
fn test_error_response_parsing() {
    let json = r#"{
            "error": {
                "code": 403,
                "message": "API key not valid.",
                "status": "PERMISSION_DENIED"
            }
        }"#;
    let err: GeminiErrorResponse = serde_json::from_str(json).unwrap();
    assert_eq!(err.error.status, "PERMISSION_DENIED");
    assert!(err.error.message.contains("API key"));
}

#[test]
fn test_resource_exhausted_error_parsing() {
    let json = r#"{
            "error": {
                "code": 429,
                "message": "Quota exceeded.",
                "status": "RESOURCE_EXHAUSTED"
            }
        }"#;
    let err: GeminiErrorResponse = serde_json::from_str(json).unwrap();
    assert_eq!(err.error.status, "RESOURCE_EXHAUSTED");
}

#[test]
fn gemini_list_models_non_empty() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    let models = p.list_models();
    assert_ne!(models, [] as [String; 0]);
    assert!(models.iter().any(|m| m.contains("gemini")));
}

#[test]
fn gemini_debug_redacts_api_key() {
    let p = GeminiProvider::new("super-secret-key".into(), "gemini-2.0-flash".into(), 1024);
    let debug = format!("{p:?}");
    assert!(!debug.contains("super-secret-key"));
    assert!(debug.contains("<redacted>"));
}

#[test]
fn gemini_clone_resets_usage() {
    // Both original and clone start with no usage (UsageTracker::default).
    // Clone must not carry over any accumulated state — verified by checking
    // that a freshly-cloned provider reports no usage.
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    assert!(
        p.last_response_usage()
            .map(|u| (u.input, u.output))
            .is_none()
    );
    let cloned = p.clone();
    assert!(
        cloned
            .last_response_usage()
            .map(|u| (u.input, u.output))
            .is_none(),
        "clone must reset last_usage"
    );
}

#[tokio::test]
async fn gemini_embed_returns_unsupported() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    let result = p.embed("test").await;
    assert_matches!(result, Err(LlmError::EmbedUnsupported { .. }));
}

#[tokio::test]
async fn gemini_chat_stream_error_on_failed_request() {
    let body =
        r#"{"error":{"code":403,"message":"Permission denied.","status":"PERMISSION_DENIED"}}"#;
    let http_resp = format!(
        "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let messages = vec![msg(Role::User, "hello")];
    let result = p.chat_stream(&messages).await;
    assert!(result.is_err());
    let err = result.err().unwrap().to_string();
    assert!(
        err.contains("403"),
        "error must include HTTP status code: {err}"
    );
}

#[tokio::test]
async fn gemini_chat_stream_yields_chunks_from_sse() {
    use tokio_stream::StreamExt as _;

    let event1 = r#"{"candidates":[{"content":{"parts":[{"text":"Hello"}]}}]}"#;
    let event2 = r#"{"candidates":[{"content":{"parts":[{"text":" world","thought":false}]}}]}"#;
    let event3 = r#"{"candidates":[{"content":{"parts":[{"text":"thinking","thought":true}]}}]}"#;
    let sse_body = format!("data: {event1}\r\n\r\ndata: {event2}\r\n\r\ndata: {event3}\r\n\r\n");
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        sse_body.len(),
        sse_body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let messages = vec![msg(Role::User, "hi")];
    let stream = p.chat_stream(&messages).await.expect("stream must open");
    let chunks: Vec<_> = stream.collect().await;
    assert!(!chunks.is_empty(), "stream must yield at least one chunk");
}

#[test]
fn test_first_message_guard_prepends_user() {
    let messages = vec![
        msg(Role::Assistant, "I am the assistant"),
        msg(Role::User, "Hello"),
    ];
    let (_, contents) = convert_messages(&messages);
    assert_eq!(
        contents[0].role.as_deref(),
        Some("user"),
        "contents must always start with user role"
    );
    assert_eq!(contents.len(), 3); // synthetic user + model + user
}

// ---------------------------------------------------------------------------
// Schema conversion tests
// ---------------------------------------------------------------------------

#[test]
fn test_uppercase_types_simple() {
    let mut schema = serde_json::json!({"type": "string"});
    uppercase_types(&mut schema, 32);
    assert_eq!(schema["type"], "STRING");
}

#[test]
fn test_uppercase_types_nested() {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "count": {"type": "integer"}
        }
    });
    uppercase_types(&mut schema, 32);
    assert_eq!(schema["type"], "OBJECT");
    assert_eq!(schema["properties"]["name"]["type"], "STRING");
    assert_eq!(schema["properties"]["count"]["type"], "INTEGER");
}

#[test]
fn test_uppercase_types_number() {
    let mut schema = serde_json::json!({"type": "number"});
    uppercase_types(&mut schema, 32);
    assert_eq!(schema["type"], "NUMBER");
}

#[test]
fn test_uppercase_types_boolean() {
    let mut schema = serde_json::json!({"type": "boolean"});
    uppercase_types(&mut schema, 32);
    assert_eq!(schema["type"], "BOOLEAN");
}

#[test]
fn test_uppercase_types_array() {
    let mut schema = serde_json::json!({"type": "array", "items": {"type": "string"}});
    uppercase_types(&mut schema, 32);
    assert_eq!(schema["type"], "ARRAY");
    assert_eq!(schema["items"]["type"], "STRING");
}

#[test]
fn test_uppercase_types_null() {
    let mut schema = serde_json::json!({"type": "null"});
    uppercase_types(&mut schema, 32);
    assert_eq!(schema["type"], "NULL");
}

#[test]
fn test_inline_refs_simple() {
    let mut schema = serde_json::json!({
        "$defs": {
            "MyType": {"type": "string", "description": "a string"}
        },
        "type": "object",
        "properties": {
            "field": {"$ref": "#/$defs/MyType"}
        }
    });
    inline_refs(&mut schema, 8);
    assert!(schema.get("$defs").is_none(), "$defs must be removed");
    assert_eq!(schema["properties"]["field"]["type"], "string");
    assert_eq!(schema["properties"]["field"]["description"], "a string");
}

#[test]
fn test_inline_refs_no_defs() {
    let mut schema = serde_json::json!({"type": "object", "properties": {"x": {"type": "number"}}});
    let before = schema.clone();
    inline_refs(&mut schema, 8);
    assert_eq!(schema, before);
}

#[test]
fn test_inline_refs_depth_limit() {
    // Circular: A -> B -> A (can't actually serialize, simulate with self-ref string)
    // We simulate a depth-exceeded path: a schema with deeply nested $refs
    let mut schema = serde_json::json!({
        "$defs": {
            "A": {"$ref": "#/$defs/A"}
        },
        "$ref": "#/$defs/A"
    });
    // Should not stack overflow, should produce a fallback object
    inline_refs(&mut schema, 8);
    // After inlining, the result should be an OBJECT or something Gemini-acceptable
    assert!(schema.is_object());
}

#[test]
fn test_inline_refs_deep_plain_nesting() {
    // Regression for: depth counter was decremented on every structural recursion step,
    // causing schemas with 9+ levels of plain nesting to hit the depth-8 limit prematurely
    // even when no $ref is present.
    let mut schema = serde_json::json!({
        "$defs": {
            "Leaf": {"type": "string"}
        },
        "type": "object",
        "properties": {
            "l1": {"type": "object", "properties": {
                "l2": {"type": "object", "properties": {
                    "l3": {"type": "object", "properties": {
                        "l4": {"type": "object", "properties": {
                            "l5": {"type": "object", "properties": {
                                "l6": {"type": "object", "properties": {
                                    "l7": {"type": "object", "properties": {
                                        "l8": {"type": "object", "properties": {
                                            "l9": {"$ref": "#/$defs/Leaf"}
                                        }}
                                    }}
                                }}
                            }}
                        }}
                    }}
                }}
            }}
        }
    });
    inline_refs(&mut schema, 8);
    // The $ref at level 9 must be resolved to the Leaf type, not replaced with a fallback.
    assert_eq!(
        schema["properties"]["l1"]["properties"]["l2"]["properties"]["l3"]["properties"]["l4"]["properties"]
            ["l5"]["properties"]["l6"]["properties"]["l7"]["properties"]["l8"]["properties"]["l9"]
            ["type"],
        "string",
        "$ref at deep nesting level must be resolved, not replaced with fallback"
    );
}

#[test]
fn test_normalize_schema_allowlist() {
    let mut schema = serde_json::json!({
        "type": "object",
        "title": "MyObj",
        "$schema": "http://json-schema.org/draft-07/schema#",
        "additionalProperties": false,
        "format": "uri",
        "description": "A test object",
        "properties": {
            "name": {
                "type": "string",
                "minLength": 1,
                "maxLength": 100,
                "title": "Name"
            }
        },
        "required": ["name"]
    });
    normalize_schema(&mut schema, 16);
    assert!(schema.get("title").is_none());
    assert!(schema.get("$schema").is_none());
    assert!(schema.get("additionalProperties").is_none());
    assert!(schema.get("format").is_none());
    assert_eq!(schema["description"], "A test object");
    assert_eq!(schema["type"], "object");
    // Nested cleanup
    assert!(schema["properties"]["name"].get("minLength").is_none());
    assert!(schema["properties"]["name"].get("title").is_none());
    assert_eq!(schema["properties"]["name"]["type"], "string");
}

#[test]
fn test_normalize_schema_anyof_option_pattern() {
    // schemars generates anyOf: [{type: T}, {type: "null"}] for Option<T>
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "optional_field": {
                "anyOf": [
                    {"type": "string", "description": "a string"},
                    {"type": "null"}
                ]
            }
        }
    });
    normalize_schema(&mut schema, 16);
    let field = &schema["properties"]["optional_field"];
    assert!(field.get("anyOf").is_none(), "anyOf must be removed");
    assert_eq!(field["type"], "string");
    assert_eq!(field["nullable"], true);
    assert_eq!(field["description"], "a string");
}

#[test]
fn test_normalize_schema_anyof_complex_dropped() {
    // anyOf with more than one non-null variant — can't simplify, must drop
    let mut schema = serde_json::json!({
        "anyOf": [
            {"type": "string"},
            {"type": "integer"},
            {"type": "null"}
        ]
    });
    normalize_schema(&mut schema, 16);
    assert!(schema.get("anyOf").is_none());
}

#[test]
fn test_convert_tool_definitions_single() {
    let tool = ToolDefinition {
        name: "get_weather".to_owned().into(),
        description: "Get current weather".to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "location": {"type": "string", "description": "City name"}
            },
            "required": ["location"],
            "additionalProperties": false
        }),
        output_schema: None,
    };
    let decls = convert_tool_definitions(&[tool]);
    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0].name, "get_weather");
    assert_eq!(decls[0].description, "Get current weather");
    let params = decls[0].parameters.as_ref().unwrap();
    assert_eq!(params["type"], "OBJECT");
    assert_eq!(params["properties"]["location"]["type"], "STRING");
    assert!(params.get("additionalProperties").is_none());
}

#[test]
fn test_convert_tool_definitions_empty() {
    let decls = convert_tool_definitions(&[]);
    assert!(decls.is_empty());
}

#[test]
fn test_convert_tool_definitions_multiple() {
    let tools = vec![
        ToolDefinition {
            name: "tool_a".to_owned().into(),
            description: "Tool A".to_owned(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            output_schema: None,
        },
        ToolDefinition {
            name: "tool_b".to_owned().into(),
            description: "Tool B".to_owned(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            output_schema: None,
        },
    ];
    let decls = convert_tool_definitions(&tools);
    assert_eq!(decls.len(), 2);
    assert_eq!(decls[0].name, "tool_a");
    assert!(decls[0].parameters.is_none());
    assert_eq!(decls[1].name, "tool_b");
    assert!(decls[1].parameters.is_none());
}

#[test]
fn test_convert_tool_no_parameters() {
    let tool = ToolDefinition {
        name: "no_params".to_owned().into(),
        description: "A tool with no parameters".to_owned(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        output_schema: None,
    };
    let decls = convert_tool_definitions(&[tool]);
    assert_eq!(decls.len(), 1);
    assert!(decls[0].parameters.is_none());

    // Serialization must omit the parameters key entirely
    let json = serde_json::to_value(&decls[0]).unwrap();
    assert!(json.get("parameters").is_none());
}

#[test]
fn test_is_empty_object_schema() {
    // Empty properties map -> true
    assert!(is_empty_object_schema(
        &serde_json::json!({"type": "OBJECT", "properties": {}})
    ));
    // Missing properties key -> true
    assert!(is_empty_object_schema(
        &serde_json::json!({"type": "OBJECT"})
    ));
    // Non-empty properties -> false
    assert!(!is_empty_object_schema(&serde_json::json!({
        "type": "OBJECT",
        "properties": {"name": {"type": "STRING"}}
    })));
    // Non-object type -> false
    assert!(!is_empty_object_schema(
        &serde_json::json!({"type": "STRING"})
    ));
}

#[test]
fn test_normalize_schema_oneof_option_pattern() {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "optional_field": {
                "oneOf": [
                    {"type": "string", "description": "a name"},
                    {"type": "null"}
                ]
            }
        }
    });
    normalize_schema(&mut schema, 16);
    let field = &schema["properties"]["optional_field"];
    assert!(field.get("oneOf").is_none(), "oneOf must be removed");
    assert_eq!(field["type"], "string");
    assert_eq!(field["nullable"], true);
    assert_eq!(field["description"], "a name");
}

#[test]
fn test_normalize_schema_anyof_null_first_order() {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "field": {
                "anyOf": [
                    {"type": "null"},
                    {"type": "integer", "description": "count"}
                ]
            }
        }
    });
    normalize_schema(&mut schema, 16);
    let field = &schema["properties"]["field"];
    assert!(field.get("anyOf").is_none(), "anyOf must be removed");
    assert_eq!(field["type"], "integer");
    assert_eq!(field["nullable"], true);
    assert_eq!(field["description"], "count");
}

#[test]
fn test_inline_refs_unknown_ref_fallback() {
    let mut schema = serde_json::json!({
        "$defs": {
            "Known": {"type": "string"}
        },
        "type": "object",
        "properties": {
            "good": {"$ref": "#/$defs/Known"},
            "bad": {"$ref": "#/$defs/DoesNotExist"}
        }
    });
    inline_refs(&mut schema, 8);
    assert_eq!(schema["properties"]["good"]["type"], "string");
    assert_eq!(schema["properties"]["bad"]["type"], "OBJECT");
    assert_eq!(
        schema["properties"]["bad"]["description"],
        "unresolved reference"
    );
}

#[test]
fn test_inline_refs_nested_multi_level() {
    let mut schema = serde_json::json!({
        "$defs": {
            "C": {"type": "number", "description": "leaf"},
            "B": {"$ref": "#/$defs/C"},
            "A": {"$ref": "#/$defs/B"}
        },
        "type": "object",
        "properties": {
            "value": {"$ref": "#/$defs/A"}
        }
    });
    inline_refs(&mut schema, 8);
    assert_eq!(schema["properties"]["value"]["type"], "number");
    assert_eq!(schema["properties"]["value"]["description"], "leaf");
}

#[test]
fn test_build_tool_request_parameterless_tools_still_includes_tools_field() {
    let tools = vec![
        ToolDefinition {
            name: "ping".to_owned().into(),
            description: "Ping".to_owned(),
            parameters: serde_json::json!({"type": "object"}),
            output_schema: None,
        },
        ToolDefinition {
            name: "pong".to_owned().into(),
            description: "Pong".to_owned(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            output_schema: None,
        },
    ];
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    let messages = vec![msg(Role::User, "test")];
    let req = p.build_tool_request(&messages, &tools).unwrap();
    let tools_field = req
        .tools
        .expect("tools field must be Some for non-empty tool list");
    assert!(!tools_field.is_empty());
    assert_eq!(tools_field[0].function_declarations.len(), 2);
    assert!(tools_field[0].function_declarations[0].parameters.is_none());
    assert!(tools_field[0].function_declarations[1].parameters.is_none());
}

// ---------------------------------------------------------------------------
// Message conversion tests
// ---------------------------------------------------------------------------

#[test]
fn test_tool_use_part_to_function_call() {
    let messages = vec![
        msg(Role::User, "What's the weather in Paris?"),
        Message {
            role: Role::Assistant,
            content: String::new(),
            parts: vec![MessagePart::ToolUse {
                id: "call-1".into(),
                name: "get_weather".to_owned(),
                input: serde_json::json!({"location": "Paris"}),
            }],
            metadata: MessageMetadata::default(),
        },
        // A matched result keeps the call native (an unanswered call is downgraded to text).
        Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "call-1".into(),
                content: "sunny".to_owned(),
                is_error: false,
            }],
        ),
    ];
    let (_, contents) = convert_messages(&messages);
    // contents: user[0] + model[1] + user[2]
    assert_eq!(contents.len(), 3);
    let part = &contents[1].parts[0];
    assert!(part.function_call.is_some());
    let fc = part.function_call.as_ref().unwrap();
    assert_eq!(fc.name, "get_weather");
    assert_eq!(fc.args.as_ref().unwrap()["location"], "Paris");
}

#[test]
fn test_tool_result_part_to_function_response_with_name_lookup() {
    // The tool use message must come before the result for name lookup to work.
    let messages = vec![
        msg(Role::User, "What's the weather?"),
        Message {
            role: Role::Assistant,
            content: String::new(),
            parts: vec![MessagePart::ToolUse {
                id: "call-1".into(),
                name: "get_weather".to_owned(),
                input: serde_json::json!({}),
            }],
            metadata: MessageMetadata::default(),
        },
        Message {
            role: Role::User,
            content: String::new(),
            parts: vec![MessagePart::ToolResult {
                tool_use_id: "call-1".into(),
                content: "Sunny, 20°C".to_owned(),
                is_error: false,
            }],
            metadata: MessageMetadata::default(),
        },
    ];
    let (_, contents) = convert_messages(&messages);
    // contents: user[0] + model[1] (tool call) + user[2] (tool result)
    assert_eq!(contents.len(), 3);
    let result_part = &contents[2].parts[0];
    assert!(result_part.function_response.is_some());
    let fr = result_part.function_response.as_ref().unwrap();
    assert_eq!(fr.name, "get_weather");
    assert_eq!(fr.response["result"], "Sunny, 20°C");
}

#[test]
fn test_tool_result_is_error_wrapping() {
    let messages = vec![
        msg(Role::User, "Run something."),
        Message {
            role: Role::Assistant,
            content: String::new(),
            parts: vec![MessagePart::ToolUse {
                id: "call-err".into(),
                name: "run_shell".to_owned(),
                input: serde_json::json!({}),
            }],
            metadata: MessageMetadata::default(),
        },
        Message {
            role: Role::User,
            content: String::new(),
            parts: vec![MessagePart::ToolResult {
                tool_use_id: "call-err".into(),
                content: "Command not found".to_owned(),
                is_error: true,
            }],
            metadata: MessageMetadata::default(),
        },
    ];
    let (_, contents) = convert_messages(&messages);
    // user[0] + model[1] + user[2]
    let fr = contents[2].parts[0].function_response.as_ref().unwrap();
    assert_eq!(fr.response["error"], "Command not found");
    assert!(fr.response.get("result").is_none());
}

#[test]
fn test_multiple_tool_results_merged_into_one_user_content() {
    let messages = vec![
        msg(Role::User, "Do both things."),
        Message {
            role: Role::Assistant,
            content: String::new(),
            parts: vec![
                MessagePart::ToolUse {
                    id: "call-1".into(),
                    name: "tool_a".to_owned(),
                    input: serde_json::json!({}),
                },
                MessagePart::ToolUse {
                    id: "call-2".into(),
                    name: "tool_b".to_owned(),
                    input: serde_json::json!({}),
                },
            ],
            metadata: MessageMetadata::default(),
        },
        Message {
            role: Role::User,
            content: String::new(),
            parts: vec![
                MessagePart::ToolResult {
                    tool_use_id: "call-1".into(),
                    content: "result A".to_owned(),
                    is_error: false,
                },
                MessagePart::ToolResult {
                    tool_use_id: "call-2".into(),
                    content: "result B".to_owned(),
                    is_error: false,
                },
            ],
            metadata: MessageMetadata::default(),
        },
    ];
    let (_, contents) = convert_messages(&messages);
    // user[0] + model[1] with two tool calls + user[2] with two tool results
    assert_eq!(contents.len(), 3);
    assert_eq!(contents[2].role.as_deref(), Some("user"));
    assert_eq!(contents[2].parts.len(), 2);
    assert_eq!(
        contents[2].parts[0]
            .function_response
            .as_ref()
            .unwrap()
            .name,
        "tool_a"
    );
    assert_eq!(
        contents[2].parts[1]
            .function_response
            .as_ref()
            .unwrap()
            .name,
        "tool_b"
    );
}

#[test]
fn test_mixed_text_and_tool_use() {
    // Prepend a user message so the assistant message is not first (avoids synthetic prepend)
    let messages = vec![
        msg(Role::User, "Check the weather in London."),
        Message {
            role: Role::Assistant,
            content: String::new(),
            parts: vec![
                MessagePart::Text {
                    text: "Let me check the weather.".to_owned(),
                },
                MessagePart::ToolUse {
                    id: "call-1".into(),
                    name: "get_weather".to_owned(),
                    input: serde_json::json!({"location": "London"}),
                },
            ],
            metadata: MessageMetadata::default(),
        },
        Message::from_parts(
            Role::User,
            vec![MessagePart::ToolResult {
                tool_use_id: "call-1".into(),
                content: "cloudy".to_owned(),
                is_error: false,
            }],
        ),
    ];
    let (_, contents) = convert_messages(&messages);
    // contents: user + model (2 parts) + user (tool result)
    assert_eq!(contents.len(), 3);
    assert_eq!(contents[1].role.as_deref(), Some("model"));
    assert_eq!(contents[1].parts.len(), 2);
    assert!(contents[1].parts[0].text.is_some());
    assert!(contents[1].parts[1].function_call.is_some());
}

// ---------------------------------------------------------------------------
// Response parsing tests
// ---------------------------------------------------------------------------

#[test]
fn test_parse_single_function_call() {
    let resp = GenerateContentResponse {
        candidates: vec![GeminiCandidate {
            content: GeminiContent {
                role: Some("model".to_owned()),
                parts: vec![GeminiPart {
                    thought: None,
                    thought_signature: None,
                    text: None,
                    inline_data: None,
                    function_call: Some(GeminiFunctionCall {
                        id: None,
                        name: "get_weather".to_owned(),
                        args: Some(serde_json::json!({"location": "Tokyo"})),
                    }),
                    function_response: None,
                }],
            },
            finish_reason: Some("TOOL_CALLS".to_owned()),
        }],
        usage_metadata: None,
    };
    let result = parse_tool_response(resp, &ThoughtSignatures::default()).unwrap();
    assert_matches!(result, ChatResponse::ToolUse { .. });
    if let ChatResponse::ToolUse { content, .. } = result {
        let text = content.text();
        let tool_calls: Vec<_> = content.tool_calls().cloned().collect();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].name, "get_weather");
        assert_eq!(tool_calls[0].input["location"], "Tokyo");
        assert!(text.is_none());
    }
}

#[test]
fn test_parse_multiple_function_calls() {
    let resp = GenerateContentResponse {
        candidates: vec![GeminiCandidate {
            content: GeminiContent {
                role: Some("model".to_owned()),
                parts: vec![
                    GeminiPart {
                        thought: None,
                        thought_signature: None,
                        text: None,
                        inline_data: None,
                        function_call: Some(GeminiFunctionCall {
                            id: None,
                            name: "tool_a".to_owned(),
                            args: Some(serde_json::json!({"x": 1})),
                        }),
                        function_response: None,
                    },
                    GeminiPart {
                        thought: None,
                        thought_signature: None,
                        text: None,
                        inline_data: None,
                        function_call: Some(GeminiFunctionCall {
                            id: None,
                            name: "tool_b".to_owned(),
                            args: Some(serde_json::json!({"y": 2})),
                        }),
                        function_response: None,
                    },
                ],
            },
            finish_reason: Some("TOOL_CALLS".to_owned()),
        }],
        usage_metadata: None,
    };
    let result = parse_tool_response(resp, &ThoughtSignatures::default()).unwrap();
    if let ChatResponse::ToolUse { content, .. } = result {
        let tool_calls: Vec<_> = content.tool_calls().cloned().collect();
        assert_eq!(tool_calls.len(), 2);
        assert_eq!(tool_calls[0].name, "tool_a");
        assert_eq!(tool_calls[1].name, "tool_b");
    } else {
        panic!("expected ToolUse");
    }
}

#[test]
fn test_parse_mixed_text_and_function_call() {
    let resp = GenerateContentResponse {
        candidates: vec![GeminiCandidate {
            content: GeminiContent {
                role: Some("model".to_owned()),
                parts: vec![
                    GeminiPart {
                        thought: None,
                        thought_signature: None,
                        text: Some("I'll look that up.".to_owned()),
                        inline_data: None,
                        function_call: None,
                        function_response: None,
                    },
                    GeminiPart {
                        thought: None,
                        thought_signature: None,
                        text: None,
                        inline_data: None,
                        function_call: Some(GeminiFunctionCall {
                            id: None,
                            name: "search".to_owned(),
                            args: Some(serde_json::json!({"query": "rust"})),
                        }),
                        function_response: None,
                    },
                ],
            },
            finish_reason: Some("TOOL_CALLS".to_owned()),
        }],
        usage_metadata: None,
    };
    let result = parse_tool_response(resp, &ThoughtSignatures::default()).unwrap();
    if let ChatResponse::ToolUse { content, .. } = result {
        let text = content.text();
        let tool_calls: Vec<_> = content.tool_calls().cloned().collect();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(text.as_deref(), Some("I'll look that up."));
    } else {
        panic!("expected ToolUse");
    }
}

#[test]
fn test_parse_text_only_response() {
    let resp = GenerateContentResponse {
        candidates: vec![GeminiCandidate {
            content: GeminiContent {
                role: Some("model".to_owned()),
                parts: vec![GeminiPart {
                    thought: None,
                    thought_signature: None,
                    text: Some("Hello, world!".to_owned()),
                    inline_data: None,
                    function_call: None,
                    function_response: None,
                }],
            },
            finish_reason: Some("STOP".to_owned()),
        }],
        usage_metadata: None,
    };
    let result = parse_tool_response(resp, &ThoughtSignatures::default()).unwrap();
    assert_matches!(result, ChatResponse::Text { text: s, .. } if s == "Hello, world!");
}

#[test]
fn test_parse_null_args_uses_empty_object() {
    let resp = GenerateContentResponse {
        candidates: vec![GeminiCandidate {
            content: GeminiContent {
                role: Some("model".to_owned()),
                parts: vec![GeminiPart {
                    thought: None,
                    thought_signature: None,
                    text: None,
                    inline_data: None,
                    function_call: Some(GeminiFunctionCall {
                        id: None,
                        name: "no_args_tool".to_owned(),
                        args: None,
                    }),
                    function_response: None,
                }],
            },
            finish_reason: Some("TOOL_CALLS".to_owned()),
        }],
        usage_metadata: None,
    };
    let result = parse_tool_response(resp, &ThoughtSignatures::default()).unwrap();
    if let ChatResponse::ToolUse { content, .. } = result {
        let tool_calls: Vec<_> = content.tool_calls().cloned().collect();
        assert_eq!(
            tool_calls[0].input,
            serde_json::Value::Object(serde_json::Map::default())
        );
    } else {
        panic!("expected ToolUse");
    }
}

#[test]
fn test_debug_request_json_with_tools_includes_function_declarations() {
    let messages = vec![msg(Role::User, "What is the weather?")];
    let tools = vec![ToolDefinition {
        name: "get_weather".to_owned().into(),
        description: "Get weather".to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"location": {"type": "string"}},
            "required": ["location"]
        }),
        output_schema: None,
    }];
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    let json = p.debug_request_json(&messages, &tools, false);
    assert!(json.get("tools").is_some());
    let tools_arr = json["tools"].as_array().unwrap();
    assert_ne!(tools_arr.len(), 0);
    let decls = &tools_arr[0]["functionDeclarations"];
    assert!(decls.is_array());
    assert_eq!(decls[0]["name"], "get_weather");
}

#[test]
fn test_debug_request_json_no_tools_no_tools_field() {
    let messages = vec![msg(Role::User, "Hi")];
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    let json = p.debug_request_json(&messages, &[], false);
    assert!(json.get("tools").is_none());
}

// ---------------------------------------------------------------------------
// HTTP integration tests using a local mock TCP server.
// ---------------------------------------------------------------------------

async fn spawn_mock_server(responses: Vec<&'static str>) -> (u16, tokio::task::JoinHandle<()>) {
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
async fn gap1_http_error_response_maps_to_llm_error_other() {
    let body =
        r#"{"error":{"code":403,"message":"API key not valid.","status":"PERMISSION_DENIED"}}"#;
    let http_resp = format!(
        "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let messages = vec![msg(Role::User, "hello")];
    let result = p.chat(&messages).await;

    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("403"),
        "error must include HTTP status code: {err}"
    );
}

#[tokio::test]
async fn gap2_resource_exhausted_maps_to_rate_limited() {
    let body =
        r#"{"error":{"code":429,"message":"Quota exceeded.","status":"RESOURCE_EXHAUSTED"}}"#;
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let messages = vec![msg(Role::User, "hello")];
    let result = p.chat(&messages).await;
    drop(result);

    let rate_limit =
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
    let responses: Vec<&'static str> = vec![rate_limit; MAX_RETRIES as usize + 1];
    let (port2, _handle2) = spawn_mock_server(responses).await;

    let p2 = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port2}"));
    let result2 = p2.chat(&messages).await;
    assert_matches!(
        result2,
        Err(LlmError::RateLimited),
        "429 exhausted must return RateLimited, got: {result2:?}"
    );
}

#[tokio::test]
async fn gap3_successful_response_populates_last_usage() {
    let body = r#"{
            "candidates": [{"content": {"role": "model", "parts": [{"text": "Hello!"}]}}],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5, "totalTokenCount": 15}
        }"#;
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let messages = vec![msg(Role::User, "hi")];
    let result = p.chat(&messages).await;

    assert!(result.is_ok(), "chat must succeed: {result:?}");
    assert_eq!(result.unwrap(), "Hello!");

    let usage = p
        .last_response_usage()
        .map(|u| (u.input, u.output))
        .expect("last_usage must be populated after successful call");
    assert_eq!(usage.0, 10, "prompt_token_count");
    assert_eq!(usage.1, 5, "candidates_token_count");
}

#[tokio::test]
async fn test_chat_with_tools_returns_tool_use() {
    let body = r#"{
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{"functionCall": {"name": "get_weather", "args": {"location": "Berlin"}}}]
                },
                "finishReason": "TOOL_CALLS"
            }],
            "usageMetadata": {"promptTokenCount": 20, "candidatesTokenCount": 10}
        }"#;
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let messages = vec![msg(Role::User, "What's the weather in Berlin?")];
    let tools = vec![ToolDefinition {
        name: "get_weather".to_owned().into(),
        description: "Get weather".to_owned(),
        parameters: serde_json::json!({"type": "object", "properties": {"location": {"type": "string"}}}),
        output_schema: None,
    }];

    let result = p.chat_with_tools(&messages, &tools).await.unwrap();
    assert_matches!(result, ChatResponse::ToolUse { .. });
    if let ChatResponse::ToolUse { content, .. } = result {
        let tool_calls: Vec<_> = content.tool_calls().cloned().collect();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].name, "get_weather");
        assert_eq!(tool_calls[0].input["location"], "Berlin");
    }
}

// ---------------------------------------------------------------------------
// Vision / inlineData tests
// ---------------------------------------------------------------------------

#[test]
fn test_image_part_converted_to_inline_data() {
    use crate::provider::{ImageData, MessageMetadata};

    let messages = vec![Message {
        role: Role::User,
        content: String::new(),
        parts: vec![MessagePart::Image(Box::new(ImageData {
            data: vec![0xFF, 0xD8, 0xFF],
            mime_type: "image/jpeg".to_owned(),
        }))],
        metadata: MessageMetadata::default(),
    }];
    let (_, contents) = convert_messages(&messages);
    assert_eq!(contents.len(), 1);
    let part = &contents[0].parts[0];
    assert!(part.text.is_none());
    assert!(part.function_call.is_none());
    let inline = part.inline_data.as_ref().expect("inline_data must be set");
    assert_eq!(inline.mime_type, "image/jpeg");
    assert_eq!(
        inline.data,
        base64::engine::general_purpose::STANDARD.encode([0xFF, 0xD8, 0xFF])
    );
}

#[test]
fn test_multiple_images_in_single_message() {
    use crate::provider::{ImageData, MessageMetadata};

    let messages = vec![Message {
        role: Role::User,
        content: String::new(),
        parts: vec![
            MessagePart::Image(Box::new(ImageData {
                data: vec![1, 2, 3],
                mime_type: "image/png".to_owned(),
            })),
            MessagePart::Image(Box::new(ImageData {
                data: vec![4, 5, 6],
                mime_type: "image/webp".to_owned(),
            })),
        ],
        metadata: MessageMetadata::default(),
    }];
    let (_, contents) = convert_messages(&messages);
    assert_eq!(contents[0].parts.len(), 2);
    assert_eq!(
        contents[0].parts[0].inline_data.as_ref().unwrap().mime_type,
        "image/png"
    );
    assert_eq!(
        contents[0].parts[1].inline_data.as_ref().unwrap().mime_type,
        "image/webp"
    );
}

#[test]
fn test_mixed_text_and_image_parts() {
    use crate::provider::{ImageData, MessageMetadata};

    let messages = vec![Message {
        role: Role::User,
        content: String::new(),
        parts: vec![
            MessagePart::Text {
                text: "Describe this image:".to_owned(),
            },
            MessagePart::Image(Box::new(ImageData {
                data: vec![10, 20, 30],
                mime_type: "image/jpeg".to_owned(),
            })),
            MessagePart::Text {
                text: "Be detailed.".to_owned(),
            },
        ],
        metadata: MessageMetadata::default(),
    }];
    let (_, contents) = convert_messages(&messages);
    let parts = &contents[0].parts;
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0].text.as_deref(), Some("Describe this image:"));
    assert!(parts[0].inline_data.is_none());
    assert!(parts[1].inline_data.is_some());
    assert!(parts[1].text.is_none());
    assert_eq!(parts[2].text.as_deref(), Some("Be detailed."));
    assert!(parts[2].inline_data.is_none());
}

#[test]
fn test_inline_data_serializes_to_camel_case() {
    let part = GeminiPart {
        thought: None,
        thought_signature: None,
        text: None,
        inline_data: Some(GeminiInlineData {
            mime_type: "image/jpeg".to_owned(),
            data: "abc".to_owned(),
        }),
        function_call: None,
        function_response: None,
    };
    let json = serde_json::to_value(&part).unwrap();
    assert!(
        json.get("inlineData").is_some(),
        "must serialize as inlineData"
    );
    assert!(json.get("inline_data").is_none(), "must not use snake_case");
    let inline = &json["inlineData"];
    assert_eq!(inline["mimeType"], "image/jpeg");
    assert_eq!(inline["data"], "abc");
}

#[tokio::test]
async fn test_chat_with_tools_empty_tools_falls_back_to_chat() {
    let body = r#"{
            "candidates": [{"content": {"role": "model", "parts": [{"text": "Hello!"}]}}]
        }"#;
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let messages = vec![msg(Role::User, "hi")];

    // Empty tools — should fall back to chat()
    let result = p.chat_with_tools(&messages, &[]).await.unwrap();
    assert_matches!(result, ChatResponse::Text { text: s, .. } if s == "Hello!");
}

// ---------------------------------------------------------------------------
// Embedding tests
// ---------------------------------------------------------------------------

#[test]
fn gemini_supports_embeddings_without_model() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    assert!(!p.supports_embeddings());
}

#[test]
fn gemini_supports_embeddings_with_model() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_embedding_model("text-embedding-004");
    assert!(p.supports_embeddings());
}

#[test]
fn gemini_with_embedding_model_empty_string_is_none() {
    let p =
        GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024).with_embedding_model("");
    assert!(
        !p.supports_embeddings(),
        "empty string must not enable embeddings"
    );
}

#[test]
fn embed_content_request_serialization() {
    let req = EmbedContentRequest {
        model: "models/text-embedding-004".to_owned(),
        content: EmbedContent {
            parts: vec![EmbedPart {
                text: "hello world",
            }],
        },
        task_type: "RETRIEVAL_QUERY",
    };
    let json = serde_json::to_value(&req).unwrap();
    assert_eq!(json["model"], "models/text-embedding-004");
    assert_eq!(json["taskType"], "RETRIEVAL_QUERY");
    assert_eq!(json["content"]["parts"][0]["text"], "hello world");
    assert!(
        json.get("task_type").is_none(),
        "must use camelCase taskType"
    );
}

#[test]
fn embed_content_response_deserialization() {
    let json = r#"{"embedding":{"values":[0.1,0.2,0.3]}}"#;
    let resp: EmbedContentResponse = serde_json::from_str(json).unwrap();
    assert_eq!(resp.embedding.values, vec![0.1_f32, 0.2, 0.3]);
}

#[test]
fn embed_content_response_empty_values() {
    let json = r#"{"embedding":{"values":[]}}"#;
    let resp: EmbedContentResponse = serde_json::from_str(json).unwrap();
    assert_eq!(resp.embedding.values, [] as [f32; 0]);
}

#[tokio::test]
async fn gemini_embed_no_model_returns_unsupported() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    let result = p.embed("test text").await;
    assert_matches!(
        result,
        Err(LlmError::EmbedUnsupported { .. }),
        "embed without embedding_model must return EmbedUnsupported"
    );
}

#[tokio::test]
async fn gemini_embed_success() {
    let body = r#"{"embedding":{"values":[0.1,0.2,0.3,0.4]}}"#;
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_embedding_model("text-embedding-004")
        .with_base_url(format!("http://127.0.0.1:{port}"));

    let result = p.embed("hello world").await.unwrap();
    assert_eq!(result.len(), 4);
    assert!((result[0] - 0.1_f32).abs() < 1e-6);
}

#[tokio::test]
async fn gemini_embed_api_error_403() {
    let body =
        r#"{"error":{"code":403,"message":"API key not valid.","status":"PERMISSION_DENIED"}}"#;
    let http_resp = format!(
        "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_embedding_model("text-embedding-004")
        .with_base_url(format!("http://127.0.0.1:{port}"));

    let err = p.embed("test").await.unwrap_err().to_string();
    assert!(
        err.contains("403"),
        "error must contain HTTP status code: {err}"
    );
}

#[tokio::test]
async fn gemini_embed_api_error_429() {
    // send_with_retry retries up to MAX_RETRIES times on 429 — need MAX_RETRIES+1 responses.
    // Use Retry-After: 0 to avoid sleep delays in tests.
    let rate_limit =
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
    let responses: Vec<&'static str> = vec![rate_limit; MAX_RETRIES as usize + 1];
    let (port, _handle) = spawn_mock_server(responses).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_embedding_model("text-embedding-004")
        .with_base_url(format!("http://127.0.0.1:{port}"));

    let result = p.embed("test").await;
    assert_matches!(
        result,
        Err(LlmError::RateLimited),
        "429 RESOURCE_EXHAUSTED must return RateLimited, got: {result:?}"
    );
}

#[tokio::test]
async fn gemini_embed_api_error_500() {
    let body = "Internal Server Error";
    let http_resp = format!(
        "HTTP/1.1 500 Internal Server Error\r\nx-should-retry: false\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_embedding_model("text-embedding-004")
        .with_base_url(format!("http://127.0.0.1:{port}"));

    let result = p.embed("test").await;
    assert!(result.is_err(), "500 must return error");
    let err = result.unwrap_err().to_string();
    assert!(err.contains("500"), "error must mention status code: {err}");
}

#[tokio::test]
async fn gemini_embed_malformed_response() {
    let body = r#"{"not_embedding": true}"#;
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_embedding_model("text-embedding-004")
        .with_base_url(format!("http://127.0.0.1:{port}"));

    let result = p.embed("test").await;
    assert!(result.is_err(), "malformed response must return error");
}

#[test]
fn gemini_list_models_offers_the_default_and_no_shut_down_family() {
    let p = GeminiProvider::new("key".into(), "gemini-3.6-flash".into(), 1024);
    let models = p.list_models();
    assert!(models.iter().any(|m| m == DEFAULT_GEMINI_MODEL));
    assert!(
        !models
            .iter()
            .any(|m| m.starts_with("gemini-1.") || m.starts_with("gemini-2.0")),
        "{models:?}"
    );
}

#[test]
fn gemini_list_models_includes_embedding_model_when_configured() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_embedding_model("text-embedding-004");
    let models = p.list_models();
    assert!(
        models.contains(&"text-embedding-004".to_owned()),
        "configured embedding model must appear in list_models"
    );
}

#[test]
fn gemini_list_models_excludes_embedding_model_when_not_configured() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    let models = p.list_models();
    assert!(
        !models.contains(&"text-embedding-004".to_owned()),
        "embedding model must not appear when not configured"
    );
}

#[tokio::test]
#[ignore = "requires live Gemini API key"]
async fn integration_gemini_embed() {
    let api_key = std::env::var("ZEPH_GEMINI_API_KEY").expect("ZEPH_GEMINI_API_KEY required");
    let p = GeminiProvider::new(api_key, "gemini-2.0-flash".into(), 1024)
        .with_embedding_model("text-embedding-004");
    let result = p.embed("Hello, world!").await.expect("embed must succeed");
    assert!(!result.is_empty(), "embedding must be non-empty");
    // text-embedding-004 returns 768 dimensions
    assert_eq!(
        result.len(),
        768,
        "text-embedding-004 returns 768 dimensions"
    );
}

// ---------------------------------------------------------------------------
// list_models_remote tests
// ---------------------------------------------------------------------------

#[test]
fn list_models_response_filters_generate_content() {
    let json = r#"{
            "models": [
                {
                    "name": "models/gemini-2.0-flash",
                    "displayName": "Gemini 2.0 Flash",
                    "inputTokenLimit": 1048576,
                    "supportedGenerationMethods": ["generateContent", "countTokens"]
                },
                {
                    "name": "models/text-embedding-004",
                    "displayName": "Text Embedding 004",
                    "inputTokenLimit": 2048,
                    "supportedGenerationMethods": ["embedContent"]
                }
            ]
        }"#;
    let list: GeminiModelList = serde_json::from_str(json).unwrap();
    let models: Vec<_> = list
        .models
        .into_iter()
        .filter(|m| {
            m.supported_generation_methods
                .iter()
                .any(|s| s == "generateContent")
        })
        .collect();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].name, "models/gemini-2.0-flash");
}

#[test]
fn list_models_response_strips_models_prefix() {
    let json = r#"{
            "models": [{
                "name": "models/gemini-2.0-flash",
                "displayName": "Gemini 2.0 Flash",
                "supportedGenerationMethods": ["generateContent"]
            }]
        }"#;
    let list: GeminiModelList = serde_json::from_str(json).unwrap();
    let entry = &list.models[0];
    let id = entry
        .name
        .strip_prefix("models/")
        .unwrap_or(&entry.name)
        .to_owned();
    assert_eq!(id, "gemini-2.0-flash");
}

#[test]
fn list_models_response_empty_models() {
    let json = r#"{"models": []}"#;
    let list: GeminiModelList = serde_json::from_str(json).unwrap();
    assert!(list.models.is_empty());
}

#[test]
fn list_models_response_missing_models_field() {
    let json = r"{}";
    let list: GeminiModelList = serde_json::from_str(json).unwrap();
    assert!(
        list.models.is_empty(),
        "#[serde(default)] must yield empty vec"
    );
}

#[test]
fn list_models_response_missing_input_token_limit() {
    let json = r#"{
            "models": [{
                "name": "models/gemini-2.0-flash",
                "displayName": "Gemini 2.0 Flash",
                "supportedGenerationMethods": ["generateContent"]
            }]
        }"#;
    let list: GeminiModelList = serde_json::from_str(json).unwrap();
    assert!(
        list.models[0].input_token_limit.is_none(),
        "missing inputTokenLimit must deserialize as None"
    );
}

#[test]
fn gemini_model_entry_camel_case_deser() {
    let json = r#"{
            "name": "models/gemini-1.5-pro",
            "displayName": "Gemini 1.5 Pro",
            "inputTokenLimit": 2097152,
            "supportedGenerationMethods": ["generateContent"]
        }"#;
    let entry: GeminiModelEntry = serde_json::from_str(json).unwrap();
    assert_eq!(entry.name, "models/gemini-1.5-pro");
    assert_eq!(entry.display_name, "Gemini 1.5 Pro");
    assert_eq!(entry.input_token_limit, Some(2_097_152));
    assert_eq!(entry.supported_generation_methods, ["generateContent"]);
}

#[test]
fn list_models_response_extra_unknown_fields_ignored() {
    let json = r#"{
            "models": [{
                "name": "models/gemini-2.0-flash",
                "displayName": "Gemini 2.0 Flash",
                "supportedGenerationMethods": ["generateContent"],
                "outputTokenLimit": 8192,
                "unknownFutureField": "value"
            }],
            "nextPageToken": "abc123"
        }"#;
    let list: GeminiModelList = serde_json::from_str(json).unwrap();
    assert_eq!(
        list.models.len(),
        1,
        "unknown fields must be silently ignored"
    );
}

#[tokio::test]
async fn list_models_remote_success() {
    let body = r#"{
            "models": [
                {
                    "name": "models/gemini-2.0-flash",
                    "displayName": "Gemini 2.0 Flash",
                    "inputTokenLimit": 1048576,
                    "supportedGenerationMethods": ["generateContent", "countTokens"]
                },
                {
                    "name": "models/text-embedding-004",
                    "displayName": "Text Embedding 004",
                    "inputTokenLimit": 2048,
                    "supportedGenerationMethods": ["embedContent"]
                }
            ]
        }"#;
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let models = p.list_models_remote().await.unwrap();

    assert_eq!(
        models.len(),
        1,
        "only generateContent models must be returned"
    );
    assert_eq!(models[0].id, "gemini-2.0-flash");
    assert_eq!(models[0].display_name, "Gemini 2.0 Flash");
    assert_eq!(models[0].context_window, Some(1_048_576));
    assert!(models[0].created_at.is_none());
}

#[tokio::test]
async fn list_models_remote_http_error() {
    let body = "Internal Server Error";
    let http_resp = format!(
        "HTTP/1.1 500 Internal Server Error\r\nx-should-retry: false\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let result = p.list_models_remote().await;
    assert!(result.is_err(), "500 must return error");
    let err = result.unwrap_err().to_string();
    assert!(err.contains("500"), "error must mention status code: {err}");
}

#[tokio::test]
async fn list_models_remote_auth_error() {
    let body = r#"{"error":{"code":401,"message":"Request had invalid authentication credentials.","status":"UNAUTHENTICATED"}}"#;
    let http_resp = format!(
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (port, _handle) = spawn_mock_server(vec![Box::leak(http_resp.into_boxed_str())]).await;

    let p = GeminiProvider::new("bad-key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let result = p.list_models_remote().await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("401"),
        "error must mention HTTP status code: {err}"
    );
}

// ---------------------------------------------------------------------------
// ThinkingLevel / ThinkingConfig tests
// ---------------------------------------------------------------------------

#[test]
fn thinking_level_serializes_lowercase() {
    assert_eq!(
        serde_json::to_string(&ThinkingLevel::Minimal).unwrap(),
        "\"minimal\""
    );
    assert_eq!(
        serde_json::to_string(&ThinkingLevel::Low).unwrap(),
        "\"low\""
    );
    assert_eq!(
        serde_json::to_string(&ThinkingLevel::Medium).unwrap(),
        "\"medium\""
    );
    assert_eq!(
        serde_json::to_string(&ThinkingLevel::High).unwrap(),
        "\"high\""
    );
}

#[test]
fn thinking_level_deserializes_from_lowercase() {
    let level: ThinkingLevel = serde_json::from_str("\"medium\"").unwrap();
    assert_eq!(level, ThinkingLevel::Medium);
}

#[test]
fn thinking_config_serializes_camelcase() {
    let cfg = GeminiThinkingConfig {
        thinking_level: Some(ThinkingLevel::Medium),
        thinking_budget: None,
        include_thoughts: None,
    };
    let json = serde_json::to_value(&cfg).unwrap();
    assert_eq!(json["thinkingLevel"], "medium");
    assert!(json.get("thinkingBudget").is_none());
    assert!(json.get("includeThoughts").is_none());
}

#[test]
fn thinking_config_with_budget_serializes() {
    let cfg = GeminiThinkingConfig {
        thinking_level: None,
        thinking_budget: Some(1024),
        include_thoughts: Some(true),
    };
    let json = serde_json::to_value(&cfg).unwrap();
    assert!(json.get("thinkingLevel").is_none());
    assert_eq!(json["thinkingBudget"], 1024);
    assert_eq!(json["includeThoughts"], true);
}

#[test]
fn generation_config_without_thinking_omits_field() {
    let cfg = GenerationConfig {
        max_output_tokens: Some(8192),
        temperature: None,
        top_p: None,
        top_k: None,
        thinking_config: None,
    };
    let json = serde_json::to_value(&cfg).unwrap();
    assert!(json.get("thinkingConfig").is_none());
    assert_eq!(json["maxOutputTokens"], 8192);
}

#[test]
fn generation_config_with_thinking_includes_nested_field() {
    let cfg = GenerationConfig {
        max_output_tokens: Some(8192),
        temperature: None,
        top_p: None,
        top_k: None,
        thinking_config: Some(GeminiThinkingConfig {
            thinking_level: Some(ThinkingLevel::High),
            thinking_budget: None,
            include_thoughts: None,
        }),
    };
    let json = serde_json::to_value(&cfg).unwrap();
    assert_eq!(json["thinkingConfig"]["thinkingLevel"], "high");
}

#[test]
fn provider_with_thinking_level_included_in_gen_config() {
    let p = GeminiProvider::new("key".into(), "gemini-3.0-flash".into(), 2048)
        .with_thinking_level(ThinkingLevel::Medium);
    let gcfg = p.make_gen_config();
    let json = serde_json::to_value(&gcfg).unwrap();
    assert_eq!(json["thinkingConfig"]["thinkingLevel"], "medium");
}

#[test]
fn provider_without_thinking_no_thinking_config() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 2048);
    let gcfg = p.make_gen_config();
    let json = serde_json::to_value(&gcfg).unwrap();
    assert!(json.get("thinkingConfig").is_none());
}

#[test]
fn provider_with_thinking_budget_included_in_gen_config() {
    let p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 2048)
        .with_thinking_budget(1024)
        .unwrap();
    let gcfg = p.make_gen_config();
    let json = serde_json::to_value(&gcfg).unwrap();
    assert_eq!(json["thinkingConfig"]["thinkingBudget"], 1024);
}

#[test]
fn provider_clone_preserves_thinking_level() {
    let p = GeminiProvider::new("key".into(), "gemini-3.0-flash".into(), 2048)
        .with_thinking_level(ThinkingLevel::High);
    let cloned = p.clone();
    assert_eq!(cloned.thinking_level, Some(ThinkingLevel::High));
}

#[test]
fn provider_debug_includes_thinking_level() {
    let p = GeminiProvider::new("key".into(), "gemini-3.0-flash".into(), 2048)
        .with_thinking_level(ThinkingLevel::Low);
    let debug = format!("{p:?}");
    assert!(debug.contains("thinking_level"));
}

// MT-1: deser round-trip for all four variants
#[test]
fn thinking_level_roundtrip_all_variants() {
    for (s, expected) in [
        ("\"minimal\"", ThinkingLevel::Minimal),
        ("\"low\"", ThinkingLevel::Low),
        ("\"medium\"", ThinkingLevel::Medium),
        ("\"high\"", ThinkingLevel::High),
    ] {
        let level: ThinkingLevel = serde_json::from_str(s).unwrap();
        assert_eq!(level, expected);
        assert_eq!(serde_json::to_string(&level).unwrap(), s);
    }
}

// MT-2: with_include_thoughts end-to-end
#[test]
fn provider_with_include_thoughts_in_gen_config() {
    let p = GeminiProvider::new("key".into(), "gemini-3.0-flash".into(), 2048)
        .with_include_thoughts(true);
    let gcfg = p.make_gen_config();
    let json = serde_json::to_value(&gcfg).unwrap();
    assert_eq!(json["thinkingConfig"]["includeThoughts"], true);
}

// MT-3: budget edge values
#[test]
fn thinking_budget_edge_values() {
    // 0 = disable
    let p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 2048)
        .with_thinking_budget(0)
        .unwrap();
    let json = serde_json::to_value(p.make_gen_config()).unwrap();
    assert_eq!(json["thinkingConfig"]["thinkingBudget"], 0);

    // -1 = dynamic
    let p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 2048)
        .with_thinking_budget(-1)
        .unwrap();
    let json = serde_json::to_value(p.make_gen_config()).unwrap();
    assert_eq!(json["thinkingConfig"]["thinkingBudget"], -1);

    // max = 32768
    let p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 2048)
        .with_thinking_budget(32768)
        .unwrap();
    let json = serde_json::to_value(p.make_gen_config()).unwrap();
    assert_eq!(json["thinkingConfig"]["thinkingBudget"], 32768);
}

#[test]
fn thinking_budget_invalid_values_rejected() {
    assert!(
        GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 2048)
            .with_thinking_budget(-2)
            .is_err()
    );
    assert!(
        GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 2048)
            .with_thinking_budget(32769)
            .is_err()
    );
}

#[test]
fn set_thinking_budget_runtime_mutates_in_place() {
    let mut p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 2048);
    assert!(p.current_thinking_budget().is_none());

    p.set_thinking_budget(Some(1024)).unwrap();
    assert_eq!(p.current_thinking_budget(), Some(1024));

    // M1: disable maps to Some(0), the explicit runtime "off" — None would mean "unset,
    // fall back to config default", which could silently re-enable thinking.
    p.set_thinking_budget(Some(0)).unwrap();
    assert_eq!(p.current_thinking_budget(), Some(0));
}

#[test]
fn set_thinking_budget_out_of_range_rejected() {
    let mut p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 2048);
    let err = p.set_thinking_budget(Some(-2)).unwrap_err();
    assert!(err.to_string().contains("out of range"), "{err}");
    let err = p.set_thinking_budget(Some(32769)).unwrap_err();
    assert!(err.to_string().contains("out of range"), "{err}");
}

#[test]
fn set_thinking_level_runtime_mutates_in_place() {
    let mut p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 2048);
    assert!(p.current_reasoning_effort().is_none());

    p.set_thinking_level(Some(ThinkingLevel::High));
    assert_eq!(p.current_reasoning_effort().as_deref(), Some("high"));

    p.set_thinking_level(None);
    assert!(p.current_reasoning_effort().is_none());
}

#[test]
fn compaction_part_is_rendered_as_text_part() {
    let messages = vec![
        msg(Role::System, "sys"),
        Message::from_parts(
            Role::Assistant,
            vec![MessagePart::Compaction {
                summary: "earlier work".into(),
            }],
        ),
        msg(Role::User, "continue"),
    ];
    let (_, contents) = convert_messages(&messages);
    assert_eq!(contents[1].role.as_deref(), Some("model"));
    assert_eq!(contents[1].parts[0].text.as_deref(), Some("earlier work"));
}

// --- #6814: agent-visibility filtering and Layer A ---

fn hidden(role: Role, text: &str) -> Message {
    Message {
        metadata: MessageMetadata::user_only(),
        ..msg(role, text)
    }
}

fn tool_use_msg(id: &str) -> Message {
    Message::from_parts(
        Role::Assistant,
        vec![MessagePart::ToolUse {
            id: id.into(),
            name: "bash".into(),
            input: serde_json::json!({"cmd": "ls"}),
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

fn has_function_call(contents: &[GeminiContent]) -> bool {
    contents
        .iter()
        .flat_map(|c| &c.parts)
        .any(|p| p.function_call.is_some())
}

fn has_function_response(contents: &[GeminiContent]) -> bool {
    contents
        .iter()
        .flat_map(|c| &c.parts)
        .any(|p| p.function_response.is_some())
}

fn all_text(contents: &[GeminiContent]) -> String {
    contents
        .iter()
        .flat_map(|c| &c.parts)
        .filter_map(|p| p.text.as_deref())
        .collect::<Vec<_>>()
        .join("|")
}

#[test]
fn debug_request_json_omits_user_only_messages() {
    let messages = vec![
        msg(Role::User, "visible question"),
        hidden(Role::Assistant, "SECRET-HIDDEN-ORIGINAL"),
    ];
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    let json = p.debug_request_json(&messages, &[], false).to_string();
    assert!(json.contains("visible question"));
    assert!(!json.contains("SECRET-HIDDEN-ORIGINAL"));
}

#[test]
fn hidden_pair_with_visible_summary_is_not_misclassified() {
    let mut req = tool_use_msg("t1");
    req.metadata = MessageMetadata::user_only();
    let mut resp = tool_result_msg("t1");
    resp.metadata = MessageMetadata::user_only();
    let summary = Message {
        metadata: MessageMetadata::agent_only(),
        ..msg(Role::Assistant, "ran bash")
    };
    let (_, contents) = convert_messages(&[msg(Role::User, "go"), req, resp, summary]);
    assert!(!has_function_call(&contents));
    assert!(!has_function_response(&contents));
    assert!(all_text(&contents).contains("ran bash"));
}

#[test]
fn layer_a_downgrades_unmatched_tool_use() {
    let (_, contents) = convert_messages(&[msg(Role::User, "go"), tool_use_msg("t1")]);
    assert!(!has_function_call(&contents));
    assert!(all_text(&contents).contains("[tool_use: bash]"));
}

#[test]
fn layer_a_downgrades_orphaned_tool_result() {
    let (_, contents) = convert_messages(&[msg(Role::User, "go"), tool_result_msg("t1")]);
    assert!(!has_function_response(&contents));
    assert!(all_text(&contents).contains("[tool result: t1] out"));
}

#[test]
fn intact_pair_is_unchanged() {
    let (_, contents) = convert_messages(&[
        msg(Role::User, "go"),
        tool_use_msg("t1"),
        tool_result_msg("t1"),
    ]);
    assert!(has_function_call(&contents));
    assert!(has_function_response(&contents));
    assert!(!all_text(&contents).contains("[tool"));
}

#[test]
fn visible_pair_straddling_a_hidden_message_stays_intact() {
    let (_, contents) = convert_messages(&[
        msg(Role::User, "go"),
        tool_use_msg("t1"),
        hidden(Role::User, "hidden in between"),
        tool_result_msg("t1"),
    ]);
    assert!(has_function_call(&contents));
    assert!(has_function_response(&contents));
    assert!(!all_text(&contents).contains("hidden in between"));
}

#[test]
fn runtime_note_is_a_text_part_after_the_function_response_in_the_same_content() {
    let mut tail = tool_result_msg("t1");
    tail.append_runtime_note("<runtime-note>NOTE</runtime-note>".into());
    let (_, contents) = convert_messages(&[msg(Role::User, "go"), tool_use_msg("t1"), tail]);

    let last = contents.last().unwrap();
    assert_eq!(last.role.as_deref(), Some("user"));
    assert_eq!(last.parts.len(), 2);
    assert!(last.parts[0].function_response.is_some());
    assert_eq!(
        last.parts[1].text.as_deref(),
        Some("<runtime-note>NOTE</runtime-note>")
    );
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
fn marker_checkpoint_never_reaches_the_gemini_request() {
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024);
    let json = p
        .debug_request_json(&messages_with_marker_checkpoint(), &[], false)
        .to_string();
    assert!(!json.contains("MARKER-ONLY-TEXT"), "{json}");
    assert!(json.contains("hello"));
}

#[tokio::test]
async fn embed_400_invalid_input_message_is_scrubbed_and_capped() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let secret = "sk-test-abcdefghijklmnop1234";
    let body = format!(
        "bad request key {secret} \x1b[31mred\x1b[0m {}",
        "x".repeat(5000)
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_string(body))
        .mount(&server)
        .await;
    let provider = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_embedding_model("text-embedding-004")
        .with_base_url(server.uri());

    let err = provider
        .embed("hi")
        .await
        .expect_err("400 must be an error");
    let LlmError::InvalidInput { message, .. } = err else {
        panic!("expected InvalidInput, got {err:?}");
    };
    assert!(!message.contains(secret));
    assert!(!message.chars().any(char::is_control));
    assert!(message.chars().count() <= crate::ApiErrorDetail::MAX_MESSAGE_CHARS);
    assert!(message.contains("bad request"));
}

/// Regression for #7286: the factory path (`with_client`) must not restore a following client.
#[tokio::test]
async fn gemini_with_client_does_not_follow_a_redirect() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let target = MockServer::start().await;
    let origin = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(308).insert_header("location", target.uri().as_str()))
        .mount(&origin)
        .await;

    let provider = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 64)
        .with_client(crate::http::llm_client(5))
        .with_base_url(origin.uri());
    let error = provider
        .chat(&[Message::from_legacy(Role::User, "hi")])
        .await
        .unwrap_err()
        .to_string();

    assert!(error.contains("308"), "a 3xx is an API error: {error}");
    assert!(target.received_requests().await.unwrap().is_empty());
}

async fn serve_json(content_type: &str, body: String) -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(body, content_type))
        .mount(&server)
        .await;
    server
}

/// Drain a streamed reply and return the usage the provider recorded for it.
async fn streamed_usage(events: &[&str]) -> Option<crate::provider::ResponseUsage> {
    use tokio_stream::StreamExt as _;

    let body: Vec<String> = events
        .iter()
        .map(|e| format!("data: {e}\r\n\r\n"))
        .collect();
    let server = serve_json("text/event-stream", body.concat()).await;
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(server.uri());
    let stream = p.chat_stream(&[msg(Role::User, "hi")]).await.unwrap();
    let _: Vec<_> = stream.collect().await;
    p.last_response_usage()
}

#[tokio::test]
async fn chat_stream_records_the_last_usage_metadata() {
    let usage = streamed_usage(&[
        r#"{"candidates":[{"content":{"parts":[{"text":"a"}]}}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":1}}"#,
        r#"{"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":3}}"#,
    ])
    .await
    .expect("usage recorded");

    assert_eq!((usage.input, usage.output), (7, 3));
}

#[tokio::test]
async fn chat_stream_without_usage_metadata_records_nothing() {
    let usage = streamed_usage(&[r#"{"candidates":[{"content":{"parts":[{"text":"a"}]}}]}"#]).await;

    assert!(usage.is_none());
}

/// Embed against a reply `body` and return what reached the embedding usage sink.
async fn embed_usage(body: &str) -> Vec<crate::CallUsage> {
    let server = serve_json("application/json", body.to_owned()).await;
    let p = GeminiProvider::new("key".into(), "gemini-2.0-flash".into(), 1024)
        .with_base_url(server.uri())
        .with_embedding_model("gemini-embedding-001");
    let calls = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&calls);
    let provider = crate::any::AnyProvider::Gemini(p)
        .with_embed_usage_sink(std::sync::Arc::new(move |call| recorded.lock().push(call)));
    provider.embed("hi").await.unwrap();
    calls.lock().clone()
}

#[tokio::test]
async fn embed_reports_prompt_tokens_to_the_usage_sink() {
    let calls =
        embed_usage(r#"{"embedding":{"values":[0.5]},"usageMetadata":{"promptTokenCount":5}}"#)
            .await;

    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].usage.input, calls[0].usage.output), (5, 0));
    assert_eq!(calls[0].model, "gemini-embedding-001");
    assert_eq!(calls[0].provider_kind, "cloud");
}

#[tokio::test]
async fn embed_without_usage_metadata_reports_nothing() {
    let calls = embed_usage(r#"{"embedding":{"values":[0.5]}}"#).await;

    assert_eq!(calls, []);
}

const THINKING_REPLY: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]}}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5,"thoughtsTokenCount":20}}"#;

/// #7437: thinking tokens are billed at the output rate.
#[tokio::test]
async fn chat_counts_thinking_tokens_as_output() {
    let server = serve_json("application/json", THINKING_REPLY.to_owned()).await;
    let p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 1024)
        .with_base_url(server.uri());

    p.chat(&[msg(Role::User, "hi")]).await.unwrap();

    let usage = p.last_response_usage().expect("usage recorded");
    assert_eq!((usage.input, usage.output), (10, 25));
    assert_eq!(usage.reasoning, Some(20));
}

/// #7437: the streamed `usageMetadata` counts thinking tokens too.
#[tokio::test]
async fn chat_stream_counts_thinking_tokens_as_output() {
    let usage = streamed_usage(&[THINKING_REPLY])
        .await
        .expect("usage recorded");

    assert_eq!((usage.input, usage.output), (10, 25));
    assert_eq!(usage.reasoning, Some(20));
}

/// #7439: embedding and model listing are not chat calls and keep the chat usage.
#[tokio::test]
async fn non_chat_requests_keep_chat_usage() {
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, ResponseTemplate};

    let server = wiremock::MockServer::start().await;
    for (route, body) in [
        (":generateContent$", THINKING_REPLY),
        (":embedContent$", r#"{"embedding":{"values":[0.5]}}"#),
    ] {
        Mock::given(method("POST"))
            .and(path_regex(route))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
    }
    // A failing listing keeps the test away from the on-disk model cache.
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 1024)
        .with_base_url(server.uri())
        .with_embedding_model("gemini-embedding-001");

    p.chat(&[msg(Role::User, "hi")]).await.unwrap();
    let before = p.last_response_usage();
    assert!(before.is_some());

    p.embed("text").await.unwrap();
    assert_eq!(p.last_response_usage(), before, "embed");

    assert!(p.list_models_remote().await.is_err());
    assert_eq!(p.last_response_usage(), before, "list_models_remote");
}

/// #7454: thought summaries are not part of a non-streamed answer.
#[tokio::test]
async fn non_streamed_replies_exclude_thought_parts() {
    let body = r#"{"candidates":[{"content":{"parts":[{"text":"pondering","thought":true},{"text":"ans"},{"text":"wer","thought":false}]}}]}"#;
    let server = serve_json("application/json", body.to_owned()).await;
    let p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 1024)
        .with_base_url(server.uri())
        .with_include_thoughts(true);
    let messages = [msg(Role::User, "hi")];

    assert_eq!(p.chat(&messages).await.unwrap(), "answer");
    let reply = p
        .chat_with_tools(&messages, &[crate::testing::noop_tool()])
        .await
        .unwrap();
    assert_matches!(reply, ChatResponse::Text { text, .. } if text == "answer");
}

#[tokio::test]
async fn reply_with_only_thought_parts_is_empty() {
    let body = r#"{"candidates":[{"content":{"parts":[{"text":"pondering","thought":true}]}}]}"#;
    let server = serve_json("application/json", body.to_owned()).await;
    let p = GeminiProvider::new("key".into(), "gemini-2.5-flash".into(), 1024)
        .with_base_url(server.uri());

    let err = p.chat(&[msg(Role::User, "hi")]).await.unwrap_err();
    assert_matches!(err, LlmError::EmptyResponse { .. });
}

fn call_response(calls: &[(Option<&str>, Option<&str>)]) -> GenerateContentResponse {
    let parts: Vec<_> = calls
        .iter()
        .map(|(id, signature)| {
            let mut part = serde_json::json!({"functionCall": {"name": "echo", "args": {}}});
            if let Some(id) = id {
                part["functionCall"]["id"] = (*id).into();
            }
            if let Some(signature) = signature {
                part["thoughtSignature"] = (*signature).into();
            }
            part
        })
        .collect();
    serde_json::from_value(serde_json::json!({"candidates": [{"content": {"parts": parts}}]}))
        .unwrap()
}

fn parsed_calls(
    response: GenerateContentResponse,
    signatures: &ThoughtSignatures,
) -> Vec<ToolUseRequest> {
    let parsed = parse_tool_response(response, signatures).unwrap();
    let ChatResponse::ToolUse { content, .. } = parsed else {
        panic!("expected tool calls");
    };
    content.tool_calls().cloned().collect()
}

fn answered_step(calls: &[ToolUseRequest]) -> [Message; 2] {
    let uses = calls
        .iter()
        .map(|c| MessagePart::ToolUse {
            id: c.id.clone(),
            name: c.name.to_string(),
            input: c.input.clone(),
        })
        .collect();
    let results = calls
        .iter()
        .map(|c| MessagePart::ToolResult {
            tool_use_id: c.id.clone(),
            content: "ok".into(),
            is_error: false,
        })
        .collect();
    [
        Message::from_parts(Role::Assistant, uses),
        Message::from_parts(Role::User, results),
    ]
}

/// `(functionCall parts, functionResponse parts)` of the body sent for `steps`.
fn sent_tool_parts(
    provider: &GeminiProvider,
    steps: &[&[ToolUseRequest]],
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut messages = vec![msg(Role::User, "go")];
    messages.extend(steps.iter().flat_map(|calls| answered_step(calls)));
    let body = provider.debug_request_json(&messages, &[], false);
    let parts: Vec<serde_json::Value> = body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["parts"].as_array().unwrap().clone())
        .collect();
    let with = |key: &str| {
        parts
            .iter()
            .filter(|p| p.get(key).is_some())
            .cloned()
            .collect()
    };
    (with("functionCall"), with("functionResponse"))
}

fn current_provider() -> GeminiProvider {
    GeminiProvider::new("key".into(), "gemini-3.6-flash".into(), 1024)
}

#[test]
fn only_models_of_an_older_generation_are_lenient() {
    for (model, lenient) in [
        ("gemini-1.5-pro", true),
        ("gemini-2.0-flash", true),
        ("gemini-2.5-pro", false),
        ("gemini-2.5-flash", false),
        ("gemini-2.5-flash-preview-05-20", false),
        ("gemini-2.5-flash-lite", true),
        ("gemini-2.5-flash-lite-preview-09-2025", true),
        ("gemini-3.6-flash", false),
        ("gemini-unknown-model", false),
    ] {
        assert_eq!(
            accepts_prefill_and_unsigned_calls(model),
            lenient,
            "{model}"
        );
    }
}

#[test]
fn api_call_id_is_sent_back_in_the_call_and_its_response() {
    let provider = current_provider();
    let calls = parsed_calls(
        call_response(&[(Some("api-1"), None)]),
        &provider.thought_signatures,
    );
    assert_eq!(calls[0].id, "api-1");

    let (sent, responses) = sent_tool_parts(&provider, &[&calls]);

    assert_eq!(sent[0]["functionCall"]["id"], "api-1");
    assert_eq!(responses[0]["functionResponse"]["id"], "api-1");
}

#[test]
fn missing_or_empty_api_call_id_gets_a_fresh_one() {
    let calls = parsed_calls(
        call_response(&[(None, None), (Some(""), None)]),
        &ThoughtSignatures::default(),
    );

    assert!(calls.iter().all(|c| !c.id.as_str().is_empty()));
    assert_ne!(calls[0].id, calls[1].id);
}

#[test]
fn parallel_calls_to_one_tool_keep_their_own_ids() {
    let provider = current_provider();
    let calls = parsed_calls(
        call_response(&[(Some("dup"), Some("sig")), (Some("dup"), None)]),
        &provider.thought_signatures,
    );
    assert_ne!(calls[0].id, calls[1].id);

    let (sent, responses) = sent_tool_parts(&provider, &[&calls]);

    for (i, call) in calls.iter().enumerate() {
        assert_eq!(sent[i]["functionCall"]["id"], call.id.as_str());
        assert_eq!(responses[i]["functionResponse"]["id"], call.id.as_str());
    }
    assert_eq!(sent[0]["thoughtSignature"], "sig");
    assert!(sent[1].get("thoughtSignature").is_none());
}

#[test]
fn repeated_api_call_id_keeps_two_signatures_apart() {
    let provider = current_provider();
    let signatures = &provider.thought_signatures;
    let first = parsed_calls(call_response(&[(Some("dup"), Some("one"))]), signatures);
    let second = parsed_calls(call_response(&[(Some("dup"), Some("two"))]), signatures);
    assert_ne!(first[0].id, second[0].id);

    let (sent, _) = sent_tool_parts(&provider, &[&first, &second]);

    assert_eq!(sent[0]["thoughtSignature"], "one");
    assert_eq!(sent[1]["thoughtSignature"], "two");
}

#[test]
fn foreign_call_id_is_sent_in_both_parts() {
    let calls = [ToolUseRequest {
        id: "toolu_01".into(),
        name: "echo".into(),
        input: serde_json::json!({}),
    }];

    let (sent, responses) = sent_tool_parts(&current_provider(), &[&calls]);

    assert_eq!(sent[0]["functionCall"]["id"], "toolu_01");
    assert_eq!(responses[0]["functionResponse"]["id"], "toolu_01");
    assert_eq!(sent[0]["thoughtSignature"], SKIP_SIGNATURE_VALIDATION);
}

#[test]
fn oldest_signature_is_evicted_at_capacity() {
    let signatures = ThoughtSignatures::default();
    for i in 0..=MAX_THOUGHT_SIGNATURES {
        signatures.record(i.to_string().into(), ThoughtSignature("s".into()));
    }

    assert!(signatures.get(&"0".into()).is_none());
    assert!(signatures.get(&"1".into()).is_some());
}

#[test]
fn request_without_user_content_is_refused_before_it_is_sent() {
    let messages = [msg(Role::Assistant, "prefill")];

    let result = current_provider().build_request(&messages);

    assert!(matches!(result, Err(LlmError::InvalidInput { .. })));
}
