// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Idle-reaping and shutdown methods for `ZephAcpAgentState`.
//!
//! Groups the background idle-session reaper, agent shutdown, and LRU eviction-on-full
//! logic so session-lifecycle capacity management is isolated from dispatch logic in
//! [`super`].

use std::sync::atomic::Ordering;

use agent_client_protocol as acp;
use zeph_common::task_supervisor::{RestartPolicy, TaskDescriptor};

use super::ZephAcpAgentState;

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
                        let now_ms = u64::try_from(
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis(),
                        )
                        .unwrap_or(u64::MAX);
                        let idle_timeout_ms =
                            u64::try_from(idle_timeout.as_millis()).unwrap_or(u64::MAX);
                        let expired: Vec<_> = {
                            let mut sessions = drain.sessions().lock();
                            let ids: Vec<acp::v1::schema::SessionId> = sessions
                                .iter()
                                .filter(|(_, e)| {
                                    let idle_ms = now_ms
                                        .saturating_sub(e.last_active_ms.load(Ordering::Relaxed));
                                    e.output_rx.lock().is_some() && idle_ms > idle_timeout_ms
                                })
                                .map(|(id, _)| id.clone())
                                .collect();
                            ids.iter()
                                .filter_map(|id| drain.take(&mut sessions, id))
                                .inspect(|_| tracing::debug!("evicted idle ACP session (timeout)"))
                                .collect()
                        };
                        for closing in expired {
                            drain.spawn(closing);
                        }
                    }
                }
            },
        });
    }

    /// Cancel the idle reaper task, and with it the drains still running.
    pub fn shutdown(&self) {
        self.reaper_cancel.cancel();
    }

    /// Evict the oldest idle session when the session limit is reached, draining it in the
    /// background. A draining session no longer counts toward the limit.
    ///
    /// Idle is defined as: `output_rx` is `Some` (no prompt in flight).
    pub(crate) fn evict_oldest_idle_session_if_full(&self) -> acp::Result<()> {
        let drain = self.session_drain();
        let closing = {
            let mut sessions = self.sessions.lock();
            if sessions.len() < self.max_sessions {
                return Ok(());
            }
            let oldest = sessions
                .iter()
                .filter(|(_, e)| e.output_rx.lock().is_some())
                .min_by_key(|(_, e)| e.last_active_ms.load(Ordering::Relaxed))
                .map(|(id, _)| id.clone());
            oldest.and_then(|id| drain.take(&mut sessions, &id))
        };
        let Some(closing) = closing else {
            return Err(acp::Error::internal_error().data("session limit reached"));
        };
        tracing::debug!("evicted idle ACP session (LRU)");
        drain.spawn(closing);
        Ok(())
    }
}
