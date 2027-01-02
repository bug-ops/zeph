# ACP (Agent Client Protocol)

Zeph implements the [Agent Client Protocol](https://agentclientprotocol.com) — an open standard that lets AI agents communicate with editors and IDEs. With ACP, Zeph becomes a coding assistant inside your editor: it reads files, runs shell commands, and streams responses — all through a standardized protocol.

## Prerequisites

- Zeph installed and configured (`zeph init` completed, at least one LLM provider set up)
- The `acp` feature enabled (included in the default release binary)

Verify that ACP is available:

```bash
zeph --acp-manifest
```

Expected output:

```json
{
  "name": "zeph",
  "version": "0.15.3",
  "transport": "stdio",
  "command": ["zeph", "--acp"],
  "capabilities": ["prompt", "cancel", "load_session", "set_session_mode", "config_options", "ext_methods"],
  "description": "Zeph AI Agent",
  "readiness": {
    "notification": { "method": "zeph/ready" },
    "http": { "health_endpoint": "/health", "statuses": [200, 503] }
  }
}
```

## Transport modes

Zeph supports three ACP transports:

| Transport | Flag | Use case |
|-----------|------|----------|
| **stdio** | `--acp` | Editor spawns Zeph as a child process (recommended for local use) |
| **HTTP+SSE** | `--acp-http` | Shared or remote server, multiple clients |
| **WebSocket** | `--acp-http` | Same server, alternative protocol for WS-native clients |

The stdio transport is the simplest — the editor manages the process lifecycle, no ports or network configuration needed.

With `[acp] transport = "both"`, one process serves stdio and HTTP with one agent runtime: each MCP server starts once, and both transports offer the same tools. `GET /health` returns `503` until the runtime is ready. When either transport ends, the other stops.

## Readiness signaling

Zeph exposes an explicit readiness signal for both ACP entrypoints:

- **stdio** emits a JSON-RPC notification as the first frame after startup completes:

```json
{"jsonrpc":"2.0","method":"zeph/ready","params":{"version":"0.15.0","pid":12345,"log_file":"/path/to/zeph.log"}}
```

- **HTTP** exposes `GET /health`, which returns `200 OK` with `{"status":"ok",...}` once startup is complete, and `503 Service Unavailable` with `{"status":"starting",...}` before readiness flips.

Unknown notifications are ignored by JSON-RPC clients, so ACP clients that do not yet understand `zeph/ready` continue to work normally.

## IDE setup

### Zed

1. Open **Settings** (`Cmd+,` on macOS, `Ctrl+,` on Linux).

2. Add the agent configuration:

```json
{
  "agent": {
    "profiles": {
      "zeph": {
        "provider": "acp",
        "binary": {
          "path": "zeph",
          "args": ["--acp"]
        }
      }
    },
    "default_profile": "zeph"
  }
}
```

3. Open the assistant panel (`Cmd+Shift+A`) — Zed will spawn `zeph --acp` and connect over stdio.

> **Tip:** If Zeph is not in your `PATH`, use the full binary path (e.g., `"path": "/usr/local/bin/zeph"`).

### Helix

Helix does not have native ACP support yet. Use the HTTP transport with an ACP-compatible proxy or plugin:

1. Start Zeph as an HTTP server:

```bash
zeph --acp-http --acp-http-bind 127.0.0.1:8080
```

2. Configure a language server or external tool in `~/.config/helix/languages.toml` that communicates with the ACP HTTP endpoint at `http://127.0.0.1:8080`.

### VS Code

1. Install an ACP client extension (e.g., [ACP Client](https://marketplace.visualstudio.com/items?itemName=anthropic.acp-client) or any extension implementing the ACP spec).

2. Configure the extension to use Zeph:

```json
{
  "acp.command": ["zeph", "--acp"],
  "acp.transport": "stdio"
}
```

Alternatively, for a shared server setup:

```bash
zeph --acp-http --acp-http-bind 127.0.0.1:8080
```

Then point the extension to `http://127.0.0.1:8080`.

### Any ACP client

For editors or tools implementing the ACP spec:

- **stdio** — spawn `zeph --acp` as a subprocess, communicate over stdin/stdout
- **HTTP+SSE** — start `zeph --acp-http` and connect to the bind address
- **WebSocket** — connect to the `/ws` endpoint on the same HTTP server

## Configuration

ACP settings live in `config.toml` under the `[acp]` section:

```toml
[acp]
enabled = true
agent_name = "zeph"
agent_version = "0.12.5"
max_sessions = 4
session_idle_timeout_secs = 1800
# permission_file = "~/.config/zeph/acp-permissions.toml"
# available_models = ["quality:claude-sonnet-5-6", "local:qwen3:8b"]
# transport = "stdio"             # "stdio", "http", or "both"
# http_bind = "127.0.0.1:8080"

[acp.timeouts]
terminal_secs = 120
```

| Field | Default | Description |
|-------|---------|-------------|
| `enabled` | `false` | Auto-start ACP using the configured transport when running plain `zeph` (explicit CLI flags still override) |
| `agent_name` | `"zeph"` | Agent name advertised to the IDE |
| `agent_version` | package version | Agent version advertised to the IDE |
| `max_sessions` | `4` | Maximum concurrent sessions |
| `session_idle_timeout_secs` | `1800` | Idle sessions are reaped after this timeout (seconds) |
| `timeouts.terminal_secs` | `120` | Wall-clock timeout for IDE-proxied shell commands; `kill_terminal` is sent on expiry, and `0` times out at once |
| `permission_file` | none | Path to persisted tool permission decisions |
| `available_models` | `[]` | Models advertised to the IDE for runtime switching (format: `{[[llm.providers]] name}:{model}`; see [Model switching](#model-switching)) |
| `transport` | `"stdio"` | Transport mode: `"stdio"`, `"http"`, or `"both"` |
| `http_bind` | `"127.0.0.1:8080"` | Bind address for the HTTP transport |

You can also configure ACP via the interactive wizard:

```bash
zeph init
```

The wizard will ask whether to enable ACP and which agent name/version to use.

## Tool call lifecycle

Zeph follows the ACP protocol specification for tool call notifications. Each tool invocation produces two session updates visible to the IDE:

1. **`SessionUpdate::ToolCall` with `status: InProgress`** — emitted immediately before the tool executes. The IDE can display a running spinner or pending indicator.
2. **`SessionUpdate::ToolCallUpdate` with `status: Completed` or `Failed`** — emitted after execution completes, carrying the full output content as a `ContentBlock::Text` and optional file locations for source navigation.

Both updates share the same UUID so the IDE can correlate them. Tools that finish successfully use `Completed`; tools that return an error (non-zero exit code, exception, or explicit failure) use `Failed`.

> **Note:** Prior to #1003 tool output content was not forwarded from the agent loop to the ACP channel. `ToolCallUpdate` now carries the complete tool output text.

### Terminal command timeout

Shell commands run via the IDE terminal (`bash` tool) are subject to a configurable wall-clock timeout:

```toml
[acp.timeouts]
terminal_secs = 120   # default
```

When the timeout expires:

1. `kill_terminal` is called to terminate the running process.
2. Any partial output collected up to that point is returned as an error result.
3. The agent gets the result with exit code 124, and the terminal is released.

> **Tip:** Increase `terminal_secs` for long-running build or test commands that legitimately take more than two minutes.

> **Caution:** `terminal_secs = 0` does not disable the timeout: every command then times out at once.

## MCP server transports

When an IDE passes MCP server definitions to Zeph via the ACP `McpServer` field, Zeph's `mcp_bridge` maps each server to a `zeph-mcp` `ServerEntry`. Three transport types are supported:

| ACP transport | `zeph-mcp` mapping | Notes |
|---------------|--------------------|-------|
| `Stdio` | `McpTransport::Stdio` | IDE spawns the MCP server binary; environment variables are forwarded as-is |
| `Http` | `McpTransport::Http` | Connects to a Streamable HTTP MCP endpoint |
| `Sse` | `McpTransport::Http` | Legacy SSE transport; mapped to Streamable HTTP (rmcp's `StreamableHttpClientTransport` is backward-compatible) |

Unknown transport variants are skipped with a `WARN` log line and do not cause the session to fail.

Zeph reads the server list from each `new_session`, `load_session`, `fork_session` and `resume_session` request and registers the servers with the shared `McpManager` for the duration of the session, under ids scoped to the session.

The stdio connection starts every server of the list. HTTP, WebSocket and other byte-stream connections start only the servers that match an operator grant (see below) and skip the rest with a `WARN`.

### Granting tools to IDE-attached servers

IDE-attached servers are always `Untrusted`, and an untrusted server without a tool allowlist exposes **zero tools** (over HTTP and WebSocket it is not started at all). The only way to expose tools is an operator grant in `[acp.ide_mcp.servers.<name>]`, where `<name>` is the server name the IDE sends:

```toml
[acp.ide_mcp]
max_servers_per_session = 10   # 0 disables IDE-attached MCP servers

[acp.ide_mcp.servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/repo"]
env_keys = []                  # env keys the IDE may send; empty = none
tools = ["read_file"]

[acp.ide_mcp.servers.docs]
url = "https://mcp.example.com/mcp"
tools = ["search"]
```

A grant applies only when **all** of these match; any mismatch logs a `WARN` and the server is treated as ungranted:

- the server name the IDE sent;
- the transport: the stdio `command` string and `args` list, or the HTTP/SSE `url`;
- for stdio, the environment keys the IDE sent (after Zeph's built-in blocklist strips dangerous ones such as `LD_PRELOAD` or `PATH`) must be a subset of `env_keys`.

Each grant sets exactly one of `command` or `url`; `args` and `env_keys` are only valid with `command`, and `tools` must not be empty. Violations are config load errors. `_meta` sent by the IDE never grants anything, and there is no "allow all tools" mode.

> **Warning:** environment *values* are not pinned. Never list interpreter or package-manager control keys such as `NODE_OPTIONS`, `JAVA_TOOL_OPTIONS`, `PERL5OPT` or `npm_config_*` in `env_keys`: an IDE could use them to change what the pinned command executes.

> **Note:** IDE servers go through the same SSRF policy as other untrusted servers, so an HTTP grant for a loopback, private or link-local address (an IP literal or `localhost`, for example `http://localhost:...`) can never connect and is rejected when the config loads. Hostnames that need DNS are not checked at load time.

The per-session cap keeps the first `max_servers_per_session` servers of a request (after removing duplicate names) and logs a `WARN` with the number ignored. `zeph --init` asks for the cap; grants are hand-authored. `--migrate-config` adds a commented `[acp.ide_mcp]` block.

## Session Management and Reporting

### Usage reporting

With `unstable-session-usage` (part of the `acp` feature) Zeph reports usage in two `session/update` notifications after each model call:

- `usage_update` — tokens currently in context, the context window size and, when cost tracking is on, the cumulative session cost.
- `token_usage` — the tokens of that call (total, input, output, cache read and cache write). Sent only to clients that advertise `clientCapabilities.session.tokenUsage`.

`PromptResponse` no longer carries a `usage` field: ACP schema 1.26 removed it.

### Session options

Zeph advertises `sessionCapabilities.options`, so a client can list and preselect the [config options](#config-option-categories) before a session exists:

```jsonc
// Request: add "sessionId" to query an existing session
{ "method": "session/options", "params": { "cwd": "/path/to/project" } }
```

The response holds the `modes` and `configOptions` a session would start with, or, for an existing `sessionId`, those it has or would get back from `session/load` and `session/resume`. The query creates no session and connects to no MCP server. An unknown `sessionId` returns `-32002` (resource not found).

`session/load`, `session/resume` and `session/fork` restore the model, temperature, thinking and auto-approve settings of the stored or source session; `session/new` starts from the configured defaults. All four accept initial values in `configOptions`, applied in order. An entry with an unknown `configId` or a value the option does not accept is ignored; two entries with the same `configId` reject the request with `-32602`. The response always reports the values the session has.

### Session Deletion

Delete a persisted session and all its message history:

```json
{
  "method": "session/delete",
  "params": { "session_id": "550e8400-e29b-41d4-a716-446655440000" }
}
```

This removes the conversation record and all associated messages from SQLite. The operation is immediate and irreversible.

## Session modes

Each ACP session operates in a mode that signals intent to the agent. Modes are set by the IDE using `set_session_mode` and can be changed at any time during a session.

| Mode | Description |
|------|-------------|
| `ask` | Question-answering; agent does not modify files |
| `code` | Active coding assistance; file edits and shell commands are permitted (default) |
| `architect` | High-level design and planning; agent focuses on reasoning over implementation |

When the mode changes, Zeph emits a `current_mode_update` notification so the IDE can update its UI immediately.

## Capabilities

Zeph advertises the following capabilities in the `initialize` response:

```json
{
  "agent_capabilities": {
    "load_session": true,
    "session_capabilities": {
      "list": {},
      "fork": {},
      "resume": {},
      "delete": {},
      "options": {}
    },
    "mcp_capabilities": {
      "http": true,
      "sse": false
    }
  }
}
```

`session_capabilities` is always present regardless of whether the `unstable_session_*` features are compiled in. The actual `list_sessions`, `fork_session`, `resume_session`, and `delete_session` handlers are available when the corresponding features are enabled (all three are on by default — see [Feature Flags](../reference/feature-flags.md#acp-session-management-unstable)).

`session_capabilities` also contains `system_prompt`, advertised in `append` mode only. See [Client system prompts](#client-system-prompts).

`mcp_capabilities` is present when an `McpManager` is available (i.e., MCP servers are configured). It advertises support for the HTTP MCP transport, allowing IDEs to pass MCP server definitions that use HTTP endpoints.

### Client system prompts

An IDE can attach a `systemPrompt` to `session/new`, `session/load`, `session/fork` and `session/resume`. Zeph appends the text to its own instructions for that session; it never replaces them.

```json
{
  "method": "session/new",
  "params": {
    "cwd": "/home/user/project",
    "mcpServers": [],
    "systemPrompt": { "mode": "append", "content": [{ "type": "text", "text": "Answer in German." }] }
  }
}
```

Zeph rejects the request with `invalid_params` when:

- `mode` is anything other than `append` (for example `override`)
- a content block is not a text block
- the content is empty after sanitization
- the content exceeds 16 KiB

Control characters other than newline and tab are stripped from the text before it is applied.

### IDE terminal capability

Zeph routes `bash` tool calls through the IDE terminal only when the client advertises the `terminal` capability in `initialize`. An ACP session has no other shell: without the capability, `bash` is neither offered to the model nor dispatched. Zeph never runs ACP commands in a local shell, because that would run them without an IDE permission prompt. For the same reason `[execution]` environments and `[tools.sandbox]` do not apply to `bash` in ACP sessions: the command runs in the client's terminal.

`bash_stdin` writes to a running command with `terminal/write_stdin`, which is not part of ACP. Zeph offers it only to a client that declares the extension with the literal boolean `true`:

```json
{ "clientCapabilities": { "terminal": true, "_meta": { "terminal_write_stdin": true } } }
```

### Messages between turns

Messages the agent sends on its own, such as a finished experiment or an update notification, arrive as agent message chunks outside any prompt.

### Goals

With `[goals] enabled = true`, turns of ACP sessions count against the active goal and its token budget, and the goal text is part of their system prompt. With `auto_check = true` the check report arrives between turns. Goals are created and changed in the CLI or TUI; `/goal` is refused over ACP, and a change made there applies to the next ACP turn.

## Providers API

Zeph exposes a `providers` method that allows IDEs to query the available LLM providers and models configured in Zeph:

```json
{
  "method": "providers",
  "params": {}
}
```

Response:

```json
{
  "providers": [
    {
      "name": "claude",
      "type": "claude",
      "models": [
        {"id": "claude-sonnet-5", "display_name": "Claude Sonnet 5", "context_tokens": 200000},
        {"id": "claude-opus-4-8", "display_name": "Claude Opus 4.8", "context_tokens": 200000}
      ]
    },
    {
      "name": "openai",
      "type": "openai",
      "models": [
        {"id": "gpt-5.2", "display_name": "GPT-5.2", "context_tokens": 128000}
      ]
    }
  ]
}
```

IDEs can use this to populate model selectors in the UI and allow users to switch models at runtime.

## Elicitation Protocol

When Zeph's context budget is tight or the agent is unsure how to proceed, it can request clarification from the IDE via the `Elicitation` protocol:

```json
{
  "type": "Elicitation",
  "session_id": "...",
  "prompt": "The request could apply to multiple files. Which files should I edit?",
  "options": [
    {"id": "1", "label": "src/main.rs"},
    {"id": "2", "label": "src/lib.rs"},
    {"id": "3", "label": "All files in /src"}
  ],
  "timeout_secs": 30
}
```

The IDE should display this as a popup or choice dialog and send back the user's selection via the standard message API. If the timeout expires, Zeph proceeds with a default choice or aborts the operation.

Elicitation is opt-in and controlled by `[acp] elicitation_enabled` (default: false) in config.

## Session isolation

Each ACP session maps 1:1 to a Zeph conversation in SQLite. When the IDE opens a new session, Zeph creates a fresh `ConversationId` and links it to the ACP session ID. All subsequent message history, compaction summaries, and persistence operations for that session are scoped to its conversation — no data leaks between sessions.

The mapping is stored in the `acp_sessions` table via the `conversation_id` column (added in migration `026`). Legacy sessions that predate this column receive a new conversation on first `load_session` or `resume_session` call.

**Memory isolation boundaries:**

| Store | Isolation |
|-------|-----------|
| **SQLite messages** | Per-conversation — each session reads and writes its own message history |
| **Compaction summaries** | Per-conversation — summaries are scoped to the conversation they were created in |
| **Semantic memory (Qdrant)** | Shared — all sessions contribute to and query the same vector store |

This design means that knowledge saved to semantic memory in one session is available to all sessions (useful for cross-session context), while conversation history remains private to each session.

### Session lifecycle and conversations

| Operation | Conversation behavior |
|-----------|----------------------|
| `new_session` | Creates a fresh `ConversationId` and persists the mapping before the agent loop starts |
| `load_session` | Looks up the existing `conversation_id` for the session; creates one for legacy sessions that lack it |
| `resume_session` | Same as `load_session` — restores the linked conversation without replaying history |
| `fork_session` | Creates a new `ConversationId` and asynchronously copies messages and summaries from the source conversation |

The `SessionContext` type carries `session_id`, `conversation_id`, and `working_dir` into the agent spawner, ensuring the agent loop operates on the correct conversation from the first turn.

## Session management

### list_sessions

`list_sessions` returns sessions merged from active in-memory state and the SQLite persistence store. The response includes `title` and `updated_at` from the persisted record when available.

```json
// Request
{ "method": "list_sessions", "params": {} }

// Response
{
  "sessions": [
    {
      "session_id": "550e8400-e29b-41d4-a716-446655440000",
      "working_dir": "/home/user/project",
      "title": "Refactor the authentication module",
      "updated_at": "2026-02-27T01:45:00Z"
    }
  ]
}
```

### fork_session

`fork_session` creates a new session that starts with a copy of the source session's conversation. Zeph creates a new `ConversationId` for the fork and asynchronously copies all messages and compaction summaries from the source conversation. The forked session is independent — changes to either session do not affect the other.

```json
// Request
{
  "method": "fork_session",
  "params": { "session_id": "550e8400-e29b-41d4-a716-446655440000" }
}

// Response
{
  "session_id": "661f9511-f3ac-52e5-b827-557766551111",
  "modes": { "current": "code", "available": ["ask", "code", "architect"] }
}
```

Message and summary copying runs asynchronously after the response is returned. There is a brief window where the forked session's agent loop starts before all history is written to SQLite. If no store is configured, the fork starts with an empty conversation.

### resume_session

`resume_session` restores a previously terminated session from SQLite persistence without replaying its event history into the agent loop. The session's `conversation_id` is looked up from the `acp_sessions` table, so the resumed session continues writing to the same conversation. Use this to reconnect to a session after a process restart.

```json
// Request
{
  "method": "resume_session",
  "params": { "session_id": "550e8400-e29b-41d4-a716-446655440000" }
}

// Response: {}
```

If the session is already in memory, `resume_session` returns immediately without creating a duplicate.

## Session history REST API

When using the HTTP transport, Zeph exposes two endpoints that give ACP clients (and the CLI) access to the full persisted session history stored in SQLite. These endpoints allow IDEs to render a "Recent sessions" panel and let users resume any previous conversation.

> [!IMPORTANT]
> These endpoints are only available with the `--acp-http` HTTP transport. The stdio transport does not expose REST endpoints.

> [!WARNING]
> If `acp.auth_token` is not set, both endpoints are publicly accessible to any network client. Always configure a token in production deployments.

### GET /sessions

Returns a list of persisted sessions ordered by last-activity time descending.

```bash
curl http://localhost:3000/sessions \
  -H "Authorization: Bearer <token>"
```

Response:

```json
[
  {
    "id": "550e8400-e29b-41d4-a716-446655440000",
    "title": "Refactor the authentication module",
    "created_at": "2026-02-27T01:00:00Z",
    "updated_at": "2026-02-27T01:45:00Z",
    "message_count": 12
  }
]
```

The number of sessions returned is bounded by `memory.sessions.max_history` (default: 100). Set `max_history = 0` for unlimited results.

### GET /sessions/{session_id}/messages

Returns the full event log for a session in insertion order.

```bash
curl http://localhost:3000/sessions/550e8400-e29b-41d4-a716-446655440000/messages \
  -H "Authorization: Bearer <token>"
```

Response:

```json
[
  {
    "event_type": "user_message",
    "payload": "Refactor the authentication module to use JWT",
    "created_at": "2026-02-27T01:00:00Z"
  },
  {
    "event_type": "agent_message",
    "payload": "I'll start by reviewing the current auth implementation...",
    "created_at": "2026-02-27T01:00:05Z"
  }
]
```

Returns `404` if the session does not exist. Returns `400` if the `session_id` is not a valid UUID.

### Resuming a session

To resume a persisted session, send a `new_session` request (stdio or HTTP) with the existing `session_id`. Zeph looks up the linked `conversation_id`, loads the stored message history, reconstructs the conversation context, and continues from where the session left off:

```json
{
  "method": "new_session",
  "params": {
    "session_id": "550e8400-e29b-41d4-a716-446655440000",
    "cwd": "/home/user/project"
  }
}
```

The first LLM turn in the resumed session sees the full conversation history from the previous run.

### Session title inference

Zeph automatically generates a short session title after the first assistant reply. The title is truncated to `memory.sessions.title_max_chars` characters (default: 60) from the first user message. The title is:

1. Persisted to SQLite via `update_session_title`.
2. Sent to the IDE as a `SessionInfoUpdate` notification (requires `unstable-session-info-update`).
3. Returned in `GET /sessions` and in `list_sessions` responses.

### Configuration

```toml
[memory.sessions]
max_history = 100        # sessions returned by GET /sessions; 0 = unlimited
title_max_chars = 60     # max characters in auto-generated title
```

### CLI

```bash
zeph sessions list             # print sessions table with ID, title, date
zeph sessions resume <id>      # open existing session in interactive mode
zeph sessions delete <id>      # delete session and its event log
```

## Tool call lifecycle (detail)

Each tool invocation follows a two-step lifecycle:

1. **`InProgress`** — emitted immediately when the agent starts executing a tool.
2. **`Completed`** — emitted after the tool returns its output. The update carries the full execution result as a text content block, making the output visible inside tool blocks in Zed and other ACP IDEs.

The IDE can use the `InProgress` update to show a spinner or disable UI input while the tool runs. Zeph emits both updates in order for every tool output within a turn before streaming the next assistant token.

The output text in the `Completed` update goes through the same redaction and output-filter pipeline as text sent to other channels. Secrets detected by the security pass are redacted before reaching the IDE.

### Terminal tool calls

When the IDE advertises the `terminal` capability, a `bash` tool call runs in an IDE terminal. Its final `ToolCallUpdate` carries the output as a text content block, like any other tool. Zeph releases the terminal as soon as it has read the output, or after killing the command when the call is cancelled.

The terminal command timeout applies to these calls: if execution exceeds `[acp.timeouts] terminal_secs` (default: 120 s), Zeph sends `kill_terminal` to the IDE and the tool call resolves with exit code `124`.

## Stop reasons

The `PromptResponse` includes a `stop_reason` field that tells the IDE why the agent turn ended. Zeph maps internal agent loop conditions to the appropriate ACP stop reason:

| Stop reason | Condition |
|-------------|-----------|
| `EndTurn` | Normal completion — the LLM finished its response |
| `MaxTokens` | The LLM response was truncated because it hit the token output limit |
| `MaxTurnRequests` | The agent exhausted `max_tool_iterations` without reaching a final answer |
| `Cancelled` | The IDE cancelled the in-flight prompt via `cancel` |

`EndTurn` is the default when no special condition is detected. `Cancelled` takes priority over all other stop reasons.

## Config option change notifications

When a config option is changed via `set_session_config_option`, Zeph emits a `ConfigOptionUpdate` session notification so the IDE can update its UI immediately:

```jsonc
{
  "method": "notifications/session",
  "params": {
    "session_id": "...",
    "update": {
      "type": "config_option_update",
      "configOptions": [
        { "id": "model", "currentValue": "quality:claude-opus-5-6" },
        { "id": "temperature", "currentValue": "balanced" },
        { "id": "thinking", "currentValue": "off" },
        { "id": "auto_approve", "currentValue": "suggest" }
      ]
    }
  }
}
```

The notification carries the full option set, because changing the model can add or remove the `temperature` option. `/model` sends the same notification.

### Config option categories

Each config option is assigned a category for IDE grouping:

| Option | Category | Values |
|--------|----------|--------|
| `model` | `Model` | Model identifiers (e.g., `quality:claude-sonnet-5-6`, `local:llama3`) |
| `temperature` | `Model` | Presets: `precise` (0.2), `balanced` (0.7), `creative` (1.0) |
| `thinking` | `ThoughtLevel` | Extended thinking mode (if supported by the model) |
| `auto_approve` | `Other` | [Auto-approve level](#auto-approve-levels): `suggest`, `auto-edit`, `full-auto` |

IDEs that support category-based grouping can organize the model picker and settings panel accordingly.

### Auto-approve levels

The `auto_approve` option of a session says which tool calls run without a permission prompt.

| Level | Runs without a prompt |
|-------|-----------------------|
| `suggest` (default) | nothing |
| `auto-edit` | `write_file` |
| `full-auto` | `write_file`, `bash`, `bash_stdin` |

The levels apply to the calls the IDE would otherwise be asked about: `write_file`, `bash` and `bash_stdin`. MCP tools and local tools are not affected. A stored "Reject always" decision still refuses the call, and an approval given by the level is not remembered.

A client that started Zeph over stdio may use every level. A client over HTTP or WebSocket may use levels up to `network_auto_approve`; higher ones are not offered and are refused, and a higher level inherited by load, resume or fork is lowered.

```toml
[acp]
network_auto_approve = "suggest"  # "suggest" (default), "auto-edit" or "full-auto"
```

On upgrade every stored level is reset to `suggest` once.

### Temperature Presets

The `temperature` option allows the IDE to control sampling behavior for the active LLM provider. Claude providers [ignore it](../guides/cloud-provider.md#claude).

```toml
[acp.model_config]
default_temperature_preset = "balanced"  # "precise", "balanced", or "creative" (default: "balanced")
```

- `precise` (0.2): Low variance, deterministic output — ideal for code generation and technical writing.
- `balanced` (0.7): Default/medium variance — good for general-purpose reasoning.
- `creative` (1.0): Maximum variance — for brainstorming and exploratory tasks.

The preset is applied to the session's effective LLM provider at session creation and can be changed mid-session via `set_session_config_option`. A session served by [routing](#routing-and-model-selection) takes it only once a model is selected.

## Extension notifications

`ext_notification` is the fire-and-forget counterpart to `ext_method`. The IDE sends a notification and does not wait for a response. Zeph logs the method name at `DEBUG` level and discards the payload.

```json
{
  "method": "ext_notification",
  "params": {
    "method": "editor/fileSaved",
    "params": { "uri": "file:///home/user/project/src/main.rs" }
  }
}
```

Use `ext_notification` for event telemetry from the IDE (file saves, cursor moves, selection changes) that the agent should be aware of but need not respond to.

Two LSP-specific notifications are handled when `[acp.lsp]` is enabled:

| Method | Description |
|--------|-------------|
| `lsp/publishDiagnostics` | Push diagnostics for a file into the agent's bounded cache |
| `lsp/didSave` | Trigger automatic diagnostics fetch for the saved file |

See [ACP LSP Extension](#acp-lsp-extension) below for details.

## User message echo

After the IDE sends a user prompt, Zeph immediately echoes the text back as a `UserMessageChunk` session notification. This allows the IDE to attribute streaming output correctly and render the full conversation in order even when the agent response begins before the IDE has rendered the original prompt.

## MCP HTTP transport

ACP sessions can connect to MCP servers over HTTP in addition to the default stdio transport. Configure `McpServer::Http` in the MCP section of `config.toml`:

```toml
[[mcp.servers]]
name = "my-tools"
transport = "http"
url = "http://localhost:3000/mcp"
```

Zeph routes the connection through `mcp_bridge`, which maps `McpServer::Http` to `McpTransport::Http` at session startup. No additional flags are required.

## Model switching

If you configure `available_models`, the IDE can switch between LLM providers at runtime:

```toml
[acp]
available_models = [
  "quality:claude-sonnet-5-6",   # entry name "quality", not the type "claude"
  "fast:gpt-4o-mini",
  "local:qwen3:14b",
]
```

The part before the first `:` is the `name` of a `[[llm.providers]]` entry. The rest is the model that entry runs. Any provider kind that `/provider` can switch to works here.

The IDE presents these as selectable options. With `[llm] routing` unset or `none`, a new session starts on the first one. With an empty list, Zeph builds one key per provider entry, the default entry (`default = true`) first, with its configured model; cached model lists add further keys (refresh them with `/model refresh`). Embedding entries (`embed = true`) are left out, except when that entry is also the default one.

### Routing and model selection

With `[llm] routing` set to anything but `none`, a new session is served by the router, and stays so until you select a model in the IDE or with `/model`. While no model is selected, the `model` option shows `Auto (routing)` (value `auto`) as current and no `temperature` option is offered. Select any listed model, the first one included, to pin it.

To return to routing, select `Auto (routing)` or send `/model auto`. The session gets back the provider it had before its first model selection; the temperature preset stays stored for the next selected model. `session/load` and `session/resume` restore the selected model. A session saved by an earlier release has the first advertised model stored, so it stays on that model.

Keys from older releases used the provider type (`claude:...`). `zeph migrate-config --in-place` rewrites them to the name of the first entry of that type.

## Advertised capabilities

During `initialize`, Zeph reports two capability flags in `AgentCapabilities.meta`:

| Key | Value | Meaning |
|-----|-------|---------|
| `config_options` | `true` | Zeph supports runtime model switching via `set_session_config_option` |
| `ext_methods` | `true` | Zeph accepts custom extension methods via `ext_method` |

IDEs use these flags to decide which optional protocol features to activate. A client that sees `config_options: true` may render a model picker in the UI; one that sees `ext_methods: true` may call custom `_`-prefixed methods without first probing for support.

## Session modes

Zeph supports ACP session modes, allowing the IDE to switch the agent's behavior within a session:

| Mode | Description |
|------|-------------|
| `code` | Default mode — full tool access, code generation, file operations |
| `architect` | Design-focused — emphasizes planning and architecture over direct edits |
| `ask` | Read-only — answers questions without making changes |

The active mode is advertised in the `new_session` and `load_session` responses via the `modes` field. The IDE can switch modes at any time using `set_session_mode`:

```jsonc
// Request
{ "method": "set_session_mode", "params": { "session_id": "...", "mode_id": "architect" } }

// Zeph emits a CurrentModeUpdate notification after a successful switch
{ "method": "notifications/session", "params": { "session_id": "...", "update": { "type": "current_mode_update", "mode_id": "architect" } } }
```

> **Note:** Mode switching takes effect on the next prompt. An in-flight prompt continues in the mode it started with.

## Extension notifications

Zeph implements the `ext_notification` handler. The IDE sends one-way notifications using this method without waiting for a response. Zeph accepts any method name and returns `Ok(())`. This is useful for IDE-side telemetry or state hints that do not require agent action.

## Content block support

Zeph handles the following ACP content block types in user messages:

| Block type | Handling |
|------------|----------|
| `Text` | Processed normally |
| `Image` | Supported for JPEG, PNG, GIF, WebP up to 20 MiB (base64-encoded) |
| `Audio` | Not supported — logged as a structured `WARN` and skipped |
| `ResourceLink` | Resolved inline — `file://` reads local files, `http(s)://` fetches remote content (see below) |

Unsupported blocks (e.g., `Audio`) do not terminate the session. The remaining content in the message is processed normally.

### ResourceLink resolution

When a user prompt contains a `ResourceLink` content block, Zeph resolves the URI and injects the content into the prompt text wrapped in `<resource uri="...">...</resource>` tags. Two URI schemes are supported:

**`file://`** — reads a local file from the session working directory.

- The canonical path must reside within the session's `cwd` (symlink escapes are rejected).
- File size is capped at 1 MiB. Files exceeding this limit are rejected before reading.
- Binary files (detected by null bytes in the first 8 KiB) are rejected.
- Both metadata check and file read are subject to a 10-second timeout.

**`http://` / `https://`** — fetches remote content.

- SSRF defense is enforced: DNS resolution is performed first and private/loopback IP addresses are rejected (RFC 1918, RFC 6598 CGNAT, link-local, loopback).
- Redirects are disabled (`redirect::Policy::none()`).
- Response size is capped at 1 MiB; only `text/*` MIME types are accepted.
- Fetch timeout: 10 seconds.

Other URI schemes (e.g., `ftp://`) produce a warning log and are skipped.

Resource resolution failures are non-fatal: the block is skipped and the rest of the prompt is processed normally.

User message text is limited to 1 MiB per prompt. Prompts exceeding this limit are rejected with an `invalid_request` error.

## Custom extension methods

Zeph extends the base ACP protocol with custom methods via `ext_method`. All use a leading underscore to avoid collisions with the standard spec.

| Method | Description |
|--------|-------------|
| `_session/list` | List all sessions (in-memory + persisted) |
| `_session/get` | Get session details and event history |
| `_session/delete` | Delete a session |
| `_session/export` | Export session events for backup |
| `_session/import` | Import events into a new session |
| `_agent/tools` | List available tools for a session |
| `_agent/working_dir/update` | Change the working directory for a session |
| `_agent/mcp/list` | List connected MCP servers for a session |
| `_agent/mcp/add` | Register an MCP server (stdio connection only) |
| `_agent/mcp/remove` | Remove a running MCP server (stdio connection only) |

HTTP and WebSocket connections receive an `invalid request` error for `_agent/mcp/add` and `_agent/mcp/remove`.

These methods are useful for building custom IDE integrations or debugging session state.

## WebSocket transport

When running in HTTP mode (`--acp-http`), Zeph exposes a WebSocket endpoint at `/acp/ws` alongside the SSE endpoint at `/acp`. The server enforces the following constraints:

**Session concurrency** — slot reservation is atomic (compare-and-swap on an `AtomicUsize` counter), so `max_sessions` is a hard cap regardless of how many connections race to upgrade simultaneously. No TOCTOU window exists between the check and the increment. HTTP and WebSocket connections share the cap, and a disconnected connection keeps its slot until its agent has finished saving its sessions.

**Keepalive** — the server sends a WebSocket ping every 30 seconds. If a pong is not received within 90 seconds of the ping, the connection is closed.

**Binary frames** — only text frames carry ACP JSON messages. If a client sends a binary frame the server responds with WebSocket close code `1003` (Unsupported Data) as required by RFC 6455.

**Close frame delivery** — on graceful shutdown the write task is given a 1-second drain window to deliver the close frame before the TCP connection is dropped. This satisfies the RFC 6455 §7.1.1 requirement that both sides exchange close frames.

**Max message size** — incoming WebSocket messages are limited to 1 MiB (1,048,576 bytes). Messages exceeding this limit cause an immediate close with code `1009` (Message Too Big).

## Bearer authentication

The ACP HTTP server (both `/acp` SSE and `/acp/ws` WebSocket endpoints) supports optional bearer token authentication.

```toml
[acp]
auth_bearer_token = "your-secret-token"
```

The token can also be supplied via environment variable or CLI argument:

| Method | Value |
|--------|-------|
| `config.toml` | `acp.auth_bearer_token = "token"` |
| Environment | `ZEPH_ACP_AUTH_TOKEN=token` |
| CLI | `--acp-auth-token TOKEN` |

When a token is configured, every request to `/acp` and `/acp/ws` must include an `Authorization: Bearer <token>` header. Requests without a valid token receive `401 Unauthorized`.

The agent discovery endpoint (`GET /.well-known/acp.json`) is always exempt from authentication — clients need to discover the agent manifest before they can authenticate.

When no token is configured the server runs in open mode. This is acceptable for local loopback use where network access is restricted.

> **Warning:** Always set `auth_bearer_token` (or `ZEPH_ACP_AUTH_TOKEN`) when binding to a non-loopback address or exposing the ACP port over a network. Running without a token on a publicly reachable interface allows any client to connect and issue commands.

## Agent discovery

Zeph publishes an ACP agent manifest at a well-known URL:

```
GET /.well-known/acp.json
```

Example response (with bearer auth configured):

```json
{
  "name": "zeph",
  "version": "0.12.5",
  "protocol": "acp",
  "protocol_version": "0.10",
  "transports": {
    "http_sse": { "url": "/acp" },
    "websocket": { "url": "/acp/ws" },
    "health": { "url": "/health" }
  },
  "authentication": { "type": "bearer" },
  "readiness": {
    "stdio_notification": "zeph/ready",
    "http_health_endpoint": "/health"
  }
}
```

When `auth_bearer_token` is not set, the `authentication` field is `null`:

```json
{
  "name": "zeph",
  "version": "0.12.5",
  "protocol": "acp",
  "protocol_version": "0.10",
  "transports": {
    "http_sse": { "url": "/acp" },
    "websocket": { "url": "/acp/ws" },
    "health": { "url": "/health" }
  },
  "authentication": null,
  "readiness": {
    "stdio_notification": "zeph/ready",
    "http_health_endpoint": "/health"
  }
}
```

Discovery is enabled by default and can be disabled if needed:

```toml
[acp]
discovery_enabled = true   # set to false to suppress the manifest endpoint
```

| Method | Value |
|--------|-------|
| `config.toml` | `acp.discovery_enabled = false` |
| Environment | `ZEPH_ACP_DISCOVERY_ENABLED=false` |

The discovery endpoint is always unauthenticated by design. ACP clients must be able to read the manifest before they know which authentication scheme to use.

## Unstable session features

Session management and IDE integration capabilities are available behind dedicated feature flags. They are part of the ACP protocol's unstable surface — their wire format and behavior may change before stabilization.

Each feature adds a standard ACP protocol method or notification to the agent's advertised `session_capabilities`. The IDE discovers these capabilities in the `initialize` response and can invoke the corresponding methods.

| Feature flag | ACP method / notification | Description |
|--------------|---------------------------|-------------|
| `unstable-session-list` | `list_sessions` | Enumerate in-memory sessions. Accepts an optional `cwd` filter; returns session ID, working directory, and last-updated timestamp for each matching session. |
| `unstable-session-fork` | `fork_session` | Clone an existing session's persisted event history into a new session and immediately spawn a fresh agent loop from that checkpoint. The source session continues unaffected. |
| `unstable-session-usage` | `UsageUpdate` in `PromptResponse` | Include token consumption data (input tokens, output tokens, cache read/write tokens) in each prompt response. IDEs use this to display per-turn and cumulative cost estimates. |
| `unstable-session-model` | `set_session_model` | Allow the IDE to switch the active LLM model mid-session via a model picker UI. Zeph emits a `SetSessionModel` notification so the IDE can reflect the change immediately. |
| `unstable-session-info-update` | `SessionInfoUpdate` | Zeph automatically generates a short title for the session after the first exchange and emits a `SessionInfoUpdate` notification. IDEs display this as the conversation title in their session list. |

The composite flag `acp-unstable` (root crate) enables all six at once.

> **Note:** These features are gated on the `zeph-acp` crate. Each flag also enables the corresponding feature in the `agent-client-protocol` dependency. Stability and wire format are not guaranteed across minor versions until promoted to stable.

> **Note:** `unstable-session-resume` was removed entirely in the 2026-08 feature-flag audit rather than kept as a no-op tombstone — `session/resume` is stabilized upstream and now compiles unconditionally.

### Enabling the features

Enable individual flags:

```bash
cargo build --features unstable-session-list
cargo build --features unstable-session-fork
cargo build --features unstable-session-usage
cargo build --features unstable-session-model
cargo build --features unstable-session-info-update
```

Enable all six at once with the composite flag:

```bash
cargo build --features acp-unstable
```

When embedding `zeph-acp` as a library dependency:

```toml
[dependencies]
zeph-acp = { version = "...", features = [
  "unstable-session-list",
  "unstable-session-fork",
  "unstable-session-usage",
  "unstable-session-model",
  "unstable-session-info-update",
] }
```

### list_sessions

When `unstable-session-list` is active, the agent advertises `list` in `session_capabilities`. The IDE can call `list_sessions` to enumerate all sessions currently live in memory.

Request parameters:

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `cwd` | path | no | Filter — only return sessions whose working directory matches this path |

Response fields per session entry:

| Field | Description |
|-------|-------------|
| `session_id` | Unique session identifier |
| `cwd` | Session working directory |
| `updated_at` | RFC 3339 timestamp of session creation or last update |

Sessions that are in memory but have no working directory set are included with an empty path. In-memory sessions are merged with SQLite-persisted sessions — in-memory entry wins on conflict.

To browse all persisted sessions regardless of whether they are active, use the [Session history REST endpoints](#session-history-rest-api).

### fork_session

When `unstable-session-fork` is active, the agent advertises `fork` in `session_capabilities`. The IDE can call `fork_session` to branch an existing session.

The fork operation:

1. Looks up the source session — in memory or in the SQLite store.
2. Creates a new `ConversationId` for the forked session.
3. Copies all persisted events from the source ACP session record (async, does not block the response).
4. Copies messages and summaries from the source conversation to the new conversation (async).
5. Spawns a fresh agent loop for the new session starting from the forked state.
6. Returns the new session ID and any available model config options.

The source session remains active and unchanged. Both sessions are independent after the fork — each writes to its own conversation.

```jsonc
// Request
{ "method": "fork_session", "params": { "session_id": "<source-id>", "cwd": "/workspace" } }

// Response
{ "session_id": "<new-forked-id>", "config_options": [...] }
```

> **Note:** The event copy is performed asynchronously. There is a brief window where the new session's agent loop starts before all events are written to SQLite.

### resume_session

The agent advertises `resume` in `session_capabilities`. The IDE can call `resume_session` to reattach to a previously persisted session.

The resume operation:

1. Checks whether the session is already active in memory — if so, returns immediately (no-op).
2. Verifies the session exists in SQLite.
3. Looks up the session's `conversation_id` (creates one for legacy sessions without it).
4. Spawns a fresh agent loop for the session **without** replaying historical events through the loop. The session's stored conversation history is preserved in SQLite and accessible via `_session/get`.

```jsonc
// Request
{ "method": "resume_session", "params": { "session_id": "<persisted-id>", "cwd": "/workspace" } }

// Response (empty on success)
{}
```

Use `resume_session` to continue a session after a Zeph process restart, or to open a background session for inspection without disturbing its history.

### usage tracking (unstable-session-usage)

`unstable-session-usage` is **enabled by default**. After each LLM response Zeph emits a `UsageUpdate` session notification with token counts for the turn.

| Field | Description |
|-------|-------------|
| `used` | Total tokens currently in context (input + output) |
| `size` | Provider context window size in tokens |
| `cost` | Session-cumulative estimated cost as `{ amount, currency: "USD" }`; omitted while the cost is zero |

```jsonc
// Zeph → IDE (SessionUpdate notification)
{
  "sessionUpdate": "usage_update",
  "used": 5600,
  "size": 144000
}
```

The cost is display-only: `[cost] max_daily_cents` is not enforced for ACP sessions. With `[cost] enabled`, ACP sessions also write usage rows to the database. A final cumulative `usage_update` is sent when the session closes.

IDEs that handle `UsageUpdate` can render a context percentage badge (e.g. `4% · 5.6k / 144k`). Fields not supported by the active provider are omitted.

> **Note:** IDE support for `UsageUpdate` varies. As of early 2026, Zed does not yet wire up `UsageUpdate` from ACP agents to its context window UI. The notification is sent per protocol spec and will be rendered automatically once the IDE adds support.

### project rules

On `session/new` Zeph populates `_meta.projectRules` in the response with the basenames of instruction files loaded at startup:

- `.claude/rules/*.md` files found in the session working directory
- Skill files registered in `[skills] paths`

```jsonc
// Zeph → IDE (NewSessionResponse _meta)
{
  "_meta": {
    "projectRules": [
      { "name": "rust-code.md" },
      { "name": "dependencies.md" },
      { "name": "testing.md" }
    ]
  }
}
```

The list is computed once at session start; hot-reload changes are not reflected until the session is re-opened.

> **Note:** The `_meta.projectRules` field is a Zeph extension. As of early 2026, Zed's "N project rules" badge is populated from its own local project context (`.zed/rules/` files) rather than from the ACP response. IDEs that implement `_meta.projectRules` parsing will display this data automatically.

### model picker (unstable-session-model)

When `unstable-session-model` is compiled in, the IDE can request a model change at any point during a session:

```jsonc
// IDE → Zeph
{ "method": "set_session_model", "params": { "session_id": "...", "model": "quality:claude-opus-5-6" } }

// Zeph emits a SetSessionModel notification
{
  "method": "notifications/session",
  "params": {
    "session_id": "...",
    "update": { "type": "set_session_model", "model": "quality:claude-opus-5-6" }
  }
}
```

The model change takes effect on the next prompt. The new model must appear in `available_models` in `config.toml`; requests to switch to an unlisted model are rejected with an `invalid_params` error.

### session title (unstable-session-info-update)

When `unstable-session-info-update` is compiled in, Zeph generates a short session title after the first completed exchange and emits a `SessionInfoUpdate` notification:

```jsonc
{
  "method": "notifications/session",
  "params": {
    "session_id": "...",
    "update": {
      "type": "session_info_update",
      "title": "Refactor auth middleware"
    }
  }
}
```

The title is generated by a lightweight LLM call using the first user message and assistant response as input. It is emitted once per session; subsequent turns do not trigger an update. IDEs display the title in their conversation history or session list.

## Plan updates during orchestration

When Zeph runs an orchestrator turn (multi-step reasoning with sub-agents), it emits `SessionUpdate::Plan` notifications to give the IDE real-time visibility into what the orchestrator intends to do:

```jsonc
{
  "method": "notifications/session",
  "params": {
    "session_id": "...",
    "update": {
      "type": "plan",
      "steps": [
        { "id": "1", "description": "Read src/auth.rs", "status": "pending" },
        { "id": "2", "description": "Identify token validation logic", "status": "pending" },
        { "id": "3", "description": "Propose refactor", "status": "pending" }
      ]
    }
  }
}
```

As steps execute, subsequent `plan` updates carry revised `status` values (`in_progress`, `completed`, `failed`). The IDE can render these as a collapsible plan panel or inline progress indicators.

Plan updates are emitted by the orchestrator automatically — no configuration is required. They are only produced during multi-step turns; single-turn prompts produce no plan notifications.

## Subagent IDE visibility

When Zeph runs a [sub-agent](sub-agents.md) during an orchestrator turn, the IDE receives structured updates for every tool call made inside that subagent. Two mechanisms work together to give the IDE full visibility: subagent nesting via `parentToolUseId` and file-follow via `ToolCallLocation`.

### Subagent nesting (parentToolUseId)

When the orchestrator spawns a subagent, it injects the parent tool call UUID into the subagent's `AcpContext`:

```rust
# // AcpContext field — set by the orchestrator before spawning the subagent session
pub parent_tool_use_id: Option<String>,
```

Every `LoopbackEvent::ToolStart` and `LoopbackEvent::ToolOutput` emitted by the subagent carries this UUID. The `loopback_event_to_updates` function serializes it into `_meta.claudeCode.parentToolUseId` on both the `ToolCall` (InProgress) and `ToolCallUpdate` (Completed/Failed) notifications:

```jsonc
// ToolCall notification emitted when the subagent starts a tool call
{
  "method": "notifications/session",
  "params": {
    "session_id": "...",
    "update": {
      "type": "tool_call",
      "tool_call_id": "child-uuid",
      "title": "cargo test",
      "status": "in_progress",
      "_meta": {
        "claudeCode": { "parentToolUseId": "parent-uuid" }
      }
    }
  }
}
```

IDEs that understand this field (Zed, VS Code with an ACP extension) nest the subagent's tool call card under the parent tool call card in the conversation view. Top-level (non-subagent) sessions leave `parent_tool_use_id` as `None` and the field is omitted.

### File following (ToolCallLocation)

When a tool call touches a file — for example, `read_file` or `write_file` — the `ToolOutput` struct carries the absolute path in its `locations` field:

```rust
pub struct ToolOutput {
    // ... other fields ...
    /// Absolute file paths touched by this tool call.
    pub locations: Option<Vec<String>>,
}
```

`AcpFileExecutor` populates `locations` with the absolute path of the file it reads or writes. The `loopback_event_to_updates` function maps each path to an `acp::ToolCallLocation` and attaches it to the `ToolCallUpdate`:

```jsonc
{
  "method": "notifications/session",
  "params": {
    "session_id": "...",
    "update": {
      "type": "tool_call_update",
      "tool_call_id": "xyz789",
      "status": "completed",
      "locations": [
        { "filePath": "/home/user/project/src/auth.rs" }
      ]
    }
  }
}
```

IDEs use this to move the editor cursor to the relevant file as the agent works. In Zed, the editor pane scrolls to the file automatically. In VS Code, the ACP extension can open the file in a side panel.

Multiple paths are supported when a single tool call touches more than one file (for example, a diff or rename operation). Empty or `None` `locations` fields are omitted from the notification — no empty array is sent.

## Slash commands

Zeph advertises built-in slash commands to the IDE via `AvailableCommandsUpdate`. When the user types `/` in the IDE input, it can display the command list as autocomplete suggestions.

Advertised commands:

| Command | Description |
|---------|-------------|
| `/help` | List all available slash commands |
| `/model` | Show the current model or switch to a different one (`/model claude:claude-opus-4-8`) |
| `/mode` | Show or change the session mode (`/mode architect`) |
| `/clear` | Not available over ACP: the reply says to start a new session, and nothing is deleted |
| `/compact` | Summarize and compress the conversation history to reduce token usage |

`AvailableCommandsUpdate` is emitted at session start and whenever the command set changes (for example, after a mode switch that enables or disables commands). The IDE receives it as a session notification:

```jsonc
{
  "method": "notifications/session",
  "params": {
    "session_id": "...",
    "update": {
      "type": "available_commands_update",
      "commands": [
        { "name": "/help",    "description": "List all available slash commands" },
        { "name": "/model",   "description": "Show or switch the active LLM model" },
        { "name": "/mode",    "description": "Show or change the session mode" },
        { "name": "/compact", "description": "Summarize conversation history" }
      ]
    }
  }
}
```

Slash commands are dispatched server-side. The IDE sends the raw text (e.g., `/model ollama:llama3`) as a normal user message; Zeph intercepts it before the LLM call and executes the corresponding handler.

## LSP diagnostics context injection

In Zed and other IDEs that expose LSP diagnostics over ACP, Zeph can automatically inject the current file's diagnostics into the prompt context. To request diagnostics, include `@diagnostics` anywhere in the user message:

```
Why does @diagnostics show an unused variable warning in auth.rs?
```

When Zeph sees `@diagnostics`, it requests the active diagnostics from the IDE via the `get_diagnostics` extension method, formats them as a structured block, and prepends the block to the prompt before sending it to the LLM:

```
[LSP Diagnostics]
src/auth.rs:42:5  warning  unused variable: `token`  [unused_variables]
src/auth.rs:67:1  error    mismatched types: expected `bool`, found `()`  [E0308]
```

If the IDE returns no diagnostics, the `@diagnostics` mention is silently removed and the prompt proceeds without a diagnostics block.

> **Note:** `@diagnostics` requires the IDE to support the `get_diagnostics` extension method. Zed supports it natively. Other editors may need a plugin or updated ACP client. If the IDE does not implement `get_diagnostics`, Zeph logs a `WARN` and continues without injecting the block.

### ACP LSP Extension

Beyond `@diagnostics`, Zeph supports a full LSP extension via ACP `ext_method` and `ext_notification`. When the IDE advertises `meta["lsp"]` during `initialize`, Zeph gains access to hover, definition, references, diagnostics, document symbols, workspace symbol search, and code actions -- all proxied through the IDE's active language server.

The extension also supports push notifications: the IDE can send `lsp/publishDiagnostics` to update a bounded diagnostics cache, and `lsp/didSave` to trigger automatic diagnostics refresh.

Configuration is under `[acp.lsp]`. See the [LSP Code Intelligence guide](../guides/lsp.md#acp-lsp-extension) for full details on supported methods, capability negotiation, and configuration options.

## Native file tools

When the IDE advertises the `fs.readTextFile` capability, `AcpFileExecutor` exposes two native file tools that run on the **agent filesystem** instead of delegating to the IDE:

| Tool | Description | Parameters |
|------|-------------|------------|
| `list_directory` | List directory entries with `[dir]`/`[file]`/`[symlink]` labels | `path` (required) |
| `find_path` | Find files matching a glob pattern | `path` (required), `pattern` (required) |

Both tools enforce absolute-path validation and reject traversal components (`..`). `find_path` caps results at 1000 entries to prevent runaway output.

### ToolFilter

`ToolFilter` is a compositor that wraps the local `FileExecutor` and suppresses its `read`, `write`, and `glob` tools when `AcpFileExecutor` provides IDE-proxied alternatives. This prevents tool duplication in the model's context window — the LLM sees only one set of file tools, not two overlapping sets.

The `ToolFilter` is wired into the ACP session executor composition automatically when the IDE advertises the native file capability. No configuration is required.

## Permission gate hardening

The ACP shell executor (`AcpShellExecutor`) applies several hardening layers before presenting a command to the IDE permission gate:

| Check | Description |
|-------|-------------|
| Blocklist | Same `DEFAULT_BLOCKED_COMMANDS` as the local `ShellExecutor`; both executors share the public API |
| Subshell injection | Commands containing `$(` or backtick characters are rejected before pattern matching (SEC-ACP-C1) |
| Args-field bypass | `effective_shell_command()` extracts the inner command from `bash -c <cmd>` and checks it against the blocklist — prevents sneaking a blocked command through the `-c` argument (SEC-ACP-C2) |
| Binary extraction | `extract_command_binary()` strips transparent prefixes (`env`, `command`, `exec`) and uses the resolved binary as the permission cache key — "Allow always" for `git` cannot auto-approve `rm` |

### ToolPermission TOML

Permission decisions can be persisted with per-binary pattern support:

```toml
[tools.bash.patterns]
git = "allow"
rm = "deny"
```

`deny` patterns refuse the call — the IDE is never consulted and the command is blocked immediately.

The values are `allow`, `deny` (or `reject`) and `ask`. When the file cannot be read or parsed, or holds an unknown key or value (`"Deny"`, for example), Zeph logs a warning, holds the session at `suggest` so that every gated call prompts, applies the entries it can read, and does not write the file.

> [!WARNING]
> Deny rules run before the IDE permission prompt. A command covered by one fails without user interaction. Use them only for commands you are certain must never execute.

### Deny rules

For `bash` and `bash_stdin`, the programs denied in the permission file are refused at every [auto-approve level](#auto-approve-levels). Denied programs are the `deny` patterns under `[tools.bash.patterns]`, the `deny` patterns stored under a program's own name (what "Reject always" writes), and plain entries such as `rm = "deny"`. A plain entry that names a tool of the agent, such as `read_file` or `web_scrape`, denies no program.

Zeph looks for them in everything the text may run: each command of a list or pipeline, substitutions, scripts given to a shell or to `eval`, and programs started by wrappers such as `sudo`, `env`, `xargs` or `find -exec`. Data written with `bash_stdin` is read the same way, with CR as a line end. It counts as text that cannot be analysed unless it is one complete line of printable text: no second line, control character, trailing backslash or unclosed quote, and a line end. A text longer than 64 KiB is not read at all and counts as text that cannot be analysed.

> [!IMPORTANT]
> Reading a command this way is best effort, not a guarantee. The deny rules and the default blocklist guard against mistakes; they are not a sandbox. Use `suggest`, or a sandbox of the operating system, when a program must not run without your approval.

The first matching row applies:

| Case | `suggest`, `auto-edit` | `full-auto` |
|------|------------------------|-------------|
| The `command` of a `bash` call, or the `-c` script of a shell, is on the default command blocklist (`sudo`, `curl` and so on) | refused | refused |
| The text may run a denied program | refused | refused |
| `bash_stdin = "deny"` and the call writes to a terminal | refused | refused |
| `[tools.bash]` has `default = "deny"`, and a program has no `allow` of its own or the text cannot be analysed | refused | refused |
| Some program is denied and the text cannot be analysed (for example `eval "$X"`) | the client is asked | refused |
| A blocklisted program is run in another way (named in `args` of `nice`, say), or terminal input is on the blocklist | stored decision or prompt | refused |
| Terminal input is not one complete line of plain text, or the text is longer than 64 KiB, and nothing is denied | stored decision or prompt | the client is asked |

With `default = "deny"`, wrappers and shells need an `allow` of their own too, and so does every word of terminal input that reads as a command.

When the client is asked because the text cannot be analysed, an earlier "Allow always" is not applied, except one given for the exact same text of a shell interpreter call or of terminal input.

Limits:

- Zeph reads the text, not what runs. What a script file, an alias, a function from a startup file, another interpreter (`python -c`) or a wrapper that is not known to Zeph runs is not seen.
- The reading errs towards more names, so a deny rule can refuse a harmless command: with `rm` denied, `command -v rm` is refused, and there is no prompt to override it. In the same way the default blocklist can refuse `command -v curl` at `full-auto`.

`write_file = "deny"` refuses file writes at every level. MCP tools and local tools do not consult these rules.

> [!NOTE]
> A missing or unconfigured `AcpShellExecutor` permission gate is logged as a `tracing::warn` at construction time. All shell commands still execute correctly, but user confirmation prompts are skipped.

## Security

- **Session IDs** — validated against `[a-zA-Z0-9_-]`, max 128 characters
- **Path traversal** — `_agent/working_dir/update` rejects paths containing `..`
- **Import cap** — session import limited to 10,000 events per request
- **Tool permissions** — optionally persisted to `permission_file` so users don't re-approve tools on every session
- **Bearer auth** — see [Bearer authentication](#bearer-authentication) above
- **Atomic slot reservation** — `max_sessions` enforced without TOCTOU race; see [WebSocket transport](#websocket-transport) above
- **ResourceLink SSRF defense** — `http(s)://` resource links are subject to DNS-based private IP rejection (RFC 1918, RFC 6598 CGNAT, loopback, link-local); redirects are disabled; DNS resolution failure is fail-closed
- **ResourceLink cwd boundary** — `file://` resource links are canonicalized and must reside within the session working directory; symlink escapes are rejected

## Troubleshooting

**Log lines appear in the editor's response stream (stdio transport)**

In stdio transport mode, Zeph writes WARN/ERROR tracing output explicitly to stderr so it does not pollute the NDJSON stream on stdout. If your editor shows garbled text or JSON parse errors, verify you are running a recent build. Older builds wrote log lines to stdout, breaking NDJSON parsing in Zed, VS Code, and Helix.

**Zeph binary not found by the editor**

Ensure `zeph` is in your shell `PATH`. Test with:

```bash
which zeph
zeph --acp-manifest
```

If using a custom install path, specify the full path in the editor config.

**Connection drops or no response**

Check that your `config.toml` has a valid LLM provider configured. Zeph needs at least one working provider to process prompts. Run `zeph` in CLI mode first to verify your setup works.

**HTTP transport: "address already in use"**

Another process is using the bind port. Change the port:

```bash
zeph --acp-http --acp-http-bind 127.0.0.1:9090
```

**Sessions accumulate in memory**

Idle sessions are automatically reaped after `session_idle_timeout_secs` (default: 30 minutes). Lower this value if memory is a concern.

**Terminal commands hang**

If a terminal command does not complete, Zeph sends `kill_terminal` after `[acp.timeouts] terminal_secs` (default: 120 s). Reduce this value in `config.toml` if you need faster timeout behavior:

```toml
[acp.timeouts]
terminal_secs = 30
```

## Session Close Handler

Zeph implements the `session/close` ACP method for explicit session teardown. When an IDE sends `session/close`, Zeph:

1. Cancels any active agent turn for that session
2. Persists final session state to SQLite
3. Removes the session from the LRU map
4. Fires any registered `SubagentStop` hooks

This is cleaner than relying on idle reaping and ensures state is saved immediately.

Idle reaping and eviction at `max_sessions` persist a session the same way, in the background. While a session is still being saved, `session/load`, `session/resume` and `session/delete` of its id fail with "session is closing" (at most about 17 seconds).

`session/delete` and the deprecated `_session/delete` stop the session's agent, then remove the persisted session. No summary or digest of the deleted conversation is made.

When the connection ends, the open sessions are saved the same way: saving gets at most 20 seconds, and releasing the IDE MCP servers, which starts at once, at most 10 more. A client that reconnects and opens a session that is still being saved waits for it (at most 20 seconds).

Stopping the server with `SIGTERM` or `Ctrl-C` closes its connections the same way before the process exits, and a terminal command still running over stdio is killed and released first. A second signal exits at once without waiting.

`session/cancel` also ends a prompt that is still fetching resource links.

## Capability Advertisement

During the `initialize` handshake, Zeph advertises its supported capabilities to the IDE. The advertised set includes: `prompt`, `cancel`, `load_session`, `set_session_mode`, `config_options`, `ext_methods`, and conditionally `elicitation` (when MCP elicitation is enabled).

The `authMethods` field in the manifest is populated based on whether bearer token authentication is configured.

## Agent Discovery Endpoint

Zeph exposes a `GET /agent.json` endpoint on the HTTP transport that returns a JSON agent card compatible with agent discovery protocols. The card includes the agent name, version, description, supported capabilities, and transport endpoints.

## SessionInfoUpdate with Current Model

When the active model changes (via `/model` command, ACP `set_session_config_option`, or provider fallback), Zeph emits a `SessionInfoUpdate` notification containing the current model name. IDEs can use this to update their model indicator in real time.

## ACP 0.11 Migration and Builder API

Zeph now uses the ACP 0.11 builder API for agent spawning. The `Agent.builder()` pattern replaces direct `impl acp::Agent` construction, and all future connections use the `run_agent()` helper. This migration brings:

- Improved API ergonomics and type safety
- `Arc<ConnectionTo<Client>>` instead of `Rc<RefCell>`
- All `!Send` constraints removed; sessions run on plain `tokio::spawn` without needing `LocalSet`
- Better tracing instrumentation via `instrument(span)` on all four session spawning paths

The public API remains stable — this is an implementation detail that IDE clients do not need to change for.

## ACP Sub-Agent Spawning

Zeph now supports spawning child processes as ACP sub-agents via the `zeph acp run-agent` CLI command (feature-gated behind `acp`):

```bash
zeph acp run-agent --command "<CMD>" [--prompt "<TEXT>"] [--cwd "<DIR>"] [--timeout "<SECS>"]
```

Sub-agents:
- Run in environment-isolated child processes (no `ZEPH_*` secrets leak)
- Communicate over stdio using the ACP protocol
- Support graceful cancellation via `session/cancel`
- Are visible to parent agents for orchestrated multi-agent workflows

## ACP Configuration Enhancements

### Additional Directories Allowlist

Restrict which filesystem paths an ACP session is allowed to access:

```toml
[acp]
additional_directories = ["/workspace", "/tmp"]
```

Requests to access paths outside this list are rejected at session start.

### Auth Methods Configuration

Strict validation of authentication methods at startup:

```toml
[acp]
auth_methods = ["agent"]  # Only "agent" is accepted (default and only MVP option)
```

Unknown methods are rejected with a clear error. Feature-gated by `unstable-auth-methods`.

### Message IDs Echo

When enabled, the client's `message_id` from the prompt is echoed back on all streamed chunks and the `PromptResponse`, enabling full message correlation:

```toml
[acp]
message_ids_enabled = true
```

### CLI Overrides

All three ACP configuration options can be overridden at runtime:

```bash
zeph --acp-additional-dir /workspace --acp-additional-dir /tmp \
     --acp-auth-method agent \
     --acp-message-ids
```

CLI values take precedence over config file values.

### TUI Commands

New read-only commands in TUI command palette:

| Command | Description |
|---------|-------------|
| `/acp dirs` | List configured additional directories |
| `/acp auth-methods` | Show configured auth methods |
| `/acp status` | Show ACP server status |

## Protocol Version

Zeph builds on the `agent-client-protocol` SDK `~5.5.1` (patch updates only). The SDK's schema types are re-exported through it, so there is no separate `agent-client-protocol-schema` dependency.
