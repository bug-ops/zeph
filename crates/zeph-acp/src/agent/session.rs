// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Session-lifecycle methods for `ZephAcpAgentState`.
//!
//! Groups session creation, loading, forking, resuming, closing, deletion, listing, and
//! per-session config/mode updates — the largest single cluster of ACP protocol handlers —
//! so session-lifecycle logic is isolated from prompt-turn handling, slash-command dispatch,
//! and model resolution in [`super`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::{Mutex, RwLock};

use agent_client_protocol as acp;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;
use tracing::Instrument as _;
use zeph_common::task_supervisor::{BlockingHandle, TaskSupervisor};
use zeph_config::{AcpAutoApproveLevel, UnattendedConfirmation};
use zeph_core::PendingModelSwitch;
use zeph_core::channel::{LoopbackChannel, LoopbackEvent, RevocableMessage};
use zeph_core::text::truncate_to_chars;
use zeph_llm::provider::LlmProvider as _;
use zeph_memory::ConversationId;

#[cfg(feature = "unstable-elicitation")]
use super::elicitation;
use super::helpers::ROUTED_MODEL_VALUE;
use super::output::{SessionForwarder, SessionOutput};
use super::session_options::InitialOptions;

/// A live session keeps the system prompt it was created with; the protocol requires an error
/// when a client supplies another one the agent cannot apply.
fn reject_prompt_for_live_session(
    prompt: Option<&crate::client_prompt::ClientSystemPrompt>,
) -> acp::Result<()> {
    if prompt.is_some() {
        return Err(acp::Error::invalid_params().data(
            "system prompt cannot be applied to a session that is already loaded".to_owned(),
        ));
    }
    Ok(())
}

use super::SessionDefaultModel;
#[cfg(test)]
use super::{AgentSpawner, ZephAcpAgent};
use super::{
    AutoApproveCell, DEFAULT_MODE_ID, NotifyReceiver, NotifySender, OpenPrompts,
    SESSION_ENTRY_GENERATION, SessionConfigSeed, SessionContext, SessionEntry, SessionMap,
    ZephAcpAgentState, build_mode_state, cancel_turn, model_meta, routed_model_meta,
    session_event_to_updates,
};

const LOOPBACK_CHANNEL_CAPACITY: usize = 64;

/// How long a session drain waits for a title generation call still in flight.
const TITLE_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a session drain gives a shutdown to finish once told to skip its LLM work.
const AGENT_LOOP_INTERRUPT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Bound on how long a session drain waits for the agent-loop task to stop, on its own or after
/// it is aborted (#6674).
///
/// `abort()` only takes effect at the task's next `.await` point, so a task deep in a long
/// synchronous section could take a moment to unwind. This timeout bounds *the handler's*
/// latency, not the correctness guarantee: the entry is already out of `self.sessions`, and
/// once this returns the id is released, so a subsequent reload/resume still gets a fresh, generation-stamped
/// entry regardless of whether the old task has actually finished unwinding by then.
const AGENT_LOOP_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Look up the `ConversationId` for an existing ACP session, creating one for legacy
/// sessions that predate migration 026 (where `conversation_id` is `NULL`).
///
/// Returns `None` when the store is unavailable or all creation attempts fail, allowing
/// the caller to proceed in ephemeral (no-history) mode rather than failing the session.
async fn resolve_conversation_id(
    store: &zeph_memory::store::SqliteStore,
    session_id: &acp::v1::schema::SessionId,
) -> Option<ConversationId> {
    match store
        .get_acp_session_conversation_id(&session_id.to_string())
        .await
    {
        Ok(Some(cid)) => Some(cid),
        Ok(None) => {
            // Legacy session (conversation_id IS NULL): create and persist.
            match store.create_conversation().await {
                Ok(cid) => {
                    if let Err(e) = store
                        .set_acp_session_conversation_id(&session_id.to_string(), cid)
                        .await
                    {
                        tracing::warn!(error = %e, "failed to set conversation_id for legacy session");
                    }
                    Some(cid)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to create conversation for legacy session; session will have no persistent history");
                    None
                }
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to look up conversation_id; session will have no persistent history");
            None
        }
    }
}

/// Ids reserved by sessions that are still being drained or deleted.
pub(crate) type ClosingSet =
    Arc<parking_lot::Mutex<std::collections::HashSet<acp::v1::schema::SessionId>>>;

/// Releases a reserved session id when dropped.
struct CloseReservation {
    closing: ClosingSet,
    session_id: acp::v1::schema::SessionId,
    /// Keeps a closing connection waiting until this session's drain has ended.
    _drain: TaskTrackerToken,
}

impl Drop for CloseReservation {
    fn drop(&mut self) {
        self.closing.lock().remove(&self.session_id);
    }
}

/// The client side of a session's [`LoopbackChannel`]: every prompt travels with its own
/// cancel token, so a cancelled prompt never runs (#7433).
pub(crate) struct SessionIo {
    pub(crate) input_tx: mpsc::Sender<RevocableMessage>,
    pub(crate) output_rx: mpsc::Receiver<LoopbackEvent>,
    pub(crate) cancel_signal: Arc<tokio::sync::Notify>,
    /// Set while the agent waits for input, so while it runs no turn.
    pub(crate) agent_idle: Arc<AtomicBool>,
}

/// Build the agent's channel for a session together with its client side.
pub(crate) fn session_channel(capacity: usize) -> (LoopbackChannel, SessionIo) {
    let (channel, handle) = LoopbackChannel::pair(capacity);
    // `[security] unattended_confirmation` covers serve and daemon mode, not ACP sessions.
    let channel = channel
        .with_unattended_confirmation(UnattendedConfirmation::Approve)
        // The session's output router reads for the whole session, turns or not (#7487).
        .with_between_turn_delivery();
    let (input_tx, input_rx) = mpsc::channel(capacity);
    // An agent that has not asked for input yet runs no turn either.
    let agent_idle = Arc::new(AtomicBool::new(true));
    let channel = channel.with_idle_flag(Arc::clone(&agent_idle));
    let io = SessionIo {
        agent_idle,
        input_tx,
        output_rx: handle.output_rx,
        cancel_signal: handle.cancel_signal,
    };
    (channel.with_revocable_input(input_rx), io)
}

/// A session removed from the live set whose agent loop is still to be drained.
pub(crate) struct ClosingSession {
    // Declared first: dropping this aborts the agent loop before the id is released.
    entry: SessionEntry,
    reservation: CloseReservation,
}

/// A session id reserved for deletion, with its live entry if it had one.
pub(crate) struct DeletingSession {
    // Declared first, as in `ClosingSession`.
    entry: Option<SessionEntry>,
    reservation: CloseReservation,
}

/// Takes sessions out of the live set and drains them, for `session/close` and for evictions.
#[derive(Clone)]
pub(crate) struct SessionDrain {
    sessions: SessionMap,
    closing: ClosingSet,
    store: Option<zeph_memory::store::SqliteStore>,
    supervisor: TaskSupervisor,
    drains: TaskTracker,
    connection_closed: CancellationToken,
}

impl SessionDrain {
    /// Reserve `session_id` until the returned value is dropped. Call it while holding the
    /// sessions lock, so that the id is never seen as neither live nor reserved.
    fn reserve(&self, session_id: &acp::v1::schema::SessionId) -> CloseReservation {
        self.closing.lock().insert(session_id.clone());
        CloseReservation {
            closing: Arc::clone(&self.closing),
            session_id: session_id.clone(),
            _drain: self.drains.token(),
        }
    }

    /// Move `session_id` out of the live `sessions`. `None` when it is not live.
    pub(crate) fn take(
        &self,
        sessions: &mut HashMap<acp::v1::schema::SessionId, SessionEntry>,
        session_id: &acp::v1::schema::SessionId,
    ) -> Option<ClosingSession> {
        let entry = sessions.remove(session_id)?;
        Some(ClosingSession {
            entry,
            reservation: self.reserve(session_id),
        })
    }

    /// Drain `closing` in a supervised task. A drain still running when the connection's agent
    /// shuts down is dropped, which aborts its agent loop; a closing connection waits for it
    /// first.
    pub(crate) fn spawn(&self, closing: ClosingSession) -> BlockingHandle<()> {
        let store = self.store.clone();
        let connection_closed = self.connection_closed.clone();
        let name = Arc::from(format!(
            "acp.session.drain.{}",
            closing.reservation.session_id
        ));
        self.supervisor.spawn_oneshot(name, move || {
            drain_session(closing, store, connection_closed)
        })
    }

    /// Stop the agent of a deleted session and remove its persisted row in a supervised task.
    fn spawn_delete(
        &self,
        deleting: DeletingSession,
        owner_key: String,
    ) -> BlockingHandle<acp::Result<bool>> {
        let store = self.store.clone();
        let connection_closed = self.connection_closed.clone();
        let name = Arc::from(format!(
            "acp.session.delete.{}",
            deleting.reservation.session_id
        ));
        self.supervisor.spawn_oneshot(name, move || {
            delete_session(deleting, store, owner_key, connection_closed)
        })
    }

    /// The live sessions.
    pub(crate) fn sessions(&self) -> &SessionMap {
        &self.sessions
    }
}

/// Let a removed session's agent finish, then snapshot its config.
#[tracing::instrument(skip_all, name = "acp.session.drain", fields(session_id = %closing.reservation.session_id))]
async fn drain_session(
    mut closing: ClosingSession,
    store: Option<zeph_memory::store::SqliteStore>,
    connection_closed: CancellationToken,
) {
    // #6674: the agent-loop task must be finished before anything else happens with the
    // removed entry, so it can never keep emitting events under this `SessionId`.
    close_agent_loop(&mut closing.entry, &connection_closed).await;
    // Snapshot the session's config fields (#5373) so a later `session/resume` or
    // `session/fork` of this session can inherit them instead of resetting to configured
    // defaults.
    let Some(store) = store else {
        return;
    };
    let entry = &closing.entry;
    let snapshot = zeph_memory::store::AcpSessionConfigSnapshot {
        current_model: entry.current_model.lock().clone().unwrap_or_default(),
        temperature_preset: (*entry.temperature_preset.lock()).as_str().to_owned(),
        thinking_enabled: entry.thinking_enabled.load(Ordering::Relaxed),
        auto_approve_level: entry.auto_approve_level.read().as_str().to_owned(),
    };
    if let Err(e) = store
        .save_session_config(&closing.reservation.session_id.to_string(), &snapshot)
        .await
    {
        tracing::warn!(error = %e, "failed to persist session config snapshot on close");
    }
}

/// Stop the agent of a deleted session, then delete its persisted row. Returns whether there
/// was a live session or a persisted row to delete.
#[tracing::instrument(skip_all, name = "acp.handler.delete_session", fields(session_id = %deleting.reservation.session_id))]
async fn delete_session(
    mut deleting: DeletingSession,
    store: Option<zeph_memory::store::SqliteStore>,
    owner_key: String,
    connection_closed: CancellationToken,
) -> acp::Result<bool> {
    tracing::debug!("ACP session deleted");
    // No usage summary is sent and no config snapshot is written: the session is gone.
    if let Some(entry) = deleting.entry.as_mut() {
        // Before the input closes, so that the agent sees it when its loop ends.
        entry.discarded.cancel();
        close_agent_loop(entry, &connection_closed).await;
    }
    // Persisted-store deletion failure is surfaced as an error rather than swallowed:
    // `delete_acp_session_for_owner` deletes by id, so a retry is safe, and a silent
    // failure would report success while the persisted row survives.
    let session_id = &deleting.reservation.session_id;
    let had_row = match store {
        Some(store) => store
            .delete_acp_session_for_owner(&session_id.to_string(), &owner_key)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, %session_id, "failed to delete persisted ACP session");
                // Static message only (matches do_load_session/do_fork_session) — the raw
                // MemoryError Display could leak DB URL/SQL error text to the client.
                acp::Error::internal_error().data("session deletion not persisted")
            })?,
        None => false,
    };
    Ok(deleting.entry.is_some() || had_row)
}

