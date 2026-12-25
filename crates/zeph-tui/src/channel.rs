// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::mpsc;
use zeph_core::channel::{
    ASK_USER_ANSWER_FIELD, ASK_USER_RETRY_HINT, AskUserAnswer, AskUserOutcome, AskUserRequest,
    Channel, ChannelError, ChannelMessage, ElicitationField, ElicitationFieldType,
    ElicitationRequest, ElicitationResponse, ReplyParseError, SkillCatalogItem, StatusText,
    ToolOutputEvent, ToolStartEvent,
};

use crate::command::TuiCommand;
use crate::event::AgentEvent;

/// Shown as the requesting party so the dialog never looks like a system prompt.
const ASK_USER_SOURCE: &str = "assistant question";

/// Map an `ask_user` question onto the elicitation dialog the TUI already renders.
///
/// A closed single choice becomes an enum field and a closed multi-choice a checkbox list; every
/// other kind (free text, a choice that also allows "other") becomes a text field. Esc on the
/// dialog cancels the question.
fn ask_user_form(request: &AskUserRequest, hint: Option<&str>) -> ElicitationRequest {
    let mut message = String::new();
    if let Some(hint) = hint {
        message.push_str(hint);
        message.push_str("\n\n");
    }
    let (field_type, description) = match (
        request.closed_choice_values(),
        request.multi_select_values(),
    ) {
        (Some(values), _) => (ElicitationFieldType::Enum(values), None),
        (None, Some(values)) => (ElicitationFieldType::MultiSelect(values), None),
        (None, None) => (ElicitationFieldType::String, request.dialog_answer_hint()),
    };
    if matches!(field_type, ElicitationFieldType::MultiSelect(_)) {
        message.push_str(&request.select_form_message());
    } else {
        message.push_str(&request.dialog_message());
    }
    ElicitationRequest {
        server_name: ASK_USER_SOURCE.to_owned(),
        message,
        fields: vec![ElicitationField {
            name: ASK_USER_ANSWER_FIELD.to_owned(),
            description,
            field_type,
            required: true,
        }],
    }
}

/// Map the submitted dialog value onto the question; `None` when it carries no answer at all
/// (the question is cancelled).
fn parse_submission(
    request: &AskUserRequest,
    value: &serde_json::Value,
) -> Option<Result<AskUserAnswer, ReplyParseError>> {
    let field = value.get(ASK_USER_ANSWER_FIELD)?;
    if let Some(items) = field.as_array() {
        let picked: Option<Vec<&str>> = items.iter().map(serde_json::Value::as_str).collect();
        return Some(match picked {
            Some(picked) => request.parse_dialog_selection(&picked),
            None => Err(ReplyParseError::NoMatch),
        });
    }
    Some(request.parse_dialog_answer(field.as_str()?))
}

/// The [`zeph_core::channel::Channel`] implementation for the TUI.
///
/// `TuiChannel` bridges the agent loop and the TUI render loop:
///
/// - **User input** arrives from [`App`](crate::App) via `user_input_rx` and
///   is forwarded to the agent as [`zeph_core::channel::ChannelMessage`].
/// - **Agent output** (chunks, tool events, status, diffs, confirmations) is
///   forwarded to the TUI via `agent_event_tx` as [`crate::event::AgentEvent`]
///   variants.
/// - An optional `command_rx` receives [`TuiCommand`] control messages without
///   going through the LLM loop (e.g. slash-commands).
///
/// # Examples
///
/// ```rust
/// use tokio::sync::mpsc;
/// use zeph_tui::TuiChannel;
/// use zeph_tui::event::AgentEvent;
///
/// let (user_tx, user_rx) = mpsc::channel(16);
/// let (agent_tx, _agent_rx) = mpsc::channel(16);
/// let channel = TuiChannel::new(user_rx, agent_tx);
/// ```
#[derive(Debug)]
pub struct TuiChannel {
    user_input_rx: mpsc::Receiver<String>,
    agent_event_tx: mpsc::Sender<AgentEvent>,
    accumulated: String,
    command_rx: Option<mpsc::Receiver<TuiCommand>>,
    /// Input read by [`exit_requested`](Self::exit_requested), served before `user_input_rx`.
    held_input: VecDeque<String>,
}

impl TuiChannel {
    /// Create a new `TuiChannel` from the given channel endpoints.
    ///
    /// # Arguments
    ///
    /// * `user_input_rx` — receives UTF-8 strings typed by the user in the input box.
    /// * `agent_event_tx` — sends agent lifecycle events to the TUI render loop.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::TuiChannel;
    /// use zeph_tui::event::AgentEvent;
    ///
    /// let (user_tx, user_rx) = mpsc::channel(16);
    /// let (agent_tx, _agent_rx) = mpsc::channel(16);
    /// let channel = TuiChannel::new(user_rx, agent_tx);
    /// ```
    #[must_use]
    pub fn new(
        user_input_rx: mpsc::Receiver<String>,
        agent_event_tx: mpsc::Sender<AgentEvent>,
    ) -> Self {
        Self {
            user_input_rx,
            agent_event_tx,
            accumulated: String::new(),
            command_rx: None,
            held_input: VecDeque::new(),
        }
    }

