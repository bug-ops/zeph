// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Trust-level enforcement layer for tool execution.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use zeph_common::{SkillName, ToolName, TurnTrustFloor};

use crate::SkillTrustLevel;

use crate::audit::{AuditEntry, AuditLogger};
use crate::executor::{ToolCall, ToolError, ToolExecutor, ToolOutput};
use crate::permissions::{AutonomyLevel, PermissionAction, PermissionPolicy};
use crate::registry::{McpToolIdsHandle, ToolDef};
use crate::verifier::PreDispatchBlock;

/// Tools denied when a Quarantined skill is active, and the matching predicate.
///
/// Re-exported from `zeph_common::quarantine` — the canonical definitions live there so
/// `zeph-skills`, `zeph-tools`, and `zeph-orchestration` can all reference them without a
/// dependency cycle.
pub use zeph_common::quarantine::QUARANTINE_DENIED;
pub(crate) use zeph_common::quarantine::is_quarantine_denied;

/// Builds the denial message for a Quarantined-trust block.
///
/// `active_skills` is the turn's full active-skill list (`ToolCall::attribution`), not just
/// the specific skill(s) whose trust caused the fold — `TrustGateExecutor` only tracks the
/// already-folded `effective_trust`, not per-skill levels, so it cannot name exactly which
/// skill(s) are Quarantined, nor whether `tool_id`'s own target skill (e.g. `invoke_skill`'s
/// `skill_name` param) is among them. Naming the turn's active skill set instead of flatly
/// blaming `tool_id` resolves the misattribution from #5729 without asserting anything the
/// gate cannot verify: this denial means the turn's *combined* trust floor is quarantined
/// (weakest-link policy, see `assembly.rs` and this module's doc comment) — it may or may not
/// be about the specific tool/skill targeted by this call.
pub(crate) fn quarantine_denial_message(tool_id: &str, active_skills: &[SkillName]) -> String {
    if active_skills.is_empty() {
        format!("{tool_id} denied (trust=quarantined)")
    } else {
        let active_skills: Vec<&str> = active_skills.iter().map(SkillName::as_str).collect();
        format!(
            "{tool_id} denied: this turn's active skill set {active_skills:?} has a combined \
             trust floor of quarantined (weakest-link policy over all co-active skills this \
             turn; this reflects the turn's overall trust floor and may not be about the \
             specific tool/skill you targeted)"
        )
    }
}

/// Parameters that carry the target of a call to a tool without a row in [`RuleInput::of`].
const TARGET_KEYS: [&str; 8] = [
    "command",
    "file_path",
    "path",
    "query",
    "url",
    "uri",
    "source",
    "destination",
];

/// What the permission rules of one call are matched against.
struct RuleInput {
    /// Each value is checked on its own; one value can have several spellings.
    values: Vec<Vec<String>>,
    /// The values as the model sent them, for the confirmation or denial.
    shown: String,
}

impl RuleInput {
    /// Takes only the parameters `tool_id` reads, so a key the tool ignores can neither satisfy
    /// a rule nor describe the call. An unknown tool is checked against every [`TARGET_KEYS`]
    /// value present.
    fn of(
        tool_id: &str,
        params: &serde_json::Map<String, serde_json::Value>,
        tool_dir: Option<&Path>,
    ) -> Self {
        // (keys read, keys that are file system paths, whether the tool has no row of its own)
        let (keys, paths, unlisted): (&[&str], &[&str], bool) = match tool_id {
            "bash" => (&["command"], &[], false),
            "read"
            | "write"
            | "edit"
            | "grep"
            | "list_directory"
            | "create_directory"
            | "delete_path"
            | "set_working_directory"
            | "diagnostics"
            | "read_file"
            | "write_file" => (&["path"], &["path"], false),
            "move_path" | "copy_path" => (
                &["source", "destination"],
                &["source", "destination"],
                false,
            ),
            "find_path" => (&["pattern", "path"], &["path"], false),
            "fetch" | "web_scrape" => (&["url"], &[], false),
            "web_search" | "memory_search" => (&["query"], &[], false),
            "search_code" => (&["query", "symbol"], &[], false),
            // Their `path` is not a path below the working directory.
            "load_skill" | "module_summary" => (&["path"], &[], false),
            _ => (&TARGET_KEYS, &[], true),
        };
        let mut found: Vec<(&str, &str)> = keys
            .iter()
            .filter_map(|&key| Some((key, params.get(key)?.as_str()?)))
            .collect();
        if tool_id == "grep" && found.is_empty() {
            found.push(("path", "."));
        }

        let mut values: Vec<Vec<String>> = found
            .iter()
            .map(|&(key, value)| {
                if paths.contains(&key) {
                    path_spellings(value, tool_dir)
                } else {
                    vec![value.to_owned()]
                }
            })
            .collect();
        if tool_id == "bash"
            && let Some(line) = command_with_args(params)
        {
            values.push(vec![line]);
        }

        let shown = match found.as_slice() {
            [(_, value)] if !unlisted => (*value).to_owned(),
            [(_, source), (_, destination)] if matches!(tool_id, "move_path" | "copy_path") => {
                format!("{source} -> {destination}")
            }
            _ => found
                .iter()
                .map(|(key, value)| format!("{key}: {value}"))
                .collect::<Vec<_>>()
                .join(", "),
        };
        Self { values, shown }
    }

    /// The strictest decision over all values: deny, then ask, then allow.
    fn decide(&self, policy: &PermissionPolicy, tool_id: &str) -> PermissionAction {
        let strictness = |action: &PermissionAction| match action {
            PermissionAction::Allow => 0,
            PermissionAction::Ask => 1,
            _ => 2,
        };
        self.values
            .iter()
            .map(|spellings| policy.check_spellings(tool_id, spellings))
            .max_by_key(strictness)
            .unwrap_or_else(|| policy.check(tool_id, ""))
    }
}

/// `command` followed by `args`, as the ACP `bash` runs them.
///
/// It is matched but not shown: the local shell ignores `args`, so showing them would let a call
/// add harmless looking text to the prompt.
fn command_with_args(params: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let command = params.get("command")?.as_str()?;
    let args = params.get("args")?.as_array()?;
    (!args.is_empty()).then(|| {
        std::iter::once(command)
            .chain(args.iter().filter_map(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    })
}

/// The absolute form of `path`, and the relative one when it is below the directory the tool
/// resolves it against: `tool_dir`, or else the current directory.
///
/// Symbolic links are not resolved: a resolved form would stop matching the pattern the user wrote.
fn path_spellings(path: &str, tool_dir: Option<&Path>) -> Vec<String> {
    let path = Path::new(path);
    let (absolute, base) = match tool_dir {
        Some(dir) => (
            crate::file::join_normalized(dir, path),
            Some(dir.to_path_buf()),
        ),
        None => (
            crate::file::absolute_path(path),
            std::env::current_dir().ok(),
        ),
    };
    let relative = base.and_then(|base| {
        let below = absolute.strip_prefix(base).ok()?;
        Some(if below.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            below.display().to_string()
        })
    });
    std::iter::once(absolute.display().to_string())
        .chain(relative)
        .collect()
}

/// Tools that resolve a relative path against a directory of their own, not the process
/// directory.
///
/// Path rules must match the file a tool opens, so the gate has to know that directory, for
/// example the session directory of the IDE file tools in an ACP session.
///
/// # Examples
///
/// ```
/// use zeph_tools::{ToolDirectory, ToolName};
///
/// let directory = ToolDirectory::new("/work/session", [ToolName::new("read_file")]);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDirectory {
    dir: PathBuf,
    tool_ids: Vec<ToolName>,
}

