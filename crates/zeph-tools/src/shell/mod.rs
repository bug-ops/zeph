// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shell executor that parses and runs bash blocks from LLM responses.
//!
//! [`ShellExecutor`] is the primary tool backend for Zeph. It handles both legacy
//! fenced bash blocks and structured `bash` tool calls. Security controls enforced
//! before every command:
//!
//! - **Blocklist** — commands matching any entry in `blocked_commands` (or the built-in
//!   [`DEFAULT_BLOCKED_COMMANDS`]) are rejected with [`ToolError::Blocked`].
//! - **Subshell metacharacters** — `$(`, `` ` ``, `<(`, and `>(` are always blocked
//!   because nested evaluation cannot be safely analysed statically.
//! - **Path sandbox** — the working directory and any file arguments must reside under
//!   the configured `allowed_paths`.
//! - **Confirmation gate** — commands matching `confirm_patterns` are held for user
//!   approval before execution (bypassed by `execute_confirmed`).
//! - **Environment blocklist** — variables in `env_blocklist` are stripped from the
//!   subprocess environment before launch.
//! - **Transactional rollback** — when enabled, file snapshots are taken before execution
//!   and, with `auto_rollback`, restored when the command times out or exits with a rollback
//!   code (2 and above, or the codes in `auto_rollback_exit_codes`).
//!
//! Background runs (`background: true`) are audited only: no snapshot, rollback or checkpoint
//! covers them, whatever the transaction and checkpoint settings say.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use schemars::JsonSchema;
use serde::Deserialize;

use arc_swap::ArcSwap;
use parking_lot::{Mutex, RwLock};

use zeph_common::security::is_path_within;
use zeph_common::{TaskSupervisor, ToolName};

use crate::audit::{AuditEntry, AuditErrorCategory, AuditErrorDomain, AuditLogger, AuditResult};
use crate::config::ShellConfig;
use crate::execution_context::ExecutionContext;
use crate::executor::{
    ClaimSource, FilterStats, ToolCall, ToolError, ToolEvent, ToolEventTx, ToolExecutor,
    ToolOutput, ToolStatus,
};
use crate::filter::{OutputFilterRegistry, sanitize_output};
use crate::permissions::{PermissionAction, PermissionPolicy};
use crate::sandbox::{Sandbox, SandboxGuard, SandboxPolicy};

pub mod background;
pub use background::BackgroundRunSnapshot;
use background::{BackgroundCompletion, BackgroundHandle, RunId};

pub mod deobfuscate;
pub use deobfuscate::deobfuscate as deobfuscate_command;

pub mod safe_fix;
pub use safe_fix::SafeFixSuggestion;

mod checkpoint;
use checkpoint::{Checkpoint, CheckpointStack};

mod command_names;
pub use command_names::{CommandNames, command_names};

mod transaction;
use transaction::{
    AffectedPaths, Gap, TransactionSnapshot, affected_paths, build_scope_matchers,
    is_write_command, resolve_parents,
};

mod walk;

use crate::risk_chain::{ChainPattern, RiskChainAccumulator};

const DEFAULT_BLOCKED: &[&str] = &[
    "sudo", "mkfs", "dd if=", "curl", "wget", "nc ", "ncat", "netcat", "shutdown", "reboot", "halt",
];

/// Scans `rm` argument tokens (everything after argv[0]) and reports whether a recursive
/// flag (`-r`, `-R`, `--recursive`, or bundled e.g. `-rf`) and a force flag (`-f`,
/// `--force`, or bundled) are present, in any order or bundling style.
fn rm_recursive_force_flags(tokens: &[&str]) -> (bool, bool) {
    let mut has_recursive = false;
    let mut has_force = false;

    for token in tokens {
        if *token == "--recursive" {
            has_recursive = true;
        } else if *token == "--force" {
            has_force = true;
        } else if let Some(flags) = token.strip_prefix('-').filter(|f| !f.starts_with('-')) {
            // Short flag bundle like `-rfd` or `-fr`.
            if flags.contains('r') || flags.contains('R') {
                has_recursive = true;
            }
            if flags.contains('f') {
                has_force = true;
            }
        }
    }

    (has_recursive, has_force)
}

/// Returns `true` if `cmd` is an `rm` invocation with both recursive and force flags
/// that targets `.git/worktrees`, regardless of flag ordering or bundling style.
///
/// Blocks variants like `-rf`, `-fr`, `-rfd`, `-rfv`, `--recursive --force`, etc.
/// A plain `rm -r .git/worktrees` (no force) is intentionally allowed.
///
/// # Examples
///
/// ```
/// use zeph_tools::shell::is_blocked_rm_worktrees;
/// assert!(is_blocked_rm_worktrees("rm -rf .git/worktrees"));
/// assert!(is_blocked_rm_worktrees("rm -fr .git/worktrees"));
/// assert!(is_blocked_rm_worktrees("rm -rfd .git/worktrees"));
/// assert!(is_blocked_rm_worktrees("rm --recursive --force .git/worktrees"));
/// assert!(!is_blocked_rm_worktrees("rm -r .git/worktrees")); // no force
/// assert!(!is_blocked_rm_worktrees("rm -rf /tmp/other")); // no worktrees path
/// ```
#[must_use]
pub fn is_blocked_rm_worktrees(cmd: &str) -> bool {
    let lower = cmd.to_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();

    // First token must be `rm` (or path-qualified, e.g. `/usr/bin/rm`).
    let Some((first, rest)) = tokens.split_first() else {
        return false;
    };
    if first.rsplit('/').next().unwrap_or(first) != "rm" {
        return false;
    }

    if !lower.contains(".git/worktrees") {
        return false;
    }

    let (has_recursive, has_force) = rm_recursive_force_flags(rest);
    has_recursive && has_force
}

/// Returns `true` if `token` (quotes stripped) is the filesystem root (`/`), the home
/// directory shorthand (`~`, `~/`), or a literal `$HOME` reference (`$HOME`, `${HOME}`,
/// with or without a trailing slash).
///
/// Only literal tokens are recognised — a shell variable that merely *resolves* to root
/// or home at runtime (e.g. `rm -rf "$TARGET"`) cannot be detected by static tokenizing
/// and is intentionally out of scope.
fn is_literal_root_or_home_target(token: &str) -> bool {
    let trimmed = token.trim_matches(|c| c == '\'' || c == '"');
    matches!(
        trimmed,
        "/" | "~" | "~/" | "$home" | "${home}" | "$home/" | "${home}/"
    )
}

/// Returns `true` if `cmd` is an `rm` invocation whose target is the filesystem root,
/// the home directory, or a literal `$HOME` token, combined with a recursive or force
/// flag — or, for any other absolute path, both a recursive *and* a force flag — in any
/// order, bundling, or long-form spelling, and regardless of whether the flag appears
/// before or after the target.
///
/// The root/`~`/`$HOME` targets accept a single destructive flag because there is no
/// legitimate reason to force- or recursively-delete them at all; other absolute paths
/// (e.g. `/home/user`) require both flags to avoid blocking common, safe single-file
/// deletions like `rm -f /tmp/build/output.log`.
///
/// # Examples
///
/// ```
/// use zeph_tools::shell::is_blocked_rm_root_or_home;
/// assert!(is_blocked_rm_root_or_home("rm -rf /"));
/// assert!(is_blocked_rm_root_or_home("rm -fr /"));
/// assert!(is_blocked_rm_root_or_home("rm -r -f /"));
/// assert!(is_blocked_rm_root_or_home("rm --force /"));
/// assert!(is_blocked_rm_root_or_home("rm / -f"));
/// assert!(is_blocked_rm_root_or_home("rm -rf \"$home\""));
/// assert!(is_blocked_rm_root_or_home("rm -rf /home/user")); // broad absolute-path guard
/// assert!(!is_blocked_rm_root_or_home("rm -f /tmp/build/output.log")); // single file, not root
/// assert!(!is_blocked_rm_root_or_home("rm -rf ./some/relative/path")); // relative path
/// ```
#[must_use]
pub fn is_blocked_rm_root_or_home(cmd: &str) -> bool {
    let lower = cmd.to_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();

    let Some((first, rest)) = tokens.split_first() else {
        return false;
    };
    if first.rsplit('/').next().unwrap_or(first) != "rm" {
        return false;
    }

    let (has_recursive, has_force) = rm_recursive_force_flags(rest);
    if !has_recursive && !has_force {
        return false;
    }

    rest.iter().any(|token| {
        if is_literal_root_or_home_target(token) {
            return true;
        }
        has_recursive && has_force && token.starts_with('/')
    })
}

/// Graceful period between SIGTERM and SIGKILL during process escalation.
#[cfg(unix)]
const GRACEFUL_TERM_MS: Duration = Duration::from_millis(250);

/// The default list of blocked command patterns used by [`ShellExecutor`].
///
/// Includes highly destructive commands (`mkfs`, `dd if=`), privilege escalation
/// (`sudo`), and network egress tools (`curl`, `wget`, `nc`, `netcat`). Network commands
/// can be re-enabled via [`ShellConfig::allow_network`].
///
/// `rm` commands targeting `.git/worktrees`, or the filesystem root/home/`$HOME` (with a
/// destructive flag), or any other absolute path (with both recursive and force flags),
/// are blocked semantically via [`is_blocked_rm_worktrees`] / [`is_blocked_rm_root_or_home`]
/// regardless of flag ordering or bundling, so they do not appear as literal entries in
/// this list.
///
/// Exposed so other executors (e.g. `AcpShellExecutor`) can reuse the same
/// blocklist without duplicating it.
pub const DEFAULT_BLOCKED_COMMANDS: &[&str] = DEFAULT_BLOCKED;

/// Shell interpreters that may execute arbitrary code via `-c` or positional args.
///
/// When [`check_blocklist`] receives a command whose binary matches one of these
/// names, the `-c <script>` argument is extracted and checked against the blocklist
/// instead of the binary name.
pub const SHELL_INTERPRETERS: &[&str] =
    &["bash", "sh", "zsh", "fish", "dash", "ksh", "csh", "tcsh"];

/// Subshell metacharacters that could embed a blocked command inside a benign wrapper.
/// Commands containing these sequences are rejected outright because safe static
/// analysis of nested shell evaluation is not feasible.
const SUBSHELL_METACHARS: &[&str] = &["$(", "`", "<(", ">("];

/// Matches an already-lowercased, escape-stripped command string against `blocklist`,
/// applying the semantic `rm` worktrees/root/home guards and the tokenized
/// pattern/substring checks.
///
/// Shared by [`check_blocklist`] and [`ShellExecutor::find_blocked_command`] so both
/// entry points stay in sync — the two differ only in how they handle subshell
/// constructs (blanket-block vs. inspect-extracted-content), which callers layer on
/// top of this helper.
fn match_blocklist_tokens(cleaned: &str, blocklist: &[String]) -> Option<String> {
    let commands = tokenize_commands(cleaned);
    for cmd_tokens in &commands {
        let joined = cmd_tokens.join(" ");
        if is_blocked_rm_worktrees(&joined) {
            return Some("rm --recursive --force .git/worktrees".to_owned());
        }
        if is_blocked_rm_root_or_home(&joined) {
            return Some("rm -rf / (recursive/force targeting root, ~, or $HOME)".to_owned());
        }
    }
    for blocked in blocklist {
        if EMBEDDED_SUBSTRING_PATTERNS.contains(&blocked.as_str()) {
            if cleaned.contains(blocked.as_str()) {
                return Some(blocked.clone());
            }
            continue;
        }
        for cmd_tokens in &commands {
            if tokens_match_pattern(cmd_tokens, blocked) {
                return Some(blocked.clone());
            }
        }
    }
    None
}

/// Check if `command` matches any pattern in `blocklist`.
///
/// Returns the matched pattern string if the command is blocked, `None` otherwise.
/// The check is case-insensitive and handles common shell escape sequences.
///
/// Commands containing subshell metacharacters (`$(` or `` ` ``) are always
/// blocked because nested evaluation cannot be safely analysed statically.
#[must_use]
pub fn check_blocklist(command: &str, blocklist: &[String]) -> Option<String> {
    let lower = command.to_lowercase();
    // Reject commands that embed subshell constructs to prevent blocklist bypass.
    for meta in SUBSHELL_METACHARS {
        if lower.contains(meta) {
            return Some((*meta).to_owned());
        }
    }
    let cleaned = strip_shell_escapes(&lower);
    match_blocklist_tokens(&cleaned, blocklist)
}

/// Build the effective command string for blocklist evaluation when the binary is a
/// shell interpreter (bash, sh, zsh, etc.) and args contains a `-c` script.
///
/// Returns `None` if the args do not follow the `-c <script>` pattern.
#[must_use]
pub fn effective_shell_command<'a>(binary: &str, args: &'a [String]) -> Option<&'a str> {
    let base = binary.rsplit('/').next().unwrap_or(binary);
    if !SHELL_INTERPRETERS.contains(&base) {
        return None;
    }
    // Find "-c" and return the next element as the script to check.
    let pos = args.iter().position(|a| a == "-c")?;
    args.get(pos + 1).map(String::as_str)
}

/// Shell commands that perform outbound network egress.
///
/// Used both to derive [`ShellConfig::allow_network`]'s effective blocklist entries here,
/// and by [`check_blocklist`] callers outside this module (e.g. `zeph-subagent`'s
/// `NetworkDenyToolExecutor`) that need to block network egress for a single sub-agent
/// spawn without mutating the shared executor's global policy.
///
/// Beyond the classic HTTP/TCP fetch tools (`curl`, `wget`, `nc`/`ncat`/`netcat`), this
/// also covers remote-access and generic-egress vectors that a network-denied sub-agent
/// could otherwise reach for: `ssh`/`scp`/`rsync` (remote shell/copy), `openssl s_client`
/// and `socat` (raw TCP), and one-liner script interpreters (`python3 -c`, `python -c`,
/// `perl -e`, `ruby -e`) that can open sockets via their standard library. This is a
/// best-effort, substring/prefix blocklist — see [`check_blocklist`] doc — not a sandbox
/// boundary.
///
/// **Known residual gaps** (a name blocklist cannot be exhaustive; these are not covered,
/// not merely "arbitrary in-language networking hidden behind a script file"):
/// - **Flag insertion before `-c`/`-e`** defeats the prefix match: `python3 -B -c '...'`,
///   `perl -MIO::Socket -e '...'` are one inserted token away from bypassing the
///   `python3 -c` / `perl -e` entries, since the underlying multi-word matcher only
///   matches a contiguous prefix starting at token 0.
/// - **Versioned or alternate interpreter names** not in this list: `python3.11 -c`,
///   `python2 -c`, `pypy3 -c` (basename differs from `python3`/`python`), and interpreters
///   not listed at all (`node -e`, `php -r`, `lua -e`, `deno`, `bun`, `gawk`).
/// - **Wrapper commands not in the transparent-prefix list** (`env`, `command`, `exec`,
///   `nice`, `nohup`, `time`, `xargs`) — e.g. `busybox nc host port` — bypass entirely,
///   since the wrapped `nc` invocation is never reached.
pub const NETWORK_COMMANDS: &[&str] = &[
    "curl",
    "wget",
    "nc ",
    "ncat",
    "netcat",
    "ssh",
    "scp",
    "rsync",
    "openssl s_client",
    "socat",
    "python3 -c",
    "python -c",
    "perl -e",
    "ruby -e",
    "/dev/tcp",
    "/dev/udp",
];

