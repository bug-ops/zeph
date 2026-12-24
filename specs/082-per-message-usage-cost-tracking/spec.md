---
aliases:
  - Per-Message Usage/Cost Tracking
  - Per-Message TTFT and Throughput
tags:
  - sdd
  - spec
  - observability
  - cost-tracking
  - parity-gap
created: 2026-07-20
status: draft
related:
  - "[[constitution]]"
  - "[[048-slm-cost-metrics/spec]]"
---

# Feature: Per-Message Usage and Cost Tracking

> [!info] Metadata
> **Author**: rust-researcher (CI cycle 1431)
> **Branch**: `feat/issue-6549/per-message-usage-cost-tracking`
> **Finding type**: parity gap / enhancement, P3 (single reference project so far)
> **Issue**: GitHub #6549

## 1. Overview

### Problem Statement

Zeph's cost/usage tracking is aggregate-only. `CostTracker` (`crates/zeph-core/src/cost.rs:160,44-51,198-209`) folds every `record_usage()` call directly into a `CostState { spent_cents, providers: HashMap<String, ProviderUsage> }` keyed by **provider name**, reset at the UTC day boundary — never keyed by message or turn id, and never persisted per-message. The `messages` table (`crates/zeph-db/migrations/sqlite/001_init.sql:6-12`) has no token/cost/latency columns; later migrations (`014_message_metadata.sql`, `070_message_category.sql`, `073_message_visibility_enum.sql`) add visibility/category flags but nothing usage-related. `UsageTracker` (`crates/zeph-llm/src/usage.rs:14`) and `LlmProvider::last_usage()`/`last_cache_usage()` (`crates/zeph-llm/src/provider.rs:919-927`) hold only the *most recent* call's token tuple in a `Mutex`, overwritten every call. TTFT/throughput exist only as ephemeral TUI state (`StreamRate` in `crates/zeph-tui/src/delights.rs:29-90`, feeding the status bar at `crates/zeph-tui/src/widgets/status.rs:490-509`) showing the *last completed turn's* numbers only — never written to DB, never retrievable historically per message.

Goose (reference agent, `aaif-goose/goose`, v1.42.0/v1.43.0, July 2026) ships "per-message usage stats UI (tokens, cost, TTFT, tok/s)" plus "per-message usage/cost tracking with derived session totals" — each individual message carries its own usage record, and session totals are *derived by summing* those records rather than being the only thing tracked. This was flagged as an open comparison item in a prior cycle (CI-1394, 2026-07-17) and left as "not confirmed present or absent" for zeph; code verification this cycle (CI-1431, 2026-07-20) confirms zeph has no equivalent.

### Goal

Every assistant message/turn persists its own usage record (input/output/cache tokens, cost in cents, TTFT, tokens/sec) queryable independently of the running session/daily aggregate. **Every** LLM call that feeds `CostTracker` — the conversational turn loop AND background/orchestration calls (planner, aggregator, ensemble members, scheduled/A2A tasks) — also emits a durable usage row, so the sum of the current UTC day's rows reconciles with `CostTracker.current_spend()`. Background/orchestration rows carry no `message_id` (there is no persisted conversational `Message` for them); conversational rows link to their `messages.id`.

### Out of Scope

- Changing `CostTracker`'s daily-budget enforcement semantics (spec `048-slm-cost-metrics`) — this spec adds a finer-grained record alongside it, not a replacement.
- A TUI per-message usage display — a natural follow-up once the data exists, but the data model is the blocking gap; UI is a separate, smaller PR.
- Cross-session aggregation or historical analytics dashboards beyond simple per-message/per-session queries.

## 2. User Stories

### US-001: Operator diagnosing a cost or latency spike
AS A Zeph operator investigating why a session's cost or latency jumped
I WANT to see which individual message(s) drove the increase (tokens, cost, TTFT, tok/s per message)
SO THAT I can pinpoint the expensive or slow turn instead of only seeing a daily/session aggregate

