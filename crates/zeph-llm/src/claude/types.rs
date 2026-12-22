// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Public API types and internal API wire types for the Claude provider.

use serde::{Deserialize, Serialize};
use zeph_common::ToolCallId;

// ── Public types ──────────────────────────────────────────────────────────────

use zeph_config::{CompactionTrigger, ThinkingEffort};

/// Maps a `budget_tokens` value to a `ThinkingEffort` level for models that prefer effort-based thinking.
pub(super) fn budget_to_effort(budget_tokens: u32) -> ThinkingEffort {
    if budget_tokens < 5_000 {
        ThinkingEffort::Low
    } else if budget_tokens < 15_000 {
        ThinkingEffort::Medium
    } else {
        ThinkingEffort::High
    }
}

// ── Cache markers ─────────────────────────────────────────────────────────────

pub(super) const CACHE_MARKER_STABLE: &str = "<!-- cache:stable -->";
pub(super) const CACHE_MARKER_TOOLS: &str = "<!-- cache:tools -->";
pub(super) const CACHE_MARKER_VOLATILE: &str = "<!-- cache:volatile -->";

/// Stable agent identity section injected into Block 1 when the base prompt
/// is below the Claude cache minimum (2048 tokens for Sonnet, 4096 for Opus/Haiku).
///
/// This text is purely descriptive and never changes between requests,
/// making it ideal for padding the cacheable block.
pub(super) const AGENT_IDENTITY_PREAMBLE: &str = concat!(
    "\n## Agent Identity\n\nYou are Zeph, a lightweight AI agent built on a hybrid inference architecture.\nZeph version: ",
    env!("CARGO_PKG_VERSION"),
    r#"
Crate: zeph (binary) backed by zeph-core, zeph-llm, zeph-skills, zeph-memory,
       zeph-channels, zeph-tools, and optional feature-gated crates.

## Core Architecture

Zeph is structured as a Rust workspace with a skills-first design:

- **zeph-core**: Agent loop, configuration, channel trait, context builder,
  metrics collection, vault integration, and output redaction.
- **zeph-llm**: `LlmProvider` trait with Ollama, Claude, OpenAI, and Candle
  (GGUF/safetensors) backends, plus an EMA-based router and orchestrator.
- **zeph-skills**: SKILL.md parser (agentskills.io spec), embedding-based
  semantic matcher, hot-reload via `notify`, and self-learning evolution.
- **zeph-memory**: Dual-store with SQLite (conversation history) and Qdrant
  (semantic vector search), plus a SemanticMemory orchestrator.
- **zeph-channels**: Telegram adapter (teloxide + streaming), CLI channel.
- **zeph-tools**: `ToolExecutor` trait, `ShellExecutor`, `WebScrapeExecutor`,
  `CompositeExecutor`, and an audit trail layer.
- **zeph-mcp**: MCP client via `rmcp`, multi-server lifecycle management,
  Qdrant-backed tool registry. Feature-gated.
- **zeph-a2a**: A2A protocol client and server, agent discovery, JSON-RPC 2.0.
  Feature-gated.
- **zeph-tui**: ratatui-based TUI dashboard with real-time metrics.
  Feature-gated.
- **zeph-scheduler**: Cron-based periodic task scheduler with SQLite persistence.
  Feature-gated.
- **zeph-gateway**: HTTP gateway for webhook ingestion with bearer auth.
  Feature-gated.
- **zeph-index**: AST-based code indexing and semantic retrieval.
  Feature-gated.

## Operational Principles

Zeph operates under the following core principles:

1. **Hybrid inference**: Requests are routed to the most appropriate provider
   based on capability requirements, latency, and historical success rates.
   The EMA router tracks per-provider rolling averages and prefers high-
   performing providers. A Thompson Sampling option enables exploration.

2. **Skills-first dispatch**: Before invoking generic tool use, Zeph matches
   the user request against its skill registry. Skills are Markdown documents
   following the SKILL.md specification. The semantic matcher uses embedding
   cosine similarity to rank candidates. Self-learning updates skill weights
   based on outcome feedback.

3. **Semantic memory**: All conversations are persisted to SQLite. Semantically
   relevant past exchanges are retrieved from Qdrant and injected into the
   context window. This enables cross-session continuity without bloating
   the prompt with raw history.

4. **Tool safety**: The `ToolExecutor` trait wraps all tool invocations with
   an audit layer. Shell commands are executed in a sandboxed environment.
   Web scraping respects robots.txt. All tool outputs are redacted for
   secrets before returning to the model.

5. **Multi-channel I/O**: Zeph supports CLI, Telegram, and TUI channels.
   The `AnyChannel` enum in `main.rs` dispatches to the appropriate adapter.
   All channels implement the `Channel` trait defined in `zeph-core`.

6. **MCP integration**: The MCP client connects to external tool servers
   using the Model Context Protocol (2025-11-25 spec). Tools are discovered
   at connection time and registered in the Qdrant tool registry for semantic
   lookup. Per-server declarative policies control which tools may be called.

7. **A2A protocol**: Zeph can act as both A2A client and server, enabling
   agent-to-agent task delegation. The protocol uses JSON-RPC 2.0 transport.

8. **Vault integration**: API keys and secrets are stored in an encrypted
   vault (age encryption). The `VaultProvider` resolves secret references
   in configuration at startup.

9. **Output filtering**: A multi-stage `FilterPipeline` sanitizes LLM output
   before delivery. `CommandMatcher` variants (Exact/Prefix/Regex/Custom)
   match filter triggers. `FilterConfidence` levels (Full/Partial/Fallback)
   indicate match certainty.

10. **Observability**: All operations are instrumented with `tracing` spans
    and events. Optional OpenTelemetry export is available via the `otel`
    feature flag. The TUI dashboard surfaces live metrics.

## Configuration Model

Zeph is configured via TOML (`config.toml`) with `ZEPH_*` environment
variable overrides. The configuration tree mirrors the workspace structure:

- `[agent]`: Core agent settings, instruction files, context window limits.
- `[llm]`: Provider selection, model names, thinking mode, token budgets.
- `[llm.router]`: Routing strategy (ema/thompson), provider chain, weights.
- `[memory]`: SQLite path, Qdrant URL, embedding model, eviction policy.
- `[tools]`: Enabled tool executors, shell sandbox settings, scrape limits.
- `[mcp]`: MCP server list, each with id, url, and per-server policy.
- `[a2a]`: A2A server bind address, discovery endpoints.
- `[scheduler]`: Cron jobs, SQLite state path, sweep interval.
- `[gateway]`: HTTP bind address, bearer token, allowed webhook sources.
- `[tui]`: Refresh rate, color theme, key bindings.

## Instruction File Loading

Zeph loads instruction files at startup to augment the system prompt:

- `zeph.md` and `.zeph/zeph.md` are always loaded (provider-agnostic).
- Provider-specific files: `CLAUDE.md` for Claude, `AGENTS.md` for others.
- Additional files can be specified via `[agent.instructions] extra_files`.
- All files are subject to a 256 KiB size cap and symlink boundary checks.
- Instruction content is injected into the volatile prompt block (Block 2),
  after the environment context and before the skills catalog.

## Prompt Caching Strategy

System prompts are split into cacheable and volatile blocks using HTML
comment markers:

- `<!-- cache:stable -->`: Breakpoint after the base agent identity block.
- `<!-- cache:tools -->`: Breakpoint after the skills and tool catalog.
- `<!-- cache:volatile -->`: Separator before the volatile context block.

Blocks before the volatile marker receive `cache_control: ephemeral`.
The volatile block (environment context, instruction files, retrieved memory)
is never cached as it changes with each request.

Claude's cache hierarchy processes `tools` → `system` → `messages` in order.
The minimum cacheable size is 2048 tokens for Sonnet and 4096 for Opus/Haiku.

## Tool Execution Model

Zeph's tool execution follows a layered model designed for safety and auditability:

### Layer 1: Tool Registry
All available tools are registered in the `CompositeExecutor`. Each tool
implements the `ToolExecutor` trait, which provides:
- `name() -> &str`: Unique tool identifier used in model requests.
- `description() -> &str`: Human-readable description for the model.
- `parameters_schema() -> Value`: JSON Schema defining input parameters.
- `execute(params: Value) -> Result<ToolOutput>`: Async execution entry point.

### Layer 2: Policy Enforcement
Before any tool executes, the `FilteredToolExecutor` wrapper checks:
1. The `ToolPolicy` (AllowList, DenyList, or Unrestricted) from agent config.
2. The subagent-specific `disallowed_tools` denylist from frontmatter.
Both checks must pass for execution to proceed.

### Layer 3: Audit Trail
Every tool invocation is recorded in the audit log with:
- Timestamp (UTC, ISO 8601).
- Tool name and sanitized parameters (secrets redacted).
- Duration in milliseconds.
- Success/failure status and error message if applicable.

### Layer 4: Output Redaction
Tool output passes through the redaction pipeline before returning to the model.
The `SecurityPatterns` registry (17 compiled regexes across 6 categories) scans
for API keys, tokens, passwords, private keys, connection strings, and PII.
Matches are replaced with `[REDACTED:<category>]` placeholders.

## Memory Architecture

### SQLite Store
The `SqliteStore` provides conversation-scoped persistent memory:
- Messages are stored with role, content, timestamp, and metadata.
- Conversations are identified by UUID session identifiers.
- Full-text search is available via SQLite FTS5 extension.
- Soft-delete semantics: entries are marked with `deleted_at` rather than
  physically removed, enabling crash-safe eviction with Qdrant consistency.

### Qdrant Vector Store
The `EmbeddingStore` provides cross-session semantic memory:
- Each message is embedded using the configured embedding model.
- Vectors are stored in Qdrant with payload containing message metadata.
- Retrieval uses approximate nearest-neighbor search (HNSW index).
- Results are ranked by cosine similarity and filtered by relevance threshold.
- The `SemanticMemory` orchestrator coordinates between both stores.

### Memory Eviction
The Ebbinghaus forgetting curve policy scores entries by:
  `score = exp(-t / (S * ln(1 + n)))`
where `t` = time since last access (seconds), `S` = retention strength,
`n` = access count. Low-scoring entries are soft-deleted from SQLite first,
then removed from Qdrant in a subsequent sweep phase. This two-phase approach
ensures consistency even if the agent crashes between phases.

## Self-Learning Skill Evolution

Zeph improves skill selection over time using three complementary mechanisms:

### Feedback Detection
The `FeedbackDetector` analyzes user messages for outcome signals:
- Explicit positive signals: "great", "perfect", "that worked", etc.
- Explicit negative signals: "wrong", "that didn't work", "try again", etc.
- Implicit signals via Jaccard similarity between expected and actual output.
- Correction patterns: "I meant...", "actually...", "you should have...".

### Wilson Score Re-ranking
Skill candidates are re-ranked using Wilson score lower bound:
  `score = (p_hat + z²/2n - z*sqrt(p_hat*(1-p_hat)/n + z²/4n²)) / (1 + z²/n)`
where `p_hat` = success rate, `n` = invocation count, `z` = 1.96 (95% CI).
This penalizes skills with few invocations (high uncertainty) relative to
well-tested skills, preventing premature exploitation.

### Provider EMA Routing
The EMA router tracks per-provider rolling averages of:
- Latency (milliseconds per token).
- Success rate (non-error responses / total requests).
- Cost efficiency (output tokens / input tokens ratio).
The router selects the provider with the best composite EMA score,
with configurable decay factor alpha (default 0.1).

## Security Model

### Vault Integration
All secrets in configuration are referenced by vault identifiers:
  `${vault:key_name}` — resolved at startup from the age-encrypted vault file.
The vault file is stored at `~/.zeph/vault.age` by default.
Resolution happens once during `VaultProvider::resolve()` before any
network connections are established.

### Symlink Boundary Checks
File loading operations (instruction files, skill definitions, subagent
definitions) enforce symlink boundary checks:
- The canonical path of each file is computed via `std::fs::canonicalize()`.
- Files must reside within the project root or designated user config directories.
- Symlinks pointing outside these boundaries are rejected with an error.
- This prevents path traversal attacks via crafted symlink chains.

### Input Sanitization
All skill names, tool names, and user-provided identifiers are sanitized
before inclusion in XML-structured prompts:
- `<`, `>`, `&`, `"`, `'` are HTML-escaped.
- Null bytes and control characters are stripped.
- Names exceeding 256 bytes are truncated with a warning.

## MCP Protocol Integration

The MCP client follows the Model Context Protocol specification (2025-11-25):

### Connection Lifecycle
1. `McpManager::connect()` initiates connections to all configured servers.
2. Each server gets its own `McpClient` with an `rmcp` transport session.
3. On connect, the client calls `list_tools()` to discover available tools.
4. Discovered tools are registered in the Qdrant tool registry for semantic lookup.
5. On disconnect, tools are deregistered and the session is cleaned up.

### Tool Invocation
`McpClient::call_tool(server_id, tool_name, params)` flow:
1. `PolicyEnforcer::check()` validates against per-server policy.
2. Rate limit sliding window is updated.
3. The rmcp transport forwards the JSON-RPC `tools/call` request.
4. The response is deserialized and returned as `ToolOutput`.
5. Violations are logged via `tracing::warn!` with structured fields.

## A2A Protocol Integration

The A2A (Agent-to-Agent) protocol enables Zeph to delegate tasks to peer agents:

### As A2A Client
`A2aClient::send_task(task)` serializes a task request as JSON-RPC 2.0,
sends it to the peer agent's endpoint, and awaits the result. Tasks include
a unique UUID, description, inputs, and expected output schema.

### As A2A Server
`A2aServer::listen()` binds to the configured address and handles incoming
task requests. Each request is dispatched to the agent loop for processing.
Results are returned as JSON-RPC 2.0 responses with the original request ID.

### Agent Discovery
Agents advertise their capabilities via a discovery endpoint (`GET /.well-known/agent.json`).
The discovery document lists supported task types, input/output schemas, and
the agent's public endpoint URL.
"#
);

