// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::PathBuf;
use std::time::Duration;

use zeph_config::{ProviderName, SubAgentConfig, ThinkingEffort};

use super::SubAgentManager;
use super::SubAgentStatus;
use crate::def::SubAgentDef;
use crate::error::SubAgentError;
use crate::fleet::FleetSessionStatus;
use crate::hooks::HookAgentCtx;
use crate::hooks::fire_hooks;
use crate::state::SubAgentState;
use zeph_common::trust_level::{TranscriptTrustSchema, TurnContextTrust};

use crate::transcript::{TranscriptMeta, TranscriptWriter, sweep_old_transcripts};

/// How long [`SubAgentManager::collect`] waits for a task to end after it published its final
/// state.
const COLLECT_JOIN_TIMEOUT: Duration = Duration::from_secs(30);

/// What a resumable transcript ran with, returned by [`SubAgentManager::resume_target`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeTarget {
    /// Definition the original session used.
    pub def_name: String,
    /// Provider that served the original session; `None` for old sidecars.
    pub provider: Option<ProviderName>,
    /// Effort the original session ran with.
    pub effort: Option<ThinkingEffort>,
}

impl SubAgentManager {
    /// Collect the result from a completed sub-agent, removing it from the active set.
    ///
    /// Writes a final `TranscriptMeta` sidecar with the terminal state and turn count.
    ///
    /// # Errors
    ///
    /// Returns [`SubAgentError::NotFound`] if the task ID is unknown,
    /// [`SubAgentError::Spawn`] if the task panicked, or if it is still running after 30 s, in
    /// which case it is aborted.
    #[tracing::instrument(name = "subagent.manager.collect", skip_all, fields(task_id = task_id))]
    pub async fn collect(&mut self, task_id: &str) -> Result<String, SubAgentError> {
        let mut handle = self
            .take_agent(task_id)
            .ok_or_else(|| SubAgentError::NotFound(task_id.to_owned()))?;

        if !self.stop_hooks.is_empty() {
            let stop_hooks = self.stop_hooks.clone();
            let stop_env = HookAgentCtx::subagent(task_id, &handle.def.name).lifecycle_env();
            self.spawn_hook_task(async move {
                if let Err(e) = fire_hooks(&stop_hooks, &stop_env, None, None).await {
                    tracing::warn!(error = %e, "SubagentStop hook failed");
                }
            });
        }

        handle.grants_lock().revoke_all();

        // Flatten the outer `BlockingError` (panic/abort of the supervised task itself)
        // into `result` rather than propagating it with `?`: an early return here would
        // skip the fleet `mark_terminal` call and final `TranscriptMeta` write below,
        // leaving both stuck showing the agent as still active even though it has just
        // been removed from `self.agents` (issue #6408).
        // The bound sits here, not around `collect`: the agent is already removed, so dropping
        // this future would lose the terminal bookkeeping below.
        let result: Result<String, SubAgentError> = if let Some(jh) = handle.join_handle.take() {
            let abort = jh.abort_handle();
            match tokio::time::timeout(COLLECT_JOIN_TIMEOUT, jh.join()).await {
                Ok(Ok(inner)) => inner,
                Ok(Err(e)) => Err(SubAgentError::Spawn(e.to_string())),
                Err(_) => {
                    abort.abort();
                    Err(SubAgentError::Spawn(format!(
                        "sub-agent task did not end within {}s and was aborted",
                        COLLECT_JOIN_TIMEOUT.as_secs()
                    )))
                }
            }
        } else {
            Ok(String::new())
        };

        let final_state = {
            let status = handle.status_rx.borrow();
            if result.is_err() {
                SubAgentState::Failed
            } else if handle.state == SubAgentState::Canceled
                || status.state == SubAgentState::Canceled
            {
                SubAgentState::Canceled
            } else {
                SubAgentState::Completed
            }
        };

        if let Some(ref registry) = self.fleet_registry {
            let registry = std::sync::Arc::clone(registry);
            let tid = task_id.to_owned();
            let fleet_status = match final_state {
                SubAgentState::Failed => FleetSessionStatus::Failed,
                SubAgentState::Canceled => FleetSessionStatus::Cancelled,
                _ => FleetSessionStatus::Completed,
            };
            self.spawn_hook_task(async move {
                if let Err(e) = registry.mark_terminal(&tid, fleet_status).await {
                    tracing::warn!(error = %e, task_id = %tid, "fleet: mark_terminal failed");
                }
            });
        }

        if let Some(ref dir) = handle.transcript_dir.clone() {
            let turns_used = handle.status_rx.borrow().turns_used;
            let meta = TranscriptMeta {
                agent_id: task_id.to_owned(),
                agent_name: handle.def.name.clone(),
                def_name: handle.def.name.clone(),
                status: final_state,
                started_at: handle.started_at_str.clone(),
                finished_at: Some(crate::transcript::utc_now()),
                resumed_from: handle.resumed_from.clone(),
                turns_used,
                trust_schema: handle.trust_schema,
                inherited_trust: handle.inherited_trust,
                provider: handle.provider.clone(),
                effort: handle.def.effort,
            };
            if let Err(e) = TranscriptWriter::write_meta_async(dir, task_id, &meta).await {
                tracing::warn!(error = %e, task_id, "failed to write final transcript meta");
            }
        }

        result
    }