/// Stop a removed session's agent and give up its IDE MCP servers once it has stopped, or at
/// once when the connection closes: a client that reconnects attaches the same server ids
/// while this agent is still saving (#7450).
async fn close_agent_loop(entry: &mut SessionEntry, connection_closed: &CancellationToken) {
    let lease = entry.ide_mcp_lease.take();
    let mut stopped = std::pin::pin!(stop_agent_loop(entry));
    tokio::select! {
        () = connection_closed.cancelled() => {
            drop(lease);
            stopped.await;
        }
        () = &mut stopped => drop(lease),
    }
}

/// Let a removed session's agent finish (#7336): cancel the turn, wait for the title call it
/// is billed for and end the input so `run()` returns and the shutdown drain runs. A loop
/// that overstays is told to skip the remaining LLM work, then aborted.
///
/// This takes seconds, so it runs off the dispatch loop; the reservation of the id keeps it
/// from being reused meanwhile (#6674).
async fn stop_agent_loop(entry: &mut SessionEntry) {
    // A prompt still queued in the input would otherwise run during the drain.
    entry.cancel_prompts();
    cancel_turn(&entry.cancel_signal);
    // Nobody reads the output any more: a full channel must not stall the turn or the shutdown.
    entry.output.stop();

    // Joined while the input is open, so that the final usage drain includes the title call.
    let title_task = entry.title_task.lock().take();
    if let Some(task) = title_task
        && tokio::time::timeout(TITLE_JOIN_TIMEOUT, task)
            .await
            .is_err()
    {
        tracing::debug!("title generation still running at session close");
    }

    drop(std::mem::replace(&mut entry.input_tx, mpsc::channel(1).0));

    // The handle stays in the entry so that dropping this future still aborts the loop.
    let Some(handle) = entry.agent_loop_handle.get_mut().as_mut() else {
        return;
    };
    if tokio::time::timeout(AGENT_LOOP_SHUTDOWN_TIMEOUT, &mut *handle)
        .await
        .is_ok()
    {
        return;
    }
    entry.cancel_signal.notify_waiters();
    if tokio::time::timeout(AGENT_LOOP_INTERRUPT_GRACE, &mut *handle)
        .await
        .is_ok()
    {
        return;
    }
    tracing::warn!("session agent-loop task did not finish on close, aborting it");
    handle.abort();
    if tokio::time::timeout(AGENT_LOOP_SHUTDOWN_TIMEOUT, handle)
        .await
        .is_err()
    {
        tracing::warn!(
            "session agent-loop task did not stop within {AGENT_LOOP_SHUTDOWN_TIMEOUT:?} after abort"
        );
    }
}

/// What a config change did to the model of a session.
#[derive(Debug, Clone, Copy)]
pub(super) enum ModelChange<'a> {
    Unchanged,
    Selected(&'a str),
    /// The session has no selected model any more.
    Routed,
}

impl ZephAcpAgentState {
    /// What turns the output of `entry` into notifications and usage records.
    pub(crate) fn forwarder(
        &self,
        session_id: &acp::v1::schema::SessionId,
        entry: &SessionEntry,
    ) -> SessionForwarder {
        SessionForwarder {
            session_id: session_id.clone(),
            notify_tx: entry.notify_tx.clone(),
            ack_timeout: self.notify_ack_timeout(),
            last_active_ms: Arc::clone(&entry.last_active_ms),
            #[cfg(feature = "unstable-session-usage")]
            usage: Arc::clone(&entry.usage_accumulator),
            #[cfg(feature = "unstable-session-usage")]
            token_usage_supported: self
                .client_caps
                .read()
                .session
                .as_ref()
                .is_some_and(|session| session.token_usage.is_some()),
        }
    }

    /// Refuse new work once [`Self::close_connection`] has begun.
    pub(super) fn ensure_open(&self) -> acp::Result<()> {
        if self.connection_closed.is_cancelled() {
            return Err(acp::Error::internal_error().data("the connection is closing"));
        }
        Ok(())
    }

    /// Make `entry` a live session, unless the connection is closing.
    fn insert_session(
        &self,
        session_id: acp::v1::schema::SessionId,
        entry: SessionEntry,
    ) -> acp::Result<()> {
        let mut sessions = self.sessions.lock();
        // Checked under the lock `close_connection` drains under: a session that was still being
        // built when the close began is refused rather than left undrained.
        self.ensure_open()?;
        sessions.insert(session_id, entry);
        Ok(())
    }

    /// Spawn the tasks that carry `entry`'s output to the client over `cx`: the notification
    /// drainer and the router of the agent's output (#7452).
    fn spawn_session_tasks(
        &self,
        session_id: &acp::v1::schema::SessionId,
        entry: &SessionEntry,
        cx: &acp::v1::ConnectionTo<acp::Client>,
    ) -> acp::Result<()> {
        Self::spawn_notify_drainer(entry, cx)?;
        let router = entry
            .output
            .router(self.forwarder(session_id, entry))
            .ok_or_else(|| {
                acp::Error::internal_error().data("session output router already started")
            })?;
        let span = tracing::info_span!("acp.session.output", session_id = %session_id);
        cx.spawn(async move {
            router.instrument(span).await;
            Ok(())
        })
    }

    /// Spawn the per-session notification drainer bound to `cx`.
    ///
    /// # Invariant
    ///
    /// Must be called **exactly once** per session entry. `notify_rx` is
    /// consumed here; a second call returns an internal error.
    fn spawn_notify_drainer(
        entry: &SessionEntry,
        cx: &acp::v1::ConnectionTo<acp::Client>,
    ) -> acp::Result<()> {
        let mut notify_rx = entry.notify_rx.lock().take().ok_or_else(|| {
            acp::Error::internal_error().data("session notification drainer already started")
        })?;
        let cx_drain = cx.clone();
        cx.spawn(async move {
            while let Some((notif, ack)) = notify_rx.recv().await {
                let sent = async {
                    if cx_drain.send_notification(notif).is_err() {
                        tracing::warn!("session_notification send failed; drainer exiting");
                        return false;
                    }
                    ack.send(()).ok();
                    true
                }
                .instrument(tracing::info_span!("acp.session.notify"))
                .await;
                if !sent {
                    break;
                }
            }
            Ok(())
        })
    }

    /// Attach `handle` — the just-spawned agent-loop task's `JoinHandle` — to `session_id`'s
    /// entry, so that draining the session can later abort and await it (#6674).
    ///
    /// Called as a follow-up step after `tokio::task::spawn_local`, not at `make_session_entry`
    /// construction time: the loop task is spawned once `session_ctx` is ready, which depends
    /// on async work (conversation resolution, MCP server registration) that happens after the
    /// entry already exists in `self.sessions`. That gap is exactly the race #6674 is about: if
    /// a removal of this `SessionId` lands while the entry exists but this call hasn't run yet,
    /// the drain finds `agent_loop_handle == None` and stops nothing — cancelling the turn alone does not stop a loop that isn't checking it
    /// yet, or ever. So when the entry is no longer present here (removed meanwhile),
    /// `handle` must be aborted directly rather than silently dropped — `JoinHandle::drop` does
    /// not abort the task on its own, and without this the loop this call was meant to track
    /// would run untracked and unabortable under a `SessionId` that is now free to be reloaded.
    pub(super) fn set_agent_loop_handle(
        &self,
        session_id: &acp::v1::schema::SessionId,
        handle: tokio::task::JoinHandle<()>,
    ) {
        match self.sessions.lock().get(session_id) {
            Some(entry) => *entry.agent_loop_handle.lock() = Some(handle),
            None => handle.abort(),
        }
    }

    /// Fail when `session_id` belongs to a session that is still being drained or deleted.
    fn ensure_not_closing(&self, session_id: &acp::v1::schema::SessionId) -> acp::Result<()> {
        if self.closing.lock().contains(session_id) {
            return Err(acp::Error::invalid_request().data("session is closing; retry shortly"));
        }
        Ok(())
    }

    /// Whether `session_id` is live. Fails while it is being drained or deleted.
    fn is_live(&self, session_id: &acp::v1::schema::SessionId) -> acp::Result<bool> {
        // One sessions guard over both checks: a removal reserves the id while it holds it.
        let sessions = self.sessions.lock();
        self.ensure_not_closing(session_id)?;
        Ok(sessions.contains_key(session_id))
    }

    pub(crate) fn session_drain(&self) -> SessionDrain {
        SessionDrain {
            sessions: Arc::clone(&self.sessions),
            closing: Arc::clone(&self.closing),
            store: self.store.clone(),
            supervisor: self.task_supervisor.clone(),
            drains: self.drains.clone(),
            connection_closed: self.connection_closed.clone(),
        }
    }

    /// Assemble the `NewSessionResponse` with config options and project rule metadata.
    fn build_new_session_response(
        &self,
        session_id: acp::v1::schema::SessionId,
        config_options: Vec<acp::v1::schema::SessionConfigOption>,
    ) -> acp::v1::schema::NewSessionResponse {
        let default_mode_id = acp::v1::schema::SessionModeId::new(DEFAULT_MODE_ID);
        let mut resp = acp::v1::schema::NewSessionResponse::new(session_id)
            .modes(build_mode_state(&default_mode_id));
        if !config_options.is_empty() {
            resp = resp.config_options(config_options);
        }
        if !self.project_rules.is_empty() {
            let rules: Vec<serde_json::Value> = self
                .project_rules
                .iter()
                .filter_map(|p| p.file_name())
                .map(|n| serde_json::json!({"name": n.to_string_lossy()}))
                .collect();
            let mut meta = serde_json::Map::new();
            meta.insert("projectRules".to_owned(), serde_json::Value::Array(rules));
            resp = resp.meta(meta);
        }
        resp
    }

