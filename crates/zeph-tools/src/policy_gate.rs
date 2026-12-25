// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `PolicyGateExecutor`: wraps an inner `ToolExecutor` and enforces declarative policy
//! rules before delegating any tool call.
//!
//! Wiring order (outermost first):
//!   `PolicyGateExecutor` → `TrustGateExecutor` → `CompositeExecutor` → ...
//!
//! CRIT-03 note: legacy `execute()` / `execute_confirmed()` dispatch does NOT carry a
//! structured `tool_id`, so policy cannot be enforced there. These paths are preserved
//! for backward compat only; structured `execute_tool_call*` is the active dispatch path
//! in the agent loop.

use std::sync::Arc;

use parking_lot::RwLock;
use tracing::debug;
use zeph_common::risk::{RiskLevel, RiskSignal};

use crate::audit::{AuditEntry, AuditErrorCategory, AuditErrorDomain, AuditLogger, AuditResult};
use crate::error_taxonomy::{ErrorDomain, ToolErrorCategory};
use crate::executor::{ToolCall, ToolError, ToolExecutor, ToolOutput};
use crate::policy::{PolicyContext, PolicyDecision, PolicyEnforcer};
use crate::registry::{McpToolIdsHandle, ToolDef};

/// Current trajectory risk level (spec 050), shared between the agent loop and the gate.
///
/// The agent loop writes it after each `sentinel.current_risk()` call; `check_policy` downgrades
/// an `Allow` decision to `Deny` at [`RiskLevel::Critical`].
pub type TrajectoryRiskSlot = Arc<parking_lot::RwLock<RiskLevel>>;

/// Pending signals shared between executor layers and the agent loop.
///
/// Executors push [`RiskSignal`] values; `begin_turn()` drains the queue and records each one in
/// the trajectory sentinel.
pub type RiskSignalQueue = Arc<parking_lot::Mutex<Vec<RiskSignal>>>;

/// Wraps an inner `ToolExecutor`, evaluating `PolicyEnforcer` before delegating.
///
/// Policy is only applied to `execute_tool_call` / `execute_tool_call_confirmed`.
/// Legacy `execute` / `execute_confirmed` bypass policy — see CRIT-03 note above.
pub struct PolicyGateExecutor<T: ToolExecutor> {
    inner: T,
    enforcer: Arc<PolicyEnforcer>,
    context: Arc<RwLock<PolicyContext>>,
    audit: Option<Arc<AuditLogger>>,
    /// Optional trajectory risk level slot injected by the agent loop (spec 050).
    /// When `Some` and the level is `Critical`, all `Allow` decisions are downgraded.
    trajectory_risk: Option<TrajectoryRiskSlot>,
    /// Optional signal queue — `PolicyDeny` signals are pushed here; drained by `begin_turn()`.
    signal_queue: Option<RiskSignalQueue>,
    /// Live MCP tool-id registry used to label audit rows with the serving MCP server.
    mcp_tool_ids: Option<McpToolIdsHandle>,
}

