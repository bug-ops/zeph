// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{self, Event as CrosstermEvent, KeyEvent, MouseEvent, MouseEventKind};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use zeph_core::metrics::MetricsSnapshot;

/// Source of raw terminal events consumed by [`EventReader`].
///
/// Implement this trait to provide a custom event source (e.g. a mock for
/// testing or a replay driver).
///
/// # Examples
///
/// ```rust
/// use zeph_tui::event::{AppEvent, EventSource};
/// use crossterm::event::KeyEvent;
///
/// struct OneTickSource;
///
/// impl EventSource for OneTickSource {
///     fn next_event(&mut self) -> Option<AppEvent> {
///         None // signal EOF
///     }
/// }
/// ```
pub trait EventSource: Send + 'static {
    /// Return the next event, or `None` to signal that the source is exhausted
    /// and the event loop should terminate.
    fn next_event(&mut self) -> Option<AppEvent>;
}

/// [`EventSource`] backed by crossterm's blocking event poll.
///
/// Polls for terminal events up to `tick_rate` before returning a
/// [`AppEvent::Tick`] if no event arrived. This drives the TUI's animation
/// and idle redraw cadence.
///
/// # Examples
///
/// ```rust
/// use std::time::Duration;
/// use zeph_tui::CrosstermEventSource;
///
/// let source = CrosstermEventSource::new(Duration::from_millis(250));
/// ```
pub struct CrosstermEventSource {
    tick_rate: Duration,
}

impl CrosstermEventSource {
    /// Create a new source with the given poll interval.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::time::Duration;
    /// use zeph_tui::CrosstermEventSource;
    ///
    /// let src = CrosstermEventSource::new(Duration::from_millis(100));
    /// ```
    #[must_use]
    pub fn new(tick_rate: Duration) -> Self {
        Self { tick_rate }
    }
}

impl EventSource for CrosstermEventSource {
    fn next_event(&mut self) -> Option<AppEvent> {
        if event::poll(self.tick_rate).unwrap_or(false) {
            match event::read() {
                Ok(CrosstermEvent::Key(key)) => Some(AppEvent::Key(key)),
                Ok(CrosstermEvent::Resize(w, h)) => Some(AppEvent::Resize(w, h)),
                Ok(CrosstermEvent::Paste(text)) => Some(AppEvent::Paste(text)),
                Ok(CrosstermEvent::Mouse(m)) => {
                    // C6: filter high-frequency motion events to Tick to avoid
                    // setting dirty=Full on every cursor move, which would
                    // stall the render loop with unnecessary full redraws.
                    match m.kind {
                        MouseEventKind::Moved | MouseEventKind::Drag(_) => Some(AppEvent::Tick),
                        _ => Some(AppEvent::Mouse(m)),
                    }
                }
                _ => Some(AppEvent::Tick),
            }
        } else {
            Some(AppEvent::Tick)
        }
    }
}

/// Top-level event consumed by the [`crate::App`] event handler.
///
/// Events arrive from two sources:
/// - Terminal input via [`EventReader`] / [`CrosstermEventSource`].
/// - Agent output forwarded through [`AgentEvent`] by [`crate::TuiChannel`].
///
/// # Examples
///
/// ```rust
/// use zeph_tui::event::AppEvent;
///
/// let ev = AppEvent::Tick;
/// assert!(matches!(ev, AppEvent::Tick));
/// ```
#[non_exhaustive]
#[derive(Debug)]
pub enum AppEvent {
    /// A keyboard event from crossterm.
    Key(KeyEvent),
    /// Periodic tick used to drive animations and idle redraws.
    Tick,
    /// The terminal was resized to the given `(columns, rows)`.
    Resize(u16, u16),
    /// An event forwarded from the agent event channel.
    Agent(AgentEvent),
    /// Text pasted via bracketed paste mode.
    ///
    /// The string may contain `\n` characters (multiline paste). The app
    /// inserts it verbatim into the input buffer; Enter is still required
    /// to submit (matching vim/neovim behaviour).
    Paste(String),
    /// A mouse event from crossterm (only produced when mouse capture is enabled via
    /// `/mouse on`). High-frequency `Moved` and `Drag` events are folded into
    /// [`AppEvent::Tick`] by [`CrosstermEventSource`] before reaching this variant (C6).
    Mouse(MouseEvent),
}