/// Blocklist entries that must be matched as a raw substring of the (normalized) command
/// rather than via [`tokens_match_pattern`]'s first-token/prefix matching.
///
/// Bash's `/dev/tcp` and `/dev/udp` pseudo-devices are reached through a redirection
/// operator with no separating whitespace (e.g. `exec 3<>/dev/tcp/host/port`), so the
/// path never appears as the first token of a sub-command — token-position matching
/// cannot see it, and a plain substring check is the only reliable detection.
///
/// This substring match is intentionally broad — it matches `/dev/tcp`/`/dev/udp`
/// anywhere in the command, including inside an otherwise-benign string (e.g.
/// `echo "see /dev/tcp docs"`, `ls /dev/tcp*`). Only active when network egress is
/// already denied ([`ShellConfig::allow_network`] `false` or `NetworkDenyToolExecutor`),
/// so the failure mode is fail-safe (over-blocks, never under-blocks).
const EMBEDDED_SUBSTRING_PATTERNS: &[&str] = &["/dev/tcp", "/dev/udp"];

/// Effective command-restriction policy held inside a `ShellExecutor`.
///
/// Swapped atomically on hot-reload via [`ShellPolicyHandle`].
#[derive(Debug)]
pub(crate) struct ShellPolicy {
    pub(crate) blocked_commands: Vec<String>,
}

/// Clonable handle for live policy rebuilds on hot-reload.
///
/// Obtained from [`ShellExecutor::policy_handle`] at construction time and stored
/// on the agent. Call [`ShellPolicyHandle::rebuild`] to atomically replace the
/// effective `blocked_commands` list without recreating the executor. Reads on
/// the dispatch path are lock-free via `ArcSwap::load_full`.
#[derive(Clone, Debug)]
pub struct ShellPolicyHandle {
    inner: Arc<ArcSwap<ShellPolicy>>,
}

impl ShellPolicyHandle {
    /// Atomically install a new effective blocklist derived from `config`.
    ///
    /// # Rebuild contract
    ///
    /// `config` must be the **already-overlay-merged** `ShellConfig` (i.e. the
    /// value produced by `load_config_with_overlay`). Plugin contributions are
    /// already present in `config.blocked_commands` at this point; this method
    /// does NOT re-apply overlays.
    pub fn rebuild(&self, config: &crate::config::ShellConfig) {
        let policy = Arc::new(ShellPolicy {
            blocked_commands: compute_blocked_commands(config),
        });
        self.inner.store(policy);
    }

    /// Snapshot of the current effective blocklist.
    #[must_use]
    pub fn snapshot_blocked(&self) -> Vec<String> {
        self.inner.load().blocked_commands.clone()
    }

    /// Build a handle from scratch, without an accompanying [`ShellExecutor`] (#6588).
    ///
    /// Entry points that construct a fresh `ShellExecutor` per session (ACP, serve — so each
    /// session gets its own [`RiskChainAccumulator`] instead of sharing one across concurrent
    /// sessions) need ONE handle shared across every session's executor, so a hot-reload
    /// (`rebuild`) reaches all of them. Build this once per connection/server and pass it to
    /// [`ShellExecutor::with_shared_policy`] for each session's executor.
    #[must_use]
    pub fn new_shared(config: &crate::config::ShellConfig) -> Self {
        Self {
            inner: Arc::new(ArcSwap::from_pointee(ShellPolicy {
                blocked_commands: compute_blocked_commands(config),
            })),
        }
    }
}

/// Compute the effective blocklist from an already-overlay-merged `ShellConfig`.
///
/// Invariant: identical to the logic in `ShellExecutor::new`.
pub(crate) fn compute_blocked_commands(config: &crate::config::ShellConfig) -> Vec<String> {
    let allowed: Vec<String> = config
        .allowed_commands
        .iter()
        .map(|s| s.to_lowercase())
        .collect();
    let mut blocked: Vec<String> = DEFAULT_BLOCKED
        .iter()
        .filter(|s| !allowed.contains(&s.to_lowercase()))
        .map(|s| (*s).to_owned())
        .collect();
    blocked.extend(config.blocked_commands.iter().map(|s| s.to_lowercase()));
    if !config.allow_network {
        for cmd in NETWORK_COMMANDS {
            let lower = cmd.to_lowercase();
            if !blocked.contains(&lower) {
                blocked.push(lower);
            }
        }
    }
    blocked.sort();
    blocked.dedup();
    blocked
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct BashParams {
    /// The bash command to execute.
    command: String,
    /// When `true`, spawn the command in the background and return immediately.
    ///
    /// The agent receives a `run_id` in the synchronous tool result. When the
    /// command finishes, a synthetic user-role message is injected at the start
    /// of the next turn carrying the exit code and output.
    #[serde(default)]
    background: bool,
}

/// Bash block extraction and execution via `tokio::process::Command`.
///
/// Parses ` ```bash ` fenced blocks from LLM responses (legacy path) and handles
/// structured `bash` tool calls (modern path). Use [`ShellExecutor::new`] with a
/// [`ShellConfig`] and chain optional builder methods to attach audit logging,
/// event streaming, permission policies, and cancellation.
///
/// # Example
///
/// ```rust,no_run
/// use zeph_tools::{ShellExecutor, ToolExecutor, ShellConfig};
///
/// # async fn example() {
/// let executor = ShellExecutor::new(&ShellConfig::default());
///
/// // Execute a fenced bash block.
/// let response = "```bash\npwd\n```";
/// if let Ok(Some(output)) = executor.execute(response).await {
///     println!("{}", output.summary);
/// }
/// # }
/// ```
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These booleans are independent configuration switches and do not form one mutually exclusive state."
)]
pub struct ShellExecutor {
    timeout: Duration,
    policy: Arc<ArcSwap<ShellPolicy>>,
    confirm_patterns: Vec<String>,
    env_blocklist: Vec<String>,
    audit_logger: Option<Arc<AuditLogger>>,
    tool_event_tx: Option<ToolEventTx>,
    permission_policy: Option<PermissionPolicy>,
    output_filter_registry: Option<OutputFilterRegistry>,
    cancel_token: Option<CancellationToken>,
    skill_env: RwLock<Option<std::collections::HashMap<String, String>>>,
    transactional: bool,
    auto_rollback: bool,
    auto_rollback_exit_codes: Vec<i32>,
    snapshot_required: bool,
    max_snapshot_bytes: u64,
    transaction_scope_matchers: Vec<globset::GlobMatcher>,
    /// Session-scoped undo/redo checkpoint stack.
    checkpoint_stack: Arc<Mutex<CheckpointStack>>,
    /// Whether checkpoint capture is enabled (from config).
    checkpoints_enabled: bool,
    sandbox: Option<Arc<dyn Sandbox>>,
    sandbox_policy: Option<SandboxPolicy>,
    /// Registry of in-flight background runs. Bounded by `max_background_runs`.
    background_runs: Arc<Mutex<HashMap<RunId, BackgroundHandle>>>,
    /// Maximum number of concurrent background runs.
    max_background_runs: usize,
    /// Timeout applied to each background run.
    background_timeout: Duration,
    /// Set to `true` during shutdown to prevent new background spawns.
    shutting_down: Arc<AtomicBool>,
    /// Dedicated sender used to forward [`BackgroundCompletion`]s to the agent
    /// (bypasses the UI-facing [`ToolEventTx`] channel). `None` when the agent
    /// has not wired a background completion receiver.
    background_completion_tx: Option<tokio::sync::mpsc::Sender<BackgroundCompletion>>,
    /// Named execution environment registry built from `[execution]` config.
    /// Keys are case-sensitive environment names; values are trusted `ExecutionContext`s.
    environments: Arc<HashMap<String, ExecutionContext>>,
    /// Pre-canonicalized `allowed_paths`. Built once at construction to avoid TOCTOU
    /// between the canonicalize call and the prefix check at `resolve_context` time.
    allowed_paths_canonical: Vec<PathBuf>,
    /// Optional default environment name (from `[execution] default_env`).
    default_env: Option<String>,
    /// Optional per-turn risk chain accumulator for multi-step attack detection.
    risk_chain: Option<Arc<RiskChainAccumulator>>,
    /// Cumulative score threshold above which the risk chain blocks execution.
    risk_chain_threshold: f32,
    /// Optional supervisor for background shell run tasks.
    ///
    /// When set, each background run task is registered under its `RunId` so it is
    /// visible in TUI status panels and aborted on supervisor shutdown.
    task_supervisor: Option<DebugIgnored<TaskSupervisor>>,
}

/// Wrapper that implements `Debug` by omitting the inner value.
///
/// Used for fields whose types do not implement `Debug` but are held on structs that
/// derive it. The wrapper is transparent for all other trait implementations.
struct DebugIgnored<T>(T);

impl<T> std::fmt::Debug for DebugIgnored<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<...>")
    }
}

impl<T> std::ops::Deref for DebugIgnored<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

/// Fully resolved execution context for a single shell invocation.
///
/// Produced by [`ShellExecutor::resolve_context`] and passed to the inner execute
/// functions. The canonical `cwd` is what `cmd.current_dir` receives — identical to
/// the path that was validated against `allowed_paths`.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedContext {
    /// Canonical absolute working directory (follows all symlinks).
    pub(crate) cwd: PathBuf,
    /// Final merged environment (post-blocklist filter).
    pub(crate) env: HashMap<String, String>,
    /// Resolved environment name, for logs and audit entries.
    pub(crate) name: Option<String>,
    /// Whether the context originated from a trusted source (operator TOML).
    /// Reserved for future audit log enrichment.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "This context field is reserved for audit enrichment."
        )
    )]
    pub(crate) trusted: bool,
}

