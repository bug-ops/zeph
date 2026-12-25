# Observability & Cost Tracking

## OpenTelemetry Export

Zeph can export traces via OpenTelemetry (OTLP/gRPC). Feature-gated behind `otel`.

```bash
cargo build --release --features otel
```

### Configuration

```toml
[observability]
exporter = "otlp"                        # "none" (default) or "otlp"
endpoint = "http://localhost:4317"       # OTLP gRPC endpoint
```

### Spans

| Span | Attributes |
|------|------------|
| `llm.turn_call` | `model`, `provider` |
| `tool_exec` | `tool_name` |

Traces flush gracefully on shutdown. Point `endpoint` at any OTLP-compatible collector (Jaeger, Grafana Tempo, etc.).

## Feedback Calibration Events

The correction detector emits one `tracing` event with target `feedback_calibration` (level `info`) for every LLM-backed feedback verdict that reaches the confidence gate. It is instrumentation only; detection behavior is unchanged. Use it to tune the confidence threshold offline.

| Field | Values |
|-------|--------|
| `source` | `judge` or `llm_classifier` |
| `kind` | `explicit_rejection`, `alternative_request`, `repetition`, `self_correction`, `neutral`, or `other` |
| `raw_confidence` | confidence as reported by the model |
| `confidence` | `raw_confidence` clamped to 0.0-1.0 |
| `threshold` | gate threshold in effect |
| `decision` | `not_correction`, `passed` or `suppressed` (a correction below the threshold, downgraded to neutral) |

Message text and model reasoning are never logged. Show only these events with `RUST_LOG=feedback_calibration=info`.

## Local Chrome Traces

With `[telemetry] enabled = true` and `backend = "local"` (feature `profiling`), Zeph writes Chrome JSON traces to `trace_dir`. Spans are recorded in async style: every span is a `b` (begin) event paired with an `e` (end) event that share an `id`, never a complete `X` event.

Span fields are exported only with `include_args = true` (default `false`, because arguments can carry content). A field recorded after the span was created, such as a token count known only at the end of an operation, is written on the `e` event; the `b` event carries only the fields set at creation. Read both events, or the `e` event alone, when looking for late fields.

## Cost Tracking

Per-model cost tracking with daily budget enforcement.

### Configuration

```toml
[cost]
enabled = true
max_daily_cents = 2500   # Daily spending limit in cents (default: 2500 = $25.00; 0 = unlimited)
```

### Built-in Pricing

| Model | Input (per 1M tokens) | Output (per 1M tokens) |
|-------|----------------------|------------------------|
| Claude Sonnet | $3.00 | $15.00 |
| Claude Opus | $15.00 | $75.00 |
| GPT-4o | $2.50 | $10.00 |
| GPT-4o mini | $0.15 | $0.60 |
| GPT-5 mini | $0.25 | $2.00 |
| Gemini 4 Carbon | $4.00 | $20.00 |
| Gemini 4 Neon | $3.00 | $15.00 |
| Gemini Helium, Gemini 4 Hydrogen | $1.50 | $7.50 |
| Gemini 3.8 Flash, 3.6 Flash | $1.50 | $7.50 |
| Gemini 3.5 Flash-Lite | $0.30 | $2.50 |
| Gemini 3.1 Flash-Lite | $0.25 | $1.50 |
| Gemini 3.1 Pro Preview | $4.00 | $18.00 |
| Gemini 3 Flash Preview | $0.50 | $3.00 |
| Gemini 2.5 Flash-Lite | $0.10 | $0.40 |
| Ollama (local) | Free | Free |

Gemini rows use the Standard tier text rate. Where Google's price depends on the date or the prompt size, Zeph uses the higher rate, so the daily limit is never under-counted. Model ids that Google reroutes are billed at the target model's rate. A Gemini model without a built-in price is recorded as zero and logs a warning.

Budget resets at UTC midnight. When `max_daily_cents` is reached, LLM calls are blocked until the next reset.

### Plans at the Daily Limit

A running [plan](../concepts/task-orchestration.md) checks the limit before each step that calls a
model. If the limit is reached, running tasks are canceled and the plan is paused instead of failed:

```text
Plan paused: the daily limit is reached. Use `/plan retry` and then `/plan confirm` once budget is available.
```

Completed tasks are not run again. If the last task is the one that crosses the limit, the plan
stays completed and you see the task results without a summary.

Running sub-agents check the limit too, before each of their own model calls. A sub-agent that
reaches it stops, and you see a `daily budget exhausted` message in place of its result.

In `zeph serve`, each session gets its own cost tracker built from `[cost]`, but all sessions of the process share one daily ledger: `max_daily_cents` is a single cap across sessions, reset at UTC midnight and not persisted across restarts. Session spend is tracked per session. No tracker is attached when `enabled = false`.

Current spend is exposed as `cost_spent_cents` in `MetricsSnapshot` and visible in the TUI dashboard.

### Per-Provider Cost Breakdown

`CostTracker` records token usage per provider name alongside the aggregate totals. Cache pricing is applied automatically per provider type (Claude: cache read = 10% of prompt or less, cache write = 125%; OpenAI: cache read = 50%; Gemini: the listed cache-read rate; others: 0%).

The `/status` CLI command renders a per-provider table when cost tracking is enabled:

```
Provider         Input    Cache R   Cache W   Output    Cost ($)   Reqs
─────────────────────────────────────────────────────────────────────────
claude           12 500      4 200     1 100    3 200    0.0043      8
openai            5 000      2 000         0    1 500    0.0012      3
```

The same table is available in the TUI via the `/cost` command. Providers are sorted by cost descending. The breakdown resets alongside the daily spending total at UTC midnight.

`MetricsSnapshot.provider_cost_breakdown` exposes the per-provider data for programmatic access.

### Token Counting

Completion token counts use the `output_tokens` field from the API response (OpenAI, Ollama, and Compatible providers). Streaming paths retain a byte-length heuristic (`response.len() / 4`) as a fallback when the provider returns no usage data. Structured-output calls (`chat_typed`) also record usage so `eval_budget_tokens` enforcement reflects real token counts.

### Cost Per Successful Task (CPS)

CPS measures the average cost of reaching a successful agent turn (one where the LLM responded without errors). This metric is more meaningful than raw token cost because it factors in failed turns, retries, and provider switching.

The `/cost` command displays CPS alongside token costs:

```
Cost per successful task: $0.0089 (123 successful turns, $1.09 total)
```

CPS resets daily at UTC midnight alongside the cost budget. Use it to track whether your agent is becoming more or less efficient over time.

**In code:** access via `MetricsSnapshot.cost_cps_cents` and `MetricsSnapshot.cost_successful_tasks`.

### Per-Message Usage Records

Every LLM call that contributes to cost tracking is durably recorded in the `usage_records` table, indexed by message ID. This provides a detailed audit trail of per-message token counts, latency, and cost — useful for understanding what drove total spend.

**Accessing usage data:**

- **CLI**: `zeph usage <message_id>` shows token counts and cost for a specific conversation message
- **SQL query**: 
  ```sql
  SELECT message_id, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, 
         cost_cents, latency_ms, ttft_ms FROM usage_records 
  WHERE created_at > datetime('now', '-1 day') 
  ORDER BY cost_cents DESC;
  ```

Each row records:
- **input_tokens, output_tokens, cache_read_tokens, cache_write_tokens** — token count breakdown
- **cost_cents** — total cost in cents, calculated using the same pricing formula as the daily aggregate
- **latency_ms** — total round-trip time (including retries and backoff)
- **ttft_ms** — time-to-first-token (true value on streaming paths, time-to-first-byte proxy on non-streaming)
- **tokens_per_sec** — generation throughput (output_tokens / (latency_ms - first-token time) * 1000), filled in only for streamed calls where the first token was timed
- **message_id** — links to conversation message (NULL for calls not tied to a message, such as planner, aggregator, verifier and background work)

Background work is recorded too and counts against `max_daily_cents`: memory and learning tasks, orchestration (planning, inline tasks, verification), compaction, ACP session titles and resume condensation. A call is priced under the model that served it, and a router also bills each discarded attempt that returned usage. Embedding calls are recorded for OpenAI, OpenAI-compatible, Gemini, Gonka and Cocoon providers. Standalone CLI commands that run without an agent, such as `zeph knowledge` and `zeph bench`, are not recorded.

Usage rows are written inline-awaited alongside cost tracking — no separate toggle or config needed. They honor the same `[cost] enabled` gate: when cost tracking is off, usage records are not written.

## TaskSupervisor Metrics

Zeph uses a `TaskSupervisor` to manage background tasks (embedding, memory consolidation, file watching, etc.). Task metrics provide CPU and wall-time measurement for performance debugging.

### Enabling Task Metrics

Task metrics compile unconditionally — no feature flag needed. Build normally:

```bash
cargo build --release
```

Each supervised task records:

- **Wall-time**: elapsed time from spawn to completion
- **CPU-time**: actual CPU cycles spent (OS-level thread time measurement)

Note: the `task-metrics` feature flag was consolidated as always-on in v0.20.x.

### Viewing Task Metrics

**In the TUI**, open the task registry via command palette:

```
Ctrl+P -> /tasks
```

Shows a live table of all active/completed tasks:

| Column | Meaning |
|--------|---------|
| Name | Task identifier (e.g., `chunk_file_42`, `memory_eviction`) |
| State | Running / Waiting / Completed / Aborted |
| Uptime | Seconds since last restart |
| Restarts | Number of times task has restarted |

**In Jaeger traces**, task metrics appear as span attributes:

- `task.wall_time_ms` — total elapsed time
- `task.cpu_time_ms` — CPU time actually spent
- `task.name` — task identifier

**Via metrics export**, histograms are emitted to OTLP:

```
zeph.task.wall_time_ms    # milliseconds
zeph.task.cpu_time_ms     # milliseconds
```

Use `tokio-console` for real-time task monitoring when connecting to a running Zeph instance.

### Example: Debugging Slow Indexing

If code indexing is slow, check the task registry:

```
Name              State   Uptime  Restarts
────────────────────────────────────────────
chunk_file_12     Done    2345ms  0
chunk_file_13     Done    1890ms  0
chunk_file_14     Running 523ms   0
indexer_refresh   Done    5400ms  0
```

High wall-time with low CPU-time suggests I/O blocking (network, disk). High CPU-time suggests compute-heavy embedding. View the Jaeger trace for `chunk_file_14` to see where time is spent in the embedding pipeline.
