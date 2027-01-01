// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sub-agent command handlers and spawn-context assembly.
//!
//! Extracted from `agent/mod.rs` (#4923). Handles `/agent` command dispatch (list,
//! status, approve/deny, spawn, cancel, resume), background polling of running
//! sub-agents, and construction of the bounded parent-message context handed to a
//! freshly spawned sub-agent.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use zeph_sanitizer::pii::PiiFilter;
use zeph_sanitizer::secret_mask::SecretMaskRegistry;
use zeph_sanitizer::secret_shape::scrub_secret_shapes;

use tokio_util::sync::CancellationToken;
use zeph_config::ThinkingEffort;
use zeph_llm::any::ReasoningEffort;
use zeph_llm::provider::LlmProvider as _;
use zeph_subagent::SpawnOverrides;

use super::builder::build_pre_execution_verifiers;
use super::state::DurableSubagentRun;
use super::{Agent, error};
use crate::channel::Channel;

/// Skill material resolved for one sub-agent spawn by `Agent::filtered_skills_for`.
#[derive(Debug, Default)]
pub(super) struct SubagentSkills {
    /// Skill bodies for the one-shot system prompt, `None` when no skill applies.
    pub(super) bodies: Option<Vec<String>>,
    /// Skills the sub-agent may read through the implicit `load_skill` grant (empty = no grant).
    pub(super) scope: zeph_subagent::SkillScope,
}

/// Apply a sub-agent's reasoning effort to its own provider clone.
///
/// A provider without effort control keeps running as configured: the spawn is not refused.
fn apply_subagent_effort(
    provider: &mut zeph_llm::any::AnyProvider,
    def_name: &str,
    effort: ThinkingEffort,
) {
    let level = match effort {
        ThinkingEffort::Low => ReasoningEffort::Low,
        ThinkingEffort::High => ReasoningEffort::High,
        // `ThinkingEffort` is non-exhaustive; `Medium` is its documented default.
        _ => ReasoningEffort::Medium,
    };
    if let Err(e) = provider.apply_reasoning_effort(level) {
        tracing::warn!(
            def = def_name,
            provider = provider.name(),
            effort = level.as_str(),
            error = %e,
            "sub-agent reasoning effort ignored"
        );
    }
}

/// Offer `ask_user` to a foreground sub-agent.
///
/// The inherited allowlist is built from the parent's executor definitions, which never list
/// built-ins such as `ask_user`, so an offered tool must be added to it or the constraint
/// propagation would filter it out silently. A `None` set stays `None`.
fn grant_ask_user(
    spawn_ctx: &mut zeph_subagent::SpawnContext,
    ask: zeph_subagent::SubagentAskUser,
) {
    if let Some(allowlist) = spawn_ctx.inherited_tool_allowlist.as_mut() {
        allowlist.insert(super::ask_user::ASK_USER_TOOL.to_owned());
    }
    spawn_ctx.ask_user = Some(Box::new(ask));
}

/// Skill body for a sub-agent prompt, followed by the skill's resource listing when the
/// sub-agent can call `load_skill` to read those resources.
fn render_subagent_skill_body(
    skill: &zeph_skills::loader::Skill,
    load_skill_visible: bool,
) -> String {
    let listing = load_skill_visible
        .then(|| {
            zeph_skills::resource::format_resource_listing(&skill.resources, &skill.meta.skill_dir)
        })
        .flatten();
    match listing {
        Some(listing) => format!("{}\n\n{listing}", skill.body),
        None => skill.body.clone(),
    }
}

/// Number of trailing forwarded-transcript lines surfaced per subagent in
/// [`crate::metrics::SubAgentMetrics::live_transcript`] (issue #6359, FR-005).
const LIVE_TRANSCRIPT_TAIL_LINES: usize = 20;

/// Combine the permission-policy allowlist with the channel tool allowlist (#7035).
///
/// `policy` already holds `normalize_tool_id` forms. The parent matches channel names exactly,
/// while the sub-agent's executor matches normalized names, so only channel entries already in
/// canonical form are kept: mapping `Bash(cargo *)` to `bash` would widen the sub-agent beyond
/// the parent. A present side always narrows: `None` on one side yields the other side, never
/// `None` (fail-open).
fn inherit_tool_allowlist(
    policy: Option<HashSet<String>>,
    channel: Option<&[String]>,
) -> Option<HashSet<String>> {
    let channel: Option<HashSet<String>> = channel.map(|names| {
        names
            .iter()
            .filter(|n| zeph_subagent::normalize_tool_id(n) == n.as_str())
            .cloned()
            .collect()
    });
    match (policy, channel) {
        (None, None) => None,
        (Some(p), None) => Some(p),
        (None, Some(c)) => Some(c),
        (Some(p), Some(c)) => Some(p.intersection(&c).cloned().collect()),
    }
}

impl<C: Channel> Agent<C> {
    /// Resolve a sub-agent's requested vault-secret key against the custom secrets already
    /// resolved from the vault at startup (`ZEPH_SECRET_<NAME>` keys — the same pre-resolved
    /// map used for skill `requires_secrets` injection, see `tool_execution::inject_active_skill_env`).
    ///
    /// Matching is case-insensitive with `-` normalized to `_`, mirroring the vault-key
    /// naming convention (`ZEPH_SECRET_MY-KEY` and `ZEPH_SECRET_MY_KEY` both resolve to
    /// `my_key`). Returns `None` when `key` was never resolved from the vault at startup.
    pub(crate) fn resolve_subagent_secret(&self, key: &str) -> Option<crate::vault::Secret> {
        let normalized = key.to_lowercase().replace('-', "_");
        self.services
            .skill
            .available_custom_secrets
            .get(&normalized)
            .map(|s| crate::vault::Secret::new(s.expose().to_owned()))
    }

    /// Poll all active sub-agents for completed/failed/canceled results.
    ///
    /// Non-blocking: returns immediately with a list of `(task_id, name, result, state)`
    /// tuples for agents that have finished. Each completed agent is removed from the
    /// manager. `name` and `state` are captured here (before `collect()` removes the
    /// manager entry) so callers can notify view layers (e.g. the TUI transcript pane) about
    /// the terminal state without needing to re-resolve the agent definition afterwards
    /// (#6570). A cancelled agent whose task is still unwinding is left for a later poll.
    ///
    /// A run whose task is still ending is left for a later poll, so the agent loop never waits.
    /// Every collect error yields a `Failed` entry (`Canceled` for a cancelled run). A foreground
    /// run whose failure or cancel was already shown is removed without an entry.
    #[tracing::instrument(name = "core.agent.poll_subagents", skip_all, level = "debug")]
    pub async fn poll_subagents(
        &mut self,
    ) -> Vec<(String, String, String, zeph_subagent::SubAgentState)> {
        let Some(mgr) = &mut self.services.orchestration.subagent_manager else {
            return vec![];
        };

        let finished: Vec<(String, zeph_subagent::SubAgentState)> = mgr
            .statuses()
            .into_iter()
            .filter_map(|(id, status)| match status.state {
                state @ (zeph_subagent::SubAgentState::Completed
                | zeph_subagent::SubAgentState::Failed)
                    if !mgr.is_task_running(&id) =>
                {
                    Some((id, state))
                }
                // Joining a task that is still unwinding would block the agent loop.
                state @ zeph_subagent::SubAgentState::Canceled if mgr.is_task_finished(&id) => {
                    Some((id, state))
                }
                _ => None,
            })
            .collect();

        let finished_ids: Vec<String> = finished.iter().map(|(id, _)| id.clone()).collect();
        let mut results = vec![];
        for (task_id, state) in finished {
            if self
                .services
                .orchestration
                .reported_subagent_runs
                .remove(&task_id)
            {
                if let Err(e) = mgr.collect(&task_id).await {
                    tracing::debug!(task_id, error = %e, "reaped a reported sub-agent");
                }
                continue;
            }
            let name = mgr.agents_def(&task_id).map_or_else(
                || {
                    zeph_common::text::truncate_to_bytes_ref(
                        &task_id,
                        zeph_common::text::ByteLimit::new(8),
                    )
                    .to_owned()
                },
                |d| d.name.clone(),
            );
            match mgr.collect(&task_id).await {
                Ok(result) => results.push((task_id, name, result, state)),
                // Without a notice a failed background run just vanishes (#7407).
                Err(e) => {
                    tracing::warn!(task_id, error = %e, "failed to collect sub-agent result");
                    let state = match state {
                        zeph_subagent::SubAgentState::Canceled => state,
                        _ => zeph_subagent::SubAgentState::Failed,
                    };
                    results.push((task_id, name, e.to_string(), state));
                }
            }
        }
        for task_id in &finished_ids {
            self.consume_durable_subagent_result(task_id).await;
        }
        results
    }
    /// Run the chat loop, receiving messages via the channel until EOF or shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error if channel I/O or LLM communication fails.
    /// Refresh sub-agent metrics snapshot for the TUI metrics panel.
    pub(super) fn refresh_subagent_metrics(&mut self) {
        let Some(ref mgr) = self.services.orchestration.subagent_manager else {
            return;
        };
        let sub_agent_metrics: Vec<crate::metrics::SubAgentMetrics> = mgr
            .statuses()
            .into_iter()
            .map(|(id, s)| {
                let def = mgr.agents_def(&id);
                crate::metrics::SubAgentMetrics {
                    name: def.map_or_else(
                        || {
                            zeph_common::text::truncate_to_bytes_ref(
                                &id,
                                zeph_common::text::ByteLimit::new(8),
                            )
                            .to_owned()
                        },
                        |d| d.name.clone(),
                    ),
                    id: id.clone(),
                    state: format!("{:?}", s.state).to_lowercase(),
                    turns_used: s.turns_used,
                    max_turns: def.map_or(20, |d| d.permissions.max_turns),
                    background: def.is_some_and(|d| d.permissions.background),
                    elapsed_secs: s.started_at.elapsed().as_secs(),
                    permission_mode: def.map_or_else(String::new, |d| {
                        use zeph_subagent::def::PermissionMode;
                        match d.permissions.permission_mode {
                            PermissionMode::AcceptEdits => "accept_edits".into(),
                            PermissionMode::DontAsk => "dont_ask".into(),
                            PermissionMode::BypassPermissions => "bypass_permissions".into(),
                            PermissionMode::Plan => "plan".into(),
                            _ => String::new(),
                        }
                    }),
                    transcript_dir: mgr
                        .agent_transcript_dir(&id)
                        .map(|p| p.to_string_lossy().into_owned()),
                    live_transcript: mgr.forwarded_tail(&id, LIVE_TRANSCRIPT_TAIL_LINES),
                    unread_messages: u32::try_from(mgr.mailbox_depth(&id)).unwrap_or(u32::MAX),
                }
            })
            .collect();
        self.update_metrics(|m| m.sub_agents = sub_agent_metrics);
    }
    /// Non-blocking poll: notify the user when background sub-agents complete.
    pub(super) async fn notify_completed_subagents(&mut self) -> Result<(), error::AgentError> {
        let completed = self.poll_subagents().await;
        for (task_id, name, result, state) in completed {
            let result = scrub_subagent_text(
                &result,
                self.services.security.secret_registry.as_deref(),
                &self.services.security.pii_filter,
            );
            let notice = completion_notice(&task_id, state, &result, NoticeOrigin::Live);
            let success = state == zeph_subagent::SubAgentState::Completed;
            if let Err(e) = self.channel.send(&notice).await {
                tracing::warn!(error = %e, "failed to send sub-agent completion notice");
            }
            // Notify view layers (e.g. the TUI transcript pane) so a manually-opened
            // background subagent view reaches a terminal state instead of stalling
            // indefinitely once the manager entry backing it disappears (#6570).
            if let Err(e) = self
                .channel
                .notify_background_subagent_completed(&task_id, &name, success)
                .await
            {
                tracing::warn!(error = %e, "failed to notify background sub-agent completion");
            }
        }
        Ok(())
    }
    /// Non-blocking poll: drain and surface peer messages addressed to the parent agent
    /// itself (spec `087-subagent-peer-messaging`), mirroring
    /// [`notify_completed_subagents`](Self::notify_completed_subagents)'s shape.
    ///
    /// # Known latency limitation
    ///
    /// Same as [`try_recv_peer_message`](zeph_subagent::SubAgentManager::try_recv_peer_message):
    /// a message is not observed until the parent reaches this drain point, at most one turn
    /// away.
    pub(super) async fn notify_peer_messages(&mut self) {
        let Some(mgr) = self.services.orchestration.subagent_manager.as_mut() else {
            return;
        };
        let mut drained = Vec::new();
        while let Some(msg) = mgr.try_recv_peer_message() {
            drained.push(msg);
        }
        for mut msg in drained {
            let notice = self.sanitize_peer_message(&mut msg);
            if let Err(e) = self.channel.send(&notice).await {
                tracing::warn!(error = %e, "failed to send peer-message notice");
            }
            self.services.orchestration.peer_inbox.push_back(msg);
            while self.services.orchestration.peer_inbox.len() > super::state::PEER_INBOX_CAPACITY {
                self.services.orchestration.peer_inbox.pop_front();
            }
        }
    }
    /// Sanitize and secret-scrub a peer message body in place and return the operator notice.
    ///
    /// The stored body is the cleaned one: `/agent inbox` re-shows it, so showing the raw text
    /// there would defeat the sanitizing (#7014).
    fn sanitize_peer_message(&self, msg: &mut zeph_subagent::peer::PeerMessage) -> String {
        let source = zeph_sanitizer::ContentSource::new(
            zeph_sanitizer::ContentSourceKind::SubagentPeerMessage,
        )
        .with_identifier(msg.sender_name.as_str());
        let sanitized = self.services.security.sanitizer.sanitize(&msg.body, source);
        msg.body = scrub_subagent_text(
            &sanitized.body,
            self.services.security.secret_registry.as_deref(),
            &self.services.security.pii_filter,
        );
        format!("[peer message from {}] {}", msg.sender_name, msg.body)
    }
    /// Answer every `ask_user` question the foreground sub-agent `task_id` has forwarded.
    ///
    /// Each question is bounded by a child of the sub-agent's cancel token, so cancelling or
    /// timing out the sub-agent cancels a question that is still being shown (spec 090).
    async fn relay_subagent_questions(&mut self, task_id: &str) {
        loop {
            let Some(mgr) = self.services.orchestration.subagent_manager.as_mut() else {
                return;
            };
            let Some(question) = mgr.try_recv_ask_user_question_for(task_id) else {
                return;
            };
            let Some(cancel) = mgr.cancel_child_token(task_id) else {
                return;
            };
            self.answer_subagent_question(question, &cancel).await;
        }
    }