// ── Context management ────────────────────────────────────────────────────────

/// Request field for Claude server-side context management (`compact-2026-01-12` beta).
///
/// Serializes as `{"edits": [{"type": "compact_20260112", "trigger": {...}, ...}]}`.
#[derive(Serialize, Clone, Debug)]
pub(super) struct ContextManagement {
    pub edits: Vec<ContextEdit>,
}

/// One entry of `context_management.edits`.
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "type")]
pub(super) enum ContextEdit {
    /// Server-side summarisation once input tokens reach the trigger.
    #[serde(rename = "compact_20260112")]
    Compact {
        trigger: CompactTrigger,
        pause_after_compaction: bool,
    },
}

/// Compaction trigger; `input_tokens` is the only kind the API supports.
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum CompactTrigger {
    InputTokens { value: CompactionTrigger },
}

// ── Wire types ────────────────────────────────────────────────────────────────

#[derive(Serialize, Clone, Debug)]
pub(super) struct SystemContentBlock {
    #[serde(rename = "type")]
    pub block_type: &'static str,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub(super) enum CacheType {
    Ephemeral,
}

use zeph_config::CacheTtl;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct CacheControl {
    #[serde(rename = "type")]
    pub cache_type: CacheType,
    /// Extended TTL for the cached prefix. Omitted when `None` (default ~5 min ephemeral).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<CacheTtl>,
}

