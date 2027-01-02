// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Splits a command into the simple commands it runs and follows `cd` through them.
//!
//! This is a text heuristic for the transactional snapshot, not a shell. It answers one
//! question: which directories may the operands of each command be resolved against, or can
//! that not be told at all.

use std::iter::Peekable;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::str::Chars;

use crate::file::{join_normalized, normalize_path};

/// More candidate directories than this are not followed.
const MAX_DIRECTORIES: usize = 8;
/// A longer directory is not followed; the system would not open it.
const MAX_PATH_BYTES: usize = 4096;
/// Bytes of directory names that the `cd`s of one command may lead to, in all.
const MAX_DIRECTORY_BYTES: usize = 1 << 20;
/// Bytes that may be searched in vain for the closing lines of here-documents.
const MAX_SEARCH_BYTES: usize = 4 << 20;
/// Scripts and substitutions nested deeper than this are not read.
const MAX_DEPTH: u8 = 32;

pub(super) const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash"];

/// Shell keywords and wrappers that may stand before a command name, besides
/// [`super::TRANSPARENT_PREFIXES`].
const SHELL_PREFIXES: &[&str] = &[
    "!", "{", "do", "elif", "else", "eval", "if", "sudo", "then", "timeout", "until", "while",
];

/// Words that may stand before the `[[` of a condition.
const CONDITION_KEYWORDS: &[&str] = &[
    "!", "{", "do", "elif", "else", "if", "then", "time", "until", "while",
];

/// How much all `((` of a command may be read ahead.
const MAX_ARITHMETIC_BYTES: usize = 4 * 1024 * 1024;

/// Words after which `cd` still changes the directory of the running shell.
const IN_SHELL_PREFIXES: &[&str] = &[
    "!", "{", "builtin", "command", "do", "elif", "else", "eval", "if", "then", "time", "until",
    "while",
];

/// Where a part of a command may run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Directory {
    /// One of these; never empty and none twice. Shared, as every command holds its own.
    Known(Rc<[Rc<Path>]>),
    /// Any directory.
    Unknown,
}

impl Directory {
    fn known(directories: impl IntoIterator<Item = Rc<Path>>) -> Self {
        let mut found = Vec::new();
        for directory in directories {
            if !found.contains(&directory) {
                if found.len() == MAX_DIRECTORIES || directory.as_os_str().len() > MAX_PATH_BYTES {
                    return Self::Unknown;
                }
                found.push(directory);
            }
        }
        Self::Known(found.into())
    }

    /// Whether every directory this one stands for is one that `other` stands for.
    fn is_within(&self, other: &Self) -> bool {
        match (self, other) {
            (_, Self::Unknown) => true,
            (Self::Known(a), Self::Known(b)) => a.iter().all(|directory| b.contains(directory)),
            (Self::Unknown, Self::Known(_)) => false,
        }
    }

    pub(super) fn union(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Known(a), Self::Known(b)) if a == b => self.clone(),
            (Self::Known(a), Self::Known(b)) => Self::known(a.iter().chain(b.iter()).cloned()),
            _ => Self::Unknown,
        }
    }

    /// Where a `cd` to `target` leads from here; `None` is a target that cannot be told.
    pub(super) fn after_cd(&self, target: Option<&Path>) -> Self {
        match (target, self) {
            (Some(target), _) if target.is_absolute() => {
                Self::known([normalize_path(target).into()])
            }
            (Some(target), Self::Known(directories)) => Self::known(
                directories
                    .iter()
                    .map(|d| join_normalized(d, target).into()),
            ),
            _ => Self::Unknown,
        }
    }
}

/// One word of a command, unquoted.
#[derive(Debug, Default)]
pub(super) struct Word {
    pub text: String,
    /// Contents of the quoted parts, which may hold redirections of their own.
    pub quoted: Vec<String>,
    /// The shell expands it, so its value is not known from the text.
    pub expands: bool,
    /// Starts with an unquoted `~`.
    pub tilde: bool,
}

/// A redirection of a command.
#[derive(Debug)]
pub(super) struct Redirection {
    pub target: Word,
    /// Whether the target is a file that the redirection writes.
    pub writes: bool,
    /// Whether the redirection feeds the command.
    pub reads: bool,
}

/// Whether a command was read from text that the shell runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    Run,
    /// The body of a here-document that no shell reads: what it names is a guess.
    Data,
}

/// A command with its arguments and redirections, and where it may run.
#[derive(Debug)]
pub(super) struct SimpleCommand {
    /// Command name and arguments. The operands of `cd` and scripts handed to a shell are left
    /// out; a script is read into commands of its own.
    pub words: Vec<Word>,
    pub redirections: Vec<Redirection>,
    pub directory: Directory,
    /// Where it would run had a loop or a function not moved the shell unseen; set only when
    /// `directory` is unknown for that reason, and only worth capturing.
    pub guess: Option<Directory>,
    pub origin: Origin,
    /// Read from an array literal: data unless the array is run later.
    pub array_literal: bool,
    /// A pattern of a `case`, which runs nothing.
    pub pattern: bool,
}

impl SimpleCommand {
    fn forget_directory(&mut self) {
        if self.directory != Directory::Unknown {
            self.guess = Some(std::mem::replace(&mut self.directory, Directory::Unknown));
        }
    }
}

/// What was read of a command.
pub(super) struct Walked {
    pub commands: Vec<SimpleCommand>,
    /// A part was nested too deeply, or cost too much, to be read as the shell would.
    pub skipped_script: bool,
    pub indirect: Indirect,
}

/// What the text of the scripts read along the way does not tell by itself.
#[derive(Default)]
pub(super) struct Indirect {
    /// Arguments of `eval` that the shell expands, so what they run is not known.
    pub expanded_eval: Vec<String>,
    /// A script given to a shell or to `trap` is expanded before it is read.
    pub expanded_script: bool,
    /// Command words that hold a `/` and were read as scripts, as they hold blanks.
    pub path_programs: Vec<String>,
    /// A form was met that this reader may split otherwise than the shell does.
    pub unreliable: bool,
}

/// The path that a directory operand stands for, when its text tells it.
pub(super) fn literal_path(
    text: &str,
    expands: bool,
    tilde: bool,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if expands {
        None
    } else if tilde {
        expand_tilde(text, home)
    } else {
        Some(PathBuf::from(text))
    }
}

fn names_a_shell(word: &Word) -> bool {
    SHELLS.contains(&super::cmd_basename(&word.text)) || word.text == "/dev/stdin"
}

/// Index of the word that names the command, as far as the running shell itself may run it.
fn shell_command_at(words: &[Word]) -> Option<usize> {
    words.iter().position(|word| {
        let text = word.text.as_str();
        !(IN_SHELL_PREFIXES.contains(&text) || text.starts_with('-') || text.contains('='))
    })
}

/// Whether the command of `words` may run what it is given as a script.
fn runs_its_arguments(words: &[Word]) -> bool {
    let command = words.iter().find(|word| !is_command_prefix(&word.text));
    command.is_some_and(|word| matches!(word.text.as_str(), "source" | "."))
        || words
            .iter()
            .any(|word| matches!(word.text.as_str(), "eval" | "trap") || names_a_shell(word))
}

/// Simple commands of `command` when it is run in `cwd`, scripts and substitutions included.
pub(super) fn simple_commands(command: &str, cwd: &Path, home: Option<&Path>) -> Walked {
    let mut walker = Walker {
        home,
        commands: Vec::new(),
        depth: 0,
        directory_bytes_left: MAX_DIRECTORY_BYTES,
        skipped_script: false,
        origin: Origin::Run,
        substitutions_read: false,
        search_bytes_left: MAX_SEARCH_BYTES,
        loops: Vec::new(),
        lost: None,
        arithmetic_bytes_left: MAX_ARITHMETIC_BYTES,
        moves: Moves::default(),
        in_array_literal: false,
        indirect: Indirect {
            // Lines are joined everywhere below, which a here-document may not do.
            unreliable: command.contains("\\\n") && command.contains("<<"),
            ..Indirect::default()
        },
    };
    walker.script(
        &command.replace("\\\n", ""),
        Directory::Known(Rc::from([Rc::from(cwd)])),
    );
    // A function runs wherever the shell is when it is called, and may move it from there.
    // A `trap` action runs wherever the shell is when the signal arrives.
    let moves = &walker.moves;
    if moves.changes_directory {
        if moves.defines_function {
            walker
                .commands
                .iter_mut()
                .for_each(SimpleCommand::forget_directory);
        } else {
            for range in &moves.trapped {
                let trapped = walker.commands.get_mut(range.clone());
                trapped
                    .into_iter()
                    .flatten()
                    .for_each(SimpleCommand::forget_directory);
            }
        }
    }
    Walked {
        commands: walker.commands,
        skipped_script: walker.skipped_script || walker.search_bytes_left == 0,
        indirect: walker.indirect,
    }
}

