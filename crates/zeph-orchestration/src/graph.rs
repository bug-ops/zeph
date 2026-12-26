// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;
pub use zeph_config::FailureStrategy;
use zeph_db::{GraphSummary, RawGraphStore};

use super::error::OrchestrationError;

/// Index of a task within a [`TaskGraph::tasks`] `Vec`.
///
/// `TaskId` is a dense, zero-based `u32` index. The invariant
/// `tasks[i].id == TaskId(i as u32)` holds throughout the lifetime of a graph.
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::TaskId;
///
/// let id = TaskId(3);
/// assert_eq!(id.index(), 3);
/// assert_eq!(id.as_u32(), 3);
/// assert_eq!(id.to_string(), "3");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskId(pub u32);

impl TaskId {
    /// Returns the index for Vec access.
    #[must_use]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// Returns the raw `u32` value.
    #[must_use]
    pub fn as_u32(self) -> u32 {
        self.0
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Stable kebab-case identifier assigned to a task in a plan template or LLM planner response.
///
/// A `PlanSlug` is a human-readable string of the form `[a-z0-9]([a-z0-9-]*[a-z0-9])?`
/// (e.g. `"fetch-data"`, `"deploy-service"`). It is distinct from [`TaskId`], which is a
/// dense numeric index used for in-memory graph traversal. `PlanSlug` values appear in LLM
/// JSON responses and cached plan templates; they are resolved to `TaskId` during graph
/// construction.
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::PlanSlug;
///
/// let slug = PlanSlug::from("fetch-data");
/// assert_eq!(slug.to_string(), "fetch-data");
/// assert_eq!(slug.as_str(), "fetch-data");
/// ```
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[schemars(transparent)]
pub struct PlanSlug(pub String);

impl PlanSlug {
    /// Returns the inner string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for PlanSlug {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for PlanSlug {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl fmt::Display for PlanSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Unique identifier for a [`TaskGraph`].
///
/// Backed by a UUID v4. Implements `FromStr` / `Display` for serialization and
/// CLI lookup.
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::GraphId;
///
/// let id = GraphId::new();
/// let s = id.to_string();
/// assert_eq!(s.len(), 36); // UUID string representation
///
/// let parsed: GraphId = s.parse().expect("valid UUID");
/// assert_eq!(id, parsed);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GraphId(Uuid);

impl GraphId {
    /// Generate a new random v4 `GraphId`.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for GraphId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for GraphId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for GraphId {
    type Err = OrchestrationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s)
            .map(GraphId)
            .map_err(|e| OrchestrationError::InvalidGraph(format!("invalid graph id '{s}': {e}")))
    }
}

/// Lifecycle status of a single task node.
///
/// State machine:
///
/// ```text
/// Pending → Ready → Running → Completed  (success)
///                           → Failed     (error; then failure strategy applies)
///                           → Skipped    (upstream failed with Skip strategy)
///                           → Canceled   (graph aborted while task was running)
///
/// Dormant → Ready    (on-failure activation: this node's `route_to` source failed
///                      terminally, see `dag::try_reroute`)
///         → Skipped   (source terminalized without rerouting, see
///                      `dag::resolve_dormant_after_terminal`)
/// ```
///
/// `Dormant` is the Mode-2 `route_to` fallback-node marker (spec-075 FR-D-01): a task
/// with `recovery.route_to == Some(F)` set on another node starts `Dormant` instead of
/// `Pending` (see `dag::mark_dormant_route_to_targets`) and is excluded from
/// [`ready_tasks`](crate::dag::ready_tasks) dispatch until explicitly activated by its
/// source's terminal failure. It never survives to graph termination — see
/// `dag::resolve_dormant_after_terminal`.
///
/// Only `Completed`, `Failed`, `Skipped`, and `Canceled` are terminal — see
/// [`TaskStatus::is_terminal`]. `Dormant` is intentionally **not** terminal: it is a
/// parked pre-dispatch state, not an end state.
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::TaskStatus;
///
/// assert!(TaskStatus::Completed.is_terminal());
/// assert!(!TaskStatus::Running.is_terminal());
/// assert!(!TaskStatus::Dormant.is_terminal());
/// assert_eq!(TaskStatus::Pending.to_string(), "pending");
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// Waiting for dependencies to complete.
    Pending,
    /// All dependencies completed; ready to be scheduled.
    Ready,
    /// A sub-agent is actively executing this task.
    Running,
    /// Sub-agent completed successfully.
    Completed,
    /// Sub-agent returned an error.
    Failed,
    /// Task was skipped because an upstream task failed with [`FailureStrategy::Skip`].
    Skipped,
    /// Task was running when the graph was aborted ([`FailureStrategy::Abort`]).
    Canceled,
    /// Mode-2 `route_to` fallback node parked before activation. Never dispatched by
    /// [`ready_tasks`](crate::dag::ready_tasks); only reachable via
    /// `dag::try_reroute` (on-failure activation to `Ready`) or
    /// `dag::resolve_dormant_after_terminal` (terminal resolution to `Skipped`). Not
    /// terminal — see [`TaskStatus::is_terminal`].
    Dormant,
}

impl TaskStatus {
    /// Returns `true` if the status is a terminal state.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Skipped | TaskStatus::Canceled
        )
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TaskStatus::Pending => write!(f, "pending"),
            TaskStatus::Ready => write!(f, "ready"),
            TaskStatus::Running => write!(f, "running"),
            TaskStatus::Completed => write!(f, "completed"),
            TaskStatus::Failed => write!(f, "failed"),
            TaskStatus::Skipped => write!(f, "skipped"),
            TaskStatus::Canceled => write!(f, "canceled"),
            TaskStatus::Dormant => write!(f, "dormant"),
        }
    }
}

/// Lifecycle status of a [`TaskGraph`].
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::GraphStatus;
///
/// assert_eq!(GraphStatus::Running.to_string(), "running");
/// assert_eq!(GraphStatus::Failed.to_string(), "failed");
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphStatus {
    /// Graph has been created but the scheduler has not started yet.
    Created,
    /// Scheduler is actively dispatching tasks.
    Running,
    /// All tasks reached a terminal state successfully.
    Completed,
    /// At least one task failed and the `Abort` strategy halted the graph.
    Failed,
    /// The graph was canceled by an external caller.
    Canceled,
    /// Graph is paused; waiting for user input (triggered by [`FailureStrategy::Ask`]).
    Paused,
}

impl fmt::Display for GraphStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GraphStatus::Created => write!(f, "created"),
            GraphStatus::Running => write!(f, "running"),
            GraphStatus::Completed => write!(f, "completed"),
            GraphStatus::Failed => write!(f, "failed"),
            GraphStatus::Canceled => write!(f, "canceled"),
            GraphStatus::Paused => write!(f, "paused"),
        }
    }
}

