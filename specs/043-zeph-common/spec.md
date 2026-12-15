---
aliases:
  - Shared Primitives
  - Common Utilities
  - Security Primitives
tags:
  - sdd
  - spec
  - common
  - primitives
  - security
created: 2026-04-13
status: approved
related:
  - "[[MOC-specs]]"
  - "[[constitution]]"
  - "[[001-system-invariants/spec]]"
  - "[[010-security/spec]]"
  - "[[038-vault/spec]]"
---

# Spec: Shared Primitives (`zeph-common`)

> [!info]
> Pure utility functions, security primitives, and strongly-typed identifiers shared by
> multiple `zeph-*` crates. Has no `zeph-*` dependencies; it is the lowest layer in the
> workspace dependency DAG.

## 1. Overview

### Problem Statement

Multiple crates in the workspace needed the same utility functions (text manipulation,
network helpers, hash utilities), security primitives (`Secret` with zeroize-on-drop,
trust levels, sanitization helpers), and strongly-typed identifiers (`ToolName`, `ToolCallId`, `SessionId`,
`ToolDefinition`). Without a shared crate, these were duplicated or forced awkward
dependencies through higher-level crates.

### Goal

Provide a single foundation crate (`zeph-common`) that all other `zeph-*` crates may
depend on for shared types and utilities. The crate must remain free of `zeph-*` peer
dependencies to avoid cycles in the dependency DAG.

### Out of Scope

- Business logic (agent loop, LLM calls, memory operations)
- Configuration parsing (owned by `zeph-config`)
- Vault key storage and encryption (owned by `zeph-vault`)
- Database access

---

## 2. User Stories

### US-001: Secret Handling

AS A any `zeph-*` crate handling user credentials or API keys
I WANT a `Secret<T>` wrapper that redacts output in logs and zeroes memory on drop
SO THAT secrets never appear in debug output and are not retained in memory after use.

**Acceptance criteria:**

```
GIVEN a Secret wrapping a string value
WHEN Debug or Display is formatted
THEN the output is "[REDACTED]" not the actual value

GIVEN a Secret that goes out of scope
WHEN the drop runs
THEN the inner memory is overwritten via zeroize
```

### US-002: Strongly-Typed Tool Names

AS A tool registry or LLM response parser
I WANT a `ToolName` newtype backed by `Arc<str>`
SO THAT cloning is O(1) and accidental `String` conversion is prevented at compile time.

**Acceptance criteria:**

```
GIVEN a ToolName("shell")
WHEN it is cloned N times
THEN all clones share the same Arc allocation (O(1) clone cost)

GIVEN a ToolName
WHEN serialized to JSON
THEN the output is a plain string (serde transparent)
```

### US-003: Session Identity

AS A channel adapter or memory store
I WANT a `SessionId` newtype wrapping UUIDs
SO THAT session identifiers are type-safe and cannot be confused with tool names or other IDs.

**Acceptance criteria:**

```
GIVEN a SessionId
WHEN compared to another SessionId for the same session
THEN equality holds

GIVEN a SessionId generated via SessionId::new()
THEN it is globally unique (UUID v4)
```

### US-004: Text and Hash Utilities

AS A sanitizer or context builder
I WANT utility functions for text truncation, Unicode normalization, and BLAKE3 hashing
SO THAT each crate does not reimplement these operations with subtle differences.

**Acceptance criteria:**

```
GIVEN the same input string
WHEN hash::blake3_hex() is called multiple times
THEN the same hex string is returned (deterministic)
```

---

## 3. Functional Requirements

