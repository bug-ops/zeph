// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `HuggingFace` Candle local inference backend (feature: `candle`).
//!
//! [`CandleProvider`] runs quantized or full-precision language models entirely
//! in-process via the [candle](https://github.com/huggingface/candle) tensor library.
//! No network calls are made after the initial model download from `HuggingFace` Hub.
//!
//! # Architecture
//!
//! A single OS thread — the **inference worker** — owns the model weights and
//! runs the generation loop. All async callers dispatch [`InferenceRequest`]s over
//! a bounded channel (`WORKER_CHANNEL_CAPACITY = 4`) and await a oneshot reply.
//! This prevents concurrent GPU access and applies natural backpressure.
//!
//! # Streaming
//!
//! Streaming is simulated: the worker generates all tokens synchronously, then
//! the response is replayed to the caller in 32-byte chunks via a `mpsc` channel.
//! True token-by-token streaming would require invasive changes to the worker loop
//! and is deferred post-v1.0.
//!
//! # Configuration
//!
//! ```toml
//! [[llm.providers]]
//! name = "local-candle"
//! type = "candle"
//! repo_id = "microsoft/Phi-3-mini-4k-instruct"
//! embedding_repo = "sentence-transformers/all-MiniLM-L6-v2"
//! device = "metal"        # "cpu" | "cuda" | "metal"
//! ```
//!
//! # Examples
//!
//! ```rust,no_run
//! # #[cfg(feature = "candle")]
//! # fn example() -> Result<(), zeph_llm::LlmError> {
//! use zeph_llm::candle_provider::{CandleProvider, Device};
//! use zeph_llm::candle_provider::loader::ModelSource;
//! use zeph_llm::candle_provider::template::ChatTemplate;
//! use zeph_llm::candle_provider::generate::GenerationConfig;
//!
//! let source = ModelSource::HuggingFace {
//!     repo_id: "microsoft/Phi-3-mini-4k-instruct".into(),
//!     filename: None,
//!     sha256: None, // set to verify the downloaded weights before loading
//! };
//! let provider = CandleProvider::new(
//!     &source,
//!     ChatTemplate::Phi3,
//!     GenerationConfig::default(),
//!     Some("sentence-transformers/all-MiniLM-L6-v2"),
//!     None, // no embedding-model hash pinned
//!     None, // no HF token needed for public models
//!     Device::Cpu,
//! )?;
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "candle"))]
//! # fn example() {}
//! ```

pub mod embed;
pub mod generate;
pub mod loader;
pub mod template;
pub mod worker;

pub use candle_core::Device;

use std::time::Duration;
use tokenizers::Tokenizer;
use zeph_common::text::{ByteLimit, truncate_to_bytes_ref};

use crate::error::LlmError;

use self::embed::EmbedModel;
use self::generate::GenerationConfig;
use self::loader::{LoadedModel, ModelSource, load_chat_model};
use self::template::ChatTemplate;
use self::worker::{
    DEFAULT_INFERENCE_TIMEOUT_SECS, InferenceRequest, InferenceWorker, WorkerConfig,
};
use crate::provider::{ChatStream, LlmProvider, Message, StreamChunk};

/// Bounded channel capacity for inference requests.
///
/// At most 4 requests may be queued. Callers block (async) when full, providing
/// natural backpressure.  Capacity 4 covers the concurrent `chat` + `chat_stream`
/// + speculative calls edge case without unbounded growth.
const WORKER_CHANNEL_CAPACITY: usize = 4;

/// [`LlmProvider`] backed by `HuggingFace` Candle local inference.
///
/// Model weights are loaded once at construction time. All inference calls are
/// dispatched to a dedicated single-threaded worker to prevent concurrent GPU access.
///
/// Clone is cheap — both the original and clone share the same underlying worker
/// (via `Arc<Sender>`). The original instance owns the worker's `JoinHandle`.
pub struct CandleProvider {
    worker: InferenceWorker,
    tokenizer: std::sync::Arc<Tokenizer>,
    eos_token_id: u32,
    template: ChatTemplate,
    generation_config: GenerationConfig,
    embed_model: Option<std::sync::Arc<EmbedModel>>,
    device: Device,
    /// Name reported by [`LlmProvider::name`]. Defaults to `"candle"`; set the TOML-configured
    /// `name` via [`with_provider_name`](Self::with_provider_name) so that router reputation
    /// tracking and provider selection can distinguish between multiple configured Candle
    /// instances (#5892).
    provider_name: String,
    /// Model identifier reported by [`LlmProvider::model_identifier`], derived once from
    /// the [`ModelSource`](crate::candle_provider::loader::ModelSource) at construction time.
    model_id: String,
}