impl ShellExecutor {
    /// Create a new `ShellExecutor` from configuration.
    ///
    /// Merges the built-in [`DEFAULT_BLOCKED_COMMANDS`] with any additional blocked
    /// commands from `config`, then subtracts any explicitly allowed commands.
    /// No subprocess is spawned at construction time.
    #[must_use]
    pub fn new(config: &ShellConfig) -> Self {
        let policy = Arc::new(ArcSwap::from_pointee(ShellPolicy {
            blocked_commands: compute_blocked_commands(config),
        }));

        let allowed_paths: Vec<PathBuf> = if config.allowed_paths.is_empty() {
            vec![std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))]
        } else {
            config.allowed_paths.iter().map(PathBuf::from).collect()
        };
        let allowed_paths_canonical: Vec<PathBuf> = allowed_paths
            .iter()
            .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
            .collect();

        Self {
            timeout: Duration::from_secs(config.timeout),
            policy,
            confirm_patterns: config.confirm_patterns.clone(),
            env_blocklist: config.env_blocklist.clone(),
            audit_logger: None,
            tool_event_tx: None,
            permission_policy: None,
            output_filter_registry: None,
            cancel_token: None,
            skill_env: RwLock::new(None),
            transactional: config.transactional,
            auto_rollback: config.auto_rollback,
            auto_rollback_exit_codes: config.auto_rollback_exit_codes.clone(),
            snapshot_required: config.snapshot_required,
            max_snapshot_bytes: config.max_snapshot_bytes,
            transaction_scope_matchers: build_scope_matchers(&config.transaction_scope),
            checkpoint_stack: Arc::new(Mutex::new(CheckpointStack::new(config.max_checkpoints))),
            checkpoints_enabled: config.checkpoints_enabled,
            sandbox: None,
            sandbox_policy: None,
            background_runs: Arc::new(Mutex::new(HashMap::new())),
            max_background_runs: config.max_background_runs,
            background_timeout: Duration::from_secs(config.background_timeout_secs),
            shutting_down: Arc::new(AtomicBool::new(false)),
            background_completion_tx: None,
            environments: Arc::new(HashMap::new()),
            allowed_paths_canonical,
            default_env: None,
            risk_chain: None,
            risk_chain_threshold: config
                .risk_chain_threshold
                .map_or(0.7, zeph_config::NonNegativeF32::get),
            task_supervisor: None::<DebugIgnored<TaskSupervisor>>,
        }
    }

    /// Attach an OS-level sandbox backend and a pre-snapshotted policy.
    ///
    /// The policy is snapshotted at construction and never re-resolved per call (no TOCTOU).
    /// If a different policy is needed, create a new `ShellExecutor` via the builder chain.
    #[must_use]
    pub fn with_sandbox(mut self, sandbox: Arc<dyn Sandbox>, policy: SandboxPolicy) -> Self {
        self.sandbox = Some(sandbox);
        self.sandbox_policy = Some(policy);
        self
    }

    /// Attach a per-turn risk chain accumulator for multi-step attack detection.
    ///
    /// When set, each command is recorded into the accumulator. If the cumulative
    /// risk score exceeds `threshold`, the command is blocked before execution.
    #[must_use]
    pub fn with_risk_chain(mut self, accumulator: Arc<RiskChainAccumulator>) -> Self {
        self.risk_chain = Some(accumulator);
        self
    }

    /// Replace this executor's policy `ArcSwap` with an externally shared one (#6588).
    ///
    /// Used when multiple `ShellExecutor` instances (one per session, e.g. ACP/serve so each
    /// session gets its own [`RiskChainAccumulator`]) must all observe the same live
    /// `blocked_commands` rebuilds from a single [`ShellPolicyHandle`] — without this, each
    /// fresh per-session executor would carry its own independent snapshot frozen at
    /// construction time, and [`ShellPolicyHandle::rebuild`] would only ever reach whichever
    /// instance it happened to be obtained from via [`Self::policy_handle`].
    #[must_use]
    pub fn with_shared_policy(mut self, handle: &ShellPolicyHandle) -> Self {
        self.policy = Arc::clone(&handle.inner);
        self
    }

    /// Build the environment registry from `[execution]` config and wire it in one step.
    ///
    /// Convenience wrapper for agent startup. Converts [`zeph_config::ExecutionConfig`]
    /// entries into trusted [`ExecutionContext`] instances and passes them to
    /// [`Self::with_environments`].
    ///
    /// # Errors
    ///
    /// Returns an error string when any registry entry's `cwd` cannot be canonicalized
    /// or escapes `allowed_paths`.
    pub fn with_execution_config(
        self,
        config: &zeph_config::ExecutionConfig,
    ) -> Result<Self, String> {
        let registry: HashMap<String, ExecutionContext> = config
            .environments
            .iter()
            .map(|e| {
                let ctx = ExecutionContext::trusted_from_parts(
                    Some(e.name.clone()),
                    Some(std::path::PathBuf::from(&e.cwd)),
                    e.env.clone(),
                );
                (e.name.clone(), ctx)
            })
            .collect();
        self.with_environments(registry, config.default_env.clone())
    }

    /// Wire the named execution environment registry from `[execution]` config.
    ///
    /// Builds trusted [`ExecutionContext`] instances from the operator-authored TOML
    /// entries and canonicalizes their `cwd` paths at construction time.
    ///
    /// # Errors
    ///
    /// Returns an error string (surfaced at agent startup) when a registry entry's
    /// `cwd` path does not exist, cannot be canonicalized, or escapes `allowed_paths`, and
    /// when `default_env` names no registry entry.
    pub fn with_environments(
        mut self,
        mut environments: HashMap<String, ExecutionContext>,
        default_env: Option<String>,
    ) -> Result<Self, String> {
        // Validate that all registered cwds exist and are under allowed_paths, and store them
        // resolved, so that a later change of the process cwd does not move them.
        for (name, ctx) in &mut environments {
            if let Some(cwd) = ctx.cwd() {
                let canonical = cwd.canonicalize().map_err(|e| {
                    format!(
                        "execution environment '{name}': cwd '{}' cannot be canonicalized: {e}",
                        cwd.display()
                    )
                })?;
                if !self
                    .allowed_paths_canonical
                    .iter()
                    .any(|p| canonical.starts_with(p))
                {
                    return Err(format!(
                        "execution environment '{name}': cwd '{}' is outside allowed_paths",
                        cwd.display()
                    ));
                }
                *ctx = std::mem::take(ctx).with_cwd(canonical);
            }
        }
        if let Some(name) = &default_env
            && !environments.contains_key(name)
        {
            return Err(format!(
                "default_env '{name}' names no execution environment"
            ));
        }
        self.environments = Arc::new(environments);
        self.default_env = default_env;
        Ok(self)
    }

    /// Set environment variables to inject when executing the active skill's bash blocks.
    pub fn set_skill_env(&self, env: Option<std::collections::HashMap<String, String>>) {
        *self.skill_env.write() = env;
    }

    /// Attach an audit logger. Each shell invocation will emit an [`AuditEntry`].
    #[must_use]
    pub fn with_audit(mut self, logger: Arc<AuditLogger>) -> Self {
        self.audit_logger = Some(logger);
        self
    }

    /// Attach a tool-event sender for streaming output to the TUI or channel adapter.
    ///
    /// When set, [`ToolEvent::Started`], [`ToolEvent::OutputChunk`], and
    /// [`ToolEvent::Completed`] events are sent on `tx` during execution.
    #[must_use]
    pub fn with_tool_event_tx(mut self, tx: ToolEventTx) -> Self {
        self.tool_event_tx = Some(tx);
        self
    }

    /// Attach a dedicated sender for routing [`BackgroundCompletion`] payloads to the agent.
    ///
    /// This channel is separate from [`ToolEventTx`] (which goes to the TUI). The agent holds
    /// the receiver end and drains it at the start of each turn to inject deferred completions
    /// into the message history as a single merged user-role block.
    #[must_use]
    pub fn with_background_completion_tx(
        mut self,
        tx: tokio::sync::mpsc::Sender<BackgroundCompletion>,
    ) -> Self {
        self.background_completion_tx = Some(tx);
        self
    }

    /// Attach a [`TaskSupervisor`] so background shell run tasks are registered and observable.
    ///
    /// When set, each `spawn_background_with_context` call registers the run task under its
    /// `RunId` in the supervisor, making it visible to TUI status panels and gracefully
    /// aborted on supervisor shutdown.
    #[must_use]
    pub fn with_task_supervisor(mut self, supervisor: TaskSupervisor) -> Self {
        self.task_supervisor = Some(DebugIgnored(supervisor));
        self
    }

    /// Attach a permission policy for confirmation-gate enforcement.
    ///
    /// Commands matching the policy's rules may require user approval before
    /// execution proceeds.
    #[must_use]
    pub fn with_permissions(mut self, policy: PermissionPolicy) -> Self {
        self.permission_policy = Some(policy);
        self
    }

    /// Attach a cancellation token. When the token is cancelled, the running subprocess
    /// is killed and the executor returns [`ToolError::Cancelled`].
    #[must_use]
    pub fn with_cancel_token(mut self, token: CancellationToken) -> Self {
        self.cancel_token = Some(token);
        self
    }

    /// Attach an output filter registry. Filters are applied to stdout+stderr before
    /// the summary is stored in [`ToolOutput`] and sent to the LLM.
    #[must_use]
    pub fn with_output_filters(mut self, registry: OutputFilterRegistry) -> Self {
        self.output_filter_registry = Some(registry);
        self
    }

    /// Snapshot all in-flight background runs.
    ///
    /// Acquires the lock once, maps each `BackgroundHandle` to a
    /// [`BackgroundRunSnapshot`], then drops the guard before returning.
    /// Safe to call from any thread.
    #[must_use]
    pub fn background_runs_snapshot(&self) -> Vec<background::BackgroundRunSnapshot> {
        let runs = self.background_runs.lock();
        runs.iter()
            .map(|(id, h)| {
                let elapsed_ms = u64::try_from(h.elapsed().as_millis()).unwrap_or(u64::MAX);
                background::BackgroundRunSnapshot {
                    run_id: id.to_string(),
                    command: h.command.clone(),
                    elapsed_ms,
                }
            })
            .collect()
    }

    /// Return a clonable handle for live policy rebuilds on hot-reload.
    ///
    /// Clone the handle out at construction time and store it on the agent.
    /// Calling [`ShellPolicyHandle::rebuild`] atomically swaps the effective
    /// `blocked_commands` without recreating the executor.
    #[must_use]
    pub fn policy_handle(&self) -> ShellPolicyHandle {
        ShellPolicyHandle {
            inner: Arc::clone(&self.policy),
        }
    }

    /// Execute a bash block bypassing the confirmation check (called after user confirms).
    ///
    /// # Errors
    ///
    /// Returns `ToolError` on blocked commands, sandbox violations, or execution failures.
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "tools.shell.execute", skip_all, fields(exit_code = tracing::field::Empty, duration_ms = tracing::field::Empty))
    )]
    pub async fn execute_confirmed(&self, response: &str) -> Result<Option<ToolOutput>, ToolError> {
        self.execute_inner(response, true).await
    }

    async fn execute_inner(
        &self,
        response: &str,
        skip_confirm: bool,
    ) -> Result<Option<ToolOutput>, ToolError> {
        let blocks = extract_bash_blocks(response);
        if blocks.is_empty() {
            return Ok(None);
        }

        // Resolve with no call-site context so legacy path gets the same CWD/env
        // treatment as the structured-tool-call path (default_env, skill_env, blocklist).
        let resolved = match self.resolve_context(None) {
            Ok(resolved) => resolved,
            Err(e) => return Err(self.refuse(&blocks.join("\n"), None, e.into()).await),
        };

        let mut outputs = Vec::with_capacity(blocks.len());
        let mut cumulative_filter_stats: Option<FilterStats> = None;
        let mut last_envelope: Option<ShellOutputEnvelope> = None;
        let mut overall = ToolStatus::Success;
        let blocks_executed = u32::try_from(blocks.len()).unwrap_or(u32::MAX);

        for block in &blocks {
            let BlockResult {
                output_line,
                filter_stats: per_block_stats,
                envelope,
                status: block_status,
            } = match self.execute_block(block, skip_confirm, &resolved).await {
                Ok(result) => result,
                // The earlier blocks have had their effects. A timeout ends with exit code 1.
                Err(e) => {
                    let earlier = (!outputs.is_empty()).then(|| outputs.join("\n\n"));
                    return Err(warned(e, 1, earlier));
                }
            };
            // The envelope and the status come from the same block: the first failing one,
            // else the latest.
            let first_failure =
                overall == ToolStatus::Success && block_status != ToolStatus::Success;
            if first_failure {
                overall = block_status;
            }
            if let Some(fs) = per_block_stats {
                let stats = cumulative_filter_stats.get_or_insert_with(FilterStats::default);
                stats.raw_chars += fs.raw_chars;
                stats.filtered_chars += fs.filtered_chars;
                stats.raw_lines += fs.raw_lines;
                stats.filtered_lines += fs.filtered_lines;
                stats.confidence = Some(match (stats.confidence, fs.confidence) {
                    (Some(prev), Some(cur)) => crate::filter::worse_confidence(prev, cur),
                    (Some(prev), None) => prev,
                    (None, Some(cur)) => cur,
                    (None, None) => unreachable!(),
                });
                if stats.command.is_none() {
                    stats.command = fs.command;
                }
                if stats.kept_lines.is_empty() && !fs.kept_lines.is_empty() {
                    stats.kept_lines = fs.kept_lines;
                }
            }
            if first_failure || overall == ToolStatus::Success {
                last_envelope = Some(envelope);
            }
            outputs.push(output_line);
        }

        let raw_response = last_envelope
            .as_ref()
            .and_then(|e| serde_json::to_value(e).ok());

        Ok(Some(ToolOutput {
            tool_name: ToolName::new("bash"),
            summary: outputs.join("\n\n"),
            blocks_executed,
            filter_stats: cumulative_filter_stats,
            diff: None,
            streamed: self.tool_event_tx.is_some(),
            terminal_id: None,
            locations: None,
            raw_response,
            claim_source: Some(ClaimSource::Shell),
            status: overall,
            ..Default::default()
        }))
    }

    async fn execute_block(
        &self,
        block: &str,
        skip_confirm: bool,
        resolved: &ResolvedContext,
    ) -> Result<BlockResult, ToolError> {
        let run = self
            .run_audited(block, skip_confirm, resolved, None)
            .await?;
        Ok(BlockResult {
            output_line: run.output_line(block),
            filter_stats: run.filter_stats,
            envelope: run.envelope,
            status: run.status,
        })
    }

    /// Execute `command` using a pre-resolved [`ResolvedContext`] (from `resolve_context`).
    ///
    /// This is the structured-tool-call path — it uses the resolved CWD and env directly
    /// instead of re-reading process state on every call.
    #[tracing::instrument(name = "tools.shell.execute_block", skip(self, resolved), level = "info",
        fields(cwd = %resolved.cwd.display(), env_name = resolved.name.as_deref().unwrap_or("")))]
    async fn execute_block_with_context(
        &self,
        command: &str,
        skip_confirm: bool,
        resolved: &ResolvedContext,
        tool_call_id: Option<&zeph_common::ToolExecutionId>,
    ) -> Result<Option<ToolOutput>, ToolError> {
        let run = self
            .run_audited(command, skip_confirm, resolved, tool_call_id)
            .await?;
        Ok(Some(ToolOutput {
            tool_name: ToolName::new("bash"),
            summary: run.output_line(command),
            blocks_executed: 1,
            filter_stats: run.filter_stats,
            diff: None,
            streamed: false,
            terminal_id: None,
            locations: None,
            raw_response: None,
            claim_source: Some(ClaimSource::Shell),
            status: run.status,
            ..Default::default()
        }))
    }

    /// Check, run and audit one foreground command.
    ///
    /// A started run leaves exactly one final audit entry, also when this future is dropped:
    /// see [`AbandonedRun`].
    async fn run_audited(
        &self,
        command: &str,
        skip_confirm: bool,
        resolved: &ResolvedContext,
        tool_call_id: Option<&zeph_common::ToolExecutionId>,
    ) -> Result<CompletedRun, ToolError> {
        let admitted = self
            .check_command(command, skip_confirm, &resolved.cwd)
            .and_then(|()| Ok(self.capture_snapshot_for(command, resolved)?));
        let (snapshot, snapshot_warning) = match admitted {
            Ok(admitted) => admitted,
            Err(refusal) => return Err(self.refuse(command, Some(resolved), refusal).await),
        };

        self.emit_started(command, resolved);

        let start = Instant::now();
        let sandbox_pair = self
            .sandbox
            .as_ref()
            .zip(self.sandbox_policy.as_ref())
            .map(|(sb, pol)| (sb.as_ref(), pol));
        // Declared before the run future, so a drop kills the child before this acts.
        let mut abandoned = AbandonedRun {
            executor: self,
            command,
            resolved,
            started: start,
            snapshot,
            armed: true,
        };
        let BashRun {
            mut envelope,
            out,
            termination,
        } = execute_bash_with_context(
            command,
            self.timeout,
            self.tool_event_tx.as_ref(),
            tool_call_id,
            self.cancel_token.as_ref(),
            resolved,
            sandbox_pair,
        )
        .await;
        let exit_code = envelope.exit_code;
        let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let cancelled = self.is_cancelled_exit(exit_code, termination);

        if let Some(snap) = abandoned.snapshot.take()
            && let Some(surviving) = self
                .maybe_rollback(snap, command, exit_code, termination, duration_ms)
                .await
            && self.checkpoints_enabled
            && !cancelled
        {
            self.record_checkpoint(surviving, command);
        }

        if cancelled {
            // Still armed: dropping it records the `cancelled` entry.
            drop(abandoned);
            self.flush_audit().await;
            return Err(ToolError::Cancelled);
        }

        if let Some((result, err)) = self.classify_failure(&out, termination, exit_code) {
            abandoned.disarm();
            self.log_audit(command, result, duration_ms, None, Some(exit_code), false)
                .await;
            self.emit_completed(command, &out, false, None, None).await;
            return Err(warned(err, exit_code, snapshot_warning));
        }

        let status = ToolStatus::from_exit_code(exit_code);
        let (filtered, filter_stats) = self.apply_output_filter(command, &out, exit_code);

        self.emit_completed(
            command,
            &out,
            !status.is_failure(),
            filter_stats.clone(),
            None,
        )
        .await;

        // Mark truncated if output was shortened during filtering.
        envelope.truncated = filtered.len() < out.len();

        abandoned.disarm();
        self.log_audit_with_context(
            command,
            audit_result_for(status, &out, self.audit_logger.as_deref()),
            duration_ms,
            None,
            Some(exit_code),
            envelope.truncated,
            resolved,
        )
        .await;

        Ok(CompletedRun {
            envelope,
            filtered,
            filter_stats,
            status,
            snapshot_warning,
        })
    }

    fn emit_started(&self, command: &str, resolved: &ResolvedContext) {
        if let Some(ref tx) = self.tool_event_tx {
            let sandbox_profile = self
                .sandbox_policy
                .as_ref()
                .map(|p| format!("{:?}", p.profile));
            // Non-terminal streaming event: use try_send (drop on full).
            let _ = tx.try_send(ToolEvent::Started {
                tool_name: ToolName::new("bash"),
                command: command.to_owned(),
                sandbox_profile,
                resolved_cwd: Some(resolved.cwd.display().to_string()),
                execution_env: resolved.name.clone(),
            });
        }
    }

    fn capture_snapshot_for(
        &self,
        block: &str,
        resolved: &ResolvedContext,
    ) -> Result<(Option<TransactionSnapshot>, Option<String>), ToolError> {
        if !(self.transactional || self.checkpoints_enabled) {
            return Ok((None, None));
        }
        let cwd = &resolved.cwd;
        let affected = affected_paths(
            block,
            cwd,
            resolved.env.get("HOME").map(std::path::Path::new),
            &self.transaction_scope_matchers,
        );
        if !is_write_command(block) && !affected.directory_at_risk {
            return Ok((None, None));
        }
        let mut uncovered = self.rollback_gaps(&affected, cwd);
        if !uncovered.is_empty() {
            tracing::warn!(
                targets = ?uncovered,
                "transaction snapshot: rollback will not cover these"
            );
            if self.snapshot_required {
                return Err(ToolError::SnapshotFailed {
                    reason: uncovered.join("; "),
                });
            }
        }
        let mut named = self.confined(affected.named, cwd);
        let mut bare = self.confined(affected.bare, cwd);
        bare.retain(|path| !named.contains(path));
        if self.snapshot_required {
            named.append(&mut bare);
        }
        if named.is_empty() && bare.is_empty() {
            return Ok((None, not_covered_warning(&uncovered)));
        }
        match TransactionSnapshot::capture_with_optional(&named, &bare, self.max_snapshot_bytes) {
            Ok((snap, left_out)) => {
                tracing::debug!(
                    files = snap.file_count(),
                    bytes = snap.total_bytes(),
                    "transaction snapshot captured"
                );
                uncovered.extend(
                    left_out
                        .iter()
                        .map(|(path, e)| format!("{}: {e}", name_in_warning(path, cwd))),
                );
                let warning = not_covered_warning(&uncovered);
                Ok(((snap.file_count() > 0).then_some(snap), warning))
            }
            Err(e) if self.snapshot_required => Err(ToolError::SnapshotFailed {
                reason: e.to_string(),
            }),
            Err(e) => {
                tracing::warn!(err = %e, "transaction snapshot failed, proceeding without rollback");
                Ok((
                    None,
                    Some(format!("[warn] snapshot failed: {e}; rollback unavailable")),
                ))
            }
        }
    }

    /// Why a rollback would not cover some of what the command writes.
    fn rollback_gaps(&self, affected: &AffectedPaths, cwd: &std::path::Path) -> Vec<String> {
        let mut gaps: Vec<String> = affected
            .uncovered
            .iter()
            .map(|(name, gap)| format!("{}: {gap}", readable_name(name.clone(), name)))
            .collect();
        if affected.skipped_script {
            gaps.push("a part of the command is too deeply nested or too long to read".to_owned());
        }
        for target in &affected.written {
            let target = cwd.join(target);
            if holds_nothing(&crate::file::normalize_path(&target)) {
                continue;
            }
            let gap = match self.coverable(&target) {
                Ok(path) if path.is_symlink() => Gap::SymbolicLink,
                Ok(_) => continue,
                Err(gap) => gap,
            };
            gaps.push(format!("{}: {gap}", name_in_warning(&target, cwd)));
        }
        gaps
    }

    /// The path to capture for `path`, or why a rollback cannot cover it.
    fn coverable(&self, path: &std::path::Path) -> Result<PathBuf, Gap> {
        let path = resolve_parents(path).ok_or(Gap::UnresolvedParent)?;
        let allowed = &self.allowed_paths_canonical;
        if !allowed.is_empty() && !is_path_within(&canonicalize_or_nearest_ancestor(&path), allowed)
        {
            return Err(Gap::OutsideAllowedPaths);
        }
        Ok(path)
    }

    /// Resolve `written` against `cwd` and drop what a rollback cannot cover.
    ///
    /// `affected_paths()` strips redirect operators (`>`, `>>`, `2>`) and yields bare path
    /// strings; glued redirect tokens (e.g. `>../../etc/foo`) can produce out-of-sandbox
    /// paths that `validate_sandbox_with_cwd` never saw, so none is captured.
    fn confined(&self, written: Vec<PathBuf>, cwd: &std::path::Path) -> Vec<PathBuf> {
        let mut confined: Vec<PathBuf> = written
            .into_iter()
            // The command resolves relative paths against its own cwd, not that of Zeph.
            .filter_map(|written| match self.coverable(&cwd.join(written)) {
                Ok(path) => Some(path),
                Err(gap) => {
                    tracing::debug!(%gap, "checkpoint: skipping a path");
                    None
                }
            })
            .collect();
        // Two spellings of one file must not count twice against the snapshot size.
        confined.sort_unstable();
        confined.dedup();
        confined
    }

    /// Perform auto-rollback if conditions are met, consuming the snapshot.
    ///
    /// Returns `Some(snap)` when the snapshot survived (no rollback fired) — the caller
    /// must then either record it as a checkpoint or drop it. Returns `None` when rollback
    /// consumed the snapshot. This design ensures exactly one consumer per snapshot (S1 fix).
    async fn maybe_rollback(
        &self,
        snap: TransactionSnapshot,
        block: &str,
        exit_code: i32,
        termination: BashTermination,
        duration_ms: u64,
    ) -> Option<TransactionSnapshot> {
        match self.rollback_and_record(snap, block, exit_code, termination, duration_ms) {
            RollbackStep::Kept(snap) => Some(snap),
            RollbackStep::RolledBack(event) => {
                self.flush_audit().await;
                if let Some(ref tx) = self.tool_event_tx
                    && let Some(event) = event
                {
                    // Terminal event: must deliver. Use send().await.
                    let _ = tx.send(event).await;
                }
                None
            }
        }
    }

    /// The part of a rollback that needs no `.await`, so a `Drop` implementation can run it.
    fn rollback_and_record(
        &self,
        snap: TransactionSnapshot,
        block: &str,
        exit_code: i32,
        termination: BashTermination,
        duration_ms: u64,
    ) -> RollbackStep {
        // A timeout ends with exit code 1, which the exit-code rules alone would miss (#7440).
        let should_rollback = self.auto_rollback
            && (termination == BashTermination::TimedOut
                || if self.auto_rollback_exit_codes.is_empty() {
                    exit_code >= 2
                } else {
                    self.auto_rollback_exit_codes.contains(&exit_code)
                });
        if !should_rollback {
            return RollbackStep::Kept(snap);
        }
        let (result, event) = match snap.rollback() {
            Ok(report) => {
                tracing::info!(
                    restored = report.restored_count,
                    deleted = report.deleted_count,
                    "transaction rollback completed"
                );
                (
                    AuditResult::Rollback {
                        restored: report.restored_count,
                        deleted: report.deleted_count,
                    },
                    Some(ToolEvent::Rollback {
                        tool_name: ToolName::new("bash"),
                        command: block.to_owned(),
                        restored_count: report.restored_count,
                        deleted_count: report.deleted_count,
                    }),
                )
            }
            Err(e) => {
                tracing::error!(err = %e, "transaction rollback failed");
                (
                    AuditResult::RollbackFailed {
                        restored: e.report.restored_count,
                        deleted: e.report.deleted_count,
                        failed: e.failed_count,
                        message: e.first.to_string(),
                    },
                    None,
                )
            }
        };
        self.record_audit(
            block,
            result,
            duration_ms,
            None,
            Some(exit_code),
            false,
            None,
        );
        RollbackStep::RolledBack(event)
    }

    /// Record a checkpoint for the given command if checkpoints are enabled.
    ///
    /// Called after `maybe_rollback` returns `Some` (snapshot survived). The snapshot
    /// is consumed into the checkpoint stack; the redo stack is cleared per the standard
    /// undo/redo invariant. A command that changed none of the captured files records nothing.
    fn record_checkpoint(&self, mut snap: TransactionSnapshot, command: &str) {
        use std::time::{SystemTime, UNIX_EPOCH};
        let paths = snap.retain_changed();
        if paths.is_empty() {
            return;
        }
        let captured_at_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut stack = self.checkpoint_stack.lock();
        stack.record(Checkpoint {
            before_snapshot: snap,
            command: command.to_owned(),
            paths,
            captured_at_secs,
        });
    }

    fn is_cancelled_exit(&self, exit_code: i32, termination: BashTermination) -> bool {
        termination == BashTermination::Cancelled
            || (exit_code == 130
                && self
                    .cancel_token
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled))
    }

    /// The audit result and error of a run that did not end normally.
    fn classify_failure(
        &self,
        out: &str,
        termination: BashTermination,
        exit_code: i32,
    ) -> Option<(AuditResult, ToolError)> {
        let first_lines = |text: &str| text.lines().take(3).collect::<Vec<_>>().join("; ");
        let message = || first_lines(out);
        // Mask before the lines are joined: a multi-line value no longer matches afterwards.
        let audit_message = || first_lines(&audit_output(self.audit_logger.as_deref(), out));
        match termination {
            BashTermination::TimedOut => Some((
                AuditResult::Timeout,
                ToolError::Timeout {
                    timeout_secs: self.timeout.as_secs(),
                },
            )),
            BashTermination::Cancelled => Some((AuditResult::Cancelled, ToolError::Cancelled)),
            BashTermination::LaunchFailed => Some((
                AuditResult::Error {
                    message: out.to_owned(),
                },
                ToolError::Shell {
                    exit_code,
                    category: crate::error_taxonomy::ToolErrorCategory::PermanentFailure,
                    message: message(),
                },
            )),
            BashTermination::Exited => {
                let category = classify_shell_exit(exit_code, out)?;
                Some((
                    AuditResult::Error {
                        message: audit_message(),
                    },
                    ToolError::Shell {
                        exit_code,
                        category,
                        message: message(),
                    },
                ))
            }
        }
    }

    fn apply_output_filter(
        &self,
        block: &str,
        out: &str,
        exit_code: i32,
    ) -> (String, Option<FilterStats>) {
        let sanitized = sanitize_output(out);
        if let Some(ref registry) = self.output_filter_registry {
            match registry.apply(block, &sanitized, exit_code) {
                Some(fr) => {
                    tracing::debug!(
                        command = block,
                        raw = fr.raw_chars,
                        filtered = fr.filtered_chars,
                        savings_pct = fr.savings_pct(),
                        "output filter applied"
                    );
                    let stats = FilterStats {
                        raw_chars: fr.raw_chars,
                        filtered_chars: fr.filtered_chars,
                        raw_lines: fr.raw_lines,
                        filtered_lines: fr.filtered_lines,
                        confidence: Some(fr.confidence),
                        command: Some(block.to_owned()),
                        kept_lines: fr.kept_lines.clone(),
                    };
                    (fr.output, Some(stats))
                }
                None => (sanitized, None),
            }
        } else {
            (sanitized, None)
        }
    }

    async fn emit_completed(
        &self,
        command: &str,
        output: &str,
        success: bool,
        filter_stats: Option<FilterStats>,
        run_id: Option<RunId>,
    ) {
        if let Some(ref tx) = self.tool_event_tx {
            // Terminal event: must deliver. Use send().await (never dropped).
            let _ = tx
                .send(ToolEvent::Completed {
                    tool_name: ToolName::new("bash"),
                    command: command.to_owned(),
                    output: output.to_owned(),
                    success,
                    filter_stats,
                    diff: None,
                    run_id,
                })
                .await;
        }
    }

    /// The checks that precede every command, foreground and background.
    fn check_command(
        &self,
        command: &str,
        skip_confirm: bool,
        cwd: &std::path::Path,
    ) -> Result<(), Refusal> {
        self.check_permissions(command, skip_confirm)?;
        self.validate_sandbox_with_cwd(command, cwd)?;
        Ok(())
    }

    /// Record why a call ended before any command ran, and return its error.
    ///
    /// Every such exit goes through here, so that none is left out of the audit log.
    async fn refuse(
        &self,
        command: &str,
        resolved: Option<&ResolvedContext>,
        refusal: Refusal,
    ) -> ToolError {
        match refusal {
            Refusal::Confirm(error) => error,
            Refusal::Final { error, result } => {
                self.record_audit(command, result, 0, Some(&error), None, false, resolved);
                self.flush_audit().await;
                error
            }
        }
    }

    /// Check blocklist, permission policy, and confirmation requirements for `block`.
    fn check_permissions(&self, block: &str, skip_confirm: bool) -> Result<(), Refusal> {
        // Deobfuscate before any policy check to prevent bypass via encoding tricks.
        let normalized = deobfuscate::deobfuscate(block);
        let effective = normalized.as_str();

        // Always check the blocklist first — it is a hard security boundary
        // that must not be bypassed by the PermissionPolicy layer.
        // Check both the original block (handles subshell metachar detection) and the
        // normalized form (handles hex/octal bypass). First match wins.
        let blocked_cmd = self
            .find_blocked_command(block)
            .or_else(|| self.find_blocked_command(effective));
        if let Some(blocked) = blocked_cmd {
            return Err(if let Some(suggestion) = safe_fix::suggest_fix(effective) {
                let reason = format!(
                    "blocked command: {blocked} — suggestion: {}",
                    suggestion.alternative
                );
                Refusal::blocked(
                    ToolError::BlockedWithFix {
                        command: blocked,
                        suggestion: Some(suggestion),
                    },
                    reason,
                )
            } else {
                let reason = format!("blocked command: {blocked}");
                Refusal::blocked(ToolError::Blocked { command: blocked }, reason)
            });
        }

        if let Some(ref policy) = self.permission_policy {
            match policy.check("bash", effective) {
                PermissionAction::Deny => {
                    let err = match safe_fix::suggest_fix(effective) {
                        Some(suggestion) => ToolError::BlockedWithFix {
                            command: effective.to_owned(),
                            suggestion: Some(suggestion),
                        },
                        None => ToolError::Blocked {
                            command: effective.to_owned(),
                        },
                    };
                    return Err(Refusal::blocked(
                        err,
                        "denied by permission policy".to_owned(),
                    ));
                }
                PermissionAction::Ask if !skip_confirm => {
                    return Err(Refusal::Confirm(ToolError::ConfirmationRequired {
                        command: effective.to_owned(),
                    }));
                }
                _ => {}
            }
        } else if !skip_confirm {
            // Check original block first (catches subshell metacharacters like `` ` ``),
            // then normalized form (catches obfuscated confirmation-required patterns).
            let confirm_pattern = self
                .find_confirm_command(block)
                .or_else(|| self.find_confirm_command(effective));
            if let Some(pattern) = confirm_pattern {
                return Err(Refusal::Confirm(ToolError::ConfirmationRequired {
                    command: pattern.to_owned(),
                }));
            }
        }

        // Risk chain check — record the call and block if threshold exceeded.
        if let Some(ref chain) = self.risk_chain {
            let verdict = chain.record("bash", effective, self.risk_chain_threshold);
            if verdict.should_block {
                let chain_name = verdict.chain_pattern.map_or("unknown", ChainPattern::name);
                tracing::warn!(
                    chain = chain_name,
                    score = verdict.cumulative_score,
                    "risk chain threshold exceeded"
                );
                let reason = format!(
                    "risk chain blocked: {} (score {:.2})",
                    chain_name, verdict.cumulative_score
                );
                return Err(Refusal::blocked(
                    ToolError::Blocked {
                        command: reason.clone(),
                    },
                    reason,
                ));
            }
        }

        Ok(())
    }

    /// Resolve the effective `(cwd, env, name, trusted)` for a single tool call.
    ///
    /// Implements the 6-step merge defined in the per-turn env spec:
    /// 1. Base = inherited process env.
    /// 2. Filter `env_blocklist`.
    /// 3. Apply `skill_env` overrides, except blocklisted keys.
    /// 4. If `ctx` or `default_env` points to a named registry entry, apply its overrides.
    /// 5. Apply call-site `ctx.env_overrides`.
    /// 6. If context is untrusted, re-apply `env_blocklist` to strip any re-introduced keys.
    ///
    /// CWD precedence (highest wins): call-site `ctx.cwd` → named registry `cwd` → `default_env`
    /// registry `cwd` → `std::env::current_dir()`.
    #[tracing::instrument(name = "tools.shell.resolve_context", skip(self, ctx), level = "info")]
    pub(crate) fn resolve_context(
        &self,
        ctx: Option<&ExecutionContext>,
    ) -> Result<ResolvedContext, ToolError> {
        // Step 1: base env = process env.
        let mut env: HashMap<String, String> = std::env::vars().collect();

        // Step 2: filter env_blocklist (prefix match).
        env.retain(|k, _| !self.is_env_blocked(k));

        // Step 3: apply skill_env. Filtered here: a trusted context skips step 6.
        if let Some(skill) = self.skill_env.read().as_ref() {
            for (k, v) in skill.iter().filter(|(k, _)| !self.is_env_blocked(k)) {
                env.insert(k.clone(), v.clone());
            }
        }

        // Determine the resolved name, cwd_override, and trusted flag.
        let mut resolved_name: Option<String> = None;
        let mut cwd_override: Option<PathBuf> = None;
        let mut trusted = false;

        // Resolve via default_env registry entry (lowest priority named layer).
        if let Some(default_name) = &self.default_env
            && let Some(default_ctx) = self.environments.get(default_name.as_str())
        {
            resolved_name.get_or_insert_with(|| default_name.clone());
            if cwd_override.is_none() {
                cwd_override = default_ctx.cwd().map(ToOwned::to_owned);
            }
            trusted = default_ctx.is_trusted();
            for (k, v) in default_ctx.env_overrides() {
                env.insert(k.clone(), v.clone());
            }
        }

        // Step 4: if call-site ctx names a registry entry, apply its overrides.
        if let Some(ctx) = ctx {
            if let Some(name) = ctx.name() {
                if let Some(reg_ctx) = self.environments.get(name) {
                    resolved_name = Some(name.to_owned());
                    if let Some(cwd) = reg_ctx.cwd() {
                        cwd_override = Some(cwd.to_owned());
                    }
                    trusted = reg_ctx.is_trusted();
                    for (k, v) in reg_ctx.env_overrides() {
                        env.insert(k.clone(), v.clone());
                    }
                } else {
                    return Err(ToolError::Execution(std::io::Error::other(format!(
                        "unknown execution environment '{name}'"
                    ))));
                }
            }

            // Step 5: apply call-site cwd and env overrides (highest priority).
            if let Some(cwd) = ctx.cwd() {
                cwd_override = Some(cwd.to_owned());
            }
            if !ctx.is_trusted() {
                trusted = false;
            }
            for (k, v) in ctx.env_overrides() {
                env.insert(k.clone(), v.clone());
            }
        }

        // Step 6: re-apply blocklist for untrusted contexts (prefix match).
        if !trusted {
            env.retain(|k, _| !self.is_env_blocked(k));
        }

        // Resolve final CWD: override (canonicalized) or process CWD.
        let cwd = if let Some(raw) = cwd_override {
            // Make relative paths absolute before canonicalize so they resolve
            // correctly regardless of the process working directory.
            let raw = if raw.is_absolute() {
                raw
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(raw)
            };
            let canonical = raw
                .canonicalize()
                .map_err(|_| ToolError::SandboxViolation {
                    path: raw.display().to_string(),
                })?;
            // Validate against allowed_paths.
            if !self
                .allowed_paths_canonical
                .iter()
                .any(|p| canonical.starts_with(p))
            {
                return Err(ToolError::SandboxViolation {
                    path: canonical.display().to_string(),
                });
            }
            canonical
        } else {
            self.clamped_process_cwd()
        };

        Ok(ResolvedContext {
            cwd,
            env,
            name: resolved_name,
            trusted,
        })
    }

    fn is_env_blocked(&self, key: &str) -> bool {
        self.env_blocklist
            .iter()
            .any(|prefix| key.starts_with(prefix.as_str()))
    }

    /// Resolve the process cwd for the no-`cwd_override` fallback, clamped into the
    /// sandbox when it falls outside `allowed_paths` (#6208).
    ///
    /// Returns the raw process cwd unchanged when no sandbox is configured, or when
    /// the (canonicalized) process cwd already lies within `allowed_paths`. Otherwise
    /// confines the fallback to the first allowed root (preferring one that is
    /// actually a directory) so that path-token-free and bare-filename commands
    /// (`ls`, `pwd`, `cat foo`) cannot read/write outside the intended sandbox.
    fn clamped_process_cwd(&self) -> PathBuf {
        let process_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let Some(first_allowed) = self.allowed_paths_canonical.first() else {
            return process_cwd;
        };
        let canon = canonicalize_or_nearest_ancestor(&process_cwd);
        if is_path_within(&canon, &self.allowed_paths_canonical) {
            return canon;
        }
        self.allowed_paths_canonical
            .iter()
            .find(|p| p.is_dir())
            .unwrap_or(first_allowed)
            .clone()
    }

    fn validate_sandbox_with_cwd(
        &self,
        code: &str,
        cwd: &std::path::Path,
    ) -> Result<(), ToolError> {
        for token in extract_paths(code) {
            if has_traversal(&token) {
                return Err(ToolError::SandboxViolation { path: token });
            }

            if self.allowed_paths_canonical.is_empty() {
                continue;
            }

            let path = if token.starts_with('/') {
                PathBuf::from(&token)
            } else {
                cwd.join(&token)
            };
            // For existing paths, canonicalize to resolve symlinks before the prefix
            // check — `std::path::absolute` does NOT collapse `..` or follow symlinks.
            // For non-existent paths, canonicalize the nearest existing ancestor and
            // reattach the suffix: this rejects `allowed/../../etc/shadow` while
            // allowing references to not-yet-created files within allowed dirs.
            let canonical = canonicalize_or_nearest_ancestor(&path);
            if !self
                .allowed_paths_canonical
                .iter()
                .any(|allowed| canonical.starts_with(allowed))
            {
                return Err(ToolError::SandboxViolation {
                    path: canonical.display().to_string(),
                });
            }
        }
        Ok(())
    }

    /// Test-only convenience wrapping [`Self::validate_sandbox_with_cwd`] with the raw
    /// process cwd. Production code must resolve cwd via `resolve_context` first.
    #[cfg(test)]
    fn validate_sandbox(&self, code: &str) -> Result<(), ToolError> {
        let cwd = std::env::current_dir().unwrap_or_default();
        self.validate_sandbox_with_cwd(code, &cwd)
    }

    /// Scan `code` for commands that match the configured blocklist.
    ///
    /// The function normalizes input via [`strip_shell_escapes`] (decoding `$'\xNN'`,
    /// `$'\NNN'`, backslash escapes, and quote-splitting) and then splits on shell
    /// metacharacters (`||`, `&&`, `;`, `|`, `\n`) via [`tokenize_commands`].  Each
    /// resulting token sequence is tested against every entry in `blocked_commands`
    /// through [`tokens_match_pattern`], which handles transparent prefixes (`env`,
    /// `command`, `exec`, etc.), absolute paths, and dot-suffixed variants.
    ///
    /// # Known limitations
    ///
    /// The following constructs are **not** detected by this function:
    ///
    /// - **Here-strings** `<<<` with a shell interpreter: the outer command is the
    ///   shell (`bash`, `sh`), which is not blocked by default; the payload string is
    ///   opaque to this filter.
    ///   Example: `bash <<< 'sudo rm -rf /'` — inner payload is not parsed.
    ///
    /// - **`eval` and `bash -c` / `sh -c`**: the string argument is not parsed; any
    ///   blocked command embedded as a string argument passes through undetected.
    ///   Example: `eval 'sudo rm -rf /'`.
    ///
    /// - **Variable expansion**: `strip_shell_escapes` does not resolve variable
    ///   references, so `cmd=sudo; $cmd rm` bypasses the blocklist.
    ///
    /// `$(...)`, backtick, `<(...)`, and `>(...)` substitutions are detected by
    /// [`extract_subshell_contents`], which extracts the inner command string and
    /// checks it against the blocklist separately.  The default `confirm_patterns`
    /// in [`ShellConfig`] additionally include `"$("`, `` "`" ``, `"<("`, `">("`,
    /// `"<<<"`, and `"eval "`, so those constructs also trigger a confirmation
    /// request via [`find_confirm_command`] before execution.
    ///
    /// For high-security deployments, complement this filter with OS-level sandboxing
    /// (Linux namespaces, seccomp, or similar) to enforce hard execution boundaries.
    /// Scan `code` for commands that match the configured blocklist.
    ///
    /// Returns an owned `String` because the backing `Vec<String>` lives inside an
    /// `ArcSwap` that may be replaced between calls — borrowing from the snapshot
    /// guard would be unsound after the guard drops.
    fn find_blocked_command(&self, code: &str) -> Option<String> {
        let snapshot = self.policy.load_full();
        let cleaned = strip_shell_escapes(&code.to_lowercase());
        if let Some(hit) = match_blocklist_tokens(&cleaned, &snapshot.blocked_commands) {
            return Some(hit);
        }
        // Also check commands embedded inside subshell constructs.
        for inner in extract_subshell_contents(&cleaned) {
            if let Some(hit) = match_blocklist_tokens(&inner, &snapshot.blocked_commands) {
                return Some(hit);
            }
        }
        None
    }

    fn find_confirm_command(&self, code: &str) -> Option<&str> {
        let normalized = code.to_lowercase();
        for pattern in &self.confirm_patterns {
            if normalized.contains(pattern.as_str()) {
                return Some(pattern.as_str());
            }
        }
        None
    }

    fn build_audit_entry(
        command: &str,
        result: AuditResult,
        duration_ms: u64,
        error: Option<&ToolError>,
        exit_code: Option<i32>,
        truncated: bool,
        resolved: Option<&ResolvedContext>,
    ) -> AuditEntry {
        let (error_category, error_domain, error_phase) = error.map_or((None, None, None), |e| {
            let cat = e.category();
            (
                Some(AuditErrorCategory::from(cat)),
                Some(AuditErrorDomain::from(cat.domain())),
                Some(cat.phase().label().to_owned()),
            )
        });
        AuditEntry {
            command: command.into(),
            duration_ms,
            error_category,
            error_domain,
            error_phase,
            claim_source: Some(ClaimSource::Shell),
            exit_code,
            truncated,
            execution_env: resolved.and_then(|r| r.name.clone()),
            resolved_cwd: resolved.map(|r| r.cwd.display().to_string()),
            ..AuditEntry::new("shell".into(), result, crate::CallAttribution::default())
        }
    }

    /// Queue a shell audit entry without waiting.
    #[expect(
        clippy::too_many_arguments,
        reason = "These independent inputs are required together at this boundary; a parameter struct would only relocate them."
    )]
    fn record_audit(
        &self,
        command: &str,
        result: AuditResult,
        duration_ms: u64,
        error: Option<&ToolError>,
        exit_code: Option<i32>,
        truncated: bool,
        resolved: Option<&ResolvedContext>,
    ) {
        if let Some(ref logger) = self.audit_logger {
            logger.record(&Self::build_audit_entry(
                command,
                result,
                duration_ms,
                error,
                exit_code,
                truncated,
                resolved,
            ));
        }
    }

    async fn flush_audit(&self) {
        if let Some(ref logger) = self.audit_logger {
            logger.flush().await;
        }
    }

    async fn log_audit(
        &self,
        command: &str,
        result: AuditResult,
        duration_ms: u64,
        error: Option<&ToolError>,
        exit_code: Option<i32>,
        truncated: bool,
    ) {
        self.record_audit(
            command,
            result,
            duration_ms,
            error,
            exit_code,
            truncated,
            None,
        );
        self.flush_audit().await;
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "These independent inputs are required together at this boundary; a parameter struct would only relocate them."
    )]
    async fn log_audit_with_context(
        &self,
        command: &str,
        result: AuditResult,
        duration_ms: u64,
        error: Option<&ToolError>,
        exit_code: Option<i32>,
        truncated: bool,
        resolved: &ResolvedContext,
    ) {
        self.record_audit(
            command,
            result,
            duration_ms,
            error,
            exit_code,
            truncated,
            Some(resolved),
        );
        self.flush_audit().await;
    }
}

