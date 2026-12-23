// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7347: risk state crosses crates as typed values.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use zeph_common::risk::{RiskLevel, RiskSignal};
use zeph_config::PatternStrictness;
use zeph_tools::executor::{CallAttribution, ToolCall, ToolError, ToolExecutor, ToolOutput};
use zeph_tools::policy::{PolicyContext, PolicyEnforcer};
use zeph_tools::scope::ToolScope;
use zeph_tools::{PolicyGateExecutor, ScopedToolExecutor, SkillTrustLevel, ToolName};

struct Inner;

impl ToolExecutor for Inner {
    fn execute(
        &self,
        _response: &str,
    ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Ok(None))
    }
    fn execute_tool_call(
        &self,
        _call: &ToolCall,
    ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Ok(None))
    }
    zeph_tools::tool_executor_no_inner_defaults!();
}

fn call(tool: &str) -> ToolCall {
    ToolCall {
        tool_id: ToolName::new(tool),
        params: serde_json::Map::new(),
        context: None,
        tool_call_id: None,
        attribution: CallAttribution::default(),
    }
}

fn gate(default_effect: zeph_config::tools::DefaultEffect) -> PolicyGateExecutor<Inner> {
    let config = zeph_config::tools::PolicyConfig {
        enabled: true,
        default_effect,
        rules: Vec::new(),
        policy_file: None,
        policy_provider: zeph_common::ProviderName::default(),
    };
    PolicyGateExecutor::new(
        Inner,
        Arc::new(PolicyEnforcer::compile(&config).unwrap()),
        Arc::new(RwLock::new(PolicyContext {
            trust_level: SkillTrustLevel::Trusted,
            env: HashMap::new(),
        })),
    )
}

#[tokio::test]
async fn policy_deny_queues_a_typed_signal() {
    let queue = Arc::new(Mutex::new(Vec::<RiskSignal>::new()));
    let gate = gate(zeph_config::tools::DefaultEffect::Deny).with_signal_queue(Arc::clone(&queue));
    assert!(gate.execute_tool_call(&call("shell")).await.is_err());
    assert_eq!(*queue.lock(), [RiskSignal::PolicyDeny]);
}

#[tokio::test]
async fn out_of_scope_call_queues_a_typed_signal() {
    let registry = ["builtin:bash", "builtin:read"]
        .into_iter()
        .map(str::to_owned)
        .collect::<std::collections::HashSet<_>>();
    let (scope, _) = ToolScope::try_compile(
        "narrow",
        &["builtin:read".to_owned()],
        &registry,
        PatternStrictness::Strict,
        false,
    )
    .unwrap();
    let queue = Arc::new(Mutex::new(Vec::<RiskSignal>::new()));
    let scoped = ScopedToolExecutor::new(Inner, scope).with_signal_queue(Arc::clone(&queue));
    assert!(scoped.execute_tool_call(&call("bash")).await.is_err());
    assert!(
        scoped
            .execute_tool_call_confirmed(&call("bash"))
            .await
            .is_err()
    );
    assert_eq!(*queue.lock(), [RiskSignal::OutOfScope; 2]);
}

#[tokio::test]
async fn critical_risk_level_slot_denies_an_allowed_call() {
    let slot = Arc::new(RwLock::new(RiskLevel::Critical));
    let gate =
        gate(zeph_config::tools::DefaultEffect::Allow).with_trajectory_risk(Arc::clone(&slot));
    assert!(gate.execute_tool_call(&call("shell")).await.is_err());
    *slot.write() = RiskLevel::High;
    assert!(gate.execute_tool_call(&call("shell")).await.is_ok());
}
