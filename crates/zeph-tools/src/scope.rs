// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `ScopedToolExecutor`: config-driven capability scoping wrapper.
//!
//! Wraps any `ToolExecutor` and filters both `tool_definitions()` (LLM tool list) and
//! `execute_tool_call()` (dispatch path) to an operator-configured allow-list of
//! fully-qualified tool ids.
//!
//! # Wiring order
//!
//! ```text
//! ScopedToolExecutor          ← outermost (this crate)
//!   → PolicyGateExecutor
//!       → TrustGateExecutor
//!           → CompositeExecutor
//!               → ToolFilter, AuditedExecutor, ...
//! ```
//!
//! `ScopedToolExecutor` is placed outside `PolicyGateExecutor` so an out-of-scope call
//! short-circuits before policy evaluation.
//!
//! # Tool-id namespacing
//!
//! All tool ids carry a namespace prefix at scope resolution:
//!
//! | Source | Prefix |
//! |---|---|
//! | Built-in executors | `builtin:` |
//! | Skill-defined tools | `skill:<name>/` |
//! | MCP tools | `mcp:<server_id>/` |
//! | ACP / A2A proxied tools | `acp:<peer>/` / `a2a:<peer>/` |
//!
//! Executors register unqualified ids (`"bash"`, `"read"`, the sanitized MCP dispatch id).
//! The namespace comes from the serving server of the tool, never from the shape of the id:
//! an MCP tool becomes `mcp:<server_id>/<tool>`, any other tool `builtin:<id>`. `<tool>` is the
//! tool name as its dispatch id spells it (see [`sanitize_tool_id`]). `/` in a server id is
//! written `%2F` (and `%` as `%25`), so the server segment never spans the separator.
//! [`build_scoped_executor`] derives the registry from the executor's own definitions.
//!
//! # Pattern strictness
//!
//! - `builtin:` / `skill:` globs: strict — zero-match is `ScopeError::DeadPattern`.
//! - `mcp:` / `acp:` / `a2a:` globs: provisional — zero-match is
//!   [`ScopeWarning`]. MCP tools registered after the build are matched against the scope's
//!   patterns when they are listed or called; the first time one is listed the operator is told
//!   that the active scope widened.
//! - A glob matching the **entire** registry without an explicit `general` opt-in is
//!   `ScopeError::AccidentallyFull`, unless its literal text before the first wildcard names a
//!   namespace (`builtin:*`, `mcp:*`): such a glob cannot reach another namespace.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arc_swap::ArcSwap;
use globset::{Glob, GlobSet, GlobSetBuilder};
use tracing::warn;
use zeph_llm::status::StatusSender;

use crate::audit::{AuditEntry, AuditLogger, AuditResult, chrono_now};
use crate::executor::{ToolCall, ToolError, ToolExecutor, ToolOutput};
use crate::registry::{ToolDef, sanitize_tool_id};
use zeph_common::types::McpServerId;
use zeph_config::{CapabilityScopesConfig, PatternStrictness};

const BUILTIN_NAMESPACE: &str = "builtin:";
const MCP_NAMESPACE: &str = "mcp:";
const NOTICE_TOOL_LIMIT: usize = 3;

// ── Qualified ids ─────────────────────────────────────────────────────────────

/// A tool id in the capability-scope namespace, the form scope patterns are written against.
///
/// The namespace is decided by the MCP server that serves the tool. Without a server, an id that
/// already names a namespace is kept and any other id is a built-in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct QualifiedToolId(String);

impl QualifiedToolId {
    /// Qualify the dispatch id `tool_id`, served by `server_id` when it is an MCP tool.
    #[must_use]
    pub fn new(tool_id: &str, server_id: Option<&McpServerId>) -> Self {
        Self(match server_id {
            Some(server) => {
                let prefix = sanitize_tool_id(&format!("{server}:"));
                let tool = tool_id.strip_prefix(&prefix).unwrap_or(tool_id);
                let server = server.as_str().replace('%', "%25").replace('/', "%2F");
                format!("{MCP_NAMESPACE}{server}/{tool}")
            }
            None if tool_id.contains(':') => tool_id.to_owned(),
            None => format!("{BUILTIN_NAMESPACE}{tool_id}"),
        })
    }

    /// Qualify the tool described by `def`.
    #[must_use]
    pub fn of(def: &ToolDef) -> Self {
        Self::new(&def.id, def.server_id.as_ref())
    }

    /// The qualified form as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// ── Errors & warnings ─────────────────────────────────────────────────────────

#[non_exhaustive]
/// Fatal startup error emitted when a scope configuration is invalid.
#[derive(Debug, thiserror::Error)]
pub enum ScopeError {
    /// A glob pattern in a strict namespace matched zero registered tool ids.
    #[error(
        "scope '{scope}': pattern '{pattern}' matched zero registered tools (dead pattern); MCP \
         tools are addressed as 'mcp:<server_id>/<tool>'"
    )]
    DeadPattern { scope: String, pattern: String },

    /// A glob pattern expanded to the entire tool registry without an explicit opt-in.
    #[error(
        "scope '{scope}': pattern '{pattern}' matches the entire registry; use default_scope=\"general\" to opt in"
    )]
    AccidentallyFull { scope: String, pattern: String },

    /// An executor registered a tool id without a namespace prefix.
    #[error("tool id '{id}' has no namespace prefix (expected '<namespace>:<id>')")]
    UnqualifiedId { id: String },

    /// A glob pattern could not be compiled.
    #[error("scope '{scope}': invalid glob pattern '{pattern}': {source}")]
    InvalidPattern {
        scope: String,
        pattern: String,
        #[source]
        source: globset::Error,
    },
}

/// Non-fatal warning emitted for provisional-namespace zero-match patterns.
#[derive(Debug)]
pub struct ScopeWarning {
    /// The scope name containing the unresolved pattern.
    pub scope: String,
    /// The glob pattern that matched zero ids at build time.
    pub pattern: String,
}

// ── ToolScope ─────────────────────────────────────────────────────────────────

/// Materialised tool scope: a pre-compiled allow-list of fully-qualified tool ids.
///
/// At agent build time, glob patterns are resolved against the registered tool set
/// and stored as a `HashSet<String>`. Runtime admission is an O(1) lookup.
#[derive(Debug, Clone)]
pub struct ToolScope {
    /// Identifier of this scope (task-type name).
    pub task_type: Option<String>,
    /// Expanded, materialised set of fully-qualified tool ids.
    admitted: HashSet<String>,
    /// `true` for the `general` default-scope only; admits every id without lookup.
    is_full: bool,
    /// Original patterns, as configured.
    patterns: Vec<String>,
    /// Compiled `patterns`, for MCP tools registered after `admitted` was materialised.
    matcher: GlobSet,
}