impl std::fmt::Debug for CandleProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CandleProvider")
            .field("template", &self.template)
            .field("generation_config", &self.generation_config)
            .field("device", &format!("{:?}", self.device))
            .field("embed_model", &self.embed_model)
            .field("provider_name", &self.provider_name)
            .field("model_id", &self.model_id)
            .finish_non_exhaustive()
    }
}

impl Clone for CandleProvider {
    fn clone(&self) -> Self {
        Self {
            // Clone the Sender — both copies route to the same worker.
            worker: InferenceWorker {
                tx: self.worker.tx.clone(),
                inference_timeout: self.worker.inference_timeout,
                // None on clones: the original InferenceWorker owns the JoinHandle.
                guard: None,
            },
            tokenizer: std::sync::Arc::clone(&self.tokenizer),
            eos_token_id: self.eos_token_id,
            template: self.template,
            generation_config: self.generation_config.clone(),
            embed_model: self.embed_model.clone(),
            device: self.device.clone(),
            provider_name: self.provider_name.clone(),
            model_id: self.model_id.clone(),
        }
    }
}

impl CandleProvider {
    pub(crate) fn cap_max_tokens(&mut self, cap: std::num::NonZeroU32) {
        let cap = usize::try_from(cap.get()).unwrap_or(usize::MAX);
        self.generation_config.max_tokens = self.generation_config.max_tokens.min(cap);
    }

    /// Create a new `CandleProvider` from a model source.
    ///
    /// # Errors
    ///
    /// Returns an error if model loading or embedding model initialization fails.
    pub fn new(
        source: &ModelSource,
        template: ChatTemplate,
        generation_config: GenerationConfig,
        embedding_repo: Option<&str>,
        embedding_sha256: Option<&str>,
        hf_token: Option<&str>,
        device: Device,
    ) -> Result<Self, LlmError> {
        Self::new_with_timeout(
            source,
            template,
            generation_config,
            embedding_repo,
            embedding_sha256,
            hf_token,
            device,
            Duration::from_secs(DEFAULT_INFERENCE_TIMEOUT_SECS),
        )
    }

    /// Create a new `CandleProvider` with a custom inference timeout.
    ///
    /// # Errors
    ///
    /// Returns an error if model loading or embedding model initialization fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "new_with_timeout This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type"
    )]
    pub fn new_with_timeout(
        source: &ModelSource,
        template: ChatTemplate,
        generation_config: GenerationConfig,
        embedding_repo: Option<&str>,
        embedding_sha256: Option<&str>,
        hf_token: Option<&str>,
        device: Device,
        inference_timeout: Duration,
    ) -> Result<Self, LlmError> {
        let model_id = source.model_id();
        let LoadedModel {
            weights,
            tokenizer,
            eos_token_id,
        } = load_chat_model(source, hf_token, &device)?;

        let embed_model = if let Some(repo) = embedding_repo {
            Some(std::sync::Arc::new(EmbedModel::load(
                repo,
                hf_token,
                &device,
                embedding_sha256,
            )?))
        } else {
            None
        };

        let tokenizer = std::sync::Arc::new(tokenizer);
        let worker = InferenceWorker::spawn(
            WorkerConfig {
                weights,
                tokenizer: std::sync::Arc::clone(&tokenizer),
                eos_token_id,
                template,
                generation_config: generation_config.clone(),
                device: device.clone(),
            },
            WORKER_CHANNEL_CAPACITY,
            inference_timeout,
        );

        Ok(Self {
            worker,
            tokenizer,
            eos_token_id,
            template,
            generation_config,
            embed_model,
            device,
            provider_name: "candle".to_owned(),
            model_id,
        })
    }

    /// Set the name reported by [`LlmProvider::name`].
    ///
    /// Populate this from the TOML-configured `name` field of the `[[llm.providers]]` entry
    /// so that router reputation tracking and generic embed-provider selection can
    /// distinguish between multiple configured Candle instances. Without this, every
    /// `CandleProvider` reports the same literal `"candle"`, which corrupts per-provider
    /// availability tracking and embed routing when more than one Candle entry is configured.
    #[must_use]
    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.provider_name = name.into();
        self
    }

    /// Return a short string identifying the compute device: `"cpu"`, `"cuda"`, or `"metal"`.
    #[must_use]
    pub fn device_name(&self) -> &'static str {
        match &self.device {
            Device::Cpu => "cpu",
            Device::Cuda(_) => "cuda",
            Device::Metal(_) => "metal",
        }
    }

    /// Send an inference request to the worker and await the result.
    ///
    /// Applies `inference_timeout` to both the channel send and the oneshot recv.
    /// Maps `RecvError` (worker panic / drop) to `LlmError::Inference`.
    #[tracing::instrument(
        name = "llm.candle.dispatch",
        skip_all,
        fields(provider = self.name(), device = self.device_name())
    )]
    async fn dispatch(&self, messages: Vec<Message>) -> Result<String, LlmError> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let req = InferenceRequest {
            messages,
            reply: reply_tx,
        };

        // M2: bounded send with timeout — blocks if channel is full.
        tokio::time::timeout(self.worker.inference_timeout, self.worker.tx.send(req))
            .await
            .map_err(|_| LlmError::Inference("inference worker send timed out".into()))?
            .map_err(|_| LlmError::Inference("inference worker channel closed".into()))?;

        // M2: bounded recv with timeout — blocks until worker replies.
        let output = tokio::time::timeout(self.worker.inference_timeout, reply_rx)
            .await
            .map_err(|_| LlmError::Inference("inference worker reply timed out".into()))?
            // M1: RecvError means the worker panicked or was dropped.
            .map_err(|_| LlmError::Inference("inference worker died".into()))??;

        tracing::debug!("generated {} token(s)", output.tokens_generated);
        Ok(output.text)
    }
}

