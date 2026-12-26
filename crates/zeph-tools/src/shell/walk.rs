// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Splits a command into the simple commands it runs and follows `cd` through them.
//!
//! This is a text heuristic for the transactional snapshot, not a shell. It answers one
//! question: which directories may the operands of each command be resolved against, or can
//! that not be told at all.

use std::iter::Peekable;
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

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash"];

/// Shell keywords and wrappers that may stand before a command name, besides
/// [`super::TRANSPARENT_PREFIXES`].
const SHELL_PREFIXES: &[&str] = &[
    "!", "{", "do", "elif", "else", "eval", "if", "sudo", "then", "timeout", "until", "while",
];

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

    fn union(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Known(a), Self::Known(b)) if a == b => self.clone(),
            (Self::Known(a), Self::Known(b)) => Self::known(a.iter().chain(b.iter()).cloned()),
            _ => Self::Unknown,
        }
    }

    /// Where a `cd` to `target` leads from here; `None` is a target that cannot be told.
    fn after_cd(&self, target: Option<&Path>) -> Self {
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
    expands: bool,
    /// Starts with an unquoted `~`.
    tilde: bool,
}

/// A redirection of a command.
#[derive(Debug)]
pub(super) struct Redirection {
    pub target: Word,
    /// Whether the target is a file that the redirection writes.
    pub writes: bool,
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
    pub origin: Origin,
}

/// What was read of a command.
pub(super) struct Walked {
    pub commands: Vec<SimpleCommand>,
    /// A part was nested too deeply, or cost too much, to be read as the shell would.
    pub skipped_script: bool,
}

fn names_a_shell(word: &Word) -> bool {
    SHELLS.contains(&super::cmd_basename(&word.text)) || word.text == "/dev/stdin"
}

/// Whether the command of `words` may run what it is given as a script.
fn runs_its_arguments(words: &[Word]) -> bool {
    let command = words.iter().find(|word| !is_command_prefix(&word.text));
    command.is_some_and(|word| matches!(word.text.as_str(), "source" | "."))
        || words
            .iter()
            .any(|word| word.text == "eval" || names_a_shell(word))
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
    };
    walker.script(
        &command.replace("\\\n", ""),
        Directory::Known(Rc::from([Rc::from(cwd)])),
    );
    Walked {
        commands: walker.commands,
        skipped_script: walker.skipped_script || walker.search_bytes_left == 0,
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
                while let Some(quoted) = chars.next() {
                    body.push(quoted);
                    if quoted == c {
                        break;
                    }
                    if quoted == '\\' && c == '"' {
                        body.extend(chars.next());
                    }
                }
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
        let written: String =
            std::iter::from_fn(|| chars.next_if(|&n| !is_word_break(n))).collect();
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
}

