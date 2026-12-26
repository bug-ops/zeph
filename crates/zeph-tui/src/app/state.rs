// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! App construction, builder configuration, and accessors over the active session
//! state (input, messages, scroll, panels, metrics, and display toggles).

use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{Notify, mpsc, watch};
use zeph_common::task_supervisor::TaskSupervisor;

use crate::command::TuiCommand;
use crate::event::AgentEvent;
use crate::file_picker::FileIndex;
use crate::hyperlink::HyperlinkSpan;
use crate::layout::{PanelDemand, PanelSizing};
use crate::metrics::MetricsSnapshot;
use crate::session::SessionRegistry;
use crate::status_board::{BoardActivity, StatusLane};
use crate::types::PasteState;
use crate::widgets::subagents::SubAgentSlotMode;
use crate::widgets::tool_view::ToolDensity;
use crate::widgets::{compaction_badge, memory, plan_view, resources, security, skills, subagents};

use super::{
    AgentViewTarget, App, ChatMessage, EQ_PANEL_H, InputMode, MAX_VISIBLE_INPUT_LINES, MessageRole,
    Panel, RenderCache, SubAgentSidebarState, TranscriptCache, is_tool_use_only, parse_tool_output,
};

/// No-progress duration after which the wave transitions to `Stalled`.
/// TODO: wire to `config.tui.stall_threshold_secs` (deferred per #5096 v1 scope)
const STALL_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(10);

/// Ticks within which a second idle `Ctrl+C` press confirms quit.
///
/// `~500ms` at the 100ms/tick `wave_tick` cadence. Shared between the reducer
/// (arms/consumes the window) and the status widget (renders the hint).
pub(crate) const CTRL_C_DOUBLE_PRESS_TICKS: u64 = 5;

impl App {
    /// Create a new `App` with the given I/O channels.
    ///
    /// The app starts in insert mode with the splash screen visible and no
    /// messages in the buffer.
    ///
    /// # Arguments
    ///
    /// * `user_input_tx` — sender used to forward the user's typed text to the
    ///   agent loop via [`TuiChannel`](crate::TuiChannel).
    /// * `agent_event_rx` — receiver for [`AgentEvent`] produced by the agent.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (user_tx, _user_rx) = mpsc::channel(64);
    /// let (_agent_tx, agent_rx) = mpsc::channel(64);
    /// let app = App::new(user_tx, agent_rx);
    /// assert!(app.show_splash());
    /// ```
    #[must_use]
    pub fn new(
        user_input_tx: mpsc::Sender<String>,
        agent_event_rx: mpsc::Receiver<AgentEvent>,
    ) -> Self {
        Self {
            sessions: SessionRegistry::bootstrap(),
            show_side_panels: true,
            show_help: false,
            metrics: MetricsSnapshot::default(),
            metrics_rx: None,
            active_panel: Panel::Chat,
            tool_expanded: false,
            tool_density: ToolDensity::default(),
            show_source_labels: false,
            show_balance: true,
            throbber_state: throbber_widgets_tui::ThrobberState::default(),
            confirm_state: None,
            elicitation_state: None,
            command_palette: None,
            command_tx: None,
            mention_picker: None,
            skill_catalog: None,
            file_index: None,
            slash_autocomplete: None,
            reverse_search: None,
            transcript_search: None,
            settings: crate::widgets::settings::SettingsViewState::default(),
            should_quit: false,
            user_input_tx,
            agent_event_rx,
            queued_count: 0,
            pending_count: 0,
            context_token_estimate: 0,
            editing_queued: false,
            hyperlinks: Vec::new(),
            cancel_signal: None,
            pending_file_index: None,
            pending_theme: None,
            pending_theme_name: None,
            subagent_sidebar: SubAgentSidebarState::new(),
            resume_banner: None,
            task_supervisor: None,
            show_task_panel: false,
            cached_task_snapshots: Vec::new(),
            clipboard: crate::clipboard::ClipboardHandle::new(),
            fleet_snapshot: crate::widgets::fleet::FleetSnapshot::default(),
            fleet_list_state: ratatui::widgets::ListState::default(),
            durable_snapshot: crate::widgets::durable::DurableSnapshot::default(),
            durable_list_state: ratatui::widgets::ListState::default(),
            theme: crate::theme::Theme::default(),
            theme_generation: 0,
            theme_name: "zephyr".to_owned(),
            effective_color_mode: crate::theme::EffectiveColorMode::Truecolor,
            unicode_capable: crate::theme::detect_unicode_capable(),
            collapsed_panels: [false; 4],
            motion: zeph_config::Motion::Full,
            wave_tick: 0,
            pending_quit_tick: None,
            last_progress_at: Instant::now(),
            show_equalizer: true,
            panel_sizing: zeph_config::PanelSizingMode::default(),
            delights: zeph_config::DelightsConfig::default(),
            stream_rate: crate::delights::StreamRate::new(),
            toasts: crate::delights::ToastQueue::new(),
            splash_shimmer: crate::delights::SplashShimmer::new(),
            mouse_enabled: false,
            last_layout: None,
            pending_mouse_capture: None,
            remote_daemon_url: None,
        }
    }

    /// Override the visual theme with a palette-derived [`crate::theme::Theme`].
    ///
    /// Called once at startup after [`crate::theme::Theme::from_palette_with_mode`] has been
    /// built from the user's config and detected terminal colour capability.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::{App, theme::{Theme, SemanticPalette}};
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// let app = App::new(user_tx, agent_rx)
    ///     .with_theme(Theme::from_palette(&SemanticPalette::zephyr()));
    /// ```
    #[must_use]
    pub fn with_theme(mut self, theme: crate::theme::Theme) -> Self {
        self.theme = theme;
        self
    }

    /// Set the active theme name for cycle tracking and status echoes.
    ///
    /// Must be called at every construction site that supplies a non-default theme so that
    /// `cycle_theme` starts cycling from the correct position.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// let app = App::new(user_tx, agent_rx).with_theme_name("gruvbox-dark");
    /// ```
    #[must_use]
    pub fn with_theme_name(mut self, name: impl Into<String>) -> Self {
        self.theme_name = name.into();
        self
    }

    /// Set the resolved colour mode used to re-derive themes on runtime swap.
    ///
    /// Store the `EffectiveColorMode` resolved once at startup so that `apply_theme`
    /// produces consistent downgrade behaviour without re-running OS detection per swap.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::{App, theme::EffectiveColorMode};
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// let app = App::new(user_tx, agent_rx)
    ///     .with_effective_color_mode(EffectiveColorMode::Truecolor);
    /// ```
    #[must_use]
    pub fn with_effective_color_mode(mut self, mode: crate::theme::EffectiveColorMode) -> Self {
        self.effective_color_mode = mode;
        self
    }

    /// Return the current theme generation counter.
    ///
    /// Passed into `RenderCacheKey::theme_generation` so the render cache is
    /// invalidated after every theme swap.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// let app = App::new(user_tx, agent_rx);
    /// assert_eq!(app.theme_generation(), 0);
    /// ```
    #[must_use]
    pub fn theme_generation(&self) -> u64 {
        self.theme_generation
    }

