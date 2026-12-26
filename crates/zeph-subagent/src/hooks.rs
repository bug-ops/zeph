// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Lifecycle hooks for sub-agents.
//!
//! Hooks are shell commands or MCP tool calls executed at specific points in a
//! sub-agent's or main agent's lifecycle. Per-agent frontmatter supports `PreToolUse`
//! and `PostToolUse` hooks via the `hooks` section. Config-level events include
//! `CwdChanged`, `FileChanged`, and `PermissionDenied`.
//!
//! # Hook actions
//!
//! - `type = "command"` — runs a shell command via `sh -c`.
//! - `type = "mcp_tool"` — dispatches to an MCP server tool via [`McpDispatch`].
//!
//! # Security
//!
//! All shell hook commands are run via `sh -c` with a **cleared** environment. Only `PATH`
//! from the parent process is preserved, and the hook-specific `ZEPH_*` variables are
//! added explicitly. This prevents accidental secret leakage from the parent environment.
//!
//! # Execution order
//!
//! Hooks within a matcher are run sequentially. `fail_closed = true` hooks abort on the
//! first error; `fail_closed = false` (default) log the error and continue.
//!
//! # `PostToolUse` stdout replacement
//!
//! Shell hooks for `PostToolUse` events may emit a JSON object to stdout to replace the
//! tool output seen by the agent. The JSON must contain:
//!
//! ```json
//! { "hookSpecificOutput": { "updatedToolOutput": "replacement text" } }
//! ```
//!
//! If `updatedToolOutput` is `null` or absent, or stdout is empty / not valid JSON, the
//! original tool output is preserved (backward compatible). Hook stdout is capped at 1 MiB
//! to prevent memory exhaustion; output exceeding the cap is silently truncated and treated
//! as if no substitution was requested.
//!
//! # Hook stdin (`PostToolUse`)
//!
//! For `PostToolUse` and `PostToolUseFailure` events, a JSON context object is written to
//! the hook process's stdin:
//!
//! ```json
//! {
//!   "tool_name": "Shell",
//!   "tool_args": { ... },
//!   "session_id": "abc123",
//!   "duration_ms": 142,
//!   "tool_output": "command output here"
//! }
//! ```
//!
//! `tool_error` replaces `tool_output` for failure events. Hooks that do not read stdin
//! are unaffected — the pipe is closed when the child ignores it.
//!
//! # Examples
//!
//! ```rust,no_run
//! use std::collections::HashMap;
//! use zeph_subagent::{HookDef, HookAction, fire_hooks};
//!
//! async fn run() {
//!     let hooks = vec![HookDef {
//!         action: HookAction::Command { command: "true".to_owned() },
//!         timeout_secs: 5,
//!         fail_closed: false,
//!         r#if: None,
//!     }];
//!     fire_hooks(&hooks, &HashMap::new(), None, None).await.unwrap();
//! }
//! ```

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::time::Duration;

use serde::Serialize;
use thiserror::Error;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio::time::timeout;
use zeph_tools::tool_id::ToolMatchKey;

pub use zeph_config::{HookAction, HookDef, HookMatcher, SubagentHooks};

// ── Hook output types ─────────────────────────────────────────────────────────

/// Structured output captured from a hook's stdout.
///
/// Only populated for shell `PostToolUse` hooks; MCP hooks always produce
/// `updated_tool_output: None`.
#[derive(Debug, Default)]
pub struct HookOutput {
    /// Replacement text for the tool output, when the hook requests a substitution.
    ///
    /// `None` means the original tool output is preserved.
    pub updated_tool_output: Option<String>,
}

/// Aggregate result of executing one or more hooks in sequence.
///
/// Callers that do not need the output can ignore this and check only for `Err`.
#[derive(Debug, Default)]
pub struct HookRunResult {
    /// Merged output from the hook sequence. When multiple hooks emit
    /// `updatedToolOutput`, the last non-`None` value wins.
    pub output: HookOutput,
}

// ── Hook stdin payload ────────────────────────────────────────────────────────

/// Context serialized to hook stdin for `PostToolUse` and `PostToolUseFailure` events.
///
/// The `tool_output` field is present for success events; `tool_error` is present
/// for failure events. Both are `Option` with `skip_serializing_if` so only the
/// relevant field appears in the JSON written to stdin.
///
/// # Payload consistency contract
///
/// Agent context is delivered **two ways**:
/// - **All hook events**: `ZEPH_AGENT_TYPE` and (when available) `ZEPH_AGENT_ID` env vars.
/// - **`PostToolUse` only**: `agent_id` and `agent_type` fields in this stdin JSON object.
///
/// `file_changed`, `cwd_changed`, and `turn_complete` hooks receive agent context via env
/// vars only — no stdin JSON is written for those events.
#[derive(Debug, Serialize)]
pub struct PostToolUseHookInput<'a> {
    /// Name of the tool that was invoked.
    pub tool_name: &'a str,
    /// Arguments passed to the tool (the parsed JSON value).
    pub tool_args: &'a serde_json::Value,
    /// Conversation / session identifier, if available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<&'a str>,
    /// Wall-clock time the tool took to execute, in milliseconds.
    pub duration_ms: u64,
    /// Tool output text (success path). Absent for failure events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_output: Option<&'a str>,
    /// Tool error text (failure path). Absent for success events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_error: Option<&'a str>,
    /// The agent's stable identifier: `conversation_id` for the main agent,
    /// `task_id` for sub-agents. Absent when no conversation has been bound yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<&'a str>,
    /// Discriminator for the agent that fired this hook.
    pub agent_type: HookAgentType,
}

/// Maximum number of bytes read from hook stdout before truncation.
const HOOK_STDOUT_CAP: usize = 1024 * 1024; // 1 MiB

// ── McpDispatch ───────────────────────────────────────────────────────────────

/// Abstraction over MCP tool dispatch used by hooks.
///
/// This trait decouples `zeph-subagent` from `zeph-mcp`, allowing the hook
/// executor to call MCP tools without a direct crate dependency. Implementors
/// are provided by `zeph-core` at the call site.
///
/// # Errors
///
/// Returns an error string if the tool call fails for any reason (server not
/// found, policy violation, timeout, etc.).
pub trait McpDispatch: Send + Sync {
    /// Call a tool on the named MCP server with the given JSON arguments.
    fn call_tool<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        args: serde_json::Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send + 'a>,
    >;
}

// ── Conditional `if` filter ───────────────────────────────────────────────────