/// Events produced by the agent and forwarded to the TUI via [`crate::TuiChannel`].
///
/// Each variant corresponds to a distinct phase or signal in the agent lifecycle
/// (streaming output, tool execution, user confirmation, etc.).
///
/// # Examples
///
/// ```rust
/// use zeph_tui::event::AgentEvent;
///
/// let ev = AgentEvent::Chunk("partial response".to_string());
/// assert!(matches!(ev, AgentEvent::Chunk(_)));
/// ```
#[non_exhaustive]
#[derive(Debug)]
pub enum AgentEvent {
    /// A streaming text chunk from the LLM — appended to the current message.
    Chunk(String),
    /// Display-only thinking summary of one LLM response, rendered as a dimmed message.
    ///
    /// The text is already filtered and redacted by the agent loop.
    ThinkingChunk(String),
    /// A complete (non-streaming) assistant message.
    FullMessage(String),
    /// Signals that streaming is complete; the chat widget stops the cursor.
    Flush,
    /// The agent is waiting for an LLM response (drives the throbber).
    Typing,
    /// A short status string to display in the activity bar (e.g. `"Searching memory…"`).
    Status(String),
    /// Clears the activity-bar status (the typed counterpart of an empty [`AgentEvent::Status`]).
    ClearStatus,
    /// A tool call has started; the TUI should display a spinner with the tool name.
    ToolStart {
        /// Canonical tool name (e.g. `"bash"`, `"read_file"`).
        tool_name: zeph_common::ToolName,
        /// The primary command or argument string shown in the status bar.
        command: String,
        /// Execution id for correlating subsequent events.
        tool_call_id: zeph_common::ToolExecutionId,
        /// True when this tool call originates from an MCP server rather than a native tool.
        is_mcp: bool,
    },
    /// An incremental output chunk from a long-running tool (e.g. streaming shell output).
    ToolOutputChunk {
        /// Tool that produced the chunk.
        tool_name: zeph_common::ToolName,
        /// Command argument associated with the tool call.
        command: String,
        /// The chunk text to append.
        chunk: String,
        /// Execution id for id-based message lookup; `None` when the executor has no id.
        tool_call_id: Option<zeph_common::ToolExecutionId>,
    },
    /// Final tool output, replacing any in-progress chunks for this call.
    ToolOutput {
        /// Tool that produced the output.
        tool_name: zeph_common::ToolName,
        /// Command argument associated with the tool call.
        command: String,
        /// Full rendered output body.
        output: String,
        /// `true` if the tool succeeded, `false` on error.
        success: bool,
        /// Optional diff to display inline in the chat.
        diff: Option<zeph_core::DiffData>,
        /// Human-readable filter summary, if output was filtered.
        filter_stats: Option<String>,
        /// Indices of lines retained by the filter.
        kept_lines: Option<Vec<usize>>,
        /// Execution id for id-based message lookup.
        tool_call_id: zeph_common::ToolExecutionId,
    },
    /// The agent requests a boolean confirmation from the user.
    ConfirmRequest {
        /// Prompt text shown in the confirmation dialog.
        prompt: String,
        /// One-shot channel to send the user's `true`/`false` response.
        response_tx: oneshot::Sender<bool>,
    },
    /// The agent requests structured input via an elicitation dialog.
    ElicitationRequest {
        /// The elicitation schema and prompt.
        request: zeph_core::channel::ElicitationRequest,
        /// One-shot channel to send the user's response.
        response_tx: oneshot::Sender<zeph_core::channel::ElicitationResponse>,
    },
    /// Updated count of messages queued for the agent (shown in the input bar).
    QueueCount(usize),
    /// Result from a slash-command dispatched to the agent.
    CommandResult {
        /// The slash-command identifier that produced this result.
        command_id: String,
        /// Formatted command output to display.
        output: String,
    },
    /// Wire a cancel signal into the TUI App after early startup (Phase 2).
    SetCancelSignal(Arc<Notify>),
    /// Wire a metrics receiver into the TUI App after early startup (Phase 2).
    SetMetricsRx(watch::Receiver<MetricsSnapshot>),
    /// Wire a [`zeph_common::task_supervisor::TaskSupervisor`] into the TUI App after
    /// early startup (Phase 2), so the task registry panel reflects live task state
    /// instead of reporting "supervisor not available".
    SetTaskSupervisor(zeph_common::task_supervisor::TaskSupervisor),
    /// A foreground subagent has been spawned; the TUI should switch view to its transcript.
    ForegroundSubagentStarted {
        /// Stable sub-agent identifier (`task_id` from `SubAgentManager`).
        id: String,
        /// Human-readable agent definition name.
        name: String,
    },
    /// A foreground subagent has reached a terminal state; the TUI should return to Main view.
    ForegroundSubagentCompleted {
        /// Stable sub-agent identifier.
        id: String,
        /// Human-readable agent definition name.
        name: String,
        /// `true` if Completed state, `false` if Failed/Canceled.
        success: bool,
    },
    /// A background subagent (`/agent bg`) has reached a terminal state.
    ///
    /// Fires for every background subagent, not just one the parent turn is blocking on.
    /// The TUI only acts on it when `id` matches the subagent currently being viewed via the
    /// sidebar's manual transcript view — resetting to Main and rendering a terminal marker,
    /// since the sidebar list and the transcript reload trigger both key off
    /// `MetricsSnapshot::sub_agents`, which no longer contains a completed agent by the time
    /// this event is observed (#6570). Subagents not being viewed need no action here: their
    /// completion notice is already pushed to Main chat via [`AgentEvent::FullMessage`] from
    /// `Channel::send` in `notify_completed_subagents`.
    BackgroundSubagentCompleted {
        /// Stable sub-agent identifier.
        id: String,
        /// Human-readable agent definition name.
        name: String,
        /// `true` if Completed state, `false` if Failed/Canceled.
        success: bool,
    },
    /// Current context token count estimate, updated after each context assembly.
    ///
    /// The value is an approximation based on character-level heuristics and may
    /// diverge slightly from the actual token count sent to the LLM. Stale between
    /// turns (the previous turn's estimate remains displayed until the next assembly).
    ContextEstimate(usize),
    /// Updated fleet snapshot from the background DB poll task (#3884).
    FleetSnapshot(crate::widgets::fleet::FleetSnapshot),
    /// Updated durable execution snapshot from the background poll task (spec-064, #4949).
    DurableSnapshot(crate::widgets::durable::DurableSnapshot),
    /// A non-empty prior conversation was resumed at startup (spec-068 §13.5).
    ///
    /// Renders as a **persistent** banner in the header/status area — unlike
    /// [`AgentEvent::Status`], it must remain visible once the first prompt scrolls the
    /// transient status line out of view. Never sent for a fresh (system-prompt-only)
    /// conversation (§13.4, AC-16).
    ResumeBanner(String),
    /// Bounded `/history` transcript slice to backfill into the display buffer (spec-068
    /// §13.6-§13.7).
    ///
    /// Pushed as distinct chat messages via `App::backfill_history_display_only`, split from
    /// `input_history`/up-arrow recall (INV-SP-6, AC-20) — never routed through
    /// `App::load_history`, which also feeds `input_history`.
    HistoryBackfill(Vec<zeph_commands::TranscriptEntry>),
    /// Full skill catalog (name + description), emitted once at agent startup and
    /// re-emitted on skill hot-reload (spec 084 §6, issue #6648). Stored into
    /// `App::skill_catalog` and used to refresh an open mention picker's Skills tab.
    SkillCatalog(Arc<[zeph_core::channel::SkillCatalogItem]>),
    /// A status update for one producer lane of the activity bar.
    ///
    /// A [`LaneUpdate::Clear`] hides only the status its own lane set; other lanes (including
    /// the agent-turn lane driven by [`AgentEvent::Status`] / [`AgentEvent::ClearStatus`]) are
    /// unaffected.
    LaneStatus {
        /// Producer lane the update belongs to.
        lane: ProducerLane,
        /// Set or clear.
        update: LaneUpdate,
    },
    /// A one-shot message that must not collapse (an OAuth URL): rendered as a System chat line.
    Notice(String),
    /// The agent has exited: leave the render loop so the terminal is restored.
    ///
    /// Sent explicitly because other sender clones keep the event channel open.
    Shutdown,
}

