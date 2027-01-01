// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared test infrastructure for `crate::agent` tests.
//!
//! Provides `MockChannel`, `MockToolExecutor`, `QuickTestAgent`, and helper
//! functions re-exported through `agent_tests` for cross-module visibility.

pub(crate) use std::sync::{Arc, Mutex};

type ToolOutputResult = Result<Option<ToolOutput>, ToolError>;
type EnvSnapshot = Option<std::collections::HashMap<String, String>>;

#[expect(
    unused_imports,
    reason = "QuickTestAgent retains an import used by other supported feature or test configurations"
)]
pub(crate) use sqlx::prelude::*;
pub(crate) use tokio::sync::{Notify, mpsc, watch};
pub(crate) use zeph_llm::any::AnyProvider;
pub(crate) use zeph_llm::mock::MockProvider;
pub(crate) use zeph_llm::provider::{Message, MessageMetadata, Role};
pub(crate) use zeph_memory::semantic::SemanticMemory;
pub(crate) use zeph_skills::registry::SkillRegistry;
pub(crate) use zeph_skills::watcher::SkillEvent;
pub(crate) use zeph_tools::executor::{ToolError, ToolExecutor, ToolOutput};

pub(crate) use crate::agent::message_queue::{MAX_AUDIO_BYTES, MAX_IMAGE_BYTES, detect_image_mime};
pub(crate) use crate::agent::{
    Agent, TOOL_OUTPUT_SUFFIX, format_tool_output, recv_optional, shutdown_signal,
};
pub(crate) use crate::channel::{
    Attachment, AttachmentKind, Channel, ChannelMessage, ToolStartEvent,
};
pub(crate) use crate::config::{SecurityConfig, TimeoutConfig};
pub(crate) use crate::metrics::MetricsSnapshot;

/// Minimal test harness: an Agent wired with a `MockChannel` and `MockToolExecutor`.
/// Use `QuickTestAgent::minimal()` to get a ready-to-use agent for unit tests.
pub(crate) struct QuickTestAgent {
    pub(crate) agent: Agent<MockChannel>,
}

impl QuickTestAgent {
    /// Create a minimal agent with a single mock response and no tools.
    pub(crate) fn minimal(response: &str) -> Self {
        let provider = mock_provider(vec![response.to_owned()]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        Self {
            agent: Agent::new(provider, channel, registry, None, 5, executor),
        }
    }

    /// Create a minimal agent with multiple mock responses and no tools.
    pub(crate) fn with_responses(responses: Vec<String>) -> Self {
        let provider = mock_provider(responses);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        Self {
            agent: Agent::new(provider, channel, registry, None, 5, executor),
        }
    }

    /// Return the messages sent to the channel so far.
    pub(crate) fn sent_messages(&self) -> Vec<String> {
        self.agent.channel.sent_messages()
    }
}

pub(crate) fn mock_provider(responses: Vec<String>) -> AnyProvider {
    AnyProvider::Mock(MockProvider::with_responses(responses))
}

pub(crate) fn mock_provider_streaming(responses: Vec<String>) -> AnyProvider {
    AnyProvider::Mock(MockProvider::with_responses(responses).with_streaming())
}

/// Vision-capable mock provider (spec-072): used to test the vision-tier emission gate in
/// `process_one_tool_result`/`emit_media_parts` without needing a real provider.
pub(crate) fn mock_provider_with_vision(responses: Vec<String>) -> AnyProvider {
    AnyProvider::Mock(MockProvider::with_responses(responses).with_vision())
}

pub(crate) fn mock_provider_failing() -> AnyProvider {
    AnyProvider::Mock(MockProvider::failing())
}

pub(crate) fn mock_provider_with_models(
    responses: Vec<String>,
    models: Vec<zeph_llm::model_cache::RemoteModelInfo>,
) -> AnyProvider {
    AnyProvider::Mock(MockProvider::with_responses(responses).with_models(models))
}

/// One recorded `Channel::send_usage` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UsageEvent {
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
    pub(crate) cache_write: u64,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "MockChannel These independent flags belong to the same configuration or state object and are set or read together"
)] // test double: independent behaviour toggles
pub(crate) struct MockChannel {
    pub(crate) messages: Arc<Mutex<Vec<String>>>,
    pub(crate) sent: Arc<Mutex<Vec<String>>>,
    pub(crate) chunks: Arc<Mutex<Vec<String>>>,
    pub(crate) confirmations: Arc<Mutex<Vec<bool>>>,
    /// Records the exact prompt text passed to every `Channel::confirm` call, in order — lets
    /// tests assert on prompt content (e.g. that a real command is shown, not a generic string).
    pub(crate) confirmed_prompts: Arc<Mutex<Vec<String>>>,
    pub(crate) statuses: Arc<Mutex<Vec<String>>>,
    /// Records every `Channel::send_queue_count` call, in order.
    pub(crate) queue_counts: Arc<Mutex<Vec<usize>>>,
    /// Records every `Channel::send_usage` call, in order.
    pub(crate) usage_events: Arc<Mutex<Vec<UsageEvent>>>,
    pub(crate) tool_starts: Arc<Mutex<Vec<ToolStartEvent>>>,
    /// Records every `Channel::notify_foreground_subagent_completed` call as
    /// `(task_id, name, success)`, in order — lets tests assert on TUI-completion-event count
    /// and content (e.g. that a durable replay does not re-fire it, #6027).
    pub(crate) notify_completed_calls: Arc<Mutex<Vec<(String, String, bool)>>>,
    /// Records every `Channel::notify_background_subagent_completed` call as
    /// `(task_id, name, success)`, in order — lets tests assert that background sub-agent
    /// completions notify the view layer even though the parent turn was not blocking on
    /// them (#6570).
    pub(crate) notify_background_completed_calls: Arc<Mutex<Vec<(String, String, bool)>>>,
    pub(crate) exit_supported: bool,
    pub(crate) between_turn_delivery: bool,
    pub(crate) block_when_empty: bool,
    pub(crate) from_bot: bool,
    pub(crate) input_sanitization_required: bool,
    /// When `true`, `send()` fails with `ChannelError::ChannelClosed` instead of recording the
    /// message — simulates a disconnected adapter (closed mpsc receiver, dropped
    /// Telegram/Discord connection) for testing that callers do not depend on the notification
    /// send succeeding (#5717).
    pub(crate) fail_send: bool,
}