/// Evaluate a `HookDef.r#if` condition string against the triggering tool name.
///
/// The condition must be a `key:value` string. Only the `tool` key is supported:
/// `tool:<token>` matches when `tool_name` is `Some` and **contains** `<token>`.
///
/// Returns `false` (fail-closed) in all of these cases:
/// - The condition has no `:` separator.
/// - The key is not `tool`.
/// - The token after `tool:` is empty.
/// - `tool_name` is `None` (no tool context at this event).
/// - `tool_name` is `Some("")` (start/stop lifecycle events pass an empty tool name).
///
/// A `warn!` is emitted once for unknown keys and malformed conditions so that
/// misconfigured hooks surface in logs without aborting hook dispatch.
///
/// # Examples
///
/// ```
/// use zeph_subagent::hook_if_matches;
///
/// assert!(hook_if_matches("tool:shell", Some("shell")));
/// assert!(hook_if_matches("tool:sh", Some("shell")));  // substring rule
/// assert!(!hook_if_matches("tool:shell", Some("python")));
/// assert!(!hook_if_matches("tool:shell", None));       // no tool context
/// assert!(!hook_if_matches("tool:", Some("shell")));   // empty token → fail-closed
/// assert!(!hook_if_matches("bad", Some("shell")));     // no colon → fail-closed
/// ```
#[must_use]
pub fn hook_if_matches(condition: &str, tool_name: Option<&str>) -> bool {
    let Some((key, value)) = condition.split_once(':') else {
        tracing::warn!(
            condition,
            "hook `if` condition has no `:` separator — skipping hook (fail-closed)"
        );
        return false;
    };

    match key {
        "tool" => {
            if value.is_empty() {
                tracing::warn!(
                    condition,
                    "hook `if` condition has empty token after `tool:` — skipping hook (fail-closed)"
                );
                return false;
            }
            tool_name
                .is_some_and(|t| !t.is_empty() && token_matches(value, t, &ToolMatchKey::new(t)))
        }
        unknown => {
            tracing::warn!(
                key = unknown,
                condition,
                "hook `if` condition uses unknown key — skipping hook (fail-closed)"
            );
            false
        }
    }
}

// ── Error ─────────────────────────────────────────────────────────────────────

/// Errors that can occur when executing a lifecycle hook.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum HookError {
    /// The shell command exited with a non-zero status code.
    #[error("hook command failed (exit code {code}): {command}")]
    NonZeroExit { command: String, code: i32 },

    /// The shell command did not complete within its configured `timeout_secs`.
    #[error("hook command timed out after {timeout_secs}s: {command}")]
    Timeout { command: String, timeout_secs: u64 },

    /// The shell could not be spawned or an I/O error occurred while waiting.
    #[error("hook I/O error for command '{command}': {source}")]
    Io {
        command: String,
        #[source]
        source: std::io::Error,
    },

    /// An `mcp_tool` hook was configured but no MCP manager is available.
    #[error(
        "mcp_tool hook requires an MCP manager but none was provided (server={server}, tool={tool})"
    )]
    McpUnavailable { server: String, tool: String },

    /// The MCP tool call returned an error.
    #[error("mcp_tool hook failed (server={server}, tool={tool}): {reason}")]
    McpToolFailed {
        server: String,
        tool: String,
        reason: String,
    },
}

// ── Matching ──────────────────────────────────────────────────────────────────

/// Return all hook definitions from `matchers` whose patterns match `tool_name`.
///
/// Matching rules:
/// - Each [`HookMatcher`]`.matcher` is a `|`-separated list of tokens.
/// - A token matches if `tool_name` **contains** the token (case-sensitive substring), **or**
///   the token and `tool_name` name the same tool: case-insensitive, argument patterns such
///   as `Bash(cargo *)` ignored, `shell`/`sh`/`bash` treated as one tool. The second rule is
///   additive, so no substring match is lost.
/// - Empty tokens are ignored.
///
/// # Examples
///
/// ```rust
/// use zeph_subagent::{HookDef, HookAction, HookMatcher, matching_hooks};
///
/// let hook = HookDef { action: HookAction::Command { command: "echo hi".to_owned() }, timeout_secs: 30, fail_closed: false, r#if: None };
/// let matchers = vec![HookMatcher { matcher: "Edit|Write".to_owned(), hooks: vec![hook] }];
///
/// assert_eq!(matching_hooks(&matchers, "Edit").len(), 1);
/// assert!(matching_hooks(&matchers, "Shell").is_empty());
/// assert_eq!(matching_hooks(&matchers, "write").len(), 1); // case-insensitive
/// ```
#[must_use]
pub fn matching_hooks<'a>(matchers: &'a [HookMatcher], tool_name: &str) -> Vec<&'a HookDef> {
    let key = ToolMatchKey::new(tool_name);
    let mut result = Vec::new();
    for m in matchers {
        let matched = m
            .matcher
            .split('|')
            .filter(|token| !token.is_empty())
            .any(|token| token_matches(token, tool_name, &key));
        if matched {
            result.extend(m.hooks.iter());
        }
    }
    result
}

// ── Hook env helpers ──────────────────────────────────────────────────────────

/// Additive hook-token rule: the legacy case-sensitive substring test OR canonical tool-id
/// equality (case-insensitive, argument patterns stripped, shell aliases resolved).
fn token_matches(token: &str, tool_name: &str, tool_key: &ToolMatchKey) -> bool {
    tool_name.contains(token) || tool_key.matches(token)
}

/// Maximum byte length of `ZEPH_TOOL_ARGS_JSON` to avoid `E2BIG` when spawning hook processes.
///
/// OS `ARG_MAX` is ~1 MB on macOS and ~2 MB on Linux; staying well below that avoids `E2BIG`.
pub const TOOL_ARGS_JSON_LIMIT: zeph_common::text::ByteLimit =
    zeph_common::text::ByteLimit::new(64 * 1024);

/// Build the common hook environment variables shared by all hook dispatch sites.
///
/// Sets `ZEPH_TOOL_NAME` and `ZEPH_TOOL_ARGS_JSON`. The serialized `tool_input` is
/// truncated to [`TOOL_ARGS_JSON_LIMIT`] bytes at a valid UTF-8 boundary when it
/// would exceed the OS `ARG_MAX` limit.
///
/// Callers should extend the returned map with site-specific variables such as
/// `ZEPH_AGENT_ID`, `ZEPH_AGENT_NAME`, or `ZEPH_SESSION_ID`.
///
/// # Examples
///
/// ```
/// use zeph_subagent::make_base_hook_env;
///
/// let env = make_base_hook_env("Edit", &serde_json::Value::Null);
/// assert_eq!(env["ZEPH_TOOL_NAME"], "Edit");
/// assert!(env.contains_key("ZEPH_TOOL_ARGS_JSON"));
/// ```
#[must_use]
pub fn make_base_hook_env(
    tool_name: &str,
    tool_input: &serde_json::Value,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert("ZEPH_TOOL_NAME".to_owned(), tool_name.to_owned());

    let raw = serde_json::to_string(tool_input).unwrap_or_default();
    let args_json = if raw.len() > TOOL_ARGS_JSON_LIMIT.get() {
        tracing::warn!(
            tool = tool_name,
            len = raw.len(),
            limit = TOOL_ARGS_JSON_LIMIT.get(),
            "ZEPH_TOOL_ARGS_JSON truncated for hook dispatch"
        );
        format!(
            "{}…",
            zeph_common::text::truncate_to_bytes_ref(&raw, TOOL_ARGS_JSON_LIMIT)
        )
    } else {
        raw
    };
    env.insert("ZEPH_TOOL_ARGS_JSON".to_owned(), args_json);

    env
}