    /// Wait until the user types `/exit` or `/quit`, for a host that does not read input yet.
    ///
    /// Other input read meanwhile stays queued, in order, for `recv` and `try_recv`. Cancel safe.
    /// Never returns once the input side is closed.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::TuiChannel;
    ///
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let (user_tx, user_rx) = mpsc::channel(16);
    /// let (agent_tx, _agent_rx) = mpsc::channel(16);
    /// let mut channel = TuiChannel::new(user_rx, agent_tx);
    /// user_tx.send("/exit".to_owned()).await.unwrap();
    /// channel.exit_requested().await;
    /// # });
    /// ```
    pub async fn exit_requested(&mut self) {
        while let Some(text) = self.user_input_rx.recv().await {
            if matches!(text.trim(), "/exit" | "/quit") {
                return;
            }
            self.held_input.push_back(text);
        }
        std::future::pending::<()>().await;
    }

    /// Attach an optional command receiver for slash-command dispatch.
    ///
    /// When set, the agent loop can call [`try_recv_command`](Self::try_recv_command)
    /// to drain pending [`TuiCommand`] values without going through the LLM.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::{TuiChannel, TuiCommand};
    /// use zeph_tui::event::AgentEvent;
    ///
    /// let (user_tx, user_rx) = mpsc::channel(16);
    /// let (agent_tx, _agent_rx) = mpsc::channel(16);
    /// let (_cmd_tx, cmd_rx) = mpsc::channel(8);
    /// let channel = TuiChannel::new(user_rx, agent_tx).with_command_rx(cmd_rx);
    /// ```
    #[must_use]
    pub fn with_command_rx(mut self, rx: mpsc::Receiver<TuiCommand>) -> Self {
        self.command_rx = Some(rx);
        self
    }

    /// Non-blocking attempt to receive a pending [`TuiCommand`].
    ///
    /// Returns `None` if no command receiver was attached or the channel is empty.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::{TuiChannel, TuiCommand};
    /// use zeph_tui::event::AgentEvent;
    ///
    /// let (user_tx, user_rx) = mpsc::channel(16);
    /// let (agent_tx, _agent_rx) = mpsc::channel(16);
    /// let (cmd_tx, cmd_rx) = mpsc::channel(8);
    /// cmd_tx.try_send(TuiCommand::SkillList).unwrap();
    /// let mut channel = TuiChannel::new(user_rx, agent_tx).with_command_rx(cmd_rx);
    /// assert_eq!(channel.try_recv_command(), Some(TuiCommand::SkillList));
    /// assert_eq!(channel.try_recv_command(), None);
    /// ```
    pub fn try_recv_command(&mut self) -> Option<TuiCommand> {
        self.command_rx.as_mut()?.try_recv().ok()
    }
}

