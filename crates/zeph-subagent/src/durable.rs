// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Durable promise adapter for subagent spawn/await (spec-064 §P4, INV-9, FR-DE-05).
//!
//! This module is a thin Layer-2 adapter. It wires the parent's [`DurableContext`] promise
//! lifecycle to the subagent spawn/collect path. Domain meaning ("subagent result") lives here;
//! the cryptographic and journaling mechanics live in `zeph-durable` (Layer 0).
//!
//! # Keyed promises
//!
//! A resumed agent turn does not re-run past turns, so a spawn is identified by *what it asks for*
//! (agent, prompt, spawn overrides) through [`DurableContext::promise_keyed`], not by program
//! position. A child that finished but whose result was never delivered is replayed to the next
//! identical spawn; every delivery claims the promise, so a delivered result is never replayed.
//!
//! # Scope boundary
//!
//! A child that was still running when its parent crashed cannot be re-attached to. Only the
//! BLAKE3 hash of the resolver token is persisted (INV-9), so a restarted parent cannot re-mint a
//! token for the in-flight child's promise. Such a spawn starts a new child. The general
//! crash-recovery gap is declared out of v1 scope in spec §862 and §1226.
//!
//! # INV-9 channel rule
//!
//! The [`DurableResolverSeat`] (holding the backend handle + token) is carried through a new
//! field on `SpawnContext::durable_resolver`. It is handed to the spawned background task only.
//! It MUST NOT be accessible from the child's tool executor or LLM surface at any point.
//!
//! # Gate pattern
//!
//! The gate check lives at the call site in `zeph-core` (where `DurableConfig` and the parent
//! `DurableContext` are available). When `durable.enabled && durable.subagent`, the call site
//! calls [`make_durable_promise`] and acts on the returned [`DurableSpawn`]:
//!
//! 1. [`DurableSpawn::Fresh`]: it places the seat in
//!    [`crate::manager::SpawnContext::durable_resolver`] before spawning, so the child resolves
//!    the promise on exit via [`resolve_durable_promise`], and claims the promise when the result
//!    is delivered.
//! 2. [`DurableSpawn::Replay`]: it delivers the journaled [`SubagentResult`], claims the promise,
//!    and does not spawn.
//!
//! When `durable.enabled && durable.subagent` is `false`, `SpawnContext::durable_resolver` stays
//! `None` and the plain `spawn`/`collect` path runs byte-identically to today (opt-in, zero
//! overhead when disabled).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use zeph_durable::{
    DurableContext, DurableError, DurableHandle, DurablePromise, KeyedPromise, PromiseId,
};
use zeroize::Zeroizing;

use crate::command::SpawnOverrides;
use crate::error::SubAgentError;
use crate::state::SubAgentState;

/// Token length mirrors `zeph_durable::promise::RESOLVER_TOKEN_LEN` (32 bytes).
const RESOLVER_TOKEN_LEN: usize = 32;

/// The payload stored in the durable promise for a subagent's terminal result.
///
/// Carries both the success and failure cases so a resumed parent can reconstruct the
/// exact control outcome (spec reconciliation: §884 — live run and replay must diverge on
/// neither the output nor the error path).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentResult {
    /// The task ID assigned at spawn time, for correlation.
    pub task_id: String,
    /// Terminal output text on success (`Completed` state). Empty when `error` is `Some`.
    pub output: String,
    /// Error detail on failure or cancellation (`Failed`/`Canceled` state).
    pub error: Option<String>,
    /// Terminal lifecycle state of the subagent.
    pub state: SubAgentState,
}

impl SubagentResult {
    /// Build a successful result from the agent loop's output string.
    #[must_use]
    pub fn ok(task_id: impl Into<String>, output: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            output: output.into(),
            error: None,
            state: SubAgentState::Completed,
        }
    }

    /// Build a failed result carrying the error reason so replay can reconstruct the same outcome.
    #[must_use]
    pub fn err(task_id: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            output: String::new(),
            error: Some(error.into()),
            state: SubAgentState::Failed,
        }
    }
}