    /// Start the per-session elicitation bridge when the IDE advertised the capability.
    ///
    /// The bridge carries both MCP elicitation and `ask_user` questions, so every session entry
    /// point (new, load, fork, resume) starts one.
    #[cfg(feature = "unstable-elicitation")]
    fn start_elicitation_bridge(
        &self,
        cx: &acp::v1::ConnectionTo<acp::Client>,
    ) -> (
        Option<elicitation::ElicitationSender>,
        Option<tokio::task::JoinHandle<()>>,
    ) {
        if !self
            .elicitation_supported
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return (None, None);
        }
        let (tx, rx) = elicitation::elicitation_channel();
        let handle = elicitation::spawn_elicitation_bridge(cx.clone(), rx);
        (Some(tx), Some(handle))
    }

    #[tracing::instrument(skip_all, name = "acp.handler.new_session")]
    pub(crate) async fn do_new_session(
        &self,
        args: acp::v1::schema::NewSessionRequest,
        cx: &acp::v1::ConnectionTo<acp::Client>,
    ) -> acp::Result<acp::v1::schema::NewSessionResponse> {
        self.ensure_open()?;
        let client_system_prompt =
            crate::client_prompt::ClientSystemPrompt::from_request(args.system_prompt.as_ref())?;
        let initial_options = InitialOptions::parse(&args.config_options)?;
        self.validate_additional_directories(&args.additional_directories)
            .await?;
        self.evict_oldest_idle_session_if_full()?;

        let session_id = acp::v1::schema::SessionId::new(uuid::Uuid::new_v4().to_string());
        tracing::debug!(%session_id, "new ACP session");

        let (channel, io) = session_channel(LOOPBACK_CHANNEL_CAPACITY);
        let cancel_signal = Arc::clone(&io.cancel_signal);
        let provider_override: Arc<RwLock<Option<PendingModelSwitch>>> =
            Arc::new(RwLock::new(None));
        let provider_override_for_ctx = Arc::clone(&provider_override);
        // Bounded: prevents a misbehaving IDE from buffering notifications without limit.
        // 256 slots cover any realistic burst between drainer loop iterations. Created here
        // (not inside `make_session_entry`) so `notify_tx` can also seed `build_acp_context`'s
        // `SessionStatusNotifier`.
        let (notify_tx, notify_rx) = mpsc::channel(256);

        let session_cwd = args.cwd.clone();

        #[cfg(feature = "unstable-elicitation")]
        let (elicitation_tx, elicitation_bridge_handle) = self.start_elicitation_bridge(cx);

        let (model, seed) = self.default_session_config();
        let mut acp_ctx = self
            .build_acp_context(
                &session_id,
                cx,
                cancel_signal,
                provider_override_for_ctx,
                Arc::clone(&seed.auto_approve_level),
                session_cwd.clone(),
                notify_tx.clone(),
                #[cfg(feature = "unstable-elicitation")]
                elicitation_tx,
            )
            .await;
        acp_ctx.client_system_prompt = client_system_prompt;
        self.prime_provider_override(
            &provider_override,
            model.as_deref(),
            seed.temperature_preset,
        );
        let mut entry = Self::make_session_entry(
            io,
            model,
            session_cwd.clone(),
            provider_override,
            seed,
            notify_tx,
            notify_rx,
        );
        #[cfg(feature = "unstable-elicitation")]
        {
            entry.elicitation_bridge_handle = elicitation_bridge_handle;
        }

        self.apply_initial_options(&entry, initial_options, &session_id);
        let config_options = self.entry_config_options(&entry);

        self.spawn_session_tasks(&session_id, &entry, cx)?;
        let attachment = self
            .attach_ide_mcp_servers(&session_id, &args.mcp_servers)
            .await;
        entry.ide_mcp_lease = attachment.install(&mut acp_ctx);
        let usage_queue = entry.usage_queue.clone();
        let discarded = entry.discarded.clone();
        self.insert_session(session_id.clone(), entry)?;

        let conversation_id = self.create_session_conversation(&session_id).await;
        let session_ctx = SessionContext {
            session_id: session_id.clone(),
            conversation_id,
            working_dir: session_cwd,
            usage_queue,
            discarded,
        };

        let spawner = Arc::clone(&self.spawner);
        let span = tracing::info_span!("acp.session.agent_loop", session_id = %session_id);
        let agent_loop_handle = tokio::task::spawn_local(
            async move {
                (spawner)(channel, Some(acp_ctx), session_ctx).await;
            }
            .instrument(span),
        );
        self.set_agent_loop_handle(&session_id, agent_loop_handle);

        let resp = self.build_new_session_response(session_id.clone(), config_options);
        self.send_commands_update_nowait(&session_id);
        Ok(resp)
    }

    /// Take a session out of the live set and reserve its id until
    /// [`Self::finish_close_session`] is done. `None` when the session is not live.
    #[tracing::instrument(skip_all, name = "acp.handler.close_session", fields(session_id = %args.session_id))]
    pub(crate) async fn begin_close_session(
        &self,
        args: &acp::v1::schema::CloseSessionRequest,
    ) -> Option<ClosingSession> {
        tracing::debug!(session_id = %args.session_id, "ACP session closed");
        // Send cumulative usage summary BEFORE removing the session so the notify_tx is still live.
        #[cfg(feature = "unstable-session-usage")]
        {
            use acp::v1::schema::{Cost, SessionNotification, SessionUpdate, UsageUpdate};
            let snapshot = self
                .sessions
                .lock()
                .get(&args.session_id)
                .map(|e| e.usage_accumulator.lock().clone());
            if let Some(acc) = snapshot {
                let used = acc.totals.input.saturating_add(acc.totals.output);
                let mut update = UsageUpdate::new(used, acc.last_context_window);
                if acc.last_cost_cents > zeph_common::money::Cents::ZERO {
                    update = update.cost(Cost::new(acc.last_cost_cents.usd(), "USD"));
                }
                let notification = SessionNotification::new(
                    args.session_id.clone(),
                    SessionUpdate::UsageUpdate(update),
                );
                if let Err(e) = self.send_notification(&args.session_id, notification).await {
                    tracing::warn!(error = %e, "failed to send session-close usage notification");
                }
            }
        }
        self.session_drain()
            .take(&mut self.sessions.lock(), &args.session_id)
    }

    /// Drain the agent loop of a session taken by [`Self::begin_close_session`].
    ///
    /// The drain is spawned before this returns and runs even if the returned future is
    /// dropped, so a connection that closes right after the request does not lose it.
    pub(crate) fn finish_close_session(
        &self,
        closing: ClosingSession,
    ) -> impl Future<Output = ()> + use<> {
        let drain = self.session_drain().spawn(closing);
        async move {
            if let Err(e) = drain.join().await {
                tracing::debug!(error = %e, "session drain did not finish");
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn do_close_session(
        &self,
        args: acp::v1::schema::CloseSessionRequest,
    ) -> acp::Result<acp::v1::schema::CloseSessionResponse> {
        if let Some(closing) = self.begin_close_session(&args).await {
            self.finish_close_session(closing).await;
        }
        Ok(acp::v1::schema::CloseSessionResponse::default())
    }

    /// Take a session out of the live set and reserve its id until
    /// [`Self::finish_delete_session`] is done. Fails while the id is already reserved.
    pub(crate) fn begin_delete_session(
        &self,
        args: &acp::v1::schema::DeleteSessionRequest,
    ) -> acp::Result<DeletingSession> {
        // In-memory removal is not owner-scoped (unlike the store delete), which is benign only
        // because `self.sessions` is private to this connection's owner.
        let drain = self.session_drain();
        let mut sessions = self.sessions.lock();
        self.ensure_not_closing(&args.session_id)?;
        let entry = sessions.remove(&args.session_id);
        Ok(DeletingSession {
            entry,
            reservation: drain.reserve(&args.session_id),
        })
    }

    /// Stop the agent of a session taken by [`Self::begin_delete_session`], then delete its
    /// persisted row. The agent persists its state and drains its usage, without the LLM work
    /// that would summarize the deleted conversation. Returns whether there was a live session
    /// or a persisted row to delete.
    ///
    /// Like [`Self::finish_close_session`], the work is spawned before this returns.
    pub(crate) fn finish_delete_session(
        &self,
        deleting: DeletingSession,
    ) -> impl Future<Output = acp::Result<bool>> + use<> {
        let delete = self
            .session_drain()
            .spawn_delete(deleting, self.owner_key.clone());
        async move {
            delete.join().await.unwrap_or_else(|e| {
                tracing::warn!(error = %e, "session delete did not finish");
                Err(acp::Error::internal_error().data("session deletion did not finish"))
            })
        }
    }

    #[tracing::instrument(skip_all, name = "acp.handler.load_session", fields(session_id = %args.session_id))]
    #[expect(
        clippy::too_many_lines,
        reason = "strictly sequential session setup, mirrors do_new_session"
    )]
    pub(crate) async fn do_load_session(
        &self,
        args: acp::v1::schema::LoadSessionRequest,
        cx: &acp::v1::ConnectionTo<acp::Client>,
    ) -> acp::Result<acp::v1::schema::LoadSessionResponse> {
        self.ensure_open()?;
        let client_system_prompt =
            crate::client_prompt::ClientSystemPrompt::from_request(args.system_prompt.as_ref())?;
        let initial_options = InitialOptions::parse(&args.config_options)?;
        self.validate_additional_directories(&args.additional_directories)
            .await?;
        if self.is_live(&args.session_id)? {
            reject_prompt_for_live_session(client_system_prompt.as_ref())?;
            let config_options = self.configure_live_session(&args.session_id, initial_options);
            return Ok(acp::v1::schema::LoadSessionResponse::new().config_options(config_options));
        }

        let Some(ref store) = self.store else {
            return Err(acp::Error::internal_error().data("session not found"));
        };

        // Atomic claim-on-load (#5868): scopes access to this connection's owner_key and
        // self-heals legacy NULL-owner rows by claiming them on first load. Returns false
        // uniformly for "doesn't exist" and "owned by a different owner" — no info leak.
        let claimed = store
            .claim_acp_session_for_owner(&args.session_id.to_string(), &self.owner_key)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, session_id = %args.session_id, "failed to check ACP session existence");
                acp::Error::internal_error().data("internal error")
            })?;

        if !claimed {
            return Err(acp::Error::internal_error().data("session not found"));
        }

        // The same stored snapshot `session/resume` and `session/options` use (#7578).
        let (model, seed) = self.inherited_session_config(&args.session_id).await;

        self.evict_oldest_idle_session_if_full()?;

        // spec-068 §12.3 / D-2: the legacy `acp_session_events` table is emptied by the write-path
        // cutover — post-cutover sessions must replay from the durable JSONL event log instead
        // (`self.session_data_dir`, wired the same way `do_fork_session` already reads it).
        let events = self
            .load_session_replay_events(&args.session_id.to_string())
            .await;

        let session_cwd = args.cwd.clone();
        let conversation_id = resolve_conversation_id(store, &args.session_id).await;

        let (channel, io) = session_channel(LOOPBACK_CHANNEL_CAPACITY);
        let cancel_signal = Arc::clone(&io.cancel_signal);
        let provider_override: Arc<RwLock<Option<PendingModelSwitch>>> =
            Arc::new(RwLock::new(None));
        let provider_override_for_ctx = Arc::clone(&provider_override);
        let (notify_tx, notify_rx) = mpsc::channel(256);
        #[cfg(feature = "unstable-elicitation")]
        let (elicitation_tx, elicitation_bridge_handle) = self.start_elicitation_bridge(cx);
        let mut acp_ctx = self
            .build_acp_context(
                &args.session_id,
                cx,
                cancel_signal,
                provider_override_for_ctx,
                Arc::clone(&seed.auto_approve_level),
                session_cwd.clone(),
                notify_tx.clone(),
                #[cfg(feature = "unstable-elicitation")]
                elicitation_tx,
            )
            .await;
        acp_ctx.client_system_prompt = client_system_prompt;
        self.prime_provider_override(
            &provider_override,
            model.as_deref(),
            seed.temperature_preset,
        );
        let mut entry = Self::make_session_entry(
            io,
            model,
            session_cwd.clone(),
            provider_override,
            seed,
            notify_tx,
            notify_rx,
        );

        #[cfg(feature = "unstable-elicitation")]
        {
            entry.elicitation_bridge_handle = elicitation_bridge_handle;
        }

        self.apply_initial_options(&entry, initial_options, &args.session_id);
        let config_options = self.entry_config_options(&entry);

        self.spawn_session_tasks(&args.session_id, &entry, cx)?;
        let attachment = self
            .attach_ide_mcp_servers(&args.session_id, &args.mcp_servers)
            .await;
        entry.ide_mcp_lease = attachment.install(&mut acp_ctx);

        let usage_queue = entry.usage_queue.clone();
        let discarded = entry.discarded.clone();
        self.insert_session(args.session_id.clone(), entry)?;

        let session_ctx = SessionContext {
            session_id: args.session_id.clone(),
            conversation_id,
            working_dir: session_cwd,
            usage_queue,
            discarded,
        };

        let spawner = Arc::clone(&self.spawner);
        let span = tracing::info_span!("acp.session.agent_loop", session_id = %args.session_id);
        let agent_loop_handle = tokio::task::spawn_local(
            async move {
                (spawner)(channel, Some(acp_ctx), session_ctx).await;
            }
            .instrument(span),
        );
        self.set_agent_loop_handle(&args.session_id, agent_loop_handle);

        self.replay_session_events(&args.session_id, events).await;

        let default_mode_id = acp::v1::schema::SessionModeId::new(DEFAULT_MODE_ID);
        let load_resp = acp::v1::schema::LoadSessionResponse::new()
            .modes(build_mode_state(&default_mode_id))
            .config_options(config_options);

        self.send_commands_update_nowait(&args.session_id);

        Ok(load_resp)
    }

    #[tracing::instrument(skip_all, name = "acp.handler.list_sessions")]
    pub(crate) async fn do_list_sessions(
        &self,
        args: acp::v1::schema::ListSessionsRequest,
    ) -> acp::Result<acp::v1::schema::ListSessionsResponse> {
        let mut result: std::collections::HashMap<String, acp::v1::schema::SessionInfo> = {
            let sessions = self.sessions.lock();
            sessions
                .iter()
                .filter_map(|(session_id, entry)| {
                    let working_dir = entry.working_dir.lock().clone().unwrap_or_default();
                    if let Some(ref filter) = args.cwd
                        && &working_dir != filter
                    {
                        return None;
                    }
                    let mut info =
                        acp::v1::schema::SessionInfo::new(session_id.clone(), working_dir)
                            .updated_at(entry.created_at.to_rfc3339());
                    if let Some(ref model) = *entry.current_model.lock() {
                        info = info.meta(model_meta(model));
                    }
                    if let Some(ref t) = *entry.title.lock() {
                        info = info.title(t.clone());
                    }
                    Some((session_id.to_string(), info))
                })
                .collect()
        };

        if let Some(ref store) = self.store {
            match store
                .list_acp_sessions_for_owner(self.max_history, &self.owner_key)
                .await
            {
                Ok(persisted) => {
                    for persisted_info in persisted {
                        let sid = acp::v1::schema::SessionId::new(&*persisted_info.id);
                        if result.contains_key(&persisted_info.id) {
                            continue;
                        }
                        let info =
                            acp::v1::schema::SessionInfo::new(sid, std::path::PathBuf::new())
                                .title(persisted_info.title)
                                .updated_at(persisted_info.updated_at);
                        result.insert(persisted_info.id, info);
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to list persisted ACP sessions");
                }
            }
        }

        let mut sessions_vec: Vec<acp::v1::schema::SessionInfo> = result.into_values().collect();
        sessions_vec.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));

        Ok(acp::v1::schema::ListSessionsResponse::new(sessions_vec))
    }

    /// Resolve the config a new `SessionEntry` should inherit from `source_id` (#5373).
    ///
    /// Order of precedence: the source session's live in-memory state (source still resident
    /// in the LRU cache — the common case for `session/fork`), then the snapshot written by the
    /// session drain (source was closed or evicted — the common case for `session/load` and
    /// `session/resume`), then configured defaults (no snapshot: the drain has not finished, or
    /// the source predates the config-snapshot migration).
    ///
    /// Returns the model key, if any, and the other config fields.
    pub(super) async fn inherited_session_config(
        &self,
        source_id: &acp::v1::schema::SessionId,
    ) -> (Option<String>, SessionConfigSeed) {
        let inherited = if let Some(entry) = self.sessions.lock().get(source_id) {
            Some((
                entry.current_model.lock().clone(),
                SessionConfigSeed {
                    thinking_enabled: entry.thinking_enabled.load(Ordering::Relaxed),
                    auto_approve_level: self.auto_approve_cell(*entry.auto_approve_level.read()),
                    temperature_preset: *entry.temperature_preset.lock(),
                },
            ))
        } else if let Some(ref store) = self.store {
            store
                .get_session_config(&source_id.to_string())
                .await
                .ok()
                .flatten()
                .map(|snapshot| {
                    let temperature_preset = snapshot
                        .temperature_preset
                        .parse()
                        .unwrap_or(self.model_config.default_temperature_preset);
                    (
                        // The snapshot stores "no model" as an empty string.
                        Some(snapshot.current_model).filter(|model| !model.is_empty()),
                        SessionConfigSeed {
                            thinking_enabled: snapshot.thinking_enabled,
                            auto_approve_level: self.auto_approve_cell(
                                snapshot.auto_approve_level.parse().unwrap_or_default(),
                            ),
                            temperature_preset,
                        },
                    )
                })
        } else {
            None
        };

        let Some((model, seed)) = inherited else {
            return self.default_session_config();
        };

        // The inherited model may no longer be configured (removed from the provider list
        // since the source session was created) — fall back to the current default rather
        // than handing the spawner a dangling model key.
        let available_models = self.available_models_snapshot();
        let model = model
            .filter(|model| available_models.contains(model))
            .or_else(|| self.default_model());

        (model, seed)
    }

    /// A new level cell holding `level`, lowered to the connection's ceiling.
    fn auto_approve_cell(&self, level: AcpAutoApproveLevel) -> AutoApproveCell {
        Arc::new(RwLock::new(level.min(self.auto_approve_ceiling)))
    }

    /// The config of a new session.
    pub(super) fn default_session_config(&self) -> (Option<String>, SessionConfigSeed) {
        (
            self.default_model(),
            SessionConfigSeed {
                thinking_enabled: false,
                auto_approve_level: AutoApproveCell::default(),
                temperature_preset: self.model_config.default_temperature_preset,
            },
        )
    }

    #[cfg(feature = "unstable-session-fork")]
    #[expect(
        clippy::too_many_lines,
        reason = "This session handler keeps the feature-gated fork workflow in protocol order."
    )]
    #[tracing::instrument(skip_all, name = "acp.handler.fork_session")]
    pub(crate) async fn do_fork_session(
        &self,
        args: acp::v1::schema::ForkSessionRequest,
        cx: &acp::v1::ConnectionTo<acp::Client>,
    ) -> acp::Result<acp::v1::schema::ForkSessionResponse> {
        self.ensure_open()?;
        let client_system_prompt =
            crate::client_prompt::ClientSystemPrompt::from_request(args.system_prompt.as_ref())?;
        let initial_options = InitialOptions::parse(&args.config_options)?;
        self.validate_additional_directories(&args.additional_directories)
            .await?;
        self.ensure_not_closing(&args.session_id)?;
        let in_memory = self.sessions.lock().contains_key(&args.session_id);

        if !in_memory {
            match self.store.as_ref() {
                None => return Err(acp::Error::internal_error().data("session not found")),
                Some(s) => {
                    // Atomic claim-on-fork (#5868): same self-healing scoping as do_load_session.
                    let claimed = s
                        .claim_acp_session_for_owner(&args.session_id.to_string(), &self.owner_key)
                        .await
                        .map_err(|e| {
                            tracing::warn!(error = %e, "failed to check ACP session existence");
                            acp::Error::internal_error().data("internal error")
                        })?;
                    if !claimed {
                        return Err(acp::Error::internal_error().data("session not found"));
                    }
                }
            }
        }

        // Captured before the LRU eviction below, which may take the fork source.
        let (model, seed) = self.inherited_session_config(&args.session_id).await;

        self.evict_oldest_idle_session_if_full()?;

        let new_id = acp::v1::schema::SessionId::new(uuid::Uuid::new_v4().to_string());
        tracing::debug!(source = %args.session_id, new = %new_id, "forking ACP session");

        let new_conversation_id = self.fork_conversation(&args.session_id, &new_id).await?;

        let (channel, io) = session_channel(LOOPBACK_CHANNEL_CAPACITY);
        let cancel_signal = Arc::clone(&io.cancel_signal);
        let provider_override: Arc<RwLock<Option<PendingModelSwitch>>> =
            Arc::new(RwLock::new(None));
        let provider_override_for_ctx = Arc::clone(&provider_override);
        let (notify_tx, notify_rx) = mpsc::channel(256);
        #[cfg(feature = "unstable-elicitation")]
        let (elicitation_tx, elicitation_bridge_handle) = self.start_elicitation_bridge(cx);
        let mut acp_ctx = self
            .build_acp_context(
                &new_id,
                cx,
                cancel_signal,
                provider_override_for_ctx,
                Arc::clone(&seed.auto_approve_level),
                args.cwd.clone(),
                notify_tx.clone(),
                #[cfg(feature = "unstable-elicitation")]
                elicitation_tx,
            )
            .await;
        acp_ctx.client_system_prompt = client_system_prompt;
        self.prime_provider_override(
            &provider_override,
            model.as_deref(),
            seed.temperature_preset,
        );
        let mut entry = Self::make_session_entry(
            io,
            model,
            args.cwd.clone(),
            provider_override,
            seed,
            notify_tx,
            notify_rx,
        );

        #[cfg(feature = "unstable-elicitation")]
        {
            entry.elicitation_bridge_handle = elicitation_bridge_handle;
        }

        self.apply_initial_options(&entry, initial_options, &new_id);
        let config_options = self.entry_config_options(&entry);

        self.spawn_session_tasks(&new_id, &entry, cx)?;
        let attachment = self
            .attach_ide_mcp_servers(&new_id, &args.mcp_servers)
            .await;
        entry.ide_mcp_lease = attachment.install(&mut acp_ctx);

        let usage_queue = entry.usage_queue.clone();
        let discarded = entry.discarded.clone();
        self.insert_session(new_id.clone(), entry)?;

        let session_ctx = SessionContext {
            session_id: new_id.clone(),
            conversation_id: new_conversation_id,
            working_dir: args.cwd.clone(),
            usage_queue,
            discarded,
        };

        let spawner = Arc::clone(&self.spawner);
        let span = tracing::info_span!("acp.session.agent_loop", session_id = %new_id);
        let agent_loop_handle = tokio::task::spawn_local(
            async move {
                (spawner)(channel, Some(acp_ctx), session_ctx).await;
            }
            .instrument(span),
        );
        self.set_agent_loop_handle(&new_id, agent_loop_handle);

        let default_mode_id = acp::v1::schema::SessionModeId::new(DEFAULT_MODE_ID);
        let mut resp = acp::v1::schema::ForkSessionResponse::new(new_id)
            .modes(build_mode_state(&default_mode_id));
        if !config_options.is_empty() {
            resp = resp.config_options(config_options);
        }
        Ok(resp)
    }

    #[tracing::instrument(skip_all, name = "acp.handler.resume_session")]
    pub(crate) async fn do_resume_session(
        &self,
        args: acp::v1::schema::ResumeSessionRequest,
        cx: &acp::v1::ConnectionTo<acp::Client>,
    ) -> acp::Result<acp::v1::schema::ResumeSessionResponse> {
        self.ensure_open()?;
        let client_system_prompt =
            crate::client_prompt::ClientSystemPrompt::from_request(args.system_prompt.as_ref())?;
        let initial_options = InitialOptions::parse(&args.config_options)?;
        self.validate_additional_directories(&args.additional_directories)
            .await?;
        if self.is_live(&args.session_id)? {
            reject_prompt_for_live_session(client_system_prompt.as_ref())?;
            let config_options = self.configure_live_session(&args.session_id, initial_options);
            return Ok(acp::v1::schema::ResumeSessionResponse::new().config_options(config_options));
        }

        let Some(ref store) = self.store else {
            return Err(acp::Error::internal_error().data("session not found"));
        };

        // Atomic claim-on-resume (#5868) — see do_load_session.
        let claimed = store
            .claim_acp_session_for_owner(&args.session_id.to_string(), &self.owner_key)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, session_id = %args.session_id, "failed to check ACP session existence");
                acp::Error::internal_error().data("internal error")
            })?;

        if !claimed {
            return Err(acp::Error::internal_error().data("session not found"));
        }

        // Resolved from the persisted close-time snapshot (#5373) — by construction the
        // session is not in memory here (the early return above handles that case), so this
        // always reads through to the store, falling back to config defaults if no snapshot
        // was ever saved for this session.
        let (model, seed) = self.inherited_session_config(&args.session_id).await;

        self.evict_oldest_idle_session_if_full()?;

        let conversation_id = resolve_conversation_id(store, &args.session_id).await;

        let (channel, io) = session_channel(LOOPBACK_CHANNEL_CAPACITY);
        let cancel_signal = Arc::clone(&io.cancel_signal);
        let provider_override: Arc<RwLock<Option<PendingModelSwitch>>> =
            Arc::new(RwLock::new(None));
        let provider_override_for_ctx = Arc::clone(&provider_override);
        let (notify_tx, notify_rx) = mpsc::channel(256);
        #[cfg(feature = "unstable-elicitation")]
        let (elicitation_tx, elicitation_bridge_handle) = self.start_elicitation_bridge(cx);
        let mut acp_ctx = self
            .build_acp_context(
                &args.session_id,
                cx,
                cancel_signal,
                provider_override_for_ctx,
                Arc::clone(&seed.auto_approve_level),
                args.cwd.clone(),
                notify_tx.clone(),
                #[cfg(feature = "unstable-elicitation")]
                elicitation_tx,
            )
            .await;
        acp_ctx.client_system_prompt = client_system_prompt;
        self.prime_provider_override(
            &provider_override,
            model.as_deref(),
            seed.temperature_preset,
        );
        let mut entry = Self::make_session_entry(
            io,
            model,
            args.cwd.clone(),
            provider_override,
            seed,
            notify_tx,
            notify_rx,
        );

        #[cfg(feature = "unstable-elicitation")]
        {
            entry.elicitation_bridge_handle = elicitation_bridge_handle;
        }

        self.apply_initial_options(&entry, initial_options, &args.session_id);
        let config_options = self.entry_config_options(&entry);

        self.spawn_session_tasks(&args.session_id, &entry, cx)?;
        let attachment = self
            .attach_ide_mcp_servers(&args.session_id, &args.mcp_servers)
            .await;
        entry.ide_mcp_lease = attachment.install(&mut acp_ctx);

        let usage_queue = entry.usage_queue.clone();
        let discarded = entry.discarded.clone();
        self.insert_session(args.session_id.clone(), entry)?;

        let session_ctx = SessionContext {
            session_id: args.session_id.clone(),
            conversation_id,
            working_dir: args.cwd,
            usage_queue,
            discarded,
        };

        let spawner = Arc::clone(&self.spawner);
        let span = tracing::info_span!("acp.session.agent_loop", session_id = %args.session_id);
        let agent_loop_handle = tokio::task::spawn_local(
            async move {
                (spawner)(channel, Some(acp_ctx), session_ctx).await;
            }
            .instrument(span),
        );
        self.set_agent_loop_handle(&args.session_id, agent_loop_handle);

        Ok(acp::v1::schema::ResumeSessionResponse::new().config_options(config_options))
    }

    #[tracing::instrument(skip_all, name = "acp.handler.set_session_config_option")]
    pub(crate) async fn do_set_session_config_option(
        &self,
        args: acp::v1::schema::SetSessionConfigOptionRequest,
    ) -> acp::Result<acp::v1::schema::SetSessionConfigOptionResponse> {
        let config_id = args.config_id.0.clone();
        // `SessionConfigOptionValue::Boolean` was stabilized in acp-schema 1.1.0 and the enum
        // shape is now unconditional, so this always matches (no feature gate needed).
        let value_str: std::sync::Arc<str> = match &args.value {
            acp::v1::schema::SessionConfigOptionValue::ValueId { value } => value.0.clone(),
            acp::v1::schema::SessionConfigOptionValue::Boolean { value } => {
                if *value { "true" } else { "false" }.into()
            }
            _ => "".into(),
        };
        let value: &str = &value_str;

        let (model, config_options) = {
            let sessions = self.sessions.lock();
            let entry = sessions
                .get(&args.session_id)
                .ok_or_else(|| acp::Error::invalid_request().data("session not found"))?;

            self.apply_session_config(entry, config_id.as_ref(), value, &args.session_id)?;

            // Must run before `current_model` is locked below: it takes the same mutex.
            let config_options = self.entry_config_options(entry);
            let model = (config_id.as_ref() == "model").then(|| entry.current_model.lock().clone());
            (model, config_options)
        };

        let change = match &model {
            None => ModelChange::Unchanged,
            Some(Some(model)) => ModelChange::Selected(model),
            Some(None) => ModelChange::Routed,
        };
        self.send_config_update(&args.session_id, config_options.clone(), change);

        Ok(acp::v1::schema::SetSessionConfigOptionResponse::new(
            config_options,
        ))
    }

    /// Send the client every config option after one of them changed, and the model when the
    /// change was about it. Takes the session map lock, so the caller must not hold it.
    pub(super) fn send_config_update(
        &self,
        session_id: &acp::v1::schema::SessionId,
        config_options: Vec<acp::v1::schema::SessionConfigOption>,
        change: ModelChange<'_>,
    ) {
        let update = acp::v1::schema::SessionUpdate::ConfigOptionUpdate(
            acp::v1::schema::ConfigOptionUpdate::new(config_options),
        );
        self.send_notification_nowait(
            session_id,
            acp::v1::schema::SessionNotification::new(session_id.clone(), update),
        );
        let model = match change {
            ModelChange::Unchanged => None,
            ModelChange::Selected(model) => Some(model_meta(model)),
            ModelChange::Routed => Some(routed_model_meta()),
        };
        if let Some(meta) = model {
            let info_update = acp::v1::schema::SessionUpdate::SessionInfoUpdate(
                acp::v1::schema::SessionInfoUpdate::new().meta(meta),
            );
            self.send_notification_nowait(
                session_id,
                acp::v1::schema::SessionNotification::new(session_id.clone(), info_update),
            );
        }
    }

    #[tracing::instrument(skip_all, name = "acp.handler.set_session_mode")]
    pub(crate) async fn do_set_session_mode(
        &self,
        args: acp::v1::schema::SetSessionModeRequest,
    ) -> acp::Result<acp::v1::schema::SetSessionModeResponse> {
        let valid_ids: &[&str] = &["code", "architect", "ask"];
        let mode_str = args.mode_id.0.as_ref();
        if !valid_ids.contains(&mode_str) {
            return Err(acp::Error::invalid_request().data(format!("unknown mode: {mode_str}")));
        }

        {
            let sessions = self.sessions.lock();
            let entry = sessions
                .get(&args.session_id)
                .ok_or_else(|| acp::Error::invalid_request().data("session not found"))?;
            *entry.current_mode.lock() = args.mode_id.clone();
        }

        tracing::debug!(session_id = %args.session_id, mode = %mode_str, "ACP session mode switched");

        let update = acp::v1::schema::SessionUpdate::CurrentModeUpdate(
            acp::v1::schema::CurrentModeUpdate::new(args.mode_id.clone()),
        );
        let notification =
            acp::v1::schema::SessionNotification::new(args.session_id.clone(), update);
        if let Err(e) = self.send_notification(&args.session_id, notification).await {
            tracing::warn!(error = %e, "failed to send current_mode_update");
        }

        Ok(acp::v1::schema::SetSessionModeResponse::new())
    }

    /// Validate `requested` paths against the configured allowlist.
    ///
    /// Each requested path is canonicalized and checked with `Path::starts_with` (component-aware)
    /// against every entry in `self.additional_directories_allow`. Returns an `invalid_params`
    /// error if any path is not covered by the allowlist.
    pub(super) async fn validate_additional_directories(
        &self,
        requested: &[std::path::PathBuf],
    ) -> acp::Result<Vec<std::path::PathBuf>> {
        if requested.is_empty() {
            return Ok(Vec::new());
        }
        if self.additional_directories_allow.is_empty() {
            return Err(acp::Error::invalid_params()
                .data("additional_directories not permitted: allowlist is empty"));
        }
        let mut out = Vec::with_capacity(requested.len());
        for p in requested {
            let canon = tokio::fs::canonicalize(p).await.map_err(|e| {
                acp::Error::invalid_params()
                    .data(format!("cannot canonicalize {}: {e}", p.display()))
            })?;
            let allowed = self
                .additional_directories_allow
                .iter()
                .any(|allow| canon.starts_with(allow));
            if !allowed {
                return Err(acp::Error::invalid_params().data(format!(
                    "{} is not in the additional_directories allowlist",
                    canon.display()
                )));
            }
            out.push(canon);
        }
        Ok(out)
    }
}

