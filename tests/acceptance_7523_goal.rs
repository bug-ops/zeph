// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7523: goal accounting in ACP and `serve-sessions`, driven through the
//! real binary against a stub model.
#![cfg(all(unix, feature = "acp", feature = "session", feature = "sqlite"))]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeph_core::goal::{GoalStatus, GoalStore};

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Every answer is plain text and bills one input and one output token.
async fn model(delay: Duration) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex("chat/completions$"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(delay)
                .set_body_json(json!({
                    "id": "c", "object": "chat.completion", "created": 0, "model": "stub",
                    "choices": [{"index": 0, "finish_reason": "stop",
                        "message": {"role": "assistant", "content": "done"}}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
                })),
        )
        .mount(&server)
        .await;
    server
}

async fn chat_requests(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("chat/completions"))
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect()
}

fn write_config(dir: &Path, server: &MockServer) {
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
    doc["serve"]["require_auth"] = toml_edit::value(false);
    doc["goals"]["enabled"] = toml_edit::value(true);
    let mut provider = toml_edit::Table::new();
    provider["type"] = toml_edit::value("compatible");
    provider["name"] = toml_edit::value("stub");
    provider["model"] = toml_edit::value("stub");
    provider["base_url"] = toml_edit::value(format!("{}/v1", server.uri()));
    let mut providers = toml_edit::ArrayOfTables::new();
    providers.push(provider);
    doc["llm"]["providers"] = toml_edit::Item::ArrayOfTables(providers);
    std::fs::write(dir.join("config.toml"), doc.to_string()).unwrap();
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path");
    let mut command = Command::new(bin);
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

fn log_of(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("stderr.log")).unwrap_or_default()
}

async fn goals(dir: &Path) -> GoalStore {
    let url = format!("sqlite://{}", dir.join("zeph.db").display());
    GoalStore::new(Arc::new(sqlx::SqlitePool::connect(&url).await.unwrap()))
}

/// A minimal ACP client over stdio with one or more sessions.
struct Acp {
    _zeph: KillOnDrop,
    stdin: ChildStdin,
    lines: Receiver<Value>,
    dir: std::path::PathBuf,
    next_id: u64,
}

impl Acp {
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
        let mut acp = Self {
            _zeph: KillOnDrop(child),
            stdin,
            lines,
            dir: dir.to_path_buf(),
            next_id: 0,
        };
        let id = acp.send(
            "initialize",
            &json!({"protocolVersion": 1, "clientCapabilities": {}}),
        );
        acp.answer(id);
        acp
    }

    fn write(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn send(&mut self, method: &str, params: &Value) -> u64 {
        self.next_id += 1;
        self.write(
            &json!({"jsonrpc": "2.0", "id": self.next_id, "method": method,
            "params": params}),
        );
        self.next_id
    }

    /// Waits for the answer to `id`, refusing whatever the agent asks meanwhile. Answers to other
    /// requests are returned to the caller through `seen`.
    fn answers(&mut self, mut ids: Vec<u64>) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut results = Vec::new();
        while !ids.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = self
                .lines
                .recv_timeout(remaining)
                .unwrap_or_else(|_| panic!("no answer: {}", log_of(&self.dir)));
            if message.get("method").is_some() {
                if let Some(request) = message.get("id") {
                    let request = request.clone();
                    self.write(&json!({"jsonrpc": "2.0", "id": request,
                        "error": {"code": -32601, "message": "unsupported"}}));
                }
            } else if let Some(at) = ids.iter().position(|id| message["id"] == *id) {
                assert!(message.get("error").is_none(), "{message}");
                ids.remove(at);
                results.push(message["result"].clone());
            }
        }
        results
    }

    fn answer(&mut self, id: u64) -> Value {
        self.answers(vec![id]).remove(0)
    }

    fn session(&mut self) -> Value {
        let cwd = self.dir.display().to_string();
        let id = self.send("session/new", &json!({"cwd": cwd, "mcpServers": []}));
        self.answer(id)["sessionId"].clone()
    }

    fn start_prompt(&mut self, session: &Value) -> u64 {
        self.send(
            "session/prompt",
            &json!({"sessionId": session, "prompt": [{"type": "text", "text": "hello"}]}),
        );
        self.next_id
    }

    fn prompt(&mut self, session: &Value) {
        let id = self.start_prompt(session);
        self.answer(id);
    }
}