pub(super) fn is_word_break(c: char) -> bool {
    c.is_whitespace() || ";|&<>()".contains(c)
}

/// Read up to the closing `quote`, or to the end when there is none.
pub(super) fn read_quoted(chars: &mut Peekable<Chars<'_>>, quote: char) -> String {
    let mut text = String::new();
    while let Some(c) = chars.next() {
        if c == quote {
            break;
        }
        if c == '\\'
            && quote == '"'
            && let Some(escaped) = chars.next_if(|&n| matches!(n, '"' | '\\' | '$' | '`'))
        {
            text.push(escaped);
        } else {
            text.push(c);
        }
    }
    text
}

/// Read the rest of a `$'...'` string. The flag is set when it holds an escape that is not
/// decoded here, so that the text does not tell its value.
pub(super) fn read_ansi_c(chars: &mut Peekable<Chars<'_>>) -> (String, bool) {
    let mut text = String::new();
    let mut opaque = false;
    while let Some(c) = chars.next() {
        match c {
            '\'' => break,
            '\\' => match chars.next() {
                Some(escaped @ ('\\' | '\'' | '"' | '?')) => text.push(escaped),
                Some('n') => text.push('\n'),
                Some('t') => text.push('\t'),
                Some('r') => text.push('\r'),
                other => {
                    opaque = true;
                    text.push(c);
                    text.extend(other);
                }
            },
            _ => text.push(c),
        }
    }
    (text, opaque)
}

/// `text`, which starts with an unquoted `~`, with `home` in its place; `None` when the text
/// does not tell where that is.
pub(super) fn expand_tilde(text: &str, home: Option<&Path>) -> Option<PathBuf> {
    let rest = text.strip_prefix('~')?;
    // `~name` is the home of another user.
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    Some(home?.join(rest.trim_start_matches('/')))
}

/// Whether the word after a `>` names a file: `>&2` and `>&-` name a descriptor.
pub(super) fn is_redirection_file(target: &str, after_ampersand: bool) -> bool {
    let is_descriptor = after_ampersand && target.bytes().all(|b| b.is_ascii_digit() || b == b'-');
    !(target.is_empty() || target.starts_with('-') || is_descriptor)
}

pub(super) fn is_command_prefix(word: &str) -> bool {
    super::TRANSPARENT_PREFIXES.contains(&super::cmd_basename(word))
        || SHELL_PREFIXES.contains(&word)
        || word.starts_with(|c: char| c == '-' || c.is_ascii_digit())
        || word.contains('=')
}

/// Whether `[[` in `word` opens a condition: it does where a command may start.
fn opens_condition(word: &Word, pending: &Pending) -> bool {
    word.text == "[["
        && word.quoted.is_empty()
        && pending.redirections.is_empty()
        && pending
            .words
            .iter()
            .all(|word| CONDITION_KEYWORDS.contains(&word.text.as_str()))
}

/// Whether `body`, read from between one pair of parentheses, is in a pair of its own, which
/// makes the two an arithmetic expression.
fn is_arithmetic(body: &str, search_bytes_left: &mut usize) -> bool {
    let Some(rest) = body.strip_prefix('(') else {
        return false;
    };
    let mut chars = rest.chars().peekable();
    read_parenthesized(&mut chars, search_bytes_left);
    rest.ends_with(')') && chars.next().is_none()
}

/// Read the body of a `$(` or `<(` up to its closing parenthesis.
///
/// Comments and here-document bodies are copied as they stand: a quote or a parenthesis in them
/// is text, and reading it as syntax would take the rest of the command into the body.
fn read_parenthesized(chars: &mut Peekable<Chars<'_>>, search_bytes_left: &mut usize) -> String {
    let mut body = String::new();
    let mut heredocs = Vec::new();
    let mut open = 1_usize;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                body.push(c);
                body.extend(chars.next());
                continue;
            }
            '\'' | '"' => {
                body.push(c);
                copy_quoted(chars, c, c == '"', &mut body);
                continue;
            }
            // `$$` is the process id, so a quote after it opens a plain string.
            '$' if chars.peek() == Some(&'$') => {
                body.push(c);
                body.extend(chars.next());
                continue;
            }
            '$' if chars.next_if_eq(&'\'').is_some() => {
                body.push_str("$'");
                copy_quoted(chars, '\'', true, &mut body);
                continue;
            }
            '#' if body.chars().next_back().is_none_or(is_word_break) => {
                body.push(c);
                body.extend(std::iter::from_fn(|| chars.next_if(|&n| n != '\n')));
                continue;
            }
            '<' if chars.next_if_eq(&'<').is_some() => {
                body.push_str("<<");
                if chars.next_if_eq(&'<').is_some() {
                    body.push('<');
                } else {
                    heredocs.push(Heredoc::read_declaration(chars, &mut body));
                }
                continue;
            }
            '\n' => {
                body.push(c);
                for heredoc in heredocs.drain(..) {
                    if let Some(text) = heredoc.read_body(chars, search_bytes_left) {
                        body.push_str(&text);
                        body.push_str(&heredoc.delimiter);
                        body.push('\n');
                    }
                }
                continue;
            }
            '(' => open += 1,
            ')' => {
                open -= 1;
                if open == 0 {
                    break;
                }
            }
            _ => {}
        }
        body.push(c);
    }
    body
}

/// Read the rest of a backtick substitution, without the backslashes that nest another one.
fn read_backticked(chars: &mut Peekable<Chars<'_>>) -> String {
    let mut body = String::new();
    while let Some(c) = chars.next() {
        match c {
            '`' => break,
            '\\' => {
                let escaped = chars.next_if(|&n| matches!(n, '`' | '\\' | '$'));
                body.push(escaped.unwrap_or(c));
            }
            _ => body.push(c),
        }
    }
    body
}

/// Copy the rest of a string up to and including its closing `quote`.
fn copy_quoted(chars: &mut Peekable<Chars<'_>>, quote: char, escapes: bool, copy: &mut String) {
    while let Some(c) = chars.next() {
        copy.push(c);
        if c == quote {
            break;
        }
        if c == '\\' && escapes {
            copy.extend(chars.next());
        }
    }
}

/// A here-document whose body has not been reached yet.
struct Heredoc {
    delimiter: String,
    strip_tabs: bool,
    /// No part of the delimiter is quoted, so the shell expands the body.
    expanded: bool,
}

impl Heredoc {
    /// Read the declaration that follows `<<`, appending what is read to `copy`.
    fn read_declaration(chars: &mut Peekable<Chars<'_>>, copy: &mut String) -> Self {
        let strip_tabs = chars.next_if_eq(&'-').is_some();
        if strip_tabs {
            copy.push('-');
        }
        copy.extend(std::iter::from_fn(|| {
            chars.next_if(|&n| n == ' ' || n == '\t')
        }));
        let mut written = String::new();
        while let Some(c) = chars.next_if(|&n| !is_word_break(n)) {
            written.push(c);
            match c {
                // A quoted delimiter may hold blanks.
                '\'' | '"' => copy_quoted(chars, c, c == '"', &mut written),
                '\\' => written.extend(chars.next()),
                _ => {}
            }
        }
        copy.push_str(&written);
        Self {
            delimiter: written.replace(['\'', '"', '\\'], ""),
            strip_tabs,
            expanded: !written.contains(['\'', '"', '\\']),
        }
    }