impl ZephAcpAgentState {
    pub(super) fn apply_session_config(
        &self,
        entry: &SessionEntry,
        config_id: &str,
        value: &str,
        session_id: &acp::v1::schema::SessionId,
    ) -> acp::Result<()> {
        match config_id {
            "model"
                if value == ROUTED_MODEL_VALUE
                    && self.session_default_model == SessionDefaultModel::AgentProvider =>
            {
                // Also with no model selected: an unapplied switch may wait in the slot.
                *entry.provider_override.write() = Some(PendingModelSwitch::Initial);
                *entry.current_model.lock() = None;
                tracing::debug!(session_id = %session_id, "ACP model returned to routing");
            }
            "model" => {
                let available_models = self.available_models_snapshot();
                if !available_models.iter().any(|m| m == value) {
                    return Err(acp::Error::invalid_request().data("model not in allowed list"));
                }
                self.switch_session_model(entry, value)?;
                tracing::debug!(session_id = %session_id, model = %value, "ACP model switched");
            }
            "temperature" => {
                let preset: zeph_config::AcpTemperaturePreset = value.parse().map_err(|()| {
                    acp::Error::invalid_request()
                        .data("temperature must be precise, balanced, or creative")
                })?;
                let model_key = entry.current_model.lock().clone();
                if let Some(model_key) = model_key.or_else(|| self.default_model()) {
                    let switch = self.model_switch(&model_key, preset)?;
                    *entry.provider_override.write() = Some(switch);
                } else if self.first_model().is_none() {
                    return Err(acp::Error::internal_error().data("model switching not configured"));
                }
                // ASSUMPTION: with no model selected the preset is only stored: switching would
                // replace the spawner's router, which takes no sampling overrides anyway.
                *entry.temperature_preset.lock() = preset;
                tracing::debug!(session_id = %session_id, temperature = %preset.as_str(), "ACP temperature preset changed");
            }
            "thinking" => {
                let enabled = match value {
                    "on" => true,
                    "off" => false,
                    _ => {
                        return Err(
                            acp::Error::invalid_request().data("thinking value must be on or off")
                        );
                    }
                };
                entry.thinking_enabled.store(enabled, Ordering::Relaxed);
                tracing::debug!(session_id = %session_id, thinking = %enabled, "ACP thinking toggled");
            }
            "auto_approve" => {
                let level: AcpAutoApproveLevel = value.parse().map_err(|()| {
                    acp::Error::invalid_request()
                        .data("auto_approve must be suggest, auto-edit, or full-auto")
                })?;
                if level > self.auto_approve_ceiling {
                    return Err(acp::Error::invalid_request().data(format!(
                        "auto_approve is limited to {} on this connection",
                        self.auto_approve_ceiling.as_str()
                    )));
                }
                *entry.auto_approve_level.write() = level;
                tracing::debug!(session_id = %session_id, auto_approve = %value, "ACP auto-approve level changed");
            }
            _ => {
                return Err(acp::Error::invalid_request().data("unknown config_id"));
            }
        }
        Ok(())
    }