impl ToolDirectory {
    /// `dir` must be the directory the tools named by `tool_ids` join relative paths to. Such
    /// tools are expected not to expand `~`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>, tool_ids: impl IntoIterator<Item = ToolName>) -> Self {
        Self {
            dir: dir.into(),
            tool_ids: tool_ids.into_iter().collect(),
        }
    }

    fn of_tool(&self, tool_id: &ToolName) -> Option<&Path> {
        self.tool_ids
            .contains(tool_id)
            .then_some(self.dir.as_path())
    }
}

/// Why the gate does not let a call run.
enum Refusal {
    /// The turn's trust floor forbids the tool; holds the message shown to the model.
    Trust(String),
    /// The permission policy denies the call; holds the call as the model sent it.
    Denied(String),
    /// The user has to approve the call first; holds the call as the model sent it.
    Unconfirmed(String),
}

impl From<Refusal> for ToolError {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Trust(command) | Refusal::Denied(command) => Self::Blocked { command },
            Refusal::Unconfirmed(command) => Self::ConfirmationRequired { command },
        }
    }
}

/// Wraps an inner `ToolExecutor` and applies trust-level permission overlays.
pub struct TrustGateExecutor<T: ToolExecutor> {
    inner: T,
    policy: PermissionPolicy,
    effective_trust: TurnTrustFloor,
    /// Live registry of sanitized MCP tool ids. When a Quarantined skill is active, any tool
    /// whose id appears in it is denied — regardless of whether its name matches
    /// `QUARANTINE_DENIED`. `None` until [`with_mcp_tool_ids`](Self::with_mcp_tool_ids) attaches
    /// the handle published by the agent's single MCP tool-list writer.
    mcp_tool_ids: Option<McpToolIdsHandle>,
    tool_directory: Option<ToolDirectory>,
    audit: Option<Arc<AuditLogger>>,
}

impl<T: ToolExecutor + std::fmt::Debug> std::fmt::Debug for TrustGateExecutor<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrustGateExecutor")
            .field("inner", &self.inner)
            .field("policy", &self.policy)
            .field("effective_trust", &self.effective_trust())
            .field("mcp_tool_ids", &self.mcp_tool_ids)
            .field("tool_directory", &self.tool_directory)
            .field("audit", &self.audit)
            .finish()
    }
}

impl<T: ToolExecutor> TrustGateExecutor<T> {
    #[must_use]
    pub fn new(inner: T, policy: PermissionPolicy) -> Self {
        Self {
            inner,
            policy,
            effective_trust: TurnTrustFloor::new(SkillTrustLevel::Trusted),
            mcp_tool_ids: None,
            tool_directory: None,
            audit: None,
        }
    }

    /// Records every structured tool call the gate refuses in the audit log.
    ///
    /// The executors the gate wraps never see a call it refuses, so only the gate can log the
    /// refusal. A request for confirmation is not a refusal and writes nothing.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use zeph_tools::{
    ///     AuditConfig, AuditLogger, PermissionPolicy, ShellConfig, ShellExecutor,
    ///     TrustGateExecutor,
    /// };
    ///
    /// # async fn demo() -> std::io::Result<()> {
    /// let audit = Arc::new(AuditLogger::from_config(&AuditConfig::default(), false).await?);
    /// let shell = ShellExecutor::new(&ShellConfig::default());
    /// let gate = TrustGateExecutor::new(shell, PermissionPolicy::default()).with_audit(audit);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_audit(mut self, audit: Arc<AuditLogger>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Matches the path rules of the tools in `directory` against that directory.
    #[must_use]
    pub fn with_tool_directory(mut self, directory: ToolDirectory) -> Self {
        self.tool_directory = Some(directory);
        self
    }

    /// Attaches the live MCP tool-id registry consulted by the Quarantine deny rule.
    #[must_use]
    pub fn with_mcp_tool_ids(mut self, handle: McpToolIdsHandle) -> Self {
        self.mcp_tool_ids = Some(handle);
        self
    }

    /// Replaces this gate's trust floor with an externally-owned, shared one (#6701).
    ///
    /// Use when another component (e.g. `SkillTrustGate`) must observe and fold the exact
    /// same cell this gate reads in `check_trust` — pass the same
    /// `TurnTrustFloor` to both instead of relying on [`trust_floor`](Self::trust_floor),
    /// which can only be called *after* this gate already exists.
    #[must_use]
    pub fn with_trust_floor(mut self, floor: TurnTrustFloor) -> Self {
        self.effective_trust = floor;
        self
    }

    /// Returns a clone of the shared per-turn trust floor (#6701).
    ///
    /// Cloning is cheap (an `Arc` clone) and shares the same underlying cell — callers that
    /// need to downgrade trust from outside the `ToolExecutor` trait chain (e.g. a subagent
    /// spawn applying an inherited trust cap, or `SkillTrustGate::resolve_body` degrading on
    /// a Quarantined body read) can call [`TurnTrustFloor::fold`] on the returned handle
    /// directly instead of routing a `set_effective_trust` call back down through every
    /// wrapping executor layer.
    #[must_use]
    pub fn trust_floor(&self) -> TurnTrustFloor {
        self.effective_trust.clone()
    }

    pub fn set_effective_trust(&self, level: SkillTrustLevel) {
        self.effective_trust.set(level);
    }

    #[must_use]
    pub fn effective_trust(&self) -> SkillTrustLevel {
        self.effective_trust.get()
    }

    fn is_mcp_tool(&self, tool_id: &str) -> bool {
        self.mcp_tool_ids
            .as_ref()
            .is_some_and(|ids| ids.contains(tool_id))
    }

    /// Enforces per-call trust policy.
    ///
    /// `effective_trust` (see [`set_effective_trust`](Self::set_effective_trust)) is a single
    /// value folded via `SkillTrustLevel::min_trust` across ALL skills active in the current
    /// turn — computed in `zeph_core::agent::context::assembly`. This is a deliberate
    /// weakest-link policy: if ANY skill active this turn is Quarantined,
    /// [`QUARANTINE_DENIED`] tools (including `invoke_skill`/`load_skill`) are denied for the
    /// WHOLE turn, regardless of which specific skill/tool a call targets — this guards
    /// against a Quarantined (potentially prompt-injected) skill's content steering the model
    /// into invoking other tools/skills as a side channel. See #5729 for the resulting UX gap
    /// (an unrelated, non-quarantined skill's own `invoke_skill` call is also denied) and why
    /// the policy itself is intentionally kept — `active_skills` is used only to make the
    /// denial message name the turn's active skill set instead of misattributing the block to
    /// `tool_id` itself.
    fn check_trust(&self, call: &ToolCall) -> Result<(), Refusal> {
        self.check_trust_floor(call)?;
        let tool_id = call.tool_id.as_str();

        // PermissionPolicy was designed for the bash tool. In Supervised mode, tools
        // without explicit rules default to Ask, which incorrectly blocks MCP/LSP tools
        // and native read-only tools (both are already categorized elsewhere: MCP/LSP
        // tools via `mcp_tool_ids`, read-only native tools via `permissions::READONLY_TOOLS`).
        // Skip the policy check only for tools that fall into one of those two known-safe
        // categories — trust-level enforcement above is sufficient for them. Any other
        // unconfigured tool (e.g. `diagnostics`, which runs cargo check/clippy and can
        // execute arbitrary code via build.rs/proc-macros) falls through to the Ask
        // default below; see #5575.
        // ReadOnly mode is excluded: its allowlist is enforced inside policy.check().
        //
        // INVARIANT: the executor of `bash_stdin` MUST ask through its own permission gate on
        // every call and refuse without one (`AcpShellExecutor`). Asking here as well would hold
        // the write until the whole batch, the `bash` call it feeds included, has ended (#7486).
        if self.policy.autonomy_level() == AutonomyLevel::Supervised
            && self.policy.rules().get(tool_id).is_none()
            && (self.is_mcp_tool(tool_id)
                || crate::permissions::is_readonly_tool(tool_id)
                || tool_id == "bash_stdin")
        {
            return Ok(());
        }

        let tool_dir = self
            .tool_directory
            .as_ref()
            .and_then(|directory| directory.of_tool(&call.tool_id));
        let input = RuleInput::of(tool_id, &call.params, tool_dir);
        match input.decide(&self.policy, tool_id) {
            PermissionAction::Allow => Ok(()),
            PermissionAction::Ask => Err(Refusal::Unconfirmed(input.shown)),
            _ => Err(Refusal::Denied(input.shown)),
        }
    }