impl MockChannel {
    pub(crate) fn new(messages: Vec<String>) -> Self {
        Self {
            messages: Arc::new(Mutex::new(messages)),
            sent: Arc::new(Mutex::new(Vec::new())),
            chunks: Arc::new(Mutex::new(Vec::new())),
            confirmations: Arc::new(Mutex::new(Vec::new())),
            confirmed_prompts: Arc::new(Mutex::new(Vec::new())),
            statuses: Arc::new(Mutex::new(Vec::new())),
            queue_counts: Arc::new(Mutex::new(Vec::new())),
            usage_events: Arc::new(Mutex::new(Vec::new())),
            tool_starts: Arc::new(Mutex::new(Vec::new())),
            notify_completed_calls: Arc::new(Mutex::new(Vec::new())),
            notify_background_completed_calls: Arc::new(Mutex::new(Vec::new())),
            exit_supported: true,
            between_turn_delivery: true,
            block_when_empty: false,
            from_bot: false,
            input_sanitization_required: false,
            fail_send: false,
        }
    }

    /// Make every call to `Channel::send` fail with `ChannelError::ChannelClosed` (#5717).
    pub(crate) fn with_failing_send(mut self) -> Self {
        self.fail_send = true;
        self
    }

    pub(crate) fn without_exit_support(mut self) -> Self {
        self.exit_supported = false;
        self
    }

    #[cfg(feature = "sqlite")]
    pub(crate) fn without_between_turn_delivery(mut self) -> Self {
        self.between_turn_delivery = false;
        self
    }

    /// Make `recv` pend forever once the scripted messages run out, so the run loop idles.
    /// `try_recv` then reports nothing, so messages only arrive through `recv` (the `LoopEvent::Message` path).
    pub(crate) fn blocking_when_empty(mut self) -> Self {
        self.block_when_empty = true;
        self
    }

    /// Mark every received message as sent by another bot.
    #[cfg(feature = "sqlite")]
    pub(crate) fn with_bot_messages(mut self) -> Self {
        self.from_bot = true;
        self
    }

    /// Simulates a bot-adapter channel (Telegram/Discord/Slack) whose input is external and
    /// untrusted, exercising the `Channel::requires_input_sanitization` central-loop path.
    pub(crate) fn with_input_sanitization_required(mut self) -> Self {
        self.input_sanitization_required = true;
        self
    }