    /// Put one pending sub-agent secret request to the user and deliver or deny it.
    ///
    /// A cancelled turn denies the request.
    async fn bridge_subagent_secret_request(&mut self) {
        // Fetch the pending request first, then release the borrow before
        // calling channel.confirm() (which requires &mut self).
        #[expect(
            clippy::redundant_closure_for_method_calls,
            reason = "pending keeps the closure to make the adapted argument explicit"
        )]
        let pending = self
            .services
            .orchestration
            .subagent_manager
            .as_mut()
            .and_then(|m| m.try_recv_secret_request());
        if let Some((req_task_id, req)) = pending {
            // req.secret_key is pre-validated to [a-zA-Z0-9_-] in manager.rs
            // (SEC-P1-02), so it is safe to embed in the prompt string.
            let confirm_prompt = format!(
                "Sub-agent requests secret '{}'. Allow?",
                crate::text::truncate_to_chars(
                    &req.secret_key,
                    zeph_common::text::CharLimit::new(100)
                )
            );
            let cancel = self.runtime.lifecycle.cancel_token.clone();
            let answer = cancel
                .run_until_cancelled(self.channel.confirm(&confirm_prompt))
                .await;
            // A late "yes" must not grant anything to a cancelled turn (#7395).
            let approved = matches!(answer, Some(Ok(true))) && !cancel.is_cancelled();
            if approved {
                let ttl = std::time::Duration::from_mins(5);
                let key = req.secret_key.clone();
                let resolved = self.resolve_subagent_secret(&key);
                if let Some(mgr) = self.services.orchestration.subagent_manager.as_mut() {
                    if let Some(secret) = resolved {
                        if mgr.approve_secret(&req_task_id, &key, ttl).is_ok()
                            && let Err(e) = mgr.deliver_secret(&req_task_id, &key, secret)
                        {
                            tracing::warn!(error = %e, "sub-agent secret delivery failed");
                            let _ = mgr.deny_secret(&req_task_id);
                        }
                    } else {
                        tracing::warn!(
                            "sub-agent requested secret not resolvable from vault; denying"
                        );
                        let _ = mgr.deny_secret(&req_task_id);
                    }
                }
            } else if let Some(mgr) = self.services.orchestration.subagent_manager.as_mut() {
                let _ = mgr.deny_secret(&req_task_id);
            }
        }
    }

    /// Poll a sub-agent until it reaches a terminal state, bridging secret requests to the
    /// channel. Returns a human-readable status string and success flag suitable for
    /// sending to the user and emitting lifecycle events.
    ///
    /// Cancelling the lifecycle token (Ctrl+C) cancels the sub-agent and ends the wait.
    /// A completed run is collected here, so its full result is the reply and no later notice
    /// follows. A cancel that arrives while its task is still ending leaves the result to the
    /// background poll. A failed or cancelled run is marked as reported.
    async fn poll_subagent_until_done(
        &mut self,
        task_id: &str,
        label: &str,
    ) -> Option<(String, bool)> {
        use zeph_subagent::SubAgentState;
        let cancel = self.runtime.lifecycle.cancel_token.clone();
        let result = loop {
            let slept = cancel
                .run_until_cancelled(tokio::time::sleep(std::time::Duration::from_millis(500)))
                .await;
            if slept.is_some() {
                // Denies the pending request itself when cancelled, so it is not raced.
                self.bridge_subagent_secret_request().await;
                cancel
                    .run_until_cancelled(self.relay_subagent_questions(task_id))
                    .await;
            }
            let cancelled = cancel.is_cancelled();
            if cancelled {
                // A dropped question would leave its "waiting" status behind.
                self.channel.clear_status_best_effort().await;
            }
            let mgr = self.services.orchestration.subagent_manager.as_mut()?;
            let status = mgr.statuses().into_iter().find(|(id, _)| id == task_id);
            let status = status.map(|(_, status)| status);
            // A completed run already has its result, which a cancel must not discard.
            if cancelled
                && status
                    .as_ref()
                    .is_none_or(|s| s.state != SubAgentState::Completed)
            {
                if let Err(e) = mgr.cancel(task_id) {
                    tracing::warn!(task_id, error = %e, "failed to cancel sub-agent");
                }
                break (format!("{label} was cancelled."), false);
            }
            let Some(status) = status else {
                break (format!("{label} completed (no status available)."), true);
            };
            match status.state {
                // `status.last_message` is only a short status snippet.
                SubAgentState::Completed if !mgr.is_task_running(task_id) => {
                    return self.collect_foreground_result(task_id, label).await;
                }
                // The task is still saving the run. Waiting in this loop keeps Ctrl+C working,
                // which joining it would not.
                SubAgentState::Completed if cancelled => {
                    let reply = format!("{label} completed; its result follows once it is saved.");
                    return Some((reply, true));
                }
                SubAgentState::Completed => {
                    self.channel
                        .send_status_best_effort(&format!("{label}: saving the result"))
                        .await;
                }
                SubAgentState::Failed => {
                    let msg = status.last_message.as_deref().map_or_else(
                        || "unknown error".into(),
                        |m| {
                            scrub_subagent_text(
                                m,
                                self.services.security.secret_registry.as_deref(),
                                &self.services.security.pii_filter,
                            )
                        },
                    );
                    break (format!("{label} failed: {msg}"), false);
                }
                SubAgentState::Canceled => {
                    break (format!("{label} was cancelled."), false);
                }
                _ => {
                    self.channel
                        .send_status_best_effort(&format!(
                            "{label}: turn {}/{}",
                            status.turns_used,
                            self.services
                                .orchestration
                                .subagent_manager
                                .as_ref()
                                .and_then(|m| m.agents_def(task_id))
                                .map_or(20, |d| d.permissions.max_turns)
                        ))
                        .await;
                }
            }
        };
        self.consume_durable_subagent_result(task_id).await;
        if !result.1 {
            self.services
                .orchestration
                .reported_subagent_runs
                .insert(task_id.to_owned());
        }
        Some(result)
    }
    /// Collect a completed foreground run and build its reply from the whole scrubbed result.
    ///
    /// Collecting removes the run from the manager, so the background poll cannot announce it
    /// a second time.
    #[tracing::instrument(
        name = "core.subagent.collect_foreground",
        skip_all,
        level = "debug",
        fields(task_id = task_id)
    )]
    async fn collect_foreground_result(
        &mut self,
        task_id: &str,
        label: &str,
    ) -> Option<(String, bool)> {
        let mgr = self.services.orchestration.subagent_manager.as_mut()?;
        let (text, success) = match mgr.collect(task_id).await {
            Ok(output) => (output, true),
            Err(e) => (e.to_string(), false),
        };
        self.consume_durable_subagent_result(task_id).await;
        let text = scrub_subagent_text(
            &text,
            self.services.security.secret_registry.as_deref(),
            &self.services.security.pii_filter,
        );
        let reply = if !success {
            format!("{label} failed: {text}")
        } else if text.is_empty() {
            format!("{label} completed: done")
        } else {
            format!("{label} completed: {text}")
        };
        Some((reply, success))
    }

    /// Resolve a unique full `task_id` from a prefix. Returns `None` if the manager is absent,
    /// `Some(Err(msg))` on ambiguity/not-found, `Some(Ok(full_id))` on success.
    fn resolve_agent_id_prefix(&mut self, prefix: &str) -> Option<Result<String, String>> {
        let mgr = self.services.orchestration.subagent_manager.as_mut()?;
        let full_ids: Vec<String> = mgr
            .statuses()
            .into_iter()
            .map(|(tid, _)| tid)
            .filter(|tid| tid.starts_with(prefix))
            .collect();
        Some(match full_ids.as_slice() {
            [] => Err(format!("No sub-agent with id prefix '{prefix}'")),
            [fid] => Ok(fid.clone()),
            _ => Err(format!(
                "Ambiguous id prefix '{prefix}': matches {} agents",
                full_ids.len()
            )),
        })
    }
    fn handle_agent_list(&self) -> Option<String> {
        use std::fmt::Write as _;
        let mgr = self.services.orchestration.subagent_manager.as_ref()?;
        let spawns_line = self.format_session_spawns_line();
        let mode_label = match mgr.delegation_mode() {
            zeph_config::DelegationMode::Disabled => "disabled",
            zeph_config::DelegationMode::ExplicitRequestOnly => "explicit_request_only",
            zeph_config::DelegationMode::Proactive => "proactive",
            _ => "unknown",
        };
        let defs = mgr.definitions();
        if defs.is_empty() {
            return Some(format!(
                "{spawns_line}\nDelegation mode: {mode_label}\nNo sub-agent definitions found."
            ));
        }
        let mut out =
            format!("{spawns_line}\nDelegation mode: {mode_label}\nAvailable sub-agents:\n");
        for d in defs {
            let memory_label = match d.memory {
                Some(zeph_subagent::MemoryScope::User) => " [memory:user]",
                Some(zeph_subagent::MemoryScope::Project) => " [memory:project]",
                Some(zeph_subagent::MemoryScope::Local) => " [memory:local]",
                Some(_) => " [memory:unknown]",
                None => "",
            };
            if let Some(ref src) = d.source {
                let _ = writeln!(
                    out,
                    "  {}{} — {} ({})",
                    d.name, memory_label, d.description, src
                );
            } else {
                let _ = writeln!(out, "  {}{} — {}", d.name, memory_label, d.description);
            }
        }
        Some(out)
    }
    fn handle_agent_status(&self) -> Option<String> {
        use std::fmt::Write as _;
        let mgr = self.services.orchestration.subagent_manager.as_ref()?;
        let spawns_line = self.format_session_spawns_line();
        let statuses = mgr.statuses();
        if statuses.is_empty() {
            return Some(format!("{spawns_line}\nNo active sub-agents."));
        }
        let mut out = format!("{spawns_line}\nActive sub-agents:\n");
        for (id, s) in &statuses {
            let state = format!("{:?}", s.state).to_lowercase();
            let elapsed = s.started_at.elapsed().as_secs();
            let _ = writeln!(
                out,
                "  [{short}] {state}  turns={t}  elapsed={elapsed}s  {msg}",
                short = zeph_common::text::truncate_to_bytes_ref(
                    id,
                    zeph_common::text::ByteLimit::new(8)
                ),
                t = s.turns_used,
                msg = scrub_subagent_text(
                    s.last_message.as_deref().unwrap_or(""),
                    self.services.security.secret_registry.as_deref(),
                    &self.services.security.pii_filter,
                ),
            );
            // Show memory directory path for agents with memory enabled.
            if let Some(def) = mgr.agents_def(id)
                && let Some(scope) = def.memory
                && let Ok(dir) = zeph_subagent::memory::resolve_memory_dir(scope, &def.name)
            {
                let _ = writeln!(out, "       memory: {}", dir.display());
            }
        }
        Some(out)
    }
    fn handle_agent_approve(&mut self, id: &str) -> Option<String> {
        let full_id = match self.resolve_agent_id_prefix(id)? {
            Ok(fid) => fid,
            Err(msg) => return Some(msg),
        };
        let req = {
            let mgr = self.services.orchestration.subagent_manager.as_mut()?;
            mgr.try_recv_secret_request_for(&full_id)
        };
        let Some(req) = req else {
            return Some(format!(
                "No pending secret request for sub-agent '{full_id}'."
            ));
        };
        let key = req.secret_key.clone();
        let ttl = std::time::Duration::from_mins(5);
        let Some(secret) = self.resolve_subagent_secret(&key) else {
            let mgr = self.services.orchestration.subagent_manager.as_mut()?;
            let _ = mgr.deny_secret(&full_id);
            return Some(format!(
                "Secret '{key}' could not be resolved from the vault; request denied."
            ));
        };
        let mgr = self.services.orchestration.subagent_manager.as_mut()?;
        if let Err(e) = mgr.approve_secret(&full_id, &key, ttl) {
            return Some(format!("Approve failed: {e}"));
        }
        if let Err(e) = mgr.deliver_secret(&full_id, &key, secret) {
            let _ = mgr.deny_secret(&full_id);
            return Some(format!("Secret delivery failed: {e}"));
        }
        Some(format!("Secret '{key}' approved for sub-agent {full_id}."))
    }
    fn handle_agent_deny(&mut self, id: &str) -> Option<String> {
        let full_id = match self.resolve_agent_id_prefix(id)? {
            Ok(fid) => fid,
            Err(msg) => return Some(msg),
        };
        let mgr = self.services.orchestration.subagent_manager.as_mut()?;
        match mgr.deny_secret(&full_id) {
            Ok(()) => Some(format!("Secret request denied for sub-agent '{full_id}'.")),
            Err(e) => Some(format!("Deny failed: {e}")),
        }
    }
    pub(super) async fn handle_agent_command(
        &mut self,
        cmd: zeph_subagent::AgentCommand,
    ) -> Option<String> {
        use zeph_subagent::AgentCommand;

        match cmd {
            AgentCommand::List => self.handle_agent_list(),
            AgentCommand::Background {
                name,
                prompt,
                overrides,
            } => {
                self.handle_agent_background(&name, &prompt, &overrides)
                    .await
            }
            AgentCommand::Spawn {
                name,
                prompt,
                overrides,
            } => {
                self.handle_agent_spawn_foreground(&name, &prompt, &overrides)
                    .await
            }
            AgentCommand::Mention {
                agent: name,
                prompt,
            } => {
                self.handle_agent_spawn_foreground(&name, &prompt, &SpawnOverrides::default())
                    .await
            }
            AgentCommand::Status => self.handle_agent_status(),
            AgentCommand::Cancel { id } => self.handle_agent_cancel(&id).await,
            AgentCommand::Approve { id } => self.handle_agent_approve(&id),
            AgentCommand::Deny { id } => self.handle_agent_deny(&id),
            AgentCommand::Resume { id, prompt } => self.handle_agent_resume(&id, &prompt).await,
            AgentCommand::Msg { id, body } => self.handle_agent_msg(&id, &body).await,
            AgentCommand::Inbox => Some(self.handle_agent_inbox()),
            _ => None,
        }
    }
    /// `/agent msg <id> <body>` — parent-to-sub-agent send (spec
    /// `087-subagent-peer-messaging`, US-002).
    async fn handle_agent_msg(&mut self, id: &str, body: &str) -> Option<String> {
        let full_id = match self.resolve_agent_id_prefix(id)? {
            Ok(fid) => fid,
            Err(msg) => return Some(msg),
        };
        // TUI Rules: every background/implicit operation gets a visible status indicator.
        self.channel
            .send_status_best_effort("Delivering message…")
            .await;
        let mgr = self.services.orchestration.subagent_manager.as_ref()?;
        match mgr.send_to_subagent(&full_id, body.to_owned()) {
            Ok(()) => Some(format!("Message delivered to sub-agent {full_id}.")),
            Err(e) => Some(format!("Delivery failed: {e}")),
        }
    }
    /// `/agent inbox` — list peer messages addressed to the parent, drained this session
    /// (spec `087-subagent-peer-messaging`).
    fn handle_agent_inbox(&self) -> String {
        use std::fmt::Write as _;

        if self.services.orchestration.peer_inbox.is_empty() {
            return "No peer messages received this session.".to_owned();
        }
        let mut out = String::new();
        for msg in &self.services.orchestration.peer_inbox {
            let _ = writeln!(
                out,
                "[{}] from {}: {}",
                msg.sent_at.to_rfc3339(),
                msg.sender_name,
                msg.body
            );
        }
        out
    }
    /// Return the sub-agent definitions section formatted for the `/agents` fleet view.
    ///
    /// Produces a "Sub-agents:" header followed by one line per definition.
    /// Returns an empty string when no sub-agent manager is configured.
    pub(crate) fn handle_agents_definitions_list(&self) -> String {
        use std::fmt::Write as _;

        let Some(mgr) = self.services.orchestration.subagent_manager.as_ref() else {
            return String::new();
        };
        let defs = mgr.definitions();
        if defs.is_empty() {
            return String::new();
        }
        let mut out = String::from("Sub-agents:\n");
        for d in defs {
            let memory_label = match d.memory {
                Some(zeph_subagent::MemoryScope::User) => " [memory:user]",
                Some(zeph_subagent::MemoryScope::Project) => " [memory:project]",
                Some(zeph_subagent::MemoryScope::Local) => " [memory:local]",
                Some(_) => " [memory:unknown]",
                None => "",
            };
            if let Some(ref src) = d.source {
                let _ = writeln!(
                    out,
                    "  {}{} — {} ({})",
                    d.name, memory_label, d.description, src
                );
            } else {
                let _ = writeln!(out, "  {}{} — {}", d.name, memory_label, d.description);
            }
        }
        out
    }
    /// Execute an `/agents` CRUD subcommand and return a formatted string.
    ///
    /// Handles `show`, `create`, `edit`, `delete` (the `list` case is handled by
    /// [`handle_agents_definitions_list`] and never reaches this method).
    pub(crate) fn handle_agents_crud(&mut self, cmd: zeph_subagent::AgentsCommand) -> String {
        use zeph_subagent::AgentsCommand;

        let Some(mgr) = self.services.orchestration.subagent_manager.as_ref() else {
            return "Sub-agent manager is not available.".to_owned();
        };

        match cmd {
            AgentsCommand::List => self.handle_agents_definitions_list(),
            AgentsCommand::Show { name } => {
                match mgr.definitions().iter().find(|d| d.name == name) {
                    Some(d) => format!(
                        "Agent: {}\nDescription: {}\nSource: {}\n",
                        d.name,
                        d.description,
                        d.source.as_deref().unwrap_or("unknown"),
                    ),
                    None => format!("No sub-agent definition named '{name}'."),
                }
            }
            AgentsCommand::Create { name } => {
                format!(
                    "To create a sub-agent definition, create a file at `.zeph/agents/{name}.md`.\n\
                     See the sub-agent documentation for the required frontmatter."
                )
            }
            AgentsCommand::Edit { name } => {
                format!("To edit '{name}', open its definition file in `.zeph/agents/{name}.md`.")
            }
            AgentsCommand::Delete { name } => {
                format!("To delete '{name}', remove the file `.zeph/agents/{name}.md`.")
            }
            _ => "Unknown agents command.".to_owned(),
        }
    }
    async fn handle_agent_background(
        &mut self,
        name: &str,
        prompt: &str,
        overrides: &SpawnOverrides,
    ) -> Option<String> {
        let provider = match self.provider_for_overridden_spawn(name, overrides) {
            Ok(provider) => provider,
            Err(e) => return Some(format!("Failed to spawn sub-agent: {e}")),
        };
        let tool_executor = Arc::clone(&self.tool_executor);
        let skills = self.filtered_skills_for(name).await;
        let cfg = self.services.orchestration.subagent_config.clone();
        let mut spawn_ctx = self.build_spawn_context(&cfg);
        spawn_ctx.skill_scope = skills.scope;
        // The child resolves the promise; its result is delivered by `poll_subagents`.
        self.ensure_session_durable_ctx().await;
        let mut durable_run = None;
        match resolve_durable_spawn_gate(
            self.services.session.durable_subagent,
            self.services.session.durable_ctx.as_ref(),
            name,
            prompt,
            overrides,
            &self.services.session.durable_subagent_runs,
        )
        .await
        {
            DurableSpawnGate::Fresh { seat, run } => {
                spawn_ctx.durable_resolver = Some(seat);
                durable_run = Some(run);
            }
            DurableSpawnGate::Replayed(result) => {
                return Some(completion_notice(
                    &result.task_id,
                    result.state,
                    &self.replayed_result_text(&result),
                    NoticeOrigin::Journal,
                ));
            }
            DurableSpawnGate::None => {}
        }
        let mgr = self.services.orchestration.subagent_manager.as_mut()?;
        let spawned = mgr
            .spawn(
                name,
                prompt,
                provider,
                tool_executor,
                skills.bodies,
                &cfg,
                spawn_ctx,
            )
            .await;
        self.track_durable_spawn(durable_run, spawned.as_deref().ok())
            .await;
        match spawned {
            Ok(id) => Some(format!(
                "Sub-agent '{name}' started in background (id: {short})",
                short = zeph_common::text::truncate_to_bytes_ref(
                    &id,
                    zeph_common::text::ByteLimit::new(8)
                )
            )),
            Err(e) => Some(format!("Failed to spawn sub-agent: {e}")),
        }
    }

    /// Remember which promise a spawned run resolves; a spawn that never started abandons it.
    async fn track_durable_spawn(
        &mut self,
        run: Option<DurableSubagentRun>,
        task_id: Option<&str>,
    ) {
        let Some(run) = run else { return };
        match task_id {
            Some(id) => {
                self.services
                    .session
                    .durable_subagent_runs
                    .insert(id.to_owned(), run);
            }
            None => claim_durable_delivery(&run).await,
        }
    }

    /// Mark a durable run's result as delivered, so a later identical spawn runs the child again
    /// instead of replaying it (spec-064 §P4).
    async fn consume_durable_subagent_result(&mut self, task_id: &str) {
        if let Some(run) = self.services.session.durable_subagent_runs.remove(task_id) {
            claim_durable_delivery(&run).await;
        }
    }
    /// The scrubbed text of a journaled result: its output on success, otherwise its error.
    fn replayed_result_text(&self, result: &zeph_subagent::SubagentResult) -> String {
        let raw = if result.state == zeph_subagent::SubAgentState::Completed {
            &result.output
        } else {
            result.error.as_deref().unwrap_or("unknown error")
        };
        scrub_subagent_text(
            raw,
            self.services.security.secret_registry.as_deref(),
            &self.services.security.pii_filter,
        )
    }

    /// Deliver a [`DurableSpawnGate::Replayed`] result for a foreground spawn: the user notice,
    /// the TUI completion event, and the journaled output or error text.
    async fn notify_replayed_foreground_subagent(
        &mut self,
        name: &str,
        result: zeph_subagent::SubagentResult,
    ) -> String {
        let success = result.state == zeph_subagent::SubAgentState::Completed;
        let text = self.replayed_result_text(&result);

        let _ = self
            .channel
            .send(&format!(
                "Sub-agent '{name}' replayed from durable journal (already finished before the \
                 parent restarted)."
            ))
            .await;
        let _ = self
            .channel
            .notify_foreground_subagent_completed(&result.task_id, name, success)
            .await;
        text
    }

    async fn handle_agent_spawn_foreground(
        &mut self,
        name: &str,
        prompt: &str,
        overrides: &SpawnOverrides,
    ) -> Option<String> {
        let provider = match self.provider_for_overridden_spawn(name, overrides) {
            Ok(provider) => provider,
            Err(e) => return Some(format!("Failed to spawn sub-agent: {e}")),
        };
        let tool_executor = Arc::clone(&self.tool_executor);
        let skills = self.filtered_skills_for(name).await;
        let cfg = self.services.orchestration.subagent_config.clone();
        // No turn may have wired Ctrl+C yet (first command of a session, #7422).
        self.wire_cancel_bridge(&CancellationToken::new());
        let mut spawn_ctx = self.build_spawn_context(&cfg);
        spawn_ctx.skill_scope = skills.scope;
        if let Some(ask) = self.subagent_ask_user_offer() {
            grant_ask_user(&mut spawn_ctx, ask);
        }
        // The child resolves the promise; its result is delivered by `poll_subagent_until_done`.
        self.ensure_session_durable_ctx().await;
        let mut durable_run = None;
        match resolve_durable_spawn_gate(
            self.services.session.durable_subagent,
            self.services.session.durable_ctx.as_ref(),
            name,
            prompt,
            overrides,
            &self.services.session.durable_subagent_runs,
        )
        .await
        {
            DurableSpawnGate::Fresh { seat, run } => {
                spawn_ctx.durable_resolver = Some(seat);
                durable_run = Some(run);
            }
            DurableSpawnGate::Replayed(result) => {
                return Some(self.notify_replayed_foreground_subagent(name, result).await);
            }
            DurableSpawnGate::None => {}
        }
        let mgr = self.services.orchestration.subagent_manager.as_mut()?;
        let spawned = mgr
            .spawn(
                name,
                prompt,
                provider,
                tool_executor,
                skills.bodies,
                &cfg,
                spawn_ctx,
            )
            .await;
        self.track_durable_spawn(durable_run, spawned.as_deref().ok())
            .await;
        let task_id = match spawned {
            Ok(id) => id,
            Err(e) => return Some(format!("Failed to spawn sub-agent: {e}")),
        };
        let short = zeph_common::text::truncate_to_bytes_ref(
            &task_id,
            zeph_common::text::ByteLimit::new(8),
        )
        .to_owned();
        let _ = self
            .channel
            .send(&format!("Sub-agent '{name}' running... (id: {short})"))
            .await;
        let _ = self
            .channel
            .notify_foreground_subagent_started(&task_id, name)
            .await;
        let label = format!("Sub-agent '{name}'");
        let Some((result, success)) = self.poll_subagent_until_done(&task_id, &label).await else {
            // Manager was dropped mid-poll; emit completed(false) so TUI does not stay stuck.
            let _ = self
                .channel
                .notify_foreground_subagent_completed(&task_id, name, false)
                .await;
            return None;
        };
        let _ = self
            .channel
            .notify_foreground_subagent_completed(&task_id, name, success)
            .await;
        Some(result)
    }
    async fn handle_agent_cancel(&mut self, id: &str) -> Option<String> {
        let mgr = self.services.orchestration.subagent_manager.as_mut()?;
        // Accept prefix match on task_id.
        let ids: Vec<String> = mgr
            .statuses()
            .into_iter()
            .map(|(task_id, _)| task_id)
            .filter(|task_id| task_id.starts_with(id))
            .collect();
        match ids.as_slice() {
            [] => Some(format!("No sub-agent with id prefix '{id}'")),
            [full_id] => {
                let full_id = full_id.clone();
                match mgr.cancel(&full_id) {
                    Ok(()) => {
                        self.consume_durable_subagent_result(&full_id).await;
                        Some(format!("Cancelled sub-agent {full_id}."))
                    }
                    Err(e) => Some(format!("Cancel failed: {e}")),
                }
            }
            _ => Some(format!(
                "Ambiguous id prefix '{id}': matches {} agents",
                ids.len()
            )),
        }
    }
    async fn handle_agent_resume(&mut self, id: &str, prompt: &str) -> Option<String> {
        let cfg = self.services.orchestration.subagent_config.clone();
        // Resolve definition name from transcript meta before spawning so we can
        // look up skills by definition name rather than the UUID prefix (S1 fix).
        let target = {
            let mgr = self.services.orchestration.subagent_manager.as_ref()?;
            match mgr.resume_target(id, &cfg).await {
                Ok(target) => target,
                Err(e) => return Some(format!("Failed to resume sub-agent: {e}")),
            }
        };
        let def_name = target.def_name.clone();
        let skills = self.filtered_skills_for(&def_name).await;
        let provider = match self.provider_for_resume(&target) {
            Ok(provider) => provider,
            Err(e) => return Some(format!("Failed to resume sub-agent: {e}")),
        };
        let tool_executor = Arc::clone(&self.tool_executor);
        // Built before borrowing `subagent_manager` mutably below (build_spawn_context takes
        // `&self`). Previously this call site passed `None`, which meant resumed sub-agents
        // never got a `debug_dump_sink` — their LLM calls went uncaptured by `--debug-dump`
        // even though fresh spawns correctly wired it (#6391). `resume()` reads
        // `max_trust_level`/`inherited_tool_allowlist`/`network_denied`/`debug_dump_sink`/
        // `pre_execution_verifiers` off `spawn_context` (see `manager/spawn.rs::resume`). The
        // allowlist carries the parent's permission-policy and channel allowlists (#7035) and
        // the verifiers carry a grounding-URL snapshot taken now, at resume time.
        self.wire_cancel_bridge(&CancellationToken::new());
        let mut spawn_ctx = self.build_spawn_context(&cfg);
        spawn_ctx.skill_scope = skills.scope;
        if let Some(ask) = self.subagent_ask_user_offer() {
            grant_ask_user(&mut spawn_ctx, ask);
        }
        let mgr = self.services.orchestration.subagent_manager.as_mut()?;
        let (task_id, _) = match mgr
            .resume(
                id,
                prompt,
                provider,
                tool_executor,
                skills.bodies,
                &cfg,
                Some(&spawn_ctx),
            )
            .await
        {
            Ok(pair) => pair,
            Err(e) => return Some(format!("Failed to resume sub-agent: {e}")),
        };
        let short = zeph_common::text::truncate_to_bytes_ref(
            &task_id,
            zeph_common::text::ByteLimit::new(8),
        )
        .to_owned();
        let _ = self
            .channel
            .send(&format!("Resuming sub-agent '{id}'... (new id: {short})"))
            .await;
        let _ = self
            .channel
            .notify_foreground_subagent_started(&task_id, &def_name)
            .await;
        let Some((result, success)) = self
            .poll_subagent_until_done(&task_id, "Resumed sub-agent")
            .await
        else {
            // Manager was dropped mid-poll; emit completed(false) so TUI does not stay stuck.
            let _ = self
                .channel
                .notify_foreground_subagent_completed(&task_id, &def_name, false)
                .await;
            return None;
        };
        let _ = self
            .channel
            .notify_foreground_subagent_completed(&task_id, &def_name, success)
            .await;
        Some(result)
    }
    /// Resolve the skill bodies to inject into a freshly spawned (or resumed) sub-agent's
    /// one-shot system prompt.
    ///
    /// A sub-agent definition with an empty `skills.include` filter inherits every skill in
    /// the registry (documented, intentional — see [`zeph_config::SkillFilter`]). Unlike the
    /// main agent's per-turn skill matcher, these bodies are injected once, at spawn time, with
    /// no relevance ranking and no later opportunity to trim — an unbounded include set can
    /// silently blow the turn-1 context budget (#6421).
    ///
    /// The `subagent_skill_token_budget` cap applies **only** to that empty-include case. A
    /// definition with an explicit, hand-curated `skills.include` list is never capped here —
    /// the operator opted into that specific set on purpose, and applying the same budget would
    /// silently regress configs that were never broken; #6421 is about the *default* (empty)
    /// case only.
    ///
    /// When capped, bodies are accumulated in the order [`zeph_subagent::filter_skills`] returns
    /// them — the registry's directory-walk order, i.e. alphabetical by skill directory name,
    /// **not** relevance-ranked. A task-critical skill whose directory happens to sort late is
    /// systematically the first cut on every default-include spawn; operators who hit this can
    /// curate `include` explicitly or raise the budget. Accumulation is a greedy best-fit, not a
    /// hard prefix cut: an over-budget skill is skipped (not a stopping point), so a smaller
    /// skill later in the order can still be packed in afterward. The first skill is always
    /// included even if it alone exceeds the budget, so a single oversized skill never starves
    /// the whole set. Any skills left out are surfaced via a synthetic marker entry rather than
    /// silently dropped.
    ///
    /// The returned [`SubagentSkills::scope`] is the implicit `load_skill` grant for the
    /// definition (see [`zeph_subagent::filter::implicit_load_skill_scope`]); resource listings
    /// are appended to the bodies only when the sub-agent can actually call `load_skill`.
    pub(super) async fn filtered_skills_for(&mut self, agent_name: &str) -> SubagentSkills {
        let cfg = self.services.orchestration.subagent_config.clone();
        let Some(mut def) = self
            .services
            .orchestration
            .subagent_manager
            .as_ref()
            .and_then(|mgr| {
                mgr.definitions()
                    .iter()
                    .find(|d| d.name == agent_name)
                    .cloned()
            })
        else {
            return SubagentSkills::default();
        };
        for tool in &cfg.default_disallowed_tools {
            if !def.disallowed_tools.contains(tool) {
                def.disallowed_tools.push(tool.clone());
            }
        }
        let def_skills = def.skills.clone();

        // #6713 (S1): this must resolve the trust map fresh rather than reading the cached
        // `trust_snapshot` directly — on the slash-command/@mention spawn path, nothing has
        // run `resolve_trust_map` (or any per-turn trust load) before a sub-agent is spawned,
        // so the cached snapshot can be stale or (on a fresh session) still empty. Same
        // Fresh/LoadFailed fallback policy as `reload_skills` (skill_reload.rs): a load
        // failure reuses the last-known snapshot instead of failing open to Trusted.
        let trust_map = match self.build_skill_trust_map().await {
            crate::agent::trust_commands::SkillTrustMapLoad::Fresh(map) => {
                self.services.skill.trust_snapshot.write().clone_from(&map);
                map
            }
            crate::agent::trust_commands::SkillTrustMapLoad::LoadFailed => {
                tracing::warn!(
                    "filtered_skills_for: trust snapshot load failed, reusing previous \
                     snapshot for sub-agent skill filtering"
                );
                self.services.skill.trust_snapshot.read().clone()
            }
        };
        let trust_levels = crate::skill_invoker::snapshot_map_to_trust_levels(&trust_map);

        let reg = self.services.skill.registry.read();
        let skills = match zeph_subagent::filter_skills(&reg, &def_skills, &trust_levels) {
            Ok(skills) => skills,
            Err(e) => {
                tracing::warn!(error = %e, "skill filtering failed for sub-agent");
                return SubagentSkills::default();
            }
        };
        if skills.is_empty() {
            return SubagentSkills::default();
        }

        let matched: Vec<String> = skills
            .iter()
            .map(|s| s.meta.name.as_str().to_owned())
            .collect();
        let (scope, load_skill_visible) = self.load_skill_grant(&def, &matched);
        let render = |skill: &zeph_skills::loader::Skill| {
            render_subagent_skill_body(skill, load_skill_visible)
        };

        // #6421 scope: only the empty-include "inherit everything" case is capped. An explicit,
        // hand-curated include list is trusted as-is (see doc comment above).
        if !def_skills.include.is_empty() {
            return SubagentSkills {
                bodies: Some(skills.iter().map(render).collect()),
                scope,
            };
        }

        let total = skills.len();
        let budget = self.services.skill.subagent_skill_token_budget;
        let counter = &self.runtime.metrics.token_counter;

        let mut bodies: Vec<String> = Vec::with_capacity(total);
        let mut running_tokens = 0usize;
        let mut omitted_names: Vec<&str> = Vec::new();

        for skill in &skills {
            let rendered = render(skill);
            let skill_tokens = counter.count_tokens(&rendered);
            if !bodies.is_empty() && running_tokens + skill_tokens > budget {
                omitted_names.push(skill.meta.name.as_str());
                continue;
            }
            running_tokens += skill_tokens;
            bodies.push(rendered);
        }

        if !omitted_names.is_empty() {
            let included = bodies.len();
            tracing::warn!(
                agent_name,
                included,
                total,
                budget_tokens = budget,
                "sub-agent skill body budget exceeded; truncated skill set"
            );
            bodies.push(format!(
                "[skill budget: {included}/{total} skills included, budget={budget} tokens — omitted: {}]",
                omitted_names.join(", ")
            ));
        }

        SubagentSkills {
            bodies: Some(bodies),
            scope,
        }
    }
    /// The implicit `load_skill` scope for `def` and whether `load_skill` is callable by the
    /// sub-agent at all (scoped grant or an ordinary policy allow); both are `false`/empty when
    /// the parent executor does not expose `load_skill`.
    fn load_skill_grant(
        &self,
        def: &zeph_subagent::SubAgentDef,
        matched: &[String],
    ) -> (zeph_subagent::SkillScope, bool) {
        let parent_has_load_skill = self
            .tool_executor
            .tool_definitions_erased()
            .iter()
            .any(|d| d.id.as_ref() == "load_skill");
        if !parent_has_load_skill {
            return (zeph_subagent::SkillScope::default(), false);
        }
        let scope = zeph_subagent::filter::implicit_load_skill_scope(def, matched);
        let visible = scope.is_some()
            || zeph_subagent::filter::policy_allows(
                &def.tools,
                &def.disallowed_tools,
                "load_skill",
            );
        (scope.unwrap_or_default(), visible)
    }

    /// The effective delegation mode currently in force (spec 042, issue #5857).
    ///
    /// Reads directly from `subagent_config` (always present, independent of whether a
    /// `SubAgentManager` happens to be constructed) via
    /// [`zeph_config::SubAgentConfig::effective_delegation_mode`], which folds in the
    /// `enabled` outer kill switch. This is the same fold `src/runner.rs` bootstrap applies
    /// before calling `SubAgentManager::set_delegation_mode` — reading it here independently
    /// keeps this choke point correct even where no manager is wired up (e.g. a test harness).
    pub(super) fn effective_delegation_mode(&self) -> zeph_config::DelegationMode {
        self.services
            .orchestration
            .subagent_config
            .effective_delegation_mode()
    }

    /// The session-wide cumulative subagent-spawn budget in force for this session (issue
    /// #6545).
    ///
    /// Returns the `SubAgentManager`'s own budget when a manager is wired (the common case:
    /// CLI/TUI runner), so a manager-side spawn and the ACP `/subagent spawn` chokepoint in
    /// `slash_commands.rs` observe and contribute to the exact same cumulative count. Falls
    /// back to `OrchestrationState::session_spawn_budget` when no manager is wired
    /// (serve/daemon/acp bootstrap paths, or a bare test harness) — fail-closed rather than
    /// unenforced, mirroring [`effective_delegation_mode`][Self::effective_delegation_mode]'s
    /// fallback-to-config precedent above. An accessor rather than a copied handle, so a
    /// future direct `subagent_manager = Some(...)` assignment elsewhere can never
    /// desynchronize two independent budgets.
    pub(super) fn session_budget(&self) -> &zeph_subagent::SessionSpawnBudget {
        self.services
            .orchestration
            .subagent_manager
            .as_ref()
            .map_or(
                &self.services.orchestration.session_spawn_budget,
                zeph_subagent::SubAgentManager::session_budget,
            )
    }

    /// Format the `Session spawns: N/max` (or `N/unlimited`) line shared by
    /// `handle_agent_status` and `handle_agent_list`.
    ///
    /// Must be called before either function's early "no active agents"/"no definitions"
    /// return, not just the non-empty branch — that early return is precisely the state right
    /// after the cap fires under the shipped `max_concurrent = 1` default, which is exactly
    /// when an operator needs to see the count (issue #6545). Reads through
    /// [`session_budget`][Self::session_budget] rather than a manager parameter's own
    /// `session_budget()`, so this stays the only path that resolves which budget instance
    /// applies — both callers happen to have a manager in hand already, but routing through
    /// the accessor avoids a second, parallel resolution path to the same value.
    fn format_session_spawns_line(&self) -> String {
        let max = self
            .services
            .orchestration
            .subagent_config
            .max_spawns_per_session;
        let spawned = self.session_budget().spawned();
        if max == 0 {
            format!("Session spawns: {spawned}/unlimited")
        } else {
            format!("Session spawns: {spawned}/{max}")
        }
    }

    /// Resolve the provider a sub-agent definition selects through its `model` field (#7153).
    ///
    /// - `None` or `inherit`: a clone of the parent's active provider.
    /// - A name found in `[[llm.providers]]`: a provider built from that entry, case-insensitively.
    /// - A name that matches no entry while the registry is wired: [`SubAgentError::UnknownProvider`],
    ///   so nothing is spawned under the wrong model.
    /// - Registry not wired (lightweight embedders): the parent's provider, with a warning.
    ///
    /// # Errors
    ///
    /// Returns [`zeph_subagent::SubAgentError::UnknownProvider`] as described above.
    #[tracing::instrument(name = "core.subagent.resolve_provider", skip_all, fields(def = %def.name))]
    pub(crate) fn resolve_subagent_provider(
        &self,
        def: &zeph_subagent::SubAgentDef,
    ) -> Result<zeph_llm::any::AnyProvider, zeph_subagent::SubAgentError> {
        use super::learning::PoolProviderResolution;

        let Some(zeph_config::ModelSpec::Named(name)) = &def.model else {
            return Ok(self.provider.clone());
        };
        match self.resolve_pool_entry_provider(name) {
            PoolProviderResolution::Resolved(provider) => Ok(self.with_status_source(*provider)),
            PoolProviderResolution::RegistryNotWired => {
                tracing::warn!(
                    def = %def.name,
                    provider = %name,
                    "provider registry not wired, sub-agent inherits the parent provider"
                );
                Ok(self.provider.clone())
            }
            PoolProviderResolution::Unresolvable => {
                Err(zeph_subagent::SubAgentError::UnknownProvider {
                    def_name: def.name.clone(),
                    provider: name.clone(),
                })
            }
        }
    }

    fn with_status_source(
        &self,
        mut provider: zeph_llm::any::AnyProvider,
    ) -> zeph_llm::any::AnyProvider {
        if let Some(tx) = &self.services.session.status_tx {
            provider.set_status_tx(
                tx.clone()
                    .with_source(zeph_llm::status::StatusSource::Provider),
            );
        }
        provider
    }

    fn subagent_definition(&self, def_name: &str) -> Option<&zeph_subagent::SubAgentDef> {
        self.services
            .orchestration
            .subagent_manager
            .as_ref()
            .and_then(|mgr| mgr.definitions().iter().find(|d| d.name == def_name))
    }

    /// Provider for a spawn by definition name; an unknown definition falls through to the
    /// parent provider so the manager reports the missing definition itself.
    #[cfg(feature = "scheduler")]
    pub(super) fn provider_for_spawn(
        &self,
        def_name: &str,
    ) -> Result<zeph_llm::any::AnyProvider, zeph_subagent::SubAgentError> {
        self.provider_for_overridden_spawn(def_name, &SpawnOverrides::default())
    }

    /// Provider for a spawn by definition name, with per-spawn overrides (spec 107).
    ///
    /// Precedence for both provider and effort: override, then definition, then parent.
    ///
    /// An override provider must name a `[[llm.providers]]` entry: unlike a definition's
    /// `model`, it never falls back to the parent.
    pub(super) fn provider_for_overridden_spawn(
        &self,
        def_name: &str,
        overrides: &SpawnOverrides,
    ) -> Result<zeph_llm::any::AnyProvider, zeph_subagent::SubAgentError> {
        use super::learning::PoolProviderResolution;

        let def = self.subagent_definition(def_name);
        let mut provider = match &overrides.provider {
            Some(name) => match self.resolve_pool_entry_provider(name.as_str()) {
                PoolProviderResolution::Resolved(provider) => self.with_status_source(*provider),
                PoolProviderResolution::RegistryNotWired | PoolProviderResolution::Unresolvable => {
                    return Err(zeph_subagent::SubAgentError::UnknownProvider {
                        def_name: def_name.to_owned(),
                        provider: name.as_str().to_owned(),
                    });
                }
            },
            None => match def {
                Some(def) => self.resolve_subagent_provider(def)?,
                None => self.provider.clone(),
            },
        };
        if let Some(effort) = overrides.effort.or_else(|| def.and_then(|d| d.effort)) {
            apply_subagent_effort(&mut provider, def_name, effort);
        }
        Ok(self.metered(provider, zeph_memory::UsageSource::Background))
    }

    /// Provider for a resumed session: the recorded provider and effort, or the definition's
    /// resolution when the transcript records none.
    pub(super) fn provider_for_resume(
        &self,
        target: &zeph_subagent::ResumeTarget,
    ) -> Result<zeph_llm::any::AnyProvider, zeph_subagent::SubAgentError> {
        use super::learning::PoolProviderResolution;

        let recorded = target.provider.as_ref().and_then(|name| {
            if name.as_str().eq_ignore_ascii_case(self.provider.name()) {
                return Some(self.provider.clone());
            }
            if let PoolProviderResolution::Resolved(provider) =
                self.resolve_pool_entry_provider(name.as_str())
            {
                return Some(self.with_status_source(*provider));
            }
            // ASSUMPTION: a recorded name that no longer builds (entry removed, or a routed
            // parent) must not make the session unresumable, so the definition decides again.
            tracing::warn!(
                def = %target.def_name,
                provider = %name,
                "recorded sub-agent provider unavailable, resolving from the definition"
            );
            None
        });
        let Some(mut provider) = recorded else {
            return self.provider_for_overridden_spawn(
                &target.def_name,
                &SpawnOverrides {
                    provider: None,
                    effort: target.effort,
                },
            );
        };
        let effort = target
            .effort
            .or_else(|| self.subagent_definition(&target.def_name)?.effort);
        if let Some(effort) = effort {
            apply_subagent_effort(&mut provider, &target.def_name, effort);
        }
        Ok(self.metered(provider, zeph_memory::UsageSource::Background))
    }

    /// The parent's rendered instruction block for a spawned sub-agent (#7157).
    ///
    /// `[agents] instructions = "none"` is a global kill switch: no block is passed and a
    /// definition cannot opt back in. Under `inherit` the parent's already-resolved blocks are
    /// passed as is (no re-discovery, no disk I/O); the manager lets a definition opt out with
    /// `permissions.instructions: none`. `None` also when the parent has no instruction blocks.
    fn inherited_instructions(
        &self,
        cfg: &zeph_config::SubAgentConfig,
    ) -> Option<zeph_subagent::InheritedInstructions> {
        if cfg.instructions == zeph_config::SubagentInstructions::None {
            return None;
        }
        let rendered = crate::context::render_instruction_blocks(&self.runtime.instructions.blocks);
        let bytes = rendered.len();
        let inherited = zeph_subagent::InheritedInstructions::new(rendered)?;
        tracing::debug!(
            instructions_bytes = bytes,
            approx_tokens = bytes / 4,
            "sub-agent inherits the parent instruction block"
        );
        Some(inherited)
    }

    /// The daily limit for a sub-agent loop; `None` without cost tracking.
    fn subagent_budget_gate(&self) -> Option<Arc<dyn zeph_subagent::BudgetGate>> {
        let metrics = &self.runtime.metrics;
        let tracker = Arc::clone(metrics.cost_tracker.as_ref()?);
        let others = metrics
            .session_usage_queue
            .iter()
            .chain(&metrics.shared_usage_queue)
            .cloned();
        Some(Arc::new(crate::usage_queue::DailyBudgetGate::new(
            tracker,
            metrics.usage_queue.clone(),
            others,
        )))
    }

    /// Build a `SpawnContext` from current agent state for sub-agent spawning.
    pub(super) fn build_spawn_context(
        &self,
        cfg: &zeph_config::SubAgentConfig,
    ) -> zeph_subagent::SpawnContext {
        zeph_subagent::SpawnContext {
            inherited_instructions: self.inherited_instructions(cfg),
            parent_messages: self.extract_parent_messages(cfg),
            parent_cancel: Some(self.runtime.lifecycle.cancel_token.clone()),
            parent_provider_name: {
                let name = &self.runtime.config.active_provider_name;
                if name.is_empty() {
                    None
                } else {
                    Some(name.clone())
                }
            },
            spawn_depth: self.runtime.config.spawn_depth,
            mcp_tool_ids: self
                .services
                .mcp
                .tool_list
                .as_ref()
                .map(zeph_mcp::McpToolListWriter::ids_handle),
            budget_gate: self.subagent_budget_gate(),
            content_isolation: self.runtime.config.security.content_isolation.clone(),
            credential_scrub: self.runtime.config.redact_credentials.into(),
            // Spec 046 FR-012/NFR-007: the sub-agent's PeerToolExecutor constructs its own
            // ExfiltrationGuard from this, mirroring the parent's own exfiltration_guard so
            // peer message bodies are scanned to the same policy as parent-turn LLM output.
            exfiltration_guard: self.runtime.config.security.exfiltration_guard.clone(),
            orchestrator_name: Some("zeph".to_owned()),
            orchestrator_role: Some("orchestrator".to_owned()),
            // Threaded down so sub-agent LLM calls are captured through the same
            // `--debug-dump` pipeline as the top-level agent loop (#6391). `None` when
            // debug dumps are disabled, mirroring the top-level `debug_dumper: None` case.
            // Wrapped in `PiiScrubbingDumpSink` so sub-agent dumps get the same optional
            // `PiiFilter` layer top-level dumps get via `write_chat_debug_dump` — the plain
            // `DebugDumpSink` impl on `DebugDumper` only applies the baseline
            // `scrub_content`/`redact_binary_blobs` pass (#6407).
            debug_dump_sink: self.runtime.debug.debug_dumper.clone().map(|d| {
                Arc::new(crate::debug_dump::PiiScrubbingDumpSink::new(
                    d,
                    self.services.security.pii_filter.clone(),
                )) as Arc<dyn zeph_llm::debug_dump::DebugDumpSink>
            }),
            // Constraint propagation (#3993/#6493): cap the spawned sub-agent's trust to the
            // parent session's own current effective trust level, so a sub-agent can never
            // receive higher privileges than the parent itself currently holds — this is the
            // only production call site that constructs a `SpawnContext`, so every spawn path
            // (foreground, background, and orchestration-driven via
            // `handle_scheduler_spawn_action`) is covered.
            max_trust_level: Some(self.parent_effective_trust_level()),
            // #6701 (RC-5): shared handle to the same `TurnTrustFloor` cell this agent's own
            // `TrustGateExecutor` reads, so the cap above is applied via `fold` (monotonic
            // downgrade) rather than `set_effective_trust` (full overwrite) at spawn/resume —
            // see `SpawnContext::turn_trust_floor`'s doc comment.
            turn_trust_floor: self.services.skill.turn_trust_floor.clone(),
            // This helper's own three callers (`handle_agent_background`,
            // `handle_agent_spawn_foreground`, `handle_agent_resume`) are all dispatched from
            // the explicit `/agent spawn`/`/agent resume` slash command, so `Explicit` is the
            // correct base value here (spec 042, issue #5857). `handle_scheduler_spawn_action`
            // is the sole caller that needs `Autonomous` — it overrides `spawn_ctx.origin`
            // immediately after calling this helper, mirroring how it already overrides
            // `network_denied`/`progress_at` post-construction.
            origin: zeph_subagent::SpawnOrigin::Explicit,
            // #6527: derive a defense-in-depth / tool-visibility narrowing signal from the
            // parent session's own `[tool.permissions]` deny rules. This is NOT the runtime
            // security boundary — every spawned sub-agent's tool executor is a
            // `FilteredToolExecutor` wrapping `Arc::clone(&self.tool_executor)`, which is
            // itself the parent's `TrustGateExecutor`-gated tree (see `agent_setup.rs`
            // `TrustGateExecutor::new(inner, permission_policy.clone())` and `runner.rs`'s
            // `self.tool_executor` wiring). So every child tool call is already re-checked
            // against this same `permission_policy` at call time, regardless of what this
            // field narrows. This field only controls what the child's LLM *sees* in its
            // tool catalog, saving wasted turns on tools that would be denied anyway.
            //
            // INVARIANT (do not break silently): the `None` returns inside
            // `effective_tool_allowlist` (for `ReadOnly` autonomy and for "nothing is
            // wholesale-denied") are safe ONLY because the child inherits the parent's
            // gated executor as described above. If a future refactor gives subagents a
            // fresh/ungated executor (e.g. remote/sandboxed subagents), these `None` returns
            // become real escalation holes — a `ReadOnly` parent would spawn a write-capable
            // child, and an unrestricted-by-rules parent would give the child no runtime
            // gating at all. See `effective_tool_allowlist`'s own doc comment for the full
            // narrowing algorithm and its edge cases.
            inherited_tool_allowlist: inherit_tool_allowlist(
                self.runtime
                    .config
                    .permission_policy
                    .effective_tool_allowlist(
                        self.tool_executor
                            .tool_definitions_erased()
                            .into_iter()
                            .map(|d| zeph_subagent::normalize_tool_id(d.id.as_ref())),
                    ),
                self.runtime.config.channel_tool_allowlist.as_deref(),
            ),
            // #7035: the sub-agent loop runs the same pre-dispatch verifiers as this agent. The
            // grounding URL set is a frozen copy: the parent clears its own set every turn,
            // which must not change what a long-lived sub-agent may fetch. Task-prompt URLs
            // are deliberately not added (the prompt may be LLM-authored).
            pre_execution_verifiers: build_pre_execution_verifiers(
                &self.runtime.config.security.pre_execution_verify,
                Arc::new(parking_lot::RwLock::new(
                    self.services.security.user_provided_urls.read().clone(),
                )),
            )
            .into(),
            // #7055: a sub-agent's pre-dispatch block leaves the same metric, security event and
            // audit row as one in this agent's own loop.
            block_sink: Some(Arc::new(self.pre_dispatch_block_recorder())),
            // #7027: floor of the parent's FULL context, not the windowed `parent_messages`, so a
            // tagged tool result the window dropped (while a quoting assistant turn stayed) still
            // counts.
            inherited_trust: zeph_subagent::max_message_trust(&self.msg.messages),
            ..Default::default()
        }
    }
    /// Compute the parent session's own current effective trust level (issue #6493).
    ///
    /// When a `turn_trust_floor` is wired (#6701), reads it directly — it is the exact same
    /// cell the parent's own `TrustGateExecutor` enforces against, so this is correct by
    /// construction and also observes any mid-turn fold (e.g. an `invoke_skill` of a
    /// Quarantined skill via `SkillTrustGate::resolve_body`, which `active_skill_names` alone
    /// would miss — S3). Falls back to [`crate::agent::context::compute_effective_trust`] (D2,
    /// with the D4 `skill_fallback_mode` guard — S1) only when no floor was wired, e.g. some
    /// test fixtures that construct an `Agent` without `with_turn_trust_floor`.
    fn parent_effective_trust_level(&self) -> zeph_common::SkillTrustLevel {
        if let Some(floor) = &self.services.skill.turn_trust_floor {
            return floor.get();
        }
        let snapshot = self.services.skill.trust_snapshot.read();
        crate::agent::context::compute_effective_trust(
            self.services.skill.skill_fallback_mode,
            &self.services.skill.active_skill_names,
            &snapshot,
        )
    }
    /// Extract recent parent messages for history propagation (Section 5.7 in spec).
    ///
    /// Filters system messages, applies `context_window_turns` and `max_parent_messages` caps,
    /// applies a 25% context window cap using a 4-chars-per-token heuristic, prunes orphaned
    /// `ToolUse`/`ToolResult` pairs at the slice boundary, and optionally sanitizes text parts
    /// through the IPI pipeline according to `parent_context_policy`.
    fn extract_parent_messages(
        &self,
        config: &zeph_config::SubAgentConfig,
    ) -> Vec<zeph_llm::provider::Message> {
        use zeph_config::ParentContextPolicy;
        use zeph_llm::provider::Role;

        if config.parent_context_policy == ParentContextPolicy::None
            || config.context_window_turns == 0
        {
            return Vec::new();
        }

        let non_system: Vec<_> = self
            .msg
            .messages
            .iter()
            .filter(|m| m.role != Role::System)
            .cloned()
            .collect();

        let take_count = config
            .context_window_turns
            .saturating_mul(2)
            .min(config.max_parent_messages);
        let mut msgs = crate::util::last_n(&non_system, take_count).to_vec();

        // Cap at 25% of model context window and prune orphaned tool pairs.
        let max_chars = 128_000usize / 4;
        let requested = msgs.len();
        trim_parent_messages(&mut msgs, max_chars);
        if msgs.len() < requested {
            tracing::info!(
                kept = msgs.len(),
                requested,
                "[subagent] truncated parent history due to token budget or orphan pruning"
            );
        }

        if config.parent_context_policy == ParentContextPolicy::InheritSanitized {
            use zeph_sanitizer::{ContentSource, ContentSourceKind};
            let source =
                ContentSource::new(ContentSourceKind::A2aMessage).with_identifier("parent_history");
            msgs = sanitize_parent_messages(msgs, &self.services.security.sanitizer, &source);
        }

        msgs
    }
    /// Classify a skill directory's source kind using on-disk markers and the bundled allowlist.
    ///
    /// Must be called from a blocking context (uses synchronous FS I/O).
    pub(super) fn classify_source_kind(
        skill_dir: &std::path::Path,
        managed_dir: Option<&std::path::PathBuf>,
        bundled_names: &std::collections::HashSet<String>,
    ) -> zeph_memory::store::SourceKind {
        if managed_dir.is_some_and(|d| skill_dir.starts_with(d)) {
            let skill_name = skill_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let has_marker = skill_dir.join(".bundled").exists();
            if has_marker && bundled_names.contains(skill_name) {
                zeph_memory::store::SourceKind::Bundled
            } else {
                if has_marker {
                    tracing::warn!(
                        skill = %skill_name,
                        "skill has .bundled marker but is not in the bundled skill \
                         allowlist — classifying as Hub"
                    );
                }
                zeph_memory::store::SourceKind::Hub
            }
        } else {
            zeph_memory::store::SourceKind::Local
        }
    }
}