/// The out-of-band resolver seat carried from parent to child background task (INV-9).
///
/// Held exclusively inside the spawned background task; never reachable from the child's
/// tool executor or LLM surface. `Zeroizing` ensures the raw token bytes are wiped on drop.
pub struct DurableResolverSeat {
    /// Shared backend handle — cheap clone, used only to call `resolve`.
    pub handle: Arc<DurableHandle>,
    /// Promise identifier of the spawn this seat resolves.
    pub promise_id: PromiseId,
    /// The raw 32-byte resolver token (zeroized on drop, never stored).
    pub token: Zeroizing<[u8; RESOLVER_TOKEN_LEN]>,
}

/// How a durable sub-agent spawn proceeds.
///
/// # Examples
///
/// ```no_run
/// use zeph_subagent::DurableSpawn;
///
/// # fn handle(spawn: DurableSpawn) {
/// match spawn {
///     DurableSpawn::Fresh { seat, .. } => println!("spawn a child for {:?}", seat.promise_id),
///     DurableSpawn::Replay { result, .. } => println!("deliver {}", result.output),
/// }
/// # }
/// ```
pub enum DurableSpawn {
    /// Spawn the child and hand it `seat`.
    Fresh {
        /// The child's promise, awaitable through [`await_durable_subagent`].
        promise: DurablePromise<SubagentResult>,
        /// The resolver capability for the child's background task.
        seat: DurableResolverSeat,
        /// An earlier identical spawn never resolved, so its side effects may be repeated.
        unresolved_earlier: bool,
    },
    /// An identical spawn already finished but its result never reached the user.
    Replay {
        /// The promise to claim once the result is delivered.
        promise_id: PromiseId,
        /// The journaled result of the finished child.
        result: SubagentResult,
    },
}

/// Open the durable promise for a spawn of `agent` with `prompt` and `overrides`.
///
/// `is_held` reports the promises of runs this process still owns, so two identical spawns in one
/// process get their own children. See [`DurableContext::promise_keyed`] for the matching rules.
///
/// # Errors
///
/// Propagates [`DurableError`] if the promise row cannot be read, inserted, or decoded.
///
/// # Examples
///
/// ```no_run
/// use zeph_subagent::{DurableSpawn, SpawnOverrides, make_durable_promise};
///
/// # async fn run(ctx: &zeph_durable::DurableContext) -> Result<(), zeph_durable::DurableError> {
/// let overrides = SpawnOverrides::default();
/// let spawn = make_durable_promise(ctx, "reviewer", "review it", &overrides, |_| false).await?;
/// if let DurableSpawn::Replay { promise_id, result } = spawn {
///     println!("{}", result.output);
///     ctx.claim_promise_notification(promise_id).await?;
/// }
/// # Ok(()) }
/// ```
pub async fn make_durable_promise(
    ctx: &DurableContext,
    agent: &str,
    prompt: &str,
    overrides: &SpawnOverrides,
    is_held: impl Fn(PromiseId) -> bool + Send,
) -> Result<DurableSpawn, DurableError> {
    let key = serde_json::to_vec(&(
        agent,
        prompt,
        overrides
            .provider
            .as_ref()
            .map(zeph_common::ProviderName::as_str),
        overrides.effort,
    ))
    .map_err(|_| DurableError::Decode {
        context: "sub-agent spawn key",
    })?;
    Ok(match ctx.promise_keyed(&key, is_held).await? {
        KeyedPromise::Created {
            promise,
            resolver_token,
            unresolved_earlier,
        } => DurableSpawn::Fresh {
            seat: DurableResolverSeat {
                handle: Arc::new(ctx.resolver_handle()),
                promise_id: promise.id(),
                token: resolver_token,
            },
            promise,
            unresolved_earlier,
        },
        KeyedPromise::Undelivered { id, value } => DurableSpawn::Replay {
            promise_id: id,
            result: value,
        },
    })
}

/// Await a durable promise for a subagent result, with an adapter-level tracing span.
///
/// On a fresh run this parks (in-process notify or poll) until the child's background task
/// calls [`resolve_durable_promise`]. On a resumed parent it returns the journaled
/// `SubagentResult` immediately if the child already resolved (spec §1038). In either case,
/// replay is transparent to the caller.
///
/// # Errors
///
/// Propagates [`DurableError`] if the promise row is missing (pruned) or the payload cannot
/// be decoded.
pub async fn await_durable_subagent(
    ctx: &DurableContext,
    execution_id: zeph_durable::ExecutionId,
    promise: DurablePromise<SubagentResult>,
) -> Result<SubagentResult, SubAgentError> {
    let promise_id = promise.id();
    let exec_uuid = execution_id.as_uuid();
    let span = tracing::info_span!(
        "subagent.durable.await",
        execution_id = %exec_uuid,
        promise_id = %promise_id.as_uuid(),
    );
    async move {
        ctx.await_promise(promise)
            .await
            .map_err(|e| SubAgentError::Durable(e.to_string()))
    }
    .instrument(span)
    .await
}