    pub(crate) fn with_confirmations(mut self, confirmations: Vec<bool>) -> Self {
        self.confirmations = Arc::new(Mutex::new(confirmations));
        self
    }

    pub(crate) fn sent_messages(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }

    pub(crate) fn confirmed_prompts(&self) -> Vec<String> {
        self.confirmed_prompts.lock().unwrap().clone()
    }

    pub(crate) fn usage_events(&self) -> Vec<UsageEvent> {
        self.usage_events.lock().unwrap().clone()
    }

    pub(crate) fn notify_completed_calls(&self) -> Vec<(String, String, bool)> {
        self.notify_completed_calls.lock().unwrap().clone()
    }

    pub(crate) fn notify_background_completed_calls(&self) -> Vec<(String, String, bool)> {
        self.notify_background_completed_calls
            .lock()
            .unwrap()
            .clone()
    }
}

impl Channel for MockChannel {
    async fn recv(&mut self) -> Result<Option<ChannelMessage>, crate::channel::ChannelError> {
        let next = {
            let mut msgs = self.messages.lock().unwrap();
            (!msgs.is_empty()).then(|| msgs.remove(0))
        };
        match next {
            None if self.block_when_empty => std::future::pending().await,
            None => Ok(None),
            Some(text) => Ok(Some(ChannelMessage {
                text,
                attachments: vec![],
                is_guest_context: false,
                is_from_bot: self.from_bot,
                owner_key: None,
            })),
        }
    }

    fn try_recv(&mut self) -> Option<ChannelMessage> {
        if self.block_when_empty {
            return None;
        }
        let mut msgs = self.messages.lock().unwrap();
        if msgs.is_empty() {
            None
        } else {
            Some(ChannelMessage {
                text: msgs.remove(0),
                attachments: vec![],
                is_guest_context: false,
                is_from_bot: false,
                owner_key: None,
            })
        }
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "send implements the trait-required async signature while completing synchronously"
    )]
    async fn send(&mut self, text: &str) -> Result<(), crate::channel::ChannelError> {
        if self.fail_send {
            return Err(crate::channel::ChannelError::ChannelClosed);
        }
        self.sent.lock().unwrap().push(text.to_string());
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "send_chunk implements the trait-required async signature while completing synchronously"
    )]
    async fn send_chunk(&mut self, chunk: &str) -> Result<(), crate::channel::ChannelError> {
        self.chunks.lock().unwrap().push(chunk.to_string());
        Ok(())
    }

    fn flush_chunks(
        &mut self,
    ) -> impl std::future::Future<Output = Result<(), crate::channel::ChannelError>> + Send {
        std::future::ready(Ok(()))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "send_status implements the trait-required async signature while completing synchronously"
    )]
    async fn send_status(
        &mut self,
        text: &crate::channel::StatusText,
    ) -> Result<(), crate::channel::ChannelError> {
        self.statuses.lock().unwrap().push(text.to_string());
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "send_usage implements the trait-required async signature while completing synchronously"
    )]
    async fn send_usage(
        &mut self,
        usage: zeph_llm::provider::TokenUsage,
        _context_window: u64,
        _cost_cents: zeph_common::money::Cents,
    ) -> Result<(), crate::channel::ChannelError> {
        self.usage_events.lock().unwrap().push(UsageEvent {
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
        });
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "send_queue_count implements the trait-required async signature while completing synchronously"
    )]
    async fn send_queue_count(&mut self, count: usize) -> Result<(), crate::channel::ChannelError> {
        self.queue_counts.lock().unwrap().push(count);
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "send_tool_start implements the trait-required async signature while completing synchronously"
    )]
    async fn send_tool_start(
        &mut self,
        event: ToolStartEvent,
    ) -> Result<(), crate::channel::ChannelError> {
        self.tool_starts.lock().unwrap().push(event);
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "confirm implements the trait-required async signature while completing synchronously"
    )]
    async fn confirm(&mut self, prompt: &str) -> Result<bool, crate::channel::ChannelError> {
        self.confirmed_prompts
            .lock()
            .unwrap()
            .push(prompt.to_owned());
        let mut confs = self.confirmations.lock().unwrap();
        Ok(if confs.is_empty() {
            true
        } else {
            confs.remove(0)
        })
    }

    fn supports_exit(&self) -> bool {
        self.exit_supported
    }

    fn delivers_between_turns(&self) -> bool {
        self.between_turn_delivery
    }

    fn requires_input_sanitization(&self) -> bool {
        self.input_sanitization_required
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "notify_foreground_subagent_completed implements the trait-required async signature while completing synchronously"
    )]
    async fn notify_foreground_subagent_completed(
        &mut self,
        id: &str,
        name: &str,
        success: bool,
    ) -> Result<(), crate::channel::ChannelError> {
        self.notify_completed_calls
            .lock()
            .unwrap()
            .push((id.to_owned(), name.to_owned(), success));
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "notify_background_subagent_completed implements the trait-required async signature while completing synchronously"
    )]
    async fn notify_background_subagent_completed(
        &mut self,
        id: &str,
        name: &str,
        success: bool,
    ) -> Result<(), crate::channel::ChannelError> {
        self.notify_background_completed_calls
            .lock()
            .unwrap()
            .push((id.to_owned(), name.to_owned(), success));
        Ok(())
    }
}