/// Outcome of checking the durable-execution gate before a sub-agent spawn (spec-064 §P4).
enum DurableSpawnGate {
    /// Spawn the child.
    Fresh {
        /// Goes into `SpawnContext::durable_resolver` so the child resolves the promise on exit
        /// (INV-9 channel rule).
        seat: zeph_subagent::DurableResolverSeat,
        /// Claimed once the child's result is delivered.
        run: DurableSubagentRun,
    },
    /// An identical spawn finished but its result never reached the user. The caller must deliver
    /// this result and not spawn, which would repeat the child's LLM and tool calls (#5944). The
    /// promise is already claimed.
    Replayed(zeph_subagent::SubagentResult),
    /// Durable sub-agent support is disabled or failed (logged at `warn`): spawn without durable
    /// wiring.
    None,
}

/// Claim a durable sub-agent result as it is handed over for delivery. The claim precedes the
/// channel send, so a crash in between loses the result; a failed claim is logged and the result
/// may be delivered once more after a restart.
async fn claim_durable_delivery(run: &DurableSubagentRun) {
    if let Err(e) = run.ctx.claim_promise_notification(run.promise_id).await {
        tracing::warn!(error = %e, "durable: failed to mark the sub-agent result as delivered");
    }
}

/// Where the result behind a [`completion_notice`] comes from.
#[derive(Clone, Copy)]
enum NoticeOrigin {
    /// A run of this process.
    Live,
    /// A result journaled before a restart (spec-064 §P4).
    Journal,
}

