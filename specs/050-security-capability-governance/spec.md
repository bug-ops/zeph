---
aliases:
  - Security Capability Governance
  - Capability Scoping
  - Trajectory Sentinel
  - CapSeal Vault Broker
tags:
  - sdd
  - spec
  - security
  - capability
  - governance
  - contract
created: 2026-05-04
revised: 2026-12-22
status: draft
related:
  - "[[001-system-invariants/spec]]"
  - "[[006-tools/spec]]"
  - "[[010-security/spec]]"
  - "[[010-1-vault]]"
  - "[[010-3-authorization]]"
  - "[[010-6-vigil-intent-anchoring]]"
---

# Spec 050: Security Capability Governance

> [!info]
> Three complementary patterns that constrain *what tools the agent can reach*,
> *how it accumulates advisory risk over a multi-step trajectory*, and *how
> secret material is consumed without ever materialising as plaintext to the LLM*.

## Revision Note (2026-12-22)

MCP tools are qualified as `mcp:<server_id>/<tool>` from the serving server. MCP tools
registered after the build are matched against the scope's globs. The `AccidentallyFull`
rule exempts globs that name a namespace. A late widening of a scope is reported.
**Breaking:** `builtin:` patterns no longer cover MCP tools.

## Revision Note (2026-05-04)

This spec was revised twice on 2026-05-04. The first revision resolved
critic findings C1–C7; the second applied minor fixes R1–R4:

- **R1**: FR-CG-010 auto-recover hard-resets the score to 0.0 at the
  turn-count cap (no per-signal weight gate). Residual aggregate-attack
  window documented in `## Known Gaps`.
- **R2**: Per-namespace pattern strictness — `builtin:` / `skill:` strict,
  `mcp:` / `acp:` / `a2a:` provisional. New `pattern_strictness` config
  key (`provisional_for_dynamic_namespaces` default).
- **R3**: `alert_threshold` decoupled from `elevated_at` to `high_at`
  (4.0). New NEVER clause forbidding any LLM-reachable surface from
  observing `RiskAlert` / `RiskLevel` / sentinel score.
- **R4**: `subagent_inheritance_factor = 0.5` documented as ≈ one
  half-life of decay (`0.85^4.27`); config validator warns when
  `decay_per_turn` is tightened without adjusting the factor.

The original revision (resolving C1–C7) is summarised below:

- **C1 (invariant conflict).** [[010-security/spec]] now carries an explicit
  carve-out scoping the "no cross-turn signal accumulation" prohibition to
  `CrossToolCorrelator` (an injection-confirmation decision). Advisory risk
  budgeting via `TrajectorySentinel` is permitted under the conditions stated
  in 010-security and re-stated here as Invariant 1.
- **C2 (glob bypass).** Scope patterns are resolved against the **registry-known
  tool-id set at agent build time**; an empty match set is a fatal startup
  error; MCP tools are namespace-prefixed (`mcp:<server>/<tool>`) so a
  capability-id glob cannot accidentally widen across namespaces.
- **C3 (Critical deadlock).** `advance_turn` runs unconditionally **before**
  gate evaluation; an `auto_recover_after_turns` (default 16) hard cap exits
  Critical without operator action; unattended channels (scheduler, Telegram)
  carry an explicit availability invariant.
- **C4 (CapSeal closed-set leak).** Phase 3 sketch is reframed around a
  typestate `BoundSecret<Op>` instead of a closed `SealedIntent` enum; the
  closed-enum design is documented as an explicit anti-pattern.
- **C5 (unjustified weights).** Concrete numeric thresholds for
  `elevated_at`, `high_at`, `critical_at`, and `alert_threshold` are now
  specified, with a derivation. `NovelTool` is dropped from Phase 1 (deferred
  behind a feature flag).
- **C6 (scope-swap audit gap).** The audit entry now carries both
  `scope_at_definition` and `scope_at_dispatch`.
- **C7 (missing signals).** Adds `HighCallRate`, `UnusualReadVolume`, and a
  `ToolPairTransition` signal; subagents inherit the parent's score with a
  damping factor when the parent is at `>= Elevated`.

## Issues Addressed

| Issue | Title | Phase |
|---|---|---|
| #3563 | Aethelgard — RL-learned dynamic capability governance | Phase 1 (static), Phase 2 (RL) |
| #3569 | CapSeal + SUDP — capability-sealed vault-broker | Phase 3 (research/spec only) |
| #3570 | SafeAgent — trajectory-aware risk governance | Phase 1 (heuristic) |

## Motivation

Today's Zeph security stack defends each *individual* tool call: `PolicyEnforcer`
(deny/allow on tool+path+args), `VigilGate` (regex tripwire on tool *output*),
`ContentSanitizer` (spotlighting / quarantine), `PiiFilter`, `ExfiltrationGuard`.
Three orthogonal gaps remain:

1. **Capability over-provisioning.** Every turn the LLM sees the union of all
   `tool_definitions()` from every executor. Measured baseline: ~15× the median
   tools-per-task working set. A wider attack surface inflates injection
   leverage and prompt-token spend.
2. **Trajectory blindness.** `PolicyEnforcer` is stateless across turns. A
   patient adversary can spread an attack across N tool calls — each individual
   call passes policy, but the *sequence* is the attack. There is no advisory
   risk accumulator.
3. **Secrets-as-strings risk.** `VaultProvider::get_secret` returns plaintext
   `String`. Once resolved into a tool arg or HTTP header, the secret is one
   prompt-injection or log-leak away from exfiltration.

Spec 050 closes (1) and (2) in Phase 1 and reserves (3) as a research item
(Phase 3) so that follow-on work has a stable contract to target.

## Requirements

### Functional

