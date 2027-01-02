// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Holdout for #7619: further spellings for `command_names`.

use proptest::prelude::*;
use zeph_tools::command_names;

#[test]
fn command_names_further_spellings_name_rm() {
    for text in [
        "function f { rm y; }; f",
        "for i in 1; do rm y; done",
        "trap 'rm y' EXIT",
        "env -S 'rm y'",
        "\\rm y",
        "'rm' y",
        "find . -execdir rm {} \\;",
        "eval rm y",
        "command rm y",
        "coproc rm y",
        "sudo -u bob sudo -u eve bash -c 'rm y'",
    ] {
        let found = command_names(text);
        assert!(
            found.names.iter().any(|n| n == "rm"),
            "{text:?}: {:?}",
            found.names
        );
    }
}

#[test]
fn command_names_further_hidden_programs_are_incomplete() {
    for text in [
        "ksh -c 'rm y'",
        "tcsh script",
        "BASH -c 'rm y'",
        "bash",
        "bash -O extglob",
    ] {
        assert!(!command_names(text).complete, "{text:?}");
    }
}

proptest! {
    #[test]
    fn command_names_never_panics_and_returns_lowercase(text in "\\PC{0,200}") {
        for name in command_names(&text).names {
            prop_assert_eq!(name.to_lowercase(), name);
        }
    }
}