/// Status lanes an external (non-TUI) producer may write through [`AgentEvent::LaneStatus`].
///
/// The agent-turn lane is written by [`AgentEvent::Status`] and the TUI-local lanes (file
/// index, transcript load, theme load) only by the TUI itself, so they are not addressable here.
///
/// # Examples
///
/// ```rust
/// use zeph_tui::event::{AgentEvent, LaneUpdate, ProducerLane};
///
/// let ev = AgentEvent::LaneStatus {
///     lane: ProducerLane::CodeIndex,
///     update: LaneUpdate::Set("Indexing code…".into()),
/// };
/// assert!(matches!(ev, AgentEvent::LaneStatus { .. }));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProducerLane {
    /// Background subsystems reporting through the typed status channel.
    Background,
    /// Startup sequence in the binary.
    Bootstrap,
    /// Model warm-up and embedding backfill.
    Warmup,
    /// Code-index progress.
    CodeIndex,
    /// Deep-link handling.
    DeepLink,
    /// Periodic fleet and durable-run polls.
    Refresh,
}

/// Set or clear command for one [`ProducerLane`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneUpdate {
    /// Show this text on the lane.
    Set(String),
    /// Clear the lane.
    Clear,
}

/// Blocking event pump that forwards terminal events to the async [`AppEvent`] channel.
///
/// `EventReader` must run on a **dedicated `std::thread`** — it calls
/// `blocking_send` and crossterm's blocking poll, which would stall a tokio
/// worker thread.
///
/// # Examples
///
/// ```rust,no_run
/// use std::time::Duration;
/// use tokio::sync::mpsc;
/// use zeph_tui::EventReader;
///
/// let (tx, rx) = mpsc::channel(64);
/// let reader = EventReader::new(tx, Duration::from_millis(250));
/// std::thread::spawn(|| reader.run());
/// ```
pub struct EventReader {
    tx: mpsc::Sender<AppEvent>,
    tick_rate: Duration,
}