/// Builds the tool-result text returned to the model when a fail-closed `PreToolUse` hook
/// blocks `tool_name`.
///
/// Deliberately omits the hook command and its error: tool results of sub-agents are not
/// credential-scrubbed, so hook details could leak secrets to the provider. Callers log the
/// failure via `tracing` instead.
#[must_use]
pub fn pre_tool_block_message(tool_name: &str) -> String {
    format!("[blocked] PreToolUse hook blocked tool `{tool_name}`")
}

// ── Execution ─────────────────────────────────────────────────────────────────

/// Execute a list of hook definitions, setting the provided environment variables.
///
/// Hooks are run sequentially. If a hook has `fail_closed = true` and fails,
/// execution stops immediately and `Err` is returned. Otherwise errors are logged
/// and execution continues.
///
/// The optional `stdin_json` bytes are written to the hook process's stdin before
/// it runs (shell hooks only). Pass `None` for hooks that do not require context
/// on stdin (e.g., `PreToolUse`). MCP hooks never receive stdin data.
///
/// When multiple shell hooks run in sequence and emit `updatedToolOutput`, the last
/// non-`None` value wins. If a fail-closed hook aborts after a previous hook already
/// produced a replacement, the prior replacement is preserved in the returned error
/// path — callers should discard `HookRunResult` on `Err` if appropriate for their
/// use-case, but the struct always reflects what was captured before the abort.
///
/// The `mcp` parameter provides MCP tool dispatch for `type = "mcp_tool"` hooks.
/// Pass `None` when no MCP manager is available; `mcp_tool` hooks will fail with
/// [`HookError::McpUnavailable`] (respecting `fail_closed`).
///
/// # Errors
///
/// Returns [`HookError`] if a fail-closed hook exits non-zero, times out, or the
/// MCP call fails.
#[tracing::instrument(name = "subagent.hooks.fire", skip_all, fields(hook_count = hooks.len()))]
pub async fn fire_hooks<S: BuildHasher>(
    hooks: &[HookDef],
    env: &HashMap<String, String, S>,
    mcp: Option<&dyn McpDispatch>,
    stdin_json: Option<&[u8]>,
) -> Result<HookRunResult, HookError> {
    let tool_name = env.get("ZEPH_TOOL_NAME").map(String::as_str);
    let mut run_result = HookRunResult::default();
    for hook in hooks {
        // Evaluate the optional `if` condition before dispatching.
        if hook.r#if.as_ref().is_some_and(|cond| {
            let matches = hook_if_matches(cond, tool_name);
            if !matches {
                tracing::debug!(
                    condition = cond.as_str(),
                    "hook `if` condition did not match — skipping"
                );
            }
            !matches
        }) {
            continue;
        }

        // For chaining: pass the already-replaced output as the new stdin so each
        // subsequent hook sees the current (potentially substituted) output.
        let effective_stdin = run_result
            .output
            .updated_tool_output
            .as_deref()
            .map(str::as_bytes)
            .or(stdin_json);
        let result = fire_single_hook(hook, env, mcp, effective_stdin).await;
        match result {
            Ok(hook_output) => {
                if hook_output.updated_tool_output.is_some() {
                    run_result.output.updated_tool_output = hook_output.updated_tool_output;
                }
            }
            Err(e) if hook.fail_closed => {
                tracing::error!(
                    error = %e,
                    "fail-closed hook failed — aborting"
                );
                return Err(e);
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "hook failed (fail_open) — continuing"
                );
            }
        }
    }
    Ok(run_result)
}

#[tracing::instrument(name = "subagent.hooks.single", skip_all)]
async fn fire_single_hook<S: BuildHasher>(
    hook: &HookDef,
    env: &HashMap<String, String, S>,
    mcp: Option<&dyn McpDispatch>,
    stdin_json: Option<&[u8]>,
) -> Result<HookOutput, HookError> {
    match &hook.action {
        HookAction::Command { command } => {
            fire_shell_hook(command, hook.timeout_secs, env, stdin_json).await
        }
        HookAction::McpTool { server, tool, args } => {
            let dispatcher = mcp.ok_or_else(|| HookError::McpUnavailable {
                server: server.clone(),
                tool: tool.clone(),
            })?;
            let call_fut = dispatcher.call_tool(server, tool, args.clone());
            match timeout(Duration::from_secs(hook.timeout_secs), call_fut).await {
                Ok(Ok(_)) => {
                    // MCP hooks produce no stdout — output substitution is not supported.
                    Ok(HookOutput::default())
                }
                Ok(Err(reason)) => Err(HookError::McpToolFailed {
                    server: server.clone(),
                    tool: tool.clone(),
                    reason,
                }),
                Err(_) => Err(HookError::Timeout {
                    command: format!("mcp_tool:{server}/{tool}"),
                    timeout_secs: hook.timeout_secs,
                }),
            }
        }
        _ => Ok(HookOutput::default()),
    }
}

