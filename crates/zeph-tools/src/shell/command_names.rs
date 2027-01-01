// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Lists the programs that a shell text may run, so deny rules can be matched against all of
//! them and not only against the first word.

/// The programs a shell text may run, as far as the text tells.
///
/// # Examples
///
/// ```no_run
/// let found = zeph_tools::command_names("git status && curl x");
/// assert!(found.complete);
/// assert!(found.names.iter().any(|name| name == "curl"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandNames {
    /// Lowercase basenames of the programs; may hold extra words, never fewer.
    pub names: Vec<String>,
    /// `false` when the text does not tell every program it runs.
    pub complete: bool,
}

/// Reads which programs `text` may run, including those behind wrappers and inside scripts.
///
/// What a script file, an alias, a function from a startup file, or another interpreter runs
/// is not seen.
///
/// # Examples
///
/// ```no_run
/// let found = zeph_tools::command_names("sudo -u bob rm y");
/// assert!(found.names.iter().any(|name| name == "rm"));
/// ```
#[must_use]
pub fn command_names(text: &str) -> CommandNames {
    todo!("#7619: list the programs run by {text:?}")
}