/// The notice for a background sub-agent that reached `state`; a cancelled or failed run is
/// never reported as completed (#7380, #7572).
fn completion_notice(
    task_id: &str,
    state: zeph_subagent::SubAgentState,
    result: &str,
    origin: NoticeOrigin,
) -> String {
    let id =
        zeph_common::text::truncate_to_bytes_ref(task_id, zeph_common::text::ByteLimit::new(8));
    let (source, no_output) = match origin {
        NoticeOrigin::Live => ("", "no output"),
        NoticeOrigin::Journal => (
            " (replayed from durable journal)",
            "no output, replayed from durable journal",
        ),
    };
    match state {
        zeph_subagent::SubAgentState::Canceled => format!("[sub-agent {id}] canceled{source}"),
        zeph_subagent::SubAgentState::Completed if result.is_empty() => {
            format!("[sub-agent {id}] completed ({no_output})")
        }
        zeph_subagent::SubAgentState::Completed => {
            format!("[sub-agent {id}] completed{source}:\n{result}")
        }
        _ => format!("[sub-agent {id}] failed{source}:\n{result}"),
    }
}

/// Masks secrets and PII in sub-agent-authored text before it reaches an operator-visible
/// channel notice (#6571, #7014, #7021).
///
/// Same order as the live-forward path: exact-value registry masking, then shape-based scrub,
/// then PII scrub when enabled.
pub(super) fn scrub_subagent_text(
    raw: &str,
    registry: Option<&SecretMaskRegistry>,
    pii_filter: &PiiFilter,
) -> String {
    let masked = registry.map_or_else(|| raw.to_owned(), |r| r.mask(raw));
    let scrubbed = scrub_secret_shapes(&masked).into_owned();
    if pii_filter.is_enabled() {
        pii_filter.scrub(&scrubbed).into_owned()
    } else {
        scrubbed
    }
}

/// Check the durable-execution gate for the next sub-agent spawn.
///
/// `runs` are the durable runs this process has not delivered yet; their promises are not offered
/// again. See [`DurableSpawnGate`] for the possible outcomes.
async fn resolve_durable_spawn_gate(
    enabled: bool,
    ctx: Option<&Arc<zeph_durable::DurableContext>>,
    name: &str,
    prompt: &str,
    overrides: &SpawnOverrides,
    runs: &HashMap<String, DurableSubagentRun>,
) -> DurableSpawnGate {
    let Some(ctx) = ctx.filter(|_| enabled) else {
        return DurableSpawnGate::None;
    };
    let run = |promise_id| DurableSubagentRun {
        ctx: Arc::clone(ctx),
        promise_id,
    };
    let held = |id| runs.values().any(|r| r.promise_id == id);
    match zeph_subagent::make_durable_promise(ctx, name, prompt, overrides, held).await {
        Ok(zeph_subagent::DurableSpawn::Fresh {
            seat,
            unresolved_earlier,
            ..
        }) => {
            if unresolved_earlier {
                tracing::warn!(
                    "durable: an earlier identical sub-agent spawn never resolved; spawning again \
                     may duplicate its side effects (#5944 residual v1 gap)"
                );
            }
            DurableSpawnGate::Fresh {
                run: run(seat.promise_id),
                seat,
            }
        }
        Ok(zeph_subagent::DurableSpawn::Replay { promise_id, result }) => {
            claim_durable_delivery(&run(promise_id)).await;
            DurableSpawnGate::Replayed(result)
        }
        Err(e) => {
            tracing::warn!(error = %e, "durable: sub-agent promise failed, spawning without it");
            DurableSpawnGate::None
        }
    }
}

/// Estimates the JSON payload size of a single [`zeph_llm::provider::Message`] for token-budget
/// accounting.
///
/// When `parts` is empty the message is a legacy text-only message and `content.len()` is used
/// directly. Otherwise each part is measured individually so that structured variants (images,
/// tool invocations, thinking blocks) are accounted for rather than relying on the already-flat
/// `content` string, which may not reflect the actual API payload size.
pub(crate) fn estimate_parts_size(m: &zeph_llm::provider::Message) -> usize {
    use zeph_llm::provider::MessagePart;
    if m.parts.is_empty() {
        return m.content.len();
    }
    m.parts
        .iter()
        .map(|p| match p {
            MessagePart::Text { text }
            | MessagePart::Recall { text }
            | MessagePart::CodeContext { text }
            | MessagePart::Summary { text }
            | MessagePart::CrossSession { text }
            | MessagePart::RuntimeNote { text } => text.len(),
            MessagePart::TurnContext(block) => block.text.len(),
            MessagePart::ToolOutput { body, .. } => body.len(),
            MessagePart::ToolUse { id, name, input } => {
                50 + id.as_str().len() + name.len() + input.to_string().len()
            }
            MessagePart::ToolResult {
                tool_use_id,
                content,
                ..
            } => 50 + tool_use_id.as_str().len() + content.len(),
            MessagePart::Image(img) => img.data.len() * 4 / 3,
            MessagePart::ThinkingBlock {
                thinking,
                signature,
            } => 50 + thinking.len() + signature.len(),
            MessagePart::RedactedThinkingBlock { data } => data.len(),
            MessagePart::Compaction { summary } => summary.len(),
            _ => 0,
        })
        .sum()
}