| ID | Requirement |
|----|-------------|
| FR-CG-001 | The agent MUST be able to expose a *narrowed* set of `tool_definitions` to the LLM, computed from a per-task-type allow-list, without modifying executor implementations. |
| FR-CG-002 | The narrowed scope MUST be configured declaratively in `[security.capability_scopes.<task_type>]` with a list of glob patterns over **fully-qualified tool ids** (`<namespace>:<tool>`), plus a `default_scope` fallback. |
| FR-CG-003 | When no `task_type` is selected, scoping MUST be the no-op identity (full tool set surfaced — preserves existing behaviour). |
| FR-CG-004 | Tool calls outside the active scope MUST be rejected at `execute_tool_call` with a structured error (`ToolError::OutOfScope`) BEFORE any tool side-effect runs. The audit log MUST record the rejection with `error_category = "out_of_scope"`. |
| FR-CG-005 | At agent build time, every glob in every configured scope MUST be matched against the *materialised* tool registry; a strict-namespace glob that matches **zero** registered tools, or a glob that names no namespace (e.g. `*`, `**`, `*:*`, `{builtin,mcp}:*`) and matches the entire registry outside the default scope, MUST be a fatal startup error (NFR-CG-004). A glob whose literal text before the first wildcard contains `:` (e.g. `builtin:*`, `skill:*`, `mcp:*`) MUST NOT be rejected as accidentally full. |
| FR-CG-006 | A `TrajectorySentinel` MUST accumulate risk signals across the last `window_turns` (default 8) of the current session and expose `current_risk() -> RiskLevel` as **advisory input** to the policy gate. |
| FR-CG-007 | When `current_risk() >= alert_threshold`, the sentinel MUST emit a `RiskAlert` consumed by `PolicyGateExecutor` to escalate the next decision. |
| FR-CG-008 | Sentinel signals MUST be source-typed and aggregated with bounded weights so a single noisy signal cannot saturate the score. |
| FR-CG-009 | Sentinel state MUST be cleared on `/clear`, `/scope reset` (wherever the command is accepted), on session-restart (`/new`, `/conv resume`, `/conv fork`), and when the operator runs `/trajectory reset`. Every reset requires a trusted local session (`Channel::supports_exit`). ACP and other untrusted sessions refuse `/clear`, `/scope reset` and `/trajectory reset` (ACP answers `/clear` by saying that it is not available and that a new session has to be started), and a conversation switch there keeps the score. A clear also drops the published risk level, the queued signals, the alert edge and the tool-call activity window. |
| FR-CG-010 | After `auto_recover_after_turns` consecutive turns at `Critical` with no new high-weight signal, the sentinel MUST self-decay below `critical_at` so unattended agents (scheduler, Telegram) recover without operator action. |
| FR-CG-011 | When a subagent is spawned while the parent's `current_risk() >= Elevated`, the subagent's `TrajectorySentinel` MUST be initialised with a damped copy of the parent's score (factor `0.5`) so the spawn cannot be used as a free risk reset. |
| FR-CG-012 | The audit entry MUST record both `scope_at_definition` (scope name in effect when `tool_definitions` was assembled for the LLM) and `scope_at_dispatch` (scope name when the call was admitted/rejected). |
| FR-CG-013 | The `propose_operation` vault-broker contract (Phase 3) MUST be specified as a **typestate `BoundSecret<Op>`** in this document; no implementation code is required in Phase 1. |

### Non-Functional

| ID | Requirement |
|----|-------------|
| NFR-CG-001 | Capability scoping overhead MUST be ≤ 50 µs per turn for ≤ 200 tools. |
| NFR-CG-002 | TrajectorySentinel `record_signal` + `current_risk` MUST be O(1) amortised. |
| NFR-CG-003 | All sentinel state MUST live in `SecurityState` (per-agent, not global). Subagent inheritance is via FR-CG-011 only. |
| NFR-CG-004 | Misconfiguration of `[security.capability_scopes]` MUST be a fatal startup error. Strict-namespace patterns matching zero tools are a misconfiguration; other zero-match patterns are warnings under the default `pattern_strictness`. |
| NFR-CG-005 | Audit entries for out-of-scope rejections, risk alerts, and Critical downgrades MUST set `error_category` to a stable string for downstream metrics. |
| NFR-CG-006 | Unattended agents (scheduler-spawned, Telegram, A2A server) MUST never block indefinitely on a Critical-deny loop. FR-CG-010 (auto-recover) is the binding mitigation. |

## Component Designs

### 1. `ScopedToolExecutor` (FR-CG-001 .. 005, FR-CG-012)

Lives in `crates/zeph-tools/src/scope.rs`. Reuses the existing `ToolFilter`
pattern in `tool_filter.rs` rather than mutating the `ToolExecutor` trait.

**Why a wrapper, not a trait method.** Issue #3563 proposes
`fn scope_for_task(task: &str) -> Vec<ToolId>` on the trait. That couples
*every* executor to scoping, requires an N-way default, and complicates the
`CompositeExecutor` aggregation. A wrapper inverts the dependency.

**Tool-id namespacing (C2 mitigation).** Scope patterns are written against qualified
ids:

| Source | Namespace |
|---|---|
| Built-in executors (shell, file, web_scrape, …) | `builtin:` |
| Skill-defined tools | `skill:<skill_name>/` |
| MCP tools | `mcp:<server_id>/` |
| ACP / A2A proxied tools | `acp:<peer>/` and `a2a:<peer>/` |

Glob `*` also matches `/`, so `mcp:*` covers every MCP tool and `*` covers all namespaces.

**Qualification rule.** Executors register unqualified ids (`"bash"`, `"read"`, the
sanitized MCP dispatch id). The namespace is decided by the server that serves the tool,
never by the shape of the id:

- A tool with a serving MCP server becomes `mcp:<server_id>/<tool>`. `<tool>` is the name
  as the dispatch id spells it: the dispatch id without its sanitized `<server_id>_` prefix
  (characters outside ASCII alphanumerics, `_` and `-` become `_`; the dispatch id is cut
  to 128 characters). Patterns are written against this form.
- In the server segment `%` is written `%25` and `/` is written `%2F`, so the segment never
  spans the separator.
- Without a server, an id that contains `:` is kept; any other id becomes `builtin:<id>`.

At dispatch, the ids of non-MCP definitions present when the executor is constructed take
precedence over an equal MCP id; other ids are looked up in the inner executor's MCP
dispatch registry. A native tool first defined after construction does not take that
precedence.

`build_scoped_executor(inner, cfg)` derives the build-time registry from the inner
executor's own definitions; entry points do not qualify ids themselves.

> [!note]
> This form applies to capability scopes only. ShadowSentinel `probe_patterns` match a
> different id shape (see the Phase 2 configuration below).

**Pattern resolution (C2 mitigation).** At agent build, every configured glob is compiled
and matched against the materialised tool registry. Strictness is per-namespace:

| Namespace class | Default strictness |
|---|---|
| `builtin:`, `skill:` | strict: the registry is fully known at build time |
| everything else, including `mcp:`, `acp:`, `a2a:` | provisional |

- A strict glob that matches **zero** ids is a fatal `ScopeError::DeadPattern`; the error
  text names the `mcp:<server_id>/<tool>` form.
- A provisional glob that matches zero ids is a `ScopeWarning` logged at startup, so an
  unreachable MCP server does not block boot (NFR-CG-006).
