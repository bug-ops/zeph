---
aliases:
  - LLM Providers
  - Provider Trait
  - AnyProvider
tags:
  - sdd
  - spec
  - llm
  - providers
  - contract
created: 2026-04-08
status: approved
related:
  - "[[MOC-specs]]"
  - "[[001-system-invariants/spec#3. LLM Provider Contract]]"
  - "[[022-config-simplification/spec]]"
  - "[[023-complexity-triage-routing/spec]]"
  - "[[024-multi-model-design/spec]]"
---

# Spec: LLM Providers

> [!info]
> LlmProvider trait, AnyProvider enum, prompt caching, debug request serialization,
> multi-provider pooling, chat vs chat_stream vs chat_with_tools codepaths.

## Sources

### External
- Claude prompt caching: https://platform.claude.com/docs/en/build-with-claude/prompt-caching
- Claude API overview: https://platform.claude.com/docs/en/api/overview
- Claude API version 2026-10-21 migration: https://platform.claude.com/docs/en/api/migration-2026-10-21
- Claude Context Management & Compaction: https://platform.claude.com/docs/en/build-with-claude/context-management
- Gemini API (text generation): https://ai.google.dev/gemini-api/docs/text-generation
- Gemini API (embeddings): https://ai.google.dev/gemini-api/docs/embeddings
- Gemini API (function calling): https://ai.google.dev/gemini-api/docs/function-calling
- Gemini API (models): https://ai.google.dev/gemini-api/docs/models
- OpenAI API reference: https://platform.openai.com/docs/api-reference/chat
- OpenAI Structured Outputs: https://platform.openai.com/docs/guides/structured-outputs
- **RouteLLM** (ICML 2024) — Thompson Sampling model routing: https://arxiv.org/abs/2406.18665

### Internal
| File | Contents |
|---|---|
| `crates/zeph-llm/src/provider.rs` | `LlmProvider` trait, `Message`, `MessagePart`, `ChatResponse` |
| `crates/zeph-llm/src/any.rs` | `AnyProvider` enum dispatch |
| `crates/zeph-llm/src/claude/mod.rs` | Claude impl, `split_system_into_blocks`, prompt caching |
| `crates/zeph-llm/src/claude/transport.rs`, `reply.rs`, `sse.rs` | Anthropic SDK clients and retry middleware, lenient reply decoding, stream event state machine |
| `crates/zeph-llm/src/retry.rs` | `RetryPolicy`, `send_with_retry` |
| `crates/zeph-common/src/http.rs` | `env_proxy_plan`, `EnvProxyOnly` |
| `crates/zeph-llm/src/openai/mod.rs` | OpenAI impl |
| `crates/zeph-llm/src/ollama.rs` | Ollama impl |
| `crates/zeph-llm/src/compatible.rs` | OpenAI-compatible HTTP impl |
| `crates/zeph-llm/src/gemini/mod.rs` | Gemini impl |
| `crates/zeph-llm/src/router/` (`thompson.rs`, `reputation.rs`, `builder.rs`, `config.rs`) | Multi-provider routing, Thompson Sampling, EMA reputation |

---

`crates/zeph-llm/` — provider abstraction + concrete implementations.

## Provider Trait

```rust
trait LlmProvider: Send + Sync {
    fn chat(&self, messages: &[Message]) -> impl Future<Output = Result<String, LlmError>> + Send;
    fn chat_stream(&self, ...) -> impl Future<Output = Result<ChatStream, LlmError>> + Send;
    fn chat_with_tools(&self, messages, tools) -> impl Future<Output = Result<ChatResponse, LlmError>> + Send;
    fn embed(&self, text: &str) -> impl Future<Output = Result<Vec<f32>, LlmError>> + Send;
    fn supports_streaming(&self) -> bool;
    fn supports_embeddings(&self) -> bool;
    fn supports_tool_use(&self) -> bool;  // default: false
    fn supports_vision(&self) -> bool;
    fn supports_structured_output(&self) -> bool;
    fn debug_request_json(&self, ...) -> serde_json::Value;
    fn name(&self) -> &str;
    fn last_response_usage(&self) -> Option<ResponseUsage>;  // required; None = no usage reported
}
```

## AnyProvider Enum

Runtime dispatch — no `Box<dyn LlmProvider>` in hot paths:

```
AnyProvider { Ollama, Claude, OpenAi, Gemini, Candle (feature "candle"),
              Compatible, Router(Box<RouterProvider>), Triage(Box<TriageRouter>),
              Gonka(Box<GonkaProvider>) (feature "gonka"), Cocoon (feature "cocoon") }
```

## Implementations

