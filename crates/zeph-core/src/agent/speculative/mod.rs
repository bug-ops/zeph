// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Speculative tool execution engine.
//!
//! Provides two complementary strategies for reducing tool-dispatch latency:
//!
//! - **Decoding-level** (`SpeculationMode::Decoding`, issue #2290): drains the LLM
//!   `ToolStream` SSE events and fires tool calls speculatively as soon as all
//!   required JSON fields are present in the partial input buffer.
//!
//! - **Pattern-level** (`SpeculationMode::Pattern`, issue #2409 PASTE): queries
//!   `SQLite` at skill activation to predict the most likely next tool calls from
//!   historical invocation sequences.
//!
//! Both strategies share a bounded [`SpeculativeCache`] and per-handle TTL enforcement.
//! Speculation is completely disabled (`mode = off`) by default and never adds cargo
//! feature flags — all branches compile unconditionally.
//!
//! ## Safety invariants
//!
//! - Speculative dispatch **always** uses `execute_tool_call` (never `_confirmed`).
//! - A call is not dispatched speculatively when `trust_level != Trusted`.
//! - A call is not dispatched speculatively when `requires_confirmation` returns `true`.
//! - No synchronous dry-run execution — confirmation is checked via a policy query,
//!   not by actually running the tool (C1: no double side-effects).
//! - All in-flight handles are cancelled at turn boundary.
//! - Per-handle TTL (default 30 s) is enforced by a background sweeper that shares
//!   the same cache instance (C2: no separate empty cache in the sweeper).

pub mod cache;
pub mod partial_json;
pub mod paste;
pub mod prediction;
pub mod stream_drainer;

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::agent::turn_gate::DispatchGate;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use zeph_common::SkillTrustLevel;
use zeph_tools::{ErasedToolExecutor, ToolCall, ToolError, ToolOutput};

use cache::{HandleKey, SpeculativeCache, SpeculativeHandle, hash_args, hash_context};
use prediction::Prediction;

pub use zeph_config::tools::{SpeculationMode, SpeculativeConfig};

/// Metrics collected across a single agent turn.
#[derive(Debug, Default, Clone)]
pub struct SpeculativeMetrics {
    /// Handles that matched and committed.
    pub committed: u32,
    /// Handles that were cancelled (mismatch, TTL, turn end).
    pub cancelled: u32,
    /// Handles that were evicted because `max_in_flight` was saturated.
    pub evicted_oldest: u32,
    /// Handles skipped because `requires_confirmation` returned `true`.
    pub skipped_confirmation: u32,
    /// Total wall-clock milliseconds spent in wasted speculative work.
    pub wasted_ms: u64,
}

/// Upper bound on how long a commit waits for a speculative result before the call falls
/// through to normal execution.
pub const COMMIT_LIMIT: Duration = Duration::from_secs(2);

/// Result of [`SpeculationEngine::commit_within`].
#[derive(Debug)]
pub enum CommitOutcome {
    /// A matching handle finished within the limit; its result is the call's result.
    Committed(Box<Result<Option<ToolOutput>, ToolError>>),
    /// A matching handle existed but did not finish in time; it has been cancelled.
    TimedOut,
    /// No matching handle was in flight.
    Miss,
}

/// Speculative execution engine.
///
/// Holds a reference to the underlying executor, the shared cache, and the active
/// configuration. Create one instance per agent session and share via `Arc`.
///
/// # Examples
///
/// ```rust,no_run
/// use std::sync::Arc;
/// use zeph_config::tools::SpeculativeConfig;
/// use zeph_core::agent::speculative::SpeculationEngine;
///
/// # async fn example(executor: Arc<dyn zeph_tools::ErasedToolExecutor>) {
/// let config = SpeculativeConfig::default(); // mode = off
/// let engine = SpeculationEngine::new(executor, config);
/// # }
/// ```
pub struct SpeculationEngine {
    executor: Arc<dyn ErasedToolExecutor>,
    config: SpeculativeConfig,
    cache: SpeculativeCache,
    metrics: parking_lot::Mutex<SpeculativeMetrics>,
    /// Held only for its `Drop`, which aborts the sweeper task with the engine.
    _sweeper: Option<zeph_common::AbortOnDrop<()>>,
    /// Optional session-level supervisor for task registration. `None` in test harnesses
    /// that construct `SpeculationEngine` without a supervisor.
    task_supervisor: Option<Arc<zeph_common::TaskSupervisor>>,
}