/// Applies token-budget truncation and orphaned-tool-pair repair to a parent message slice.
///
/// Budget truncation keeps the **most recent** messages that fit within `max_chars`
/// (a suffix), so the subagent always receives the freshest context.
///
/// After budget truncation, [`zeph_llm::tool_pairing::repair_window`] repairs any
/// `ToolUse`/`ToolResult` pair left orphaned by the truncation boundary (adjacency-scoped
/// against the immediately preceding/following non-system message — never a global id set,
/// which would wrongly cross-pair an orphan against an unrelated call sharing its id under
/// Ollama-style `call_{i}` id reuse, issue #6770) and drops any leading non-`user` message
/// (Anthropic requires the first non-system message to have role `user`).
///
/// `OrphanAction::Delete` is the default: this slice is a **terminal snapshot** handed to a
/// fresh subagent as `initial_messages`, not a live in-progress window, and `Delete` avoids
/// pushing previously-discarded parent tool output into the subagent's context unsanitized
/// under `ParentContextPolicy::Inherit`, where `sanitize_parent_messages` never runs.
///
/// `Delete`'s leading-role enforcement can annihilate the **entire** window, though: for a
/// canonical `Assistant(ToolUse)`/`User(ToolResult)`-alternating tool-loop parent history (with
/// no other plain-text anchor), the constraints "first non-system message is `user`" and "no
/// orphaned `ToolResult`" are jointly unsatisfiable by deletion alone — repeatedly dropping the
/// leading non-`user` message re-orphans the next `ToolResult` in turn, all the way down to
/// empty. This is reachable in practice (`extract_parent_messages` slices by message count, not
/// role alignment, so roughly half of count-based cuts into a tool-heavy history start on
/// `Assistant`), and it would silently deliver **zero** parent context for a user-configured
/// `ParentContextPolicy::Inherit`/`InheritSanitized` — a functional failure, not the graceful
/// `[System, User(task_prompt)]` degradation `ParentContextPolicy::None` already produces on
/// purpose. So `Delete` runs first on a scratch copy; if (and only if) it would annihilate a
/// non-empty window, repair falls back to `DowngradeToText` on the original, un-repaired
/// messages instead, so the leading orphan survives as a `user`-role text anchor. This fallback
/// is strictly safer under `ParentContextPolicy::InheritSanitized` than the paired case already
/// is: `sanitize_parent_messages` runs after this function and sanitizes only
/// `MessagePart::Text`, so a downgraded orphan gets sanitized where a paired native
/// `ToolResult` does not. Under `ParentContextPolicy::Inherit` the residual exposure is exactly
/// one orphaned `ToolResult`'s content — qualitatively identical to every *paired* `ToolResult`
/// that policy already forwards verbatim; there is no security boundary between "tool output
/// whose `ToolUse` fell inside the count-based slice" and "tool output whose `ToolUse` fell
/// outside it".
pub(crate) fn trim_parent_messages(msgs: &mut Vec<zeph_llm::provider::Message>, max_chars: usize) {
    use zeph_llm::provider::{MessagePart, Role};
    use zeph_llm::tool_pairing::{OrphanAction, repair_window};

    // Runtime notes carry the parent's stale per-iteration state (tool budget) and turn
    // context carries the parent's directives and retrieved memory; a subagent must never
    // inherit either.
    for m in msgs.iter_mut() {
        m.parts.retain(|p| {
            !matches!(
                p,
                MessagePart::RuntimeNote { .. } | MessagePart::TurnContext(_)
            )
        });
    }

    // Token-budget cap: keep the most recent messages that fit within max_chars.
    // We iterate from the end (newest) and drain from the front once the budget is exceeded,
    // so the subagent always receives the most recent context rather than stale early messages.
    let mut total_chars = 0usize;
    let mut drop_before = 0usize; // index of the first message to keep
    for (i, m) in msgs.iter().enumerate().rev() {
        total_chars += estimate_parts_size(m);
        if total_chars > max_chars {
            drop_before = i + 1;
            break;
        }
    }
    if drop_before > 0 {
        msgs.drain(..drop_before);
    }

    let had_content = msgs.iter().any(|m| m.role != Role::System);
    let mut candidate = msgs.clone();
    let report = repair_window(&mut candidate, OrphanAction::Delete);

    if had_content && !candidate.iter().any(|m| m.role != Role::System) {
        // Delete annihilated the whole window (pure tool-loop parent history, see the doc
        // comment above) — fall back to DowngradeToText on the un-repaired original so the
        // leading orphan survives as a user-role text anchor instead of delivering zero parent
        // context.
        let fallback = repair_window(msgs, OrphanAction::DowngradeToText);
        if fallback.parts_repaired > 0 {
            tracing::debug!(
                orphans = fallback.parts_repaired,
                "[subagent] Delete would have emptied the parent context window; \
                 downgraded orphaned parts to text anchors instead"
            );
        }
        return;
    }

    if report.parts_repaired > 0 {
        tracing::debug!(
            orphans = report.parts_repaired,
            "[subagent] pruned orphaned ToolUse/ToolResult parts from parent context boundary"
        );
    }
    *msgs = candidate;
}

/// Sanitize text parts of `msgs` through the IPI pipeline.
///
/// Only [`MessagePart::Text`] parts are passed through the sanitizer; structured parts
/// (`ToolUse`, `ToolResult`, `Recall`, `CodeContext`) are left untouched.  After sanitization
/// the message `content` field is rebuilt to stay consistent with the updated parts.
fn sanitize_parent_messages(
    mut msgs: Vec<zeph_llm::provider::Message>,
    sanitizer: &zeph_sanitizer::ContentSanitizer,
    source: &zeph_sanitizer::ContentSource,
) -> Vec<zeph_llm::provider::Message> {
    use zeph_llm::provider::MessagePart;
    for msg in &mut msgs {
        let mut changed = false;
        for part in &mut msg.parts {
            if let MessagePart::Text { text } = part {
                let clean = sanitizer.sanitize(text, source.clone());
                if clean.body != *text {
                    *text = clean.body;
                    changed = true;
                }
            }
        }
        if changed {
            msg.rebuild_content();
        }
    }
    msgs
}

