// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Usage reporting at the provider boundary.
//!
//! [`MeteredProvider`] wraps an [`AnyProvider`] so every `chat*` call reports the usage of the
//! request it made to a [`UsageSink`], without the call site having to remember to. It is the
//! single accounting point for calls made on behalf of subsystems that do not keep their own
//! books: memory, skills, learning, quality and so on.
//!
//! A metered provider accounts for itself, so [`CallUsage::from_provider`] returns `None` for
//! it: a call site that bills explicitly can never bill such a call a second time.
//!
//! Embedding calls pass through this wrapper unchanged: the backend reports them itself, to the
//! sink set with [`AnyProvider::with_embed_usage_sink`].
//!
//! [`CallUsage::from_provider`]: crate::CallUsage::from_provider

use std::fmt;
use std::mem::DropGuard;
use std::time::Instant;

use futures::StreamExt as _;

use crate::LlmError;
use crate::any::AnyProvider;
use crate::provider::{
    ChatExtras, ChatResponse, ChatStream, LlmProvider, Message, ResponseUsage, ToolDefinition,
};
use crate::provider_dyn::LlmProviderDyn;
use crate::sse::ToolSseStream;
use crate::usage::{UsageSink, UsageTracker, report_call_usage};

/// Wraps an [`AnyProvider`] so that every `chat*` call reports its usage to a [`UsageSink`].
///
/// Each call runs on a clone with a usage slot of its own, so concurrent calls never read each
/// other's usage. Built via [`AnyProvider::metered`].
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use zeph_llm::UsageSink;
/// use zeph_llm::any::AnyProvider;
/// use zeph_llm::ollama::OllamaProvider;
///
/// let provider = AnyProvider::Ollama(OllamaProvider::new(
///     "http://localhost:11434",
///     "llama3.2".into(),
///     "nomic-embed-text".into(),
/// ));
/// let sink: UsageSink = Arc::new(|call| println!("{}: {:?}", call.model, call.usage));
/// assert!(provider.metered(sink).is_metered());
/// ```
#[derive(Clone)]
pub struct MeteredProvider {
    pub(crate) inner: Box<AnyProvider>,
    pub(crate) sink: UsageSink,
    tracker: UsageTracker,
}

impl fmt::Debug for MeteredProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeteredProvider")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl MeteredProvider {
    pub(crate) fn new(inner: AnyProvider, sink: UsageSink) -> Self {
        Self {
            inner: Box::new(inner),
            sink,
            tracker: UsageTracker::default(),
        }
    }

    /// Return the wrapped provider, discarding the metering layer.
    #[must_use]
    pub fn inner(&self) -> &AnyProvider {
        &self.inner
    }

    fn call_instance(&self) -> AnyProvider {
        self.inner.as_ref().clone().with_own_usage_slot()
    }

    /// The instance for one call, reporting its usage when dropped: after the call returns, or
    /// when the caller gives up on it, since a cancelled call may already have been billed.
    fn call_guard(&self) -> DropGuard<AnyProvider, impl FnOnce(AnyProvider) + Send + '_> {
        let started = Instant::now();
        DropGuard::new(self.call_instance(), move |call| {
            self.tracker.record(LlmProvider::last_response_usage(&call));
            if let Some(ms) = LlmProvider::last_ttft_ms(&call) {
                self.tracker.record_ttft(ms);
            }
            report_call_usage(Some(&self.sink), &call, started);
        })
    }

    /// The instance for one streamed call. Usage is final only once the stream ends, so the
    /// guard travels with the stream and reports when it is dropped, consumed or not.
    fn stream_guard(&self) -> DropGuard<AnyProvider, impl FnOnce(AnyProvider) + Send + 'static> {
        let started = Instant::now();
        let sink = UsageSink::clone(&self.sink);
        DropGuard::new(self.call_instance(), move |call| {
            report_call_usage(Some(&sink), &call, started);
        })
    }

    pub(crate) async fn chat_with_tools_stream(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ToolSseStream, LlmError> {
        let guard = self.stream_guard();
        let stream = Box::pin(guard.chat_with_tools_stream(messages, tools)).await?;
        Ok(Box::pin(stream.map(move |event| {
            let _report_on_drop = &guard;
            event
        })))
    }
}

