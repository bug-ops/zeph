// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deny rules of the permission gate for shell commands and terminal input, read from the stored
//! decisions, and the default blocklist at `full-auto`. Deny rules apply at every level.
//!
//! What a shell text runs cannot be told reliably from its words, so both are best effort.

use std::collections::{BTreeSet, HashMap};

use zeph_config::AcpAutoApproveLevel;

use super::{GatedCall, PermissionDecision};
use crate::terminal::is_content_bound_title;

/// The shell tool: its patterns name programs, and a stored rejection of it denies every program
/// without an `allow` of its own.
const SHELL_TOOL: &str = "bash";

const STDIN_TOOL: &str = "bash_stdin";

/// Plain entries that name a tool of the agent, not a program.
const NON_PROGRAM_TOOLS: [&str; 17] = [
    SHELL_TOOL,
    STDIN_TOOL,
    "copy_path",
    "create_directory",
    "delete_path",
    "diagnostics",
    "find_path",
    "invoke_skill",
    "list_directory",
    "load_skill",
    "memory_save",
    "memory_search",
    "move_path",
    "read_file",
    "web_scrape",
    "web_search",
    "write_file",
];

/// A longer text is not read: reading it would hold up the session.
const MAX_ANALYSED_BYTES: usize = 64 * 1024;

/// What the deny rules say about a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ruling {
    /// A rule refuses the call.
    Refuse,
    /// The text cannot be analysed, so the client is asked: neither a stored approval nor the
    /// level applies.
    Ask,
    /// No rule stands in the way of a stored approval or of the level.
    Pass,
}

/// What the text of a call says it may run. Reading it needs no stored decision.
pub(super) struct Reading {
    /// Lowercase names of the programs.
    names: BTreeSet<String>,
    /// `false` when the text does not tell everything it runs.
    complete: bool,
    is_input: bool,
    blocklist: Blocklist,
}

/// What the default blocklist says about a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Blocklist {
    /// Nothing on the list was found.
    Clear,
    /// The text cannot be checked as a whole.
    Unchecked,
    /// The text, or a program it may run, is on the list.
    Matched,
}

impl Reading {
    /// `None` for a call that runs no text. `binary` is the program the gate extracted from the
    /// call.
    pub(super) fn of(call: GatedCall<'_>, binary: Option<&str>) -> Option<Self> {
        let (text, is_input) = match call {
            GatedCall::FileWrite => return None,
            GatedCall::Shell { text } => (text, false),
            GatedCall::TerminalInput { text } => (text, true),
        };
        if text.len() > MAX_ANALYSED_BYTES {
            return Some(Self {
                names: binary.map(str::to_lowercase).into_iter().collect(),
                complete: false,
                is_input,
                blocklist: Blocklist::Unchecked,
            });
        }
        // A write that is not one whole line can be completed, or edited, by what the terminal
        // already holds or gets next.
        let whole = !is_input || is_one_plain_line(text);
        // A terminal reads CR as Enter.
        let lines = if is_input {
            text.replace('\r', "\n")
        } else {
            text.to_owned()
        };
        let found = zeph_tools::command_names(&lines);
        let mut names: BTreeSet<String> = found.names.into_iter().collect();
        names.extend(binary.map(str::to_lowercase));
        let blocklist = default_blocklist();
        let matched = (is_input && zeph_tools::check_blocklist(text, &blocklist).is_some())
            || runs_blocked(&found.commands, &names, &blocklist);
        // A cut list hides the words that `rm` and `dd` are judged by.
        let checkable = whole && !found.truncated;
        let blocklist = match (matched, checkable) {
            (true, _) => Blocklist::Matched,
            (false, false) => Blocklist::Unchecked,
            (false, true) => Blocklist::Clear,
        };
        Some(Self {
            names,
            complete: found.complete && whole,
            is_input,
            blocklist,
        })
    }
}

/// Whether `text` is printable characters followed by one line end, with no continuation and no
/// quote left open.
fn is_one_plain_line(text: &str) -> bool {
    let line = text.strip_suffix('\n').unwrap_or(text);
    let line = line.strip_suffix('\r').unwrap_or(line);
    line.len() < text.len()
        && !line.chars().any(char::is_control)
        && line.bytes().rev().take_while(|&byte| byte == b'\\').count() % 2 == 0
        // In `$'...'` a backslash escapes the quote, which the splitter does not know.
        && !line.contains("$'")
        && shell_words::split(line).is_ok()
}