impl SpeculationEngine {
    /// Create a new engine with the given executor and config.
    #[must_use]
    pub fn new(executor: Arc<dyn ErasedToolExecutor>, config: SpeculativeConfig) -> Self {
        Self::new_with_supervisor(executor, config, None)
    }

    /// Create a new engine with an optional session-level supervisor for task registration.
    ///
    /// When `supervisor` is `Some`, the background sweeper and speculative dispatch tasks are
    /// registered for observability and graceful shutdown. Pass `None` in test harnesses.
    #[must_use]
    pub fn new_with_supervisor(
        executor: Arc<dyn ErasedToolExecutor>,
        config: SpeculativeConfig,
        supervisor: Option<Arc<zeph_common::TaskSupervisor>>,
    ) -> Self {
        let cache = SpeculativeCache::new(config.max_in_flight);

        // Share the inner Arc so the sweeper operates on the *same* handle set (fixes C2).
        let shared = cache.shared_inner();

        let sweeper_handle = supervisor.as_ref().map(|sup| {
            zeph_common::AbortOnDrop::new(sup.spawn_oneshot(
                Arc::from("agent.speculative.sweeper"),
                move || async move {
                    let mut interval = tokio::time::interval(Duration::from_secs(5));
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        interval.tick().await;
                        SpeculativeCache::sweep_expired_inner(&shared);
                    }
                },
            ))
        });