impl ToolScope {
    /// The identity scope: admits every tool id. Used for the `general` default scope.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_tools::scope::ToolScope;
    ///
    /// let scope = ToolScope::full();
    /// assert!(scope.admits("builtin:bash"));
    /// assert!(scope.admits("mcp:any_server/any_tool"));
    /// ```
    #[must_use]
    pub fn full() -> Self {
        Self {
            task_type: None,
            admitted: HashSet::new(),
            is_full: true,
            patterns: vec!["*".to_owned()],
            matcher: GlobSet::empty(),
        }
    }

    /// The deny-all scope: admits no tool at all.
    ///
    /// Used as a fail-**closed** fallback when scope compilation fails for a single
    /// session/connection (spec-050 FR-CG-005/NFR-CG-004: a misconfigured
    /// `[security.capability_scopes]` entry must never silently degrade to "no scoping at
    /// all" — that would be fail-**open** for a security control the operator explicitly
    /// enabled). Prefer this over falling back to the unscoped inner executor.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_tools::scope::ToolScope;
    ///
    /// let scope = ToolScope::empty();
    /// assert!(!scope.admits("builtin:bash"));
    /// assert!(!scope.admits("mcp:any_server/any_tool"));
    /// ```
    #[must_use]
    pub fn empty() -> Self {
        Self {
            task_type: None,
            admitted: HashSet::new(),
            is_full: false,
            patterns: Vec::new(),
            matcher: GlobSet::empty(),
        }
    }

    /// Compile a scope from glob patterns against the materialised registry.
    ///
    /// # Errors
    ///
    /// Returns `ScopeError::DeadPattern` when a strict-namespace glob matches zero ids,
    /// `ScopeError::AccidentallyFull` when a pattern that names no namespace expands to the
    /// entire registry without an explicit `general` opt-in, or `ScopeError::InvalidPattern` on invalid glob syntax.
    pub fn try_compile<S: std::hash::BuildHasher>(
        task_type: impl Into<String>,
        patterns: &[String],
        registry_ids: &HashSet<String, S>,
        strictness: PatternStrictness,
        is_general_scope: bool,
    ) -> Result<(Self, Vec<ScopeWarning>), ScopeError> {
        let task_type_str = task_type.into();
        let mut admitted = HashSet::new();
        let mut warnings = Vec::new();

        for pattern in patterns {
            // Validate that glob compiles.
            let glob = Glob::new(pattern).map_err(|e| ScopeError::InvalidPattern {
                scope: task_type_str.clone(),
                pattern: pattern.clone(),
                source: e,
            })?;

            let mut builder = GlobSetBuilder::new();
            builder.add(glob);
            let glob_set: GlobSet = builder.build().map_err(|e| ScopeError::InvalidPattern {
                scope: task_type_str.clone(),
                pattern: pattern.clone(),
                source: e,
            })?;

            let matched: HashSet<String> = registry_ids
                .iter()
                .filter(|id| glob_set.is_match(id.as_str()))
                .cloned()
                .collect();

            // Check for accidentally-full expansion (unless this is the general scope).
            if !is_general_scope
                && !is_namespace_confined(pattern)
                && matched.len() == registry_ids.len()
                && !registry_ids.is_empty()
            {
                return Err(ScopeError::AccidentallyFull {
                    scope: task_type_str,
                    pattern: pattern.clone(),
                });
            }

            if matched.is_empty() {
                let is_strict = is_strict_pattern(pattern, strictness);
                if is_strict {
                    return Err(ScopeError::DeadPattern {
                        scope: task_type_str,
                        pattern: pattern.clone(),
                    });
                }
                warnings.push(ScopeWarning {
                    scope: task_type_str.clone(),
                    pattern: pattern.clone(),
                });
            }

            admitted.extend(matched);
        }

        Ok((
            Self {
                task_type: Some(task_type_str),
                admitted,
                is_full: false,
                patterns: patterns.to_vec(),
                matcher: compile_matcher(patterns),
            },
            warnings,
        ))
    }

    /// Whether the scope restricts nothing, so no tool can widen it.
    fn is_identity(&self) -> bool {
        self.is_full || self.patterns.iter().any(|p| p == "*" || p == "**")
    }

    /// Returns `true` when the given fully-qualified tool id is admitted by this scope.
    ///
    /// An `mcp:` id outside the materialised set is matched against the patterns, so a server
    /// connected after the scope was compiled is held to the same configuration.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_tools::scope::ToolScope;
    ///
    /// let scope = ToolScope::full();
    /// assert!(scope.admits("builtin:bash"));
    /// ```
    #[must_use]
    pub fn admits(&self, qualified_tool_id: &str) -> bool {
        self.is_full
            || self.admitted.contains(qualified_tool_id)
            || (qualified_tool_id.starts_with(MCP_NAMESPACE)
                && self.matcher.is_match(qualified_tool_id))
    }

    /// Returns the list of admitted tool ids (excluding `full` scopes).
    ///
    /// Useful for `/scope list` output and the `scope_at_definition` audit field.
    #[must_use]
    pub fn admitted_ids(&self) -> Vec<&str> {
        self.admitted.iter().map(String::as_str).collect()
    }

    /// The raw glob patterns this scope was compiled from (for re-resolution).
    #[must_use]
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Re-resolve the scope against a new registry, for a caller whose tool set changed.
    ///
    /// Returns a new `ToolScope` with the updated admit set; warnings are logged but not
    /// returned (non-fatal for provisional namespaces).
    #[must_use]
    pub fn re_resolve<S: std::hash::BuildHasher>(&self, registry_ids: &HashSet<String, S>) -> Self {
        let task_type_str = self
            .task_type
            .clone()
            .unwrap_or_else(|| "<unknown>".to_owned());
        let mut admitted = HashSet::new();
        for pattern in &self.patterns {
            let Ok(glob) = Glob::new(pattern) else {
                warn!(scope = %task_type_str, pattern, "re-resolve: invalid glob, skipping");
                continue;
            };
            let mut builder = GlobSetBuilder::new();
            builder.add(glob);
            let Ok(glob_set) = builder.build() else {
                continue;
            };
            let matched: HashSet<String> = registry_ids
                .iter()
                .filter(|id| glob_set.is_match(id.as_str()))
                .cloned()
                .collect();
            admitted.extend(matched);
        }
        Self {
            task_type: self.task_type.clone(),
            admitted,
            is_full: false,
            patterns: self.patterns.clone(),
            matcher: self.matcher.clone(),
        }
    }
}