    /// Create a forked conversation for `new_id` from `source_id`.
    ///
    /// Copies conversation history from the source session synchronously before the agent loop
    /// is spawned to eliminate race conditions where the agent starts `load_history()` before the
    /// copy completes.
    ///
    /// Session persistence (spec-068 P2, #5343): when `[session] enabled = true`
    /// (`self.session_data_dir` is `Some`), also forks the durable JSONL event log via
    /// [`zeph_session::ForkEngine::fork`] and links the new `SQLite` conversation to the
    /// `acp_sessions` row `ForkEngine::fork` already created (via `record_fork`) — rather than
    /// creating a second row. This retires the legacy `acp_session_events`
    /// `import_acp_events`/`load_acp_events` copy for new forks: `zeph-acp` no longer needs a
    /// second source of forked history once the JSONL log is the source of truth, matching the P1
    /// write-path cutover's philosophy. When persistence is disabled, behavior is unchanged from
    /// before spec-068 (`SQLite` `messages`/`conversations` copy only, `acp_sessions` row created
    /// directly).
    #[cfg_attr(
        not(feature = "unstable-session-fork"),
        expect(
            dead_code,
            reason = "The fork helper is only called by the unstable ACP session-fork handler."
        )
    )]
    async fn fork_conversation(
        &self,
        source_id: &acp::v1::schema::SessionId,
        new_id: &acp::v1::schema::SessionId,
    ) -> acp::Result<Option<ConversationId>> {
        let Some(s) = &self.store else {
            return Ok(None);
        };
        let new_id_str = new_id.to_string();

        if let Some(ref data_dir) = self.session_data_dir {
            let session_store = zeph_session::SessionStore::new(s.pool().clone());
            if let Err(e) = zeph_session::ForkEngine::fork(
                data_dir,
                &source_id.to_string(),
                &new_id_str,
                None,
                &session_store,
                Some(self.owner_key.as_str()),
            )
            .await
            {
                tracing::warn!(
                    error = %e,
                    "failed to fork session event log; SQLite-only fork continues"
                );
            }
        }

        match s.create_conversation().await {
            Ok(forked_cid) => {
                let forked_from_cid = s
                    .get_acp_session_conversation_id(&source_id.to_string())
                    .await
                    .unwrap_or(None);
                if self.session_data_dir.is_some() {
                    // `ForkEngine::fork` above already created the `acp_sessions` row (via
                    // `record_fork`) with `forked_from`/`forked_at_seq` set but no
                    // `conversation_id` — link it now rather than attempting a second
                    // (INSERT-IGNORE, silently-skipped) row creation.
                    let session_store = zeph_session::SessionStore::new(s.pool().clone());
                    if let Err(e) = session_store
                        .link_conversation(&new_id_str, forked_cid.0)
                        .await
                    {
                        tracing::warn!(error = %e, "failed to link conversation to forked session");
                    }
                } else if let Err(e) = s
                    .create_acp_session_with_conversation(
                        &new_id_str,
                        forked_cid,
                        Some(&self.owner_key),
                    )
                    .await
                {
                    tracing::warn!(error = %e, "failed to persist forked ACP session mapping");
                }
                if let Some(src_cid) = forked_from_cid
                    && let Err(e) = s.copy_conversation(src_cid, forked_cid).await
                {
                    tracing::warn!(error = %e, "failed to copy conversation for forked session");
                }
                Ok(Some(forked_cid))
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to create conversation for forked session; history will not be copied");
                if self.session_data_dir.is_none()
                    && let Err(e2) = s
                        .create_acp_session(&new_id_str, Some(&self.owner_key))
                        .await
                {
                    tracing::warn!(error = %e2, "failed to persist forked ACP session");
                }
                Ok(None)
            }
        }
    }

    /// Spawn a background title-generation task for the session's first prompt.
    pub(crate) fn maybe_generate_session_title(
        &self,
        session_id: &acp::v1::schema::SessionId,
        user_text: &str,
    ) {
        let (current_model, preset, notify_tx, usage_queue) = {
            let sessions = self.sessions.lock();
            let Some(entry) = sessions.get(session_id) else {
                return;
            };
            let already_done = entry.first_prompt_done.load(Ordering::Relaxed);
            if already_done {
                return;
            }
            entry.first_prompt_done.store(true, Ordering::Relaxed);
            let model = entry.current_model.lock().clone();
            let preset = *entry.temperature_preset.lock();
            let tx = entry.notify_tx.clone();
            (model, preset, tx, entry.usage_queue.clone())
        };
        let provider = match current_model {
            // The same sampling settings as the session's turns.
            Some(model) => self.tuned_provider(&model, preset).ok(),
            None => self
                .first_model()
                .and_then(|model| self.provider_factory.as_ref()?(&model)),
        };
        if let Some(provider) = provider {
            let provider = usage_queue.meter(provider, zeph_memory::UsageSource::Background);
            let user_text = user_text.to_owned();
            let sid = session_id.clone();
            let store = self.store.clone();
            let title_max_chars = self.title_max_chars;
            let sessions = Arc::clone(&self.sessions);
            // EXEMPT(#5144): one-off LLM title generation per new session; already has a 15s
            // timeout, errors are logged. Unique-naming each session's task floods the registry.
            let task = tokio::spawn(async move {
                let prompt = format!(
                    "Generate a concise 5-7 word title for a conversation that starts \
                     with: {user_text}\nRespond with only the title, no quotes."
                );
                let messages = vec![zeph_llm::provider::Message::from_legacy(
                    zeph_llm::provider::Role::User,
                    &prompt,
                )];
                let sid_str = sid.to_string();
                let sid_prefix = sid_str.get(..8).unwrap_or(&sid_str);
                let fallback_title = format!("Session {sid_prefix}");
                let title = match tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    provider.chat(&messages),
                )
                .await
                {
                    Ok(Ok(t)) => truncate_to_chars(
                        t.trim(),
                        zeph_common::text::CharLimit::new(title_max_chars),
                    ),
                    Ok(Err(e)) => {
                        tracing::debug!(error = %e, "title generation LLM call failed");
                        fallback_title
                    }
                    Err(_) => {
                        tracing::debug!("title generation timed out");
                        fallback_title
                    }
                };
                if let Some(ref store) = store {
                    let _ = store.update_session_title(&sid.to_string(), &title).await;
                }
                if let Some(entry) = sessions.lock().get(&sid) {
                    *entry.title.lock() = Some(title.clone());
                }
                let update = acp::v1::schema::SessionUpdate::SessionInfoUpdate(
                    acp::v1::schema::SessionInfoUpdate::new().title(title),
                );
                let notification = acp::v1::schema::SessionNotification::new(sid, update);
                let (tx, _rx) = oneshot::channel();
                if let Err(e) = notify_tx.send((notification, tx)).await {
                    tracing::debug!(error = %e, "session title notification dropped");
                }
            });
            if let Some(entry) = self.sessions.lock().get(session_id) {
                *entry.title_task.lock() = Some(task);
            }
        }
    }

    /// Build a fresh `SessionEntry` from a [`SessionIo`], seeded with `config` (#5373).
    ///
    /// `notify_tx`/`notify_rx` are created by the caller (not internally) so `notify_tx` can
    /// also be handed to `build_acp_context` for [`SessionStatusNotifier`] before the entry
    /// exists — both must share the same channel.
    pub(crate) fn make_session_entry(
        io: SessionIo,
        model: Option<String>,
        cwd: PathBuf,
        provider_override: Arc<RwLock<Option<PendingModelSwitch>>>,
        config: SessionConfigSeed,
        notify_tx: NotifySender,
        notify_rx: NotifyReceiver,
    ) -> SessionEntry {
        SessionEntry {
            input_tx: io.input_tx,
            current_prompt: Mutex::new(None),
            open_prompts: OpenPrompts::default(),
            output: SessionOutput::new(io.output_rx),
            generation: SESSION_ENTRY_GENERATION.fetch_add(1, Ordering::Relaxed),
            cancel_signal: io.cancel_signal,
            agent_idle: io.agent_idle,
            last_active_ms: Arc::new(AtomicU64::new(super::epoch_ms())),
            created_at: chrono::Utc::now(),
            working_dir: Mutex::new(Some(cwd)),
            notify_tx,
            notify_rx: Mutex::new(Some(notify_rx)),
            provider_override,
            current_model: Mutex::new(model),
            current_mode: Mutex::new(acp::v1::schema::SessionModeId::new(DEFAULT_MODE_ID)),
            first_prompt_done: AtomicBool::new(false),
            usage_queue: zeph_core::UsageQueue::default(),
            discarded: CancellationToken::new(),
            title: Mutex::new(None),
            thinking_enabled: AtomicBool::new(config.thinking_enabled),
            auto_approve_level: config.auto_approve_level,
            temperature_preset: Mutex::new(config.temperature_preset),
            agent_loop_handle: Mutex::new(None),
            title_task: Mutex::new(None),
            ide_mcp_lease: None,
            #[cfg(feature = "unstable-elicitation")]
            elicitation_bridge_handle: None,
            #[cfg(feature = "unstable-session-usage")]
            usage_accumulator: Arc::default(),
        }
    }

    /// Read a session's durable JSONL event log for ACP replay (spec-068 §12.3, D-2).
    ///
    /// Returns an empty `Vec` (logging a warning, never erroring the caller) when
    /// `self.session_data_dir` is unset (`[session] enabled = false`) or the log can't be opened —
    /// matching `replay_session_events`'s existing tolerance of missing/legacy history: a session
    /// with no durable log still loads, it just has no client-visible replay.
    async fn load_session_replay_events(
        &self,
        session_id: &str,
    ) -> Vec<zeph_session::SessionEventEnvelope> {
        let Some(ref data_dir) = self.session_data_dir else {
            return Vec::new();
        };
        let session_path = zeph_session::session_dir(data_dir, session_id);
        match zeph_session::SessionEventLog::open(&session_path).await {
            Ok(log) => log.read_all().await.unwrap_or_else(|e| {
                tracing::warn!(error = %e, session_id, "failed to read session event log for replay");
                Vec::new()
            }),
            Err(e) => {
                tracing::warn!(error = %e, session_id, "failed to open session event log for replay");
                Vec::new()
            }
        }
    }

    /// Replay a session's durable `SessionEvent` log as ACP notifications (spec-068 §12.3, D-2).
    async fn replay_session_events(
        &self,
        session_id: &acp::v1::schema::SessionId,
        events: Vec<zeph_session::SessionEventEnvelope>,
    ) {
        for envelope in events {
            for update in session_event_to_updates(envelope.kind) {
                let notification =
                    acp::v1::schema::SessionNotification::new(session_id.clone(), update);
                if let Err(e) = self.send_notification(session_id, notification).await {
                    tracing::warn!(error = %e, "failed to replay notification");
                    return;
                }
            }
        }
    }

    /// Create a new conversation for `session_id` and persist the mapping.
    async fn create_session_conversation(
        &self,
        session_id: &acp::v1::schema::SessionId,
    ) -> Option<ConversationId> {
        let store = self.store.as_ref()?;
        let sid = session_id.to_string();
        match store.create_conversation().await {
            Ok(cid) => {
                if let Err(e) = store
                    .create_acp_session_with_conversation(&sid, cid, Some(&self.owner_key))
                    .await
                {
                    tracing::warn!(error = %e, "failed to persist ACP session mapping; history may not survive restart");
                }
                Some(cid)
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to create conversation for ACP session; session will have no persistent history");
                if let Err(e2) = store.create_acp_session(&sid, Some(&self.owner_key)).await {
                    tracing::warn!(error = %e2, "failed to persist ACP session");
                }
                None
            }
        }
    }
}

