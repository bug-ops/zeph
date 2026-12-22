// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance tests for #7153 (per-definition provider resolution) and the core wiring of #7157
//! (parent instruction block carried in `SpawnContext`).
//!
//! Needs `#[cfg(test)] mod subagent_provider_instructions_tests;` in `agent/tests/mod.rs`.

use std::collections::HashMap;
use std::path::PathBuf;

use zeph_config::{
    ModelSpec, ProviderEntry, ProviderKind, ProviderName, SubAgentConfig, SubagentInstructions,
    ThinkingEffort,
};
use zeph_llm::provider::LlmProvider as _;
use zeph_subagent::{ResumeTarget, SpawnOverrides, SubAgentDef, SubAgentError, SubAgentManager};

use crate::agent::Agent;
use crate::agent::agent_tests::{
    MockChannel, MockToolExecutor, create_test_registry, mock_provider,
};
use crate::agent::state::ProviderConfigSnapshot;
use crate::instructions::InstructionBlock;

fn snapshot() -> ProviderConfigSnapshot {
    ProviderConfigSnapshot {
        claude_api_key: None,
        openai_api_key: None,
        gemini_api_key: None,
        compatible_api_keys: HashMap::new(),
        llm_request_timeout_secs: 30,
        embedding_model: "nomic-embed-text".to_owned(),
        gonka_private_key: None,
        gonka_address: None,
        cocoon_access_hash: None,
    }
}

fn entry(name: &str) -> ProviderEntry {
    ProviderEntry {
        name: Some(name.to_owned()),
        provider_type: ProviderKind::Ollama,
        model: Some("qwen3:8b".to_owned()),
        ..ProviderEntry::default()
    }
}

fn agent() -> Agent<MockChannel> {
    Agent::new(
        mock_provider(vec![]),
        MockChannel::new(vec![]),
        create_test_registry(),
        None,
        5,
        MockToolExecutor::no_tools(),
    )
}

fn def_with(model: Option<ModelSpec>) -> SubAgentDef {
    let mut d = SubAgentDef::for_test("probe");
    d.model = model;
    d
}

#[test]
fn resolve_subagent_provider_none_and_inherit_clone_the_parent() {
    let agent = agent().with_provider_pool(vec![entry("quality")], snapshot());
    let parent = agent.provider.name().to_owned();
    for model in [None, Some(ModelSpec::Inherit)] {
        let p = agent
            .resolve_subagent_provider(&def_with(model))
            .expect("inherit resolves");
        assert_eq!(p.name(), parent);
    }
}

#[test]
fn resolve_subagent_provider_named_selects_pool_entry_case_insensitively() {
    let agent = agent().with_provider_pool(vec![entry("quality")], snapshot());
    let p = agent
        .resolve_subagent_provider(&def_with(Some(ModelSpec::Named("Quality".into()))))
        .expect("named resolves");
    assert_eq!(p.name(), "quality");
    assert_ne!(p.name(), agent.provider.name());
}

#[test]
fn resolve_subagent_provider_unknown_name_with_wired_pool_is_typed_error() {
    let agent = agent().with_provider_pool(vec![entry("quality")], snapshot());
    let err = agent
        .resolve_subagent_provider(&def_with(Some(ModelSpec::Named("opus".into()))))
        .expect_err("unknown provider");
    assert!(matches!(
        err,
        SubAgentError::UnknownProvider { ref def_name, ref provider }
            if def_name == "probe" && provider == "opus"
    ));
}

#[test]
fn resolve_subagent_provider_named_without_wired_pool_falls_back_to_parent() {
    let agent = agent();
    let p = agent
        .resolve_subagent_provider(&def_with(Some(ModelSpec::Named("quality".into()))))
        .expect("falls back");
    assert_eq!(p.name(), agent.provider.name());
}

/// An agent whose `low` and `plain` pool entries do and do not support reasoning effort,
/// with one `probe` definition selecting `model` and `effort`.
fn agent_with_definition(
    model: Option<&str>,
    effort: Option<ThinkingEffort>,
) -> Agent<MockChannel> {
    let openai = ProviderEntry {
        provider_type: ProviderKind::OpenAi,
        model: Some("gpt-5.4".to_owned()),
        ..entry("tunable")
    };
    let mut keys = snapshot();
    keys.openai_api_key = Some("sk-test".to_owned());
    let mut agent = agent().with_provider_pool(vec![openai, entry("plain")], keys);
    let mut mgr = SubAgentManager::new(1);
    let mut def = def_with(model.map(|name| ModelSpec::Named(name.into())));
    def.effort = effort;
    mgr.definitions_mut().push(def);
    agent.services.orchestration.subagent_manager = Some(mgr);
    agent
}

