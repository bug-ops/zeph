---
aliases:
  - TUI Dashboard
  - TUI Interface
  - ratatui Dashboard
tags:
  - sdd
  - spec
  - tui
  - ui
  - contract
created: 2026-04-08
status: approved
related:
  - "[[MOC-specs]]"
  - "[[007-channels/spec]]"
  - "[[026-tui-subagent-management/spec]]"
  - "[[030-tui-slash-autocomplete/spec]]"
  - "[[084-tui-mention-picker/spec]]"
  - "[[068-session-persistence/spec]]"
---

# Spec: TUI Dashboard

> [!info]
> ratatui-based dashboard, spinner rule for all background operations,
> visible status indicators, RenderCache for memory efficiency.

## Sources

### Internal
| File | Contents |
|---|---|
| `crates/zeph-tui/src/app/` | `TuiApp`, panel layout, event loop |
| `crates/zeph-tui/src/channel.rs` | `TuiChannel`, `Channel` trait impl |
| `crates/zeph-tui/src/metrics.rs` | `MetricsCollector`, watch channel |
| `crates/zeph-tui/src/layout.rs` | Panel split logic |
| `crates/zeph-tui/src/command.rs` | `/command` parsing |
| `crates/zeph-tui/src/event.rs` | crossterm event handling, resize |

---

`crates/zeph-tui/` (feature: `tui`) — ratatui-based terminal UI.

## Architecture

```
TuiApp
├── Layout: split into panels (chat, metrics, status bar, plan view)
├── TuiChannel: implements Channel trait, owns stdin/stdout
├── MetricsCollector: Arc<RwLock<>>, updated via watch channel
├── EventLoop: crossterm events → commands → state updates
└── CommandPalette: /commands parsed from chat input
```

## Panel Layout