#[tracing::instrument(name = "subagent.hooks.shell", skip_all, fields(timeout_secs))]
async fn fire_shell_hook<S: BuildHasher>(
    command: &str,
    timeout_secs: u64,
    env: &HashMap<String, String, S>,
    stdin_json: Option<&[u8]>,
) -> Result<HookOutput, HookError> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt as _;

    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command);
    // SEC-H-002: clear inherited env to prevent secret leakage, then set only hook vars.
    cmd.env_clear();
    // Preserve minimal PATH so the shell can find standard tools.
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.stdin(if stdin_json.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    // Capture stdout to parse potential updatedToolOutput JSON.
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::null());
    // A cancelled sub-agent drops the hook mid-run; the timeout below no longer guards it then.
    cmd.kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| HookError::Io {
        command: command.to_owned(),
        source: e,
    })?;

    // Write stdin before awaiting child exit to avoid deadlock on full pipes.
    // Drop the handle to close the pipe so the child gets EOF when it stops reading.
    if let Some(bytes) = stdin_json
        && let Some(mut stdin_handle) = child.stdin.take()
        && let Err(e) = stdin_handle.write_all(bytes).await
    {
        tracing::warn!(
            command,
            error = %e,
            "failed to write stdin to hook — continuing without stdin data"
        );
    }

    // Wait for process exit with a timeout, then read stdout. Sequential order avoids the
    // deadlock where read_fut blocks on EOF while kill() is gated behind join! completion.
    let stdout_handle = child.stdout.take();
    match timeout(Duration::from_secs(timeout_secs), child.wait()).await {
        Ok(Ok(status)) => {
            let mut stdout_bytes = Vec::new();
            if let Some(handle) = stdout_handle {
                let mut limited = handle.take(HOOK_STDOUT_CAP as u64 + 1);
                let _ = limited.read_to_end(&mut stdout_bytes).await;
            }
            if status.success() {
                Ok(parse_hook_stdout(command, &stdout_bytes))
            } else {
                Err(HookError::NonZeroExit {
                    command: command.to_owned(),
                    code: status.code().unwrap_or(-1),
                })
            }
        }
        Ok(Err(e)) => Err(HookError::Io {
            command: command.to_owned(),
            source: e,
        }),
        Err(_) => {
            // SEC-H-004: explicitly kill child on timeout to prevent orphan processes.
            let _ = child.kill().await;
            Err(HookError::Timeout {
                command: command.to_owned(),
                timeout_secs,
            })
        }
    }
}

/// Parse hook stdout bytes into a [`HookOutput`].
///
/// Returns a default (no substitution) value on any parse error to preserve
/// backward compatibility with hooks that write non-JSON to stdout.
fn parse_hook_stdout(command: &str, bytes: &[u8]) -> HookOutput {
    if bytes.is_empty() {
        return HookOutput::default();
    }
    if bytes.len() > HOOK_STDOUT_CAP {
        tracing::warn!(
            command,
            bytes = bytes.len(),
            cap = HOOK_STDOUT_CAP,
            "hook stdout exceeds 1 MiB cap — treating as no substitution"
        );
        return HookOutput::default();
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        tracing::warn!(command, "hook stdout is not valid UTF-8 — no substitution");
        return HookOutput::default();
    };
    // Silent on JSON parse failure: backward compat — hooks may write human-readable output.
    let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else {
        return HookOutput::default();
    };
    let updated = json
        .get("hookSpecificOutput")
        .and_then(|h| h.get("updatedToolOutput"));

    match updated {
        None | Some(serde_json::Value::Null) => HookOutput::default(),
        Some(serde_json::Value::String(s)) => HookOutput {
            updated_tool_output: Some(s.clone()),
        },
        Some(other) => {
            tracing::warn!(
                command,
                kind = other
                    .is_object()
                    .then_some("object")
                    .or_else(|| other.is_array().then_some("array"))
                    .or_else(|| other.is_number().then_some("number"))
                    .or_else(|| other.is_boolean().then_some("boolean"))
                    .unwrap_or("unknown"),
                "hookSpecificOutput.updatedToolOutput has unexpected type — no substitution"
            );
            HookOutput::default()
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

// ── Agent context and tool-hook dispatch ──────────────────────────────────────

/// Which kind of agent fires a hook.
///
/// Serialized as `"main"` / `"subagent"`, the value hook scripts see in the `agent_type`
/// stdin field and the `ZEPH_AGENT_TYPE` environment variable.
///
/// # Examples
///
/// ```
/// use zeph_subagent::hooks::HookAgentType;
///
/// assert_eq!(HookAgentType::Main.as_str(), "main");
/// assert_eq!(serde_json::to_string(&HookAgentType::Subagent).unwrap(), "\"subagent\"");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HookAgentType {
    /// The main agent loop (tier loop and inline orchestration loop).
    Main,
    /// A spawned sub-agent.
    Subagent,
}

impl HookAgentType {
    /// The wire value of this agent type.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Subagent => "subagent",
        }
    }
}

/// Identity of the agent firing a hook: the single source of the agent-context environment
/// variables and stdin fields, so every dispatch site reports it the same way.
///
/// # Examples
///
/// ```
/// use zeph_subagent::hooks::HookAgentCtx;
///
/// let env = HookAgentCtx::subagent("task-1", "bot").lifecycle_env();
/// assert_eq!(env["ZEPH_AGENT_TYPE"], "subagent");
/// assert_eq!(env["ZEPH_AGENT_ID"], "task-1");
/// assert_eq!(env["ZEPH_AGENT_NAME"], "bot");
/// ```
#[derive(Debug, Clone, Copy)]
pub struct HookAgentCtx<'a> {
    /// Kind of agent.
    pub agent_type: HookAgentType,
    /// Stable agent identifier: the conversation id (main) or the task id (sub-agent).
    pub agent_id: Option<&'a str>,
    /// Agent definition name; sub-agents only.
    pub agent_name: Option<&'a str>,
    /// Conversation / session identifier handed to tool hooks.
    pub session_id: Option<&'a str>,
}

impl<'a> HookAgentCtx<'a> {
    /// Context of the main agent; the conversation id doubles as agent id and session id.
    #[must_use]
    pub const fn main(session_id: Option<&'a str>) -> Self {
        Self {
            agent_type: HookAgentType::Main,
            agent_id: session_id,
            agent_name: None,
            session_id,
        }
    }

    /// Context of a sub-agent identified by its task id and definition name.
    #[must_use]
    pub const fn subagent(task_id: &'a str, agent_name: &'a str) -> Self {
        Self {
            agent_type: HookAgentType::Subagent,
            agent_id: Some(task_id),
            agent_name: Some(agent_name),
            session_id: None,
        }
    }

    /// Insert `ZEPH_AGENT_TYPE` and, when known, `ZEPH_AGENT_ID` and `ZEPH_AGENT_NAME`.
    pub fn insert_agent_vars(&self, env: &mut HashMap<String, String>) {
        env.insert(
            "ZEPH_AGENT_TYPE".to_owned(),
            self.agent_type.as_str().to_owned(),
        );
        if let Some(id) = self.agent_id {
            env.insert("ZEPH_AGENT_ID".to_owned(), id.to_owned());
        }
        if let Some(name) = self.agent_name {
            env.insert("ZEPH_AGENT_NAME".to_owned(), name.to_owned());
        }
    }

    /// Environment for a `PreToolUse`/`PostToolUse` hook on one tool call.
    #[must_use]
    pub fn tool_env(
        &self,
        tool_name: &str,
        tool_input: &serde_json::Value,
    ) -> HashMap<String, String> {
        let mut env = make_base_hook_env(tool_name, tool_input);
        if let Some(sid) = self.session_id {
            env.insert("ZEPH_SESSION_ID".to_owned(), sid.to_owned());
        }
        self.insert_agent_vars(&mut env);
        env
    }