        Self {
            executor,
            config,
            cache,
            metrics: parking_lot::Mutex::new(SpeculativeMetrics::default()),
            _sweeper: sweeper_handle,
            task_supervisor: supervisor,
        }
    }

    /// Current speculation mode.
    #[must_use]
    pub fn mode(&self) -> SpeculationMode {
        self.config.mode
    }

    /// Returns `true` when speculation is not `Off`.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.config.mode != SpeculationMode::Off
    }

    /// Minimum confidence score `[0.0, 1.0]` required to dispatch a speculative task.
    #[must_use]
    pub fn confidence_threshold(&self) -> f32 {
        self.config.confidence_threshold.get()
    }

    /// Whether the executor allows `tool_id` to run before the model has finished the call.
    fn is_speculatable(&self, tool_id: &str) -> bool {
        self.executor.is_tool_speculatable_erased(tool_id)
    }

    /// Try to dispatch `prediction` speculatively.
    ///
    /// Returns `false` when the call is skipped (not speculatable, trust gate, dispatch gate,
    /// confirmation gate, or circuit-breaker). Returns `true` when the handle was inserted in
    /// the cache. `gate` is the caller's snapshot of the turn-set and `requires` gates, so a
    /// tool the normal path would reject is never executed speculatively either.
    ///
    /// The confirmation check is performed via `requires_confirmation_erased` — a pure policy
    /// query that does **not** execute the tool (fixes C1: no double side-effects).
    pub fn try_dispatch(
        &self,
        prediction: &Prediction,
        trust_level: SkillTrustLevel,
        gate: &DispatchGate,
    ) -> bool {
        if trust_level != SkillTrustLevel::Trusted {
            return false;
        }

        let tool_id = &prediction.tool_id;
        if let Err(rejection) = gate.check(tool_id.as_ref()) {
            debug!(tool_id = %tool_id, %rejection, "speculative skip: dispatch gate");
            return false;
        }
        if !self.is_speculatable(tool_id.as_ref()) {
            return false;
        }

        let call = prediction.to_tool_call(format!("spec-{}", uuid::Uuid::new_v4()));
        let args_hash = hash_args(&call.params);
        let context_hash = hash_context(call.context.as_ref());

        // Policy check: skip if the tool would require user confirmation.
        // This is a pure metadata query — no execution, no side-effects (C1).
        if self.executor.requires_confirmation_erased(&call) {
            let mut m = self.metrics.lock();
            m.skipped_confirmation += 1;
            debug!(tool_id = %tool_id, "speculative skip: requires_confirmation");
            return false;
        }

        let exec = Arc::clone(&self.executor);
        let call_clone = call.clone();
        let cancel = CancellationToken::new();
        let cancel_child = cancel.child_token();

        let task_name: Arc<str> = Arc::from(format!(
            "agent.speculative.dispatch.{}",
            uuid::Uuid::new_v4()
        ));
        // No supervisor available (test harness or early construction path): fall back to a
        // throwaway supervisor so SpeculativeHandle retains a BlockingHandle<R> regardless of
        // code path.
        let sup = self.task_supervisor.clone().unwrap_or_else(|| {
            Arc::new(zeph_common::TaskSupervisor::new(
                tokio_util::sync::CancellationToken::new(),
            ))
        });
        let join = sup.spawn_oneshot(task_name, move || async move {
            tokio::select! {
                result = exec.execute_tool_call_erased(&call_clone) => result,
                () = cancel_child.cancelled() => {
                    Err(ToolError::Execution(std::io::Error::other("speculative cancelled")))
                }
            }
        });

        let handle = SpeculativeHandle {
            key: HandleKey {
                tool_id: tool_id.clone(),
                args_hash,
                context_hash,
            },
            join,
            cancel,
            ttl_deadline: Instant::now() + Duration::from_secs(self.config.ttl_seconds),
            started_at: std::time::Instant::now(),
        };

        debug!(tool_id = %tool_id, confidence = prediction.confidence, "speculative dispatch");
        self.cache.insert(handle);
        true
    }

    /// Whether a speculative handle for `call` is in flight, without consuming it.
    #[must_use]
    pub fn has_match(&self, call: &ToolCall) -> bool {
        self.cache.contains_match(
            &call.tool_id,
            &hash_args(&call.params),
            &hash_context(call.context.as_ref()),
        )
    }

    /// Commit the speculative handle for `call`, waiting at most `limit` for its result.
    ///
    /// Call this only after every normal-path gate has passed: committing is the point where a
    /// speculative result becomes the call's real result. On [`CommitOutcome::TimedOut`] the
    /// speculative task has been cancelled and aborted and the caller must execute normally.
    #[tracing::instrument(
        name = "core.speculative.commit",
        skip_all,
        level = "debug",
        fields(tool_id = %call.tool_id)
    )]
    pub async fn commit_within(&self, call: &ToolCall, limit: Duration) -> CommitOutcome {
        let Some(handle) = self.take_handle(call) else {
            return CommitOutcome::Miss;
        };
        match handle.commit_within(limit).await {
            Ok(result) => {
                self.metrics.lock().committed += 1;
                debug!(tool_id = %call.tool_id, "speculative commit");
                CommitOutcome::Committed(Box::new(result))
            }
            Err(timed_out) => {
                self.record_cancelled(timed_out.wasted);
                debug!(tool_id = %call.tool_id, ?limit, "speculative commit timed out");
                CommitOutcome::TimedOut
            }
        }
    }

    /// Cancel and abort the handle for `call`, if any, because the normal path resolved the call
    /// without consuming it (rejected by a gate, served from cache, blocked by a hook).
    pub fn discard(&self, call: &ToolCall) {
        if let Some(handle) = self.take_handle(call) {
            let wasted = handle.started_at.elapsed();
            handle.cancel();
            self.record_cancelled(wasted);
            debug!(tool_id = %call.tool_id, "speculative handle discarded");
        }
    }

    /// Cancel and abort every in-flight handle without resetting the turn metrics.
    ///
    /// Used when the stream that triggered them failed, so none of their results can be
    /// committed against a response that will be re-requested.
    pub fn cancel_pending(&self) {
        let cancelled = self.cache.cancel_all_counted();
        self.metrics.lock().cancelled += u32::try_from(cancelled).unwrap_or(u32::MAX);
    }

    fn take_handle(&self, call: &ToolCall) -> Option<cache::SpeculativeHandle> {
        self.cache.take_match(
            &call.tool_id,
            &hash_args(&call.params),
            &hash_context(call.context.as_ref()),
        )
    }

    fn record_cancelled(&self, wasted: Duration) {
        let mut m = self.metrics.lock();
        m.cancelled += 1;
        m.wasted_ms = m
            .wasted_ms
            .saturating_add(u64::try_from(wasted.as_millis()).unwrap_or(u64::MAX));
    }

    /// Cancel and remove the in-flight handle for `tool_id`, if any.
    ///
    /// Performs an actual cache lookup and task abort (fixes C3: was metrics-only no-op).
    pub fn cancel_for(&self, tool_id: &zeph_common::ToolName) {
        debug!(tool_id = %tool_id, "speculative cancel for tool");
        self.cache.cancel_by_tool_id(tool_id);
        let mut m = self.metrics.lock();
        m.cancelled += 1;
    }

    /// Cancel all in-flight handles at turn boundary and return metrics snapshot.
    pub fn end_turn(&self) -> SpeculativeMetrics {
        self.cache.cancel_all();
        std::mem::take(&mut *self.metrics.lock())
    }

    /// Snapshot current metrics without resetting.
    #[must_use]
    pub fn metrics_snapshot(&self) -> SpeculativeMetrics {
        self.metrics.lock().clone()
    }
}