impl LlmProvider for CandleProvider {
    fn last_response_usage(&self) -> Option<crate::provider::ResponseUsage> {
        None
    }

    #[tracing::instrument(
        name = "llm.candle.chat",
        skip_all,
        fields(provider = self.name(), device = self.device_name())
    )]
    async fn chat(&self, messages: &[Message]) -> Result<String, LlmError> {
        self.dispatch(messages.to_vec()).await
    }

    // NOTE: MVP fake streaming — generates all tokens then chunks into 32-byte slices.
    // No spawn needed: text is fully available before streaming begins, so we yield
    // pre-built chunks via tokio_stream::iter (structured concurrency, no JoinHandle).
    #[tracing::instrument(
        name = "llm.candle.chat_stream",
        skip_all,
        fields(provider = self.name(), device = self.device_name())
    )]
    async fn chat_stream(&self, messages: &[Message]) -> Result<ChatStream, LlmError> {
        let text = self.dispatch(messages.to_vec()).await?;
        let mut chunks: Vec<Result<StreamChunk, LlmError>> = Vec::new();
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let chunk = truncate_to_bytes_ref(rest, ByteLimit::new(32));
            chunks.push(Ok(StreamChunk::Content(chunk.to_string())));
            rest = rest.get(chunk.len()..).unwrap_or_default();
        }
        Ok(Box::pin(tokio_stream::iter(chunks)))
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    // Explicit override, not reliance on the trait default: CandleProvider has no
    // chat_with_tools() implementation, so this must stay false even if the default changes.
    fn supports_tool_use(&self) -> bool {
        false
    }

    // Explicit override, not reliance on the trait default: candle_provider/mod.rs has no
    // image/vision handling, so this must stay false even if the default changes.
    fn supports_vision(&self) -> bool {
        false
    }

    #[tracing::instrument(
        name = "llm.candle.embed",
        skip_all,
        fields(provider = self.name(), device = self.device_name())
    )]
    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        let Some(ref embed_model) = self.embed_model else {
            return Err(LlmError::EmbedUnsupported {
                provider: "candle".into(),
            });
        };
        let model = embed_model.clone();
        let text = text.to_owned();
        // One-shot CPU-bound call immediately awaited — direct spawn_blocking is correct
        // (same pattern as zeph-db/zeph-vault; no dropped JoinHandle, no long-lived service).
        tokio::task::spawn_blocking(move || model.embed_sync(&text))
            .await
            .map_err(|e| LlmError::Inference(format!("candle embedding task failed: {e}")))?
    }

    fn supports_embeddings(&self) -> bool {
        self.embed_model.is_some()
    }

    fn name(&self) -> &str {
        &self.provider_name
    }

    fn model_identifier(&self) -> &str {
        &self.model_id
    }
}