    /// Resolve the effective transcript directory from config or default.
    pub(crate) fn effective_transcript_dir(&self, config: &SubAgentConfig) -> PathBuf {
        if let Some(ref dir) = self.transcript_dir {
            dir.clone()
        } else if let Some(ref dir) = config.transcript_dir {
            dir.clone()
        } else {
            PathBuf::from(".zeph/subagents")
        }
    }

    /// Look up what a resumable transcript ran with, without spawning.
    ///
    /// Used by callers that need to resolve skills and the provider before calling
    /// `resume()`: the recorded provider and effort are reused for the resumed run.
    /// Offloads the blocking FS reads to a `spawn_blocking` thread.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::transcript::TranscriptReader::find_by_prefix`] and
    /// [`crate::transcript::TranscriptReader::load_meta`].
    pub async fn resume_target(
        &self,
        id_prefix: &str,
        config: &SubAgentConfig,
    ) -> Result<ResumeTarget, SubAgentError> {
        let dir = self.effective_transcript_dir(config);
        let id_prefix = id_prefix.to_owned();
        tokio::task::spawn_blocking(move || {
            let original_id =
                crate::transcript::TranscriptReader::find_by_prefix(&dir, &id_prefix)?;
            let meta = crate::transcript::TranscriptReader::load_meta(&dir, &original_id)?;
            Ok(ResumeTarget {
                def_name: meta.def_name,
                provider: meta.provider.map(ProviderName::from),
                effort: meta.effort,
            })
        })
        .await
        .map_err(|e| SubAgentError::Spawn(format!("spawn_blocking panicked: {e}")))?
    }

    /// Return a snapshot of all active sub-agent statuses.
    #[must_use]
    pub fn statuses(&self) -> Vec<(String, SubAgentStatus)> {
        self.agents
            .values()
            .map(|h| {
                let mut status = h.status_rx.borrow().clone();
                if h.state == SubAgentState::Canceled {
                    status.state = SubAgentState::Canceled;
                }
                (h.task_id.clone(), status)
            })
            .collect()
    }

    /// Returns whether the background task backing `task_id` has finished at the runtime
    /// level, independent of whether its `status_rx` channel ever published a terminal
    /// [`SubAgentState`].
    ///
    /// A code path that exits `run_agent_loop` without sending a terminal status first —
    /// most notably a panic — leaves `status_rx` stuck on the last observed state (typically
    /// `Working`) forever. Callers such as `collect_finished_subagents` in `zeph-core` use
    /// this as a defense-in-depth reap signal for that case (issue #6408).
    ///
    /// Returns `false` for an unknown `task_id` or a handle with no `join_handle` (already
    /// collected, or a test-constructed handle).
    #[must_use]
    pub fn is_task_finished(&self, task_id: &str) -> bool {
        self.agents
            .get(task_id)
            .and_then(|h| h.join_handle.as_ref())
            .is_some_and(zeph_common::task_supervisor::BlockingHandle::is_finished)
    }

    /// Whether the task backing `task_id` has not ended yet, so [`Self::collect`] would wait.
    ///
    /// A run publishes its final state before its task has saved the transcript and released its
    /// worktree. Returns `false` for an unknown `task_id` or a handle with no `join_handle`.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_subagent::SubAgentManager;
    ///
    /// assert!(!SubAgentManager::new(4).is_task_running("unknown"));
    /// ```
    #[must_use]
    pub fn is_task_running(&self, task_id: &str) -> bool {
        self.agents
            .get(task_id)
            .and_then(|h| h.join_handle.as_ref())
            .is_some_and(|join| !join.is_finished())
    }