impl EventReader {
    /// Create a new reader that sends events to `tx` at up to `tick_rate` cadence.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::time::Duration;
    /// use tokio::sync::mpsc;
    /// use zeph_tui::EventReader;
    ///
    /// let (tx, _rx) = mpsc::channel(64);
    /// let reader = EventReader::new(tx, Duration::from_millis(250));
    /// ```
    #[must_use]
    pub fn new(tx: mpsc::Sender<AppEvent>, tick_rate: Duration) -> Self {
        Self { tx, tick_rate }
    }

    /// Start the blocking event loop using the default [`CrosstermEventSource`].
    ///
    /// **Must be called from a dedicated `std::thread`**, not a tokio worker.
    /// Returns when the [`AppEvent`] channel receiver is dropped.
    pub fn run(self) {
        let tick_rate = self.tick_rate;
        self.run_with_source(CrosstermEventSource::new(tick_rate));
    }

    /// Start the blocking event loop with a custom [`EventSource`].
    ///
    /// This variant exists primarily for testing with mock sources.
    /// Returns when the source returns `None` or the channel is closed.
    pub fn run_with_source(self, mut source: impl EventSource) {
        while let Some(evt) = source.next_event() {
            if self.tx.blocking_send(evt).is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    #[test]
    fn agent_event_debug() {
        let e = AgentEvent::Chunk("hello".into());
        let s = format!("{e:?}");
        assert!(s.contains("Chunk"));
    }

    #[test]
    fn app_event_variants() {
        let tick = AppEvent::Tick;
        assert_matches!(tick, AppEvent::Tick);

        let resize = AppEvent::Resize(80, 24);
        assert_matches!(resize, AppEvent::Resize(80, 24));
    }

    #[test]
    fn event_reader_construction() {
        let (tx, _rx) = mpsc::channel(16);
        let reader = EventReader::new(tx, Duration::from_millis(100));
        assert_eq!(reader.tick_rate, Duration::from_millis(100));
    }

    #[test]
    fn confirm_request_debug() {
        let (tx, _rx) = oneshot::channel();
        let e = AgentEvent::ConfirmRequest {
            prompt: "delete?".into(),
            response_tx: tx,
        };
        let s = format!("{e:?}");
        assert!(s.contains("ConfirmRequest"));
        assert!(s.contains("delete?"));
    }

    #[test]
    fn app_event_paste_variant() {
        assert_matches!(AppEvent::Paste("x".into()), AppEvent::Paste(_));
    }
}