impl Level {
    fn new(start: Directory) -> Self {
        Self {
            list_start: start.clone(),
            current: start,
            outcome: None,
            join: None,
            piped: false,
        }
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
    /// Commands recorded from this index on were read from substitutions of this one.
    from: usize,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.words.is_empty() && self.redirections.is_empty() && !self.subshell
    }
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
        let mut level = Level::new(start);
        let mut outer = Vec::new();
        let mut pending = Pending {
            from: self.commands.len(),
            ..Pending::default()
        };
        // Each with the directories it is read in.
        let mut heredocs: Vec<(Heredoc, Directory)> = Vec::new();
        let mut line_start = self.commands.len();
        let mut chars = script.chars().peekable();
        while let Some(&c) = chars.peek() {
            match c {
                '#' => while chars.next_if(|&n| n != '\n').is_some() {},
                ';' | '\n' => {
                    chars.next();
                    let ends_in_pipe = pending.is_empty() && level.piped;
                    // A line may break after an operator, which leaves nothing to end here.
                    if !pending.is_empty() {
                        let last = self.command(&mut pending, &level.current);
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
                    if chars.next_if_eq(&'&').is_some() {
                        let last = self.command(&mut pending, &level.current);
                        level.join(last, Join::And);
                    } else if chars.peek() != Some(&'>') {
                        let last = self.command(&mut pending, &level.current);
                        level.background(last);
                    }
                }
                '|' => {
                    chars.next();
                    let or = chars.next_if_eq(&'|').is_some();
                    let last = self.command(&mut pending, &level.current);
                    if or {
                        level.join(last, Join::Or);
                    } else {
                        chars.next_if_eq(&'&');
                        level.piped = true;
                    }
                }
                '(' => {
                    chars.next();
                    if !pending.is_empty() {
                        self.command(&mut pending, &level.current);
                    }
                    let inner = Level::new(level.current.clone());
                    outer.push(std::mem::replace(&mut level, inner));
                }
                ')' => {
                    chars.next();
                    if !pending.is_empty() {
                        self.command(&mut pending, &level.current);
                    }
                    // A `case` pattern closes a parenthesis that was never opened.
                    if let Some(parent) = outer.pop() {
                        level = parent;
                        pending.subshell = true;
                    }
                }
                '<' | '>' => {
                    chars.next();
                    self.redirection(c, &mut chars, &level.current, &mut pending, &mut heredocs);
                }
                c if c.is_whitespace() => {
                    chars.next();
                }
                _ => {
                    let word = self.word(&mut chars, &level.current);
                    // `2>file`: the number belongs to the redirection.
                    let is_descriptor = word.text.bytes().all(|b| b.is_ascii_digit())
                        && word.quoted.is_empty()
                        && matches!(chars.peek(), Some('<' | '>'));
                    if !is_descriptor {
                        pending.words.push(word);
                    }
                }
            }
        }
        let end = if pending.is_empty() {
            level
                .outcome
                .unwrap_or_else(|| (level.current.clone(), level.current))
        } else {
            let last = self.command(&mut pending, &level.current);
            level.close_pipeline(last)
        };
        self.depth -= 1;
        end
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
                    '$' | '`' => self.substitution(c, &mut chars, &directory),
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
        let skip_blanks = |chars: &mut Peekable<Chars<'_>>| {
            while chars.next_if(|&n| n == ' ' || n == '\t').is_some() {}
        };
        if first == '<' && chars.next_if_eq(&'<').is_some() {
            if chars.next_if_eq(&'<').is_some() {
                skip_blanks(chars);
                pending.redirections.push(Redirection {
                    target: self.word(chars, directory),
                    writes: false,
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
            self.script(&body, directory.clone());
            return;
        }
        let target = self.word(chars, directory);
        let writes = writes && is_redirection_file(&target.text, after_ampersand);
        pending.redirections.push(Redirection { target, writes });
    }

    fn word(&mut self, chars: &mut Peekable<Chars<'_>>, directory: &Directory) -> Word {
        let mut word = Word {
            tilde: chars.peek() == Some(&'~'),
            ..Word::default()
        };
        while let Some(c) = chars.next_if(|&c| !is_word_break(c)) {
            match c {
                '\\' => word.text.extend(chars.next()),
                '\'' => {
                    let quoted = read_quoted(chars, c);
                    word.text.push_str(&quoted);
                    word.quoted.push(quoted);
                }
                '"' => self.double_quoted(chars, directory, &mut word),
                '$' | '`' => {
                    word.expands = true;
                    word.text.push('$');
                    self.substitution(c, chars, directory);
                }
                '*' | '?' | '[' | '{' => {
                    word.expands = true;
                    word.text.push(c);
                }
                _ => word.text.push(c),
            }
        }
        word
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
                    word.expands = true;
                    quoted.push('$');
                    self.substitution(c, chars, directory);
                }
                _ => quoted.push(c),
            }
        }
        word.text.push_str(&quoted);
        word.quoted.push(quoted);
    }

    /// Read the command substitution that `first` may open; a `cd` in it stays inside.
    fn substitution(
        &mut self,
        first: char,
        chars: &mut Peekable<Chars<'_>>,
        directory: &Directory,
    ) {
        let body = if first == '`' {
            read_quoted(chars, first)
        } else if chars.next_if_eq(&'(').is_some() {
            read_parenthesized(chars, &mut self.search_bytes_left)
        } else {
            return;
        };
        if !self.substitutions_read {
            self.script(&body, directory.clone());
        }
    }

    /// Record the command read so far and return the directories it leaves.
    fn command(&mut self, pending: &mut Pending, current: &Directory) -> Outcome {
        let Pending {
            mut words,
            redirections,
            from,
            ..
        } = std::mem::take(pending);
        let substituted = from..self.commands.len();
        let outcome = self.effect(&mut words, current);
        // A here-document inside a substitution that a shell is given is a script after all.
        if runs_its_arguments(&words) {
            for command in self.commands.get_mut(substituted).into_iter().flatten() {
                command.origin = self.origin;
            }
        }
        self.commands.push(SimpleCommand {
            words,
            redirections,
            directory: current.clone(),
            origin: self.origin,
        });
        pending.from = self.commands.len();
        outcome
    }

    /// What the command of `words` leaves behind, reading the scripts that it runs.
    fn effect(&mut self, words: &mut Vec<Word>, current: &Directory) -> Outcome {
        if let Some(outcome) = self.change_directory(words, current) {
            return outcome;
        }
        let unchanged = || (current.clone(), current.clone());
        let Some(at) = words.iter().position(|w| !is_command_prefix(&w.text)) else {
            return unchanged();
        };
        let (prefix, rest) = words.split_at_mut(at);
        let Some((command, arguments)) = rest.split_first_mut() else {
            return unchanged();
        };
        // Only quotes and escapes put a break into a word, so a script is shorter than its word.
        if SHELLS.contains(&super::cmd_basename(&command.text)) {
            for argument in arguments {
                if argument.text.contains(is_word_break) {
                    let script = std::mem::take(argument).text;
                    self.script(&script, current.clone());
                }
            }
        } else if command.text.contains(is_word_break) {
            let evaluated = prefix.iter().any(|word| word.text == "eval");
            let script = std::mem::take(command).text;
            let (succeeded, failed) = self.script(&script, current.clone());
            // `eval` runs in the current shell, so a `cd` in it stays.
            if evaluated {
                return (succeeded, failed);
            }
        }
        unchanged()
    }

    /// The outcome of `words` when they change the directory of the shell that runs them.
    fn change_directory(&mut self, words: &mut Vec<Word>, current: &Directory) -> Option<Outcome> {
        let at = words.iter().position(|word| {
            let text = word.text.as_str();
            !(IN_SHELL_PREFIXES.contains(&text) || text.starts_with('-') || text.contains('='))
        })?;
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
        if operands.next().is_some() || operand.expands || operand.text.starts_with('-') {
            return None;
        }
        if !operand.tilde {
            return Some(PathBuf::from(&operand.text));
        }
        let rest = operand.text.strip_prefix('~')?;
        // `~name` is the home of another user.
        if !(rest.is_empty() || rest.starts_with('/')) {
            return None;
        }
        Some(self.home?.join(rest.trim_start_matches('/')))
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
}