| Provider | File | Notes |
|---|---|---|
| Claude | `claude/` | Official `anthropic` SDK (`=0.4.0`), API version `2026-10-21`, prompt caching (4 breakpoints), thinking blocks; see Claude Transport below |
| OpenAI | `openai.rs` | OpenAI API + compatible endpoints |
| Ollama | `ollama.rs` | Local via `ollama-rs` 0.3.7 (shares the workspace reqwest 0.13 client, no reqwest 0.12), streaming; shared retry policy (#6531, #7275) |
| Compatible | `compatible.rs` | OpenAI-compatible HTTP (LM Studio, vLLM, etc.); also used for GonkaGate Phase 1 |
| Candle | `candle.rs` | Local inference via HuggingFace candle (feature-gated) |
| Gemini | `gemini.rs` | Google Gemini API |
| Gonka (gateway) | `compatible.rs` | Phase 1: GonkaGate via `CompatibleProvider`; vault key `ZEPH_COMPATIBLE_GONKAGATE_API_KEY`; see [[051-gonka-gateway/spec]] |
| Gonka (native) | `gonka/provider.rs` | Phase 2: direct gonka network; ECDSA secp256k1 signing; `EndpointPool`; vault keys `ZEPH_GONKA_PRIVATE_KEY`, `ZEPH_GONKA_ADDRESS`; see [[052-gonka-native/spec]] |

## Prompt Caching (Claude only)

- System prompt split into blocks: `<!-- cache:stable -->`, `<!-- cache:tools -->`, `<!-- cache:volatile -->`
- Block 1 (stable): base identity + padding to ≥2048 tokens (Sonnet minimum)
- Block 2 (tools): serialized tool definitions, cached separately
- Block 3 (volatile): instruction files, skill context — changes every turn, not cached
- Max 4 `cache_control` breakpoints per request
- The message-level breakpoint (`cache_user_messages`) sits on the last cache-capable block (`text` or `tool_result`) of the conversation tail, falling back to earlier blocks and messages when the tail ends in a thinking or `tool_use` block. A growing tool loop therefore reads the previous request's prefix from cache. The lookback window is 20 blocks, so an iteration that adds many blocks (about nine or more parallel tool calls) can miss the previous write; this costs cache hits, not correctness
- Within one tool loop the `tools` array, system blocks and every message before the tail are byte-identical from one request to the next, except across a deliberate history rewrite: pressure-driven edits (see `[[002-agent-loop/spec]]`), `complete_focus` / `compress_context` (the Knowledge block is a `Role::System` message hoisted into `system`), and a growing secret-masking registry that rewrites earlier text

### Configurable Prompt Cache TTL

`CacheTtl` controls the lifetime of Claude prompt-cache breakpoints. Configured per `[[llm.providers]]` entry:

```toml
[[llm.providers]]
name = "quality"
type = "claude"
model = "claude-sonnet-5"
prompt_cache_ttl = "1h"   # "ephemeral" (default) or "1h"
```

| Value | Description | Beta header required |
|-------|-------------|---------------------|
| `"ephemeral"` | Standard Anthropic default cache TTL (~5 minutes). No beta header needed. | No |
| `"1h"` | Extended 1-hour TTL. The `extended-cache-ttl-2025-04-25` beta header is sent only for models with the `extended_ttl_beta` capability (Legacy, Haiku45). | Legacy and Haiku45 only |

The `prompt_cache_ttl` field defaults to `None` (interpreted as `ephemeral`). Specifying `"1h"` adds the beta header automatically for models that still need it; newer and unknown models accept the TTL without it.

`--migrate-config` preserves `prompt_cache_ttl = "1h"` and suppresses `ephemeral` (it is the default, so no migration write-back).

#### Key Invariants

- The `extended-cache-ttl-2025-04-25` beta header MUST be added automatically when `prompt_cache_ttl = "1h"` is configured on a model whose `extended_ttl_beta` capability is set, and MUST NOT be sent to any other model (including `Unknown`).
- `CacheTtl::Ephemeral` MUST NOT add the beta header — the header is only needed for non-default TTL.
- `prompt_cache_ttl` is a per-provider field. Different providers in `[[llm.providers]]` may have different TTLs.
- NEVER apply a `1h` TTL header to non-Claude providers — it is Claude API-specific.

## Orchestrator

`crates/zeph-llm/src/router/` (`RouterProvider`, `thompson.rs`, `reputation.rs`) — multi-provider routing:

- **Rule-based routing**: match provider by name pattern, task type, or cost threshold
- **Thompson Sampling router**: Beta-distribution exploration/exploitation for model selection
- **EMA latency routing**: exponential moving average latency to prefer fastest provider
- **Fallback chain**: if primary fails, try next in configured order
- **Reputation** (`[llm.router.reputation]`): when enabled, it is attached to the router at bootstrap (`apply_reputation`, `src/bootstrap/provider.rs`) and read by the `ema` and `thompson` orderings only; other strategies ignore the section

## Config Format

All providers are declared via `[[llm.providers]]` in the TOML config — one entry per provider, no duplication across sections. See `.local/specs/022-config-simplification/spec.md` for the full `ProviderEntry` schema and examples.

```toml
[llm]
routing = "cascade"   # none | ema | thompson | cascade | task

[[llm.providers]]
name = "fast"
type = "openai"
model = "gpt-4o-mini"
embedding_model = "text-embedding-3-small"
embed = true

[[llm.providers]]
name = "quality"
type = "claude"
model = "claude-sonnet-5"
max_tokens = 4096
default = true
```

Subsystems reference a provider by name via a `*_provider` field. When the field is absent, the subsystem falls back to the default provider. See `.local/specs/024-multi-model-design/spec.md` for the full per-subsystem mapping.

## Claude Transport: Anthropic SDK (#7277)

The hand-written Claude client is replaced by the official `anthropic` SDK, pinned with `=0.4.0`. The API version is `anthropic::Client::API_VERSION` (`2026-10-21`), the single source for every Claude request (see [[114-claude-api-version-2026-10-21-migration/spec]]).

- **Clients**: `ClaudeTransport` holds two SDK clients on a `NoRedirectClient` with `max_redirects(0)`, so the key never follows a redirect: `main` (3 retries, per-call middleware) and `keepalive` (0 retries, no middleware). `total_timeout` is the request timeout, so a Claude call never exceeds it, retries included. Response and stream-event size are capped at 32 MiB
- **Auth**: the key is sent as `x-api-key` through the SDK `default_header` (the SDK `api_key` setter would send `authorization: Bearer`)
- **Requests**: every Claude request body is an SDK `MessageCreateParams` built directly from SDK types (#7280); there is no hand-written wire DTO. History reaches it only through a `GatedHistory` newtype, which applies the no-prefill gate. The prefix guard hashes the serialized SDK message, including unknown fields and block variants, ignoring `cache_control` and treating string content as one text block. Golden bodies in `claude/golden_tests.rs` pin the wire bytes, key order included
- **Responses**: decoded with SDK types through `Unvalidated`, field by field and block by block; text is selected by block type, never by position. An invalid block is dropped with a warning; a dropped thinking block drops every thinking block of the reply; a dropped `tool_use` block with `stop_reason: tool_use` is `LlmError::InvalidResponse`. `ApiUsage`, `ResponseSpeed` and `StreamUsage` remain as domain projections filled from SDK types
- **Streams fail closed**: a stream ends with an error when text or tool input is lost, when an event is oversized or unreadable, when a refusal cannot be decoded (it is recovered from raw JSON and raised) or when it ends before `message_stop`. Only provably harmless failures (unknown event or block kinds, lost thinking) are skipped
- **Model list** uses the same SDK client with the SDK retry defaults, outside the Zeph middleware
- **Sampling**: `temperature`, `top_p` and `top_k` are never sent; a configured override is ignored with one warning per provider family (clones share the flag). There is no migrate-config step
- **Errors**: `429` is `RateLimited`, `503` is `Unavailable`; other error statuses keep their body for classification; a `400` rejecting the API version is `LlmError::InvalidInput` naming the version
- **Logging**: the SDK body target `anthropic::http::body` is switched off in the tracing filters

Live verification against the Claude API passed on 2026-12-22 (HEAD `9fe35592`): streaming and non-streaming calls, multi-turn tool use, thinking replay, prompt cache reads and `404`/`400` mapping. Not exercised live: the `429`/`retry-after` path and a degraded (dropped-block) reply.

- **Thinking summaries** are requested (`thinking.display = "summarized"`) and shown as display-only text (#7287): `ChatResponse::Text` carries `thinking: Vec<String>`, filled by both the non-streaming and the streaming paths. It is never replayed or persisted; `ThinkingBlock::Redacted` and signatures are never forwarded (see [[007-channels/spec]])
- **Message form**: on the tool path plain-text history messages are sent as strings, not block arrays (see [[088-prompt-cache-prefix-stability/spec]] section 6a)

## Redirects and Retry for Gemini and OpenAI (#7286, #7284)

- Gemini builds its own `NoRedirectClient`, as Claude does: the key never follows a redirect and a `3xx` is an API error
- Every OpenAI chat-completions request, `chat_typed` included, goes through one helper under `send_with_retry`, which also clears the stale usage of an earlier call
- A non-streaming OpenAI, Cocoon or Gonka reply with `content: null` and no `refusal` field is billed (usage stored first) and `chat`/`chat_typed` return `LlmError::EmptyResponse`, not `Refused`, so router fallback continues; `content: ""` still returns an empty string
- An OpenAI-compatible reply with a `refusal` field (tool, chat and streaming paths, `delta.refusal` accumulated up to a cap) is `LlmError::Refused` with the configured provider name, raised after usage is recorded; routers do not fall back on it (#7305)
- Claude structured output sends a `oneOf` schema as `anyOf`; a union beside `type`/`properties` falls back to the tool path

## Gemini Request Shape (#7511)

- A Gemini entry without `model` uses `zeph_config::providers::DEFAULT_GEMINI_MODEL` (`gemini-3.6-flash`); the constant MUST name a served model with a built-in price
- `GeminiProvider` keeps the `thoughtSignature` of each `functionCall` in a bounded map (512 entries, oldest evicted) keyed by tool-call id and shared by clones, and replays it on that call. `ToolUseRequest` and `MessagePart` do not carry it, so it does not survive a restart. Signatures are never traced; `debug_request_json` includes them, as it mirrors the sent body
- A `functionCall.id` from the API becomes the tool-call id and is sent back in both the call and its `functionResponse`; a missing, empty or repeated id (within the response or among remembered signatures) is replaced with a uuid. History calls with foreign ids are sent with those ids
- Legacy models are `gemini-1.*`, `gemini-2.0*` and `gemini-2.5-flash-lite*`. `gemini-2.5-pro` and `gemini-2.5-flash` are not: since 2026-12-01 the API redirects them to Gemini 3 models. For every other model, unknown ids included, the first `functionCall` of each step without a known signature carries `skip_thought_signature_validator`, a trailing `model` turn is dropped, and a request left without user content is `LlmError::InvalidInput` before it is sent. This applies to plain, streaming and tool requests

## Shared Retry Policy (#7275, #6531, #6491)

`RetryPolicy` (`retry.rs`) is the one retry rule: `x-should-retry` wins when present, otherwise `408`, `409`, `429` and `5xx` are retried; a `2xx` is never retried. The delay is `retry-after-ms`, then `retry-after` (seconds or HTTP-date), else `0.5 s * 2^n` capped at 8 s with up to 25% jitter; every wait is capped at 60 s. At most 3 retries.

- **OpenAI, compatible, Gemini, Ollama, Cocoon** use `send_with_retry` under a per-call time budget (`LlmHttp::request_timeout`): a retry starts only if its delay still fits, so wall time is bounded by the time spent before the last attempt plus the budget, and an attempt that used the whole budget is not re-sent. Transport failures are retried only for timeouts and mid-request resets; **connect failures fail fast**
- **Claude**: the SDK decides and performs the retries and its middleware caps the server delay with `RetryPolicy`. **Connection failures fail fast** as for the other providers (#7352): the middleware marks an `is_connect()` error non-retryable and it maps to `LlmError::Unavailable`; connect timeouts and lost connections stay retryable. Model listing keeps the SDK retry defaults
- **Exhaustion**: `429` returns `RateLimited`, `503` returns `Unavailable`, any other retryable status (408, 409, other 5xx) returns the response with its body to the caller (approved deviation)
- **Ollama** posts chat, warmup and the auxiliary endpoints (`/api/show`, `/api/embed`, `/api/tags`) through `send_with_retry`; the auxiliary ones pass no usage tracker, read the body through `crate::http::read_body` and map non-2xx through `map_error_response` (#7139). The former separate transport-retry layer is removed
- **Not covered**: OpenAI structured output (`chat_typed`, #7284) and Claude model listing. The native Gonka transport keeps its own retry loop. Usage of failed LLM calls is not billed (#7283)

## Env-Only Proxies (#7277)

LLM clients (including Ollama and Whisper STT) and IP-pinned clients (scrape, search, MCP, OAuth, A2A, remote TUI) take proxies only from `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` (and lower-case forms), never from OS proxy settings. `env_proxy_plan(lookup)` matches hyper-util 0.1.22 routing: a set variable wins even when empty, and a set `REQUEST_METHOD` yields no proxy. It takes one lookup argument (approved deviation from the two-argument plan). `EnvProxyPlan` redacts credentials in `Debug`. Other reqwest clients in the binary now follow OS proxy settings, because the SDK enables that `reqwest` feature.

### Ollama Stream Decoding

The streaming NDJSON parser buffers raw bytes across chunk
boundaries and decodes only once a complete line is assembled, rather than decoding each chunk
independently — decoding per-chunk can silently drop a chunk that splits a multi-byte UTF-8
character.

`post_json`/`get_json` serve the auxiliary endpoints without `ollama-rs` (#7139). A context-length
400 becomes `ContextLengthExceeded`, no `ollama-rs` error text reaches `LlmError::Other`, and
`wrap_transport_error` keeps the typed `LlmError::Http` (with `is_timeout()` / `is_connect()` and
the source chain) and only logs the Ollama context (#7131).

### Ollama Tool History (#7171)

`chat_with_tools` converts history through `convert_message_structured`: an assistant message holding `ToolUse` parts is sent as one assistant `ChatMessage` whose `tool_calls` carry each call's `name` and `input` (as `arguments`) plus the joined text parts as content and the joined `ThinkingBlock` text as `thinking`; tool results are `tool`-role messages. Prior tool calls therefore no longer reach Ollama as flattened prose. Ollama has no tool-call ids on the wire, so response calls are given synthetic `call_{i}` ids.

### Upstream Error Text (#7167, #7173)

`zeph-llm` error text goes through `sanitize_provider_text`, an alias of `zeph_common::secret_redact::sanitize_upstream_text` (spec 043 FR-017): ECMA-48 escapes, tabs, newlines and zero-width/bidi codepoints are removed or replaced and secrets split across lines are redacted before the text is stored in `LlmError`.

### Response Body Caps and Error Bodies (#7131)

Every provider response read goes through `crate::http::read_body` (32 MiB,
`LlmError::ResponseTooLarge`) or `crate::http::read_json`, including whisper/cocoon STT, the
Claude/OpenAI/Gemini model-list reads and Gonka failover bodies; outside `zeph-llm`,
`zeph_common::http::read_capped`/`read_prefix` with a `BodyLimit` (Discord REST 1 MiB through
`DiscordRestError`, the skill miner's GitHub search 4 MiB). Non-2xx STT bodies go through
`sanitize_provider_text(.., 500)` (no byte `truncate`, which panicked inside a multi-byte
character). `map_error_response` always receives the full capped body (`crate::http::api_failure`),
never a pre-cut one: the cocoon/gonka 256-char cut let a secret straddling the cut escape the
redaction pattern and hid context-length bodies from `body_is_context_length_error`.

### Retired Claude Models and Shipped Default (PR #7140)

`zeph_config::RETIRED_CLAUDE_MODELS` (`&[(retired id, replacement id)]`, currently `claude-sonnet-4-5-20250929` -> `claude-sonnet-5-6`) is the single source for three consumers: the `--migrate-config` rewrite (step 119, see [[037-config-schema/spec]]), the startup WARN of `ClaudeProvider::new` (it names the replacement and points at `--migrate-config`; ids that are only stale rather than retired get a separate "not a current release" WARN), and the tests that keep shipped defaults off retired models. Shipped defaults and the `--init` wizard select `claude-sonnet-5-6`. Add a pair to the table when a model retires; never hardcode a replacement elsewhere.

### Usage Type (PR #7140, #7148)

One `TokenUsage { input, output, cache_write, cache_read }` (`zeph-llm`, `Copy`, saturating `Add`) replaces the positional token counters: `AuxiliaryUsage`, `UsageTokens` and `TurnUsage` are removed and `cache_creation` is renamed `cache_write`. `CostTracker::record_usage`, `price_of`, `Channel::send_usage`, `LoopbackEvent::Usage` and `UsageRecord` (`zeph-memory`) take it; `price_of_auxiliary` is removed. Background and ensemble usage is billed at the serving provider's speed, cache counters and model price (PR #7078).

### Chain-of-Entropy Scope (#7096, #7143)

CoE (`[llm.coe]`) covers `RouterProvider::chat()` and `RouterProvider::chat_with_tools()`, so every
router `chat_with_tools` caller (main turn, subagents, orchestration, scheduler) is entropy-checked.
`chat_stream` is excluded by design: delivered chunks cannot be replaced by a shadow answer, and no
main-turn path streams through the router. CoE exists only for the ema and thompson strategies
(`with_coe` ignores cascade and bandit). The tool path applies it in the ordered fallback loop;
Bandit returns earlier, and a Cascade router has no CoE.

- Privacy: with `[llm.coe]` enabled the (masked) main-turn conversation, including tool results, is
  also sent to `secondary_provider` on shadowed turns, and on high-entropy or sampled turns both
  answers go to the embedding provider.

- Tool path: the primary is called through `chat_with_tools_extras` (logprobs requested on OpenAI
  and Ollama; a 400 not caused by context length is retried once without them and latched per
  instance). CoE is skipped when the secondary does not support tool use. A non-vision secondary
  receives the messages with image parts stripped (spec 072 C3).
- A tool-call primary answer is kept without a shadow call and without a metric change; only a text
  answer can escalate. A secondary tool-call answer may replace a primary text answer; the
  replacement inherits the primary's thinking-replay report (merged) and compaction summary.
- The shadow stage (secondary call and inter-divergence) runs under `CoeConfig::shadow_budget =
  min(30 s, timeouts.llm_seconds / 4)`, a runtime value derived in bootstrap (no TOML key). On
  expiry the primary is kept and `shadow_timeouts` is incremented; on a secondary error it is kept and `secondary_failures` is incremented (#7166). A divergence-embedding failure leaves the divergence absent and is not counted. `RouterProvider::coe_metrics()` returns `Option<CoeMetricsSnapshot>` (named fields `kept_primary`, `intra_escalations`, `inter_escalations`, `secondary_failures`, `shadow_timeouts`). A primary that
  finishes within `llm_seconds - shadow_budget` is never lost to CoE; a zero budget keeps the
  primary without polling the secondary. The outer `llm_seconds` deadline is also respected (#7187):
  `CoeConfig::request_timeout` (runtime-derived, default 120 s) bounds the whole call, the shadow
  timeout is `min(shadow_budget, remaining - 1 s)`, and the shadow stage is skipped (primary kept,
  `kept_primary` incremented) when under 1 s remains.
- Escalation attribution (#7164, both `chat()` and the tool path, one `apply_coe_outcome`): after an
  escalation `last_active_provider` is the secondary, the served usage is the secondary's with the
  discarded primary's tokens as `auxiliary`, the primary gets a failed and the secondary a
  successful quality outcome. `CoeRouter` captures the secondary's kind and model id at `with_coe`
  so `last_selected_provider_kind` and `effective_model_identifier` resolve a secondary outside the
  router pool.
- Tool path shadow sampling (#7165): `should_shadow(entropy, cfg, CoePath)`; on `CoePath::Tools` an
  absent entropy never shadows (CoE is inert for providers without logprobs there); `CoePath::Chat`
  is unchanged (borderline sampling also when entropy is absent).
- Quality target (#7163): `RouterProvider::record_quality_outcome(QualityTarget, bool)` (also on
  `RouterAware` and `AnyProvider`); `QualityTarget::Provider(name)` writes to the named sub-provider,
  `QualityTarget::LastActive` to the one that served the last call (agent tool-result callers).

### Key Invariants

- Ollama auxiliary endpoints (show, embed, tags) MUST map non-2xx through `map_error_response` on
  the capped body and MUST NOT record usage; `warmup` uses the chat path
- Retry decisions MUST come from `RetryPolicy`; NEVER add a second backoff rule in a provider
  (Gonka's signed transport excepted)
- Connect-phase failures MUST NOT be retried in any provider — fail fast to preserve
  `RouterProvider` fallback diagnostics
- LLM-facing and IP-pinned clients MUST be built with `env_proxies_only()`
- Claude requests MUST NEVER carry `temperature`, `top_p` or `top_k`
- A Claude stream that lost text or tool input MUST NEVER end successfully
- The NDJSON stream parser MUST buffer across chunk boundaries and decode complete lines only —
  NEVER decode a chunk in isolation (risks silently dropping a split multi-byte character)

## Claude Model Capabilities, Window Ceiling and Server Compaction (#6822, #6825)

`ClaudeModel` (`claude/model.rs`) is a closed enum parsed once from the model id by `from_model_id`: provider prefixes (`anthropic.`, `us.anthropic.`), `@date` / `-v1:0` suffixes and `-YYYYMMDD` stamps are ignored, and the longest numeric version wins (`sonnet-5-5` is Sonnet 5.5, not Sonnet 5). `capabilities()` is one exhaustive match, so a new variant forces every capability to be decided. Variants: Haiku45, Haiku55, Sonnet46, Sonnet5, Sonnet55, Sonnet56, Opus46, Opus47, Opus48, Opus5, Opus55, Opus56, Fable5, Fable51, Fable52, Mythos5, Mythos51, Mythos52, Legacy (anything older than 4.6 except Haiku 4.5), Unknown.

| Capability | Models |
|---|---|
| `prefers_effort` (`Extended` is converted to adaptive + `effort`, no `budget_tokens`) | Opus46-48, Opus5, Opus55, Opus56, Sonnet5, Sonnet55, Sonnet56, Haiku55, Fable, Mythos, Unknown |
| `adaptive_thinking` (accepts `thinking.type = "adaptive"`) | Sonnet46, Opus46 and later, Fable, Mythos, Haiku55, Unknown; not Legacy or Haiku45 |
| `rejects_prefill` | Sonnet46, Opus47+, all 5.x, Fable, Mythos, Haiku55, Unknown (Opus46 only while thinking is on) |
| `thinking_always_on` (`max_tokens` is floored at 16 000 even without a thinking config) | Opus5, Opus55, Opus56, Sonnet5, Sonnet55, Sonnet56, Haiku55, Fable, Mythos |
| `forbids_forced_tool_choice` | Opus55, Opus56, Sonnet55, Sonnet56, Fable51, Fable52, Mythos51, Mythos52, Unknown |
| `preserved_thinking` (`block_binding: drop_block`) | Fable51, Fable52, Mythos52, Opus55, Opus56, Sonnet55, Sonnet56, Haiku55 |
| `server_compaction` | every 4.6+ model, Fable, Mythos, Haiku55; not Haiku45, Legacy or Unknown |
| `needs_interleaved_beta` (with `Extended` thinking and tools) | Sonnet46 |
| `extended_ttl_beta` (`extended-cache-ttl-2025-04-25` with `prompt_cache_ttl = "1h"`) | Legacy, Haiku45 |
| `structured_outputs` (`chat_typed` uses `output_config.format`) | Opus55, Opus56, Sonnet55, Sonnet56, Fable51, Fable52, Mythos51, Mythos52 |
| `supports_fast_mode` (top-level `speed: "fast"` accepted; never sent otherwise, see Fast mode below) | Opus55, Fable52, Mythos52 |
| `needs_1m_beta` (`context-1m-2025-08-07`) | Legacy only |
| `summarized_thinking_display` (`thinking.display = "summarized"`) | Opus56, Sonnet56 |
| `native_window` | 1M for 4.6+, 5.x, Fable, Mythos, Haiku55; 200k for Haiku45 and Legacy (1M with `needs_1m_beta`); none for Unknown |

**Opus 5.6 and Sonnet 5.6 (#7276)**: the `preserved_thinking` 5.x surface plus `mid_conversation_system` and summarized thinking display; native 1M window, 200k default ceiling like every 1M model; no fast mode. Pricing (cents per 1k tokens): Opus 5.6 0.4 / 2.0, Sonnet 5.6 0.2 / 1.0, cache read ratio 0.05 for both.

**Fable 5.2 (`claude-fable-5-2`, #6980)**: `ClaudeModel::Fable52` shares the Fable 5.1 surface (same `GEN5_BOUND` arm as `Opus55 | Sonnet55 | Fable51`); parsed by `("fable", (Some(5), Some(2)))`, including dated, Vertex `@date` and Bedrock ids. Native 1M window. Pricing in `zeph-core/src/cost.rs` (cents per 1k tokens): input 0.8 ($8/M), output 4.0 ($40/M), cache read 0.02 ($0.20/M, ratio 0.025), cache write 1.25x input. A model id absent from the pricing table logs the existing one-shot unpriced WARN (`CostTracker::unpriced_models_warned`); A future `claude-fable-5-3` parses to `Unknown` until added.

**Mythos 5.2 (`claude-mythos-5-2`, #7031)**: `ClaudeModel::Mythos52` takes the Fable 5.2 capability set (`GEN5_BOUND` + `mid_conversation_system`, native 1M window), per Anthropic's statement that Mythos 5.2 has the same capabilities and constraints as Fable 5.2 (documentation source, no live probe: access-gated). `Mythos5` and `Mythos51` arms are unchanged. Pricing (cents per 1k tokens): Mythos 5.2 input 0.8 / output 4.0 / cache read ratio 0.025; Mythos 5.1 1.0 / 5.0 / ratio 0.025; Mythos 5 1.0 / 5.0 / ratio 0.1.

**Fast mode (`speed`, #7032)**: `[[llm.providers]]` `speed = "standard" | "fast"` (`zeph_config::ServiceSpeed`, default standard, only valid for `type = "claude"`). `ClaudeProvider::with_speed` collapses `Fast` to `Standard` with one WARN when `ModelCapabilities.supports_fast_mode` is false, so the wire `speed: "fast"` member (all five request body structs, `skip_serializing_if` none) can never reach an unsupported model (notably Opus 4.8, whose fast mode is removed 2026-11-30). No beta header is sent. `ResponseUsage.speed` carries the effective speed; `CostTracker::price_of`/`record_usage`/`price_of_auxiliary` take it and use a separate fast price table (Opus 5.5 0.8/4.0/ratio 0.05; Fable 5.2 and Mythos 5.2 1.6/8.0/ratio 0.025; cache write stays 1.25x the doubled input); a model without a fast row bills at the standard price with one WARN. Background cost (`record_background_cost`) and ensemble-member usage take cache, reasoning and speed from the serving provider's `last_response_usage()` and are priced with that provider's kind and `effective_model_identifier()` (router-safe) (#7058). The main-turn `record_cost` is unchanged and prices `auxiliary` with the main provider and `config.model_name`: a CoE shadow call (#6956) is added to the primary snapshot's `auxiliary`, so its tokens are billed at the main model's auxiliary price and speed, not the secondary's (documented limitation); context-token fill stays primary-only. The TUI status bar shows `fast` while the main provider's last call was fast. `usage.speed` is projected from the SDK type into `ResponseSpeed { Standard, Fast, Unknown }` (unknown or absent falls back to the configured speed); a 400 naming `speed` flips a per-provider latch so the request is retried once without `speed` (#7063). Out of scope: CLI flag, `/speed`, Opus 5 beta header.

`Unknown` is conservative: no `budget_tokens` or prefill, `tool_choice: auto`, no implicit thinking parameter, no beta header, no server compaction, no context window.

**Adaptive thinking (#7363)**: `set_thinking(Adaptive)` on a model without `adaptive_thinking` returns `ModelCapabilityMismatch` and changes nothing, and no adaptive thinking or reasoning effort is sent to it. When the config asks for it, the provider factory warns and builds the provider without thinking, for this error only.

### Context window ceiling

`ClaudeProvider::context_window()` returns the native window capped at `CLAUDE_DEFAULT_WINDOW_CEILING` (200 000, a `NonZeroU32`), so budgets stay at the long-standing 200k. `enable_extended_context = true` lifts the cap to the native window (1M on current models; Legacy gains it through the 1M beta, which is sent only when the flag is set and the model needs it; Haiku45 stays at 200k and warns). The ceiling is Claude-only: Gemini and OpenAI auto budgets are unchanged. A larger budget is also reachable via `memory.context_budget_tokens`.

### Server compaction wire (`compact-2026-01-12`)

- Request: `context_management: {"edits": [{"type": "compact_20260112", "trigger": {"type": "input_tokens", "value": N}, "pause_after_compaction": false}]}`. `N` is a `CompactionTrigger` (`zeph-config`, private field, `serde(try_from = "u32")`, minimum 50 000), set per provider with `server_compaction_trigger_tokens`. Unset means `max(50 000, 70% of context_window())` (140 000 at 200k), which stays below the tool-loop stop line (80% of the budget); a startup warning fires when an explicit trigger is at or above that line.
- Response block: `{"type": "compaction", "content": "..."}`. Streaming delivers one `content_block_delta` with `delta.type = "compaction_delta"` and the whole summary in `delta.content`, bounded by `max_compaction_bytes` and cut on a char boundary. A missing, null or empty summary yields no `Compaction` part and no `StreamChunk::Compaction`.
- `with_server_compaction(true)` is ignored with a warning on models without the `server_compaction` capability.
- `context_management` is sent only on `chat_with_tools` and the tools stream; plain `chat`, `chat_stream`, typed and vision requests never carry it, because they do not carry the full conversation history.
- `ChatResponse::Text { text, replay, compaction }` carries the summary of a text-only reply exactly as `ToolUse` does; it is never dropped. `replay` is the thinking-replay report (`ChatResponse::replay()`/`set_replay()` read it for either shape); Claude fills it on text replies, including the truncated-by-`max_tokens` path, and the streaming drainer does the same.
- `usage.iterations[]` entries of kind `compaction` are billed in addition to the top-level counters and exposed as `ResponseUsage::auxiliary` (`TokenUsage { input, output, cache_read, cache_write }`, the single usage type shared by `CostTracker`, `Channel::send_usage` and ACP); the top-level counters stay the context-size value. Unknown iteration kinds are not billed (warning).
- `LlmProvider::last_response_usage()` (and `LlmProviderDyn`) returns one immutable `ResponseUsage { input, output, cache: Option<CacheUsage { creation, read }>, reasoning: Option<u64>, auxiliary: Option<TokenUsage> }` snapshot; the method is required, `None` means the provider reported nothing. A provider builds the whole snapshot for a response and publishes it once through `UsageTracker::record` (one lock), so a reader never mixes two responses and cache/reasoning never carry over from an earlier response. A new request clears the snapshot (`send_with_retry` / stream open). `UsageTracker::clone` yields a fresh tracker: usage belongs to the instance that made the call. The router reports the serving provider's snapshot; a CoE shadow call is added to it as `auxiliary` (billed, never counted toward context size) (#6956).
- `LlmError::ApiError { provider, status, detail: Option<ApiErrorDetail { kind: Option<String>, message: String }> }` carries the scrubbed, length-capped provider error cause parsed from the `{error:{type,message}}`, `{error:{status,message}}` and `{error:"..."}` shapes (#7066); raw API-body logs are demoted to `debug` and one ERROR is emitted per failed native turn. CoE `chat_with_extras` / `chat_with_tools_extras` are called only when `router.coe` is set and request `logprobs`; a 400 to a logprobs request is retried once without them behind a per-instance latch (#7052).

### Beta latches

`BetaFeature::{Compact, ThinkingBinding}` each own an `AtomicBool` latch shared by provider clones. A 400 whose body names an active beta's header latches that beta off for the session (warn once) and the request is retried without it. The latch is the one-shot guard: a latched beta is no longer sent, so a repeat cannot name it. Any other 400 (including `context_management` validation errors) surfaces as an error. A 400 reporting a thinking block "bound to a different conversation" is classified first, as `LlmError::ThinkingBindingMismatch`, because that message also names `thinking-binding-controls-2026-08-01` when the header was absent and must not be read as a header rejection.

### Thinking binding wire

On `preserved_thinking` models (while not latched) the request carries `thinking: {"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}}` (an explicit adaptive type when thinking is not configured, equal to the server default) and the `thinking-binding-controls-2026-08-01` beta. `block_binding` is only valid beside adaptive thinking. The response's `input_transformations` (top level, or `message_start.message` when streaming) is folded into `ThinkingReplay::{Intact, Dropped { first_message_index }}`; the index is in wire `messages[]` space, never greater than the history index, so stripping from it covers at least the dropped blocks. Recovery when thinking and history disagree: `ThinkingReplay::Dropped { first_message_index }` strips thinking from that index of the agent's history once (only for `prefix_binding_mismatch` and unknown reasons; `model_binding_mismatch` and `organization_binding_mismatch` drops leave history alone so a Router/Triage model switch does not wipe reasoning), before the response's own assistant message is pushed; `LlmError::ThinkingBindingMismatch` (beta latched off, unknown model, or a rewrite that escaped the seam) strips all thinking from history and retries the call once. `chat_typed` on `structured_outputs` models sends `output_config.format = {type: json_schema, schema}` (merged into the existing `output_config`, no tools, no `tool_choice`) and parses the last text block; `stop_reason: schema_enforcement_failed` is resent once, then returns `StructuredParse`; the schema is normalized for the supported dialect (`additionalProperties: false` on every object, bound keywords and unsupported `format`s stripped), and a recursive `$ref` graph falls back to the tool path. On other `forbids_forced_tool_choice` models it sends `tool_choice: auto` plus a must-call system instruction and retries once with a user nudge; a second miss returns `StructuredParse`. `chat_typed` on the Router is the trait default (the router has no typed entry point), so a typed call through a router uses the system-prompt schema path.

### Key Invariants

- Capability decisions come only from `ClaudeModel::capabilities()` — NEVER from substring checks on the model id elsewhere
- NEVER send `budget_tokens` or a prefill turn to a model whose capability forbids it (sampling parameters are never sent to any Claude model), and NEVER send `block_binding` without adaptive thinking
- NEVER read a thinking-binding mismatch as a beta-header rejection
- A `stop_reason: "refusal"` (non-stream, plain chat, typed, text SSE and tool SSE via `message_delta`) MUST surface as `LlmError::Refused { provider, category, explanation }`, never as an empty reply; partial output is discarded.
- `LlmError::forbids_provider_fallback()` (`InvalidInput` or `Refused`) MUST stop every router fallback loop (default strategies, cascade chat and stream, tools path); a refusal records no availability, reputation or Thompson outcome. Embedding paths keep `is_invalid_input()` because embeddings never refuse.
- Streamed thinking is bounded by `max_thinking_bytes` counting thinking text, `signature_delta` bytes and `redacted_thinking.data`; an oversized block is dropped whole together with every later thinking block of the response.
- Adjacent text blocks stay separate blocks on the stream (`ToolSseEvent::TextBlockStart` + `AssistantContentBuilder::begin_text_block`) and non-stream paths, so both produce identical `AssistantContent`.
- A beta latch flips at most once; the retry it triggers cannot loop
- NEVER store prefix-guard state in a shared instance atomic: the policy travels per request in `messages[0].metadata.request_policy` and fingerprints are keyed by `ConversationKey`

## Blank Tool-Path Replies (#7334)

- Router `chat_with_tools`: a blank `Text` reply without a compaction summary becomes `LlmError::EmptyResponse` and takes the fallback path, only when the last non-`System` message carries no tool result. Usage is recorded once
- After a tool result a model may end the turn without text on purpose: the reply passes through, with no second call and no availability penalty
- Agent loop: an empty reply is never persisted, pushed or cached. It shows a notice asking to try again; after a tool result it shows a neutral line without retry advice, because a retry would repeat the tool's effects. The usage row is still written

## Runtime Model Switch (`/model <id>`, #7326)

- Rebuilds the provider from the active pool entry with the new `model`, through the same path as `/provider`; the model is not persisted
- Rejected with a pointer to `/provider` when the active provider is a router or triage, or when no pool entry or snapshot exists. On failure nothing changes
- Thinking and reasoning-effort settings are per provider: the reply carries the same reset note as `/provider`
- `/provider <active name>` restores the configured model. Exception: an entry without a configured model (candle, gonka) answers "already active"

## Tool-Call ID Uniqueness (OpenAI/Compatible) (#6506, #6501)

`convert_messages_structured` (OpenAI provider; also used by `CompatibleProvider`, which
delegates message conversion to it) runs a `dedupe_tool_call_ids` pass at the end of
conversion. Some OpenAI-compatible backends derive their `tool_call.id` counter relative to
their own perceived context window; after Focus-based context compaction shrinks what Zeph
sends, the backend's counter can reset and re-mint an id that collides with one still present
earlier in the still-serialized history. A colliding `tool_calls[].id` is rejected outright by
the backend (`tool_calls[].id must be unique within the request`), stalling the turn.

`dedupe_tool_call_ids` walks the outgoing request in order, rewrites any repeated
`tool_calls[].id` to a freshly-minted unique id, and keeps the paired `tool`-role message's
`tool_call_id` in sync (FIFO pairing per original id, so multiple collisions on the same
original id resolve to the correct occurrence).

### Key Invariants

- Every `tool_calls[].id` in a single outgoing request MUST be unique before serialization —
  this is a hard wire-format requirement of the OpenAI-compatible API, not an optional
  cleanliness pass
- Ids that never collide MUST be left untouched — only colliding ids are rewritten
- Rewriting a `tool_calls[].id` MUST update the paired `tool`-role message's `tool_call_id` to
  match — an unpaired rewrite corrupts call/response matching
- Dedup applies to both `openai` and `compatible` provider types, since `CompatibleProvider`
  delegates message conversion to `OpenAiProvider`
- Zeph does not mint `tool_call.id` values itself — it replays whatever the upstream model
  returned as history; the fix is defensive rewriting on the outbound path, not a change to id
  generation

## o-Series Models (OpenAI)

OpenAI o-series models (`o1`, `o2-*`, `o3`, `o4-mini`, `o4`, and any model matching the
`o` + digit prefix pattern) require `max_completion_tokens` in the API request body instead
of `max_tokens`. Zeph detects o-series models at request time via prefix match and uses the
correct field name automatically (commit #4591). This applies to:

- `chat` / `chat_stream` requests (uses `max_completion_tokens` when model is o-series)
- `chat_with_tools` requests

The o-series path also uses a separate `context_window` branch for context-length calculation
(#4811): when the model is o-series, context window is looked up from an internal table keyed
by model prefix rather than from the default `max_tokens` field.

### Key Invariants

- o-series detection uses model name prefix match — NEVER hardcode specific model names
- `max_tokens` must NOT be sent for o-series models — use `max_completion_tokens` only
- Non-o-series models continue to use `max_tokens`
- o-series `context_window` lookup uses the prefix table — NEVER fall back to the generic default

## Configurable SSE Buffer Caps (`StreamLimits`) (#4750, #4808, #4790)

`StreamLimits` in `LlmConfig` caps the size of SSE streaming buffers to prevent runaway
memory growth from malformed or oversized provider responses:

```toml
[llm.stream_limits]
max_tool_json_bytes = 4194304    # 4 MiB — tool call JSON accumulator
max_thinking_bytes = 1048576     # 1 MiB — thinking/reasoning block accumulator
max_compaction_bytes = 32768     # 32 KiB — compaction response accumulator
```

`ClaudeProvider` accepts `StreamLimits` via `.with_stream_limits()` builder. The fields are
wired through `LlmConfig`, `provider_factory`, and `src/init`. Migration step 56 injects a
commented `[llm.stream_limits]` hint into existing configs.

### Key Invariants

- `max_tool_json_bytes` default is 4 MiB — NEVER lower the default below 512 KiB (real tool schemas can be large)
- When a streaming buffer exceeds its cap, the stream is terminated with an error — NEVER silently truncate
- `StreamLimits` applies only to Claude streaming paths — other providers use equivalent internal caps

## Embedding Helpers in `LlmConfig` (#4850, #4840)

`effective_embedding_model` and `stable_skill_embedding_model` are moved from
`zeph_core::provider_factory` to `LlmConfig` in `zeph_config`, consistent with the
`stt_provider_entry` precedent. `impl Default for LlmConfig` is derived via serde
deserialization of an empty TOML string, so all `#[serde(default)]` fields produce a
well-typed default. All call sites in `src/bootstrap/` and `src/runner.rs` are updated
accordingly.

### Key Invariants

- `effective_embedding_model` and `stable_skill_embedding_model` live in `LlmConfig` — NEVER re-add them to `provider_factory`
- `LlmConfig::default()` must round-trip through empty TOML — NEVER implement `Default` by hand

## Tool-Pair Repair (`zeph_llm::tool_pairing`) (#6771, #6770, #6769, #6762, #6781, #6783)

`crates/zeph-llm/src/tool_pairing.rs` is the single, shared definition of "orphaned"
`ToolUse`/`ToolResult` pairing and repair, used by **both** the Claude request builder's
per-request hot path (`claude/request.rs`) and the OpenAI/OpenAI-compatible request builder's
per-request hot path (`openai/mod.rs`'s `convert_assistant_tool_message`/
`push_user_tool_messages`, issue #6781) — previously only Claude had a request-build-time
backstop, so an orphan surviving upstream trim/sanitize passes could reach OpenAI or an
OpenAI-compatible/Ollama endpoint unrepaired and produce a 400/422. Also used by every
history-mutating call site that previously implemented its own copy:
`zeph-core::agent::subagent_commands::trim_parent_messages`,
`zeph-core::agent::shutdown::flush_orphaned_tool_use_on_shutdown`,
`zeph-subagent::agent_loop::trim_message_history`, and
`zeph-agent-persistence::sanitize::sanitize_tool_pairs`. Prior to this consolidation each site
independently reimplemented pairing, and one (`trim_parent_messages`, issue #6770) matched
against a **global** id set rather than adjacency, cross-pairing an orphan against an unrelated
call sharing its id under Ollama-style `format!("call_{i}")` id reuse.

Request-time repair coverage per provider: Claude, OpenAI family, and Gemini = Layer A over the
`AgentVisible` projection (#6814); native Ollama = N/A (no tool-call ids on the wire).

### Agent visibility (`zeph_llm::provider::AgentVisible`) (#6814)

Messages with `MessageVisibility::UserOnly` (originals replaced by a deferred tool-pair summary)
and `MessageVisibility::Marker` (bookkeeping such as the focus checkpoint) must never reach a
provider. `AgentVisible<'a>` is the borrowed, filtered projection; its only
constructors filter (`AgentVisible::new`, `From<&[Message]>`), and exposes `iter`/`len`/`get`/
`next_non_system`/`prev_non_system`. Every request builder converts through it: OpenAI
`convert_messages`/`_vision`/`_structured`/image detection/`debug_request_json`, Gemini
`convert_messages` + tool-name lookup, native Ollama `chat`/`chat_stream`/`chat_with_tools`/
`debug_request_json`, Candle `ChatTemplate::format`, and Claude `split_messages*`. Emission and
Layer A classification share the same view, so a pair straddling a hidden message is classified
as it is emitted. `tool_pairing::{next,prev}_non_system` are generic over `M: Borrow<Message>`.
Downgrade wording is shared: `tool_pairing::{downgraded_tool_use_text, downgraded_tool_result_text}`
(Claude, OpenAI, Gemini). Gemini renders an unmatched `ToolUse`/orphaned `ToolResult` as a text part.

Three layers, plus one prevention primitive:

- **`pair_safe_cut(messages, cut, floor)`** — cut *prevention* (#6782): places history-removal
  cuts (compaction drain, budget trim, memory-first drain) so they never separate a `ToolUse`
  from its `ToolResult`. Presence-based by design (an in-flight `ToolUse` counts as paired); it
  prevents orphans rather than classifying them, so it is the one sanctioned exception to the
  "no second pairing predicate" invariant below.

- **Layer A** — `unmatched_tool_use_ids(msg, next)` / `unmatched_tool_result_ids(msg, prev)` /
  `resolved_tool_result_ids(next)`: pure classification, adjacency-scoped against an
  already-resolved neighbour message (works for both `Vec<Message>` and `Vec<&Message>` callers).
  `ToolUseRequest.id`, `MessagePart::ToolUse.id` and `MessagePart::ToolResult.tool_use_id` are
  `zeph_common::ToolCallId` (transparent serde; wire format and stored history unchanged); the
  id sets returned by Layer A stay `HashSet<&str>` views. The tool-execution layer (`ToolCall`, tool events) uses `zeph_common::ToolExecutionId`, distinct from the provider-assigned `ToolCallId` (#6964).
  `resolved_tool_result_ids` is the "matched" half of `unmatched_tool_use_ids` factored out so a
  caller testing arbitrary candidate ids (not necessarily drawn from a `Message`'s own `parts`)
  against the same adjacency-scoped resolution set does not reimplement the predicate — used by
  `zeph-core::agent::tool_execution::focus::persist_cancelled_tool_results`'s idempotency guard
  (issue #6783), which checks a caller-supplied `&[ToolUseRequest]` batch rather than an assistant
  message's own parts.
- **`next_non_system(messages, at)` / `prev_non_system(messages, at)`** — the single shared
  definition of "next/previous adjacent message", skipping any `Role::System` messages in
  between; used by every call site that classifies orphans against `&[Message]` directly rather
  than a pre-filtered `visible` slice (contrast `claude::request::split_messages_structured`,
  which pre-filters agent-visible non-system messages and indexes that slice instead).
- **Layer B** — `repair_tool_pairs` / `repair_window`: mutating repair built strictly on top of
  Layer A, parameterized by `OrphanAction` (`Delete` or `DowngradeToText`) for orphaned
  `ToolResult` handling; orphaned `ToolUse` is always deleted regardless of `action`.
  `repair_window` additionally enforces that the first non-system message has role `user`
  (required by the Anthropic API), looping the pairing repair and the leading-role drop to a
  joint fixed point since dropping a leading non-user message can newly orphan a pair that was
  otherwise well-formed.

### Key Invariants

- Pairing is always adjacency-scoped (immediately preceding/following non-system message via
  `next_non_system`/`prev_non_system`) — a global id set across the whole history is NEVER an
  acceptable match, since it produces the #6770 cross-pair defect under any provider that reuses
  `tool_use_id`s across turns
- Layer B MUST call Layer A for every orphan decision — no second, independent pairing predicate
  may exist anywhere in the module, other than `pair_safe_cut`'s presence-based cut placement
  (this is a reviewer-verified property of the source, not a grep-checkable pattern)
- The Claude `GatedStructuredHistory`/`GatedPlainHistory` are empty or lead with a `user`
  message by construction: a non-`user` leading turn gets a `LEADING_USER_ANCHOR` user message
  prepended in `new` (after the cache-breakpoint cap and the no-prefill strip) — messages are
  never dropped to satisfy this, so no tool pair or compaction block is severed. An all-assistant
  history under no-prefill stays empty (a loud API 400, not a fabricated request)
- An orphaned `ToolUse` part is always deleted, never downgraded — it has no safe text form
  worth preserving as conversation content
- `Role::System` messages are never removed by repair, regardless of content or parts state
- The Claude request builder's `StructuredApiMessage` list must never contain an entry with an
  empty block array — Anthropic rejects an empty content array. This applies to every producer of
  an empty block list (an orphaned empty-content `ToolResult`, or a message whose only parts are
  `ThinkingBlock`/`RedactedThinkingBlock`/`Compaction`/whitespace-only `Text` on the user role),
  not only the tool-pairing case
- The `[tool result: {id}] {content}` downgrade marker (space, no underscore) MUST stay
  distinguishable from `has_meaningful_content`'s recognized `[tool_result: ` marker (underscore)
  — a downgraded orphan must always read as "meaningful" content so it is never later mistaken
  for empty, marker-only text and dropped as the window's leading anchor
- An idempotency guard that checks "is this tool call already resolved" (e.g.
  `persist_cancelled_tool_results`) MUST be adjacency-scoped via `resolved_tool_result_ids`
  against the message adjacent to the current turn boundary — NEVER a scan of the whole turn
  tail, which a later, unrelated `ToolResult` reusing an orphaned call's id (Ollama-style
  batch-index id reuse) can fool into wrongly treating the orphan as already resolved and
  silently skipping its shutdown tombstone (#6783). When no turn-boundary `Role::Assistant`
  message exists in history at all, treat every id as unresolved rather than guessing a
  boundary — the safe failure direction is a spurious duplicate tombstone, never a silently
  dropped one.

## Claude Message Coalescing and Compaction Rendering (#6815)

- `split_messages_structured` coalesces consecutive same-role `StructuredApiMessage`s into one multi-block message, deterministically, after Layer A downgrade and before the cache breakpoint/anchor. Dropped/hidden messages and a compaction block followed by assistant output otherwise leave adjacent same-role entries
- Coalescing is order-preserving: blocks of merged messages are concatenated in message order, so thinking stays ahead of the text and `tool_use` blocks that followed it
- Request-side thinking scope: `messages[0].metadata.request_policy` (`RequestPolicy { thinking: ThinkingScope, conversation: ConversationKey }`, stamped by the agent before every send, never persisted) wins. `None` keeps the model-based scope: on `preserved_thinking` models only assistant messages after the last `MessageOrigin::TurnInput` carry thinking blocks (`ThinkingScope::CurrentTurn`), other models forward thinking from every turn, and without a turn-input marker nothing is dropped. `Some(Verbatim)` (pinned `append` conversation, `[[088-prompt-cache-prefix-stability/spec]]`) forwards thinking from every turn and enables the prefix guard
- Tool responses carry `ChatResponse::ToolUse { content: AssistantContent, replay: ThinkingReplay }`: the thinking, text and `tool_use` blocks in the order the model produced them (streaming: arrival order), plus the provider's `input_transformations` verdict. The agent stores the blocks verbatim in one assistant message and never persists thinking
- After a server-compaction mirror the request carries `system` (the System messages), an `assistant` turn starting with the `compaction` block, then the turn input; recall injected later lands after the compaction block (`context_floor`)
- Gemini renders a `MessagePart::Compaction` part as a plain text part (previously dropped, leaving an empty turn)

## Prefix Guard, Mid-Conversation System Directives and Typed Path (#6846, #6848)

- `MessagePart::TurnContext` is rendered by every content branch through `Message::to_request_text`. Claude: `Retrieved` is a user text block before the user text; `Directives` is a wire `role:"system"` message only when the turn input is the last visible message or is directly followed by an assistant message, otherwise a user text block after the user text (an abandoned turn input coalesces with the next turn as plain text, so no thinking is at risk). Other providers render both blocks as user text
- `ClaudeModel.mid_conversation_system` (Opus 5, Opus 5.5, Opus 5.6, Opus 4.8, Fable 5, Fable 5.1, Fable 5.2, Mythos 5/5.1/5.2, Sonnet 5.5, Sonnet 5.6) gates the system rendering; a 400 "not supported" latches the user-text fallback once, like the beta latches. `apply_cache_breakpoint` targets the last wire message that is not a mid-conversation system message
- Prefix guard (only when `request_policy` is `Some`): after building a `chat_with_tools` or tool-stream request the provider hashes the wire projection (system blocks, tools, each wire message, `cache_control` removed) plus the wire-to-history index map and compares it with the fingerprint stored under the same `ConversationKey` (`prefix_fingerprints`: bounded `VecDeque`, capacity 16, oldest evicted, clones start empty). Divergence at wire index `k` (system or tools change means `k = 0`) drops thinking from `k` in the payload as a trailing run and reports `ThinkingReplay::Dropped { first_message_index: history_idx(k) }`, merged by minimum index with the server verdict (tool stream: a synthetic first `ToolSseEvent::ThinkingReplay`). The fingerprint is stored after the thinking drop and committed once the provider accepts the response (HTTP 200 for streams, before the stream is consumed); each internal retry recomputes it from the body it sends. One `llm.claude.prefix_guard{reason, wire_index, history_index}` span per divergence, none in steady state. One-shot `chat` calls do not touch the fingerprints
- `LlmProvider::prefix_cache() -> PrefixCache { None, Prefix { ttl: Option<Duration> } }`: Claude is `Prefix` when `cache_user_messages`, with `ttl` from `prompt_cache_ttl` (`CacheTtl::duration`: `Ephemeral` 5 min, `OneHour` 1 h; unset means `Ephemeral`); Router and Triage are `Prefix` if any sub-provider is; two known TTLs keep the longer one and a known TTL next to an unknown one becomes unknown, so a router never reads a live cache as expired (`PrefixCache::or`; same aggregation as `thinking_binding`); Masked and Any delegate. `ttl()` is `None` when the provider cannot say, which callers treat as an unknown cache age
- Streamed usage: `StreamUsage` merges `message_start` and `message_delta` into one `ApiUsage`, recorded through the shared `record_api_usage` after each (also calls `log_cache_usage`); compaction iterations count as auxiliary usage. `clear_response()` clears usage, cache, auxiliary and reasoning state but not `last_ttft`, so a stream failing before `message_start` leaves no stale values
- Typed path: `LlmProvider::chat_typed` returns `impl Future<Output = Result<T, LlmError>> + Send` (`T: DeserializeOwned + JsonSchema + Send + 'static`, `Self: Sized`); `LlmProviderDyn::chat_typed_boxed` and the `AnyProvider`/`MaskedProvider` overrides reach native overrides (`output_config.format` through Masked, with masked content). `chat_typed_erased` is removed

## Runtime Note Rendering (#6786, #6817)

`MessagePart::RuntimeNote` (spec 001 section 4) is rendered per builder: Claude emits a `text` block after the `tool_result` blocks of the tail `user` message; OpenAI-family emits a `user` message directly after the `tool` messages (`push_user_tool_messages`); Gemini adds a text part after the `functionResponse` parts of the same merged `user` content (live-verify acceptance); Ollama `convert_message_structured` returns `Vec<ChatMessage>` (tool message, then `user` note message); Candle and the plain (non-tool) paths use `Message::to_request_text`. Plain-path `ApiMessage.content` is `Cow<str>` for that reason. Caching: notes are appended to the last message only, so the cached prefix (tools, system, earlier messages) is unchanged within a tool loop; the k to k+1 prefix is byte-identical only while tool_filter, pruning, deferred summaries and soft compaction are inactive. In the `replace` layout the per-turn system rebuild (skills bodies, volatile block) still busts the message cache once per turn; the `append` layout removes it (#6846, #6820).

## Key Invariants

- A request builder MUST go through `AgentVisible` — never iterate a raw `&[Message]` for emission or adjacency
- Provider methods are always `&self` — immutable, concurrent-safe. This scopes to **request/inference** methods (`chat`, `chat_stream`, `chat_with_tools`, …). In-place `&mut self` config setters applied only at turn boundaries between requests (e.g. `set_reasoning_effort`, and the runtime `set_thinking`/`set_thinking_budget`/`set_thinking_level`/`apply_reasoning_effort` setters from `[[specs/070-runtime-thinking-controls/spec]]`) are exempt — request methods remain `&self`.
- `debug_request_json()` must return exactly the JSON that would be sent to the API — used for debugging and testing. Claude exception (approved): the dump adds a top-level `anthropic-beta` key carrying the header value
- `last_response_usage()` is updated after every call — must be accurate for cost tracking
- `chat`, `chat_stream`, `chat_with_tools` are independent codepaths — do not delegate one to another
- Candle and metal/cuda features are mutually exclusive in the build
- Provider identity is the `name` field from `[[llm.providers]]` — never resolved by type string

## Keepalive Ping (#6911, spec 091)

- `LlmProvider::keepalive_ping(&KeepaliveRequest) -> KeepaliveOutcome` defaults to `Unsupported`; `AnyProvider`, `LlmProviderDyn`, the masking wrapper (masks the replayed messages) and the router forward it. Claude overrides it: a non-streaming request on the SDK `keepalive` client (no retries, no middleware) with the captured messages and tools, `max_tokens` from `keepalive_output_cap`, writing nothing to provider usage, the prefix guard or the status channel; it skips below `cache_min_tokens`.
- A router pings the backend named by `keepalive_provider`, else its single prefix-caching backend, else reports `Unsupported`.
