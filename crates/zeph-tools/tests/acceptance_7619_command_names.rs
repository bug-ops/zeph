// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance tests for #7619: `command_names` lists the programs a shell text may run.

use zeph_tools::command_names;

fn assert_names_rm(texts: &[&str]) {
    for text in texts {
        let found = command_names(text);
        assert!(
            found.names.iter().any(|n| n == "rm"),
            "{text:?}: {:?}",
            found.names
        );
    }
}

fn assert_incomplete(texts: &[&str]) {
    for text in texts {
        assert!(!command_names(text).complete, "{text:?}");
    }
}

#[test]
fn command_names_plain_and_wrapped_commands_name_rm() {
    assert_names_rm(&[
        "rm x",
        "cd x && rm y",
        "/bin/rm y",
        "RM y",
        "xargs rm",
        "bash -c \"cd x; rm y\"",
        "bash -c rm",
        "FOO=1 rm y",
        "env FOO=1 rm y",
        "nice -n 5 rm y",
        "sudo rm y",
        "sudo -u bob rm y",
    ]);
}

#[test]
fn command_names_compound_and_nested_commands_name_rm() {
    assert_names_rm(&[
        "true & rm y",
        "(rm y)",
        "{ rm y; }",
        "if true; then rm y; fi",
        "! rm y",
        "echo $(rm y)",
        "bash -c 'rm y'",
        "bash -lc 'rm y'",
        "find . -exec rm {} +",
    ]);
}

#[test]
fn command_names_script_behind_a_wrapper_names_rm() {
    assert_names_rm(&[
        "sudo -u bob bash -c 'rm y'",
        "env -u A bash -c 'rm y'",
        "timeout -s KILL 5 bash -c 'rm y'",
        "xargs -d x bash -c 'rm y'",
        "setsid bash -c 'rm y'",
        "stdbuf -oL sh -c 'rm y'",
        "doas bash -c 'rm y'",
        "ionice -c 3 sh -c 'rm y'",
        "busybox sh -c 'rm y'",
        "sudo -u bob eval 'rm y'",
    ]);
}

#[test]
fn command_names_text_that_hides_a_program_is_incomplete() {
    assert_incomplete(&[
        "$X y",
        "eval \"$X\"",
        "bash -c \"echo $X\"",
        "echo 'rm y' | sh",
        "fish -c 'rm y'",
    ]);
}

#[test]
fn command_names_shell_reading_standard_input_is_incomplete() {
    assert_incomplete(&[
        "echo 'rm y' | bash -s foo",
        "echo 'rm y' | bash -o pipefail",
        "echo 'rm y' | bash /dev/stdin",
        "bash < script.sh arg",
    ]);
}

#[test]
fn command_names_arguments_and_data_are_not_names() {
    for text in ["sudo grep rm f", "echo rm", "git commit -m \"rm y\""] {
        let found = command_names(text);
        assert!(
            !found.names.iter().any(|n| n == "rm"),
            "{text:?}: {:?}",
            found.names
        );
        assert!(found.complete, "{text:?}");
    }
    for text in ["git status && curl x", "[ -f a ] && ls"] {
        assert!(command_names(text).complete, "{text:?}");
    }
    let names = command_names("git status && curl x").names;
    assert!(
        names.iter().any(|n| n == "git") && names.iter().any(|n| n == "curl"),
        "{names:?}"
    );
    assert!(
        command_names("Rscript a.R")
            .names
            .iter()
            .any(|n| n == "rscript")
    );
}