impl ToolExecutor for ShellExecutor {
    fn mcp_dispatch_ids(&self) -> std::sync::Arc<crate::registry::McpToolIds> {
        crate::registry::McpToolIds::empty_shared()
    }

    async fn execute(&self, response: &str) -> Result<Option<ToolOutput>, ToolError> {
        self.execute_inner(response, false).await
    }

    // Overrides the trait default (`self.execute(response)`, i.e. no bypass) explicitly:
    // the inherent `execute_confirmed` above is a separate method, invisible to callers that
    // only hold a `&dyn ToolExecutor`/generic `T: ToolExecutor` handle (e.g. through
    // `DynExecutor`'s erasure path). Without this override, dynamic dispatch silently loses
    // the confirmation bypass — the exact regression #6012 was filed for.
    async fn execute_confirmed(&self, response: &str) -> Result<Option<ToolOutput>, ToolError> {
        self.execute_inner(response, true).await
    }

    fn tool_definitions(&self) -> Vec<crate::registry::ToolDef> {
        use crate::registry::{InvocationHint, ToolDef};
        vec![ToolDef {
            id: "bash".into(),
            description: "Execute a shell command and return stdout/stderr.\n\nParameters: command (string, required) - shell command to run\nReturns: stdout and stderr combined, prefixed with exit code\nErrors: Blocked if command matches security policy; Timeout after configured seconds; SandboxViolation if path outside allowed dirs\nExample: {\"command\": \"ls -la /tmp\"}".into(),
            schema: schemars::schema_for!(BashParams),
            invocation: InvocationHint::FencedBlock("bash"),
            output_schema: None,
            server_id: None,
        }]
    }