    /// Read the body up to its closing line.
    ///
    /// Without one nothing is consumed: the `<<` was a shift, as in `((1<<4))`, or the text is
    /// incomplete, and what follows is read as commands.
    fn read_body(
        &self,
        chars: &mut Peekable<Chars<'_>>,
        search_bytes_left: &mut usize,
    ) -> Option<String> {
        if self.delimiter.is_empty() || *search_bytes_left == 0 {
            return None;
        }
        let mut rest = chars.clone();
        let mut body = String::new();
        while rest.peek().is_some() {
            let line: String = std::iter::from_fn(|| rest.next_if(|&c| c != '\n')).collect();
            rest.next();
            let end = if self.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                &line
            };
            if end == self.delimiter {
                *chars = rest;
                return Some(body);
            }
            body.push_str(&line);
            body.push('\n');
        }
        *search_bytes_left = search_bytes_left.saturating_sub(body.len());
        None
    }
}

/// Words after which a `case` or an `esac` may stand.
const BEFORE_CASE: &[&str] = &[
    "!", "{", "}", "coproc", "do", "done", "elif", "else", "fi", "if", "then", "time", "until",
    "while",
];

#[derive(Clone, Copy)]
enum Join {
    And,
    Or,
}

/// Directories a command leaves behind: on success and on failure.
type Outcome = (Directory, Directory);

/// Directory state of one shell level.
struct Level {
    /// Where the current list started; a list run in the background ends up there.
    list_start: Directory,
    /// Where the next command runs.
    current: Directory,
    /// Outcome of the current list so far.
    outcome: Option<Outcome>,
    join: Option<Join>,
    piped: bool,
    /// The `case`s that are open between these parentheses.
    open_cases: usize,
}

impl Level {
    fn new(start: Directory) -> Self {
        Self {
            list_start: start.clone(),
            current: start,
            outcome: None,
            join: None,
            piped: false,
            open_cases: 0,
        }
    }

    /// Count the `case`s that `words` open and close. Tells whether they closed one that was
    /// not open here.
    fn count_cases(&mut self, words: &[Word]) -> bool {
        let mut stray = false;
        for (at, word) in words.iter().enumerate() {
            match word.text.as_str() {
                "case" if word.quoted.is_empty() => {
                    let empty = words.get(at + 3).is_some_and(|w| w.text == "esac");
                    self.open_cases += usize::from(!empty);
                    break;
                }
                "esac" if word.quoted.is_empty() => match self.open_cases.checked_sub(1) {
                    Some(left) => self.open_cases = left,
                    None => stray = true,
                },
                text if BEFORE_CASE.contains(&text) => {}
                _ => break,
            }
        }
        stray
    }

    /// The outcome of the list once the pipeline that `last` ends is part of it.
    fn close_pipeline(&mut self, last: Outcome) -> Outcome {
        // Every part of a pipeline runs in a subshell of its own.
        let (success, failure) = if std::mem::take(&mut self.piped) {
            (self.current.clone(), self.current.clone())
        } else {
            last
        };
        match (self.outcome.take(), self.join.take()) {
            (Some((_, failed)), Some(Join::And)) => (success, failed.union(&failure)),
            (Some((succeeded, _)), Some(Join::Or)) => (succeeded.union(&success), failure),
            _ => (success, failure),
        }
    }

    fn join(&mut self, last: Outcome, join: Join) {
        let (succeeded, failed) = self.close_pipeline(last);
        self.current = match join {
            Join::And => succeeded.clone(),
            Join::Or => failed.clone(),
        };
        self.outcome = Some((succeeded, failed));
        self.join = Some(join);
    }

    /// End the list; the next one starts wherever it may have left the shell.
    fn sequence(&mut self, last: Outcome) {
        let (succeeded, failed) = self.close_pipeline(last);
        self.current = succeeded.union(&failed);
        self.list_start = self.current.clone();
    }

    fn background(&mut self, last: Outcome) {
        self.close_pipeline(last);
        self.current = self.list_start.clone();
    }
}

/// What has been read of the command that is not ended yet.
#[derive(Default)]
struct Pending {
    words: Vec<Word>,
    redirections: Vec<Redirection>,
    /// A subshell ended here.
    subshell: bool,
    /// The redirection that follows is of a descriptor other than standard output.
    other_descriptor: bool,
    /// Commands recorded from this index on were read from substitutions of this one.
    from: usize,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.words.is_empty() && self.redirections.is_empty() && !self.subshell
    }
}

/// What the commands that run say about where their functions run.
#[derive(Default)]
struct Moves {
    defines_function: bool,
    changes_directory: bool,
    /// The commands read from `trap` actions.
    trapped: Vec<Range<usize>>,
}

struct Walker<'a> {
    home: Option<&'a Path>,
    commands: Vec<SimpleCommand>,
    depth: u8,
    directory_bytes_left: usize,
    skipped_script: bool,
    origin: Origin,
    /// The substitutions of the text at hand have been read already.
    substitutions_read: bool,
    search_bytes_left: usize,
    /// Where each open loop started, and the index of the first command of it.
    loops: Vec<(Directory, usize)>,
    /// Where the shell may have been when a loop lost track of it.
    lost: Option<Directory>,
    /// How much may still be read ahead to tell `((` apart from two subshells.
    arithmetic_bytes_left: usize,
    moves: Moves,
    in_array_literal: bool,
    indirect: Indirect,
}

