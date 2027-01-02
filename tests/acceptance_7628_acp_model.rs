// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests over `zeph --acp` for #7628 (temperature of the first turn), #7630 (`/model`
//! updates the client), #7629 (return to routing) and #7619 (the level is enforced).

#![cfg(all(unix, feature = "acp"))]
#[path = "common/acp_stdio.rs"]
mod acp_stdio;

use acp_stdio::{Client, model, offers, option, settled_requests, write_config};
use serde_json::{Value, json};
use wiremock::MockServer;

const ALPHA: (&str, &str) = ("alpha", "alpha-model");
const BETA: (&str, &str) = ("beta", "beta-model");

async fn start(routing: Option<&str>) -> (tempfile::TempDir, MockServer, Client) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical");
    let server = model(None).await;
    write_config(&root, &server, &[ALPHA, BETA], routing);
    let client = Client::start(&root, &json!({}));
    (dir, server, client)
}

fn assert_temperature(requests: &[Value]) {
    assert!(
        requests.len() >= 2,
        "the turn and the title request: {requests:?}"
    );
    for request in requests {
        let temperature = request["temperature"].as_f64().unwrap_or_default();
        assert!((temperature - 0.2).abs() < 1e-6, "{request}");
    }
}

fn models(requests: &[Value]) -> Vec<&str> {
    requests
        .iter()
        .filter_map(|r| r["model"].as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_request_of_the_first_turn_after_a_selection_has_the_temperature() {
    for routing in [None, Some("ema")] {
        let (_dir, server, mut client) = start(routing).await;
        let (session, _) = client.new_session();
        client.set(&session, "model", "beta:beta-model");
        client.set(&session, "temperature", "precise");
        client.prompt(&session, "hello");
        assert_temperature(&settled_requests(&server).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_request_of_the_first_turn_after_a_load_has_the_temperature() {
    for routing in [None, Some("ema")] {
        let (_dir, server, mut client) = start(routing).await;
        let (session, _) = client.new_session();
        client.set(&session, "model", "beta:beta-model");
        client.set(&session, "temperature", "precise");
        client.ok("session/close", &json!({"sessionId": session}));
        let cwd = client.dir.display().to_string();
        client.ok(
            "session/load",
            &json!({"sessionId": session, "cwd": cwd, "mcpServers": []}),
        );
        client.prompt(&session, "hello");
        assert_temperature(&settled_requests(&server).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn model_command_sends_the_full_config_option_list() {
    let (_dir, _server, mut client) = start(Some("ema")).await;
    let (session, _) = client.new_session();
    client.prompt(&session, "/model beta:beta-model");
    // A later request flushes notifications the prompt queued.
    client.set(&session, "thinking", "off");
    let update = client
        .received
        .iter()
        .filter(|m| m["params"]["update"]["sessionUpdate"] == "config_option_update")
        .map(|m| &m["params"]["update"]["configOptions"])
        .find(|options| option(options, "model")["currentValue"] == "beta:beta-model")
        .expect("a config_option_update after /model");
    for id in ["thinking", "auto_approve", "temperature"] {
        assert!(!option(update, id).is_null(), "{id}: {update}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_returns_a_session_to_routing_after_a_selected_model() {
    for use_command in [false, true] {
        let (_dir, server, mut client) = start(Some("ema")).await;
        let (session, _) = client.new_session();
        client.prompt(&session, "one");
        let first = settled_requests(&server).await;
        let routed = models(&first)[0].to_owned();

        let options = client.set(&session, "model", "beta:beta-model");
        assert!(offers(&options, "model", "auto"), "{options}");
        client.prompt(&session, "two");
        let seen = settled_requests(&server).await.len();

        if use_command {
            client.prompt(&session, "/model auto");
        } else {
            let options = client.set(&session, "model", "auto");
            assert_eq!(option(&options, "model")["currentValue"], "auto");
            assert!(option(&options, "temperature").is_null(), "{options}");
        }
        client.prompt(&session, "three");
        let all = settled_requests(&server).await;
        assert_eq!(
            models(&all[seen..]),
            [routed.as_str()],
            "use_command={use_command}"
        );
    }
}

/// Runs one turn in which the model calls `tool` at `level`.
async fn turn_with_tool(level: &str, tool: &str, arguments: Value) -> Client {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical");
    std::fs::write(root.join("new.txt"), "old").expect("fixture");
    let server = model(Some((tool, &arguments))).await;
    write_config(&root, &server, &[ALPHA], None);
    let mut client = Client::start(
        &root,
        &json!({"terminal": true, "fs": {"readTextFile": true, "writeTextFile": true}}),
    );
    let (session, _) = client.new_session();
    client.set(&session, "auto_approve", level);
    client.prompt(&session, "go");
    client
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_auto_approve_level_decides_whether_a_write_prompts() {
    for (level, prompts) in [
        ("suggest", true),
        ("auto-edit", false),
        ("full-auto", false),
    ] {
        let arguments = json!({"path": "new.txt", "content": "x"});
        let client = turn_with_tool(level, "write_file", arguments).await;
        assert_eq!(
            client.called("session/request_permission"),
            prompts,
            "{level}: {:?}",
            client.received
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_auto_approve_level_decides_whether_a_command_prompts() {
    for (level, prompts) in [("suggest", true), ("auto-edit", true), ("full-auto", false)] {
        let client = turn_with_tool(level, "bash", json!({"command": "echo hi"})).await;
        assert_eq!(
            client.called("session/request_permission"),
            prompts,
            "{level}: {:?}",
            client.received
        );
        assert_eq!(
            client.called("terminal/create"),
            !prompts,
            "a refused prompt runs nothing; {level}"
        );
    }
}
