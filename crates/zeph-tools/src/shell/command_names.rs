// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Lists the programs that a shell text may run, so deny rules can be matched against all of
//! them and not only against the first word.
//!
//! The text is split by the same walker as the transactional snapshot uses. On top of it this
//! module looks behind wrappers and shells, and says when the text does not tell everything.
//! Where in doubt it adds a word rather than leaving one out.

use std::collections::BTreeSet;
use std::path::Path;

use crate::file::normalize_path;

use super::walk::{Origin, SHELLS, SimpleCommand, Word, is_word_break, simple_commands};

/// Scripts left in the words of a command are read again this deep.
const MAX_REREADS: u8 = 8;

/// A longer text is not read at all.
const MAX_TEXT_BYTES: usize = 64 * 1024;

/// How many programs of one command get their words listed, which bounds the size of
/// [`CommandNames::commands`] for a long chain of wrappers.
const MAX_LISTED_PROGRAMS: usize = 32;

/// Programs that start the program named among their arguments, besides
/// [`super::TRANSPARENT_PREFIXES`].
const WRAPPERS: &[&str] = &[
    "arch",
    "builtin",
    "busybox",
    "caffeinate",
    "chroot",
    "chrt",
    "coproc",
    "doas",
    "eval",
    "fakeroot",
    "flock",
    "ionice",
    "nocorrect",
    "noglob",
    "nsenter",
    "repeat",
    "setpriv",
    "setsid",
    "stdbuf",
    "strace",
    "sudo",
    "systemd-run",
    "taskset",
    "timeout",
    "unshare",
    "watch",
];

/// Words of the shell grammar after which a command may stand.
const KEYWORDS: &[&str] = &[
    "!", "{", "}", "do", "done", "elif", "else", "esac", "fi", "if", "then", "until", "while",
];

/// The programs a shell text may run, as far as the text tells.
///
/// # Examples
///
/// ```
/// let found = zeph_tools::command_names("git status && curl x");
/// assert!(found.complete);
/// assert_eq!(found.names, ["curl", "git"]);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandNames {
    /// Lowercase basenames of the programs, sorted and without repeats; may hold extra words.
    pub names: Vec<String>,
    /// For each program a command names, the words of that command from the program on: its
    /// name as in `names`, then the later words without their quotes. A program behind a
    /// wrapper or in a script has an entry that starts with it, so that a rule of several
    /// words can be matched against it.
    pub commands: Vec<Vec<String>>,
    /// `false` when the text does not tell every program it runs, or was not read in full.
    pub complete: bool,
    /// `true` when `commands` lacks a program that `names` holds, because one command names more
    /// programs than are listed.
    pub truncated: bool,
}

/// Reads which programs `text` may run, including those behind wrappers and inside scripts.
///
/// The reading is best effort and no sandbox. What a script file, an alias, a function from a
/// startup file, another interpreter, or a wrapper that is not known here runs is not seen.
/// A text longer than 64 KiB is not read: the result is empty and not complete.
///
/// # Examples
///
/// ```
/// let found = zeph_tools::command_names("sudo -u bob rm y");
/// assert!(found.names.iter().any(|name| name == "rm"));
///
/// let found = zeph_tools::command_names("nice sh -c 'dd if=a of=b'");
/// assert!(found.commands.contains(&vec!["dd".into(), "if=a".into(), "of=b".into()]));
///
/// assert!(!zeph_tools::command_names("echo 'rm y' | sh").complete);
/// ```
#[must_use]
pub fn command_names(text: &str) -> CommandNames {
    let mut reader = Reader {
        names: BTreeSet::new(),
        commands: Vec::new(),
        complete: true,
        truncated: false,
    };
    if text.len() > MAX_TEXT_BYTES {
        reader.complete = false;
    } else {
        reader.text(text, 0);
    }
    CommandNames {
        names: reader.names.into_iter().collect(),
        commands: reader.commands,
        complete: reader.complete,
        truncated: reader.truncated,
    }
}

/// What the next word of a command is.
#[derive(Clone, Copy)]
enum Expect {
    Program,
    /// The list of a `for` or the subject of a `case`, up to `do`.
    List,
    Wrapped(Wrapper),
    Shell(Shell),
    /// `su`, `runuser` or `script` was given this; `command` says that it was told what to run.
    Su {
        command: bool,
    },
    /// `parallel` was given this; `program` says that a word of it is a command.
    Parallel {
        program: bool,
    },
    /// The file that `source` reads.
    Source,
    /// What `hash` was given, which can bind a name to another program.
    Hash,
    Arguments,
}