**Acceptance criteria:**
- A queryable per-message record exists with: input tokens, output tokens, cache read/write tokens, cost (cents), TTFT (ms), tokens/sec, provider name, model name.
- The record persists across process restarts (DB-backed, not in-memory `Mutex` state).
- `SUM(cost_cents)` over usage rows created during the current UTC day equals `CostTracker.current_spend()` (live current-day reconciliation). Rows are permanent and message-keyed; `CostTracker` resets at the UTC boundary and is provider-keyed, so reconciliation is defined for the current day only, never historically. Caveat: `usage_records.message_id`/`conversation_id` cascade-delete (`ON DELETE CASCADE`) when their parent `messages`/`conversations` row is purged (e.g. same-day conversation purge via the overflow/summary sweep) — the corresponding rows vanish from the `SUM`, but `CostTracker`'s in-memory daily aggregate is not decremented, so the reconciliation invariant can transiently desync in that edge case. Accepted for this MVP (low-sensitivity telemetry, not an audit trail).
- `ttft_ms` is populated on every LLM call that traverses an HTTP round-trip (Claude/OpenAI/Ollama/Gemini/Gonka/Cocoon, via `AnyProvider`/`MaskedProvider`/`TriageRouter` delegating to the active inner provider): the true time-to-first-token when the call streams — captured today only on the one production streaming path, speculative decoding, at `SpeculativeStreamDrainer::drive`'s stream-consumption point in `zeph-core` — otherwise a **TTFB (time-to-first-byte) proxy** measured from request-send to arrival of the first HTTP response byte. It is distinct from `latency_ms` (full round-trip). `ttft_ms` is `NULL` for the in-process Candle backend (no network path). It is also `NULL` for calls routed through `RouterProvider` (the ensemble/fallback router, `AnyProvider::Router`) — `RouterProvider` has a separate, pre-existing gap where it never propagates `last_usage`/`last_cache_usage`/`last_ttft_ms` from its active member provider at all (verified: it hardcodes `last_cache_usage` to `None` and has no `last_usage` override either); this is unrelated to this feature and not fixed here — tracked as a follow-up.

## 3. Key Invariants