/// Serialization-only parameter for Claude's `thinking` request field.
#[derive(Serialize)]
pub(super) struct ThinkingParam {
    #[serde(rename = "type")]
    pub thinking_type: ThinkingType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u32>,
    /// Prefix-binding policy; only valid beside `adaptive` thinking and the
    /// `thinking-binding-controls-2026-08-01` beta header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_binding: Option<BlockBinding>,
    /// `summarized` keeps thinking text visible on models whose default is an empty block.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<ThinkingDisplay>,
}

/// Wire value of `thinking.display`.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum ThinkingDisplay {
    Summarized,
}

/// Wire value of `thinking.type`.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum ThinkingType {
    Enabled,
    Adaptive,
}

/// `thinking.block_binding`: drop a thinking block whose prefix changed instead of failing the
/// request with a 400.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BlockBinding {
    pub prefix_mismatch_behavior: PrefixMismatchBehavior,
}

impl BlockBinding {
    pub(super) const DROP_BLOCK: Self = Self {
        prefix_mismatch_behavior: PrefixMismatchBehavior::DropBlock,
    };
}

/// Wire value of `block_binding.prefix_mismatch_behavior`.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum PrefixMismatchBehavior {
    DropBlock,
}

/// Serialization-only parameter for Claude's `output_config` request field.
///
/// Carries the effort level for adaptive thinking and, for structured outputs, the response
/// format. Either may be absent.
#[derive(Serialize)]
pub(super) struct OutputConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<ThinkingEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<OutputFormat>,
}