impl<C: Channel + Send + 'static> zeph_commands::SubagentAccess for Agent<C> {
    // ----- /agent, @mention -----

    fn handle_agent_dispatch<'a>(
        &'a mut self,
        input: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Option<String>, zeph_commands::CommandError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            match self.dispatch_agent_command(input).await {
                Some(Err(e)) => Err(zeph_commands::CommandError::new(e.to_string())),
                Some(Ok(())) | None => Ok(None),
            }
        })
    }

    // ----- /agents -----

    fn handle_agents<'a>(
        &'a mut self,
        args: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<String, zeph_commands::CommandError>>
                + Send
                + 'a,
        >,
    > {
        use zeph_commands::handlers::agents_fleet::{FleetEntry, format_fleet_section};
        use zeph_subagent::AgentsCommand;

        let args_owned = args.trim().to_owned();
        Box::pin(async move {
            // Fleet view: bare `/agents` or `/agents fleet` shows autonomous sessions + definitions.
            let show_fleet = args_owned.is_empty() || args_owned == "fleet";

            let fleet_section = if show_fleet {
                let snapshots = self.services.autonomous_registry.list();
                let entries: Vec<FleetEntry> = snapshots
                    .into_iter()
                    .map(|s| FleetEntry {
                        goal_id: s.goal_id,
                        goal_text_short: s.goal_text_short,
                        state: s.state,
                        turns_executed: s.turns_executed,
                        max_turns: s.max_turns,
                        elapsed: s.elapsed,
                    })
                    .collect();
                format_fleet_section(&entries)
            } else {
                String::new()
            };

            // Sub-agent definitions section.
            let definitions_section = if show_fleet || args_owned == "list" {
                self.handle_agents_definitions_list()
            } else {
                // CRUD subcommands: show, create, edit, delete.
                match AgentsCommand::parse(&format!("/agents {args_owned}")) {
                    Ok(cmd) => self.handle_agents_crud(cmd),
                    Err(e) => e.to_string(),
                }
            };

            let mut out = fleet_section;
            if !definitions_section.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&definitions_section);
            }

            if out.is_empty() {
                "No active autonomous sessions or sub-agent definitions found."
                    .clone_into(&mut out);
            }

            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use zeph_tools::registry::ToolDef;
    use zeph_tools::{ErasedToolExecutor, ToolCall};

    use super::*;
    use crate::agent::agent_tests::*;

    // ── resolve_subagent_secret tests (#5941/#5942) ─────────────────────────

    fn agent_with_custom_secret(stored_key: &str, value: &str) -> Agent<MockChannel> {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        agent.services.skill.available_custom_secrets.insert(
            stored_key.to_owned(),
            crate::vault::Secret::new(value.to_owned()),
        );
        agent
    }

    #[test]
    fn resolve_subagent_secret_exact_match() {
        let agent = agent_with_custom_secret("my_key", "the-value");
        let resolved = agent.resolve_subagent_secret("my_key");
        assert_eq!(
            resolved.map(|s| s.expose().to_owned()),
            Some("the-value".to_owned())
        );
    }

    #[test]
    fn resolve_subagent_secret_normalizes_dash_to_underscore() {
        // Stored key is underscored (as produced by ZEPH_SECRET_<NAME> normalization);
        // the sub-agent may request it with dashes instead.
        let agent = agent_with_custom_secret("my_api_key", "dash-value");
        let resolved = agent.resolve_subagent_secret("my-api-key");
        assert_eq!(
            resolved.map(|s| s.expose().to_owned()),
            Some("dash-value".to_owned())
        );
    }

    #[test]
    fn resolve_subagent_secret_normalizes_case() {
        let agent = agent_with_custom_secret("upper_key", "case-value");
        let resolved = agent.resolve_subagent_secret("UPPER_KEY");
        assert_eq!(
            resolved.map(|s| s.expose().to_owned()),
            Some("case-value".to_owned())
        );
    }

    #[test]
    fn resolve_subagent_secret_missing_key_returns_none() {
        let agent = agent_with_custom_secret("known_key", "value");
        assert!(agent.resolve_subagent_secret("unknown_key").is_none());
    }

    #[test]
    fn resolve_subagent_secret_empty_map_returns_none() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let agent = Agent::new(provider, channel, registry, None, 5, executor);
        assert!(agent.resolve_subagent_secret("anything").is_none());
    }

    /// The spawn context carries the parent's live MCP registry handle, so a sub-agent classifies
    /// MCP results against the same registry as the parent (#7075).
    #[test]
    fn build_spawn_context_shares_the_parent_mcp_registry_handle() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let mut agent = Agent::new(
            provider,
            channel,
            registry,
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        let cfg = zeph_config::SubAgentConfig::default();
        assert!(agent.build_spawn_context(&cfg).mcp_tool_ids.is_none());

        let (writer, _reader) = zeph_mcp::McpToolList::new(Vec::new());
        agent.services.mcp.tool_list = Some(writer);
        let handle = agent
            .build_spawn_context(&cfg)
            .mcp_tool_ids
            .expect("handle must be present once a tool list is attached");

        agent.services.mcp.set_tools(vec![zeph_mcp::McpTool {
            server_id: "srv".into(),
            name: "late".to_owned(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: zeph_config::mcp_security::ToolSecurityMeta::default(),
        }]);
        assert!(
            handle.contains("srv_late"),
            "a handle taken before a tool list change must see it"
        );
    }

    /// Agent with `durable_ctx` populated via the real `ensure_session_durable_ctx` bootstrap
    /// path (mirrors `durable_bootstrap::tests::agent_with_conversation`), with
    /// `durable_subagent` set per `subagent_enabled` — used to test the FR-003/US-002 seat
    /// wiring gate at `resolve_durable_spawn_gate`, not just the config-to-builder plumbing.
    async fn agent_with_durable_ctx_ready(subagent_enabled: bool) -> Agent<MockChannel> {
        let provider = mock_provider(vec!["ok".into()]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        agent.services.memory.persistence.conversation_id = Some(zeph_memory::ConversationId(42));
        agent.services.session.durable_agent_turns_config = Some(zeph_config::DurableConfig {
            enabled: true,
            agent_turns: true,
            ..zeph_config::DurableConfig::default()
        });
        agent.services.session.durable_agent_turns_db_url = Some(":memory:".to_owned());
        agent.services.session.durable_subagent = subagent_enabled;

        agent.ensure_session_durable_ctx().await;
        assert!(
            agent.services.session.durable_ctx.is_some(),
            "test setup: durable_ctx must be populated before exercising the seat gate"
        );
        agent
    }

    async fn gate_for(agent: &Agent<MockChannel>) -> DurableSpawnGate {
        resolve_durable_spawn_gate(
            agent.services.session.durable_subagent,
            agent.services.session.durable_ctx.as_ref(),
            "helper",
            "do work",
            &SpawnOverrides::default(),
            &agent.services.session.durable_subagent_runs,
        )
        .await
    }

    /// Open the promise of a `helper` / `do work` spawn, as a parent does before it crashes.
    async fn open_child_promise(agent: &Agent<MockChannel>) -> zeph_subagent::DurableResolverSeat {
        let ctx = agent.services.session.durable_ctx.clone().unwrap();
        let spawn = zeph_subagent::make_durable_promise(
            &ctx,
            "helper",
            "do work",
            &SpawnOverrides::default(),
            |_| false,
        )
        .await
        .unwrap();
        let zeph_subagent::DurableSpawn::Fresh { seat, .. } = spawn else {
            panic!("test setup: run 1 must be fresh and yield a resolver seat");
        };
        seat
    }

    /// Resolve a successful `helper` / `do work` child and flush the journal.
    async fn finish_child(agent: &Agent<MockChannel>, output: &str, task: &str) {
        resolve_child(agent, &Ok(output.to_owned()), task).await;
    }

    /// Resolve a `helper` / `do work` child and flush the journal.
    async fn resolve_child(
        agent: &Agent<MockChannel>,
        loop_result: &Result<String, zeph_subagent::SubAgentError>,
        task: &str,
    ) {
        let seat = open_child_promise(agent).await;
        zeph_subagent::resolve_durable_promise(seat, task, loop_result).await;
        flush_journal(agent).await;
    }

    async fn flush_journal(agent: &Agent<MockChannel>) {
        agent
            .services
            .session
            .durable_writer
            .as_ref()
            .unwrap()
            .flush()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn seat_wired_when_subagent_enabled_and_durable_ctx_populated() {
        let agent = Box::pin(agent_with_durable_ctx_ready(true)).await;

        let gate = gate_for(&agent).await;

        assert!(
            matches!(gate, DurableSpawnGate::Fresh { .. }),
            "US-002: [durable] subagent=true with a populated durable_ctx must yield a seat, \
             not just wire the config-to-builder plumbing"
        );
    }

    #[tokio::test]
    async fn seat_absent_when_subagent_disabled() {
        let agent = Box::pin(agent_with_durable_ctx_ready(false)).await;

        let gate = gate_for(&agent).await;

        assert!(
            matches!(gate, DurableSpawnGate::None),
            "FR-008: durable_subagent=false must keep the seat gate closed even when \
             durable_ctx is populated"
        );
    }

    // ── #5944 end-to-end replay regression tests ────────────────────────────
    //
    // These simulate a real parent-process restart: two *separate* `Agent` instances
    // pointed at the same on-disk sqlite durable journal and the same `conversation_id`,
    // so the second instance's `DurableContext` genuinely re-derives the first's
    // `ExecutionId`/`PromiseId` (mirrors `finished_child_replays_to_identical_spawn_until_claimed`
    // in `zeph-subagent/src/durable.rs`, but at the `handle_agent_background`/
    // `handle_agent_spawn_foreground` call-site level rather than the adapter level).

    fn subagent_def(name: &str) -> zeph_subagent::SubAgentDef {
        use zeph_subagent::def::{SkillFilter, SubAgentPermissions, ToolPolicy};
        use zeph_subagent::hooks::SubagentHooks;

        zeph_subagent::SubAgentDef {
            name: name.to_owned(),
            description: "A helper bot".into(),
            model: None,
            effort: None,
            tools: ToolPolicy::InheritAll,
            disallowed_tools: vec![],
            permissions: SubAgentPermissions::default(),
            skills: SkillFilter::default(),
            system_prompt: "You are helpful.".into(),
            hooks: SubagentHooks::default(),
            memory: None,
            source: None,
            file_path: None,
        }
    }

    /// Builds an `Agent` wired for durable sub-agent spawns against a real sqlite file at
    /// `db_url`, with a `SubAgentManager` carrying a single "helper" definition so
    /// `handle_agent_background`/`handle_agent_spawn_foreground` can run past the gate check.
    async fn agent_with_durable_and_manager(
        db_url: &str,
        conversation_id: i64,
    ) -> Agent<MockChannel> {
        let provider = mock_provider(vec!["ok".into()]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        agent.services.memory.persistence.conversation_id =
            Some(zeph_memory::ConversationId(conversation_id));
        agent.services.session.durable_agent_turns_config = Some(zeph_config::DurableConfig {
            enabled: true,
            agent_turns: true,
            ..zeph_config::DurableConfig::default()
        });
        agent.services.session.durable_agent_turns_db_url = Some(db_url.to_owned());
        agent.services.session.durable_subagent = true;

        let mut mgr = zeph_subagent::SubAgentManager::new(4);
        mgr.definitions_mut().push(subagent_def("helper"));
        agent.services.orchestration.subagent_manager = Some(mgr);

        agent.ensure_session_durable_ctx().await;
        assert!(
            agent.services.session.durable_ctx.is_some(),
            "test setup: durable_ctx must be populated before exercising the handler"
        );
        agent
    }

    #[tokio::test]
    async fn handle_agent_background_replays_finished_child_without_respawning() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();

        // "Run 1": the child finishes and resolves its promise before the parent crashes.
        let agent1 = Box::pin(agent_with_durable_and_manager(&db_url, 100)).await;
        finish_child(&agent1, "child finished before crash", "task-e2e-01").await;
        // Drop run 1 to release its process-exclusivity lock on the execution (INV-15, #6122) —
        // a real crash closes the process's file descriptors (and thus the flock) before the
        // restarted parent below re-opens the same execution; without this, run 2's
        // `open_execution_exclusive` would see run 1 as still live and correctly refuse to open.
        drop(agent1);

        // "Run 2": a brand-new `Agent` (simulating the restarted parent) with the same
        // conversation_id and db file re-derives the same promise and must see it resolved.
        let mut agent2 = Box::pin(agent_with_durable_and_manager(&db_url, 100)).await;

        let resp = agent2
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(
            resp.contains("replayed from durable journal"),
            "expected a replay notice, got: {resp}"
        );
        assert!(
            resp.contains("child finished before crash"),
            "expected the journaled output to be surfaced, got: {resp}"
        );
        assert!(
            agent2
                .services
                .orchestration
                .subagent_manager
                .as_ref()
                .unwrap()
                .statuses()
                .is_empty(),
            "mgr.spawn must not be called when the child result is replayed"
        );
    }

    #[tokio::test]
    async fn handle_agent_spawn_foreground_replays_finished_child_without_respawning() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();

        // "Run 1": the child finishes and resolves its promise before the parent crashes.
        let agent1 = Box::pin(agent_with_durable_and_manager(&db_url, 200)).await;
        finish_child(&agent1, "foreground child output", "task-e2e-02").await;
        // Drop run 1 to release its process-exclusivity lock on the execution (INV-15, #6122) —
        // see the comment in `handle_agent_background_replays_finished_child_without_respawning`.
        drop(agent1);

        // "Run 2": a brand-new `Agent` re-derives the same promise and must see it resolved,
        // returning the journaled output directly instead of spawning and polling a new child.
        let mut agent2 = Box::pin(agent_with_durable_and_manager(&db_url, 200)).await;

        let resp = agent2
            .handle_agent_spawn_foreground("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert_eq!(resp, "foreground child output");
        assert!(
            agent2
                .channel
                .sent_messages()
                .iter()
                .any(|m| m.contains("replayed from durable journal")),
            "expected the replay notice to be sent to the channel"
        );
        assert_eq!(
            agent2.channel.notify_completed_calls().len(),
            1,
            "expected exactly one TUI completion notification on the first replay"
        );
        assert!(
            agent2
                .services
                .orchestration
                .subagent_manager
                .as_ref()
                .unwrap()
                .statuses()
                .is_empty(),
            "mgr.spawn must not be called when the child result is replayed"
        );
        drop(agent2);

        // "Run 3": the result was delivered, so the same command runs a new child (#7557).
        let mut agent3 = Box::pin(agent_with_durable_and_manager(&db_url, 200)).await;

        let resp = agent3
            .handle_agent_spawn_foreground("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(resp.starts_with("Sub-agent 'helper' completed: "), "{resp}");
        assert!(!resp.contains("foreground child output"), "{resp}");
        assert!(
            !agent3
                .channel
                .sent_messages()
                .iter()
                .any(|m| m.contains("replayed from durable journal")),
            "a delivered result must not be replayed"
        );
    }

    /// Run one process that spawns `prompt` in the background and waits for its delivery.
    async fn spawn_and_deliver(db_url: &str, base: i64, prompt: &str) -> String {
        let mut agent = Box::pin(agent_with_durable_and_manager(db_url, base)).await;
        let resp = agent
            .handle_agent_background("helper", prompt, &SpawnOverrides::default())
            .await
            .unwrap();
        if resp.contains("started in background") {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while agent.poll_subagents().await.is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the background sub-agent must finish");
        }
        resp
    }

    /// #7557: a delivered result must not answer a later spawn, neither a different one nor a
    /// repetition of the same command.
    #[tokio::test]
    async fn delivered_subagent_result_is_not_replayed_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();

        let first = Box::pin(spawn_and_deliver(&db_url, 400, "alpha")).await;
        assert!(first.contains("started in background"), "{first}");

        let different = Box::pin(spawn_and_deliver(&db_url, 400, "beta")).await;
        assert!(different.contains("started in background"), "{different}");

        let identical = Box::pin(spawn_and_deliver(&db_url, 400, "alpha")).await;
        assert!(identical.contains("started in background"), "{identical}");
    }

    #[tokio::test]
    async fn identical_spawns_of_one_process_get_their_own_children() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let mut agent = Box::pin(agent_with_durable_and_manager(&db_url, 500)).await;

        for _ in 0..2 {
            let resp = agent
                .handle_agent_background("helper", "alpha", &SpawnOverrides::default())
                .await
                .unwrap();
            assert!(resp.contains("started in background"), "{resp}");
            // Resolved but not delivered yet.
            wait_for_child_tasks(&agent).await;
        }
    }

    /// Wait until no sub-agent task is running, so nothing can resolve a promise any more.
    async fn wait_for_child_tasks(agent: &Agent<MockChannel>) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mgr = agent
                .services
                .orchestration
                .subagent_manager
                .as_ref()
                .unwrap();
            while mgr.statuses().iter().any(|(id, _)| mgr.is_task_running(id)) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the background sub-agent tasks must end");
    }

    /// An agent whose background `helper` child waits for a model answer that never comes.
    async fn agent_with_running_child(db_url: &str, base: i64) -> Agent<MockChannel> {
        let mut agent = Box::pin(agent_with_durable_and_manager(db_url, base)).await;
        agent.provider = zeph_llm::any::AnyProvider::Mock(
            zeph_llm::mock::MockProvider::with_responses(vec!["late".into()]).with_delay(60_000),
        );
        let resp = agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(resp.contains("started in background"), "{resp}");
        agent
    }

    /// #7557: a run cancelled by quit or session close must not answer the next identical spawn.
    #[tokio::test]
    async fn subagent_cancelled_by_shutdown_runs_again_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let mut agent = Box::pin(agent_with_running_child(&db_url, 600)).await;

        agent.shutdown().await;
        wait_for_child_tasks(&agent).await;
        drop(agent);

        Box::pin(assert_runs_again(&db_url, 600)).await;
    }

    #[tokio::test]
    async fn subagent_cancelled_by_clear_runs_again_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let mut agent = Box::pin(agent_with_running_child(&db_url, 700)).await;

        agent.reset_conversation(false, true).await.unwrap();
        wait_for_child_tasks(&agent).await;
        drop(agent);

        Box::pin(assert_runs_again(&db_url, 700)).await;
    }

    /// Restart the parent and repeat `do work`: it must start a child, not replay a result.
    async fn assert_runs_again(db_url: &str, base: i64) {
        let resp = Box::pin(spawn_and_deliver(db_url, base, "do work")).await;
        assert!(resp.contains("started in background"), "{resp}");
    }

    #[tokio::test]
    async fn collected_foreground_reply_is_not_replayed_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let mut agent = Box::pin(agent_with_durable_and_manager(&db_url, 800)).await;

        let resp = agent
            .handle_agent_spawn_foreground("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(resp.starts_with("Sub-agent 'helper' completed: "), "{resp}");
        drop(agent);

        Box::pin(assert_runs_again(&db_url, 800)).await;
    }

    #[tokio::test]
    async fn failed_foreground_reply_is_not_replayed_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let mut agent = Box::pin(agent_with_durable_and_manager(&db_url, 900)).await;
        agent.provider = zeph_llm::any::AnyProvider::Mock(zeph_llm::mock::MockProvider::failing());

        let resp = agent
            .handle_agent_spawn_foreground("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(resp.starts_with("Sub-agent 'helper' failed: "), "{resp}");
        // The child resolves its promise after it publishes the failure.
        wait_for_child_tasks(&agent).await;
        drop(agent);

        Box::pin(assert_runs_again(&db_url, 900)).await;
    }

    #[tokio::test]
    async fn result_discarded_by_cancel_is_not_replayed_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let mut agent = Box::pin(agent_with_durable_and_manager(&db_url, 1000)).await;

        let resp = agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(resp.contains("started in background"), "{resp}");
        wait_for_child_tasks(&agent).await;
        let mgr = agent.services.orchestration.subagent_manager.as_ref();
        let id = mgr.unwrap().statuses()[0].0.clone();
        let reply = agent.handle_agent_cancel(&id).await.unwrap();
        assert!(reply.starts_with("Cancelled"), "{reply}");
        drop(agent);

        Box::pin(assert_runs_again(&db_url, 1000)).await;
    }

    /// A spawn that never started must not be taken for one that may have run.
    #[tokio::test]
    async fn failed_spawn_abandons_its_promise() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let mut agent = Box::pin(agent_with_durable_and_manager(&db_url, 1100)).await;
        let mut full = zeph_subagent::SubAgentManager::new(0);
        full.definitions_mut().push(subagent_def("helper"));
        agent.services.orchestration.subagent_manager = Some(full);

        let resp = agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(resp.starts_with("Failed to spawn sub-agent"), "{resp}");
        drop(agent);

        let restarted = Box::pin(agent_with_durable_and_manager(&db_url, 1100)).await;
        // The gate only logs the flag, so ask the adapter.
        let ctx = restarted.services.session.durable_ctx.clone().unwrap();
        let spawn = zeph_subagent::make_durable_promise(
            &ctx,
            "helper",
            "do work",
            &SpawnOverrides::default(),
            |_| false,
        )
        .await
        .unwrap();
        assert!(matches!(
            spawn,
            zeph_subagent::DurableSpawn::Fresh {
                unresolved_earlier: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn handle_agent_background_resumed_still_pending_falls_back_to_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();

        // "Run 1": the promise is created (child spawned) but never resolved — simulates a
        // child that was still genuinely running (or lost) when the parent crashed.
        let agent1 = Box::pin(agent_with_durable_and_manager(&db_url, 300)).await;
        let _unresolved = open_child_promise(&agent1).await;
        agent1
            .services
            .session
            .durable_writer
            .as_ref()
            .unwrap()
            .flush()
            .await
            .unwrap();
        // Drop run 1 to release its process-exclusivity lock on the execution (INV-15, #6122) —
        // see the comment in `handle_agent_background_replays_finished_child_without_respawning`.
        drop(agent1);

        // "Run 2": resumed execution observes the same promise still pending — per the
        // documented v1 scope boundary (INV-9: no way to recover an orphaned resolver token)
        // the gate must degrade to a plain spawn rather than replay or block indefinitely.
        let mut agent2 = Box::pin(agent_with_durable_and_manager(&db_url, 300)).await;

        let resp = agent2
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(
            resp.contains("started in background"),
            "still-pending resumed promise must fall back to a normal spawn, got: {resp}"
        );
        assert_eq!(
            agent2
                .services
                .orchestration
                .subagent_manager
                .as_ref()
                .unwrap()
                .statuses()
                .len(),
            1,
            "exactly one real spawn must occur on the still-pending fallback path"
        );
    }

    // ── build_spawn_context: debug_dump_sink wiring (#6391) ─────────────────

    #[test]
    fn build_spawn_context_leaves_debug_dump_sink_none_without_dumper() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let agent = Agent::new(
            provider,
            channel,
            registry,
            None,
            5,
            MockToolExecutor::no_tools(),
        );

        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        assert!(
            ctx.debug_dump_sink.is_none(),
            "no DebugDumper configured, so SpawnContext must carry no sink"
        );
    }

    #[tokio::test]
    async fn build_spawn_context_wires_debug_dump_sink_when_dumper_present() {
        let dir = tempfile::tempdir().unwrap();
        let dumper =
            crate::debug_dump::DebugDumper::new(dir.path(), crate::debug_dump::DumpFormat::Raw)
                .unwrap();

        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let mut agent = Agent::new(
            provider,
            channel,
            registry,
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.runtime.debug.debug_dumper = Some(dumper);

        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        let sink = ctx
            .debug_dump_sink
            .expect("a configured DebugDumper must be threaded into SpawnContext");

        // Exercise the sink through the trait, same as `zeph-subagent`'s agent loop would —
        // proves the wiring produces a working `Arc<dyn DebugDumpSink>`, not just `Some(_)`.
        let id = sink.dump_request("mock", &[], &[], serde_json::Value::Null);
        sink.dump_response(id, &zeph_llm::provider::ChatResponse::text("ok"));
    }

    // ── build_spawn_context: inherited_tool_allowlist wiring (#6527) ────────

    #[test]
    fn build_spawn_context_leaves_inherited_tool_allowlist_none_by_default() {
        // Default PermissionPolicy has no rules, so no tool is wholesale-denied — must
        // stay None, not Some(full universe) (§2a: would freeze InheritAll children).
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools().with_definitions(vec![ToolDef {
            id: "bash".into(),
            description: "shell".into(),
            schema: schemars::Schema::default(),
            invocation: zeph_tools::registry::InvocationHint::ToolCall,
            output_schema: None,
            server_id: None,
        }]);
        let agent = Agent::new(provider, channel, registry, None, 5, executor);

        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        assert!(ctx.inherited_tool_allowlist.is_none());
    }

    #[test]
    fn build_spawn_context_populates_inherited_tool_allowlist_from_parent_policy() {
        // A wholesale-Deny rule on the parent's own PermissionPolicy must narrow
        // SpawnContext::inherited_tool_allowlist, dropping the denied tool but keeping
        // everything else in the parent's tool universe.
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools().with_definitions(vec![
            ToolDef {
                id: "bash".into(),
                description: "shell".into(),
                schema: schemars::Schema::default(),
                invocation: zeph_tools::registry::InvocationHint::ToolCall,
                output_schema: None,
                server_id: None,
            },
            ToolDef {
                id: "read".into(),
                description: "read a file".into(),
                schema: schemars::Schema::default(),
                invocation: zeph_tools::registry::InvocationHint::ToolCall,
                output_schema: None,
                server_id: None,
            },
        ]);
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let mut rules = std::collections::HashMap::new();
        rules.insert(
            "bash".to_owned(),
            vec![zeph_config::tools::PermissionRule {
                pattern: "*".to_owned(),
                action: zeph_config::tools::PermissionAction::Deny,
            }],
        );
        agent.runtime.config.permission_policy = zeph_tools::PermissionPolicy::new(rules)
            .with_autonomy(zeph_config::tools::AutonomyLevel::Supervised);

        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        let allowlist = ctx
            .inherited_tool_allowlist
            .expect("a wholesale-denied bash tool must produce a narrowed Some(set)");
        assert!(!allowlist.contains("bash"));
        assert!(allowlist.contains("read"));
    }

    #[test]
    fn build_spawn_context_applies_channel_allowlist_under_default_policy() {
        // Default permission policy yields `None`; a naive `Option` combinator would keep
        // `None` and let the sub-agent call tools the parent blocks on this channel (#7035).
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let mut agent = Agent::new(
            provider,
            channel,
            registry,
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.runtime.config.channel_tool_allowlist = Some(vec!["read".to_owned()]);

        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        let expected: std::collections::HashSet<String> = ["read".to_owned()].into();
        assert_eq!(ctx.inherited_tool_allowlist, Some(expected));
    }

    #[test]
    fn build_spawn_context_rebuilds_the_parents_verifier_list() {
        let agent = verifier_agent();
        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        assert!(
            !ctx.pre_execution_verifiers.is_empty(),
            "default config enables the pre-execution verifiers"
        );
        let names = |v: &[Box<dyn zeph_tools::PreExecutionVerifier>]| {
            v.iter().map(|x| x.name()).collect::<Vec<_>>()
        };
        assert_eq!(
            names(&ctx.pre_execution_verifiers),
            names(&agent.tool_orchestrator.pre_execution_verifiers)
        );
    }

    #[test]
    fn build_spawn_context_floor_covers_messages_the_window_dropped() {
        use zeph_llm::provider::{Message, Role};

        let mut agent = verifier_agent();
        let mut tagged = Message::from_legacy(Role::User, "scraped page");
        tagged.metadata.trust_level =
            Some(zeph_common::trust_level::TurnContextTrust::ExternalUntrusted.as_u8());
        agent.msg.messages.push(tagged);
        for i in 0..6 {
            agent
                .msg
                .messages
                .push(Message::from_legacy(Role::Assistant, format!("reply {i}")));
        }
        let cfg = zeph_config::SubAgentConfig {
            context_window_turns: 1,
            ..zeph_config::SubAgentConfig::default()
        };

        let ctx = agent.build_spawn_context(&cfg);

        assert!(
            ctx.parent_messages
                .iter()
                .all(|m| m.metadata.trust_level.is_none()),
            "the tagged message must be outside the handed-over window"
        );
        assert_eq!(
            ctx.inherited_trust,
            Some(zeph_common::trust_level::TurnContextTrust::ExternalUntrusted)
        );
    }

    #[test]
    fn build_spawn_context_floor_is_none_without_tagged_messages() {
        let agent = verifier_agent();
        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        assert_eq!(ctx.inherited_trust, None);
    }

    #[tokio::test]
    async fn spawn_context_block_sink_records_into_parent_metrics() {
        let (tx, rx) = tokio::sync::watch::channel(crate::metrics::MetricsSnapshot::default());
        let agent = verifier_agent().with_metrics(tx);
        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        let sink = ctx.block_sink.expect("the parent wires its recorder");

        sink.record(zeph_tools::PreDispatchBlock {
            tool: zeph_common::ToolName::new("read"),
            verifier: "firewall",
            reason: "blocked path".to_owned(),
            args_json: "{}".to_owned(),
            attribution: zeph_tools::CallAttribution::default(),
        })
        .await;

        let snap = rx.borrow();
        assert_eq!(snap.pre_execution_blocks, 1);
        let event = snap.security_events.back().expect("a security event");
        assert_eq!(
            event.category,
            zeph_common::SecurityEventCategory::PreExecutionBlock
        );
        assert_eq!(event.source, "read");
        assert_eq!(event.detail, "firewall: blocked path");
    }

    #[tokio::test]
    async fn spawn_context_block_sink_writes_an_audit_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let cfg = zeph_tools::AuditConfig {
            enabled: true,
            destination: zeph_tools::AuditDestination::File(path.clone()),
            ..Default::default()
        };
        let logger = Arc::new(
            zeph_tools::AuditLogger::from_config(&cfg, false)
                .await
                .unwrap(),
        );
        let agent = verifier_agent().with_audit_logger(Arc::clone(&logger));
        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());

        ctx.block_sink
            .expect("the parent wires its recorder")
            .record(zeph_tools::PreDispatchBlock {
                tool: zeph_common::ToolName::new("read"),
                verifier: "firewall",
                reason: "blocked path".to_owned(),
                args_json: r#"{"file_path":"/etc/passwd"}"#.to_owned(),
                attribution: zeph_tools::CallAttribution::default(),
            })
            .await;

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("\"type\":\"blocked\""), "{content}");
        assert!(content.contains("pre_execution_block"), "{content}");
        assert!(content.contains("firewall: blocked path"), "{content}");
    }

    fn verifier_agent() -> Agent<MockChannel> {
        Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        )
        .with_security(
            zeph_config::SecurityConfig::default(),
            zeph_config::TimeoutConfig::default(),
        )
    }

    fn fetch_blocked(verifiers: &[Box<dyn zeph_tools::PreExecutionVerifier>], url: &str) -> bool {
        verifiers.iter().any(|v| {
            matches!(
                v.verify("fetch", &serde_json::json!({ "url": url })),
                zeph_tools::VerificationResult::Block { .. }
            )
        })
    }

    #[test]
    fn spawn_context_grounding_set_is_frozen_at_spawn() {
        const URL_A: &str = "https://example.com/a";
        const URL_B: &str = "https://example.com/b";
        let agent = verifier_agent();
        agent
            .services
            .security
            .user_provided_urls
            .write()
            .insert(URL_A.to_owned());

        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());

        // The parent clears its set every turn; the sub-agent's snapshot must not follow.
        agent.services.security.user_provided_urls.write().clear();
        assert!(fetch_blocked(
            &agent.tool_orchestrator.pre_execution_verifiers,
            URL_A
        ));
        assert!(!fetch_blocked(&ctx.pre_execution_verifiers, URL_A));

        // A URL the parent learns after spawn is not grounded for the sub-agent.
        agent
            .services
            .security
            .user_provided_urls
            .write()
            .insert(URL_B.to_owned());
        assert!(fetch_blocked(&ctx.pre_execution_verifiers, URL_B));
    }

    #[test]
    fn inherit_tool_allowlist_covers_all_four_arms_and_drops_non_canonical_channel_names() {
        let set =
            |names: &[&str]| -> HashSet<String> { names.iter().map(|n| (*n).to_owned()).collect() };
        assert_eq!(inherit_tool_allowlist(None, None), None);
        assert_eq!(
            inherit_tool_allowlist(Some(set(&["read"])), None),
            Some(set(&["read"]))
        );
        assert_eq!(
            inherit_tool_allowlist(None, Some(&["read".to_owned()])),
            Some(set(&["read"]))
        );
        // The parent matches names exactly, so a non-canonical entry never authorizes a tool.
        assert_eq!(
            inherit_tool_allowlist(None, Some(&["Bash(cargo *)".to_owned()])),
            Some(HashSet::new())
        );
        assert_eq!(
            inherit_tool_allowlist(None, Some(&["READ".to_owned()])),
            Some(HashSet::new())
        );
        assert_eq!(
            inherit_tool_allowlist(
                Some(set(&["read", "bash"])),
                Some(&["READ".to_owned(), "write".to_owned()])
            ),
            Some(HashSet::new())
        );
        assert_eq!(
            inherit_tool_allowlist(
                Some(set(&["read", "bash"])),
                Some(&["read".to_owned(), "write".to_owned()])
            ),
            Some(set(&["read"]))
        );
        assert_eq!(
            inherit_tool_allowlist(None, Some(&[])),
            Some(HashSet::new()),
            "an empty channel list blocks everything, like the parent"
        );
    }

    // ── build_spawn_context: trust-level constraint propagation (#6493) ─────

    #[test]
    fn build_spawn_context_leaves_max_trust_level_trusted_when_no_active_skills() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let agent = Agent::new(
            provider,
            channel,
            registry,
            None,
            5,
            MockToolExecutor::no_tools(),
        );

        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        assert_eq!(
            ctx.max_trust_level,
            Some(zeph_common::SkillTrustLevel::Trusted),
            "with no active skills this turn, the parent's own effective trust is Trusted, \
             so the cap must impose no additional restriction"
        );
    }

    #[test]
    fn build_spawn_context_caps_trust_to_least_trusted_active_skill() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let mut agent = Agent::new(
            provider,
            channel,
            registry,
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.services.skill.active_skill_names = vec![
            crate::agent::state::skill_name("trusted-skill"),
            crate::agent::state::skill_name("evil-skill"),
        ];
        agent.services.skill.trust_snapshot.write().insert(
            "trusted-skill".into(),
            crate::skill_invoker::SkillTrustSnapshot {
                trust_level: zeph_common::SkillTrustLevel::Trusted,
                requires_trust_check: false,
                blake3_hash: String::new(),
            },
        );
        agent.services.skill.trust_snapshot.write().insert(
            "evil-skill".into(),
            crate::skill_invoker::SkillTrustSnapshot {
                trust_level: zeph_common::SkillTrustLevel::Quarantined,
                requires_trust_check: false,
                blake3_hash: String::new(),
            },
        );

        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        assert_eq!(
            ctx.max_trust_level,
            Some(zeph_common::SkillTrustLevel::Quarantined),
            "the cap must be the LEAST-trusted of all active skills this turn (weakest-link), \
             matching the fold `apply_skill_trust_and_gating` applies to the parent's own gate"
        );
    }

    /// #6701 (S1): before this fix, `parent_effective_trust_level` folded raw
    /// `active_skill_names` with no `skill_fallback_mode` guard. In retrieval-fallback mode
    /// `active_skill_names` is every registered skill (Quarantined/Blocked included), so a
    /// subagent spawned during a fallback-mode turn would have been capped to Quarantined or
    /// worse — a new lockout regression the D4 guard on the parent's OWN gate did not cover.
    #[test]
    fn build_spawn_context_ignores_fallback_mode_registry_trust_for_cap() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let mut agent = Agent::new(
            provider,
            channel,
            registry,
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        // Simulate retrieval-fallback mode: every registered skill is "active" for catalog
        // purposes, including one the operator has Blocked.
        agent.services.skill.skill_fallback_mode = true;
        agent.services.skill.active_skill_names = vec![
            crate::agent::state::skill_name("trusted-skill"),
            crate::agent::state::skill_name("blocked-skill"),
        ];
        agent.services.skill.trust_snapshot.write().insert(
            "blocked-skill".into(),
            crate::skill_invoker::SkillTrustSnapshot {
                trust_level: zeph_common::SkillTrustLevel::Blocked,
                requires_trust_check: false,
                blake3_hash: String::new(),
            },
        );

        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        assert_eq!(
            ctx.max_trust_level,
            Some(zeph_common::SkillTrustLevel::Trusted),
            "skill_fallback_mode must force the subagent cap to Trusted regardless of registry \
             contents, matching the D4 guard applied to the parent's own gate"
        );
    }

    /// #6701 (S1/S3): when a `turn_trust_floor` is wired, `parent_effective_trust_level` must
    /// read it directly rather than recompute from `active_skill_names` — this is what makes
    /// it observe a mid-turn fold (e.g. an `invoke_skill` of a Quarantined skill) that
    /// `active_skill_names` alone would miss, and is also immune to the S1 fallback-mode bug
    /// since the floor itself is already fallback-mode-aware.
    #[test]
    fn build_spawn_context_reads_wired_turn_trust_floor_directly() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let mut agent = Agent::new(
            provider,
            channel,
            registry,
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        // No active skills and skill_fallback_mode is false — the no-floor fallback path would
        // compute Trusted here. Wire a floor that was independently folded to Quarantined
        // (e.g. by a mid-turn invoke_skill) to prove the floor wins.
        let floor = zeph_common::TurnTrustFloor::new(zeph_common::SkillTrustLevel::Trusted);
        floor.fold(zeph_common::SkillTrustLevel::Quarantined);
        agent.services.skill.turn_trust_floor = Some(floor);

        let ctx = agent.build_spawn_context(&zeph_config::SubAgentConfig::default());
        assert_eq!(
            ctx.max_trust_level,
            Some(zeph_common::SkillTrustLevel::Quarantined),
            "a wired turn_trust_floor must be read directly, reflecting mid-turn folds that \
             active_skill_names alone cannot see"
        );
    }

    /// Records every `set_effective_trust` call — unlike `MockToolExecutor`, which falls
    /// through to the trait's no-op default. Used by
    /// [`spawning_a_subagent_caps_trust_to_parent_effective_level`] to observe the trust level
    /// that actually reached the sub-agent's tool executor through the REAL production spawn
    /// path (`handle_agent_background` → `build_spawn_context` → `SubAgentManager::spawn` →
    /// `FilteredToolExecutor::set_effective_trust` → this executor, the same `Arc` the parent
    /// itself uses), not a hand-built `SpawnContext` in a unit test.
    #[derive(Default)]
    struct TrustRecordingExecutor {
        recorded: Arc<Mutex<Option<zeph_tools::SkillTrustLevel>>>,
    }

    impl ToolExecutor for TrustRecordingExecutor {
        fn execute(
            &self,
            _response: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        fn set_skill_env(&self, _env: Option<std::collections::HashMap<String, String>>) {}

        fn set_effective_trust(&self, level: zeph_tools::SkillTrustLevel) {
            *self.recorded.lock().unwrap() = Some(level);
        }

        zeph_tools::tool_executor_no_inner_defaults!();
    }

    #[tokio::test]
    async fn spawning_a_subagent_caps_trust_to_parent_effective_level() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = TrustRecordingExecutor::default();
        let recorded = Arc::clone(&executor.recorded);
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let mut mgr = zeph_subagent::SubAgentManager::new(4);
        mgr.definitions_mut().push(subagent_def("helper"));
        agent.services.orchestration.subagent_manager = Some(mgr);

        // Parent's own current trust is restricted this turn by an active Quarantined skill.
        // The row is persisted through a real (in-memory) `SemanticMemory` store rather than
        // written directly to `trust_snapshot`, because `handle_agent_background` now calls
        // `filtered_skills_for`, which resolves the trust map fresh from the store on every
        // spawn (#6713 S1) — a direct write to the cache would just be clobbered by that fresh
        // (and, with no memory attached, empty) load before `build_spawn_context` reads it.
        let memory = test_memory_for_trust().await;
        memory
            .sqlite()
            .upsert_skill_trust(
                "evil-skill",
                zeph_common::SkillTrustLevel::Quarantined,
                zeph_memory::store::SourceKind::Local,
                None,
                None,
                "hash-evil",
            )
            .await
            .unwrap();
        agent = agent.with_memory(memory, zeph_memory::ConversationId(1), 50, 5, 50);
        agent.services.skill.active_skill_names =
            vec![crate::agent::state::skill_name("evil-skill")];

        let resp = agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await;
        assert!(
            resp.is_some_and(|r| r.contains("started in background")),
            "test setup: the real production spawn path must succeed"
        );

        assert_eq!(
            *recorded.lock().unwrap(),
            Some(zeph_tools::SkillTrustLevel::Quarantined),
            "a sub-agent spawned while the parent's own effective trust is Quarantined must \
             never receive a higher (Trusted) effective trust on its own tool executor — \
             #6493's escalation gap"
        );
    }

    // ── S2 (#6527 critic): spawned sub-agent shares the parent's gated executor ──

    /// Records every tool call it receives via a shared counter cloned out *before*
    /// `Agent::new` takes ownership of the executor. Only a literal `Arc::clone` of this
    /// same allocation (not a fresh/ungated executor of the same shape) can increment the
    /// caller's copy of the counter — proving the sub-agent's tool call reached the exact
    /// same executor instance the parent itself holds.
    #[derive(Default)]
    struct RecordingExecutor {
        calls: Mutex<u32>,
    }

    impl ToolExecutor for RecordingExecutor {
        fn execute(
            &self,
            _response: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        #[expect(
            clippy::unused_async_trait_impl,
            reason = "execute_tool_call implements the trait-required async signature while completing synchronously"
        )]
        async fn execute_tool_call(
            &self,
            call: &ToolCall,
        ) -> Result<Option<ToolOutput>, ToolError> {
            *self.calls.lock().unwrap() += 1;
            Ok(Some(ToolOutput {
                tool_name: call.tool_id.clone(),
                summary: "ran".into(),
                blocks_executed: 1,
                ..Default::default()
            }))
        }

        fn set_skill_env(&self, _env: Option<std::collections::HashMap<String, String>>) {}

        zeph_tools::tool_executor_no_inner_defaults!();
    }

    #[tokio::test]
    async fn spawning_a_subagent_tool_call_reaches_parents_own_executor() {
        // Backs the invariant comment on `build_spawn_context`'s `inherited_tool_allowlist`
        // wiring: `effective_tool_allowlist`'s `None` returns are safe only because the
        // child's tool calls are re-checked by whatever gates the parent's own
        // `self.tool_executor` (a `TrustGateExecutor` in production). This test proves the
        // production spawn path (`handle_agent_background` → `SubAgentManager::spawn` →
        // `FilteredToolExecutor` wrapping `Arc::clone(&self.tool_executor)`) really does
        // route the child's tool call through the SAME executor allocation the parent
        // holds, not a fresh/ungated one.
        use zeph_llm::provider::{ChatResponse, ToolUseRequest};

        let (mock, _counter) = MockProvider::default().with_tool_use(vec![
            ChatResponse::tool_use(
                None,
                vec![ToolUseRequest {
                    id: "call-1".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command": "echo hi"}),
                }],
            ),
            ChatResponse::text("final answer"),
        ]);

        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let recorder = Arc::new(RecordingExecutor::default());
        let mut agent = Agent::new(
            AnyProvider::Mock(mock),
            channel,
            registry,
            None,
            5,
            RecordingExecutor::default(),
        );
        // Replace with the tracked Arc so the test can observe calls made against the exact
        // instance the production spawn path clones via `Arc::clone(&self.tool_executor)`.
        agent.tool_executor = Arc::clone(&recorder) as Arc<dyn ErasedToolExecutor>;

        let mut mgr = zeph_subagent::SubAgentManager::new(4);
        mgr.definitions_mut().push(subagent_def("helper"));
        agent.services.orchestration.subagent_manager = Some(mgr);

        let resp = agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await;
        assert!(
            resp.is_some_and(|r| r.contains("started in background")),
            "test setup: the real production spawn path must succeed"
        );

        for _ in 0..50 {
            if !agent.poll_subagents().await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        assert!(
            *recorder.calls.lock().unwrap() >= 1,
            "the sub-agent's tool call must reach the parent's own tool executor instance, \
             proving no fresh/ungated executor is substituted for the child"
        );
    }

    // ── #6570: background subagent completion notifies the view layer ────────────

    /// `notify_completed_subagents` (the `/agent bg` background-poll path, distinct from the
    /// foreground `handle_agent_spawn_foreground`/`handle_agent_resume` paths) must call
    /// `Channel::notify_background_subagent_completed` with the agent's definition name and
    /// success flag, in addition to the plain-text notice. Channels that support a manually
    /// opened subagent view (e.g. the TUI sidebar) rely on this to reset the view once the
    /// `SubAgentManager` entry backing it disappears, instead of leaving the transcript pane
    /// stalled forever.
    #[tokio::test]
    async fn notify_completed_subagents_notifies_channel_of_background_completion() {
        let provider = mock_provider(vec!["done".into()]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let mut mgr = zeph_subagent::SubAgentManager::new(4);
        mgr.definitions_mut().push(subagent_def("helper"));
        agent.services.orchestration.subagent_manager = Some(mgr);

        let resp = agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await;
        assert!(
            resp.is_some_and(|r| r.contains("started in background")),
            "test setup: the background spawn must succeed"
        );

        let mut notified = Vec::new();
        for _ in 0..50 {
            agent.notify_completed_subagents().await.unwrap();
            notified = agent.channel.notify_background_completed_calls();
            if !notified.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        assert_eq!(
            notified.len(),
            1,
            "exactly one background-completion notification must be recorded"
        );
        let (_task_id, name, success) = &notified[0];
        assert_eq!(name, "helper");
        assert!(
            *success,
            "MockProvider's clean text response must be treated as a success"
        );
    }

    // ── #6571: generic secret shape masked in the completion notice ──────────

    /// A sub-agent that fabricates or echoes an API-key-shaped string in its final response
    /// must not have it forwarded verbatim in the plain-text completion notice sent via
    /// `channel.send` — the same class of leak #6571 reported for the live-forward path
    /// (`zeph-subagent::forward::sanitize_text`), but on the completion-notice surface instead.
    #[tokio::test]
    async fn notify_completed_subagents_masks_generic_secret_shape_in_notice() {
        // Two responses: a text-only first turn always draws a one-time nudge to use tools
        // (`handle_no_tool_response`, `turns == 1 && !any_tool_called`), so the completion
        // notice reflects the *second* queued response, not the first.
        let provider = mock_provider(vec![
            "thinking about it".into(),
            "here is a key: sk-test-abc123def456, use it wisely".into(),
        ]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let mut mgr = zeph_subagent::SubAgentManager::new(4);
        mgr.definitions_mut().push(subagent_def("helper"));
        agent.services.orchestration.subagent_manager = Some(mgr);

        let resp = agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await;
        assert!(
            resp.is_some_and(|r| r.contains("started in background")),
            "test setup: the background spawn must succeed"
        );

        let mut sent = Vec::new();
        for _ in 0..50 {
            agent.notify_completed_subagents().await.unwrap();
            sent = agent.channel.sent_messages();
            if !sent.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let notice = sent
            .iter()
            .find(|m| m.contains("completed"))
            .expect("a completion notice must have been sent");
        assert!(
            !notice.contains("sk-test-abc123def456"),
            "generic secret-shaped string must not appear verbatim in the completion notice: {notice}"
        );
        assert!(
            notice.contains("[REDACTED]"),
            "masked placeholder must be present in the completion notice: {notice}"
        );
    }

    // ── #7014: every sub-agent notice path scrubs secret shapes ──────────────

    const AWS_KEY: &str = "AKIA1234567890ABCDEF";

    async fn replayed_agent(
        db_url: &str,
        base: i64,
        output: &str,
        task: &str,
    ) -> Agent<MockChannel> {
        let agent1 = Box::pin(agent_with_durable_and_manager(db_url, base)).await;
        finish_child(&agent1, output, task).await;
        drop(agent1);
        Box::pin(agent_with_durable_and_manager(db_url, base)).await
    }

    #[test]
    fn peer_message_notice_and_inbox_body_mask_secret_shape() {
        use zeph_subagent::peer::{AgentId, PeerGroupId, PeerMessage};
        let agent = Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        let mut msg = PeerMessage {
            sender_id: AgentId::Task("sib".into()),
            sender_name: "sib".into(),
            target_id: AgentId::Root(PeerGroupId::Session),
            body: format!("found {AWS_KEY} in the page"),
            sent_at: chrono::Utc::now(),
        };
        let notice = agent.sanitize_peer_message(&mut msg);
        assert!(!notice.contains(AWS_KEY), "{notice}");
        assert!(!msg.body.contains(AWS_KEY), "{}", msg.body);
        assert!(msg.body.contains("[REDACTED]"), "{}", msg.body);
    }

    #[test]
    fn scrub_subagent_text_masks_aws_key_shape() {
        let pii = PiiFilter::new(zeph_config::PiiFilterConfig::default());
        let out = scrub_subagent_text(&format!("key {AWS_KEY} end"), None, &pii);
        assert!(!out.contains(AWS_KEY), "{out}");
    }

    #[test]
    fn scrub_subagent_text_masks_registered_shapeless_secret_and_pii() {
        use zeph_sanitizer::secret_mask::SecretCategory;

        let registry = SecretMaskRegistry::new();
        registry.register("DB_PASS", "hunter2-plain-value", SecretCategory::Password);
        let pii = PiiFilter::new(zeph_config::PiiFilterConfig {
            enabled: true,
            ..Default::default()
        });

        let out = scrub_subagent_text(
            "pass hunter2-plain-value mail user@example.com",
            Some(&registry),
            &pii,
        );

        assert!(!out.contains("hunter2-plain-value"), "{out}");
        assert!(!out.contains("user@example.com"), "{out}");
    }

    #[tokio::test]
    async fn background_durable_replay_notice_masks_secret_shape() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let mut agent = Box::pin(replayed_agent(
            &db_url,
            100,
            &format!("leaked {AWS_KEY}"),
            "task-7014-a",
        ))
        .await;

        let resp = agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(resp.contains("replayed from durable journal"), "{resp}");
        assert!(!resp.contains(AWS_KEY), "{resp}");
    }

    /// #7572: a journaled failure must not be reported as a completion without output.
    #[tokio::test]
    async fn background_durable_replay_reports_failed_child() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let agent1 = Box::pin(agent_with_durable_and_manager(&db_url, 1200)).await;
        let failure = Err(zeph_subagent::SubAgentError::Spawn(format!(
            "boom {AWS_KEY}"
        )));
        resolve_child(&agent1, &failure, "task-7572").await;
        drop(agent1);
        let mut agent = Box::pin(agent_with_durable_and_manager(&db_url, 1200)).await;

        let resp = agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();

        assert!(
            resp.starts_with("[sub-agent task-757] failed (replayed from durable journal):\n"),
            "{resp}"
        );
        assert!(resp.contains("spawn failed: boom [REDACTED]"), "{resp}");
        assert!(!resp.contains(AWS_KEY), "{resp}");
    }

    /// A cancelled run never resolves its promise (spec-064 §P4), so the journaled `Canceled`
    /// result is written by hand: it must still not be reported as completed.
    #[tokio::test]
    async fn background_durable_replay_reports_canceled_child() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let agent1 = Box::pin(agent_with_durable_and_manager(&db_url, 1300)).await;
        let seat = open_child_promise(&agent1).await;
        let canceled = zeph_subagent::SubagentResult {
            task_id: "task-cancel".to_owned(),
            output: "partial output".to_owned(),
            error: None,
            state: zeph_subagent::SubAgentState::Canceled,
        };
        seat.handle
            .resolve(seat.promise_id, &seat.token, canceled)
            .await
            .unwrap();
        flush_journal(&agent1).await;
        drop(agent1);
        let mut agent = Box::pin(agent_with_durable_and_manager(&db_url, 1300)).await;

        let resp = agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();

        assert_eq!(
            resp,
            "[sub-agent task-can] canceled (replayed from durable journal)"
        );
    }

    #[tokio::test]
    async fn foreground_durable_replay_masks_secret_shape() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = dir.path().join("durable.db").to_string_lossy().into_owned();
        let mut agent = Box::pin(replayed_agent(
            &db_url,
            200,
            &format!("leaked {AWS_KEY}"),
            "task-7014-b",
        ))
        .await;

        let resp = agent
            .handle_agent_spawn_foreground("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(!resp.contains(AWS_KEY), "{resp}");
        assert!(resp.contains("[REDACTED]"), "{resp}");
    }

    #[tokio::test]
    async fn foreground_reply_and_status_mask_secret_shape() {
        let provider = mock_provider(vec![
            "thinking about it".into(),
            format!("here is a key: {AWS_KEY}"),
        ]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        let mut mgr = zeph_subagent::SubAgentManager::new(4);
        mgr.definitions_mut().push(subagent_def("helper"));
        agent.services.orchestration.subagent_manager = Some(mgr);

        let resp = agent
            .handle_agent_spawn_foreground("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        assert!(resp.contains("completed"), "{resp}");
        assert!(!resp.contains(AWS_KEY), "{resp}");
        assert!(resp.contains("[REDACTED]"), "{resp}");

        // A foreground run leaves the manager once collected, so `/agent status` is checked on a
        // finished run that no poll has reaped yet.
        let provider = mock_provider(vec![
            "thinking about it".into(),
            format!("here is a key: {AWS_KEY}"),
        ]);
        let mut agent = agent_with_helper(provider);
        agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let mgr = agent.services.orchestration.subagent_manager.as_ref();
                let finished = mgr
                    .unwrap()
                    .statuses()
                    .iter()
                    .all(|(_, status)| status.state == zeph_subagent::SubAgentState::Completed);
                if finished {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the background run must complete");

        let status = agent.handle_agent_status().unwrap();
        assert!(!status.contains(AWS_KEY), "{status}");
        assert!(status.contains("[REDACTED]"), "{status}");
    }

    // ── #7422 / #7407: cancelled and failed runs ─────────────────────────────

    fn agent_with_helper(provider: zeph_llm::any::AnyProvider) -> Agent<MockChannel> {
        let mut agent = Agent::new(
            provider,
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        let mut mgr = zeph_subagent::SubAgentManager::new(4);
        mgr.definitions_mut().push(subagent_def("helper"));
        agent.services.orchestration.subagent_manager = Some(mgr);
        agent
    }

    #[tokio::test]
    async fn foreground_spawn_as_first_command_is_cancelled_by_ctrl_c() {
        let slow = zeph_llm::mock::MockProvider::default().with_delay(60_000);
        let mut agent = agent_with_helper(zeph_llm::any::AnyProvider::Mock(slow));
        let signal = agent.cancel_signal();

        let overrides = SpawnOverrides::default();
        let run = Box::pin(agent.handle_agent_spawn_foreground("helper", "do work", &overrides));
        let interrupt = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            signal.notify_waiters();
        };
        let (reply, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(run, interrupt)
        })
        .await
        .expect("ctrl+c must end the foreground run");

        assert_eq!(reply.as_deref(), Some("Sub-agent 'helper' was cancelled."));
        let statuses = agent
            .services
            .orchestration
            .subagent_manager
            .as_ref()
            .unwrap()
            .statuses();
        assert!(
            statuses
                .iter()
                .all(|(_, s)| s.state == zeph_subagent::SubAgentState::Canceled),
            "the sub-agent itself must be cancelled, not only the wait"
        );
        let notices = completion_notices_after_reap(&mut agent).await;
        assert!(notices.is_empty(), "{notices:?}");
    }

    /// Poll until every sub-agent is reaped, then return the completion notices sent.
    async fn completion_notices_after_reap(agent: &mut Agent<MockChannel>) -> Vec<String> {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                agent.notify_completed_subagents().await.unwrap();
                let mgr = agent.services.orchestration.subagent_manager.as_ref();
                if mgr.unwrap().statuses().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("every sub-agent must become collectable");
        agent
            .channel
            .sent_messages()
            .into_iter()
            .filter(|m| m.starts_with("[sub-agent "))
            .collect()
    }

    #[tokio::test]
    async fn failed_foreground_run_is_not_announced_again() {
        let mut agent = agent_with_helper(zeph_llm::any::AnyProvider::Mock(
            zeph_llm::mock::MockProvider::failing(),
        ));
        let reply = Box::pin(agent.handle_agent_spawn_foreground(
            "helper",
            "do work",
            &SpawnOverrides::default(),
        ))
        .await
        .unwrap();

        assert!(reply.contains("failed"), "{reply}");
        let notices = completion_notices_after_reap(&mut agent).await;
        assert!(notices.is_empty(), "{notices:?}");
        assert!(
            agent
                .services
                .orchestration
                .reported_subagent_runs
                .is_empty()
        );
    }

    #[tokio::test]
    async fn completed_foreground_run_replies_with_its_full_result_and_no_notice() {
        let full = "long result ".repeat(30);
        let mut agent = agent_with_helper(mock_provider(vec!["thinking".into(), full.clone()]));
        let reply = Box::pin(agent.handle_agent_spawn_foreground(
            "helper",
            "do work",
            &SpawnOverrides::default(),
        ))
        .await
        .unwrap();

        assert!(reply.contains(&full), "{reply}");
        let notices = completion_notices_after_reap(&mut agent).await;
        assert!(notices.is_empty(), "{notices:?}");
        let mgr = agent.services.orchestration.subagent_manager.as_ref();
        assert!(mgr.is_some_and(|m| m.statuses().is_empty()));
    }

    /// A run that published `Completed` while its task cannot end until the sender is used.
    async fn agent_with_unsaved_run(
        answer: String,
    ) -> (Agent<MockChannel>, String, std::sync::mpsc::Sender<()>) {
        let mut agent = agent_with_helper(mock_provider(vec!["thinking".into(), answer]));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let config = agent.services.orchestration.subagent_config.clone();
        let provider = agent.provider.clone();
        let executor = Arc::clone(&agent.tool_executor);
        let mgr = agent.services.orchestration.subagent_manager.as_mut();
        let mgr = mgr.unwrap();
        let task_id = mgr
            .spawn_for_task(
                "helper",
                "do work",
                provider,
                executor,
                None,
                &config,
                zeph_subagent::SpawnContext::default(),
                move |_, _| {
                    let _ = released.recv();
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while mgr
                .statuses()
                .iter()
                .any(|(_, s)| s.state != zeph_subagent::SubAgentState::Completed)
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the run must publish its final state");
        (agent, task_id, release)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_while_a_completed_run_is_saved_keeps_its_result() {
        let full = "long result ".repeat(30);
        let (mut agent, task_id, release) = Box::pin(agent_with_unsaved_run(full.clone())).await;
        agent.runtime.lifecycle.cancel_token.cancel();
        let limit = std::time::Duration::from_secs(5);

        let wait = Box::pin(agent.poll_subagent_until_done(&task_id, "Sub-agent"));
        let (reply, success) = tokio::time::timeout(limit, wait)
            .await
            .expect("a cancel must end the wait")
            .unwrap();
        assert!(success, "{reply}");
        assert!(reply.contains("result follows"), "{reply}");
        tokio::time::timeout(limit, agent.notify_completed_subagents())
            .await
            .expect("the background poll must not wait for the task")
            .unwrap();
        assert_eq!(agent.channel.sent_messages(), Vec::<String>::new());

        release.send(()).unwrap();
        let notices = completion_notices_after_reap(&mut agent).await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains(&full), "{notices:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn foreground_wait_returns_the_result_once_the_run_is_saved() {
        let full = "long result ".repeat(30);
        let (mut agent, task_id, release) = Box::pin(agent_with_unsaved_run(full.clone())).await;
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            release.send(()).unwrap();
        });

        let (reply, success) = Box::pin(agent.poll_subagent_until_done(&task_id, "Sub-agent"))
            .await
            .unwrap();

        releaser.join().unwrap();
        assert!(success, "{reply}");
        assert!(reply.contains(&full), "{reply}");
        let notices = completion_notices_after_reap(&mut agent).await;
        assert_eq!(notices, Vec::<String>::new());
    }

    #[tokio::test]
    async fn failed_background_run_is_announced_exactly_once() {
        let mut agent = agent_with_helper(zeph_llm::any::AnyProvider::Mock(
            zeph_llm::mock::MockProvider::failing(),
        ));
        agent
            .handle_agent_background("helper", "do work", &SpawnOverrides::default())
            .await
            .unwrap();

        for _ in 0..50 {
            agent.notify_completed_subagents().await.unwrap();
            if !agent.channel.sent_messages().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        agent.notify_completed_subagents().await.unwrap();

        let sent = agent.channel.sent_messages();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("failed"), "{sent:?}");
        let calls = agent.channel.notify_background_completed_calls();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].2, "a failed run is not a success");
    }

    // ── filtered_skills_for token-budget cap (#6421) ─────────────────────────

    /// Builds a `SkillRegistry` with `count` skills on disk, each named `skill-N` with a body
    /// made of `words_per_skill` repeated words — enough real text that `TokenCounter` charges
    /// a nontrivial, predictable-in-sign (if not exact) token count per skill.
    ///
    /// Returns the backing `TempDir` alongside the registry: skill bodies are loaded lazily
    /// from disk on first access (`SkillRegistry::skill`/`body`), so the caller must keep the
    /// directory alive for as long as the registry is used, not just during `load`.
    fn registry_with_skills(
        count: usize,
        words_per_skill: usize,
    ) -> (SkillRegistry, tempfile::TempDir) {
        let temp_dir = tempfile::tempdir().unwrap();
        for i in 0..count {
            let skill_dir = temp_dir.path().join(format!("skill-{i}"));
            std::fs::create_dir(&skill_dir).unwrap();
            let body = "lorem ".repeat(words_per_skill);
            std::fs::write(
                skill_dir.join("SKILL.md"),
                format!("---\nname: skill-{i}\ndescription: Test skill {i}\n---\n{body}"),
            )
            .unwrap();
        }
        let registry = SkillRegistry::load(&[temp_dir.path().to_path_buf()]);
        (registry, temp_dir)
    }

    fn agent_with_skill_registry_and_def(
        registry: SkillRegistry,
        def: zeph_subagent::SubAgentDef,
    ) -> Agent<MockChannel> {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        let mut mgr = zeph_subagent::SubAgentManager::new(4);
        mgr.definitions_mut().push(def);
        agent.services.orchestration.subagent_manager = Some(mgr);
        agent
    }

    fn agent_with_skill_registry_and_helper_def(registry: SkillRegistry) -> Agent<MockChannel> {
        agent_with_skill_registry_and_def(registry, subagent_def("helper"))
    }

    #[tokio::test]
    async fn filtered_skills_for_under_budget_returns_all_bodies_no_marker() {
        // Default `SkillFilter` (empty include/exclude) inherits every registry skill —
        // the #6421 scenario — but the budget here is generous enough that nothing is cut.
        let (registry, _temp_dir) = registry_with_skills(3, 20);
        let mut agent = agent_with_skill_registry_and_helper_def(registry);
        agent.services.skill.subagent_skill_token_budget = 1_000_000;

        let bodies = agent
            .filtered_skills_for("helper")
            .await
            .bodies
            .expect("3 skills with a huge budget must return Some");

        assert_eq!(
            bodies.len(),
            3,
            "no truncation marker expected when everything fits under budget"
        );
        for body in &bodies {
            assert!(
                body.contains("lorem"),
                "every returned entry must be a real skill body, not a marker: {body}"
            );
        }
    }

    #[tokio::test]
    async fn filtered_skills_for_over_budget_truncates_with_marker() {
        // 5 skills, each with a large body; a tiny budget forces truncation well before the
        // full set is accumulated.
        let (registry, _temp_dir) = registry_with_skills(5, 500);
        let mut agent = agent_with_skill_registry_and_helper_def(registry);
        agent.services.skill.subagent_skill_token_budget = 10;

        let bodies = agent
            .filtered_skills_for("helper")
            .await
            .bodies
            .expect("at least the first skill must always be included");

        let marker_count = bodies
            .iter()
            .filter(|b| b.starts_with("[skill budget:"))
            .count();
        assert_eq!(
            marker_count, 1,
            "exactly one truncation marker entry must be appended, got bodies: {bodies:?}"
        );
        let marker = bodies
            .iter()
            .find(|b| b.starts_with("[skill budget:"))
            .unwrap();
        let included = bodies.len() - 1;
        assert!(
            included < 5,
            "budget=10 tokens must not fit all 5 large skills, included={included}"
        );
        assert!(
            included >= 1,
            "the first skill must always be included even when it alone exceeds the budget, \
             got included={included}"
        );
        assert!(
            bodies[0].contains("lorem"),
            "the always-included first entry must be a real skill body, not the marker: {}",
            bodies[0]
        );
        assert!(
            marker.contains(&format!("{included}/5 skills included")),
            "marker must report the correct included/total count: {marker}"
        );
        assert!(
            marker.contains("budget=10 tokens"),
            "marker must report the configured budget: {marker}"
        );
    }

    #[tokio::test]
    async fn filtered_skills_for_mid_budget_greedily_fills_multiple_fitting_skills() {
        // 5 identical-body skills so each costs exactly the same token count T (computed via the
        // same TokenCounter the fix uses). A budget of `2*T + 1` fits skill-0 and skill-1 exactly
        // (running total 2T <= budget) but not a 3rd (3T > budget) — this exercises the greedy
        // `running_tokens + skill_tokens > budget` accumulation for a *fitting* 2nd skill, not
        // just the always-included first one (S2: the over-budget test alone never reaches this
        // arithmetic since its budget is too small to fit even a 2nd skill).
        let (registry, _temp_dir) = registry_with_skills(5, 500);
        let single_body = "lorem ".repeat(500);
        let per_skill_tokens = zeph_memory::TokenCounter::new().count_tokens(&single_body);
        assert!(
            per_skill_tokens > 1,
            "test setup: per-skill token count must be large enough for 2*T+1 to exclude a 3rd \
             skill, got {per_skill_tokens}"
        );

        let mut agent = agent_with_skill_registry_and_helper_def(registry);
        agent.services.skill.subagent_skill_token_budget = 2 * per_skill_tokens + 1;

        let bodies = agent
            .filtered_skills_for("helper")
            .await
            .bodies
            .expect("at least the first skill must always be included");

        let marker = bodies
            .iter()
            .find(|b| b.starts_with("[skill budget:"))
            .unwrap_or_else(|| panic!("expected a truncation marker, got bodies: {bodies:?}"));
        let included = bodies.len() - 1;
        assert_eq!(
            included, 2,
            "budget=2*T+1 must fit exactly 2 of the 5 identical-cost skills, got {included}"
        );
        assert!(
            marker.contains("2/5 skills included"),
            "marker must report the correct included/total count: {marker}"
        );
        // Registry order is alphabetical by skill directory name (skill-0..skill-4), so the
        // 2 included skills are skill-0/skill-1 and the 3 omitted are skill-2/3/4 — assert the
        // marker's omitted-name list matches exactly, not just the count (closes Gap 3).
        let omitted_segment = marker
            .split("omitted: ")
            .nth(1)
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or_else(|| panic!("marker missing 'omitted: ...]' segment: {marker}"));
        let mut omitted_names: Vec<&str> = omitted_segment.split(", ").collect();
        omitted_names.sort_unstable();
        assert_eq!(
            omitted_names,
            vec!["skill-2", "skill-3", "skill-4"],
            "marker must name exactly the 3 truncated skills, got marker: {marker}"
        );
    }

    #[tokio::test]
    async fn filtered_skills_for_explicit_include_is_never_capped() {
        // S1 (scope decision): the budget cap applies only to the empty-include "inherit
        // everything" case #6421 is about. A definition with an explicit, hand-curated
        // `skills.include` list must be returned uncapped even when its total size would
        // otherwise exceed the configured budget — the operator opted into that set on purpose.
        use zeph_subagent::def::{SkillFilter, SubAgentPermissions, ToolPolicy};
        use zeph_subagent::hooks::SubagentHooks;

        let (registry, _temp_dir) = registry_with_skills(5, 500);
        let def = zeph_subagent::SubAgentDef {
            name: "curated".to_owned(),
            description: "A curated helper".into(),
            model: None,
            effort: None,
            tools: ToolPolicy::InheritAll,
            disallowed_tools: vec![],
            permissions: SubAgentPermissions::default(),
            skills: SkillFilter {
                include: vec!["skill-*".to_owned()],
                exclude: vec![],
            },
            system_prompt: "You are helpful.".into(),
            hooks: SubagentHooks::default(),
            memory: None,
            source: None,
            file_path: None,
        };
        let mut agent = agent_with_skill_registry_and_def(registry, def);
        // Budget far too small to fit all 5 skills — would definitely truncate the empty-include
        // path, but must have zero effect here.
        agent.services.skill.subagent_skill_token_budget = 10;

        let bodies = agent
            .filtered_skills_for("curated")
            .await
            .bodies
            .expect("explicit include must still match all 5 skill-* skills");

        assert_eq!(
            bodies.len(),
            5,
            "explicit include list must never be truncated by the budget, got: {bodies:?}"
        );
        assert!(
            bodies.iter().all(|b| b.contains("lorem")),
            "every entry must be a real skill body, not a truncation marker: {bodies:?}"
        );
    }

    /// In-memory SQLite-backed `SemanticMemory` for tests exercising `build_skill_trust_map`'s
    /// real DB read path (mirrors `trust_commands::tests::test_memory`).
    async fn test_memory_for_trust() -> Arc<zeph_memory::semantic::SemanticMemory> {
        let provider = zeph_llm::any::AnyProvider::Mock(zeph_llm::mock::MockProvider::default());
        Arc::new(
            zeph_memory::semantic::SemanticMemory::new(
                ":memory:",
                "http://127.0.0.1:1",
                None,
                provider,
                "test-model",
            )
            .await
            .unwrap(),
        )
    }

    /// End-to-end regression for #6713: `filter_skills` (called via `filtered_skills_for`)
    /// previously had no trust filtering at all, so a Quarantined or Blocked skill's body was
    /// injected directly into a freshly-spawned sub-agent's system prompt unconditionally.
    ///
    /// Trust rows are persisted through a real (in-memory) `SemanticMemory` store rather than
    /// written directly to `trust_snapshot`, because `filtered_skills_for` now resolves the
    /// trust map fresh from the store on every call (#6713 S1) — writing straight to the cache
    /// would just be clobbered by that fresh load.
    #[tokio::test]
    async fn filtered_skills_for_excludes_quarantined_and_blocked_skill_bodies() {
        let temp_dir = tempfile::tempdir().unwrap();
        for (name, body) in [
            ("trusted-skill", "TRUSTED_BODY_MARKER"),
            ("quarantined-skill", "QUARANTINED_BODY_MARKER"),
            ("blocked-skill", "BLOCKED_BODY_MARKER"),
        ] {
            let skill_dir = temp_dir.path().join(name);
            std::fs::create_dir(&skill_dir).unwrap();
            std::fs::write(
                skill_dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: test skill\n---\n{body}"),
            )
            .unwrap();
        }
        let registry = SkillRegistry::load(&[temp_dir.path().to_path_buf()]);
        let memory = test_memory_for_trust().await;
        memory
            .sqlite()
            .upsert_skill_trust(
                "quarantined-skill",
                zeph_common::SkillTrustLevel::Quarantined,
                zeph_memory::store::SourceKind::Local,
                None,
                None,
                "hash-quarantined",
            )
            .await
            .unwrap();
        memory
            .sqlite()
            .upsert_skill_trust(
                "blocked-skill",
                zeph_common::SkillTrustLevel::Blocked,
                zeph_memory::store::SourceKind::Local,
                None,
                None,
                "hash-blocked",
            )
            .await
            .unwrap();
        let mut agent = agent_with_skill_registry_and_helper_def(registry).with_memory(
            memory,
            zeph_memory::ConversationId(1),
            50,
            5,
            50,
        );
        agent.services.skill.subagent_skill_token_budget = 1_000_000;

        let bodies = agent
            .filtered_skills_for("helper")
            .await
            .bodies
            .expect("the Trusted skill alone must still be returned");

        assert_eq!(
            bodies.len(),
            1,
            "only the Trusted skill's body may be injected, got: {bodies:?}"
        );
        assert!(bodies[0].contains("TRUSTED_BODY_MARKER"));
        assert!(
            !bodies.iter().any(|b| b.contains("QUARANTINED_BODY_MARKER")
                || b.contains("BLOCKED_BODY_MARKER")),
            "Quarantined and Blocked skill bodies must never be injected, got: {bodies:?}"
        );
    }
}

#[cfg(test)]
mod grant_ask_user_tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use zeph_subagent::{SpawnContext, SubagentAskUser};
    use zeph_tools::registry::{InvocationHint, ToolDef};

    use super::grant_ask_user;
    use crate::agent::ask_user::ASK_USER_TOOL;

    fn offer() -> SubagentAskUser {
        SubagentAskUser {
            tool: ToolDef {
                id: ASK_USER_TOOL.into(),
                description: "ask".into(),
                schema: schemars::Schema::default(),
                invocation: InvocationHint::ToolCall,
                output_schema: None,
                server_id: None,
            },
            timeout: Duration::from_secs(1),
        }
    }

    #[test]
    fn grant_adds_the_tool_to_an_inherited_allowlist() {
        let mut ctx = SpawnContext {
            inherited_tool_allowlist: Some(HashSet::from(["read".to_owned()])),
            ..SpawnContext::default()
        };
        grant_ask_user(&mut ctx, offer());
        assert!(ctx.ask_user.is_some());
        assert_eq!(
            ctx.inherited_tool_allowlist,
            Some(HashSet::from(["read".to_owned(), ASK_USER_TOOL.to_owned()]))
        );
    }

    #[test]
    fn grant_leaves_an_absent_allowlist_absent() {
        let mut ctx = SpawnContext::default();
        grant_ask_user(&mut ctx, offer());
        assert!(ctx.ask_user.is_some());
        assert!(ctx.inherited_tool_allowlist.is_none());
    }
}