/// What is known of the wrapper whose arguments are read.
#[derive(Clone, Copy)]
struct Wrapper {
    after_option: bool,
    /// Operands that stand before the program, such as the lock file of `flock`.
    operands: u8,
    kind: WrapperKind,
    /// `xargs` hands this wrapper the program to run.
    fed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WrapperKind {
    Plain,
    /// `sudo` or `doas`, whose `-s` and `-i` start a shell.
    Elevates,
    /// `sudo` or `doas` that was asked for a shell.
    OpensShell,
    /// `xargs`, which can put its input into the command.
    Xargs,
    /// `command` or `builtin`, which run `source` too.
    Builtin,
    /// `coproc`, whose first operand may be a name.
    Job,
}

#[derive(Clone, Copy, Default)]
struct Shell {
    operand: bool,
    reads_input: bool,
    /// The next word is the value of an option.
    value: bool,
}

/// The state of one command while its words are read.
struct Scan {
    expect: Expect,
    finds: bool,
    fed: bool,
}

struct Reader {
    names: BTreeSet<String>,
    commands: Vec<Vec<String>>,
    complete: bool,
    truncated: bool,
}

impl Reader {
    fn text(&mut self, text: &str, depth: u8) {
        if depth > MAX_REREADS {
            self.complete = false;
            return;
        }
        let walked = simple_commands(text, Path::new(""), None);
        self.complete &= !walked.skipped_script
            && !walked.indirect.unreliable
            && !walked.indirect.expanded_script
            && walked.indirect.expanded_eval.is_empty();
        let programs = walked
            .indirect
            .path_programs
            .iter()
            .map(|path| program_name(path));
        self.names.extend(programs.filter(|name| !name.is_empty()));
        let run = walked.commands.iter().filter(|c| !c.pattern);
        for command in run.filter(|c| c.origin == Origin::Run) {
            let complete = self.complete;
            self.command(command, depth);
            // The words of an array are data until they are run, which is a command of its own.
            if command.array_literal {
                self.complete = complete;
            }
        }
    }

    fn command(&mut self, command: &SimpleCommand, depth: u8) {
        let redirected = command.redirections.iter().any(|r| r.reads);
        self.complete &= !keeps_code_for_later(&command.words);
        let mut scan = Scan {
            expect: Expect::Program,
            finds: false,
            fed: false,
        };
        let mut listed = 0;
        let mut words = command.words.iter().enumerate().peekable();
        while let Some((at, word)) = words.next() {
            let text = word.text.as_str();
            if scan.finds && matches!(text, "-exec" | "-execdir" | "-ok" | "-okdir" | ";" | "+") {
                self.complete &= !hides_a_program(scan.expect, redirected);
                scan.expect = if text.starts_with('-') {
                    Expect::Program
                } else {
                    Expect::Arguments
                };
                continue;
            }
            let next = words.peek().map(|(_, word)| word.text.as_str());
            if let Some(program) = self.word(&mut scan, word, next, depth) {
                listed += 1;
                if listed > MAX_LISTED_PROGRAMS {
                    self.complete = false;
                    self.truncated = true;
                } else {
                    let after = command.words.get(at + 1..).unwrap_or_default();
                    self.list(program, after);
                }
            }
        }
        self.complete &= !hides_a_program(scan.expect, redirected);
    }

    /// Keep the words of a command from `program` on.
    fn list(&mut self, program: String, after: &[Word]) {
        // A script that was read on its own leaves an empty word behind.
        let arguments = after.iter().map(|word| word.text.clone());
        let arguments = arguments.filter(|text| !text.is_empty());
        self.commands
            .push(std::iter::once(program).chain(arguments).collect());
    }