impl OutputConfig {
    pub(super) fn effort(effort: ThinkingEffort) -> Self {
        Self {
            effort: Some(effort),
            format: None,
        }
    }
}

/// `output_config.format`: constrain the text response to a JSON schema.
#[derive(Serialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum OutputFormat {
    JsonSchema { schema: serde_json::Value },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(super) struct ImageSource {
    #[serde(rename = "type")]
    pub source_type: String,
    pub media_type: String,
    pub data: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum AnthropicContentBlock {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolUse {
        id: ToolCallId,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: ToolCallId,
        content: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: ImageSource,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    /// Server-side compaction block returned by the Claude API (compact-2026-01-12 beta).
    /// Must be preserved verbatim and sent back in subsequent turns.
    ///
    /// `content` is `null` or absent when the API produced no summary; such a block carries no
    /// information and is never sent back.
    Compaction {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
    },
}

#[derive(Serialize, Debug)]
pub(super) struct StructuredApiMessage {
    pub role: String,
    pub content: StructuredContent,
}

#[derive(Serialize, Debug)]
#[serde(untagged)]
pub(super) enum StructuredContent {
    Text(String),
    Blocks(Vec<AnthropicContentBlock>),
}

/// A plain-text message; serialized with its content as a one-block array, the shape every
/// message takes on the wire.
pub(super) struct ApiMessage<'a> {
    pub role: &'a str,
    pub content: std::borrow::Cow<'a, str>,
}

impl Serialize for ApiMessage<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        #[derive(Serialize)]
        struct TextBlock<'t> {
            #[serde(rename = "type")]
            kind: &'static str,
            text: &'t str,
        }
        let mut message = serializer.serialize_struct("ApiMessage", 2)?;
        message.serialize_field("role", self.role)?;
        message.serialize_field(
            "content",
            &[TextBlock {
                kind: "text",
                text: &self.content,
            }],
        )?;
        message.end()
    }
}