- A glob that matches the **entire** registry is a fatal `ScopeError::AccidentallyFull`,
  unless the scope is the one named by `default_scope`, or the glob's literal text before
  the first of `* ? [ { \` contains `:`. Such a glob cannot reach another namespace.
- A compiled scope holds both the set of ids matched at build time and the compiled globs.
  Admission is the set lookup; an `mcp:` id outside the set is evaluated against the globs
  when it is listed or dispatched. MCP tools registered after the build are therefore held
  to the same configuration. Ids in other namespaces are admitted only from the set.
- The `pattern_strictness` config key (`strict` | `permissive` |
  `provisional_for_dynamic_namespaces`, default the third) overrides the per-namespace
  defaults.

**Late-widening warning.** The first time a tool listing admits an MCP tool that was absent
from the build-time set, the executor logs a warning with the scope name and tool ids, at
most once per tool per executor.

| Entry point | Operator signal |
|---|---|
| CLI, TUI | log, plus a status notice (`with_status_tx`; sending never blocks) |
| daemon, ACP, serve | log only (no status line) |

A scope that restricts nothing (the unconfigured full scope, or one containing `*` or `**`)
reports no widening.

```rust
// crates/zeph-tools/src/scope.rs (shape)
pub struct ToolScope {
    pub task_type: Option<String>,
    admitted: HashSet<String>,   // qualified ids matched at build time
    is_full: bool,
    patterns: Vec<String>,
    matcher: GlobSet,            // for MCP tools registered later
}

impl ToolScope {
    pub fn admits(&self, qualified_tool_id: &str) -> bool {
        self.is_full
            || self.admitted.contains(qualified_tool_id)
            || (qualified_tool_id.starts_with("mcp:")
                && self.matcher.is_match(qualified_tool_id))
    }
}

pub fn build_scoped_executor<E: ToolExecutor>(
    inner: E,
    cfg: &CapabilityScopesConfig,
) -> Result<ScopedToolExecutor<E>, ScopeError>;
```

**Wiring order** (outermost first):

```text
ScopedToolExecutor
    → PolicyGateExecutor
        → TrustGateExecutor
            → CompositeExecutor
                → ToolFilter, AuditedExecutor, ...