    /// Read one word of a command, and return the name of the program it is, if it is one.
    fn word(
        &mut self,
        scan: &mut Scan,
        word: &Word,
        next: Option<&str>,
        depth: u8,
    ) -> Option<String> {
        let text = word.text.as_str();
        match scan.expect {
            Expect::Program => {
                if KEYWORDS.contains(&text) || is_assignment(text) || text.starts_with('-') {
                    return None;
                }
                if matches!(text, "for" | "select" | "case") {
                    scan.expect = Expect::List;
                    return None;
                }
                scan.expect = Expect::Arguments;
                return self.program(scan, word, true, depth);
            }
            Expect::List => {
                if matches!(text, "do" | "{") {
                    scan.expect = Expect::Program;
                }
            }
            Expect::Wrapped(wrapper) => return self.wrapped(scan, wrapper, word, next, depth),
            Expect::Shell(mut shell) => {
                let program = self.shell_argument(&mut shell, word, depth);
                scan.expect = Expect::Shell(shell);
                return program;
            }
            Expect::Su { mut command } => {
                let mut program = None;
                if text.starts_with('-') {
                    self.attached_script(word, depth);
                    command |= text == "--command"
                        || text.starts_with("--command=")
                        || text == "--user"
                        || text.starts_with("--user=")
                        || (!text.starts_with("--") && text.contains(['c', 'u']));
                } else if !is_plain_value(text) {
                    program = self.take(word, depth);
                }
                scan.expect = Expect::Su { command };
                return program;
            }
            Expect::Parallel { mut program } => {
                let mut taken = None;
                if text.starts_with('-') {
                    // A replacement string puts input into the command.
                    self.complete &=
                        program || !(text.starts_with("-I") || text.starts_with("--replace"));
                    self.attached_script(word, depth);
                } else if !(text.starts_with(":::") || is_plain_value(text)) {
                    taken = self.take(word, depth);
                    program = true;
                }
                scan.expect = Expect::Parallel { program };
                return taken;
            }
            Expect::Source => {
                if !text.starts_with('-') {
                    self.complete &= !is_standard_input(text);
                    scan.expect = Expect::Arguments;
                }
            }
            Expect::Hash => {
                self.complete &= !(text.starts_with('-') && text.contains('p'));
            }
            Expect::Arguments => {}
        }
        None
    }

    /// Read a word given to a wrapper: the scan stops after the first program that no option
    /// stands before, as it may else be the value of that option.
    fn wrapped(
        &mut self,
        scan: &mut Scan,
        mut wrapper: Wrapper,
        word: &Word,
        next: Option<&str>,
        depth: u8,
    ) -> Option<String> {
        let text = word.text.as_str();
        if text.starts_with('-') {
            self.attached_script(word, depth);
            self.option(&mut wrapper, text);
        } else if KEYWORDS.contains(&text) {
        } else if is_amount(text)
            || (text.contains('=') && !(wrapper.after_option && text.contains(is_word_break)))
        {
            // A number that no option stands before is the operand the wrapper was waiting for.
            if !std::mem::take(&mut wrapper.after_option) && is_amount(text) {
                wrapper.operands = wrapper.operands.saturating_sub(1);
            }
        } else if !(wrapper.kind == WrapperKind::Job
            && next.is_some_and(|next| KEYWORDS.contains(&next)))
        {
            let followed = std::mem::take(&mut wrapper.after_option);
            wrapper.fed = false;
            scan.expect = if followed {
                Expect::Wrapped(wrapper)
            } else if let Some(left) = wrapper.operands.checked_sub(1) {
                wrapper.operands = left;
                Expect::Wrapped(wrapper)
            } else {
                Expect::Arguments
            };
            let builtins = wrapper.kind == WrapperKind::Builtin;
            return self.program(scan, word, builtins, depth);
        }
        scan.expect = Expect::Wrapped(wrapper);
        None
    }

    /// Read an option of `wrapper`, and tell whether the next word may be its value.
    fn option(&mut self, wrapper: &mut Wrapper, text: &str) {
        // The letters of these that take a value; any other option may take one.
        let valued = match wrapper.kind {
            WrapperKind::Elevates | WrapperKind::OpensShell => Some("aCcDghpRrtTUu"),
            WrapperKind::Xargs => Some("adEIJLnPRs"),
            WrapperKind::Plain | WrapperKind::Builtin | WrapperKind::Job => None,
        };
        let long = text.starts_with("--");
        let (flags, value) = match valued {
            Some(valued) if !long => {
                let cluster = text.get(1..).unwrap_or_default();
                let end = cluster.find(|flag| valued.contains(flag));
                // The value of the first such letter is the rest, or else the next word.
                let flags = cluster.get(..end.map_or(cluster.len(), |at| at + 1));
                (
                    flags.unwrap_or_default(),
                    end.is_some_and(|at| at + 1 == cluster.len()),
                )
            }
            _ => ("", text != "--" && !text.contains('=')),
        };
        wrapper.after_option = value;
        match wrapper.kind {
            WrapperKind::Elevates | WrapperKind::OpensShell => {
                if flags.contains(['s', 'i']) || matches!(text, "--shell" | "--login") {
                    wrapper.kind = WrapperKind::OpensShell;
                    wrapper.after_option &= !long;
                }
            }
            // A replacement string puts input into the command.
            WrapperKind::Xargs => {
                self.complete &= !(flags.contains(['I', 'J'])
                    || (!long && flags.contains('i'))
                    || text.starts_with("--replace"));
            }
            WrapperKind::Plain | WrapperKind::Builtin | WrapperKind::Job => {}
        }
    }