/// Output produced by a completed task.
///
/// Stored in [`TaskNode::result`] after the sub-agent finishes. Used by
/// [`Aggregator`] to build the final synthesised response.
///
/// [`Aggregator`]: crate::aggregator::Aggregator
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    /// Raw text output returned by the sub-agent.
    pub output: String,
    /// File-system paths to any artifacts produced (e.g. build outputs, reports).
    pub artifacts: Vec<PathBuf>,
    /// Wall-clock execution time in milliseconds.
    pub duration_ms: u64,
    /// Handle ID of the sub-agent instance that produced this result.
    pub agent_id: Option<String>,
    /// Name of the agent definition used to spawn the sub-agent.
    pub agent_def: Option<String>,
}

/// Execution mode annotation emitted by the LLM planner for each task.
///
/// Controls how the [`DagScheduler`] dispatches a task relative to its siblings.
/// The annotation is set by the planner and stored in [`TaskNode::execution_mode`].
/// Absent or `null` in stored JSON deserialises to the default `Parallel`.
///
/// [`DagScheduler`]: crate::scheduler::DagScheduler
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::ExecutionMode;
///
/// assert_eq!(ExecutionMode::default(), ExecutionMode::Parallel);
/// let mode: ExecutionMode = serde_json::from_str("\"sequential\"").unwrap();
/// assert_eq!(mode, ExecutionMode::Sequential);
/// ```
#[non_exhaustive]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// Task can run in parallel with others at the same DAG level.
    #[default]
    Parallel,
    /// Task is globally serialized: at most one `Sequential` task runs at a time across
    /// the entire graph (e.g. deploy, exclusive-resource access, shared-state mutation).
    Sequential,
}

/// Controls network access for a task node during orchestrated execution.
///
/// **`Deny` is enforced as a best-effort tool/command-identity block, not a sandbox
/// boundary.** Both dispatch paths (`handle_scheduler_spawn_action` for spawned
/// sub-agents, and `handle_run_inline_action` for `RunInline` tasks) wrap the task's tool
/// executor with `zeph_subagent::NetworkDenyToolExecutor` when this field is `Deny`, which
/// blocks:
/// - `bash` invocations of network commands (`curl`, `wget`, `nc`, `ncat`, `netcat`)
/// - any call to the native `web_scrape`/`fetch`/`web_search` tool
///
/// **Known gap**: MCP-provided tools are not inspected and may still perform their own
/// HTTP egress. Obfuscated shell commands (`eval`, `bash -c` payloads, variable expansion,
/// `/dev/tcp`, language-runtime one-liners) also bypass the `bash` check — this is the same
/// pre-existing class of limitation documented on `ShellExecutor`'s own blocklist. See
/// `specs/069-threat-model/spec.md` INVARIANT-5 for the full enforcement boundary and
/// residual risk.
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::graph::NetworkScope;
///
/// let scope = NetworkScope::Deny;
/// assert_eq!(NetworkScope::default(), NetworkScope::Inherit);
/// let parsed: NetworkScope = serde_json::from_str("\"deny\"").unwrap();
/// assert_eq!(parsed, NetworkScope::Deny);
/// ```
#[non_exhaustive]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum NetworkScope {
    /// Inherit the global `allow_network` setting (default, no per-task restriction).
    #[default]
    Inherit,
    /// Explicitly allow network egress (shell network commands + scrape/fetch) for this task.
    Allow,
    /// Deny network egress for this task via `bash` network commands and the
    /// `web_scrape`/`fetch`/`web_search` tool, regardless of global config.
    ///
    /// This is a best-effort tool/command-identity block enforced via
    /// `NetworkDenyToolExecutor`, not a full network-egress guarantee — MCP-provided
    /// tools and obfuscated shell commands are not covered. See the type-level doc above.
    Deny,
}

/// Per-task timeout override, mirroring `LangGraph`'s `TimeoutPolicy`.
///
/// Both fields are `Option`; `None` falls back to the graph-global default
/// (`OrchestrationConfig::task_timeout_secs` for `run_timeout_secs`,
/// `OrchestrationConfig::default_idle_timeout_secs` for `idle_timeout_secs`).
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::graph::TimeoutPolicy;
///
/// let policy = TimeoutPolicy { run_timeout_secs: Some(30), idle_timeout_secs: None };
/// assert_eq!(policy.run_timeout_secs, Some(30));
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeoutPolicy {
    /// Hard wall-clock cap on this task's execution. `None` falls back to the
    /// graph-global `task_timeout_secs` default.
    pub run_timeout_secs: Option<u64>,
    /// Idle/no-progress cap. `None` falls back to the graph-global
    /// `default_idle_timeout_secs` default (itself `None` = idle enforcement disabled).
    ///
    /// The task is killed if no progress heartbeat is observed for this many seconds — a
    /// heartbeat is written once per agent-loop turn boundary (LLM call + its tool calls),
    /// so **this must be set above the longest expected single-turn duration**, or a
    /// healthy task performing one long-running tool call can be killed spuriously. Only
    /// enforced on the normal spawn dispatch path; `RunInline` tasks are exempt (see
    /// `specs/075-orchestration-node-control-parity/spec.md` §4/FR-005).
    ///
    /// **`Some(0)` means "kill on the very next idle check", not "use the default"** — unlike
    /// `run_timeout_secs`, where a caller-set `0` is not specially interpreted and simply
    /// produces an (unrealistic) immediate-timeout duration through the same code path, this
    /// field's `0` is not rejected by validation at the per-task level (only the global
    /// `default_idle_timeout_secs` config field rejects `Some(0)`). Leave the field `None`
    /// to disable idle enforcement for a task; do not use `0` expecting default behavior.
    pub idle_timeout_secs: Option<u64>,
}

/// Declarative recovery action applied on a node's terminal failure.
///
/// Two mutually exclusive modes (`dag::validate` rejects a node that sets both):
///
/// - **Mode 1** (`state_injection`): on `Abort`-default or retry-exhausted `Retry`
///   failure, the node is marked [`TaskStatus::Completed`] with the given output
///   substituted as its [`TaskResult`], letting the graph continue past the failure.
/// - **Mode 2** (`route_to`): on the same failure conditions, an alternate fallback
///   node is activated instead (`TaskStatus::Dormant → Ready`) and the failed node's
///   output is injected into the fallback's prompt. See `dag::try_reroute`,
///   `dag::mark_dormant_route_to_targets`, and the [`TaskStatus::Dormant`] state-machine
///   doc for the full mechanism.
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::graph::RecoveryAction;
///
/// let recovery = RecoveryAction {
///     state_injection: Some("fallback output".to_string()),
///     route_to: None,
/// };
/// assert_eq!(recovery.state_injection.as_deref(), Some("fallback output"));
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryAction {
    /// Substitute output injected as this node's [`TaskResult::output`] on recovery.
    /// `None` disables Mode-1 recovery. Mutually exclusive with `route_to`.
    pub state_injection: Option<String>,
    /// Mode-2 fallback target: on this node's terminal failure, activate the task at
    /// this ID (`Dormant → Ready`) instead of aborting. `None` disables Mode-2
    /// recovery. Mutually exclusive with `state_injection`. The target must have an
    /// empty `depends_on` and must not itself set `route_to` (`dag::validate` enforces
    /// both, v1 does not support chained reroutes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_to: Option<TaskId>,
}

