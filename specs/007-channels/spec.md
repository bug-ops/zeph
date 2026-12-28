---
aliases:
  - Multi-Channel I/O
  - Channel System
  - AnyChannel
tags:
  - sdd
  - spec
  - channels
  - io
  - contract
created: 2026-04-08
status: approved
related:
  - "[[MOC-specs]]"
  - "[[001-system-invariants/spec#1. Channel Contract]]"
  - "[[011-tui/spec]]"
  - "[[007-channels/007-1-telegram-guest-mode]]"
  - "[[007-channels/007-2-telegram-bot-to-bot]]"
  - "[[007-channels/007-3-telegram-rich-text]]"
  - "[[068-session-persistence/spec]]"
---

# Spec: Multi-Channel I/O

> [!info]
> Channel trait, AnyChannel dispatch, streaming support, feature parity across channels
> (CLI, Telegram, TUI, Discord, Slack); single I/O boundary for all I/O modes.

## Sources

### Internal
| File | Contents |
|---|---|
| `crates/zeph-core/src/channel.rs` | `Channel` trait, `ChannelMessage`, `ChannelError` |
| `crates/zeph-channels/src/any.rs` | `AnyChannel` enum, `dispatch_channel!` macro |
| `crates/zeph-channels/src/telegram_api_ext.rs` | `TelegramApiClient` — raw HTTP wrapper for Bot API 10.0 methods absent from teloxide 0.17 |
| `crates/zeph-tui/src/channel.rs` | `TuiChannel` implementation |

---

`crates/zeph-channels/` — channel implementations and dispatch.

## Channel Trait

```rust
trait Channel: Send {
    async fn recv(&mut self) -> Result<Option<ChannelMessage>, ChannelError>;
    async fn send(&mut self, text: &str) -> Result<(), ChannelError>;
    async fn send_chunk(&mut self, chunk: &str) -> Result<(), ChannelError>;
    async fn send_typing(&mut self) -> Result<(), ChannelError>;
    async fn send_status(&mut self, text: &StatusText) -> Result<(), ChannelError>;
    async fn send_tool_start(&mut self, event: ToolStartEvent<'_>) -> Result<(), ChannelError>;
    async fn send_tool_output(&mut self, event: ToolOutputEvent<'_>) -> Result<(), ChannelError>;
    fn supports_exit(&self) -> bool;
    // + additional methods for metadata, context, etc.
}
```

- `&mut self` — stateful, owned by Agent, single concurrent user
- Native Edition 2024 async — no `async-trait` macro
- `recv()` returns `None` on clean disconnect (EOF / user exit)
- `supports_exit()`: `false` for persistent channels (Telegram — server keeps running), `true` for ephemeral (CLI)

## AnyChannel Enum

```rust
pub enum AnyChannel {
    Cli(CliChannel),
    JsonCli(JsonCliChannel),
    Telegram(TelegramChannel),
    #[cfg(feature = "discord")] Discord(DiscordChannel),
    #[cfg(feature = "slack")]   Slack(SlackChannel),
}
```