    /// The part of [`check_trust`](Self::check_trust) that a user's approval does not lift.
    fn check_trust_floor(&self, call: &ToolCall) -> Result<(), Refusal> {
        let tool_id = call.tool_id.as_str();
        match self.effective_trust() {
            SkillTrustLevel::Blocked => Err(Refusal::Trust(
                "all tools blocked (trust=blocked)".to_owned(),
            )),
            SkillTrustLevel::Quarantined
                if is_quarantine_denied(tool_id) || self.is_mcp_tool(tool_id) =>
            {
                Err(Refusal::Trust(quarantine_denial_message(
                    tool_id,
                    &call.attribution.active_skills,
                )))
            }
            _ => Ok(()),
        }
    }

    /// Audits `refusal` and turns it into the error the caller gets.
    async fn refuse(&self, call: &ToolCall, refusal: Refusal) -> ToolError {
        let reason = match &refusal {
            Refusal::Trust(message) => Some(message.clone()),
            Refusal::Denied(_) => Some("denied by permission policy".to_owned()),
            Refusal::Unconfirmed(_) => None,
        };
        if let (Some(audit), Some(reason)) = (&self.audit, reason) {
            let block = PreDispatchBlock {
                tool: call.tool_id.clone(),
                verifier: "trust_gate",
                reason,
                args_json: audit.params_text(&call.params),
                attribution: call.attribution.clone(),
            };
            let entry = AuditEntry {
                mcp_server_id: self
                    .mcp_tool_ids
                    .as_ref()
                    .and_then(|ids| ids.server_of(call.tool_id.as_str())),
                ..AuditEntry::pre_execution_block(&block)
            };
            audit.log(&entry).await;
        }
        refusal.into()
    }
}

impl<T: ToolExecutor> ToolExecutor for TrustGateExecutor<T> {
    async fn execute(&self, response: &str) -> Result<Option<ToolOutput>, ToolError> {
        // The legacy fenced-block path does not provide a tool_id, so QUARANTINE_DENIED
        // cannot be applied selectively. Block entirely for Quarantined to match the
        // conservative posture: unknown tool identity = deny.
        match self.effective_trust() {
            SkillTrustLevel::Blocked | SkillTrustLevel::Quarantined => {
                return Err(ToolError::Blocked {
                    command: format!(
                        "tool execution denied (trust={})",
                        format!("{:?}", self.effective_trust()).to_lowercase()
                    ),
                });
            }
            _ => {}
        }
        self.inner.execute(response).await
    }

    async fn execute_confirmed(&self, response: &str) -> Result<Option<ToolOutput>, ToolError> {
        // Same rationale as execute(): no tool_id available for QUARANTINE_DENIED check.
        match self.effective_trust() {
            SkillTrustLevel::Blocked | SkillTrustLevel::Quarantined => {
                return Err(ToolError::Blocked {
                    command: format!(
                        "tool execution denied (trust={})",
                        format!("{:?}", self.effective_trust()).to_lowercase()
                    ),
                });
            }
            _ => {}
        }
        self.inner.execute_confirmed(response).await
    }

    fn mcp_dispatch_ids(&self) -> std::sync::Arc<crate::registry::McpToolIds> {
        self.inner.mcp_dispatch_ids()
    }

    fn tool_definitions(&self) -> Vec<ToolDef> {
        self.inner.tool_definitions()
    }

    async fn execute_tool_call(&self, call: &ToolCall) -> Result<Option<ToolOutput>, ToolError> {
        if let Err(refusal) = self.check_trust(call) {
            return Err(self.refuse(call, refusal).await);
        }
        self.inner.execute_tool_call(call).await
    }

    async fn execute_tool_call_confirmed(
        &self,
        call: &ToolCall,
    ) -> Result<Option<ToolOutput>, ToolError> {
        // The caller already obtained user approval, so only the trust floor applies.
        if let Err(refusal) = self.check_trust_floor(call) {
            return Err(self.refuse(call, refusal).await);
        }
        self.inner.execute_tool_call_confirmed(call).await
    }

    fn set_skill_env(&self, env: Option<std::collections::HashMap<String, String>>) {
        self.inner.set_skill_env(env);
    }

    fn is_tool_retryable(&self, tool_id: &str) -> bool {
        self.inner.is_tool_retryable(tool_id)
    }

