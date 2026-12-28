// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reads each session's agent output for the whole life of the session.
//!
//! The agent also runs turns of its own (scheduled tasks, completed background work), so its
//! output channel must be read while no `session/prompt` is in flight, or the agent blocks once
//! the channel is full (#7452). One router task per session owns the channel: it forwards every
//! event to the client itself and only tells a prompt how its turn went, so that a prompt that
//! gives up takes no output with it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;

use agent_client_protocol as acp;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use zeph_core::channel::PromptId;
use zeph_core::{LoopbackEvent, StopHint};

#[cfg(feature = "unstable-session-usage")]
use super::SessionUsageAccumulator;
use super::{NotifySender, loopback_event_to_updates};

/// Queue `notification` for the session's drainer and wait until it has been sent.
///
/// # Errors
///
/// Fails when the drainer has stopped or does not acknowledge within `ack_timeout`.
pub(crate) async fn deliver_notification(
    notify_tx: &NotifySender,
    notification: acp::v1::schema::SessionNotification,
    ack_timeout: Duration,
) -> acp::Result<()> {
    let (ack_tx, ack_rx) = oneshot::channel();
    notify_tx
        .send((notification, ack_tx))
        .await
        .map_err(|_| acp::Error::internal_error().data("notification channel closed"))?;
    tokio::time::timeout(ack_timeout, ack_rx)
        .await
        .map_err(|_| {
            tracing::warn!(
                timeout_ms = ack_timeout.as_millis(),
                "notification ack timed out — IDE client may be hung"
            );
            acp::Error::internal_error().data("notification ack timed out")
        })?
        .map_err(|_| acp::Error::internal_error().data("notification ack lost"))
}

/// What one session's output events turn into on the client side.
#[derive(Clone)]
pub(crate) struct SessionForwarder {
    pub(crate) session_id: acp::v1::schema::SessionId,
    pub(crate) notify_tx: NotifySender,
    pub(crate) ack_timeout: Duration,
    /// Touched at the end of each turn, the agent's own included.
    pub(crate) last_active_ms: Arc<AtomicU64>,
    #[cfg(feature = "unstable-session-usage")]
    pub(crate) usage: Arc<Mutex<SessionUsageAccumulator>>,
    /// Whether the client advertised `session.tokenUsage`.
    #[cfg(feature = "unstable-session-usage")]
    pub(crate) token_usage_supported: bool,
}

impl SessionForwarder {
    /// Record the usage `event` carries and show it to the client.
    async fn forward(&self, event: LoopbackEvent) {
        self.forward_until(event, std::future::pending()).await;
    }

    /// [`Self::forward`], showing the client nothing more once `given_up` resolves.
    async fn forward_until(&self, event: LoopbackEvent, given_up: impl Future<Output = ()>) {
        self.record_usage(&event);
        tokio::select! {
            biased;
            () = given_up => {}
            () = self.deliver(event) => {}
        }
    }

    /// Show `event` to the client. Persisting the history is the agent's `SessionSink`'s job.
    async fn deliver(&self, event: LoopbackEvent) {
        for update in loopback_event_to_updates(event) {
            #[cfg(feature = "unstable-session-usage")]
            if !self.token_usage_supported
                && matches!(update, acp::v1::schema::SessionUpdate::TokenUsage(_))
            {
                continue;
            }
            let notification =
                acp::v1::schema::SessionNotification::new(self.session_id.clone(), update);
            if let Err(e) =
                deliver_notification(&self.notify_tx, notification, self.ack_timeout).await
            {
                tracing::warn!(error = %e, "failed to send notification");
                break;
            }
        }
    }

    #[cfg_attr(
        not(feature = "unstable-session-usage"),
        expect(
            clippy::unused_self,
            reason = "usage is accumulated only with `unstable-session-usage`"
        )
    )]
    fn record_usage(&self, event: &LoopbackEvent) {
        #[cfg(feature = "unstable-session-usage")]
        if let LoopbackEvent::Usage {
            usage,
            context_window,
            cost_cents,
        } = *event
        {
            self.usage.lock().record(usage, cost_cents, context_window);
        }
        #[cfg(not(feature = "unstable-session-usage"))]
        let _ = event;
    }
}

/// What a prompt learns about its turn while the router forwards it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TurnOutcome {
    pub(crate) stop_hint: Option<StopHint>,
}

impl TurnOutcome {
    fn record(&mut self, event: &LoopbackEvent) {
        if let LoopbackEvent::Stop(hint) = event {
            self.stop_hint = Some(*hint);
        }
    }
}

/// The prompt whose turn is next or running.
struct Route {
    prompt_id: PromptId,
    /// Closed by the prompt when it gives up.
    report: watch::Sender<TurnOutcome>,
    /// The agent has taken the prompt.
    started: bool,
}