/// The goal row once it has recorded `turns` turns; accounting may lag behind the reply.
async fn goal_after(
    store: &GoalStore,
    id: &zeph_common::GoalId,
    turns: u64,
    dir: &Path,
) -> zeph_core::goal::Goal {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let goal = store.get(id).await.unwrap().unwrap();
        if goal.turns_used >= turns {
            return goal;
        }
        assert!(
            Instant::now() < deadline,
            "goal not accounted, turns_used = {}: {}",
            goal.turns_used,
            log_of(dir)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct Setup {
    _guard: tempfile::TempDir,
    dir: std::path::PathBuf,
    server: MockServer,
}

async fn setup(delay: Duration) -> Setup {
    let guard = tempfile::tempdir().unwrap();
    let dir = guard.path().canonicalize().unwrap();
    let server = model(delay).await;
    write_config(&dir, &server);
    Setup {
        _guard: guard,
        dir,
        server,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_counts_a_goal_created_after_the_session_started() {
    let s = setup(Duration::ZERO).await;
    let mut acp = Acp::start(&s.dir);
    let session = acp.session();
    let store = goals(&s.dir).await;
    let goal = store
        .create("ship the zebra report", None, 2000)
        .await
        .unwrap();

    acp.prompt(&session);

    let goal = goal_after(&store, &goal.id, 1, &s.dir).await;
    assert!(goal.tokens_used > 0, "{}", goal.tokens_used);
    let requests = chat_requests(&s.server).await;
    assert!(requests[0].contains("ship the zebra report"));
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_drops_a_goal_cleared_elsewhere_from_the_next_prompt() {
    let s = setup(Duration::ZERO).await;
    let mut acp = Acp::start(&s.dir);
    let session = acp.session();
    let store = goals(&s.dir).await;
    let goal = store
        .create("ship the zebra report", None, 2000)
        .await
        .unwrap();
    acp.prompt(&session);
    let goal = goal_after(&store, &goal.id, 1, &s.dir).await;
    store
        .transition(&goal.id, GoalStatus::Cleared, goal.updated_at)
        .await
        .unwrap();
    let before = chat_requests(&s.server).await.len();

    acp.prompt(&session);

    let later = chat_requests(&s.server).await;
    assert!(later.len() > before);
    assert!(
        later[before..]
            .iter()
            .all(|r| !r.contains("ship the zebra report")),
        "a cleared goal stays in the prompt"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_counts_a_goal_created_after_the_session_started() {
    let s = setup(Duration::ZERO).await;
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .unwrap()
        .port();
    let base = format!("http://127.0.0.1:{port}");
    let _zeph = KillOnDrop(
        command(
            &s.dir,
            &[
                "serve-sessions",
                "--http-addr",
                &format!("127.0.0.1:{port}"),
            ],
        )
        .stdout(Stdio::null())
        .spawn()
        .unwrap(),
    );
    let http = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while http.get(format!("{base}/health")).send().await.is_err() {
        assert!(Instant::now() < deadline, "{}", log_of(&s.dir));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let created = http
        .post(format!("{base}/sessions"))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let created: Value = serde_json::from_str(&created)
        .unwrap_or_else(|_| panic!("no session: {created} {}", log_of(&s.dir)));
    let session = created["session_id"].as_str().unwrap().to_owned();
    let store = goals(&s.dir).await;
    let goal = store
        .create("ship the zebra report", None, 2000)
        .await
        .unwrap();

    let response = http
        .post(format!("{base}/sessions/{session}/prompt"))
        .header("content-type", "application/json")
        .body(json!({"text": "hello"}).to_string())
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());

    let goal = goal_after(&store, &goal.id, 1, &s.dir).await;
    assert!(goal.tokens_used > 0, "{}", goal.tokens_used);
}