    fn is_tool_speculatable(&self, tool_id: &str) -> bool {
        self.inner.is_tool_speculatable(tool_id)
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

    fn set_effective_trust(&self, level: crate::SkillTrustLevel) {
        self.effective_trust.set(level);
    }

    /// Returns `true` when the current policy would require confirmation for `call`.
    ///
    /// Mirrors the decision in [`execute_tool_call`](Self::execute_tool_call) without
    /// executing the tool. The speculative engine calls this to skip dispatch for tools
    /// that require user approval.
    fn requires_confirmation(&self, call: &crate::executor::ToolCall) -> bool {
        matches!(self.check_trust(call), Err(Refusal::Unconfirmed(_)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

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

    fn make_call(tool_id: &str) -> ToolCall {
        ToolCall {
            tool_id: tool_id.into(),
            params: serde_json::Map::new(),
            attribution: crate::CallAttribution::default(),
            context: None,

            tool_call_id: None,
        }
    }

    fn make_call_with_cmd(tool_id: &str, cmd: &str) -> ToolCall {
        let mut params = serde_json::Map::new();
        params.insert("command".into(), serde_json::Value::String(cmd.into()));
        ToolCall {
            tool_id: tool_id.into(),
            params,
            attribution: crate::CallAttribution::default(),
            context: None,

            tool_call_id: None,
        }
    }

    fn make_call_with_skills(tool_id: &str, skills: &[&str]) -> ToolCall {
        ToolCall {
            tool_id: tool_id.into(),
            params: serde_json::Map::new(),
            attribution: crate::CallAttribution::new(None, skills.iter()),
            context: None,

            tool_call_id: None,
        }
    }

    fn blocked_command(result: Result<Option<ToolOutput>, ToolError>) -> String {
        match result {
            Err(ToolError::Blocked { command }) => command,
            other => panic!("expected Err(ToolError::Blocked {{ .. }}), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn supervised_readonly_native_tool_without_rule_allowed() {
        // "read" is a native read-only tool (permissions::READONLY_TOOLS) — it must
        // still bypass the Ask default in Supervised mode even without an explicit rule.
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Trusted);

        let result = gate.execute_tool_call(&make_call("read")).await;
        assert!(result.is_ok());
    }

    fn call_with(tool_id: &str, params: &[(&str, &str)]) -> ToolCall {
        let mut call = make_call(tool_id);
        call.params = params
            .iter()
            .map(|(key, value)| ((*key).to_owned(), serde_json::Value::from(*value)))
            .collect();
        call
    }

    fn policy_for(tool_id: &str, rules: &[(&str, PermissionAction)]) -> PermissionPolicy {
        let rules = rules
            .iter()
            .map(|(pattern, action)| crate::permissions::PermissionRule {
                pattern: (*pattern).to_owned(),
                action: *action,
            })
            .collect();
        PermissionPolicy::new(std::collections::HashMap::from([(
            tool_id.to_owned(),
            rules,
        )]))
    }

    fn gate_with_rules(
        tool_id: &str,
        rules: &[(&str, PermissionAction)],
    ) -> TrustGateExecutor<MockExecutor> {
        let gate = TrustGateExecutor::new(MockExecutor, policy_for(tool_id, rules));
        gate.set_effective_trust(SkillTrustLevel::Trusted);
        gate
    }

    /// A `deny` rule on a path must stop every file tool that touches it.
    #[tokio::test]
    async fn path_deny_rules_apply_to_every_file_tool() {
        use PermissionAction::{Allow, Deny};

        let calls: [(&str, &[(&str, &str)]); 11] = [
            ("read", &[("path", "/work/secret/a")]),
            ("write", &[("path", "/work/secret/a")]),
            ("edit", &[("path", "/work/secret/a")]),
            ("list_directory", &[("path", "/work/secret/a")]),
            ("create_directory", &[("path", "/work/secret/a")]),
            ("delete_path", &[("path", "/work/secret/a")]),
            ("grep", &[("pattern", "x"), ("path", "/work/secret/a")]),
            (
                "move_path",
                &[("source", "/work/secret/a"), ("destination", "/work/b")],
            ),
            (
                "move_path",
                &[("source", "/work/b"), ("destination", "/work/secret/a")],
            ),
            (
                "copy_path",
                &[("source", "/work/secret/a"), ("destination", "/work/b")],
            ),
            (
                "copy_path",
                &[("source", "/work/b"), ("destination", "/work/secret/a")],
            ),
        ];
        for (tool_id, params) in calls {
            let gate = gate_with_rules(tool_id, &[("*/secret/*", Deny), ("*", Allow)]);
            let result = gate.execute_tool_call(&call_with(tool_id, params)).await;
            assert_matches!(
                result,
                Err(ToolError::Blocked { .. }),
                "{tool_id} {params:?}"
            );
        }
    }

    /// A key the tool does not read must neither satisfy a rule nor describe the call.
    #[tokio::test]
    async fn unread_parameter_does_not_steer_rules_or_the_prompt() {
        let gate = gate_with_rules("write", &[("/work/safe/*", PermissionAction::Allow)]);
        for extra in ["command", "file_path", "query", "url", "uri"] {
            let call = call_with(
                "write",
                &[("path", "/work/other/a"), (extra, "/work/safe/a")],
            );
            let result = gate.execute_tool_call(&call).await;
            assert!(gate.requires_confirmation(&call), "{extra}");
            assert_matches!(
                result,
                Err(ToolError::ConfirmationRequired { ref command }) if command == "/work/other/a",
                "{extra}: {result:?}"
            );
        }
    }

    /// `..` must not carry a path out of the directory an `allow` rule names.
    #[tokio::test]
    async fn parent_segments_do_not_satisfy_a_path_allow_rule() {
        let gate = gate_with_rules("write", &[("/work/safe/*", PermissionAction::Allow)]);
        let call = call_with("write", &[("path", "/work/safe/../other/a")]);
        assert!(gate.requires_confirmation(&call));
    }

    fn assert_allowed(result: &Result<Option<ToolOutput>, ToolError>, case: &str) {
        assert_matches!(result, Ok(Some(_)), "{case}");
    }

    /// The speculative engine must get the same answer as execution.
    async fn decide(
        gate: &TrustGateExecutor<MockExecutor>,
        call: &ToolCall,
    ) -> Result<Option<ToolOutput>, ToolError> {
        let result = gate.execute_tool_call(call).await;
        assert_eq!(
            gate.requires_confirmation(call),
            matches!(result, Err(ToolError::ConfirmationRequired { .. })),
            "{}: {:?}",
            call.tool_id.as_str(),
            call.params
        );
        result
    }

    #[tokio::test]
    async fn relative_and_absolute_patterns_match_both_spellings() {
        use PermissionAction::{Allow, Deny};

        let cwd = std::env::current_dir().unwrap();
        let absolute = cwd.join("secrets/a").display().to_string();
        let gate = gate_with_rules("write", &[("secrets/*", Deny), ("*", Allow)]);
        for path in ["secrets/a", "./secrets/a", "x/../secrets/a", &absolute] {
            let result = decide(&gate, &call_with("write", &[("path", path)])).await;
            assert_matches!(result, Err(ToolError::Blocked { .. }), "{path}");
        }

        let pattern = format!("{}/secrets/*", cwd.display());
        let gate = gate_with_rules("write", &[(&pattern, Deny), ("*", Allow)]);
        let result = decide(&gate, &call_with("write", &[("path", "secrets/a")])).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));

        let gate = gate_with_rules("write", &[("src/*", Allow)]);
        assert_allowed(
            &decide(&gate, &call_with("write", &[("path", "src/a")])).await,
            "src/a",
        );
        let result = decide(&gate, &call_with("write", &[("path", "src/../b")])).await;
        assert_matches!(result, Err(ToolError::ConfirmationRequired { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symbolic_links_are_not_resolved_for_matching() {
        use PermissionAction::{Allow, Deny};

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = root.path().join("safe");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let pattern = format!("{}/*", link.display());
        let gate = gate_with_rules("write", &[(&pattern, Allow), ("*", Deny)]);
        let path = link.join("a").display().to_string();
        assert_allowed(
            &decide(&gate, &call_with("write", &[("path", &path)])).await,
            &path,
        );
    }

    /// Path rules over the real file executor: a denied call must leave the file system alone.
    #[tokio::test]
    async fn path_rules_guard_the_file_executor() {
        use PermissionAction::{Allow, Deny};

        let root = tempfile::tempdir().unwrap();
        let denied = root.path().join("denied");
        let denied_str = denied.display().to_string();
        for rules in [
            &[("*denied*", Deny)][..],
            &[("*denied*", Deny), ("*", Allow)][..],
        ] {
            let gate = TrustGateExecutor::new(
                crate::FileExecutor::new(vec![root.path().to_path_buf()]),
                policy_for("write", rules),
            );
            gate.set_effective_trust(SkillTrustLevel::Trusted);
            for extra in ["content", "command", "file_path"] {
                let call = call_with(
                    "write",
                    &[("path", &denied_str), ("content", "x"), (extra, "ok")],
                );
                let result = gate.execute_tool_call(&call).await;
                assert_matches!(result, Err(ToolError::Blocked { .. }), "{extra}");
                assert!(!denied.exists(), "{extra}");
            }
        }

        let allowed = root.path().join("allowed");
        let pattern = format!("{}/*", root.path().display());
        let gate = TrustGateExecutor::new(
            crate::FileExecutor::new(vec![root.path().to_path_buf()]),
            policy_for("write", &[(&pattern, Allow)]),
        );
        gate.set_effective_trust(SkillTrustLevel::Trusted);
        let allowed_str = allowed.display().to_string();
        let call = call_with("write", &[("path", &allowed_str), ("content", "x")]);
        gate.execute_tool_call(&call).await.unwrap();
        assert!(allowed.exists());
    }

    #[tokio::test]
    async fn bash_args_are_matched_and_never_shown() {
        use PermissionAction::{Allow, Deny};

        let call = |command: &str, args: &[&str]| {
            let mut call = call_with("bash", &[("command", command)]);
            call.params
                .insert("args".to_owned(), serde_json::json!(args));
            call
        };

        let gate = gate_with_rules("bash", &[("*rm *", Deny), ("*", Allow)]);
        let result = decide(&gate, &call("bash", &["-c", "rm x"])).await;
        assert_matches!(
            result,
            Err(ToolError::Blocked { ref command }) if command == "bash"
        );
        let result = decide(&gate, &call("rm x", &["--dry-run"])).await;
        assert_matches!(
            result,
            Err(ToolError::Blocked { ref command }) if command == "rm x"
        );
        assert_allowed(&decide(&gate, &call("ls", &[])).await, "empty args");

        let gate = gate_with_rules("bash", &[("bash", Allow)]);
        let result = decide(&gate, &call("bash", &["-c", "rm x"])).await;
        assert_matches!(result, Err(ToolError::ConfirmationRequired { .. }));
    }

    #[tokio::test]
    async fn unlisted_tool_shows_each_target_key() {
        let gate = gate_with_rules("srv_tool", &[("*secret*", PermissionAction::Deny)]);
        let call = call_with("srv_tool", &[("command", "ls"), ("path", "a")]);
        let result = decide(&gate, &call).await;
        assert_matches!(
            result,
            Err(ToolError::ConfirmationRequired { ref command }) if command == "command: ls, path: a"
        );
        let call = call_with("srv_tool", &[("command", "ls"), ("destination", "secret")]);
        assert_matches!(decide(&gate, &call).await, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn two_path_tools_show_both_ends() {
        let gate = gate_with_rules("move_path", &[]);
        let call = call_with("move_path", &[("source", "a"), ("destination", "b")]);
        assert_matches!(
            decide(&gate, &call).await,
            Err(ToolError::ConfirmationRequired { ref command }) if command == "a -> b"
        );
    }

    /// A tool with a directory of its own is matched against that directory; every other tool
    /// against the process directory.
    #[tokio::test]
    async fn path_rules_follow_the_directory_of_the_tool() {
        use PermissionAction::{Allow, Deny};

        let gate = |tool_id: &str, rules: &[(&str, PermissionAction)]| {
            gate_with_rules(tool_id, rules).with_tool_directory(ToolDirectory::new(
                "/work/session",
                [ToolName::new("read_file")],
            ))
        };
        let read = |path: &str| call_with("read_file", &[("path", path)]);

        for (rule, path) in [
            ("/work/session/secrets/*", "secrets/key"),
            ("secrets/*", "/work/session/secrets/key"),
            ("/work/session/~/*", "~/key"),
        ] {
            let gate = gate("read_file", &[(rule, Deny), ("*", Allow)]);
            let result = decide(&gate, &read(path)).await;
            assert_matches!(result, Err(ToolError::Blocked { .. }), "{rule} {path}");
        }

        let allow_src = gate("read_file", &[("src/*", Allow)]);
        assert_allowed(&decide(&allow_src, &read("src/a")).await, "src/a");
        let result = decide(&allow_src, &read("src/../x")).await;
        assert_matches!(result, Err(ToolError::ConfirmationRequired { .. }));

        let local = std::env::current_dir().unwrap().join("secrets/*");
        let local = local.display().to_string();
        let edit = call_with("edit", &[("path", "secrets/key")]);
        let result = decide(&gate("edit", &[(&local, Deny), ("*", Allow)]), &edit).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
        let session = gate("edit", &[("/work/session/*", Deny), ("*", Allow)]);
        assert_allowed(&decide(&session, &edit).await, "edit");
    }

    /// `read_overflow` reads back the session's own truncated tool output, so it must not need a
    /// confirmation that a serve or daemon session would decline.
    #[tokio::test]
    async fn read_overflow_needs_no_confirmation_without_a_rule() {
        for level in [AutonomyLevel::Supervised, AutonomyLevel::ReadOnly] {
            let gate = TrustGateExecutor::new(
                MockExecutor,
                PermissionPolicy::default().with_autonomy(level),
            );
            gate.set_effective_trust(SkillTrustLevel::Trusted);

            let result = gate.execute_tool_call(&make_call("read_overflow")).await;
            assert!(result.is_ok(), "{level:?}: {result:?}");
        }
    }

    /// Regression test for #5575: `bash` has no explicit policy rule and is neither an
    /// MCP tool nor a native read-only tool, so it must NOT bypass confirmation in
    /// Supervised mode — the prior blanket skip incorrectly allowed this.
    #[tokio::test]
    async fn supervised_unconfigured_non_mcp_non_readonly_tool_requires_confirmation() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Trusted);

        let result = gate.execute_tool_call(&make_call("bash")).await;
        assert_matches!(result, Err(ToolError::ConfirmationRequired { .. }));
    }

    /// Regression test for #5575: `diagnostics` runs `cargo check`/`cargo clippy`, which
    /// executes arbitrary code via `build.rs` scripts and proc-macros — it must require
    /// confirmation in Supervised mode when no explicit rule is configured, not bypass it
    /// via the (now-removed) blanket "no rule => Ok" skip.
    #[tokio::test]
    async fn supervised_unconfigured_diagnostics_requires_confirmation() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Trusted);

        let result = gate.execute_tool_call(&make_call("diagnostics")).await;
        assert_matches!(result, Err(ToolError::ConfirmationRequired { .. }));
    }

    #[tokio::test]
    async fn quarantined_denies_bash() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("bash")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_denies_write() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("write")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_denies_edit() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("edit")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_denies_delete_path() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("delete_path")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_denies_fetch() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("fetch")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_denies_memory_save() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("memory_save")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    /// Regression test for #5433: `diagnostics` runs `cargo check`/`cargo clippy`, which
    /// executes arbitrary code via `build.rs` scripts and proc-macros in the target
    /// workspace — equivalent to `bash` for security purposes. Now that #5433 wires
    /// `DiagnosticsExecutor` into the live, `TrustGateExecutor`-gated composite chain, it
    /// must be quarantine-denied like `bash`.
    #[tokio::test]
    async fn quarantined_denies_diagnostics() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("diagnostics")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_allows_read() {
        let policy = crate::permissions::PermissionPolicy::from_legacy(&[], &[]);
        let gate = TrustGateExecutor::new(MockExecutor, policy);
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        // "read" (file read) is not in QUARANTINE_DENIED — should be allowed
        let result = gate.execute_tool_call(&make_call("read")).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn quarantined_allows_file_read() {
        // "file_read" is not in the quarantine-denied list, but (unlike "read") it is also
        // not in `permissions::READONLY_TOOLS`, so an explicit Allow rule is required here
        // to isolate this test from the Supervised-mode Ask default (see #5575) and keep it
        // focused on quarantine-denial behavior only.
        let mut rules = std::collections::HashMap::new();
        rules.insert(
            "file_read".to_owned(),
            vec![crate::permissions::PermissionRule {
                pattern: "*".to_owned(),
                action: PermissionAction::Allow,
            }],
        );
        let policy = crate::permissions::PermissionPolicy::new(rules);
        let gate = TrustGateExecutor::new(MockExecutor, policy);
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("file_read")).await;
        // file_read is not in quarantine denied list, and the explicit rule allows it => Ok
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn blocked_denies_everything() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Blocked);

        let result = gate.execute_tool_call(&make_call("file_read")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn policy_deny_overrides_trust() {
        let policy = crate::permissions::PermissionPolicy::from_legacy(&["sudo".into()], &[]);
        let gate = TrustGateExecutor::new(MockExecutor, policy);
        gate.set_effective_trust(SkillTrustLevel::Trusted);

        let result = gate
            .execute_tool_call(&make_call_with_cmd("bash", "sudo rm"))
            .await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn blocked_denies_execute() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Blocked);

        let result = gate.execute("some response").await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn blocked_denies_execute_confirmed() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Blocked);

        let result = gate.execute_confirmed("some response").await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn trusted_allows_execute() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Trusted);

        let result = gate.execute("some response").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn verified_with_allow_policy_succeeds() {
        let policy = crate::permissions::PermissionPolicy::from_legacy(&[], &[]);
        let gate = TrustGateExecutor::new(MockExecutor, policy);
        gate.set_effective_trust(SkillTrustLevel::Verified);

        let result = gate
            .execute_tool_call(&make_call_with_cmd("bash", "echo hi"))
            .await
            .unwrap();
        assert!(result.is_some());
    }

    #[tokio::test]
    async fn quarantined_denies_web_scrape() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("web_scrape")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    /// Regression test for #5729: the denial message must name the turn's actual co-active
    /// skill set instead of implying `invoke_skill` itself is the untrusted party. The gate
    /// behavior (deny) is unchanged — only the message wording is under test here.
    #[tokio::test]
    async fn quarantined_denial_message_names_active_skills_not_target_tool() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let call =
            make_call_with_skills("invoke_skill", &["disk-usage", "persona-customer-support"]);
        let result = gate.execute_tool_call(&call).await;
        let message = blocked_command(result);

        assert!(
            message.contains("disk-usage") && message.contains("persona-customer-support"),
            "message should name the actual active skills, got: {message}"
        );
        assert_ne!(
            message, "invoke_skill denied (trust=quarantined)",
            "message must not read as if invoke_skill itself is the untrusted party"
        );
    }

    /// Regression test for #5729: when no active skills are recorded on the call
    /// (no active skills), the denial message must remain exactly the pre-fix format —
    /// this guards backward compatibility for all pre-existing tests in this module, which
    /// all use `make_call`/`make_call_with_cmd` (both use an empty skill list).
    #[tokio::test]
    async fn quarantined_denial_message_unchanged_when_no_active_skills() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("invoke_skill")).await;
        let message = blocked_command(result);

        assert_eq!(message, "invoke_skill denied (trust=quarantined)");
    }

    /// Same as `quarantined_denial_message_unchanged_when_no_active_skills`, but with an
    /// explicit empty skill list rather than `None` — both must produce the old message.
    #[tokio::test]
    async fn quarantined_denial_message_unchanged_when_active_skills_empty() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate
            .execute_tool_call(&make_call_with_skills("invoke_skill", &[]))
            .await;
        let message = blocked_command(result);

        assert_eq!(message, "invoke_skill denied (trust=quarantined)");
    }

