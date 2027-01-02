// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7621 (`eval` arguments) and #7623 (unnamed rewrites of the run
//! directory).
#![cfg(unix)]

mod rollback_common;

use rollback_common::{assert_covered, assert_refused, assert_restored_or_refused, assert_silent};

#[tokio::test]
async fn execute_eval_with_split_redirection_keeps_the_file() {
    for command in [
        "eval echo x \\> f; exit 2",
        "eval echo x '>' f; exit 2",
        "eval \"echo x >\" f; exit 2",
    ] {
        assert_restored_or_refused(command).await;
    }
}

#[tokio::test]
async fn execute_eval_with_an_expanded_argument_is_not_silently_uncovered() {
    for command in [
        "X='>'; eval echo x \"$X\" f",
        "eval \"$(printf 'echo x > f')\"",
    ] {
        assert_refused(command).await;
        assert_covered(command).await;
    }
}

#[tokio::test]
async fn execute_git_rewrites_of_the_work_tree_are_refused_when_a_snapshot_is_required() {
    for command in [
        "git reset --hard -q",
        "git reset --merge",
        "git reset --keep HEAD",
        "git -C . reset --hard",
        "git stash",
        "git stash push",
        "git stash pop",
        "git checkout -f",
        "git checkout --force main",
    ] {
        assert_refused(command).await;
    }
    for command in ["git stash list", "git stash show", "git switch main"] {
        assert_silent(command).await;
    }
}

#[tokio::test]
async fn execute_archive_extraction_into_the_run_directory_is_refused() {
    for command in [
        "tar -xf a.tar",
        "tar xf a.tar",
        "tar --extract -f a.tar",
        "unzip a.zip",
    ] {
        assert_refused(command).await;
    }
    for command in ["tar -tf a.tar", "tar -xOf a.tar", "unzip -l a.zip"] {
        assert_silent(command).await;
    }
}

#[tokio::test]
async fn execute_clean_of_the_run_directory_is_refused() {
    for command in ["cargo clean", "make clean"] {
        assert_refused(command).await;
    }
    for command in ["cargo clean --dry-run", "make -n clean"] {
        assert_silent(command).await;
    }
}