fn default_blocklist() -> Vec<String> {
    zeph_tools::DEFAULT_BLOCKED_COMMANDS
        .iter()
        .map(|&pattern| pattern.to_owned())
        .collect()
}

/// The programs the blocklist judges by more than their name: `rm` by its targets, `dd` by `if=`.
const JUDGED_BY_WORDS: [&str; 2] = ["rm", "dd"];

/// Whether the default blocklist refuses one of the programs a text may run, by its name, or one
/// of its commands, by its words.
fn runs_blocked(commands: &[Vec<String>], names: &BTreeSet<String>, blocklist: &[String]) -> bool {
    let refused = |command: &str| zeph_tools::check_blocklist(command, blocklist).is_some();
    // One line per command, so that the blocklist reads them all in one pass.
    let judged: Vec<String> = commands
        .iter()
        .filter(|words| {
            words
                .first()
                .is_some_and(|program| JUDGED_BY_WORDS.contains(&program.as_str()))
        })
        .map(|words| {
            let words: Vec<String> = words.iter().map(|word| as_data(word)).collect();
            words.join(" ")
        })
        .collect();
    names.iter().any(|name| refused(name)) || refused(&judged.join("\n"))
}

/// A word of a command without what the blocklist would read as shell syntax. The word is data of
/// that command: what a substitution or a script in it runs is listed as a command of its own.
fn as_data(word: &str) -> String {
    word.replace(['\'', '"', '\\'], "")
        .replace([';', '|', '&', '`', '\n'], " ")
        .replace("$(", "$ (")
        .replace("<(", "< (")
        .replace(">(", "> (")
}

/// Apply the deny rules in `decisions` to a call that reads as `reading`.
///
/// `title` is the key the stored decisions of the call use.
pub(super) fn rule(
    decisions: &HashMap<String, PermissionDecision>,
    level: AcpAutoApproveLevel,
    reading: Option<&Reading>,
    title: &str,
) -> Ruling {
    let Some(reading) = reading else {
        return Ruling::Pass;
    };
    let denied = programs(decisions, PermissionDecision::RejectAlways);
    let rejects = |tool| decisions.get(tool) == Some(&PermissionDecision::RejectAlways);
    let shell_denied_by_default = || {
        let allowed = programs(decisions, PermissionDecision::AllowAlways);
        !reading.complete || !reading.names.is_subset(&allowed)
    };

    if !reading.names.is_disjoint(&denied)
        || (reading.is_input && rejects(STDIN_TOOL))
        || (rejects(SHELL_TOOL) && shell_denied_by_default())
    {
        return Ruling::Refuse;
    }
    let full_auto = level == AcpAutoApproveLevel::FullAuto;
    if !denied.is_empty() && !reading.complete {
        // An approval bound to this exact content still stands below `full-auto`.
        return match (full_auto, is_content_bound_title(title)) {
            (true, _) => Ruling::Refuse,
            (false, true) => Ruling::Pass,
            (false, false) => Ruling::Ask,
        };
    }
    match reading.blocklist {
        Blocklist::Matched if full_auto => Ruling::Refuse,
        // Without deny rules the client decides what cannot be checked.
        Blocklist::Unchecked if full_auto => Ruling::Ask,
        _ => Ruling::Pass,
    }
}

/// The programs with a stored `decision`, lowercase.
fn programs(
    decisions: &HashMap<String, PermissionDecision>,
    decision: PermissionDecision,
) -> BTreeSet<String> {
    decisions
        .iter()
        .filter(|(_, stored)| **stored == decision)
        .filter_map(|(key, _)| program(key))
        .collect()
}

