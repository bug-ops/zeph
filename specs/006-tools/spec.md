---
aliases:
  - Tool Execution
  - ToolExecutor
  - CompositeExecutor
tags:
  - sdd
  - spec
  - tools
  - execution
  - contract
created: 2026-04-08
status: approved
related:
  - "[[MOC-specs]]"
  - "[[001-system-invariants/spec#5. Tool Execution Contract]]"
  - "[[016-output-filtering/spec]]"
  - "[[010-security/spec]]"
---

# Spec: Tool Execution

> [!info]
> ToolExecutor trait, CompositeExecutor, TAFC, schema filter, result cache,
> dependency graph, transactional ShellExecutor, utility-guided dispatch gate.

## Sources

### External
- **OWASP AI Agent Security Cheat Sheet** (2026) — shell sandbox and tool policy design: https://cheatsheetseries.owasp.org/cheatsheets/AI_Agent_Security_Cheat_Sheet.html
- **Policy Compiler for Secure Agentic Systems** (Feb 2026) — PolicyEnforcer, PermissionPolicy: https://arxiv.org/html/2602.16708v2

### Internal
| File | Contents |
|---|---|
| `crates/zeph-tools/src/executor.rs` | `ToolExecutor` trait, `ErasedToolExecutor`, `ToolOutput` |
| `crates/zeph-tools/src/composite.rs` | `CompositeExecutor`, chain ordering |
| `crates/zeph-tools/src/filter/mod.rs` | `FilterPipeline`, `CommandMatcher`, `OutputFilterRegistry` |
| `crates/zeph-tools/src/filter/security.rs` | `SecurityPatterns`, 17 regex patterns |
| `crates/zeph-tools/src/filter/declarative/mod.rs` | Per-filter TOML config |

---

`crates/zeph-tools/` — tool registry, executors, audit, filtering.

## ToolExecutor Trait

```rust
trait ToolExecutor: Send + Sync {
    async fn execute_tool_call(&self, call: &ToolCall) -> Result<Option<ToolOutput>, ToolError>;
    async fn execute_tool_call_confirmed(&self, call: &ToolCall) -> Result<Option<ToolOutput>, ToolError>;
    fn tool_definitions(&self) -> Vec<ToolDef>;
    fn set_skill_env(&self, env: Option<HashMap<String, String>>);
    fn set_effective_trust(&self, level: TrustLevel);
    fn is_tool_retryable(&self, tool_id: &str) -> bool;
}
```

- `Option<ToolOutput>` return: `None` = this executor doesn't own the tool
- `execute_tool_call` = pre-approved path; `execute_tool_call_confirmed` = requires user approval
- Held in Agent as `Arc<dyn ErasedToolExecutor>` (type-erased for object safety)

## CompositeExecutor

Chains multiple executors; first `Some(...)` response wins:

```
CompositeExecutor [
    SkillExecutor,     // SKILL.md inline tools
    ShellExecutor,     // shell commands
    FileExecutor,      // file read/write/list
    WebScrapeExecutor, // URL fetch + markdown conversion
    McpExecutor,       // MCP server tools (if mcp feature)
    NativeExecutor,    // memory_search, memory_save, load_skill, scheduler
]
```

## Shell Executor Security

