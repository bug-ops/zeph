// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance test for #7513: `SIGTERM` in the middle of a CLI turn still runs the state saves.
#![cfg(unix)]

use std::io::Write as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct KillOnDrop(Child, std::path::PathBuf);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        if let Ok(pid) = std::fs::read_to_string(&self.1) {
            let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
        }
    }
}

fn write_config(dir: &Path, base_url: String) {
    let mut doc: toml_edit::DocumentMut = zeph_core::config::Config::dump_defaults()
        .unwrap()
        .parse()
        .unwrap();
    let joined = |name: &str| dir.join(name).display().to_string();
    doc["memory"]["sqlite_path"] = toml_edit::value(joined("zeph.db"));
    doc["skills"]["paths"] =
        toml_edit::value(toml_edit::Array::from_iter([joined("skills").as_str()]));
    doc["vault"]["backend"] = toml_edit::value("env");
    doc["security"]["autonomy_level"] = toml_edit::value("full");
    let mut provider = toml_edit::Table::new();
    provider["type"] = toml_edit::value("compatible");
    provider["name"] = toml_edit::value("stub");
    provider["model"] = toml_edit::value("stub");
    provider["base_url"] = toml_edit::value(base_url);
    let mut providers = toml_edit::ArrayOfTables::new();
    providers.push(provider);
    doc["llm"]["providers"] = toml_edit::Item::ArrayOfTables(providers);
    std::fs::write(dir.join("config.toml"), doc.to_string()).unwrap();
}

/// The model asks for one foreground command that does not end by itself.
async fn model(pid_file: &Path) -> MockServer {
    let server = MockServer::start().await;
    let arguments =
        json!({"command": format!("echo $$ > '{}'; exec sleep 63", pid_file.display())});
    Mock::given(method("POST"))
        .and(path_regex("chat/completions$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "c", "object": "chat.completion", "created": 0, "model": "stub",
            "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": {"name": "bash", "arguments": arguments.to_string()},
                }]}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })))
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_mid_turn_saves_tool_tombstones_and_ends_the_fleet_session() {
    let guard = tempfile::tempdir().unwrap();
    let dir = guard.path().canonicalize().unwrap();
    let pid_file = dir.join("shell.pid");
    let server = model(&pid_file).await;
    write_config(&dir, format!("{}/v1", server.uri()));
    let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path");
    let child = Command::new(bin)
        .args(["--config", dir.join("config.toml").to_str().unwrap()])
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", &dir)
        .env("XDG_DATA_HOME", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(dir.join("stderr.log")).unwrap())
        .spawn()
        .unwrap();
    let mut zeph = KillOnDrop(child, pid_file.clone());
    let log = || std::fs::read_to_string(dir.join("stderr.log")).unwrap_or_default();
    zeph.0
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"run the job\n")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    while !pid_file.exists() {
        assert!(Instant::now() < deadline, "the tool never ran: {}", log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let killed = Command::new("kill")
        .args(["-TERM", &zeph.0.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let deadline = Instant::now() + Duration::from_secs(30);
    while zeph.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "zeph did not exit: {}", log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", dir.join("zeph.db").display()))
        .await
        .unwrap();
    let parts: Vec<String> = sqlx::query_scalar("SELECT parts FROM messages")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(
        parts
            .iter()
            .any(|p| p.contains("tool_result") && p.contains("call_1")),
        "no result for the interrupted call: {parts:?}\n{}",
        log()
    );
    let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM agent_sessions")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(
        !statuses.is_empty() && statuses.iter().all(|s| s != "active"),
        "{statuses:?}"
    );
}