    async fn execute_tool_call(&self, call: &ToolCall) -> Result<Option<ToolOutput>, ToolError> {
        self.execute_call(call, false).await
    }

    fn set_skill_env(&self, env: Option<std::collections::HashMap<String, String>>) {
        ShellExecutor::set_skill_env(self, env);
    }

    fn checkpoint_undo(&self, n: usize) -> crate::executor::CheckpointActionResult {
        let result = self
            .checkpoint_stack
            .lock()
            .undo(n, self.max_snapshot_bytes);
        crate::executor::CheckpointActionResult {
            reverted_commands: result.reverted_commands,
            restored: result.restored,
            deleted: result.deleted,
            supported: true,
            message: result.message,
        }
    }

    fn checkpoint_redo(&self) -> crate::executor::CheckpointActionResult {
        let result = self.checkpoint_stack.lock().redo(self.max_snapshot_bytes);
        crate::executor::CheckpointActionResult {
            reverted_commands: result.reverted_commands,
            restored: result.restored,
            deleted: result.deleted,
            supported: true,
            message: result.message,
        }
    }

    fn checkpoint_list(&self) -> crate::executor::CheckpointListResult {
        let stack = self.checkpoint_stack.lock();
        let entries = stack
            .list_undo()
            .into_iter()
            .map(|e| crate::executor::CheckpointEntryView {
                index: e.index,
                command: e.command,
                captured_at_secs: e.captured_at_secs,
                file_count: e.file_count,
            })
            .collect();
        crate::executor::CheckpointListResult {
            entries,
            redo_depth: stack.redo_depth(),
            supported: true,
        }
    }

    fn requires_confirmation(&self, _call: &ToolCall) -> bool {
        false
    }

    async fn execute_tool_call_confirmed(
        &self,
        call: &ToolCall,
    ) -> Result<Option<ToolOutput>, ToolError> {
        self.execute_call(call, true).await
    }

    fn is_tool_speculatable(&self, _tool_id: &str) -> bool {
        false
    }
}

