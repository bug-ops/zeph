---
aliases:
  - Agent Loop
  - Turn Lifecycle
  - Context Pressure
tags:
  - sdd
  - spec
  - core
  - agent
  - contract
created: 2026-04-08
status: approved
related:
  - "[[MOC-specs]]"
  - "[[001-system-invariants/spec]]"
  - "[[003-llm-providers/spec]]"
  - "[[004-memory/spec]]"
---

# Spec: Agent Loop

> [!info]
> Agent main loop, turn lifecycle, context pressure management, and HiAgent subgoal-aware compaction.
> See [[001-system-invariants/spec#2. Agent Loop Contract]] for invariants.

## Sources

### External
- **Context Engineering in Manus** (Oct 2025) — soft/hard compaction stages, schema-based summarization: https://rlancemartin.github.io/2025/10/15/manus/
- **ACON** (ICLR 2026) — failure-driven compression guidelines, 26–54% token reduction: https://arxiv.org/abs/2510.00615
- **Effective Context Engineering** (Anthropic, 2025) — just-in-time retrieval, tool output overflow: https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents
- **Efficient Context Management** (JetBrains Research, Dec 2025) — observation masking vs. summarization: https://blog.jetbrains.com/research/2025/12/efficient-context-management/
- **Claude Context Management & Compaction API** (Anthropic, 2026): https://platform.claude.com/docs/en/build-with-claude/context-management

### Internal
| File | Contents |
|---|---|
| `crates/zeph-core/src/agent/mod.rs` | `Agent<C>`, `run()`, `process_user_message()`, sub-state structs |
| `crates/zeph-agent-feedback/src/lib.rs` | `FeedbackDetector`, `CorrectionSignal` (re-exported into `zeph-core` via `crates/zeph-core/src/agent/corrections.rs` as `feedback_detector`) |
| `crates/zeph-core/src/agent/error.rs` | `AgentError` typed hierarchy |
| `crates/zeph-core/src/channel.rs` | `Channel` trait, `ChannelError` |

---

`crates/zeph-core/src/agent/mod.rs` — the single execution context per session.

## Core Structure

```
Agent<C: Channel> {
    provider: AnyProvider,           // LLM backend, swappable at runtime
    channel: C,                      // I/O boundary, owned
    tool_executor: Arc<dyn ErasedToolExecutor>,
    // All sub-state in dedicated structs — no loose fields:
    msg: MessageState,               // messages vec, message_queue, system prompt
    memory_state: MemoryState,
    skill_state: SkillState,
    tool_state: ToolState,
    security: SecurityState,
    mcp: McpState,
    index: IndexState,
    debug_state: DebugState,
    runtime: RuntimeConfig,
    // + ExperimentState, FeedbackState, InstructionState, LifecycleState,
    //   MetricsState, OrchestrationState, ProviderState, SessionState, ...
}
```

## Turn Lifecycle (invariant order)

1. **Drain message queue** — process any `QueuedMessage` before reading channel
2. **`tokio::select!`** — race between:
   - `channel.recv()` — user message
   - skill reload event
   - instruction reload event
   - config reload event
   - scheduled task fire
3. **Builtin command check** — `/exit`, `/clear`, `/compact`, `/plan`, etc. short-circuit; return `Some(bool)` to continue/exit
4. **`process_user_message()`** — main LLM round-trip:
   a. Inject active skills into system prompt
   b. Recall from memory (semantic + code context + graph)
   c. Build context, apply deferred tool pair summaries
   d. Send to LLM provider
   e. Parse response: text / tool calls / thinking blocks
   f. Execute tool calls (confirmation gate if required)
   g. Store turn in memory
   h. Emit response to channel

## Key Invariants

- **System message is always `messages[0]`** — rebuilt each turn from config + skills + instructions
- **Thinking blocks are forwarded verbatim, in response order,** within the current turn; they are only removed as a whole leading or trailing run when the prefix they were signed over changes (see 001)
- **Provider can be swapped at runtime** via `provider_override` without restarting the agent
- **Hot-reload events** (skills, instructions, config) are processed between turns, never mid-turn
- **Message queue takes priority** over channel recv — injected messages run before user input
- **Context prep timeout** (`[timeouts] context_prep_timeout_secs`, default 30 s): `advance_context_lifecycle` wrapped with wall-clock timeout; turn proceeds with degraded cached context on expiry instead of stalling (#3357, #3373)
- **NoProviders backoff** (`[timeouts] no_providers_backoff_secs`, default 2 s): after `NoProviders` error the agent records failure timestamp and sleeps; context preparation is skipped on the next turn if still within the backoff window, preventing busy-wait (#3357, #3373)

## Context Pressure Management

- Token counting via `tiktoken-rs` against provider's `context_window()`
- **Soft threshold (~60%)**: apply deferred tool pair summaries
- **Mid-iteration edits are pressure-gated**: inside a tool loop history is only rewritten under token pressure (`DeferredApplyTrigger::TokenPressure` for deferred summaries, soft compaction). The pending-count trigger (`DeferredApplyTrigger::TokenOrCount`) runs at the turn boundary only. `prune_stale_tool_outputs` runs once per turn, first thing at the turn boundary, outside both the no-providers backoff skip and the `context_prep_timeout_secs` budget, so it always runs
- Every in-turn rewrite calls `zeph_llm::provider::strip_thinking_from` with the lowest touched index (see `[[001-system-invariants/spec]]`); the stale thinking is removed once instead of being dropped by the provider on every request
- **Hard threshold (~90%)**: run full compaction (summarize old turns, evict by Ebbinghaus policy)
- Compaction result stored as `MessagePart::Compaction` — never removed from history
- **Server-compaction mirror** (`metrics_compact.rs::mirror_server_compaction`): when the provider returns a compaction block, history becomes every `Role::System` message in order (system prompt, focus Knowledge block, recall, client summary), one `Assistant{Compaction}` message, and only the latest `MessageOrigin::TurnInput` message. The mid-loop tool pair is dropped with the rest (the summary covers it); the cut no longer keys on the last `User` message, which mid-loop is a `ToolResult` carrier. The compaction message is tagged `ExternalUntrusted` so `context_max_trust_level` keeps the `memory_save` confirmation gate closed (#6558). The subgoal registry is pruned (`SubgoalRegistry::prune`, not reset) and prompt-token/non-system counters are recomputed (#6815). A blank summary is refused and history is kept; the response that carried the compaction block has its thinking stripped before its assistant message is pushed, because that thinking was signed over the replaced prefix
- **Runtime-note seam** (`runtime_note.rs`, `Agent::attach_runtime_note`, run once per dispatch in `process_single_native_turn` before `call_llm_durable`): replaces the per-iteration `remove_lsp_messages` + `Role::System` push in `llm_dispatch.rs`. On iteration 1 or later it appends one note to the tail tool-result message (last non-`System` message, agent-visible, `ToolResult` parts, no note yet) so the request prefix stays byte-identical. Sections: `ToolBudget(BudgetHint)` (from a turn-scoped `ToolLoopBudget { used }`, counted per dispatch at any depth, reset once at the real turn entry in `process_user_message_inner` via `begin_runtime_note_turn`, never in the re-entrant `process_response`, so a nested self-reflection pass shares the outer turn's budget and keeps queued hints; emitted only when remaining first crosses `ceil(max/2)`, `ceil(max/4)`, 3, 2, 1 — a deduplicated set below `max`), `Lsp(String)` (drained only when a target exists, deduplicated per turn by content hash), `UtilityHint(String)` (utility-gate hints queue here instead of being pushed as `System` messages). No note at iteration 0, on a reflection tail, or on a non-visible tail; pending sections wait for the next eligible tail, and a loop that stops without another dispatch (utility-window hard break, context nearly full) flushes hints and LSP notes onto the still-unsent tail tool-result message (`flush_runtime_note`); LSP notes no tail ever consumed are dropped at the next turn start. The budget is advisory and conservative: nested reflection loops enforce their own `max_iterations`. The system-prompt `BudgetHint` remains the turn-start snapshot via the shared `budget_hint_snapshot(used)`. Token accounting is incremental (the note's token delta is added to `cached_prompt_tokens`)
- **Head injections**: `insert_at_context_floor` stamps `MessageOrigin::HeadInjection` on recall, summaries, cross-session and digest messages; together with `TurnInput` they are never subgoal-tagged, fidelity-scored, or selected for compression. A turn input that is superseded by the next turn becomes ordinary history and is tagged like any other message by the next subgoal extraction
- **Subgoal transitions**: on a transition every message since the last extraction that is still untagged is tagged with the new subgoal (previously left untagged)
- **Durable replay**: the `llm_call` fingerprint uses `cached_prompt_tokens` minus the tokens of every runtime note in history (notes are not persisted)
- **Turn query**: classifiers that need the user's request read `zeph_llm::provider::turn_query_message` (the `TurnInput` message, else the last non-tool-result `User` message), never the last `User` message by position
- **Context floor**: `zeph_llm::provider::context_floor` is the head boundary for every head insert (`insert_at_context_floor`), drain, and selection — `ContextService` recall/summaries/cross-session/digest inserts, `compact_context`, `trim_messages_to_budget`, `memory_first` drain, focus truncate (`truncate(max(checkpoint_pos, floor))`, re-pushing a TurnInput that would be erased), `rebuild_knowledge_block`, `select_messages_for_compression`, and every `zeph-context` fidelity pass (scoring, embedding prepass, placeholder merge). Messages below the floor, and any message carrying an `origin`, are never scored, tagged, merged, or compressed

## Error Handling

- `AgentError` typed error hierarchy (thiserror)
- LLM errors: transient (retry with backoff) vs permanent (surface to user)
- Tool errors: `ToolError::kind()` → `Transient` / `Permanent`
- Channel errors abort the current turn but do not exit the loop (unless `ChannelError::Fatal`)

---

## HiAgent Subgoal-Aware Compaction

`crates/zeph-agent-context/src/compaction.rs` (`SubgoalRegistry`), `crates/zeph-core/src/agent/context/summarization/{mod.rs,pruning.rs,compaction.rs}`. Issue #2022.

### Overview

HiAgent-inspired pruning strategies (`subgoal` and `subgoal_mig`) track the agent's current subgoal via fire-and-forget LLM extraction and partition tool outputs into three eviction tiers. This preserves active working context across hard compaction events while aggressively evicting stale outputs from completed or abandoned subgoals.

### Eviction Tiers

| Tier | Relevance Score | Description |
|---|---|---|
| Active | 1.0 | Currently-being-worked subgoal — never evicted by scoring |
| Completed | 0.3 | Finished subgoal — candidate for summarization |
| Outdated | 0.1 | Before any subgoal or between completed subgoals — highest priority for eviction |

### `SubgoalRegistry`

In-memory data structure holding `{id, description, state}` per subgoal (`SubgoalState (Active|Completed)`). **Membership lives on the message**: `MessageMetadata::subgoal_id: Option<SubgoalId>` (`SubgoalId` is in `zeph-common`; never serialized). The registry keeps no message indices, so drains, reinserts, and deferred-summary insertions cannot desynchronize it (#6816).
- `push_active(desc)` / `complete_active()`: lifecycle; a new subgoal auto-completes the active one
- `SubgoalRegistry::tag_untagged(&mut [Message], range, id)` / `extend_active(&mut [Message], range)`: tag messages that carry no `subgoal_id` yet. They skip `System` messages, any message with `origin.is_some()`, and indices below `context_floor`, so injected memory and the compaction head never join a span. On first subgoal creation all earlier untagged messages are tagged retroactively (S4 fix)
- `subgoal_state(&Message)`: returns the tier for scoring
- `prune(&[Message])`: drops Completed subgoals with no live tagged message; called after soft compaction, hard compaction, and the server-compaction mirror (replaces `rebuild_after_compaction`)
- `span_of(&[Message], id)`: derives a subgoal's `first..last` span for the debug dump
- `active_subgoal()`: returns the current active subgoal for `/status` display

### Subgoal Lifecycle

`maybe_refresh_subgoal()` two-phase fire-and-forget:
1. Uses last 6 agent-visible messages as context (M2 fix)
2. LLM extracts current subgoal description
3. If LLM returns `COMPLETED:` signal → current Active subgoal transitions to Completed (S3 fix)
4. New subgoal auto-completes any existing Active subgoal as defense-in-depth (M3 fix)

### Compaction Integration

`compact_context()` with `subgoal`/`subgoal_mig` strategies:
1. Extracts active-subgoal messages before drain
2. Runs standard compaction (drain + summarize)
3. Re-inserts active-subgoal messages after pinned messages (S2 fix)
4. `apply_deferred_summaries` copies the response message's `subgoal_id` onto the inserted summary; `prune` runs after the drain

### `subgoal_mig` Variant

Combines subgoal tier relevance with MIG (Marginal Information Gain) pairwise redundancy scoring:
`score = subgoal_relevance − max_redundancy_with_any_higher_scored_block`

Active subgoal messages (tier 1.0) have their MIG reduction capped so they are never evicted.

### Constraints

- `subgoal` and `SideQuest` eviction strategies are **mutually exclusive** — hard startup error if both enabled
- Config: `pruning_strategy = "subgoal"` or `"subgoal_mig"` in `[memory.compression]`

### Debug Output

`{N}-subgoal-registry.txt` written at pruning time when `--debug-dump` is active. `/status` shows active subgoal description when strategy is `subgoal` or `subgoal_mig`.

### Key Invariants

- Subgoal extraction is always fire-and-forget — never block the agent turn on subgoal LLM call
- Active subgoal messages are extracted before compaction drain and re-inserted after — never lost in compaction
- NEVER store message indices in the registry — membership is `MessageMetadata::subgoal_id`
- A message inserted by `apply_deferred_summaries` MUST copy the subgoal of the response it summarizes; messages injected at the head (recall, summaries) MUST stay untagged
- `subgoal` and `SideQuest` strategies must never be active simultaneously — hard error at startup
- NEVER evict Active-tier messages by scoring — their relevance is 1.0 (protected)
- NEVER run subgoal extraction synchronously in the tool loop — only between turns

## Focus Strategy Auto-Consolidation

`run_focus_auto_consolidation` (#3313, #3388): when the Focus compression strategy is active,
a periodic auto-consolidation pass merges similar focus segments to reduce fragmentation.

- Controlled by `[memory.focus] auto_consolidate_min_window` (default 4 turns); `0` is rejected at
  startup validation — `Config::validate()` rejects zero with a clear error (#3387, #3392)
- `FocusState::should_auto_consolidate()` returns `false` until the configured number of turns has elapsed
- The O(K²) pairwise MIG scoring loop is offloaded to `tokio::task::spawn_blocking` to prevent
  stalling the async executor on long sessions (#3386, #3398)

### Key Invariants

- `auto_consolidate_min_window = 0` MUST be rejected at config validation — it would trigger LLM on every compress call
- Auto-consolidation runs on `spawn_blocking` — never on the async executor thread pool
- Consolidation is guarded by turn count; no-op until the window has elapsed

## Provider Preference Persistence

Provider preference per channel is persisted to SQLite (#3308, #3385):

- Last-used provider (set via `/provider <name>`) saved after each successful switch
- Restored automatically on next session start
- Identity keyed by `(channel_type, channel_id)`; CLI/TUI use `channel_id = ""`
- ACP sessions get no channel identity, so nothing is stored or restored for them: a preference has no owner and would move other clients' sessions ([[013-acp/spec]])
- Controlled by `[session] provider_persistence = true` (default enabled)
- Migrations: SQLite `080_channel_preferences.sql`, Postgres `075_channel_preferences.sql`

### Key Invariants

- Provider preference restore is best-effort — if the stored provider name no longer exists, fall back silently to the default
- NEVER block session startup on preference load failure

## Compaction Progress UX

`MetricsSnapshot` gains four fields for compaction observability (#3314, #3385):

| Field | Type | Meaning |
|---|---|---|
| `context_max_tokens` | `u64` | Effective context window for the active provider |
| `compaction_last_before` | `u64` | Token count before the last hard compaction |
| `compaction_last_after` | `u64` | Token count after the last hard compaction |
| `compaction_last_at_ms` | `u64` | Wall-clock timestamp of the last compaction (0 = never) |

- `Agent::publish_context_budget()` resolves effective context window from `context_manager.budget.max_tokens()` and publishes to `MetricsSnapshot` after provider pool construction and on every `/provider` switch
- `INFO` log (`tokens_before`, `tokens_after`, `saved`) and transient `send_status("Compacting: {b}→{a} tokens")` emitted after each successful hard compaction
- TUI: `context_gauge` widget (color-coded: green < 70%, yellow 70–90%, red > 90%); hidden when `context_max_tokens == 0`
- TUI: `compaction_badge` widget shows `"{before}k→{after}k (-{saved}k) {elapsed}"`; hidden until first compaction this session

## Hard Compaction Boundary: Tool-Pair Prevention, Not Post-Hoc Strip (#6771 amendment)

A `tool_result` message references a prior `tool_use` by id. If hard compaction's drain
boundary landed inside a `ToolUse`/`ToolResult` pair, the surviving half becomes **orphaned** —
its reference id points to a message no longer in the list. Sending an orphaned `tool_result` to
any provider causes a request validation error (Claude: 400, OpenAI: 422).

The originally specified fix (#3256), `strip_orphaned_tool_results(messages)` with a
**global** tool_use-id-set match, does not exist in the codebase under that name and its
algorithm is exactly the adjacency-vs-global-set defect fixed by issue #6770 (a global set
wrongly cross-pairs an orphan against an unrelated call sharing its id under provider-side id
reuse, e.g. Ollama's `format!("call_{i}")`). The mechanism actually implemented is
**prevention, not repair**: every history-removal cut is placed by
`zeph_llm::tool_pairing::pair_safe_cut`, which walks the cut backward off any assistant message
carrying a `ToolUse` part (looking past interleaved `System` messages), so the drain never
splits a pair in the first place. The cut sites are:

- the hard compaction drain (`crates/zeph-agent-context/src/summarization/compaction.rs`,
  `compact_context`), placed after `apply_deferred_summaries` so the cut sees the final message
  list including any messages deferred summaries just inserted;
- the budget trim (`ContextService::trim_messages_to_budget`), which runs every turn;
- the `MemoryFirst` drain (`zeph_context::assembler::memory_first_keep_tail`).

Subgoal reinsertion (`partition_messages_for_compaction`, subgoal pruning only) preserves the
`Active`-span messages across the drain. That preserved set is closed over `ToolUse`/`ToolResult`
partners, so a span starting on a `ToolResult` (or ending on a `ToolUse`) never re-inserts half
a pair.

Defense-in-depth: deferred-summary **hiding** (`metadata.deferred_summary`/`MessageVisibility`)
is pair-atomic (both halves of a pair are hidden together), so it does not by itself create
orphans. Residual orphans (cancelled turns, restore boundaries) are caught by request-build-time
Layer-A downgrade (`zeph_llm::tool_pairing::unmatched_tool_use_ids`/`unmatched_tool_result_ids`)
in the Claude (`claude/request.rs`) and OpenAI/OpenAI-compatible (`openai/mod.rs`) request
builders (#6781, see `specs/003-llm-providers/spec.md`'s Tool-Pair Repair section). Native
Ollama is not applicable (no tool-call ids on the wire); Gemini applies the same Layer A downgrade (#6814).

### Key Invariants

- The three prevention cuts (compaction drain, `trim_messages_to_budget`, `memory_first_keep_tail`)
  MUST be placed by `zeph_llm::tool_pairing::pair_safe_cut` before the drain executes — no
  exceptions. Explicit exceptions, which are not prevention cuts: repair-based sites that call
  `repair_window`/`repair_tool_pairs` (subagent history trim, `zeph-agent-persistence`
  `sanitize_tool_pairs`); the server-side-compaction mirror is no longer an exception — it
  rebuilds history from System messages, the compaction block, and the last `TurnInput` (no
  tool pair can be split)
- Subgoal reinsertion MUST close its preserved set over `ToolUse`/`ToolResult` partners
- The compaction cut is placed AFTER `apply_deferred_summaries` (deferred insertions can shift
  indices and add new `tool_use`-bearing messages, so placement must see the final message list,
  not the pre-insertion one)
- This is a correctness invariant, not a heuristic — a single orphaned `tool_result` causes a
  provider 400/422 error
- NEVER send a `tool_result` whose `tool_use_id` is absent from the message list — enforced at
  the compaction boundary by prevention here, and at request-build time by
  `zeph_llm::tool_pairing` in every provider's request builder (see
  `specs/003-llm-providers/spec.md`) as defense-in-depth for the deferred-summary-hiding case

---

## Focus/Compaction Summary Sanitization (SEC-CC-03)

LLM-generated compaction summaries (`complete_focus_tool`, `handle_compress_context` backing
the `compress_context`/`request_compaction` tools) are appended to the pinned Knowledge block,
which is re-inserted immediately after the system prompt on every subsequent turn. Because the
summary can transitively carry content from compressed tool/web output, it must be sanitized
(`WebScrape`/`ExternalUntrusted` trust level) before the append — otherwise an injection
surviving compaction reaches the model unfiltered on every turn thereafter. `handle_compress_context`
lacked this sanitizer call until #6585; both sinks now share the same sanitize-before-append
step and have regression coverage (#6562, #6572).

Separately, `build_compression_prompt` truncates each message to 500 chars before handing it to
the compression LLM. Untrusted tool-result content is already spotlight-wrapped
(`<tool-output>`/`<external-data>`) at write time by `sanitize_tool_output`; blind truncation
could sever a trailing wrapper's closing tag, leaving an opened-but-never-closed spotlight block
in the compaction prompt. `repair_truncated_spotlight_wrapper` re-closes a severed wrapper by
open/close tag count, checked independently per wrapper kind since one message can bundle
multiple concatenated wrappers from a multi-tool-call turn (#6584, fixed in #6613).

### Key Invariants

- Every sink that appends an LLM-generated summary to the pinned Knowledge block MUST sanitize
  it first — `complete_focus_tool` and `handle_compress_context` both go through the same
  `WebScrape`/`ExternalUntrusted` sanitizer call
- The Knowledge block is always tagged `ExternalUntrusted` (see 083), so
  `context_max_trust_level` cannot return `Trusted` after untrusted content was summarised;
  its rebuild stays `Role::System` at the context floor, a deliberate prefix edit (#6823)
- The `start_focus` checkpoint is `MessageVisibility::Marker` (hidden from agent and user, never
  sent to a provider); `complete_focus` does not echo the summary in its tool result
- `inject_code_context` inserts via `insert_at_context_floor`, never at a fixed index, so it
  cannot land in front of a server compaction block
- NEVER let a truncated compaction-prompt message leave a spotlight wrapper
  (`<tool-output>`/`<external-data>`) open without its matching closing tag

---

## Goal Lifecycle (#3567)

The agent tracks a per-session *goal state* that reflects whether the current user
intent has been stated, is in progress, or has been completed. This is distinct from
the orchestration `TaskGraph` goal (which is a planned multi-step execution) — goal
lifecycle tracks the natural-language objective expressed by the user in conversation.

### GoalState Machine

```
Idle ──(user message with goal)──► Active(goal_text)
Active ──(agent signals completion)──► Completed(goal_text)
Completed ──(new user message)──► Active(new_goal_text)
Active ──(/clear or session reset)──► Idle
```

`GoalState` is stored on `LifecycleState`. The active goal text is made available
as a template variable in the system prompt (`{current_goal}`) when configured.

### Goal Completion Detection

The agent detects goal completion via a lightweight heuristic:

1. If the last assistant response contains a completion signal phrase (configurable
   pattern list, e.g., "task complete", "done", "finished") and no tool calls were
   emitted in that turn → transition `Active → Completed`
2. If the orchestration `TaskGraph` plan completes → `Active → Completed`
3. Explicit `/done` slash command → `Active → Completed`

Completion transitions emit a `GoalCompleted` event to the channel (displayed as a
status message, not a user-facing message).

### Config

```toml
[agent.goal]
enabled                  = true
track_in_system_prompt   = false      # inject {current_goal} into system prompt
completion_phrases       = ["task complete", "done", "finished", "completed"]
```

### Key Invariants

- Goal lifecycle is informational — it does NOT block tool execution or LLM calls
- NEVER surface `GoalState` to the LLM directly; it is agent-internal and operator-visible only
- The goal text is extracted from the first user message of the conversation; subsequent messages extend or replace the active goal heuristically

---

## TACO Output Compression (#3591)

TACO (self-evolving tool output compression, `crates/zeph-tools/src/compression/`)
compresses large tool outputs before they are injected into the context window.
This is a targeted pre-injection pass, distinct from the turn-level compaction that
runs at the 60/90% pressure gates. It is **rule-based**, not a per-call LLM
summarization pass — regex rules matched against the raw output, not a threshold-
triggered prompt.

### Architecture

- `OutputCompressor` — core async trait (`compress(tool_name, output) -> Result<Option<String>, CompressionError>`)
- `IdentityCompressor` — default no-op, wired in when `[tools.compression] enabled = false`
- `RuleBasedCompressor` — regex rules loaded from SQLite/Postgres, compiled into
  `parking_lot::RwLock<Vec<CompiledRule>>`; hit counts tracked in a
  `dashmap::DashMap<String, AtomicU64>` so a rules-vec swap on reload cannot lose
  unflushed counters
- `CompressedExecutor<E>` — decorator wrapping the root `ToolExecutor`; applies the
  compressor to successful `ToolOutput.summary` strings only, on error the raw
  result is returned unchanged
- `CompressionRuleStore` — SQLite/Postgres-backed rule persistence
- `safe_compile` — DoS-safe regex compilation with a configurable timeout

### When It Fires

`CompressedExecutor::maybe_compress` runs after the wrapped executor returns a
successful `ToolOutput`:

1. If `output.summary.lines().count() < min_lines_to_compress` → skip, output passed through
2. Otherwise, `RuleBasedCompressor::compress` applies rules in `id`-ascending order
   (deterministic); a rule is skipped when its `glob` is set and does not match
   `tool_name`; the first successful match wins
3. `Ok(None)` (no rule matched) or `Err(...)` → original `summary` is kept unchanged;
   compression errors are logged as warnings but never propagate to the caller

### Self-Evolution

New compression rules are periodically generated by an LLM call gated by
`evolution_provider` (empty string = evolution disabled) and rate-limited by
`evolution_min_interval_secs`. Rule count is capped at `max_rules`, pruning the
lowest-hit rules above the cap.

### Config

`[tools.compression]` TOML section (`ToolCompressionConfig`, `crates/zeph-config/src/tools.rs`):

```toml
[tools.compression]
enabled                     = false   # default off (opt-in)
min_lines_to_compress       = 10      # skip outputs with fewer lines
evolution_provider          = ""      # [[llm.providers]] name; empty = self-evolution disabled
evolution_min_interval_secs = 3600    # rate limit between self-evolution runs
max_rules                   = 200     # prune lowest-hit rules above this
regex_compile_timeout_ms    = 500     # DoS-safe compile timeout
```

### Key Invariants

- **T1**: `IdentityCompressor` is the only compressor when `[tools.compression] enabled = false`
- **T4**: audit logging happens inside individual tool implementations, not inside `CompressedExecutor` — because compression wraps *outside* the tool boundary, audit JSONL always records the raw pre-compression payload
- Rules are applied in `id`-ascending order (deterministic); the first successful match wins
- `regex::Regex::replace_all` guarantees linear time (no catastrophic backtracking); no `catch_unwind` needed around it
- On compression failure (bad pattern, DB error) the **raw output is used** — TACO is best-effort
- `evolution_provider` is resolved via the provider registry at runtime; empty = self-evolution disabled (not "primary provider")

---

## Per-Turn ExecutionContext (#3589)

`ShellExecutor` now receives a per-turn `ExecutionContext` that carries the resolved
working directory and environment overrides for that specific turn. This replaces the
previous model where the working directory was a global field on `ShellExecutor`.

### Contents

```rust
pub struct ExecutionContext {
    pub cwd:     PathBuf,             // resolved working directory for this turn
    pub env:     HashMap<String, String>,  // turn-scoped env overrides (e.g., from hooks)
    pub session: SessionId,           // for audit correlation
}
```

### Propagation

`ExecutionContext` is constructed at the start of `process_user_message()` from the
current `LifecycleState::cwd` and any active hook-injected env vars. It is passed to
`ShellExecutor::execute_with_context(&call, &ctx)` instead of reading from a shared
field.

### Key Invariants

- The `cwd` in `ExecutionContext` reflects the working directory **as of the start of the turn** — changes made by `set_working_directory` tool calls in the current turn take effect in the NEXT turn's context
- NEVER mutate the `ExecutionContext` during a turn — it is immutable after construction
- The `ExecutionContext` is not serialized or persisted — it is reconstructed each turn

---

## Autonomous Goal Execution (#4320)

`/goal create --auto [--turns N]` runs the agent autonomously for up to N turns without
user input until the goal condition is met or the turn limit is reached.

### Architecture: AutonomousDriver

`AutonomousDriver` is driven cooperatively from within the existing `Agent::run` `select!`
loop — no separate spawned task. The `--auto` flag is communicated via a
`pending_start_arc` side-channel from `handle_goal` back to the main loop, preserving
`&mut self` exclusivity.

```
Agent::run select! loop
    └── AutonomousDriver (cooperative select! branch)
            ├── turn_delay_ms sleep between turns
            ├── deferred supervisor retry on 429 (no blocking sleep)
            └── exit when: goal met | turn limit | stop signal
```

### GoalSupervisor

Performs an independent LLM call every `verify_interval` turns to confirm goal
achievement. Returns a JSON verdict `{ achieved: bool, reason: String }`.

- Isolated from the main LLM provider via `supervisor_provider` config field
- Deferred retry on 429 — never blocks the autonomous loop with a blocking sleep
- Pauses after `max_supervisor_fails` consecutive failures (supervisor circuit-breaker)

### AutonomousRegistry

`Arc<Mutex<HashMap<GoalId, AutonomousGoalState>>>` for fleet view and orphan detection.
Orphaned goals (from crashed sessions) are detected and marked on startup.

### Typed Goal Ids and Counters (#7042)

- `zeph_common::GoalId` (UUID v4 newtype) is the only goal identifier type across `GoalStore`, `Goal`/`GoalSnapshot`, `AutonomousSession`/`AutonomousRegistry`, the goal anchor, and `zeph-commands` (`GoalSnapshot`, `FleetEntry`). Built only by `GoalStore::create` (`GoalId::new_v4`) or by parsing a DB row; `short()` is the 8-hex display form.
- The `zeph_goals.id` column stays `TEXT`; `GoalRow::into_goal` parses it (`GoalError::InvalidId` on failure). `GoalId` implements no sqlx traits.
- Goal counters (`token_budget`, `turns_used`, `tokens_used`) are `u64`; decoding negative values or binding values above `i64::MAX` returns `GoalError::CounterOutOfRange`, never a silent clamp or wrap.
- NEVER pass a goal id as `String`/`&str` across module boundaries.

### GoalConfig Extensions

Seven new fields added to `GoalConfig` (#4320, #4355):

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `autonomous_enabled` | bool | false | Enable `--auto` flag on `/goal create` |
| `autonomous_max_turns` | u64 | 50 | Turn limit for autonomous runs |
| `supervisor_provider` | Option<ProviderName> | None | LLM provider for supervisor verification calls |
| `verify_interval` | u64 | 5 | Turns between supervisor verification calls |
| `supervisor_timeout_secs` | u64 | 30 | Per-call timeout for supervisor LLM calls |
| `max_stuck_count` | u64 | 3 | Consecutive identical-output turns before abort |
| `autonomous_turn_delay_ms` | u64 | 500 | Delay between autonomous turns |

### `/agents` Command Extension

`/agents` shows an **Autonomous Goals** fleet section listing active, completed, and
orphaned goals with their turn counts and supervisor verification status.

### Key Invariants

- `AutonomousDriver` MUST NOT be spawned as a separate task — must run inside `Agent::run`
  to preserve `&mut self` exclusivity
- Supervisor verification is fire-and-forget between turns — NEVER blocks a turn on supervisor LLM call
- `autonomous_enabled = false` (default) means `--auto` is rejected at parse time; no behavior change
- Orphan detection runs once at startup via `AutonomousRegistry::reconcile_orphans()`
- Turn delay between autonomous turns uses `tokio::time::sleep` — NEVER `std::thread::sleep`

---

## Memory Retrieval Failure Logging (#3597)

OmniMem self-improvement loop requires a dataset of memory retrieval failures.
Starting from PR #3597, `OmniMem::recall()` logs retrieval failures into the
`skill_outcomes` table (existing SQLite table used by self-learning) with
`outcome_type = "memory_miss"`.

### Logged Fields

| Field | Value |
|-------|-------|
| `outcome_type` | `"memory_miss"` |
| `query` | The original recall query string (truncated to 512 chars) |
| `strategy` | Recall strategy that was attempted (e.g., `"semantic"`, `"graph"`, `"hybrid"`) |
| `error` | Error message or "no_results" |
| `session_id` | Current session UUID |
| `ts` | Unix timestamp |

### What Counts as a Failure

- Qdrant query returns 0 results above the similarity threshold
- Qdrant query returns an error (network, timeout)
- Graph BFS returns 0 edges above the confidence threshold
- Hybrid recall produces 0 non-empty results after merging

### Key Invariants

- Failure logging is fire-and-forget — it MUST NOT block the recall return path
- Logged queries are truncated to 512 characters before storage — no unbounded writes
- Failure logs are NOT surfaced to the LLM or the user; they are operator/self-improvement data only
- `outcome_type = "memory_miss"` is a stable string — consumers (scheduler micro-benchmark) depend on it

---

## Unknown `ChatResponse` Variant Handling (#4786)

`tier_loop` previously panicked (via `unreachable!`) on a `ChatResponse` variant it did not
recognize. This was hit in practice when a new provider-specific variant was added without
updating all match arms.

Fix: unknown `ChatResponse` variants are now handled gracefully:
- The unknown variant is logged at `WARN` with the variant name (using `{:?}`)
- The turn continues with an empty content response rather than panicking

### Key Invariant

- NEVER use `unreachable!` in `tier_loop`'s `ChatResponse` match — use a wildcard arm that
  logs and recovers. New variants must be added to the match before shipping, but an unknown
  variant at runtime must not crash the agent.
