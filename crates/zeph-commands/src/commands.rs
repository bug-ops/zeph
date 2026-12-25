// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Static registry of all slash commands, used for `/help` output generation.
//!
//! This module holds the `COMMANDS` constant that was previously in `zeph-core`.
//! Moving it here allows the `/help` handler to reference it without depending
//! on `zeph-core`.

use crate::{CommandInfo, SlashCategory};

/// All slash commands recognised by the agent loop, in display order.
///
/// Entries that need a cargo feature of the root package use `feature_gate: Some("feature-name")`
/// so `/help` shows `[requires: feature]`. Every entry is listed regardless of the build.
pub const COMMANDS: &[CommandInfo] = &[
    // --- Debugging (info/status commands) ---
    CommandInfo {
        name: "/help",
        args: "",
        description: "Show this help message",
        category: SlashCategory::Debugging,
        feature_gate: None,
    },
    CommandInfo {
        name: "/status",
        args: "",
        description: "Show current session status (provider, model, tokens, uptime)",
        category: SlashCategory::Debugging,
        feature_gate: None,
    },
    CommandInfo {
        name: "/skills",
        args: "",
        description: "List loaded skills (grouped by category when available)",
        category: SlashCategory::Skills,
        feature_gate: None,
    },
    CommandInfo {
        name: "/skills confusability",
        args: "",
        description: "Show skill pairs with high embedding similarity (potential disambiguation failures)",
        category: SlashCategory::Skills,
        feature_gate: None,
    },
    CommandInfo {
        name: "/guardrail",
        args: "",
        description: "Show guardrail status (provider, model, action, timeout, stats)",
        category: SlashCategory::Debugging,
        feature_gate: None,
    },
    CommandInfo {
        name: "/log",
        args: "",
        description: "Toggle verbose log output",
        category: SlashCategory::Debugging,
        feature_gate: None,
    },
    // --- Goals ---
    CommandInfo {
        name: "/goal",
        args: "create <text> [--budget N] | pause | resume | complete | clear | status | list | check [condition]",
        description: "Manage long-horizon goals that persist across conversation turns",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    // --- Undo / Redo ---
    CommandInfo {
        name: "/undo",
        args: "[N | list]",
        description: "Undo the last N file-mutating shell commands (session-scoped)",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    CommandInfo {
        name: "/redo",
        args: "",
        description: "Re-apply the last undone shell command",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    // --- Session ---
    CommandInfo {
        name: "/exit",
        args: "",
        description: "Exit the agent (also: /quit)",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    CommandInfo {
        name: "/quit",
        args: "",
        description: "Exit the agent (alias for /exit)",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    CommandInfo {
        name: "/new",
        args: "[--no-digest] [--keep-plan]",
        description: "Start a new conversation (reset context, preserve memory and MCP)",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    CommandInfo {
        name: "/clear",
        args: "",
        description: "Clear conversation history",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    CommandInfo {
        name: "/reset",
        args: "",
        description: "Reset conversation history (alias for /clear, replies with confirmation)",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    CommandInfo {
        name: "/clear-queue",
        args: "",
        description: "Discard queued messages",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    CommandInfo {
        name: "/compact",
        args: "",
        description: "Compact the context window",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    CommandInfo {
        name: "/recap",
        args: "",
        description: "Show a recap of the current or previous session",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    CommandInfo {
        name: "/history",
        args: "[N|all|next]",
        description: "Show conversation history (N most recent messages, or 'all' to page through)",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    CommandInfo {
        name: "/conv",
        args: "[list | show <id> | resume <id> | fork <id>]",
        description: "List, inspect, resume, or fork durable conversation-sessions",
        category: SlashCategory::Session,
        feature_gate: Some("session"),
    },
    CommandInfo {
        name: "/cd",
        args: "[path]",
        description: "Change the session's working directory (no arg: show current)",
        category: SlashCategory::Session,
        feature_gate: None,
    },
    // --- Configuration (model/provider) ---
    CommandInfo {
        name: "/model",
        args: "[id|refresh]",
        description: "Show or switch the active model. Examples: `/model claude-sonnet-5` to switch, `/model refresh` to re-query the provider model list",
        category: SlashCategory::Configuration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/provider",
        args: "[name|status]",
        description: "List configured providers or switch to one by name. Examples: `/provider quality` to switch, `/provider status` to show health of all configured providers",
        category: SlashCategory::Configuration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/think-tokens",
        args: "[N|Nk|NM|off]",
        description: "Show or set the active provider's runtime thinking-token budget (session-only, not persisted). Examples: `/think-tokens 8k`, `/think-tokens off`",
        category: SlashCategory::Configuration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/keepalive",
        args: "[on|off|status]",
        description: "Show or switch the prompt-cache keepalive for this session (session-only, not persisted). Examples: `/keepalive on`, `/keepalive status`",
        category: SlashCategory::Configuration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/reasoning-effort",
        args: "[low|medium|high]",
        description: "Show or set the active provider's runtime reasoning-effort level (session-only, not persisted). Example: `/reasoning-effort high`",
        category: SlashCategory::Configuration,
        feature_gate: None,
    },
    // --- Memory ---
    CommandInfo {
        name: "/feedback",
        args: "<skill> <message>",
        description: "Submit feedback for a skill",
        category: SlashCategory::Memory,
        feature_gate: None,
    },
    CommandInfo {
        name: "/graph",
        args: "[subcommand]",
        description: "Query or manage the knowledge graph",
        category: SlashCategory::Memory,
        feature_gate: None,
    },
    CommandInfo {
        name: "/knowledge",
        args: "[status | rollback <batch_id>]",
        description: "Query the knowledge ingest ledger or roll back a batch",
        category: SlashCategory::Memory,
        feature_gate: None,
    },
    CommandInfo {
        name: "/memory",
        args: "[tiers|promote <id>...]",
        description: "Show memory tier stats or manually promote messages to semantic tier",
        category: SlashCategory::Memory,
        feature_gate: None,
    },
    CommandInfo {
        name: "/store",
        args: "get <ns> <key> | put <ns> <key> <value...> | list <ns_prefix> [limit] | delete <ns> <key>",
        description: "Read/write the cross-thread key-value store (opt-in, [memory.store])",
        category: SlashCategory::Memory,
        feature_gate: None,
    },
    CommandInfo {
        name: "/guidelines",
        args: "",
        description: "Show current compression guidelines",
        category: SlashCategory::Memory,
        feature_gate: None,
    },
    // --- Skills ---
    CommandInfo {
        name: "/skill",
        args: "<name>",
        description: "Load and display a skill body",
        category: SlashCategory::Skills,
        feature_gate: None,
    },
    CommandInfo {
        name: "/skill state",
        args: "[name]",
        description: "Show the typed execution state of the active skill",
        category: SlashCategory::Skills,
        feature_gate: None,
    },
    CommandInfo {
        name: "/skill create",
        args: "<description>",
        description: "Generate a SKILL.md from natural language via LLM",
        category: SlashCategory::Skills,
        feature_gate: None,
    },
    // --- Integration (external tools) ---
    CommandInfo {
        name: "/plugins",
        args: "[list | install <name> | remove <name> | update [name]]",
        description: "Manage installed plugins",
        category: SlashCategory::Integration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/acp",
        args: "[dirs | auth-methods | status]",
        description: "Inspect ACP server configuration",
        category: SlashCategory::Integration,
        feature_gate: Some("acp"),
    },
    CommandInfo {
        name: "/mcp",
        args: "[add|list|tools|remove]",
        description: "Manage MCP servers",
        category: SlashCategory::Integration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/search",
        args: "<query> [--limit N]",
        description: "Search the web for a natural-language query (requires tools.search.enabled)",
        category: SlashCategory::Integration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/cocoon",
        args: "[status | models]",
        description: "Inspect Cocoon sidecar (status, models)",
        category: SlashCategory::Integration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/image",
        args: "<path>",
        description: "Attach an image to the next message",
        category: SlashCategory::Integration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/agent",
        args: "[subcommand]",
        description: "Manage sub-agents",
        category: SlashCategory::Integration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/agents",
        args: "[list|show|create|edit|delete <name>]",
        description: "Fleet view: active autonomous goals and sub-agent definitions",
        category: SlashCategory::Integration,
        feature_gate: None,
    },
    CommandInfo {
        name: "/subagent",
        args: "spawn <command>",
        description: "Spawn an external ACP sub-agent process",
        category: SlashCategory::Integration,
        feature_gate: Some("acp"),
    },
    // --- Planning ---
    CommandInfo {
        name: "/plan",
        args: "[goal|confirm|cancel|status|list|resume|retry]",
        description: "Create or manage execution plans",
        category: SlashCategory::Planning,
        feature_gate: None,
    },
    // --- Debugging ---
    CommandInfo {
        name: "/debug-dump",
        args: "[path]",
        description: "Enable or toggle debug dump output",
        category: SlashCategory::Debugging,
        feature_gate: None,
    },
    CommandInfo {
        name: "/dump-format",
        args: "<json|raw|trace>",
        description: "Switch debug dump format at runtime",
        category: SlashCategory::Debugging,
        feature_gate: None,
    },
    // --- Advanced ---
    CommandInfo {
        name: "/trajectory",
        args: "[status|reset]",
        description: "Show trajectory risk sentinel status or reset it",
        category: SlashCategory::Advanced,
        feature_gate: None,
    },
    CommandInfo {
        name: "/scope",
        args: "[list [task_type]]",
        description: "List configured capability scopes (spec 050)",
        category: SlashCategory::Advanced,
        feature_gate: None,
    },
    CommandInfo {
        name: "/worktree",
        args: "list | clean [--force]",
        description: "List or clean the live session's git worktrees",
        category: SlashCategory::Advanced,
        feature_gate: None,
    },
    CommandInfo {
        name: "/scheduler",
        args: "[list]",
        description: "List scheduled tasks",
        category: SlashCategory::Integration,
        feature_gate: Some("scheduler"),
    },
    CommandInfo {
        name: "/experiment",
        args: "[subcommand]",
        description: "Experimental features",
        category: SlashCategory::Advanced,
        feature_gate: None,
    },
    CommandInfo {
        name: "/lsp",
        args: "",
        description: "Show LSP context status",
        category: SlashCategory::Debugging,
        feature_gate: None,
    },
    CommandInfo {
        name: "/policy",
        args: "[status|check <tool> [args_json]]",
        description: "Inspect policy status or dry-run evaluation",
        category: SlashCategory::Advanced,
        feature_gate: None,
    },
    CommandInfo {
        name: "/focus",
        args: "",
        description: "Show Focus Agent status (active session, knowledge block size)",
        category: SlashCategory::Advanced,
        feature_gate: None,
    },
    CommandInfo {
        name: "/sidequest",
        args: "",
        description: "Show SideQuest eviction stats (passes run, tokens freed)",
        category: SlashCategory::Advanced,
        feature_gate: None,
    },
    CommandInfo {
        name: "/cache-stats",
        args: "",
        description: "Show tool orchestrator cache statistics",
        category: SlashCategory::Debugging,
        feature_gate: None,
    },
    CommandInfo {
        name: "/loop",
        args: "<prompt> every <N> <unit> | stop",
        description: "Repeat a prompt on a fixed interval (min 5s), or stop the active loop",
        category: SlashCategory::Advanced,
        feature_gate: None,
    },
    CommandInfo {
        name: "/notify-test",
        args: "",
        description: "Send a test notification via all enabled channels (macOS, webhook)",
        category: SlashCategory::Debugging,
        feature_gate: None,
    },
    CommandInfo {
        name: "/caveman",
        args: "[on|off|status]",
        description: "Toggle ultra-compressed telegraphic output mode",
        category: SlashCategory::Configuration,
        feature_gate: None,
    },
];

/// Commands dispatched by `zeph-core`'s `dispatch_slash_command`
/// (`crates/zeph-core/src/agent/slash_commands.rs`) rather than through
/// [`crate::CommandRegistry::dispatch`], and therefore never subject to the registry's
/// `trusted`/`requires_auth` gate at all — `dispatch_slash_command` runs them unconditionally,
/// regardless of channel trust. [`is_recognized_command`] must never recognize these: HTTP
/// entry points forward recognized text raw specifically so the registry's trust gate can
/// decide whether to run it, and a command with no gate to defer to would run unconditionally
/// on any caller, trusted or not. Currently: `/subagent` (`spawn <cmd>` spawns an external ACP
/// process — remote code execution if reachable from an untrusted caller, #5904 CRITICAL-2).
const UNGATED_DISPATCH_COMMANDS: &[&str] = &["/subagent"];

/// Returns `true` when `trimmed` is exactly the command `name`, or `name` followed by a space
/// and arguments; never a prefix or substring match.
///
/// This is the single matching rule shared by [`crate::CommandRegistry::find_handler`] and
/// callers that must recognise a command in raw text without a live registry.
///
/// # Examples
///
/// ```
/// use zeph_commands::matches_command_name;
///
/// assert!(matches_command_name("/status", "/status"));
/// assert!(matches_command_name("/skill create x", "/skill"));
/// assert!(!matches_command_name("/skills", "/skill"));
/// ```
#[must_use]
pub fn matches_command_name(trimmed: &str, name: &str) -> bool {
    trimmed == name
        || trimmed
            .strip_prefix(name)
            .is_some_and(|rest| rest.starts_with(' '))
}

/// Returns `true` when `trimmed` is an exact match for a command name in [`COMMANDS`],
/// or a command name followed by a space-separated argument — excluding
/// `UNGATED_DISPATCH_COMMANDS` (commands dispatched outside the trust-gated registry).
///
/// Mirrors the matching rule used by [`crate::CommandRegistry::find_handler`] (exact
/// name, or name + `' '` + args — never a fuzzy/substring match), but does not require
/// constructing a live registry or context. Intended for entry points that must decide,
/// on raw untrusted text and *before* any content sanitization, whether a message is a
/// recognized command — e.g. HTTP prompt/webhook endpoints that would otherwise wrap the
/// text in a sanitizer delimiter and hide the leading `/` from the agent's dispatch
/// registries. The actual authorization decision (whether the command may run for an
/// untrusted caller) still happens downstream in [`crate::CommandRegistry::dispatch`] via
/// [`crate::CommandHandler::requires_auth`]; this function only answers "is this text
/// shaped like a known command that defers to that gate", not "is it allowed to run".
///
/// # Examples
///
/// ```
/// use zeph_commands::is_recognized_command;
///
/// assert!(is_recognized_command("/status"));
/// assert!(is_recognized_command("/skill create a new skill"));
/// assert!(!is_recognized_command("/not-a-real-command"));
/// assert!(!is_recognized_command("hello, how are you?"));
/// // Dispatched outside the trust-gated registry — never treated as recognized.
/// assert!(!is_recognized_command("/subagent spawn zeph --acp"));
/// ```
#[must_use]
pub fn is_recognized_command(trimmed: &str) -> bool {
    if UNGATED_DISPATCH_COMMANDS
        .iter()
        .any(|name| matches_command_name(trimmed, name))
    {
        return false;
    }
    COMMANDS
        .iter()
        .any(|c| matches_command_name(trimmed, c.name))
}

#[cfg(test)]
mod tests {
    use super::{COMMANDS, UNGATED_DISPATCH_COMMANDS, is_recognized_command};

    #[test]
    fn recognizes_exact_and_arged_commands() {
        assert!(is_recognized_command("/status"));
        assert!(is_recognized_command("/skill create a widget"));
        assert!(is_recognized_command("/plan confirm"));
    }

    #[test]
    fn rejects_unknown_and_chat_text() {
        assert!(!is_recognized_command("/not-a-real-command"));
        assert!(!is_recognized_command("hello, how are you?"));
        assert!(!is_recognized_command("/statusfoo"));
    }

    #[test]
    fn does_not_fuzzy_match_a_prefix_without_boundary() {
        // "/status" is a real command; "/statuses" must not match it.
        assert!(!is_recognized_command("/statuses"));
    }

    /// #5904 CRITICAL-2 regression: `/subagent` is dispatched by `dispatch_slash_command`
    /// with no `trusted`/`requires_auth` check at all, so it must never be recognized here —
    /// otherwise an HTTP entry point would forward it raw and it would spawn an external
    /// process unconditionally, regardless of caller trust.
    #[test]
    fn excludes_ungated_dispatch_commands() {
        assert!(!is_recognized_command("/subagent"));
        assert!(!is_recognized_command("/subagent spawn zeph --acp"));
        assert!(!is_recognized_command("/subagent spawn evil-command"));
    }

    fn root_features() -> Vec<&'static str> {
        let (_, table) = include_str!("../../../Cargo.toml")
            .split_once("\n[features]\n")
            .expect("root manifest has a [features] table");
        table
            .lines()
            .take_while(|line| !line.starts_with('['))
            .filter(|line| line.starts_with(|c: char| c.is_ascii_lowercase()))
            .filter_map(|line| line.split_once('=').map(|(name, _)| name.trim_end()))
            .collect()
    }

    #[test]
    fn listed_feature_gates_are_declared_features() {
        let features = root_features();
        assert!(features.contains(&"scheduler"));
        for command in COMMANDS {
            if let Some(gate) = command.feature_gate {
                assert!(
                    features.contains(&gate),
                    "{}: `{gate}` is not a cargo feature",
                    command.name
                );
            }
        }
    }

    /// Handlers are read from source because `zeph-commands` has no list of all of them.
    #[test]
    fn handler_feature_gates_are_declared_features() {
        let features = root_features();
        let handlers = concat!(env!("CARGO_MANIFEST_DIR"), "/src/handlers");
        let mut gates = 0;
        for entry in std::fs::read_dir(handlers).expect("handlers directory") {
            let path = entry.expect("directory entry").path();
            if path.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("handler source");
            for tail in source.split("fn feature_gate(&self)").skip(1) {
                let body = tail.split_once('}').map_or(tail, |(body, _)| body);
                let gate = body
                    .split_once("Some(\"")
                    .and_then(|(_, rest)| rest.split_once('"'))
                    .map(|(gate, _)| gate);
                if let Some(gate) = gate {
                    gates += 1;
                    assert!(
                        features.contains(&gate),
                        "{}: `{gate}` is not a cargo feature",
                        path.display()
                    );
                }
            }
        }
        assert!(gates > 0, "the source scan found no feature gate");
    }

    /// Every name in [`UNGATED_DISPATCH_COMMANDS`] must itself be a real, listed command —
    /// otherwise the exclusion is dead code silently guarding nothing (or, worse, a typo'd
    /// entry gives false confidence while the real ungated command slips through unexcluded).
    #[test]
    fn ungated_dispatch_commands_are_real_listed_commands() {
        for name in UNGATED_DISPATCH_COMMANDS {
            assert!(
                COMMANDS.iter().any(|c| c.name == *name),
                "{name} is in UNGATED_DISPATCH_COMMANDS but not in COMMANDS — stale entry?"
            );
        }
    }

    /// #5904 SIGNIFICANT-1: every `COMMANDS` entry not deliberately excluded via
    /// [`UNGATED_DISPATCH_COMMANDS`] must be recognized — this is a completeness guard so a
    /// future accidental over-broad addition to `UNGATED_DISPATCH_COMMANDS` (or a typo that
    /// silently fails to match any real command name) is caught immediately, rather than
    /// quietly regressing the #5898/#5904 fix for that command back to always-sanitized.
    #[test]
    fn every_non_excluded_command_is_recognized() {
        for c in COMMANDS {
            if UNGATED_DISPATCH_COMMANDS.contains(&c.name) {
                continue;
            }
            assert!(
                is_recognized_command(c.name),
                "{} is in COMMANDS but not recognized by is_recognized_command",
                c.name
            );
        }
    }
}