impl ShellExecutor {
    /// Run a `bash` tool call. `skip_confirm` waives only the confirmation prompt: the
    /// blocklist, deny rules, path checks, sandbox and risk chain apply either way.
    #[tracing::instrument(name = "tools.shell.execute_tool_call", skip(self, call), level = "info",
        fields(tool_id = %call.tool_id, env = call.context.as_ref().and_then(|c| c.name()).unwrap_or("")))]
    async fn execute_call(
        &self,
        call: &ToolCall,
        skip_confirm: bool,
    ) -> Result<Option<ToolOutput>, ToolError> {
        if call.tool_id != "bash" {
            return Ok(None);
        }
        let params: BashParams = match crate::executor::deserialize_params(&call.params) {
            Ok(params) => params,
            Err(e) => {
                let command = call.params.get("command").and_then(|v| v.as_str());
                return Err(self
                    .refuse(command.unwrap_or_default(), None, e.into())
                    .await);
            }
        };
        if params.command.is_empty() {
            return Ok(None);
        }
        let command = &params.command;

        // Resolve per-turn execution context — done before the background branch so that
        // background tasks also receive the correct env and CWD (spec §6).
        let resolved = match self.resolve_context(call.context.as_ref()) {
            Ok(resolved) => resolved,
            Err(e) => return Err(self.refuse(command, None, e.into()).await),
        };

        if params.background {
            let run_id = self
                .spawn_background_with_context(command, &resolved, skip_confirm)
                .await?;
            let run_id_text = run_id.to_string();
            let id_short = zeph_common::text::truncate_to_bytes_ref(
                &run_id_text,
                zeph_common::text::ByteLimit::new(8),
            );
            return Ok(Some(ToolOutput {
                tool_name: ToolName::new("bash"),
                summary: format!(
                    "[background] started run_id={run_id} — command: {command}\n\
                     The command is running in the background. When it completes, \
                     results will appear at the start of the next turn (run_id_short={id_short})."
                ),
                blocks_executed: 1,
                filter_stats: None,
                diff: None,
                streamed: true,
                terminal_id: None,
                locations: None,
                raw_response: None,
                claim_source: Some(ClaimSource::Shell),
                ..Default::default()
            }));
        }

        self.execute_block_with_context(
            command,
            skip_confirm,
            &resolved,
            call.tool_call_id.as_ref(),
        )
        .await
    }

    /// Test-only convenience. Production code MUST use the structured tool-call path
    /// (`execute_tool_call` -> `resolve_context` -> `spawn_background_with_context`) so the
    /// `allowed_paths` sandbox clamp in `resolve_context` always applies. Gated `#[cfg(test)]`
    /// so a future production caller fails to compile (regression guard for #6217/#6208).
    /// Also gated `#[cfg(not(target_os = "windows"))]`: every caller is a `sleep`-dependent
    /// test that is itself excluded on Windows, which otherwise leaves this method fully
    /// dead code under `-D warnings` on that target (run 29871343200).
    #[cfg(all(test, not(target_os = "windows")))]
    async fn spawn_background(&self, command: &str) -> Result<RunId, ToolError> {
        let resolved = self.resolve_context(None)?;
        self.spawn_background_with_context(command, &resolved, false)
            .await
    }

    /// Spawn `command` as a background process using an already-resolved [`ResolvedContext`].
    ///
    /// The only production entry point for backgrounded shell commands — always call via
    /// `resolve_context` first so the `allowed_paths` sandbox clamp applies.
    ///
    /// All security checks (blocklist, sandbox, permissions) are performed synchronously
    /// before spawning. When the cap (`max_background_runs`) is already reached, this
    /// returns [`ToolError::Blocked`] immediately without spawning.
    ///
    /// On completion the spawned task emits a
    /// `ToolEvent::Completed { run_id: Some(..), .. }` via `tool_event_tx`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Blocked`] when the background run cap is reached or the command
    /// is blocked by policy. Returns other [`ToolError`] variants on sandbox/permission
    /// failures.
    async fn spawn_background_with_context(
        &self,
        command: &str,
        resolved: &ResolvedContext,
        skip_confirm: bool,
    ) -> Result<RunId, ToolError> {
        use std::sync::atomic::Ordering;

        if self.shutting_down.load(Ordering::Acquire) {
            let refusal = Refusal::blocked(
                ToolError::Blocked {
                    command: command.to_owned(),
                },
                "background run refused: the executor is shutting down".to_owned(),
            );
            return Err(self.refuse(command, Some(resolved), refusal).await);
        }

        if let Err(refusal) = self.check_command(command, skip_confirm, &resolved.cwd) {
            return Err(self.refuse(command, Some(resolved), refusal).await);
        }

        let run_id = RunId::new();
        let abort = CancellationToken::new();
        let admitted = {
            let mut runs = self.background_runs.lock();
            let admitted = runs.len() < self.max_background_runs;
            if admitted {
                runs.insert(
                    run_id,
                    BackgroundHandle {
                        command: command.to_owned(),
                        started_at: std::time::Instant::now(),
                        abort: abort.clone(),
                        child_pid: None,
                    },
                );
            }
            admitted
        };
        if !admitted {
            let reason = format!(
                "background run cap reached (max_background_runs={})",
                self.max_background_runs
            );
            let refusal = Refusal::blocked(
                ToolError::Blocked {
                    command: reason.clone(),
                },
                reason,
            );
            return Err(self.refuse(command, Some(resolved), refusal).await);
        }

        let tool_event_tx = self.tool_event_tx.clone();
        let background_completion_tx = self.background_completion_tx.clone();
        let background_runs = Arc::clone(&self.background_runs);
        let timeout = self.background_timeout;
        let sandbox = self.sandbox.clone().zip(self.sandbox_policy.clone());
        self.record_audit(
            command,
            AuditResult::Allowed,
            0,
            None,
            None,
            false,
            Some(resolved),
        );
        // Created here so a task dropped before its first poll still leaves an entry.
        let audit = BackgroundAudit {
            logger: self.audit_logger.clone(),
            command: command.to_owned(),
            resolved: resolved.clone(),
            started: Instant::now(),
            recorded: false,
        };

        if let Some(ref sup) = self.task_supervisor {
            let task_name: Arc<str> = Arc::from(format!("shell_bg_{run_id}").as_str());
            drop(sup.spawn_oneshot(task_name, move || {
                run_background_task_with_env(
                    run_id,
                    timeout,
                    abort,
                    background_runs,
                    tool_event_tx,
                    background_completion_tx,
                    sandbox,
                    audit,
                )
            }));
        } else {
            tokio::spawn(run_background_task_with_env(
                run_id,
                timeout,
                abort,
                background_runs,
                tool_event_tx,
                background_completion_tx,
                sandbox,
                audit,
            ));
        }
        self.flush_audit().await;

        Ok(run_id)
    }

    /// Cancel all in-flight background runs.
    ///
    /// Called during agent shutdown. On Unix, issues SIGTERM/SIGKILL escalation
    /// against each captured process ID before cancelling the token. Each cancelled
    /// run emits a `ToolEvent::Completed { success: false }` event.
    pub async fn shutdown(&self) {
        use std::sync::atomic::Ordering;

        self.shutting_down.store(true, Ordering::Release);

        let handles: Vec<(RunId, String, CancellationToken, Option<u32>)> = {
            let runs = self.background_runs.lock();
            runs.iter()
                .map(|(id, h)| (*id, h.command.clone(), h.abort.clone(), h.child_pid))
                .collect()
        };

        if handles.is_empty() {
            return;
        }

        tracing::info!(
            count = handles.len(),
            "cancelling background shell runs for shutdown"
        );

        for (run_id, command, abort, pid_opt) in &handles {
            abort.cancel();

            #[cfg(unix)]
            if let Some(pid) = pid_opt {
                send_signal_with_escalation(*pid).await;
            }
            #[cfg(not(unix))]
            let _ = pid_opt;

            if let Some(ref tx) = self.tool_event_tx {
                let _ = tx
                    .send(ToolEvent::Completed {
                        tool_name: ToolName::new("bash"),
                        command: command.clone(),
                        output: "[terminated by shutdown]".to_owned(),
                        success: false,
                        filter_stats: None,
                        diff: None,
                        run_id: Some(*run_id),
                    })
                    .await;
            }
        }

        self.background_runs.lock().clear();
    }
}

/// Bytes of output a background completion keeps.
const BACKGROUND_OUTPUT_LIMIT: usize = 4096;

/// The single final audit entry of a background run.
///
/// Dropping it unrecorded records the run as cancelled, so a task stopped from outside leaves
/// an entry too.
struct BackgroundAudit {
    logger: Option<Arc<AuditLogger>>,
    command: String,
    resolved: ResolvedContext,
    started: Instant,
    recorded: bool,
}

impl BackgroundAudit {
    fn record(&mut self, result: AuditResult, exit_code: Option<i32>, truncated: bool) {
        self.recorded = true;
        let duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Some(ref logger) = self.logger {
            logger.record(&ShellExecutor::build_audit_entry(
                &self.command,
                result,
                duration_ms,
                None,
                exit_code,
                truncated,
                Some(&self.resolved),
            ));
        }
    }

    async fn finish(&mut self, result: AuditResult, exit_code: i32, truncated: bool) {
        self.record(result, Some(exit_code), truncated);
        if let Some(ref logger) = self.logger {
            logger.flush().await;
        }
    }
}

impl Drop for BackgroundAudit {
    fn drop(&mut self) {
        if !self.recorded {
            self.record(AuditResult::Cancelled, None, false);
        }
    }
}

fn background_audit_result(
    termination: BashTermination,
    exit_code: i32,
    out: &str,
    logger: Option<&AuditLogger>,
) -> AuditResult {
    match termination {
        BashTermination::TimedOut => AuditResult::Timeout,
        BashTermination::Cancelled => AuditResult::Cancelled,
        BashTermination::LaunchFailed => AuditResult::Error {
            message: out.to_owned(),
        },
        BashTermination::Exited => {
            audit_result_for(ToolStatus::from_exit_code(exit_code), out, logger)
        }
    }
}

/// Drive a background shell run from spawn to completion, using the context that
/// `resolve_context` produced instead of reading `skill_env`/process-env at spawn time.
#[expect(
    clippy::too_many_arguments,
    reason = "These independent inputs are required together at this boundary; a parameter struct would only relocate them."
)]
async fn run_background_task_with_env(
    run_id: RunId,
    timeout: Duration,
    abort: CancellationToken,
    background_runs: Arc<Mutex<HashMap<RunId, BackgroundHandle>>>,
    tool_event_tx: Option<ToolEventTx>,
    background_completion_tx: Option<tokio::sync::mpsc::Sender<BackgroundCompletion>>,
    sandbox: Option<(Arc<dyn Sandbox>, SandboxPolicy)>,
    // A parameter outlives the locals, so the child is killed before this records.
    mut audit: BackgroundAudit,
) {
    let command = audit.command.clone();
    let started_at = std::time::Instant::now();

    let sandbox_pair = sandbox
        .as_ref()
        .map(|(sandbox, policy)| (sandbox.as_ref(), policy));
    let spawned = build_shell_command(
        &command,
        &audit.resolved.env,
        &audit.resolved.cwd,
        sandbox_pair,
    )
    .and_then(SandboxedCommand::spawn);
    let mut running = match spawned {
        Ok(running) => running,
        Err(run) => {
            background_runs.lock().remove(&run_id);
            let result = background_audit_result(
                run.termination,
                run.envelope.exit_code,
                &run.out,
                audit.logger.as_deref(),
            );
            audit.finish(result, run.envelope.exit_code, false).await;
            let completion = BackgroundCompletion {
                run_id,
                exit_code: run.envelope.exit_code,
                output: run.out,
                success: false,
                elapsed_ms: 0,
                command,
            };
            report_background_completion(
                tool_event_tx.as_ref(),
                background_completion_tx.as_ref(),
                completion,
            )
            .await;
            return;
        }
    };
    // Borrowed, not moved: the guard kills the group when the supervisor drops this task.
    let child = &mut running.child;

    if let Some(pid) = child.id()
        && let Some(handle) = background_runs.lock().get_mut(&run_id)
    {
        handle.child_pid = Some(pid);
    }

    let (mut line_rx, _reader_tasks) = spawn_output_readers(child);

    let mut combined = String::new();
    let mut stdout_buf = String::new();
    let mut stderr_buf = String::new();
    let deadline = tokio::time::Instant::now() + timeout;
    let timeout_secs = timeout.as_secs();

    let outcome = run_bash_stream(
        &command,
        deadline,
        Some(&abort),
        tool_event_tx.as_ref(),
        None,
        &mut line_rx,
        &mut combined,
        &mut stdout_buf,
        &mut stderr_buf,
        child,
    )
    .await;
    let BashRun {
        envelope,
        out,
        termination,
    } = finish_bash_run(outcome, timeout_secs, combined, stdout_buf, &stderr_buf);

    let elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let exit_code = envelope.exit_code;
    let success = termination == BashTermination::Exited && exit_code == 0;
    let output = crate::executor::truncate_tool_output_at(&out, BACKGROUND_OUTPUT_LIMIT);

    background_runs.lock().remove(&run_id);
    let result = background_audit_result(termination, exit_code, &out, audit.logger.as_deref());
    audit
        .finish(result, exit_code, out.len() > BACKGROUND_OUTPUT_LIMIT)
        .await;
    let completion = BackgroundCompletion {
        run_id,
        exit_code,
        output,
        success,
        elapsed_ms,
        command,
    };
    report_background_completion(
        tool_event_tx.as_ref(),
        background_completion_tx.as_ref(),
        completion,
    )
    .await;

    tracing::debug!(run_id = %run_id, exit_code, elapsed_ms, "background shell run (with context) completed");
}

/// Tell the UI and the agent how a background run ended.
async fn report_background_completion(
    tool_event_tx: Option<&ToolEventTx>,
    background_completion_tx: Option<&tokio::sync::mpsc::Sender<BackgroundCompletion>>,
    completion: BackgroundCompletion,
) {
    let run_id = completion.run_id;
    emit_completed(
        tool_event_tx,
        &completion.command,
        completion.output.clone(),
        completion.success,
        run_id,
    )
    .await;
    if let Some(tx) = background_completion_tx
        && tx.send(completion).await.is_err()
    {
        tracing::warn!(
            run_id = %run_id,
            "background completion channel closed; agent may have shut down"
        );
    }
}

/// Emit a `ToolEvent::Completed` to `tool_event_tx` if it is set.
async fn emit_completed(
    tool_event_tx: Option<&ToolEventTx>,
    command: &str,
    output: String,
    success: bool,
    run_id: RunId,
) {
    if let Some(tx) = tool_event_tx {
        let _ = tx
            .send(ToolEvent::Completed {
                tool_name: ToolName::new("bash"),
                command: command.to_owned(),
                output,
                success,
                filter_stats: None,
                diff: None,
                run_id: Some(run_id),
            })
            .await;
    }
}

/// Strip shell escape sequences that could bypass command detection.
/// Handles: backslash insertion (`su\do` -> `sudo`), `$'\xNN'` hex and `$'\NNN'` octal
/// escapes, adjacent quoted segments (`"su""do"` -> `sudo`), backslash-newline continuations.
pub(crate) fn strip_shell_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while let Some(&byte) = bytes.get(i) {
        // $'...' ANSI-C quoting: decode \xNN hex and \NNN octal escapes
        if byte == b'$' && bytes.get(i + 1) == Some(&b'\'') {
            let mut j = i + 2; // points after $'
            let mut decoded = String::new();
            let mut valid = false;
            while let Some(&quoted) = bytes.get(j).filter(|&&c| c != b'\'') {
                if quoted == b'\\'
                    && let Some(&next) = bytes.get(j + 1)
                {
                    if next == b'x'
                        && let Some(&[high, low]) = bytes.get(j + 2..j + 4)
                    {
                        // \xNN hex escape
                        let hi = (high as char).to_digit(16);
                        let lo = (low as char).to_digit(16);
                        if let (Some(h), Some(l)) = (hi, lo) {
                            #[expect(
                                clippy::cast_possible_truncation,
                                reason = "Each hex digit is at most 15, so the combined value is at most 255."
                            )]
                            let byte = ((h << 4) | l) as u8;
                            decoded.push(byte as char);
                            j += 4;
                            valid = true;
                            continue;
                        }
                    } else if next.is_ascii_digit() {
                        // \NNN octal escape (up to 3 digits)
                        let mut val = u32::from(next - b'0');
                        let mut len = 2; // consumed \N so far
                        if let Some(&second) = bytes.get(j + 2).filter(|d| d.is_ascii_digit()) {
                            val = val * 8 + u32::from(second - b'0');
                            len = 3;
                            if let Some(&third) = bytes.get(j + 3).filter(|d| d.is_ascii_digit()) {
                                val = val * 8 + u32::from(third - b'0');
                                len = 4;
                            }
                        }
                        decoded.push((val & 0xFF) as u8 as char);
                        j += len;
                        valid = true;
                        continue;
                    }
                    // other \X escape: emit X literally
                    decoded.push(next as char);
                    j += 2;
                } else {
                    decoded.push(quoted as char);
                    j += 1;
                }
            }
            if bytes.get(j) == Some(&b'\'') && valid {
                out.push_str(&decoded);
                i = j + 1;
                continue;
            }
            // not a decodable $'...' sequence — fall through to handle as regular chars
        }
        // backslash-newline continuation: remove both
        if byte == b'\\' && bytes.get(i + 1) == Some(&b'\n') {
            i += 2;
            continue;
        }
        // intra-word backslash: skip the backslash, keep next char (e.g. su\do -> sudo)
        if byte == b'\\'
            && let Some(&escaped) = bytes.get(i + 1).filter(|&&c| c != b'\n')
        {
            out.push(escaped as char);
            i += 2;
            continue;
        }
        // quoted segment stripping: collapse adjacent quoted segments
        if byte == b'"' || byte == b'\'' {
            i += 1;
            while let Some(&inner) = bytes.get(i).filter(|&&c| c != byte) {
                out.push(inner as char);
                i += 1;
            }
            if i < bytes.len() {
                i += 1; // skip closing quote
            }
            continue;
        }
        out.push(byte as char);
        i += 1;
    }
    out
}