impl LlmProvider for MeteredProvider {
    fn context_window(&self) -> Option<usize> {
        LlmProvider::context_window(self.inner.as_ref())
    }

    // The calls below go through `LlmProviderDyn` for the same opaque-type-cycle reason as in
    // `MaskedProvider`.

    async fn chat(&self, messages: &[Message]) -> Result<String, LlmError> {
        let call = self.call_guard();
        LlmProviderDyn::chat(&*call, messages).await
    }

    async fn chat_with_extras(
        &self,
        messages: &[Message],
    ) -> Result<(String, ChatExtras), LlmError> {
        let call = self.call_guard();
        LlmProviderDyn::chat_with_extras(&*call, messages).await
    }

    async fn chat_stream(&self, messages: &[Message]) -> Result<ChatStream, LlmError> {
        let guard = self.stream_guard();
        let stream = LlmProviderDyn::chat_stream(&*guard, messages).await?;
        Ok(Box::pin(stream.map(move |item| {
            let _report_on_drop = &guard;
            item
        })))
    }

    #[tracing::instrument(name = "llm.metered.chat_typed", skip_all)]
    async fn chat_typed<T>(&self, messages: &[Message]) -> Result<T, LlmError>
    where
        T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static,
        Self: Sized,
    {
        let call = self.call_guard();
        LlmProviderDyn::chat_typed_boxed::<T>(&*call, messages).await
    }

    async fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ChatResponse, LlmError> {
        let call = self.call_guard();
        LlmProviderDyn::chat_with_tools(&*call, messages, tools).await
    }

    async fn chat_with_tools_extras(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<(ChatResponse, ChatExtras), LlmError> {
        let call = self.call_guard();
        LlmProviderDyn::chat_with_tools_extras(&*call, messages, tools).await
    }

    fn supports_streaming(&self) -> bool {
        LlmProvider::supports_streaming(self.inner.as_ref())
    }

    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        LlmProviderDyn::embed(self.inner.as_ref(), text).await
    }

    async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, LlmError> {
        LlmProviderDyn::embed_batch(self.inner.as_ref(), texts).await
    }

    fn supports_embeddings(&self) -> bool {
        LlmProvider::supports_embeddings(self.inner.as_ref())
    }

    fn name(&self) -> &str {
        LlmProvider::name(self.inner.as_ref())
    }

    fn model_identifier(&self) -> &str {
        LlmProvider::model_identifier(self.inner.as_ref())
    }

    fn effective_model_identifier(&self) -> &str {
        LlmProvider::effective_model_identifier(self.inner.as_ref())
    }

    fn supports_structured_output(&self) -> bool {
        LlmProvider::supports_structured_output(self.inner.as_ref())
    }

    fn supports_vision(&self) -> bool {
        LlmProvider::supports_vision(self.inner.as_ref())
    }

    fn supports_tool_use(&self) -> bool {
        LlmProvider::supports_tool_use(self.inner.as_ref())
    }

    fn last_response_usage(&self) -> Option<ResponseUsage> {
        self.tracker.last()
    }

    fn thinking_binding(&self) -> crate::provider::ThinkingBinding {
        LlmProvider::thinking_binding(self.inner.as_ref())
    }

    fn prefix_cache(&self) -> crate::provider::PrefixCache {
        LlmProvider::prefix_cache(self.inner.as_ref())
    }

    async fn keepalive_ping(
        &self,
        req: &crate::provider::KeepaliveRequest,
    ) -> Result<crate::provider::KeepaliveOutcome, LlmError> {
        LlmProviderDyn::keepalive_ping(self.inner.as_ref(), req).await
    }

    fn last_ttft_ms(&self) -> Option<u64> {
        self.tracker.last_ttft_ms()
    }

    fn debug_request_json(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        stream: bool,
    ) -> serde_json::Value {
        LlmProvider::debug_request_json(self.inner.as_ref(), messages, tools, stream)
    }
}