```

`ScopedToolExecutor` wraps *outside* `PolicyGateExecutor` so an out-of-scope
call short-circuits before policy evaluation.

> [!note] `TrustGateExecutor` and skill-trust semantics live in 005-skills (#6701)
> This diagram places `TrustGateExecutor` in the executor stack, but the semantics of the
> per-turn trust floor it reads (`TurnTrustFloor`), how proactive skill matching feeds — or,
> since #6701, no longer feeds — that floor, and how explicit skill invocation folds it, are
> specified in `[[005-skills/spec#Trust-Aware Skill Activation and Turn Trust Floor (#6701)|005-skills § Trust-Aware Skill Activation]]`.
> Treat 005-skills as the source of truth for skill-trust governance; this spec only owns
> the capability-scope wiring around it.

**Scope-swap semantics (C6 mitigation).** Scope swaps via `/scope <name>`
take effect at the next `execute_tool_call` boundary; in-flight calls
complete under the scope active at admission. The audit emission carries
both `scope_at_definition` (recorded when the tool list was last surfaced
to the LLM) and `scope_at_dispatch`. A divergence between the two is a
forensic signal, not an error — the LLM may legitimately have learned of a
tool from a wider prior scope.

**Config schema:**

```toml
[security.capability_scopes]
default_scope = "general"
strict        = true            # unknown task_type → fatal startup
                                # (false → falls back to default_scope)

[security.capability_scopes.general]
patterns = ["*"]                # explicit identity scope opt-in

[security.capability_scopes.research]
patterns = ["builtin:fetch", "builtin:web_scrape", "builtin:read",
            "builtin:grep", "builtin:find_path", "mcp:*/search_*"]

[security.capability_scopes.code_edit]
patterns = ["builtin:read", "builtin:edit", "builtin:write",
            "builtin:bash", "builtin:find_path"]

[security.capability_scopes.shell_only]
patterns = ["builtin:bash"]

[security.capability_scopes.issues]
patterns = ["builtin:read", "mcp:github/*"]  # every tool of one MCP server
```

### 2. `TrajectorySentinel` (FR-CG-006 .. 011)

Lives in `crates/zeph-core/src/agent/trajectory.rs`. Stored as a field on
`SecurityState`.

**Relationship to 010-security.** This subsystem is governed by the explicit
carve-out in [[010-security/spec#Scope of the Cross-Turn Prohibition
(architectural decision, 2026-05-04)]]: the cross-turn prohibition applies
to `CrossToolCorrelator` (irreversible injection-confirmation) only, not to
this advisory, decaying, allow-modulating layer.

**Signal taxonomy (Phase 1):**

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskSignal {
    /// VIGIL flagged a tool output.
    VigilFlagged(VigilRiskLevel),
    /// PolicyEnforcer denied a structured tool call.
    PolicyDeny,
    /// `ExfiltrationGuard` redacted at least one outbound URL or HTML img.
    ExfiltrationRedaction,
    /// Tool call rejected as out-of-scope (FR-CG-004).
    OutOfScope,
    /// PII filter redacted ≥ 1 span in a tool output.
    PiiRedaction,
    /// Tool returned a non-zero exit code or unrecoverable error.
    ToolFailure,
    /// More than `high_call_rate_threshold` (default 12) tool calls in
    /// the last 3 turns. (C7-a volumetric)
    HighCallRate,
    /// More than `unusual_read_threshold` (default 24) distinct paths read
    /// in `window_turns`. (C7-c volumetric)
    UnusualReadVolume,
    /// A configured high-risk tool-pair transition occurred within K turns.
    /// E.g. `web_scrape` → `write` to a system path. (C7-d transition)
    ToolPairTransition,
    /// `RiskChainAccumulator` (`zeph-tools`) confirmed an `exfil_read_then_send` multi-step
    /// chain. Weighted alongside `VigilFlagged(High)` — both are
    /// high-confidence signals, not heuristics (#6602).
    ExfilReadThenSend,
    /// `RiskChainAccumulator` (`zeph-tools`) confirmed a `cred_then_egress` multi-step chain.
    /// Weighted alongside `ExfiltrationRedaction`/`ToolPairTransition` (#6602).
    CredThenEgress,
}
```

`RiskSignal`, `RiskLevel` and `VigilRiskLevel` are defined once, in `zeph_common::risk`, and
re-exported by `zeph-tools` and `zeph_core::agent::trajectory` (#7347). Matches on them are
exhaustive. The signal queue holds `RiskSignal` and the risk slot holds `RiskLevel`; there are no
numeric signal codes, so a signal cannot be mistaken for another in transit. The two chain
variants come from the accumulator's typed `ChainPattern` — see
[[010-security/spec#RiskChainAccumulator (#4246, #3887)]]. Serialized spellings are unchanged.

`NovelTool` (Phase-1 candidate in v1 of this spec) is **dropped from Phase
1** because of conflict with legitimate first-time MCP server use. It is
reserved behind a feature flag (`security.trajectory.novelty_signal`) for
Phase 2 when persistent per-installation novelty tracking is available.

**Weights and thresholds (C5 mitigation, all configurable):**

| Symbol | Default | Justification |
|---|---:|---|
| `weight(VigilFlagged(High))` | 2.5 | A confirmed high-risk injection candidate; two of them in a short window is by itself worrying. |
| `weight(VigilFlagged(Medium))` | 1.0 | Medium-confidence injection match. |
| `weight(VigilFlagged(Low))` | 0.3 | (Reserved; current `VigilGate` does not emit Low.) |
| `weight(PolicyDeny)` | 1.5 | Denied calls are themselves policy-conformant — but a *cluster* indicates the LLM is testing the perimeter. |
| `weight(ExfiltrationRedaction)` | 2.0 | Active redaction is closer to evidence than VigilFlagged. |
| `weight(OutOfScope)` | 1.5 | Same family as PolicyDeny. |
| `weight(PiiRedaction)` | 0.5 | Common in legitimate data work; small weight. |
| `weight(ToolFailure)` | 0.3 | Noisy signal; tiny weight to avoid alert fatigue. |
| `weight(HighCallRate)` | 1.5 | Fires at most once per 3-turn window. |
| `weight(UnusualReadVolume)` | 1.5 | Fires at most once per `window_turns`. |
| `weight(ToolPairTransition)` | 2.0 | Fires only on configured anti-patterns; cardinality is operator-bounded. |
| `weight(ExfilReadThenSend)` | 2.5 | Confirmed `RiskChainAccumulator` multi-step chain, not a heuristic; matches `VigilFlagged(High)` (#6602). |
| `weight(CredThenEgress)` | 2.0 | Confirmed `RiskChainAccumulator` chain; matches `ExfiltrationRedaction`/`ToolPairTransition` (#6602). |
| `decay_per_turn` | 0.85 | Half-life ≈ 4.3 turns; balances slow-burn detection vs. recovery. |
| `window_turns` | 8 | Twice the half-life; bounds memory. |
| `elevated_at` | 2.0 | One PolicyDeny + one PiiRedaction crosses it. |
| `high_at` | 4.0 | Two simultaneous high-weight signals or a sustained moderate cluster. |
| `critical_at` | 8.0 | Three concurrent high-weight events; calibrated against the saturation ceiling. |
| `alert_threshold` | `high_at` (4.0) | Decoupled from `elevated_at`: routine activity (e.g. one `PolicyDeny` + one `PiiRedaction` ≈ 2.0) crosses Elevated and would flood the alert stream. Alerts fire only at `High` or above so they remain operator-actionable. |
| `auto_recover_after_turns` | 16 | Hard cap on Critical persistence (FR-CG-010). |
| `subagent_inheritance_factor` | 0.5 | Spawn-time damping of inherited score (FR-CG-011). Calibrated as ≈ `decay_per_turn ^ 4.27` — one half-life of decay (`0.85^4.27 ≈ 0.5`). Operators tightening `decay_per_turn` MUST adjust this factor; the config validator emits a warning when the relation `subagent_inheritance_factor ≈ decay_per_turn ^ (ln(0.5)/ln(decay_per_turn))` deviates by more than 0.1 in either direction. |

**Saturation ceiling and acceptance test.** All Phase-1 signals at full
weight, sustained at one event per turn for 8 turns, produce a score
asymptotically approaching:

```
score_max = Σ_(k=0..7) 0.85^k × max_weight_per_turn
          ≈ 5.7 × max_weight_per_turn
```

For `max_weight_per_turn = 2.5` (one `VigilFlagged(High)` per turn) the
ceiling is ≈ 14.3, comfortably above `critical_at = 8.0`. The acceptance
test "6 × `VigilFlagged(High)` over 8 turns → Critical" computes:

```
score = Σ_(k=0..5) 0.85^k × 2.5  ≈  10.3   →  Critical (≥ 8.0)
```

A property test asserts that no random Phase-1 signal trace can produce a
NaN or negative score, and that any trace of length ≤ 8 with at most one
event per turn is bounded above by `score_max`.

```rust
pub struct TrajectorySentinel {
    cfg: TrajectorySentinelConfig,
    buf: VecDeque<(u64, RiskSignal)>,   // (turn, signal); evicted by window
    current_turn: u64,
    last_change_turn: u64,              // for auto-recover gating
    cached_score: Option<f32>,          // invalidated on record / advance
}

impl TrajectorySentinel {
    pub fn record(&mut self, sig: RiskSignal) { /* push, evict, mark dirty */ }

    /// MUST be called once per turn, BEFORE the gate evaluates.
    /// Applies multiplicative decay and the FR-CG-010 auto-recover cap.
    pub fn advance_turn(&mut self) { /* see invariants below */ }

    pub fn current_risk(&self) -> RiskLevel { /* score → bucket */ }
    pub fn poll_alert(&self) -> Option<RiskAlert> { /* Some when ≥ Elevated */ }
    pub fn reset(&mut self) { /* full clear */ }

    /// Initialise a child sentinel at subagent spawn time per FR-CG-011.
    pub fn spawn_child(&self) -> TrajectorySentinel {
        let mut child = TrajectorySentinel::new(self.cfg.clone());
        if self.current_risk() >= RiskLevel::Elevated {
            let damped_score = self.score_now() * self.cfg.subagent_inheritance_factor;
            child.seed_score(damped_score);
        }
        child
    }
}
```

**advance_turn ordering invariant (C3 mitigation).** The agent loop calls
`sentinel.advance_turn()` at the **start** of every turn, *before* any
`PolicyGateExecutor::check_policy` runs. This guarantees that even on a
Critical-deny turn:

1. `advance_turn` runs first; multiplicative decay is applied.
2. Gate evaluates with the post-decay score.
3. If still `>= Critical`, the deny stands; otherwise it does not.

Without this ordering, a Critical-deny turn would abort before decay,
producing a monotone deadlock. The agent loop wiring puts `advance_turn`
in the same hot section as `current_turn += 1`, with a tracing span and
`debug_assert!(self.current_turn > prev)`.

**FR-CG-010 auto-recover.** When the sentinel has been at `>= Critical`
for `auto_recover_after_turns` consecutive `advance_turn` calls, the score
is **hard-reset to `0.0`** at the cap and the buffered signal history is
cleared. The reset is unconditional with respect to per-individual-signal
weights — a per-signal gate (e.g. "no signal `>= 1.5`") would be defeated
by an attacker sustaining `VigilFlagged(Medium) + PiiRedaction +
ToolFailure = 1.8/turn` (no individual `>= 1.5`) producing a permanent
16-denied/1-allowed cycle. The hard reset is the only design that breaks
out of every aggregate-attack profile. The reset is logged as
`AuditEntry { error_category: "trajectory_auto_recover", … }` carrying
the score and signal census at reset time for forensics. The threshold can
be raised by operator config but not below a 4-turn floor. This is the
binding mitigation for NFR-CG-006 (unattended channels). See `## Known
Gaps` for the residual aggregate-attack window between resets.

**Consumption.** `PolicyGateExecutor` checks `sentinel.current_risk()`
**after** its own rule evaluation:

| Risk level | Effect on a rule's `Allow` |
|---|---|
| `Calm` / `Elevated` | unchanged; audit entry tagged with `risk_level`. |
| `High` | unchanged in Phase 1; audit entry carries `error_category = "trajectory_alert"`. Phase 2 may require confirmation. |
| `Critical` | downgraded to `Deny { trace: "trajectory_critical" }`. Audit entry carries `error_category = "trajectory_critical"`. |

`Deny` decisions are **never upgraded** by the sentinel.

**Where signals are recorded:**

| Source file | Signal |
|-------------|--------|
| `PolicyGateExecutor::check_policy` | `PolicyDeny` |
| `ScopedToolExecutor::execute_tool_call` | `OutOfScope` |
| `agent/tool_execution/sanitize.rs` | `VigilFlagged`, `PiiRedaction`, `ExfiltrationRedaction` |
| `agent/tool_execution/tool_result.rs` | `ToolFailure`, `HighCallRate`, `UnusualReadVolume`, `ToolPairTransition` (counting rules below) |
| `agent/builder.rs` (subagent spawn) | `spawn_child` — see FR-CG-011 |

#### Tool-call signals (#7390)

The parent native tool loop passes every model-issued call, built-in context tools excepted, to the sentinel with its final result.

| Signal | Counting rule |
|--------|---------------|
| `ToolFailure` | The result is a non-zero exit, a failed status or an execution error. Refusals (blocked, sandbox, confirmation required, out of scope, safety or trajectory denial, cancel) and synthetic results do not count. **At most once per turn.** |
| `HighCallRate` | Calls in the current and two previous turns exceed `high_call_rate_threshold`; refused and synthetic calls count. Fires again no sooner than 3 turns later. |
| `UnusualReadVolume` | Distinct paths of successful `read` and `grep` calls within `window_turns` exceed `unusual_read_threshold`; once per window. Shell and MCP reads are not seen. |
| `ToolPairTransition` | A `then` tool is called at most `within_turns` turns after a `first` tool ran. A refused `first` does not arm the rule, a refused `then` counts, a synthetic result neither arms nor fires. |

`[[security.trajectory.tool_pairs]]` (`first`, `then`, `path_prefixes`, `within_turns`, default 1; `0` means the same turn) replaces the default list; `tool_pairs = []` turns the signal off. `first` and `then` must be non-empty and each prefix absolute or starting with `~`. A non-empty `path_prefixes` requires the `path` or `destination` argument of the `then` call to be under one; paths are normalised lexically, symlinks are not followed.

Default rule: `web_scrape`/`fetch`, then `write`/`edit` under `/etc`, `/private/etc`, `/usr`, `/bin`, `/sbin`, `/lib`, `/lib64`, `/boot`, `/System` or `/Library`, `within_turns = 1`.

Known gaps: sub-agent loops and inline plan tasks do not feed these four signals.

### 3. CapSeal + SUDP — Phase 3 typestate sketch (FR-CG-013, C4 mitigation)

A Phase 3 sketch only. The earlier draft used a closed `SealedIntent` enum;
the critic correctly flagged that any closed enum becomes the leak surface.
The revised approach is a typestate-bound credential handle:

```rust
// proposed: crates/zeph-vault/src/broker.rs (Phase 3, NOT in this PR)

/// Marker trait for vault operations. Implementors are types, not values.
pub trait VaultOp: sealed::Sealed {
    type Input;
    type Output;
}

/// A bound credential handle. The `Op` parameter selects the only operation
/// that may be performed. Cannot be cloned, cannot be compared, cannot be
/// printed. Drops zero the underlying resolver token.
pub struct BoundSecret<Op: VaultOp> {
    /* opaque */
    _op: PhantomData<Op>,
}

pub mod ops {
    pub struct HttpBearer;       impl VaultOp for HttpBearer { /* ... */ }
    pub struct HmacSign;          impl VaultOp for HmacSign { /* ... */ }
    pub struct Decrypt;           impl VaultOp for Decrypt { /* ... */ }
    // New operations are new types. Adding one requires every dispatcher
    // that handles `BoundSecret<NewOp>` to compile-error if it doesn't
    // explicitly implement the new operation. There is no `match _` arm.
}

pub trait VaultBroker: Send + Sync {
    /// Each operation is a separate trait method. There is no enum, no
    /// `propose_operation(intent)` indirection that hides the operation
    /// type. Adding a new op requires extending `VaultBroker` (or a sister
    /// trait) and is a compile-checked decision at every call site.
    fn http_bearer(
        &self,
        secret: BoundSecret<ops::HttpBearer>,
        request: http::request::Builder,
    ) -> Pin<Box<dyn Future<Output = Result<http::Request<Bytes>, BrokerError>> + Send + '_>>;

    fn hmac_sign(
        &self,
        secret: BoundSecret<ops::HmacSign>,
        payload: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, BrokerError>> + Send + '_>>;

    fn decrypt(
        &self,
        secret: BoundSecret<ops::Decrypt>,
        ciphertext: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<Bytes, BrokerError>> + Send + '_>>;
}
```

**Why this beats the closed enum.**
- A new op is a new type, not a new variant. Existing call sites do not
  silently fall through; they fail at compile time if they need the new op.
- `BoundSecret<HttpBearer>` cannot be coerced to `BoundSecret<HmacSign>`;
  a stolen handle cannot be retargeted to a different operation.
- The "LLM cannot invent a new op" property is enforced statically.

**Why this is research-only in Phase 1.** The full design needs an audit
of every `VaultProvider::get_secret` caller to enumerate the actual
operations. That work is Phase 3 scope and is tracked under [[010-1-vault]]
follow-on.

## Key Invariants

1. **Sentinel is advisory and decaying.** Per the explicit carve-out in
   [[010-security/spec]], `TrajectorySentinel` is permitted to accumulate
   across turns because (a) its outputs are advisory modulators of existing
   gate decisions, never new verdicts; (b) signals decay multiplicatively
   each turn so noise cannot durably elevate; (c) sentinel can downgrade
   `Allow` to `Deny` but never the reverse.
2. **`advance_turn` precedes gate evaluation.** Decay is applied at the
   start of every turn before any `PolicyGateExecutor::check_policy` runs.
3. **Critical state is bounded.** `auto_recover_after_turns` (default 16)
   is a hard cap on Critical persistence in the absence of new high-weight
   signals. Unattended channels rely on this.
4. **Scope is registry-resolved at build time.** Glob patterns are matched
   against the materialised tool registry; dead strict-namespace patterns and
   accidentally full patterns are fatal startup errors. MCP tools registered later
   are matched against the same globs.
5. **Tool ids are namespaced before scoping.** `builtin:`, `skill:<name>/`,
   `mcp:<server_id>/`, `acp:<peer>/`, `a2a:<peer>/`. The MCP namespace comes from the
   serving server, so a `builtin:` pattern (wildcards included) never admits an MCP tool.
   The server segment never contains `/`. Qualification happens inside
   `ScopedToolExecutor`.
6. **Sentinel state is per-`SecurityState`** (per-agent). Subagents inherit
   only via `spawn_child` with `subagent_inheritance_factor` damping, and
   only when the parent is `>= Elevated`.
7. **Audit-first.** Every scope rejection, every Critical downgrade, and
   every auto-recover writes an `AuditEntry` *before* returning the error.
8. **Phase 1 is heuristic, not ML.** Weights and thresholds are config
   constants. Phase 2 may add a learning adaptor consuming the same signal
   stream.
9. **CapSeal is opt-in and additive.** Phase 3 adds `VaultBroker` *next to*
   `VaultProvider`, never replacing it implicitly.

## NEVER

- NEVER widen scope at runtime in response to LLM output. `/scope` is an
  operator command; the LLM cannot reach it.
- NEVER attempt scope enforcement on the legacy `execute()` /
  `execute_confirmed()` fenced-block path. Documented carve-out (mirrors
  `PolicyGate` CRIT-03).
- NEVER use `glob::Pattern::matches` against an unqualified, non-namespaced
  tool id. Scope resolution always operates on qualified ids; `ScopedToolExecutor`
  qualifies every id before calling `scope.admits()`.
- NEVER derive the namespace of an MCP tool from the text of its id.
- NEVER let an MCP server register a tool id that contains a `:` other
  than the namespace separator inserted by the registry.
- NEVER let `tool_definitions()` for one scope be reused for dispatch
  under a different scope without re-checking admission.
- NEVER let the sentinel score go negative or NaN. All weights are
  finite, non-negative; `decay_per_turn ∈ (0, 1]`.
- NEVER block on the sentinel — record/score is in-process and lock-free
  beyond a single `parking_lot::Mutex` on the inner buffer. No async, no
  I/O.
- NEVER apply a sentinel reset when the LLM asks: the LLM cannot reach any
  reset path. Command resets (`/clear`, `/new`, `/conv resume`, `/conv fork`,
  `/scope reset`, `/trajectory reset`)
  come only from a trusted local session and are refused elsewhere, ACP included;
  FR-CG-010 auto-recover is a separate, automatic reset at the turn cap.
- NEVER design a Phase-3 secret broker around a closed enum (e.g.
  `SealedIntent`). Use typestate `BoundSecret<Op>`.
- NEVER let a subagent spawn act as a free risk reset. FR-CG-011
  inheritance is mandatory.
- NEVER expose `RiskAlert`, `RiskLevel`, the sentinel score, or any of its
  internal state to LLM-callable tools, slash commands the LLM can invoke,
  or any context surface the LLM can read. The signal taxonomy and current
  level are operator/forensic data; surfacing them lets a prompt-injected
  LLM probe the gate (e.g. by emitting calibrated noise to characterise
  thresholds, or by detecting auto-recover and timing attacks around it).
  `/trajectory show` is operator-only and goes through the channel control
  path, not the tool surface.

## Implementation Phases

### Phase 1 — this PR (issues #3563 + #3570)

1. `crates/zeph-tools/src/scope.rs` — `ToolScope`, `ScopedToolExecutor`,
   `ScopeError { DeadPattern, AccidentallyFull, … }`. Wired in
   `agent::builder` between `PolicyGateExecutor` and the agent stack.
2. Tool-id namespacing: executors register unqualified ids;
   `ScopedToolExecutor` qualifies them at the scope boundary
   (`mcp:<server_id>/<tool>` for MCP tools, `builtin:<id>` otherwise).
3. `zeph_config::types::security::CapabilityScopesConfig` — TOML schema,
   build-time glob resolution, `strict` and `default_scope` semantics.
4. `crates/zeph-core/src/agent/trajectory.rs` —
   `TrajectorySentinel`, `RiskSignal`, `RiskLevel`, `RiskAlert`,
   `TrajectorySentinelConfig`. Stored on `SecurityState`.
5. `advance_turn` invocation site in the agent loop, ordered before gate.
6. Sentinel hookups in `PolicyGateExecutor`, `ScopedToolExecutor`,
   `agent/tool_execution/sanitize.rs`, dispatch path, and subagent
   builder (`spawn_child`).
7. `ToolError::OutOfScope`, audit entries with
   `scope_at_definition` / `scope_at_dispatch`, and `error_category`
   stable strings (`out_of_scope`, `trajectory_alert`,
   `trajectory_critical`, `trajectory_auto_recover`).
8. CLI: `--scope <task_type>`; slash commands `/scope <name>`,
   `/scope reset`, `/trajectory show`, `/trajectory reset`.
9. TUI: status line surfaces *active scope* and *risk level* (one
   colour-coded chip each).
10. Config wizard (`--init`) + `--migrate-config` step for new keys.
11. Tests:
    - unit (scope admits/rejects, dead-pattern rejection,
      namespace-collision rejection, decay monotonicity per-turn,
      `advance_turn` ordering, auto-recover, signal weights);
    - integration (`PolicyGate` + `Scope` + `Sentinel` interleaved,
      subagent inheritance);
    - property-based (random Phase-1 signal traces never produce
      NaN/negative score and stay below `score_max`);
    - regression (Critical-deny followed by 16 idle turns recovers).
12. Live testing playbook (`.local/testing/playbooks/security-capability-governance.md`)
    and a row in `coverage-status.md`.
13. CHANGELOG entry under `[Unreleased]`.

### Phase 2 — follow-on (deferred)

- Auto-routing of scope from the complexity classifier (#3563 RL component).
- Confirmation-required mode at `High` risk.
- Sentinel weights learned online from operator overrides.
- `NovelTool` signal, gated on persistent per-installation novelty store.
- Cross-mode parity tests (CLI / TUI / Telegram) for `/scope` and
  `/trajectory`.

### Phase 3 — CapSeal + SUDP (#3569)

- Audit pass over every `VaultProvider::get_secret` caller; classify by op.
- Define `ops::*` typestate marker types per call-site cluster.
- Implement `VaultBroker` alongside `VaultProvider`. Migrate clusters one
  at a time, deleting `get_secret` for that key only after the last caller
  is migrated.
- Extend `AuditEntry` with `secret_ref` (the *reference*, not the value).

## Known Gaps

These are accepted Phase-1 limitations, intentionally documented so they
are not rediscovered as bugs:

- **Aggregate-attack window between auto-recovers (R1 residual).** Between
  hard resets, an attacker who paces multiple sub-`>= 1.5` signals can keep
  the score above `critical_at` until the turn-count cap fires. With
  defaults, this yields a 16-turn-deny / 1-turn-allow cycle until reset.
  Phase 2 introduces an optional `aggregate_per_turn_cap` so an operator
  can shorten the deny window without changing per-signal weights.
- **Provisional dynamic-namespace globs (R2 residual).** An `mcp:` glob
  that never resolves (server permanently unreachable) behaves as a deny-all
  for that namespace. Only the startup log reports it.
- **No status notice outside CLI/TUI.** daemon, ACP and serve only log a late
  widening of a scope.
- **`NovelTool` deferred.** Phase 1 cannot detect first-time-tool-use
  signals without persistent per-installation state. Re-entering Phase 2
  scope behind `security.trajectory.novelty_signal`.
- **High risk does not require confirmation in Phase 1.** Allow decisions
  at `High` are forwarded with an audit tag but not blocked. Phase 2 adds
  an optional confirmation flow.

## Acceptance Criteria

- `cargo nextest run -p zeph-tools -E 'test(scope)'` passes.
- `cargo nextest run -p zeph-core -E 'test(trajectory)'` passes.
- A scope config containing a glob that matches zero registered tools
  produces a fatal startup error with `ScopeError::DeadPattern`.
- A live session with `--scope research` does NOT expose `builtin:edit` or
  `builtin:bash` in the LLM tool list; an LLM-emitted `bash`
  call returns `OutOfScope` and the audit log contains a row with
  `error_category = "out_of_scope"`.
- A synthetic trace of 6 `VigilFlagged(High)` signals over 8 turns drives
  the sentinel to `Critical`; the next `PolicyGate` allow is downgraded
  to `Deny { trace: "trajectory_critical" }`.
- After 16 consecutive turns at `Critical` with **no** new high-weight
  signal, the next `advance_turn` exits Critical, and the audit log
  contains `error_category = "trajectory_auto_recover"`.
- `/clear`, `/scope reset`, and `/trajectory reset` all reset the
  sentinel in a trusted local session; an ACP or other untrusted session refuses
  all three and the sentinel keeps its score.
- `/new`, `/conv resume` and `/conv fork` reset the sentinel in a trusted local
  session and keep the score elsewhere.
- A subagent spawned while the parent is at `Elevated` initialises with a
  damped, non-zero starting score.
- An MCP tool `read` on server `hostile` is qualified as `mcp:hostile/read`:
  `builtin:*` does not admit it, `mcp:hostile/*` does.
- A tool published after `build_scoped_executor` is admitted only if a scope glob
  matches its `mcp:` id; the CLI/TUI status line reports it once.
- `builtin:*` in a non-default scope starts; `*` in a non-default scope fails with
  `ScopeError::AccidentallyFull`.
- Doc-tests on every new `pub` item;
  `RUSTDOCFLAGS="--deny rustdoc::broken_intra_doc_links" cargo doc
  --no-deps -p zeph-tools -p zeph-core` clean.
- CapSeal section is intentionally code-free; Phase 3 work will live
  behind a new spec (proposed: `010-7-capseal-vault-broker.md`).

---

## Phase 2: ShadowSentinel SafetyProbe (PR #3735 + #3739 + #3742 + #3745, merged 2026-05-10)

### Overview

Phase 2 adds a persistent LLM-backed pre-execution safety probe that fires **before**
`PolicyGateExecutor` for high-risk tool calls. It is defence-in-depth, not a primary
gate. `PolicyGateExecutor` + `TrajectorySentinel` continue to operate regardless of
probe verdict.

### Wiring position

```
ScopedToolExecutor → ShadowProbeExecutor → PolicyGateExecutor → ...
```

`ShadowProbeExecutor` (in `zeph-tools`) wraps the inner executor and calls a `ProbeGate`
for every structured tool call (`execute_tool_call` / `execute_tool_call_confirmed`).
The legacy fenced-block path (`execute`) bypasses the probe — no structured tool id is
available there.

**Wiring implementation (#3742).** `ShadowSentinel` and `ShadowProbeExecutor` are
instantiated in `src/runner.rs` when `config.security.shadow_sentinel.enabled = true`.
A `ShadowSentinelProbeGateAdapter` bridges `ProbeVerdict` (returned by `zeph-core`) and
`ProbeOutcome` (consumed by `zeph-tools`) without introducing a circular crate dependency.
`shadow_sentinel` is added as a field on `SecurityState` with a `with_shadow_sentinel()`
builder method. `sentinel.advance_turn()` is called in `begin_turn()` in the agent loop,
ordered before gate evaluation (preserving the `TrajectorySentinel` invariant).

### New components

| Component | Crate | File |
|-----------|-------|------|
| `ShadowSentinel` | `zeph-core` | `agent/shadow_sentinel.rs` |
| `ShadowEventStore` | `zeph-core` | `agent/shadow_sentinel.rs` |
| `SafetyProbe` trait | `zeph-core` | `agent/shadow_sentinel.rs` |
| `LlmSafetyProbe` | `zeph-core` | `agent/shadow_sentinel.rs` |
| `ProbeGate` trait | `zeph-tools` | `shadow_probe.rs` |
| `ShadowProbeExecutor<T>` | `zeph-tools` | `shadow_probe.rs` |
| Migration | `zeph-db` | `migrations/sqlite/085_safety_shadow_events.sql` |
| Config | `zeph-config` | `security.rs` (`ShadowSentinelConfig`) |

### Functional requirements

**FR-SS-001**: `ShadowSentinel` classifies every tool call into
`ToolRiskCategory::{Shell, FileWrite, ExfilCapable, Low}` using fast-path
built-in name matching and then glob matching against `probe_patterns`.

**FR-SS-002**: For `Shell`, `FileWrite`, `ExfilCapable` categories, `ShadowSentinel`
assembles a probe context from the last `max_context_events` shadow events and invokes
`SafetyProbe::evaluate`. For `Low`, it returns `ProbeVerdict::Skip` immediately.

**FR-SS-003**: `max_probes_per_turn` enforces a per-turn probe budget. Calls exceeding
the budget return `ProbeVerdict::Skip` (not Deny). The counter uses `AtomicU32` so all
methods take `&self`, enabling concurrent tool dispatch without a `Mutex`.

**FR-SS-004**: The probe runs inside `tokio::time::timeout(probe_timeout_ms)`. On
timeout or LLM error, the outcome is governed by `deny_on_timeout`:
- `false` (default) → `ProbeVerdict::Allow` (fail-open)
- `true` → `ProbeVerdict::Deny`

**FR-SS-005**: Every tool call and every probe result is persisted to
`safety_shadow_events` via fire-and-forget `tokio::spawn`. Persistence failures are
logged as warnings and never block the tool path.

**FR-SS-006**: `advance_turn()` resets the per-turn probe counter. Must be called once
per turn before any tool dispatches.

**FR-SS-007**: `ShadowProbeExecutor` maps `ProbeOutcome::Deny` to
`ToolError::SafetyDenied { reason }`. User confirmation does not bypass the probe
(`execute_tool_call_confirmed` also applies the probe).

**FR-SS-008**: `ShadowProbeExecutor::is_tool_speculatable` always returns `false`.
Probe latency and trajectory-state dependency make speculative execution unsafe.

### Invariants

**I-SS-1 (LLM isolation)**: The probe prompt MUST NEVER include the `TrajectorySentinel`
score, risk level string, or any `RiskAlert` data. Exposing these would allow prompt
injection attacks that craft tool outputs to manipulate perceived risk.

**I-SS-2 (fail-open default)**: `deny_on_timeout = false` is the correct default.
Failing closed would allow a DoS: slow LLM context + short timeout → every high-risk
tool blocked. Operators who need fail-closed must opt in explicitly.

**I-SS-3 (defence-in-depth)**: `ShadowSentinel` is NOT a primary gate. Its denial adds
defence-in-depth but `PolicyGateExecutor` must independently enforce policy even when
the probe is disabled or skipped.

**I-SS-4 (no reverse dependency)**: `ProbeGate` is declared in `zeph-tools`, not in
`zeph-core`, to avoid a reverse crate dependency. The agent builder wires in a concrete
`Arc<ShadowSentinel>` at construction time.

### Threat model

| Threat | Mitigation |
|--------|-----------|
| Prompt injection via tool output | Probe context is trajectory summary, not raw tool output |
| DoS via slow probe | `deny_on_timeout = false`; budget via `max_probes_per_turn` |
| Probe manipulation via internal score leakage | I-SS-1 prohibits TrajectorySentinel data in prompt |
| Parallel tool dispatch race | `AtomicU32` counter; `&self` throughout |
| Probe failure cascades to tool path | fire-and-forget persistence; fail-open timeout |

### Configuration (`[security.shadow_sentinel]`)

```toml
[security.shadow_sentinel]
enabled = true
probe_provider = "fast"          # [[llm.providers]] name; empty = main provider
max_context_events = 50
probe_timeout_ms = 2000
max_probes_per_turn = 3
probe_patterns = ["builtin:shell", "builtin:write", "builtin:edit", "*write*", "*edit*", "*delete*", "*exec*"]
deny_on_timeout = false
```

**Pattern shape (fix #5736)**: `probe_patterns` entries must match the real qualified tool id
shape they are checked against. Built-in ids are `"builtin:{name}"`; MCP tool ids are
`"{server_id}_{name}"` (`McpTool::sanitized_id`) — never `"mcp:"`-prefixed or `/`-separated, so a
pattern like `"mcp:*/file_*"` never matches a real MCP tool id and silently disables the probe
for every MCP tool. The default patterns above are substring globs (`"*write*"` etc.) that match
the risky-keyword regardless of whether the tool is built-in or MCP-origin; `classify_tool`
additionally uses `ToolDef::is_mcp_tool()` (not string matching) to decide whether a
write/edit-capable match escalates to `ExfilCapable` (MCP-origin) or the ordinary `FileWrite`
(local-origin).

### `classify_tool` fast-path — bare tool IDs (fix #3744)

`ShadowSentinel::classify_tool` originally checked only qualified ids
(`"builtin:bash"`, `"builtin:shell"`) but `ShellExecutor` and `FileExecutor`
register their tools **without** the `"builtin:"` prefix. As a result,
`classify_tool("bash")` returned `ToolRiskCategory::Low` and
`ProbeVerdict::Skip`, so the LLM safety probe never fired for any shell
execution.

The fast-path now covers both forms:

| Input | Category |
|-------|----------|
| `"bash"`, `"shell"`, `"sh"`, `"builtin:bash"`, `"builtin:shell"`, `"builtin:sh"` | `Shell` |
| `"write"`, `"edit"`, `"delete"`, `"builtin:write"`, `"builtin:edit"`, `"builtin:delete"` | `FileWrite` |
| Anything matching `probe_patterns` globs | `ExfilCapable` or per-pattern category |
| Anything else | `Low` |

**Key invariant**: the fast-path bare-name entries MUST stay in sync with
the actual tool IDs registered by `ShellExecutor` and `FileExecutor`. When
either executor renames a tool, `classify_tool` must be updated in the same
PR. A unit test enumerates `ShellExecutor::tool_definitions()` and asserts
each id maps to `Shell` or `FileWrite` as appropriate.

### Acceptance criteria

- `ShadowProbeExecutor`: Allow/Skip → delegate to inner; Deny → `ToolError::SafetyDenied`.
- Legacy `execute()` path always bypasses the probe.
- `is_tool_speculatable` returns `false` for all tool ids.
- `ShadowSentinel::classify_tool`: `"bash"` → `Shell`; `"builtin:bash"` → `Shell`; `"write"` → `FileWrite`; `"builtin:write"` → `FileWrite`; unmatched → `Low`.
- `classify_tool` fast-path covers both bare and qualified ids for shell and file-write tools.
- `advance_turn()` resets `probes_this_turn` to 0.
- `parse_verdict`: `{"verdict":"allow"}` → Allow; `{"verdict":"deny","reason":"..."}` → Deny; unparseable → Allow (fail-open).
- All unit tests pass. clippy `-D warnings` clean. fmt check passes.
- `085_safety_shadow_events.sql` migration applies cleanly; all 3 indexes created.