| Panel | Key | Content |
|---|---|---|
| Chat | (main) | Conversation history, streaming output |
| Metrics | `m` | Token usage, latency, cost, model |
| Plan View | `p` | DAG task graph, task states |
| Security | `s` | Content sanitizer status, quarantine events |
| SubAgents | `a` | Interactive subagent sidebar with j/k navigation and transcript viewer |
| Fleet | `f` | Read-only table of all agent sessions (active/completed/unknown); auto-refreshed by `AgentEvent::FleetSnapshot` (#3884) |
| Task Registry | `/tasks` | Live table of all supervised tasks (see below) |
| Input Separator | (above input) | Input prompt, busy spinner + verb (when busy), interrupt hint (#6649) |
| Status Bar | always | Stable session parameters, streaming tok/s + TTFT, transient critical hints |

Tab cycling order includes SubAgents. See `026-tui-subagent-management/spec.md` for full SubAgents panel spec.

## Side Panel Sizing (#6675)

The four side-panel slots (Skills, Memory, Resources, SubAgents) are sized from their own
content each frame rather than split into equal shares, so a sparse panel doesn't waste space
and a busy one isn't silently clipped.

**Types** (`crates/zeph-tui/src/layout.rs`):
- `PanelDemand` — `Collapsed` (user-pinned to one summary row), `Rows(u16)` (wants exactly
  that many rows), or `Greedy` (wants every row it can get). `Default` is `Greedy`, so four
  `Greedy` demands give every slot the same *total* height the pre-#6675 equal-`Fill(1)`
  split did, and `Collapsed` reproduces the old `Length(1)` collapse behavior exactly. The
  new allocator's remainder placement is top-down, not identical to ratatui's cassowary
  solver (which spreads remainder toward the middle slots) — e.g. for `available=5` the old
  split gives `[1,2,1,1]`, the new one gives `[2,1,1,1]`; totals match, per-slot layout does
  not. See `fit_panel_heights`'s remainder rule below.
- `PanelSizing` — `demands: [PanelDemand; 4]` plus an optional `focus: Option<usize>` slot
  index that receives rounding remainders first under space pressure.
- `AppLayout::compute(area, show_side_panels, input_height, panels: PanelSizing)` resolves
  `panels` into concrete row counts via `fit_panel_heights` and builds each side-column `Rect`
  via direct y-offset arithmetic (not a second `Layout::split` — per-frame-varying `Length`
  constraints are the worst case for ratatui's internal layout cache).

**Allocator** (`fit_panel_heights`): integer max-min fair water-filling, not the ratatui
`Constraint`/cassowary solver (which gives no priority-ordered shrink and unpredictable
over-constrained behavior). Guarantees, upheld for any input including `Rows(u16::MAX)` via
`u32` intermediates:
- `sum(granted) <= available`
- `granted[i] <= demand[i]` for `Rows(n)` — a slot is never given more than it asked for
- `granted[i] >= 1` for every slot whose demand allows it (i.e. `demand != Rows(0)`) once
  `available >= 4` — the floor row is an identity row / mouse hit target / collapse affordance
- monotone non-decreasing in `available` and in each slot's own demand
- never panics

When `available < 4` there's no room for a floor row per slot: rows are handed out top-down,
skipping zero-demand slots, until either budget is exhausted. Surplus beyond total demand is
left as a trailing blank at the bottom of the column — donating it to chat is not
geometrically possible, since chat is a horizontal sibling that already spans the full band
height.

**Measurement — widget-local, never `Rect`-dependent.** Each measured widget exposes a pure
`desired_height(metrics, ...) -> u16` built from the same line-list the widget renders
(`skills`, `memory`, `resources`, the plain SubAgents list, `security`, `plan_view`), so
sizing and rendering can never disagree. `compaction_badge::desired_height` returns `0` when
`compaction_last_at_ms == 0` (no unconditional blank row for an absent badge). A widget's
`desired_height` **must never** be a function of the `Rect` it will be granted — that would
create a layout feedback loop that oscillates frame to frame.

`App::panel_demands()` (`crates/zeph-tui/src/app/state.rs`) composes each widget's
`desired_height` with the chrome `draw_side_panel` layers on top: +1 row when the slot is
focused (section header), +2 rows for the resources slot (`context_gauge` always, plus
`compaction_badge`'s own 0/1 rule), and +`EQ_PANEL_H` for the subagents slot while the
equalizer is showing. A `collapsed_panels` pin overrides content sizing entirely via
`PanelDemand::Collapsed`.

**Greedy vs measured classification**:
- Measured (finite, non-wrapping line lists): skills, memory, resources, the plain (idle)
  subagents list, the security summary, the plan view.
- Greedy (overlays / wrapped / scrollable): Fleet, Durable, Settings, the task registry, and
  the focused-interactive SubAgents view (its live-transcript tail wraps).

`App::subagent_slot_mode()` is the single source of truth for which base-layer view the
SubAgents slot shows this frame (`SubAgentSlotMode::{Interactive, PlanView, Security, List}`)
— it is computed once per frame and consumed by both `panel_demands` (sizing) and
`render_subagents_slot` (rendering), so the two decisions can never disagree. Overlay
activity (Fleet/Durable/Settings/Tasks) is tracked separately and, together with
`Interactive` mode, forces `PanelDemand::Greedy`.

**Overflow indicator.** `widgets::panel::render_lines(frame, area, lines, theme)` is the
shared render primitive for all four measured panels: it renders `area.height - 1` lines
as-is and, when `lines.len() > area.height`, replaces the **last visible row** with a muted
`+N more` (`N` = total lines not shown, including the one the indicator's own row replaced —
not just the truncated tail). One implementation, one snapshot-tested behavior, instead of
four independent truncation strategies. The skills panel's inner skills/MCP split
(`split_two_sections`) applies the same "give the other section a floor row so it can show
its own indicator" principle rather than letting one section's demand starve the other to
zero height.

**`[tui] panel_sizing`** (`zeph_config::PanelSizingMode`, default `auto`): `even` is an
escape hatch that **approximates** the pre-#6675 equal-share split by giving every unpinned
slot a `Greedy` demand instead of measuring content — it reproduces the same *total* split
(see the `PanelDemand::Default` note above for why per-slot remainder placement can differ
from the old cassowary-based `Fill(1)`), and it does **not** revert unrelated bug fixes this
PR made unconditionally, e.g. the resources slot's `compaction_badge` row still sizes to
`compaction_badge::desired_height` (0 or 1) rather than the old unconditional `Length(1)` —
that row-height fix applies in both `auto` and `even` mode. Runtime-togglable via
`/panel_sizing [auto|even]` or the command palette; not persisted back to config.

**Collapse mask reframing.** `collapsed_panels`/`toggle_panel_collapse` remain the user-pin
mechanism unchanged at the API level. `effective_collapsed()` still decides *which content* a
slot renders (single summary row vs. real widget); unpinned (`false`) now means "auto,
content-sized" instead of "equal share" — sizing itself is `panel_demands()`'s job.

## Spinner Rule (NON-NEGOTIABLE)

**Every background or implicit operation must show a visible spinner with a short status message.**

The spinner and verb are rendered in the **input separator row** (above the input composer), appended after the row's existing idle elements:
```
you ▸ {mode hint} {~N tokens} [queue badges] ▸▸▹ {verb} · {interrupt-hint}
```

Where:
- `you ▸` — prompt glyph; mode hint, `~N tokens` context estimate, and queue badges are the row's existing elements, unchanged
- `▸▸▹` — animated breeze spinner (constant 3-cell width; rendered as a static `·` when motion is off)
- `{verb}` — humanized present-continuous status (e.g., `searching · memory`), truncated before the hint under width pressure
- `{interrupt-hint}` — interrupt instruction, `"  ctrl+c to interrupt"` (`INTERRUPT_HINT`, `widgets/input.rs`), shown with its reserved width only while `is_agent_busy()`; background work shows the spinner without it (#7330). `esc` was replaced by `ctrl+c` when #6646/#6653 landed unified Ctrl+C semantics (see "Ctrl+C Interrupt & Double-Press Quit Semantics" below)

Examples of `{verb}`:
- `Searching memory…`
- `Executing tool: shell`
- `Connecting to MCP server…`
- `Indexing repository…`
- `Loading skills…`

Status messages: short, present continuous tense, no punctuation except `…`.

**When idle** (no background operation), the separator row renders exactly as before this change: prompt glyph, mode hint, `~N tokens` estimate, and queue badges — no spinner, no verb, no interrupt hint. The bottom status bar no longer renders the busy spinner/verb segment in any state (#6649).

## TuiChannel Invariants

- `TuiChannel` owns stdin/stdout — **mutually exclusive with ACP stdio transport**
- Enforced at startup: `--tui` + ACP stdio config → startup error
- MCP child process stderr must be suppressed: `McpManager::with_suppress_stderr(true)`
- Streaming output: `send_chunk` appends to current message buffer, `send` finalizes
- Tool events (`send_tool_start`, `send_tool_output`) update the metrics panel, not the chat
- Status clears arrive as a typed `Channel::clear_status` (`StatusUpdate::Clear`), not an empty string; `TuiChannel` overrides it, sending the typed `AgentEvent::ClearStatus` (`AgentEvent::Status("")` no longer clears: it sets an empty label), which clears the turn lane of the status board (`[[007-channels/spec]]` Typed Status Protocol, #6988). The status bar shows the most recently set of 10 per-lane slots (`Turn`, `Background`, `Bootstrap`, `Warmup`, `CodeIndex`, `DeepLink`, `Refresh`, `FileIndex`, `TranscriptLoad`, `ThemeLoad`); a clear hides only its own lane, "agent busy" (Ctrl-C cancel vs quit, the quit hint, stall detection) follows the `Turn` lane and streaming only (`App::is_agent_busy`, via `BoardActivity { Idle, Background, Turn }`), the spinner, status text and animation follow any lane (`App::has_activity`), and a background-only status renders as the Background wave and never as Stalled. External producers address the first six non-turn lanes through `AgentEvent::LaneStatus` (#7016). `AgentEvent::Notice(String)` renders as a System chat line and never collapses. The tool block marker (`AgentEvent::ToolOutput.success`, fed by `TuiChannel::send_tool_output` from the typed `ToolOutputEvent.status`, #7048) is `!ToolStatus::is_failure()`, as is `ToolEvent::Completed.success`, so a non-zero exit renders as failed and exit 0 with stderr output renders as success (`[[006-tools/spec]]`)
- Status producers whose `set` spans an `.await` MUST use `StatusSender::scope()` (RAII guard, clears on every exit path including early return and cancellation); a bare `set` is allowed only where the clear happens in a different call frame (e.g. a spawned task polled in a later turn) or behind a two-call trait (#7040).
- Sub-agent labels (#7024): `ForegroundSubagentStarted` sets the Turn lane; `ForegroundSubagentCompleted` clears it and leaves only the System chat line; `BackgroundSubagentCompleted` never touches any status lane. The completion notifications use `try_send`; a dropped foreground `Completed` is backstopped by the command result `FullMessage`, which `TuiChannel::send` delivers with its bounded awaited send and which clears the Turn lane.

## Metrics Pipeline

```
MetricsCollector (Arc<RwLock<>>)
└── updated via tokio watch channel every turn (not only on extraction)
```

- Token usage, latency, cost per turn — updated after every LLM response
- Source labels: which provider/model handled each turn
- Graph metrics (if `graph-memory`): entity count, edge count, community count
- MCP tools (#7172, #7178, #7182): `MetricsSnapshot.mcp_tools` is a sorted `Arc<[String]>` of the qualified names of every loaded MCP tool (cheap to clone per snapshot); `mcp_tool_count()` is a method derived from it, not a stored field. The TUI tools view and its MCP list read `mcp_tools`, so they list all loaded tools, not only those used in the current turn (`active_mcp_tools`)

## Commands

All `/commands` are parsed from chat input:

```
/exit, /quit       — exit TUI
/clear             — clear conversation
/compact           — force context compaction
/plan <subcommand> — orchestration commands
/graph <subcommand>— graph memory commands
/skills            — list active skills
/models            — list available models
/sec               — show security panel
/tasks             — toggle TaskRegistryWidget (supervised task list)
```

The `compaction:status` palette entry and `TuiCommand::ServerCompactionStatus` are removed: no handler existed (#7372).

## TaskRegistryWidget

`crates/zeph-tui/src/widgets/task_registry.rs` renders a live table of all tasks registered in `TaskSupervisor`:

| Column | Content |
|--------|---------|
| Spinner | Animated spinner when state is `Running` |
| Name | Task name (`Arc<str>`) |
| Origin | Crate that spawned the task |
| State | `Running`, `Aborted`, `Completed`, `Failed` |
| Uptime | Duration since last restart |
| Restarts | Restart count |

- Toggled via `/tasks` command
- Shows a placeholder row when `TaskSupervisor` is unavailable
- Refreshes at the existing 10 fps render interval — no additional timer
- Calls `supervisor.list_tasks()` each frame to populate the table

## RenderCache

`RenderCache` (`crates/zeph-tui/src/render_cache.rs`) caches wrapped/rendered `Line<'static>` vectors per message, keyed by `RenderCacheKey` (content hash × terminal width × display flags).

- `clear()` replaces the entries `Vec` with a new empty `Vec` — releases all cached memory immediately
- `shift(n)` removes the first `n` entries via `drain(0..n)` — used when old messages scroll out of view; avoids re-indexing the full vector
- NEVER use `clear()` as a substitute for `shift()` when the intent is to evict only leading entries — `clear()` throws away all cached renders including still-visible messages

## Embed Backfill Status

When embed backfill is running at startup (TUI mode only), the status bar shows:

```
Backfilling embeddings: {done}/{total} ({pct}%)
```

This is driven by a `tokio::sync::watch` channel from `spawn_embed_backfill()`. The status clears automatically when the channel signals `None` (completion or timeout). No spinner is used — the fraction display is the progress indicator.

## Fleet Panel (#3884, #4354, #4363)

`Panel::Fleet` (feature-gated `tui`) shows a live table of agent sessions tracked in the `agent_sessions` DB table.

| Column | Content |
|--------|---------|
| Session ID | Truncated UUID |
| Kind | `cli`, `tui`, `telegram`, `discord`, `slack` |
| Status | `active`, `completed`, `unknown` |
| Channel | Channel identifier |
| Started | Wall-clock start time |
| Duration | Elapsed wall time |

- Toggled with `f`
- Read-only: no user interaction, no j/k navigation
- Refresh driven by `AgentEvent::FleetSnapshot`; a background tokio interval task polls `list_agent_sessions` every `[fleet] refresh_interval_secs` (default 5) and sends the event
- Session lifecycle: `upsert_agent_session` on start, `update_agent_session_status` on normal or error exit; `reconcile_stale_sessions` marks stale active rows as `unknown` on startup (single atomic UPDATE, no TOCTOU race)
- CLI subcommand `zeph agents fleet` prints the same data as a formatted table

### Config

```toml
[fleet]
refresh_interval_secs = 5  # default; serde(default) — no migration needed
```

### Key Invariants

- `reconcile_stale_sessions` runs once at startup before any session is registered — never after
- Fleet panel is read-only; the user cannot kill or restart sessions from the TUI
- `AgentEvent::FleetSnapshot` carries the full snapshot; the panel renders it directly without querying the DB again

---

## Reasoning Token Tracking (#3904, #4354)

The Metrics panel displays reasoning tokens (thinking blocks) separately from prompt and completion tokens.

| Metric | Description |
|--------|-------------|
| `reasoning_tokens` | Cumulative count of tokens in `<thinking>` blocks for the session |

`MetricsSnapshot::reasoning_tokens` is updated after each LLM response that contains thinking-block parts. Displayed in the Metrics panel alongside prompt/completion/cached token counts.

---

## Terminal Title (#4354)

When running in TUI mode, the terminal title is set to `Zeph — <session_id_short>` using ANSI escape sequences. The title is updated once at TUI startup and reset to the previous title on exit.

---

## Log Fallback to Platform Log Directory

When TUI mode is active with no `logging.file` configured and OTLP is disabled, `tracing_init` automatically adds a file appender using `default_log_file_path()`:

- macOS: `~/Library/Application Support/Zeph/logs/zeph.log`

This prevents logs from being silently discarded when stdout/stderr are suppressed by the TUI renderer.

## Audit Log Redirect in TUI Mode

`AuditLogger::from_config` accepts `tui_mode: bool`. When `destination = stdout` and TUI mode is active, audit output is redirected to the configured audit file path with a startup `WARN`. Audit logs are never silently dropped.

## Per-Frame Clone Elimination

`visible_messages()` returns a borrowed reference (`Cow::Borrowed`) instead of cloning the message list. This eliminates ~20,000 `ChatMessage` clones/sec at 2000-message history, reducing idle CPU usage proportional to history depth.

## Multi-Session `SessionRegistry`

Issue #3164. `SessionRegistry` holds per-session state (chat messages, input composer, scroll offset, render cache, paste state) in typed `SessionSlot` structs, keyed by stable `SlotId(u64)`.

Phase-1 (current): always exactly one slot (`SlotId::FIRST`). All per-session fields that were previously on `App` have been relocated to `SessionSlot`. `App` retains shared state that is not session-specific (`queued_count`, `pending_count`, `subagent_sidebar`).

Phase-2 (future): multi-slot rendering and tab bar.

### `/session` Commands

| Command | Action |
|---------|--------|
| `/session next` | Cycle to the next session slot (phase-1: no-op, shows placeholder) |
| `/session prev` | Cycle to the previous session slot |
| `/session close` | Close the current session slot (phase-1: no-op if only one slot) |

These commands are intercepted by the TUI app before forwarding to the agent. They do NOT reach the agent loop.

### `SessionSlot` Fields

`SessionSlot` owns: `messages`, `scroll_offset`, `render_cache`, `input`, `cursor_position`, `input_mode`, `input_history`, `history_index`, `draft_input`, `paste_state`, `view_target`, `transcript_cache`, `pending_transcript`, `show_splash`, `plan_view_active`, `status` (a per-lane `StatusBoard`).

### Key Invariants (SessionRegistry)

- `SlotId` is assigned once and never reused within a process lifetime
- `/session` commands are intercepted in `App` before the agent; the agent never sees them
- `SessionRegistry::bootstrap()` always creates a slot with `SlotId::FIRST` — the registry is never empty after construction
- NEVER store conversational LLM state in `SessionRegistry` — only UI rendering state belongs here

---

## Compact Paste Indicator

Issue #3054. When the user pastes multi-line content into the TUI input:

- The input widget shows a compact single-line indicator: `[Paste: N lines]` instead of the raw pasted text
- The full pasted content is preserved in `PasteState` and used for submission
- In the chat history, pasted multi-line content is rendered as a collapsible block (collapsed by default, toggleable with a key)

### Key Invariants

- Paste indicator must never truncate or lose content — `PasteState` holds the complete original text
- Collapsible paste blocks in chat history use the standard render cache (`RenderCache`) — not a separate code path
- Single-line pastes are NOT shown as a compact indicator — only multi-line pastes (≥2 newlines) trigger the indicator

---

## Ctrl+R Prompt History Reverse-Search (#4649, #4657, #4678)

`ReverseSearchState` widget adds in-session prompt history reverse-search accessible via
`Ctrl+R` keybinding from TUI Insert mode.

### Behavior

- Scope: in-memory prompt history for the current session only (no cross-session persistence)
- `Ctrl+R`: enter reverse-search mode; input field shows search query, history filtered live
- `Ctrl+R` again: cycle to the next older match
- `Enter`: confirm match, place in input composer, exit reverse-search mode
- `Esc`: exit reverse-search mode without replacing input

### Key Dispatch Order

Key dispatch in TUI Insert mode checks reverse-search **before** slash-autocomplete (invariant C4).
If the user is in reverse-search mode, all keystrokes route to `ReverseSearchState` — slash
autocomplete does not activate.

### Char-Safe Rendering

The reverse-search render uses `floor_char_boundary()` for truncation to prevent panics on
multibyte UTF-8 input (Cyrillic, CJK characters). NEVER truncate at a byte boundary.

### Key Invariants (Ctrl+R)

- Reverse-search scope is single-session, in-memory only — NEVER persist across restarts or share across slots
- Key dispatch MUST check reverse-search before slash-autocomplete (C4 invariant)
- Render truncation MUST use `floor_char_boundary()` — NEVER byte-index truncation
- `Esc` MUST exit without side-effects — NEVER modify the composer input on dismiss

---

## Session Resume Banner and Bounded History Backfill (spec-068 cross-reference)

`specs/068-session-persistence/spec.md` §13 defines `SessionResumeInfo` and `INV-SP-5`/`INV-SP-6` (resume visibility + non-blocking expansion). TUI-specific wiring:

- **Banner rendering:** a new `AgentEvent::ResumeBanner(SessionResumeInfo)` variant (`crates/zeph-tui/src/event.rs`) is emitted once at startup when `is_resume` is true (spec-068 §13.4). It is rendered as a **persistent** line in the header/status area — not a transient `Status` spinner message — since the user must still see it after the first prompt scrolls by. Exact placement (header vs. a dedicated collapsible line above the input) is an implementation choice, not a spec constraint (spec-068 OQ-I).
- **Bounded backfill:** `/history` (and the rebound `session:history`/`SessionBrowser` command, currently dead — see below) hydrates `SessionSlot::messages` via `App::load_history`, but ONLY with the bounded last-N slice already produced by the shared `TranscriptFormatter` (spec-068 §13.6) — never the full reconstructed history. This keeps `App::load_history`'s synchronous push (and `trim_messages`'s `MAX_TUI_MESSAGES=2000` cap) within the render loop's non-blocking contract (`CLAUDE.md` Async & Background Tasks; spec-039).
- **`/history all` non-blocking requirement (INV-SP-6):** MUST NOT synchronously format and push the entire history on the render thread. Format off-thread under a supervised task (`TaskSupervisor`/`BackgroundSupervisor`) and deliver via `AgentEvent`, or paginate (`/history next`). An explicit "this may take a moment" notice MUST precede the operation.
- **Input-history isolation:** the backfill path MUST NOT feed old messages into `input_history` (the readline up-arrow recall, populated at `state.rs:501-505`) — display-only hydration is a distinct code path or flag from the existing input-history-populating call sites in `App::load_history`.
- **Dead-code reactivation:** `App::load_history` (`crates/zeph-tui/src/app/state.rs:476`) and the `SessionBrowser`/`session:history` command (dispatched at `command.rs:343`, currently swallowed by `_ => continue` in `src/tui_bridge.rs:554`) are the intended wiring targets — do not add a parallel renderer.

### Key Invariants (Resume Banner / History Backfill)

- The resume banner is a persistent render, not a transient spinner message — it MUST remain visible after the first prompt (unlike the Spinner Rule below, which is for in-flight operations)
- `/history` backfill MUST bound to last-N before pushing into `SessionSlot::messages` — never push-all-then-trim
- `/history all` MUST run off-thread or paginated — NEVER a synchronous full-history push on the render loop
- Backfilled display messages MUST NOT be written into `input_history`

---

## Thinking Display (#7287)

- `AgentEvent::ThinkingChunk` renders as a dimmed `MessageRole::Thinking` message; it is display-only and never persisted ([[007-channels/spec]])

## Agent-Initiated Shutdown (#7281)

- When the agent branch ends first: `agent.shutdown()` with the forwarders still running, send `AgentEvent::Shutdown` (sets `should_quit`), await the TUI task with a 2 s timeout covering the send (WARN on elapse), then abort the forwarders
- NEVER let the process exit before the terminal is restored, short of that timeout

## Stop Signals in CLI and TUI (#7513, #7522)

On `SIGTERM`, or `SIGHUP` while stdout is a terminal (`src/exit.rs`):

- Once the agent loop runs, it is dropped mid-turn and `Agent::shutdown_session(ShutdownLlmWork::Skip)` saves router state, the session anchor, tool results for unfinished calls and the durable writer; the fleet session ends as `cancelled`. The save has 5 s, part of the release deadline; then MCP servers, tasks and audit entries are released as on any exit. A stop before the agent loop drops the session at once
- A repeated `SIGTERM` ends the process at once, without waiting for the save
- Server modes (ACP, `serve-sessions`, daemon) are not covered here; they drain their own sessions
- `zeph init` records the terminal mode before its first prompt; a signal at a prompt restores it and shows the cursor before the process dies by the signal (Unix)

### Key Invariants (Stop Signals)

- The save MUST NOT make an LLM call
- NEVER let a save outlast its budget: the process must end within the release deadline

## Ctrl+C Interrupt & Double-Press Quit Semantics (#6646)

Unifies `Ctrl+C` in the TUI around the REPL pattern (Python/IPython): `Ctrl+C`
interrupts the running operation immediately; a second `Ctrl+C` at an idle prompt
exits. This replaces two accident-prone bindings — single-press `Ctrl+C` quitting
outright, and `Esc` cancelling the in-flight agent turn.

### Behavior

| Context | Key | Behavior |
|---|---|---|
| Agent **busy** | `Ctrl+C` | Cancel the current turn immediately (`Action::CancelAgent`) — no double-press, no window |
| Agent **idle**, 1st press | `Ctrl+C` | Do NOT quit; arm a quit window and show `Press Ctrl+C again to exit` in the status bar |
| Agent **idle**, 2nd press ≤ window | `Ctrl+C` | Quit (`Effect::Quit`) |
| Agent **idle**, press > window later | `Ctrl+C` | Fresh first press — re-arms window + hint, does not quit |
| Normal mode | `Esc` | No-op (falls to `_ => None`) — no longer cancels the agent |
| Insert mode | `Esc` | Unchanged — Insert→Normal toggle |
| Normal mode | `q` / `/quit` / `TuiCommand::Quit` | Unchanged — immediate `Effect::Quit`; double-press applies to `Ctrl+C` only |

### Time source (tick-based, not wall-clock)

The double-press window is measured on the existing animation clock `App::anim_tick()`
(alias of `wave_tick`, advanced once per 100 ms by the `tui_loop` heartbeat), the same
monotonic tick that `ToastQueue::born_tick` and the splash shimmer already use for TTL.
`CTRL_C_DOUBLE_PRESS_TICKS = 5` ≈ 500 ms at 100 ms/tick. This keeps unit tests
deterministic (advance via `advance_wave_tick()` rather than sleeping) and puts no
`Instant`/`SystemTime` on the key path. The threshold is quantized to ~100 ms — an
accepted tradeoff, consistent with all other TUI animation timing.

### State and dispatch

- One top-level `App` field `pending_quit_tick: Option<u64>` (Ctrl+C is global, not
  per-session); captured on the first idle press.
- The global `Ctrl+C` check stays the FIRST branch of `decode_key` (above every modal),
  branching on the pure `&self` read `is_agent_busy()`: busy → `Action::CancelAgent`,
  idle → the new `Action::RequestQuit`. `decode_key` stays `&self`; window arming happens
  only in `reduce` (INV-R1) and emits no effect for the first press (INV-R2).
- Hint visibility is a pure function `quit_hint_active() = !is_agent_busy() &&
  pending_quit_tick within window`. It auto-expires with no extra plumbing: the
  `EventReader` `AppEvent::Tick` cadence marks the frame dirty (`event.rs`), so the status
  bar repaints while idle and drops the hint once the window lapses. `pending_quit_tick` is
  not reset on expiry — the delta check is self-correcting (like `ToastQueue`).

### Startup Error and Shutdown Interrupt (#7310, #7311)

- A startup error with `--tui` stops the early TUI and restores the terminal before the error is printed
- A cancel during agent shutdown skips the remaining LLM work (trace extraction, session summary, digest); a stale cancel permit from before shutdown is consumed first
- In CLI mode a Ctrl+C press cancels the current operation and a second press within 2 s requests shutdown; later presses cancel again. The handler runs under its own `TaskSupervisor`, so session cancellation does not drop it (#7342)
- At the CLI chat prompt the raw-mode reader reports the key press to the same handler and keeps reading; each press prints "Press Ctrl+C again within 2 s to exit." (also when it cancels a turn, since the reader cannot tell idle from busy)
- Inside `confirm`, `ask_user` and `elicit` a typed Ctrl+C only declines that prompt and the turn goes on. An external SIGINT does not dismiss an open `confirm` or `elicit` prompt
- A shutdown signal ends a pending chat, confirmation or elicitation read, so the process exits without a key press (#7331)

### Key Invariants (Ctrl+C)

- The global `Ctrl+C` branch MUST remain the first check in `decode_key` — modals NEVER swallow `Ctrl+C`; only single-vs-double semantics changed
- Double-press timing MUST use `anim_tick()` — NEVER `Instant::now()`/`SystemTime::now()` on the key/decode path
- Window arming MUST mutate state only in `reduce` (INV-R1); `RequestQuit` MUST perform no I/O (INV-R2, `tui-reducer/spec.md`)
- Agent cancellation MUST stay immediate on a single `Ctrl+C` when busy — the double-press delay applies to quit ONLY, NEVER to cancel
- The quit hint MUST be a transient status-bar segment derived purely from `(pending_quit_tick, anim_tick, is_agent_busy)` — NEVER a separate timer task
- `Esc` retains ONLY its Insert→Normal role — it MUST NEVER cancel an agent turn

---

## Key Invariants

- Metrics updated every turn — not only when a specific event fires
- `TuiChannel` never panics on terminal resize — must handle `Event::Resize`
- All background operations show spinner before starting, clear on completion
- Security panel must show current `ContentSanitizer` state (not just error events)
- No blocking I/O on the TUI render thread — all heavy work offloaded to tokio tasks
- `RenderCache::clear()` must release memory — never retain stale entries after `/clear`
- `RenderCache::shift()` must be used (not `clear()`) when only leading messages are evicted
- When `destination = stdout` audit log conflicts with TUI, redirect to file — never drop silently
- When TUI suppresses stderr with no log file configured, use platform log dir — never discard logs
