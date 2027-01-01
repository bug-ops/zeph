# zeph serve — Persistent Agent Service

`zeph serve-sessions` runs Zeph as a long-lived process exposing durable [conversation
sessions](session-persistence.md) over an HTTP/SSE API — create sessions, stream responses, and
manage them remotely without an interactive terminal.

> **Naming note**: the command is `zeph serve-sessions`, not the bare `zeph serve` you might
> expect. `zeph serve` already names the [scheduler's foreground daemon](daemon.md) — both
> features can be enabled in the same build, so a second command claiming the same name wasn't
> viable.

```bash
cargo build --release --features session
zeph serve-sessions
```

## REST + SSE API

All routes except `/health` operate on the same durable event log described in [Session
Persistence and Resume](session-persistence.md) — a session created here can be resumed later via
`/conv resume` or `zeph sessions resume` in any other channel, and vice versa.

| Method & Path | Purpose |
|---|---|
| `GET /health` | Unauthenticated liveness check — status, uptime, live session count |
| `POST /sessions` | Create a session |
| `GET /sessions` | List live session ids |
| `GET /sessions/:id` | Durable metadata + live status (works even for a session whose actor has ended — it's still resumable) |
| `DELETE /sessions/:id` | Interrupt and end a session: cancels its turn and drops its queued prompts |
| `POST /sessions/:id/prompt` | Submit a prompt (fire-and-forget; `202 Accepted` once queued) |
| `GET /sessions/:id/events` | Server-Sent Events stream of the session's output (tokens, tool calls, tool results, turn completion) |
| `POST /sessions/:id/answer` | Answer a pending `ask_user` question announced as an `ask_user` event on the stream (`204`; `409` if no matching question; `422` for an invalid selection). With no stream client connected, a question is declined at once |
| `POST /sessions/:id/fork` | Eager-copy the session into a fresh child, which becomes immediately usable |

```bash
# Create a session and stream its output
SID=$(curl -s -X POST http://127.0.0.1:8420/sessions | jq -r .session_id)
curl -N "http://127.0.0.1:8420/sessions/$SID/events" &
curl -X POST "http://127.0.0.1:8420/sessions/$SID/prompt" \
  -H "Content-Type: application/json" \
  -d '{"text": "Summarize this repository."}'
```

## Session Actors

Each live session runs as an independent `SessionActor` — the agent that owns it runs on a
dedicated OS thread with its own async runtime, isolated from every other session and from the
HTTP server's own request-handling. Multiple SSE clients (or an SSE client and a TUI attaching to
the same session) can subscribe to one session's output concurrently; a subscriber that falls
behind has its own missed events dropped, never the connection — the durable log is always there
to catch up from.

## Idle Eviction

A background task (`serve.evict`) periodically scans for sessions that are between turns, have no
attached output subscribers and have been unused for `session_idle_ttl_secs`, and ends them —
freeing the OS thread and in-memory state. The session itself isn't deleted: its durable log
remains on disk and it can be resumed again later (via this API, `/conv resume`, or `zeph
sessions resume`), which spins up a fresh `SessionActor` and replays the log.

While an ended session is still persisting its state, `prompt` and `events` wait for it (up to 20
seconds) before reactivating it, and answer `503` if it has not finished by then.

## Tool Confirmations

Nobody can be asked to confirm a tool call over the REST API, so by default every call that needs confirmation is declined. With the default `supervised` autonomy level and no `[tools.permissions]`, that covers file writes and edits, memory tools, web search, and most other tools that change something. Opt in with `[security] unattended_confirmation = "approve"`, or allow single tools with permission rules. See [Confirmations in Serve and Daemon Mode](../reference/security.md#confirmations-in-serve-and-daemon-mode) for the full list and examples. Sessions on the `--acp` listener are not affected.

## Goals

With `[goals] enabled = true`, turns of REST sessions count against the active goal and its token budget, and the goal text is part of their system prompt. The goal auto-check does not run here, and `/goal` is refused; create and change goals in the CLI or TUI. Every session of this server shares the one active goal of the database.

## Stopping the Server

On SIGTERM or Ctrl-C the server cancels the running turns, drops queued prompts and waits for
every session to persist its state and usage records. Attached event streams end with their
session, and so do the event streams of the ACP listener under `--acp`. A stop can take about 20 seconds, so set the stop timeout of a container or service
manager accordingly.

## Authentication

`/sessions*` routes can execute shell, file, and web tools on behalf of any caller that reaches
the port — treat this API with the same care as a shell. Bearer-token authentication is
controlled by `require_auth` (`true` by default) and `auth_token_vault_key`: the token itself is
never written to `config.toml` — only the *name* of the vault key it's resolved from at startup.

```bash
openssl rand -hex 32 | zeph vault set ZEPH_SERVE_AUTH_TOKEN --stdin
```

If `require_auth = true` but no token can be resolved from the configured vault key, `zeph
serve-sessions` refuses to bind any address other than loopback — an unauthenticated API on a
non-loopback address is a real risk, not a warning to skip past. Set `require_auth = false` only
on a network you fully trust.

## `--acp`

The `--acp` flag runs the ACP (Agent Client Protocol) transport **in-process** with
`zeph serve-sessions`. Both the `/sessions*` HTTP API and the ACP-over-HTTP transport bind
to separate listeners and share a single `SemanticMemory`/SQLite pool and `TaskSupervisor`,
avoiding concurrent writes to the same database file.

```bash
# Combined mode (recommended for IDE integration)
zeph serve-sessions --acp
```

This requires the `acp-http` feature (bundled in the `ide` feature bundle). Without it,
`--acp` produces a clear error naming the feature to rebuild with.

### Combined Mode Specifics

- **Listeners**: `/sessions*` routes bind to `[serve] http_addr`; ACP-over-HTTP binds to
  `[acp] http_bind` (a second, independent address/port).
- **Shared state**: one `SemanticMemory`/SQLite pool, one `TaskSupervisor`, one durable
  event log directory (`[session] data_dir`). Sessions created via either listener are
  visible and resumable from the other.
- **Authentication**: if `[serve] require_auth = true`, you must also set `[acp]
  auth_token` (resolved from the vault). A non-loopback `[acp] http_bind` with an unset
  auth token is rejected at startup to prevent accidentally exposing the shared `acp_sessions`
  table unauthenticated.
- **Lifecycle**: if either listener crashes, the other is immediately cancelled and the
  process exits. This avoids silently serving with a broken listener in the background.

Alternatively, run them in separate processes (for debugging, or if you prefer separate
resource pools):

```bash
zeph serve-sessions &
zeph --acp-http  # in a second process, over HTTP transport
```

Both processes share the same durable event logs on disk (via `[session] data_dir`), so sessions
created in one are visible and resumable from the other. However, this uses two independent
database connection pools, so scale carefully.

## Configuration

```toml
[serve]
http_addr = "127.0.0.1:8420"              # bind address
require_auth = true                        # require a bearer token on /sessions* (not /health)
auth_token_vault_key = "ZEPH_SERVE_AUTH_TOKEN"  # vault key name to resolve the token from
max_sessions = 50                          # maximum concurrent live sessions
session_idle_ttl_secs = 1800               # idle eviction TTL (30 minutes)
max_queued_prompts = 8                     # per-session prompt mailbox capacity
```

## Cost Budget

Each session attaches its own cost tracker built from the `[cost]` section. All trackers share one daily ledger per serve process, so `max_daily_cents` is a single daily cap across every session. The ledger resets at UTC midnight and is not persisted: restarting `zeph serve` starts the day at zero. `session_spend` stays per session. When `[cost] enabled = false`, no tracker is attached. See [Observability](observability.md) for the budget settings.

## See Also

- [Session Persistence and Resume](session-persistence.md) — the durable event log every session
  here is backed by.
- [Daemon and Scheduler](daemon.md) — `zeph serve` (the scheduler's foreground daemon, a
  different command).
- [ACP (Agent Client Protocol)](acp.md) — the transport `--acp` runs as a separate process.