/// The program a stored key is about: a pattern of the shell tool or of the program itself, or a
/// plain entry. Session keys and titles bound to the content of a call name none.
fn program(key: &str) -> Option<String> {
    if key.contains('\0') {
        return None;
    }
    let name = match key.split_once('\x01') {
        Some((tool, name)) => {
            (tool == SHELL_TOOL || tool.eq_ignore_ascii_case(name)).then_some(name)
        }
        None => {
            (!NON_PROGRAM_TOOLS.contains(&key) && !key.contains(char::is_whitespace)).then_some(key)
        }
    };
    name.map(str::to_lowercase)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::build_permission_title;

    const LEVELS: [AcpAutoApproveLevel; 3] = [
        AcpAutoApproveLevel::Suggest,
        AcpAutoApproveLevel::AutoEdit,
        AcpAutoApproveLevel::FullAuto,
    ];

    fn ruling(
        decisions: &HashMap<String, PermissionDecision>,
        level: AcpAutoApproveLevel,
        call: GatedCall<'_>,
        binary: Option<&str>,
        title: &str,
    ) -> Ruling {
        rule(decisions, level, Reading::of(call, binary).as_ref(), title)
    }

    fn denying_rm() -> HashMap<String, PermissionDecision> {
        HashMap::from([("bash\u{1}rm".to_owned(), PermissionDecision::RejectAlways)])
    }

    #[test]
    fn program_reads_the_keys_that_name_one() {
        for (key, expected) in [
            ("bash\u{1}RM", Some("rm")),
            ("rm\u{1}rm", Some("rm")),
            ("rm", Some("rm")),
            ("git\u{1}rm", None),
            ("s\0rm", None),
            ("bash", None),
            ("bash_stdin", None),
            ("write_file", None),
            ("read_file", None),
            ("web_scrape", None),
            ("bash_stdin [x] (0f)", None),
        ] {
            assert_eq!(program(key).as_deref(), expected, "{key:?}");
        }
    }

    #[test]
    fn a_content_bound_approval_stands_below_full_auto_when_text_is_unreadable() {
        let title = build_permission_title("fish", "fish -c x", true);
        let call = GatedCall::Shell { text: "fish -c x" };
        for (level, expected) in
            LEVELS
                .into_iter()
                .zip([Ruling::Pass, Ruling::Pass, Ruling::Refuse])
        {
            let found = ruling(&denying_rm(), level, call, Some("fish"), &title);
            assert_eq!(found, expected, "{level:?}");
        }
    }

    #[test]
    fn full_auto_refuses_terminal_input_on_the_default_blocklist() {
        let call = GatedCall::TerminalInput {
            text: "echo\nsudo true\n",
        };
        for (level, expected) in
            LEVELS
                .into_iter()
                .zip([Ruling::Pass, Ruling::Pass, Ruling::Refuse])
        {
            let found = ruling(&HashMap::new(), level, call, None, "bash_stdin");
            assert_eq!(found, expected, "{level:?}");
        }
    }

    fn input_ruling(
        decisions: &HashMap<String, PermissionDecision>,
        level: AcpAutoApproveLevel,
        text: &str,
    ) -> Ruling {
        let title = build_permission_title("bash_stdin", text, true);
        let call = GatedCall::TerminalInput { text };
        ruling(decisions, level, call, None, &title)
    }

    #[test]
    fn terminal_input_is_one_plain_line_or_cannot_be_analysed() {
        for plain in ["y\n", "y\r", "y\r\n", "\n", "ls \\\\\n", "echo 'a b'\n"] {
            assert!(is_one_plain_line(plain), "{plain:?}");
        }
        for other in [
            "",
            "y",
            "y\n\r",
            "a\nb\n",
            "a\rb\n",
            "ab\u{7f}\n",
            "\u{3}",
            "a\t\n",
            "ls \\\n",
            "echo '\n",
            "a b'; rm y\n",
            "echo \"a\n",
            "echo $'\\'\n",
        ] {
            assert!(!is_one_plain_line(other), "{other:?}");
        }
    }

    #[test]
    fn input_that_is_not_one_plain_line_is_asked_or_with_deny_rules_refused_at_full_auto() {
        for (decisions, expected) in [
            (HashMap::new(), Ruling::Ask),
            (denying_rm(), Ruling::Refuse),
        ] {
            for text in [
                "ec",
                "ho y\u{7f}\n",
                "\u{3}",
                "echo y",
                "a\nb\n",
                "echo '\n",
            ] {
                assert_eq!(
                    input_ruling(&decisions, AcpAutoApproveLevel::FullAuto, text),
                    expected,
                    "{text:?}"
                );
                assert_eq!(
                    input_ruling(&decisions, AcpAutoApproveLevel::Suggest, text),
                    Ruling::Pass,
                    "the client is prompted: {text:?}"
                );
            }
        }
    }

    #[test]
    fn a_denied_name_after_cr_is_refused_at_every_level() {
        for level in LEVELS {
            assert_eq!(
                input_ruling(&denying_rm(), level, "ls\rrm y\r"),
                Ruling::Refuse,
                "{level:?}"
            );
        }
    }

    #[test]
    fn full_auto_reads_the_default_blocklist_through_wrappers_and_scripts() {
        let full_auto = AcpAutoApproveLevel::FullAuto;
        for text in [
            "FOO=1 sudo true",
            "env sudo true",
            "env curl x",
            "(curl x)",
            "bash -lc 'sudo true'",
            "bash -lc 'rm -rf /'",
            "bash -c -x 'dd if=a of=b'",
            "rm -rf /",
            "nice rm -rf /",
            "(rm -rf /)",
            "eval 'rm -rf /'",
            "dd if=a of=b",
            "env dd if=a of=b",
            "env 'dd' 'if=a' 'of=b'",
            "timeout 5 dd if=a of=b",
            "bash -c 'nice rm -rf /'",
            "bash -c 'env rm -rf ~'",
            "bash -c 'if true; then rm -rf /; fi'",
            "bash -c \"bash -c 'rm -rf /'\"",
            "bash -c 'eval \"rm -rf /\"'",
        ] {
            let call = GatedCall::Shell { text };
            let found = ruling(&HashMap::new(), full_auto, call, None, "t");
            assert_eq!(found, Ruling::Refuse, "{text:?}");
            let input = format!("{text}\n");
            let found = input_ruling(&HashMap::new(), full_auto, &input);
            assert_eq!(found, Ruling::Refuse, "{input:?}");
        }
        for text in [
            "git status",
            "grep -c sudo notes",
            "echo rm -rf /",
            "git commit -m 'use `x` here'",
            "git commit -m 'a; sudo b'",
            "grep 'x|curl' notes",
            "dd of=b",
            "bash -lc 'rm -r build'",
        ] {
            let call = GatedCall::Shell { text };
            let found = ruling(&HashMap::new(), full_auto, call, None, "t");
            assert_eq!(found, Ruling::Pass, "{text:?}");
        }
    }

    #[test]
    fn an_oversized_text_is_asked_or_with_deny_rules_refused_at_full_auto() {
        let text = "ls ".repeat(MAX_ANALYSED_BYTES / 3 + 1);
        let call = GatedCall::Shell { text: &text };
        for (decisions, expected) in [
            (HashMap::new(), Ruling::Ask),
            (denying_rm(), Ruling::Refuse),
        ] {
            let found = ruling(&decisions, AcpAutoApproveLevel::FullAuto, call, None, "ls");
            assert_eq!(found, expected);
        }
    }

    #[test]
    fn a_cut_command_list_is_asked_or_with_deny_rules_refused_at_full_auto() {
        let text = format!("{}rm -rf /", "nice ".repeat(32));
        let call = GatedCall::Shell { text: &text };
        for (decisions, expected) in [
            (HashMap::new(), Ruling::Ask),
            (denying_rm(), Ruling::Refuse),
        ] {
            let level = AcpAutoApproveLevel::FullAuto;
            let found = ruling(&decisions, level, call, None, "nice");
            assert_eq!(found, expected);
        }
    }

    #[test]
    fn a_denied_program_that_is_only_looked_up_is_refused() {
        let call = GatedCall::Shell {
            text: "command -v rm",
        };
        let level = AcpAutoApproveLevel::Suggest;
        let found = ruling(&denying_rm(), level, call, None, "command");
        assert_eq!(found, Ruling::Refuse);
    }

    #[test]
    fn a_plain_entry_for_another_tool_denies_no_program() {
        let decisions = HashMap::from([
            ("read_file".to_owned(), PermissionDecision::RejectAlways),
            ("web_scrape".to_owned(), PermissionDecision::RejectAlways),
        ]);
        let call = GatedCall::Shell {
            text: "eval \"$X\"",
        };
        let found = ruling(
            &decisions,
            AcpAutoApproveLevel::FullAuto,
            call,
            None,
            "eval",
        );
        assert_eq!(found, Ruling::Pass);
    }
}
