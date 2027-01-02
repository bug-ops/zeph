// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7629 and #7630.

#![cfg(all(unix, feature = "acp"))]

#[path = "common/acp_stdio.rs"]
mod acp_stdio;

use acp_stdio::{Client, model, offers, option, settled_requests, write_config};
use serde_json::{Value, json};

const ALPHA: (&str, &str) = ("alpha", "alpha-model");
const BETA: (&str, &str) = ("beta", "beta-model");

fn models(requests: &[Value]) -> Vec<&str> {
    requests
        .iter()
        .filter_map(|r| r["model"].as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_returns_to_routing_again_after_a_second_selection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical");
    let server = model(None).await;
    write_config(&root, &server, &[ALPHA, BETA], Some("ema"));
    let mut client = Client::start(&root, &json!({}));
    let (session, _) = client.new_session();
    client.prompt(&session, "one");
    let first = settled_requests(&server).await;
    let routed = models(&first)[0].to_owned();

    for turn in ["two", "three"] {
        client.set(&session, "model", "beta:beta-model");
        let options = client.set(&session, "model", "auto");
        assert_eq!(option(&options, "model")["currentValue"], "auto");
        assert!(offers(&options, "model", "beta:beta-model"), "{options}");
        let seen = settled_requests(&server).await.len();
        client.prompt(&session, turn);
        let all = settled_requests(&server).await;
        assert_eq!(models(&all[seen..]), [routed.as_str()], "{turn}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_config_option_notifies_the_full_list() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical");
    let server = model(None).await;
    write_config(&root, &server, &[ALPHA, BETA], None);
    let mut client = Client::start(&root, &json!({}));
    let (session, _) = client.new_session();
    client.set(&session, "thinking", "on");
    client.set(&session, "thinking", "off");
    assert!(!client.called("session/request_permission"));
    let update = client
        .received
        .iter()
        .find(|m| m["params"]["update"]["sessionUpdate"] == "config_option_update")
        .map(|m| &m["params"]["update"]["configOptions"])
        .expect("a config_option_update");
    for id in ["model", "thinking", "auto_approve", "temperature"] {
        assert!(!option(update, id).is_null(), "{id}: {update}");
    }
}