/// Regression tests for #5373: `inherited_session_config`'s fallback when the inherited model
/// is no longer configured.
#[cfg(test)]
mod inherited_session_config_tests {
    use std::sync::Arc;

    use parking_lot::RwLock;

    use super::*;
    use crate::agent::SessionDefaultModel;

    #[test]
    fn session_channel_delivers_between_turns() {
        use zeph_core::channel::Channel as _;

        let (channel, _io) = session_channel(4);

        assert!(channel.delivers_between_turns());
    }

    /// ACP sessions are outside `[security] unattended_confirmation`, so their channel approves.
    #[tokio::test]
    async fn session_channel_approves_confirmations() {
        use zeph_core::channel::Channel as _;

        let (mut channel, _io) = session_channel(4);

        assert!(channel.confirm("run it?").await.unwrap());
    }

    /// The inherited model must fall back to the default model when it is absent from
    /// `available_models_snapshot()` (e.g. removed from `[[llm.providers]]`/`available_models`
    /// since the source session was created), rather than handing the spawner a dangling model
    /// key (#5373).
    #[tokio::test]
    async fn falls_back_to_default_model_when_inherited_model_not_available() {
        let spawner: AgentSpawner = Arc::new(|_ch, _ctx, _sc| Box::pin(async {}));
        let agent = ZephAcpAgent::new(spawner, 4, 1800, None)
            .with_auto_approve_ceiling(AcpAutoApproveLevel::FullAuto)
            .with_provider_factory(
                Arc::new(|_key: &str| None),
                Arc::new(RwLock::new(vec!["claude:sonnet".to_owned()])),
            );

        let session_id = acp::v1::schema::SessionId::new("source-session".to_owned());
        let (_, io) = session_channel(4);
        let provider_override = Arc::new(RwLock::new(None::<PendingModelSwitch>));
        let (notify_tx, notify_rx) = mpsc::channel(256);
        let entry = ZephAcpAgent::make_session_entry(
            io,
            Some("claude:opus".to_owned()),
            std::path::PathBuf::from("."),
            provider_override,
            SessionConfigSeed {
                thinking_enabled: true,
                auto_approve_level: Arc::new(RwLock::new(AcpAutoApproveLevel::AutoEdit)),
                temperature_preset: zeph_config::AcpTemperaturePreset::Creative,
            },
            notify_tx,
            notify_rx,
        );
        agent.sessions.lock().insert(session_id.clone(), entry);

        let (model, seed) = agent.inherited_session_config(&session_id).await;

        assert_eq!(
            model.as_deref(),
            Some("claude:sonnet"),
            "model no longer in available_models must fall back to the default model"
        );
        // Non-model fields are unaffected by the model-availability check — they still carry
        // through from the source session.
        assert!(seed.thinking_enabled);
        assert_eq!(
            *seed.auto_approve_level.read(),
            AcpAutoApproveLevel::AutoEdit
        );
        assert_eq!(
            seed.temperature_preset,
            zeph_config::AcpTemperaturePreset::Creative
        );

        let routed = agent.with_session_default_model(SessionDefaultModel::AgentProvider);
        let (model, _) = routed.inherited_session_config(&session_id).await;
        assert_eq!(model, None, "a routed agent has no model to fall back to");
    }