    /// Return the definition for a specific agent by `task_id`.
    #[must_use]
    pub fn agents_def(&self, task_id: &str) -> Option<&SubAgentDef> {
        self.agents.get(task_id).map(|h| &h.def)
    }

    /// Return the transcript directory for a specific agent by `task_id`.
    #[must_use]
    pub fn agent_transcript_dir(&self, task_id: &str) -> Option<&std::path::Path> {
        self.agents
            .get(task_id)
            .and_then(|h| h.transcript_dir.as_deref())
    }

    /// Resolve the transcript file path for `agent_id` from `config`, independent of whether the
    /// agent's handle is still resident in this manager.
    ///
    /// Unlike [`Self::agent_transcript_dir`] (which only returns a path for agents still tracked
    /// in `self.agents`), this is safe to call after [`Self::collect`] has already removed the
    /// handle — the path is fully determined by `config` and `agent_id`, matching exactly what
    /// `handle.transcript_dir` held at spawn time (see the `handle_transcript_dir` construction
    /// in `manager/spawn.rs`).
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_config::SubAgentConfig;
    /// use zeph_subagent::SubAgentManager;
    ///
    /// let mgr = SubAgentManager::new(4);
    /// let config = SubAgentConfig::default();
    /// let path = mgr.transcript_path_for(&config, "task-123");
    /// assert!(path.ends_with("task-123.jsonl"));
    /// ```
    #[must_use]
    pub fn transcript_path_for(&self, config: &SubAgentConfig, agent_id: &str) -> PathBuf {
        self.effective_transcript_dir(config)
            .join(format!("{agent_id}.jsonl"))
    }

    /// Create a transcript writer if transcripts are enabled.
    ///
    /// All three blocking FS operations (sweep, file open, meta write) are offloaded via
    /// [`tokio::task::block_in_place`] on multi-thread runtimes so the Tokio executor
    /// thread is not stalled. Falls back to a direct call on `current_thread` runtimes
    /// (e.g. single-threaded unit tests) where `block_in_place` would panic.
    #[expect(
        clippy::too_many_arguments,
        reason = "These distinct spawn inputs are written together into one sidecar; a grouping type would only be built at the two call sites"
    )]
    pub(crate) fn create_transcript_writer(
        &mut self,
        config: &SubAgentConfig,
        task_id: &str,
        agent_name: &str,
        resumed_from: Option<&str>,
        trust_schema: TranscriptTrustSchema,
        inherited_trust: Option<TurnContextTrust>,
        provider: &str,
        effort: Option<ThinkingEffort>,
    ) -> Option<TranscriptWriter> {
        if !config.transcript_enabled {
            return None;
        }
        let dir = self.effective_transcript_dir(config);
        let max_files = self.transcript_max_files;
        let path = dir.join(format!("{task_id}.jsonl"));
        let meta = TranscriptMeta {
            agent_id: task_id.to_owned(),
            agent_name: agent_name.to_owned(),
            def_name: agent_name.to_owned(),
            status: SubAgentState::Submitted,
            started_at: crate::transcript::utc_now(),
            finished_at: None,
            resumed_from: resumed_from.map(str::to_owned),
            turns_used: 0,
            trust_schema,
            inherited_trust,
            provider: Some(provider.to_owned()),
            effort,
        };
        let task_id = task_id.to_owned();
        run_blocking(move || {
            if max_files > 0
                && let Err(e) = sweep_old_transcripts(&dir, max_files)
            {
                tracing::warn!(error = %e, "transcript sweep failed");
            }
            match TranscriptWriter::new(&path) {
                Ok(w) => {
                    if let Err(e) = TranscriptWriter::write_meta(&dir, &task_id, &meta) {
                        tracing::warn!(error = %e, "failed to write initial transcript meta");
                    }
                    Some(w)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to create transcript writer");
                    None
                }
            }
        })
    }
}

/// Run a blocking closure without stalling the Tokio executor.
///
/// On a multi-thread runtime, delegates to [`tokio::task::block_in_place`] so other
/// tasks can continue running while the blocking work executes. On a `current_thread`
/// runtime (unit tests, single-threaded entry points) calls the closure directly,
/// since there is no thread pool to offload to and `block_in_place` would panic.
fn run_blocking<T>(f: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}
