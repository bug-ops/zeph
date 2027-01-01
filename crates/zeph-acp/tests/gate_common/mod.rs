// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

#![expect(clippy::expect_used, reason = "a failed fixture step fails the test")]

//! A permission gate behind an in-process client that counts the prompts it gets.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agent_client_protocol as acp;
use parking_lot::RwLock;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use zeph_acp::permission::{AcpPermissionGate, GatedCall};
use zeph_config::AcpAutoApproveLevel;

pub const LEVELS: [AcpAutoApproveLevel; 3] = [
    AcpAutoApproveLevel::Suggest,
    AcpAutoApproveLevel::AutoEdit,
    AcpAutoApproveLevel::FullAuto,
];

pub async fn on_local_set(test: impl Future<Output = ()>) {
    tokio::task::LocalSet::new().run_until(test).await;
}

/// One operation as the shell and file executors describe it to the gate.
#[derive(Debug)]
pub enum Call {
    Write,
    Shell { command: String, args: Vec<String> },
    Input(String),
}

impl Call {
    pub fn write() -> Self {
        Self::Write
    }

    pub fn shell(command: &str, args: &[&str]) -> Self {
        Self::Shell {
            command: command.to_owned(),
            args: args.iter().map(|&a| a.to_owned()).collect(),
        }
    }

    pub fn input(data: &str) -> Self {
        Self::Input(data.to_owned())
    }

    /// The command followed by each argument shell-quoted.
    fn text(command: &str, args: &[String]) -> String {
        args.iter().fold(command.to_owned(), |text, arg| {
            format!("{text} '{}'", arg.replace('\'', r"'\''"))
        })
    }

    fn tool_call(&self) -> acp::v1::schema::ToolCallUpdate {
        let (title, raw_input) = match self {
            Self::Write => (
                "write_file".to_owned(),
                serde_json::json!({ "path": "a.txt" }),
            ),
            Self::Shell { command, args } => (
                command
                    .split_whitespace()
                    .find(|w| !w.contains('=') && *w != "env")
                    .unwrap_or("bash")
                    .to_owned(),
                serde_json::json!({ "command": command, "args": args }),
            ),
            Self::Input(data) => (
                format!("bash_stdin ({data})"),
                serde_json::json!({ "terminal_id": "t", "data": data }),
            ),
        };
        let fields = acp::v1::schema::ToolCallUpdateFields::new()
            .title(title.clone())
            .raw_input(raw_input);
        acp::v1::schema::ToolCallUpdate::new(title, fields)
    }
}

pub struct Gate {
    inner: AcpPermissionGate,
    level: Arc<RwLock<AcpAutoApproveLevel>>,
    prompts: Arc<AtomicUsize>,
    file: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl Gate {
    /// A gate loaded from `rules` whose client allows each prompt once.
    pub async fn new(rules: &str, level: AcpAutoApproveLevel) -> Self {
        Self::answering(rules, level, "allow_once").await
    }

    pub async fn answering(rules: &str, level: AcpAutoApproveLevel, answer: &'static str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("acp-permissions.toml");
        std::fs::write(&file, rules).expect("write rules");
        let prompts = Arc::new(AtomicUsize::new(0));
        let conn = connection(answer, Arc::clone(&prompts)).await;
        let level = Arc::new(RwLock::new(level));
        let (gate, handler) = AcpPermissionGate::new(conn, Some(file.clone()), Arc::clone(&level));
        tokio::task::spawn_local(handler);
        Self {
            inner: gate,
            level,
            prompts,
            file,
            _dir: dir,
        }
    }

    pub async fn check(&self, call: &Call) -> bool {
        let session = acp::v1::schema::SessionId::new("s");
        let tool_call = call.tool_call();
        let result = match call {
            Call::Write => {
                self.inner
                    .check_permission(session, GatedCall::FileWrite, tool_call)
                    .await
            }
            Call::Shell { command, args } => {
                let text = Call::text(command, args);
                self.inner
                    .check_permission(session, GatedCall::Shell { text: &text }, tool_call)
                    .await
            }
            Call::Input(data) => {
                self.inner
                    .check_permission(session, GatedCall::TerminalInput { text: data }, tool_call)
                    .await
            }
        };
        result.expect("permission check")
    }

    pub fn set_level(&self, level: AcpAutoApproveLevel) {
        *self.level.write() = level;
    }

    pub fn prompts(&self) -> usize {
        self.prompts.load(Ordering::SeqCst)
    }

    pub fn stored_rules(&self) -> String {
        std::fs::read_to_string(&self.file).expect("rules file")
    }
}

async fn connection(
    answer: &'static str,
    prompts: Arc<AtomicUsize>,
) -> Arc<acp::v1::ConnectionTo<acp::Client>> {
    let (agent_writer, client_reader) = tokio::io::duplex(64 * 1024);
    let (client_writer, agent_reader) = tokio::io::duplex(64 * 1024);
    let client = acp::ByteStreams::new(client_writer.compat_write(), client_reader.compat());
    tokio::task::spawn_local(async move {
        let _ = acp::Client
            .v1()
            .on_receive_request(
                async move |_request: acp::v1::schema::RequestPermissionRequest,
                            responder: acp::v1::Responder<
                    acp::v1::schema::RequestPermissionResponse,
                >,
                            _cx| {
                    prompts.fetch_add(1, Ordering::SeqCst);
                    responder.respond(acp::v1::schema::RequestPermissionResponse::new(
                        acp::v1::schema::RequestPermissionOutcome::Selected(
                            acp::v1::schema::SelectedPermissionOutcome::new(answer),
                        ),
                    ))
                },
                acp::on_receive_request!(),
            )
            .connect_to(client)
            .await;
    });
    let (tx, rx) = tokio::sync::oneshot::channel();
    let agent = acp::ByteStreams::new(agent_writer.compat_write(), agent_reader.compat());
    tokio::task::spawn_local(async move {
        let _ = acp::Agent
            .v1()
            .connect_with(agent, async |cx: acp::v1::ConnectionTo<acp::Client>| {
                let _ = tx.send(Arc::new(cx));
                std::future::pending::<Result<(), acp::Error>>().await
            })
            .await;
    });
    rx.await.expect("agent connection")
}