/// Extract inner command strings from subshell constructs in `s`.
///
/// Recognises:
/// - Backtick: `` `cmd` `` → `cmd`
/// - Dollar-paren: `$(cmd)` → `cmd`
/// - Process substitution (lt): `<(cmd)` → `cmd`
/// - Process substitution (gt): `>(cmd)` → `cmd`
///
/// Depth counting handles nested parentheses correctly.
pub(crate) fn extract_subshell_contents(s: &str) -> Vec<String> {
    let mut results = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while let Some(&current) = chars.get(i) {
        // Backtick substitution: `...`
        if current == '`' {
            let start = i + 1;
            let mut j = start;
            while chars.get(j).is_some_and(|&c| c != '`') {
                j += 1;
            }
            if j < len
                && let Some(inner) = chars.get(start..j)
            {
                results.push(inner.iter().collect());
            }
            i = j + 1;
            continue;
        }

        // $(...), <(...), >(...)
        let next_is_open_paren = chars.get(i + 1) == Some(&'(');
        let is_paren_subshell = next_is_open_paren && matches!(current, '$' | '<' | '>');

        if is_paren_subshell {
            let start = i + 2;
            let mut depth: usize = 1;
            let mut j = start;
            while depth > 0
                && let Some(&c) = chars.get(j)
            {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                if depth > 0 {
                    j += 1;
                } else {
                    break;
                }
            }
            if depth == 0
                && let Some(inner) = chars.get(start..j)
            {
                results.push(inner.iter().collect());
            }
            i = j + 1;
            continue;
        }

        i += 1;
    }

    results
}

/// Split normalized shell code into sub-commands on `|`, `||`, `&&`, `;`, `\n`.
/// Returns list of sub-commands, each as `Vec<String>` of tokens.
pub(crate) fn tokenize_commands(normalized: &str) -> Vec<Vec<String>> {
    // Replace two-char operators with a single separator, then split on single-char separators
    let replaced = normalized.replace("||", "\n").replace("&&", "\n");
    replaced
        .split([';', '|', '\n'])
        .map(|seg| {
            seg.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<String>>()
        })
        .filter(|tokens| !tokens.is_empty())
        .collect()
}

/// Transparent prefix commands that invoke the next argument as a command.
/// Skipped when determining the "real" command name being invoked.
const TRANSPARENT_PREFIXES: &[&str] = &["env", "command", "exec", "nice", "nohup", "time", "xargs"];

/// Return the basename of a token (last path component after '/').
fn cmd_basename(tok: &str) -> &str {
    tok.rsplit('/').next().unwrap_or(tok)
}

/// Check if the first tokens of a sub-command match a blocked pattern.
/// Handles:
/// - Transparent prefix commands (`env sudo rm` -> checks `sudo`)
/// - Absolute paths (`/usr/bin/sudo rm` -> basename `sudo` is checked)
/// - Dot-suffixed variants (`mkfs` matches `mkfs.ext4`)
/// - Multi-word patterns (`rm -rf /` joined prefix check)
pub(crate) fn tokens_match_pattern(tokens: &[String], pattern: &str) -> bool {
    if tokens.is_empty() || pattern.is_empty() {
        return false;
    }
    let pattern = pattern.trim();
    let pattern_tokens: Vec<&str> = pattern.split_whitespace().collect();
    if pattern_tokens.is_empty() {
        return false;
    }

    // Skip transparent prefix tokens to reach the real command
    let start = tokens
        .iter()
        .position(|t| !TRANSPARENT_PREFIXES.contains(&cmd_basename(t)))
        .unwrap_or(0);
    let Some((command, arguments)) = tokens.get(start..).and_then(<[String]>::split_first) else {
        return false;
    };
    let base = cmd_basename(command);

    if let [pat] = pattern_tokens.as_slice() {
        // Exact match OR dot-suffixed variant (e.g. "mkfs" matches "mkfs.ext4")
        base == *pat || base.starts_with(&format!("{pat}."))
    } else {
        // Multi-word: join first N tokens (using basename for first) and check prefix
        let joined = |argument_count: usize| {
            std::iter::once(base)
                .chain(arguments.iter().take(argument_count).map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let n = pattern_tokens.len().min(arguments.len() + 1);
        joined(n - 1).starts_with(pattern)
            || (arguments.len() >= n && joined(n).starts_with(pattern))
    }
}

fn extract_paths(code: &str) -> Vec<String> {
    let mut result = Vec::new();

    // Tokenize respecting single/double quotes
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' | '\'' => {
                let quote = c;
                for nc in chars.by_ref() {
                    if nc == quote {
                        break;
                    }
                    current.push(nc);
                }
            }
            c if c.is_whitespace() || matches!(c, ';' | '|' | '&') => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    for token in tokens {
        let trimmed = token.trim_end_matches([';', '&', '|']).to_owned();
        if trimmed.is_empty() {
            continue;
        }
        if is_path_like(&trimmed) {
            result.push(trimmed);
        }
    }
    result
}

/// Whether the text of a word marks it as a path: it is absolute, starts with `.` or has a `/`.
fn is_path_like(token: &str) -> bool {
    token.starts_with('/')
        || token.starts_with("./")
        || token.starts_with("../")
        || token == ".."
        || (token.starts_with('.') && token.contains('/'))
        || is_relative_path_token(token)
}

/// Returns `true` if `token` looks like a relative path of the form `word/more`
/// (contains `/` but does not start with `/` or `.`).
///
/// Excluded:
/// - URL schemes (`scheme://`)
/// - Shell variable assignments (`KEY=value`)
#[expect(
    clippy::string_slice,
    reason = "eq_pos comes from find on the same string"
)]
fn is_relative_path_token(token: &str) -> bool {
    // Must contain a slash but not start with `/` (absolute) or `.` (handled above).
    if !token.contains('/') || token.starts_with('/') || token.starts_with('.') {
        return false;
    }
    // Reject URLs: anything with `://`
    if token.contains("://") {
        return false;
    }
    // Reject shell variable assignments: `IDENTIFIER=...`
    if let Some(eq_pos) = token.find('=') {
        let key = &token[..eq_pos];
        if key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
    }
    // First character must be an identifier-start (letter, digit, or `_`).
    token
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Classify non-zero shell exits and stderr patterns into `ToolErrorCategory`.
///
/// Returns `Some(category)` only for well-known failure modes that benefit from
/// structured feedback (exit 126/127, recognisable stderr patterns on a non-zero exit); exit
/// `0` always yields `None`. All other
/// non-zero exits are left as `Ok` output so they surface verbatim to the LLM.
fn classify_shell_exit(
    exit_code: i32,
    output: &str,
) -> Option<crate::error_taxonomy::ToolErrorCategory> {
    use crate::error_taxonomy::ToolErrorCategory;
    match exit_code {
        // A successful exit never becomes an error, whatever the output text says.
        0 => None,
        // exit 126: command found but not executable (OS-level permission/policy)
        126 => Some(ToolErrorCategory::PolicyBlocked),
        // exit 127: command not found in PATH
        127 => Some(ToolErrorCategory::PermanentFailure),
        _ => {
            let lower = output.to_lowercase();
            if lower.contains("permission denied") {
                Some(ToolErrorCategory::PolicyBlocked)
            } else if lower.contains("no such file or directory") {
                Some(ToolErrorCategory::PermanentFailure)
            } else {
                None
            }
        }
    }
}

fn not_covered_warning(entries: &[String]) -> Option<String> {
    (!entries.is_empty()).then(|| format!("[warn] not covered by rollback: {}", entries.join("; ")))
}

/// `error` carrying `warning`, as a failed run has no output to hold it: the snapshot warning,
/// or what earlier blocks printed.
///
/// A cancelled run and a refusal that holds no free text are returned as they are.
fn warned(error: ToolError, exit_code: i32, warning: Option<String>) -> ToolError {
    let Some(warning) = warning else {
        return error;
    };
    match error {
        ToolError::Shell {
            exit_code,
            category,
            message,
        } => ToolError::Shell {
            exit_code,
            category,
            message: format!("{warning}\n{message}"),
        },
        // The variant holds no text. The category, which callers act on, stays the same.
        ToolError::Timeout { .. } => ToolError::Shell {
            exit_code,
            category: error.category(),
            message: format!("{warning}\n{error}"),
        },
        ToolError::SnapshotFailed { reason } => ToolError::SnapshotFailed {
            reason: format!("{warning}\n{reason}"),
        },
        other => other,
    }
}

/// `path` as the rollback warning names it: from `cwd` when they share more than the root.
///
/// Displayed output has absolute paths replaced, so naming the file from the run directory is
/// what tells the user which one it is.
fn name_in_warning(path: &std::path::Path, cwd: &std::path::Path) -> String {
    let shared = path
        .components()
        .zip(cwd.components())
        .take_while(|(a, b)| a == b)
        .count();
    let climbs = cwd.components().count().saturating_sub(shared);
    let name = if climbs == 0 || shared > 1 {
        let mut relative: PathBuf = std::iter::repeat_n("..", climbs).collect();
        relative.extend(path.components().skip(shared));
        if relative.as_os_str().is_empty() {
            relative.push(".");
        }
        relative.display().to_string()
    } else {
        path.display().to_string()
    };
    readable_name(name, &path.to_string_lossy())
}

/// `name`, with the file name of `path` added when path redaction would hide it.
fn readable_name(name: String, path: &str) -> String {
    if zeph_common::secret_redact::sanitize_paths(&name) == name {
        return name;
    }
    match std::path::Path::new(path).file_name() {
        Some(file) => format!("{name} (file name: {})", file.to_string_lossy()),
        None => name,
    }
}

fn has_traversal(path: &str) -> bool {
    path.split(['/', '\\']).any(|seg| seg == "..")
}

/// Whether `path` is under `/dev`, where a rollback has nothing to restore.
fn is_device_path(path: &std::path::Path) -> bool {
    // Shared memory under `/dev` holds real files.
    path.starts_with("/dev") && !path.starts_with("/dev/shm")
}

/// Whether writing to `path` leaves nothing to restore: a device, a pipe or a socket.
fn holds_nothing(path: &std::path::Path) -> bool {
    if is_device_path(path) {
        return true;
    }
    path.symlink_metadata().is_ok_and(|meta| {
        let kind = meta.file_type();
        !(kind.is_file() || kind.is_dir() || kind.is_symlink())
    })
}

/// Canonicalize `path`, resolving symlinks even when `path` itself does not exist yet.
///
/// `Path::canonicalize` requires the full path to exist, which fails for a file that is
/// about to be created (e.g. a checkpoint capture taken before a write). Falling back to
/// `std::path::absolute` in that case does not resolve symlinks, so on macOS a path under
/// `/tmp`/`/var` never becomes `/private/tmp`/`/private/var` — silently breaking any
/// subsequent `starts_with(allowed_paths_canonical)` containment check (#5999).
///
/// This walks up from `path` to the nearest existing ancestor, canonicalizes that
/// ancestor (resolving its symlinks), and reattaches the non-existent suffix. Falls back
/// to `std::path::absolute` (or `path` itself) only when no ancestor can be canonicalized.
fn canonicalize_or_nearest_ancestor(path: &std::path::Path) -> std::path::PathBuf {
    if let Ok(c) = path.canonicalize() {
        return c;
    }
    let components: Vec<_> = path.components().collect();
    let rejoined = (1..=components.len()).rev().find_map(|base_len| {
        let (ancestor, suffix) = components.split_at_checked(base_len)?;
        let candidate: std::path::PathBuf = ancestor.iter().collect();
        let base = candidate.canonicalize().ok()?;
        Some(suffix.iter().fold(base, |acc, c| acc.join(c)))
    });
    rejoined.unwrap_or_else(|| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn extract_bash_blocks(text: &str) -> Vec<&str> {
    crate::executor::extract_fenced_blocks(text, "bash")
}

/// Signal the process group of a run. Every run is spawned as the leader of its own group.
#[cfg(unix)]
fn signal_group(pid: u32, signal: nix::sys::signal::Signal) {
    let Ok(raw) = i32::try_from(pid) else {
        return;
    };
    if let Err(e) = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(raw), signal) {
        tracing::debug!(pid, %signal, err = %e, "signalling the process group failed");
    }
}

/// Send SIGTERM to the process group of `pid`, wait [`GRACEFUL_TERM_MS`], then send SIGKILL.
///
/// **ESRCH on SIGKILL is safe and expected.** If the group exited during the grace period, the
/// OS reports that there is no such group; this is logged at debug level only.
///
/// **PID reuse caveat.** A caller that no longer holds the `Child` could, in theory, signal a
/// new group that reused the id within the 250 ms window.
#[cfg(unix)]
async fn send_signal_with_escalation(pid: u32) {
    use nix::sys::signal::Signal;

    signal_group(pid, Signal::SIGTERM);
    tokio::time::sleep(GRACEFUL_TERM_MS).await;
    signal_group(pid, Signal::SIGKILL);
}

/// Kill a child process and the rest of its process group.
///
/// On Unix, sends SIGTERM to the group, waits [`GRACEFUL_TERM_MS`], then sends SIGKILL. Always
/// finishes with [`tokio::process::Child::kill`] to ensure the `Child` reaper sees the dead
/// process. A descendant that started a session of its own (`setsid`) is not reached.
async fn kill_process_tree(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        send_signal_with_escalation(pid).await;
    }
    let _ = child.kill().await;
}

/// Structured output from a shell command execution.
///
/// Produced by the internal `execute_bash` function and included in the final
/// [`ToolOutput`] and [`AuditEntry`] for the invocation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ShellOutputEnvelope {
    /// Captured standard output, possibly truncated.
    pub stdout: String,
    /// Captured standard error, possibly truncated.
    pub stderr: String,
    /// Process exit code. `0` indicates success by convention.
    pub exit_code: i32,
    /// `true` when the combined output exceeded the configured max and was truncated.
    pub truncated: bool,
}

#[cfg_attr(
    not(all(test, unix)),
    expect(
        dead_code,
        reason = "This helper is used only by the Unix tests of the shell module."
    )
)]
#[expect(
    clippy::too_many_arguments,
    reason = "These independent inputs are required together at this boundary; a parameter struct would only relocate them."
)]
async fn execute_bash(
    code: &str,
    timeout: Duration,
    event_tx: Option<&ToolEventTx>,
    cancel_token: Option<&CancellationToken>,
    extra_env: Option<&std::collections::HashMap<String, String>>,
    env_blocklist: &[String],
    sandbox: Option<(&dyn Sandbox, &SandboxPolicy)>,
    tool_call_id: Option<&zeph_common::ToolExecutionId>,
) -> (ShellOutputEnvelope, String) {
    let mut env: HashMap<String, String> = std::env::vars()
        .filter(|(key, _)| {
            !env_blocklist
                .iter()
                .any(|prefix| key.starts_with(prefix.as_str()))
        })
        .collect();
    env.extend(extra_env.into_iter().flat_map(Clone::clone));
    let resolved = ResolvedContext {
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        env,
        name: None,
        trusted: false,
    };
    execute_bash_with_context(
        code,
        timeout,
        event_tx,
        tool_call_id,
        cancel_token,
        &resolved,
        sandbox,
    )
    .await
    .into_pair()
}