/// Whether the literal text of `pattern` before its first wildcard names a namespace, so the
/// pattern cannot match outside it.
fn is_namespace_confined(pattern: &str) -> bool {
    pattern
        .split(['*', '?', '[', '{', '\\'])
        .next()
        .is_some_and(|literal| literal.contains(':'))
}

/// One matcher over all `patterns`; a matcher that admits nothing when they do not compile.
fn compile_matcher(patterns: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for glob in patterns.iter().filter_map(|p| Glob::new(p).ok()) {
        builder.add(glob);
    }
    builder.build().unwrap_or_else(|e| {
        warn!(error = %e, "capability scope: patterns do not compile, admitting no late tool");
        GlobSet::empty()
    })
}

/// Returns `true` when the pattern targets a strict namespace (`builtin:` or `skill:`).
fn is_strict_pattern(pattern: &str, strictness: PatternStrictness) -> bool {
    match strictness {
        PatternStrictness::Strict => true,
        PatternStrictness::ProvisionalForDynamicNamespaces => {
            // Strict for builtin: and skill:; provisional for mcp:, acp:, a2a:
            pattern.starts_with("builtin:") || pattern.starts_with("skill:")
        }
        _ => false,
    }
}

// ── ScopedToolExecutor ────────────────────────────────────────────────────────

/// Wraps any `ToolExecutor` and enforces a capability scope on both tool listing and dispatch.
///
/// # Type parameter
///
/// `E` is the inner executor (e.g., `PolicyGateExecutor<TrustGateExecutor<CompositeExecutor>>`).
///
/// # Examples
///
/// ```rust,no_run
/// use std::collections::HashSet;
/// use zeph_tools::scope::{ScopedToolExecutor, ToolScope};
/// use zeph_tools::{ToolExecutor, ToolCall};
/// use zeph_common::ToolName;
///
/// // Build a full (no-op) scope — identity, admits everything.
/// let scope = ToolScope::full();
///
/// // Wrap some inner executor (omitted for brevity).
/// struct MockExecutor;
/// impl ToolExecutor for MockExecutor {
///     async fn execute(&self, _: &str) -> Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError> { Ok(None) }
///     zeph_tools::tool_executor_no_inner_defaults!();
/// }
/// let executor = ScopedToolExecutor::new(MockExecutor, scope);
/// ```
pub struct ScopedToolExecutor<E: ToolExecutor> {
    inner: E,
    /// Atomically swappable active scope. Swapped via `set_scope()`.
    scope: ArcSwap<ToolScope>,
    /// Named scope map for task-type lookup.
    scopes: HashMap<String, Arc<ToolScope>>,
    /// Name of the scope currently surfaced to the LLM (captured at `tool_definitions()` time).
    scope_at_definition: parking_lot::Mutex<Option<String>>,
    /// Ids of the non-MCP definitions at construction; they take dispatch precedence.
    native_ids: HashSet<String>,
    /// Late-registered tools already reported as widening the scope.
    announced: parking_lot::Mutex<HashSet<QualifiedToolId>>,
    status_tx: Option<StatusSender>,
    /// Optional shared queue — `OutOfScope` signal codes pushed here; drained by `begin_turn()`.
    signal_queue: Option<crate::policy_gate::RiskSignalQueue>,
    /// Optional audit logger — `out_of_scope` entries emitted on every rejection.
    audit: Option<Arc<AuditLogger>>,
}

impl<E: ToolExecutor> ScopedToolExecutor<E> {
    /// Create a new `ScopedToolExecutor` with the given initial scope.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use zeph_tools::scope::{ScopedToolExecutor, ToolScope};
    ///
    /// struct Noop;
    /// impl zeph_tools::ToolExecutor for Noop {
    ///     async fn execute(&self, _: &str) -> Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError> { Ok(None) }
    ///     zeph_tools::tool_executor_no_inner_defaults!();
    /// }
    /// let executor = ScopedToolExecutor::new(Noop, ToolScope::full());
    /// ```
    #[must_use]
    pub fn new(inner: E, initial_scope: ToolScope) -> Self {
        let native_ids = inner
            .tool_definitions()
            .into_iter()
            .filter(|def| !def.is_mcp_tool())
            .map(|def| def.id.into_owned())
            .collect();
        Self {
            native_ids,
            announced: parking_lot::Mutex::default(),
            status_tx: None,
            inner,
            scope: ArcSwap::from_pointee(initial_scope),
            scopes: HashMap::new(),
            scope_at_definition: parking_lot::Mutex::new(None),
            signal_queue: None,
            audit: None,
        }
    }