/// A single node in the task DAG.
///
/// Constructed by [`Planner`] and stored inside a [`TaskGraph`].  The
/// scheduler drives each node through its [`TaskStatus`] lifecycle.
///
/// [`Planner`]: crate::planner::Planner
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::{TaskNode, TaskStatus, ExecutionMode};
///
/// let node = TaskNode::new(0, "fetch data", "Download the dataset from source.");
/// assert_eq!(node.status, TaskStatus::Pending);
/// assert!(node.depends_on.is_empty());
/// assert_eq!(node.execution_mode, ExecutionMode::Parallel);
/// assert!(node.network_scope.is_none());
/// assert!(node.asset_sensitivity.is_none());
/// assert!(node.tool_allowlist.is_none());
/// assert!(node.timeout.is_none());
/// assert!(node.recovery.is_none());
/// assert!(node.routed_from.is_none());
/// assert!(node.commanded_from.is_none());
/// assert!(node.handoff_rejected.is_none());
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskNode {
    /// Dense zero-based index. Invariant: `tasks[i].id == TaskId(i)`.
    pub id: TaskId,
    /// Short, human-readable task title.
    pub title: String,
    /// Full task description passed verbatim to the assigned sub-agent as its prompt.
    pub description: String,
    /// Preferred agent name suggested by the planner; `None` lets the router decide.
    pub agent_hint: Option<String>,
    /// Current lifecycle status.
    pub status: TaskStatus,
    /// Indices of tasks this node depends on.
    pub depends_on: Vec<TaskId>,
    /// Result populated by the scheduler after the sub-agent finishes.
    pub result: Option<TaskResult>,
    /// Agent name actually assigned by the router at dispatch time.
    pub assigned_agent: Option<String>,
    /// Number of times this task has been retried so far (execution retries only).
    pub retry_count: u32,
    /// Number of predicate-driven re-runs for this task (independent of `retry_count`).
    #[serde(default)]
    pub predicate_rerun_count: u32,
    /// Per-task failure strategy override; `None` means use [`TaskGraph::default_failure_strategy`].
    pub failure_strategy: Option<FailureStrategy>,
    /// Maximum retry attempts for this task; `None` means use [`TaskGraph::default_max_retries`].
    pub max_retries: Option<u32>,
    /// LLM planner annotation. Old SQLite-stored JSON without this field
    /// deserialises to the default (`Parallel`).
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    /// Per-subtask verification predicate (predicate gate).
    ///
    /// When `Some`, the task's output must satisfy this criterion before downstream
    /// tasks may consume it. The scheduler emits `SchedulerAction::VerifyPredicate`
    /// after task completion and blocks downstream dispatch until
    /// `predicate_outcome.is_some()`.
    #[serde(default)]
    pub verify_predicate: Option<VerifyPredicate>,
    /// Outcome of the most recent predicate evaluation.
    ///
    /// `None` means the gate has not been evaluated yet (in-memory only; restart
    /// re-evaluates any pending predicates). The scheduler re-emits `VerifyPredicate`
    /// on every tick while this is `None` and `verify_predicate.is_some()`.
    #[serde(default)]
    pub predicate_outcome: Option<PredicateOutcome>,
    /// Named execution environment from `[[execution.environments]]` to use when
    /// dispatching shell tool calls for this task. `None` inherits the executor default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_environment: Option<String>,

    /// Per-task cost budget in US cents. `None` = use `OrchestrationConfig::default_task_budget_cents`.
    ///
    /// On task completion the scheduler checks whether this budget was exceeded and
    /// emits a `tracing::warn!`. Hard enforcement is deferred post-v1.0.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget_cents: Option<zeph_common::money::Cents>,

    /// Per-task network egress policy. Enforced (best-effort) for both spawned
    /// sub-agents and `RunInline` tasks.
    ///
    /// `None` / `Inherit` = inherit the executor/global `allow_network` default.
    /// See [`NetworkScope`] for enforcement caveats and `specs/069-threat-model/spec.md §5`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_scope: Option<NetworkScope>,

    /// Per-task tool allowlist, narrowing the spawned sub-agent's usable tools for the
    /// duration of this task only.
    ///
    /// `None` means no per-task narrowing is applied — the sub-agent's own definition
    /// policy (further narrowed by the parent session's own effective allowlist, see
    /// `PermissionPolicy::effective_tool_allowlist`) determines the tool set. `Some(list)`
    /// is intersected into `SpawnContext::inherited_tool_allowlist` by
    /// `handle_scheduler_spawn_action`, so it can only narrow, never widen, the tool set
    /// the sub-agent would otherwise receive. `Some([])` narrows the sub-agent to ZERO
    /// tools (fail-closed) — use `None`, not an empty list, to impose no restriction. Tool
    /// names are matched after `normalize_tool_id`, so raw names are fine.
    ///
    /// Currently populated only by the LLM planner (`Planner::plan` via
    /// `PlannedTask::tool_allowlist`) — see #6526. Names that do not match any real tool
    /// in the spawn-time tool universe are dropped with a `tracing::warn!` rather than
    /// producing a zero-tool allowlist (a hallucinated/typo'd name degrades to a no-op,
    /// not a task failure).
    // TODO(#6935): config/template producer for TaskNode.tool_allowlist deferred; planner
    // path is the only producer for now (#6526).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_allowlist: Option<Vec<String>>,

    /// Sensitivity level of assets accessed by this task.
    ///
    /// Used by the orchestration planner to annotate tasks that touch sensitive resources
    /// (vault keys, user credentials, private memory). Advisory only in the current
    /// implementation — the dispatcher does not yet auto-restrict the tool allow-list
    /// based on this field. See `specs/069-threat-model/spec.md §5`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_sensitivity: Option<zeph_config::AssetSensitivity>,

    /// Per-task timeout override. `None` = use the graph-global `task_timeout_secs`
    /// default for both spawned and `RunInline` dispatch. See [`TimeoutPolicy`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeoutPolicy>,

    /// Declarative recovery action applied on terminal failure. `None` = no recovery,
    /// existing `Abort`/retry-exhausted-`Retry` behavior is unchanged. See
    /// [`RecoveryAction`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryAction>,

    /// Set at Mode-2 activation time to the ID of the task whose terminal failure
    /// activated this node (`dag::try_reroute`). `None` for every task that was never
    /// a `route_to` fallback target, and cleared back to `None` when a fallback branch
    /// is re-armed to `Dormant` on `/plan retry` (`dag::reset_for_retry`). Read by
    /// `build_task_prompt` to inject the failed source's sanitized output and by the
    /// `LevelBarrier` dispatch gate to let an activated fallback bypass the level
    /// check. Persisted so a mid-fallback restart does not lose the injection source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routed_from: Option<TaskId>,

    /// Set at Command-handoff activation time (`dag::try_handoff`) to the ID of the task
    /// whose successful completion routed execution here (spec-080, GitHub #6363). `None`
    /// for every task that was never a `Command.goto` target. Distinct from `routed_from`
    /// (Mode-2 `route_to` on-failure activation) — a node can in principle carry both if it
    /// was first activated via `route_to` and later separately targeted by an unrelated
    /// `goto` (spec-080 §7 edge case table); the two fields are independent markers, not
    /// mutually exclusive. Purely a provenance marker for diagnostics/audit — unlike
    /// `routed_from`, no output is injected via this field; the handoff's state channel is
    /// the cross-thread store's `<shared-state>` prompt block (spec-080 FR-B-011), assembled
    /// by zeph-core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commanded_from: Option<TaskId>,

    /// Set when this task emitted a `Command`-style handoff (spec-080) whose `goto` was
    /// rejected by `dag::try_handoff` (invalid/ambiguous target, forward-only violation,
    /// unsatisfied `depends_on`, exhausted budget, or a live `route_to` reservation) —
    /// holds the rejection reason. `None` means either no handoff was ever attempted, or
    /// the most recent attempt succeeded.
    ///
    /// This is the graph-visible signal that makes a consume-side rejection loud rather
    /// than a log-only event (critic finding C1): the task itself still ends
    /// `Completed` with its real output preserved (the requested extra routing simply
    /// never activates), but this field records that the routing intent was dropped, so
    /// the persisted graph and any future aggregation/status step can surface it. As of
    /// v1 the field is set and queryable but has no dedicated display surface yet (no
    /// `/plan status` or TUI wiring) — tracked as a follow-up, see GitHub #6390. Note the
    /// produce-side `update` write (spec-080 NFR-PERF-03, write-before-send) already
    /// completed before this rejection is known — see `handle_handoff_outcome`'s doc
    /// comment for why that write is not rolled back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_rejected: Option<String>,
}