    /// Apply a named theme preset or user file.
    ///
    /// Returns `Ok(true)` when the theme was applied immediately (built-in preset).
    /// Returns `Ok(false)` when the user file load was dispatched asynchronously; the
    /// result will be installed by `poll_pending_theme` on the next tick.
    ///
    /// Cancels any in-flight user-file load when switching to a preset, so the earlier
    /// async result cannot silently revert the newer choice.
    ///
    /// # Errors
    ///
    /// Returns [`crate::theme::ThemeLoadError`] for empty or path-unsafe names.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// let mut app = App::new(user_tx, agent_rx);
    /// let gen_before = app.theme_generation();
    /// let _ = app.apply_theme("zephyr-light");
    /// assert!(app.theme_generation() > gen_before);
    /// ```
    pub fn apply_theme(&mut self, name: &str) -> Result<bool, crate::theme::ThemeLoadError> {
        use crate::theme::{Theme, ThemeLoadError, presets};
        // Reject empty names — always routes to listing, never implicit preset resolution.
        if name.is_empty() {
            return Err(ThemeLoadError::UnsafeName(String::new()));
        }
        // Validate name before any I/O so callers get immediate feedback on bad input.
        presets::validate_theme_name_pub(name)?;

        // Built-in presets are compile-time constants — no I/O, apply synchronously.
        if let Some(preset) = presets::Preset::from_name(name) {
            // Cancel any in-flight user-file load so it cannot revert this newer choice.
            if self.pending_theme.take().is_some() {
                // Only clear if we actually had a load in flight — otherwise this could
                // wipe an unrelated status_label (e.g. "indexing files..."). Its
                // "loading theme..." label would otherwise never be cleared, since
                // poll_pending_theme (the only other clearer) never runs once
                // pending_theme is gone.
                self.sessions
                    .current_mut()
                    .status
                    .clear(StatusLane::ThemeLoad);
            }
            self.pending_theme_name = None;
            let palette = preset.palette();
            let new_theme = Theme::from_palette_with_mode(&palette, self.effective_color_mode);
            self.theme = new_theme;
            name.clone_into(&mut self.theme_name);
            self.theme_generation += 1;
            self.clear_all_render_caches();
            return Ok(true);
        }

        // User file: offload blocking I/O to a spawn_blocking thread.
        // The result is installed by `poll_pending_theme` on the next tick.
        self.sessions
            .current_mut()
            .status
            .set(StatusLane::ThemeLoad, "loading theme...");
        let name_owned = name.to_owned();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(presets::load_user_theme(&name_owned));
        });
        self.pending_theme = Some(rx);
        self.pending_theme_name = Some(name.to_owned());
        Ok(false)
    }

    /// Install a pending user-theme load result if the background task has completed.
    ///
    /// Must be called once per tick from `tui_loop` (alongside `poll_pending_file_index`).
    pub fn poll_pending_theme(&mut self) {
        use crate::theme::Theme;

        let Some(rx) = self.pending_theme.as_mut() else {
            return;
        };
        match rx.try_recv() {
            Ok(result) => {
                self.pending_theme = None;
                self.sessions
                    .current_mut()
                    .status
                    .clear(StatusLane::ThemeLoad);
                let name = self.pending_theme_name.take().unwrap_or_default();
                match result {
                    Ok(palette) => {
                        let new_theme =
                            Theme::from_palette_with_mode(&palette, self.effective_color_mode);
                        self.theme = new_theme;
                        name.clone_into(&mut self.theme_name);
                        self.theme_generation += 1;
                        self.clear_all_render_caches();
                        self.push_system_message_pub(format!("Theme switched to: {name}"));
                    }
                    Err(e) => {
                        self.push_system_message_pub(format!("Theme error: {e}"));
                    }
                }
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                // Not ready yet — keep waiting.
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                // Sender dropped without sending (spawn_blocking panicked).
                self.pending_theme = None;
                self.pending_theme_name = None;
                self.sessions
                    .current_mut()
                    .status
                    .clear(StatusLane::ThemeLoad);
                tracing::warn!("pending theme load task dropped without result");
            }
        }
    }

    /// Cycle to the next preset in the fixed cycle list `["zephyr", "zephyr-light", "high-contrast"]`.
    ///
    /// Finds the current theme name in the cycle list and advances to the next entry,
    /// wrapping around. If the current name is not in the list, starts from `"zephyr"`.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// let mut app = App::new(user_tx, agent_rx).with_theme_name("zephyr");
    /// app.cycle_theme();
    /// assert_eq!(app.active_theme_name(), "zephyr-light");
    /// ```
    pub fn cycle_theme(&mut self) {
        const CYCLE: &[&str] = &["zephyr", "zephyr-light", "high-contrast"];
        let pos = CYCLE
            .iter()
            .position(|&n| n == self.theme_name.as_str())
            .unwrap_or(0);
        let Some(&next) = CYCLE.iter().cycle().nth(pos + 1) else {
            return;
        };
        if let Err(e) = self.apply_theme(next) {
            tracing::warn!("cycle_theme: failed to apply '{}': {e}", next);
        }
    }

    /// Return the name of the currently-active theme.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// let app = App::new(user_tx, agent_rx).with_theme_name("gruvbox-dark");
    /// assert_eq!(app.active_theme_name(), "gruvbox-dark");
    /// ```
    #[must_use]
    pub fn active_theme_name(&self) -> &str {
        &self.theme_name
    }

    /// Return the resolved terminal colour mode stored at startup.
    ///
    /// Used by widgets to choose between Unicode and ASCII fallback rendering.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::{App, theme::EffectiveColorMode};
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// let app = App::new(user_tx, agent_rx);
    /// assert_eq!(app.effective_color_mode(), EffectiveColorMode::Truecolor);
    /// ```
    #[must_use]
    pub fn effective_color_mode(&self) -> crate::theme::EffectiveColorMode {
        self.effective_color_mode
    }

    /// Return `true` when the terminal cannot render Unicode glyphs and ASCII-only output
    /// should be used in place of box-drawing characters and spinners.
    ///
    /// Unicode capability is detected independently from colour support. A terminal with
    /// `NO_COLOR` set (which produces `EffectiveColorMode::Never`) may still render `▹▸`
    /// perfectly. Only `TERM=dumb` or a non-UTF-8 locale forces ASCII mode.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// // Default app created in a normal environment reports Unicode capable.
    /// let app = App::new(user_tx, agent_rx);
    /// // is_ascii_only() depends on TERM/LANG env vars, not color mode.
    /// let _ = app.is_ascii_only();
    /// ```
    #[must_use]
    pub fn is_ascii_only(&self) -> bool {
        !self.unicode_capable
    }

    /// Invalidate render caches in every session slot.
    ///
    /// Called on theme swap because cached `Line`s bake in theme `Style` values — stale
    /// styles from the old theme would otherwise persist until a content change triggers a
    /// miss. Must clear ALL sessions, not only the currently-active one.
    fn clear_all_render_caches(&mut self) {
        for slot in self.sessions.iter_mut() {
            slot.render_cache.clear();
        }
    }

    /// Return `true` while the splash screen should be displayed.
    ///
    /// The splash screen is hidden as soon as the first chat message arrives.
    #[must_use]
    pub fn show_splash(&self) -> bool {
        self.sessions.current().splash_visible()
    }

    /// Return `true` when the side panels column is visible.
    ///
    /// Controlled by the `s` keybinding and automatically disabled on narrow
    /// terminals (< 80 columns).
    #[must_use]
    pub fn show_side_panels(&self) -> bool {
        self.show_side_panels
    }

    /// Returns `true` when the user has toggled back to subagents view (plan view overridden).
    #[must_use]
    pub fn plan_view_active(&self) -> bool {
        self.sessions.current().plan_view_active
    }

    // ---- Accessors for fields relocated into SessionSlot (preserves pub API surface) ----

    /// Returns the active session's render cache.
    #[must_use]
    pub fn render_cache(&self) -> &RenderCache {
        &self.sessions.current().render_cache
    }

    /// Returns a mutable reference to the active session's render cache.
    pub fn render_cache_mut(&mut self) -> &mut RenderCache {
        &mut self.sessions.current_mut().render_cache
    }

    /// Returns the current chat area view target (main conversation or sub-agent transcript).
    #[must_use]
    pub fn view_target(&self) -> &AgentViewTarget {
        &self.sessions.current().view_target
    }

    /// Returns the cached transcript for the currently-focused sub-agent, if any.
    #[must_use]
    pub fn transcript_cache(&self) -> Option<&TranscriptCache> {
        self.sessions.current().transcript_cache.as_ref()
    }

    /// Populate the message buffer from a persisted session history.
    ///
    /// Each element is a `(role, content)` pair where `role` is one of
    /// `"user"`, `"assistant"`, or `"tool"`. Tool outputs are detected by a
    /// sentinel suffix and rendered as [`MessageRole::Tool`] messages.
    /// The splash screen is hidden after loading if any messages are present.
    pub fn load_history(&mut self, messages: &[(&str, &str)]) {
        const TOOL_SUFFIX: &str = "\n```";

        for &(role_str, content) in messages {
            if role_str == "user"
                && let Some((tool_name, body)) = parse_tool_output(content, TOOL_SUFFIX)
            {
                self.sessions
                    .current_mut()
                    .messages
                    .push(ChatMessage::new(MessageRole::Tool, body).with_tool(tool_name.into()));
                continue;
            }

            let role = match role_str {
                "user" => MessageRole::User,
                "assistant" => {
                    if is_tool_use_only(content) {
                        continue;
                    }
                    MessageRole::Assistant
                }
                _ => continue,
            };
            if role == MessageRole::User {
                self.sessions
                    .current_mut()
                    .input_history
                    .push(content.to_owned());
            }
            self.sessions
                .current_mut()
                .messages
                .push(ChatMessage::new(role, content));
        }
        // Enforce the message buffer cap on initial history load as well.
        self.trim_messages();
        if !self.sessions.current().messages.is_empty() {
            self.sessions.current_mut().show_splash = false;
        }
    }

    /// Backfill the message buffer from a bounded `/history` transcript slice
    /// (spec-068 §13.6-§13.7).
    ///
    /// Unlike [`App::load_history`], this never pushes into `input_history` — display
    /// backfill and readline/up-arrow recall are deliberately separate code paths (INV-SP-6,
    /// AC-20). Entries arrive already role-classified by
    /// `zeph_commands::transcript::TranscriptFormatter`'s upstream producer
    /// (`MessageAccess::transcript_page`), so no sentinel/tool-output re-parsing is needed
    /// here (contrast with `load_history`, which still receives raw `(role_str, content)`
    /// pairs from the legacy `SQLite` projection).
    pub fn backfill_history_display_only(&mut self, entries: &[zeph_commands::TranscriptEntry]) {
        use zeph_commands::transcript::TranscriptRole;

        for entry in entries {
            let role = match entry.role {
                TranscriptRole::User => MessageRole::User,
                TranscriptRole::Tool => MessageRole::Tool,
                // `TranscriptRole` is `#[non_exhaustive]`; fall back to Assistant for
                // `Assistant` itself and any future variant, rather than failing to compile
                // against a semver-compatible zeph-commands upgrade.
                TranscriptRole::Assistant | _ => MessageRole::Assistant,
            };
            let mut msg = ChatMessage::new(role, entry.content.clone());
            if let Some(tool_name) = &entry.tool_name {
                msg = msg.with_tool(tool_name.clone().into());
            }
            self.sessions.current_mut().messages.push(msg);
        }
        self.trim_messages();
        if !self.sessions.current().messages.is_empty() {
            self.sessions.current_mut().show_splash = false;
        }
    }

    /// Attach a cancel signal that Ctrl-C in the TUI will trigger.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::sync::Arc;
    /// use tokio::sync::{Notify, mpsc};
    /// use zeph_tui::App;
    ///
    /// let (tx, _rx) = mpsc::channel(1);
    /// let (_atx, arx) = mpsc::channel(1);
    /// let notify = Arc::new(Notify::new());
    /// let _app = App::new(tx, arx).with_cancel_signal(notify);
    /// ```
    #[must_use]
    pub fn with_cancel_signal(mut self, signal: Arc<Notify>) -> Self {
        self.cancel_signal = Some(signal);
        self
    }

    /// Attach a metrics watch channel for live dashboard updates.
    ///
    /// The current snapshot is read immediately; subsequent updates are polled
    /// by [`poll_metrics`](Self::poll_metrics) each frame.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::{mpsc, watch};
    /// use zeph_tui::{App, MetricsSnapshot};
    ///
    /// let (tx, _rx) = mpsc::channel(1);
    /// let (_atx, arx) = mpsc::channel(1);
    /// let (_metrics_tx, metrics_rx) = watch::channel(MetricsSnapshot::default());
    /// let _app = App::new(tx, arx).with_metrics_rx(metrics_rx);
    /// ```
    #[must_use]
    pub fn with_metrics_rx(mut self, rx: watch::Receiver<MetricsSnapshot>) -> Self {
        self.metrics = rx.borrow().clone();
        self.metrics_rx = Some(rx);
        self
    }

    /// Attach the command dispatch sender used for slash-command routing.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::{App, TuiCommand};
    ///
    /// let (tx, _rx) = mpsc::channel(1);
    /// let (_atx, arx) = mpsc::channel(1);
    /// let (cmd_tx, _cmd_rx) = mpsc::channel(8);
    /// let _app = App::new(tx, arx).with_command_tx(cmd_tx);
    /// ```
    #[must_use]
    pub fn with_command_tx(mut self, tx: mpsc::Sender<TuiCommand>) -> Self {
        self.command_tx = Some(tx);
        self
    }

    /// Set the initial tool-output density from a loaded `TuiConfig`.
    ///
    /// Applied once at startup; runtime changes via the `c` key override this
    /// but are not persisted back to config.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    /// use zeph_config::ToolDensity;
    ///
    /// let (tx, _rx) = mpsc::channel(1);
    /// let (_atx, arx) = mpsc::channel(1);
    /// let _app = App::new(tx, arx).with_tool_density(ToolDensity::Compact);
    /// ```
    #[must_use]
    pub fn with_tool_density(mut self, density: ToolDensity) -> Self {
        self.tool_density = density;
        self
    }

    /// Record the remote daemon URL this session was attached to via `--connect <URL>`.
    ///
    /// Set once at startup in `run_tui_remote`; there is no runtime mechanism to attach
    /// to or detach from a daemon mid-session (#5509). Used by `daemon:status` to report
    /// real connection state instead of a stub message.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// let app = App::new(user_tx, agent_rx).with_remote_daemon_url("http://localhost:8765");
    /// ```
    #[must_use]
    pub fn with_remote_daemon_url(mut self, url: impl Into<String>) -> Self {
        self.remote_daemon_url = Some(url.into());
        self
    }

    /// Return the remote daemon URL this session was attached to at startup, if any.
    ///
    /// `None` means this is a local session (no `--connect <URL>` flag was used).
    pub(crate) fn remote_daemon_url(&self) -> Option<&str> {
        self.remote_daemon_url.as_deref()
    }

    /// Wire a [`TaskSupervisor`] into the `App` for the task registry panel.
    ///
    /// The supervisor's task list is snapshotted once per render tick before
    /// `terminal.draw()`, keeping the draw closure free of mutex contention.
    /// Toggle the panel visibility with `/tasks`.
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// use tokio::sync::mpsc;
    /// use tokio_util::sync::CancellationToken;
    /// use zeph_common::task_supervisor::TaskSupervisor;
    /// use zeph_tui::App;
    ///
    /// let (user_tx, _) = mpsc::channel(64);
    /// let (_, agent_rx) = mpsc::channel(64);
    /// let cancel = CancellationToken::new();
    /// let supervisor = TaskSupervisor::new(cancel);
    /// let _app = App::new(user_tx, agent_rx).with_task_supervisor(supervisor);
    /// ```
    #[must_use]
    pub fn with_task_supervisor(mut self, supervisor: TaskSupervisor) -> Self {
        self.task_supervisor = Some(supervisor);
        self
    }

    /// Wire a [`TaskSupervisor`] into a running App instance.
    ///
    /// Used by the two-phase TUI startup path to connect the supervisor after
    /// early startup (Phase 2), mirroring [`App::set_cancel_signal`] and
    /// [`App::set_metrics_rx`] so the task registry panel works on that path too.
    pub fn set_task_supervisor(&mut self, supervisor: TaskSupervisor) {
        self.task_supervisor = Some(supervisor);
    }

    /// Refresh the cached task snapshot from the supervisor.
    ///
    /// Must be called once per render tick **before** `terminal.draw()` to avoid
    /// acquiring the supervisor's inner mutex inside the draw closure.
    pub(crate) fn refresh_task_snapshots(&mut self) {
        self.cached_task_snapshots = self
            .task_supervisor
            .as_ref()
            .map_or_default(TaskSupervisor::snapshot);
    }

    /// Return a truncated label for active `TaskSupervisor` tasks, or `None` when idle.
    ///
    /// Used by the input widget to show a braille spinner with the name of the first
    /// active (Running/Restarting) task when no other status is being displayed.
    #[must_use]
    pub fn supervisor_activity_label(&self) -> Option<String> {
        self.task_supervisor.as_ref()?;
        let mut active = self
            .cached_task_snapshots
            .iter()
            .filter(|t| {
                matches!(
                    t.status,
                    zeph_common::task_supervisor::TaskStatus::Running
                        | zeph_common::task_supervisor::TaskStatus::Restarting { .. }
                )
            })
            .filter(|t| !t.name.starts_with("mem-"))
            .peekable();
        let first = active.next()?;
        let label = if active.peek().is_none() {
            first.name.to_string()
        } else {
            let extra = active.count() + 1; // +1 because we already consumed first
            format!("{} +{} more", first.name, extra)
        };
        // Char-based truncation to avoid panicking on multi-byte UTF-8 boundaries.
        let truncated: String = label.chars().take(38).collect();
        Some(truncated)
    }

    /// Wire a cancel signal into a running App instance.
    ///
    /// Used by the two-phase TUI startup path to connect the agent's cancel signal
    /// after the agent has been constructed (Phase 2).
    pub fn set_cancel_signal(&mut self, signal: Arc<Notify>) {
        self.cancel_signal = Some(signal);
    }

    /// Wire a metrics receiver into a running App instance.
    ///
    /// Used by the two-phase TUI startup path to connect the metrics channel
    /// after the metrics watch channel has been created (Phase 2).
    pub fn set_metrics_rx(&mut self, rx: watch::Receiver<MetricsSnapshot>) {
        self.metrics = rx.borrow().clone();
        self.metrics_rx = Some(rx);
    }

    /// Check the metrics watch channel for an updated snapshot and apply it.
    ///
    /// Also clamps the sidebar selection and triggers a transcript reload if
    /// the sub-agent's turn count has advanced. Called once per render frame.
    pub fn poll_metrics(&mut self) {
        if let Some(ref mut rx) = self.metrics_rx
            && rx.has_changed().unwrap_or(false)
        {
            let new_metrics = rx.borrow_and_update().clone();
            // IC2: reset plan_view_active (subagents-override) when a new plan appears.
            // Detect new plan by comparing graph_id; new plan should be shown immediately.
            let new_graph_id = new_metrics
                .orchestration_graph
                .as_ref()
                .map(|s| &s.graph_id);
            let old_graph_id = self
                .metrics
                .orchestration_graph
                .as_ref()
                .map(|s| &s.graph_id);
            if new_graph_id != old_graph_id && new_graph_id.is_some() {
                self.sessions.current_mut().plan_view_active = false;
            }
            self.metrics = new_metrics;
        }
        // Clamp sidebar selection in case subagents count changed.
        let count = self.metrics.sub_agents.len();
        self.subagent_sidebar.clamp(count);
        // Trigger transcript reload when turns count increased.
        self.maybe_reload_transcript();
    }

    /// Evict oldest messages when the buffer exceeds `MAX_TUI_MESSAGES` (#2737).
    ///
    /// Shifts the render cache to match the drained messages, preserving cached renders
    /// for the remaining entries and avoiding a full re-render stall (#2775).
    pub(super) fn trim_messages(&mut self) {
        self.sessions.current_mut().trim_messages();
    }

    /// Return a slice of all chat messages currently in the buffer.
    ///
    /// For the currently-displayed messages (which may be a sub-agent
    /// transcript) use [`visible_messages`](Self::visible_messages) instead.
    #[must_use]
    pub fn messages(&self) -> &[ChatMessage] {
        &self.sessions.current().messages
    }

    /// Return the current content of the text input field.
    #[must_use]
    pub fn input(&self) -> &str {
        &self.sessions.current().input
    }

    /// Return the current input mode (normal vs. insert).
    #[must_use]
    pub fn input_mode(&self) -> InputMode {
        self.sessions.current().input_mode
    }

    /// Return the cursor byte position within the input string.
    #[must_use]
    pub fn cursor_position(&self) -> usize {
        self.sessions.current().cursor_position
    }

    /// Returns the composer height requested by the current draft, capped at three visible rows.
    #[must_use]
    pub(crate) fn desired_input_height(&self) -> u16 {
        let content_lines = self.input_line_count().min(MAX_VISIBLE_INPUT_LINES);
        content_lines.saturating_add(2)
    }

    /// Returns the number of logical lines in the current draft or indicator.
    #[must_use]
    pub(crate) fn input_line_count(&self) -> u16 {
        if self.sessions.current().paste_state.is_some()
            || (self.sessions.current().input.is_empty()
                && matches!(self.sessions.current().input_mode, InputMode::Insert))
        {
            1
        } else {
            u16::try_from(self.sessions.current().input.matches('\n').count() + 1)
                .unwrap_or(u16::MAX)
        }
    }

    /// Return the number of lines the chat view is scrolled up from the bottom.
    ///
    /// `0` means the view is at the bottom (latest messages visible).
    #[must_use]
    pub fn scroll_offset(&self) -> usize {
        self.sessions.current().scroll_offset
    }

    /// Scroll to bottom only if already at (or near) the bottom.
    pub(super) fn auto_scroll(&mut self) {
        if self.sessions.current().scroll_offset <= 1 {
            self.sessions.current_mut().scroll_offset = 0;
        }
    }

    /// Return `true` when tool-output blocks are expanded to full height.
    #[must_use]
    pub fn tool_expanded(&self) -> bool {
        self.tool_expanded
    }

    /// Return the active paste indicator state, if any.
    ///
    /// `Some` when a multiline paste is in the input buffer and no edit
    /// keypress has occurred since the paste. `None` otherwise.
    #[must_use]
    pub fn paste_state(&self) -> Option<&PasteState> {
        self.sessions.current().paste_state.as_ref()
    }

    /// Return the current tool-output density level.
    #[must_use]
    pub fn tool_density(&self) -> ToolDensity {
        self.tool_density
    }

    /// Return `true` when source-label badges are shown on assistant messages.
    #[must_use]
    pub fn show_source_labels(&self) -> bool {
        self.show_source_labels
    }

    /// Toggle source-label visibility.
    ///
    /// Clears the render cache so all messages are re-rendered with the new
    /// setting on the next frame.
    pub fn set_show_source_labels(&mut self, v: bool) {
        if self.show_source_labels != v {
            self.show_source_labels = v;
            self.sessions.current_mut().render_cache.clear();
        }
    }

    /// Return `true` when the Cocoon TON balance should be shown in the status bar.
    ///
    /// Controlled by `[cocoon] show_balance` in config (default `true`). When `false`,
    /// the balance is redacted to `*** TON` per spec §15.2.
    #[must_use]
    pub fn show_balance(&self) -> bool {
        self.show_balance
    }

    /// Set whether the Cocoon TON balance is shown in the status bar.
    pub fn set_show_balance(&mut self, v: bool) {
        self.show_balance = v;
    }

    /// Replace the current hyperlink span list with `links`.
    ///
    /// Called by the render loop after each frame to store spans detected in
    /// the terminal buffer so they can be emitted as OSC 8 sequences.
    pub fn set_hyperlinks(&mut self, links: Vec<HyperlinkSpan>) {
        self.hyperlinks = links;
    }

    /// Take ownership of the accumulated hyperlink spans, clearing the list.
    ///
    /// Called once per frame; the caller writes OSC 8 sequences to the terminal.
    pub fn take_hyperlinks(&mut self) -> Vec<HyperlinkSpan> {
        std::mem::take(&mut self.hyperlinks)
    }

    /// Return the current raw activity status label, if any.
    ///
    /// This is the internal label as set by the agent loop (e.g.
    /// `"Searching memory…"`, `"Executing tool: bash"`), not yet transformed
    /// for display. The status bar passes it through
    /// [`crate::widgets::status_verbs::humanize`] before rendering it next to
    /// the spinner; other consumers (logs, debug output) use the raw form.
    #[must_use]
    pub fn status_label(&self) -> Option<&str> {
        self.sessions.current().status.visible()
    }

    /// Return the persistent "Resuming session" banner text, if a non-empty prior
    /// conversation was resumed at startup (spec-068 §13.5). `None` for a fresh
    /// conversation — render nothing in that case (AC-16).
    #[must_use]
    pub fn resume_banner(&self) -> Option<&str> {
        self.resume_banner.as_deref()
    }

    /// Return the number of messages queued or pending for the agent.
    ///
    /// Displayed in the input bar to indicate backpressure.
    #[must_use]
    pub fn queued_count(&self) -> usize {
        self.queued_count.max(self.pending_count)
    }

    /// Return the projected context token count from the last assembly, or 0 if not yet known.
    ///
    /// The value is approximate (character-level heuristic) and is updated once per agent turn.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (tx, _) = mpsc::channel(1);
    /// let (_, rx) = mpsc::channel(1);
    /// let app = App::new(tx, rx);
    /// assert_eq!(app.context_token_estimate(), 0);
    /// ```
    #[must_use]
    pub fn context_token_estimate(&self) -> usize {
        self.context_token_estimate
    }

    /// Return `true` when the user is currently editing a queued message.
    #[must_use]
    pub fn editing_queued(&self) -> bool {
        self.editing_queued
    }

    /// Return `true` when the agent is actively processing a turn (turn status or streaming).
    ///
    /// Background-lane statuses (backfill, indexing, refresh, loads) do not count: this drives
    /// Ctrl-C (cancel vs quit), the quit hint and stall detection. Use
    /// [`Self::has_activity`] for the spinner and status text.
    #[must_use]
    pub fn is_agent_busy(&self) -> bool {
        self.sessions.current().status.activity() == BoardActivity::Turn || self.last_streaming()
    }

    /// Return `true` when any status lane is set or a message is streaming.
    ///
    /// Drives the spinner, status text and animation so every background operation keeps a
    /// visible indicator.
    #[must_use]
    pub fn has_activity(&self) -> bool {
        self.sessions.current().status.activity() != BoardActivity::Idle || self.last_streaming()
    }

    fn last_streaming(&self) -> bool {
        self.sessions
            .current()
            .messages
            .last()
            .is_some_and(|m| m.streaming)
    }

    /// Return `true` when the last message is a streaming tool output.
    #[must_use]
    pub fn has_running_tool(&self) -> bool {
        self.sessions
            .current()
            .messages
            .last()
            .is_some_and(|m| m.role == MessageRole::Tool && m.streaming)
    }

    /// Return a reference to the throbber animation state.
    ///
    /// Used by the status widget to render the spinner frame.
    #[must_use]
    pub fn throbber_state(&self) -> &throbber_widgets_tui::ThrobberState {
        &self.throbber_state
    }

    /// Return a mutable reference to the throbber animation state.
    ///
    /// Called by the tick handler to advance the spinner frame each tick.
    pub fn throbber_state_mut(&mut self) -> &mut throbber_widgets_tui::ThrobberState {
        &mut self.throbber_state
    }

    /// Toggle the collapsed state of a side-panel section by index.
    ///
    /// Index mapping: `0` = Skills, `1` = Memory, `2` = Resources, `3` = `SubAgents`.
    /// Out-of-range indices are silently ignored.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (tx, _) = mpsc::channel(1);
    /// let (_, rx) = mpsc::channel(1);
    /// let mut app = App::new(tx, rx);
    /// app.toggle_panel_collapse(0);
    /// assert!(app.collapsed_panels()[0]);
    /// app.toggle_panel_collapse(0);
    /// assert!(!app.collapsed_panels()[0]);
    /// ```
    pub fn toggle_panel_collapse(&mut self, idx: usize) {
        if let Some(slot) = self.collapsed_panels.get_mut(idx) {
            *slot = !*slot;
        }
    }

    /// Return the current per-section collapse mask.
    ///
    /// Index mapping: `0` = Skills, `1` = Memory, `2` = Resources, `3` = `SubAgents`.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (tx, _) = mpsc::channel(1);
    /// let (_, rx) = mpsc::channel(1);
    /// let app = App::new(tx, rx);
    /// assert_eq!(app.collapsed_panels(), [false; 4]);
    /// ```
    #[must_use]
    pub fn collapsed_panels(&self) -> [bool; 4] {
        self.collapsed_panels
    }

    /// Compute the effective collapse mask used for rendering (which content each slot
    /// shows, not how many rows it gets — sizing is a crate-internal concern).
    ///
    /// A slot's user-set `collapsed_panels` pin means "show the single summary row"
    /// regardless of content; unpinned (`false`) means "auto, content-sized" — the slot
    /// renders its real widget and is sized from that widget's own `desired_height`
    /// (pre-#6675 this meant "equal share" via `Fill(1)`; the mask's own pin/auto
    /// semantics are unchanged).
    ///
    /// Index 3 (`SubAgents` slot) is forced expanded (`false`) whenever an overlay currently
    /// owns that slot — Fleet, Durable, Settings, Tasks — or the base layer itself is
    /// showing something other than the plain idle list (interactive focus, plan view,
    /// security events). Indices 0–2 pass through the raw `collapsed_panels` value
    /// unchanged.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (tx, _) = mpsc::channel(1);
    /// let (_, rx) = mpsc::channel(1);
    /// let mut app = App::new(tx, rx);
    /// // Collapsing slot 3 is honoured when no overlay is active.
    /// app.toggle_panel_collapse(3);
    /// assert!(app.effective_collapsed()[3]);
    /// ```
    #[must_use]
    pub fn effective_collapsed(&self) -> [bool; 4] {
        let mut eff = self.collapsed_panels;
        let slot3_forced_expand =
            self.subagent_slot_mode() != SubAgentSlotMode::List || self.subagents_overlay_active();
        if slot3_forced_expand {
            eff[3] = false;
        }
        eff
    }

    /// Determine which base-layer view the `SubAgents` slot renders this frame.
    ///
    /// Single source of truth for the `SubAgents` slot's content: consumed by both
    /// [`Self::panel_demands`] (sizing) and `render_subagents_slot` (rendering) so the two
    /// decisions can never disagree (#6675) — previously this priority chain was re-derived
    /// independently in each place.
    #[must_use]
    pub(crate) fn subagent_slot_mode(&self) -> SubAgentSlotMode {
        if self.active_panel == Panel::SubAgents {
            SubAgentSlotMode::Interactive
        } else if self.has_active_plan() {
            SubAgentSlotMode::PlanView
        } else if self.has_recent_security_events() {
            SubAgentSlotMode::Security
        } else {
            SubAgentSlotMode::List
        }
    }

    /// `true` when a non-stale orchestration plan is active and not dismissed by the user.
    fn has_active_plan(&self) -> bool {
        self.metrics
            .orchestration_graph
            .as_ref()
            .is_some_and(|s| !s.is_stale())
            && !self.sessions.current().plan_view_active
    }

    /// `true` when Fleet, Durable, Settings, or the Tasks panel currently overlays the
    /// `SubAgents` slot, independent of `subagent_slot_mode`'s base-layer choice.
    fn subagents_overlay_active(&self) -> bool {
        matches!(
            self.active_panel,
            Panel::Fleet | Panel::Durable | Panel::Settings
        ) || self.show_task_panel
    }

    /// Build this frame's per-slot sizing demand for the side-panel column (#6675).
    ///
    /// Composes each widget's pure `desired_height` with the chrome `draw_side_panel` layers
    /// on top of it (focused-panel header row, resources' `context_gauge` + compaction badge,
    /// the subagents equalizer) so [`crate::layout::AppLayout::compute`] never under-allocates
    /// a slot that then clips its own header. A `collapsed_panels` pin overrides content
    /// sizing entirely via [`PanelDemand::Collapsed`].
    #[must_use]
    pub(crate) fn panel_demands(&self) -> PanelSizing {
        let effective = self.effective_collapsed();

        // `even` escape hatch (#6675): reproduce the pre-#6675 equal-share split by giving
        // every unpinned slot a `Greedy` demand instead of measuring its content.
        if self.panel_sizing == zeph_config::PanelSizingMode::Even {
            let demands = effective.map(|collapsed| {
                if collapsed {
                    PanelDemand::Collapsed
                } else {
                    PanelDemand::Greedy
                }
            });
            return PanelSizing {
                demands,
                focus: None,
            };
        }

        let focused_chrome = |panel: Panel| -> u16 { u16::from(self.active_panel == panel) };

        let skills = if effective[0] {
            PanelDemand::Collapsed
        } else {
            let rows = skills::desired_height(&self.metrics, &self.theme)
                .saturating_add(focused_chrome(Panel::Skills));
            PanelDemand::Rows(rows)
        };

        let memory = if effective[1] {
            PanelDemand::Collapsed
        } else {
            let rows = memory::desired_height(&self.metrics, &self.theme)
                .saturating_add(focused_chrome(Panel::Memory));
            PanelDemand::Rows(rows)
        };

        let resources = if effective[2] {
            PanelDemand::Collapsed
        } else {
            // +1 for context_gauge (always shown) + compaction_badge's own 0/1 rule.
            let rows = resources::desired_height(&self.metrics, &self.theme)
                .saturating_add(1)
                .saturating_add(compaction_badge::desired_height(&self.metrics))
                .saturating_add(focused_chrome(Panel::Resources));
            PanelDemand::Rows(rows)
        };

        let subagents = if effective[3] {
            PanelDemand::Collapsed
        } else {
            let mode = self.subagent_slot_mode();
            if self.subagents_overlay_active() || mode == SubAgentSlotMode::Interactive {
                PanelDemand::Greedy
            } else {
                let mut rows = match mode {
                    SubAgentSlotMode::PlanView => plan_view::desired_height(&self.metrics),
                    SubAgentSlotMode::Security => {
                        security::desired_height(&self.metrics, &self.theme)
                    }
                    SubAgentSlotMode::List | SubAgentSlotMode::Interactive => {
                        subagents::desired_height(&self.metrics, &self.theme)
                    }
                };
                if self.show_equalizer && (self.has_activity() || self.background_inflight() > 0) {
                    rows = rows.saturating_add(EQ_PANEL_H);
                }
                PanelDemand::Rows(rows)
            }
        };

        let focus = match self.active_panel {
            Panel::Skills => Some(0),
            Panel::Memory => Some(1),
            Panel::Resources => Some(2),
            Panel::SubAgents | Panel::Fleet | Panel::Durable | Panel::Settings | Panel::Tasks => {
                Some(3)
            }
            Panel::Chat => None,
        };

        PanelSizing {
            demands: [skills, memory, resources, subagents],
            focus,
        }
    }

    /// Returns the number of rows in the settings view's currently active tab
    /// (issue #6024), used to clamp `Action::SettingsSelectMove` navigation.
    pub(crate) fn settings_active_tab_len(&self) -> usize {
        match self.settings.tab {
            crate::widgets::settings::SettingsTab::Providers => self.metrics.providers.len(),
            crate::widgets::settings::SettingsTab::Mcp => self.metrics.mcp_servers.len(),
            crate::widgets::settings::SettingsTab::Agents => self.metrics.agent_definitions.len(),
        }
    }

    /// Sets `active_panel`, keeping `show_task_panel` in sync so at most one
    /// panel/overlay ever claims `render_subagents_slot`'s shared `Rect` per frame (#6061).
    ///
    /// `SubAgents`, `Fleet`, and `Durable` all render into that Rect (`SubAgents` as the
    /// interactive base layer with live key routing, `Fleet`/`Durable` as overlays on top of
    /// it) — activating any of them clears `show_task_panel` so the task-panel overlay can't
    /// silently cover live content or a hidden-but-still-key-routed sub-agent sidebar.
    /// `Tasks` is the task panel's own marker value and sets `show_task_panel` back on.
    /// `Chat`/`Skills`/`Memory`/`Resources` render in unrelated areas and are left alone —
    /// the task panel may keep overlaying the (non-interactive) default baseline there.
    ///
    /// All call sites that change `active_panel` (`Action::SetActivePanel`,
    /// `Action::CyclePanelFocus`, `TuiCommand::FleetPanel`/`DurablePanel`) must go through
    /// this method rather than assigning the field directly, so the invariant holds
    /// regardless of which input path triggered the change.
    pub(crate) fn set_active_panel(&mut self, p: Panel) {
        self.active_panel = p;
        match p {
            Panel::Tasks => self.show_task_panel = true,
            Panel::SubAgents | Panel::Fleet | Panel::Durable | Panel::Settings => {
                self.show_task_panel = false;
            }
            Panel::Chat | Panel::Skills | Panel::Memory | Panel::Resources => {}
        }
    }

    /// Configure the animation budget from config.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_config::Motion;
    /// use zeph_tui::App;
    ///
    /// let (user_tx, _) = mpsc::channel(1);
    /// let (_, agent_rx) = mpsc::channel(1);
    /// let app = App::new(user_tx, agent_rx).with_motion(Motion::Minimal);
    /// assert_eq!(app.motion(), Motion::Minimal);
    /// ```
    #[must_use]
    pub fn with_motion(mut self, motion: zeph_config::Motion) -> Self {
        self.motion = motion;
        self
    }

    /// Return the current animation budget.
    #[must_use]
    pub fn motion(&self) -> zeph_config::Motion {
        self.motion
    }

    /// Return the monotonic wave-tick counter.
    ///
    /// Passed as `t` into [`crate::widgets::wave::sample`] / [`crate::widgets::wave::glyphs`].
    #[must_use]
    pub fn wave_tick(&self) -> u64 {
        self.wave_tick
    }

    /// Advance the wave animation clock by one tick.
    ///
    /// Called from the render loop's internal interval as an animation heartbeat
    /// that is independent of the `EventReader`'s `AppEvent::Tick`s, so the
    /// equalizer keeps moving even when the event channel is briefly starved by a
    /// streaming burst. Only the wave counter is advanced here — the throbber and
    /// micro-delights stay driven by `AppEvent::Tick`.
    pub fn advance_wave_tick(&mut self) {
        self.wave_tick = self.wave_tick.saturating_add(1);
    }

    /// Apply micro-delight configuration (#5104).
    ///
    /// Called at construction time from `tui_bridge` to propagate `[tui.delights]` config.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    /// use zeph_config::DelightsConfig;
    ///
    /// let (tx, _) = mpsc::channel(1);
    /// let (_, rx) = mpsc::channel(1);
    /// let app = App::new(tx, rx).with_delights(DelightsConfig::default());
    /// ```
    #[must_use]
    pub fn with_delights(mut self, delights: zeph_config::DelightsConfig) -> Self {
        self.delights = delights;
        self
    }

    /// Return the current animation tick counter.
    ///
    /// Aliased from `wave_tick` so animation code can read it by an intent-revealing name.
    /// Free-running at ~10fps (100ms/tick via `EventReader`). Never pauses.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (tx, _) = mpsc::channel(1);
    /// let (_, rx) = mpsc::channel(1);
    /// let app = App::new(tx, rx);
    /// assert_eq!(app.anim_tick(), 0);
    /// ```
    #[must_use]
    pub fn anim_tick(&self) -> u64 {
        self.wave_tick
    }

    /// True while a `Ctrl+C` quit window is armed and not yet expired.
    ///
    /// Always `false` while the agent is busy — the hint must vanish immediately
    /// if a turn starts after the window was armed.
    #[must_use]
    pub(crate) fn quit_hint_active(&self) -> bool {
        if self.is_agent_busy() {
            return false;
        }
        self.pending_quit_tick
            .is_some_and(|t0| self.anim_tick().saturating_sub(t0) <= CTRL_C_DOUBLE_PRESS_TICKS)
    }

    /// Begin an animated scroll to `target_offset` for the current session.
    ///
    /// When smooth-scroll is disabled (`motion = Off` or `delights.smooth_scroll = false`),
    /// the offset is set directly. Single-line scrolls (j/k) bypass this and write
    /// `scroll_offset` directly — animation is reserved for page-sized jumps.
    pub(crate) fn begin_scroll(&mut self, target_offset: usize) {
        let smooth = self.motion != zeph_config::Motion::Off && self.delights.smooth_scroll;
        if smooth {
            // Use the in-flight animation's destination as the starting point so that
            // two rapid PageDown presses chain correctly instead of producing identical
            // animations from the same stale scroll_offset.
            let cur = self.sessions.current();
            let from = cur.scroll_anim.as_ref().map_or(cur.scroll_offset, |a| a.to);
            let now = self.anim_tick();
            self.sessions.current_mut().scroll_anim = Some(crate::session::ScrollAnim {
                from,
                to: target_offset,
                start_tick: now,
            });
        } else {
            self.sessions.current_mut().scroll_offset = target_offset;
        }
    }

    /// Enqueue an ephemeral toast notification.
    ///
    /// **MUST** be called only from the render thread (inside `handle_event` /
    /// `handle_agent_event`). Off-thread origins must be routed as `AgentEvent` or
    /// `AppEvent` variants — never mutate the queue cross-thread.
    pub(crate) fn push_toast(&mut self, text: impl Into<String>, kind: crate::delights::ToastKind) {
        let tick = self.anim_tick();
        self.toasts.push(text, kind, tick);
    }

    /// Whether any animation-driven feature is currently active.
    ///
    /// Provided as an optional future hook for a deferred CPU-optimization issue
    /// (suppress idle redraws when nothing animates). NOT wired to the redraw gate
    /// in this PR — the `EventReader` already drives 10fps unconditionally.
    #[must_use]
    pub fn wants_animation_frame(&self) -> bool {
        if self.motion == zeph_config::Motion::Off {
            return false;
        }
        let t = self.anim_tick();
        let flash_active = self
            .sessions
            .current()
            .flash
            .pending
            .values()
            .any(|&born| t.saturating_sub(born) < crate::session::FLASH_TICKS);
        let scroll_active = self.sessions.current().scroll_anim.is_some();
        self.toasts.has_active(t)
            || flash_active
            || scroll_active
            || self.splash_shimmer.is_active(t)
    }

    /// Derive the current wave animation state from live agent state.
    ///
    /// Stalled is checked first so a hung turn never reads as Streaming or Swell.
    ///
    /// # Stall behaviour
    ///
    /// A slow time-to-first-token > `stall_threshold` shows `Stalled` before any token
    /// arrives, because `last_progress_at` is set when the turn goes busy (Typing/Status)
    /// and the threshold starts counting from that moment. Accepted for v1 simplicity.
    #[must_use]
    pub fn wave_state(&self) -> crate::widgets::wave::WaveState {
        use crate::widgets::wave::WaveState;

        let foreground = self.is_agent_busy();
        let board_background =
            self.sessions.current().status.activity() == BoardActivity::Background;
        let bg = self.background_inflight().max(u64::from(board_background));

        // Nothing running at all → flat baseline.
        if !foreground && bg == 0 {
            return WaveState::Idle;
        }

        // Stalled: a foreground turn with no progress past the threshold. Checked
        // before background so a genuinely hung turn still surfaces the warning.
        if foreground && self.last_progress_at.elapsed() > STALL_THRESHOLD {
            return WaveState::Stalled;
        }

        // Foreground tool execution takes priority over background requests.
        if foreground && self.has_running_tool() {
            return WaveState::Tool;
        }

        // External/background requests (task-supervisor work: enrichment, telemetry,
        // MCP, egress, background shell). Rendered in violet so concurrent background
        // activity is visually distinct from the agent's own foreground turn.
        if bg >= 1 {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "background_inflight narrows a value whose domain-specific range is bounded at this conversion site"
            )]
            return WaveState::Network {
                sines: (bg as u8).clamp(1, 3),
            };
        }

        // Streaming: last message is a streaming assistant message.
        if self
            .sessions
            .current()
            .messages
            .last()
            .is_some_and(|m| m.streaming && m.role == crate::types::MessageRole::Assistant)
        {
            return WaveState::Streaming;
        }

        // Swell: busy but awaiting first token.
        WaveState::Swell
    }

    /// Count in-flight background/external requests for the wave equalizer.
    ///
    /// Combines the task-supervisor inflight gauge (`bg_inflight` — all classes,
    /// already includes enrichment + telemetry) with in-flight background shell
    /// runs. Used by [`Self::wave_state`] to drive the violet `Network` wave and
    /// by the draw loop to keep the equalizer visible while background work runs
    /// even when the agent itself is idle.
    #[must_use]
    pub fn background_inflight(&self) -> u64 {
        self.metrics.bg_inflight + self.metrics.shell_background_runs.len() as u64
    }

    /// Advance all micro-delight animations by one tick.
    ///
    /// Called from [`crate::app::events`] on every `AppEvent::Tick` so that
    /// animation state advances unconditionally, regardless of whether a draw
    /// frame is suppressed by `DirtyState::AnimationOnly`.
    pub(crate) fn tick_delights(&mut self) {
        let now = self.anim_tick();

        // Prune expired toasts.
        self.toasts.prune(now);

        // Advance current session's scroll animation.
        if let Some(ref anim) = self.sessions.current().scroll_anim {
            let (offset, done) = anim.current_offset(now);
            self.sessions.current_mut().scroll_offset = offset;
            if done {
                self.sessions.current_mut().scroll_anim = None;
            }
        }

        // Prune expired flash entries for the current session.
        self.sessions.current_mut().flash.prune(now);

        // Detect show_splash rising edge (false → true) → reset shimmer for fresh sweep.
        let cur_show_splash = self.sessions.current().splash_visible();
        if cur_show_splash && !self.sessions.current().prev_show_splash {
            self.splash_shimmer.reset();
        }
        self.sessions.current_mut().prev_show_splash = cur_show_splash;

        // Activate shimmer on first splash frame.
        let shimmer_enabled =
            self.motion != zeph_config::Motion::Off && self.delights.splash_shimmer;
        if shimmer_enabled && cur_show_splash {
            self.splash_shimmer.activate(now);
        }
    }

    // ── Mouse mode (#5103) ────────────────────────────────────────────────────

    /// Enable or disable opt-in mouse capture at startup.
    ///
    /// Called from the builder chain in `tui_bridge` when `config.tui.mouse` is `true`.
    /// Actual terminal-level capture is enabled **after** the first frame is drawn
    /// (C3 — avoid delivering mouse events before `last_layout` is populated).
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (tx, _) = mpsc::channel(1);
    /// let (_, rx) = mpsc::channel(1);
    /// let app = App::new(tx, rx).with_mouse(true);
    /// assert!(app.mouse_enabled());
    /// ```
    #[must_use]
    pub fn with_mouse(mut self, enabled: bool) -> Self {
        self.mouse_enabled = enabled;
        self
    }

    /// Set the side-panel sizing strategy at startup (#6675).
    ///
    /// Called from the builder chain in `tui_bridge` with `config.tui.panel_sizing`.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_config::PanelSizingMode;
    /// use zeph_tui::App;
    ///
    /// let (tx, _) = mpsc::channel(1);
    /// let (_, rx) = mpsc::channel(1);
    /// let app = App::new(tx, rx).with_panel_sizing(PanelSizingMode::Even);
    /// assert_eq!(app.panel_sizing(), PanelSizingMode::Even);
    /// ```
    #[must_use]
    pub fn with_panel_sizing(mut self, mode: zeph_config::PanelSizingMode) -> Self {
        self.panel_sizing = mode;
        self
    }

    /// Return the current side-panel sizing strategy.
    #[must_use]
    pub fn panel_sizing(&self) -> zeph_config::PanelSizingMode {
        self.panel_sizing
    }

    /// Toggle between `auto` and `even` side-panel sizing at runtime.
    pub(crate) fn toggle_panel_sizing(&mut self) {
        self.panel_sizing = match self.panel_sizing {
            zeph_config::PanelSizingMode::Auto => zeph_config::PanelSizingMode::Even,
            zeph_config::PanelSizingMode::Even => zeph_config::PanelSizingMode::Auto,
        };
    }

    /// Return `true` when opt-in mouse capture is currently active.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use tokio::sync::mpsc;
    /// use zeph_tui::App;
    ///
    /// let (tx, _) = mpsc::channel(1);
    /// let (_, rx) = mpsc::channel(1);
    /// let app = App::new(tx, rx);
    /// assert!(!app.mouse_enabled());
    /// ```
    #[must_use]
    pub fn mouse_enabled(&self) -> bool {
        self.mouse_enabled
    }

    /// Drain any pending mouse-capture toggle and return it.
    ///
    /// Returns `Some(true)` to enable capture, `Some(false)` to disable, or `None`
    /// if no toggle is pending.
    ///
    /// Called by `tui_loop` in the shared post-select block after every event arm
    /// (C2 — not inside an individual arm to avoid ordering hazards).
    pub(crate) fn take_mouse_capture_request(&mut self) -> Option<bool> {
        self.pending_mouse_capture.take()
    }

    // ── Pub(crate) helpers for the reducer ──────────────────────────────────

    /// Push a system message visible in the chat area (public(crate) forwarding wrapper).
    pub(crate) fn push_system_message_pub(&mut self, content: String) {
        self.sessions.current_mut().show_splash = false;
        self.sessions
            .current_mut()
            .messages
            .push(crate::ChatMessage::new(crate::MessageRole::System, content));
        self.sessions.current_mut().scroll_offset = 0;
    }

    /// Return the content of the last assistant message (pub(crate) for reducer).
    pub(crate) fn last_assistant_content_pub(&self) -> Option<String> {
        self.sessions
            .current()
            .messages
            .iter()
            .rev()
            .find(|m| m.role == crate::MessageRole::Assistant)
            .map(|m| m.content.clone())
    }

    /// Extract all fenced code blocks from the last assistant message (pub(crate) for reducer).
    pub(crate) fn last_assistant_code_blocks_pub(&self) -> Vec<String> {
        use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
        let Some(content) = self.last_assistant_content_pub() else {
            return Vec::new();
        };
        let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
        let parser = Parser::new_ext(&content, options);
        let mut blocks: Vec<String> = Vec::new();
        let mut current: Option<String> = None;
        for event in parser {
            match event {
                Event::Start(Tag::CodeBlock(
                    CodeBlockKind::Fenced(_) | CodeBlockKind::Indented,
                )) => {
                    current = Some(String::new());
                }
                Event::Text(text) => {
                    if let Some(ref mut buf) = current {
                        buf.push_str(&text);
                    }
                }
                Event::End(TagEnd::CodeBlock) => {
                    if let Some(buf) = current.take() {
                        blocks.push(buf);
                    }
                }
                _ => {}
            }
        }
        if let Some(buf) = current
            && !buf.is_empty()
        {
            blocks.push(buf);
        }
        blocks
    }

    /// Builds the current [`crate::widgets::mention_picker::MentionCatalog`] snapshot:
    /// files from the (possibly not-yet-built) file index, skills from the last
    /// `AgentEvent::SkillCatalog` emit, and agents straight from
    /// `MetricsSnapshot::agent_definitions` (D1 — no new plumbing needed for agents,
    /// spec 084 §6). Every field is an `Arc` clone — O(1), no per-open allocation.
    pub(crate) fn mention_catalog(&self) -> crate::widgets::mention_picker::MentionCatalog {
        crate::widgets::mention_picker::MentionCatalog {
            files: self.file_index.as_ref().map(FileIndex::paths_arc),
            skills: self.skill_catalog.clone(),
            agents: self.metrics.agent_definitions.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use tokio::sync::mpsc;

    use super::{App, Panel};
    use crate::app::EQ_PANEL_H;
    use crate::layout::PanelDemand;
    use crate::status_board::StatusLane;

    fn make_app() -> App {
        let (user_tx, _) = mpsc::channel(1);
        let (_, agent_rx) = mpsc::channel(1);
        App::new(user_tx, agent_rx)
    }

    #[test]
    fn apply_theme_path_traversal_rejected() {
        let mut app = make_app();
        assert!(
            app.apply_theme("../../etc/passwd").is_err(),
            "path traversal must be rejected"
        );
        assert!(
            app.apply_theme("bad..name").is_err(),
            "dotdot in name must be rejected"
        );
        assert!(app.apply_theme("").is_err(), "empty name must be rejected");
        // Theme must remain unchanged after all failed attempts.
        assert_eq!(app.active_theme_name(), "zephyr");
    }

    #[test]
    fn apply_theme_valid_bumps_generation() {
        let mut app = make_app();
        let gen_before = app.theme_generation();
        app.apply_theme("zephyr-light").expect("valid theme");
        assert!(
            app.theme_generation() > gen_before,
            "generation must increment"
        );
        assert_eq!(app.active_theme_name(), "zephyr-light");
    }

    #[test]
    fn apply_theme_invalidates_all_session_caches() {
        use crate::app::RenderCacheKey;
        use crate::widgets::tool_view::ToolDensity;

        let mut app = make_app();

        // Add a second session (pub(crate) — accessible within the same crate).
        let _slot2_key = app.sessions.create("session 2");

        // Populate the render cache of the current (first) session.
        let dummy_key = RenderCacheKey {
            content_hash: 1,
            terminal_width: 80,
            tool_expanded: false,
            tool_density: ToolDensity::Inline,
            show_labels: false,
            theme_generation: 0,
        };
        app.sessions
            .current_mut()
            .render_cache
            .put(0, dummy_key, vec![], vec![]);

        // Verify the entry is present before the theme swap.
        let hit_before = app.sessions.current().render_cache.get(0, &dummy_key);
        assert!(hit_before.is_some(), "cache must contain the seeded entry");

        // Swap theme → must clear caches in ALL sessions.
        app.apply_theme("zephyr-light").expect("valid theme");

        // After the swap the key has a stale theme_generation, so get() returns None.
        let hit_after = app.sessions.current().render_cache.get(0, &dummy_key);
        assert!(
            hit_after.is_none(),
            "cache must be cleared (or invalidated) on theme swap"
        );
    }

    #[test]
    fn with_theme_name_builder_sets_name() {
        let (user_tx, _) = mpsc::channel(1);
        let (_, agent_rx) = mpsc::channel(1);
        let app = App::new(user_tx, agent_rx).with_theme_name("gruvbox-dark");
        assert_eq!(app.active_theme_name(), "gruvbox-dark");
    }

    #[test]
    fn with_remote_daemon_url_builder_sets_url() {
        let (user_tx, _) = mpsc::channel(1);
        let (_, agent_rx) = mpsc::channel(1);
        let app = App::new(user_tx, agent_rx).with_remote_daemon_url("http://localhost:8765");
        assert_eq!(app.remote_daemon_url(), Some("http://localhost:8765"));
    }

    #[test]
    fn remote_daemon_url_defaults_to_none() {
        let app = make_app();
        assert_eq!(app.remote_daemon_url(), None);
    }

    // ── #5984 status_label lifecycle around theme load ─────────────────────────

    #[test]
    fn apply_theme_preset_does_not_touch_status_label() {
        // Built-in presets apply synchronously — there is no background load, so no
        // "loading theme..." indicator should ever appear for this path.
        let mut app = make_app();
        app.apply_theme("zephyr-light").expect("valid preset");
        assert_eq!(app.status_label(), None);
    }

    #[tokio::test]
    async fn apply_theme_user_file_sets_status_label_before_dispatch() {
        // A name that is not a built-in preset takes the user-file branch, which offloads
        // to spawn_blocking (requires a Tokio runtime). status_label must be set
        // synchronously, before the background task can possibly complete, so the
        // spinner is visible immediately (#5984).
        let mut app = make_app();
        let result = app.apply_theme("my-custom-theme");
        assert_matches!(result, Ok(false), "user-file branch defers via Ok(false)");
        assert_eq!(
            app.status_label(),
            Some("loading theme..."),
            "status_label must be set before the async dispatch, not after"
        );
    }

    #[test]
    fn poll_pending_theme_clears_status_label_on_success() {
        let mut app = make_app();
        app.sessions
            .current_mut()
            .status
            .set(StatusLane::ThemeLoad, "loading theme...");
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.pending_theme = Some(rx);
        app.pending_theme_name = Some("custom".to_owned());
        tx.send(Ok(crate::theme::presets::Preset::Zephyr.palette()))
            .expect("receiver still open");

        app.poll_pending_theme();

        assert_eq!(app.status_label(), None);
        assert!(app.pending_theme.is_none());
    }

    #[test]
    fn poll_pending_theme_clears_status_label_on_load_error() {
        // The Ok(result) branch covers both success and a load error inside the Result —
        // status_label must be cleared in both sub-cases, not only on success.
        let mut app = make_app();
        app.sessions
            .current_mut()
            .status
            .set(StatusLane::ThemeLoad, "loading theme...");
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.pending_theme = Some(rx);
        app.pending_theme_name = Some("custom".to_owned());
        tx.send(Err(crate::theme::ThemeLoadError::UnsafeName(
            "custom".to_owned(),
        )))
        .expect("receiver still open");

        app.poll_pending_theme();

        assert_eq!(app.status_label(), None);
        assert!(app.pending_theme.is_none());
    }

    #[test]
    fn poll_pending_theme_clears_status_label_when_task_panics() {
        // Closed branch: the spawn_blocking task dropped its sender without sending
        // (e.g. panicked) — status_label must not be left stuck on "loading theme...".
        let mut app = make_app();
        app.sessions
            .current_mut()
            .status
            .set(StatusLane::ThemeLoad, "loading theme...");
        let (tx, rx) = tokio::sync::oneshot::channel::<
            Result<crate::theme::SemanticPalette, crate::theme::ThemeLoadError>,
        >();
        app.pending_theme = Some(rx);
        app.pending_theme_name = Some("custom".to_owned());
        drop(tx);

        app.poll_pending_theme();

        assert_eq!(app.status_label(), None);
        assert!(app.pending_theme.is_none());
        assert!(app.pending_theme_name.is_none());
    }

    #[test]
    fn poll_pending_theme_is_noop_while_still_pending() {
        let mut app = make_app();
        app.sessions
            .current_mut()
            .status
            .set(StatusLane::ThemeLoad, "loading theme...");
        let (_tx, rx) = tokio::sync::oneshot::channel();
        app.pending_theme = Some(rx);

        app.poll_pending_theme();

        // Not ready yet (TryRecvError::Empty) — status_label must remain set.
        assert_eq!(app.status_label(), Some("loading theme..."));
        assert!(app.pending_theme.is_some());
    }

    // ── #5984 apply_theme(preset) cancellation must not strand status_label ────

    #[test]
    fn apply_theme_preset_clears_status_label_when_cancelling_pending_user_load() {
        // Reproduces the stuck-spinner bug: a user-file load is in flight (status_label =
        // "loading theme..."), then the user picks a built-in preset before it resolves.
        // The preset path cancels pending_theme, but poll_pending_theme (the only other
        // clearer) will now never run again — apply_theme itself must clear the label.
        let mut app = make_app();
        let (_tx, rx) = tokio::sync::oneshot::channel();
        app.pending_theme = Some(rx);
        app.pending_theme_name = Some("my-custom-theme".to_owned());
        app.sessions
            .current_mut()
            .status
            .set(StatusLane::ThemeLoad, "loading theme...");

        app.apply_theme("zephyr-light").expect("valid preset");

        assert!(
            app.pending_theme.is_none(),
            "pending load must be cancelled"
        );
        assert_eq!(
            app.status_label(),
            None,
            "cancelling the in-flight theme load must clear its status_label"
        );
    }

    #[test]
    fn apply_theme_preset_preserves_unrelated_status_label_when_nothing_pending() {
        // Negative case for the same fix: if there is no pending_theme in flight, an
        // unrelated status_label (e.g. from a concurrent file index) must survive a
        // preset switch — the clear is conditioned on an actual cancellation happening.
        let mut app = make_app();
        assert!(app.pending_theme.is_none());
        app.sessions
            .current_mut()
            .status
            .set(StatusLane::FileIndex, "indexing files...");

        app.apply_theme("zephyr-light").expect("valid preset");

        assert_eq!(
            app.status_label(),
            Some("indexing files..."),
            "unrelated status_label must not be wiped by a preset switch with no \
             in-flight theme load to cancel"
        );
    }

    // ── #6061 set_active_panel is the single source of truth for the invariant ─

    #[test]
    fn set_active_panel_tasks_shows_task_panel() {
        let mut app = make_app();
        app.set_active_panel(Panel::Tasks);
        assert_eq!(app.active_panel, Panel::Tasks);
        assert!(app.show_task_panel);
    }

    #[test]
    fn set_active_panel_subagents_hides_task_panel() {
        // SubAgents renders as the interactive base layer of the shared Rect (not just an
        // overlay like Fleet/Durable), so it must also displace the task panel.
        let mut app = make_app();
        app.show_task_panel = true;
        app.set_active_panel(Panel::SubAgents);
        assert_eq!(app.active_panel, Panel::SubAgents);
        assert!(!app.show_task_panel);
    }

    #[test]
    fn set_active_panel_fleet_hides_task_panel() {
        let mut app = make_app();
        app.show_task_panel = true;
        app.set_active_panel(Panel::Fleet);
        assert!(!app.show_task_panel);
    }

    #[test]
    fn set_active_panel_durable_hides_task_panel() {
        let mut app = make_app();
        app.show_task_panel = true;
        app.set_active_panel(Panel::Durable);
        assert!(!app.show_task_panel);
    }

    #[test]
    fn set_active_panel_unrelated_panels_leave_task_panel_untouched() {
        // Chat/Skills/Memory/Resources render in unrelated areas — switching to them
        // must not incidentally toggle show_task_panel in either direction.
        let mut app = make_app();
        for panel in [Panel::Chat, Panel::Skills, Panel::Memory, Panel::Resources] {
            app.show_task_panel = true;
            app.set_active_panel(panel);
            assert!(
                app.show_task_panel,
                "{panel:?} must not clear show_task_panel"
            );

            app.show_task_panel = false;
            app.set_active_panel(panel);
            assert!(
                !app.show_task_panel,
                "{panel:?} must not set show_task_panel"
            );
        }
    }

    // ── #6420 backfill_history_display_only never pollutes input_history (AC-20) ─

    #[test]
    fn backfill_history_display_only_populates_messages_not_input_history() {
        use zeph_commands::transcript::{TranscriptEntry, TranscriptRole};

        let mut app = make_app();
        let entries = vec![
            TranscriptEntry {
                role: TranscriptRole::User,
                content: "hello".to_owned(),
                tool_name: None,
            },
            TranscriptEntry {
                role: TranscriptRole::Assistant,
                content: "hi there".to_owned(),
                tool_name: None,
            },
            TranscriptEntry {
                role: TranscriptRole::Tool,
                content: "file.txt".to_owned(),
                tool_name: Some("bash".to_owned()),
            },
        ];

        app.backfill_history_display_only(&entries);

        assert_eq!(
            app.sessions.current().messages.len(),
            3,
            "every backfilled entry must appear as its own chat message"
        );
        assert!(
            app.sessions.current().input_history.is_empty(),
            "backfill must never push into input_history — that would pollute up-arrow \
             recall with transcript text instead of genuinely-typed prior input (AC-20)"
        );
    }

    // ── panel_demands() chrome accounting (#6675 tester gap 1) ──────────────────

    fn rows_of(demand: PanelDemand) -> u16 {
        match demand {
            PanelDemand::Rows(n) => n,
            other => panic!("expected PanelDemand::Rows, got {other:?}"),
        }
    }

    #[test]
    fn panel_demands_focused_skills_slot_adds_one_chrome_row() {
        let mut app = make_app();
        let unfocused = rows_of(app.panel_demands().demands[0]);
        app.active_panel = Panel::Skills;
        let focused = rows_of(app.panel_demands().demands[0]);
        assert_eq!(
            focused,
            unfocused + 1,
            "focused skills slot must get exactly +1 chrome row for its section header"
        );
    }

    #[test]
    fn panel_demands_focused_memory_slot_adds_one_chrome_row() {
        let mut app = make_app();
        let unfocused = rows_of(app.panel_demands().demands[1]);
        app.active_panel = Panel::Memory;
        let focused = rows_of(app.panel_demands().demands[1]);
        assert_eq!(focused, unfocused + 1);
    }

    #[test]
    fn panel_demands_resources_adds_context_gauge_row() {
        let app = make_app();
        let resources_rows = rows_of(app.panel_demands().demands[2]);
        let widget_only = crate::widgets::resources::desired_height(&app.metrics, &app.theme);
        // +1 for context_gauge (always shown); no compaction has occurred yet, so
        // compaction_badge contributes 0.
        assert_eq!(resources_rows, widget_only + 1);
    }

    #[test]
    fn panel_demands_resources_adds_compaction_badge_row_when_present() {
        let mut app = make_app();
        app.metrics.compaction_last_at_ms = 1;
        let resources_rows = rows_of(app.panel_demands().demands[2]);
        let widget_only = crate::widgets::resources::desired_height(&app.metrics, &app.theme);
        assert_eq!(
            resources_rows,
            widget_only + 2,
            "+1 context_gauge, +1 compaction_badge once a compaction has occurred"
        );
    }

    #[test]
    fn panel_demands_focused_resources_adds_header_on_top_of_gauge_rows() {
        let mut app = make_app();
        let unfocused = rows_of(app.panel_demands().demands[2]);
        app.active_panel = Panel::Resources;
        let focused = rows_of(app.panel_demands().demands[2]);
        assert_eq!(focused, unfocused + 1);
    }

    #[test]
    fn panel_demands_subagents_adds_equalizer_rows_while_busy() {
        let mut app = make_app();
        app.show_equalizer = true;
        let idle = rows_of(app.panel_demands().demands[3]);
        app.sessions
            .current_mut()
            .status
            .set(StatusLane::Turn, "thinking...");
        let busy = rows_of(app.panel_demands().demands[3]);
        assert_eq!(
            busy,
            idle + EQ_PANEL_H,
            "equalizer must add exactly EQ_PANEL_H rows to the subagents demand while the \
             agent is busy"
        );
    }

    #[test]
    fn panel_demands_subagents_no_equalizer_rows_when_show_equalizer_disabled() {
        let mut app = make_app();
        app.show_equalizer = false;
        let idle = rows_of(app.panel_demands().demands[3]);
        app.sessions
            .current_mut()
            .status
            .set(StatusLane::Turn, "thinking...");
        let busy = rows_of(app.panel_demands().demands[3]);
        assert_eq!(busy, idle, "no equalizer rows when the user has hidden it");
    }

    #[test]
    fn panel_demands_collapsed_slot_ignores_content_and_chrome() {
        let mut app = make_app();
        app.toggle_panel_collapse(0);
        assert_eq!(app.panel_demands().demands[0], PanelDemand::Collapsed);
    }

    #[test]
    fn panel_demands_even_mode_forces_all_unpinned_slots_greedy() {
        let mut app = make_app();
        app.panel_sizing = zeph_config::PanelSizingMode::Even;
        app.toggle_panel_collapse(1);
        let demands = app.panel_demands();
        assert_eq!(demands.demands[0], PanelDemand::Greedy);
        assert_eq!(
            demands.demands[1],
            PanelDemand::Collapsed,
            "pins still honored in even mode"
        );
        assert_eq!(demands.demands[2], PanelDemand::Greedy);
        assert_eq!(demands.demands[3], PanelDemand::Greedy);
    }
}