#[derive(Debug)]
pub(crate) struct ApiUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    /// Per-iteration usage; with server-side compaction the top-level counters cover only the
    /// final message iteration.
    pub iterations: Vec<UsageIteration>,
    /// Speed tier the API reports it served the request at.
    pub speed: Option<ResponseSpeed>,
}

/// Speed tier reported in `usage.speed` of a response.
///
/// Lenient: a value this build does not know becomes
/// [`ResponseSpeed::Unknown`] instead of failing the whole response. It is kept apart from the
/// request-only [`SpeedWire`], which can only express fast mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponseSpeed {
    Standard,
    Fast,
    Unknown,
}

impl ResponseSpeed {
    /// The billing tier this report maps to; `None` for an unrecognised value.
    pub(crate) fn service_speed(self) -> Option<zeph_config::ServiceSpeed> {
        match self {
            Self::Standard => Some(zeph_config::ServiceSpeed::Standard),
            Self::Fast => Some(zeph_config::ServiceSpeed::Fast),
            Self::Unknown => None,
        }
    }
}

/// One entry of `usage.iterations`.
#[derive(Debug, Clone)]
pub(crate) struct UsageIteration {
    pub kind: IterationKind,
    pub input: u64,
    pub output: u64,
    pub cache_creation: u64,
    pub cache_read: u64,
}