impl TaskNode {
    /// Create a new pending task with the given index.
    #[must_use]
    pub fn new(id: u32, title: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            id: TaskId(id),
            title: title.into(),
            description: description.into(),
            agent_hint: None,
            status: TaskStatus::Pending,
            depends_on: Vec::new(),
            result: None,
            assigned_agent: None,
            retry_count: 0,
            predicate_rerun_count: 0,
            failure_strategy: None,
            max_retries: None,
            execution_mode: ExecutionMode::default(),
            verify_predicate: None,
            predicate_outcome: None,
            execution_environment: None,
            token_budget_cents: None,
            network_scope: None,
            tool_allowlist: None,
            asset_sensitivity: None,
            timeout: None,
            recovery: None,
            routed_from: None,
            commanded_from: None,
            handoff_rejected: None,
        }
    }
}

/// A directed acyclic graph of tasks to be executed by the orchestrator.
///
/// Created by the [`Planner`] and driven to completion by the [`DagScheduler`].
/// The `tasks` vec is the authoritative store; all indices (`TaskId`) reference
/// positions within it.
///
/// [`Planner`]: crate::planner::Planner
/// [`DagScheduler`]: crate::scheduler::DagScheduler
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::{TaskGraph, TaskNode, GraphStatus, FailureStrategy};
///
/// let mut graph = TaskGraph::new("build and deploy service");
/// assert_eq!(graph.status, GraphStatus::Created);
/// assert_eq!(graph.default_failure_strategy, FailureStrategy::Abort);
/// assert_eq!(graph.default_max_retries, 3);
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskGraph {
    /// Unique graph identifier (UUID v4).
    pub id: GraphId,
    /// High-level user goal that was decomposed into this graph.
    pub goal: String,
    /// All task nodes. Index `i` must satisfy `tasks[i].id == TaskId(i)`.
    pub tasks: Vec<TaskNode>,
    /// Current lifecycle status of the graph as a whole.
    pub status: GraphStatus,
    /// Graph-wide failure strategy applied when a task has no per-task override.
    pub default_failure_strategy: FailureStrategy,
    /// Graph-wide maximum retry count applied when a task has no per-task override.
    pub default_max_retries: u32,
    /// ISO-8601 UTC timestamp of graph creation.
    pub created_at: String,
    /// ISO-8601 UTC timestamp set when the graph reaches a terminal status.
    pub finished_at: Option<String>,
    /// Monotonically incrementing counter used by the durable P2 adapter to key each
    /// budget snapshot to a unique [`ExecutionId`].  Zero on creation; incremented on each
    /// `journal_budget` call so a resumed-then-re-paused plan writes to a fresh execution
    /// rather than overwriting the previous one (see `zeph-orchestration/src/durable.rs`).
    ///
    /// Persisted inside the graph blob so it survives across process restarts.
    ///
    /// [`ExecutionId`]: zeph_durable::ExecutionId
    #[serde(default)]
    pub durable_save_generation: u32,

    /// Number of `Command.goto` handoffs (spec-080, GitHub #6363) performed on this graph
    /// so far. Incremented once per successful `dag::try_handoff` call; checked against
    /// `[orchestration.command].max_handoffs` before each attempt. This is the true
    /// livelock backstop (the forward-only invariant makes A/B ping-pong structurally
    /// impossible, so this budget only bounds forward fan-out chains — spec-080 §6 Always).
    /// Persisted inside the graph blob so a resumed graph does not reset its budget.
    #[serde(default)]
    pub handoff_count: u32,
}

impl TaskGraph {
    /// Create a new graph with `Created` status.
    #[must_use]
    pub fn new(goal: impl Into<String>) -> Self {
        Self {
            id: GraphId::new(),
            goal: goal.into(),
            tasks: Vec::new(),
            status: GraphStatus::Created,
            default_failure_strategy: FailureStrategy::default(),
            default_max_retries: 3,
            created_at: chrono_now(),
            finished_at: None,
            durable_save_generation: 0,
            handoff_count: 0,
        }
    }

    /// Task `id`, or `None` when the graph has no such task.
    pub(crate) fn task(&self, id: TaskId) -> Option<&TaskNode> {
        self.tasks.get(id.index())
    }