/// One `bash -c` invocation ready to spawn, with what must outlive the child.
struct SandboxedCommand {
    cmd: Command,
    guard: SandboxGuard,
}

impl SandboxedCommand {
    fn spawn(mut self) -> Result<KillOnAbandon, BashRun> {
        match self.cmd.spawn() {
            Ok(child) => Ok(KillOnAbandon {
                child,
                _sandbox: self.guard,
            }),
            Err(e) => Err(spawn_error_run(&e)),
        }
    }
}

/// Build the command of one run, foreground or background.
///
/// The order matters: [`Sandbox::wrap`] may discard what was set before it and owns standard
/// input, so only program, arguments and a null standard input precede it. The environment is
/// cleared and replaced with `env`, which `resolve_context` has already filtered.
fn build_shell_command(
    code: &str,
    env: &HashMap<String, String>,
    cwd: &std::path::Path,
    sandbox: Option<(&dyn Sandbox, &SandboxPolicy)>,
) -> Result<SandboxedCommand, BashRun> {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(code).stdin(Stdio::null());
    let guard = apply_sandbox(&mut cmd, sandbox)?;
    cmd.env_clear()
        .envs(env.iter().filter(|(name, _)| {
            sandbox.is_none_or(|(backend, policy)| backend.admits_env_var(name, policy))
        }))
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A group of its own, so the whole tree of the run can be signalled.
    #[cfg(unix)]
    cmd.process_group(0);
    Ok(SandboxedCommand { cmd, guard })
}

/// Execute `code` using a pre-resolved [`ResolvedContext`].
///
/// Unlike [`execute_bash`], this function receives the *final merged env* from
/// `resolve_context` and sets `current_dir` to the resolved CWD.
async fn execute_bash_with_context(
    code: &str,
    timeout: Duration,
    event_tx: Option<&ToolEventTx>,
    tool_call_id: Option<&zeph_common::ToolExecutionId>,
    cancel_token: Option<&CancellationToken>,
    resolved: &ResolvedContext,
    sandbox: Option<(&dyn Sandbox, &SandboxPolicy)>,
) -> BashRun {
    match build_shell_command(code, &resolved.env, &resolved.cwd, sandbox) {
        Ok(command) => {
            run_bash_command(command, code, timeout, event_tx, cancel_token, tool_call_id).await
        }
        Err(run) => run,
    }
}

/// A child whose process group is killed when its run future is dropped before the child is
/// reaped. It also keeps the sandbox files the child reads.
struct KillOnAbandon {
    child: tokio::process::Child,
    _sandbox: SandboxGuard,
}

impl Drop for KillOnAbandon {
    fn drop(&mut self) {
        // `id()` is `None` once the child was waited for: a finished command is left alone.
        let Some(pid) = self.child.id() else {
            return;
        };
        #[cfg(unix)]
        signal_group(pid, nix::sys::signal::Signal::SIGKILL);
        #[cfg(not(unix))]
        let _ = pid;
        let _ = self.child.start_kill();
    }
}

/// Spawn and stream `command` to completion, recording how it terminated.
async fn run_bash_command(
    command: SandboxedCommand,
    code: &str,
    timeout: Duration,
    event_tx: Option<&ToolEventTx>,
    cancel_token: Option<&CancellationToken>,
    tool_call_id: Option<&zeph_common::ToolExecutionId>,
) -> BashRun {
    let mut running = match command.spawn() {
        Ok(running) => running,
        Err(run) => return run,
    };
    let child = &mut running.child;

    let (mut line_rx, _reader_tasks) = spawn_output_readers(child);

    let mut combined = String::new();
    let mut stdout_buf = String::new();
    let mut stderr_buf = String::new();
    let deadline = tokio::time::Instant::now() + timeout;

    let outcome = run_bash_stream(
        code,
        deadline,
        cancel_token,
        event_tx,
        tool_call_id,
        &mut line_rx,
        &mut combined,
        &mut stdout_buf,
        &mut stderr_buf,
        child,
    )
    .await;
    finish_bash_run(
        outcome,
        timeout.as_secs(),
        combined,
        stdout_buf,
        &stderr_buf,
    )
}

/// `out` as an audit entry carries it.
///
/// The stderr prefix splits a multi-line value, so it is dropped when `out` holds one.
fn audit_output<'a>(logger: Option<&AuditLogger>, out: &'a str) -> Cow<'a, str> {
    let Some(logger) = logger else {
        return Cow::Borrowed(out);
    };
    let plain = out.replace(STDERR_PREFIX, "");
    let masked = logger.mask_text(&plain);
    if masked == plain {
        Cow::Borrowed(out)
    } else {
        Cow::Owned(masked)
    }
}

/// Audit result for a completed (not timed-out, not launch-failed) shell run.
fn audit_result_for(status: ToolStatus, out: &str, logger: Option<&AuditLogger>) -> AuditResult {
    if status.is_failure() {
        AuditResult::Error {
            message: audit_output(logger, out).into_owned(),
        }
    } else {
        AuditResult::Success
    }
}

/// A foreground run that ended normally and was audited.
struct CompletedRun {
    envelope: ShellOutputEnvelope,
    filtered: String,
    filter_stats: Option<FilterStats>,
    status: ToolStatus,
    snapshot_warning: Option<String>,
}

impl CompletedRun {
    fn output_line(&self, command: &str) -> String {
        let filtered = &self.filtered;
        match &self.snapshot_warning {
            Some(warn) => format!("{warn}\n$ {command}\n{filtered}"),
            None => format!("$ {command}\n{filtered}"),
        }
    }
}

/// Why a call ended before any command ran.
enum Refusal {
    /// The user is asked first; the call is not over, so nothing is recorded.
    Confirm(ToolError),
    /// The call is turned down or failed, and gets one audit entry.
    Final {
        error: ToolError,
        result: AuditResult,
    },
}

impl Refusal {
    fn blocked(error: ToolError, reason: String) -> Self {
        Self::Final {
            error,
            result: AuditResult::Blocked { reason },
        }
    }
}

impl From<ToolError> for Refusal {
    fn from(error: ToolError) -> Self {
        match error {
            ToolError::SandboxViolation { .. } => {
                let reason = error.to_string();
                Self::blocked(error, reason)
            }
            _ => Self::Final {
                result: AuditResult::Error {
                    message: error.to_string(),
                },
                error,
            },
        }
    }
}

/// What became of a transaction snapshot.
enum RollbackStep {
    /// No rollback was due; the snapshot can become a checkpoint.
    Kept(TransactionSnapshot),
    /// A rollback ran. The event is `None` when it failed.
    RolledBack(Option<ToolEvent>),
}

/// Exit code under which the rollback rules treat an abandoned run.
const CANCELLED_EXIT_CODE: i32 = 130;

/// Records a started foreground run that ends without its final audit entry, because it was
/// cancelled or its future was dropped.
///
/// A rollback from `Drop` does not wait for the killed processes to die, so a last write of
/// theirs can land after the restore.
struct AbandonedRun<'a> {
    executor: &'a ShellExecutor,
    command: &'a str,
    resolved: &'a ResolvedContext,
    started: Instant,
    snapshot: Option<TransactionSnapshot>,
    armed: bool,
}

impl AbandonedRun<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AbandonedRun<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Some(snap) = self.snapshot.take()
            && let RollbackStep::RolledBack(Some(event)) = self.executor.rollback_and_record(
                snap,
                self.command,
                CANCELLED_EXIT_CODE,
                BashTermination::Cancelled,
                duration_ms,
            )
            && let Some(ref tx) = self.executor.tool_event_tx
        {
            // `Drop` cannot wait for room in the channel.
            let _ = tx.try_send(event);
        }
        self.executor.record_audit(
            self.command,
            AuditResult::Cancelled,
            duration_ms,
            None,
            None,
            false,
            Some(self.resolved),
        );
    }
}

/// Outcome of one executed fenced bash block.
struct BlockResult {
    output_line: String,
    filter_stats: Option<FilterStats>,
    envelope: ShellOutputEnvelope,
    status: ToolStatus,
}

/// How a bash invocation ended, independent of the rendered output text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BashTermination {
    Exited,
    TimedOut,
    Cancelled,
    LaunchFailed,
}

/// Result of one bash invocation: the structured envelope, the rendered text and how it ended.
struct BashRun {
    envelope: ShellOutputEnvelope,
    out: String,
    termination: BashTermination,
}

impl BashRun {
    fn launch_failed(msg: String) -> Self {
        Self {
            envelope: ShellOutputEnvelope {
                stdout: String::new(),
                stderr: msg.clone(),
                exit_code: 1,
                truncated: false,
            },
            out: msg,
            termination: BashTermination::LaunchFailed,
        }
    }

    #[cfg_attr(
        not(all(test, unix)),
        expect(
            dead_code,
            reason = "This helper is used only by the Unix tests of the shell module."
        )
    )]
    fn into_pair(self) -> (ShellOutputEnvelope, String) {
        (self.envelope, self.out)
    }
}

fn apply_sandbox(
    cmd: &mut Command,
    sandbox: Option<(&dyn Sandbox, &SandboxPolicy)>,
) -> Result<SandboxGuard, BashRun> {
    let Some((sandbox, policy)) = sandbox else {
        return Ok(SandboxGuard::default());
    };
    // A setup failure fails the run; it never falls back to an unsandboxed one.
    sandbox
        .wrap(cmd, policy)
        .map_err(|err| BashRun::launch_failed(format!("[error] sandbox setup failed: {err}")))
}

fn spawn_error_run(e: &std::io::Error) -> BashRun {
    BashRun::launch_failed(format!("[error] {e}"))
}

// Channel carries (is_stderr, line) so we can accumulate separate buffers
// while still building a combined interleaved string for streaming and LLM context.
//
// Returns the line receiver and a JoinSet holding the two reader tasks. The caller must
// keep the JoinSet alive for the duration of the read loop — dropping it aborts the readers.
fn spawn_output_readers(
    child: &mut tokio::process::Child,
) -> (
    tokio::sync::mpsc::Receiver<(bool, String)>,
    tokio::task::JoinSet<()>,
) {
    let (line_tx, line_rx) = tokio::sync::mpsc::channel::<(bool, String)>(64);
    let mut readers = tokio::task::JoinSet::new();

    if let Some(stdout) = child.stdout.take() {
        readers.spawn(forward_lines(stdout, false, line_tx.clone()));
    }
    if let Some(stderr) = child.stderr.take() {
        readers.spawn(forward_lines(stderr, true, line_tx));
    }

    (line_rx, readers)
}

/// Marks each stderr line in the combined output.
const STDERR_PREFIX: &str = "[stderr] ";

async fn forward_lines(
    stream: impl tokio::io::AsyncRead + Unpin,
    is_stderr: bool,
    line_tx: tokio::sync::mpsc::Sender<(bool, String)>,
) {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    while reader.read_line(&mut buf).await.unwrap_or(0) > 0 {
        let _ = line_tx.send((is_stderr, buf.clone())).await;
        buf.clear();
    }
}

/// How a streamed run ended.
///
/// `run_bash_stream` kills the process group before it returns `TimedOut` or `Cancelled`, so
/// the caller's envelope helpers can stay side-effect-free.
#[derive(Clone, Copy)]
enum BashLoopOutcome {
    Exited { exit_code: i32 },
    TimedOut,
    Cancelled,
}

#[expect(
    clippy::too_many_arguments,
    reason = "These independent inputs are required together at this boundary; a parameter struct would only relocate them."
)]
async fn run_bash_stream(
    code: &str,
    deadline: tokio::time::Instant,
    cancel_token: Option<&CancellationToken>,
    event_tx: Option<&ToolEventTx>,
    tool_call_id: Option<&zeph_common::ToolExecutionId>,
    line_rx: &mut tokio::sync::mpsc::Receiver<(bool, String)>,
    combined: &mut String,
    stdout_buf: &mut String,
    stderr_buf: &mut String,
    child: &mut tokio::process::Child,
) -> BashLoopOutcome {
    let run_to_exit = async {
        while let Some((is_stderr, chunk)) = line_rx.recv().await {
            let interleaved = if is_stderr {
                format!("{STDERR_PREFIX}{chunk}")
            } else {
                chunk.clone()
            };
            if let Some(tx) = event_tx {
                // Non-terminal streaming event: use try_send (drop on full).
                let _ = tx.try_send(ToolEvent::OutputChunk {
                    tool_name: ToolName::new("bash"),
                    command: code.to_owned(),
                    chunk: interleaved.clone(),
                    tool_call_id: tool_call_id.cloned(),
                    attribution: crate::CallAttribution::default(),
                });
            }
            combined.push_str(&interleaved);
            if is_stderr {
                stderr_buf.push_str(&chunk);
            } else {
                stdout_buf.push_str(&chunk);
            }
        }
        // A command can close its output and keep running, so the wait has the same bounds.
        child.wait().await
    };
    let interrupted = tokio::select! {
        // Cancel and deadline first, so an endless output stream cannot postpone them.
        biased;
        () = async {
            match cancel_token {
                Some(t) => t.cancelled().await,
                None => std::future::pending().await,
            }
        } => BashLoopOutcome::Cancelled,
        () = tokio::time::sleep_until(deadline) => BashLoopOutcome::TimedOut,
        status = run_to_exit => {
            let exit_code = status.ok().and_then(|s| s.code()).unwrap_or(1);
            return BashLoopOutcome::Exited { exit_code };
        }
    };
    kill_process_tree(child).await;
    interrupted
}

fn finish_bash_run(
    outcome: BashLoopOutcome,
    timeout_secs: u64,
    combined: String,
    stdout_buf: String,
    stderr_buf: &str,
) -> BashRun {
    match outcome {
        BashLoopOutcome::TimedOut => BashRun {
            envelope: ShellOutputEnvelope {
                stdout: stdout_buf,
                stderr: format!("{stderr_buf}command timed out after {timeout_secs}s"),
                exit_code: 1,
                truncated: false,
            },
            out: format!("[error] command timed out after {timeout_secs}s"),
            termination: BashTermination::TimedOut,
        },
        BashLoopOutcome::Cancelled => BashRun {
            envelope: ShellOutputEnvelope {
                stdout: stdout_buf,
                stderr: format!("{stderr_buf}operation aborted"),
                exit_code: 130,
                truncated: false,
            },
            out: "[cancelled] operation aborted".to_string(),
            termination: BashTermination::Cancelled,
        },
        BashLoopOutcome::Exited { exit_code } => {
            finalize_envelope(exit_code, combined, &stdout_buf, stderr_buf)
        }
    }
}

fn finalize_envelope(
    exit_code: i32,
    combined: String,
    stdout_buf: &str,
    stderr_buf: &str,
) -> BashRun {
    let (envelope, out) = if combined.is_empty() {
        (
            ShellOutputEnvelope {
                stdout: String::new(),
                stderr: String::new(),
                exit_code,
                truncated: false,
            },
            "(no output)".to_string(),
        )
    } else {
        (
            ShellOutputEnvelope {
                stdout: stdout_buf.trim_end().to_owned(),
                stderr: stderr_buf.trim_end().to_owned(),
                exit_code,
                truncated: false,
            },
            combined,
        )
    };
    BashRun {
        envelope,
        out,
        termination: BashTermination::Exited,
    }
}

#[cfg(test)]
mod tests;