impl Walker<'_> {
    /// Count the directory names that a `cd` produced; past the limit none is followed.
    fn charge(&mut self, directory: Directory) -> Directory {
        let Directory::Known(paths) = &directory else {
            return directory;
        };
        let bytes = paths.iter().map(|path| path.as_os_str().len()).sum();
        if let Some(left) = self.directory_bytes_left.checked_sub(bytes) {
            self.directory_bytes_left = left;
            directory
        } else {
            self.directory_bytes_left = 0;
            Directory::Unknown
        }
    }

    /// Read `script` as run in `start` and return the directories it leaves behind.
    fn script(&mut self, script: &str, start: Directory) -> Outcome {
        if self.depth == MAX_DEPTH {
            self.skipped_script |= self.origin == Origin::Run;
            return (Directory::Unknown, Directory::Unknown);
        }
        self.depth += 1;
        // A script of its own cannot close a loop of the text around it.
        let outer_loops = std::mem::take(&mut self.loops);
        let mut level = Level::new(start);
        let mut outer = Vec::new();
        let first = self.commands.len();
        let mut pending = Pending {
            from: first,
            ..Pending::default()
        };
        // Each with the directories it is read in.
        let mut heredocs: Vec<(Heredoc, Directory)> = Vec::new();
        let mut line_start = first;
        // Commands that a `|` ended, which are patterns if a lone `)` follows them.
        let mut alternatives = Vec::new();
        let mut chars = script.chars().peekable();
        while let Some(&c) = chars.peek() {
            match c {
                '#' => while chars.next_if(|&n| n != '\n').is_some() {},
                ';' | '\n' => {
                    chars.next();
                    alternatives.clear();
                    let ends_in_pipe = pending.is_empty() && level.piped;
                    // A line may break after an operator, which leaves nothing to end here.
                    if !pending.is_empty() {
                        let last = self.command(&mut pending, &mut level);
                        level.sequence(last);
                    }
                    if c == '\n' {
                        let run = ends_in_pipe || self.names_a_shell(line_start);
                        self.here_documents(&mut heredocs, &mut chars, run);
                        line_start = self.commands.len();
                        pending.from = line_start;
                    }
                }
                '&' => {
                    chars.next();
                    alternatives.clear();
                    if chars.next_if_eq(&'&').is_some() {
                        let last = self.command(&mut pending, &mut level);
                        level.join(last, Join::And);
                    } else if chars.peek() != Some(&'>') {
                        let last = self.command(&mut pending, &mut level);
                        level.background(last);
                    }
                }
                '|' => {
                    chars.next();
                    let or = chars.next_if_eq(&'|').is_some();
                    chars.next_if(|&n| !or && n == '&');
                    self.pipe_or(or, &mut pending, &mut level, &mut alternatives);
                }
                '(' => {
                    chars.next();
                    if pending.words.last().is_some_and(|w| w.text.ends_with('=')) {
                        self.array_literal(&mut chars, &level.current);
                        continue;
                    }
                    if self.arithmetic_command(&mut chars, &level.current) {
                        self.after_arithmetic(&mut pending, &mut level);
                        continue;
                    }
                    self.function_parentheses(&pending, &chars);
                    self.end_command(&mut pending, &mut level);
                    let inner = Level::new(level.current.clone());
                    outer.push(std::mem::replace(&mut level, inner));
                }
                ')' => {
                    chars.next();
                    self.close_parenthesis(&mut pending, &mut level, &mut outer, &mut alternatives);
                }
                '<' | '>' => {
                    chars.next();
                    self.redirection(c, &mut chars, &level.current, &mut pending, &mut heredocs);
                }
                c if c.is_whitespace() => {
                    chars.next();
                }
                _ => self.pending_word(&mut chars, &level.current, &mut pending),
            }
        }
        let last = (!pending.is_empty()).then(|| self.command(&mut pending, &mut level));
        if level.open_cases > 0 || outer.iter().any(|level| level.open_cases > 0) {
            self.unmark_patterns(first);
        }
        let end = match last {
            Some(last) => level.close_pipeline(last),
            None => level
                .outcome
                .unwrap_or_else(|| (level.current.clone(), level.current)),
        };
        self.depth -= 1;
        self.loops = outer_loops;
        end
    }

    /// End the command at the `||`, or else the pipe, that follows it.
    fn pipe_or(
        &mut self,
        or: bool,
        pending: &mut Pending,
        level: &mut Level,
        alternatives: &mut Vec<usize>,
    ) {
        let last = self.command(pending, level);
        if or {
            alternatives.clear();
            level.join(last, Join::Or);
        } else {
            alternatives.extend(self.commands.len().checked_sub(1));
            level.piped = true;
        }
    }

    /// Read a `)`: it ends a pattern while a `case` is open since the last `(`, and that `(`
    /// otherwise.
    fn close_parenthesis(
        &mut self,
        pending: &mut Pending,
        level: &mut Level,
        outer: &mut Vec<Level>,
        alternatives: &mut Vec<usize>,
    ) {
        let ends_a_command = !pending.is_empty();
        self.end_command(pending, level);
        if ends_a_command && level.open_cases > 0 {
            self.mark_patterns(alternatives);
        } else if let Some(mut parent) = outer.pop() {
            parent.open_cases += level.open_cases;
            *level = parent;
            pending.subshell = true;
        }
        alternatives.clear();
    }

    /// A `case` was left without its `esac`, so what was taken for a pattern may be a command.
    fn unmark_patterns(&mut self, from: usize) {
        self.indirect.unreliable |= self.origin == Origin::Run && !self.in_array_literal;
        self.commands
            .iter_mut()
            .skip(from)
            .for_each(|command| command.pattern = false);
    }

    /// Mark the command just recorded, and the alternatives before it, as patterns of a `case`.
    fn mark_patterns(&mut self, alternatives: &mut Vec<usize>) {
        alternatives.extend(self.commands.len().checked_sub(1));
        for &at in alternatives.iter() {
            if let Some(command) = self.commands.get_mut(at) {
                command.pattern = true;
            }
        }
    }

    /// Note a `case` whose pattern closed the parentheses that hold it, which leaves the rest
    /// of it outside.
    fn note_cut_case(&mut self, body: &str) {
        let has = |keyword| body.split(is_word_break).any(|word| word == keyword);
        self.indirect.unreliable |= has("case") && has("in") && !has("esac");
    }

    /// Note a `${` in double quotes that holds a quote, which may end the string elsewhere
    /// than it does here. `chars` stands before the `{`.
    fn note_quoted_braces(&mut self, chars: Peekable<Chars<'_>>) {
        let mut open = 0_usize;
        for c in chars {
            let Some(left) = self.search_bytes_left.checked_sub(c.len_utf8()) else {
                self.search_bytes_left = 0;
                return;
            };
            self.search_bytes_left = left;
            match c {
                '{' => open += 1,
                '}' if open <= 1 => return,
                '}' => open -= 1,
                '\'' | '"' => {
                    self.indirect.unreliable = true;
                    return;
                }
                _ => {}
            }
        }
    }

    /// Read the `( )` of an array assignment, whose first `(` was just read.
    ///
    /// Its words are walked as commands, since the array may be run later, and marked as data.
    fn array_literal(&mut self, chars: &mut Peekable<Chars<'_>>, directory: &Directory) {
        let body = read_parenthesized(chars, &mut self.search_bytes_left);
        let outer = std::mem::replace(&mut self.in_array_literal, true);
        self.script(&body, directory.clone());
        self.in_array_literal = outer;
    }

    /// Read the word that starts here into the command that is pending.
    fn pending_word(
        &mut self,
        chars: &mut Peekable<Chars<'_>>,
        directory: &Directory,
        pending: &mut Pending,
    ) {
        let word = self.word(chars, directory);
        // `2>file`: the number belongs to the redirection.
        let is_descriptor = word.text.bytes().all(|b| b.is_ascii_digit())
            && word.quoted.is_empty()
            && matches!(chars.peek(), Some('<' | '>'));
        if is_descriptor {
            pending.other_descriptor = word.text != "1";
        } else if opens_condition(&word, pending) {
            pending.words.push(word);
            self.condition(chars, directory, &mut pending.words);
        } else {
            pending.words.push(word);
        }
    }

    /// Read the rest of a `[[ ]]`, where `<`, `>`, `&&`, `||` and parentheses compare and
    /// group.
    fn condition(
        &mut self,
        chars: &mut Peekable<Chars<'_>>,
        directory: &Directory,
        words: &mut Vec<Word>,
    ) {
        while let Some(&c) = chars.peek() {
            if c == '#' {
                while chars.next_if(|&n| n != '\n').is_some() {}
            } else if is_word_break(c) {
                chars.next();
                // `<(` and `>(` still run what they hold.
                if matches!(c, '<' | '>') && chars.next_if_eq(&'(').is_some() {
                    let body = read_parenthesized(chars, &mut self.search_bytes_left);
                    self.script(&body, directory.clone());
                }
            } else {
                let word = self.word(chars, directory);
                let closes = word.text == "]]" && word.quoted.is_empty();
                words.push(word);
                if closes {
                    return;
                }
            }
        }
    }

    /// Read a `(( ))` whose first `(` was just read, and tell whether there was one.
    fn arithmetic_command(
        &mut self,
        chars: &mut Peekable<Chars<'_>>,
        directory: &Directory,
    ) -> bool {
        if chars.peek() != Some(&'(') || self.arithmetic_bytes_left == 0 {
            return false;
        }
        let mut ahead = chars.clone();
        let body = read_parenthesized(&mut ahead, &mut self.search_bytes_left);
        self.arithmetic_bytes_left = self.arithmetic_bytes_left.saturating_sub(body.len());
        if !is_arithmetic(&body, &mut self.search_bytes_left) {
            return false;
        }
        *chars = ahead;
        let body = &mut body.chars().peekable();
        self.expression(body, directory, None, true, &mut Word::default());
        true
    }

    /// Read text in which `<`, `>` and `|` are no operators into `word`: an arithmetic
    /// expression, or what follows `${` or `$[` up to the `end` that closes it. Only the
    /// substitutions in it run.
    fn expression(
        &mut self,
        chars: &mut Peekable<Chars<'_>>,
        directory: &Directory,
        end: Option<char>,
        arithmetic: bool,
        word: &mut Word,
    ) {
        if self.depth == MAX_DEPTH {
            self.skipped_script |= self.origin == Origin::Run;
            return;
        }
        self.depth += 1;
        let mut open = 1_usize;
        while let Some(c) = chars.next() {
            if self.quoting(c, chars, directory, arithmetic, word) {
                continue;
            }
            word.text.push(c);
            match c {
                '[' if end == Some(']') => open += 1,
                '<' | '>' if end == Some('}') && chars.next_if_eq(&'(').is_some() => {
                    let body = read_parenthesized(chars, &mut self.search_bytes_left);
                    self.script(&body, directory.clone());
                }
                _ if Some(c) == end => {
                    open -= 1;
                    if open == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        self.depth -= 1;
    }

    /// Drop a `function name` header, so that what follows it is read as the command it is.
    fn function_header(&mut self, words: &mut Vec<Word>) {
        let head = words
            .iter()
            .position(|word| !matches!(word.text.as_str(), "do" | "then" | "else" | "{"));
        let Some(at) = head.filter(|at| words.get(*at).is_some_and(|w| w.text == "function"))
        else {
            return;
        };
        words.drain(at..words.len().min(at + 2));
        self.moves.defines_function |= self.origin == Origin::Run;
    }

    /// A `for (( ))` ends the header of its loop, whose body in braces needs no `;`.
    fn after_arithmetic(&mut self, pending: &mut Pending, level: &mut Level) {
        if pending.words.last().is_some_and(|w| w.text == "for") {
            self.end_command(pending, level);
        } else {
            pending.subshell = true;
        }
    }

    /// Record the command read so far, if any, at a parenthesis that ends it.
    fn end_command(&mut self, pending: &mut Pending, level: &mut Level) {
        if !pending.is_empty() {
            self.command(pending, level);
        }
    }

    /// Note the `name()` that declares a function, seen just past its `(`.
    fn function_parentheses(&mut self, pending: &Pending, chars: &Peekable<Chars<'_>>) {
        let named = pending.words.last().is_some_and(|w| !w.text.contains('='));
        if named && chars.clone().find(|c| !matches!(c, ' ' | '\t')) == Some(')') {
            self.moves.defines_function |= self.origin == Origin::Run;
        }
    }

    /// Read the bodies that follow a line, as scripts when `run` says a shell may read them.
    fn here_documents(
        &mut self,
        heredocs: &mut Vec<(Heredoc, Directory)>,
        chars: &mut Peekable<Chars<'_>>,
        run: bool,
    ) {
        for (heredoc, directory) in heredocs.drain(..) {
            let Some(body) = heredoc.read_body(chars, &mut self.search_bytes_left) else {
                continue;
            };
            if run {
                self.script(&body, directory);
            } else {
                self.data(&body, heredoc.expanded, directory);
            }
        }
    }

    /// Whether a command recorded since `from` may hand a here-document to a shell.
    fn names_a_shell(&self, from: usize) -> bool {
        self.commands
            .iter()
            .skip(from)
            .any(|command| command.words.iter().any(names_a_shell))
    }

    /// Read a here-document body that no shell reads. The shell still runs the substitutions of
    /// one whose delimiter is not quoted.
    fn data(&mut self, body: &str, expanded: bool, directory: Directory) {
        // Each substitution is read once: reading it again as data would double the work at
        // every level of nesting.
        let read = self.substitutions_read;
        if expanded && !read {
            let mut chars = body.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => {
                        chars.next();
                    }
                    '$' | '`' => {
                        self.substitution(c, &mut chars, &directory);
                    }
                    _ => {}
                }
            }
        }
        let outer = std::mem::replace(&mut self.origin, Origin::Data);
        self.substitutions_read = read || expanded;
        self.script(body, directory);
        self.substitutions_read = read;
        self.origin = outer;
    }

    /// Read what follows the `<` or `>` that `first` is.
    fn redirection(
        &mut self,
        first: char,
        chars: &mut Peekable<Chars<'_>>,
        directory: &Directory,
        pending: &mut Pending,
        heredocs: &mut Vec<(Heredoc, Directory)>,
    ) {
        let other_descriptor = std::mem::take(&mut pending.other_descriptor);
        let skip_blanks = |chars: &mut Peekable<Chars<'_>>| {
            while chars.next_if(|&n| n == ' ' || n == '\t').is_some() {}
        };
        if first == '<' && chars.next_if_eq(&'<').is_some() {
            if chars.next_if_eq(&'<').is_some() {
                skip_blanks(chars);
                pending.redirections.push(Redirection {
                    target: self.word(chars, directory),
                    writes: false,
                    reads: true,
                });
            } else {
                let heredoc = Heredoc::read_declaration(chars, &mut String::new());
                heredocs.push((heredoc, directory.clone()));
            }
            return;
        }
        let mut writes = first == '>';
        while let Some(operator) = chars.next_if(|&n| matches!(n, '>' | '|')) {
            writes |= operator == '>';
        }
        let after_ampersand = chars.next_if_eq(&'&').is_some();
        skip_blanks(chars);
        if chars.next_if_eq(&'(').is_some() {
            let body = read_parenthesized(chars, &mut self.search_bytes_left);
            self.note_cut_case(&body);
            self.script(&body, directory.clone());
            return;
        }
        let target = self.word(chars, directory);
        // bash takes a file name after `>&` and `1>&` only; after any other it is a descriptor.
        let duplicates = after_ampersand && other_descriptor && target.expands;
        let writes = writes && !duplicates && is_redirection_file(&target.text, after_ampersand);
        pending.redirections.push(Redirection {
            target,
            writes,
            reads: first == '<',
        });
    }

    fn word(&mut self, chars: &mut Peekable<Chars<'_>>, directory: &Directory) -> Word {
        let mut word = Word {
            tilde: chars.peek() == Some(&'~'),
            ..Word::default()
        };
        while let Some(c) = chars.next_if(|&c| !is_word_break(c)) {
            if !self.quoting(c, chars, directory, false, &mut word) {
                word.expands |= matches!(c, '*' | '?' | '[' | '{');
                word.text.push(c);
            }
        }
        word
    }

    /// Read what `c` opens into `word`: an escape, a quoted string or an expansion. Tells
    /// whether it opened one.
    ///
    /// This is the one reader of quoting for words and expressions, so that both take the same
    /// text for a string. `arithmetic` says that `c` stands in an arithmetic expression.
    fn quoting(
        &mut self,
        c: char,
        chars: &mut Peekable<Chars<'_>>,
        directory: &Directory,
        arithmetic: bool,
        word: &mut Word,
    ) -> bool {
        match c {
            '\\' => word.text.extend(chars.next()),
            '\'' => {
                let quoted = read_quoted(chars, c);
                self.single_quoted(quoted, directory, arithmetic, word);
            }
            '"' => self.double_quoted(chars, directory, word),
            '$' if chars.next_if_eq(&'$').is_some() => {
                word.expands = true;
                word.text.push_str("$$");
            }
            '$' if chars.next_if_eq(&'\'').is_some() => {
                let (quoted, opaque) = read_ansi_c(chars);
                word.expands |= opaque;
                self.single_quoted(quoted, directory, arithmetic, word);
            }
            '$' if matches!(chars.peek(), Some('{' | '[')) => {
                word.expands = true;
                word.text.push('$');
                if let Some(open) = chars.next() {
                    word.text.push(open);
                    let (end, arithmetic) = if open == '{' {
                        ('}', arithmetic)
                    } else {
                        (']', true)
                    };
                    self.expression(chars, directory, Some(end), arithmetic, word);
                }
            }
            '$' | '`' => {
                word.expands = true;
                word.text.push('$');
                if self.substitution(c, chars, directory) {
                    word.text.push('\u{2026}');
                }
            }
            _ => return false,
        }
        true
    }

    /// Add what stood between single quotes to `word`. In an arithmetic expression they do not
    /// keep a substitution from running.
    fn single_quoted(
        &mut self,
        quoted: String,
        directory: &Directory,
        arithmetic: bool,
        word: &mut Word,
    ) {
        if arithmetic {
            let chars = &mut quoted.chars().peekable();
            self.expression(chars, directory, None, arithmetic, word);
        } else {
            word.text.push_str(&quoted);
            word.quoted.push(quoted);
        }
    }

    fn double_quoted(
        &mut self,
        chars: &mut Peekable<Chars<'_>>,
        directory: &Directory,
        word: &mut Word,
    ) {
        let mut quoted = String::new();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => {
                    let escaped = chars.next_if(|&n| matches!(n, '"' | '\\' | '$' | '`'));
                    quoted.push(escaped.unwrap_or(c));
                }
                '$' | '`' => {
                    if c == '$' && chars.peek() == Some(&'{') {
                        self.note_quoted_braces(chars.clone());
                    }
                    word.expands = true;
                    quoted.push('$');
                    if self.substitution(c, chars, directory) {
                        quoted.push('\u{2026}');
                    }
                }
                _ => quoted.push(c),
            }
        }
        word.text.push_str(&quoted);
        word.quoted.push(quoted);
    }

    /// Read the command substitution that `first` may open, and tell whether it did; a `cd` in
    /// it stays inside.
    fn substitution(
        &mut self,
        first: char,
        chars: &mut Peekable<Chars<'_>>,
        directory: &Directory,
    ) -> bool {
        let body = if first == '`' {
            let body = read_backticked(chars);
            // Within double quotes the shell takes this backslash away too.
            self.indirect.unreliable |= body.contains("\\\"");
            body
        } else if chars.next_if_eq(&'(').is_some() {
            let body = read_parenthesized(chars, &mut self.search_bytes_left);
            self.note_cut_case(&body);
            body
        } else {
            return false;
        };
        if first != '`' && is_arithmetic(&body, &mut self.search_bytes_left) {
            let body = &mut body.chars().peekable();
            self.expression(body, directory, None, true, &mut Word::default());
        } else if !self.substitutions_read {
            // A substitution runs, also inside an array literal.
            let outer = std::mem::replace(&mut self.in_array_literal, false);
            self.script(&body, directory.clone());
            self.in_array_literal = outer;
        }
        true
    }

    /// Record the command read so far and return the directories it leaves.
    fn command(&mut self, pending: &mut Pending, level: &mut Level) -> Outcome {
        let Pending {
            mut words,
            redirections,
            from,
            ..
        } = std::mem::take(pending);
        let substituted = from..self.commands.len();
        self.function_header(&mut words);
        self.indirect.unreliable |= level.count_cases(&words) && self.origin == Origin::Run;
        let current = &level.current;
        let looped = self.loop_boundary(&words, current);
        let outcome = self.effect(&mut words, current);
        // A here-document inside a substitution that a shell is given is a script after all.
        if runs_its_arguments(&words) {
            for command in self.commands.get_mut(substituted).into_iter().flatten() {
                command.origin = self.origin;
            }
        }
        let (directory, outcome) = match looped {
            Some((start, moved)) => (start, moved.unwrap_or(outcome)),
            None => (current.clone(), outcome),
        };
        let guess = match directory {
            Directory::Unknown => self.lost.clone(),
            Directory::Known(_) => None,
        };
        self.commands.push(SimpleCommand {
            words,
            redirections,
            directory,
            guess,
            origin: self.origin,
            array_literal: self.in_array_literal,
            pattern: false,
        });
        pending.from = self.commands.len();
        outcome
    }

    /// Open or close a loop at `words`, which run in `current`.
    ///
    /// The body is read once, which covers every pass only while each starts where the first
    /// one did. When the loop closes elsewhere, none of its commands has a known directory, nor
    /// has what follows it. Returns, for the end of a loop, where its own redirections are opened
    /// and, if the directory was lost, what it leaves behind.
    fn loop_boundary(
        &mut self,
        words: &[Word],
        current: &Directory,
    ) -> Option<(Directory, Option<Outcome>)> {
        let head = words.iter().find(|word| {
            !matches!(
                word.text.as_str(),
                "do" | "then" | "else" | "elif" | "{" | "!" | "time"
            )
        })?;
        match head.text.as_str() {
            "for" | "select" | "while" | "until" => {
                self.loops.push((current.clone(), self.commands.len()));
            }
            "done" => {
                let (start, from) = self.loops.pop()?;
                if current.is_within(&start) {
                    return Some((start, None));
                }
                self.commands
                    .iter_mut()
                    .skip(from)
                    .for_each(SimpleCommand::forget_directory);
                self.lost = Some(match current {
                    Directory::Known(_) => start.union(current),
                    Directory::Unknown => start.clone(),
                });
                return Some((start, Some((Directory::Unknown, Directory::Unknown))));
            }
            _ => {}
        }
        None
    }

    /// What the command of `words` leaves behind, reading the scripts that it runs.
    fn effect(&mut self, words: &mut Vec<Word>, current: &Directory) -> Outcome {
        if let Some(outcome) = self.evaluate(words, current) {
            return outcome;
        }
        if let Some(outcome) = self.change_directory(words, current) {
            return outcome;
        }
        let unchanged = || (current.clone(), current.clone());
        self.trap_action(words, current);
        let Some(at) = words.iter().position(|w| !is_command_prefix(&w.text)) else {
            return unchanged();
        };
        let Some((command, arguments)) = words.get_mut(at..).and_then(<[Word]>::split_first_mut)
        else {
            return unchanged();
        };
        // Only quotes and escapes put a break into a word, so a script is shorter than its word.
        if SHELLS.contains(&super::cmd_basename(&command.text)) {
            for argument in arguments {
                if argument.text.contains(is_word_break) {
                    let script = self.take_script(argument);
                    self.script(&script, current.clone());
                }
            }
        } else if command.text.contains(is_word_break) {
            // TODO(#7647): a quoted program path with blanks is read as a script, so its writes are missed.
            let script = self.take_script(command);
            if self.origin == Origin::Run && script.contains('/') {
                self.indirect.path_programs.push(script.clone());
            }
            self.script(&script, current.clone());
        }
        unchanged()
    }

    /// Take the text of `word`, which is read as a script of its own.
    fn take_script(&mut self, word: &mut Word) -> String {
        let word = std::mem::take(word);
        self.indirect.expanded_script |= word.expands && self.origin == Origin::Run;
        word.text
    }

    /// Read the arguments of `eval` as the one script that the shell joins them into, which it
    /// runs itself, so that a `cd` in it stays.
    fn evaluate(&mut self, words: &mut Vec<Word>, current: &Directory) -> Option<Outcome> {
        let at = words.iter().position(|word| {
            word.text == "eval" || !(word.text == "builtin" || is_command_prefix(&word.text))
        })?;
        if words.get(at)?.text != "eval" {
            return None;
        }
        let mut arguments = words.split_off(at + 1);
        if arguments.first().is_some_and(|word| word.text == "--") {
            arguments.remove(0);
        }
        if self.origin == Origin::Run {
            let expanded = arguments.iter().filter(|word| {
                word.expands && !matches!(word.text.as_str(), "{" | "}" | "[" | "[[")
            });
            self.indirect
                .expanded_eval
                .extend(expanded.map(|word| word.text.clone()));
        }
        let script: Vec<_> = arguments.iter().map(|word| word.text.as_str()).collect();
        let (succeeded, failed) = self.script(&script.join(" "), current.clone());
        Some(if words.iter().any(|word| word.text == "!") {
            let either = succeeded.union(&failed);
            (either.clone(), either)
        } else {
            (succeeded, failed)
        })
    }

    /// Read the action of a `trap` as a script, which the shell runs later.
    fn trap_action(&mut self, words: &mut [Word], current: &Directory) {
        let Some((command, arguments)) = shell_command_at(words)
            .and_then(|at| words.get_mut(at..))
            .and_then(<[Word]>::split_first_mut)
        else {
            return;
        };
        if command.text != "trap" {
            return;
        }
        let first = usize::from(arguments.first().is_some_and(|a| a.text == "--"));
        // An action stands before at least one signal; `-`, `-l` and `-p` run nothing.
        let Some([action, _, ..]) = arguments.get_mut(first..) else {
            return;
        };
        if action.text.is_empty() || action.text.starts_with('-') {
            return;
        }
        let script = self.take_script(action);
        let from = self.commands.len();
        let moved_before = std::mem::take(&mut self.moves.changes_directory);
        self.script(&script, current.clone());
        // An action that moves the shell does so when a function would: at a time the text
        // does not tell.
        self.moves.defines_function |= self.moves.changes_directory;
        self.moves.changes_directory |= moved_before;
        self.moves.trapped.push(from..self.commands.len());
    }

    /// The outcome of `words` when they change the directory of the shell that runs them.
    fn change_directory(&mut self, words: &mut Vec<Word>, current: &Directory) -> Option<Outcome> {
        let at = shell_command_at(words)?;
        // `command -v cd` only tells what `cd` is.
        let mut before = words.iter().take(at);
        if before.any(|word| word.text == "command")
            && before.any(|word| word.text.starts_with('-') && word.text.contains(['v', 'V']))
        {
            return None;
        }
        let (command, operands) = words.get(at..)?.split_first()?;
        let target = match command.text.as_str() {
            "cd" => self.cd_target(operands),
            "pushd" | "popd" => None,
            _ => return None,
        };
        self.moves.changes_directory |= self.origin == Origin::Run;
        let changed = self.charge(current.after_cd(target.as_deref()));
        let negated = words.iter().take(at).any(|word| word.text == "!");
        // The operands name directories and none of them is written.
        words.truncate(at + 1);
        Some(if negated {
            let either = changed.union(current);
            (either.clone(), either)
        } else {
            (changed, current.clone())
        })
    }

    /// The directory that `cd` with `arguments` names, if the text tells.
    fn cd_target(&self, arguments: &[Word]) -> Option<PathBuf> {
        let mut operands = arguments
            .iter()
            .skip_while(|a| matches!(a.text.as_str(), "-L" | "-P" | "-e" | "--"));
        let Some(operand) = operands.next() else {
            return self.home.map(Path::to_path_buf);
        };
        if operands.next().is_some() || operand.text.starts_with('-') {
            return None;
        }
        literal_path(&operand.text, operand.expands, operand.tilde, self.home)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Where each `rm` of `command` may run, from `/w` with home `/h`.
    fn rm_directories(command: &str) -> Vec<Directory> {
        simple_commands(command, Path::new("/w"), Some(Path::new("/h")))
            .commands
            .into_iter()
            .filter(|c| c.words.iter().any(|w| w.text == "rm"))
            .map(|c| c.directory)
            .collect()
    }

    fn known(directories: &[&str]) -> Directory {
        Directory::Known(directories.iter().map(|d| Rc::from(Path::new(d))).collect())
    }

    #[test]
    fn a_shift_in_arithmetic_opens_no_here_document() {
        for command in [
            "((n=1<<4)); cd sub\nrm f",
            "echo $((1<<4)); cd sub\nrm f",
            "x=$(echo $((1<<4))\necho); cd sub\nrm f",
            "((n<<=2)); cd sub\nrm f",
            "((n=1<<(2))); cd sub\n\nrm f",
        ] {
            assert_eq!(
                rm_directories(command),
                [known(&["/w/sub", "/w"])],
                "{command:?}"
            );
        }
    }

    #[test]
    fn nested_here_documents_are_read_once() {
        let mut command = "rm f".to_owned();
        for level in 0..16 {
            command = format!("cat <<X{level}\n$({command}\n)\nX{level}");
        }
        let walked = simple_commands(&command, Path::new("/w"), None);
        assert!(walked.commands.len() < 200, "{}", walked.commands.len());
        assert_eq!(rm_directories(&command).len(), 1);
    }

    #[test]
    fn unterminated_here_documents_are_searched_a_limited_amount() {
        let command = "cat <<x\n".repeat(10_000);
        assert!(simple_commands(&command, Path::new("/w"), None).skipped_script);
    }

    #[test]
    fn commands_share_their_directories() {
        let directories = rm_directories("cd sub; rm a; ls; rm b");
        let [Directory::Known(first), Directory::Known(second)] = &directories[..] else {
            unreachable!("both directories are known: {directories:?}");
        };
        assert!(Rc::ptr_eq(first, second));
    }

    #[test]
    fn a_directory_longer_than_a_path_may_be_is_unknown() {
        let command = format!("cd {} && rm f", "a".repeat(MAX_PATH_BYTES));
        assert_eq!(rm_directories(&command), [Directory::Unknown]);
    }

    #[test]
    fn directories_past_the_total_limit_are_unknown() {
        let long = "a".repeat(MAX_PATH_BYTES / 2);
        let pair = format!("cd /{long} && rm f && cd /b && rm f\n");
        let command = pair.repeat(2 * MAX_DIRECTORY_BYTES / long.len());
        assert_eq!(rm_directories(&command).last(), Some(&Directory::Unknown));
    }

    #[test]
    fn cd_moves_the_commands_that_follow_it() {
        let cases: &[(&str, &[&str])] = &[
            ("rm f", &["/w"]),
            ("cd sub && rm f", &["/w/sub"]),
            ("cd sub &&\nrm f", &["/w/sub"]),
            ("cd sub; rm f", &["/w/sub", "/w"]),
            ("cd sub\nrm f", &["/w/sub", "/w"]),
            ("cd sub || rm f", &["/w"]),
            ("cd sub && false || rm f", &["/w", "/w/sub"]),
            ("! cd sub && rm f", &["/w/sub", "/w"]),
            ("cd a && cd ../b && rm f", &["/w/b"]),
            ("cd /abs && rm f", &["/abs"]),
            ("cd \"$X\"; cd /abs && rm f", &["/abs"]),
            ("cd && rm f", &["/h"]),
            ("cd -P -- sub && rm f", &["/w/sub"]),
            ("cd ~/d && rm f", &["/h/d"]),
            ("cd '~' && rm f", &["/w/~"]),
            ("{ cd sub && rm f; }", &["/w/sub"]),
            ("builtin cd sub && rm f", &["/w/sub"]),
            ("command -p cd sub && rm f", &["/w/sub"]),
            ("eval 'cd sub' && rm f", &["/w/sub"]),
            ("eval cd sub && rm f", &["/w/sub"]),
            ("cd sub > log && rm f", &["/w/sub"]),
            ("(cd sub && rm f)", &["/w/sub"]),
            ("sh -c 'cd sub && rm f'", &["/w/sub"]),
            ("cd sub && echo \"$(rm f)\"", &["/w/sub"]),
            ("bash <<EOF\ncd sub && rm f\nEOF", &["/w/sub"]),
            ("# don't\ncd sub && rm f", &["/w/sub"]),
            ("case x in x) cd sub;; esac; rm f", &["/w/sub", "/w"]),
        ];
        for (command, expected) in cases {
            assert_eq!(rm_directories(command), [known(expected)], "{command:?}");
        }
    }

    #[test]
    fn cd_in_a_subshell_does_not_leak() {
        for command in [
            "(cd sub) && rm f",
            "cd sub | cat; rm f",
            "true | cd sub && rm f",
            "cd sub & rm f",
            "sh -c 'cd sub'; rm f",
            "sudo cd sub && rm f",
            "command -v cd && rm f",
            "command -V cd sub; rm f",
            "! command -pv cd && rm f",
            "echo $(cd sub) `cd sub` && rm f",
            "diff <(cd sub && ls) x && rm f",
            "cat > s <<'EOF'\ncd \"$D\"\nEOF\nrm f",
            "cat <<-EOF\n\tcd sub\n\tEOF\nrm f",
        ] {
            assert_eq!(rm_directories(command), [known(&["/w"])], "{command:?}");
        }
    }

    #[test]
    fn quotes_in_text_that_is_not_parsed_do_not_hide_what_follows() {
        for command in [
            "git commit -m \"$(cat <<'EOF'\nfix: don't crash)\nEOF\n)\" && echo \"a b\" && rm f",
            "x=$(ls # don't\n) && echo \"a b\" && rm f",
        ] {
            assert_eq!(rm_directories(command), [known(&["/w"])], "{command:?}");
        }
    }

    /// #7529: a `\'` does not end a `$'...'` string.
    #[test]
    fn ansi_c_quotes_do_not_hide_what_follows() {
        for command in [
            r"echo $'it\'s'; cd sub; rm f",
            r"x=$(echo $'it\'s)'); cd sub; rm f",
            r"echo $'\x27'; cd sub; rm f",
            r"echo $$'a\'; cd sub; rm f",
            r"x=$(echo $$'a\'); cd sub; rm f",
            "cd $'sub'; rm f",
        ] {
            assert_eq!(
                rm_directories(command),
                [known(&["/w/sub", "/w"])],
                "{command:?}"
            );
        }
    }

    /// #7530: a body that ends elsewhere than it started runs in unknown directories.
    #[test]
    fn a_loop_that_changes_directory_has_no_known_directory() {
        for command in [
            "for i in 1 2; do rm -f f; cd sub; done",
            "while true; do rm f; cd ..; done",
            "until false\ndo\n rm f\n cd sub\ndone",
            "for i in 1 2; do for j in 1; do rm f; done; cd sub; done",
            "for i in 1 2; do cd sub && true; done; rm f",
            "x=$(for i in 1 2; do rm f; cd sub; done)",
        ] {
            assert_eq!(rm_directories(command), [Directory::Unknown], "{command:?}");
        }
    }

    #[test]
    fn a_loop_that_stays_where_it_started_keeps_its_directory() {
        for command in [
            "for i in 1 2; do rm f; done",
            "for i in 1 2; do (cd sub && make); rm f; done",
            "for i in 1 2; do x=$(cd sub); rm f; done",
            "while read x; do rm f; done < input",
            "echo for; cat done; rm f",
        ] {
            assert_eq!(rm_directories(command), [known(&["/w"])], "{command:?}");
        }
    }

    /// #7530: a function runs where it is called, not where it is defined.
    #[test]
    fn a_function_in_a_command_that_changes_directory_has_no_known_directory() {
        for command in [
            "function g { rm f; }; cd sub; g",
            "g() { rm f; }; cd sub; g",
            "g ( ) { rm f; }\ncd sub && g",
            "g() { cd sub; }; g; rm f",
            "function g { cd sub; }; g; rm f",
            "cleanup() { rm f; }; trap cleanup EXIT; cd sub",
        ] {
            assert_eq!(rm_directories(command), [Directory::Unknown], "{command:?}");
        }
        for command in [
            "g() { rm f; }; g",
            "a=(); cd sub && rm f",
            "cat <<'EOF' >x.py\nmain()\nEOF\ncd sub && rm f",
        ] {
            assert_ne!(rm_directories(command), [Directory::Unknown], "{command:?}");
        }
    }

    /// #7565: a trap action runs wherever the shell is then; what is outside it loses its
    /// directory only when the action moves the shell.
    #[test]
    fn a_trap_action_takes_the_directory_of_the_rest_only_when_it_moves_the_shell() {
        for command in [
            "trap 'echo done' EXIT; cd sub && rm f",
            "cd sub && trap 'echo done' EXIT && rm f",
        ] {
            assert_eq!(rm_directories(command), [known(&["/w/sub"])], "{command:?}");
        }
        assert_eq!(
            rm_directories("trap 'rm t' EXIT; cd sub && rm f"),
            [Directory::Unknown, known(&["/w/sub"])]
        );
        for command in [
            "trap 'cd sub' DEBUG; rm f",
            "trap 'cd sub' DEBUG; trap 'echo' EXIT; rm f",
            "trap 'rm f' EXIT; cd sub",
        ] {
            assert_eq!(rm_directories(command), [Directory::Unknown], "{command:?}");
        }
    }

    #[test]
    fn a_directory_the_text_does_not_tell_is_unknown() {
        for command in [
            "cd \"$X\" && rm f",
            "cd $(pwd)/sub && rm f",
            "cd `pwd` && rm f",
            "cd - && rm f",
            "cd ~bob && rm f",
            "cd su* && rm f",
            "cd a b; rm f",
            "pushd sub && rm f",
            "popd; rm f",
            "cd a; cd b; cd c; cd d; rm f",
        ] {
            assert_eq!(rm_directories(command), [Directory::Unknown], "{command:?}");
        }
    }

    /// The targets of the redirections that `command` writes.
    fn written_redirections(command: &str) -> Vec<String> {
        simple_commands(command, Path::new("/w"), None)
            .commands
            .into_iter()
            .flat_map(|c| c.redirections)
            .filter(|r| r.writes)
            .map(|r| r.target.text)
            .collect()
    }

    #[test]
    fn a_comparison_is_no_redirection() {
        for command in [
            "[[ a > b ]] && true",
            "[[ -n x && ( a < b ) ]]",
            "if [[ a > b ]]; then true; fi",
            "! [[ a > b ]]",
            "(( a > b )) || true",
            "while (( i > 0 )); do true; done",
            "for ((i=9; i>0; i--)); do true; done",
            "echo $((a > b)) $[2>1]",
            "echo $(( (a) > (b) ))",
            "echo ${x:->} ${x:-a>b} ${x:-${y:->}}",
            "x=$(( 1 > 0 ))",
        ] {
            assert!(
                written_redirections(command).is_empty(),
                "{command:?}: {:?}",
                written_redirections(command)
            );
        }
    }

    #[test]
    fn a_redirection_around_or_inside_a_comparison_is_read() {
        for command in [
            "[[ a > b ]] >f",
            "[[ a > b ]] && echo x >f",
            "[[ $(echo >f) > b ]]",
            "[[ -n <(echo >f) ]]",
            "(( 1 > 0 )) >f",
            "(( $(echo >f; echo 1) > 0 ))",
            "echo $((1 > 0)) >f",
            "echo $(( $(echo >f; echo 1) > 0 ))",
            "echo ${x:-$(echo >f)}",
            "echo ${x:-<(echo >f)}",
            "echo ${x} >f",
            "((echo >f) && true)",
            "echo $((echo >f) )",
            "echo [[ >f",
            "command [[ a >f",
        ] {
            assert_eq!(written_redirections(command), ["f"], "{command:?}");
        }
    }

    /// Nothing quoted inside an expression hides what follows it.
    #[test]
    fn quoting_inside_an_expression_ends_where_bash_ends_it() {
        let forms = [
            "'a'",
            "'}'",
            "']'",
            "')'",
            r#""a""#,
            r#""a\"b""#,
            r#""}""#,
            r"$'a'",
            r"$'\''",
            r"$'\n'",
            r"\'",
            r#"\""#,
            r"$$'a\'",
            r#"$"a""#,
            "`echo`",
            "$(echo ')')",
        ];
        for form in forms {
            for construct in [
                format!("echo ${{x:-{form}}}"),
                format!("echo ${{n//{form}/_}}"),
                format!("echo ${{x:-${{y:-{form}}}}}"),
                format!("x=$(echo ${{x:-{form}}})"),
                format!("echo $[ {form} ]"),
                format!("echo $(( {form} ))"),
                format!("(( {form} ))"),
                format!("[[ x == {form} ]]"),
            ] {
                let command = format!("{construct}; rm f >g");
                assert_eq!(written_redirections(&command), ["g"], "{command:?}");
                assert_eq!(rm_directories(&command).len(), 1, "{command:?}");
            }
        }
    }

    /// Single quotes keep a substitution from running, except in arithmetic.
    #[test]
    fn a_quoted_substitution_is_read_where_bash_runs_it() {
        for command in [
            "echo $(( '$(echo >f)' ))",
            r"echo $(( $'$(echo >f)' ))",
            "echo $(( ${x:-'$(echo >f)'} ))",
            "(( '$(echo >f)' ))",
            "echo $[ '$(echo >f)' ]",
            r#"echo "${x:-'$(echo >f)'}""#,
            r#"echo ${x:-"$(echo >f)"}"#,
        ] {
            assert_eq!(written_redirections(command), ["f"], "{command:?}");
        }
        for command in [
            "echo ${x:-'$(echo >f)'}",
            r"echo ${x:-$'$(echo >f)'}",
            "echo ${x//'$(echo >f)'/_}",
            "[[ '$(echo >f)' ]]",
        ] {
            assert!(written_redirections(command).is_empty(), "{command:?}");
        }
    }
}