    /// Environment for a lifecycle hook (start, stop) that is not tied to a tool call.
    #[must_use]
    pub fn lifecycle_env(&self) -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert("ZEPH_TOOL_NAME".to_owned(), String::new());
        self.insert_agent_vars(&mut env);
        env
    }
}

/// The `PreToolUse` hooks that match one tool call, with their environment, ready to fire.
///
/// Shared by the main tier loop (which fires many of these concurrently), the inline
/// orchestration loop and the sub-agent loop, so all three build the same hook environment
/// and run the same `core.hooks.pre_tool_use` span.
#[derive(Debug)]
pub struct PreToolHookCall {
    hooks: Vec<HookDef>,
    env: HashMap<String, String>,
    agent_type: HookAgentType,
}

impl PreToolHookCall {
    /// Select the hooks in `pre_hooks` matching `tool_name`; `None` when none match.
    #[must_use]
    pub fn prepare(
        pre_hooks: &[HookMatcher],
        tool_name: &str,
        tool_input: &serde_json::Value,
        ctx: HookAgentCtx<'_>,
    ) -> Option<Self> {
        let hooks: Vec<HookDef> = matching_hooks(pre_hooks, tool_name)
            .into_iter()
            .cloned()
            .collect();
        if hooks.is_empty() {
            return None;
        }
        Some(Self {
            hooks,
            env: ctx.tool_env(tool_name, tool_input),
            agent_type: ctx.agent_type,
        })
    }

    /// Fire the selected hooks.
    ///
    /// # Errors
    ///
    /// Returns the hook error only when a `fail_closed` hook fails; fail-open failures are
    /// swallowed by [`fire_hooks`].
    pub async fn fire(
        &self,
        tool_name: &str,
        mcp: Option<&dyn McpDispatch>,
    ) -> Result<HookRunResult, HookError> {
        use tracing::Instrument as _;
        fire_hooks(&self.hooks, &self.env, mcp, None)
            .instrument(tracing::info_span!(
                "core.hooks.pre_tool_use",
                tool = %tool_name,
                agent_type = self.agent_type.as_str()
            ))
            .await
    }
}

/// The `PostToolUse` hooks that match one tool call, with their environment and stdin context.
///
/// Shared by every tool loop so all report the same agent context, duration env,
/// `core.hooks.post_tool_use` span and `updated_tool_output` replacement.
#[derive(Debug)]
pub struct PostToolHookCall {
    hooks: Vec<HookDef>,
    env: HashMap<String, String>,
    tool_input: serde_json::Value,
    agent_type: HookAgentType,
    agent_id: Option<String>,
    session_id: Option<String>,
}

impl PostToolHookCall {
    /// Select the hooks in `post_hooks` matching `tool_name`; `None` when none match.
    #[must_use]
    pub fn prepare(
        post_hooks: &[HookMatcher],
        tool_name: &str,
        tool_input: &serde_json::Value,
        ctx: HookAgentCtx<'_>,
    ) -> Option<Self> {
        let hooks: Vec<HookDef> = matching_hooks(post_hooks, tool_name)
            .into_iter()
            .cloned()
            .collect();
        if hooks.is_empty() {
            return None;
        }
        Some(Self {
            hooks,
            env: ctx.tool_env(tool_name, tool_input),
            tool_input: tool_input.clone(),
            agent_type: ctx.agent_type,
            agent_id: ctx.agent_id.map(str::to_owned),
            session_id: ctx.session_id.map(str::to_owned),
        })
    }