/// Where a prompt's route waits for the router to pick it up.
enum Mailbox {
    Empty,
    Waiting(Route),
    /// The router is gone, so a new subscriber sees the end of the output at once.
    Closed,
}

/// The agent output of one session.
pub(crate) struct SessionOutput {
    source: Mutex<Option<mpsc::Receiver<LoopbackEvent>>>,
    mailbox: Arc<Mutex<Mailbox>>,
    stop: CancellationToken,
}

impl SessionOutput {
    pub(crate) fn new(source: mpsc::Receiver<LoopbackEvent>) -> Self {
        Self {
            source: Mutex::new(Some(source)),
            mailbox: Arc::new(Mutex::new(Mailbox::Empty)),
            stop: CancellationToken::new(),
        }
    }

    /// Ask to be told about the turn of `prompt_id`; call it before the prompt is queued.
    ///
    /// The channel closes once the whole turn has been sent to the client, or when the output
    /// ends. Dropping the receiver abandons the turn: the client is shown nothing more of it.
    pub(crate) fn subscribe(&self, prompt_id: PromptId) -> watch::Receiver<TurnOutcome> {
        let (report, rx) = watch::channel(TurnOutcome::default());
        let mut mailbox = self.mailbox.lock();
        if !matches!(*mailbox, Mailbox::Closed) {
            *mailbox = Mailbox::Waiting(Route {
                prompt_id,
                report,
                started: false,
            });
        }
        rx
    }

    /// The task reading the output until the agent ends; after [`Self::stop`] it discards it.
    ///
    /// `None` when it has been taken already.
    pub(crate) fn router(
        &self,
        forwarder: SessionForwarder,
    ) -> Option<impl Future<Output = ()> + Send + use<>> {
        let mut source = self.source.lock().take()?;
        let mailbox = Arc::clone(&self.mailbox);
        let stop = self.stop.clone();
        Some(async move {
            stop.run_until_cancelled(route_events(&mut source, &mailbox, &forwarder))
                .await;
            *mailbox.lock() = Mailbox::Closed;
            // A closed channel would fail the drain of the agent with errors (#7485).
            while let Some(event) = source.recv().await {
                forwarder.record_usage(&event);
            }
        })
    }

    /// Stop showing the output, without letting a full channel stall a session that is being
    /// removed.
    pub(crate) fn stop(&self) {
        self.stop.cancel();
    }
}

fn take_waiting(mailbox: &Mutex<Mailbox>) -> Option<Route> {
    let mut mailbox = mailbox.lock();
    match std::mem::replace(&mut *mailbox, Mailbox::Empty) {
        Mailbox::Waiting(route) => Some(route),
        other => {
            *mailbox = other;
            None
        }
    }
}

async fn route_events(
    source: &mut mpsc::Receiver<LoopbackEvent>,
    mailbox: &Mutex<Mailbox>,
    forwarder: &SessionForwarder,
) {
    let mut route: Option<Route> = None;
    // The rest of a turn whose prompt gave up is dropped, up to its `Flush`.
    let mut abandoned = false;
    while let Some(event) = source.recv().await {
        // Looked at after `recv`: a prompt subscribes before it is queued, so its route is here
        // before its `PromptStarted`.
        if let Some(next) = take_waiting(mailbox) {
            abandoned |= route.as_ref().is_some_and(|r| r.started);
            route = Some(next);
        }
        if let LoopbackEvent::PromptStarted(id) = event {
            // Only prompts are announced, so another id is the turn of a prompt that is gone.
            abandoned = match &mut route {
                Some(current) if current.prompt_id == id => {
                    current.started = true;
                    false
                }
                _ => true,
            };
            continue;
        }
        if route
            .as_ref()
            .is_some_and(|r| r.started && r.report.is_closed())
        {
            route = None;
            abandoned = true;
        }
        let is_flush = matches!(event, LoopbackEvent::Flush);
        if is_flush {
            forwarder
                .last_active_ms
                .store(super::epoch_ms(), Ordering::Relaxed);
        }
        if abandoned {
            abandoned = !is_flush;
            forwarder.record_usage(&event);
            continue;
        }
        let Some(current) = route.as_ref().filter(|r| r.started) else {
            forwarder.forward(event).await;
            continue;
        };
        current.report.send_modify(|outcome| outcome.record(&event));
        forwarder
            .forward_until(event, current.report.closed())
            .await;
        if is_flush {
            // Ends the prompt, now that the whole turn has been sent.
            route = None;
        }
    }
}

#[cfg(test)]
impl super::ZephAcpAgentState {
    /// Run a session's output router on the test runtime, as a connection does.
    pub(crate) fn start_output_router(&self, session_id: &acp::v1::schema::SessionId) {
        let router = {
            let sessions = self.sessions.lock();
            let entry = &sessions[session_id];
            entry.output.router(self.forwarder(session_id, entry))
        };
        tokio::spawn(router.expect("router of a fresh entry"));
    }
}