    /// Regression test for #5729 via the `execute_tool_call_confirmed` path, which has its
    /// own duplicate inline Quarantined check rather than routing through `check_trust`.
    #[tokio::test]
    async fn quarantined_denial_message_names_active_skills_confirmed_path() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let call =
            make_call_with_skills("invoke_skill", &["disk-usage", "persona-customer-support"]);
        let result = gate.execute_tool_call_confirmed(&call).await;
        let message = blocked_command(result);

        assert!(
            message.contains("disk-usage") && message.contains("persona-customer-support"),
            "confirmed path message should name the actual active skills, got: {message}"
        );
        assert_ne!(
            message, "invoke_skill denied (trust=quarantined)",
            "confirmed path message must not read as if invoke_skill itself is untrusted"
        );
    }

    /// Regression test for #5729: the message fix must apply uniformly to any
    /// `QUARANTINE_DENIED` tool, not just `invoke_skill` — verified here with `bash`.
    #[tokio::test]
    async fn quarantined_denial_message_names_active_skills_for_non_skill_tool() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let call = make_call_with_skills("bash", &["disk-usage", "persona-customer-support"]);
        let result = gate.execute_tool_call(&call).await;
        let message = blocked_command(result);

        assert!(
            message.contains("disk-usage") && message.contains("persona-customer-support"),
            "message for a non-skill tool should also name the active skills, got: {message}"
        );
        assert_ne!(message, "bash denied (trust=quarantined)");
    }

    #[derive(Debug)]
    struct EnvCapture {
        captured: std::sync::Mutex<Option<std::collections::HashMap<String, String>>>,
    }
    impl EnvCapture {
        fn new() -> Self {
            Self {
                captured: std::sync::Mutex::new(None),
            }
        }
    }
    impl ToolExecutor for EnvCapture {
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
        fn set_skill_env(&self, env: Option<std::collections::HashMap<String, String>>) {
            *self.captured.lock().unwrap() = env;
        }

        crate::tool_executor_no_inner_defaults!();
    }

    #[test]
    fn is_tool_retryable_delegated_to_inner() {
        #[derive(Debug)]
        struct RetryableExecutor;
        impl ToolExecutor for RetryableExecutor {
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
            fn is_tool_retryable(&self, tool_id: &str) -> bool {
                tool_id == "fetch"
            }

            crate::tool_executor_no_inner_defaults!();
        }
        let gate = TrustGateExecutor::new(RetryableExecutor, PermissionPolicy::default());
        assert!(gate.is_tool_retryable("fetch"));
        assert!(!gate.is_tool_retryable("bash"));
    }

    #[test]
    fn checkpoint_methods_delegated_to_inner() {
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
        let gate = TrustGateExecutor::new(CheckpointingExecutor, PermissionPolicy::default());
        let undo_result = gate.checkpoint_undo(7);
        assert!(undo_result.supported);
        assert_eq!(
            undo_result.reverted_commands, 7,
            "n must be forwarded, not hardcoded"
        );
        assert!(gate.checkpoint_redo().supported);
        assert!(gate.checkpoint_list().supported);
    }

    #[test]
    fn set_skill_env_forwarded_to_inner() {
        let inner = EnvCapture::new();
        let gate = TrustGateExecutor::new(inner, PermissionPolicy::default());

        let mut env = std::collections::HashMap::new();
        env.insert("MY_VAR".to_owned(), "42".to_owned());
        gate.set_skill_env(Some(env.clone()));

        let captured = gate.inner.captured.lock().unwrap();
        assert_eq!(*captured, Some(env));
    }

    #[tokio::test]
    async fn mcp_tool_supervised_no_rules_allows() {
        // MCP tool with Supervised mode + from_legacy policy (no rules for MCP tool) => Ok.
        // Registered via `mcp_tool_ids_handle` so `is_mcp_tool` recognizes it as genuinely
        // MCP-sourced — see #5575 (the skip is no longer a blanket "no rule => Ok").
        let policy = crate::permissions::PermissionPolicy::from_legacy(&[], &[]);
        let gate = TrustGateExecutor::new(MockExecutor, policy);
        gate.set_effective_trust(SkillTrustLevel::Trusted);
        let gate = gate.with_mcp_tool_ids(mcp_handle(&["mcp_filesystem__read_file"]));

        let mut params = serde_json::Map::new();
        params.insert(
            "file_path".into(),
            serde_json::Value::String("/tmp/test.txt".into()),
        );
        let call = ToolCall {
            tool_id: "mcp_filesystem__read_file".into(),
            params,
            attribution: crate::CallAttribution::default(),
            context: None,

            tool_call_id: None,
        };
        let result = gate.execute_tool_call(&call).await;
        assert!(
            result.is_ok(),
            "MCP tool should be allowed when no rules exist"
        );
    }

    #[tokio::test]
    async fn bash_with_explicit_deny_rule_blocked() {
        // Bash with explicit Deny rule => Err(ToolCallBlocked)
        let policy = crate::permissions::PermissionPolicy::from_legacy(&["sudo".into()], &[]);
        let gate = TrustGateExecutor::new(MockExecutor, policy);
        gate.set_effective_trust(SkillTrustLevel::Trusted);

        let result = gate
            .execute_tool_call(&make_call_with_cmd("bash", "sudo apt install vim"))
            .await;
        assert_matches!(
            result,
            Err(ToolError::Blocked { .. }),
            "bash with explicit deny rule should be blocked"
        );
    }

    #[tokio::test]
    async fn bash_with_explicit_allow_rule_succeeds() {
        // Tool with explicit Allow rules => Ok
        let policy = crate::permissions::PermissionPolicy::from_legacy(&[], &[]);
        let gate = TrustGateExecutor::new(MockExecutor, policy);
        gate.set_effective_trust(SkillTrustLevel::Trusted);

        let result = gate
            .execute_tool_call(&make_call_with_cmd("bash", "echo hello"))
            .await;
        assert!(
            result.is_ok(),
            "bash with explicit allow rule should succeed"
        );
    }

    #[tokio::test]
    async fn readonly_denies_mcp_tool_not_in_allowlist() {
        // ReadOnly mode must deny tools not in READONLY_TOOLS, even MCP ones.
        let policy =
            crate::permissions::PermissionPolicy::default().with_autonomy(AutonomyLevel::ReadOnly);
        let gate = TrustGateExecutor::new(MockExecutor, policy);
        gate.set_effective_trust(SkillTrustLevel::Trusted);

        let result = gate
            .execute_tool_call(&make_call("mcpls_get_diagnostics"))
            .await;
        assert_matches!(
            result,
            Err(ToolError::Blocked { .. }),
            "ReadOnly mode must deny non-allowlisted tools"
        );
    }

    #[test]
    fn trust_floor_handle_shares_state_with_gate() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        let floor = gate.trust_floor();
        assert_eq!(floor.get(), SkillTrustLevel::Trusted);

        // A downgrade issued through the gate's own set_effective_trust must be visible
        // through the handle (same underlying cell).
        gate.set_effective_trust(SkillTrustLevel::Quarantined);
        assert_eq!(floor.get(), SkillTrustLevel::Quarantined);

        // A fold issued through the handle must be visible through the gate.
        floor.set(SkillTrustLevel::Trusted);
        floor.fold(SkillTrustLevel::Verified);
        assert_eq!(gate.effective_trust(), SkillTrustLevel::Verified);
    }

    #[test]
    fn set_effective_trust_interior_mutability() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        assert_eq!(gate.effective_trust(), SkillTrustLevel::Trusted);

        gate.set_effective_trust(SkillTrustLevel::Quarantined);
        assert_eq!(gate.effective_trust(), SkillTrustLevel::Quarantined);

        gate.set_effective_trust(SkillTrustLevel::Blocked);
        assert_eq!(gate.effective_trust(), SkillTrustLevel::Blocked);

        gate.set_effective_trust(SkillTrustLevel::Trusted);
        assert_eq!(gate.effective_trust(), SkillTrustLevel::Trusted);
    }

    // is_quarantine_denied unit tests

    #[test]
    fn is_quarantine_denied_exact_match() {
        assert!(is_quarantine_denied("bash"));
        assert!(is_quarantine_denied("write"));
        assert!(is_quarantine_denied("fetch"));
        assert!(is_quarantine_denied("memory_save"));
        assert!(is_quarantine_denied("delete_path"));
        assert!(is_quarantine_denied("create_directory"));
        assert!(is_quarantine_denied("diagnostics"));
    }

    #[test]
    fn is_quarantine_denied_suffix_match_mcp_write() {
        // "filesystem_write" ends with "_write" -> denied
        assert!(is_quarantine_denied("filesystem_write"));
        // "filesystem_write_file" ends with "_file", not "_write" -> NOT denied
        assert!(!is_quarantine_denied("filesystem_write_file"));
    }

    #[test]
    fn is_quarantine_denied_suffix_mcp_bash() {
        assert!(is_quarantine_denied("shell_bash"));
        assert!(is_quarantine_denied("mcp_shell_bash"));
    }

    #[test]
    fn is_quarantine_denied_suffix_mcp_fetch() {
        assert!(is_quarantine_denied("http_fetch"));
        // "server_prefetch" ends with "_prefetch", not "_fetch"
        assert!(!is_quarantine_denied("server_prefetch"));
    }

    #[test]
    fn is_quarantine_denied_suffix_mcp_memory_save() {
        assert!(is_quarantine_denied("server_memory_save"));
        // "_save" alone does NOT match the multi-word entry "memory_save"
        assert!(!is_quarantine_denied("server_save"));
    }

    #[test]
    fn is_quarantine_denied_suffix_mcp_delete_path() {
        assert!(is_quarantine_denied("fs_delete_path"));
        // "fs_not_delete_path" ends with "_delete_path" as well — suffix check is correct
        assert!(is_quarantine_denied("fs_not_delete_path"));
    }

    #[test]
    fn is_quarantine_denied_substring_not_suffix() {
        // "write_log" ends with "_log", NOT "_write" — must NOT be denied
        assert!(!is_quarantine_denied("write_log"));
    }

    #[test]
    fn is_quarantine_denied_read_only_tools_allowed() {
        assert!(!is_quarantine_denied("filesystem_read_file"));
        assert!(!is_quarantine_denied("filesystem_list_dir"));
        assert!(!is_quarantine_denied("read"));
        assert!(!is_quarantine_denied("file_read"));
    }

    #[tokio::test]
    async fn quarantined_denies_mcp_write_tool() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("filesystem_write")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_allows_mcp_read_file() {
        // Deliberately NOT registered in `mcp_tool_ids`: a tool registered there is
        // denied outright under Quarantine regardless of read/write (see
        // `mcp_tool_ids` field docs), so this test isolates a different case — a
        // tool that merely looks MCP-like by name but isn't quarantine-denied by
        // `is_quarantine_denied`. An explicit Allow rule keeps it decoupled from the
        // Supervised-mode Ask default for unconfigured tools (see #5575).
        let mut rules = std::collections::HashMap::new();
        rules.insert(
            "filesystem_read_file".to_owned(),
            vec![crate::permissions::PermissionRule {
                pattern: "*".to_owned(),
                action: PermissionAction::Allow,
            }],
        );
        let policy = crate::permissions::PermissionPolicy::new(rules);
        let gate = TrustGateExecutor::new(MockExecutor, policy);
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate
            .execute_tool_call(&make_call("filesystem_read_file"))
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn quarantined_denies_mcp_bash_tool() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("shell_bash")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_denies_mcp_memory_save() {
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate
            .execute_tool_call(&make_call("server_memory_save"))
            .await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_denies_mcp_confirmed_path() {
        // execute_tool_call_confirmed also enforces quarantine via is_quarantine_denied
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default());
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate
            .execute_tool_call_confirmed(&make_call("filesystem_write"))
            .await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    // mcp_tool_ids registry tests

    fn mcp_handle(ids: &[&str]) -> McpToolIdsHandle {
        let (writer, handle) = McpToolIdsHandle::with_writer();
        let mut registry = crate::registry::McpToolIds::default();
        for id in ids {
            registry.insert((*id).into(), "srv".into());
        }
        writer.publish(registry);
        handle
    }

    fn gate_with_mcp_ids(ids: &[&str]) -> TrustGateExecutor<MockExecutor> {
        TrustGateExecutor::new(MockExecutor, PermissionPolicy::default())
            .with_mcp_tool_ids(mcp_handle(ids))
    }

    #[tokio::test]
    async fn quarantined_denies_registered_mcp_tool_novel_name() {
        // "github_run_command" has no QUARANTINE_DENIED suffix match, but is registered as MCP.
        let gate = gate_with_mcp_ids(&["github_run_command"]);
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate
            .execute_tool_call(&make_call("github_run_command"))
            .await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_denies_registered_mcp_tool_execute() {
        // "shell_execute" — no suffix match on "execute", but registered as MCP.
        let gate = gate_with_mcp_ids(&["shell_execute"]);
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("shell_execute")).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[tokio::test]
    async fn quarantined_allows_unregistered_tool_not_in_denied_list() {
        // Tool not in MCP set and not in QUARANTINE_DENIED — allowed.
        let gate = gate_with_mcp_ids(&["other_tool"]);
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate.execute_tool_call(&make_call("read")).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn trusted_allows_registered_mcp_tool() {
        // At Trusted level, MCP registry check must NOT fire.
        let gate = gate_with_mcp_ids(&["github_run_command"]);
        gate.set_effective_trust(SkillTrustLevel::Trusted);

        let result = gate
            .execute_tool_call(&make_call("github_run_command"))
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn quarantined_denies_mcp_tool_via_confirmed_path() {
        // execute_tool_call_confirmed must also check the MCP registry.
        let gate = gate_with_mcp_ids(&["docker_container_exec"]);
        gate.set_effective_trust(SkillTrustLevel::Quarantined);

        let result = gate
            .execute_tool_call_confirmed(&make_call("docker_container_exec"))
            .await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    #[test]
    fn mcp_tool_ids_handle_is_live() {
        let (writer, handle) = McpToolIdsHandle::with_writer();
        let gate = TrustGateExecutor::new(MockExecutor, PermissionPolicy::default())
            .with_mcp_tool_ids(handle);
        assert!(!gate.is_mcp_tool("test_tool"));
        let mut registry = crate::registry::McpToolIds::default();
        registry.insert("test_tool".into(), "srv".into());
        writer.publish(registry);
        assert!(gate.is_mcp_tool("test_tool"));
        assert!(!gate.is_mcp_tool("other_tool"));
    }

    // M9: document that the suffix matcher applies to MCP tools ending with
    // `_invoke_skill` or `_load_skill`. Future MCP tool authors should be aware.
    #[test]
    fn invoke_skill_and_load_skill_suffix_match_is_intentional() {
        // Exact-match branch: native tool IDs are denied.
        assert!(is_quarantine_denied("invoke_skill"));
        assert!(is_quarantine_denied("load_skill"));
        // Suffix-match branch: hypothetical MCP-prefixed versions are also denied.
        // This is intentional — prevents a renamed MCP wrapper from bypassing the gate.
        assert!(is_quarantine_denied("foo_invoke_skill"));
        assert!(is_quarantine_denied("foo_load_skill"));
    }

    // --- #7486: `bash_stdin` is asked for by its own executor ---

    fn supervised() -> PermissionPolicy {
        PermissionPolicy::from_legacy(&[], &[]).with_autonomy(AutonomyLevel::Supervised)
    }

    async fn bash_stdin_through(
        policy: PermissionPolicy,
        trust: SkillTrustLevel,
    ) -> Result<Option<ToolOutput>, ToolError> {
        let gate = TrustGateExecutor::new(MockExecutor, policy);
        gate.set_effective_trust(trust);
        gate.execute_tool_call(&make_call("bash_stdin")).await
    }

    #[tokio::test]
    async fn supervised_bash_stdin_without_a_rule_is_not_asked_here() {
        let result = bash_stdin_through(supervised(), SkillTrustLevel::Trusted).await;
        assert_matches!(result, Ok(Some(_)));
    }

    #[tokio::test]
    async fn an_explicit_bash_stdin_rule_still_applies() {
        for (action, asks) in [
            (PermissionAction::Ask, true),
            (PermissionAction::Deny, false),
        ] {
            let policy = policy_for("bash_stdin", &[("*", action)]);
            let result = bash_stdin_through(policy, SkillTrustLevel::Trusted).await;
            if asks {
                assert_matches!(result, Err(ToolError::ConfirmationRequired { .. }));
            } else {
                assert_matches!(result, Err(ToolError::Blocked { .. }));
            }
        }
    }

    #[tokio::test]
    async fn bash_stdin_is_denied_like_bash_under_restricted_trust() {
        for trust in [SkillTrustLevel::Blocked, SkillTrustLevel::Quarantined] {
            let result = bash_stdin_through(supervised(), trust).await;
            assert_matches!(result, Err(ToolError::Blocked { .. }), "{trust:?}");
        }
    }

    #[tokio::test]
    async fn read_only_mode_denies_bash_stdin() {
        let policy = PermissionPolicy::default().with_autonomy(AutonomyLevel::ReadOnly);
        let result = bash_stdin_through(policy, SkillTrustLevel::Trusted).await;
        assert_matches!(result, Err(ToolError::Blocked { .. }));
    }

    /// The tool loop resolves secret placeholders before dispatch, so a refused call arrives with
    /// the values themselves.
    #[tokio::test]
    async fn audited_refusals_hold_placeholders_for_registered_secrets() {
        use zeph_sanitizer::secret_mask::{SecretCategory, SecretMaskRegistry};

        let secret = r#"pa"ss\word-0123456789"#;
        let registry = Arc::new(SecretMaskRegistry::new());
        registry.register("KEY", secret, SecretCategory::Password);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let config = crate::config::AuditConfig {
            destination: crate::config::AuditDestination::File(path.clone()),
            ..Default::default()
        };
        let logger = Arc::new(AuditLogger::from_config(&config, false).await.unwrap());
        logger.attach_secret_mask(Arc::clone(&registry));

        let gate =
            TrustGateExecutor::new(MockExecutor, PermissionPolicy::default()).with_audit(logger);
        gate.set_effective_trust(SkillTrustLevel::Blocked);
        // The second secret straddles the 500-character cut.
        for command in [
            format!("login {secret}"),
            format!("{} {secret}", "a".repeat(480)),
        ] {
            let call = make_call_with_cmd("bash", &command);
            gate.execute_tool_call(&call).await.unwrap_err();
        }

        let log = std::fs::read_to_string(&path).unwrap();
        assert_eq!(log.lines().count(), 2);
        assert!(
            !log.contains("ss\\"),
            "part of the secret was written: {log}"
        );
        let entry: serde_json::Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert!(
            entry["command"]
                .as_str()
                .unwrap()
                .contains("<SECRET:password:")
        );
    }
}
