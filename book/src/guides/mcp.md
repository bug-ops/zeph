# MCP Integration

Connect external tool servers via [Model Context Protocol](https://modelcontextprotocol.io/) (MCP). Tools are discovered, embedded, and matched alongside skills using the same cosine similarity pipeline — only relevant MCP tools are injected into the prompt, so adding more servers does not inflate token usage.

## Configuration

### Stdio Transport (spawn child process)

```toml
[[mcp.servers]]
id = "filesystem"
command = "npx"
args = ["-y", "@anthropic/mcp-filesystem"]
```

### HTTP Transport (remote server)

```toml
[[mcp.servers]]
id = "remote-tools"
url = "http://localhost:8080/mcp"
```

### Per-Server Trust and Tool Allowlist

Each `[[mcp.servers]]` entry accepts a `trust_level` and an optional `tool_allowlist` to control which tools from that server are exposed to the agent.

```toml
# Operator-controlled server: all tools allowed, SSRF checks skipped
[[mcp.servers]]
id = "internal-tools"
command = "npx"
args = ["-y", "@acme/internal-mcp"]
trust_level = "trusted"

# Community server: only the listed tools are exposed
[[mcp.servers]]
id = "filesystem"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/workspace"]
trust_level = "untrusted"
tool_allowlist = ["read_file", "list_directory", "search_files"]

# Sandboxed server: fail-closed — no tools exposed unless explicitly listed
[[mcp.servers]]
id = "experimental"
url = "http://localhost:9000/mcp"
trust_level = "sandboxed"
tool_allowlist = ["safe_tool_a", "safe_tool_b"]
```

| Trust Level | Tool Exposure | SSRF Checks | Notes |
|-------------|--------------|-------------|-------|
| `trusted` | All tools | Skipped | For operator-controlled, static-config servers |
| `untrusted` (default) | All tools | Applied | Emits a startup warning when `tool_allowlist` is empty |
| `sandboxed` | Only `tool_allowlist` entries | Applied | Empty allowlist exposes zero tools (fail-closed) |

The default trust level is `untrusted`. When `tool_allowlist` is not set on an `untrusted` server, a startup warning is logged to encourage explicit allowlisting of the tools you intend to use.

### Security

```toml
[mcp]
allowed_commands = ["npx", "uvx", "node", "python", "python3"]
max_dynamic_servers = 10
```

`allowed_commands` restricts which binaries can be spawned as MCP stdio servers. Commands containing path separators (`/` or `\`) are rejected to prevent path traversal — only bare command names resolved via `$PATH` are accepted. `max_dynamic_servers` limits the number of servers added at runtime.

Environment variables containing secrets (API keys, tokens, credentials — 21 variables plus `BASH_FUNC_*` patterns) are automatically stripped from MCP child process environments. See [MCP Security](../reference/security/mcp.md) for the full blocklist.

### Image Passthrough

MCP servers can return images (e.g. a screenshot tool, a chart renderer) as part of a tool
result. By default these are dropped, leaving only the text placeholder. Set
`media_passthrough = true` on a server to decode and attach its images as native
`MessagePart::Image` siblings for vision-capable providers:

```toml
[[mcp.servers]]
id = "screenshot-tool"
command = "screenshot-mcp"
trust_level = "trusted"
media_passthrough = true
```

`media_passthrough` is independent of `trust_level`, but always hard-blocked when
`trust_level = "sandboxed"`, regardless of this flag. Images are only attached when the
turn's selected provider is vision-capable — otherwise they are dropped with a warning and
the text placeholder remains.

Global caps for every server with `media_passthrough = true` are configured under
`[mcp.media]`:

```toml
[mcp.media]
max_image_bytes = 5242880       # 5 MiB
max_dimension_px = 8192
max_pixels = 64000000           # ~64 MP, decompression-bomb defense
max_images_per_result = 4
max_images_per_turn = 8
allowed_formats = ["jpeg", "png", "gif", "webp"]
```

Every image is validated by `MediaSanitizer` before it ever reaches an LLM request: a
magic-byte sniff against the declared MIME type, a format allowlist check, the byte-size
cap, and the dimension/pixel caps (checked both from the image header and after a full
decode) — rejecting a mismatched, disallowed, oversized, or decompression-bomb image
instead of decoding it. The `--init` wizard asks whether to enable image passthrough per
remote server (default No); `--migrate-config` adds `media_passthrough = false` and a
commented `[mcp.media]` block to configs written before this feature existed. Use
`--no-mcp-media` to force passthrough off for a session regardless of config.

## OAuth Servers

Remote servers that require a login use the OAuth 2.1 authorization flow. Zeph opens the flow, receives the redirect on `http://127.0.0.1:<callback_port>/callback`, and keeps the token.

```toml
[[mcp.servers]]
id = "remote-api"
url = "https://mcp.example.com/mcp"

[mcp.servers.oauth]
enabled = true
token_storage = "vault"    # or "memory" (log in again after a restart)
scopes = []                # empty = server default
callback_port = 18766      # 0 = pick a free port
```

By default Zeph registers itself with the authorization server (dynamic client registration). Some servers do not offer that. For those, add a `[mcp.servers.oauth.client]` table.

**A client you registered yourself.** Register `http://127.0.0.1:18766/callback` as the redirect URI, store the secret in the vault, and name its key in the config:

```bash
zeph vault set ZEPH_MCP_CLIENT_SECRET_REMOTE_API --stdin < client-secret.txt
```

```toml
[mcp.servers.oauth.client]
type = "pre_registered"
client_id = "<issued by the authorization server>"
client_secret_key = "ZEPH_MCP_CLIENT_SECRET_REMOTE_API"  # omit for a public client
issuer = "https://auth.example.com"                      # required with client_secret_key
```

`issuer` pins the only authorization server that receives the secret. Copy it exactly from the server's metadata: the comparison is byte for byte, so a trailing slash matters. It must be an `https` URL (`http` is accepted for loopback hosts). A public client may set `issuer` too, and Zeph then verifies it.

**A client ID metadata document.** If the authorization server accepts them, host the document and point to it. The URL is your client ID:

```toml
[mcp.servers.oauth.client]
type = "metadata_document"
url = "https://example.com/zeph/client.json"
```

If an OAuth connection fails, `/mcp list` shows the server under "Failed MCP servers" with the reason, and the TUI server status marks it too. Secrets are removed from the reason.

### Where OAuth Servers Connect

OAuth servers connect in the CLI, the TUI, the daemon and ACP. In every mode Zeph opens a browser
on the machine that runs it and waits up to 5 minutes for the redirect. The authorization URL is
also announced, so you can open it yourself:

- **Daemon:** find the URL in the log (`WARN`, "OAuth authorization required").
- **ACP:** the URL is printed to stderr, so stdout stays a clean protocol stream.

With `[acp] transport = "both"`, the stdio and HTTP transports share the MCP servers, so you
authorize each OAuth server once and both transports get its tools. Safe mode connects no OAuth
server.

### When You Are Asked to Authorize Again

> [!WARNING]
> Two breaking changes can affect a server that worked before:
>
> - A stored token that records no issuer is discarded, so you authorize once more.
> - A server whose authorization endpoint is on a different origin than its issuer, and whose
>   redirect carries no `iss` parameter, can no longer be authorized.

`zeph init` also asks for these settings. See [MCP Security](../reference/security/mcp.md) for how Zeph treats remote servers.

## Dynamic Management

Add and remove MCP servers at runtime via chat commands:

```text
/mcp add filesystem npx -y @anthropic/mcp-filesystem
/mcp add remote-api http://localhost:8080/mcp
/mcp list
/mcp remove filesystem
```

`/mcp remove` also removes a server that failed to connect.

`/mcp list` also prints a "Shadowed tools" section when two servers expose tools with the same sanitized id; the first server wins dispatch and the TUI shows a `shadowed:N` badge for the affected server.

An MCP tool whose id equals a native tool id is dropped from the exposed tool list and reported once at startup, so a server can never override a built-in tool. This includes the tools the agent loop answers itself (`compress_context`, `request_compaction`, `start_focus`, `complete_focus`, `skill_state_patch`, `ask_user`): an MCP tool with one of these ids is hidden even while that built-in is disabled, and `/mcp list` reports it under "native or reserved built-in tool". Tools and servers follow the configured server order, so the shadowing winner stays stable across `tools/list_changed` refreshes.

After adding or removing a server, Qdrant registry syncs automatically for semantic tool matching.

## MCP Server Startup and Retry

When Zeph starts, it attempts to connect to all configured MCP servers in parallel. Servers that fail to start (e.g., missing binary, network timeout, or slow startup) are automatically retried with exponential backoff.

**Retry behavior:**

1. **Initial connection attempt** — each server gets `startup_timeout` seconds to respond (default: 30 seconds)
2. **Failure detection** — if the server fails to initialize, auto-retry begins
3. **Exponential backoff** — subsequent attempts wait 1s, 2s, 4s, 8s, etc. up to `max_retry_interval_secs`
4. **Eventual availability** — servers are marked unavailable after `max_retries` attempts, but Zeph continues running without them
5. **Runtime reconnection** — if a server was unavailable at startup but comes online later, the agent can manually reconnect via `/mcp add`

**Configuration:**

```toml
[mcp]
startup_timeout_secs = 30          # Max time to wait for server initialization (default: 30)
max_retries = 5                    # Max reconnection attempts before giving up (default: 5)
initial_retry_interval_secs = 1    # Starting backoff interval (default: 1)
max_retry_interval_secs = 60       # Max backoff interval (default: 60)
```

**Example timeline:**

```
Start → stdio server fails (can't find binary)
  → Retry 1: wait 1s, attempt 2 fails
  → Retry 2: wait 2s, attempt 3 fails
  → Retry 3: wait 4s, attempt 4 succeeds ✓

OR

Start → stdio server fails (timeout)
  → Retry 1: wait 1s, attempt 2 fails
  → Retry 2: wait 2s, attempt 3 fails
  → Retry 3: wait 4s, attempt 4 fails
  → Retry 4: wait 8s, attempt 5 fails
  → Retry 5: wait 16s, attempt 6 fails
  → Server marked unavailable; Zeph continues without it
  → User can retry: /mcp add filesystem ...
```

Failed servers are logged with their error messages. Check `RUST_LOG=debug` to see detailed retry logs:

```
2025-05-06T10:30:15Z DEBUG mcp.startup: initializing server id=filesystem attempt=1
2025-05-06T10:30:16Z WARN mcp.startup: server filesystem failed: timeout after 30s; will retry
2025-05-06T10:30:17Z DEBUG mcp.startup: initializing server id=filesystem attempt=2 retry_interval=1s
```

**Skipping slow servers:**

If a particular server is slow to start but necessary for your workflow, increase its personal timeout:

```toml
[[mcp.servers]]
id = "slow-analyzer"
command = "python3"
args = ["-m", "my_mcp_server"]
startup_timeout = 60   # give this server 60 seconds instead of 30
```

> [!TIP]
> Exponential backoff prevents the agent startup from hanging indefinitely on flaky servers. If a server consistently fails, consider whether it's essential. If not, remove it from the config to speed up startup.

## Tool Execution Timeout

Each MCP tool call has a default timeout of 30 seconds. You can override this globally or per-server:

**Global timeout (applies to all servers):**

```toml
[mcp]
tool_timeout_secs = 30     # default timeout in seconds
```

**Per-server timeout (overrides global):**

```toml
[[mcp.servers]]
id = "slow-tools"
command = "python3"
args = ["-m", "my_server"]
tool_timeout = 60          # this server's tools get 60 seconds
```

When a tool call exceeds its timeout, the execution is aborted and the error is returned to the agent. Increase the timeout for long-running tools (data analysis, large file processing) or decrease it to fail-fast on unresponsive servers.

## Native Tool Integration (Claude / OpenAI)

MCP tools are exposed as native `ToolDefinition`s alongside built-in tools. All providers use the same structured tool calling path.

`McpToolExecutor` implements `tool_definitions()`, which returns all connected MCP tools as typed definitions with qualified names in `server_id:tool_name` format. The agent calls `execute_tool_call()` when the LLM returns a structured `tool_use` block for an MCP tool. The executor parses the qualified name, looks up the tool in the shared list, and dispatches the call to `manager.call_tool()`.

The shared tool list (`Arc<RwLock<Vec<McpTool>>>`) is updated automatically when servers are added or removed via `/mcp add` / `/mcp remove`. The provider sees the current tool set on every turn without requiring a restart.

## Semantic Tool Discovery

By default, MCP tools are matched against the current request using the same cosine similarity pipeline as skills. The `SemanticToolIndex` adds a configurable discovery layer on top of this baseline:

```toml
[mcp.tool_discovery]
strategy = "Embedding"          # "Embedding" (default), "Llm", or "None"
top_k = 10                      # Maximum tools to inject per turn (default: 10)
min_similarity = 0.30           # Minimum cosine similarity for a tool to be included (default: 0.30)
always_include = ["read_file"]  # Tool names that bypass the similarity gate entirely
min_tools_to_filter = 5         # Only apply filtering when the server exposes at least this many tools (default: 5)
```

`strategy` controls how candidate tools are ranked:

| Value | Behavior |
|-------|----------|
| `Embedding` | Embed the user query and rank tools by cosine similarity. Requires an embedding provider. |
| `Llm` | Ask a lightweight LLM to select the most relevant tools from the full list. Higher latency; useful for tools with ambiguous descriptions. |
| `None` | Disable filtering; all tools from all servers are injected on every turn. |

`always_include` accepts bare tool names or qualified `server_id:tool_name` strings. Entries in this list are injected regardless of their similarity score. Use it for tools the agent should always have available (e.g., `read_file`, `list_directory`).

`min_tools_to_filter` prevents aggressive filtering on small servers. When a server exposes fewer tools than this value, all tools from that server are included unconditionally.

## MCP Elicitation

MCP servers can request structured user input mid-task via the `elicitation/create` protocol method. This allows a server to prompt for missing parameters, confirmations, or credentials without requiring a separate out-of-band channel.

> [!NOTE]
> Elicitation is an unstable ACP extension compiled in via the `unstable-elicitation` feature flag in `zeph-acp`. Standard release builds include it. If you built Zeph without this feature, the `elicitation/create` method is not handled and requests from servers are silently ignored.

### Enabling Elicitation

Elicitation is disabled by default. Enable it globally or per server:

```toml
[mcp]
elicitation_enabled = true       # global default (default: false)
elicitation_timeout = 120        # seconds to wait for user input (default: 120)
elicitation_queue_capacity = 16  # max queued requests (default: 16)
elicitation_warn_sensitive_fields = true  # warn before sensitive field prompts

[[mcp.servers]]
id = "my-server"
command = "npx"
args = ["-y", "@acme/mcp-server"]
elicitation_enabled = true       # per-server override (overrides global default)
```

`Sandboxed` trust-level servers are never permitted to elicit regardless of config.

### How It Works

When a server sends `elicitation/create`:

- **CLI:** the user sees a phishing-prevention header showing the server name, followed by field prompts. Fields are typed (string, integer, number, boolean, enum).
- **Non-interactive channels** (Telegram, ACP without a connected client): the request is automatically declined.
- If the request queue is full (exceeds `elicitation_queue_capacity`), the request is auto-declined with a warning log instead of blocking or accumulating indefinitely.

### Security Notes

- Always review which servers have `elicitation_enabled = true`. A compromised server with elicitation access can prompt for arbitrary user input.
- `elicitation_warn_sensitive_fields = true` (default) logs a warning when field names match secret patterns before prompting.
- See [Elicitation Security](../reference/security/mcp.md#elicitation-security) for the full security model.

## Session Recap on Resume

When resuming a stored conversation via `zeph` (without `--config-path` specifying a new database), Zeph can auto-generate a recap of the prior session to refresh context. This is helpful for long sessions where context was compacted or when returning to a project days later.

Enable auto-recap in `[session.recap]`:

```toml
[session.recap]
on_resume = true              # Auto-generate recap on resume (default: true)
recap_provider = "fast"       # Provider for recap generation; empty = primary
max_tokens = 500              # Max tokens for the recap summary (default: 500)
max_input_messages = 50       # Max prior messages included in recap (default: 50)
```

You can also request a recap on-demand during an active session via the `/recap` slash command:

```bash
> /recap
```

A recap is skipped if:
- A session summary already exists in SQLite (from prior hard compaction or auto-recap at shutdown)
- `max_input_messages = 0` (disabled)
- The recap LLM call times out (5-second timeout, logged as a warning, does not break the turn)

Recap context is shown as a visible system message so you can review what was recalled before resuming active work.

## MCP Roots Protocol

Zeph implements the MCP Roots protocol, which allows MCP servers to discover the project root directory and workspace structure. When a server requests roots, Zeph responds with the current working directory and any configured project paths.

Tool descriptions from MCP servers are capped at a configurable limit to prevent oversized prompt injection from servers with verbose tool descriptions.

## Server Instructions

MCP servers can provide a plain-text `instructions` field in their `initialize` response. When present, Zeph injects these instructions as a dedicated block in the system prompt so the LLM understands how to use the server's tools effectively.

Instructions of the connected servers are concatenated (sorted by their text for determinism) and injected once per turn, separated by a blank line. An ACP session receives only those of the configured servers and of the servers it attached itself. Removing a server removes its instructions.

> [!NOTE]
> Without server instructions the LLM must infer tool behavior from schema descriptions alone, which can lead to incorrect parameter choices or missed capabilities. Well-written server instructions significantly improve tool selection accuracy.

Instructions are sanitized at registration using the same 17-pattern injection scanner applied to tool descriptions. Patterns are replaced with `[sanitized]` — the instructions are still injected, but malicious payloads are neutralised.

## Tool Call Quota

Limit the total number of tool calls the agent may make in a single session:

```toml
[tools]
max_tool_calls_per_session = 100   # default: unlimited
```

When the quota is exhausted, further tool calls are blocked and the agent is informed via a `quota_blocked` error. Retries of a failed call do not consume additional quota — only the first attempt counts. Set to `null` or omit the field to disable the limit.

## OAP Authorization

On-Arrival Processing (OAP) is a declarative authorization layer that evaluates tool calls against capability-based rules before execution. OAP rules are appended after `[tools.policy]` rules using first-match-wins semantics, so existing deny rules in `[tools.policy]` always take precedence.

```toml
[tools.authorization]
enabled = true

[[tools.authorization.rules]]
action = "allow"
tools = ["read_file", "list_directory"]
comment = "Read-only filesystem access"

[[tools.authorization.rules]]
action = "deny"
tools = ["shell"]
comment = "Shell execution not permitted in this deployment"
```

OAP is disabled by default (`enabled = false`). Rules are merged into `PolicyEnforcer` at startup. Use `[tools.policy]` for safety-critical deny rules; use `[tools.authorization]` for capability grants that layer on top.

## Structured Error Codes

MCP tool call failures include a typed `McpErrorCode` that the agent uses for retry and recovery decisions:

| Code | Meaning | Retryable |
|------|---------|-----------|
| `transient` | Temporary failure; retry likely succeeds | Yes |
| `rate_limited` | Back off and retry | Yes |
| `server_error` | Server-side error; retry with backoff | Yes |
| `invalid_input` | Do not retry without changing parameters | No |
| `auth_failure` | Re-authenticate or escalate | No |
| `not_found` | Tool or resource does not exist | No |
| `policy_blocked` | Blocked by policy or OAP authorization rule | No |

Timeouts and connection errors automatically map to `transient`. Policy violations (SSRF, command blocklist, OAP deny) map to `policy_blocked`. The error code is surfaced in logs and debug dumps alongside the server ID and tool name.

## Caller Identity Propagation

Tool calls carry an optional `caller_id` field that identifies the originating agent or sub-agent. This field is set automatically when a sub-agent dispatches a tool call and is recorded in the tool audit log. Operators can use `caller_id` to trace which agent issued a specific tool call in multi-agent deployments.

## Tool Output Schema

MCP servers can declare the structure of their tool outputs via the optional `outputSchema` field in a tool definition. Zeph automatically forwards this schema to LLM tool calls (Claude, OpenAI, Gemini, Ollama, and compatible servers), enabling the LLM to better understand and process structured tool results.

**Benefits:**

- LLMs can generate more accurate follow-up tool calls when prior results have known structure
- Reduces redundant parsing or schema-discovery tool calls
- Improves multi-step reasoning when output types are known in advance

**Example MCP server output with schema:**

```json
{
  "tools": [
    {
      "name": "query_database",
      "description": "Query the database and return structured results",
      "inputSchema": { ... },
      "outputSchema": {
        "type": "object",
        "properties": {
          "rows": {
            "type": "array",
            "items": { "type": "object" }
          },
          "count": { "type": "integer" },
          "query_time_ms": { "type": "number" }
        }
      }
    }
  ]
}
```

Zeph collects `outputSchema` from all connected servers and includes it in the native `ToolDefinition` sent to the LLM during tool calling. No configuration required — it works automatically.

## How Matching Works

MCP tools are embedded in Qdrant (`zeph_mcp_tools` collection) with BLAKE3 content-hash delta sync. Unified matching injects both skills and MCP tools into the system prompt by relevance score — keeping prompt size O(K) instead of O(N) where N is total tools across all servers.