- **Blocklist check runs unconditionally** before `PermissionPolicy` evaluation — cannot be bypassed
- Blocked patterns: process substitution `$(...)`, here-strings `<<<`, dangerous builtins
- `TrustLevel`: `Untrusted` / `Provisional` / `Trusted` — affects which commands are auto-approved
- Working directory is sandboxed to project root (configurable)
- `ShellExecutor` holds a `ShellPolicyHandle` (`Arc<ArcSwap<ShellPolicy>>`) rather than a static blocked-commands list. On plugin overlay reload, `handle.rebuild()` swaps the policy atomically — no restart. See [[027-runtime-layer/spec#Hot-Reload Behavior]] for the reload contract.
- `find_blocked_command()` return type is `Option<String>` (owned) — not `Option<&str>`
- A confirmed `bash` call waives only the confirmation prompt, in the foreground and in the background. The blocklist, permission deny rules, path checks, sandbox and risk chain apply to it as to any call (#7421)

### One command construction for foreground and background

Both paths build the command in this order: program, arguments and null standard input; `Sandbox::wrap`; `env_clear` and the resolved environment (already filtered by `env_blocklist`, then by `Sandbox::admits_env_var`); the resolved working directory; output pipes; a new process group (Unix). `wrap` may discard anything set before it and owns standard input, so the order is fixed.

- A sandbox setup error ends the run as a launch failure. It never falls back to an unsandboxed run
- `Sandbox::wrap` returns a `SandboxGuard` that owns the files of that one command; the run keeps it until the child has ended. A backend keeps no per-command state of its own, so concurrent runs cannot affect each other
- Linux: the seccomp filter returns `EPERM` for each of its 16 listed syscalls (`ptrace`, `bpf`, `perf_event_open`, `mount`, `keyctl` and others), so debuggers and profilers do not work inside the sandbox
- Linux: the seccomp filter is the standard input of the spawned process. A `/bin/sh` launcher moves it to descriptor 3, opens `/dev/null` as standard input, runs `bwrap --seccomp 3` and passes its exit status on. Every value is a positional argument; nothing is interpolated into the script. A `dash` launcher drops inherited variables whose names are not valid shell identifiers
- Linux: the launcher stays the parent of `bwrap` and never `exec`s it. `--die-with-parent` follows the thread that started the parent, and a runtime thread may exit while the command still runs
- Linux: `bwrap` runs with `--new-session` and `--die-with-parent`. The command has no controlling terminal, and every process of the sandbox ends with `bwrap`. A sandboxed run that is stopped therefore gets no `SIGTERM` and no grace period
- Linux: the launcher and `bwrap` run outside the sandbox with the command's environment, so `LinuxSandbox` refuses `LD_*`, `GLIBC_TUNABLES`, `GCONV_PATH`, `LOCPATH`, `SHELLOPTS` and `BASHOPTS`. Sandboxed commands do not receive them, whether they come from the process environment, a skill, an execution environment or the call context

### Execution environments

- `[execution]` environments apply in every entry point that builds a local shell, `daemon` and `serve` included; all build it through `new_shell_executor` (`src/agent_setup.rs`). ACP sessions have no local shell ([[013-acp/spec]])
- Startup fails on a `default_env` that names no environment, and on an environment `cwd` that is missing or outside `[tools.shell] allowed_paths`
- `env_blocklist` also filters the active skill's env: a trusted execution context skips the final re-filter, so a blocked key MUST NOT enter through the skill layer

## Structured Shell Output Envelope


`ShellExecutor` wraps shell execution results in `ShellOutputEnvelope`:

```rust
pub struct ShellOutputEnvelope {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub truncated: bool,
}
```

`ToolOutput.raw_response` carries this envelope as a serialized JSON string. `AuditEntry` gains `exit_code: Option<i32>` and `truncated: bool` fields populated from the envelope.

### Key Invariants

- `exit_code` in `AuditEntry` is `None` only for non-shell tools and for shell calls that ran no process — never `None` for a shell run that ended on its own
- `truncated = true` is set when stdout/stderr is cut to fit the output cap — the LLM must see the flag
- The envelope structure is stable — callers must not parse `raw_response` as plain text for shell results

---

## Typed Tool Outcome: `ToolStatus` (#6986)

`crates/zeph-tools/src/executor.rs`. `ToolOutput.status: ToolStatus` is set once where the result is produced; no consumer derives success or failure from the rendered text (`[error]`, `[stderr]`, `[exit code`). `ToolStatus` is `Copy`, `Default = Success`, closed (no `#[non_exhaustive]`), so every consumer matches exhaustively.

| Variant | Meaning | `is_failure()` | `aborts_dependants()` |
|---|---|---|---|
| `Success` | Tool ran and succeeded (shell: exit 0) | no | no |
| `NonZeroExit(NonZeroI32)` | Process-backed tool exited non-zero | **yes** | **no** |
| `Failed` | Tool ran but could not complete its job (context-management tool errors in `focus.rs`) | yes | yes |
| `Synthetic(GateRefused)` | Pre-dispatch gate refused (prerequisite, quota, verifier, dispatch gate, repeat, task allowlist) | yes | yes |
| `Synthetic(HookBlocked)` | `PreToolUse` hook blocked the call (`[blocked]`) | no | no |
| `Synthetic(RateLimited)` | Rate limited (`[rate-limited]`) | **yes** | **no** |
| `Synthetic(UtilitySkipped)` | Utility policy skipped or stopped the call (`[skipped]`/`[stopped]`) | no | no |
| `Synthetic(Declined)` | The user declined the confirmation prompt | no | no |

`SyntheticKind { GateRefused, HookBlocked, RateLimited, UtilitySkipped, Declined }`. `ToolOutput::synthetic(tool, summary, kind)` builds harness-authored placeholders (`claim_source: None`); `ToolStatus::from_exit_code(i32)` maps `0 -> Success`. `ToolStatus::Synthetic(_)` is the single "never ran" marker; `ClaimSource::Synthetic` is removed (see `[[001-system-invariants/spec]]`). Synthetic outputs never enter the result cache and never unlock dependants.

**Two predicates, deliberately different** (user decision L5): a plain non-zero exit is a failure but never aborts dependants.

- `is_failure()` drives: audit `Error`, the TUI/ACP `success` flag on `ToolEvent::Completed`, skill `tool_failure` outcome (`FailureKind::ExitNonzero` for `NonZeroExit`, `Unknown` for `Failed`/`GateRefused`; a `RateLimited` result never ran and records neither success nor failure of the active skill, #7431), anomaly detector `Error`, ERL/ARISE gating, Wilson re-ranking input (`[[015-self-learning/spec]]`, `[[005-skills/spec]]`) and the inline-loop wire `is_error`.
- `aborts_dependants()` drives: tier-loop `failed_ids` (dependant calls are skipped) and the inline-loop `ToolCallSummary.ok` (`!(Err || aborts_dependants() || HookBlocked)`), hence whether a `RunInline` DAG task ends `Failed` (`[[009-orchestration/spec]]`).
- Wire `is_error` differs between loops for the same non-zero exit (R9, intentional, do not "fix" in #6993): the tier-loop `ToolResult.is_error` is `true` for `Err(_)` and `Ok(Failed)` only (#7264), so `false` for `NonZeroExit` and `Synthetic(_)`; the inline-loop wire `is_error` follows `is_failure()` (`true` for a non-zero exit), while `ok` stays `true` for it in both loops. The sub-agent loop (#7194) uses the same rule as the tier loop (`[[044-subagent-lifecycle/spec]]`).
- Agent-answered built-ins (`BuiltinReply`): a disabled `request_compaction`, an inactive or rejected `skill_state_patch` reply carry `ToolStatus::Failed`; a recorded patch is `Success` (#7005).
- Display outcome (#7048): `ToolOutputEvent` carries the typed `status: ToolStatus` (no `is_error` bool); the producer maps `Err` to `Failed` and keeps the `Ok` status. TUI marker, ACP `ToolCallStatus` and the JSON CLI `tool_result.is_error` follow `status.is_failure()`; the wire `ToolResult.is_error` (R9) is unchanged.
- MCP tool results (#7000): `CallToolResult.is_error == Some(true)` maps to `ToolStatus::Failed`; absent or `false` maps to `Success`. Summary and media rendering are unchanged, so the `is_failure()` consumers above see MCP-reported errors.
- Exit 0 is never an `Err` and never a failure, whatever the output text says (stderr progress, `[error]` text, "permission denied" in data).

### Shell termination

`ShellExecutor` returns a private `BashRun { envelope, out, termination: BashTermination }` with `BashTermination { Exited, TimedOut, Cancelled, LaunchFailed }`; `classify_failure` matches on it, never on text.

- `TimedOut` -> `Err(ToolError::Timeout)` + audit `Timeout`; `Cancelled` -> `Err(ToolError::Cancelled)`.
- `LaunchFailed` (spawn failure, sandbox setup error) -> `Err(ToolError::Shell { category: PermanentFailure })` chosen without text matching, audit `Error`. A launch failure is always an `Err`, including ones whose text lacks "permission denied"/"no such file" (previously `Ok`).
- `Exited` + exit 0 -> `Success`; `Exited` + non-zero -> `Ok(NonZeroExit(n))` unless `classify_shell_exit` assigns a category (below), in which case `Err(ToolError::Shell)`. Multi-block bash calls report the first non-success block status.
- `Exited` classified as `Err(ToolError::Shell)` (exit 126/127 and text-refined non-zero exits) writes exactly one audit `Error` entry, like `LaunchFailed` (#7006); every `Err` outcome of the shell executor is audited, except `ConfirmationRequired`, which does not end the call.
- A call that ends before any command runs leaves exactly one entry naming the reason, with `error_category` set (#7471): `blocked` for the blocklist, a permission deny rule, the risk chain, a path outside the sandbox and a refused background spawn; `error` for invalid parameters, an unresolvable execution context and a required snapshot that failed. All of them are recorded at one exit point (`ShellExecutor::refuse`). NEVER return such an error without going through it.
- Audit `Success` iff exit 0. `ToolEvent::Completed.success = !status.is_failure()`.
- Background runs report the real process exit code (previously collapsed to 0/1); `success` = exited with 0.

#### Background runs are audit-only (#7459)

An admitted background run leaves an `allowed` entry at spawn and exactly one final entry, written before its completion is reported: `success` (exit 0), `error` (non-zero exit or launch failure), `timeout`, or `cancelled` (executor shutdown, or the owning task stopped by its supervisor). A spawn refused because the executor is shutting down or `max_background_runs` is reached leaves a `blocked` entry. The `cancelled` entry of a task stopped from outside is queued without a flush, so it is lost if nothing flushes the logger before the process exits.

A background run takes **no snapshot**: `transactional`, `auto_rollback`, `auto_rollback_exit_codes`, `snapshot_required`, `max_snapshot_bytes`, `transaction_scope` and `checkpoints_enabled` apply to foreground runs only. A failed, timed-out or cancelled background run keeps its file changes, and checkpoint undo does not cover it. This is deliberate: a restore after a long run would overwrite edits made in the meantime. NEVER add rollback to background runs without an explicit architectural decision.

#### Process groups and abandoned runs (#7428, #7405)

The shell timeout and the cancel token bound the whole run, the wait for the exit status included: a command that closes its output streams and keeps running ends at the timeout like any other, in the foreground and in the background (#7441).

Every run is the leader of its own process group. Timeout and cancel signal the group (`SIGTERM`, 250 ms, `SIGKILL`); a run in the Linux sandbox ends at once, without the grace period. Dropping the run future, or stopping the task that owns a background run, sends `SIGKILL` to the group while the child is not yet reaped; a process left behind by a finished run is not touched. Background runs therefore end with Zeph.

A started foreground run that is cancelled or dropped is rolled back under the same predicate as a failed one (exit code 130) and leaves one `rollback` entry, if a rollback ran, and one `cancelled` entry. A rollback from a dropped future runs right after `SIGKILL` without waiting for the processes to die, so a last write can land after the restore.

Limits of the group model:

- A command that prompts on `/dev/tty` (ssh, gpg, git credentials) is stopped by the terminal and ends at the timeout
- A terminal `SIGINT`/`SIGHUP` no longer reaches commands directly, so one can outlive a hard exit that runs no destructors
- A descendant that starts a session of its own (`setsid`) escapes

---

## Per-Path File Read Sandbox


`FileExecutor` evaluates `[tools.file]` deny/allow lists on every read operation. Evaluation order: deny first, then allow. Paths are canonicalized before matching to prevent symlink traversal attacks.

### Config

```toml
[tools.file]
deny_read = ["**/.env", "**/secrets/**", "**/.git/config"]   # deny patterns (globs)
allow_read = []    # if non-empty, only matching paths are allowed (after deny check)
```

### Evaluation Order

1. Canonicalize the requested path (`std::fs::canonicalize`) — symlink traversal prevention
2. If path matches any `deny_read` pattern → reject with `ToolError::PolicyBlocked`
3. If `allow_read` is non-empty AND path does not match any `allow_read` pattern → reject
4. Otherwise → permit

### Key Invariants

- Deny check runs before allow check — a path matched by both deny and allow is always denied
- Canonicalized paths are used for matching — relative references and symlinks cannot escape the sandbox
- Reject produces `ToolError::PolicyBlocked`, not a generic I/O error — callers must not retry
- NEVER skip canonicalization for user-supplied paths
- `deny_read = []` with `allow_read = []` is the unrestricted default (backward-compatible)

---

## `extract_paths` Relative Path Detection


`extract_paths()` now detects relative path tokens (e.g., `src/main.rs`, `./foo/bar`) in addition to absolute paths. Detection uses the following heuristics:

- Token starts with `./` or `../`
- Token contains `/` and does not start with `http://` or `https://`
- Token matches a known source-tree pattern (e.g., `*.rs`, `*.toml` with path separator)

### Key Invariants

- Both absolute (`/usr/...`) and relative (`src/...`) paths must be detected
- URL-shaped tokens (`http://...`) must not be treated as paths even if they contain `/`
- Extracted paths feed the shell path check and the transaction snapshot scope; the snapshot also takes [bare file names](#snapshot-paths), which the path check does not

## Permission Rule Input

`TrustGateExecutor` matches `[tools.permissions]` rules against the parameters the tool reads, chosen by tool id: `command` for `bash` (plus `command` joined with a non-empty `args`), `path` for file tools, `source` and `destination` for `move_path` and `copy_path`, `url`, `query` or `symbol` for web and search tools. A tool without a row of its own, MCP included, is matched against every one of `command`, `file_path`, `path`, `query`, `url`, `uri`, `source`, `destination` that is present.

File system paths are matched as the tool opens them: tilde expanded, joined to the current directory, `.` and `..` collapsed, both absolute and, below that directory, relative. A tool with a directory of its own (`TrustGateExecutor::with_tool_directory`) is matched against that directory without tilde expansion: in ACP sessions these are the tools `AcpFileExecutor` advertises, against the session directory. `~` is never expanded in a pattern. A recursive `delete_path`, or moving or copying a parent directory, reaches files under a denied path.

### Key Invariants

- A parameter the tool does not read never satisfies a rule and never describes the call
- Several values are checked separately and the strictest result wins: deny, then ask, then allow
- NEVER resolve symbolic links for rule matching; the file sandbox checks the resolved path
- A confirmation or denial shows the values as the model sent them; `bash` shows `command` only
- A prompt for any tool other than `bash` names the tool

---

## Command Names

`zeph_tools::command_names(text)` lists the programs a shell text may run, for deny rules that must hold for every one of them and not only for the first word (#7619). It returns `CommandNames { names, commands, complete }`: `names` are lowercase basenames and may hold extra words; `commands` holds, for each program a command names, the words of that command from the program on (its name as in `names`, then the later words without their quotes), so that a rule of several words can be matched; `complete` is `false` when the text does not tell every program or was not read in full. It looks behind wrappers (`env`, `command`, `exec`, `nice`, `nohup`, `time`, `xargs`, `sudo`, `doas`, `timeout`, `eval`, `builtin`, `busybox`, `chroot`, `chrt`, `coproc`, `flock`, `ionice`, `nocorrect`, `noglob`, `repeat`, `setpriv`, `setsid`, `stdbuf`, `strace`, `taskset`, `unshare`, `watch`, `arch`, `caffeinate`, `fakeroot`, `nsenter`, `systemd-run`), into `su`, `runuser`, `script`, `parallel`, `find -exec` and shell scripts.

The reading is best effort, not a sandbox: it reads the text, not what a shell does with it.

### Key Invariants

- `complete` is `false` for a program name or script that the shell expands, a shell that reads standard input, a shell whose scripts the walker does not read (`fish`, `ksh`, `csh`, `tcsh`, or a name in capitals), text past the nesting limits, a replacement string of `xargs` or `parallel`, `hash -p`, a quoted substitution kept for later (in a variable, an array subscript or `let`), and forms that the walker may split otherwise than the shell (a quote inside `"${...}"`, `\"` inside backticks, a `case` cut short by its parentheses or a `case` and `esac` that do not pair up, a joined line next to a here-document)
- A `case` pattern alone does not make a text incomplete. A `)` ends a pattern only while a `case` is open since the last `(`; when a `case` and its `esac` do not pair up, no command is taken for a pattern
- A text longer than 64 KiB is not read: `names` and `commands` are empty and `complete` is `false`. A caller MUST NOT take an empty result with `complete: false` as a text that runs nothing
- At most 32 programs of one command get an entry in `commands`; past that `complete` is `false`
- NEVER treat the result as exhaustive: what a script file, alias, function from a startup file, another interpreter, or a wrapper that is not listed runs is not seen
- Never panics, and its work is bounded by the text limit and the limits of the walker

---

## Tool Audit

Every tool call is logged to `audit.jsonl`:

```json
{ "ts": "...", "tool": "shell", "call": {...}, "result": "...", "trust": "Trusted", "approved_by": "auto", "exit_code": 0, "truncated": false }
```

- Audit log is append-only — never truncated mid-session
- Sensitive values in tool calls are redacted before logging. Executors receive secret placeholders already resolved, so `AuditLogger::attach_secret_mask` writes every value of the session `SecretMaskRegistry` back as its placeholder, in all records; text is masked before it is serialized, cut, joined or re-encoded. NEVER build an audit field from raw call arguments by another route, and NEVER shorten or rewrite text before masking it
- `exit_code: Option<i32>` — present for shell tool calls; `null` for non-shell tools
- A shell entry is `error` iff the call's status `is_failure()` (exit code non-zero) or it failed to launch; exit 0 with stderr output is `success`
- `allowed`: a pre-execution check (policy gate, adversarial gate, the MCP-to-ACP boundary marker, the admission of a background shell run) let the call or its result through. It says nothing about how the call ended; only the executor records an outcome. `FileExecutor` writes no audit entry, so the outcome of a file tool call such as `write` or `edit` is not recorded and the gate entry is all there is. The policy gate entry of an MCP call carries `mcp_server_id` (#7423)
- `blocked` from the trust gate (#7500): each structured call it refuses (blocked or quarantined trust, also after a user approved it, or a permission deny) writes one entry with `error_category: pre_execution_block`, domain `security` and, for an MCP tool, `mcp_server_id`. A request for confirmation writes nothing, and neither does `requires_confirmation`. A failed audit write never changes the verdict
- `cancelled`: the caller abandoned a started shell or MCP call; it may have had effects. An MCP entry names the tool, server and duration, never the arguments (#7405)
- `AuditLogger::record` queues an entry without I/O, for `Drop` implementations; `flush` writes everything queued before it, in order, on a blocking thread. `log` is both. A cancelled tool batch and the session shutdown flush. Entries still queued at a hard kill are lost
- `truncated: bool` — set to `true` when `ShellOutputEnvelope.truncated` is true

## Adversarial Policy Load States (#7365)

The policy validator holds either the loaded policy list or a "load failed" state. Exempt tools are allowed first in every state.

| State | Decision for a non-exempt call | LLM call |
|---|---|---|
| Loaded, non-empty | by the validation model | yes |
| Loaded, empty (no `policy_file`, or a comment-only file) | allow | no |
| Load failed | `PolicyDecision::Error`; the gate applies `fail_open` | no |

- NEVER treat a configured policy file that failed to load as an empty list
- The load error log states whether calls are denied or allowed; the "gate is a no-op" warning is only for an empty list

## Output Filtering

`FilterPipeline` — composable multi-stage filter applied to tool output before injecting into context:

- `CommandMatcher` variants: `Exact`, `Prefix`, `Regex`, `Custom`
- `FilterResult` carries `FilterConfidence`: `Full / Partial / Fallback`
- `SecurityPatterns`: 17 LazyLock regex across 6 categories (secrets, paths, tokens, etc.)
- Applied at `CompositeExecutor` level — output is filtered before stored in `ToolOutput`
- `FilterMetrics`: in-memory counters per filter, periodic debug logging

## Native Tools

Always available (no feature flag):

| Tool | Function |
|---|---|
| `memory_search` | Semantic recall from conversation history |
| `memory_save` | Explicit save to long-term memory |
| `load_skill` | Fetch full SKILL.md body on demand |
| `scheduler` | Register periodic or deferred tasks (natural language) |
| `compress_context` | Compress conversation via LLM, append to Knowledge block (feature-gated, see below) |

The `scrape` tool returns an error for HTML nested deeper than 512 levels (#7404).

---

## compress_context Native Tool


### Overview

`compress_context` is a native tool available whenever the `context-compression`
feature is enabled. When called (by the agent or autonomously), it:

1. Compresses the current conversation history via a dedicated LLM call
2. Appends the compressed summary to the `Knowledge` block in the system prompt
3. Removes the original messages from the in-memory context window
4. Records the compression event in SQLite with a `CompactionStrategy::Autonomous` marker

Unlike `compact_context` (triggered at 90% context pressure), `compress_context`
can be invoked at any time. It is visible to the agent as a first-class tool call.

### CompressionStrategy

```rust
pub enum CompressionStrategy {
    Triggered,    // automatic hard-threshold compaction
    Manual,       // /compact command
    Autonomous,   // agent-initiated compress_context tool call
}
```

The strategy is stored in the `compaction_method` column on the `summaries` table.

### Tool Availability

`compress_context` is always registered in the tool catalog when the
`context-compression` feature is enabled — it does not require `[agent.tool_filter]`
to be disabled.

### Config

```toml
[agent]
compress_provider = ""  # provider for compression LLM call; empty = primary provider
```

When `compress_provider` is set, it references a `[[llm.providers]]` entry by name.
An empty string falls back to the agent's primary provider.

### Key Invariants

- `compress_context` appends to the Knowledge block, never replaces it
- The original messages are removed from the in-memory context after successful compression
- On compression failure, original messages are preserved — never lose content
- `CompactionStrategy::Autonomous` must be distinct from `Triggered` and `Manual` in queries and TUI display
- `compress_context` is non-cacheable (side effects on context window) — must be in the non-cacheable set
- NEVER call `compress_context` recursively from within a compress_context execution

## DynExecutor Confirmation Delegation (#3649, #3651)

`DynExecutor` is the type-erased wrapper around dynamically-loaded tool executors
(e.g., from MCP servers registered after agent startup). Before these PRs, `DynExecutor`
implemented `requires_confirmation` with a hardcoded `false` default, meaning dynamically
loaded tools bypassed the confirmation gate even when the underlying executor required it.

### Fix

`DynExecutor::requires_confirmation(&call)` now delegates to the inner executor's
`requires_confirmation_erased` method via the `ErasedToolExecutor` vtable:

```rust
impl ToolExecutor for DynExecutor {
    fn requires_confirmation(&self, call: &ToolCall) -> bool {
        self.0.requires_confirmation_erased(call)
    }
}
```

The `SpeculationEngine` also uses `requires_confirmation_erased` to gate speculative
dispatch (FR-SE-005 in [[053-speculation-engine/spec]]). This fix ensures that a
`DynExecutor`-wrapped MCP tool that requires confirmation is never speculatively
dispatched.

### Key Invariants

- `DynExecutor::requires_confirmation_erased` MUST delegate to the inner executor — no hardcoded default
- The confirmation gate applies uniformly to all executors, including dynamically loaded ones
- NEVER special-case `DynExecutor` in the confirmation gate — it must behave identically to a statically-typed executor

---

## Key Invariants

- Blocklist check is unconditional — PermissionPolicy cannot bypass it
- `execute_tool_call` and `execute_tool_call_confirmed` are separate codepaths — never collapse them
- Composite chain order is deterministic and must not change without explicit config
- `ToolError::kind()` must be checked by callers: `Transient` → retry, `Permanent` → abort turn
- Audit log is written before result is returned to agent
- NEVER run a command without the configured sandbox because the sandbox could not be set up
- NEVER let user confirmation skip anything but the confirmation prompt
- A confirmation prompt shows control characters, bidirectional and zero-width characters as escape sequences (`escape_invisible`). A command or tool name over 1000 characters is cut with a mark that states the shown and total length, and a background `bash` call is named as such before the command
- A surface with limited room keeps the answer visible and marks a cut question
- A channel whose service interprets markup sends the prompt as literal text (spec 007)
- NEVER record a gate decision as `success`
- NEVER classify a tool result as success or failure by searching the output text; read `ToolOutput.status` / `Err(ToolError)`. Exit 0 is never an `Err`; a launch failure is always `Err(Shell { PermanentFailure })`
- `is_failure()` and `aborts_dependants()` differ exactly on `NonZeroExit` and `Synthetic(RateLimited)`; neither skips dependants or fails a `RunInline` task (pinned by tests)

---

## TAFC: Think-Augmented Function Calling

`crates/zeph-tools/src/config.rs` (`TafcConfig`), `crates/zeph-core/src/agent/tool_execution/mod.rs`.

### Overview

TAFC injects a hidden `_tafc_think` parameter into complex tool schemas before sending to the LLM. The model fills in this field with its reasoning about how to call the tool, improving parameter accuracy for tools with high schema complexity. The think field is stripped from the tool call before execution — it is only visible to the LLM, never executed.

### Schema Augmentation

`tool_def_to_definition_with_tafc(def, tafc)`:
1. Compute `schema_complexity(def)` — proprietary heuristic returning a score in `[0.0, 1.0]`
2. If `complexity >= tafc.complexity_threshold` (default 0.6): inject `_tafc_think` as a top-level string property into the tool's JSON Schema parameters

`_tafc_think` field description instructs the model to reason step-by-step about the tool parameters before filling them in.

### Execution Path

After LLM response, TAFC fields are stripped via `strip_tafc_fields()` before constructing `ToolCall`:
- All keys starting with `_tafc_think` are removed from the params map
- If the remaining map contains only TAFC fields (no real params), the tool call is skipped entirely

TAFC field content is intentionally dropped — never written to audit log or stored in memory.

### Config

```toml
[tools.tafc]
enabled = false             # opt-in
complexity_threshold = 0.6  # [0.0, 1.0]; NaN/Inf resets to 0.6
```

### Key Invariants

- TAFC augmentation applies only when the provider returns `supports_tool_use() = true` — providers without native tool support (e.g., Candle) are not augmented
- `_tafc_think` fields must be stripped before `ToolCall` construction — never execute them
- If all params are TAFC fields, the tool call is silently skipped (model produced only reasoning)
- `complexity_threshold` is validated and clamped to `[0.0, 1.0]` — NaN/Inf is reset to 0.6
- NEVER log `_tafc_think` content to audit log or debug dumps
- NEVER pass `_tafc_think` fields to executor — executor must never see them

---

## Tool Schema Filtering

`crates/zeph-tools/src/schema_filter.rs`. Issue #2020.

### Overview

Dynamic tool schema filtering reduces the number of tool definitions sent to the LLM per turn. Only the most relevant tools are selected based on embedding cosine similarity between the user query and pre-computed tool description embeddings. Reduces context waste in deployments with many tools (especially MCP servers).

### Filtering Pipeline

`filter(query_embedding, all_tools)` → `ToolFilterResult`:
1. Always-on tools (from `always_on` config list) → `InclusionReason::AlwaysOn`
2. Tools mentioned by name in the user query → `InclusionReason::NameMentioned`
3. Tools with descriptions shorter than `min_description_words` (MCP tools) → `InclusionReason::ShortDescription`
4. Tools with no cached embedding → `InclusionReason::NoEmbedding`
5. Remaining: score by cosine similarity, keep top-K → `InclusionReason::SimilarityRank`
6. Dependency gate applied after filter (see Tool Dependency Graph below)

`ToolFilterResult.included` is a `HashSet<String>` of tool IDs that passed. `excluded` lists filtered-out tools. `dependency_exclusions` lists tools blocked by unmet hard dependencies.

### Inclusion Reasons

| Reason | Bypass similarity filter? |
|---|---|
| `AlwaysOn` | Yes |
| `NameMentioned` | Yes |
| `ShortDescription` | Yes |
| `NoEmbedding` | Yes |
| `SimilarityRank` | No |
| `DependencyMet` | Gate-only |
| `PreferenceBoost` | Boost only |

### Known Limitations

- Providers that return `supports_tool_use() = false` (e.g., Candle) receive the full unfiltered set — filtering has no effect when there is no native tool path
- Each turn with a different top-K selection invalidates the Claude `cache_control` breakpoint on `tools`, increasing `cache_creation_input_tokens`
- Expected token savings: 15–25% in practice (4 always-on + top-K + name-mentioned + NoEmbedding tools)

### Config

```toml
[agent.tool_filter]
enabled = false        # opt-in; default off
top_k = 10             # max similarity-ranked tools
min_description_words = 3  # tools with fewer words always pass
always_on = ["memory_search", "memory_save", "load_skill", "scheduler"]
```

### TUI / Status

`/status` shows `Filter: top_k={k}, always_on={n}, embeddings={m}` when enabled. Silent when disabled.

### Key Invariants

- Filtering is applied after TAFC augmentation and before TAFC strip
- Dependency gates (see below) are applied AFTER schema filtering — `apply()` is a separate composable step
- Always-on tools bypass hard dependency gates; a tool name mentioned in the query does NOT (`apply()` only skips `AlwaysOn`)
- The tool array of one tool loop is frozen at iteration 0 (`TurnToolSet`, `agent/turn_gate.rs`): schema-filter `included` ∪ tools held back only by unmet `requires` ∪ the built-in focus/`compress_context`/`request_compaction` tools ∪ `memory_search` while the utility gate is enabled. It never changes between iterations, so the provider's cached request prefix stays valid. A tool dropped by the filter is unreachable for the whole turn
- Filtering must not remove tools that the LLM already referenced in the current turn
- NEVER filter when no query embedding is available — return full tool set, except that a conversation which already has a sticky offer reuses it (below)
- Sticky offer (#6840): the schema-filter result is merged into a per-conversation union that only grows (`agent/tool_offer.rs`), so the tools array precedes a stable prompt-cache prefix. On embedding failure the previous union is reused unchanged; with no union yet, all tools are offered and nothing is recorded. The same rule applies to MCP embedding discovery, whose executor set is published in registration order. The union is reset when the conversation is cleared

---

## Tool Result Cache

`crates/zeph-tools/src/cache.rs`. `ToolResultCache`.

### Overview

Session-scoped in-memory cache for tool results. Avoids redundant executions of identical tool calls within a session. Keys are `(tool_name, args_hash)` pairs. Cache is not `Send + Sync` — accessed only from the agent's single-threaded tool loop.

### Non-cacheable Tools

Tools with side effects are permanently excluded:

| Tool | Reason |
|---|---|
| `bash` | Shell side effects, mutable state |
| `memory_save` | Writes to memory store |
| `memory_search` | Results may change after `memory_save` |
| `scheduler` | Creates/modifies scheduled tasks |
| `write` | Writes files |
| `mcp_*` (prefix) | Third-party, unknown side effects |

### Behavior

- `get(key)`: returns cached `ToolOutput` or `None`; expired entries are lazily evicted on access
- `put(key, output)`: inserts entry; no-op when disabled
- `ttl = None`: entries never expire (useful for batch sessions)
- `ttl = Some(d)`: lazy eviction on `get()`; expired entry removed from map
- `clear()`: removes all entries and resets hit/miss counters — called on `/clear`

### Config

```toml
[tools.result_cache]
enabled = true
ttl_secs = 300  # 0 = never expire
```

### Key Invariants

- Cache is session-scoped only — never persisted across sessions
- Non-cacheable tools are defined in a `LazyLock<HashSet>` — the set must be updated when new write-path tools are added
- `clear()` resets counters — always call on `/clear` to avoid stale hits in new sessions
- NEVER cache MCP tools — they are third-party and may have unknown side effects
- No cached result is served while the trajectory risk level is `Critical`; the call goes to the gate (#7427)
- NEVER share `ToolResultCache` across async tasks — it is intentionally not `Send + Sync`

---

## Tool Dependency Graph

`crates/zeph-tools/src/schema_filter.rs` (`ToolDependencyGraph`). Issue #2024.

### Overview

Sequential tool availability control: some tools should only appear in the LLM's schema after prerequisite tools have been called. `requires` enforces hard gates (tool call rejected until all prerequisites completed; the tool stays listed in the frozen turn set). `prefers` adds a soft similarity boost when prerequisites are met.

### `ToolDependency` Config

```toml
[tools.dependencies.rules.read_file]
requires = []         # hard gate — hidden until all listed tools completed

[tools.dependencies.rules.write_file]
requires = ["read_file"]   # hidden until read_file completed successfully
prefers = ["list_files"]   # gets +0.15 similarity boost per satisfied prereq
```

### Cycle Detection

`ToolDependencyGraph::new()` runs DFS-based cycle detection. All tools in any detected cycle have their `requires` entries cleared and are made unconditionally available. A `WARN` log is emitted listing cycle participants.

### Deadlock Fallback

If `apply()` would block ALL non-always-on tools (all have unmet hard gates), the dependency gates are disabled for that turn with a `WARN` log. This prevents the agent from having no callable tools. The dispatch-time `RequiresGate` applies the same rule to its scope (the turn set): when every non-always-on tool in scope is blocked, the snapshot lets calls through. The built-in focus and `compress_context` tools are always in the turn set and never carry `requires`, so in practice something is always callable and the dispatch-time fallback does not fire; it remains as a guard for turn sets without built-ins.

### Dispatch Gates

Hard gates are enforced at dispatch, not by hiding tools:

- `TurnSetGate` (`TurnToolSet::check`) rejects a call to a tool outside the frozen turn set
- `RequiresGate` (a snapshot of the dependency graph, `completed_tool_ids` and `always_on`, rebuilt before every tool tier) rejects a call whose `requires` have not completed; a prerequisite completed in tier N unlocks its dependants in tier N+1 and in later iterations
- `DispatchGate` combines both and guards the normal dispatch path (`check_call_gates`) and streaming speculation (`SpeculationEngine::try_dispatch` takes the snapshot as a parameter). PASTE pattern prediction runs before the turn set exists and applies `RequiresGate` only, failing closed with no deadlock fallback
- A rejection is a policy decision: it becomes an `[error] Tool call to X was rejected: …` tool result (never a `ToolError`), so it triggers no retry, reformat or self-reflection phase, does not unlock dependants, and still counts against the session quota and the utility window

### Completed Tool Tracking

`completed_tool_ids` is a session-scoped set tracking which tools completed successfully. Cleared on `/clear`. Used by `apply()` to evaluate `requires` and `prefers`.

### Preference Boost

Per satisfied `prefers` dependency: `+boost_per_dep` added to similarity score (default 0.15). Capped at `max_total_boost` regardless of how many `prefers` deps are met (default 0.20).

### Config

```toml
[tools.dependencies]
enabled = false
boost_per_dep = 0.15
max_total_boost = 0.20
rules = {}
```

### Key Invariants

- Dependency gates apply AFTER schema filtering — `apply()` is a separate post-filter step
- Always-on tools bypass hard gates; name mentions do not
- Hard gates are enforced at dispatch (`DispatchGate`); the tool array sent to the provider is never narrowed after iteration 0
- `requires` cycles are broken at construction time — never at filter time
- Deadlock fallback is mandatory — never leave the agent with zero callable tools
- `completed_tool_ids` must be cleared on `/clear` — stale completed set causes gate bypass
- NEVER evaluate `requires` against tools from previous sessions (only current session's `completed_tool_ids`)

---

## Tool Error Taxonomy

`crates/zeph-tools/src/error_taxonomy.rs`. Issue #2203.

### Overview

11-category error taxonomy for tool invocation failures, based on arXiv:2601.16280. Replaces opaque `[error] ...` strings with structured `[tool_error]` blocks that include category, message, suggestion, and retryability signal.

### ToolErrorCategory

| Category | Retryable | Triggers self-reflection |
|---|---|---|
| `ToolNotFound` | No | No |
| `InvalidParameters` | Yes (reformat) | Yes |
| `TypeMismatch` | Yes (reformat) | Yes |
| `PolicyBlocked` | No | No |
| `ConfirmationRequired` | No | No |
| `PermanentFailure` | No | No |
| `Cancelled` | No | No |
| `RateLimited` | Yes | No |
| `ServerError` | Yes | No |
| `NetworkError` | Yes | No |
| `Timeout` | Yes | No |

Self-reflection (`is_quality_failure()`) is only triggered for `InvalidParameters` and `TypeMismatch` — infrastructure errors (Network, Server, Rate) never trigger self-reflection.

### ToolErrorFeedback

`format_for_llm()` produces:
```
[tool_error]
category: InvalidParameters
message: ...
suggestion: ...
retryable: true
```

### ToolError::Shell Variant

`ToolError::Shell { exit_code, category, message }` — used by `ShellExecutor` for classified failures. `classify_shell_exit` runs only for a process that exited (`BashTermination::Exited`) with a non-zero code; exit `0` always yields no category:
- Exit 126 → `PolicyBlocked`
- Exit 127 → `PermanentFailure`
- Other non-zero exit with output containing "permission denied" → `PolicyBlocked`; "no such file or directory" → `PermanentFailure` (case-insensitive)
- Launch failure → `PermanentFailure` (no text matching)
- All other non-zero exits stay `Ok` with `ToolStatus::NonZeroExit` and surface verbatim to the LLM

### Config

```toml
[tools.retry]
max_attempts = 2
base_ms = 500
max_ms = 5000
budget_secs = 30
parameter_reformat_provider = ""  # provider name for parameter reformat path
```

`--migrate-config` auto-migrates `[agent].max_tool_retries` → `[tools.retry].max_attempts` and `[agent].max_retry_duration_secs` → `[tools.retry].budget_secs`.

### Key Invariants

- `is_quality_failure()` must return `false` for all infrastructure error categories (Network, Server, Rate, Timeout) — self-reflection on infrastructure errors wastes tokens and context
- `ToolError::Shell` must classify exit codes before passing to the ToolErrorFeedback pipeline
- `AuditEntry.error_category` must be set for every failed tool call
- NEVER trigger self-reflection on `PolicyBlocked` — this is a policy decision, not a quality failure

---

## Transactional ShellExecutor


Opt-in snapshot+rollback for foreground shell commands (background runs are [audit-only](#background-runs-are-audit-only-7459)). Before executing a write command, `ShellExecutor` captures a file-level snapshot; with `auto_rollback = true` the snapshot is restored when the command fails.

### Config

```toml
[tools.shell]
transactional = false
transaction_scope = ["**"]          # glob-filtered paths to snapshot
auto_rollback = false
auto_rollback_exit_codes = [1, 2]   # empty = exit codes 2 and above
snapshot_required = false           # fail-closed if snapshot fails
max_snapshot_bytes = 0              # 0 = unlimited; returns SnapshotFailed when exceeded
```

### Rollback Triggers

With `auto_rollback = true` a snapshot is restored when:

- the command times out, whatever `auto_rollback_exit_codes` says: a timeout ends with exit code 1, below the default threshold (#7440)
- the exit code is listed in `auto_rollback_exit_codes`, or is 2 and above when the list is empty (a cancelled or dropped run counts as exit code 130)

### Snapshot Paths

Relative paths are resolved against the working directory of the run's execution context, not that of the Zeph process (#7461), and follow a `cd` inside the command (#7521). The `allowed_paths` filter applies to the resolved path. A `transaction_scope` glob matches a name as written while it runs in the run's working directory; after a `cd` it matches the resolved path relative to that directory, or the absolute path when the file is outside it. With `["sub/**"]`, `cd sub && rm f` matches as `sub/f`. An absolute name always matches as written.

#### Following `cd`

The command is read in order, one simple command at a time, and each has a set of directories it may run in, or an unknown one (#7521):

- `cd DIR` with a literal operand moves it; a bare `cd` and `~` lead to `HOME` of the run's environment
- a `$'...'` string is read with its backslash escapes (#7529); one with an escape other than `\\`, `\'`, `\"`, `\?`, `\n`, `\t` or `\r` counts as a word the shell expands
- a `for`, `while`, `until` or `select` loop whose `done` leaves a directory the loop did not start in makes every command of the loop, and what follows it, run in an unknown directory; a `cd` that stays in a subshell does not count (#7530)
- a command that both declares a function (`name()` or `function name`) and changes directory anywhere has an unknown directory throughout, because the function runs where it is called and may move the shell from there (#7530); the commands of a `trap` action count as a function's, since they run wherever the shell is when the signal arrives; the other commands lose their directory only when the action itself changes directory (#7565)
- after `cd DIR &&` only the new directory counts; after `;`, a newline or `||` the old one counts too, because the `cd` may fail
- a `cd` in `( )`, a pipe segment, a background list, a command substitution, a here-document or a `sh -c` script stays inside it; a script given to `eval` runs in the current shell; all arguments of `eval` are joined with spaces into that one script, as the shell does (#7621), and an argument that the shell expands is reported as expanded, which makes the command a write command (with `snapshot_required`, `eval "$(ssh-agent)"` is refused); the body of a here-document that no shell reads is excluded
- the directory is unknown after an operand the shell expands (`cd "$X"`, `cd $(pwd)`, a glob), `cd -`, `~name`, `pushd`, `popd`, or more than 8 candidates; a later absolute `cd` makes it known again
- what a command writes in a directory made unknown by a loop or a function is still captured, when it can be, where the text read straight through would put it; it is reported all the same
- the operand of `cd` is never a snapshot target: nothing writes it
- a directory path over 4096 bytes is unknown, and so is every `cd` once the directories of one command exceed 1 MiB

NEVER resolve a target against a directory the command has left without saying so.

#### Targets without coverage

A path is **written** when a writing redirection targets it or a command writes it (the argument list below), and only **mentioned** otherwise: a path-like word or one that starts with an unquoted `~`, a `>` inside quoted text, or anything the body of a here-document names when no shell reads that body. A mentioned path is captured when it can be and is never reported; a mentioned directory is skipped, so it does not fail the snapshot of the other files (#7533), but see the directory reasons below. A leading unquoted `~` or `~/` of a path is `HOME` of the run's environment (#7534). A written path that a rollback cannot put back is listed in the `not covered by rollback` warning, and with `snapshot_required = true` the command is refused with `SnapshotFailed`; one refusal names everything. The reasons:

- its directory is unknown; the scope cannot exclude such a name, since a glob like `sub/**` depends on the directory
- the shell expands it: a glob, a brace, `$VAR` or a substitution, or a `~` whose home is not known (`~name`, `~+`, no `HOME`); the scope cannot exclude it either. Under `/dev`, other than `/dev/shm`, such a name is not reported (#7535)
- it is an existing directory and a command writes it (`rm -rf sub`, `mv f sub`, `chmod -R u+w .`, `git checkout .`), by a bare name or a path (#7532). A directory is matched against `transaction_scope` by its own name and by a name below it, so `sub/**` covers `rm -rf sub`
- it is an existing directory that a command names by a path, as `.`, after `-C` or `--directory` (also joined: `-CDIR` of `tar` and `make`, `-dDIR` of `unzip`, `--directory=DIR`), or by a bare word, and the command is not one known to leave it alone: `rsync`, `tar`, `make -C`, `cp -t` and every command Zeph does not know (#7568); `find` with an action that may change files, `git clean` and `rsync --delete` follow Destructive commands below. Known to leave it alone are readers (`ls`, `cat`, `grep`, `find` without `-delete`, `-fprint`, `-fls`, or `-exec`/`-ok` of anything but a plain reader (`cat`, `grep`, `head`, `wc`, ...), `cd`, `pushd`, a test), `mkdir`, `git clean -n`, the `git` subcommands that do not touch the working tree (the values of `--git-dir`, `--work-tree`, `--namespace`, `--config-env` and `--attr-source` are not read as the subcommand), and the commands whose written operands are listed below, which report by that list. A bare word counts only when a directory of that name exists: for `git` the operands after the subcommand, none for build runners whose operands are targets (`make`, `gradle`, `just`, `ninja`, `mvn`), and neither the subcommand nor what follows `run` for tools such as `cargo`, `npm` or `docker`. The words of an array literal are data and are not read as directory names, while writers, destructive commands and substitutions in it still count. Such a directory makes the command a write command (see Write Detection)
- it is a `git clean` pathspec that names no existing file or directory as written (`:/`, `':(top)sub'`, `'*'`)
- it lies outside `allowed_paths` once links are resolved
- it is a symbolic link
- a `..` in it does not follow a plain directory. `..` is resolved, and the file covered, only when what stands before it, on the path resolved so far from the root, is an existing directory and no link; otherwise the kernel may resolve it elsewhere than the text reads
- the written names stand for more than 4 MiB of resolved paths (written names are resolved before mentioned ones)

**Destructive commands** are `find` with an action that may change files, `git clean` without a dry run and `rsync --del*`. Whatever they may delete is reported, also when the text does not tell what that is: an expanded target, a relative one after an unknown `cd`, and a `git clean` pathspec as above. `find` without a start point, and `git clean` with neither a pathspec nor `-C` or `--work-tree`, delete in the run directory; the values of `-C` and `--work-tree`, also written `--work-tree=DIR`, are cleaned directories. A file that `git clean` or such a `find` names is captured. The arguments of `git clean` are read as git reads them: the value of `-e` or `--exclude` is no option, `--` ends the options, and the last of `--dry-run` and `--no-dry-run` wins. NEVER extend this rule to commands Zeph does not know: `mytool "$X"` would then always be refused (#7568).

**Unnamed rewrites of the run directory** (#7623) are reported like a destructive command that names nothing: `git reset --hard|--merge|--keep`; `git stash` except `list`, `show`, `drop`, `clear`, `create` and `store`; `git checkout -f|--force` unless paths follow `--` (`-C` and `--work-tree` name the directory as for `git clean`); `tar`, `gtar` and `bsdtar` extraction without `-C`/`--directory` and without `-O`; `unzip` without `-d` and without `-l`, `-t`, `-v`, `-p`, `-c`, `-z` or `-Z`; `cargo clean` without `--dry-run`; `make` and `gmake` `clean` without `-C` or a dry-run flag. They are reported whatever `transaction_scope` holds, and for `git` the whole work tree counts even when `-C` leads into a part of it. Not seen: `git switch -f`, `git pull`, `git merge`, `git rebase`.

A here-document body is a script when the line that declares it names `sh`, `bash`, `zsh`, `dash` or `/dev/stdin`, when that line ends with a pipe, or when it stands in a substitution given to one of these shells, `eval`, `trap` or `source`. A shell that is not seen this way leaves the body taken for data: one named on a later line (`{ cat <<EOF`, then `} | sh`), another name (`ksh`, `$BASH`), or a body kept in a variable or file that runs afterwards. The substitutions of a body with an unquoted delimiter run in any case.

After `cd DIR;` or a newline both directories are checked, so `cd sub; echo x >../f` is also resolved from the run directory. When that path lies outside `allowed_paths` it is reported, or refused, although the `cd` would succeed; `cd sub &&` avoids it.

Under `snapshot_required = true` these refuse common commands, deliberately: a removal or copy into an existing directory (`rm -rf build`, `cp a dir/`, `cp ../a .`), any expanded target (`rm *.log`, `echo x >> "$LOG"`), and any command Zeph does not know that names an existing directory, even one it only reads (`pytest tests/`, `tar -czf x.tgz ./src`). The last fails closed by design: the text cannot tell an unknown reader from an unknown writer (#7568).

A command that fails or times out returns an error in place of output, so the error message starts with the warning; a timed-out run with a warning is returned as a shell error of the timeout category. A cancelled run returns no text.

The warning names a file from the run directory (`sub/f`, `../other/f`) when the two share more than the root, and by its absolute path otherwise. Where output path redaction would still hide the name, the file name is added (#7556).

A `<<` with no closing line, such as the shift in `((n=1<<4))`, opens no here-document. A script or substitution nested more than 32 levels deep is not read, and after 4 MiB have been searched in vain for closing lines no further here-document is recognized; either is reported once. A target that `transaction_scope` excludes is silent. Never reported: paths under `/dev` other than `/dev/shm`, and existing targets that are neither file, directory nor link (pipes, sockets), so `cmd > f 2>/dev/null` is covered by `f` alone.

This is a text heuristic. Not followed: a `cd` inside `source`d files, `CDPATH`, `-C`-style options (`make -C`, `env -C`; `git -C` is followed only for the written operands of `git`), and scripts run by other commands (`find -exec sh -c`, `su -c`, `ssh`), whose redirections resolve against the directory of that command. Loop bodies and functions are read once, in text order; a directory they could reach otherwise is reported as unknown, as described above. A `>` inside quoted text, such as `awk '{print > "f"}'`, is captured when possible and never reported. A comparison in the subscript of an assignment (`a[i>j]=1`) is taken for a redirection. Neither is an expanded operand of a command that is not destructive and whose written operands are not listed below (`mytool su*`, `mytool "$X"`), or a directory given as `--opt=dir` with an option other than `--directory`. These gaps are silent. After `>&` or `1>&`, bash takes a word that is not a number for a file, so an expanded word there (`>&$F`) is reported; after another descriptor (`2>&$fd`) it is a duplication.

A redirection target ends at whitespace or a shell operator and loses its quotes; quoted text is scanned for redirections too (#7468). `<` and `>` are no redirections inside `[[ ]]`, `(( ))`, `$(( ))`, `$[ ]` and `${ }`; the substitutions there are read as anywhere else.

In a write command, a bare name of an existing regular file under the working directory is snapshotted as well when a part of the command writes it, so that `rm f.txt` and `tee f.txt` are covered (#7491). The command is split at `;`, `|`, `&`, newlines, parentheses and command substitutions, and in each part only the arguments of a command that writes them count: `rm`, `mv`, `tee`, `touch`, `patch`, `truncate`, `shred`, `unlink`; the arguments of `chmod` and `chown` after the mode or owner; the last argument of `cp`, `ln` and `install`; the files, not the program, of `sed`/`perl` editing in place; `git checkout|restore|rm|mv`, where `git checkout` takes what follows `--`, or without it its operands, a first one with a `$` being taken for a ref, as is any such one with `-b`, `-B` or `--orphan`, and with `--ours`, `--theirs`, `-2` or `-3` every operand is a path (#7564) (the subcommand is read behind the global options of `git`, and its operands are resolved where `-C` leads and, with `--work-tree`, both there and in the work tree, #7620); the value of each `of=` operand of `dd`, never `if=` (#7497). The value of `-s`/`--source` of `git restore`, and of the date, size, count or reference options of `touch`, `truncate` and `shred`, is not a file that is written. A script given to `sh -c` or `eval`, the action of a `trap` (#7565), and the body of a here-document, is read the same way. Such a file that cannot be copied or does not fit into `max_snapshot_bytes` is left out with a warning in the log and in the output; with `snapshot_required = true` it fails the snapshot and the command is refused, as a path-like word does. NEVER take a bare name from a part that only reads it: the rollback would undo what someone else wrote to the file while the command ran, and its size or mode would decide whether the written files are protected.

A rollback leaves a file alone when its content, permission bits, owner and extended attributes are as captured, and does not count it as restored. For the same reason a checkpoint (`checkpoints_enabled`) keeps only the files the command changed, and a command that changed none records no checkpoint: undo must not revert a later edit of a file the command did not change. Not covered: a file that a bare name only creates (`touch new.txt`, the destination of `mv a.txt new.txt`) is not removed by a rollback, the names a command reads from its input (`xargs rm`) are not known, an option with a separate value before the command name (`sudo -u bob rm a`) hides the command, and the files that `cp`, `ln` or `install` writes into a `-t` directory are not known.

### Write Detection

A command is a write command when it contains a `WRITE_INDICATORS` keyword (`rm`, `mv`, `cp`, `tee`, `touch`, `sed -i` and the like), when a redirection may reach a file (a descriptor copy and a target under `/dev`, `/dev/shm` excepted, write none; #7567; also a redirection that shows only once `eval` has joined its arguments, #7621), when the parser described under Snapshot Paths finds an argument that a command writes, when a command not known to leave directories alone names an existing one, or when a destructive command names a file it deletes or a target the text does not tell (#7568, see Targets without coverage). NEVER let the keyword list alone decide: it is narrower than the parser. False negatives are accepted as the limit of a text heuristic. False positives are not free: a rollback writes a captured file back, so it also undoes what someone else wrote to it while the command ran. Path-like words (`./a`, `dir/a`) and redirection targets are taken from every part of the command, whatever it runs; comments are skipped.

### New Variants

- `ToolError::SnapshotFailed` — snapshot could not be captured; used when `snapshot_required = true`
- `AuditResult::Rollback` — emitted when a rollback is performed
- `AuditResult::RollbackFailed` — emitted instead when any entry could not be restored or deleted, with the counts and the first error (#7471)
- `ToolEvent::Rollback` — broadcast to TUI/channels on rollback

### Key Invariants

- Snapshot storage uses `tempfile::TempDir` — automatically cleaned on success or process exit
- Rollback MUST restore originals atomically (rename): the target entry is replaced, never written into, so it is a new file afterwards
- An entry whose parent directory resolves elsewhere than at capture MUST NOT be restored or deleted; checkpoint undo and redo follow the same rules
- Only regular files are captured
- A rollback removes what the command created at a captured path, deepest first; a new directory is removed only when it is empty, never recursively, and one with uncaptured content is a failed restore (#7566)
- A backup MUST be used only while its path still leads to the file written at capture
- Limit: a writable file in a directory that is not writable is not restored, because the replacement has to create a file in that directory
- A restored file keeps its permission bits and, on Unix, its owner, group and extended attributes (POSIX ACLs on Linux included) as they were at capture (#7490). Setting them is best effort: what this process may not set is logged and the content is still restored. NEVER keep a set-user-ID or set-group-ID bit when the matching id could not be restored, nor the group permission bits when the group could not be restored
- Limit: hard links of a changed file are not kept. The replacement is a new file, so other links to the old one keep what the command wrote. Attributes that are not extended attributes (macOS ACLs, file flags, timestamps) are not restored
- Partial restore is a hard error
- User-requested commands bypass the gate unconditionally — opt-in only
- `max_snapshot_bytes = 0` means unlimited; any other value is a hard cap

---

## Utility-Guided Tool Dispatch Gate


`UtilityScorer` assigns a score to each candidate tool call before execution. Calls below the configured threshold are skipped. Disabled by default.

### Scoring Components

| Component | Description |
|-----------|-------------|
| Estimated gain | Expected information value of the call |
| Token cost | Estimated tokens consumed |
| Redundancy | Similarity to recent tool outputs |
| Exploration bonus | Bonus for tools not recently called |

### Config

```toml
[tools.utility]
enabled = false
threshold = 0.0   # calls below this score are skipped
utility_window = 0  # consecutive low-utility calls before early-stopping the turn; 0 = disabled
high_gain_tools = []  # tool ids opted into the 0.75 "direct action" gain tier
```

`utility_window` — number of consecutive non-`ToolCall` recommendations (i.e., calls scored below threshold) before the entire tool loop terminates early for the current turn. Default `0` preserves the existing per-call skip behavior exactly — no loop break occurs.

`high_gain_tools` — opt-in list of tool ids that always receive the same `0.75` gain as the
built-in "direct action" tools (`diagnostics`, `edit`, `format`, etc), bypassing the `Retrieve`
detour on their first call. The hardcoded `default_gain` table only recognizes built-in tool
names; dynamically registered tools — most notably MCP tools, whose ids are
`{server_id}_{name}` (see `McpTool::sanitized_id`) — never match it and default to the neutral
`0.5` bucket, exposing them to the same `Retrieve -> redundant retry -> vetoed` stall #5650
fixed for built-ins. `high_gain_tools` lets operators opt a specific MCP (or future built-in)
tool id into the high-gain tier without a code change (#5659). Matching is case-insensitive,
mirroring `exempt_tools`. Default: empty (no behavior change).

**Note on id format**: the TUI command palette's `mcp:list` entry lists MCP tools via
`McpTool::qualified_name()` (`"server_id:name"`, colon-separated). That is a *display* format
only — the id actually dispatched at runtime, and therefore the value `high_gain_tools` must
contain, is `McpTool::sanitized_id()` (`"server_id_name"`, colon replaced with underscore).

### Key Invariants

- User-requested tool calls (explicit in turn) bypass the gate unconditionally
- Scoring errors are fail-closed — uncertain scores do not allow execution
- NEVER skip `memory_save` or other side-effect tools on pure score alone
- `invoke_skill` and `load_skill` are ALWAYS exempt from the utility gate — they are skill-orchestration primitives, not reducible to a utility score. Both must appear in the `exempt_tools` list of `UtilityScoringConfig` by default (enforced by a unit test in `config.rs`). This is a hard invariant: a utility gate that skips `invoke_skill` or `load_skill` can silently stall skill-driven turns.
- The `utility_window` consecutive-low-utility counter MUST NOT increment on exempt tool calls (`invoke_skill`, `load_skill`) or on blocked/user-requested calls that early-return before scoring. Only calls that pass through `recommend_action` scoring count toward the window. A turn that still contains `invoke_skill`/`load_skill` MUST NEVER be early-stopped by this counter — incrementing on exempts would silently stall skill-driven turns (spec violation).
- `utility_window = 0` must reproduce today's exact code path: `note_action` always returns `false` and the window counter is never consulted.
- The `Retrieve` action's "retrieve context, then retry" mandate MUST NOT loop forever. Two independent bounds apply per turn, neither alone sufficient for every reachable path: (1) once `memory_search` — the retrieval tool the mandate's hint recommends — fails with a retryable/network-class error or `ConfirmationRequired`, the gate stops mandating further detours and lets the originally-requested tool proceed directly instead (`ToolOrchestrator::has_blocked_retrieval_this_turn`); this reliably breaks the loop when the user confirms and the re-execution itself still fails, but self-heals back to allowing a new mandate if the user instead declines (a successful `[cancelled by user]` outcome clears the recorded failure); (2) regardless of cause, the gate mandates at most `MAX_RETRIEVE_MANDATES_PER_TURN` (3) *consecutive* `Retrieve` cycles before falling back to direct execution — this is the bound that actually terminates the loop for sub-cases (1) cannot reach (e.g. repeated declines) or any other undiscovered variant, such as the LLM retrying a different but similarly-gated tool each cycle rather than the exact original call (#5774). The consecutive-mandate counter (`ToolOrchestrator::retrieve_mandate_count`) resets via `reset_retrieve_mandate_count` **only when a tool other than `memory_search` reaches real dispatch**. `memory_search` itself always reaches real dispatch, because its gain score (0.8) is high enough to take the direct `ToolCall` branch regardless of turn uncertainty — so a reset that did not exclude it would clear the counter on every cycle of the repeated-decline loop, and the breaker would never trip for that sub-case, defeating bound (2) precisely where bound (1) cannot help.

---

## Structural Policy Gate


Rule-based (non-LLM) pre-execution enforcement. `PolicyEnforcer` compiles `PolicyConfig` into `CompiledRule`s; `PolicyGateExecutor` wraps an inner executor and enforces policy in `execute_tool_call` / `execute_tool_call_confirmed`. Deny-wins semantics, glob tool/path matching, trust-level thresholds, `args_match` regex, env predicates, external `policy_file` loading with symlink-escape guard, `MAX_RULES = 256`.

### Config

```toml
[tools.policy]
enabled = false
default_effect = "allow"   # "allow" | "deny"
policy_file = ""           # path to external policy TOML; symlink escape guarded
policy_provider = ""       # provider name from [[llm.providers]] for future LLM-assisted
                           # policy translation; empty = fall back to default provider.
                           # Currently reserved — no LLM path is wired. Added to satisfy
                           # the multi-model config contract and avoid a later breaking change.

[[tools.policy.rules]]
effect = "allow" | "deny"
tool = "glob_pattern"
```

`policy_provider` follows the same multi-model contract as `tools.adversarial_policy.policy_provider`: it references a `[[llm.providers]]` name; empty string means disabled/default; validated against declared providers at startup (mirroring `loader.rs:522`). When a non-empty value is set, it must name a provider declared in `[[llm.providers]]` — a missing name is a startup error.

### Key Invariants

- Deny-wins: a single `deny` rule overrides all `allow` rules for the same call
- `MAX_RULES = 256` — configurations exceeding this limit are rejected at compile time
- `policy_file` loading is symlink-escape guarded — paths outside the config root are rejected
- `[tools.policy]` rules take precedence over `[tools.authorization]` rules (first-match-wins across the merged rule set)
- `policy_provider` MUST NOT be validated when empty — empty string means "use default", not "missing provider"; mirrors adversarial_policy handling in `loader.rs:539`
- NEVER use `policy_provider` to gate structural rule evaluation — structural rules are non-LLM; the field is reserved for future use only

---

## Adversarial Policy Gate


LLM-based pre-execution validation of tool calls against plain-language operator policies.

### Executor Chain Order

```
PolicyGateExecutor → AdversarialPolicyGateExecutor → TrustGateExecutor → ...
```

### Config

```toml
[tools.adversarial_policy]
enabled = false
fail_open = false      # true = allow on LLM error; false = deny on error
policies = []          # plain-language policy strings
exempt_tools = ["memory_save", "memory_search", "read_overflow", "load_skill", "schedule_deferred"]
```

### Key Invariants

- `exempt_tools` defaults prevent false denials for internal agent operations
- Prompt injection hardening: tool call parameters are code-fence quoted before LLM call
- Response parsing is strict: only `ALLOW` / `DENY` tokens are accepted
- `fail_open = false` is the secure default — unknown LLM response → deny
- Audit log records `adversarial_policy_decision` field for every evaluated call
- `/status` shows gate state (provider, policy count, `fail_open`) when `enabled = true`
- NEVER retry `PermanentFailure` or `ToolNotFound` — infinite retry loops are a liveness hazard

---

## Trust Gate

`TrustGateExecutor` (`crates/zeph-tools/src/trust_gate.rs`) wraps the inner executor chain and
enforces per-call trust policy ahead of `PermissionPolicy` checks.

### Executor Chain Order

```
PolicyGateExecutor → AdversarialPolicyGateExecutor → TrustGateExecutor → ...
```

### Config

`effective_trust` is not user-configured directly — it is recomputed every turn by
`zeph_core::agent::context::assembly` and pushed into the gate via
`TrustGateExecutor::set_effective_trust`.

### Key Invariants

- `effective_trust` is a turn-scoped weakest-link fold, NOT a per-skill value: it is
  `SkillTrustLevel::min_trust` folded across every skill active in the current turn (see
  `assembly.rs`). A single `Quarantined` co-active skill drags the whole turn's
  `effective_trust` to `Quarantined`.
- When `effective_trust == Quarantined`, any tool in `QUARANTINE_DENIED` (see
  `zeph_common::quarantine`), including `invoke_skill`/`load_skill`, is denied outright for the
  WHOLE turn — independent of which specific tool call or skill is the actual target. This is
  intentional defense-in-depth: it prevents a Quarantined (potentially prompt-injected) skill's
  content from steering the model into invoking other tools/skills as a side channel.
- The denial message names the turn's full active-skill set (`ToolCall::attribution().active_skills`) rather
  than implying the specific tool/skill being invoked is itself untrusted — see #5729, which
  fixed the prior misleading `"{tool_id} denied (trust=quarantined)"` message that read as if
  `tool_id` (or its target skill) was the untrusted party.
- `effective_trust == Blocked` denies ALL tools unconditionally, before any `QUARANTINE_DENIED`
  or MCP-registry check.
- `mcp_tool_ids` registers MCP-sourced tool IDs; under `Quarantined`, any registered MCP tool is
  denied regardless of whether its name matches `QUARANTINE_DENIED` by pattern.
- The legacy fenced-block paths (`execute`/`execute_confirmed`) have no `ToolCall`/`tool_id`
  available, so they deny entirely under `Quarantined`/`Blocked` rather than selectively.

---

## Tool Invocation Phase Taxonomy


Tool calls are categorized into phases based on when they occur in the agent's reasoning cycle. Phase is used by the adversarial policy gate and audit system to apply different trust policies to calls made in different contexts.

### Phases

| Phase | Description |
|-------|-------------|
| `Planner` | Tool called during plan construction (before first LLM inference of turn) |
| `Executor` | Tool called as a result of LLM tool_use response |
| `Verifier` | Tool called during post-execution verification |
| `Autonomous` | Tool called by agent-initiated compress_context or similar internal ops |

### Key Invariants

- Phase is determined at call site — never inferred from tool name
- Adversarial policy may apply different policies per phase — phase must be included in gate audit entry
- `Autonomous` phase calls bypass the user-facing confirmation path unconditionally

---

## Reasoning Model Hallucination Detection


For reasoning models (e.g., o3, claude-sonnet thinking blocks), a heuristic detects when tool call parameters appear to have been hallucinated (not grounded in context).

### Detection Heuristics

1. **Path plausibility**: file path parameters are checked against the known file system state via `extract_paths()`. Paths that do not exist and were not mentioned in context trigger a `HallucinationSuspect` warning.
2. **Entity reference grounding**: named entities in parameters are checked for presence in the current turn's context window. Entities that appear only in the tool call but nowhere in context are flagged.

### Config

```toml
[agent]
hallucination_detection = false
compress_provider = ""   # provider for compress_context tool; empty = primary
```

### Key Invariants

- Hallucination detection is heuristic — NEVER hard-block a tool call on hallucination suspicion alone; always warn and continue unless adversarial policy explicitly blocks
- `reasoning_model_detection` determines whether the model is treated as a reasoning model — this is config-driven, not inferred from model name alone
- `compress_provider` must be wired at agent bootstrap — NEVER default to empty string at execution time

---

## Tool Call Quota and OAP Authorization

> **Status**: Implemented. Source: `crates/zeph-tools/src/config.rs`.
> Full invariants documented in `008-mcp/spec.md` (MCP identity propagation section).

### `max_tool_calls_per_session`

```toml
[tools]
max_tool_calls_per_session = 100   # Option<u32>; None = unlimited (default)
```

Counts first attempt only — retries are free. When exhausted, executor returns `quota_blocked` error.

### `[tools.authorization]` — OAP Authorization

```toml
[tools.authorization]
enabled = false   # default

[[tools.authorization.rules]]
action = "allow" | "deny"
tools = ["tool_name", ...]
```

Rules appended after `[tools.policy]` rules. `[tools.policy]` has precedence (first-match-wins). Disabled by default — no behavioral change for existing configs.

### `CallAttribution` on `ToolCall` (PR #7148, #7140)

`ToolCall::attribution: CallAttribution { caller: Option<CallerId>, active_skills: Vec<SkillName> }` (`zeph-tools`) replaces the former `caller_id` / `skill_name` field pairs. `caller` is set by the orchestrator when a sub-agent dispatches a call and is `None` for the primary agent and system-initiated calls; `active_skills` are the skills injected into the system prompt for the turn (turn-scoped, empty outside the skill-augmented loop; invalid names are skipped with a debug log by `CallAttribution::new`). One `CallAttribution` is embedded in `ToolCall`, `AuditEntry`, `EgressEvent`, `PreDispatchBlock` and `ToolEvent::OutputChunk`; `ToolCall::attribution()` and executor helpers pass it by reference. Serialized records keep the keys `caller_id` and `skill_name`, each omitted when empty, written after the other keys of the record.

### Native tool ids (`zeph_common::native_tools`, PR #7140)

The ids of the native web-egress tools (`web_scrape`, `fetch`, `web_search`) come from one enum, `WebEgressTool` (`ALL`, `id`, `from_id`), with the constants `WEB_SCRAPE_ID`, `FETCH_ID`, `WEB_SEARCH_ID`, `WEB_SCRAPE_OUTPUT_NAME` (`"web-scrape"`, the fenced-block path's output name) and the predicates `is_web_egress_tool` / `is_web_egress_output`. The executors, the trust classifier, the sub-agent network deny list, the guarded-tools default, the TUI tool view and the microcompact low-value set derive from it, so a new web-egress tool cannot be missed by one consumer. `web_search` therefore counts in the `Web` rate-limit bucket (`tool_category`).

### Key Invariants

- See `008-mcp/spec.md` for the complete invariant list
- NEVER let quota exhaustion silently drop a tool call — always return `quota_blocked`
- OAP rules are merged at startup — runtime changes require restart

## Canonical Tool Identity (#7154)

`zeph_tools::tool_id` exports `ToolMatchKey` (trim, strip `(...)`, lowercase, `shell`/`sh` -> `bash`), `SHELL_TOOL_ALIASES` and `argument_pattern`. Sub-agent filtering, hook matching and the orchestration router compare keys; `policy.rs` reads `SHELL_TOOL_ALIASES` but keeps mapping to `shell` for glob rules (a `tool = "shell*"` rule still denies `bash`).
- NEVER duplicate the alias table; extend `SHELL_TOOL_ALIASES`.

## `ask_user` Built-in Tool (#6912, spec 090)

- `ask_user` is an agent built-in like `compress_context`: answered in the agent loop, never reaching hooks, gates or executors, and listed only while `[tools.ask_user] enabled = true` (default off) and the turn can reach a person (spec 090 FR-011).
- `[tools.permissions]` applies to every agent built-in (`start_focus`, `complete_focus`, `compress_context`, `request_compaction`, `skill_state_patch`, `ask_user`; #7123). A built-in whose rules are all `Deny` (`is_fully_denied`) is absent from the tool list. At dispatch `Agent::builtin_denied` blocks a call before its handler when the tool has rules and `check` returns `Deny`, mirroring `TrustGateExecutor::check_trust` (a tool without rules is unaffected, `Full` autonomy ignores the rules); a rule resolving to `Ask` runs the built-in without a confirmation prompt, and under `ReadOnly` autonomy `builtin_denied` follows `PermissionPolicy::check` (a tool with rules is denied unless it is in the read-only set); the reply is the failed `Error: <tool> is denied by [tools.permissions]`, an `ask_user` call never reaches the channel or uses a question slot.
- Calls the pre-exec, quota or repeat gates refused get a failed reply and never reach the user. The result carries `ClaimSource::UserAnswer` (native provenance, `LocalUntrusted`) and bypasses the tool-output sanitizer: the answer already took the incoming-channel-message path at its choke point.
- Subagents run `zeph-subagent::run_agent_loop` with executor tools only, so they never see the tool.
- NEVER offer `ask_user` while disabled or when `ask_user_offered()` is false; NEVER route its answer through the tool-output PII scrub.