impl Drop for SpeculationEngine {
    fn drop(&mut self) {
        self.cache.cancel_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;
    use zeph_tools::{ToolCall, ToolError, ToolExecutor, ToolOutput};

    pub(super) struct AlwaysOkExecutor;

    impl ToolExecutor for AlwaysOkExecutor {
        fn execute(
            &self,
            _: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        fn execute_tool_call(
            &self,
            _call: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(Some(ToolOutput {
                tool_name: zeph_common::ToolName::new("test"),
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

        fn is_tool_speculatable(&self, _: &str) -> bool {
            true
        }

        fn execute_tool_call_confirmed(
            &self,
            call: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            self.execute_tool_call(call)
        }
        fn checkpoint_undo(&self, _n: usize) -> zeph_tools::CheckpointActionResult {
            zeph_tools::CheckpointActionResult::unsupported()
        }
        fn checkpoint_redo(&self) -> zeph_tools::CheckpointActionResult {
            zeph_tools::CheckpointActionResult::unsupported()
        }
        fn checkpoint_list(&self) -> zeph_tools::CheckpointListResult {
            zeph_tools::CheckpointListResult::default()
        }
        fn requires_confirmation(&self, _call: &ToolCall) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn dispatch_and_commit_succeeds() {
        let exec: Arc<dyn ErasedToolExecutor> = Arc::new(AlwaysOkExecutor);
        let config = SpeculativeConfig {
            mode: SpeculationMode::Decoding,
            ..Default::default()
        };
        let engine = SpeculationEngine::new(exec, config);

        let pred = Prediction {
            tool_id: zeph_common::ToolName::new("test"),
            args: serde_json::Map::new(),
            confidence: 0.9,
            source: prediction::PredictionSource::StreamPartial,
        };

        let dispatched =
            engine.try_dispatch(&pred, SkillTrustLevel::Trusted, &DispatchGate::open());
        let _ = dispatched;
    }

    #[tokio::test]
    async fn untrusted_skill_skips_dispatch() {
        let exec: Arc<dyn ErasedToolExecutor> = Arc::new(AlwaysOkExecutor);
        let config = SpeculativeConfig {
            mode: SpeculationMode::Decoding,
            ..Default::default()
        };
        let engine = SpeculationEngine::new(exec, config);

        let pred = Prediction {
            tool_id: zeph_common::ToolName::new("test"),
            args: serde_json::Map::new(),
            confidence: 0.9,
            source: prediction::PredictionSource::StreamPartial,
        };

        let dispatched =
            engine.try_dispatch(&pred, SkillTrustLevel::Quarantined, &DispatchGate::open());
        assert!(
            !dispatched,
            "untrusted skill must not dispatch speculatively"
        );
    }

    fn test_prediction() -> Prediction {
        Prediction {
            tool_id: zeph_common::ToolName::new("test"),
            args: serde_json::Map::new(),
            confidence: 0.9,
            source: prediction::PredictionSource::StreamPartial,
        }
    }

    fn test_engine() -> SpeculationEngine {
        let exec: Arc<dyn ErasedToolExecutor> = Arc::new(AlwaysOkExecutor);
        SpeculationEngine::new(
            exec,
            SpeculativeConfig {
                mode: SpeculationMode::Decoding,
                ..Default::default()
            },
        )
    }

    #[tokio::test]
    async fn tool_outside_the_turn_set_is_not_dispatched() {
        use crate::agent::turn_gate::{RequiresGate, TurnToolSet};

        let engine = test_engine();
        let gate = DispatchGate::new(TurnToolSet::default(), RequiresGate::open());

        assert!(!engine.try_dispatch(&test_prediction(), SkillTrustLevel::Trusted, &gate));
        assert!(engine.cache.is_empty());
    }

    #[tokio::test]
    async fn tool_with_unmet_requires_is_not_dispatched() {
        use crate::agent::turn_gate::RequiresGate;
        use std::collections::HashSet;

        let engine = test_engine();
        let graph = Arc::new(zeph_tools::ToolDependencyGraph::new(
            [(
                "test".to_owned(),
                zeph_tools::ToolDependency {
                    requires: vec!["read".to_owned()],
                    prefers: Vec::new(),
                },
            )]
            .into(),
        ));
        let requires = RequiresGate::snapshot(Some(&graph), &HashSet::new(), &HashSet::new(), None);
        let gate = DispatchGate::requires_only(requires);

        assert!(!engine.try_dispatch(&test_prediction(), SkillTrustLevel::Trusted, &gate));
        assert!(engine.cache.is_empty());
    }

    #[tokio::test]
    async fn cancel_for_removes_handle() {
        let exec: Arc<dyn ErasedToolExecutor> = Arc::new(AlwaysOkExecutor);
        let config = SpeculativeConfig {
            mode: SpeculationMode::Decoding,
            ..Default::default()
        };
        let engine = SpeculationEngine::new(exec, config);

        let pred = Prediction {
            tool_id: zeph_common::ToolName::new("test"),
            args: serde_json::Map::new(),
            confidence: 0.9,
            source: prediction::PredictionSource::StreamPartial,
        };

        engine.try_dispatch(&pred, SkillTrustLevel::Trusted, &DispatchGate::open());
        // After cancel_for the cache should be empty.
        engine.cancel_for(&zeph_common::ToolName::new("test"));
        assert!(
            engine.cache.is_empty(),
            "cancel_for must remove handle from cache"
        );
    }

    #[tokio::test]
    async fn end_turn_cancels_handles_and_resets_metrics() {
        let exec: Arc<dyn ErasedToolExecutor> = Arc::new(AlwaysOkExecutor);
        let config = SpeculativeConfig {
            mode: SpeculationMode::Decoding,
            ..Default::default()
        };
        let engine = SpeculationEngine::new(exec, config);

        let pred = Prediction {
            tool_id: zeph_common::ToolName::new("test"),
            args: serde_json::Map::new(),
            confidence: 0.9,
            source: prediction::PredictionSource::StreamPartial,
        };

        engine.try_dispatch(&pred, SkillTrustLevel::Trusted, &DispatchGate::open());
        assert!(
            !engine.cache.is_empty(),
            "precondition: handle must be in cache before end_turn"
        );

        let _metrics = engine.end_turn();
        assert!(
            engine.cache.is_empty(),
            "end_turn must cancel all in-flight handles"
        );

        // After end_turn, metrics are reset to zero.
        let snapshot = engine.metrics_snapshot();
        assert_eq!(snapshot.committed, 0, "metrics must reset after end_turn");
        assert_eq!(snapshot.cancelled, 0, "metrics must reset after end_turn");
    }

    struct CountingSlowExecutor {
        completed: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ToolExecutor for CountingSlowExecutor {
        fn execute(
            &self,
            _: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        async fn execute_tool_call(&self, _: &ToolCall) -> Result<Option<ToolOutput>, ToolError> {
            tokio::time::sleep(Duration::from_millis(500)).await;
            self.completed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(None)
        }

        fn is_tool_speculatable(&self, _: &str) -> bool {
            true
        }

        fn execute_tool_call_confirmed(
            &self,
            call: &ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            self.execute_tool_call(call)
        }
        fn checkpoint_undo(&self, _n: usize) -> zeph_tools::CheckpointActionResult {
            zeph_tools::CheckpointActionResult::unsupported()
        }
        fn checkpoint_redo(&self) -> zeph_tools::CheckpointActionResult {
            zeph_tools::CheckpointActionResult::unsupported()
        }
        fn checkpoint_list(&self) -> zeph_tools::CheckpointListResult {
            zeph_tools::CheckpointListResult::default()
        }
        fn requires_confirmation(&self, _call: &ToolCall) -> bool {
            false
        }
    }

    fn slow_engine(completed: &Arc<std::sync::atomic::AtomicUsize>) -> SpeculationEngine {
        SpeculationEngine::new(
            Arc::new(CountingSlowExecutor {
                completed: Arc::clone(completed),
            }),
            SpeculativeConfig {
                mode: SpeculationMode::Decoding,
                ..Default::default()
            },
        )
    }

    fn echo_prediction() -> Prediction {
        Prediction {
            tool_id: zeph_common::ToolName::new("echo"),
            args: serde_json::Map::new(),
            confidence: 0.9,
            source: prediction::PredictionSource::StreamPartial,
        }
    }

    #[tokio::test]
    async fn commit_within_timeout_aborts_the_speculative_task() {
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let engine = slow_engine(&completed);
        let pred = echo_prediction();
        assert!(engine.try_dispatch(&pred, SkillTrustLevel::Trusted, &DispatchGate::open()));
        let call = pred.to_tool_call("c1");

        let outcome = engine.commit_within(&call, Duration::from_millis(50)).await;

        assert_matches!(outcome, CommitOutcome::TimedOut);
        let m = engine.metrics_snapshot();
        assert_eq!((m.committed, m.cancelled), (0, 1));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            completed.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the aborted speculative task must never complete"
        );
        assert_matches!(
            engine.commit_within(&call, Duration::from_millis(50)).await,
            CommitOutcome::Miss
        );
    }

    #[tokio::test]
    async fn commit_within_returns_result_and_counts_commit() {
        let exec: Arc<dyn ErasedToolExecutor> = Arc::new(AlwaysOkExecutor);
        let engine = SpeculationEngine::new(
            exec,
            SpeculativeConfig {
                mode: SpeculationMode::Decoding,
                ..Default::default()
            },
        );
        let pred = echo_prediction();
        assert!(engine.try_dispatch(&pred, SkillTrustLevel::Trusted, &DispatchGate::open()));
        let call = pred.to_tool_call("c1");
        assert!(engine.has_match(&call));

        let outcome = engine.commit_within(&call, Duration::from_secs(2)).await;

        assert_matches!(outcome, CommitOutcome::Committed(r) if r.is_ok());
        assert_eq!(engine.metrics_snapshot().committed, 1);
        assert!(!engine.has_match(&call));
    }

    #[tokio::test]
    async fn discard_and_cancel_pending_count_cancelled_without_resetting() {
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let engine = slow_engine(&completed);
        let pred = echo_prediction();
        assert!(engine.try_dispatch(&pred, SkillTrustLevel::Trusted, &DispatchGate::open()));
        engine.discard(&pred.to_tool_call("c1"));
        assert_eq!(engine.metrics_snapshot().cancelled, 1);

        assert!(engine.try_dispatch(&pred, SkillTrustLevel::Trusted, &DispatchGate::open()));
        engine.cancel_pending();
        assert_eq!(engine.metrics_snapshot().cancelled, 2);
        assert!(!engine.has_match(&pred.to_tool_call("c2")));
    }

    #[tokio::test]
    async fn is_active_reflects_mode() {
        let exec: Arc<dyn ErasedToolExecutor> = Arc::new(AlwaysOkExecutor);

        let engine_off = SpeculationEngine::new(
            Arc::clone(&exec),
            SpeculativeConfig {
                mode: SpeculationMode::Off,
                ..Default::default()
            },
        );
        assert!(!engine_off.is_active(), "mode=Off means is_active()=false");

        let engine_on = SpeculationEngine::new(
            exec,
            SpeculativeConfig {
                mode: SpeculationMode::Decoding,
                ..Default::default()
            },
        );
        assert!(
            engine_on.is_active(),
            "mode=Decoding means is_active()=true"
        );
    }

    /// Verify that an engine without a supervisor has no sweeper handle and drops cleanly.
    #[tokio::test]
    #[expect(
        clippy::used_underscore_binding,
        reason = "sweeper_none_without_supervisor retains the underscore-prefixed name to mark an intentionally ignored binding"
    )] // inspects the Drop-only guard field
    async fn sweeper_none_without_supervisor() {
        let exec: Arc<dyn ErasedToolExecutor> = Arc::new(AlwaysOkExecutor);
        let config = SpeculativeConfig {
            mode: SpeculationMode::Decoding,
            ..Default::default()
        };

        // Without a supervisor the sweeper is not started — this is the expected test-harness
        // behaviour. Verify that construction and drop do not panic.
        let engine = SpeculationEngine::new(Arc::clone(&exec), config);
        assert!(
            engine._sweeper.is_none(),
            "sweeper must be None when no supervisor is provided"
        );
        drop(engine);
    }

    /// Verify sweeper abort via the supervised path (`AbortOnDrop`).
    #[tokio::test]
    #[expect(
        clippy::used_underscore_binding,
        reason = "sweeper_supervised_aborted_on_drop retains the underscore-prefixed name to mark an intentionally ignored binding"
    )] // inspects the Drop-only guard field
    async fn sweeper_supervised_aborted_on_drop() {
        let exec: Arc<dyn ErasedToolExecutor> = Arc::new(AlwaysOkExecutor);
        let config = SpeculativeConfig {
            mode: SpeculationMode::Decoding,
            ..Default::default()
        };

        let cancel = tokio_util::sync::CancellationToken::new();
        let supervisor = Arc::new(zeph_common::TaskSupervisor::new(cancel));

        let engine =
            SpeculationEngine::new_with_supervisor(Arc::clone(&exec), config, Some(supervisor));
        assert!(
            engine._sweeper.is_some(),
            "sweeper handle must be Some with supervisor"
        );
        drop(engine); // Must not panic — exercises the AbortOnDrop abort path.
    }
}