impl<T: ToolExecutor + std::fmt::Debug> std::fmt::Debug for PolicyGateExecutor<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PolicyGateExecutor")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl<T: ToolExecutor> PolicyGateExecutor<T> {
    /// Create a new `PolicyGateExecutor`.
    #[must_use]
    pub fn new(
        inner: T,
        enforcer: Arc<PolicyEnforcer>,
        context: Arc<RwLock<PolicyContext>>,
    ) -> Self {
        Self {
            inner,
            enforcer,
            context,
            audit: None,
            trajectory_risk: None,
            signal_queue: None,
            mcp_tool_ids: None,
        }
    }

    /// Attach the live MCP tool-id registry so audit rows of MCP calls carry the server id.
    #[must_use]
    pub fn with_mcp_tool_ids(mut self, handle: McpToolIdsHandle) -> Self {
        self.mcp_tool_ids = Some(handle);
        self
    }

    /// Attach an audit logger to record every policy decision.
    #[must_use]
    pub fn with_audit(mut self, audit: Arc<AuditLogger>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Attach a trajectory risk slot (spec 050).
    ///
    /// When the slot reads [`RiskLevel::Critical`], any `Allow` decision from the policy
    /// enforcer is downgraded to `Deny` with `error_category = "trajectory_critical_downgrade"`.
    #[must_use]
    pub fn with_trajectory_risk(mut self, slot: TrajectoryRiskSlot) -> Self {
        self.trajectory_risk = Some(slot);
        self
    }

    /// Attach a shared signal queue so `PolicyDeny` decisions are recorded in the sentinel.
    ///
    /// The agent loop (`begin_turn`) drains the queue and feeds signals to the sentinel.
    #[must_use]
    pub fn with_signal_queue(mut self, queue: RiskSignalQueue) -> Self {
        self.signal_queue = Some(queue);
        self
    }

    fn push_signal(&self, signal: RiskSignal) {
        if let Some(ref q) = self.signal_queue {
            q.lock().push(signal);
        }
    }

    fn read_context(&self) -> PolicyContext {
        self.context.read().clone()
    }

    #[cfg(test)]
    fn trust_level_for_test(&self) -> crate::SkillTrustLevel {
        self.context.read().trust_level
    }

    /// Overwrite the current policy context (called by the agent loop on each turn).
    ///
    /// This performs a **direct assignment** — it does not apply `min_trust` clamping.
    /// It is the agent loop's mechanism for writing the base trust level derived from the
    /// agent definition. Orchestration-layer caps are applied separately via
    /// [`ToolExecutor::set_effective_trust`], which uses
    /// `min_trust` to ensure caps can only narrow, never raise, the stored trust level.
    ///
    /// Callers that want to impose a trust cap must use `set_effective_trust`, not this
    /// method — calling `update_context` with an elevated `trust_level` will bypass any
    /// previously applied caps.
    pub fn update_context(&self, new_ctx: PolicyContext) {
        *self.context.write() = new_ctx;
    }

    /// Return `true` when the trajectory sentinel is at Critical (spec 050).
    fn is_trajectory_critical(&self) -> bool {
        self.trajectory_risk
            .as_ref()
            .is_some_and(|slot| *slot.read() == RiskLevel::Critical)
    }

    async fn log_audit(
        &self,
        call: &ToolCall,
        result: AuditResult,
        error_category: Option<AuditErrorCategory>,
    ) {
        let Some(audit) = &self.audit else { return };
        let entry = AuditEntry {
            command: audit.params_text(&call.params),
            error_category,
            error_domain: error_category.map(|_| AuditErrorDomain::Security),
            ..AuditEntry::new(call.tool_id.clone(), result, call.attribution.clone())
        };
        audit.log(&entry).await;
    }

    async fn check_policy(&self, call: &ToolCall) -> Result<(), ToolError> {
        // Spec 050: at Critical risk level, deny ALL tool calls before policy evaluation.
        if self.is_trajectory_critical() {
            tracing::warn!(tool = %call.tool_id, "trajectory sentinel at Critical: denied (spec 050)");
            self.log_audit(
                call,
                AuditResult::Blocked {
                    reason: "trajectory_critical_downgrade".to_owned(),
                },
                Some(AuditErrorCategory::TrajectoryCriticalDowngrade),
            )
            .await;
            return Err(ToolError::Blocked {
                command: "Tool call denied by policy".to_owned(),
            });
        }

        let ctx = self.read_context();
        let decision = self
            .enforcer
            .evaluate(call.tool_id.as_str(), &call.params, &ctx);

        match &decision {
            PolicyDecision::Allow { trace } => {
                debug!(tool = %call.tool_id, trace = %trace, "policy: allow");
                if let Some(audit) = &self.audit {
                    let entry = AuditEntry {
                        command: audit.params_text(&call.params),
                        policy_match: Some(trace.clone()),
                        mcp_server_id: self
                            .mcp_tool_ids
                            .as_ref()
                            .and_then(|ids| ids.server_of(call.tool_id.as_str())),
                        ..AuditEntry::new(
                            call.tool_id.clone(),
                            AuditResult::Allowed,
                            call.attribution.clone(),
                        )
                    };
                    audit.log(&entry).await;
                }
                Ok(())
            }
            PolicyDecision::Deny { trace } => {
                debug!(tool = %call.tool_id, trace = %trace, "policy: deny");
                self.push_signal(RiskSignal::PolicyDeny);
                if let Some(audit) = &self.audit {
                    let entry = AuditEntry {
                        command: audit.params_text(&call.params),
                        error_category: Some(ToolErrorCategory::PolicyBlocked.into()),
                        error_domain: Some(ErrorDomain::Action.into()),
                        policy_match: Some(trace.clone()),
                        ..AuditEntry::new(
                            call.tool_id.clone(),
                            AuditResult::Blocked {
                                reason: trace.clone(),
                            },
                            call.attribution.clone(),
                        )
                    };
                    audit.log(&entry).await;
                }
                // MED-03: return generic error to LLM; trace goes to audit only.
                Err(ToolError::Blocked {
                    command: "Tool call denied by policy".to_owned(),
                })
            }
        }
    }
}