    /// Attach an audit logger so every `OutOfScope` rejection writes an audit entry.
    #[must_use]
    pub fn with_audit(mut self, audit: Arc<AuditLogger>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Attach a shared signal queue so `OutOfScope` rejections are recorded in the sentinel.
    #[must_use]
    pub fn with_signal_queue(mut self, queue: crate::policy_gate::RiskSignalQueue) -> Self {
        self.signal_queue = Some(queue);
        self
    }

    /// Report on the status channel when a tool registered after the build enters the scope.
    ///
    /// The widening is always logged; the notice makes it visible to an operator watching the
    /// status line. Sending never blocks.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_llm::status::{StatusSource, status_channel};
    /// use zeph_tools::{ScopedToolExecutor, ToolScope};
    /// # use zeph_tools::{ToolError, ToolExecutor, ToolOutput};
    /// # struct Noop;
    /// # impl ToolExecutor for Noop {
    /// #     async fn execute(&self, _: &str) -> Result<Option<ToolOutput>, ToolError> { Ok(None) }
    /// #     zeph_tools::tool_executor_no_inner_defaults!();
    /// # }
    ///
    /// let (status_tx, _status_rx) = status_channel(StatusSource::Mcp);
    /// let executor = ScopedToolExecutor::new(Noop, ToolScope::full()).with_status_tx(status_tx);
    /// ```
    #[must_use]
    pub fn with_status_tx(mut self, tx: StatusSender) -> Self {
        self.status_tx = Some(tx);
        self
    }

    /// Register a named scope for use with `set_scope_for_task`.
    pub fn register_scope(&mut self, name: impl Into<String>, scope: ToolScope) {
        self.scopes.insert(name.into(), Arc::new(scope));
    }

    /// Switch the active scope by task-type name. Returns `false` when the name is not found.
    pub fn set_scope_for_task(&self, task_type: &str) -> bool {
        if let Some(scope) = self.scopes.get(task_type) {
            self.scope.store(Arc::clone(scope));
            true
        } else {
            false
        }
    }

    /// Replace the active scope with the given one directly.
    pub fn set_scope(&self, scope: ToolScope) {
        self.scope.store(Arc::new(scope));
    }

    /// Qualify a dispatched id, following dispatch precedence: native tools come before MCP ones.
    fn qualify_call(&self, tool_id: &str) -> QualifiedToolId {
        if self.native_ids.contains(tool_id) {
            return QualifiedToolId::new(tool_id, None);
        }
        QualifiedToolId::new(tool_id, self.inner.mcp_dispatch_ids().server_id(tool_id))
    }

    /// Tell the operator, once per tool, that a tool registered after the build is in scope.
    fn report_widening(&self, scope: &ToolScope, listed: &[ToolDef]) {
        if scope.is_identity() {
            return;
        }
        let late: Vec<String> = {
            let mut announced = self.announced.lock();
            listed
                .iter()
                .filter(|def| def.is_mcp_tool())
                .map(QualifiedToolId::of)
                .filter(|id| !scope.admitted.contains(id.as_str()))
                .filter(|id| announced.insert(id.clone()))
                .map(|id| id.0)
                .collect()
        };
        if late.is_empty() {
            return;
        }
        let task_type = scope.task_type.as_deref().unwrap_or_default();
        warn!(
            scope = task_type,
            tools = ?late,
            "capability scope widened by tools registered after startup"
        );
        if let Some(ref tx) = self.status_tx {
            let shown = late[..late.len().min(NOTICE_TOOL_LIMIT)].join(", ");
            let more = match late.len().saturating_sub(NOTICE_TOOL_LIMIT) {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            let _ = tx.notice(format!("[scope] '{task_type}' now admits {shown}{more}"));
        }
    }

    /// Return the list of tool ids admitted by the scope for `task_type`.
    ///
    /// Returns `None` when `task_type` is not registered.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use zeph_tools::scope::{ScopedToolExecutor, ToolScope};
    ///
    /// struct Noop;
    /// impl zeph_tools::ToolExecutor for Noop {
    ///     async fn execute(&self, _: &str) -> Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError> { Ok(None) }
    ///     zeph_tools::tool_executor_no_inner_defaults!();
    /// }
    /// let mut executor = ScopedToolExecutor::new(Noop, ToolScope::full());
    /// // scope_for_task returns None for unregistered task types
    /// assert!(executor.scope_for_task("unknown").is_none());
    /// ```
    #[must_use]
    pub fn scope_for_task(&self, task_type: &str) -> Option<Vec<String>> {
        self.scopes.get(task_type).map(|s| {
            if s.is_full {
                vec!["*".to_owned()]
            } else {
                s.admitted_ids().iter().map(|s| (*s).to_owned()).collect()
            }
        })
    }

    /// Name of the active scope at the last `tool_definitions()` call (for audit).
    #[must_use]
    pub fn scope_at_definition_name(&self) -> Option<String> {
        self.scope_at_definition.lock().clone()
    }

    /// Name of the currently active scope (for audit at dispatch time).
    #[must_use]
    pub fn active_scope_name(&self) -> Option<String> {
        self.scope.load().task_type.clone()
    }
}

impl<E: ToolExecutor> ToolExecutor for ScopedToolExecutor<E> {
    // CRIT-03 carve-out: legacy fenced-block dispatch path is not scoped (mirrors PolicyGate).
    async fn execute(&self, response: &str) -> Result<Option<ToolOutput>, ToolError> {
        self.inner.execute(response).await
    }

    async fn execute_confirmed(&self, response: &str) -> Result<Option<ToolOutput>, ToolError> {
        self.inner.execute_confirmed(response).await
    }

    fn mcp_dispatch_ids(&self) -> std::sync::Arc<crate::registry::McpToolIds> {
        self.inner.mcp_dispatch_ids()
    }

    /// Return the filtered tool definitions visible to the LLM under the active scope.
    ///
    /// Captures the active scope name into `scope_at_definition` for audit use.
    fn tool_definitions(&self) -> Vec<ToolDef> {
        let scope = self.scope.load();
        self.scope_at_definition.lock().clone_from(&scope.task_type);
        let listed: Vec<ToolDef> = self
            .inner
            .tool_definitions()
            .into_iter()
            .filter(|d| scope.admits(QualifiedToolId::of(d).as_str()))
            .collect();
        self.report_widening(&scope, &listed);
        listed
    }

    /// Execute a structured tool call, rejecting out-of-scope ids before any side-effect.
    ///
    /// Returns `ToolError::OutOfScope` when the tool id is not in the active scope.
    /// The audit log entry at the call site must carry `error_category = "out_of_scope"`.
    async fn execute_tool_call(&self, call: &ToolCall) -> Result<Option<ToolOutput>, ToolError> {
        let scope = self.scope.load();
        let tool_id = call.tool_id.as_str();
        if !scope.admits(self.qualify_call(tool_id).as_str()) {
            let scope_name = scope.task_type.clone();
            let scope_def = self.scope_at_definition.lock().clone();
            tracing::debug!(
                tool_id,
                scope = ?scope_name,
                "ScopedToolExecutor: out-of-scope rejection"
            );
            // Signal code 3 = OutOfScope (matches RiskSignal::OutOfScope in zeph-core).
            if let Some(ref q) = self.signal_queue {
                q.lock().push(3);
            }
            // F4: emit audit entry with error_category = "out_of_scope".
            if let Some(ref audit) = self.audit {
                let entry = AuditEntry {
                    source_kind: None,
                    trust_level: None,
                    timestamp: chrono_now(),
                    tool: call.tool_id.clone(),
                    command: String::new(),
                    result: AuditResult::Blocked {
                        reason: "out_of_scope".to_owned(),
                    },
                    duration_ms: 0,
                    error_category: Some("out_of_scope".to_owned()),
                    error_domain: Some("security".to_owned()),
                    error_phase: None,
                    claim_source: None,
                    mcp_server_id: None,
                    injection_flagged: false,
                    embedding_anomalous: false,
                    cross_boundary_mcp_to_acp: false,
                    adversarial_policy_decision: None,
                    exit_code: None,
                    truncated: false,
                    attribution: call.attribution.clone(),
                    policy_match: None,
                    correlation_id: None,
                    vigil_risk: None,
                    execution_env: None,
                    resolved_cwd: None,
                    scope_at_definition: scope_def,
                    scope_at_dispatch: scope_name,
                };
                audit.log(&entry).await;
            }
            return Err(ToolError::OutOfScope {
                tool_id: tool_id.to_owned(),
                task_type: scope.task_type.clone(),
            });
        }

        self.inner.execute_tool_call(call).await
    }

    async fn execute_tool_call_confirmed(
        &self,
        call: &ToolCall,
    ) -> Result<Option<ToolOutput>, ToolError> {
        let scope = self.scope.load();
        let tool_id = call.tool_id.as_str();
        if !scope.admits(self.qualify_call(tool_id).as_str()) {
            let scope_name = scope.task_type.clone();
            let scope_def = self.scope_at_definition.lock().clone();
            if let Some(ref q) = self.signal_queue {
                q.lock().push(3);
            }
            if let Some(ref audit) = self.audit {
                let entry = AuditEntry {
                    source_kind: None,
                    trust_level: None,
                    timestamp: chrono_now(),
                    tool: call.tool_id.clone(),
                    command: String::new(),
                    result: AuditResult::Blocked {
                        reason: "out_of_scope".to_owned(),
                    },
                    duration_ms: 0,
                    error_category: Some("out_of_scope".to_owned()),
                    error_domain: Some("security".to_owned()),
                    error_phase: None,
                    claim_source: None,
                    mcp_server_id: None,
                    injection_flagged: false,
                    embedding_anomalous: false,
                    cross_boundary_mcp_to_acp: false,
                    adversarial_policy_decision: None,
                    exit_code: None,
                    truncated: false,
                    attribution: call.attribution.clone(),
                    policy_match: None,
                    correlation_id: None,
                    vigil_risk: None,
                    execution_env: None,
                    resolved_cwd: None,
                    scope_at_definition: scope_def,
                    scope_at_dispatch: scope_name,
                };
                audit.log(&entry).await;
            }
            return Err(ToolError::OutOfScope {
                tool_id: tool_id.to_owned(),
                task_type: scope.task_type.clone(),
            });
        }
        self.inner.execute_tool_call_confirmed(call).await
    }

    fn set_skill_env(&self, env: Option<std::collections::HashMap<String, String>>) {
        self.inner.set_skill_env(env);
    }

    fn set_effective_trust(&self, level: crate::SkillTrustLevel) {
        self.inner.set_effective_trust(level);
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

    fn requires_confirmation(&self, call: &ToolCall) -> bool {
        self.inner.requires_confirmation(call)
    }
}

// ── Config-driven builder ──────────────────────────────────────────────────────

/// Build a `ScopedToolExecutor` from a `CapabilityScopesConfig` around `inner`.
///
/// Patterns are resolved against the namespaced id of every definition `inner` reports: the
/// forms described in the [module documentation](self).
///
/// Returns a fatal `ScopeError` when any strict-namespace pattern matches zero tools.
/// Emits `ScopeWarning` entries for provisional-namespace zero-match patterns.
///
/// # Errors
///
/// Returns `ScopeError` when scope configuration is invalid (dead patterns, accidental-full).
///
/// # Examples
///
/// ```rust,no_run
/// use zeph_config::CapabilityScopesConfig;
/// use zeph_tools::scope::build_scoped_executor;
///
/// struct Noop;
/// impl zeph_tools::ToolExecutor for Noop {
///     async fn execute(&self, _: &str) -> Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError> { Ok(None) }
///     zeph_tools::tool_executor_no_inner_defaults!();
/// }
///
/// let cfg = CapabilityScopesConfig::default();
/// let executor = build_scoped_executor(Noop, &cfg).expect("build failed");
/// ```
pub fn build_scoped_executor<E: ToolExecutor>(
    inner: E,
    cfg: &CapabilityScopesConfig,
) -> Result<ScopedToolExecutor<E>, ScopeError> {
    let registry_ids: HashSet<String> = inner
        .tool_definitions()
        .iter()
        .map(|def| QualifiedToolId::of(def).0)
        .collect();
    let default_scope_name = &cfg.default_scope;
    let strictness = cfg.pattern_strictness;

    // The default initial scope is full (no-op) unless a named default_scope is configured.
    let initial_scope = ToolScope::full();
    let mut executor = ScopedToolExecutor::new(inner, initial_scope);

    for (task_type, scope_cfg) in &cfg.scopes {
        let is_general = task_type == default_scope_name;
        let (scope, warnings) = ToolScope::try_compile(
            task_type.clone(),
            &scope_cfg.patterns,
            &registry_ids,
            strictness,
            is_general,
        )?;
        for w in &warnings {
            warn!(
                scope = %w.scope,
                pattern = %w.pattern,
                "capability scope: provisional zero-match pattern (will re-resolve on dynamic registration)"
            );
        }
        executor.register_scope(task_type.clone(), scope);
    }

    // If a default_scope is configured and registered, activate it.
    if cfg.scopes.contains_key(default_scope_name.as_str()) {
        executor.set_scope_for_task(default_scope_name);
    }

    Ok(executor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::ToolCall;
    use crate::registry::{InvocationHint, McpToolIds, ToolDef};
    use std::assert_matches;
    use zeph_common::ToolName;
    use zeph_config::{CapabilityScopesConfig, PatternStrictness, ScopeConfig};

    fn make_registry(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| (*s).to_owned()).collect()
    }

    struct NullExecutor {
        defs: Vec<ToolDef>,
    }

    impl ToolExecutor for NullExecutor {
        fn execute(
            &self,
            _: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        fn tool_definitions(&self) -> Vec<ToolDef> {
            self.defs.clone()
        }

        fn execute_tool_call(
            &self,
            call: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(Some(ToolOutput {
                tool_name: call.tool_id.clone(),
                summary: "ok".to_owned(),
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

    struct CheckpointingExecutor;

    impl ToolExecutor for CheckpointingExecutor {
        fn execute(
            &self,
            _: &str,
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
        fn requires_confirmation(&self, _call: &ToolCall) -> bool {
            true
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
    }

    fn null_def(id: &str) -> ToolDef {
        ToolDef {
            id: id.to_owned().into(),
            description: "test tool".into(),
            schema: schemars::schema_for!(String),
            invocation: InvocationHint::ToolCall,
            output_schema: None,
            server_id: None,
        }
    }

    fn make_call(tool_id: &str) -> ToolCall {
        ToolCall {
            tool_id: ToolName::new(tool_id),
            params: serde_json::Map::new(),
            attribution: crate::CallAttribution::default(),
            context: None,

            tool_call_id: None,
        }
    }

    #[test]
    fn full_scope_admits_everything() {
        let scope = ToolScope::full();
        assert!(scope.admits("builtin:shell"));
        assert!(scope.admits("mcp:server/tool"));
        assert!(scope.admits("builtin:read"));
    }

    #[test]
    fn compiled_scope_admits_only_matched() {
        let registry = make_registry(&["builtin:shell", "builtin:read", "builtin:write"]);
        let patterns = vec!["builtin:read".to_owned()];
        let (scope, warnings) = ToolScope::try_compile(
            "narrow",
            &patterns,
            &registry,
            PatternStrictness::Strict,
            false,
        )
        .unwrap();
        assert!(warnings.is_empty());
        assert!(scope.admits("builtin:read"));
        assert!(!scope.admits("builtin:shell"));
        assert!(!scope.admits("builtin:write"));
    }

    #[test]
    fn dead_pattern_strict_returns_error() {
        let registry = make_registry(&["builtin:shell"]);
        let patterns = vec!["builtin:nonexistent".to_owned()];
        let result = ToolScope::try_compile(
            "test",
            &patterns,
            &registry,
            PatternStrictness::Strict,
            false,
        );
        assert_matches!(
            result,
            Err(ScopeError::DeadPattern { .. }),
            "expected DeadPattern, got {result:?}"
        );
    }

    #[test]
    fn dead_pattern_provisional_returns_warning() {
        let registry = make_registry(&["builtin:shell"]);
        let patterns = vec!["mcp:server/nonexistent".to_owned()];
        let result = ToolScope::try_compile(
            "test",
            &patterns,
            &registry,
            PatternStrictness::ProvisionalForDynamicNamespaces,
            false,
        );
        assert!(result.is_ok());
        let (_, warnings) = result.unwrap();
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn accidentally_full_pattern_returns_error() {
        let registry = make_registry(&["builtin:shell", "builtin:read"]);
        let patterns = vec!["*".to_owned()];
        let result = ToolScope::try_compile(
            "test",
            &patterns,
            &registry,
            PatternStrictness::Strict,
            false, // not general scope
        );
        assert_matches!(
            result,
            Err(ScopeError::AccidentallyFull { .. }),
            "expected AccidentallyFull for non-general scope with '*'"
        );
    }

    #[test]
    fn general_scope_allows_wildcard() {
        let registry = make_registry(&["builtin:shell", "builtin:read"]);
        let patterns = vec!["*".to_owned()];
        let result = ToolScope::try_compile(
            "general",
            &patterns,
            &registry,
            PatternStrictness::Strict,
            true, // is_general_scope = true
        );
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn executor_rejects_out_of_scope_call() {
        let registry = make_registry(&["builtin:shell", "builtin:read"]);
        let (scope, _) = ToolScope::try_compile(
            "narrow",
            &["builtin:read".to_owned()],
            &registry,
            PatternStrictness::Strict,
            false,
        )
        .unwrap();
        let inner = NullExecutor {
            defs: vec![null_def("builtin:shell"), null_def("builtin:read")],
        };
        let executor = ScopedToolExecutor::new(inner, scope);
        let call = make_call("builtin:shell");
        let result = executor.execute_tool_call(&call).await;
        assert_matches!(result, Err(ToolError::OutOfScope { .. }));
    }

    #[tokio::test]
    async fn executor_allows_in_scope_call() {
        let registry = make_registry(&["builtin:shell", "builtin:read"]);
        let (scope, _) = ToolScope::try_compile(
            "narrow",
            &["builtin:read".to_owned()],
            &registry,
            PatternStrictness::Strict,
            false,
        )
        .unwrap();
        let inner = NullExecutor {
            defs: vec![null_def("builtin:shell"), null_def("builtin:read")],
        };
        let executor = ScopedToolExecutor::new(inner, scope);
        let call = make_call("builtin:read");
        let result = executor.execute_tool_call(&call).await;
        assert!(result.is_ok());
    }

    #[test]
    fn tool_definitions_filtered_by_scope() {
        let registry = make_registry(&["builtin:shell", "builtin:read"]);
        let (scope, _) = ToolScope::try_compile(
            "narrow",
            &["builtin:read".to_owned()],
            &registry,
            PatternStrictness::Strict,
            false,
        )
        .unwrap();
        let inner = NullExecutor {
            defs: vec![null_def("builtin:shell"), null_def("builtin:read")],
        };
        let executor = ScopedToolExecutor::new(inner, scope);
        let defs = executor.tool_definitions();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].id.as_ref(), "builtin:read");
    }

    #[tokio::test]
    async fn unnamespaced_tool_id_admitted_via_builtin_prefix() {
        // Built-in tools dispatch with unqualified ids (e.g. "bash").
        // ScopedToolExecutor must normalize "bash" → "builtin:bash" before the admits check.
        let registry = make_registry(&["builtin:bash", "builtin:read"]);
        let (scope, _) = ToolScope::try_compile(
            "narrow",
            &["builtin:bash".to_owned()],
            &registry,
            PatternStrictness::Strict,
            false,
        )
        .unwrap();
        let inner = NullExecutor {
            defs: vec![null_def("bash"), null_def("read")],
        };
        let executor = ScopedToolExecutor::new(inner, scope);
        // "bash" (unqualified) must be admitted because admitted set contains "builtin:bash".
        let call = make_call("bash");
        let result = executor.execute_tool_call(&call).await;
        assert!(
            result.is_ok(),
            "builtin tool with unqualified id must be admitted"
        );
        // "read" is not in the narrow scope, so it must be rejected.
        let call_read = make_call("read");
        let result_read = executor.execute_tool_call(&call_read).await;
        assert_matches!(
            result_read,
            Err(ToolError::OutOfScope { .. }),
            "out-of-scope built-in tool must be rejected"
        );
    }

    fn mcp_def(id: &str, server: &str) -> ToolDef {
        ToolDef {
            server_id: Some(server.into()),
            ..null_def(id)
        }
    }

    /// Definitions can change after the scope is built, as with a late MCP connection.
    #[derive(Clone, Default)]
    struct LiveExecutor {
        defs: Arc<parking_lot::Mutex<Vec<ToolDef>>>,
        claimed: Option<Arc<McpToolIds>>,
    }

    impl ToolExecutor for LiveExecutor {
        fn execute(
            &self,
            _: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        fn tool_definitions(&self) -> Vec<ToolDef> {
            self.defs.lock().clone()
        }

        fn mcp_dispatch_ids(&self) -> Arc<McpToolIds> {
            self.claimed
                .clone()
                .unwrap_or_else(|| Arc::new(McpToolIds::from_definitions(&self.defs.lock())))
        }

        fn execute_tool_call(
            &self,
            _: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        crate::tool_executor_no_inner_defaults!();
    }

    fn scoped_to(patterns: &[&str], inner: LiveExecutor) -> ScopedToolExecutor<LiveExecutor> {
        let cfg = CapabilityScopesConfig {
            default_scope: "narrow".to_owned(),
            scopes: HashMap::from([(
                "narrow".to_owned(),
                ScopeConfig {
                    patterns: patterns.iter().map(|p| (*p).to_owned()).collect(),
                },
            )]),
            ..CapabilityScopesConfig::default()
        };
        build_scoped_executor(inner, &cfg).expect("scope must compile")
    }

    async fn admitted(executor: &ScopedToolExecutor<LiveExecutor>, tool_id: &str) -> bool {
        let call = make_call(tool_id);
        let plain = executor.execute_tool_call(&call).await;
        let confirmed = executor.execute_tool_call_confirmed(&call).await;
        let rejected = |r: &Result<_, _>| matches!(r, Err(ToolError::OutOfScope { .. }));
        assert_eq!(rejected(&plain), rejected(&confirmed), "{tool_id}");
        !rejected(&plain)
    }

    fn listed(executor: &ScopedToolExecutor<LiveExecutor>) -> Vec<String> {
        executor
            .tool_definitions()
            .iter()
            .map(|d| d.id.to_string())
            .collect()
    }

    fn live(defs: Vec<ToolDef>) -> LiveExecutor {
        LiveExecutor {
            defs: Arc::new(parking_lot::Mutex::new(defs)),
            claimed: None,
        }
    }

    #[test]
    fn qualified_id_takes_its_namespace_from_the_serving_server() {
        assert_eq!(
            QualifiedToolId::of(&mcp_def("github_create_issue", "github")).as_str(),
            "mcp:github/create_issue"
        );
        assert_eq!(
            QualifiedToolId::of(&mcp_def("my_server_read", "my.server")).as_str(),
            "mcp:my.server/read"
        );
        assert_eq!(
            QualifiedToolId::of(&null_def("bash")).as_str(),
            "builtin:bash"
        );
        assert_eq!(
            QualifiedToolId::of(&null_def("skill:x/run")).as_str(),
            "skill:x/run"
        );
    }

    #[tokio::test]
    async fn builtin_pattern_covers_only_tools_without_a_server() {
        let executor = scoped_to(
            &["builtin:*"],
            live(vec![
                null_def("bash"),
                mcp_def("github_create_issue", "github"),
            ]),
        );
        assert_eq!(listed(&executor), ["bash"]);
        assert!(admitted(&executor, "bash").await);
        assert!(!admitted(&executor, "github_create_issue").await);
    }

    #[tokio::test]
    async fn server_pattern_covers_that_servers_tools() {
        let executor = scoped_to(
            &["mcp:*/create_*"],
            live(vec![
                null_def("bash"),
                mcp_def("github_create_issue", "github"),
            ]),
        );
        assert_eq!(listed(&executor), ["github_create_issue"]);

        let executor = scoped_to(
            &["mcp:github/*"],
            live(vec![
                null_def("bash"),
                mcp_def("github_create_issue", "github"),
                mcp_def("gitlab_create_issue", "gitlab"),
            ]),
        );
        assert_eq!(listed(&executor), ["github_create_issue"]);
        assert!(admitted(&executor, "github_create_issue").await);
        assert!(!admitted(&executor, "gitlab_create_issue").await);
        assert!(!admitted(&executor, "bash").await);
    }

    #[tokio::test]
    async fn tools_registered_after_the_build_follow_the_patterns() {
        let inner = live(vec![null_def("bash"), null_def("read")]);
        let executor = scoped_to(&["mcp:github/*", "builtin:read"], inner.clone());
        inner.defs.lock().extend([
            mcp_def("github_create_issue", "github"),
            mcp_def("gitlab_create_issue", "gitlab"),
        ]);
        assert_eq!(listed(&executor), ["read", "github_create_issue"]);
        assert!(admitted(&executor, "github_create_issue").await);
        assert!(!admitted(&executor, "gitlab_create_issue").await);
    }

    #[test]
    fn startup_validation_resolves_patterns_by_serving_server() {
        let build = |pattern: &str, defs: Vec<ToolDef>| {
            let cfg = CapabilityScopesConfig {
                default_scope: "general".to_owned(),
                scopes: HashMap::from([(
                    "narrow".to_owned(),
                    ScopeConfig {
                        patterns: vec![pattern.to_owned()],
                    },
                )]),
                ..CapabilityScopesConfig::default()
            };
            build_scoped_executor(live(defs), &cfg).map(|_| ())
        };
        let connected = || vec![null_def("bash"), mcp_def("github_create_issue", "github")];

        assert_matches!(
            build("builtin:github_create_issue", connected()),
            Err(ScopeError::DeadPattern { .. })
        );
        assert_matches!(build("mcp:github/*", vec![null_def("bash")]), Ok(()));
    }

    #[test]
    fn accidentally_full_does_not_depend_on_connected_servers() {
        let compile = |pattern: &str, registry: &[&str]| {
            ToolScope::try_compile(
                "narrow",
                &[pattern.to_owned()],
                &make_registry(registry),
                PatternStrictness::Strict,
                false,
            )
            .map(|_| ())
        };
        let offline = ["builtin:bash", "builtin:read"];
        let online = ["builtin:bash", "builtin:read", "mcp:github/create_issue"];

        for registry in [&offline[..], &online[..]] {
            assert_matches!(compile("builtin:*", registry), Ok(()));
            for pattern in ["*", "**", "*:*", "{builtin,mcp}:*"] {
                assert_matches!(
                    compile(pattern, registry),
                    Err(ScopeError::AccidentallyFull { .. }),
                    "{pattern}"
                );
            }
        }
    }

    #[test]
    fn dead_pattern_names_the_mcp_form() {
        let error = ScopeError::DeadPattern {
            scope: "narrow".to_owned(),
            pattern: "builtin:github_create_issue".to_owned(),
        };
        assert!(error.to_string().contains("mcp:<server_id>/<tool>"));
    }

    #[test]
    fn server_segment_never_spans_the_separator() {
        let def = mcp_def("github_x_wipe", "github/x");
        assert_eq!(QualifiedToolId::of(&def).as_str(), "mcp:github%2Fx/wipe");
        let executor = scoped_to(
            &["mcp:github/*", "builtin:read"],
            live(vec![null_def("read")]),
        );
        executor.inner.defs.lock().push(def);
        assert_eq!(listed(&executor), ["read"]);
    }

    async fn notices(rx: &mut zeph_llm::status::StatusReceiver) -> Vec<String> {
        let mut notices = Vec::new();
        while let Some(event) = rx.next_event().await {
            if let zeph_llm::status::StatusEvent::Notice(text) = event {
                notices.push(text.to_string());
            }
        }
        notices
    }

    #[tokio::test]
    async fn widening_by_a_late_tool_is_reported_once() {
        let (status_tx, mut status_rx) =
            zeph_llm::status::status_channel(zeph_llm::status::StatusSource::Mcp);
        let inner = live(vec![null_def("read"), mcp_def("github_list", "github")]);
        let executor =
            scoped_to(&["mcp:github/*", "builtin:read"], inner.clone()).with_status_tx(status_tx);
        let _ = executor.tool_definitions();
        inner.defs.lock().extend([
            mcp_def("github_create_issue", "github"),
            mcp_def("gitlab_create_issue", "gitlab"),
        ]);
        let _ = executor.tool_definitions();
        let _ = executor.tool_definitions();
        drop(executor);

        assert_eq!(
            notices(&mut status_rx).await,
            ["[scope] 'narrow' now admits mcp:github/create_issue"]
        );
    }

    #[tokio::test]
    async fn identity_scope_reports_no_widening() {
        let (status_tx, mut status_rx) =
            zeph_llm::status::status_channel(zeph_llm::status::StatusSource::Mcp);
        let inner = live(vec![null_def("read")]);
        let executor = scoped_to(&["*"], inner.clone()).with_status_tx(status_tx);
        inner
            .defs
            .lock()
            .push(mcp_def("github_create_issue", "github"));
        assert_eq!(listed(&executor), ["read", "github_create_issue"]);
        drop(executor);

        assert_eq!(notices(&mut status_rx).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn native_definition_decides_over_a_registered_id_of_the_same_name() {
        let mut claimed = McpToolIds::default();
        claimed.insert("memory_search".into(), "memory".into());
        let inner = LiveExecutor {
            claimed: Some(Arc::new(claimed)),
            ..live(vec![null_def("memory_search"), null_def("read")])
        };
        let executor = scoped_to(&["mcp:memory/*", "builtin:read"], inner);
        assert!(!admitted(&executor, "memory_search").await);
    }

    #[tokio::test]
    async fn unqualified_tool_out_of_scope_rejected() {
        let registry = make_registry(&["builtin:bash", "builtin:read"]);
        let (scope, _) = ToolScope::try_compile(
            "narrow",
            &["builtin:read".to_owned()],
            &registry,
            PatternStrictness::Strict,
            false,
        )
        .unwrap();
        let inner = NullExecutor {
            defs: vec![null_def("bash"), null_def("read")],
        };
        let executor = ScopedToolExecutor::new(inner, scope);
        let call = make_call("bash"); // unqualified; not in narrow scope
        let result = executor.execute_tool_call(&call).await;
        assert_matches!(
            result,
            Err(ToolError::OutOfScope { .. }),
            "unqualified id not in scope must be rejected after normalization"
        );
    }

    #[test]
    fn tool_definitions_filtered_by_scope_with_unqualified_ids() {
        // Built-in tool defs have unqualified ids; filtering must still work via builtin: prefix.
        let registry = make_registry(&["builtin:bash", "builtin:read"]);
        let (scope, _) = ToolScope::try_compile(
            "narrow",
            &["builtin:read".to_owned()],
            &registry,
            PatternStrictness::Strict,
            false,
        )
        .unwrap();
        let inner = NullExecutor {
            defs: vec![null_def("bash"), null_def("read")],
        };
        let executor = ScopedToolExecutor::new(inner, scope);
        let defs = executor.tool_definitions();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].id.as_ref(), "read");
    }

    #[test]
    fn scope_for_task_returns_ids() {
        let registry = make_registry(&["builtin:shell", "builtin:read"]);
        let (scope, _) = ToolScope::try_compile(
            "narrow",
            &["builtin:read".to_owned()],
            &registry,
            PatternStrictness::Strict,
            false,
        )
        .unwrap();
        let inner = NullExecutor { defs: vec![] };
        let mut executor = ScopedToolExecutor::new(inner, ToolScope::full());
        executor.register_scope("narrow", scope);
        let ids = executor.scope_for_task("narrow");
        assert!(ids.is_some());
        let ids = ids.unwrap();
        assert!(ids.contains(&"builtin:read".to_owned()));
        assert!(!ids.contains(&"builtin:shell".to_owned()));
    }

    #[test]
    fn scope_for_task_returns_none_for_unknown() {
        let inner = NullExecutor { defs: vec![] };
        let executor = ScopedToolExecutor::new(inner, ToolScope::full());
        assert!(executor.scope_for_task("does_not_exist").is_none());
    }

    #[test]
    fn re_resolve_updates_admitted_set() {
        // Initial registry: two tools so builtin:* does not accidentally cover everything.
        // Use a specific pattern to keep the test simple.
        let registry = make_registry(&["builtin:read", "mcp:server/tool"]);
        let (scope, _) = ToolScope::try_compile(
            "narrow",
            &["builtin:read".to_owned()],
            &registry,
            PatternStrictness::Strict,
            false,
        )
        .unwrap();
        assert!(scope.admits("builtin:read"));
        assert!(!scope.admits("builtin:write"));

        // After re-resolve with a new registry entry the pattern still only matches "builtin:read".
        let mut new_registry = registry.clone();
        new_registry.insert("builtin:write".to_owned());
        let updated = scope.re_resolve(&new_registry);
        assert!(updated.admits("builtin:read"));
        // "builtin:write" is not in the original pattern, so it remains excluded.
        assert!(!updated.admits("builtin:write"));
    }

    #[test]
    fn checkpoint_methods_delegated_to_inner() {
        let executor = ScopedToolExecutor::new(CheckpointingExecutor, ToolScope::full());
        let undo_result = executor.checkpoint_undo(7);
        assert!(undo_result.supported);
        assert_eq!(
            undo_result.reverted_commands, 7,
            "n must be forwarded, not hardcoded"
        );
        assert!(executor.checkpoint_redo().supported);
        assert!(executor.checkpoint_list().supported);
    }

    #[test]
    fn requires_confirmation_delegated_to_inner() {
        let executor = ScopedToolExecutor::new(CheckpointingExecutor, ToolScope::full());
        assert!(executor.requires_confirmation(&make_call("builtin:shell")));
    }

    #[test]
    fn build_from_config_with_scopes() {
        let mut scopes = std::collections::HashMap::new();
        scopes.insert(
            "general".to_owned(),
            ScopeConfig {
                patterns: vec!["*".to_owned()],
            },
        );
        scopes.insert(
            "narrow".to_owned(),
            ScopeConfig {
                patterns: vec!["builtin:read".to_owned()],
            },
        );
        let cfg = CapabilityScopesConfig {
            default_scope: "general".to_owned(),
            strict: false,
            pattern_strictness: PatternStrictness::Strict,
            scopes,
        };
        let inner = NullExecutor {
            defs: vec![null_def("shell"), null_def("read")],
        };
        let executor = build_scoped_executor(inner, &cfg).unwrap();
        // narrow scope should be registered
        let narrow_ids = executor.scope_for_task("narrow");
        assert!(narrow_ids.is_some());
        let ids = narrow_ids.unwrap();
        assert!(ids.contains(&"builtin:read".to_owned()));
    }
}
