// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7621 and #7623: further spellings.
#![cfg(unix)]

mod rollback_common;

use rollback_common::{assert_covered, assert_refused, assert_restored_or_refused, assert_silent};

#[tokio::test]
async fn execute_eval_with_several_split_words_keeps_the_file() {
    for command in [
        "eval 'echo x' '>' f; exit 2",
        "eval rm '-f' f; exit 2",
        "command eval echo x \\> f; exit 2",
    ] {
        assert_restored_or_refused(command).await;
    }
}

#[tokio::test]
async fn execute_further_unnamed_rewrites_are_refused() {
    for command in [
        "git stash apply",
        "git stash branch topic",
        "git --work-tree=. reset --hard",
        "tar --get -f a.tar",
        "cargo +nightly clean",
        "gmake clean",
        "echo a; git reset --hard",
    ] {
        assert_refused(command).await;
    }
    for command in [
        "git stash drop",
        "git stash clear",
        "git stash create",
        "git reset --soft HEAD",
        "unzip -t a.zip",
        "unzip -p a.zip",
        "mkdir d && make -C d clean",
        "mkdir d && tar -xf a.tar -C d",
        "mkdir d && unzip a.zip -d d",
    ] {
        assert_silent(command).await;
    }
}

#[tokio::test]
async fn execute_unnamed_rewrites_are_reported_without_a_required_snapshot() {
    for command in ["git reset --hard; true", "X=f; eval echo x '>' \"$X\""] {
        assert_covered(command).await;
    }
}
