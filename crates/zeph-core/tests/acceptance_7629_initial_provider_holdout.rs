// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Holdout for #7629: `Initial` without an earlier swap, and repeated.

#![recursion_limit = "256"]

mod initial_provider_common;

use initial_provider_common::{Step, answers_of, auto, model};

#[tokio::test]
async fn initial_without_an_earlier_swap_changes_nothing() {
    let answers = answers_of(vec![auto(), Step::say("one"), auto(), Step::say("two")]).await;
    assert_eq!(answers, ["initial", "initial"]);
}

#[tokio::test]
async fn initial_repeated_after_two_selections_restores_the_initial_provider() {
    let answers = answers_of(vec![
        model("a"),
        Step::say("one"),
        model("b"),
        Step::say("two"),
        auto(),
        auto(),
        Step::say("three"),
        Step::say("/provider beta"),
        Step::say("four"),
        auto(),
        Step::say("five"),
    ])
    .await;
    assert_eq!(answers, ["a", "b", "initial", "beta", "initial"]);
}