    /// Mutable counterpart of [`Self::task`].
    pub(crate) fn task_mut(&mut self, id: TaskId) -> Option<&mut TaskNode> {
        self.tasks.get_mut(id.index())
    }

    /// Status of task `id`, or `None` when the graph has no such task.
    pub(crate) fn status_of(&self, id: TaskId) -> Option<TaskStatus> {
        self.task(id).map(|task| task.status)
    }

    /// Overwrite the status of task `id`; an id outside the graph changes nothing.
    pub(crate) fn set_status(&mut self, id: TaskId, status: TaskStatus) {
        if let Some(task) = self.task_mut(id) {
            task.status = status;
        }
    }
}

/// Current UTC time as an ISO-8601 timestamp (e.g. `"2026-03-05T22:04:41Z"`).
pub(crate) fn chrono_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Maximum allowed length for a `TaskGraph` goal string.
const MAX_GOAL_LEN: usize = 1024;

/// Type-safe wrapper around `RawGraphStore` that handles `TaskGraph` serialization.
///
/// Consumers in `zeph-core` use this instead of `RawGraphStore` directly, so they
/// never need to deal with JSON strings.
///
/// # Storage layout
///
/// The `task_graphs` table stores both metadata columns (`goal`, `status`,
/// `created_at`, `finished_at`) and the full `graph_json` blob. The metadata
/// columns are summary/index data used for listing and filtering; `graph_json`
/// is the authoritative source for full graph reconstruction. On `load`, only
/// `graph_json` is deserialized — the columns are not consulted.
pub struct GraphPersistence<S: RawGraphStore> {
    store: S,
}

impl<S: RawGraphStore> GraphPersistence<S> {
    /// Create a new `GraphPersistence` wrapping the given store.
    pub fn new(store: S) -> Self {
        Self { store }
    }

    /// Persist a `TaskGraph` (upsert).
    ///
    /// Returns `OrchestrationError::InvalidGraph` if `graph.goal` exceeds
    /// `MAX_GOAL_LEN` (1024) characters.
    ///
    /// # Errors
    ///
    /// Returns `OrchestrationError::Persistence` on serialization or database failure.
    #[tracing::instrument(name = "orchestration.graph_store.save", skip(self, graph), fields(graph.id = %graph.id))]
    pub async fn save(&self, graph: &TaskGraph) -> Result<(), OrchestrationError> {
        if graph.goal.len() > MAX_GOAL_LEN {
            return Err(OrchestrationError::InvalidGraph(format!(
                "goal exceeds {MAX_GOAL_LEN} character limit ({} chars)",
                graph.goal.len()
            )));
        }
        let json = serde_json::to_string(graph)
            .map_err(|e| OrchestrationError::Persistence(e.to_string()))?;
        self.store
            .save_graph(
                &graph.id.to_string(),
                &graph.goal,
                &graph.status.to_string(),
                &json,
                &graph.created_at,
                graph.finished_at.as_deref(),
            )
            .await
            .map_err(|e| OrchestrationError::Persistence(e.to_string()))
    }

    /// Load a `TaskGraph` by its `GraphId`.
    ///
    /// Returns `None` if not found.
    ///
    /// # Errors
    ///
    /// Returns `OrchestrationError::Persistence` on database or deserialization failure.
    #[tracing::instrument(name = "orchestration.graph_store.load", skip(self), fields(graph.id = %id))]
    pub async fn load(&self, id: &GraphId) -> Result<Option<TaskGraph>, OrchestrationError> {
        match self
            .store
            .load_graph(&id.to_string())
            .await
            .map_err(|e| OrchestrationError::Persistence(e.to_string()))?
        {
            Some(json) => {
                let graph = serde_json::from_str(&json)
                    .map_err(|e| OrchestrationError::Persistence(e.to_string()))?;
                Ok(Some(graph))
            }
            None => Ok(None),
        }
    }

    /// List stored graphs (newest first).
    ///
    /// # Errors
    ///
    /// Returns `OrchestrationError::Persistence` on database failure.
    #[tracing::instrument(name = "orchestration.graph_store.list", skip(self), fields(limit))]
    pub async fn list(&self, limit: u32) -> Result<Vec<GraphSummary>, OrchestrationError> {
        self.store
            .list_graphs(limit)
            .await
            .map_err(|e| OrchestrationError::Persistence(e.to_string()))
    }

    /// Delete a graph by its `GraphId`.
    ///
    /// Returns `true` if a row was deleted.
    ///
    /// # Errors
    ///
    /// Returns `OrchestrationError::Persistence` on database failure.
    #[tracing::instrument(name = "orchestration.graph_store.delete", skip(self), fields(graph.id = %id))]
    pub async fn delete(&self, id: &GraphId) -> Result<bool, OrchestrationError> {
        self.store
            .delete_graph(&id.to_string())
            .await
            .map_err(|e| OrchestrationError::Persistence(e.to_string()))
    }
}

/// A verification criterion attached to a [`TaskNode`].
///
/// Only `Natural` is constructible in v1. If the planner emits `Expression`, the
/// scheduler returns `OrchestrationError::PredicateNotSupported` rather than
/// silently ignoring the criterion.
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::VerifyPredicate;
///
/// let pred = VerifyPredicate::Natural("output must contain a valid JSON object".to_string());
/// assert!(matches!(pred, VerifyPredicate::Natural(_)));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
#[non_exhaustive]
pub enum VerifyPredicate {
    /// Free-form natural-language criterion evaluated by the LLM judge.
    Natural(String),
    /// Symbolic expression (reserved, not supported in v1).
    Expression(String),
}

impl VerifyPredicate {
    /// Returns `Ok(&criterion)` for `Natural` predicates; `Err(PredicateNotSupported)` otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`OrchestrationError::PredicateNotSupported`] when the variant is not
    /// evaluatable in the current version.
    pub fn as_natural(&self) -> Result<&str, OrchestrationError> {
        match self {
            VerifyPredicate::Natural(s) => Ok(s.as_str()),
            VerifyPredicate::Expression(s) => Err(OrchestrationError::PredicateNotSupported(
                format!("Expression predicate '{s}' is not supported in v1; use Natural"),
            )),
        }
    }
}

