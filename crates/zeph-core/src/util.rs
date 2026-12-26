// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Small helpers shared across the crate.

use regex::Regex;

/// The last `n` items of `items`, or all of them when it holds fewer.
pub(crate) fn last_n<T>(items: &[T], n: usize) -> &[T] {
    items.split_at(items.len().saturating_sub(n)).1
}

/// Compiles a pattern that is written in the source.
///
/// # Panics
///
/// Panics when the pattern is not a valid regular expression.
#[expect(
    clippy::expect_used,
    reason = "every caller passes a literal pattern that its module's tests compile"
)]
pub(crate) fn literal_regex(pattern: &'static str) -> Regex {
    Regex::new(pattern).expect("literal regex pattern is valid")
}