    /// Take `word` as the program and say what the words after it are.
    fn program(
        &mut self,
        scan: &mut Scan,
        word: &Word,
        builtins: bool,
        depth: u8,
    ) -> Option<String> {
        // A path with blanks reads as a script, but may name one program.
        let mut path = None;
        if word.text.contains(is_word_break) && word.text.contains('/') {
            let name = program_name(&word.text);
            if !name.contains(is_word_break) {
                self.names.insert(name.clone());
                path = Some(name);
            }
        }
        let Some(program) = self.take(word, depth) else {
            return path;
        };
        let name = program.as_str();
        if super::SHELL_INTERPRETERS.contains(&name) {
            // The walker reads the scripts of no other shell, nor of one spelled otherwise.
            self.complete &= SHELLS.contains(&super::cmd_basename(&word.text));
            scan.expect = Expect::Shell(Shell::default());
        } else if matches!(name, "su" | "runuser" | "script") {
            scan.expect = Expect::Su { command: false };
        } else if name == "parallel" {
            scan.expect = Expect::Parallel { program: false };
        } else if builtins && matches!(name, "." | "source") {
            scan.expect = Expect::Source;
        } else if name == "hash" {
            scan.expect = Expect::Hash;
        } else if name == "find" {
            scan.finds = true;
            scan.expect = Expect::Arguments;
        } else if super::TRANSPARENT_PREFIXES.contains(&name) || WRAPPERS.contains(&name) {
            let kind = match name {
                "sudo" | "doas" => WrapperKind::Elevates,
                "builtin" | "command" => WrapperKind::Builtin,
                "coproc" => WrapperKind::Job,
                "xargs" => WrapperKind::Xargs,
                _ => WrapperKind::Plain,
            };
            scan.expect = Expect::Wrapped(Wrapper {
                after_option: false,
                operands: u8::from(matches!(
                    name,
                    "chroot" | "chrt" | "flock" | "repeat" | "taskset" | "timeout"
                )),
                kind,
                fed: scan.fed,
            });
            scan.fed |= name == "xargs";
        }
        Some(program)
    }

    fn shell_argument(&mut self, shell: &mut Shell, word: &Word, depth: u8) -> Option<String> {
        let text = word.text.as_str();
        if std::mem::take(&mut shell.value) {
            return None;
        }
        // Options end at the first operand.
        if !shell.operand {
            if text == "-" {
                return None;
            }
            if text.starts_with("--") {
                shell.value = matches!(text, "--rcfile" | "--init-file");
                return None;
            }
            if text.len() > 1 && text.starts_with(['-', '+']) {
                shell.reads_input |= text.starts_with('-') && text.contains('s');
                shell.value = text.contains(['o', 'O']);
                return None;
            }
            shell.reads_input |= is_standard_input(text);
            shell.operand = true;
        }
        if is_plain_value(text) {
            None
        } else {
            self.take(word, depth)
        }
    }

    /// Read a script that is joined to an option, as in `--split-string='rm y'`.
    fn attached_script(&mut self, option: &Word, depth: u8) {
        let text = option.text.as_str();
        if !text.contains(is_word_break) {
            return;
        }
        let value = text
            .split_once('=')
            .map_or_else(|| text.get(2..), |(_, value)| Some(value));
        if let Some(value) = value {
            self.complete &= !option.expands;
            self.text(value, depth + 1);
        }
    }