| ID | Requirement | Priority |
|----|------------|----------|
| FR-001 | WHEN `Secret::new()` is called THEN the system SHALL wrap the value in `Zeroizing<String>` so memory is overwritten on drop | must |
| FR-002 | WHEN `Secret` is formatted via `Debug` or `Display` THEN the system SHALL output `"[REDACTED]"` | must |
| FR-003 | WHEN `ToolName::new()` is called THEN the system SHALL store the string in an `Arc<str>` for O(1) clones | must |
| FR-004 | WHEN `ToolName` is serialized THEN the system SHALL use `#[serde(transparent)]` producing a plain JSON string | must |
| FR-005 | WHEN `SessionId::new()` is called THEN the system SHALL generate a UUID v4 | must |
| FR-006 | WHEN `hash::blake3_hex()` is called with the same input THEN the system SHALL return the same output (deterministic) | must |
| FR-007 | WHEN the `treesitter` feature is enabled THEN the system SHALL expose tree-sitter query constants and language helpers | should |
| FR-008 | WHEN `policy::PolicyLlmClient` is used THEN the system SHALL provide a minimal LLM interface for policy checks that does not depend on `zeph-llm` | must |
| FR-009 | WHEN `trust_level::SkillTrustLevel` is evaluated THEN the system SHALL express the Untrusted/Provisional/Trusted trust gradient | must |
| FR-010 | WHEN `sanitize` utilities are called THEN the system SHALL provide content sanitization helpers usable by any crate without depending on `zeph-sanitizer` | should |
| FR-011 | WHEN `BlockingSpawner::spawn_blocking_named` is called THEN the system SHALL dispatch the closure to the OS blocking thread pool with the given `Arc<str>` task name | must |
| FR-012 | WHEN the `http` feature is enabled THEN `http::read_capped` / `http::read_prefix` SHALL bound a `reqwest::Response` body by a `BodyLimit(NonZeroUsize)`: `Content-Length` above the limit is rejected before any body byte is read, otherwise the read aborts at the first chunk crossing the limit (`BodyReadError::TooLarge`); `read_prefix` never fails (#7041) | must |
| FR-013 | WHEN `BodyLimit::from_const` is evaluated in a const context THEN it SHALL yield a `BodyLimit` for a non-zero byte count and fail compilation for zero (PR #7078) | must |
| FR-014 | `types::McpServerId` SHALL be an `Arc<str>` identity newtype without `Default` or validation, used wherever an MCP server identity crosses a crate boundary (`ToolResultSource::Mcp`, `DataFlowViolation::SensitivityTrustMismatch`, MCP registries; PR #7078) | must |
| FR-015 | `native_tools::WebEgressTool` SHALL be the single source of the native web-egress tool ids (`web_scrape`, `fetch`, `web_search`) with `is_web_egress_tool` / `is_web_egress_output` predicates (PR #7140, see [[006-tools/spec]]) | must |
| FR-016 | `task_supervisor::AbortOnDrop<R>` SHALL wrap a `BlockingHandle<R>` and abort the supervised task when dropped; `unique_session_scope(session_id)` SHALL return `{session_id}.{instance}` unique within the process (PR #7148) | must |
| FR-017 | `secret_redact::sanitize_upstream_text(text, max_chars)` SHALL map whitespace controls to a space, mark ECMA-48 sequences (CSI with `ESC [` or `\u{9b}`, nF such as `ESC ( B`, Fe/Fp/Fs, and OSC/DCS/SOS/PM/APC strings including payload) and the other control and bypass codepoints as a separator, scrub secret shapes, drop the tail a shape left behind a separator, delete the separators, scrub again and cap at `max_chars` characters, so no shape adjacent to or split by a control character survives; whitespace controls and U+2028/U+2029 act as line breaks that render as a space; a line-break run is deleted instead only where the word before and up to 4 following line segments form a shape once glued and the glue keeps every redaction the pieces get alone (never un-redacts a shape ending at the break; only token-like words of at least 16 combined characters are probed, at most 256 probes of 512 characters per side; an indented continuation is not glued); an escape sequence keeps the characters after its introducer when that makes the following 512 characters redact more than eating them does, so a sequence directly before a secret never swallows its first character; a CSI without parameters consumes only the finals `H J K m s u`; escape probing has its own 256-probe budget and keeps the characters after the introducer once it is spent, and escapes or separators at the end of a line do not stop the next line from being joined; a line break is probed for glue only when a secret-shape anchor (a literal prefix or marker such as `sk-`, `ghs_`, `ASIA`, `eyJ`, `Authorization: Bearer`, an AWS secret/session marker; one anchor per redaction shape, kept in a private `SecretShape` registry) lies within 8192 bytes before the break or inside the candidate words after it, so text without an anchor is never glued, costs one regex scan and never spends the probe budget (#7184); a marker-anchored value (Bearer, AWS secret/session key) may start on the line after its marker and wrap further, because the probe context is the preceding output tail with earlier line breaks included, extended back to the oldest anchor within 8192 bytes instead of a fixed 512-character tail (#7185, #7204); contract: glue probes are budgeted (256 per anchor plus a 256 KiB cap (`MAX_GLUE_WORK_BYTES`) on total scanned context, replacing the former global 256), so anchor-dense text can still exhaust a budget, after which later breaks render as spaces and a secret split after that point can survive; an anchor farther than 8192 bytes before the break is not seen, so shapes longer than 8192 bytes are not reassembled; known limitation (decoy starvation): the budget and the probe context are tied to the oldest anchor within the 8192-byte window, so a false anchor followed by 256 or more lines, or several long keys in one window (for example 4 keys of 1200 characters), can exhaust the budget and the tail of the next key can leak; glue is fail-safe and can over-redact (a complete one-line `Authorization: Bearer x` followed by token-like lines may lose up to the next several lines, pinned by a test) but no secret leaks through this path; anchors are searched in the text with line breaks removed, so an anchor cut by a break is found too; this can open a few more probes, still within the probe budgets; used for provider error text (`zeph-llm`) and the skill miner GitHub error body (#7145) | must |
| FR-018 | `money::Cents` and `money::CentsPer1k` SHALL be the unit-bearing money newtypes over `f64` (`#[serde(transparent)]`, so config, database and wire encodings are unchanged): `Cents` is an amount in US cents (`ZERO`, `new`, `as_f64`, `usd`, `saturating_sub`, `Add`, `AddAssign`; `Display` prints dollars with 4 decimals unless a precision is given; no range is enforced, a non-finite value is accepted), `CentsPer1k` is a per-1000-token rate (`cost(tokens) -> Cents`). Cost, pricing, budget and usage code passes these types instead of bare `f64` (#7176, #7192) | must |
| FR-019 | `llm_response::strip_code_fence(raw) -> &str` SHALL be the single shared Markdown-fence unwrapper for LLM output parsers: the result is trimmed and borrows from `raw`; input without a leading fence is returned trimmed; after the opening fence an optional tag of `[A-Za-z0-9_.+-]` is read, a `{` or `[` right after it starts the payload, otherwise a multi-line input treats the first line as the info string and a single line takes everything after the fence; the closing fence is the last run of three backticks followed only by blanks to the end of its line and anything after it is dropped (a missing closer takes the rest, CRLF is tolerated); tilde fences are not detected and a four-backtick fence is read as three backticks. It replaced eight divergent copies in `zeph-llm`, `zeph-memory`, `zeph-skills` and `zeph-core` (#7175, #7192) | must |

---

## 4. Non-Functional Requirements

| ID | Category | Requirement |
|----|----------|-------------|
| NFR-001 | Isolation | `zeph-common` must have zero `zeph-*` peer dependencies |
| NFR-002 | Security | `Secret` must use `Zeroizing<String>` from the `zeroize` crate; Clone must not be derived |
| NFR-003 | Performance | `ToolName::clone()` must be O(1) via `Arc<str>` |
| NFR-004 | Correctness | `ToolName` must not implement `Deref<Target=str>` to prevent `.to_owned()` footgun |
| NFR-005 | Safety | No `unsafe` code |
| NFR-006 | Minimalism | This crate must not grow into a utility dumping ground; new additions require justification |

---

## 5. Data Model

| Entity | Description | Key Attributes |
|--------|-------------|----------------|
| `Secret` | Redacted, zeroized secret wrapper | `Zeroizing<String>` inner; no `Clone`; `expose() -> &str` |
| `ToolName` | Strongly-typed tool name label | `Arc<str>` inner; `as_str()`, `PartialEq<str>` |
| `ToolCallId` | Opaque provider-assigned tool-call id (model/history side, `SessionEvent` ids) | `Arc<str>` inner; `#[serde(transparent)]`, wire bytes identical to `String` |
| `ToolExecutionId` | Agent-generated UUID correlating one tool execution across the tool-execution, channel and TUI/ACP event layers (#6964) | `Arc<str>` inner; `generate()`; no `Default`, no `From<&str>`/`From<String>`; `new(..)` rejects empty input (ACP/TUI boundaries and tests); `#[serde(transparent)]`. ACP `parent_tool_use_id` is unvalidated peer input and stays `Option<String>` |
| `SessionId` | Strongly-typed session identifier | UUID v4; `new()`, `Display` |
| `ToolDefinition` | Shared tool schema struct | Name, description, JSON schema blob |
| `SkillTrustLevel` | Trust gradient for skills | Enum: `Untrusted`, `Provisional`, `Trusted` |
| `PolicyLlmClient` | Minimal LLM interface for policy | Trait for content-policy checking without `zeph-llm` dependency |
| `PolicyMessage` | Message for policy evaluation | Role + content |
| `PolicyRole` | Role in policy context | `User`, `Assistant` |
| `money::Cents` / `money::CentsPer1k` | Money amount in US cents and per-1000-token rate (see FR-018) | `f64` inner, `#[serde(transparent)]`; `usd()`, `saturating_sub`, `CentsPer1k::cost(tokens)` |
| `BlockingSpawner` | Trait for dispatching blocking tasks by name | `spawn_blocking_named(name: Arc<str>, f: Box<dyn FnOnce() + Send + 'static>)` |
| `http::BodyLimit` / `http::BodyReadError` | Non-zero byte cap for a response body and its closed error enum (`TooLarge { limit }`, `Transport`); feature `http` (optional `reqwest`) | `BodyLimit::new(usize) -> Option<_>`, `from_non_zero`, `get`; `read_capped`, `read_prefix` |

---

## 6. Edge Cases and Error Handling

| Scenario | Expected Behavior |
|----------|-------------------|
| Empty string passed to `Secret::new()` | Allowed; `expose()` returns `""` |
| `ToolName` constructed from empty string | Allowed; represents a degenerate tool name (validation is caller's responsibility) |
| `blake3_hex()` called with empty input | Returns deterministic BLAKE3 hash of empty bytes |
| `treesitter` feature disabled | Module is excluded from compilation; no dead-code warnings |
| `BlockingSpawner::spawn_blocking_named` with `Arc<str>` name | Name is forwarded to the implementation; no heap leak per call |

---

## 7. Success Criteria

| ID | Metric | Target |
|----|--------|--------|
| SC-001 | Compile isolation | `cargo check -p zeph-common` succeeds with no `zeph-*` in dependency graph |
| SC-002 | Secret zeroization | Unit test confirms `Secret` does not implement `Clone` (compile_fail doctest) |
| SC-003 | ToolName O(1) clone | Unit test or doctest verifies `Arc` semantics |

---

## 8. Agent Boundaries

### Always (without asking)
- Run `cargo nextest run -p zeph-common` after changes
- Keep the crate free of `zeph-*` peer dependencies

### Ask First
- Adding new public types (affects all dependent crates)
- Enabling new features in `Cargo.toml`
- Removing or renaming public items (breaking change before v1.0)

### Never
- Add a dependency on any `zeph-*` crate
- Derive `Clone` on `Secret`
- Use `unsafe` blocks
- Buffer a remote HTTP response body with `resp.bytes()` / `resp.text()` before a size check; use `http::read_capped` or `http::read_prefix`
- Use `&'static str` or `Box::leak` for task names — always `Arc<str>`
- Add another code-fence stripper to an LLM output parser; call `llm_response::strip_code_fence` (#7175)
- Pass a money amount or per-token rate as a bare `f64`; use `Cents` / `CentsPer1k` (#7176)

---

## 9. Open Questions

None.

---

## 10. See Also

- [[constitution]] — project principles
- [[001-system-invariants/spec]] — system-wide invariants
- [[010-security/spec]] — security model that `zeph-common` primitives enforce
- [[038-vault/spec]] — vault crate that uses `Secret` from this crate
- [[039-background-task-supervisor/spec]] — `TaskSupervisor` implements `BlockingSpawner`
- [[017-index/spec]] — `CodeIndexer` consumes `BlockingSpawner` via `with_spawner()`
- [[MOC-specs]] — all specifications
