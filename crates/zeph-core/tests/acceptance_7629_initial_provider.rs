// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance tests for #7629: `PendingModelSwitch::Initial` returns the agent to the provider it
//! had before the first swap of any kind.

#![recursion_limit = "256"]

mod initial_provider_common;

use initial_provider_common::{Step, answers_of, auto, model};

#[tokio::test]
async fn initial_after_a_provider_command_restores_the_initial_provider() {
    let answers = answers_of(vec![
        Step::say("/provider beta"),
        Step::say("one"),
        auto(),
        Step::say("two"),
    ])
    .await;
    assert_eq!(answers, ["beta", "initial"]);
}

#[tokio::test]
async fn initial_after_a_provider_command_and_a_model_restores_the_initial_provider() {
    let answers = answers_of(vec![
        Step::say("/provider beta"),
        model("selected"),
        Step::say("one"),
        auto(),
        Step::say("two"),
    ])
    .await;
    assert_eq!(answers, ["selected", "initial"]);
}

#[tokio::test]
async fn initial_restores_the_initial_provider_after_every_later_selection() {
    let answers = answers_of(vec![
        model("a"),
        Step::say("one"),
        auto(),
        Step::say("two"),
        model("b"),
        Step::say("three"),
        auto(),
        Step::say("four"),
    ])
    .await;
    assert_eq!(answers, ["a", "initial", "b", "initial"]);
}