    /// Take `word` as a program, whose name is returned, or as a script when it holds more
    /// than one word.
    fn take(&mut self, word: &Word, depth: u8) -> Option<String> {
        if word.text.contains(is_word_break) {
            self.complete &= !word.expands;
            self.text(&word.text, depth + 1);
            return None;
        }
        let name = program_name(&word.text);
        if name.is_empty() {
            return None;
        }
        // `[` and `[[` are marked as expanding only because they hold a bracket.
        self.complete &= !word.expands || matches!(word.text.as_str(), "[" | "[[");
        self.names.insert(name.clone());
        Some(name)
    }
}

/// Whether a command that ends while `expect` is awaited runs something its text does not tell.
fn hides_a_program(expect: Expect, redirected: bool) -> bool {
    match expect {
        Expect::Shell(shell) => !shell.operand || shell.reads_input || redirected,
        Expect::Su { command } => !command,
        Expect::Parallel { program } => !program,
        Expect::Source => true,
        Expect::Wrapped(wrapper) => wrapper.kind == WrapperKind::OpensShell || wrapper.fed,
        Expect::Program | Expect::List | Expect::Hash | Expect::Arguments => false,
    }
}

/// Whether a word keeps a substitution quoted that the shell may run later: as the value of a
/// variable, in an array subscript, or as an expression of `let`.
fn keeps_code_for_later(words: &[Word]) -> bool {
    let calculates = words.iter().any(|word| word.text == "let");
    words.iter().any(|word| {
        let quoted = word
            .quoted
            .iter()
            .any(|part| part.contains("$(") || part.contains('`'));
        let subscript = word.text.split_once('[').is_some_and(|(name, _)| {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        quoted && (calculates || subscript || is_assignment(&word.text))
    })
}

fn program_name(text: &str) -> String {
    // `=name` is how zsh spells the path of `name`.
    super::cmd_basename(text)
        .trim_start_matches('=')
        .to_lowercase()
}

/// Whether `text` sets a variable; another word with a `=` can still name a program.
fn is_assignment(text: &str) -> bool {
    text.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        let name = name.split_once('[').map_or(name, |(name, _)| name);
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// Whether `text` is a number or a duration, as `timeout` and `nice` take them.
fn is_amount(text: &str) -> bool {
    let number = text.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(text);
    let digits = text.strip_prefix('.').unwrap_or(text);
    matches!(text, "inf" | "infinity")
        || (digits.starts_with(|c: char| c.is_ascii_digit())
            && number.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
}

/// Whether `text`, an operand of a shell, can be neither a program nor a script.
fn is_plain_value(text: &str) -> bool {
    !text.contains(is_word_break) && (text.contains('=') || is_amount(text))
}

/// Whether `text` names a device or a process file, through which input can be read.
fn is_standard_input(text: &str) -> bool {
    let path = normalize_path(Path::new(text));
    path.starts_with("/dev") || path.starts_with("/proc")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_behind_further_wrappers_are_named() {
        for text in [
            "watch rm y",
            "watch -n 1 'rm y'",
            "flock f rm y",
            "flock -n /tmp/l rm y",
            "flock f -c 'rm y'",
            "su -c 'rm y'",
            "su bob -c 'rm y'",
            "parallel rm ::: y",
            "parallel ::: 'rm y'",
            "coproc X { rm y; }",
            "env --split-string='rm y'",
            "env -S 'FOO=1 rm y'",
            "sudo -u \"a b\" rm y",
            "'/tmp/a dir/rm' y",
            "find . -ok sudo rm {} \\;",
            "time { rm y; }",
            "for x in a b; do rm \"$x\"; done",
            "builtin eval 'rm y'",
            "eval echo x; eval rm y",
            "X+=1 a[0]=2 rm y",
        ] {
            let found = command_names(text);
            assert!(
                found.names.iter().any(|name| name == "rm"),
                "{text:?}: {:?}",
                found.names
            );
        }
    }

    #[test]
    fn a_program_read_from_input_is_not_complete() {
        for text in [
            "echo rm y | su",
            "echo rm y | sudo -s",
            "echo rm y | sudo -u bob -i",
            "echo rm y | xargs sudo",
            "echo rm y | xargs -0 sh -c",
            "echo rm y | parallel",
            "echo rm y | parallel -j 4",
            "echo rm y | . /dev/stdin",
            "source <(echo rm y)",
            "bash <<< 'rm y'",
            "BASH -c 'rm y'",
            "ksh -c 'rm y'",
            "trap \"$X\" EXIT",
            "find . -exec {} \\;",
            "{rm,y}",
            "{rm,a=b}",
        ] {
            assert!(!command_names(text).complete, "{text:?}");
        }
    }

    #[test]
    fn forms_that_hold_a_program_name_it_or_are_not_complete() {
        for text in [
            "cat <<\"E F\"\nx\nE F\nrm y",
            "echo `echo \\`rm y\\``",
            "for ((i=0; i<1; i++)) { rm y; }",
            "\"a b\"/rm y",
            "sudo -u bob '/a b/rm' y",
            "timeout .5 rm y",
            "timeout infinity rm y",
            "=rm y",
            "noglob rm y",
            "repeat 1 rm y",
            "chroot /srv rm y",
            "taskset 0x3 rm y",
            "taskset -c 0 rm y",
            "chrt -f 10 rm y",
            "unshare -r rm y",
            "setpriv --reuid=1 rm y",
            "strace -f -o out rm y",
            "runuser bob -c 'rm y'",
            "runuser -u bob -- rm y",
            "script -c 'rm y' log",
            "flock -w 5 /tmp/l rm y",
            "timeout -k 1 5 rm y",
        ] {
            let found = command_names(text);
            assert!(
                found.names.iter().any(|name| name == "rm"),
                "{text:?}: {:?}",
                found.names
            );
        }
        for text in [
            "cat <<'E'\nx\\\nE\nrm y",
            "echo \"${x%\"'\"}\"; rm y",
            "echo \"`sh -c \\\"rm y\\\"`\"",
            "xargs -I% sh -c %",
            "xargs -i sh -c {}",
            "xargs --replace=% env %",
            "parallel -I% sh -c %",
            "bash /dev//stdin",
            "bash /dev/fd/00",
            "let 'a[$(rm y)]=1'",
            "x='a[$(rm y)]'; echo $((x))",
            "[[ 'a[$(rm y)]' -eq 1 ]]",
            "hash -p /bin/rm foo; foo y",
            "PS4='$(rm y)'; set -x",
            "echo $(case x in x) rm y;; esac)",
            "script log",
            "sudo -su bob",
        ] {
            assert!(!command_names(text).complete, "{text:?}");
        }
    }

    #[test]
    fn a_case_pattern_and_the_flags_of_a_wrapped_program_keep_a_text_complete() {
        for text in [
            "case $1 in a) ls;; *) echo;; esac",
            "case $1 in\n  *.rs|*) ls ;;\nesac",
            "sudo -n ls -i",
            "sudo -gstaff ls",
            "sudo --user=bob ls -si",
            "sudo -u bob grep -i x f",
            "xargs -0 grep -i x",
            "echo \"${x:-a}\"",
            "git commit -m 'use `x` here'",
        ] {
            assert!(command_names(text).complete, "{text:?}");
        }
        assert_eq!(command_names("sudo -n git rm f").names, ["git", "sudo"]);
    }

    #[test]
    fn ordinary_commands_are_complete() {
        for text in [
            "",
            "X=1",
            "sudo -s ls",
            "sudo -n ls .",
            "sudo -n find . -name x",
            "bash -o pipefail -c 'ls | wc -l'",
            "bash -c 'ls' 2>&1",
            "bash build.sh release > log",
            "source ./env.sh && make",
            "timeout 5s cargo test",
            "find . -name '*.rs' -exec grep -l x {} +",
            "xargs -0 grep x",
            "[[ -f a ]] && cat a",
            "files=(*.txt); echo done",
            "cat <<'EOF' > x\n$Y\nEOF",
        ] {
            assert!(command_names(text).complete, "{text:?}");
        }
    }

    #[test]
    fn scripts_nested_past_the_limit_are_not_complete() {
        let mut text = "rm y".to_owned();
        for _ in 0..=MAX_REREADS {
            let quoted = text.replace('\\', "\\\\").replace('"', "\\\"");
            text = format!("watch \"{quoted}\"");
        }
        assert!(!command_names(&text).complete);
    }

    #[test]
    fn a_case_inside_parentheses_does_not_hide_what_follows_it() {
        for text in [
            "(case x in x) :;; esac; rm y)",
            "(case x in\n x) ;;\n esac\n rm y)",
            "(case x in x) { :; } esac; rm y)",
            "(case x in x|z) :;; *) :;; esac; rm y)",
            "f() (case x in x) :;; esac; rm y); f",
            "if (case x in x) :;; esac; rm y); then :; fi",
            "case a in a) (case b in b) :;; esac; rm y);; esac",
            "( ( case x in (x) :;; esac ); rm y )",
        ] {
            let found = command_names(text);
            assert!(found.complete, "{text:?}");
            assert!(
                found.names.iter().any(|name| name == "rm"),
                "{text:?}: {:?}",
                found.names
            );
        }
        for text in [
            "(case x in x) [[ a ]] esac; rm y)",
            "time -p case x in x) rm y;; esac",
        ] {
            let found = command_names(text);
            assert!(!found.complete, "{text:?}");
            assert!(
                found.names.iter().any(|name| name == "rm"),
                "{text:?}: {:?}",
                found.names
            );
        }
    }

    #[test]
    fn each_program_is_listed_with_the_words_after_it() {
        for text in [
            "rm -rf /",
            "/bin/RM -rf /",
            "nice rm -rf /",
            "timeout 5 rm -rf /",
            "(rm -rf /)",
            "eval 'rm -rf /'",
            "eval rm -rf /",
            "bash -c 'rm -rf /'",
            "bash -c \"nice rm -rf /\"",
            "bash -c 'env rm -rf /'",
            "bash -c 'if true; then rm -rf /; fi'",
            "bash -c \"bash -c 'rm -rf /'\"",
            "bash -c 'eval \"rm -rf /\"'",
            "sudo -u bob rm -rf /",
            "su -c 'rm -rf /'",
            "echo $(rm -rf /)",
        ] {
            let found = command_names(text);
            assert!(
                found.commands.iter().any(|c| c == &["rm", "-rf", "/"]),
                "{text:?}: {:?}",
                found.commands
            );
        }
        for text in [
            "dd if=/dev/zero of=d",
            "env dd if=/dev/zero of=d",
            "nice -n 5 dd if=/dev/zero of=d",
            "sh -c 'timeout 5 dd if=/dev/zero of=d'",
        ] {
            let found = command_names(text);
            assert!(
                found
                    .commands
                    .iter()
                    .any(|c| c == &["dd", "if=/dev/zero", "of=d"]),
                "{text:?}: {:?}",
                found.commands
            );
        }
    }

    #[test]
    fn a_program_behind_a_wrapper_and_its_option_values_is_named() {
        for text in [
            "sudo -c staff rm y",
            "doas -c staff rm y",
            "sudo -nc staff rm y",
            "arch -x86_64 rm y",
            "arch -arch arm64 rm y",
            "arch -e A=b rm y",
            "caffeinate -i rm y",
            "caffeinate -t 60 rm y",
            "caffeinate -w 1 rm y",
            "fakeroot -- rm y",
            "fakeroot -i state -s state rm y",
            "nsenter -t 1 -m rm y",
            "nsenter --target=1 --mount rm y",
            "nsenter -t 1 -S 0 -G 0 rm y",
            "systemd-run rm y",
            "systemd-run -u job -p User=bob rm y",
            "systemd-run --unit job --scope rm y",
        ] {
            let found = command_names(text);
            assert!(
                found.commands.iter().any(|c| c == &["rm", "y"]),
                "{text:?}: {:?}",
                found.commands
            );
        }
    }

    #[test]
    fn a_text_past_the_limit_is_not_read() {
        let text = "a".repeat(MAX_TEXT_BYTES);
        assert!(command_names(&text).complete);
        let found = command_names(&format!("{text}a"));
        assert!(!found.complete);
        assert!(found.names.is_empty() && found.commands.is_empty());
    }

    #[test]
    fn only_so_many_programs_of_one_command_are_listed() {
        let text = format!("{}ls", "nice ".repeat(MAX_LISTED_PROGRAMS));
        let found = command_names(&text);
        assert!(!found.complete && found.truncated);
        assert_eq!(found.commands.len(), MAX_LISTED_PROGRAMS);
        assert_eq!(found.names, ["ls", "nice"]);

        let listed = format!("{}ls", "nice ".repeat(MAX_LISTED_PROGRAMS - 1));
        assert!(!command_names(&listed).truncated);
    }

    #[test]
    fn a_long_chain_of_wrappers_is_read_once() {
        let text = format!("find . {}", "-exec sudo ".repeat(5_000));
        assert_eq!(command_names(&text).names, ["find", "sudo"]);
    }
}