/// A [`Channel`] whose `recv()` never resolves.
///
/// Unlike `MockChannel` — whose `recv()` on an empty message queue resolves *immediately* to
/// `Ok(None)` (i.e. "closed") — this channel keeps `next_event()`'s `channel.recv()` branch of
/// `tokio::select!` permanently pending. Tests that need to observe a specific non-channel
/// `tokio::select!` arm (e.g. a periodic tick) in isolation, without racing against the
/// immediately-ready channel-closed branch, should use this instead of an empty `MockChannel`.
pub(crate) struct PendingChannel;

impl Channel for PendingChannel {
    async fn recv(&mut self) -> Result<Option<ChannelMessage>, crate::channel::ChannelError> {
        std::future::pending().await
    }

    fn send(
        &mut self,
        _text: &str,
    ) -> impl std::future::Future<Output = Result<(), crate::channel::ChannelError>> + Send {
        std::future::ready(Ok(()))
    }

    fn send_chunk(
        &mut self,
        _chunk: &str,
    ) -> impl std::future::Future<Output = Result<(), crate::channel::ChannelError>> + Send {
        std::future::ready(Ok(()))
    }

    fn flush_chunks(
        &mut self,
    ) -> impl std::future::Future<Output = Result<(), crate::channel::ChannelError>> + Send {
        std::future::ready(Ok(()))
    }
}