    /// Fire the selected hooks (fail-open) and apply an `updated_tool_output` replacement to
    /// a successful `result` that carries output.
    pub async fn fire(
        &self,
        tool_name: &str,
        duration: std::time::Duration,
        result: &mut Result<Option<zeph_tools::ToolOutput>, zeph_tools::ToolError>,
        mcp: Option<&dyn McpDispatch>,
    ) {
        use tracing::Instrument as _;
        let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let mut env = self.env.clone();
        env.insert("ZEPH_TOOL_DURATION_MS".to_owned(), duration_ms.to_string());

        let tool_error_text = result.as_ref().err().map(ToString::to_string);
        let hook_input = PostToolUseHookInput {
            tool_name,
            tool_args: &self.tool_input,
            session_id: self.session_id.as_deref(),
            duration_ms,
            tool_output: match result {
                Ok(Some(out)) => Some(out.summary.as_str()),
                _ => None,
            },
            tool_error: tool_error_text.as_deref(),
            agent_id: self.agent_id.as_deref(),
            agent_type: self.agent_type,
        };
        let stdin_bytes = match serde_json::to_vec(&hook_input) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                tracing::warn!(error = %e, tool = %tool_name, "PostToolUse hook stdin serialization failed");
                None
            }
        };

        match fire_hooks(&self.hooks, &env, mcp, stdin_bytes.as_deref())
            .instrument(tracing::info_span!(
                "core.hooks.post_tool_use",
                tool = %tool_name,
                agent_type = self.agent_type.as_str()
            ))
            .await
        {
            Ok(run_result) => {
                if let Some(replacement) = run_result.output.updated_tool_output
                    && let Ok(Some(out)) = result
                {
                    tracing::debug!(
                        tool = %tool_name,
                        original_len = out.summary.len(),
                        replacement_len = replacement.len(),
                        "PostToolUse hook replaced tool output"
                    );
                    out.summary = replacement;
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, tool = %tool_name, "PostToolUse hook failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    fn cmd_hook(command: &str, fail_closed: bool, timeout_secs: u64) -> HookDef {
        HookDef {
            action: HookAction::Command {
                command: command.to_owned(),
            },
            timeout_secs,
            fail_closed,
            r#if: None,
        }
    }

    fn make_matcher(matcher: &str, hooks: Vec<HookDef>) -> HookMatcher {
        HookMatcher {
            matcher: matcher.to_owned(),
            hooks,
        }
    }

    // ── matching_hooks ────────────────────────────────────────────────────────

    #[test]
    fn matching_hooks_exact_name() {
        let hook = cmd_hook("echo hi", false, 30);
        let matchers = vec![make_matcher("Edit", vec![hook.clone()])];
        let result = matching_hooks(&matchers, "Edit");
        assert_eq!(result.len(), 1);
        assert_matches!(&result[0].action, HookAction::Command { command } if command == "echo hi"
        );
    }

    #[test]
    fn matching_hooks_substring() {
        let hook = cmd_hook("echo sub", false, 30);
        let matchers = vec![make_matcher("Edit", vec![hook.clone()])];
        let result = matching_hooks(&matchers, "EditFile");
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn matching_hooks_pipe_separated() {
        let h1 = cmd_hook("echo e", false, 30);
        let h2 = cmd_hook("echo w", false, 30);
        let matchers = vec![
            make_matcher("Edit|Write", vec![h1.clone()]),
            make_matcher("Shell", vec![h2.clone()]),
        ];
        let result_edit = matching_hooks(&matchers, "Edit");
        assert_eq!(result_edit.len(), 1);

        let result_shell = matching_hooks(&matchers, "Shell");
        assert_eq!(result_shell.len(), 1);

        let result_none = matching_hooks(&matchers, "Read");
        assert!(result_none.is_empty());
    }

    #[test]
    fn matching_hooks_no_match() {
        let hook = cmd_hook("echo nope", false, 30);
        let matchers = vec![make_matcher("Edit", vec![hook])];
        let result = matching_hooks(&matchers, "Shell");
        assert!(result.is_empty());
    }

    #[test]
    fn matching_hooks_empty_token_ignored() {
        let hook = cmd_hook("echo empty", false, 30);
        let matchers = vec![make_matcher("|Edit|", vec![hook])];
        let result = matching_hooks(&matchers, "Edit");
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn matching_hooks_multiple_matchers_both_match() {
        let h1 = cmd_hook("echo 1", false, 30);
        let h2 = cmd_hook("echo 2", false, 30);
        let matchers = vec![
            make_matcher("Shell", vec![h1]),
            make_matcher("Shell", vec![h2]),
        ];
        let result = matching_hooks(&matchers, "Shell");
        assert_eq!(result.len(), 2);
    }

    // ── fire_hooks ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn fire_hooks_success() {
        let hooks = vec![cmd_hook("true", false, 5)];
        let env = HashMap::new();
        assert!(fire_hooks(&hooks, &env, None, None).await.is_ok());
    }

    #[tokio::test]
    async fn fire_hooks_fail_open_continues() {
        let hooks = vec![
            cmd_hook("false", false, 5), // fail open
            cmd_hook("true", false, 5),  // should still run
        ];
        let env = HashMap::new();
        assert!(fire_hooks(&hooks, &env, None, None).await.is_ok());
    }

    #[tokio::test]
    async fn fire_hooks_fail_closed_returns_err() {
        let hooks = vec![cmd_hook("false", true, 5)];
        let env = HashMap::new();
        let result = fire_hooks(&hooks, &env, None, None).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_matches!(err, HookError::NonZeroExit { .. });
    }

    #[tokio::test]
    async fn fire_hooks_timeout() {
        let hooks = vec![cmd_hook("sleep 10", true, 1)];
        let env = HashMap::new();
        let result = fire_hooks(&hooks, &env, None, None).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_matches!(err, HookError::Timeout { .. });
    }

    #[tokio::test]
    async fn fire_hooks_env_passed() {
        let hooks = vec![cmd_hook(r#"test "$ZEPH_TEST_VAR" = "hello""#, true, 5)];
        let mut env = HashMap::new();
        env.insert("ZEPH_TEST_VAR".to_owned(), "hello".to_owned());
        assert!(fire_hooks(&hooks, &env, None, None).await.is_ok());
    }

    #[tokio::test]
    async fn fire_hooks_empty_list_ok() {
        let env = HashMap::new();
        assert!(fire_hooks(&[], &env, None, None).await.is_ok());
    }

    #[tokio::test]
    async fn fire_hooks_mcp_unavailable_fail_open() {
        let hooks = vec![HookDef {
            action: HookAction::McpTool {
                server: "srv".into(),
                tool: "t".into(),
                args: serde_json::Value::Null,
            },
            timeout_secs: 5,
            fail_closed: false,
            r#if: None,
        }];
        let env = HashMap::new();
        // fail_open: should succeed even though MCP is unavailable
        assert!(fire_hooks(&hooks, &env, None, None).await.is_ok());
    }

    #[tokio::test]
    async fn fire_hooks_mcp_unavailable_fail_closed() {
        let hooks = vec![HookDef {
            action: HookAction::McpTool {
                server: "srv".into(),
                tool: "t".into(),
                args: serde_json::Value::Null,
            },
            timeout_secs: 5,
            fail_closed: true,
            r#if: None,
        }];
        let env = HashMap::new();
        let result = fire_hooks(&hooks, &env, None, None).await;
        assert_matches!(result, Err(HookError::McpUnavailable { .. }));
    }

    // ── MCP dispatch tests (#3773) ────────────────────────────────────────────

    /// Stub MCP dispatch that records how many times it was called.
    struct CountingDispatch(std::sync::Arc<std::sync::atomic::AtomicU32>);

    impl McpDispatch for CountingDispatch {
        fn call_tool<'a>(
            &'a self,
            _server: &'a str,
            _tool: &'a str,
            _args: serde_json::Value,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send + 'a>,
        > {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(serde_json::Value::Null)))
        }
    }

    #[tokio::test]
    async fn fire_hooks_mcp_dispatch_called_when_provided() {
        let call_count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let dispatch = CountingDispatch(std::sync::Arc::clone(&call_count));

        let hooks = vec![HookDef {
            action: HookAction::McpTool {
                server: "srv".into(),
                tool: "t".into(),
                args: serde_json::Value::Null,
            },
            timeout_secs: 5,
            fail_closed: true,
            r#if: None,
        }];
        let env = HashMap::new();
        let result = fire_hooks(&hooks, &env, Some(&dispatch), None).await;
        assert!(
            result.is_ok(),
            "fire_hooks should succeed with mcp dispatch"
        );
        assert_eq!(
            call_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "MCP dispatch should have been called exactly once"
        );
    }

    // ── stdout replacement tests ──────────────────────────────────────────────

    #[tokio::test]
    async fn fire_hooks_stdout_replacement_json() {
        let cmd = r#"printf '{"hookSpecificOutput":{"updatedToolOutput":"replaced"}}'"#;
        let hooks = vec![cmd_hook(cmd, true, 5)];
        let env = HashMap::new();
        let result = fire_hooks(&hooks, &env, None, None).await.unwrap();
        assert_eq!(
            result.output.updated_tool_output.as_deref(),
            Some("replaced")
        );
    }

    #[tokio::test]
    async fn fire_hooks_stdout_empty_no_replacement() {
        let hooks = vec![cmd_hook("true", true, 5)];
        let env = HashMap::new();
        let result = fire_hooks(&hooks, &env, None, None).await.unwrap();
        assert!(result.output.updated_tool_output.is_none());
    }

    #[tokio::test]
    async fn fire_hooks_stdout_non_json_no_replacement() {
        let hooks = vec![cmd_hook("echo hello", true, 5)];
        let env = HashMap::new();
        let result = fire_hooks(&hooks, &env, None, None).await.unwrap();
        assert!(result.output.updated_tool_output.is_none());
    }

    #[tokio::test]
    async fn fire_hooks_stdout_null_updatedtooloutput_no_replacement() {
        let cmd = r#"printf '{"hookSpecificOutput":{"updatedToolOutput":null}}'"#;
        let hooks = vec![cmd_hook(cmd, true, 5)];
        let env = HashMap::new();
        let result = fire_hooks(&hooks, &env, None, None).await.unwrap();
        assert!(result.output.updated_tool_output.is_none());
    }

    #[tokio::test]
    async fn fire_hooks_stdin_passed_to_hook() {
        // Hook reads stdin and checks that "duration_ms" key is present in the JSON.
        let cmd = r#"python3 -c "import sys,json; d=json.load(sys.stdin); exit(0 if 'duration_ms' in d else 1)""#;
        let hooks = vec![cmd_hook(cmd, true, 10)];
        let env = HashMap::new();
        let stdin = br#"{"tool_name":"Shell","tool_args":{},"duration_ms":42}"#;
        let result = fire_hooks(&hooks, &env, None, Some(stdin)).await;
        assert!(
            result.is_ok(),
            "hook should succeed when stdin has duration_ms"
        );
    }

    #[tokio::test]
    async fn fire_hooks_chaining_last_replacement_wins() {
        // First hook produces replacement "first", second produces "second" — second wins.
        let h1 = cmd_hook(
            r#"printf '{"hookSpecificOutput":{"updatedToolOutput":"first"}}'"#,
            false,
            5,
        );
        let h2 = cmd_hook(
            r#"printf '{"hookSpecificOutput":{"updatedToolOutput":"second"}}'"#,
            false,
            5,
        );
        let hooks = vec![h1, h2];
        let env = HashMap::new();
        let result = fire_hooks(&hooks, &env, None, None).await.unwrap();
        assert_eq!(result.output.updated_tool_output.as_deref(), Some("second"));
    }

    // ── YAML parsing ──────────────────────────────────────────────────────────

    #[test]
    fn subagent_hooks_parses_from_yaml() {
        let yaml = r#"
PreToolUse:
  - matcher: "Edit|Write"
    hooks:
      - type: command
        command: "echo pre"
        timeout_secs: 10
        fail_closed: false
PostToolUse:
  - matcher: "Shell"
    hooks:
      - type: command
        command: "echo post"
"#;
        let hooks: SubagentHooks = serde_norway::from_str(yaml).unwrap();
        assert_eq!(hooks.pre_tool_use.len(), 1);
        assert_eq!(hooks.pre_tool_use[0].matcher, "Edit|Write");
        assert_eq!(hooks.pre_tool_use[0].hooks.len(), 1);
        assert_matches!(&hooks.pre_tool_use[0].hooks[0].action, HookAction::Command { command } if command == "echo pre"
        );
        assert_eq!(hooks.post_tool_use.len(), 1);
    }

    #[test]
    fn subagent_hooks_defaults_timeout() {
        let yaml = r#"
PreToolUse:
  - matcher: "Edit"
    hooks:
      - type: command
        command: "echo hi"
"#;
        let hooks: SubagentHooks = serde_norway::from_str(yaml).unwrap();
        assert_eq!(hooks.pre_tool_use[0].hooks[0].timeout_secs, 30);
        assert!(!hooks.pre_tool_use[0].hooks[0].fail_closed);
    }

    #[test]
    fn subagent_hooks_empty_default() {
        let hooks = SubagentHooks::default();
        assert!(hooks.pre_tool_use.is_empty());
        assert!(hooks.post_tool_use.is_empty());
    }

    // ── regression: #4011 ────────────────────────────────────────────────────

    /// Regression for #4011: a hook that writes to stdout and then hangs must be killed
    /// within `timeout_secs` and return `HookError::Timeout`.  The old `tokio::join!`
    /// implementation deadlocked here because the stdout reader blocked on EOF while
    /// `child.kill()` was gated behind the join completing.
    #[tokio::test]
    async fn fire_shell_hook_timeout_with_stdout_does_not_deadlock() {
        // Write a line to stdout, then block forever — this is the exact pattern that
        // triggered the deadlock in the original implementation.
        let cmd = r#"echo "some output"; sleep 60"#;
        let hooks = vec![cmd_hook(cmd, true, 1)];
        let env = HashMap::new();

        // Must complete in bounded time (the timeout is 1 s; allow 5 s total for CI variance).
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fire_hooks(&hooks, &env, None, None),
        )
        .await
        .expect("fire_hooks must return within 5 s — deadlock regression #4011");

        assert_matches!(
            result,
            Err(HookError::Timeout { .. }),
            "expected HookError::Timeout, got: {result:?}"
        );
    }

    // ── hook_if_matches ───────────────────────────────────────────────────────

    #[test]
    fn hook_if_matches_tool_positive() {
        assert!(hook_if_matches("tool:shell", Some("shell")));
    }

    #[test]
    fn hook_if_matches_tool_substring() {
        assert!(hook_if_matches("tool:shell", Some("subshell")));
    }

    #[test]
    fn hook_if_matches_tool_negative() {
        assert!(!hook_if_matches("tool:shell", Some("python")));
    }

    #[test]
    fn hook_if_matches_no_tool_name() {
        assert!(!hook_if_matches("tool:shell", None));
    }

    #[test]
    fn hook_if_matches_empty_token_fail_closed() {
        // M2: empty token after `tool:` must return false (fail-closed), never fire on everything.
        assert!(!hook_if_matches("tool:", Some("shell")));
    }

    #[test]
    fn hook_if_matches_empty_tool_name_fail_closed() {
        // M1: start/stop sites pass Some("") — must behave like "no tool context", not match.
        assert!(!hook_if_matches("tool:shell", Some("")));
    }

    #[test]
    fn hook_if_matches_empty_token_with_empty_tool_fail_closed() {
        assert!(!hook_if_matches("tool:", Some("")));
    }

    #[test]
    fn hook_if_matches_unknown_key_fail_closed() {
        assert!(!hook_if_matches("badkey:value", Some("x")));
    }

    #[test]
    fn hook_if_matches_no_colon_fail_closed() {
        assert!(!hook_if_matches("no-colon", Some("x")));
    }

    // ── `if` filter integration with fire_hooks ───────────────────────────────

    #[tokio::test]
    async fn fire_hooks_if_condition_matches_fires() {
        // hook with `if = "tool:shell"` and env ZEPH_TOOL_NAME=shell → must fire
        let hook = HookDef {
            action: HookAction::Command {
                command: "true".to_owned(),
            },
            timeout_secs: 5,
            fail_closed: true,
            r#if: Some("tool:shell".to_owned()),
        };
        let mut env = HashMap::new();
        env.insert("ZEPH_TOOL_NAME".to_owned(), "shell".to_owned());
        assert!(fire_hooks(&[hook], &env, None, None).await.is_ok());
    }

    #[tokio::test]
    async fn fire_hooks_if_condition_does_not_match_skips() {
        // hook with `if = "tool:shell"` and env ZEPH_TOOL_NAME=python → must NOT fire
        // Use fail_closed=true and `false` exit to prove skipping (no error = skipped).
        let hook = HookDef {
            action: HookAction::Command {
                command: "exit 1".to_owned(),
            },
            timeout_secs: 5,
            fail_closed: true,
            r#if: Some("tool:shell".to_owned()),
        };
        let mut env = HashMap::new();
        env.insert("ZEPH_TOOL_NAME".to_owned(), "python".to_owned());
        // Would return Err if the hook ran (fail_closed=true, exit 1). Instead it should be Ok.
        assert!(fire_hooks(&[hook], &env, None, None).await.is_ok());
    }

    #[tokio::test]
    async fn fire_hooks_no_if_always_fires() {
        let hook = cmd_hook("true", false, 5);
        let env = HashMap::new();
        assert!(fire_hooks(&[hook], &env, None, None).await.is_ok());
    }

    // ── PostToolUseHookInput agent fields ────────────────────────────────────

    #[test]
    fn post_tool_use_input_serializes_agent_fields() {
        let input = PostToolUseHookInput {
            tool_name: "Shell",
            tool_args: &serde_json::Value::Null,
            session_id: None,
            duration_ms: 42,
            tool_output: Some("out"),
            tool_error: None,
            agent_id: Some("conv-1"),
            agent_type: HookAgentType::Main,
        };
        let json = serde_json::to_value(&input).unwrap();
        assert_eq!(json["agent_type"], "main");
        assert_eq!(json["agent_id"], "conv-1");
    }

    #[test]
    fn post_tool_use_input_omits_agent_id_when_none() {
        let input = PostToolUseHookInput {
            tool_name: "Shell",
            tool_args: &serde_json::Value::Null,
            session_id: None,
            duration_ms: 42,
            tool_output: None,
            tool_error: None,
            agent_id: None,
            agent_type: HookAgentType::Main,
        };
        let json = serde_json::to_value(&input).unwrap();
        assert_eq!(json["agent_type"], "main");
        assert!(json.get("agent_id").is_none() || json["agent_id"].is_null());
        let text = serde_json::to_string(&input).unwrap();
        assert!(
            !text.contains("agent_id"),
            "agent_id must not appear when None"
        );
    }

    // ── HookAgentCtx env bytes per dispatch path ─────────────────────────────

    #[test]
    fn main_tool_env_carries_session_and_agent_vars() {
        let env = HookAgentCtx::main(Some("sess-42")).tool_env("Read", &serde_json::Value::Null);
        assert_eq!(env["ZEPH_SESSION_ID"], "sess-42");
        assert_eq!(env["ZEPH_AGENT_ID"], "sess-42");
        assert_eq!(env["ZEPH_AGENT_TYPE"], "main");
        assert_eq!(env["ZEPH_TOOL_NAME"], "Read");
        assert!(!env.contains_key("ZEPH_AGENT_NAME"));
    }

    #[test]
    fn main_tool_env_omits_session_and_agent_id_when_unbound() {
        let env = HookAgentCtx::main(None).tool_env("Read", &serde_json::Value::Null);
        assert!(!env.contains_key("ZEPH_SESSION_ID"));
        assert!(!env.contains_key("ZEPH_AGENT_ID"));
        assert_eq!(env["ZEPH_AGENT_TYPE"], "main");
    }

    #[test]
    fn subagent_tool_env_carries_name_and_no_session() {
        let env =
            HookAgentCtx::subagent("task-1", "bot").tool_env("Edit", &serde_json::Value::Null);
        assert_eq!(env["ZEPH_AGENT_ID"], "task-1");
        assert_eq!(env["ZEPH_AGENT_NAME"], "bot");
        assert_eq!(env["ZEPH_AGENT_TYPE"], "subagent");
        assert!(!env.contains_key("ZEPH_SESSION_ID"));
    }

    #[test]
    fn lifecycle_env_has_empty_tool_name_and_no_args() {
        let env = HookAgentCtx::subagent("task-1", "bot").lifecycle_env();
        assert_eq!(env["ZEPH_TOOL_NAME"], "");
        assert!(!env.contains_key("ZEPH_TOOL_ARGS_JSON"));
        assert_eq!(env["ZEPH_AGENT_TYPE"], "subagent");
    }

    #[test]
    fn tool_env_truncates_large_payload_on_char_boundary() {
        let mut big = String::from(r#"{"data":""#);
        while big.len() < TOOL_ARGS_JSON_LIMIT.get() - 3 {
            big.push('a');
        }
        big.push('€');
        while big.len() < TOOL_ARGS_JSON_LIMIT.get() + 100 {
            big.push('b');
        }
        big.push_str(r#""}"#);
        let input: serde_json::Value = serde_json::from_str(&big).unwrap_or_default();
        let env = HookAgentCtx::main(None).tool_env("Shell", &input);
        let args = &env["ZEPH_TOOL_ARGS_JSON"];
        assert!(args.ends_with('…'));
        assert!(args.is_char_boundary(args.len()));
    }

    #[test]
    fn tool_env_serializes_small_payload_verbatim() {
        let input: serde_json::Value = serde_json::from_str(r#"{"path": "/tmp/foo.txt"}"#).unwrap();
        let env = HookAgentCtx::main(None).tool_env("Write", &input);
        let parsed: serde_json::Value = serde_json::from_str(&env["ZEPH_TOOL_ARGS_JSON"]).unwrap();
        assert_eq!(parsed["path"], "/tmp/foo.txt");
    }

    #[test]
    fn hook_agent_type_serializes_lowercase() {
        assert_eq!(serde_json::to_value(HookAgentType::Main).unwrap(), "main");
        assert_eq!(
            serde_json::to_value(HookAgentType::Subagent).unwrap(),
            "subagent"
        );
    }

    // ── make_base_hook_env agent_type env var (subagent path) ────────────────

    #[test]
    fn make_base_hook_env_sets_tool_name() {
        let env = make_base_hook_env("Edit", &serde_json::Value::Null);
        assert_eq!(env.get("ZEPH_TOOL_NAME").map(String::as_str), Some("Edit"));
    }
}