    /// A client that showed the selected model is told to drop it when the session returns to
    /// routing.
    #[tokio::test]
    async fn returning_to_routing_clears_the_current_model() {
        let spawner: AgentSpawner = Arc::new(|_ch, _ctx, _sc| Box::pin(async {}));
        let agent = ZephAcpAgent::new(spawner, 4, 1800, None)
            .with_session_default_model(SessionDefaultModel::AgentProvider);
        let session_id = acp::v1::schema::SessionId::new("routed".to_owned());
        let (_, io) = session_channel(4);
        let (notify_tx, notify_rx) = mpsc::channel(256);
        let entry = ZephAcpAgent::make_session_entry(
            io,
            Some("claude:opus".to_owned()),
            std::path::PathBuf::from("."),
            Arc::new(RwLock::new(None::<PendingModelSwitch>)),
            SessionConfigSeed {
                thinking_enabled: false,
                auto_approve_level: Arc::default(),
                temperature_preset: zeph_config::AcpTemperaturePreset::default(),
            },
            notify_tx,
            notify_rx,
        );
        let mut notifications = entry.notify_rx.lock().take().unwrap();
        agent.sessions.lock().insert(session_id.clone(), entry);

        agent
            .do_set_session_config_option(acp::v1::schema::SetSessionConfigOptionRequest::new(
                session_id,
                "model",
                ROUTED_MODEL_VALUE,
            ))
            .await
            .unwrap();

        let mut cleared = false;
        while let Ok((notification, _ack)) = notifications.try_recv() {
            if let acp::v1::schema::SessionUpdate::SessionInfoUpdate(info) = notification.update {
                cleared = info.meta.and_then(|meta| meta.get("currentModel").cloned())
                    == Some(serde_json::Value::Null);
            }
        }
        assert!(cleared);
    }

    /// A restored (load/fork/resume) session stores its bridge handle in the entry, and closing
    /// the session aborts the bridge instead of leaking it.
    #[cfg(feature = "unstable-elicitation")]
    #[tokio::test]
    async fn closing_a_session_stops_its_elicitation_bridge() {
        let spawner: AgentSpawner = Arc::new(|_ch, _ctx, _sc| Box::pin(async {}));
        let agent = ZephAcpAgent::new(spawner, 4, 1800, None);
        let session_id = acp::v1::schema::SessionId::new("restored".to_owned());
        let (_, io) = session_channel(4);
        let (notify_tx, notify_rx) = mpsc::channel(256);
        let mut entry = ZephAcpAgent::make_session_entry(
            io,
            Some("claude:opus".to_owned()),
            std::path::PathBuf::from("."),
            Arc::new(RwLock::new(None::<PendingModelSwitch>)),
            SessionConfigSeed {
                thinking_enabled: false,
                auto_approve_level: Arc::new(RwLock::new(AcpAutoApproveLevel::AutoEdit)),
                temperature_preset: zeph_config::AcpTemperaturePreset::Creative,
            },
            notify_tx,
            notify_rx,
        );
        let bridge = tokio::spawn(std::future::pending::<()>());
        let probe = bridge.abort_handle();
        entry.elicitation_bridge_handle = Some(bridge);
        agent.sessions.lock().insert(session_id.clone(), entry);

        agent.sessions.lock().remove(&session_id);
        tokio::task::yield_now().await;

        assert!(probe.is_finished(), "the bridge must end with its session");
    }
}