`TuiChannel` is **not** an `AnyChannel` variant — it implements `Channel` directly
(`crates/zeph-tui/src/channel.rs`) and is used standalone in TUI mode, since TUI and the
multi-channel dispatch path are mutually exclusive session modes (see
[[001-system-invariants/spec#10. Concurrency & Safety Contract]]).

- Macro dispatch: `dispatch_channel!(self, method, args...)`
- **Only place** where multi-channel dispatch happens — no other dyn dispatch for channels
- New channels: add variant + `#[cfg(feature = "...")]` + macro dispatch entry

## Implementations

| Channel | Transport | Notes |
|---|---|---|
| `CliChannel` | stdin/stdout | Streaming via `send_chunk`; supports `/exit` |
| `TelegramChannel` | teloxide (Bot API) | Streaming via message edits; persistent (no exit) |
| `DiscordChannel` | discord HTTP | Optional (`discord` feature) |
| `SlackChannel` | Slack Events API | Optional (`slack` feature) |
| `TuiChannel` | ratatui/crossterm | TUI dashboard; owns stdin/stdout — conflicts with ACP stdio |

## Streaming Protocol

1. `send_typing()` — show typing indicator before LLM starts
2. `send_chunk(chunk)` — stream tokens as they arrive from LLM
3. `send(final_text)` — replace / finalize the streamed message
4. `send_tool_start(event)` — notify channel that tool execution begins
5. `send_tool_output(event)` — deliver tool result to channel

## Telegram Streaming Interval

Issue #3727. `crates/zeph-channels/src/telegram.rs`, `crates/zeph-config/src/telegram.rs`.

Zeph batches LLM streaming chunks and sends them as `editMessageText` calls on a
configurable interval. The interval controls how frequently the Telegram client
sees partial responses.

### Config

```toml
[telegram]
# Interval between streaming edits in milliseconds. Default: 3000.
# Bot API 10.0 improved client-side rendering may allow shorter values.
stream_interval_ms = 3000
```

### Behavior

- `TelegramChannel::should_send_update()` compares elapsed time since the last
  edit against `stream_interval_ms` loaded from `TelegramConfig`.
- Default (`3000`) preserves pre-10.0 behavior exactly.
- Lower values increase API call frequency; operators must stay within Telegram
  rate limits (currently 20 edits/minute per chat).

### Key Invariants

- Default of 3000 ms MUST be preserved when the field is absent from config
- `stream_interval_ms` applies to regular message streaming only; guest mode
  uses single-shot `answerGuestQuery` regardless of this setting (see
  [[007-channels/007-1-telegram-guest-mode]])

## Key Invariants

- Channel is always owned by the Agent — never shared via `Arc`
- `TuiChannel` and ACP stdio transport are **mutually exclusive** — both own stdin/stdout; enforced at startup
- Telegram channel must handle Telegram rate limits internally — agent loop must not see rate-limit errors as fatal
- MCP child process stderr must be suppressed when using `TuiChannel`
- `send_chunk` and `send` both must be implemented — streaming fallback is not acceptable for CLI

---

## Session Resume Banner — Channel Parity (spec-068 cross-reference)

`specs/068-session-persistence/spec.md` §13 defines `INV-SP-5`: on resume of a non-empty prior conversation-session, a channel that owns its own display buffer MUST render a "Resuming session" banner and expose `/history`. This is a **conditional** invariant, not a universal one — apply the per-channel classification below.

| Channel | Owns display buffer? | Resume banner (INV-SP-5) |
|---|---|---|
| `CliChannel` | Yes — stdout is the only transcript surface | MUST render (prints one line at startup) |
| `TuiChannel` | Yes — `SessionSlot::messages` is the only transcript surface | MUST render (`AgentEvent::ResumeBanner`) |
| `TelegramChannel` | No — the Telegram client renders server-side scrollback | Exempt — MUST NOT render |
| `DiscordChannel` | No — same as Telegram | Exempt — MUST NOT render |
| `SlackChannel` | No — same as Telegram | Exempt — MUST NOT render |
| ACP/IDE-embedding (`zeph-acp`; not an `AnyChannel` variant) | Ambiguous — the IDE client typically owns transcript persistence | Exempt in v1 (treated like chat), an explicit decision rather than a silent omission — see `specs/068-session-persistence/spec.md` §13.8. Revisit in v2 alongside the DR-2 interrupted-detection follow-up. |

`/history` (the on-demand expand command, `zeph-commands`) remains available as a manual command on every channel, including the exempt ones — only the automatic startup banner is scoped by this table. A chat channel invoking `/history all` MUST chunk its output to the channel's message-size limit (e.g. Telegram's 4096-character limit) rather than dropping or erroring — see spec-068 §13.6.

### Key Invariant

- Any new `Channel`/session-resume code path MUST classify itself in the table above before shipping — an unspecified channel's resume-banner behavior is not acceptable, mirroring the "no method may fall through" discipline in Channel Feature Parity below.

---

## Channel Feature Parity

Epic #1978. `crates/zeph-channels/`, `crates/zeph-core/src/channel.rs`.

> [!note] `AppChannel` correction — 2026-07 audit
> This section previously referred to a type named `AppChannel` as the TUI's forwarding target.
> No such type exists. `TuiChannel` (`crates/zeph-tui/src/channel.rs`) implements the `Channel`
> trait directly and is used standalone in TUI mode — it is not a variant of `AnyChannel`
> (`crates/zeph-channels/src/any.rs`, whose real variants are `Cli`, `JsonCli`, `Telegram`, and
> the feature-gated `Discord`/`Slack`). "Forward every method" below applies to both dispatch
> surfaces independently. Also note: the `Channel` trait has grown well beyond 16 methods since
> this section was written (confirmed ~25 in `crates/zeph-core/src/channel.rs`) — the exact
> current count and the "Methods That Must Be Forwarded" list need a full re-audit, not corrected
> in this pass.

### Overview

Channel feature parity ensures all `AnyChannel` variants and `TuiChannel` forward every method defined in the `Channel` trait. Previously, four methods fell through to no-op trait defaults in some dispatch paths, silently dropping events. The parity initiative enforces full method forwarding and behavioral consistency across channels.

### Methods That Must Be Forwarded

The `Channel` trait defined 16 methods at the time this section was written (see the note above — the current count is higher). All must be explicitly dispatched in `AnyChannel` and `TuiChannel`:

Previously dropped (CHAN-01 fix):
- `send_thinking_chunk` — streams extended thinking tokens
- `send_stop_hint` — signals LLM stop reason to channel
- `send_usage` — delivers token usage stats (`TokenUsage`) and the cumulative session cost (`Cents`, #7192) to channel
- `send_tool_start` — notifies channel of tool execution start

These four now have explicit dispatch in `AnyChannel` and `TuiChannel`, matching the existing dispatch for `send`, `send_chunk`, `send_typing`, `send_status`, `send_tool_output`, `recv`, `supports_exit`, and others.

### Timeout Consistency (CHAN-02)

All channel `confirm()` implementations must deny after 30 seconds (matching Telegram behavior). Previously, Discord and Slack `confirm()` blocked indefinitely. Shared `CONFIRM_TIMEOUT` constant (30s) defined in `zeph-channels` crate; all three implementations reference it.

### Discord Slash Commands (CHAN-05)

Discord channel registers slash commands (`/reset`, `/skills`, `/agent`) at startup via fire-and-forget background task. Uses `PUT /applications/{id}/commands` (idempotent). Failure is non-fatal.

### Channel Capability Matrix

| Method | CLI | Telegram | Discord | Slack | TUI |
|---|---|---|---|---|---|
| `send` | Full | Full | Full | Full | Full |
| `send_chunk` | Streaming | Batched (1s/512B debounce) | Supported | Supported | Full |
| `send_typing` | No-op | Bot typing indicator | No-op | No-op | Spinner |
| `send_status` | Inline text | No-op | No-op | No-op | Status bar |
| `send_tool_start` | Forwarded | Forwarded | Forwarded | Forwarded | Spinner |
| `send_tool_output` | Forwarded | Forwarded | Forwarded | Forwarded | Forwarded |
| `send_thinking_chunk` | Forwarded | Forwarded | Forwarded | Forwarded | Forwarded |
| `confirm` | Interactive | Inline button (30s timeout) | Slash cmd (30s timeout) | Interactive (30s timeout) | Dialog |

### Key Invariants

- `AnyChannel` `dispatch_channel!` macro must include ALL `Channel` trait methods — no method may fall through to a default
- `CONFIRM_TIMEOUT` (30s) is the canonical timeout for all channel `confirm()` implementations — never hardcode different values per channel
- Discord slash command registration is fire-and-forget — startup must not fail if registration fails
- `send_thinking_chunk` must be forwarded even if the channel renders it as a no-op — the event must reach the channel impl
- NEVER add a new `Channel` trait method without updating `AnyChannel`, `TuiChannel`, and all channel implementations
- Behavioral differences between channels (e.g. Telegram batching) are acceptable — method dropping is not

---

## Thinking Display (#7287)

- `Channel::send_thinking_chunk` receives text that is already filtered and redacted; implementers may ignore it. Delivery is per response, not per token
- One forwarding point in the tier loop: for a text reply after response verification passes, for a tool-use reply before the tool content is handled; skipped on a durable replayed turn
- The text passes the response verifier and the exfiltration guard, then `maybe_redact`. Blocked thinking is dropped with a `warn`, the turn continues, and no security event, metric or trajectory signal is raised (those describe replies only)
- Outputs: JSON CLI `thinking_chunk` ([[047-cli-modes/spec]]), TUI dimmed thinking message ([[011-tui/spec]]), ACP's existing mapping. CLI, Telegram, Discord, Slack, A2A and `serve` are no-ops
- A send failure is a `warn`, never a turn failure
- NEVER forward redacted thinking or thinking signatures to a channel, and NEVER persist or replay the display text

---

## CLI Interrupt (#7404)

- In the interactive CLI, `Ctrl+C` cancels the current turn; a second press within `INTERRUPT_EXIT_WINDOW` (2 s) requests shutdown (`handle_ctrl_c`, `src/agent_setup.rs`). The raw-mode prompt raises no `SIGINT`, so `CliChannel` reports the press through `with_interrupt_signal`
- `Ctrl+C` inside `confirm`, `ask_user` or `elicit` declines that prompt and does not notify the agent
- TUI key semantics are in [[011-tui/spec]]

---

## Telegram TLS Provider

- `TelegramChannel::new` panics when no process-default rustls `CryptoProvider` is installed, because teloxide's HTTP client ships without one. The `zeph` binary installs one at startup; a library user of `zeph-channels` MUST install one first

---

## TelegramApiClient — Raw HTTP Wrapper (Bot API 10.0)

Issue #3728. `crates/zeph-channels/src/telegram_api_ext.rs`.

`teloxide` 0.17 does not expose methods introduced in Bot API 10.0. `TelegramApiClient`
is a thin `reqwest`-based raw HTTP client that covers these gap methods.

### Covered methods

| Method | Description |
|--------|-------------|
| `answer_guest_query(query_id, text, parse_mode)` | Respond to a `guest_message` update |
| `get_managed_bot_access_settings()` | Read current `BotAccessSettings` |
| `set_managed_bot_access_settings(settings)` | Enable/disable bot-to-bot messaging |
| `delete_message_reaction(chat_id, message_id)` | Remove a bot's reaction |
| `delete_all_message_reactions(chat_id, message_id)` | Remove all reactions from a message |

### Design invariants

- Bot token is redacted in `Debug` output and stripped from `reqwest` errors via `.without_url()`
- All API calls share a single `#[tracing::instrument]` on the `post()` helper
- `TelegramApiClient` is injected into `TelegramChannel` at construction; callers do not
  instantiate it directly
- The `reqwest::Client` is constructed with a 30-second request timeout (`REQUEST_TIMEOUT`) in both
  `TelegramApiClient::new()` and `with_base_url()` (#3780); a client without a timeout violates the
  project's Await Discipline rule

### Key Invariants

- NEVER expose the bot token in `Debug`, `Display`, or log output
- All methods must go through the shared `post()` helper — no ad-hoc `reqwest::Client` calls
- New Bot API 10.0 methods that require raw HTTP must be added here, not as teloxide patches
- `TelegramApiClient` MUST set a `REQUEST_TIMEOUT` (30 s) on the `reqwest::Client` at construction — never create an unbounded client

---

## Telegram Listener Startup (#7312)

- The listener calls `getMe` before polling; a rejected token stops it with one ERROR and `recv()` returns `ChannelError::Telegram`. Other failures retry with 2 s to 60 s backoff. `start()` stays synchronous and performs no network call
- The Guest Mode proxy forwards only end-to-end headers in both directions (no `Host`, `Content-Length`, `Connection` or other hop-by-hop headers), to the bot's configured API URL
- NEVER restart the listener after `InvalidToken`

---

## Telegram Reaction Moderation Tools (#3770)

Issue #3731. `crates/zeph-channels/src/telegram_moderation.rs`, `crates/zeph-tools/src/moderation.rs`.

Two new tools allow group admins to remove reactions via the Telegram Bot API 10.0:

| Tool | Description |
|---|---|
| `telegram_delete_reaction` | Delete the bot's own reaction on a specific message |
| `telegram_delete_all_reactions` | Delete all reactions on a specific message |

### Design

- `ReactionModerationBackend` trait lives in `zeph-tools` to avoid circular dependencies
- `TelegramModerationBackend` in `zeph-channels` implements the trait and enforces an admin check
- Admin status is verified via `bot_is_admin()` (calls `get_chat_member` + `get_me`) before every mutation
- If `getMe` fails at startup, the executor is not wired and a `WARN` is logged (graceful degradation)
- Reaction field is validated: non-empty, at most 10 characters
- `ClaimSource::Moderation` variant; `requires_confirmation = true`

### Key Invariants

- Mutation tools (`telegram_delete_reaction`, `telegram_delete_all_reactions`) MUST verify bot is chat admin before executing
- `requires_confirmation = true` — the agent must ask before removing reactions
- If bot admin check fails at startup, tools MUST be absent from the executor (not wired) — never silently no-op at call time
- Reaction strings MUST be validated (non-empty, ≤ 10 chars) before forwarding to the API

---

## Telegram Bot API 10.0/10.1/10.2 Extensions

Sub-specs for Telegram Bot API 10.x features live in this directory:

| Spec | Feature | Issue |
|------|---------|-------|
| [[007-channels/007-1-telegram-guest-mode]] | Guest Mode — `answerGuestQuery`, `guest_message` update handling, access control | #3729 |
| [[007-channels/007-2-telegram-bot-to-bot]] | Bot-to-Bot communication — `setManagedBotAccessSettings`, loop prevention, `allowed_bots` | #3730 |
| [[007-channels/007-3-telegram-rich-text]] | Rich-Text Formatting (Bot API 10.1/10.2) — guest-mode escaping fix, multi-line/expandable blockquote, MarkdownV2-markup roadmap for spoiler/underline/custom emoji, `sendRichMessage` Phase 3 epic | #6541 |

The `stream_interval_ms` config field (issue #3727) is documented in the
[Telegram Streaming Interval](#telegram-streaming-interval) section above.

---

## Implementation Fixes (v0.21–v0.22)

### Telegram `chat_id` Authorization (commit #4403)

`TelegramChannel::confirm()` now enforces the `chat_id` authorization loop correctly.
Previously, the authorization check could be bypassed if the reply came from a different
chat. The fix ensures that all replies are validated against the originating `chat_id`
before the confirmation result is accepted.

### Discord / Slack JoinHandle Tracking (commit #4501)

`DiscordChannel` and `SlackChannel` now track their background task `JoinHandle`s
in `LifecycleState`. Previously, the gateway task and Slack event server task were spawned
without tracking, creating silent orphan tasks on shutdown.

### StreamingBuffer (commit #4398)

A shared `StreamingBuffer` abstraction was extracted from channel-specific code. Discord
and Slack adapters now use the shared buffer for streaming chunk accumulation. Stub
`elicit()` methods were added to Discord and Slack channels for future elicitation support.

### Fail-Closed Allowlist Gate — Discord/Slack Parity (#6502, #6472, #6498)

`TelegramChannel::start()` already refused to start with an empty allowed-users list.
Discord (`allowed_user_ids`/`allowed_role_ids`) and Slack (`allowed_user_ids`) had no
equivalent check: `DiscordChannel::new` and `SlackChannel::new`/`new_with_supervisor`
started successfully with an empty allowlist and silently accepted messages from any
sender — a fail-open default. Slack's recv-time filter in `slack/events.rs` (the actual
per-message enforcement point, since `SlackChannel::recv`/`try_recv` do not re-check the
allowlist) was a separate hand-rolled fail-open check with the same gap.

A new `zeph_channels::auth` module centralizes both responsibilities so a future channel
adapter cannot silently diverge from the fail-closed policy:

- `require_configured_allowlist` — the **startup gate**, called before any listener is
  spawned or network call made; refuses to start when every relevant allowlist is empty
- `is_identity_allowed` / `all_lists_empty` — the **per-message check**, reused by every
  adapter's `is_authorized` path and by `ConfirmLoop::confirm_accepts`

An empty list is treated as "unrestricted" only inside the per-message check, which is
safe *only* because the startup gate guarantees the list is never actually empty at call
time in a correctly constructed adapter — the two must not be used independently.

The `--init` wizard's Discord and Slack steps now prompt for an allowlist, mirroring
Telegram's existing prompt, so a freshly initialized config is startable under the new
fail-closed check.

#### Key Invariants

- Discord and Slack MUST refuse to start (fail closed) when their identity allowlist(s)
  are entirely empty — mirroring Telegram's pre-existing policy; NEVER silently run open
- Discord and Slack MUST share one authorization primitive
  (`zeph_channels::auth`) for both the startup gate and the per-message check — no adapter
  may hand-roll its own allowlist check
- Telegram authorizes through `TelegramAllowlist` (fail-closed, keyed on the numeric `from.id`):
  the id allowlist is checked first; a username in the legacy `allowed_users`/`allowed_bots` list
  is only a fallback and logs a WARN (once per sender id per process); an empty allowlist NEVER
  means "allow all"; `bot_to_bot = true` requires a non-empty bot list (`allowed_bot_ids` or
  `allowed_bots`) or startup fails (#7036)
- Breaking-but-safe: existing Discord/Slack configs with an empty allowlist fail to start
  until an allowlist is configured; there is no opt-out config field

### Discord API 429 Rate-Limit Retry (#4746)

`DiscordChannel` now handles HTTP 429 responses from the Discord API by reading the
`Retry-After` header and retrying the request after the specified delay. Previously,
HTTP 429 responses were propagated as `ChannelError::Send` and the message was dropped.

#### Key Invariants

- On HTTP 429, the channel MUST wait `Retry-After` seconds before retrying — never drop the message
- If `Retry-After` is absent or unparseable, fall back to a fixed 1-second delay
- Retry applies to `send()` and `send_chunk()` only — `send_typing()` is non-critical and may be dropped on 429

### Retry-After Clamp (#6516, #6496)

`crates/zeph-channels/src/common/http_retry.rs`'s `send_with_retry` is the shared 429-retry
dispatch path used by Discord, Slack, and Telegram alike. `f64::min` only guards against `NaN`,
not negative values, so a malicious or misbehaving upstream 429 response with a negative or
non-finite (`NaN`/`±inf`) `Retry-After` header or JSON body value reached
`Duration::from_secs_f64` unclamped — which panics on such inputs, crashing the shared dispatch
path for all three channels.

`valid_retry_secs()` filters out non-finite and negative values from both the header and body
sources, before the existing header → body → 1 s-default fallback and `MAX_RETRY_SECS` clamp —
treating a hostile/malformed value exactly like an absent or unparseable one.

#### Key Invariants

- A `Retry-After` value (header or JSON body) MUST be validated finite and non-negative before
  reaching `Duration::from_secs_f64` — an unclamped hostile value panics the shared dispatch path
- A negative, `NaN`, or infinite `Retry-After` value MUST be treated the same as an absent or
  unparseable one — fall through to the next source, then the 1 s default
- This validation applies uniformly to Discord, Slack, and Telegram, since all three share
  `send_with_retry`

### MAX_RETRY_SECS Compile-Time Bound (#6703, #6517)

`send_with_retry` clamps every resolved delay to `MAX_RETRY_SECS` (currently `60.0`) via
`delay_secs.min(MAX_RETRY_SECS)` before it reaches `Duration::from_secs_f64`. The clamp itself
guarantees nothing about `MAX_RETRY_SECS` staying finite, non-negative, and `Duration`-safe — a
future edit to the constant (e.g. `f64::MAX`, the idiomatic-looking way to "disable the cap")
would silently reintroduce the panic that the Retry-After Clamp fix above closed for the
Retry-After *input* side. A `const _: () = assert!(...)` compile-time check in `http_retry.rs`
now bounds `MAX_RETRY_SECS` to `[0.0, 3600.0]` (finite, non-negative, at most one hour).

#### Key Invariants

- `MAX_RETRY_SECS` MUST stay finite, non-negative, and `<= 3600.0` — enforced by a
  `const _: () = assert!(...)` in `crates/zeph-channels/src/common/http_retry.rs`, so any future
  edit violating the bound fails the build instead of panicking at runtime inside
  `send_with_retry`
- The compile-time guard is independent of, and complementary to, the runtime
  `valid_retry_secs()` validation above — one bounds the constant, the other bounds the input

---

## Typed Status Protocol (#6988, #7002)

The empty-string convention for clearing a status indicator is replaced by an explicit, validated protocol (`zeph_llm::status`).

- `StatusText` is a non-empty, non-whitespace newtype over `Cow<'static, str>` (`StatusText::new -> Option<Self>`, `as_str`, `into_string`, `Display`). An empty status is unrepresentable, so a producer can no longer clear the indicator by accident.
- `StatusUpdate { Set(StatusText), Clear }` lives in `zeph_llm::status` and is re-exported from `zeph_llm::provider`. `StatusSource` is a closed enum (`Provider`, `Mcp`, `Index`, `Memory`, `Stt`, `Worktree`, `Agent`), one variant per wiring point.
- Background lane: `status_channel(source) -> (StatusSender, StatusReceiver)` over a `tokio::sync::watch` channel holding a private `Board { entry: Option<StatusEntry { source, text }>, armed }`, where `armed` is a bitset with one bit per `StatusSource`. It is bounded and latest-wins: intermediate updates collapse. `StatusSender::set(text)` / `clear()` return `Result<(), StatusClosed>` (`Err` once the receiver is dropped; implemented with `send_if_modified` plus `is_closed()`, never `send`). `set` with empty text is a traced no-op that still reports closure. `set` arms the caller's source. `clear()` is clear-if-armed: it is honored only when the caller's source has an outstanding `set`; it then disarms that source and empties the slot whatever source wrote the current text (a provider retry status nested inside a memory or sidequest operation is cleared by its owner). A clear from an unarmed source is ignored and does not notify. `StatusSender::with_source` re-labels a clone at wiring. `StatusReceiver::next()` yields `Some(StatusUpdate)` and returns `None` once every sender is dropped. The former `StatusTx` unbounded alias is removed.
- Agent-turn lane: `Channel::send_status(&StatusText)` / `clear_status()` write the TUI `Turn` lane of a per-lane status board (`[[011-tui/spec]]`). A clear hides only its own lane: a turn-lane clear no longer hides a still-active background, warm-up, index or refresh status. Clear-if-armed applies to the background `StatusSender` lane only.
- Notice lane (#7016): `StatusSender::notice(text)` queues a one-shot message on a bounded (16) `mpsc` queue that never collapses; a full queue drops the newest notice with a `warn` log. `StatusReceiver::next_event() -> Option<StatusEvent>` (`Update(StatusUpdate)` | `Notice(StatusText)`) delivers notices before status updates and returns `None` once senders are gone and both the queue and the last update are drained. `StatusReceiver::next()` keeps its signature and skips notices. The TUI forwarder renders a notice as a System chat line (`AgentEvent::Notice`); the CLI forwarder prints `[notice] ..` to stderr. MCP OAuth URLs go through `notice` (plus the `warn` log), and the status line carries only `Waiting for OAuth: {server}`, so concurrent handshakes keep every URL.
- Urgent notice lane (#7023): `StatusSender::urgent_notice(text)` uses a second bounded (16) `mpsc` queue with the same drop-with-warn policy. `next_event` drains it first (`select! { biased; urgent, notices, update }`) and returns `None` only when both queues are drained and the status channel is closed. Both queues yield `StatusEvent::Notice`, so consumers are unchanged. MCP OAuth URLs (`announce_oauth_url`) use `urgent_notice`, so a burst of ordinary notices cannot drop them.
- `zeph_core::channel` re-exports `StatusText` and `StatusUpdate` so channel adapters need no direct `zeph-llm` dependency. Producers are labelled at wiring: provider (bootstrap), MCP, index, memory (hebbian), worktree and STT in `src/agent_setup.rs`; agent internals share `StatusSource::Agent`.
- `Channel::send_status` takes `&StatusText` (exception in `[[001-system-invariants/spec]]`); the default is a no-op. The default `clear_status` is `Ok(())` and no longer delegates to `send_status("")`. `send_status_best_effort(&str)` keeps `&str`: it parses once; empty text logs at debug and sends nothing. `AnyChannel`, `AppChannel` and `GatewayChannel<C>` forward all status methods explicitly. Telegram, Slack and Discord drop their `clear_status` overrides (the default no-op suffices); `TuiChannel::send_status` sends `AgentEvent::Status(String)` (unchanged event) and its `clear_status` the typed `AgentEvent::ClearStatus`.
- Loopback/serve: `LoopbackEvent::Status(StatusUpdate)` is not serialized and carries a typed clear; the loopback channel overrides `clear_status` to send `Clear`. ACP maps `Clear` to no client update; daemon ignores it. `StatusSink` keeps `&str` and parses in the sink implementations.
- **Wire output is unchanged**: `json_cli` overrides `clear_status` to emit `Status { message: "" }`; ACP still sends NO client update on clear; the CLI stderr forwarder prints nothing on `Clear` (`[[047-cli-modes/spec]]`).
- `json_cli` emits `queue: N` only when the depth differs from the last emitted value (initially 0), so commands that do not change the queue produce no event (#6945). Core still reports the count after every command.
- Status is replaceable state (latest-wins, collapses). A one-shot notice (OAuth URL, skipped-skill warning, ingest injection warning) must also go through a non-collapsing path: the status notice queue, a `tracing` warning, or `Channel::send_notice` where a channel exists. MCP OAuth URLs are logged at `warn` and sent through `StatusSender::notice` (`announce_oauth_url`); skill load errors are logged per skill by the registry and the status line carries only a one-line summary.
- Status scope: `StatusSender::scope(text) -> StatusScope` shows `text` until the guard drops (`StatusScope::update` replaces the text); the drop is a clear-if-armed. Providers (router fallbacks, retry backoff, Cocoon, Gonka), MCP connect/retry, the index progress forwarder and the task-goal/subgoal extraction tasks hold a scope for the duration of their work; tool-allowlist warnings, skipped-skill and worktree-sweep summaries and index completion are `notice`s.
- TUI event routing (#7016): `AgentEvent::Status` / `ClearStatus` are written by `TuiChannel` (turn lane) and by the rollback status in `forward_tool_events_to_tui` (also turn lane). Every other producer uses `AgentEvent::LaneStatus { lane: ProducerLane, update: LaneUpdate }` with the closed lanes `Background` (`forward_status_to_tui`), `Bootstrap` (startup and the runner `tui_status!` macros), `Warmup` (model warm-up and embedding backfill), `CodeIndex`, `DeepLink`, `Refresh` (fleet and durable polls).
- Tests: a nested provider status is cleared by its owner; a clear from an unarmed source does not notify; a repeated clear is a no-op; a source re-arms after clear; updates collapse to the latest; `Err` when the receiver is dropped; the receiver ends when senders drop; empty/whitespace-only text is rejected; notices never collapse and precede updates, a full notice queue drops without error, `next()` skips notices; a turn-lane clear keeps an active background status visible; two concurrent OAuth URLs both stay deliverable; the `json_cli` wire pin; the ACP "no client update on clear" pin.

### Key Invariants

- NEVER clear a status by sending an empty `Set`; empty text is unrepresentable (`StatusText`). Use `StatusUpdate::Clear` / `clear_status`
- NEVER add a status-related `Channel` method without forwarding it in `AnyChannel`, `AppChannel` and `GatewayChannel`
- NEVER claim clear-if-armed across status lanes; it holds for the background `StatusSender` lane only. A clear on any other lane hides only that lane
- NEVER deliver a load-bearing notice only through the status lane; status collapses. Use `StatusSender::notice`
- NEVER leave a status `set` without a clear on every exit path: use `StatusSender::scope(text)` (a `#[must_use]` RAII guard that clears on drop, also on early return and cancellation) for work with a duration, or `notice` for a one-shot result or warning
- NEVER write a status through `AgentEvent::Status` / `ClearStatus` from a non-turn producer; use `AgentEvent::LaneStatus` with its `ProducerLane`
- NEVER add an unbounded status channel; background status goes through `status_channel`

## `ask_user` and `ConfirmLoop::run_reply` (#6912, spec 090)

- `Channel::ask_user(AskUserRequest) -> AskUserOutcome` is one defaulted trait method (decline); `AnyChannel`, `AppChannel` and `GatewayChannel` forward it. The agent owns the deadline; a channel applies none and its future is cancel-safe.
- `ConfirmLoop::run_reply(prompt)` returns the next in-scope reply (`ReplyOutcome::{Text, Closed}`) with no deadline; `run_confirm` is `timeout(CONFIRM_TIMEOUT, ..)` around sending the prompt and waiting for the reply, with the unchanged spec-007 semantics.
- A confirmation prompt is sent with `ConfirmLoop::confirm_send_literal`, so the service parses no markup that could hide or rewrite a part of the quoted command: Telegram without a parse mode, Discord and Slack in code blocks (Slack also escapes `& < >`). A Telegram guest context cannot show a question, so `confirm` declines at once. NEVER send a confirmation prompt through a Markdown conversion. The method is required, a breaking change for out-of-tree adapters
- Bot adapters (Telegram, Discord, Slack) share one flow: fixed header first, numbered options, `cancel` as an instruction line, `cancel`/`/cancel`/registered slash command/Telegram-local `/start` `/reset` `/skills` cancel, an invalid reply re-prompts. Replies must come from the chat or channel of the question; Telegram ignores bot senders and declines in guest context. Prompts are escaped per platform (Discord mentions and links, Slack `& < >`, Telegram links).
- CLI TTY reads with the yieldable line editor under the stdin coordinator, released only when the blocking read has returned; piped stdin declines. TUI reuses the elicitation dialog; Esc cancels only the question.
- NEVER render model text above the fixed `ASK_USER_HEADER`; NEVER accept an answer from another channel or a bot.
- `Channel::ask_user_support() -> AskUserSupport { Interactive, Unavailable }` is a second defaulted trait method (default `Unavailable`; PR #7148, a breaking addition for out-of-tree channels). CLI (TTY), TUI, Discord and Slack return `Interactive`, Telegram `Unavailable` in guest context, and `AnyChannel`/`AppChannel`/`GatewayChannel` forward it. The tool is offered only on user turns of an interactive channel (spec 090 FR-011).
- Confirmations (PR #7130, #7140): Telegram ignores bot senders; Discord and Slack accept a reply only from the channel of the prompt. `ConfirmLoop::run_confirm` defers messages it does not accept (out of scope or not a reply) in the `Inbox` without resetting the deadline and returns them to the agent after the confirmation ends, instead of dropping them (breaking: the `ConfirmLoop::confirm_receiver` type changed). Discord and Slack neutralize model-authored mentions in outgoing text. Discord `send_message` returns `DiscordRestError`, and Discord REST bodies are read with a 1 MiB cap.
