---
aliases:
  - Security
  - Content Isolation
  - Injection Defense
  - Cross-Cutting Security
tags:
  - sdd
  - spec
  - security
  - defense
  - contract
created: 2026-04-08
status: approved
related:
  - "[[MOC-specs]]"
  - "[[001-system-invariants/spec]]"
  - "[[025-classifiers/spec]]"
  - "[[008-mcp/spec]]"
  - "[[010-7-shadow-memory-guardrail]]"
  - "[[014-a2a/spec]]"
---

# Spec: Security (Parent Index)

> [!info]
> Vault secret management, shell sandbox, content isolation, SSRF protection,
> IPI defense, PII NER circuit breaker, MCP confused-deputy boundary enforcement.

## Overview

This is the **parent specification** for the cross-cutting security subsystem. For detailed information on
specific areas, refer to the child specs below.

---

## Child Specifications

| Spec | Topic | Purpose |
|------|-------|---------|
| [[010-1-vault]] | Secret Management | Age encryption, credential resolution, vault access control |
| [[010-2-injection-defense]] | IPI Defense | Regex + DeBERTa detection, AlignSentinel scoring, PII NER redaction |
| [[010-3-authorization]] | Access Control | Capability-based RBAC, shell sandbox, SSRF protection |
| [[010-4-audit]] | Audit Trail | Immutable logging, correlation analysis, environment scrubbing |
| [[010-5-egress-logging]] | Egress Logging | `EgressEvent` per outbound HTTP call, correlation_id, bounded telemetry |
| [[010-6-vigil-intent-anchoring]] | Verify-Before-Commit | Pre-sanitizer regex tripwire with Block/Sanitize + per-turn intent |
| [[010-7-shadow-memory-guardrail]] | Multi-Turn Threat Detection | MAGE shadow memory (goal hijacking) + SafeHarbor guardrail tree (adaptive rules) |
| [[050-security-capability-governance/spec]] | Capability Governance | Tool scoping, trajectory sentinel, CapSeal vault-broker sketch (#3563, #3569, #3570) |

---

## Sources

### External
- **OWASP AI Agent Security Cheat Sheet** (2026): https://cheatsheetseries.owasp.org/cheatsheets/AI_Agent_Security_Cheat_Sheet.html
- **Prompt Injection Defenses** (Anthropic, 2025) — spotlighting, context sandboxing, dual-LLM (QuarantinedSummarizer): https://www.anthropic.com/research/prompt-injection-defenses
- **How Microsoft Defends Against Indirect Prompt Injection** (MSRC, 2025) — TrustLevel/ContentSource model: https://www.microsoft.com/en-us/msrc/blog/2025/07/how-microsoft-defends-against-indirect-prompt-injection-attacks
- **Indirect Prompt Injection Survey** (2025): https://arxiv.org/html/2506.08837v1
- **Log-To-Leak: Prompt Injection via MCP** (2025) — tool description sanitization at registration: https://openreview.net/forum?id=UVgbFuXPaO
- **Policy Compiler for Secure Agentic Systems** (Feb 2026) — PolicyEnforcer, PermissionPolicy design: https://arxiv.org/html/2602.16708v2
- **Llama Guard** (Meta AI, 2023) — GuardrailFilter classifier prompt, SAFE/UNSAFE prefix: https://arxiv.org/abs/2312.06674

### Internal
| File | Contents |
|---|---|
| `crates/zeph-vault/src/{lib.rs,age.rs,env.rs}` | `VaultProvider` trait, age/env backends |
| `crates/zeph-config/src/security.rs` | `SecurityConfig` |
| `crates/zeph-tools/src/filter/security.rs` | Regex security pattern bank (free functions: `compile_extra_patterns`, `extract_security_lines`, `append_security_warnings`) |
| `crates/zeph-gateway/src/transport/auth.rs` | BLAKE3 + `ct_eq` bearer auth |
| `crates/zeph-acp/src/transport/auth.rs` | ACP bearer token auth |
| `crates/zeph-acp/src/fs.rs` | `resolve_resource_link`, SSRF/path checks |
| `crates/zeph-a2a/src/client.rs` | A2A SSRF protection, TLS enforcement |
| `crates/zeph-mcp/src/oauth.rs` | `validate_oauth_metadata_urls()` — SSRF on OAuth endpoints |
| `crates/zeph-core/src/bootstrap/oauth.rs` | `VaultCredentialStore` — OAuth token persistence |

---

Multiple crates — security is cross-cutting.

## Vault (Secret Management)

`crates/zeph-vault/` — backend abstraction for secrets:

| Backend | Activation |
|---|---|
| `age` | `vault.backend = "age"` (default, recommended) |
| `env` | `vault.backend = "env"` — reads `ZEPH_*` env vars |

- Secrets are resolved into `ResolvedSecrets` at startup — API keys never stored inline in TOML
- All secret values implement `Zeroize` — zeroed on drop
- Vault operations are the only place where secret plaintext exists in memory

## Bearer Token Auth (Gateway / ACP)

- BLAKE3 hash of the token + `ConstantTimeEq` (subtle crate) comparison
- No string comparison with `==` — always constant-time
- Token is never logged or included in error messages

## Shell Sandbox

- Blocklist check (`find_blocked_command()`) runs **unconditionally before** `PermissionPolicy`
- Blocked: process substitution `$(...)`, here-strings `<<<`, dangerous builtins (`rm -rf`, `mkfs`, etc.)
- Bypass attempts: passing blocked patterns as arguments is also caught

## File Permission Hardening (`fs_secure`)

Issue #3132. All sensitive files written by Zeph — vault ciphertext, audit JSONL, debug dumps, router state, transcript sidecars — are created with owner-read/write-only permissions (`0o600`) on Unix via the `zeph_common::fs_secure` module.

### `fs_secure` API

| Function | Description |
|----------|-------------|
| `open_private_truncate(path)` | Create/truncate with 0o600 mode |
| `write_private(path, data)` | One-shot write with 0o600 mode |
| `atomic_write_private(path, data)` | Write to `.tmp` then rename (atomic on POSIX) |

On non-Unix (Windows), helpers fall back to plain `OpenOptions` — Windows uses ACLs. The atomic rename on Windows is NOT atomic (`std::fs::rename` fails if destination exists on some Windows versions).

### Residual Risks (documented)

- `.tmp` suffix in `atomic_write_private` is a symlink-race target in shared directories. Callers in untrusted directories must use `tempfile::NamedTempFile::persist` instead.
- SQLite WAL/SHM sidecars (`.db-wal`, `.db-shm`) inherit the process umask — not fixable without upstream sqlx support.

### Key Invariants

- All sensitive file creation paths must use `fs_secure` helpers — NEVER create vault, audit, or debug files with `std::fs::OpenOptions` directly
- `0o600` is the maximum permission — NEVER create sensitive files with group/other read bits
- `atomic_write_private` is the preferred write path for vault ciphertext — it guarantees partial-write safety on POSIX

---

## Seatbelt Deny-First Rules for Secret Paths

Issue #3103 / #3115. On macOS, the Workspace Seatbelt sandbox profile now includes deny-first rules for well-known secret paths, added before the broad `(allow file-read*)` rule.

### Denied Paths (deny-first)

```
~/.ssh/id_*
~/.ssh/id_ed25519
~/.ssh/id_rsa
~/.aws/credentials
~/.config/gh/hosts.yml
~/Library/Keychains/
```

For symlinked secret paths (e.g., `~/.aws/credentials` → a real path in `/private/var/…`), deny rules are emitted for **both** the canonical real path and the symlink target to prevent traversal bypasses.

### Key Invariants

- Deny rules are appended BEFORE the broad `(allow file-read*)` rule in the Seatbelt profile — order matters; deny-first is not default Seatbelt behavior
- Both the symlink and its canonical target must be denied for symlinked paths
- Seatbelt workspace profile (`--init wizard` and `--migrate-config`) must include these rules

### Threat Model After #3077

The Workspace Seatbelt profile grants **unconditional read access** to the entire
filesystem via `(allow file-read*)`. This is the minimum set needed for bash and
macOS binaries to load dylibs from the DYLD shared cache. Consequences:

- User-scoped secrets (`~/.ssh/id_*`, `~/.aws/credentials`, `~/.config/gh/hosts.yml`,
  `~/Library/Keychains/*`) are readable by any `bash -c …` the agent emits.
- The profile now protects only **writes** (scoped to `allow_write`), **network**
  (denied unless `NetworkAllowAll`), and **execution** (still `(deny default)`
  for exec primitives beyond `process-exec*` on the child itself).

Callers relying on the sandbox for read-secret protection must adopt the
`tools.file.deny_read` glob list (#2525) and/or the pre-execution verifier. A
deny-first Seatbelt rule for well-known secret prefixes is tracked in the
follow-up issue filed with the #3077 PR.

## Untrusted Content Isolation

`ContentSanitizer` pipeline (when guardrail feature enabled):

1. **ContentSanitizer**: strips/escapes injection patterns from external content
2. **Source boundaries**: wraps external content in `<!-- external: {source} -->` markers
3. **QuarantinedSummarizer**: uses Dual LLM approach — one LLM processes untrusted content, another summarizes into trusted context
4. **ExfiltrationGuard**: blocks markdown image URLs, suspicious tool URLs, unauthorized memory writes from untrusted content

## Policy Enforcer (runtime-gated: `[tools.policy] enabled`)

- Configurable allow/deny rules for tool calls
- Rules evaluated before tool execution
- Violations logged to audit trail

## `unsafe_code = "deny"` Workspace-Wide

- `unsafe_code = "deny"` is set workspace-wide and enforced by the compiler
- The only exceptions are the scoped `#[expect(unsafe_code, reason = "...")]` sites listed in the registry below (since the reasoned-suppression rollout, #7150, no `#[allow(...)]` attribute remains in the workspace), each with a `// SAFETY:` comment on every `unsafe` block
- Every new unsafe site requires a registry row plus an explicit architectural decision, and is allowed only where no maintained safe crate covers the API
- Categories (a)-(d) are descriptive labels of the registered sites, not blanket permissions; a site not named in the registry is non-compliant
- Inventory: `rg -n -U 'expect\(\s*unsafe_code' src crates`
- Channel::send_diff was removed (#6973); no sanctioned Channel signature changes remain from #6964.

### Unsafe registry

| Category | Site | Reason |
|----------|------|--------|
| (a) Platform FFI module | `zeph_common::fs_secure::windows` (`#[cfg(windows)]`, windows-sys) | Owner-only DACL applied at file/dir creation (`CreateFileW`/`CreateDirectoryW`) and to existing directories via `SetSecurityInfo` in `restrict_dir_to_owner`; no maintained safe crate covers it (#6929) |
| (b) Model-weight mmap | `zeph_llm::classifier::candle` (`candle.rs:222`, `load_inner`) | mmap of safetensors |
| (b) Model-weight mmap | `zeph_llm::candle_whisper` (`candle_whisper.rs:52`) | mmap of safetensors |
| (b) Model-weight mmap | `zeph_llm::candle_provider::embed` (`embed.rs:37`) | mmap of safetensors |
| (b) Model-weight mmap | `zeph_llm::classifier::ner` (`ner.rs:369`) | mmap of safetensors |
| (b) Model-weight mmap | `zeph_llm::classifier::three_class` (`three_class.rs:261`) | mmap of safetensors |
| (c) Test-only env mutation | `std::env::set_var`/`remove_var` in tests (edition 2024), each serialized or process-isolated by nextest: zeph-tools `shell/tests.rs`, zeph-tui `theme/color_mode.rs`, zeph-vault `lib.rs`, zeph-acp `client/tests.rs`, and in the binary `src/bootstrap/tests.rs`, `src/commands/{durable,registry_client,scheduler_daemon,skill,vault}.rs` (test modules), `src/execution_mode.rs` (test), `src/init/durable.rs` (test guard), `src/url_scheme/register.rs` (`linux` test module) | Process env mutation is `unsafe` in edition 2024; no new file may be added |
| (d) Profiling allocator | `src/main.rs` `alloc_counter` and `#[global_allocator]` (`main.rs:14,103`, feature `profiling-alloc` only) | `GlobalAlloc` impl that forwards every call to `System` with the caller's `Layout` unchanged and only counts per thread; a global allocator has no safe API |
| (d) Process env marker | `src/main.rs` `guard_url_open_depth`: `std::env::set_var("ZEPH_URL_OPEN_DEPTH")` for `zeph url-open` only | Runs on the main thread before `zeph-main` and the tokio runtime are spawned, so no other thread can race on the environment; the marker must be inherited by child processes of the dispatch. Architectural decision #7025 (replaces the former in-runtime `handle_url_open` site) |

## SSRF Protection

- HTTP requests validate target URL: private IP ranges (`10.x`, `172.16-31.x`, `192.168.x`, loopback) are blocked
- Redirect chain is validated — each redirect target is also checked against blocklist
- Applied to: WebScrapeExecutor, any HTTP client in tool executors
- **MCP OAuth** (`validate_oauth_metadata_urls()`): all endpoints discovered from OAuth metadata (token_endpoint, authorization_endpoint, registration_endpoint, revocation_endpoint, jwks_uri) are validated through `validate_url_ssrf()` before use — prevents attacker-controlled MCP server from redirecting token exchange to internal services

## Input Validation

- All user input at system boundaries (CLI args, config values, tool inputs) is validated
- Null bytes, path traversal (`../`), and symlink escapes are caught at load time
- Instruction file loading: canonical path must stay within project root

## Skill Trust: Default-On Integrity Re-Check on Promotion (#6087)

Promoting a skill to `Trusted`/`Verified` — the tier whose body is dispatched verbatim, without
sanitization — arms the per-invocation BLAKE3 integrity re-check (`requires_trust_check`) by
default, per `[skills.trust] require_integrity_check_on_promote` (default `true`). Prior to this,
the re-check could only be armed via an explicit `--require-check` flag (#6080), leaving the
attack the check exists for — a Trusted/Verified skill's `SKILL.md` tampered on disk after
promotion — unprotected by default. See `specs/005-skills/spec.md` §"Automatic Activation on
Promotion" for the full behavior spec and scope boundary (operator promotion only; self-learning
auto-promotion and reload trust-assignment are out of scope for this default).

## Key Invariants

- Secrets never flow through logging, error messages, or debug dumps (redaction applied)
- `ConstantTimeEq` is mandatory for all token/key comparisons — `==` is banned
- Blocklist check cannot be bypassed by `TrustLevel` or `PermissionPolicy`
- `ExfiltrationGuard` must run on all untrusted content before it can trigger memory writes or tool calls
- `unsafe_code = "deny"` is never lifted workspace-wide; scoped exceptions only, per the §unsafe registry
- Tool success/failure is read from the typed `ToolOutput.status`, never from output text; attacker-controlled output (`[error]`, `[stderr]`) cannot flip audit, anomaly or skill-outcome classification (`[[006-tools/spec]]`, #6986)
- The inline orchestration tool loop (`RunInline`) enforces the same pre-dispatch gates as the tier loop (exfiltration flagging, verifiers, channel allowlist, session quota), a per-invocation repeat window, the per-task tool allowlist and the content sanitizer (`[[009-orchestration/spec]]`, #6982)
- Sub-agent tool results are masked, credential-scrubbed (`CredentialScrub::Enabled` by default) and sanitized before entering history (`[[044-subagent-lifecycle/spec]]`, #6981)
- A2A client reads are size-bounded (see `[[014-a2a/spec]]`, #6984)

---

## IPI Defense: DeBERTa Soft-Signal, AlignSentinel, TurnCausalAnalyzer


Three-layer indirect prompt injection (IPI) defense stack — classifiers in
`crates/zeph-llm/src/classifier/` (`CandleClassifier`, `CandleThreeClassClassifier` for the
three-class `AlignSentinel` model), turn-level analysis in `crates/zeph-sanitizer/src/causal_ipi.rs`
(`TurnCausalAnalyzer`); there is no standalone `zeph-classifiers` crate:

### DeBERTa Soft-Signal

`CandleClassifier` (DeBERTa-based) produces a continuous injection probability score `[0.0, 1.0]` for each piece of external content. Scores above `soft_signal_threshold` are escalated to `AlignSentinel`; below are passed with a `DEBUG` note.

### AlignSentinel (3-Class)

`AlignSentinel` classifies content into three classes:
- `Clean` — safe content
- `Suspicious` — possible injection, warn but continue
- `Injection` — high-confidence injection, block

Hard threshold: scores above `hard_threshold` (default 0.85) are always classified as `Injection` regardless of AlignSentinel vote. Policy-blocked outputs are exempt from ML classification (skip ML on `policy_blocked` outputs).

### TurnCausalAnalyzer

`TurnCausalAnalyzer` checks for causal anomalies across turns: if a tool call in turn N produces a result that directly causes an unusual tool call in turn N+1 (based on semantic distance from expected call patterns), it is flagged as a potential injection-induced pivot.

### Config

```toml
[security.ipi]
enabled = false
soft_signal_threshold = 0.5
hard_threshold = 0.85
causal_analysis = false
```

### Key Invariants

- `policy_blocked` outputs must be skipped by ML classification — no double-processing
- Hard threshold bypass applies regardless of AlignSentinel vote — AlignSentinel is advisory when above hard threshold
- DeBERTa model uses Metal/CUDA device when available (`--features metal` on macOS)
- NEVER run IPI ML classifiers on agent-generated content — only on external/tool-sourced content

---

## PII NER Circuit Breaker

With the `classifiers` feature, `CandleNerClassifier` adds NER spans to the regex `PiiFilter` spans on tool output; the union is redacted, the content is not blocked. NER is attached only when `classifiers.enabled`, `classifiers.pii_enabled` (default `true`) and `security.pii_filter.enabled` are all `true`.

`pii_ner_circuit_breaker` consecutive timeouts disable NER for the session, and the regex filter continues alone.

### PII Allowlist

`classifiers.pii_ner_allowlist` lists texts the NER classifier never gets redacted. An entry matches a whole NER span, ignoring case. Matches of the regex filter are never dropped.

### Input Truncation

NER input is cut to `classifiers.pii_ner_max_bytes` bytes (default 8192) at a character boundary before inference.

### Config

```toml
[classifiers]
enabled = false
pii_enabled = true
pii_threshold = 0.75
pii_ner_max_bytes = 8192
pii_ner_circuit_breaker = 2
pii_ner_allowlist = ["Zeph", "Rust", "OpenAI", "Ollama", "Claude"]
```

### Key Invariants

- PII NER input must be truncated before model inference — never pass unbounded input
- `pii_ner_allowlist` entries are matched against NER span texts, not full content, and never drop a regex span
- `search_code` tool results must be reclassified as `ToolResult` for PII scanning (not `UserContent`)
- NEVER block agent-generated content on PII signal — only external/tool-sourced content

---

## Cross-Tool Injection Correlation and AgentRFC Protocol Audit


### Cross-Tool Injection Correlation

`CrossToolCorrelator` tracks injection signals across multiple tool calls within a turn. If two or more tool outputs within the same turn produce injection signals above threshold, the entire turn is escalated to `InjectionConfirmed` regardless of per-tool individual scores.

Correlation is bounded to the current turn — signals do not carry across turn boundaries.

### AgentRFC Protocol Audit

`AgentRfcAuditor` validates that A2A and ACP protocol messages conform to the AgentRFC security model. Specifically:
- Validates that capability grants in protocol messages do not exceed the declared agent capability set
- Detects confused-deputy patterns where an agent's capability is invoked on behalf of a less-trusted principal

### Key Invariants

- Cross-turn signal accumulation is NEVER performed **for injection-confirmation decisions** — `CrossToolCorrelator` correlation is within-turn only
- `CrossToolCorrelator` state is cleared at the start of each user turn
- AgentRFC audit failures are logged as `WARN` and escalated to the security event log — they do not hard-block the turn by default

### Scope of the Cross-Turn Prohibition (architectural decision, 2026-05-04)

The "cross-turn signal accumulation is NEVER performed" invariant applies specifically to **`CrossToolCorrelator`**, which makes hard injection-confirmation decisions (`InjectionConfirmed`). Letting injection signals leak across turn boundaries would let a single noisy turn poison every subsequent turn with `InjectionConfirmed` and is fundamentally incompatible with that decision's irreversible semantics.

It does **not** apply to **advisory cross-turn risk budgeting** as defined in [[050-security-capability-governance/spec]] (`TrajectorySentinel`). The sentinel is materially different along three axes that justify the carve-out:

1. **Decision class.** Advisory only — its output (`RiskLevel`) modulates `PolicyGate` decisions; it does not produce a separate confirmation verdict.
2. **Reversibility.** All sentinel signals decay multiplicatively each turn; a noisy turn cannot durably elevate risk. `CrossToolCorrelator`'s `InjectionConfirmed` is one-way.
3. **Scope of action.** Sentinel only escalates at thresholds set by config and only downgrades existing allows; it cannot synthesise new permissions or new verdicts.

Both subsystems coexist: `CrossToolCorrelator` continues to be cleared at every turn boundary, while `TrajectorySentinel` accumulates an independent, bounded, decaying score across turns. They share no state and are wired at different stack layers (correlator at sanitize, sentinel at gate).

---

## MCP→ACP Confused-Deputy Boundary Enforcement


When an MCP tool result triggers an ACP action (e.g., an MCP server result instructs the agent to perform an ACP capability call), a confused-deputy check validates that the MCP server's trust level is sufficient to authorize the requested ACP capability.

### Trust Level Mapping

| MCP Trust | Permitted ACP Capabilities |
|-----------|---------------------------|
| `trusted` | All declared ACP capabilities |
| `untrusted` | Read-only ACP capabilities only |
| `sandboxed` | No ACP capability invocation permitted |

### Key Invariants

- Sandboxed MCP servers MUST NOT trigger ACP capability calls — hard block
- Untrusted MCP servers may only trigger read-only ACP capabilities — write-path capabilities are blocked
- NEVER grant ACP capability based on MCP tool output content alone — trust level governs, not content
- Confused-deputy violations are recorded in the security audit log with full context

---

## SMCP Lifecycle and IBCT Tokens


### SMCP Lifecycle

`SmcpLifecycle` manages the secure MCP server lifecycle: server startup, capability negotiation, and shutdown are audited. Each server's lifecycle transitions are logged to `mcp_lifecycle_events` table.

### IBCT: Invocation-Bound Capability Tokens

IBCT (Invocation-Bound Capability Tokens, `crates/zeph-a2a/src/ibct.rs`, feature: `ibct`) are short-lived tokens that scope an A2A delegation request to a specific `task_id` + `endpoint`. See `014-a2a/spec.md` §"IBCT: Invocation-Bound Capability Tokens" for the authoritative wire-format description; this section covers the security posture only.

Signature: HMAC-SHA256 over `{key_id}|{task_id}|{endpoint}|{issued_at}|{expires_at}`, hex-encoded. The full token (`key_id`, `task_id`, `endpoint`, `issued_at`, `expires_at`, `signature`) is JSON-serialized, base64-encoded, and sent as a single opaque blob via the `X-Zeph-IBCT` header (feature: `ibct`).

Key rotation: `ibct_keys` is a `Vec<IbctKeyConfig>` of `{key_id, key_hex}` entries (inline hex-encoded keys, legacy path) allowing multiple active keys during rotation windows; `ibct_signing_key_vault_ref` resolves the vault-backed primary signing key and takes precedence over `ibct_keys[0]` when both are set.

**Enforcement (#6260, CWE-862 fix)**: `Ibct::verify` is wired into the server request path via `zeph_a2a::server::router::ibct_middleware`, layered inside the bearer-auth middleware. When `A2aServer` is constructed with a non-empty key set (`A2aServer::with_ibct_keys`, populated in `src/daemon.rs` from `[a2a] ibct_keys`/`ibct_signing_key_vault_ref`), every `/a2a` and `/a2a/stream` request must carry a valid header — missing/undecodable → `401`; present but failing verification (bad signature, expired, unknown key, or endpoint/task mismatch) → `403`. `A2aClient::with_ibct_key` issues and attaches the header on the client side, scoped to the **origin** of the target `endpoint` (path stripped — both routes share one server-side `AgentCard::url`) and the request's `task_id` (`params.id` for `tasks/get`/`tasks/cancel`, `params.message.taskId` for `message/send`/`message/stream`, empty-string sentinel for a not-yet-assigned task ID — see `014-a2a/spec.md` for the full `message/send` scoping caveat). An empty key set is a no-op — IBCT remains fully opt-in.

**Deployment status**: this closes the CWE-862 gap in the primitive (the code now genuinely enforces IBCT when configured), but no caller shipped in this repository calls `A2aClient::with_ibct_key` yet — `src/tui_remote.rs`'s `--connect` client does not. Enabling `ibct_keys` today protects nothing beyond rejecting unauthenticated/non-Zeph traffic on `/a2a`/`/a2a/stream`; it does not by itself close the issue's threat model (a compromised delegated subagent replaying a shared bearer token against a peer task) since no delegation client exists to attach the header. Treat `ibct_keys` as not-yet-ready-for-production-enablement until a delegation client wiring lands.

### Config

```toml
[a2a]
ibct_keys = [
  { key_id = "k1", key_hex = "68656c6c6f2d7365637265742d6b6579" },  # legacy: inline hex key
]
ibct_signing_key_vault_ref = "ZEPH_A2A_IBCT_KEY"  # vault-resolved primary key; takes precedence over ibct_keys[0]
ibct_ttl_secs = 300   # default; token time-to-live in seconds
```

### Key Invariants

- IBCT tokens are **NOT single-use** — `Ibct::verify` has no `invocation_id`/nonce dedup. A captured, still-valid token can be replayed against the same `task_id` + `endpoint` until it expires. This is a known limitation of the current implementation, not a documentation gap — do not assume single-use replay protection exists until this is implemented and this invariant is updated
- Token validity window is bounded — expired tokens are always rejected regardless of signature validity, with a `CLOCK_SKEW_GRACE_SECS` (30s) grace window applied on top of `ibct_ttl_secs`
- `key_id` rotation must maintain a grace window for in-flight requests during rotation — retired keys stay in `ibct_keys` until all tokens signed with them expire
- NEVER use IBCT for MCP calls — IBCT applies to A2A calls only (see `014-a2a/spec.md`)

---

## MCP Tool Input Schema Injection Scan


`sanitize_tools()` scans not only tool descriptions but also `input_schema` parameter descriptions for injection patterns. When an injection pattern is detected inside a tool parameter's `description` field, the parameter path and pattern name are recorded in `security_meta.flagged_parameters`.

### Behavior

- `flagged_parameters`: a list of `(property_path, pattern_name)` tuples populated for each `input_schema` property whose `description` matches an injection pattern
- The parameter description is sanitized (pattern replaced with `[sanitized]`) — the parameter itself is not removed
- `SanitizeResult.injection_count` increments for each flagged parameter description

### Key Invariants

- Input schema injection scan runs on every `sanitize_tools()` call — not only on suspicious servers
- Flagged parameter paths use dot notation (e.g., `properties.cmd`) for unambiguous identification
- NEVER remove a tool parameter on injection suspicion — sanitize the description and flag; the tool remains callable
- `security_meta.flagged_parameters` is set at registration time; subsequent calls do not re-scan unless the server re-registers

---

## Plugin Manifest Integrity (sha256)

Issue #3166. Each `.plugin.toml` is integrity-checked via a sha256 digest to prevent tampering between install and load time.

### Mechanism

1. At install time (`zeph plugin install`), sha256 of the installed `.plugin.toml` is computed and written to `<data_root>/.plugin-integrity.toml` — outside `plugins_dir` to prevent the plugin from overwriting its own recorded digest (TOCTOU prevention).
2. At startup and on every plugin overlay hot-reload, the digest is recomputed and compared against the stored value.
3. Manifests whose digest does not match are rejected: the plugin is skipped and recorded in `ResolvedOverlay::skipped_plugins`.

### Key Invariants

- `.plugin-integrity.toml` MUST reside outside `plugins_dir` — placing it inside would allow a plugin to tamper with its own digest entry
- Integrity check MUST run at both startup and hot-reload — not only at install time
- A digest mismatch is always a hard rejection; there is no "warn and continue" mode
- NEVER skip the integrity check when loading a plugin that was previously validated — the file may have been modified on disk between sessions

---

## Credential Env Var Scrubbing


`ShellExecutor` scrubs a blocklist of credential environment variables from the subprocess environment before spawning. The blocklist covers common credential patterns: `AWS_*`, `GITHUB_TOKEN`, `ZEPH_*`, `OPENAI_API_KEY`, etc.

MCP server stdio env is also filtered: the blocklist is extended for MCP child processes to prevent credential leakage via `getenv()` in tool implementations.

### Key Invariants

- Blocklist is applied unconditionally for shell and MCP stdio subprocesses — no opt-out
- Audit logger silent-drop bug fixed: every audit write failure must be logged, not silently ignored
- `ZEPH_*` env vars must never appear in subprocess environments — they contain vault-resolved secrets

---

## Deny-First Secret Paths (#3086)

### Mechanism

macOS Seatbelt profiles use **last-rule-wins** semantics. `generate_sb_profile` emits:

1. `(allow file-read*)` — global read grant (required for dyld/shared cache bootstrap).
2. `(deny file-read* (subpath ...))` / `(deny file-read* (literal ...))` — per-secret denies placed **after** the global allow, overriding it.
3. User-provided `allow_read` paths — placed **after** the deny block, re-allowing explicit operator opt-ins.

This pattern ensures the sandbox fails-closed for secrets while remaining open for system libraries.

### Secret Directories (`SECRET_DIRS` — `subpath` deny)

| Path | Rationale |
|------|-----------|
| `.ssh` | SSH keys and known_hosts |
| `.aws` | AWS credentials |
| `.azure` | Azure CLI tokens |
| `.gnupg` | GPG private keys |
| `.password-store` | pass(1) encrypted store |
| `.config/gh` | GitHub CLI token |
| `.config/op` | 1Password CLI session |
| `.config/gcloud` | GCloud ADC credentials |
| `.config/hub` | hub CLI GitHub token |
| `.config/glab-cli` | GitLab CLI token |
| `.config/lab` | lab CLI token |
| `.config/rclone` | rclone remote credentials |
| `.docker` | Docker config with registry auth |
| `.kube` | kubeconfig with cluster tokens |
| `.anthropic` | Anthropic CLI credentials |
| `.config/anthropic` | Anthropic SDK config |
| `.claude` | Claude Code config (vault, sessions) |
| `.config/claude` | Claude Code alt config path |
| `.codex` | OpenAI Codex config |
| `.config/codex` | OpenAI Codex alt config path |
| `.openai` | OpenAI CLI credentials |
| `.subversion/auth` | Subversion cached credentials |
| `Library/Keychains` | macOS Keychain database |
| `Library/Cookies` | Browser/app cookie stores |
| `Library/Application Support/sops` | sops age key material |
| `.config/zeph` | Zeph agent config and vault |

### Secret Files (`SECRET_FILES` — `literal` deny)

| Path | Rationale |
|------|-----------|
| `.git-credentials` | git credential helper store |
| `.gitconfig` | May contain credential helper config |
| `.config/git/credentials` | XDG git credentials |
| `.netrc` | FTP/HTTP basic-auth credentials |
| `.zsh_history` | Shell history (may contain secrets typed in-band) |
| `.bash_history` | Shell history |
| `.cargo/credentials.toml` | crates.io publish token |
| `.npmrc` | npm registry token |
| `.pypirc` | PyPI publish token |
| `.vault-token` | HashiCorp Vault login token |
| `Library/Application Support/sops/age/keys.txt` | sops age private key |

### Why `(param "HOME")` Is Not Used

`sandbox-exec` profiles in Zeph are written to a temp file and invoked programmatically — not via `sandbox-exec -D HOME=...` on the command line. Using `(param "HOME")` would require the caller to pass `-D HOME=<value>`, coupling `wrap()` to a different invocation path. Instead, `dirs::home_dir()` resolves the home directory at profile-generation time and embeds absolute paths directly.

### User-Override Semantics

Any path in `SandboxPolicy::allow_read` is appended **after** the deny-first block. Because Seatbelt uses last-rule-wins, these entries unconditionally re-enable read access for that subtree, giving callers an explicit opt-in escape hatch.

### Non-Goals

- No write protection (write access is governed by `allow_write` policy).
- No parent-process scope (Seatbelt rules apply only to the sandboxed child).
- No Mach-IPC keychain interception (Seatbelt `file-read*` does not cover Mach port access).
- No network exfiltration prevention (governed by `allow_network`/`NetworkAllowAll`).
- No `XDG_CONFIG_HOME` override awareness.

### Key Invariants

1. Deny rules are placed **after** `(allow file-read*)` and **before** `allow_read` overrides in all non-Off profiles.
2. Rules apply to **all** `SandboxProfile` variants except `Off`.
3. Profile generation **fails closed** when `dirs::home_dir()` returns `None` — a `SandboxError::Policy` is returned and the sandbox cannot be started.

---

## ShellDeobfuscator (#4246, #2417)

`ShellDeobfuscator` normalizes obfuscated shell command patterns before `PolicyGate` evaluation,
preventing bypass via encoding tricks.

### Normalized Patterns

- Hex escapes (`\x72\x6d` → `rm`)
- Octal escapes (`\162\155` → `rm`)
- Unicode escapes (`\u{72}\u{6d}` → `rm`)
- Subshell syntax (`$(echo rm)`, `` `echo rm` ``)
- Variable placeholders (`${CMD}`, indirect variable refs)

### Integration

Deobfuscation runs in `zeph-tools` before `PolicyGate::check()`. Original command is
preserved in the audit log; deobfuscated form is used for policy matching.

### Key Invariants

- Deobfuscation is applied to ALL shell commands regardless of trust level
- Original command is ALWAYS logged in the audit trail; deobfuscated form is used for policy only
- Deobfuscator must complete in < 1 ms on typical inputs — pure string transformation, no I/O

---

## RiskChainAccumulator (#4246, #3887)

Detects multi-step attack chains within a single turn by correlating consecutive tool
call risk signals.

### Attack Patterns Detected

| Pattern | Description |
|---------|-------------|
| `exfil_read_then_send` | File read followed by network egress in same turn |
| `cred_then_egress` | Credential access followed by network egress |
| `scope_escalation` | Consecutive permission-escalating tool calls |

### Integration

`RiskChainAccumulator::advance_turn()` (#6602) is called at `begin_turn()` via `SecurityState`
and accumulates signals from `ShellExecutor` and `NetworkEgress` risk classifications during the
tool loop. Signals are pushed to `RiskSignalQueue`. When a complete chain is detected, a
`SecurityEvent::RiskChain` is emitted before the offending tool is executed. `advance_turn()`
does NOT fully clear state — it prunes only calls older than a bounded window, configurable via
`[tools.shell] risk_chain_window_turns` (default `3` turns when unset — see
`DEFAULT_CROSS_TURN_WINDOW_TURNS` and the `zeph_tools::risk_chain` module docs for the rationale,
#6603), and recomputes the cumulative score from what remains, so a chain deliberately split
across turns (sensitive read in turn N, network egress in turn N+1) is still caught. Each
detection pushes its signal code once (deduped while the same chain stays live) to avoid flooding
`TrajectorySentinel` with duplicates from one logical attack.

### Key Invariants

- `RiskChainAccumulator` is scoped to one agent **session** (constructed once per
  session/connection, never shared across concurrent sessions via a common `Arc`) — a
  per-connection-shared instance lets one session's turn boundary wipe or cross-contaminate
  another session's chain state
- `advance_turn()` prunes calls older than the bounded cross-turn window — it never fully
  resets state, so a chain split across turns within the window is still detected; a call
  that ages out of the window no longer contributes to a later detection. The window is
  operator-configurable via `[tools.shell] risk_chain_window_turns` (default `3` turns); setting
  it to `0` disables cross-turn detection outright, reducing the accumulator to same-turn-only
  chain matching
- A `RiskChain` event blocks the triggering tool call — not just logs it
- NEVER accumulate signals from subagent tool calls into the parent session's chain accumulator

---

## SafeFix: Safer Command Suggestions (#4246)

`SafeFix` provides safer command alternatives when a tool call is blocked. The alternative
is included in the `ToolError::BlockedWithFix` variant and surfaced to the LLM as a hint.

Examples:
- `rm -rf /some/path` → `rm -rI /some/path` (interactive confirmation)
- `curl http://...` → `curl -sS --fail https://...` (HTTPS + fail-fast)

### Key Invariants

- `SafeFix` is advisory only — the LLM may ignore the suggestion
- `BlockedWithFix` is a separate variant from `ToolError::Blocked` — no existing match sites are broken
- NEVER surface `SafeFix` suggestions to the user (they are for the LLM context only)