#[cfg(test)]
mod close_teardown_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use agent_client_protocol::v1::schema;
    use futures::FutureExt as _;
    use tokio::sync::{mpsc, oneshot};
    use zeph_core::channel::{Channel as _, LoopbackChannel};

    use super::session_channel;
    use zeph_llm::any::AnyProvider;
    use zeph_llm::mock::MockProvider;

    use crate::agent::{AgentSpawner, SessionConfigSeed, ZephAcpAgentState};

    fn state_with_title_provider(delay_ms: u64) -> ZephAcpAgentState {
        let spawner: AgentSpawner = Arc::new(|_ch, _ctx, _sc| Box::pin(async {}));
        ZephAcpAgentState::new(spawner, 4, 1800, None).with_provider_factory(
            Arc::new(move |_| {
                Some(AnyProvider::Mock(
                    MockProvider::default().with_delay(delay_ms),
                ))
            }),
            Arc::new(parking_lot::RwLock::new(vec!["mock:model".to_owned()])),
        )
    }

    fn register_session(
        state: &ZephAcpAgentState,
    ) -> (schema::SessionId, LoopbackChannel, super::NotifyReceiver) {
        register_session_as(state, "close-teardown")
    }

    fn register_session_as(
        state: &ZephAcpAgentState,
        id: &str,
    ) -> (schema::SessionId, LoopbackChannel, super::NotifyReceiver) {
        let session_id = schema::SessionId::new(id.to_owned());
        let (channel, io) = session_channel(4);
        let (notify_tx, notify_rx) = mpsc::channel(256);
        let entry = ZephAcpAgentState::make_session_entry(
            io,
            Some("mock:model".to_owned()),
            PathBuf::from("."),
            Arc::new(parking_lot::RwLock::new(None)),
            SessionConfigSeed {
                thinking_enabled: false,
                auto_approve_level: Arc::default(),
                temperature_preset: zeph_config::AcpTemperaturePreset::default(),
            },
            notify_tx,
            notify_rx,
        );
        state.sessions.lock().insert(session_id.clone(), entry);
        let notify_rx = state
            .sessions
            .lock()
            .get(&session_id)
            .and_then(|e| e.notify_rx.lock().take())
            .expect("notify receiver of a fresh entry");
        (session_id, channel, notify_rx)
    }

    /// #7336: close lets the agent loop end its input and drain, after the title call it is
    /// billed for has finished.
    #[tokio::test(start_paused = true)]
    async fn close_waits_for_the_title_call_then_lets_the_loop_finish() {
        let state = state_with_title_provider(1_000);
        let (session_id, mut channel, mut notify_rx) = register_session(&state);
        let (drained_tx, drained_rx) = oneshot::channel();
        let agent_loop = tokio::spawn(async move {
            while matches!(channel.recv().await, Ok(Some(_))) {}
            let mut title_done = false;
            while let Ok((notification, _ack)) = notify_rx.try_recv() {
                title_done |= matches!(
                    notification.update,
                    schema::SessionUpdate::SessionInfoUpdate(_)
                );
            }
            let _ = drained_tx.send(title_done);
        });
        state.set_agent_loop_handle(&session_id, agent_loop);
        state.maybe_generate_session_title(&session_id, "hello");

        state
            .do_close_session(schema::CloseSessionRequest::new(session_id))
            .await
            .expect("close");

        assert_eq!(
            drained_rx.await,
            Ok(true),
            "the loop must finish by itself, after the title call"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn close_cancels_the_turn_without_waiting_for_the_title_call() {
        let state = state_with_title_provider(4_000);
        let (session_id, mut channel, notify_rx) = register_session(&state);
        // Nothing acknowledges notifications here, and the usage summary would wait for that.
        drop(notify_rx);
        let cancel = Arc::clone(
            &state
                .sessions
                .lock()
                .get(&session_id)
                .expect("registered")
                .cancel_signal,
        );
        let (cancelled_tx, cancelled_rx) = oneshot::channel();
        let started = tokio::time::Instant::now();
        let agent_loop = tokio::spawn(async move {
            cancel.notified().await;
            let _ = cancelled_tx.send(started.elapsed());
            while matches!(channel.recv().await, Ok(Some(_))) {}
        });
        state.set_agent_loop_handle(&session_id, agent_loop);
        state.maybe_generate_session_title(&session_id, "hello");

        state
            .do_close_session(schema::CloseSessionRequest::new(session_id))
            .await
            .expect("close");

        let cancelled_after = cancelled_rx.await.expect("the turn must be cancelled");
        assert!(
            cancelled_after < std::time::Duration::from_secs(1),
            "cancelled after {cancelled_after:?}"
        );
    }

    /// A loop that does not finish is told to skip its LLM work and aborted in the end.
    #[tokio::test(start_paused = true)]
    async fn close_interrupts_then_aborts_a_stuck_loop() {
        let state = state_with_title_provider(0);
        let (session_id, channel, _notify_rx) = register_session(&state);
        let cancel = Arc::clone(
            &state
                .sessions
                .lock()
                .get(&session_id)
                .expect("registered")
                .cancel_signal,
        );
        let (interrupted_tx, interrupted_rx) = oneshot::channel();
        let (alive_tx, alive_rx) = oneshot::channel::<()>();
        let agent_loop = tokio::spawn(async move {
            let _channel = channel;
            let _alive = alive_tx;
            // The turn cancellation, then the interrupt of the shutdown, which first drains the
            // permit of the former like `Agent::shutdown` does.
            cancel.notified().await;
            cancel.notified().now_or_never();
            cancel.notified().await;
            let _ = interrupted_tx.send(());
            std::future::pending::<()>().await;
        });
        state.set_agent_loop_handle(&session_id, agent_loop);

        state
            .do_close_session(schema::CloseSessionRequest::new(session_id))
            .await
            .expect("close");

        assert_eq!(interrupted_rx.await, Ok(()));
        assert!(alive_rx.await.is_err(), "the stuck loop must be aborted");
    }

    fn state_with_limit(max_sessions: usize) -> ZephAcpAgentState {
        let spawner: AgentSpawner = Arc::new(|_ch, _ctx, _sc| Box::pin(async {}));
        ZephAcpAgentState::new(spawner, max_sessions, 1800, None)
    }

    /// Register `id` with an agent loop that reports, once its input has ended, whether the
    /// session was marked as discarded.
    fn register_draining_probe(
        state: &ZephAcpAgentState,
        id: &str,
    ) -> (schema::SessionId, oneshot::Receiver<bool>) {
        let (session_id, mut channel, _notify_rx) = register_session_as(state, id);
        let discarded = state.sessions.lock()[&session_id].discarded.clone();
        let (drained_tx, drained_rx) = oneshot::channel();
        let agent_loop = tokio::spawn(async move {
            while matches!(channel.recv().await, Ok(Some(_))) {}
            let _ = drained_tx.send(discarded.is_cancelled());
        });
        state.set_agent_loop_handle(&session_id, agent_loop);
        (session_id, drained_rx)
    }

    /// #7415: an eviction lets the agent end by itself, so that it persists its state and
    /// records its usage.
    #[tokio::test(start_paused = true)]
    async fn every_lru_eviction_drains_its_agent_loop() {
        let state = state_with_limit(1);
        let (first, first_drained) = register_draining_probe(&state, "first");
        state.evict_oldest_idle_session_if_full().expect("eviction");
        assert!(state.ensure_not_closing(&first).is_err(), "still draining");

        let (_second, second_drained) = register_draining_probe(&state, "second");
        state.evict_oldest_idle_session_if_full().expect("eviction");

        assert_eq!(first_drained.await, Ok(false));
        assert_eq!(second_drained.await, Ok(false));
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        state.ensure_not_closing(&first).expect("the id is free");
    }

    #[tokio::test(start_paused = true)]
    async fn the_reaper_drains_an_expired_session() {
        let state = state_with_limit(4);
        let (session_id, drained) = register_draining_probe(&state, "expired");
        state.sessions.lock()[&session_id]
            .last_active_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);

        state.start_idle_reaper();

        assert_eq!(drained.await, Ok(false));
        assert!(!state.sessions.lock().contains_key(&session_id));
    }

    /// #7488: a turn the agent started by itself keeps its session.
    #[tokio::test(start_paused = true)]
    async fn a_session_whose_agent_runs_a_turn_is_not_evicted() {
        let state = state_with_limit(1);
        let (session_id, mut channel, _notify_rx) = register_session_as(&state, "busy");
        let input = state.sessions.lock()[&session_id].input_tx.clone();
        let (started_tx, started_rx) = oneshot::channel();
        let agent_loop = tokio::spawn(async move {
            channel.recv().await.expect("input");
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        state.set_agent_loop_handle(&session_id, agent_loop);
        // No `session/prompt` claims the session, as for a scheduled task.
        input
            .send(zeph_core::channel::RevocableMessage {
                message: zeph_core::channel::ChannelMessage {
                    text: "work".to_owned(),
                    attachments: Vec::new(),
                    is_guest_context: false,
                    is_from_bot: false,
                    owner_key: None,
                },
                cancel: tokio_util::sync::CancellationToken::new(),
                id: None,
            })
            .await
            .expect("queued");
        started_rx.await.expect("the turn runs");
        state.sessions.lock()[&session_id]
            .last_active_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);

        assert!(state.evict_oldest_idle_session_if_full().is_err());
        state.start_idle_reaper();
        tokio::time::sleep(std::time::Duration::from_mins(3)).await;
        assert!(state.sessions.lock().contains_key(&session_id));
    }

    /// The idle clock of a session restarts when a turn of its agent ends.
    #[tokio::test]
    async fn the_end_of_a_turn_marks_the_session_active() {
        use zeph_core::channel::Channel as _;

        let state = state_with_limit(1);
        let (session_id, mut channel, _notify_rx) = register_session_as(&state, "active");
        state.sessions.lock()[&session_id]
            .last_active_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);
        state.start_output_router(&session_id);

        channel.flush_chunks().await.expect("flush");

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while state.sessions.lock()[&session_id]
                .last_active_ms
                .load(std::sync::atomic::Ordering::Relaxed)
                == 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the flush must touch the session");
    }

    /// #7415: the agent of a deleted session ends by itself, told not to summarize it, and the
    /// persisted row stays deleted.
    #[tokio::test]
    async fn delete_discards_then_drains_and_removes_the_row() {
        let store = zeph_memory::store::SqliteStore::new(":memory:")
            .await
            .expect("store");
        let state = state_with_limit(4).with_store(store.clone());
        let (session_id, drained) = register_draining_probe(&state, "deleted");
        store
            .create_acp_session(&session_id.to_string(), None)
            .await
            .expect("row");

        let request = schema::DeleteSessionRequest::new(session_id.clone());
        let deleting = state.begin_delete_session(&request).expect("reserved");
        assert!(
            state.begin_delete_session(&request).is_err(),
            "the id is reserved until the delete ends"
        );
        assert!(state.finish_delete_session(deleting).await.expect("delete"));

        assert_eq!(drained.await, Ok(true));
        assert!(
            !store
                .acp_session_exists(&session_id.to_string())
                .await
                .expect("lookup")
        );
        state
            .ensure_not_closing(&session_id)
            .expect("the id is free");

        // With nothing live, a persisted row is still something to delete.
        store
            .create_acp_session(&session_id.to_string(), None)
            .await
            .expect("row");
        let deleting = state.begin_delete_session(&request).expect("reserved");
        assert!(state.finish_delete_session(deleting).await.expect("row"));
        let deleting = state.begin_delete_session(&request).expect("reserved");
        assert!(!state.finish_delete_session(deleting).await.expect("gone"));
    }
}
