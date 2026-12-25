// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7505: a direct call of an undeclared `bash_stdin` is refused too.

#![cfg(all(unix, feature = "acp-http"))]
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn zeph_bin() -> String {
    std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path")
}

fn write_config(dir: &Path, patch: impl FnOnce(&mut toml_edit::DocumentMut)) {
    let mut doc: toml_edit::DocumentMut = zeph_core::config::Config::dump_defaults()
        .unwrap()
        .parse()
        .unwrap();
    let joined = |name: &str| dir.join(name).display().to_string();
    doc["memory"]["sqlite_path"] = toml_edit::value(joined("zeph.db"));
    doc["skills"]["paths"] =
        toml_edit::value(toml_edit::Array::from_iter([joined("skills").as_str()]));
    doc["vault"]["backend"] = toml_edit::value("env");
    doc["acp"]["enabled"] = toml_edit::value(true);
    patch(&mut doc);
    std::fs::write(dir.join("config.toml"), doc.to_string()).unwrap();
}

fn use_stub_model(doc: &mut toml_edit::DocumentMut, base_url: String) {
    let mut provider = toml_edit::Table::new();
    provider["type"] = toml_edit::value("compatible");
    provider["name"] = toml_edit::value("stub");
    provider["model"] = toml_edit::value("stub");
    provider["base_url"] = toml_edit::value(base_url);
    let mut providers = toml_edit::ArrayOfTables::new();
    providers.push(provider);
    doc["llm"]["providers"] = toml_edit::Item::ArrayOfTables(providers);
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(zeph_bin());
    command
        .args(["--config", dir.join("config.toml").to_str().unwrap()])
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("XDG_DATA_HOME", dir)
        .stdin(Stdio::piped())
        .stderr(std::fs::File::create(dir.join("stderr.log")).unwrap());
    command
}

/// A minimal ACP client over the stdio transport.
struct Client {
    zeph: KillOnDrop,
    stdin: ChildStdin,
    lines: Receiver<Value>,
    /// Methods the agent called on the client.
    called: Vec<String>,
    dir: std::path::PathBuf,
}

impl Client {
    fn start(dir: &Path) -> Self {
        let mut child = command(dir, &["--acp"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str(&line)
                    && tx.send(value).is_err()
                {
                    break;
                }
            }
        });
        Self {
            zeph: KillOnDrop(child),
            stdin,
            lines,
            called: Vec::new(),
            dir: dir.to_path_buf(),
        }
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Sends a request and returns its result, refusing whatever the agent asks meanwhile.
    fn request(&mut self, id: u64, method: &str, params: &Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = self.lines.recv_timeout(remaining).unwrap_or_else(|_| {
                panic!(
                    "no answer to {method}: {}",
                    std::fs::read_to_string(self.dir.join("stderr.log")).unwrap_or_default()
                )
            });
            if let Some(called) = message["method"].as_str() {
                self.called.push(called.to_owned());
                if let Some(request) = message.get("id") {
                    let request = request.clone();
                    self.send(&json!({"jsonrpc": "2.0", "id": request,
                        "error": {"code": -32601, "message": "unsupported"}}));
                }
            } else if message["id"] == id {
                assert!(message.get("error").is_none(), "{method}: {message}");
                return message["result"].clone();
            }
        }
    }

    fn prompt(&mut self, capabilities: &Value) {
        self.request(
            1,
            "initialize",
            &json!({"protocolVersion": 1, "clientCapabilities": capabilities}),
        );
        let cwd = self.dir.display().to_string();
        let session = self.request(2, "session/new", &json!({"cwd": cwd, "mcpServers": []}));
        self.request(
            3,
            "session/prompt",
            &json!({"sessionId": session["sessionId"],
                "prompt": [{"type": "text", "text": "hello"}]}),
        );
    }

    fn stop(mut self) {
        drop(self.stdin);
        let _ = self.zeph.0.kill();
    }
}

fn completion(message: &Value, finish: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "c", "object": "chat.completion", "created": 0, "model": "stub",
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
    }))
}

async fn model(first_call: Option<(&str, &Value)>) -> MockServer {
    let server = MockServer::start().await;
    if let Some((name, arguments)) = first_call {
        Mock::given(method("POST"))
            .and(path_regex("chat/completions$"))
            .respond_with(completion(
                &json!({"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()},
                }]}),
                "tool_calls",
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path_regex("chat/completions$"))
        .respond_with(completion(
            &json!({"role": "assistant", "content": "done"}),
            "stop",
        ))
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_bash_stdin_call_without_the_capability_reaches_nobody() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let server = model(Some((
        "bash_stdin",
        &json!({"terminal_id": "t1", "data": "x\n"}),
    )))
    .await;
    let base_url = format!("{}/v1", server.uri());
    write_config(&dir, |doc| use_stub_model(doc, base_url));
    let mut client = Client::start(&dir);
    client.prompt(&json!({"terminal": true}));
    for forbidden in ["session/request_permission", "terminal/write_stdin"] {
        assert!(
            !client.called.iter().any(|method| method == forbidden),
            "{:?}",
            client.called
        );
    }
    client.stop();
}