/// Called from the child's background task after the agent loop terminates.
///
/// Builds a [`SubagentResult`] from the loop's terminal outcome and resolves the promise via
/// [`DurableHandle::resolve`]. On a wrong token or missing promise row the error is logged at
/// `warn` level and swallowed — the child has already finished and cannot retry.
///
/// The INV-9 channel rule is enforced by the caller: `seat` must be consumed here and never
/// forwarded to any tool executor or LLM surface. The caller must not call this for a cancelled
/// run, whose output is partial: a resolved promise is replayed to the next identical spawn.
#[tracing::instrument(
    name = "subagent.durable.resolve",
    skip(seat, loop_result),
    fields(promise_id = %seat.promise_id.as_uuid())
)]
pub async fn resolve_durable_promise(
    seat: DurableResolverSeat,
    task_id: &str,
    loop_result: &Result<String, SubAgentError>,
) {
    let result = match loop_result {
        Ok(output) => SubagentResult::ok(task_id, output.as_str()),
        Err(e) => SubagentResult::err(task_id, e.to_string()),
    };
    if let Err(e) = seat
        .handle
        .resolve(seat.promise_id, &seat.token, result)
        .await
    {
        tracing::warn!(
            task_id,
            promise_id = %seat.promise_id.as_uuid(),
            error = %e,
            "durable: failed to resolve subagent promise — child result lost for durable replay"
        );
    }
}

