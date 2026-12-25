// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Idle-reaping and shutdown methods for `ZephAcpAgentState`.
//!
//! Groups the background idle-session reaper, agent shutdown, and LRU eviction-on-full
//! logic so session-lifecycle capacity management is isolated from dispatch logic in
//! [`super`].

use std::sync::atomic::Ordering;
use std::time::Duration;

use agent_client_protocol as acp;
use zeph_common::task_supervisor::{RestartPolicy, TaskDescriptor};

use super::ZephAcpAgentState;

/// Longest a closing connection waits for its session drains. One drain is bounded by 17 s:
/// the title call, the agent loop, the interrupt grace and the abort.
const CONNECTION_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

/// Longest a closing connection then waits for the terminal requests of the cancelled commands:
/// a kill, the wait for the exit and a release, each bounded by 5 s.
const TERMINAL_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

/// Longest a closing connection takes to drain its sessions and the terminal requests of their
/// commands: the time a server must leave its listener open for the replies of the drain.
///
/// # Examples
///
/// ```
/// assert!(zeph_acp::CONNECTION_CLOSE_TIMEOUT > std::time::Duration::from_secs(20));
/// ```
pub const CONNECTION_CLOSE_TIMEOUT: Duration =
    Duration::from_secs(CONNECTION_DRAIN_TIMEOUT.as_secs() + TERMINAL_DRAIN_TIMEOUT.as_secs());

impl ZephAcpAgentState {
    /// Spawn a background task that periodically evicts idle sessions.
    ///
    /// The task runs until the agent's `reaper_cancel` token is cancelled.
    /// Registered in `task_supervisor` for lifecycle observability.
    ///
    /// An evicted session is drained like a closed one, so its state is persisted and its usage
    /// recorded; no cumulative usage summary is sent to the client.
    pub fn start_idle_reaper(&self) {
        let drain = self.session_drain();
        let idle_timeout = self.idle_timeout;
        let cancel = self.reaper_cancel.clone();
        self.task_supervisor.spawn(TaskDescriptor {
            name: "acp_idle_reaper",
            restart: RestartPolicy::Restart {
                max: 0,
                base_delay: std::time::Duration::from_secs(1),
            },
            factory: move || {
                let drain = drain.clone();
                let cancel = cancel.clone();
                async move {
                    let mut interval = tokio::time::interval(std::time::Duration::from_mins(1));
                    interval.tick().await; // skip first tick
                    loop {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => break,
                            _ = interval.tick() => {}
                        }
                        let now_ms = super::epoch_ms();
                        let idle_timeout_ms =
                            u64::try_from(idle_timeout.as_millis()).unwrap_or(u64::MAX);
                        let expired: Vec<_> = {
                            let mut sessions = drain.sessions().lock();
                            let ids: Vec<acp::v1::schema::SessionId> = sessions
                                .iter()
                                .filter(|(_, e)| {
                                    let idle_ms = now_ms
                                        .saturating_sub(e.last_active_ms.load(Ordering::Relaxed));
                                    !e.is_busy() && idle_ms > idle_timeout_ms
                                })
                                .map(|(id, _)| id.clone())
                                .collect();
                            ids.iter()
                                .filter_map(|id| drain.take(&mut sessions, id))
                                .inspect(|_| tracing::debug!("evicted idle ACP session (timeout)"))
                                .collect()
                        };
                        for closing in expired {
                            drop(drain.spawn(closing));
                        }
                    }
                }
            },
        });
    }

    /// Close every session of a connection that has ended (#7450).
    ///
    /// Each live session is drained like a closed one, so that its agent persists its state and
    /// records its usage. The drains run concurrently with those already under way, under one
    /// time bound, after which [`Self::shutdown`] aborts whatever is left. No usage summary is
    /// sent: the client is gone.
    ///
    /// The IDE MCP servers of all these sessions are released at once rather than after the
    /// drains, so that a client that reconnects can attach them again.
    ///
    /// Call it inside the `LocalSet` that ran the connection, before the runtime is dropped.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use zeph_acp::{AgentSpawner, agent::ZephAcpAgentState};
    ///
    /// async fn run(spawner: AgentSpawner) {
    ///     let state = ZephAcpAgentState::new(spawner, 4, 1800, None);
    ///     tokio::task::LocalSet::new()
    ///         .run_until(async {
    ///             // Serve the connection here, until the client disconnects.
    ///             state.close_connection().await;
    ///         })
    ///         .await;
    /// }
    /// ```
    #[tracing::instrument(skip_all, name = "acp.connection.close")]
    pub async fn close_connection(&self) {
        self.connection_closed.cancel();
        let drain = self.session_drain();
        let closing: Vec<_> = {
            let mut sessions = self.sessions.lock();
            let ids: Vec<_> = sessions.keys().cloned().collect();
            ids.iter()
                .filter_map(|id| drain.take(&mut sessions, id))
                .collect()
        };
        for session in closing {
            drop(drain.spawn(session));
        }
        self.drains.close();
        if tokio::time::timeout(CONNECTION_DRAIN_TIMEOUT, self.drains.wait())
            .await
            .is_err()
        {
            tracing::warn!(
                unfinished = self.drains.len(),
                "session drains did not finish before the connection teardown, aborting them"
            );
        }
        // A handler ends once its session is gone and its requests are answered.
        self.terminal_handlers.close();
        if tokio::time::timeout(TERMINAL_DRAIN_TIMEOUT, self.terminal_handlers.wait())
            .await
            .is_err()
        {
            tracing::warn!("terminal requests did not finish before the connection teardown");
        }
        // The per-connection runtime drops right after, so queued releases are waited for.
        self.ide_mcp.flush_releases().await;
        self.shutdown();
    }

    /// Cancel the idle reaper task, and with it the drains still running.
    pub fn shutdown(&self) {
        self.reaper_cancel.cancel();
    }

    /// Evict the oldest idle session when the session limit is reached, draining it in the
    /// background. A draining session no longer counts toward the limit.
    ///
    /// Idle is defined as: no prompt in flight and no turn of the agent's own.
    pub(crate) fn evict_oldest_idle_session_if_full(&self) -> acp::Result<()> {
        let drain = self.session_drain();
        let closing = {
            let mut sessions = self.sessions.lock();
            if sessions.len() < self.max_sessions {
                return Ok(());
            }
            let oldest = sessions
                .iter()
                .filter(|(_, e)| !e.is_busy())
                .min_by_key(|(_, e)| e.last_active_ms.load(Ordering::Relaxed))
                .map(|(id, _)| id.clone());
            oldest.and_then(|id| drain.take(&mut sessions, &id))
        };
        let Some(closing) = closing else {
            return Err(acp::Error::internal_error().data("session limit reached"));
        };
        tracing::debug!("evicted idle ACP session (LRU)");
        drop(drain.spawn(closing));
        Ok(())
    }
}