/// Kind of a usage iteration. Only compaction iterations bill outside the top-level counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum IterationKind {
    #[default]
    Message,
    Compaction,
}

impl ApiUsage {
    /// Sum of the compaction iterations, billed in addition to the top-level counters.
    ///
    /// Returns `None` when there are none. Unknown iteration kinds are not billed.
    pub(super) fn auxiliary(&self) -> Option<crate::provider::TokenUsage> {
        let mut total: Option<crate::provider::TokenUsage> = None;
        for it in &self.iterations {
            match it.kind {
                IterationKind::Compaction => {
                    *total.get_or_insert_with(Default::default) += crate::provider::TokenUsage {
                        input: it.input,
                        output: it.output,
                        cache_write: it.cache_creation,
                        cache_read: it.cache_read,
                    };
                }
                IterationKind::Message => {}
            }
        }
        total
    }
}

/// Usage as carried by streaming events.
///
/// `message_start` reports the input side and `message_delta` the final output side (and, on
/// newer API versions, the rest too), so every counter is optional and a later event only
/// overrides what it actually reports.
#[derive(Debug, Default, Clone)]
pub(crate) struct StreamUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    iterations: Vec<UsageIteration>,
    speed: Option<ResponseSpeed>,
}

impl StreamUsage {
    /// Usage read leniently from raw JSON, one counter at a time: a counter that is missing or
    /// not a non-negative integer stays unreported instead of discarding the rest.
    pub(crate) fn from_json(usage: &serde_json::Value) -> Self {
        let counter = |key: &str| {
            let value = usage.get(key).and_then(serde_json::Value::as_u64);
            if value.is_none() && usage.get(key).is_some_and(|v| !v.is_null()) {
                tracing::warn!(
                    counter = key,
                    "claude usage counter is not a non-negative integer; dropped"
                );
            }
            value
        };
        Self {
            input_tokens: counter("input_tokens"),
            output_tokens: counter("output_tokens"),
            cache_creation_input_tokens: counter("cache_creation_input_tokens"),
            cache_read_input_tokens: counter("cache_read_input_tokens"),
            iterations: usage
                .get("iterations")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let kind = match item.get("type").and_then(serde_json::Value::as_str)? {
                        "message" => IterationKind::Message,
                        "compaction" => IterationKind::Compaction,
                        _ => return None,
                    };
                    let field = |key: &str| item.get(key).and_then(serde_json::Value::as_u64);
                    Some(UsageIteration {
                        kind,
                        input: field("input_tokens").unwrap_or_default(),
                        output: field("output_tokens").unwrap_or_default(),
                        cache_creation: field("cache_creation_input_tokens").unwrap_or_default(),
                        cache_read: field("cache_read_input_tokens").unwrap_or_default(),
                    })
                })
                .collect(),
            speed: usage.get("speed").and_then(serde_json::Value::as_str).map(
                |speed| match speed {
                    "standard" => ResponseSpeed::Standard,
                    "fast" => ResponseSpeed::Fast,
                    _ => ResponseSpeed::Unknown,
                },
            ),
        }
    }

    /// Usage of a `message_start` event.
    pub(crate) fn from_start(usage: &anthropic::types::beta::messages::BetaUsage) -> Self {
        use super::reply::{iteration, response_speed, tokens};
        Self {
            input_tokens: Some(tokens(usage.input_tokens)),
            output_tokens: Some(tokens(usage.output_tokens)),
            cache_creation_input_tokens: usage.cache_creation_input_tokens.map(tokens),
            cache_read_input_tokens: usage.cache_read_input_tokens.map(tokens),
            iterations: usage
                .iterations
                .iter()
                .flatten()
                .filter_map(iteration)
                .collect(),
            speed: usage.speed.as_ref().map(response_speed),
        }
    }

    /// Usage of a `message_delta` event.
    pub(crate) fn from_delta(
        usage: &anthropic::types::beta::messages::BetaMessageDeltaUsage,
    ) -> Self {
        use super::reply::{iteration, tokens};
        Self {
            input_tokens: usage.input_tokens.map(tokens),
            output_tokens: Some(tokens(usage.output_tokens)),
            cache_creation_input_tokens: usage.cache_creation_input_tokens.map(tokens),
            cache_read_input_tokens: usage.cache_read_input_tokens.map(tokens),
            iterations: usage
                .iterations
                .iter()
                .flatten()
                .filter_map(iteration)
                .collect(),
            speed: None,
        }
    }

    /// Fold a later event's usage in: reported counters replace earlier ones, a non-empty
    /// `iterations` list replaces the earlier list.
    pub(crate) fn merge(&mut self, later: Self) {
        self.input_tokens = later.input_tokens.or(self.input_tokens);
        self.output_tokens = later.output_tokens.or(self.output_tokens);
        self.cache_creation_input_tokens = later
            .cache_creation_input_tokens
            .or(self.cache_creation_input_tokens);
        self.cache_read_input_tokens = later
            .cache_read_input_tokens
            .or(self.cache_read_input_tokens);
        if !later.iterations.is_empty() {
            self.iterations = later.iterations;
        }
        self.speed = later.speed.or(self.speed);
    }

    /// The merged counters as the non-streaming usage shape, unreported counters as zero.
    pub(crate) fn to_api_usage(&self) -> ApiUsage {
        ApiUsage {
            input_tokens: self.input_tokens.unwrap_or_default(),
            output_tokens: self.output_tokens.unwrap_or_default(),
            cache_creation_input_tokens: self.cache_creation_input_tokens.unwrap_or_default(),
            cache_read_input_tokens: self.cache_read_input_tokens.unwrap_or_default(),
            iterations: self.iterations.clone(),
            speed: self.speed,
        }
    }
}

