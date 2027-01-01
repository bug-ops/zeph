// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

#![expect(clippy::expect_used, reason = "a failed fixture step fails the test")]

//! Runs an agent over a script of user lines and model switches and reports who answered.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde_json::json;
use zeph_core::channel::{Channel, ChannelError, ChannelMessage};
use zeph_core::config::{Config, ProviderEntry, ProviderKind};
use zeph_core::{Agent, AgentSessionConfig, PendingModelSwitch, ProviderConfigSnapshot};
use zeph_llm::any::AnyProvider;
use zeph_llm::mock::MockProvider;
use zeph_skills::registry::SkillRegistry;
use zeph_tools::executor::{ToolError, ToolExecutor, ToolOutput};

struct NoTools;
impl ToolExecutor for NoTools {
    fn execute(
        &self,
        _response: &str,
    ) -> impl Future<Output = Result<Option<ToolOutput>, ToolError>> + Send {
        std::future::ready(Ok(None))
    }
    fn set_skill_env(&self, _env: Option<HashMap<String, String>>) {}
    zeph_tools::tool_executor_no_inner_defaults!();
}

pub enum Step {
    Say(&'static str),
    Switch(Box<PendingModelSwitch>),
}

impl Step {
    pub fn say(line: &'static str) -> Self {
        Self::Say(line)
    }
}

/// A provider that answers with its own name.
fn answering(name: &str) -> AnyProvider {
    AnyProvider::Mock(MockProvider::with_responses(vec![name.to_owned(); 8]))
}

pub fn model(name: &str) -> Step {
    Step::Switch(Box::new(PendingModelSwitch::Model {
        provider: answering(name),
        provider_name: name.to_owned(),
        model: name.to_owned(),
    }))
}

pub fn auto() -> Step {
    Step::Switch(Box::new(PendingModelSwitch::Initial))
}

struct Script {
    steps: VecDeque<Step>,
    slot: Arc<RwLock<Option<PendingModelSwitch>>>,
    sent: Arc<Mutex<String>>,
    answers: Arc<Mutex<Vec<String>>>,
    asked: bool,
}

impl Script {
    /// Records who answered the line handed out last.
    fn close_turn(&mut self) {
        let sent = std::mem::take(&mut *self.sent.lock());
        if std::mem::take(&mut self.asked) {
            self.answers.lock().push(sent.trim().to_owned());
        }
    }
}

impl Channel for Script {
    #[expect(clippy::unused_async_trait_impl, reason = "trait signature")]
    async fn recv(&mut self) -> Result<Option<ChannelMessage>, ChannelError> {
        self.close_turn();
        while let Some(step) = self.steps.pop_front() {
            match step {
                Step::Switch(switch) => *self.slot.write() = Some(*switch),
                Step::Say(line) => {
                    self.asked = !line.starts_with('/');
                    return Ok(Some(ChannelMessage {
                        text: line.to_owned(),
                        attachments: vec![],
                        is_guest_context: false,
                        is_from_bot: false,
                        owner_key: None,
                    }));
                }
            }
        }
        Ok(None)
    }
    fn try_recv(&mut self) -> Option<ChannelMessage> {
        None
    }
    #[expect(clippy::unused_async_trait_impl, reason = "trait signature")]
    async fn send(&mut self, text: &str) -> Result<(), ChannelError> {
        self.sent.lock().push_str(text);
        Ok(())
    }
    #[expect(clippy::unused_async_trait_impl, reason = "trait signature")]
    async fn send_chunk(&mut self, chunk: &str) -> Result<(), ChannelError> {
        self.sent.lock().push_str(chunk);
        Ok(())
    }
    fn flush_chunks(&mut self) -> impl Future<Output = Result<(), ChannelError>> + Send {
        std::future::ready(Ok(()))
    }
}

/// A chat endpoint that always answers `beta`.
fn beta_endpoint() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/v1", listener.local_addr().expect("address"));
    let body = json!({
        "id": "c", "object": "chat.completion", "created": 0, "model": "beta-model",
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": "beta"}}],
    })
    .to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                line.clear();
            }
            let mut request = vec![0; length];
            if reader.read_exact(&mut request).is_ok() {
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        }
    });
    url
}

/// The config of a `/provider beta` that reaches the stub.
fn beta_config() -> Config {
    let mut config = Config::default();
    config.llm.providers = vec![ProviderEntry {
        provider_type: ProviderKind::Compatible,
        name: Some("beta".into()),
        model: Some("beta-model".into()),
        base_url: Some(beta_endpoint()),
        ..ProviderEntry::default()
    }];
    config
}

fn snapshot() -> ProviderConfigSnapshot {
    ProviderConfigSnapshot {
        claude_api_key: None,
        openai_api_key: None,
        gemini_api_key: None,
        compatible_api_keys: HashMap::new(),
        llm_request_timeout_secs: 30,
        embedding_model: String::new(),
        gonka_private_key: None,
        gonka_address: None,
        cocoon_access_hash: None,
    }
}

/// The answers to the non-command lines of `steps`, in order.
pub async fn answers_of(steps: Vec<Step>) -> Vec<String> {
    Box::pin(run(steps)).await
}

async fn run(steps: Vec<Step>) -> Vec<String> {
    let config = beta_config();
    let slot = Arc::new(RwLock::new(None));
    let answers = Arc::new(Mutex::new(Vec::new()));
    let channel = Script {
        steps: steps.into(),
        slot: Arc::clone(&slot),
        sent: Arc::default(),
        answers: Arc::clone(&answers),
        asked: false,
    };
    let mut agent = Agent::new(
        answering("initial"),
        channel,
        SkillRegistry::load(&[] as &[std::path::PathBuf]),
        None,
        5,
        NoTools,
    )
    .apply_session_config(AgentSessionConfig::from_config(&config, 100_000))
    .with_provider_override(slot)
    .with_provider_pool(config.llm.providers.clone(), snapshot());
    agent.run().await.expect("agent run");
    let answers = answers.lock();
    answers.clone()
}