// Bring `Instrument` trait into scope for `.instrument(span)`.
use tracing::Instrument as _;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_result_ok_fields() {
        let r = SubagentResult::ok("t1", "hello");
        assert_eq!(r.task_id, "t1");
        assert_eq!(r.output, "hello");
        assert!(r.error.is_none());
        assert_eq!(r.state, SubAgentState::Completed);
    }

    #[test]
    fn subagent_result_err_fields() {
        let r = SubagentResult::err("t2", "timeout");
        assert_eq!(r.task_id, "t2");
        assert_eq!(r.output, "");
        assert_eq!(r.error.as_deref(), Some("timeout"));
        assert_eq!(r.state, SubAgentState::Failed);
    }

    #[test]
    fn subagent_result_roundtrips_json() {
        let original = SubagentResult::ok("task-42", "some output");
        let json = serde_json::to_string(&original).unwrap();
        let decoded: SubagentResult = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.task_id, original.task_id);
        assert_eq!(decoded.output, original.output);
        assert_eq!(decoded.state, original.state);
    }

    #[test]
    fn resolver_seat_token_is_zeroizing() {
        // Verify the struct compiles with Zeroizing token field and can be constructed.
        let token = Zeroizing::new([0u8; RESOLVER_TOKEN_LEN]);
        // DurableHandle requires a backend which we can't build in a unit test.
        // We only verify the type and field layout here.
        let _ = token;
    }

    // `:memory:` is SQLite-specific: under `--features postgres` (reachable through workspace
    // feature unification) `DbConfig::connect()` parses it as a Postgres URL. See #5608.
    #[cfg(feature = "sqlite")]
    mod journaled {
        use zeph_durable::{
            DurableBackendEnum, DurableConfig, ExecutionId, ExecutionKind, JournalWriter,
            LocalBackend, ResumeMode, StepId,
        };

        use zeph_config::ThinkingEffort;

        use super::*;

        struct Parent {
            execution: ExecutionId,
            config: DurableConfig,
            backend: Arc<DurableBackendEnum>,
            writer: zeph_durable::JournalWriterHandle,
        }

        impl Parent {
            async fn open() -> Self {
                let execution = ExecutionId::new();
                let config = DurableConfig {
                    journal_flush_interval_ms: 5,
                    journal_ack_timeout_ms: 2000,
                    ..DurableConfig::default()
                };
                let local = Arc::new(LocalBackend::open(":memory:", 1_048_576).await.unwrap());
                local.init().await.unwrap();
                local
                    .open_execution(execution, ExecutionKind::AgentTurn)
                    .await
                    .unwrap();
                let (writer, handle) = JournalWriter::new(local.clone(), &config);
                tokio::spawn(writer.run());
                Self {
                    execution,
                    config,
                    backend: Arc::new(DurableBackendEnum::Local(local)),
                    writer: handle,
                }
            }

            fn context(&self, mode: ResumeMode) -> DurableContext {
                DurableContext::new(
                    self.execution,
                    ExecutionKind::AgentTurn,
                    mode,
                    self.backend.clone(),
                    self.writer.clone(),
                    &self.config,
                )
            }

            fn restarted(&self) -> DurableContext {
                self.context(ResumeMode::Continue {
                    from: StepId::new(0),
                })
            }
        }

        async fn spawn(ctx: &DurableContext, prompt: &str) -> DurableSpawn {
            make_durable_promise(ctx, "helper", prompt, &SpawnOverrides::default(), |_| false)
                .await
                .unwrap()
        }

        async fn finish(spawned: DurableSpawn, task_id: &str) -> DurablePromise<SubagentResult> {
            let DurableSpawn::Fresh { promise, seat, .. } = spawned else {
                panic!("expected a fresh spawn");
            };
            resolve_durable_promise(seat, task_id, &Ok("agent output".to_owned())).await;
            promise
        }

        #[tokio::test]
        async fn durable_promise_resolve_and_await_roundtrip() {
            let parent = Parent::open().await;
            let ctx = parent.context(ResumeMode::Fresh);
            let promise = finish(spawn(&ctx, "do work").await, "task-rt-01").await;
            let result = await_durable_subagent(&ctx, parent.execution, promise)
                .await
                .unwrap();
            assert_eq!(result.task_id, "task-rt-01");
            assert_eq!(result.output, "agent output");
            assert!(result.error.is_none());
            assert_eq!(result.state, SubAgentState::Completed);
        }

        /// #5944, #7557: an undelivered result replays once, and only to an identical spawn.
        #[tokio::test]
        async fn finished_child_replays_to_identical_spawn_until_claimed() {
            let parent = Parent::open().await;
            finish(
                spawn(&parent.context(ResumeMode::Fresh), "do work").await,
                "task-resumed-01",
            )
            .await;

            let ctx = parent.restarted();
            assert!(matches!(
                spawn(&ctx, "other work").await,
                DurableSpawn::Fresh {
                    unresolved_earlier: false,
                    ..
                }
            ));
            let DurableSpawn::Replay { promise_id, result } = spawn(&ctx, "do work").await else {
                panic!("expected the journaled result");
            };
            assert_eq!(result.task_id, "task-resumed-01");
            assert!(ctx.claim_promise_notification(promise_id).await.unwrap());
            assert!(matches!(
                spawn(&parent.restarted(), "do work").await,
                DurableSpawn::Fresh {
                    unresolved_earlier: false,
                    ..
                }
            ));
        }

        /// The spawn overrides are part of the key: another model or effort is another request.
        #[tokio::test]
        async fn finished_child_is_not_replayed_to_other_overrides() {
            let parent = Parent::open().await;
            finish(
                spawn(&parent.context(ResumeMode::Fresh), "do work").await,
                "task-overrides-01",
            )
            .await;

            let ctx = parent.restarted();
            for overrides in [
                SpawnOverrides {
                    effort: Some(ThinkingEffort::High),
                    ..SpawnOverrides::default()
                },
                SpawnOverrides {
                    provider: Some("fast".into()),
                    ..SpawnOverrides::default()
                },
            ] {
                let spawned =
                    make_durable_promise(&ctx, "helper", "do work", &overrides, |_| false)
                        .await
                        .unwrap();
                assert!(
                    matches!(spawned, DurableSpawn::Fresh { .. }),
                    "{overrides:?}"
                );
            }
            assert!(matches!(
                spawn(&ctx, "do work").await,
                DurableSpawn::Replay { .. }
            ));
        }

        /// A child that never resolved cannot be re-attached to (INV-9): spawn again, flagged.
        #[tokio::test]
        async fn unresolved_earlier_child_is_flagged_on_respawn() {
            let parent = Parent::open().await;
            let _running = spawn(&parent.context(ResumeMode::Fresh), "do work").await;
            assert!(matches!(
                spawn(&parent.restarted(), "do work").await,
                DurableSpawn::Fresh {
                    unresolved_earlier: true,
                    ..
                }
            ));
        }
    }
}
