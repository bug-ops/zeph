// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A `zeph --acp` process with a stdio client and stub models that record their requests.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn completion(message: &Value, finish: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "c", "object": "chat.completion", "created": 0, "model": "stub",
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
    }))
}

/// A stub model that answers with `first_call` once, then with plain text.
pub async fn model(first_call: Option<(&str, &Value)>) -> MockServer {
    let server = MockServer::start().await;
    if let Some((name, arguments)) = first_call {
        let call = json!({"role": "assistant", "content": null, "tool_calls": [{
            "id": "call_1", "type": "function",
            "function": {"name": name, "arguments": arguments.to_string()},
        }]});
        Mock::given(method("POST"))
            .and(path_regex("chat/completions$"))
            .respond_with(completion(&call, "tool_calls"))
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

/// The chat requests the stub got, after none has arrived for a while.
pub async fn settled_requests(server: &MockServer) -> Vec<Value> {
    let mut seen = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let requests = server.received_requests().await.expect("recording");
        if requests.len() == seen {
            return requests
                .iter()
                .filter(|r| r.url.path().ends_with("chat/completions"))
                .filter_map(|r| serde_json::from_slice(&r.body).ok())
                .collect();
        }
        seen = requests.len();
    }
}

/// Writes a config with one `compatible` provider per `(name, model)`.
pub fn write_config(
    dir: &Path,
    server: &MockServer,
    providers: &[(&str, &str)],
    routing: Option<&str>,
) {
    let mut doc: toml_edit::DocumentMut = zeph_core::config::Config::dump_defaults()
        .expect("defaults")
        .parse()
        .expect("toml");
    let joined = |name: &str| dir.join(name).display().to_string();
    doc["memory"]["sqlite_path"] = toml_edit::value(joined("zeph.db"));
    doc["skills"]["paths"] =
        toml_edit::value(toml_edit::Array::from_iter([joined("skills").as_str()]));
    doc["vault"]["backend"] = toml_edit::value("env");
    doc["logging"]["file"] = toml_edit::value(joined("zeph.log"));
    doc["acp"]["enabled"] = toml_edit::value(true);
    let mut tables = toml_edit::ArrayOfTables::new();
    for (name, model) in providers {
        let mut provider = toml_edit::Table::new();
        provider["type"] = toml_edit::value("compatible");
        provider["name"] = toml_edit::value(*name);
        provider["model"] = toml_edit::value(*model);
        provider["base_url"] = toml_edit::value(format!("{}/v1", server.uri()));
        tables.push(provider);
    }
    doc["llm"]["providers"] = toml_edit::Item::ArrayOfTables(tables);
    if let Some(routing) = routing {
        doc["llm"]["routing"] = toml_edit::value(routing);
    }
    std::fs::write(dir.join("config.toml"), doc.to_string()).expect("config");
}

pub struct Client {
    zeph: Child,
    stdin: ChildStdin,
    lines: Receiver<Value>,
    next_id: u64,
    /// Every request and notification the agent sent.
    pub received: Vec<Value>,
    pub dir: PathBuf,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.zeph.kill();
        let _ = self.zeph.wait();
    }
}

impl Client {
    /// Starts `zeph --acp` in `dir` and initializes it.
    pub fn start(dir: &Path, capabilities: &Value) -> Self {
        let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
            .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
            .expect("the test runner sets the zeph binary path");
        let mut zeph = Command::new(bin)
            .arg("--config")
            .arg(dir.join("config.toml"))
            .arg("--acp")
            .current_dir(dir)
            .env("HOME", dir)
            .env("XDG_CONFIG_HOME", dir)
            .env("XDG_DATA_HOME", dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(dir.join("stderr.log")).expect("log"))
            .spawn()
            .expect("spawn zeph");
        let stdin = zeph.stdin.take().expect("stdin");
        let stdout = zeph.stdout.take().expect("stdout");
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
        let mut client = Self {
            zeph,
            stdin,
            lines,
            next_id: 0,
            received: Vec::new(),
            dir: dir.to_path_buf(),
        };
        client.ok(
            "initialize",
            &json!({"protocolVersion": 1, "clientCapabilities": capabilities}),
        );
        client
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("write");
        self.stdin.flush().expect("flush");
    }

    /// Sends a request and returns the response. Of what the agent asks meanwhile, only a file
    /// read succeeds.
    pub fn request(&mut self, method: &str, params: &Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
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
            if message["method"].is_string() {
                self.received.push(message.clone());
                if let Some(request) = message.get("id") {
                    let mut answer = json!({"jsonrpc": "2.0", "id": request.clone()});
                    if message["method"] == "fs/read_text_file" {
                        answer["result"] = json!({"content": "old"});
                    } else {
                        answer["error"] = json!({"code": -32601, "message": "unsupported"});
                    }
                    self.send(&answer);
                }
            } else if message["id"] == id {
                return message;
            }
        }
    }

    pub fn ok(&mut self, method: &str, params: &Value) -> Value {
        let response = self.request(method, params);
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    pub fn new_session(&mut self) -> (Value, Value) {
        let cwd = self.dir.display().to_string();
        let result = self.ok("session/new", &json!({"cwd": cwd, "mcpServers": []}));
        (result["sessionId"].clone(), result["configOptions"].clone())
    }

    pub fn set(&mut self, session: &Value, id: &str, value: &str) -> Value {
        self.ok(
            "session/set_config_option",
            &json!({"sessionId": session, "configId": id, "value": value}),
        )["configOptions"]
            .clone()
    }

    pub fn prompt(&mut self, session: &Value, text: &str) {
        self.ok(
            "session/prompt",
            &json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        );
    }

    pub fn called(&self, method: &str) -> bool {
        self.received.iter().any(|m| m["method"] == method)
    }
}

/// The config option `id` of an option list, `Null` when it is not advertised.
pub fn option<'a>(options: &'a Value, id: &str) -> &'a Value {
    options
        .as_array()
        .and_then(|all| all.iter().find(|o| o["id"] == id))
        .unwrap_or(&Value::Null)
}

pub fn offers(options: &Value, id: &str, value: &str) -> bool {
    option(options, id)["options"]
        .as_array()
        .is_some_and(|all| all.iter().any(|v| v["value"] == value))
}
