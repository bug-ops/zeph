// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Terminal output for interactive sessions that outlives the terminal.
//!
//! `print!` and `eprint!` panic when the write fails, which happens once the terminal is closed,
//! and release builds abort on a panic, so a session would end without releasing what it
//! started. These functions ignore a failed write.

use std::fmt::Arguments;
use std::io::Write as _;

/// Writes to stdout like `print!`.
///
/// # Examples
///
/// ```
/// zeph_channels::console::out(format_args!("{}", "partial "));
/// ```
pub fn out(message: Arguments<'_>) {
    let _ = std::io::stdout().write_fmt(message);
}

/// Writes a line to stdout like `println!`.
///
/// # Examples
///
/// ```
/// zeph_channels::console::out_line(format_args!("Zeph: {}", "ready"));
/// ```
pub fn out_line(message: Arguments<'_>) {
    let _ = writeln!(std::io::stdout(), "{message}");
}

/// Writes a line to stderr like `eprintln!`.
///
/// # Examples
///
/// ```
/// zeph_channels::console::err_line(format_args!("[status] {}", "indexing"));
/// ```
pub fn err_line(message: Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "{message}");
}