pub(crate) struct MockToolExecutor {
    outputs: Arc<Mutex<Vec<ToolOutputResult>>>,
    pub(crate) captured_env: Arc<Mutex<Vec<EnvSnapshot>>>,
    definitions: Vec<zeph_tools::registry::ToolDef>,
    delay_ms: u64,
    /// Number of `execute_tool_call` invocations, shared so tests can read it after the
    /// executor is moved into an agent.
    pub(crate) call_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl MockToolExecutor {
    pub(crate) fn new(outputs: Vec<ToolOutputResult>) -> Self {
        Self {
            outputs: Arc::new(Mutex::new(outputs)),
            captured_env: Arc::new(Mutex::new(Vec::new())),
            definitions: Vec::new(),
            delay_ms: 0,
            call_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    pub(crate) fn no_tools() -> Self {
        Self::new(vec![Ok(None)])
    }

    /// Executor that returns a single successful tool output with the given summary.
    pub(crate) fn with_output(
        tool_name: impl Into<zeph_tools::ToolName>,
        summary: impl Into<String>,
    ) -> Self {
        let output = ToolOutput {
            tool_name: tool_name.into(),
            summary: summary.into(),
            blocks_executed: 1,
            filter_stats: None,
            diff: None,
            streamed: false,
            terminal_id: None,
            locations: None,
            raw_response: None,
            claim_source: None,
            ..Default::default()
        };
        Self::new(vec![Ok(Some(output))])
    }

    /// Attach tool definitions returned by `tool_definitions()`/`tool_definitions_erased()`, for
    /// tests that need a schema lookup (e.g. the parameter-reformat phase, #5453).
    pub(crate) fn with_definitions(
        mut self,
        definitions: Vec<zeph_tools::registry::ToolDef>,
    ) -> Self {
        self.definitions = definitions;
        self
    }

    /// Advertise tools named `ids` as definitions. The native tool loop only accepts calls to
    /// tools offered in its frozen turn set, so a test that makes the model call a tool must
    /// advertise it.
    pub(crate) fn advertising(self, ids: &[&'static str]) -> Self {
        self.with_definitions(ids.iter().map(|id| test_tool_def(id)).collect())
    }

    /// Sleep for `ms` milliseconds before returning a dispatch result, so timing-sensitive
    /// tests (e.g. the reformat-phase whole-phase budget guard, #5453) can advance real
    /// wall-clock time deterministically without a background sleep of their own.
    pub(crate) fn with_delay(mut self, ms: u64) -> Self {
        self.delay_ms = ms;
        self
    }
}

impl ToolExecutor for MockToolExecutor {
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "execute implements the trait-required async signature while completing synchronously"
    )]
    async fn execute(&self, _response: &str) -> Result<Option<ToolOutput>, ToolError> {
        let mut outputs = self.outputs.lock().unwrap();
        if outputs.is_empty() {
            Ok(None)
        } else {
            outputs.remove(0)
        }
    }

    async fn execute_tool_call(
        &self,
        _call: &zeph_tools::executor::ToolCall,
    ) -> Result<Option<ToolOutput>, ToolError> {
        self.call_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
        }
        let mut outputs = self.outputs.lock().unwrap();
        if outputs.is_empty() {
            Ok(None)
        } else {
            outputs.remove(0)
        }
    }

    fn set_skill_env(&self, env: Option<std::collections::HashMap<String, String>>) {
        self.captured_env.lock().unwrap().push(env);
    }

    fn tool_definitions(&self) -> Vec<zeph_tools::registry::ToolDef> {
        self.definitions.clone()
    }
    zeph_tools::tool_executor_no_inner_defaults!();
}

/// Minimal tool definition for tests that only need the tool to be offered to the model.
pub(crate) fn test_tool_def(id: &'static str) -> zeph_tools::registry::ToolDef {
    zeph_tools::registry::ToolDef {
        id: id.into(),
        description: "test tool".into(),
        schema: schemars::Schema::default(),
        invocation: zeph_tools::registry::InvocationHint::ToolCall,
        output_schema: None,
        server_id: None,
    }
}

/// MCP tool `github`/`create_issue` as the real registry produces it.
pub(crate) fn github_mcp_tool() -> zeph_mcp::McpTool {
    zeph_mcp::McpTool {
        server_id: "github".into(),
        name: "create_issue".into(),
        description: String::new(),
        input_schema: serde_json::json!({}),
        output_schema: None,
        security_meta: zeph_config::mcp_security::ToolSecurityMeta::default(),
    }
}

/// The sanitized dispatch id of [`github_mcp_tool`] and a registry containing it.
pub(crate) fn github_mcp_tool_ids() -> (String, zeph_tools::McpToolIds) {
    let tool = github_mcp_tool();
    let id = tool.sanitized_id();
    assert_eq!(id, "github_create_issue");
    let mut ids = zeph_tools::McpToolIds::default();
    ids.insert(id.as_str().into(), tool.server_id);
    (id, ids)
}

/// Resolved classification of an unregistered native local tool.
pub(crate) fn local_resolved_source() -> zeph_tools::ResolvedToolSource {
    zeph_tools::ResolvedToolSource::resolve(
        "bash",
        None,
        None,
        &zeph_tools::McpToolIds::default(),
        zeph_tools::BodyAuthor::Tool,
    )
}

/// Executor-side definition of an MCP tool, as `McpToolExecutor::tool_definitions` reports it.
pub(crate) fn mcp_tool_def(id: &str, server_id: &str) -> zeph_tools::registry::ToolDef {
    zeph_tools::registry::ToolDef {
        id: id.to_owned().into(),
        description: "mcp tool".into(),
        schema: schemars::Schema::default(),
        invocation: zeph_tools::registry::InvocationHint::ToolCall,
        output_schema: None,
        server_id: Some(server_id.into()),
    }
}

pub(crate) fn create_test_registry() -> SkillRegistry {
    let temp_dir = tempfile::tempdir().unwrap();
    let skill_dir = temp_dir.path().join("test-skill");
    std::fs::create_dir(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: test-skill\ndescription: A test skill\n---\nTest skill body",
    )
    .unwrap();
    SkillRegistry::load(&[temp_dir.path().to_path_buf()])
}

/// A model switch to `provider` under names no configured entry has.
pub(crate) fn pending_switch(provider: AnyProvider) -> crate::PendingModelSwitch {
    crate::PendingModelSwitch::Model {
        provider,
        provider_name: "switched".to_owned(),
        model: "switched-model".to_owned(),
    }
}
