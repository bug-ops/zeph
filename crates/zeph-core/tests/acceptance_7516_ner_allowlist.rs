// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance test for #7516: `pii_ner_allowlist` filters NER spans of tool output.
//! Run with `--features classifiers` (part of `full`).
#![cfg(feature = "classifiers")]
#![recursion_limit = "256"]

#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod billing_common;
#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod capture_common;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use billing_common::{FakeClaude, reply};
use capture_common::Capture;
use serde_json::json;
use zeph_config::{PiiFilterConfig, SecurityConfig, TimeoutConfig};
use zeph_core::Agent;
use zeph_llm::LlmError;
use zeph_llm::classifier::{ClassificationResult, ClassifierBackend, NerSpan};
use zeph_skills::registry::SkillRegistry;
use zeph_tools::executor::{ToolCall, ToolError, ToolExecutor, ToolOutput};

/// Byte limit of the NER input; adjust if #7053 gives the builder a typed limit.
const NER_LIMIT: usize = 8192;

struct Cities;

impl ClassifierBackend for Cities {
    fn classify<'a>(
        &'a self,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ClassificationResult, LlmError>> + Send + 'a>> {
        let spans = ["Zeph", "Paris"]
            .iter()
            .filter_map(|word| {
                text.find(word).map(|byte| {
                    let start = text[..byte].chars().count();
                    NerSpan {
                        label: "CITY".into(),
                        score: 0.99,
                        start,
                        end: start + word.chars().count(),
                    }
                })
            })
            .collect::<Vec<_>>();
        Box::pin(async move {
            Ok(ClassificationResult {
                label: "CITY".into(),
                score: 0.99,
                is_positive: !spans.is_empty(),
                spans,
            })
        })
    }

    fn backend_name(&self) -> &'static str {
        "cities"
    }
}

struct Lookup;

impl ToolExecutor for Lookup {
    fn execute(
        &self,
        _response: &str,
    ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Ok(None))
    }
    fn execute_tool_call(
        &self,
        call: &ToolCall,
    ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Ok(Some(ToolOutput {
            tool_name: call.tool_id.clone(),
            summary: "Zeph lives in Paris".into(),
            blocks_executed: 1,
            ..ToolOutput::default()
        })))
    }
    fn tool_definitions(&self) -> Vec<zeph_tools::registry::ToolDef> {
        vec![zeph_tools::registry::ToolDef {
            id: "lookup".into(),
            description: "look something up".into(),
            schema: schemars::json_schema!({"type": "object"}),
            invocation: zeph_tools::registry::InvocationHint::ToolCall,
            output_schema: None,
            server_id: None,
        }]
    }
    fn set_skill_env(&self, _env: Option<std::collections::HashMap<String, String>>) {}
    zeph_tools::tool_executor_no_inner_defaults!();
}

#[tokio::test]
async fn with_pii_ner_classifier_keeps_allowlisted_spans_and_redacts_the_rest() {
    let server = FakeClaude::start(vec![
        reply(
            &json!([{"type": "tool_use", "id": "t1", "name": "lookup", "input": {}}]),
            "tool_use",
        ),
        reply(&json!([{"type": "text", "text": "done"}]), "end_turn"),
    ]);
    let (channel, _output) = Capture::new(&["look it up"]);
    let security = SecurityConfig {
        pii_filter: PiiFilterConfig {
            enabled: true,
            ..PiiFilterConfig::default()
        },
        ..SecurityConfig::default()
    };
    let mut agent = Agent::new(
        server.provider(),
        channel,
        SkillRegistry::load(&[] as &[std::path::PathBuf]),
        None,
        5,
        Lookup,
    )
    .with_security(security, TimeoutConfig::default())
    .with_pii_ner_classifier(
        Arc::new(Cities),
        5_000,
        NER_LIMIT,
        3,
        vec!["zeph".to_owned()],
    );

    agent.run().await.unwrap();

    let requests = server.requests();
    let history = requests.last().unwrap()["messages"].to_string();
    assert!(history.contains("Zeph lives in"), "{history}");
    assert!(!history.contains("Paris"), "{history}");
}
