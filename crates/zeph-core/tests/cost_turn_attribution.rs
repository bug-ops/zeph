// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The main turn is priced at the model that answered, not at the configured one: after a router
//! fallback and after an ACP provider override.

#![recursion_limit = "256"]

#[expect(dead_code, reason = "not every shared fixture is used here")]
mod billing_common;

use std::sync::Arc;

use billing_common::{FakeClaude, MODEL, Script, reply, tracker};
use serde_json::json;
use zeph_common::money::CentsPer1k;
use zeph_core::config::{Config, ProviderEntry, ProviderKind};
use zeph_core::cost::{DailyLedger, ModelPricing};
use zeph_core::{Agent, AgentSessionConfig, PendingModelSwitch};
use zeph_llm::any::AnyProvider;
use zeph_llm::claude::ClaudeProvider;
use zeph_llm::router::RouterProvider;
use zeph_skills::registry::SkillRegistry;
use zeph_tools::executor::{ToolError, ToolExecutor, ToolOutput};

struct NoTools;
impl ToolExecutor for NoTools {
    fn execute(
        &self,
        _response: &str,
    ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Ok(None))
    }
    fn set_skill_env(&self, _env: Option<std::collections::HashMap<String, String>>) {}
    zeph_tools::tool_executor_no_inner_defaults!();
}

const CONFIGURED: &str = "configured-model";

fn config() -> Config {
    let mut c = Config::default();
    c.llm.providers = vec![ProviderEntry {
        provider_type: ProviderKind::Claude,
        name: Some("a".into()),
        model: Some(CONFIGURED.into()),
        ..ProviderEntry::default()
    }];
    c
}

fn costs(ledger: &DailyLedger) -> zeph_core::cost::CostTracker {
    let p = |v| CentsPer1k::new(v);
    tracker(ledger).with_pricing(
        CONFIGURED,
        ModelPricing {
            prompt_cents_per_1k: p(700.0),
            completion_cents_per_1k: p(0.0),
            cache_read_cents_per_1k: p(0.0),
            cache_write_cents_per_1k: p(0.0),
        },
    )
}

/// One request costs 1 cent on the serving model and 7 on the configured one.
#[tokio::test]
async fn router_fallback_turn_is_priced_under_the_serving_model() {
    let server = FakeClaude::start(vec![reply(
        &json!([{"type":"text","text":"hi"}]),
        "end_turn",
    )]);
    let dead = AnyProvider::Claude(
        ClaudeProvider::new("k".into(), CONFIGURED.into(), 256)
            .with_base_url("http://127.0.0.1:1")
            .with_provider_name("a"),
    );
    let AnyProvider::Claude(ok) = server.provider() else {
        panic!("the fake server hands out a Claude provider")
    };
    let ok = AnyProvider::Claude(ok.with_provider_name("b"));
    let router = AnyProvider::Router(Box::new(RouterProvider::new(vec![dead, ok])));
    let ledger = DailyLedger::new();
    let mut agent = Agent::new(
        router,
        Script::new(&["hello"]),
        SkillRegistry::load(&[] as &[std::path::PathBuf]),
        None,
        5,
        NoTools,
    )
    .apply_session_config(AgentSessionConfig::from_config(&config(), 100_000))
    .with_cost_tracker(costs(&ledger));
    let _ = agent.run().await;
    let models: Vec<_> = server
        .requests()
        .iter()
        .map(|r| r["model"].clone())
        .collect();
    assert_eq!(
        costs(&ledger).current_spend(),
        billing_common::cents(1),
        "served by {models:?}"
    );
}

#[tokio::test]
async fn acp_model_switch_turn_is_priced_under_the_serving_model() {
    let server = FakeClaude::start(vec![reply(
        &json!([{"type":"text","text":"hi"}]),
        "end_turn",
    )]);
    let slot = Arc::new(parking_lot::RwLock::new(Some(PendingModelSwitch::Model {
        provider: server.provider(),
        provider_name: "claude".to_owned(),
        model: MODEL.to_owned(),
    })));
    let ledger = DailyLedger::new();
    let mut agent = Agent::new(
        server.provider(),
        Script::new(&["hello"]),
        SkillRegistry::load(&[] as &[std::path::PathBuf]),
        None,
        5,
        NoTools,
    )
    .apply_session_config(AgentSessionConfig::from_config(&config(), 100_000))
    .with_provider_override(slot)
    .with_cost_tracker(costs(&ledger));
    let _ = agent.run().await;
    let models: Vec<_> = server
        .requests()
        .iter()
        .map(|r| r["model"].clone())
        .collect();
    assert_eq!(
        costs(&ledger).current_spend(),
        billing_common::cents(1),
        "served by {models:?} ({MODEL})"
    );
}