- Per-message usage recording MUST NOT block the agent turn loop or hot path — write asynchronously via the existing persistence pipeline (`zeph-agent-persistence`), consistent with the project's non-blocking contract (CLAUDE.md "Async & Background Tasks").
- MUST NOT duplicate `CostTracker`'s existing daily-budget enforcement logic — per-message tracking is additive telemetry, not a second budget-enforcement path.
- MUST NOT introduce a new `tokio::spawn()` call site — route any async persistence through the existing awaited persistence path or a `TaskSupervisor`-named service per the project's supervisor mandate.
- Auxiliary usage (`LlmProvider::last_auxiliary_usage()`, e.g. Claude server-side compaction iterations) is billed at the same call site: `CostTracker::record_auxiliary_usage` adds its tokens and cost to the daily aggregate without counting another request, the metrics totals include it, and the paired `usage_records` row folds its tokens and cost in. It never enters `context_tokens`, which stays the top-level request size.
- Every production call site that feeds `CostTracker::record_usage` MUST also emit exactly one `usage_records` row computed from the same token/cost values (single pricing source of truth via `CostTracker::price_of`). Adding a new `record_usage` site without a paired ledger row is a reconciliation regression.
- Streamed usage (#6847): `StreamUsage` merges `message_start` (input and cache tokens) with `message_delta` (output tokens) into one `ApiUsage`, recorded through the shared `record_api_usage`, so a streamed text or tool response leaves `last_usage`, `last_cache_usage` and `last_auxiliary_usage` equal to the merged values (compaction iterations count as auxiliary). The per-provider `UsageTracker` is shared by `Arc` between the response and stream paths (a manual `Clone` creates a fresh tracker). `clear_response()` clears everything except `last_ttft`, so a stream failing before `message_start` leaves no stale usage while the TTFT stays attributable.

## 4. Evidence

- `crates/zeph-core/src/cost.rs:44-51,160,198-209,273` — `CostTracker`/`CostState`/`ProviderUsage`, provider-keyed daily aggregate only.
- `crates/zeph-db/migrations/sqlite/001_init.sql:6-12` — `messages` table schema, no usage columns.
- `crates/zeph-llm/src/usage.rs:14`, `crates/zeph-llm/src/provider.rs:919-927` — `UsageTracker`/`last_usage()`, transient last-call-only state.
- `crates/zeph-tui/src/delights.rs:29-90`, `crates/zeph-tui/src/widgets/status.rs:490-509` — `StreamRate`, ephemeral last-turn TTFT/throughput, TUI-only, not persisted.
- Reference: Goose `aaif-goose/goose` v1.42.0/v1.43.0 changelog (July 2026), "per-message usage stats UI (tokens, cost, TTFT, tok/s)" + "per-message usage/cost tracking with derived session totals".

## 5. Resolved Decisions

- **RESOLVED (was: new table vs. columns)**: A dedicated `usage_records` table (own autoincrement PK; nullable `message_id` FK → `messages.id ON DELETE CASCADE`; nullable `conversation_id`; `source` discriminator). A new table avoids widening the hot `messages` row, and the nullable `message_id` accommodates background/orchestration rows that have no conversational message. A partial-unique index on `message_id` (WHERE NOT NULL) keeps conversational rows 1:1.
- **RESOLVED (was: TTFT capture point)**: Non-streaming path records a TTFB proxy in `zeph-llm`'s per-provider `UsageTracker`, measured per-attempt inside `retry::send_with_retry` (or the equivalent per-attempt retry loop for gonka) so a retried call's value is never inflated by the backoff sleep between attempts, and exposed via `LlmProvider::last_ttft_ms()` (delegated through `AnyProvider`/`MaskedProvider`/`TriageRouter` to whichever concrete provider handled the call). The one production streaming path (speculative decoding) records true TTFT separately, at its own stream-consumption point in `zeph-core` (`agent::speculative::stream_drainer::SpeculativeStreamDrainer::drive`, elapsed time from just before the stream request is sent to the first SSE event, opening the stream included), which `Agent::build_usage_record` prefers over the provider-level TTFB proxy when present. Candle (in-process) leaves it `NULL`.
- **RESOLVED (was: reconciliation scope)**: Every `CostTracker`-feeding site (turn loop, `plan.rs` planner + aggregator, `scheduler_loop.rs` ensemble members) emits a `usage_records` row using the same computed cost, so current-day `SUM` reconciles with the aggregate. See §3 invariants.

## Typed Usage (PR #7140, #7148)

- Token counters travel as one `zeph_llm::TokenUsage { input, output, cache_write, cache_read }`: `CostTracker::price_of` and `record_usage`, `Channel::send_usage`, `LoopbackEvent::Usage` and `zeph_memory::UsageRecord` take it, so a call site can no longer swap two positional counters. The single-pricing-source rule above is unchanged.

- ACP (#7189): a session with `[cost] enabled` writes `usage_records` rows like other channels; its `usage_update` cost is display-only (see [[013-acp/spec]]).

## One Recording Path, Compaction and Error-Path Billing (#7288, #7283)

- One path, `Agent::record_call(&CallUsage, UsageSource)`, charges `CostTracker` and builds the ledger row from the same `CallUsage`, `auxiliary` included, so charge and row cost are equal. It is a no-op when cost tracking is off
- `EnsembleMember` calls are metered under the member's configured name and drained after verification, on the success and failure arms (quorum miss and timeout included), so every member request is charged from real provider usage (#7297). `MemberUsage` and `EnsembleVerifier::last_usage` (chars/4 estimates) are removed
- `CallUsage` is snapshotted from the provider instance that served the call, before its next request (`CallUsage::from_provider`, `None` when no usage was reported). Crates without a `CostTracker` report it through `UsageSink`; the agent buffers it and drains after compaction, at turn end, and at shutdown before metrics are finalized
- Covered: calls through `SummarizationDeps`, deferred tool-pair summaries, task-goal and subgoal extraction, the compaction probe, the shutdown summary (each attempt billed) and the session digest stored at shutdown. New `UsageSource::{Compaction, ShutdownSummary}`, no DB migration
- A background or chunk call on a cloned provider uses `AnyProvider::with_own_usage_slot()`, so concurrent calls never read each other's usage
- Error paths bill the last usage before a fallback call can overwrite it (refusal, fallback and drain-timeout stream arms, non-streaming refusal and error arms, planner and aggregator failures). A failed structured resend keeps the earlier attempt's usage. Cancel arms bill nothing
- A router call forgets the last served provider when `chat`, `chat_stream` or `chat_with_tools` starts, so a failed or cancelled (timed out) call reports the last failing provider's usage or `None`, never a previous success
- A billed plan-cache adaptation that falls back to the planner is recorded too, also when planning then fails; both rows carry the whole planning latency
- Cocoon and Gonka copy usage before returning a response decode error
- The shutdown session digest is recorded as `shutdown_summary`
- Known limits (unbilled): standalone CLI commands without an agent (`knowledge`, `bench`, `--experiment-run`, #7335); Gonka and Cocoon streamed replies, which do not ask for usage and are recorded only when the server sends a usage chunk unasked; a session title call that finishes after the 5 s join at ACP `session/close`; a drain of an evicted or deleted ACP session that is still running when the process stops

## Metering Boundary and Usage Queue (#7292-#7297)

- `AnyProvider::metered(sink)` wraps a provider in `MeteredProvider`, the accounting point for calls of subsystems that keep no books (memory, skills, learning, quality, security checks, session resume, shadow probes, scheduled experiments, ACP session titles). Every `chat*` call, streams included, reports the usage of its own request; a cancelled call is reported too, because it may already be billed. Embedding calls pass through: the backend reports them to the sink set with `AnyProvider::with_embed_usage_sink`
- A metered provider accounts for itself: `CallUsage::from_provider` returns `None` for it, so an explicit billing site never charges the same call twice
- `UsageQueue` (bounded at 4096 calls; on overflow an embedding call is merged into a queued entry of the same source, provider and model, cost-exact but counted as one request, and any other call is dropped with a WARN) holds reported calls until an agent drains them through `record_call` at turn end and at shutdown
- New sources: `UsageSource::{Orchestration, Background}`. The inline sub-task tool loop records each request; the per-task and whole-plan verifier, predicate evaluation and goal supervisor are `Orchestration`; resume condensation is `Compaction`
- Attribution rule: a per-session queue (`Agent::with_session_usage_queue`; resume condenser, ACP title, shadow probe) writes rows with that session's conversation id. A process-shared queue (`Agent::with_usage_queue`; providers built once per process) charges each call once, to whichever attached agent drains it first, and the row carries no conversation id. A process that runs one agent (CLI, daemon) attaches the application queue as its session queue
- A provider with no queue attached is not billed: every agent construction site MUST attach the shared queue

## Router, Resend and Served-Model Billing (#7294-#7297, #7307)

- The router bills every attempt that returned usage, discarded ones (failed, rejected, fallback, triage classification) included, and names and prices each call by the provider and model that answered, falling back to the configured values. Triage routing reads usage from the tier instance that made the call, and routed Claude streams report usage
- A call that resends (structured retry, Claude typed-tool nudge, Claude `schema_enforcement_failed`) is billed once per request: `LlmProvider::supersede_response_usage` keeps the earlier attempt's usage before the resend
- Known limit (`cascade` strategy only, #7343): a Claude router candidate is borrowed, so concurrent calls on one router share its usage tracker and a failed or late call can read another call's usage; `ema`, `thompson` and `bandit` clone their candidates
- The ledger and model label follow the `default = true` provider (else the first non-embedding entry), and the CLI row names the entry actually built

## Embedding and Streamed Usage, Close Drain (#7327, #7333, #7336, #7367)

- OpenAI, Compatible, Gemini, Gonka and Cocoon embedding calls report usage, also through router, triage, masked and metered wrappers (Gemini: `usageMetadata.promptTokenCount`, #7409); `text-embedding-3-small`, `-3-large` and `-ada-002` are priced by input tokens
- Streamed OpenAI, Compatible, Gonka and Cocoon requests send `stream_options.include_usage` and record the trailing usage chunk (Gonka and Cocoon: #7436, not verified against a live backend)
- Streamed Gemini replies record the last `usageMetadata` of the stream (#7409)
- Gemini output tokens are `candidatesTokenCount` plus `thoughtsTokenCount`, with the thinking tokens also reported as the `reasoning` subset (#7437)
- Only a chat request touches the chat usage slot: embedding and model-listing requests pass no tracker to the retry helper, so they neither clear the usage nor replace the time-to-first-byte (Gemini, Cocoon; #7439)
- `tokens_per_sec` needs a measured first token from a streamed call. The first-byte proxy still fills `ttft_ms` but never yields `tokens_per_sec`
- ACP `session/close` waits up to 5 s for the title call, then ends the agent's input so it drains and bills its usage (`Agent::shutdown_session`, which leaves the MCP manager and graph extraction shared by other sessions running)

## Keepalive Ping Usage (#6911, spec 091)

- A keepalive ping is not a provider request and writes no per-message `usage_records` row. `CostTracker::record_keepalive_usage` adds its cost to the daily spend, and the service keeps `cache_keepalive_pings` and `cache_keepalive_cost_cents` in `MetricsSnapshot` (shown in `/keepalive status`, TUI `/cost` and the status bar).