#[cfg_attr(
    not(feature = "profiling"),
    expect(
        clippy::unused_async_trait_impl,
        reason = "The Channel interface is async, and display-only updates enqueue TUI events without waiting."
    )
)]
impl Channel for TuiChannel {
    fn ask_user_support(&self) -> zeph_core::channel::AskUserSupport {
        zeph_core::channel::AskUserSupport::Interactive
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.recv", skip_all)
    )]
    async fn recv(&mut self) -> Result<Option<ChannelMessage>, ChannelError> {
        let next = match self.held_input.pop_front() {
            Some(text) => Some(text),
            None => self.user_input_rx.recv().await,
        };
        match next {
            Some(text) => {
                self.accumulated.clear();
                Ok(Some(ChannelMessage {
                    text,
                    attachments: vec![],
                    is_guest_context: false,
                    is_from_bot: false,
                    owner_key: None,
                }))
            }
            None => Ok(None),
        }
    }

    fn try_recv(&mut self) -> Option<ChannelMessage> {
        let next = self
            .held_input
            .pop_front()
            .or_else(|| self.user_input_rx.try_recv().ok());
        next.map(|text| {
            self.accumulated.clear();
            ChannelMessage {
                text,
                attachments: vec![],
                is_guest_context: false,
                is_from_bot: false,
                owner_key: None,
            }
        })
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send", skip_all)
    )]
    async fn send(&mut self, text: &str) -> Result<(), ChannelError> {
        // Full message is the final rendered response for a turn; losing it leaves the chat
        // panel blank. Use a bounded timeout rather than try_send.
        let event = AgentEvent::FullMessage(text.to_owned());
        match tokio::time::timeout(
            std::time::Duration::from_millis(100),
            self.agent_event_tx.send(event),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(ChannelError::ChannelClosed),
            Err(_elapsed) => {
                tracing::warn!("TuiChannel::send timed out after 100ms, dropping full message");
            }
        }
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_chunk", skip_all)
    )]
    async fn send_chunk(&mut self, chunk: &str) -> Result<(), ChannelError> {
        self.accumulated.push_str(chunk);
        // Non-critical: dropping a chunk loses partial streaming output but agent continues.
        let _ = self
            .agent_event_tx
            .try_send(AgentEvent::Chunk(chunk.to_owned()));
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_thinking_chunk", skip_all)
    )]
    #[cfg_attr(
        not(feature = "profiling"),
        expect(
            clippy::unused_async_trait_impl,
            reason = "send_thinking_chunk implements the Channel async interface and only enqueues a non-blocking UI event."
        )
    )]
    async fn send_thinking_chunk(&mut self, chunk: &str) -> Result<(), ChannelError> {
        // Non-critical: display-only text, the turn continues without it.
        if let Err(e) = self
            .agent_event_tx
            .try_send(AgentEvent::ThinkingChunk(chunk.to_owned()))
        {
            tracing::warn!(error = %e, "TuiChannel: dropping thinking chunk");
        }
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.flush_chunks", skip_all)
    )]
    async fn flush_chunks(&mut self) -> Result<(), ChannelError> {
        // Non-critical: visual signal that streaming ended.
        let _ = self.agent_event_tx.try_send(AgentEvent::Flush);
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_typing", skip_all)
    )]
    async fn send_typing(&mut self) -> Result<(), ChannelError> {
        // Non-critical: throbber hint only.
        let _ = self.agent_event_tx.try_send(AgentEvent::Typing);
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_status", skip_all)
    )]
    async fn send_status(&mut self, text: &StatusText) -> Result<(), ChannelError> {
        // Non-critical: informational status text.
        let _ = self
            .agent_event_tx
            .try_send(AgentEvent::Status(text.to_string()));
        Ok(())
    }
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "clear_status implements the Channel async interface and only enqueues a non-blocking UI event."
    )]
    async fn clear_status(&mut self) -> Result<(), ChannelError> {
        // Non-critical: informational status text.
        let _ = self.agent_event_tx.try_send(AgentEvent::ClearStatus);
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_queue_count", skip_all)
    )]
    async fn send_queue_count(&mut self, count: usize) -> Result<(), ChannelError> {
        // Non-critical: display-only counter.
        let _ = self.agent_event_tx.try_send(AgentEvent::QueueCount(count));
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_context_estimate", skip_all)
    )]
    async fn send_context_estimate(&mut self, tokens: usize) -> Result<(), ChannelError> {
        // Non-critical: informational estimate shown in the input block title.
        let _ = self
            .agent_event_tx
            .try_send(AgentEvent::ContextEstimate(tokens));
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_skill_catalog", skip_all)
    )]
    async fn send_skill_catalog(&mut self, items: &[SkillCatalogItem]) -> Result<(), ChannelError> {
        // Non-critical: refreshes the mention picker's Skills tab if one is open;
        // startup/hot-reload emits arrive well before any user interaction.
        let _ = self
            .agent_event_tx
            .try_send(AgentEvent::SkillCatalog(Arc::from(items.to_vec())));
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_transcript_backfill", skip_all)
    )]
    async fn send_transcript_backfill(
        &mut self,
        entries: &[zeph_commands::TranscriptEntry],
    ) -> Result<(), ChannelError> {
        // Structured backfill into SessionSlot::messages via App::backfill_history_display_only
        // — split from input_history/up-arrow recall (spec-068 §13.7, AC-20). Overrides the
        // default `Channel::send_transcript_backfill`, which would otherwise flatten to one
        // string via TranscriptFormatter and lose per-message role/tool rendering.
        let _ = self
            .agent_event_tx
            .try_send(AgentEvent::HistoryBackfill(entries.to_vec()));
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_resume_banner", skip_all)
    )]
    async fn send_resume_banner(&mut self, text: &str) -> Result<(), ChannelError> {
        // Persistent header banner (spec-068 §13.5), same as the startup path — covers
        // live mid-session swaps too (`/conv resume`, `/conv fork`, AC-23).
        let _ = self
            .agent_event_tx
            .try_send(AgentEvent::ResumeBanner(text.to_owned()));
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_tool_start", skip_all)
    )]
    async fn send_tool_start(&mut self, event: ToolStartEvent) -> Result<(), ChannelError> {
        let command = event
            .params
            .as_ref()
            .and_then(|p| {
                p.get("command")
                    .or_else(|| p.get("path"))
                    .or_else(|| p.get("url"))
            })
            .and_then(|v| v.as_str())
            .unwrap_or(event.tool_name.as_str())
            .to_owned();
        // Non-critical: visual indicator only.
        let _ = self.agent_event_tx.try_send(AgentEvent::ToolStart {
            tool_name: event.tool_name,
            command,
            tool_call_id: event.tool_call_id,
            is_mcp: event.is_mcp,
        });
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.send_tool_output", skip_all)
    )]
    async fn send_tool_output(&mut self, event: ToolOutputEvent) -> Result<(), ChannelError> {
        tracing::debug!(
            tool_name = %event.tool_name.as_str(),
            has_diff = event.diff.is_some(),
            "TuiChannel::send_tool_output called"
        );
        // Substantive user-facing content: bounded send so the output is displayed unless
        // the TUI is severely stalled (>100ms). On timeout, drop silently; on channel
        // close, propagate the error.
        let agent_event = AgentEvent::ToolOutput {
            tool_name: event.tool_name,
            command: event.display.clone(),
            output: event.display.clone(),
            success: !event.status.is_failure(),
            diff: event.diff,
            filter_stats: event.filter_stats,
            kept_lines: event.kept_lines,
            tool_call_id: event.tool_call_id,
        };
        match tokio::time::timeout(
            std::time::Duration::from_millis(100),
            self.agent_event_tx.send(agent_event),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(ChannelError::ChannelClosed),
            Err(_elapsed) => {
                tracing::warn!(
                    "TuiChannel::send_tool_output timed out after 100ms, dropping output"
                );
            }
        }
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.confirm", skip_all)
    )]
    async fn confirm(&mut self, prompt: &str) -> Result<bool, ChannelError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.agent_event_tx
            .send(AgentEvent::ConfirmRequest {
                prompt: prompt.to_owned(),
                response_tx: tx,
            })
            .await
            .map_err(|_| ChannelError::ChannelClosed)?;
        rx.await.map_err(|_| ChannelError::ConfirmCancelled)
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.elicit", skip_all)
    )]
    async fn elicit(
        &mut self,
        request: ElicitationRequest,
    ) -> Result<ElicitationResponse, ChannelError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.agent_event_tx
            .send(AgentEvent::ElicitationRequest {
                request,
                response_tx: tx,
            })
            .await
            .map_err(|_| ChannelError::ChannelClosed)?;
        rx.await.map_err(|_| ChannelError::ChannelClosed)
    }

    /// Show the question in a modal dialog. Esc cancels it; the dialog also closes on its own
    /// when the agent drops this future (timeout or turn cancel).
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.ask_user", skip_all)
    )]
    async fn ask_user(&mut self, request: AskUserRequest) -> Result<AskUserOutcome, ChannelError> {
        let mut hint: Option<&str> = None;
        loop {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.agent_event_tx
                .send(AgentEvent::ElicitationRequest {
                    request: ask_user_form(&request, hint),
                    response_tx: tx,
                })
                .await
                .map_err(|_| ChannelError::ChannelClosed)?;
            let response = rx.await.map_err(|_| ChannelError::ChannelClosed)?;
            let ElicitationResponse::Accepted(value) = response else {
                return Ok(AskUserOutcome::Cancelled);
            };
            let Some(parsed) = parse_submission(&request, &value) else {
                return Ok(AskUserOutcome::Cancelled);
            };
            match parsed {
                Ok(answer) => return Ok(AskUserOutcome::Answered(answer)),
                Err(error) => {
                    tracing::debug!(%error, "ask_user: dialog answer did not match the question");
                    hint = Some(ASK_USER_RETRY_HINT);
                }
            }
        }
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.notify_foreground_subagent_started", skip_all)
    )]
    async fn notify_foreground_subagent_started(
        &mut self,
        id: &str,
        name: &str,
    ) -> Result<(), ChannelError> {
        // Non-critical: visual navigation only.
        let _ = self
            .agent_event_tx
            .try_send(AgentEvent::ForegroundSubagentStarted {
                id: id.to_owned(),
                name: name.to_owned(),
            });
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.notify_foreground_subagent_completed", skip_all)
    )]
    async fn notify_foreground_subagent_completed(
        &mut self,
        id: &str,
        name: &str,
        success: bool,
    ) -> Result<(), ChannelError> {
        // Non-critical: visual navigation only.
        let _ = self
            .agent_event_tx
            .try_send(AgentEvent::ForegroundSubagentCompleted {
                id: id.to_owned(),
                name: name.to_owned(),
                success,
            });
        Ok(())
    }

    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tui.channel.notify_background_subagent_completed", skip_all)
    )]
    async fn notify_background_subagent_completed(
        &mut self,
        id: &str,
        name: &str,
        success: bool,
    ) -> Result<(), ChannelError> {
        // Non-critical: visual navigation only.
        let _ = self
            .agent_event_tx
            .try_send(AgentEvent::BackgroundSubagentCompleted {
                id: id.to_owned(),
                name: name.to_owned(),
                success,
            });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;
    use zeph_core::channel::{ASK_USER_HEADER, ChoiceOptions, OtherAnswer};

    fn make_channel() -> (TuiChannel, mpsc::Sender<String>, mpsc::Receiver<AgentEvent>) {
        let (user_tx, user_rx) = mpsc::channel(16);
        let (agent_tx, agent_rx) = mpsc::channel(16);
        let channel = TuiChannel::new(user_rx, agent_tx);
        (channel, user_tx, agent_rx)
    }

    #[tokio::test]
    async fn recv_returns_user_input() {
        let (mut ch, user_tx, _agent_rx) = make_channel();
        user_tx.send("hello".into()).await.unwrap();
        let msg = ch.recv().await.unwrap().unwrap();
        assert_eq!(msg.text, "hello");
    }

    #[tokio::test]
    async fn recv_returns_none_when_sender_dropped() {
        let (mut ch, user_tx, _agent_rx) = make_channel();
        drop(user_tx);
        let msg = ch.recv().await.unwrap();
        assert!(msg.is_none());
    }

    #[tokio::test]
    async fn send_thinking_chunk_forwards_thinking_event() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.send_thinking_chunk("let me add").await.unwrap();
        assert_matches!(
            agent_rx.recv().await,
            Some(AgentEvent::ThinkingChunk(t)) if t == "let me add"
        );
    }

    #[tokio::test]
    async fn send_forwards_full_message() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.send("response text").await.unwrap();
        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::FullMessage(t) if t == "response text");
    }

    #[tokio::test]
    async fn send_chunk_forwards_and_accumulates() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.send_chunk("hel").await.unwrap();
        ch.send_chunk("lo").await.unwrap();
        assert_eq!(ch.accumulated, "hello");

        let e1 = agent_rx.recv().await.unwrap();
        assert_matches!(e1, AgentEvent::Chunk(t) if t == "hel");
        let e2 = agent_rx.recv().await.unwrap();
        assert_matches!(e2, AgentEvent::Chunk(t) if t == "lo");
    }

    #[tokio::test]
    async fn flush_chunks_sends_flush_event() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.flush_chunks().await.unwrap();
        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::Flush);
    }

    #[tokio::test]
    async fn send_typing_sends_typing_event() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.send_typing().await.unwrap();
        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::Typing);
    }

    #[tokio::test]
    async fn confirm_sends_request_and_returns_response() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();

        let confirm_fut = tokio::spawn(async move { ch.confirm("delete?").await.unwrap() }); // EXEMPT: test-only

        let evt = agent_rx.recv().await.unwrap();
        if let AgentEvent::ConfirmRequest {
            prompt,
            response_tx,
        } = evt
        {
            assert_eq!(prompt, "delete?");
            response_tx.send(true).unwrap();
        } else {
            panic!("expected ConfirmRequest");
        }

        assert!(confirm_fut.await.unwrap());
    }

    #[tokio::test]
    async fn confirm_returns_false_on_rejection() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();

        let confirm_fut = tokio::spawn(async move { ch.confirm("proceed?").await.unwrap() }); // EXEMPT: test-only

        let evt = agent_rx.recv().await.unwrap();
        if let AgentEvent::ConfirmRequest { response_tx, .. } = evt {
            response_tx.send(false).unwrap();
        } else {
            panic!("expected ConfirmRequest");
        }

        assert!(!confirm_fut.await.unwrap());
    }

    #[tokio::test]
    async fn confirm_errors_when_receiver_dropped() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();

        let confirm_fut = tokio::spawn(async move { ch.confirm("test?").await }); // EXEMPT: test-only

        let evt = agent_rx.recv().await.unwrap();
        if let AgentEvent::ConfirmRequest { response_tx, .. } = evt {
            drop(response_tx);
        }

        assert!(confirm_fut.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn recv_clears_accumulated() {
        let (mut ch, user_tx, _agent_rx) = make_channel();
        ch.accumulated = "old data".into();
        user_tx.send("new".into()).await.unwrap();
        ch.recv().await.unwrap();
        assert_eq!(ch.accumulated.len(), 0);
    }

    #[tokio::test]
    async fn send_status_sends_status_event() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.send_status(&StatusText::new("summarizing...").unwrap())
            .await
            .unwrap();
        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::Status(t) if t == "summarizing...");
    }

    #[tokio::test]
    async fn clear_status_sends_typed_clear_event() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.clear_status().await.unwrap();
        assert_matches!(agent_rx.recv().await.unwrap(), AgentEvent::ClearStatus);
    }

    #[test]
    fn try_recv_returns_none_when_empty() {
        let (mut ch, _user_tx, _agent_rx) = make_channel();
        assert!(ch.try_recv().is_none());
    }

    #[test]
    fn try_recv_returns_message() {
        let (mut ch, user_tx, _agent_rx) = make_channel();
        user_tx.try_send("queued".into()).unwrap();
        let msg = ch.try_recv().unwrap();
        assert_eq!(msg.text, "queued");
        assert_eq!(ch.accumulated.len(), 0);
    }

    #[tokio::test]
    async fn send_skill_catalog_forwards_event() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        let items = vec![SkillCatalogItem {
            name: "web_search".into(),
            description: "Search the web".into(),
        }];
        ch.send_skill_catalog(&items).await.unwrap();
        let evt = agent_rx.recv().await.unwrap();
        match evt {
            AgentEvent::SkillCatalog(got) => {
                assert_eq!(got.len(), 1);
                assert_eq!(got[0].name, "web_search");
            }
            other => panic!("expected SkillCatalog, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn send_queue_count_forwards_event() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.send_queue_count(3).await.unwrap();
        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::QueueCount(3));
    }

    #[test]
    fn tui_channel_debug() {
        let (ch, _user_tx, _agent_rx) = make_channel();
        let debug = format!("{ch:?}");
        assert!(debug.contains("TuiChannel"));
    }

    #[test]
    fn try_recv_command_returns_none_without_receiver() {
        let (mut ch, _user_tx, _agent_rx) = make_channel();
        assert!(ch.try_recv_command().is_none());
    }

    #[test]
    fn try_recv_command_returns_none_when_empty() {
        let (ch, _user_tx, _agent_rx) = make_channel();
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let mut ch = ch.with_command_rx(cmd_rx);
        assert!(ch.try_recv_command().is_none());
    }

    #[test]
    fn try_recv_command_returns_sent_command() {
        let (ch, _user_tx, _agent_rx) = make_channel();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        cmd_tx.try_send(TuiCommand::SkillList).unwrap();
        let mut ch = ch.with_command_rx(cmd_rx);
        let cmd = ch.try_recv_command().expect("should receive command");
        assert_eq!(cmd, TuiCommand::SkillList);
        assert!(ch.try_recv_command().is_none(), "second call returns None");
    }

    #[tokio::test]
    async fn send_tool_start_forwards_event_with_command_from_params() {
        use zeph_core::channel::ToolStartEvent;
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.send_tool_start(ToolStartEvent {
            tool_name: "bash".into(),
            tool_call_id: zeph_common::ToolExecutionId::new("id1").unwrap(),
            params: Some(serde_json::json!({"command": "ls -la"})),
            parent_tool_use_id: None,
            started_at: std::time::Instant::now(),
            speculative: false,
            sandbox_profile: None,
            is_mcp: false,
        })
        .await
        .unwrap();
        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::ToolStart { ref tool_name, ref command, .. }
                if tool_name == "bash" && command == "ls -la",
            "expected ToolStart with command from params"
        );
    }

    #[tokio::test]
    async fn send_tool_start_falls_back_to_tool_name() {
        use zeph_core::channel::ToolStartEvent;
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.send_tool_start(ToolStartEvent {
            tool_name: "memory_search".into(),
            tool_call_id: zeph_common::ToolExecutionId::new("id2").unwrap(),
            params: None,
            parent_tool_use_id: None,
            started_at: std::time::Instant::now(),
            speculative: false,
            sandbox_profile: None,
            is_mcp: false,
        })
        .await
        .unwrap();
        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::ToolStart { ref tool_name, ref command, .. }
                if tool_name == "memory_search" && command == "memory_search",
            "expected ToolStart with tool_name as fallback command"
        );
    }

    #[tokio::test]
    async fn send_tool_start_forwards_tool_call_id_value() {
        use zeph_core::channel::ToolStartEvent;
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.send_tool_start(ToolStartEvent {
            tool_name: "bash".into(),
            tool_call_id: zeph_common::ToolExecutionId::new("uuid-abc-123").unwrap(),
            params: Some(serde_json::json!({"command": "echo hi"})),
            parent_tool_use_id: None,
            started_at: std::time::Instant::now(),
            speculative: false,
            sandbox_profile: None,
            is_mcp: false,
        })
        .await
        .unwrap();
        let evt = agent_rx.recv().await.unwrap();
        match evt {
            AgentEvent::ToolStart { tool_call_id, .. } => {
                assert_eq!(
                    tool_call_id,
                    zeph_common::ToolExecutionId::new("uuid-abc-123").unwrap()
                );
            }
            other => panic!("expected ToolStart, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn send_tool_output_bundles_diff_atomically() {
        use zeph_core::channel::ToolOutputEvent;
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        let diff = zeph_core::DiffData {
            file_path: "src/main.rs".into(),
            old_content: "old".into(),
            new_content: "new".into(),
        };
        ch.send_tool_output(ToolOutputEvent {
            tool_name: "bash".into(),
            display: "[tool output: bash]\n```\nok\n```".into(),
            diff: Some(diff),
            filter_stats: None,
            kept_lines: None,
            locations: None,
            tool_call_id: zeph_common::ToolExecutionId::generate(),

            terminal_id: None,
            status: zeph_core::ToolStatus::Success,
            parent_tool_use_id: None,
            raw_response: None,
            started_at: None,
        })
        .await
        .unwrap();

        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::ToolOutput { ref tool_name, ref diff, .. } if tool_name == "bash" && diff.is_some(),
            "expected ToolOutput with diff"
        );
    }

    #[tokio::test]
    async fn send_tool_output_without_diff_sends_tool_event() {
        use zeph_core::channel::ToolOutputEvent;
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.send_tool_output(ToolOutputEvent {
            tool_name: "read".into(),
            display: "[tool output: read]\n```\ncontent\n```".into(),
            diff: None,
            filter_stats: None,
            kept_lines: None,
            locations: None,
            tool_call_id: zeph_common::ToolExecutionId::generate(),

            terminal_id: None,
            status: zeph_core::ToolStatus::Success,
            parent_tool_use_id: None,
            raw_response: None,
            started_at: None,
        })
        .await
        .unwrap();

        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::ToolOutput { ref tool_name, .. } if tool_name == "read",
            "expected ToolOutput"
        );
    }

    #[tokio::test]
    async fn send_tool_output_marker_follows_status_is_failure() {
        use zeph_core::ToolStatus;
        use zeph_core::channel::ToolOutputEvent;
        let exit_3 = ToolStatus::from_exit_code(3);
        let cases = [
            (ToolStatus::Success, true),
            (exit_3, false),
            (ToolStatus::Failed, false),
        ];
        for (status, expect_success) in cases {
            let (mut ch, _user_tx, mut agent_rx) = make_channel();
            ch.send_tool_output(ToolOutputEvent {
                tool_name: "bash".into(),
                display: "out".into(),
                diff: None,
                filter_stats: None,
                kept_lines: None,
                locations: None,
                tool_call_id: zeph_common::ToolExecutionId::generate(),
                terminal_id: None,
                status,
                parent_tool_use_id: None,
                raw_response: None,
                started_at: None,
            })
            .await
            .unwrap();
            let evt = agent_rx.recv().await.unwrap();
            assert_matches!(evt, AgentEvent::ToolOutput { success, .. } if success == expect_success,
                "{status:?} must render success={expect_success}"
            );
        }
    }

    /// Verify that non-critical send methods return `Ok(())` without blocking
    /// when the channel is full (backpressure test).
    #[tokio::test]
    async fn notify_foreground_subagent_started_sends_event() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.notify_foreground_subagent_started("sa-1", "planner")
            .await
            .unwrap();
        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::ForegroundSubagentStarted { ref id, ref name }
                if id == "sa-1" && name == "planner",
            "expected ForegroundSubagentStarted"
        );
    }

    #[tokio::test]
    async fn notify_foreground_subagent_completed_sends_event_success() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.notify_foreground_subagent_completed("sa-2", "coder", true)
            .await
            .unwrap();
        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::ForegroundSubagentCompleted { ref id, ref name, success }
                if id == "sa-2" && name == "coder" && success,
            "expected ForegroundSubagentCompleted with success=true"
        );
    }

    #[tokio::test]
    async fn notify_foreground_subagent_completed_sends_event_failure() {
        let (mut ch, _user_tx, mut agent_rx) = make_channel();
        ch.notify_foreground_subagent_completed("sa-3", "builder", false)
            .await
            .unwrap();
        let evt = agent_rx.recv().await.unwrap();
        assert_matches!(evt, AgentEvent::ForegroundSubagentCompleted { success, .. } if !success,
            "expected ForegroundSubagentCompleted with success=false"
        );
    }

    #[tokio::test]
    async fn non_critical_send_returns_ok_when_channel_full() {
        // Capacity 1 — fill it, then try to send non-critical events.
        let (user_tx, user_rx) = mpsc::channel(16);
        let (agent_tx, _agent_rx) = mpsc::channel::<AgentEvent>(1);
        let mut ch = TuiChannel::new(user_rx, agent_tx.clone());
        // Drop user_rx handle we kept only to satisfy make_channel API.
        drop(user_tx);

        // Fill channel to capacity.
        agent_tx
            .try_send(AgentEvent::Typing)
            .expect("channel has capacity 1");

        // All non-critical methods must return Ok(()) immediately even though the channel is full.
        assert!(
            ch.send("hello").await.is_ok(),
            "send should not block or error"
        );
        assert!(
            ch.send_chunk("chunk").await.is_ok(),
            "send_chunk should not block or error"
        );
        assert!(
            ch.flush_chunks().await.is_ok(),
            "flush_chunks should not block or error"
        );
        assert!(
            ch.send_typing().await.is_ok(),
            "send_typing should not block or error"
        );
        assert!(
            ch.send_status(&StatusText::new("status").unwrap())
                .await
                .is_ok(),
            "send_status should not block or error"
        );
        assert!(
            ch.send_queue_count(3).await.is_ok(),
            "send_queue_count should not block or error"
        );
    }

    fn choice(other: OtherAnswer) -> AskUserRequest {
        let options = ChoiceOptions::new(vec!["red".into(), "green".into()]).unwrap();
        AskUserRequest::single_choice("Pick", options, other).unwrap()
    }

    #[test]
    fn form_carries_the_fixed_header_and_a_labelled_source() {
        let form = ask_user_form(&choice(OtherAnswer::Forbidden), None);
        assert_eq!(form.server_name, ASK_USER_SOURCE);
        assert!(
            form.message.starts_with(ASK_USER_HEADER),
            "{}",
            form.message
        );
        assert!(form.message.contains("Pick"));
    }

    #[test]
    fn closed_single_choice_is_an_enum_field() {
        let form = ask_user_form(&choice(OtherAnswer::Forbidden), None);
        assert!(matches!(
            &form.fields[0].field_type,
            ElicitationFieldType::Enum(labels) if labels == &["1. red", "2. green"]
        ));
    }

    #[test]
    fn other_allowed_becomes_text_with_numbered_options() {
        let form = ask_user_form(&choice(OtherAnswer::Allowed), None);
        assert!(matches!(
            form.fields[0].field_type,
            ElicitationFieldType::String
        ));
        assert!(form.message.contains("1. red") && form.message.contains("2. green"));
    }

    #[test]
    fn hint_is_shown_before_the_header() {
        let form = ask_user_form(&choice(OtherAnswer::Forbidden), Some("try again"));
        assert!(form.message.starts_with("try again"));
        assert!(form.message.contains(ASK_USER_HEADER));
    }

    #[tokio::test]
    async fn ask_user_returns_the_selected_option() {
        let (_user_tx, user_rx) = mpsc::channel(4);
        let (agent_tx, mut agent_rx) = mpsc::channel(4);
        let mut ch = TuiChannel::new(user_rx, agent_tx);
        let asker = tokio::spawn(async move { ch.ask_user(choice(OtherAnswer::Forbidden)).await });
        let Some(AgentEvent::ElicitationRequest { response_tx, .. }) = agent_rx.recv().await else {
            panic!("expected an elicitation request");
        };
        let _ = response_tx.send(ElicitationResponse::Accepted(
            serde_json::json!({ "answer": "2. green" }),
        ));
        let outcome = asker.await.unwrap().unwrap();
        assert_eq!(
            outcome,
            AskUserOutcome::Answered(zeph_core::channel::AskUserAnswer::Selected {
                indices: vec![1]
            })
        );
    }

    #[tokio::test]
    async fn a_numeric_label_is_read_by_position_not_by_text() {
        let options =
            ChoiceOptions::new(vec!["2 GB".into(), "4 GB".into(), "8 GB".into()]).unwrap();
        let request =
            AskUserRequest::single_choice("Size?", options, OtherAnswer::Forbidden).unwrap();
        let (_user_tx, user_rx) = mpsc::channel(4);
        let (agent_tx, mut agent_rx) = mpsc::channel(4);
        let mut ch = TuiChannel::new(user_rx, agent_tx);
        let asker = tokio::spawn(async move { ch.ask_user(request).await });
        let Some(AgentEvent::ElicitationRequest { response_tx, .. }) = agent_rx.recv().await else {
            panic!("expected an elicitation request");
        };
        // Option 1 is "2 GB": its leading digit equals the position of a different option.
        let _ = response_tx.send(ElicitationResponse::Accepted(
            serde_json::json!({ "answer": "1. 2 GB" }),
        ));
        assert_eq!(
            asker.await.unwrap().unwrap(),
            AskUserOutcome::Answered(zeph_core::channel::AskUserAnswer::Selected {
                indices: vec![0]
            })
        );
    }

    #[tokio::test]
    async fn esc_cancels_the_question() {
        let (_user_tx, user_rx) = mpsc::channel(4);
        let (agent_tx, mut agent_rx) = mpsc::channel(4);
        let mut ch = TuiChannel::new(user_rx, agent_tx);
        let asker = tokio::spawn(async move { ch.ask_user(choice(OtherAnswer::Forbidden)).await });
        let Some(AgentEvent::ElicitationRequest { response_tx, .. }) = agent_rx.recv().await else {
            panic!("expected an elicitation request");
        };
        let _ = response_tx.send(ElicitationResponse::Cancelled);
        assert_eq!(asker.await.unwrap().unwrap(), AskUserOutcome::Cancelled);
    }

    fn multi_choice(other: OtherAnswer) -> AskUserRequest {
        let options =
            ChoiceOptions::new(vec!["red".into(), "green".into(), "blue".into()]).unwrap();
        AskUserRequest::multi_choice("Pick some", options, other).unwrap()
    }

    #[test]
    fn closed_multi_choice_is_a_checkbox_list_without_numbered_message_options() {
        let form = ask_user_form(&multi_choice(OtherAnswer::Forbidden), None);
        assert!(matches!(
            &form.fields[0].field_type,
            ElicitationFieldType::MultiSelect(v) if v == &["1. red", "2. green", "3. blue"]
        ));
        assert!(form.message.starts_with(ASK_USER_HEADER));
        assert!(form.message.contains("Pick some"));
        assert!(!form.message.contains("1. red"));
    }

    #[test]
    fn multi_choice_with_other_allowed_stays_a_text_field() {
        let form = ask_user_form(&multi_choice(OtherAnswer::Allowed), None);
        assert!(matches!(
            form.fields[0].field_type,
            ElicitationFieldType::String
        ));
        assert!(form.message.contains("1. red"));
    }

    async fn answer_multi(replies: Vec<serde_json::Value>) -> (AskUserOutcome, usize) {
        let (_user_tx, user_rx) = mpsc::channel(4);
        let (agent_tx, mut agent_rx) = mpsc::channel(4);
        let mut ch = TuiChannel::new(user_rx, agent_tx);
        let asker =
            tokio::spawn(async move { ch.ask_user(multi_choice(OtherAnswer::Forbidden)).await });
        let mut dialogs = 0;
        for reply in replies {
            let Some(AgentEvent::ElicitationRequest { response_tx, .. }) = agent_rx.recv().await
            else {
                panic!("expected an elicitation request");
            };
            dialogs += 1;
            let _ = response_tx.send(ElicitationResponse::Accepted(reply));
        }
        (asker.await.unwrap().unwrap(), dialogs)
    }

    #[tokio::test]
    async fn ask_user_returns_the_marked_options() {
        let (outcome, _) =
            answer_multi(vec![serde_json::json!({ "answer": ["1. red", "3. blue"] })]).await;
        assert_eq!(
            outcome,
            AskUserOutcome::Answered(zeph_core::channel::AskUserAnswer::Selected {
                indices: vec![0, 2]
            })
        );
    }

    #[tokio::test]
    async fn an_empty_selection_asks_again() {
        let (outcome, dialogs) = answer_multi(vec![
            serde_json::json!({ "answer": [] }),
            serde_json::json!({ "answer": ["2. green"] }),
        ])
        .await;
        assert_eq!(dialogs, 2);
        assert_eq!(
            outcome,
            AskUserOutcome::Answered(zeph_core::channel::AskUserAnswer::Selected {
                indices: vec![1]
            })
        );
    }

    #[tokio::test]
    async fn an_empty_checklist_submission_re_asks_with_the_retry_hint_and_no_outcome() {
        let (_user_tx, user_rx) = mpsc::channel(4);
        let (agent_tx, mut agent_rx) = mpsc::channel(4);
        let mut ch = TuiChannel::new(user_rx, agent_tx);
        let asker =
            tokio::spawn(async move { ch.ask_user(multi_choice(OtherAnswer::Forbidden)).await });

        let Some(AgentEvent::ElicitationRequest {
            request: first,
            response_tx,
        }) = agent_rx.recv().await
        else {
            panic!("expected an elicitation request");
        };
        assert!(!first.message.contains(ASK_USER_RETRY_HINT));
        let _ = response_tx.send(ElicitationResponse::Accepted(
            serde_json::json!({ "answer": [] }),
        ));

        let Some(AgentEvent::ElicitationRequest {
            request: second,
            response_tx,
        }) = agent_rx.recv().await
        else {
            panic!("expected the question to be asked again");
        };
        assert!(second.message.starts_with(ASK_USER_RETRY_HINT));
        assert!(
            !asker.is_finished(),
            "an empty submission must not resolve the question"
        );

        let _ = response_tx.send(ElicitationResponse::Accepted(
            serde_json::json!({ "answer": ["2. green", "3. blue"] }),
        ));
        assert_eq!(
            asker.await.unwrap().unwrap(),
            AskUserOutcome::Answered(zeph_core::channel::AskUserAnswer::Selected {
                indices: vec![1, 2]
            })
        );
    }
}