impl<T: ToolExecutor> ToolExecutor for PolicyGateExecutor<T> {
    // CRIT-03: legacy unstructured dispatch has no tool_id; policy cannot be enforced.
    // PolicyGateExecutor is only constructed when policy is enabled, so reject unconditionally.
    fn execute(
        &self,
        _response: &str,
    ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Err(ToolError::Blocked {
            command:
                "legacy unstructured dispatch is not supported when policy enforcement is enabled"
                    .into(),
        }))
    }

    fn execute_confirmed(
        &self,
        _response: &str,
    ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Err(ToolError::Blocked {
            command:
                "legacy unstructured dispatch is not supported when policy enforcement is enabled"
                    .into(),
        }))
    }

    fn mcp_dispatch_ids(&self) -> std::sync::Arc<crate::registry::McpToolIds> {
        self.inner.mcp_dispatch_ids()
    }

    fn tool_definitions(&self) -> Vec<ToolDef> {
        self.inner.tool_definitions()
    }

    async fn execute_tool_call(&self, call: &ToolCall) -> Result<Option<ToolOutput>, ToolError> {
        self.check_policy(call).await?;
        self.inner.execute_tool_call(call).await
    }

    // MED-04: policy is also enforced on confirmed calls — user confirmation does not
    // bypass declarative authorization.
    async fn execute_tool_call_confirmed(
        &self,
        call: &ToolCall,
    ) -> Result<Option<ToolOutput>, ToolError> {
        self.check_policy(call).await?;
        self.inner.execute_tool_call_confirmed(call).await
    }

    fn set_skill_env(&self, env: Option<std::collections::HashMap<String, String>>) {
        self.inner.set_skill_env(env);
    }

    fn set_effective_trust(&self, level: crate::SkillTrustLevel) {
        // Clamp: the new level must not be more trusted than what is already in effect.
        // This enforces the cap semantics — calling set_effective_trust with a higher-trust
        // value (e.g. Trusted) on an already-Quarantined executor must not raise privilege.
        let mut ctx = self.context.write();
        ctx.trust_level = ctx.trust_level.min_trust(level);
        let effective = ctx.trust_level;
        drop(ctx);
        self.inner.set_effective_trust(effective);
    }

    fn is_tool_retryable(&self, tool_id: &str) -> bool {
        self.inner.is_tool_retryable(tool_id)
    }

    fn is_tool_speculatable(&self, tool_id: &str) -> bool {
        self.inner.is_tool_speculatable(tool_id)
    }

    fn requires_confirmation(&self, call: &ToolCall) -> bool {
        self.inner.requires_confirmation(call)
    }

    fn checkpoint_undo(&self, n: usize) -> crate::executor::CheckpointActionResult {
        self.inner.checkpoint_undo(n)
    }

    fn checkpoint_redo(&self) -> crate::executor::CheckpointActionResult {
        self.inner.checkpoint_redo()
    }

    fn checkpoint_list(&self) -> crate::executor::CheckpointListResult {
        self.inner.checkpoint_list()
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::collections::HashMap;
    use std::sync::Arc;

    use zeph_config::ProviderName;

    use super::*;
    use crate::SkillTrustLevel;
    use crate::policy::{
        DefaultEffect, PolicyConfig, PolicyEffect, PolicyEnforcer, PolicyRuleConfig,
    };

    #[derive(Debug)]
    struct MockExecutor;

    impl ToolExecutor for MockExecutor {
        fn execute(
            &self,
            _: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }
        fn execute_tool_call(
            &self,
            call: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(Some(ToolOutput {
                tool_name: call.tool_id.clone(),
                summary: "ok".into(),
                blocks_executed: 1,
                filter_stats: None,
                diff: None,
                streamed: false,
                terminal_id: None,
                locations: None,
                raw_response: None,
                claim_source: None,
                ..Default::default()
            })))
        }

        crate::tool_executor_no_inner_defaults!();
    }

    fn make_gate(config: &PolicyConfig) -> PolicyGateExecutor<MockExecutor> {
        let enforcer = Arc::new(PolicyEnforcer::compile(config).unwrap());
        let context = Arc::new(RwLock::new(PolicyContext {
            trust_level: SkillTrustLevel::Trusted,
            env: HashMap::new(),
        }));
        PolicyGateExecutor::new(MockExecutor, enforcer, context)
    }

    fn make_call(tool_id: &str) -> ToolCall {
        ToolCall {
            tool_id: tool_id.into(),
            params: serde_json::Map::new(),
            attribution: crate::CallAttribution::default(),
            context: None,

            tool_call_id: None,
        }
    }

    fn make_call_with_path(tool_id: &str, path: &str) -> ToolCall {
        let mut params = serde_json::Map::new();
        params.insert("file_path".into(), serde_json::Value::String(path.into()));
        ToolCall {
            tool_id: tool_id.into(),
            params,
            attribution: crate::CallAttribution::default(),
            context: None,

            tool_call_id: None,
        }
    }

    #[derive(Debug)]
    struct FailingExecutor;

    impl ToolExecutor for FailingExecutor {
        fn execute(
            &self,
            _: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        fn execute_tool_call(
            &self,
            _: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Err(ToolError::Timeout { timeout_secs: 1 }))
        }

        crate::tool_executor_no_inner_defaults!();
    }

    #[tokio::test]
    async fn denied_call_is_audited_without_registered_secrets() {
        use zeph_sanitizer::secret_mask::{SecretCategory, SecretMaskRegistry};

        let secret = r#"pa"ss\\word-0123456789"#;
        let registry = Arc::new(SecretMaskRegistry::new());
        registry.register("KEY", secret, SecretCategory::Password);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.log");
        let config = crate::config::AuditConfig {
            destination: crate::config::AuditDestination::File(path.clone()),
            ..Default::default()
        };
        let audit = Arc::new(AuditLogger::from_config(&config, false).await.unwrap());
        audit.attach_secret_mask(registry);
        let policy = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Deny,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&policy).with_audit(audit);

        gate.execute_tool_call(&make_call_with_path("read", secret))
            .await
            .unwrap_err();

        let log = std::fs::read_to_string(&path).unwrap();
        assert!(!log.contains("word-0123456789"), "secret written: {log}");
        assert!(log.contains("<SECRET:password:"));
    }

    #[tokio::test]
    async fn allowed_call_that_fails_leaves_no_success_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.log");
        let config = crate::config::AuditConfig {
            destination: crate::config::AuditDestination::File(path.clone()),
            ..Default::default()
        };
        let audit = Arc::new(AuditLogger::from_config(&config, false).await.unwrap());
        let policy = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Allow,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let (writer, handle) = crate::McpToolIdsHandle::with_writer();
        let mut ids = crate::McpToolIds::default();
        ids.insert("srv_lookup".into(), "srv".into());
        writer.publish(ids);
        let gate = PolicyGateExecutor::new(
            FailingExecutor,
            Arc::new(PolicyEnforcer::compile(&policy).unwrap()),
            Arc::new(RwLock::new(PolicyContext {
                trust_level: SkillTrustLevel::Trusted,
                env: HashMap::new(),
            })),
        )
        .with_audit(audit)
        .with_mcp_tool_ids(handle);

        gate.execute_tool_call(&make_call("srv_lookup"))
            .await
            .unwrap_err();

        let log = std::fs::read_to_string(&path).unwrap();
        let entry: serde_json::Value = serde_json::from_str(log.trim()).unwrap();
        assert_eq!(entry["result"]["type"], "allowed");
        assert_eq!(entry["mcp_server_id"], "srv");
    }

    #[derive(Debug)]
    struct CheckpointingExecutor;

    impl ToolExecutor for CheckpointingExecutor {
        fn execute(
            &self,
            _: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }
        fn execute_tool_call(
            &self,
            _: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }
        fn checkpoint_undo(&self, n: usize) -> crate::executor::CheckpointActionResult {
            crate::executor::CheckpointActionResult {
                supported: true,
                message: "stub".into(),
                reverted_commands: n,
                ..Default::default()
            }
        }
        fn checkpoint_redo(&self) -> crate::executor::CheckpointActionResult {
            crate::executor::CheckpointActionResult {
                supported: true,
                message: "stub".into(),
                ..Default::default()
            }
        }
        fn checkpoint_list(&self) -> crate::executor::CheckpointListResult {
            crate::executor::CheckpointListResult {
                supported: true,
                ..Default::default()
            }
        }
        async fn execute_tool_call_confirmed(
            &self,
            call: &ToolCall,
        ) -> Result<Option<ToolOutput>, ToolError> {
            self.execute_tool_call(call).await
        }
        fn is_tool_speculatable(&self, _tool_id: &str) -> bool {
            false
        }
        fn requires_confirmation(&self, _call: &ToolCall) -> bool {
            false
        }
    }

    /// Regression test for #5931: `requires_confirmation` must be forwarded to `self.inner`.
    /// Before the fix it fell through to the base `ToolExecutor` default (`false`) regardless
    /// of the inner executor's actual policy.
    #[derive(Debug)]
    struct ConfirmationRequiredExecutor;

    impl ToolExecutor for ConfirmationRequiredExecutor {
        fn execute(
            &self,
            _: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }
        fn execute_tool_call(
            &self,
            _: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }
        fn requires_confirmation(&self, _call: &ToolCall) -> bool {
            true
        }

        async fn execute_tool_call_confirmed(
            &self,
            call: &ToolCall,
        ) -> Result<Option<ToolOutput>, ToolError> {
            self.execute_tool_call(call).await
        }
        fn checkpoint_undo(&self, _n: usize) -> crate::executor::CheckpointActionResult {
            crate::executor::CheckpointActionResult::unsupported()
        }
        fn checkpoint_redo(&self) -> crate::executor::CheckpointActionResult {
            crate::executor::CheckpointActionResult::unsupported()
        }
        fn checkpoint_list(&self) -> crate::executor::CheckpointListResult {
            crate::executor::CheckpointListResult::default()
        }
        fn is_tool_speculatable(&self, _tool_id: &str) -> bool {
            false
        }
    }

    #[test]
    fn requires_confirmation_delegated_to_inner() {
        let config = PolicyConfig {
            enabled: false,
            default_effect: DefaultEffect::Allow,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let enforcer = Arc::new(PolicyEnforcer::compile(&config).unwrap());
        let context = Arc::new(RwLock::new(PolicyContext {
            trust_level: SkillTrustLevel::Trusted,
            env: HashMap::new(),
        }));
        let gate = PolicyGateExecutor::new(ConfirmationRequiredExecutor, enforcer, context);
        assert!(
            gate.requires_confirmation(&make_call("shell")),
            "requires_confirmation must be forwarded to the inner executor's non-default value"
        );
    }

    #[test]
    fn checkpoint_methods_delegated_to_inner() {
        let config = PolicyConfig {
            enabled: false,
            default_effect: DefaultEffect::Allow,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let enforcer = Arc::new(PolicyEnforcer::compile(&config).unwrap());
        let context = Arc::new(RwLock::new(PolicyContext {
            trust_level: SkillTrustLevel::Trusted,
            env: HashMap::new(),
        }));
        let gate = PolicyGateExecutor::new(CheckpointingExecutor, enforcer, context);
        let undo_result = gate.checkpoint_undo(7);
        assert!(undo_result.supported);
        assert_eq!(
            undo_result.reverted_commands, 7,
            "n must be forwarded, not hardcoded"
        );
        assert!(gate.checkpoint_redo().supported);
        assert!(gate.checkpoint_list().supported);
    }

    #[tokio::test]
    async fn allow_by_default_when_default_allow() {
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Allow,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        let result = gate.execute_tool_call(&make_call("bash")).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn deny_by_default_when_default_deny() {
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Deny,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        let result = gate.execute_tool_call(&make_call("bash")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn deny_rule_blocks_tool() {
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Allow,
            rules: vec![PolicyRuleConfig {
                effect: PolicyEffect::Deny,
                tool: "shell".into(),
                paths: vec!["/etc/*".to_owned()],
                env: vec![],
                trust_level: None,
                args_match: None,
                capabilities: vec![],
            }],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        let result = gate
            .execute_tool_call(&make_call_with_path("shell", "/etc/passwd"))
            .await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn allow_rule_permits_tool() {
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Deny,
            rules: vec![PolicyRuleConfig {
                effect: PolicyEffect::Allow,
                tool: "shell".into(),
                paths: vec!["/tmp/*".to_owned()],
                env: vec![],
                trust_level: None,
                args_match: None,
                capabilities: vec![],
            }],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        let result = gate
            .execute_tool_call(&make_call_with_path("shell", "/tmp/foo.sh"))
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn error_message_is_generic() {
        // MED-03: LLM-facing error must not reveal rule details.
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Deny,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        let err = gate
            .execute_tool_call(&make_call("bash"))
            .await
            .unwrap_err();
        if let ToolError::Blocked { command } = err {
            assert!(!command.contains("rule["), "must not leak rule index");
            assert!(!command.contains("/etc/"), "must not leak path pattern");
        } else {
            panic!("expected Blocked error");
        }
    }

    #[tokio::test]
    async fn confirmed_also_enforces_policy() {
        // MED-04: execute_tool_call_confirmed must also check policy.
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Deny,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        let result = gate.execute_tool_call_confirmed(&make_call("bash")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    // GAP-05: execute_tool_call_confirmed allow path must delegate to inner executor.
    #[tokio::test]
    async fn confirmed_allow_delegates_to_inner() {
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Allow,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        let call = make_call("shell");
        let result = gate.execute_tool_call_confirmed(&call).await;
        assert!(result.is_ok(), "allow path must not return an error");
        let output = result.unwrap();
        assert!(
            output.is_some(),
            "inner executor must be invoked and return output on allow"
        );
        assert_eq!(
            output.unwrap().tool_name,
            "shell",
            "output tool_name must match the confirmed call"
        );
    }

    #[tokio::test]
    async fn legacy_execute_blocked_when_policy_enabled() {
        // CRIT-03: legacy dispatch has no tool_id; policy cannot be enforced.
        // PolicyGateExecutor must reject it unconditionally when policy is enabled.
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Deny,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        let result = gate.execute("```bash\necho hi\n```").await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
        let result_confirmed = gate.execute_confirmed("```bash\necho hi\n```").await;
        assert_matches!(result_confirmed, Err(ToolError::Blocked { .. }));
    }

    // GAP-06: set_effective_trust must update PolicyContext.trust_level so trust_level rules
    // are evaluated against the actual invoking skill trust, not the hardcoded Trusted default.
    #[tokio::test]
    async fn set_effective_trust_quarantined_blocks_verified_threshold_rule() {
        // Rule: allow shell when trust_level = Verified (threshold severity=1).
        // Context set to Quarantined (severity=2) via set_effective_trust.
        // Expected: context.severity(2) > threshold.severity(1) → rule does not fire → Deny.
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Deny,
            rules: vec![PolicyRuleConfig {
                effect: PolicyEffect::Allow,
                tool: "shell".into(),
                paths: vec![],
                env: vec![],
                trust_level: Some(SkillTrustLevel::Verified),
                args_match: None,
                capabilities: vec![],
            }],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        gate.set_effective_trust(SkillTrustLevel::Quarantined);
        let result = gate.execute_tool_call(&make_call("shell")).await;
        assert_matches!(
            result,
            Err(ToolError::Blocked { .. }),
            "Quarantined context must not satisfy a Verified trust threshold allow rule"
        );
    }

    #[tokio::test]
    async fn set_effective_trust_trusted_satisfies_verified_threshold_rule() {
        // Rule: allow shell when trust_level = Verified (threshold severity=1).
        // Context set to Trusted (severity=0) via set_effective_trust.
        // Expected: context.severity(0) <= threshold.severity(1) → rule fires → Allow.
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Deny,
            rules: vec![PolicyRuleConfig {
                effect: PolicyEffect::Allow,
                tool: "shell".into(),
                paths: vec![],
                env: vec![],
                trust_level: Some(SkillTrustLevel::Verified),
                args_match: None,
                capabilities: vec![],
            }],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        gate.set_effective_trust(SkillTrustLevel::Trusted);
        let result = gate.execute_tool_call(&make_call("shell")).await;
        assert!(
            result.is_ok(),
            "Trusted context must satisfy a Verified trust threshold allow rule"
        );
    }

    // GAP-1: trajectory_risk_slot at Critical must downgrade Allow to Deny.
    #[tokio::test]
    async fn critical_trajectory_blocks_any_allow() {
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Allow,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let slot: TrajectoryRiskSlot = Arc::new(RwLock::new(RiskLevel::Critical));
        let gate = make_gate(&config).with_trajectory_risk(slot);
        let result = gate.execute_tool_call(&make_call("builtin:shell")).await;
        assert_matches!(
            result,
            Err(ToolError::Blocked { .. }),
            "Critical trajectory must block even policy-allowed tool calls"
        );
        // LLM isolation: error message must not reveal risk level.
        if let Err(ToolError::Blocked { command }) = result {
            assert!(
                !command.contains("Critical") && !command.contains("trajectory"),
                "error message must not leak risk info to LLM: got '{command}'"
            );
        }
    }

    // Corollary: slot at High must NOT downgrade (only Critical does).
    #[tokio::test]
    async fn high_trajectory_does_not_block_allowed_tool() {
        let config = PolicyConfig {
            enabled: true,
            default_effect: DefaultEffect::Allow,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let slot: TrajectoryRiskSlot = Arc::new(RwLock::new(RiskLevel::High));
        let gate = make_gate(&config).with_trajectory_risk(slot);
        let result = gate.execute_tool_call(&make_call("builtin:shell")).await;
        assert!(
            result.is_ok(),
            "High (not Critical) must not block allowed tool calls"
        );
    }

    // ── Trust level clamping tests (#3993 constraint propagation) ────────────

    #[test]
    fn set_effective_trust_lower_trust_cap_narrows_down() {
        // Initial trust: Trusted (severity 0). Cap: Quarantined (severity 2).
        // After cap: trust must be Quarantined (cap narrows down).
        let config = PolicyConfig {
            enabled: false,
            default_effect: DefaultEffect::Allow,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        // Gate starts at Trusted.
        gate.set_effective_trust(SkillTrustLevel::Quarantined);
        assert_eq!(
            gate.trust_level_for_test(),
            SkillTrustLevel::Quarantined,
            "cap with lower trust must narrow executor trust level"
        );
    }

    #[test]
    fn set_effective_trust_higher_trust_cap_does_not_raise() {
        // Initial trust: Quarantined (set via update_context). Cap: Trusted (higher privilege).
        // After cap: trust must remain Quarantined — cap must not raise privilege.
        let config = PolicyConfig {
            enabled: false,
            default_effect: DefaultEffect::Allow,
            rules: vec![],
            policy_file: None,
            policy_provider: ProviderName::default(),
        };
        let gate = make_gate(&config);
        // Force-set context to Quarantined first.
        gate.update_context(PolicyContext {
            trust_level: SkillTrustLevel::Quarantined,
            env: std::collections::HashMap::new(),
        });
        // Attempt to raise to Trusted via cap — must be rejected.
        gate.set_effective_trust(SkillTrustLevel::Trusted);
        assert_eq!(
            gate.trust_level_for_test(),
            SkillTrustLevel::Quarantined,
            "cap with higher trust must NOT raise executor trust level"
        );
    }
}