fn overrides(provider: Option<&str>, effort: Option<ThinkingEffort>) -> SpawnOverrides {
    SpawnOverrides {
        provider: provider.map(ProviderName::new),
        effort,
    }
}

#[test]
fn spawn_overrides_win_over_the_definition() {
    let agent = agent_with_definition(Some("plain"), Some(ThinkingEffort::Low));
    let p = agent
        .provider_for_overridden_spawn(
            "probe",
            &overrides(Some("tunable"), Some(ThinkingEffort::High)),
        )
        .expect("override resolves");
    assert_eq!(p.name(), "tunable");
    assert_eq!(p.current_reasoning_effort().as_deref(), Some("high"));
}

#[test]
fn definition_effort_applies_without_overrides() {
    let agent = agent_with_definition(Some("tunable"), Some(ThinkingEffort::Low));
    let p = agent
        .provider_for_overridden_spawn("probe", &SpawnOverrides::default())
        .expect("definition resolves");
    assert_eq!(p.current_reasoning_effort().as_deref(), Some("low"));
}

#[test]
fn unsupported_effort_does_not_refuse_the_spawn() {
    let agent = agent_with_definition(Some("plain"), Some(ThinkingEffort::High));
    let p = agent
        .provider_for_overridden_spawn("probe", &SpawnOverrides::default())
        .expect("spawn proceeds");
    assert_eq!(p.name(), "plain");
    assert_eq!(p.current_reasoning_effort(), None);
}

#[test]
fn override_provider_outside_the_pool_is_refused() {
    let agent = agent_with_definition(None, None);
    let err = agent
        .provider_for_overridden_spawn("probe", &overrides(Some("opus"), None))
        .expect_err("unknown provider");
    assert!(matches!(
        err,
        SubAgentError::UnknownProvider { ref provider, .. } if provider == "opus"
    ));
}

#[test]
fn resume_reuses_the_recorded_provider_and_effort() {
    let agent = agent_with_definition(Some("plain"), Some(ThinkingEffort::Low));
    let p = agent
        .provider_for_resume(&ResumeTarget {
            def_name: "probe".to_owned(),
            provider: Some(ProviderName::new("tunable")),
            effort: Some(ThinkingEffort::High),
        })
        .expect("recorded values resolve");
    assert_eq!(p.name(), "tunable");
    assert_eq!(p.current_reasoning_effort().as_deref(), Some("high"));
}

#[test]
fn resume_with_a_removed_provider_falls_back_to_the_definition() {
    let agent = agent_with_definition(Some("tunable"), Some(ThinkingEffort::Low));
    let p = agent
        .provider_for_resume(&ResumeTarget {
            def_name: "probe".to_owned(),
            provider: Some(ProviderName::new("removed")),
            effort: None,
        })
        .expect("definition resolves");
    assert_eq!(p.name(), "tunable");
    assert_eq!(p.current_reasoning_effort().as_deref(), Some("low"));
}

fn blocks() -> Vec<InstructionBlock> {
    vec![InstructionBlock {
        source: PathBuf::from("/p/zeph.md"),
        content: "PINEAPPLE-RULE".to_owned(),
    }]
}

#[test]
fn build_spawn_context_carries_rendered_parent_instruction_block() {
    let agent = agent().with_instruction_blocks(blocks());
    let cfg = SubAgentConfig::default();
    assert_eq!(cfg.instructions, SubagentInstructions::Inherit);
    let ctx = agent.build_spawn_context(&cfg);
    let text = ctx.inherited_instructions.expect("block carried");
    assert_eq!(
        text.as_str(),
        crate::context::render_instruction_blocks(&blocks())
    );
    assert!(text.as_str().contains("PINEAPPLE-RULE"));
}

#[test]
fn build_spawn_context_omits_block_when_config_is_none_or_no_blocks() {
    let none_cfg = SubAgentConfig {
        instructions: SubagentInstructions::None,
        ..SubAgentConfig::default()
    };
    assert!(
        agent()
            .with_instruction_blocks(blocks())
            .build_spawn_context(&none_cfg)
            .inherited_instructions
            .is_none()
    );
    assert!(
        agent()
            .build_spawn_context(&SubAgentConfig::default())
            .inherited_instructions
            .is_none()
    );
}
