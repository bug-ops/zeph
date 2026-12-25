// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7495: `SIGTERM` releases background shells and MCP servers, audits the
//! cancelled run and ends the process by the same signal.
#![cfg(unix)]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use std::io::Write as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const SIGTERM: i32 = 15;

struct KillOnDrop {
    zeph: Child,
    leftovers: Vec<PathBuf>,
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.zeph.kill();
        let _ = self.zeph.wait();
        for pid_file in &self.leftovers {
            if let Some(pid) = read_pid(pid_file) {
                let _ = kill("-KILL", pid);
            }
        }
    }
}

fn kill(signal: &str, pid: u32) -> bool {
    Command::new("kill")
        .args([signal, &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn wait_for<T>(what: &str, limit: Duration, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn zeph_bin() -> String {
    std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path")
}

/// A full default config with every path inside `dir` and one stdio MCP server run from `script`.
fn write_config(dir: &Path, script: &str, patch: impl FnOnce(&mut toml_edit::DocumentMut)) {
    let script_path = dir.join("mcp.sh");
    std::fs::write(&script_path, script).unwrap();
    let mut doc: toml_edit::DocumentMut = zeph_core::config::Config::dump_defaults()
        .unwrap()
        .parse()
        .unwrap();
    doc["memory"]["sqlite_path"] = toml_edit::value(dir.join("zeph.db").display().to_string());
    doc["skills"]["paths"] = toml_edit::value(toml_edit::Array::from_iter([dir
        .join("skills")
        .display()
        .to_string()]));
    doc["vault"]["backend"] = toml_edit::value("env");
    doc["mcp"]["allowed_commands"] = toml_edit::value(toml_edit::Array::from_iter(["sh"]));
    let mut server = toml_edit::Table::new();
    server["id"] = toml_edit::value("stubborn");
    server["command"] = toml_edit::value("sh");
    server["args"] = toml_edit::value(toml_edit::Array::from_iter([script_path
        .display()
        .to_string()]));
    server["timeout"] = toml_edit::value(60);
    let mut servers = toml_edit::ArrayOfTables::new();
    servers.push(server);
    doc["mcp"]["servers"] = toml_edit::Item::ArrayOfTables(servers);
    patch(&mut doc);
    std::fs::write(dir.join("config.toml"), doc.to_string()).unwrap();
}

fn start(dir: &Path, leftovers: Vec<PathBuf>) -> KillOnDrop {
    let log = std::fs::File::create(dir.join("stderr.log")).unwrap();
    let zeph = Command::new(zeph_bin())
        .args(["--config", dir.join("config.toml").to_str().unwrap()])
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    KillOnDrop { zeph, leftovers }
}

fn stderr_of(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("stderr.log")).unwrap_or_default()
}

fn wait_exit(guard: &mut KillOnDrop, dir: &Path) -> ExitStatus {
    wait_for(
        &format!("zeph to exit:\n{}", stderr_of(dir)),
        Duration::from_secs(30),
        || guard.zeph.try_wait().unwrap(),
    )
}

fn assert_gone(pid: u32, what: &str) {
    wait_for(
        &format!("{what} (pid {pid}) to end"),
        Duration::from_secs(3),
        || (!kill("-0", pid)).then_some(()),
    );
}

#[test]
fn sigterm_during_mcp_connect_leaves_no_child() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let pid_file = dir.join("mcp.pid");
    write_config(
        &dir,
        &format!("echo $$ > '{}'\nexec sleep 63\n", pid_file.display()),
        |_| {},
    );

    let mut guard = start(&dir, vec![pid_file.clone()]);
    let server = wait_for(
        &format!("the MCP server:\n{}", stderr_of(&dir)),
        Duration::from_secs(30),
        || read_pid(&pid_file),
    );
    assert!(kill("-TERM", guard.zeph.id()));

    let status = wait_exit(&mut guard, &dir);
    assert_eq!(status.signal(), Some(SIGTERM), "{status:?}");
    assert_gone(server, "the MCP server");
}

/// Completes the handshake, then ignores the end of its input.
fn stubborn_server(pid_file: &Path) -> String {
    format!(
        r#"echo $$ > '{pid}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-03-26","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"stubborn","version":"1"}}}}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[]}}}}\n' "$id"
      echo ready > '{pid}.ready' ;;
  esac
done
exec sleep 63
"#,
        pid = pid_file.display()
    )
}

/// A chat completion API whose first answer starts a background `sleep`.
async fn model_that_starts_a_background_sleep(pid_file: &Path) -> wiremock::MockServer {
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let arguments = serde_json::json!({
        "command": format!("echo $$ > '{}'; exec sleep 63", pid_file.display()),
        "background": true,
    })
    .to_string();
    let completion = |message: serde_json::Value, finish: &str| {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "c", "object": "chat.completion", "created": 0, "model": "stub",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        }))
    };
    Mock::given(method("POST"))
        .and(path_regex("chat/completions$"))
        .respond_with(completion(
            serde_json::json!({"role": "assistant", "content": null, "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": {"name": "bash", "arguments": arguments},
            }]}),
            "tool_calls",
        ))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex("chat/completions$"))
        .respond_with(completion(
            serde_json::json!({"role": "assistant", "content": "started"}),
            "stop",
        ))
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_audits_the_background_run_and_leaves_no_child() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let mcp_pid = dir.join("mcp.pid");
    let shell_pid = dir.join("shell.pid");
    let audit = dir.join("audit.jsonl");
    let model = model_that_starts_a_background_sleep(&shell_pid).await;
    let base_url = format!("{}/v1", model.uri());
    write_config(&dir, &stubborn_server(&mcp_pid), |doc| {
        let mut provider = toml_edit::Table::new();
        provider["type"] = toml_edit::value("compatible");
        provider["name"] = toml_edit::value("stub");
        provider["model"] = toml_edit::value("stub");
        provider["base_url"] = toml_edit::value(base_url);
        let mut providers = toml_edit::ArrayOfTables::new();
        providers.push(provider);
        doc["llm"]["providers"] = toml_edit::Item::ArrayOfTables(providers);
        doc["security"]["autonomy_level"] = toml_edit::value("full");
        doc["tools"]["audit"]["enabled"] = toml_edit::value(true);
        doc["tools"]["audit"]["destination"] = toml_edit::value(audit.display().to_string());
    });

    let mut guard = start(&dir, vec![mcp_pid.clone(), shell_pid.clone()]);
    guard
        .zeph
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"start the background job\n")
        .unwrap();
    let sleep = wait_for(
        &format!("the background shell:\n{}", stderr_of(&dir)),
        Duration::from_secs(45),
        || read_pid(&shell_pid),
    );
    let server = read_pid(&mcp_pid).expect("the MCP server started before the first turn");
    // Let the turn that started the run finish.
    std::thread::sleep(Duration::from_secs(1));
    assert!(kill("-TERM", guard.zeph.id()));

    let status = wait_exit(&mut guard, &dir);
    assert_eq!(status.signal(), Some(SIGTERM), "{status:?}");
    assert_gone(sleep, "the background shell");
    assert_gone(server, "the MCP server");
    let log = std::fs::read_to_string(&audit).unwrap();
    assert!(
        log.lines()
            .any(|line| line.contains(r#""type":"cancelled""#)),
        "no cancelled entry:\n{log}"
    );
}