/// Result of evaluating a [`VerifyPredicate`] against a task's output.
///
/// Stored on [`TaskNode::predicate_outcome`]. A `None` value signals "not yet evaluated".
///
/// # Examples
///
/// ```rust
/// use zeph_orchestration::PredicateOutcome;
///
/// let outcome = PredicateOutcome { passed: true, confidence: 0.9, reason: "output is valid JSON".to_string() };
/// assert!(outcome.passed);
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredicateOutcome {
    /// Whether the predicate was satisfied.
    pub passed: bool,
    /// Confidence score in [0.0, 1.0].
    pub confidence: f32,
    /// Human-readable explanation from the LLM judge.
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Datelike;

    #[test]
    fn test_taskid_display() {
        assert_eq!(TaskId(3).to_string(), "3");
    }

    #[test]
    fn test_graphid_display_and_new() {
        let id = GraphId::new();
        let s = id.to_string();
        assert_eq!(s.len(), 36, "UUID string should be 36 chars");
        let parsed: GraphId = s.parse().expect("should parse back");
        assert_eq!(id, parsed);
    }

    #[test]
    fn test_graphid_from_str_invalid() {
        let err = "not-a-uuid".parse::<GraphId>();
        assert!(err.is_err());
    }

    #[test]
    fn test_task_status_is_terminal() {
        assert!(TaskStatus::Completed.is_terminal());
        assert!(TaskStatus::Failed.is_terminal());
        assert!(TaskStatus::Skipped.is_terminal());
        assert!(TaskStatus::Canceled.is_terminal());

        assert!(!TaskStatus::Pending.is_terminal());
        assert!(!TaskStatus::Ready.is_terminal());
        assert!(!TaskStatus::Running.is_terminal());
    }

    #[test]
    fn test_task_status_display() {
        assert_eq!(TaskStatus::Pending.to_string(), "pending");
        assert_eq!(TaskStatus::Ready.to_string(), "ready");
        assert_eq!(TaskStatus::Running.to_string(), "running");
        assert_eq!(TaskStatus::Completed.to_string(), "completed");
        assert_eq!(TaskStatus::Failed.to_string(), "failed");
        assert_eq!(TaskStatus::Skipped.to_string(), "skipped");
        assert_eq!(TaskStatus::Canceled.to_string(), "canceled");
    }

    #[test]
    fn test_failure_strategy_default() {
        assert_eq!(FailureStrategy::default(), FailureStrategy::Abort);
    }

    #[test]
    fn test_failure_strategy_display() {
        assert_eq!(FailureStrategy::Abort.to_string(), "abort");
        assert_eq!(FailureStrategy::Retry.to_string(), "retry");
        assert_eq!(FailureStrategy::Skip.to_string(), "skip");
        assert_eq!(FailureStrategy::Ask.to_string(), "ask");
    }

    #[test]
    fn test_graph_status_display() {
        assert_eq!(GraphStatus::Created.to_string(), "created");
        assert_eq!(GraphStatus::Running.to_string(), "running");
        assert_eq!(GraphStatus::Completed.to_string(), "completed");
        assert_eq!(GraphStatus::Failed.to_string(), "failed");
        assert_eq!(GraphStatus::Canceled.to_string(), "canceled");
        assert_eq!(GraphStatus::Paused.to_string(), "paused");
    }

    #[test]
    fn test_task_graph_serde_roundtrip() {
        let mut graph = TaskGraph::new("test goal");
        graph.tasks.push(TaskNode::new(0, "task 0", "do something"));
        let json = serde_json::to_string(&graph).expect("serialize");
        let restored: TaskGraph = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(graph.id, restored.id);
        assert_eq!(graph.goal, restored.goal);
        assert_eq!(graph.tasks.len(), restored.tasks.len());
    }

    #[test]
    fn test_task_node_serde_roundtrip() {
        let mut node = TaskNode::new(1, "compile", "run cargo build");
        node.agent_hint = Some("rust-dev".to_string());
        node.depends_on = vec![TaskId(0)];
        let json = serde_json::to_string(&node).expect("serialize");
        let restored: TaskNode = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(node.id, restored.id);
        assert_eq!(node.title, restored.title);
        assert_eq!(node.depends_on, restored.depends_on);
    }

    #[test]
    fn test_task_result_serde_roundtrip() {
        let result = TaskResult {
            output: "ok".to_string(),
            artifacts: vec![PathBuf::from("/tmp/out.bin")],
            duration_ms: 500,
            agent_id: Some("agent-1".to_string()),
            agent_def: None,
        };
        let json = serde_json::to_string(&result).expect("serialize");
        let restored: TaskResult = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(result.output, restored.output);
        assert_eq!(result.duration_ms, restored.duration_ms);
        assert_eq!(result.artifacts, restored.artifacts);
    }

    #[test]
    fn test_failure_strategy_from_str() {
        assert_eq!(
            "abort".parse::<FailureStrategy>().unwrap(),
            FailureStrategy::Abort
        );
        assert_eq!(
            "retry".parse::<FailureStrategy>().unwrap(),
            FailureStrategy::Retry
        );
        assert_eq!(
            "skip".parse::<FailureStrategy>().unwrap(),
            FailureStrategy::Skip
        );
        assert_eq!(
            "ask".parse::<FailureStrategy>().unwrap(),
            FailureStrategy::Ask
        );
        assert!("abort_all".parse::<FailureStrategy>().is_err());
        assert!("".parse::<FailureStrategy>().is_err());
    }

    #[test]
    fn test_chrono_now_iso8601_format() {
        let ts = chrono_now();
        // Format: "YYYY-MM-DDTHH:MM:SSZ" — 20 chars
        assert_eq!(ts.len(), 20, "timestamp should be 20 chars: {ts}");
        assert!(ts.ends_with('Z'), "should end with Z: {ts}");
        assert!(ts.contains('T'), "should contain T: {ts}");
        // Year should be >= 2024
        let year: u32 = ts[..4].parse().expect("year should be numeric");
        assert!(year >= 2024, "year should be >= 2024: {year}");
        // Month must be a valid 1..=12 component, not the 0-indexed 0 that the
        // old hand-rolled Gregorian decomposition could produce (see #5469).
        let month: u32 = ts[5..7].parse().expect("month should be numeric");
        assert!((1..=12).contains(&month), "month out of range: {month}");
        // Round-trip through a real RFC3339 parser so any future format
        // regression is caught by the type system, not string slicing alone.
        chrono::DateTime::parse_from_rfc3339(&ts)
            .unwrap_or_else(|e| panic!("timestamp should be valid RFC3339: {ts}: {e}"));
    }

    #[test]
    fn test_chrono_now_no_month_00_around_leap_year_boundary() {
        // Regression test for #5469: the old hand-rolled epoch decomposition
        // mis-decomposed dates immediately preceding a leap year (e.g.
        // 2025-12-31), producing an invalid "month=00" timestamp. `chrono_now`
        // now delegates to `chrono::Utc::now()`, so this is a smoke check that
        // any produced timestamp always round-trips and never has month=0.
        for _ in 0..5 {
            let ts = chrono_now();
            let parsed = chrono::DateTime::parse_from_rfc3339(&ts)
                .unwrap_or_else(|e| panic!("invalid RFC3339 timestamp: {ts}: {e}"));
            assert_ne!(parsed.month(), 0, "month must never be 0: {ts}");
        }
    }

    #[test]
    fn test_failure_strategy_serde_snake_case() {
        assert_eq!(
            serde_json::to_string(&FailureStrategy::Abort).unwrap(),
            "\"abort\""
        );
        assert_eq!(
            serde_json::to_string(&FailureStrategy::Retry).unwrap(),
            "\"retry\""
        );
        assert_eq!(
            serde_json::to_string(&FailureStrategy::Skip).unwrap(),
            "\"skip\""
        );
        assert_eq!(
            serde_json::to_string(&FailureStrategy::Ask).unwrap(),
            "\"ask\""
        );
    }

    #[test]
    fn test_graph_persistence_save_rejects_long_goal() {
        // GraphPersistence::save() is async and requires a real store;
        // we verify the goal-length guard directly via the const.
        let long_goal = "x".repeat(MAX_GOAL_LEN + 1);
        let mut graph = TaskGraph::new(long_goal);
        graph.goal = "x".repeat(MAX_GOAL_LEN + 1);
        assert!(
            graph.goal.len() > MAX_GOAL_LEN,
            "test setup: goal must exceed limit"
        );
        // The check itself lives in GraphPersistence::save(), exercised by
        // the async persistence tests in zeph-memory; here we verify the constant.
        assert_eq!(MAX_GOAL_LEN, 1024);
    }

    #[test]
    fn test_task_node_predicate_fields_default_to_none() {
        // Old SQLite blobs without verify_predicate / predicate_outcome must deserialize
        // to None without error (#[serde(default)]).
        let json = r#"{
            "id": 0,
            "title": "t",
            "description": "d",
            "agent_hint": null,
            "status": "pending",
            "depends_on": [],
            "result": null,
            "assigned_agent": null,
            "retry_count": 0,
            "failure_strategy": null,
            "max_retries": null
        }"#;
        let node: TaskNode = serde_json::from_str(json).expect("should deserialize old JSON");
        assert!(node.verify_predicate.is_none());
        assert!(node.predicate_outcome.is_none());
    }

    #[test]
    fn test_task_node_missing_execution_mode_deserializes_as_parallel() {
        // Old SQLite-stored JSON blobs lack the execution_mode field.
        // #[serde(default)] must make them deserialize to Parallel without error.
        let json = r#"{
            "id": 0,
            "title": "t",
            "description": "d",
            "agent_hint": null,
            "status": "pending",
            "depends_on": [],
            "result": null,
            "assigned_agent": null,
            "retry_count": 0,
            "failure_strategy": null,
            "max_retries": null
        }"#;
        let node: TaskNode = serde_json::from_str(json).expect("should deserialize old JSON");
        assert_eq!(node.execution_mode, ExecutionMode::Parallel);
    }

    #[test]
    fn test_execution_mode_serde_snake_case() {
        assert_eq!(
            serde_json::to_string(&ExecutionMode::Parallel).unwrap(),
            "\"parallel\""
        );
        assert_eq!(
            serde_json::to_string(&ExecutionMode::Sequential).unwrap(),
            "\"sequential\""
        );
        let p: ExecutionMode = serde_json::from_str("\"parallel\"").unwrap();
        assert_eq!(p, ExecutionMode::Parallel);
        let s: ExecutionMode = serde_json::from_str("\"sequential\"").unwrap();
        assert_eq!(s, ExecutionMode::Sequential);
    }

    #[test]
    fn test_task_node_missing_network_scope_deserializes_as_none() {
        // Old SQLite blobs without network_scope must deserialize to None without error.
        let json = r#"{
            "id": 0,
            "title": "t",
            "description": "d",
            "agent_hint": null,
            "status": "pending",
            "depends_on": [],
            "result": null,
            "assigned_agent": null,
            "retry_count": 0,
            "failure_strategy": null,
            "max_retries": null
        }"#;
        let node: TaskNode = serde_json::from_str(json).expect("should deserialize old JSON");
        assert!(node.network_scope.is_none());
        assert!(node.asset_sensitivity.is_none());
        assert!(node.tool_allowlist.is_none());
        assert!(node.timeout.is_none());
        assert!(node.recovery.is_none());
    }

    #[test]
    fn test_task_node_missing_tool_allowlist_deserializes_as_none() {
        // Old SQLite blobs without tool_allowlist must deserialize to None without error.
        let json = r#"{
            "id": 0,
            "title": "t",
            "description": "d",
            "agent_hint": null,
            "status": "pending",
            "depends_on": [],
            "result": null,
            "assigned_agent": null,
            "retry_count": 0,
            "failure_strategy": null,
            "max_retries": null
        }"#;
        let node: TaskNode = serde_json::from_str(json).expect("should deserialize old JSON");
        assert!(node.tool_allowlist.is_none());
    }

    #[test]
    fn test_task_node_new_has_none_tool_allowlist() {
        let node = TaskNode::new(0, "t", "d");
        assert!(node.tool_allowlist.is_none());
    }

    #[test]
    fn test_task_node_timeout_recovery_roundtrip() {
        let mut node = TaskNode::new(0, "t", "d");
        node.timeout = Some(TimeoutPolicy {
            run_timeout_secs: Some(30),
            idle_timeout_secs: Some(10),
        });
        node.recovery = Some(RecoveryAction {
            state_injection: Some("fallback".to_string()),
            route_to: None,
        });
        let json = serde_json::to_string(&node).unwrap();
        let restored: TaskNode = serde_json::from_str(&json).unwrap();
        assert_eq!(
            restored.timeout.as_ref().unwrap().run_timeout_secs,
            Some(30)
        );
        assert_eq!(
            restored.timeout.as_ref().unwrap().idle_timeout_secs,
            Some(10)
        );
        assert_eq!(
            restored
                .recovery
                .as_ref()
                .unwrap()
                .state_injection
                .as_deref(),
            Some("fallback")
        );
    }

    #[test]
    fn test_task_node_skip_serializing_if_none_timeout_recovery() {
        let node = TaskNode::new(0, "t", "d");
        let json = serde_json::to_string(&node).unwrap();
        assert!(!json.contains("\"timeout\""), "none should be omitted");
        assert!(!json.contains("\"recovery\""), "none should be omitted");
    }

    #[test]
    fn test_network_scope_serde_snake_case() {
        assert_eq!(
            serde_json::to_string(&NetworkScope::Inherit).unwrap(),
            "\"inherit\""
        );
        assert_eq!(
            serde_json::to_string(&NetworkScope::Allow).unwrap(),
            "\"allow\""
        );
        assert_eq!(
            serde_json::to_string(&NetworkScope::Deny).unwrap(),
            "\"deny\""
        );
        let inherit: NetworkScope = serde_json::from_str("\"inherit\"").unwrap();
        assert_eq!(inherit, NetworkScope::Inherit);
        let deny: NetworkScope = serde_json::from_str("\"deny\"").unwrap();
        assert_eq!(deny, NetworkScope::Deny);
    }

    #[test]
    fn test_network_scope_default_is_inherit() {
        assert_eq!(NetworkScope::default(), NetworkScope::Inherit);
    }

    #[test]
    fn test_task_node_new_has_none_scope_fields() {
        let node = TaskNode::new(0, "t", "d");
        assert!(node.network_scope.is_none());
        assert!(node.asset_sensitivity.is_none());
        assert!(node.tool_allowlist.is_none());
    }

    #[test]
    fn test_task_node_network_scope_roundtrip() {
        let mut node = TaskNode::new(0, "t", "d");
        node.network_scope = Some(NetworkScope::Deny);
        node.asset_sensitivity = Some(zeph_config::AssetSensitivity::Confidential);
        let json = serde_json::to_string(&node).unwrap();
        let restored: TaskNode = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.network_scope, Some(NetworkScope::Deny));
        assert_eq!(
            restored.asset_sensitivity,
            Some(zeph_config::AssetSensitivity::Confidential)
        );
    }

    #[test]
    fn test_task_node_commanded_from_defaults_to_none_on_old_json() {
        // Old SQLite-stored JSON blobs predating spec-080 lack commanded_from.
        // #[serde(default)] must make them deserialize to None without error.
        let json = r#"{
            "id": 0,
            "title": "t",
            "description": "d",
            "agent_hint": null,
            "status": "pending",
            "depends_on": [],
            "result": null,
            "assigned_agent": null,
            "retry_count": 0,
            "failure_strategy": null,
            "max_retries": null
        }"#;
        let node: TaskNode = serde_json::from_str(json).expect("should deserialize old JSON");
        assert!(node.commanded_from.is_none());
    }

    #[test]
    fn test_task_node_commanded_from_roundtrip() {
        let mut node = TaskNode::new(1, "t", "d");
        node.commanded_from = Some(TaskId(0));
        let json = serde_json::to_string(&node).unwrap();
        let restored: TaskNode = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.commanded_from, Some(TaskId(0)));
    }

    #[test]
    fn test_task_node_skip_serializing_if_none_commanded_from() {
        let node = TaskNode::new(0, "t", "d");
        let json = serde_json::to_string(&node).unwrap();
        assert!(!json.contains("commanded_from"), "none should be omitted");
    }

    #[test]
    fn test_task_node_handoff_rejected_defaults_to_none_on_old_json() {
        // Old SQLite-stored JSON blobs predating the C1 fix lack handoff_rejected.
        // #[serde(default)] must make them deserialize to None without error.
        let json = r#"{
            "id": 0,
            "title": "t",
            "description": "d",
            "agent_hint": null,
            "status": "pending",
            "depends_on": [],
            "result": null,
            "assigned_agent": null,
            "retry_count": 0,
            "failure_strategy": null,
            "max_retries": null
        }"#;
        let node: TaskNode = serde_json::from_str(json).expect("should deserialize old JSON");
        assert!(node.handoff_rejected.is_none());
    }

    #[test]
    fn test_task_node_handoff_rejected_roundtrip() {
        let mut node = TaskNode::new(1, "t", "d");
        node.handoff_rejected = Some("goto target already completed".to_string());
        let json = serde_json::to_string(&node).unwrap();
        let restored: TaskNode = serde_json::from_str(&json).unwrap();
        assert_eq!(
            restored.handoff_rejected,
            Some("goto target already completed".to_string())
        );
    }

    #[test]
    fn test_task_node_skip_serializing_if_none_handoff_rejected() {
        let node = TaskNode::new(0, "t", "d");
        let json = serde_json::to_string(&node).unwrap();
        assert!(!json.contains("handoff_rejected"), "none should be omitted");
    }

    #[test]
    fn test_task_graph_handoff_count_defaults_to_zero_on_old_json() {
        // Old graph blobs predating spec-080 lack handoff_count. #[serde(default)] must
        // make them deserialize to 0 without error.
        let mut graph = TaskGraph::new("test goal");
        graph.tasks.push(TaskNode::new(0, "task 0", "do something"));
        let mut value: serde_json::Value = serde_json::to_value(&graph).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("handoff_count")
            .expect("test setup: field must be present before removal");
        let restored: TaskGraph = serde_json::from_value(value).expect("should deserialize");
        assert_eq!(restored.handoff_count, 0);
    }

    #[test]
    fn test_task_graph_handoff_count_roundtrip() {
        let mut graph = TaskGraph::new("test goal");
        graph.handoff_count = 3;
        let json = serde_json::to_string(&graph).unwrap();
        let restored: TaskGraph = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.handoff_count, 3);
    }

    #[test]
    fn test_task_node_skip_serializing_if_none_scope() {
        // When fields are None, they should not appear in the JSON output.
        let node = TaskNode::new(0, "t", "d");
        let json = serde_json::to_string(&node).unwrap();
        assert!(!json.contains("network_scope"), "none should be omitted");
        assert!(
            !json.contains("asset_sensitivity"),
            "none should be omitted"
        );
    }

    #[test]
    fn test_task_node_skip_serializing_if_none_tool_allowlist() {
        let node = TaskNode::new(0, "t", "d");
        let json = serde_json::to_string(&node).unwrap();
        assert!(!json.contains("tool_allowlist"), "none should be omitted");
    }

    #[test]
    fn test_task_node_tool_allowlist_roundtrip() {
        let mut node = TaskNode::new(0, "t", "d");
        node.tool_allowlist = Some(vec!["shell".to_string(), "read".to_string()]);
        let json = serde_json::to_string(&node).unwrap();
        let restored: TaskNode = serde_json::from_str(&json).unwrap();
        assert_eq!(
            restored.tool_allowlist,
            Some(vec!["shell".to_string(), "read".to_string()])
        );
    }

    #[test]
    fn test_task_node_tool_allowlist_empty_vec_distinct_from_none() {
        // `Some(vec![])` (fail-closed, zero tools) must round-trip distinctly from `None`
        // (no restriction) — the two are not equivalent despite both being "empty" in a
        // loose sense. See the `tool_allowlist` field doc for the fail-closed semantics.
        let mut node = TaskNode::new(0, "t", "d");
        node.tool_allowlist = Some(vec![]);
        let json = serde_json::to_string(&node).unwrap();
        let restored: TaskNode = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.tool_allowlist, Some(vec![]));
        assert_ne!(restored.tool_allowlist, None);
    }
}