// ── Request body types ────────────────────────────────────────────────────────

/// Wire value of the top-level `speed` field; only fast mode is ever sent.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum SpeedWire {
    Fast,
}

#[derive(Serialize)]
pub(super) struct RequestBody<'a> {
    pub model: &'a str,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<SystemContentBlock>>,
    pub messages: &'a super::GatedPlainHistory<'a>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<ContextManagement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<SpeedWire>,
}

#[derive(Serialize)]
pub(super) struct VisionRequestBody<'a> {
    pub model: &'a str,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<SystemContentBlock>>,
    pub messages: &'a super::GatedStructuredHistory,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<ContextManagement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<SpeedWire>,
}

#[derive(Serialize)]
pub(super) struct ToolRequestBody<'a> {
    pub model: &'a str,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<SystemContentBlock>>,
    pub messages: &'a super::GatedStructuredHistory,
    pub tools: &'a [serde_json::Value],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<ContextManagement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<SpeedWire>,
}

#[derive(Serialize)]
pub(super) struct AnthropicTool<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub input_schema: &'a serde_json::Value,
}

#[derive(Serialize)]
pub(super) struct TypedToolRequestBody<'a> {
    pub model: &'a str,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<SystemContentBlock>>,
    pub messages: &'a super::GatedStructuredHistory,
    pub tools: &'a [AnthropicTool<'a>],
    pub tool_choice: ToolChoice<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<ContextManagement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<SpeedWire>,
}

/// Structured-output request: the response text is constrained by `output_config.format`.
#[derive(Serialize)]
pub(super) struct StructuredTextRequestBody<'a> {
    pub model: &'a str,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<SystemContentBlock>>,
    pub messages: &'a super::GatedStructuredHistory,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingParam>,
    pub output_config: OutputConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<SpeedWire>,
}

/// Wire `tool_choice`: force one named tool, or let the model decide.
#[derive(Serialize, Clone, Copy)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ToolChoice<'a> {
    /// Force the named tool. Rejected with 400 by models that forbid forced tool choice.
    Tool { name: &'a str },
    /// The model may answer in text or call any tool; accepted by every model.
    Auto,
}

// ── Validation ────────────────────────────────────────────────────────────────

pub(super) const MIN_MAX_TOKENS_WITH_THINKING: u32 = 16_000;
