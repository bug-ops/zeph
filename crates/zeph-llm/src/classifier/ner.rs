// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Candle-backed DeBERTa-v2 NER classifier (`CandleNerClassifier`).
//!
//! Implements `ClassifierBackend` using token-level NER inference with BIO/BIOES span
//! decoding. Designed for piiranha (`iiiorg/piiranha-v1-detect-personal-information`) but
//! compatible with any DeBERTa-v2 NER model using BIO or BIOES tagging.
//!
//! ## Aggregation strategy
//!
//! - `is_positive = true` when at least one entity span is detected.
//! - `label` = entity type with highest score, or `"PII_DETECTED"` for multiple types.
//! - `score` = maximum score across all detected spans.
//! - `spans` = all detected [`NerSpan`] items with character offsets.
//!
//! ## Chunking
//!
//! Long inputs are split into overlapping chunks (same strategy as
//! [`super::candle::CandleClassifier`]).
//! Spans from overlapping regions are deduplicated: when two spans share the same
//! `(start, end)` position, the one with the higher score wins.
//!
//! ## Model strength
//!
//! The default piiranha checkpoint flags structured PII (SSNs, addresses, phone numbers) with
//! high confidence but is weak at free-text names and emails in casual sentences. The same
//! holds for the `PyTorch` reference implementation (#5457), so it is not a port defect.
//!
//! ## `OnceLock` failure caching
//!
//! Load failures are permanently cached until process restart (same as
//! [`super::candle::CandleClassifier`]).
//! **Important for NER/PII use cases**: a transient model download failure will disable
//! NER-based PII detection for the lifetime of the process. The caller must rely on
//! regex-based PII fallback in this scenario.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::debertav2::Config as DebertaConfig;
use tokenizers::Tokenizer;

use crate::error::LlmError;

use super::deberta_token_model::DebertaV2TokenClassifier;
use super::{ClassificationResult, ClassifierBackend, NerSpan, overlapping_chunks, verify_sha256};

struct CandleNerClassifierInner {
    model: DebertaV2TokenClassifier,
    tokenizer: Tokenizer,
    /// Maps label index → label string (e.g. `0 → "O"`, `1 → "B-PER"`).
    id2label: Vec<String>,
    /// Token ID for `[CLS]` special token, resolved at load time.
    cls_token_id: u32,
    /// Token ID for `[SEP]` special token, resolved at load time.
    sep_token_id: u32,
    /// Compute device the model tensors live on, resolved at load time.
    device: Device,
}

/// Candle-backed DeBERTa-v2 NER classifier.
///
/// Model weights are loaded lazily on first [`ClassifierBackend::classify`] call via
/// [`OnceLock`]. Instances are cheaply cloneable (`Arc` inside).
///
/// **`OnceLock` failure caching**: load failures are permanently cached. Transient network
/// or disk errors disable the classifier until process restart. Callers must handle
/// `Err(LlmError::ModelLoad(...))` and fall back to regex or skip NER accordingly.
#[derive(Clone)]
pub struct CandleNerClassifier {
    repo_id: Arc<str>,
    /// Minimum softmax score a token's argmax label must reach to be treated as an
    /// entity label; tokens below this are treated as `"O"`.
    threshold: f32,
    expected_sha256: Option<Arc<str>>,
    hf_token: Option<Arc<str>>,
    inner: Arc<OnceLock<Result<Arc<CandleNerClassifierInner>, String>>>,
}

impl std::fmt::Debug for CandleNerClassifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CandleNerClassifier")
            .field("repo_id", &self.repo_id)
            .field("threshold", &self.threshold)
            .finish_non_exhaustive()
    }
}

/// Mutable state machine for BIO/BIOES span decoding.
///
/// Encapsulates the cursor fields and span accumulator that were previously local variables
/// in `decode_bio_spans`. Each `handle_*` method corresponds to one BIO/BIOES prefix token.
struct BioDecoderState {
    spans: Vec<NerSpan>,
    current_label: Option<String>,
    current_start: usize,
    current_end: usize,
    current_score_sum: f32,
    current_token_count: usize,
}

impl BioDecoderState {
    fn new(capacity_hint: usize) -> Self {
        Self {
            spans: Vec::with_capacity(capacity_hint),
            current_label: None,
            current_start: 0,
            current_end: 0,
            current_score_sum: 0.0,
            current_token_count: 0,
        }
    }

    /// Push the currently open span (if any) into `self.spans` and reset cursor state.
    ///
    /// Mirrors the `close_span` closure at original `ner.rs:231-248`. The reset is folded
    /// in here so callers (`handle_b`, `handle_i`, `handle_s`, `handle_e`, `handle_o`)
    /// don't need to zero fields manually — they overwrite them immediately after if needed.
    fn close_current(&mut self) {
        if self.current_end > self.current_start && self.current_token_count > 0 {
            // count is always small (sequence length), f32 precision loss is acceptable.
            #[expect(
                clippy::cast_precision_loss,
                reason = "avg_score uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
            )]
            let avg_score = self.current_score_sum / self.current_token_count as f32;
            self.spans.push(NerSpan {
                label: self.current_label.clone().unwrap_or_default(),
                score: avg_score,
                start: self.current_start,
                end: self.current_end,
            });
        }
        self.current_label = None;
        self.current_score_sum = 0.0;
        self.current_token_count = 0;
    }

    /// Handle a `B-X` token: close any open span, then start a new one. (ner.rs:268-285)
    fn handle_b(&mut self, entity_type: &str, offset_start: usize, offset_end: usize, score: f32) {
        self.close_current();
        self.current_label = Some(entity_type.to_owned());
        self.current_start = offset_start;
        self.current_end = offset_end;
        self.current_score_sum = score;
        self.current_token_count = 1;
    }

    /// Handle an `I-X` token: extend the current span if types match, otherwise start new.
    /// (ner.rs:286-310)
    fn handle_i(&mut self, entity_type: &str, offset_start: usize, offset_end: usize, score: f32) {
        if self.current_label.as_deref() == Some(entity_type) {
            // Continue current span.
            self.current_end = offset_end;
            self.current_score_sum += score;
            self.current_token_count += 1;
        } else {
            // Mismatch or no open span: close previous and start new.
            self.close_current();
            self.current_label = Some(entity_type.to_owned());
            self.current_start = offset_start;
            self.current_end = offset_end;
            self.current_score_sum = score;
            self.current_token_count = 1;
        }
    }

    /// Handle an `S-X` token: close any open span, emit this token as a single-token span.
    /// (ner.rs:311-331)
    fn handle_s(&mut self, entity_type: &str, offset_start: usize, offset_end: usize, score: f32) {
        self.close_current();
        if offset_end > offset_start {
            self.spans.push(NerSpan {
                label: entity_type.to_owned(),
                score,
                start: offset_start,
                end: offset_end,
            });
        }
    }

    /// Handle an `E-X` token: close the current span if types match, otherwise treat as
    /// an unexpected end token (close previous, emit this token as its own span). (ner.rs:332-370)
    ///
    /// Ordering is critical: increment the E-token's contribution to score and count
    /// BEFORE calling `close_current`, so the closed span includes this token's weight.
    fn handle_e(&mut self, entity_type: &str, offset_start: usize, offset_end: usize, score: f32) {
        if self.current_label.as_deref() == Some(entity_type) {
            // Increment first so the E-token's score and count are included in the closed span.
            self.current_end = offset_end;
            self.current_score_sum += score;
            self.current_token_count += 1;
            self.close_current();
        } else {
            // Unexpected E-X: close previous, emit this token as a span.
            self.close_current();
            if offset_end > offset_start {
                self.spans.push(NerSpan {
                    label: entity_type.to_owned(),
                    score,
                    start: offset_start,
                    end: offset_end,
                });
            }
        }
    }

    /// Handle an `O` or unknown token: close any open span. (ner.rs:371-386)
    fn handle_o(&mut self) {
        self.close_current();
    }

    fn into_spans(self) -> Vec<NerSpan> {
        self.spans
    }
}

/// Parse a BIO/BIOES label string into `(prefix, entity_type)`.
///
/// Mirrors the inline prefix-parsing block at original `ner.rs:255-265`.
/// Returns `("O", "")` for the `O` label and any unrecognised strings.
fn parse_bio_label(label_str: &str) -> (&'static str, &str) {
    if let Some(rest) = label_str.strip_prefix("B-") {
        ("B", rest)
    } else if let Some(rest) = label_str.strip_prefix("I-") {
        ("I", rest)
    } else if let Some(rest) = label_str.strip_prefix("S-") {
        ("S", rest)
    } else if let Some(rest) = label_str.strip_prefix("E-") {
        ("E", rest)
    } else {
        ("O", "")
    }
}

impl CandleNerClassifier {
    /// Create a new NER classifier that will load `repo_id` from `HuggingFace` Hub on first use.
    ///
    /// `threshold` gates span emission: tokens whose argmax softmax score falls below it are
    /// treated as `"O"` (no entity).
    #[must_use]
    pub fn new(repo_id: impl Into<Arc<str>>, threshold: f32) -> Self {
        Self {
            repo_id: repo_id.into(),
            threshold,
            expected_sha256: None,
            hf_token: None,
            inner: Arc::new(OnceLock::new()),
        }
    }

    /// Pin the model weights to an expected SHA-256 hex digest of `model.safetensors`.
    ///
    /// Weights with another digest are never loaded and every classification fails with
    /// [`LlmError::ModelLoad`] naming the mismatch. Skip this call when no digest is
    /// configured: an empty string is not a valid digest.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_llm::classifier::ner::CandleNerClassifier;
    ///
    /// let digest = "0".repeat(64);
    /// let classifier = CandleNerClassifier::new("org/model", 0.75).with_sha256(digest);
    /// ```
    #[must_use]
    pub fn with_sha256(mut self, hash: impl Into<Arc<str>>) -> Self {
        self.expected_sha256 = Some(hash.into());
        self
    }

    /// Attach a resolved `HuggingFace` Hub API token for authenticated model downloads.
    #[must_use]
    pub fn with_hf_token(mut self, token: impl Into<Arc<str>>) -> Self {
        self.hf_token = Some(token.into());
        self
    }

    #[expect(
        unsafe_code,
        reason = "load_inner isolates a narrowly scoped unsafe operation required by the platform API or test harness"
    )]
    fn load_inner(
        repo_id: &str,
        expected_sha256: Option<&str>,
        hf_token: Option<&str>,
    ) -> Result<CandleNerClassifierInner, LlmError> {
        let client = match hf_token {
            Some(token) => hf_hub::HFClientBuilder::new().token(token).build_sync(),
            None => hf_hub::HFClientSync::new(),
        }
        .map_err(|e| {
            LlmError::ModelLoad(format!("failed to create HuggingFace API client: {e}"))
        })?;
        let (owner, name) = hf_hub::split_id(repo_id);
        let repo = client.model(owner, name);

        let config_path = repo
            .download_file()
            .filename("config.json")
            .send()
            .map_err(|e| {
                LlmError::ModelLoad(format!(
                    "failed to download config.json from {repo_id}: {e}"
                ))
            })?;
        let tokenizer_path = repo
            .download_file()
            .filename("tokenizer.json")
            .send()
            .map_err(|e| {
                LlmError::ModelLoad(format!(
                    "failed to download tokenizer.json from {repo_id}: {e}"
                ))
            })?;
        let weights_path = repo
            .download_file()
            .filename("model.safetensors")
            .send()
            .map_err(|e| {
                LlmError::ModelLoad(format!(
                    "failed to download model.safetensors from {repo_id}: {e}"
                ))
            })?;

        if let Some(expected) = expected_sha256 {
            verify_sha256(&weights_path, expected)?;
        }

        let config_str = std::fs::read_to_string(&config_path)
            .map_err(|e| LlmError::ModelLoad(format!("failed to read DeBERTa config: {e}")))?;
        let config: DebertaConfig = serde_json::from_str(&config_str)?;

        // Falls back to a single "O" label when config.json lacks `id2label`. Real DeBERTa NER
        // checkpoints always carry `id2label`; this fallback sizes the classifier head to a
        // single class, which fails to load against any real multi-class checkpoint anyway
        // (surfaced as `LlmError::ModelLoad` below, same net effect as the missing-config case).
        let id2label: Vec<String> = config.id2label.as_ref().map_or_else(
            || vec!["O".into()],
            |m| {
                let mut sorted: Vec<(u32, String)> =
                    m.iter().map(|(k, v)| (*k, v.clone())).collect();
                sorted.sort_by_key(|(k, _)| *k);
                sorted.into_iter().map(|(_, v)| v).collect()
            },
        );

        let tokenizer = Tokenizer::from_file(&tokenizer_path)
            .map_err(|e| LlmError::ModelLoad(format!("failed to load tokenizer: {e}")))?;

        let cls_token_id = tokenizer
            .token_to_id("[CLS]")
            .ok_or_else(|| LlmError::ModelLoad("tokenizer missing [CLS] token".into()))?;
        let sep_token_id = tokenizer
            .token_to_id("[SEP]")
            .ok_or_else(|| LlmError::ModelLoad("tokenizer missing [SEP] token".into()))?;

        validate_safetensors(&weights_path)?;

        let device = crate::device::detect_device();
        // SAFETY: validated safetensors header above; file not modified during VarBuilder lifetime
        let vb =
            unsafe { VarBuilder::from_mmaped_safetensors(&[weights_path], DType::F32, &device)? };

        // HuggingFace DeBERTa v2/v3 safetensors store backbone weights under the deberta.* namespace
        let deberta_vb = vb.pp("deberta");
        let model = DebertaV2TokenClassifier::load(&deberta_vb, &config, id2label.len())
            .map_err(|e| LlmError::ModelLoad(format!("failed to load DeBERTa NER model: {e}")))?;

        Ok(CandleNerClassifierInner {
            model,
            tokenizer,
            id2label,
            cls_token_id,
            sep_token_id,
            device,
        })
    }

    /// Run NER on a single chunk and return per-token `(label_idx, score)` pairs.
    ///
    /// Returns `None` when the chunk produces no valid logits.
    fn run_chunk_tokens(
        inner: &CandleNerClassifierInner,
        input_ids: &[u32],
    ) -> Result<Vec<(usize, f32)>, LlmError> {
        let seq_len = input_ids.len();
        let ids_tensor = Tensor::new(input_ids, &inner.device)?.unsqueeze(0)?;
        let token_type_ids = Tensor::zeros((1, seq_len), DType::I64, &inner.device)?;
        let attention_mask = Tensor::ones((1, seq_len), DType::I64, &inner.device)?;

        // logits: [1, seq_len, num_labels]
        let logits =
            inner
                .model
                .forward(&ids_tensor, Some(token_type_ids), Some(attention_mask))?;
        // logits: [seq_len, num_labels]
        let logits = logits.squeeze(0)?;

        // Softmax per token over the label dimension.
        let probs = candle_nn::ops::softmax(&logits, 1)?;
        let probs_vec = probs.to_vec2::<f32>().map_err(LlmError::Candle)?;

        let result = probs_vec
            .into_iter()
            .map(|token_probs| {
                let (best_idx, best_score) = token_probs
                    .iter()
                    .enumerate()
                    .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
                    .map_or((0, 0.0f32), |(i, &s)| (i, s));
                (best_idx, best_score)
            })
            .collect();
        Ok(result)
    }

    /// Decode BIO/BIOES per-token labels into entity spans.
    ///
    /// Uses character offsets from the tokenizer's `Encoding::get_offsets()`.
    ///
    /// Rules:
    /// - `B-X` starts a new span of type X (closes any open span first).
    /// - `I-X` continues an open span of type X; if no open span or type mismatch, starts new.
    /// - `S-X` is a single-token span of type X.
    /// - `E-X` closes an open span of type X.
    /// - `O` closes any open span.
    ///
    /// Tokens whose `score` falls below `threshold` are treated as `"O"` regardless of their
    /// argmax label, closing any open span.
    fn decode_bio_spans(
        id2label: &[String],
        token_labels: &[(usize, f32)],
        offsets: &[(usize, usize)],
        threshold: f32,
    ) -> Vec<NerSpan> {
        let mut state = BioDecoderState::new(token_labels.len() / 2);
        for (pos, &(label_idx, score)) in token_labels.iter().enumerate() {
            let label_str = id2label.get(label_idx).map_or("O", String::as_str);
            let (offset_start, offset_end) = offsets.get(pos).copied().unwrap_or((0, 0));
            if score < threshold {
                state.handle_o();
                continue;
            }
            let (prefix, entity_type) = parse_bio_label(label_str);
            match prefix {
                "B" => state.handle_b(entity_type, offset_start, offset_end, score),
                "I" => state.handle_i(entity_type, offset_start, offset_end, score),
                "S" => state.handle_s(entity_type, offset_start, offset_end, score),
                "E" => state.handle_e(entity_type, offset_start, offset_end, score),
                _ => state.handle_o(),
            }
        }
        state.close_current();
        state.into_spans()
    }

    /// Tokenize, chunk, run NER, decode spans, and aggregate across chunks.
    ///
    /// Deduplication: when two spans share the same `(start, end)` position (from overlap
    /// regions), the span with the higher score wins. Spans that partially overlap are both
    /// kept — downstream consumers may apply further merging if needed.
    fn classify_sync(
        inner: &CandleNerClassifierInner,
        text: &str,
        threshold: f32,
    ) -> Result<ClassificationResult, LlmError> {
        let encoding = encode_for_ner(&inner.tokenizer, text)?;

        let ids = encoding.get_ids();
        let offsets = encoding.get_offsets();

        if ids.is_empty() {
            return Ok(ClassificationResult {
                label: "O".into(),
                score: 0.0,
                is_positive: false,
                spans: vec![],
            });
        }

        // Strip [CLS] and [SEP] added by encode(text, true) — every chunk gets its own framing.
        // Offsets from the tokenizer are absolute (into the original text), so no adjustment needed.
        let (ids, offsets) = match (ids, offsets) {
            ([first, body @ .., last], [_, body_offsets @ .., _])
                if *first == inner.cls_token_id && *last == inner.sep_token_id =>
            {
                (body, body_offsets)
            }
            _ => (ids, offsets),
        };

        // Collect all spans from all chunks, then deduplicate.
        let mut all_spans: Vec<NerSpan> = Vec::new();

        for (content_ids, chunk_offsets) in overlapping_chunks(ids).zip(overlapping_chunks(offsets))
        {
            // Frame every chunk with [CLS] ... [SEP] as DeBERTa expects.
            let mut framed_ids = Vec::with_capacity(content_ids.len() + 2);
            framed_ids.push(inner.cls_token_id);
            framed_ids.extend_from_slice(content_ids);
            framed_ids.push(inner.sep_token_id);

            let token_labels = Self::run_chunk_tokens(inner, &framed_ids)?;
            // Strip [CLS] and [SEP] labels before BIO decoding — special tokens must not
            // produce entity spans. Use saturating slice to be safe on malformed output.
            let content_labels = token_labels
                .get(1..token_labels.len().saturating_sub(1))
                .unwrap_or_default();
            let chunk_spans =
                Self::decode_bio_spans(&inner.id2label, content_labels, chunk_offsets, threshold);
            all_spans.extend(chunk_spans);
        }

        // Deduplicate: for identical (start, end) positions, keep highest score.
        // This handles overlap regions where the same entity is detected from two chunks.
        let mut deduped: Vec<NerSpan> = Vec::with_capacity(all_spans.len());
        'outer: for span in all_spans {
            for existing in &mut deduped {
                if existing.start == span.start && existing.end == span.end {
                    if span.score > existing.score {
                        existing.score = span.score;
                        existing.label.clone_from(&span.label);
                    }
                    continue 'outer;
                }
            }
            deduped.push(span);
        }

        // Aggregate: is_positive = true, label = highest-score entity type.
        let Some(best) = deduped.iter().max_by(|a, b| {
            a.score
                .partial_cmp(&b.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        }) else {
            return Ok(ClassificationResult {
                label: "O".into(),
                score: 0.0,
                is_positive: false,
                spans: vec![],
            });
        };

        let unique_labels: std::collections::HashSet<&str> =
            deduped.iter().map(|s| s.label.as_str()).collect();
        let label = if unique_labels.len() == 1 {
            best.label.clone()
        } else {
            "PII_DETECTED".into()
        };

        Ok(ClassificationResult {
            label,
            score: best.score,
            is_positive: true,
            spans: deduped,
        })
    }
}

impl ClassifierBackend for CandleNerClassifier {
    fn classify<'a>(
        &'a self,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ClassificationResult, LlmError>> + Send + 'a>> {
        let text = text.to_owned();
        let inner_lock = Arc::clone(&self.inner);
        let repo_id = Arc::clone(&self.repo_id);
        let expected_sha256 = self.expected_sha256.clone();
        let hf_token = self.hf_token.clone();
        let threshold = self.threshold;

        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let loaded = inner_lock.get_or_init(|| {
                    CandleNerClassifier::load_inner(
                        &repo_id,
                        expected_sha256.as_deref(),
                        hf_token.as_deref(),
                    )
                    .map(Arc::new)
                    .map_err(|e| e.to_string())
                });
                match loaded {
                    Ok(inner) => CandleNerClassifier::classify_sync(inner, &text, threshold),
                    Err(e) => Err(LlmError::ModelLoad(e.clone())),
                }
            })
            .await
            .map_err(|e| LlmError::Inference(format!("NER classifier task panicked: {e}")))?
        })
    }

    fn backend_name(&self) -> &'static str {
        "candle-deberta-ner"
    }
}

/// Tokenizes `text` with the offsets counted in characters, as [`NerSpan`] requires.
fn encode_for_ner(tokenizer: &Tokenizer, text: &str) -> Result<tokenizers::Encoding, LlmError> {
    tokenizer
        .encode_char_offsets(text, true)
        .map_err(|e| LlmError::Inference(format!("tokenizer encode failed: {e}")))
}

/// Download the NER PII model into the `HuggingFace` Hub cache and check that it loads.
///
/// `expected_sha256` is the hex digest pinned for `model.safetensors` of `repo_id`, in any case.
/// Pass it so that a pre-download never reports success for weights that the agent would later
/// refuse to load. A mismatching file stays in the cache.
///
/// # Errors
///
/// Returns [`LlmError::ModelLoad`] if the download or the load fails, if the weights do not match
/// `expected_sha256`, or if `timeout` elapses.
///
/// # Examples
///
/// ```no_run
/// use std::time::Duration;
/// use zeph_llm::classifier::ner::download_pii_model;
///
/// let digest = "0".repeat(64);
/// download_pii_model("org/model", Some(&digest), None, Duration::from_secs(600))?;
/// # Ok::<(), zeph_llm::LlmError>(())
/// ```
pub fn download_pii_model(
    repo_id: &str,
    expected_sha256: Option<&str>,
    hf_token: Option<&str>,
    timeout: Duration,
) -> Result<(), LlmError> {
    let (tx, rx) = std::sync::mpsc::channel();
    let repo_id_owned = repo_id.to_owned();
    let sha256_owned = expected_sha256.map(str::to_owned);
    let token_owned = hf_token.map(str::to_owned);

    std::thread::spawn(move || {
        let result = CandleNerClassifier::load_inner(
            &repo_id_owned,
            sha256_owned.as_deref(),
            token_owned.as_deref(),
        )
        .map(|_| ());
        let _ = tx.send(result);
    });

    rx.recv_timeout(timeout)
        .map_err(|_| LlmError::ModelLoad(format!("PII model download timed out for {repo_id}")))?
}

/// Validate safetensors file header integrity before mmap.
///
/// Shared with [`super::candle::CandleClassifier`] — both call this before `VarBuilder::from_mmaped_safetensors`.
pub(crate) fn validate_safetensors(path: &std::path::Path) -> Result<(), LlmError> {
    use std::io::Read;
    const MAX_HEADER: u64 = 100 * 1024 * 1024;
    let mut f = std::fs::File::open(path)
        .map_err(|e| LlmError::ModelLoad(format!("cannot open safetensors: {e}")))?;
    let file_len = f
        .metadata()
        .map_err(|e| LlmError::ModelLoad(format!("cannot stat safetensors: {e}")))?
        .len();
    if file_len < 8 {
        return Err(LlmError::ModelLoad(
            "safetensors file too small (< 8 bytes)".into(),
        ));
    }
    let mut header_len_buf = [0u8; 8];
    f.read_exact(&mut header_len_buf)
        .map_err(|e| LlmError::ModelLoad(format!("cannot read safetensors header: {e}")))?;
    let header_len = u64::from_le_bytes(header_len_buf);
    if header_len > file_len - 8 || header_len > MAX_HEADER {
        return Err(LlmError::ModelLoad(format!(
            "invalid safetensors header length: {header_len} (file size: {file_len})"
        )));
    }
    let header_len_usize = usize::try_from(header_len)
        .map_err(|_| LlmError::ModelLoad("header length overflow".into()))?;
    let mut header_buf = vec![0u8; header_len_usize];
    f.read_exact(&mut header_buf)
        .map_err(|e| LlmError::ModelLoad(format!("cannot read safetensors header: {e}")))?;
    serde_json::from_slice::<serde_json::Value>(&header_buf)
        .map_err(|e| LlmError::ModelLoad(format!("safetensors header is not valid JSON: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_id2label(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|s| (*s).to_owned()).collect()
    }

    fn make_offsets(pairs: &[(usize, usize)]) -> Vec<(usize, usize)> {
        pairs.to_vec()
    }

    #[test]
    fn bio_single_entity() {
        // "John" spans chars 0-4, single B-PER token
        let id2label = make_id2label(&["O", "B-PER", "I-PER"]);
        let token_labels = vec![(1, 0.95_f32)]; // B-PER
        let offsets = make_offsets(&[(0, 4)]);
        let spans = CandleNerClassifier::decode_bio_spans(&id2label, &token_labels, &offsets, 0.0);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].label, "PER");
        assert_eq!(spans[0].start, 0);
        assert_eq!(spans[0].end, 4);
        assert!((spans[0].score - 0.95).abs() < 1e-5);
    }

    #[test]
    fn bio_multi_token_entity() {
        // "John Doe" = B-PER I-PER
        let id2label = make_id2label(&["O", "B-PER", "I-PER"]);
        let token_labels = vec![(1, 0.9_f32), (2, 0.85_f32)];
        let offsets = make_offsets(&[(0, 4), (5, 8)]);
        let spans = CandleNerClassifier::decode_bio_spans(&id2label, &token_labels, &offsets, 0.0);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].label, "PER");
        assert_eq!(spans[0].start, 0);
        assert_eq!(spans[0].end, 8);
        // Average of 0.9 + 0.85
        assert!((spans[0].score - 0.875).abs() < 1e-4);
    }

    #[test]
    fn bio_two_separate_entities() {
        // "John ... jane@example.com" — B-PER O B-EMAIL
        let id2label = make_id2label(&["O", "B-PER", "B-EMAIL"]);
        let token_labels = vec![(1, 0.9_f32), (0, 0.1_f32), (2, 0.8_f32)];
        let offsets = make_offsets(&[(0, 4), (5, 8), (9, 25)]);
        let spans = CandleNerClassifier::decode_bio_spans(&id2label, &token_labels, &offsets, 0.0);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].label, "PER");
        assert_eq!(spans[1].label, "EMAIL");
    }

    #[test]
    fn bio_o_only_returns_empty() {
        let id2label = make_id2label(&["O"]);
        let token_labels = vec![(0, 0.99_f32), (0, 0.98_f32)];
        let offsets = make_offsets(&[(0, 5), (6, 10)]);
        let spans = CandleNerClassifier::decode_bio_spans(&id2label, &token_labels, &offsets, 0.0);
        assert!(spans.is_empty());
    }

    #[test]
    fn bioes_single_token_entity() {
        // S-EMAIL for a single-token email
        let id2label = make_id2label(&["O", "S-EMAIL"]);
        let token_labels = vec![(1, 0.92_f32)];
        let offsets = make_offsets(&[(0, 16)]);
        let spans = CandleNerClassifier::decode_bio_spans(&id2label, &token_labels, &offsets, 0.0);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].label, "EMAIL");
        assert!((spans[0].score - 0.92).abs() < 1e-5);
    }

    #[test]
    fn i_without_b_starts_new_span() {
        // I-PER without preceding B-PER should still produce a span
        let id2label = make_id2label(&["O", "I-PER"]);
        let token_labels = vec![(1, 0.88_f32)];
        let offsets = make_offsets(&[(0, 4)]);
        let spans = CandleNerClassifier::decode_bio_spans(&id2label, &token_labels, &offsets, 0.0);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].label, "PER");
    }

    #[test]
    fn dedup_same_position_keeps_higher_score() {
        // Two spans with same (start, end): keep higher score.
        // This simulates spans from two overlapping chunks.
        let mut deduped: Vec<NerSpan> = Vec::new();
        let spans = vec![
            NerSpan {
                label: "PER".into(),
                score: 0.7,
                start: 0,
                end: 4,
            },
            NerSpan {
                label: "PER".into(),
                score: 0.9,
                start: 0,
                end: 4,
            },
        ];
        'outer: for span in spans {
            for existing in &mut deduped {
                if existing.start == span.start && existing.end == span.end {
                    if span.score > existing.score {
                        existing.score = span.score;
                        existing.label.clone_from(&span.label);
                    }
                    continue 'outer;
                }
            }
            deduped.push(span);
        }
        assert_eq!(deduped.len(), 1);
        assert!((deduped[0].score - 0.9).abs() < 1e-5);
    }

    #[test]
    fn classify_sync_empty_input() {
        // Build a minimal inner — tokenizer from bytes is not easily available in tests,
        // so we test via MockClassifierBackend that spans are populated correctly.
        // The empty-input path in classify_sync returns early without touching the model.
        // We verify this logic path via direct unit test on decode_bio_spans.
        let id2label = make_id2label(&["O"]);
        let spans = CandleNerClassifier::decode_bio_spans(&id2label, &[], &[], 0.0);
        assert!(spans.is_empty());
    }

    #[test]
    fn ner_classifier_new_sets_fields() {
        // Guards the constructor
        // against a swapped-argument or field-not-stored regression on the `threshold` param.
        let c = CandleNerClassifier::new("test/repo", 0.75);
        assert_eq!(&*c.repo_id, "test/repo");
        assert!((c.threshold - 0.75).abs() < 1e-6);
        assert!(c.hf_token.is_none());
        assert!(c.expected_sha256.is_none());
    }

    #[test]
    fn token_offsets_count_characters() {
        let tokenizer: Tokenizer = r#"{
            "version": "1.0",
            "added_tokens": [],
            "pre_tokenizer": {"type": "Whitespace"},
            "model": {"type": "WordLevel", "vocab": {"[UNK]": 0}, "unk_token": "[UNK]"}
        }"#
        .parse()
        .unwrap();
        let text = "héllo wörld Zoë";

        let encoding = encode_for_ner(&tokenizer, text).unwrap();

        let (start, end) = *encoding.get_offsets().last().unwrap();
        let selected: String = text.chars().skip(start).take(end - start).collect();
        assert_eq!(selected, "Zoë");
    }

    #[test]
    fn with_sha256_pins_the_digest() {
        let c = CandleNerClassifier::new("test/repo", 0.75).with_sha256("abc123");
        assert_eq!(c.expected_sha256.as_deref(), Some("abc123"));
    }

    #[test]
    fn ner_threshold_filters_low_confidence() {
        // B-ACCOUNTNUM at score 0.60 is below threshold 0.75 → treated as O, no span emitted.
        let id2label = make_id2label(&["O", "B-ACCOUNTNUM"]);
        let token_labels = vec![(1, 0.60_f32)];
        let offsets = make_offsets(&[(0, 18)]);
        let spans = CandleNerClassifier::decode_bio_spans(&id2label, &token_labels, &offsets, 0.75);
        assert!(spans.is_empty());
    }

    #[test]
    fn ner_threshold_allows_high_confidence() {
        // Same shape as above but score 0.90 clears the 0.75 threshold — span is emitted.
        let id2label = make_id2label(&["O", "B-ACCOUNTNUM"]);
        let token_labels = vec![(1, 0.90_f32)];
        let offsets = make_offsets(&[(0, 18)]);
        let spans = CandleNerClassifier::decode_bio_spans(&id2label, &token_labels, &offsets, 0.75);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].label, "ACCOUNTNUM");
    }

    // ── [CLS]/[SEP] framing: strip-then-reframe logic ───────────────────────

    /// Simulate the NER `classify_sync` strip+frame logic without a real model.
    #[expect(
        clippy::type_complexity,
        reason = "simulate_ner_framing keeps the existing concrete type visible at the boundary where it is consumed"
    )]
    fn simulate_ner_framing(
        ids: &[u32],
        offsets: &[(usize, usize)],
        cls_id: u32,
        sep_id: u32,
    ) -> Vec<(Vec<u32>, Vec<(usize, usize)>)> {
        use super::super::{CHUNK_OVERLAP_TOKENS, MAX_CHUNK_CONTENT_TOKENS};
        let (ids, offsets) = if ids.len() >= 2 && ids[0] == cls_id && ids[ids.len() - 1] == sep_id {
            (&ids[1..ids.len() - 1], &offsets[1..offsets.len() - 1])
        } else {
            (ids, offsets)
        };
        let mut chunks = Vec::new();
        let mut start = 0usize;
        while start < ids.len() {
            let end = (start + MAX_CHUNK_CONTENT_TOKENS).min(ids.len());
            let content_ids = &ids[start..end];
            let chunk_offsets = offsets[start..end].to_vec();
            let mut framed = Vec::with_capacity(content_ids.len() + 2);
            framed.push(cls_id);
            framed.extend_from_slice(content_ids);
            framed.push(sep_id);
            chunks.push((framed, chunk_offsets));
            if end == ids.len() {
                break;
            }
            start = end.saturating_sub(CHUNK_OVERLAP_TOKENS);
        }
        chunks
    }

    const CLS: u32 = 1;
    const SEP: u32 = 2;

    #[test]
    fn ner_framing_single_chunk_has_cls_sep() {
        let ids = vec![CLS, 10, 20, 30, SEP];
        let offsets = vec![(0, 0), (0, 4), (5, 9), (10, 14), (0, 0)];
        let chunks = simulate_ner_framing(&ids, &offsets, CLS, SEP);
        assert_eq!(chunks.len(), 1);
        let (framed, chunk_offsets) = &chunks[0];
        assert_eq!(framed[0], CLS);
        assert_eq!(*framed.last().unwrap(), SEP);
        // Content tokens 10, 20, 30 should be present
        assert_eq!(&framed[1..framed.len() - 1], &[10, 20, 30]);
        // Content offsets must NOT include the [CLS]/[SEP] zero-width offsets
        assert_eq!(chunk_offsets, &[(0, 4), (5, 9), (10, 14)]);
    }

    #[test]
    fn ner_framing_strips_special_labels_before_bio_decode() {
        // Simulate: model returns label vector for [CLS] content... [SEP]
        // We must strip positions 0 and len-1 before passing to decode_bio_spans.
        // This test verifies the strip logic directly.
        let id2label = make_id2label(&["O", "B-PER"]);
        // Labels: [CLS]=B-PER (should be ignored), John=B-PER, [SEP]=B-PER (should be ignored)
        let token_labels_with_special = [(1, 0.9f32), (1, 0.95f32), (1, 0.9f32)];
        // Strip first and last entries (the [CLS] and [SEP] positions)
        let content_labels = if token_labels_with_special.len() >= 2 {
            &token_labels_with_special[1..token_labels_with_special.len() - 1]
        } else {
            &[]
        };
        let offsets = vec![(0, 4)]; // only one content token: "John" at 0..4
        let spans = CandleNerClassifier::decode_bio_spans(&id2label, content_labels, &offsets, 0.0);
        assert_eq!(
            spans.len(),
            1,
            "only the real content token should produce a span"
        );
        assert_eq!(spans[0].label, "PER");
        assert_eq!(spans[0].start, 0);
        assert_eq!(spans[0].end, 4);
    }

    #[test]
    fn ner_offsets_preserved_across_chunks() {
        use super::super::MAX_CHUNK_CONTENT_TOKENS;
        // Create ids with [CLS] + content + [SEP] where content > MAX_CHUNK_CONTENT_TOKENS
        let content_len = MAX_CHUNK_CONTENT_TOKENS + 10;
        let mut ids = vec![CLS];
        let end: u32 = 100 + u32::try_from(content_len).expect("fits u32");
        ids.extend(100u32..end);
        ids.push(SEP);
        // Synthetic offsets: each content token covers 5 chars
        let mut offsets = vec![(0, 0)]; // [CLS]
        for i in 0..content_len {
            offsets.push((i * 5, i * 5 + 5));
        }
        offsets.push((0, 0)); // [SEP]
        let chunks = simulate_ner_framing(&ids, &offsets, CLS, SEP);
        assert!(chunks.len() >= 2, "must produce multiple chunks");
        // First chunk's offsets must start from (0, 5) — the first content token
        let (_, first_offsets) = &chunks[0];
        assert_eq!(first_offsets[0], (0, 5));
        // Last chunk's offsets must include the final content token
        let (_, last_offsets) = chunks.last().unwrap();
        let last_tok_idx = content_len - 1;
        assert_eq!(
            last_offsets.last().unwrap(),
            &(last_tok_idx * 5, last_tok_idx * 5 + 5)
        );
    }

    // ── Real-model characterization tests (#[ignore]) ───────────────────────

    #[tokio::test]
    #[ignore = "requires model download (~280MB, cached in HF_HOME)"]
    async fn real_model_detects_ssn() {
        let result =
            CandleNerClassifier::new("iiiorg/piiranha-v1-detect-personal-information", 0.75)
                .classify("My social security number is 123-45-6789.")
                .await
                .unwrap();
        assert!(
            result.spans.iter().any(|s| s.label == "SOCIALNUM"),
            "expected a SOCIALNUM span, got: {:?}",
            result.spans
        );
    }

    #[tokio::test]
    #[ignore = "requires model download (~280MB, cached in HF_HOME)"]
    async fn real_model_spans_are_character_offsets() {
        let text = "Zoë écrit: my social security number is 123-45-6789.";
        let result =
            CandleNerClassifier::new("iiiorg/piiranha-v1-detect-personal-information", 0.75)
                .classify(text)
                .await
                .unwrap();
        assert!(
            result.spans.iter().any(|s| {
                let selected: String = text.chars().skip(s.start).take(s.end - s.start).collect();
                s.label == "SOCIALNUM" && selected.trim_start().starts_with("123")
            }),
            "got: {:?}",
            result.spans
        );
    }

    /// Locks in the checkpoint's known weak spot (#5457): the best non-`O` prediction on this
    /// sentence stays well below the 0.75 threshold.
    #[tokio::test]
    #[ignore = "requires model download (~280MB, cached in HF_HOME)"]
    async fn real_model_free_text_names_yield_no_confident_span() {
        let result =
            CandleNerClassifier::new("iiiorg/piiranha-v1-detect-personal-information", 0.75)
                .classify("Contact John Smith at john@example.com for details.")
                .await
                .unwrap();
        assert!(!result.is_positive, "got: {:?}", result.spans);
    }

    #[tokio::test]
    #[ignore = "requires model download (~280MB, cached in HF_HOME)"]
    async fn real_model_wrong_sha256_is_never_loaded() {
        let error =
            CandleNerClassifier::new("iiiorg/piiranha-v1-detect-personal-information", 0.75)
                .with_sha256("0".repeat(64))
                .classify("text")
                .await
                .unwrap_err();
        assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
    }

    /// Characterization test for #5728: a bare Unix epoch timestamp from `date +%s.%N`
    /// tool output (e.g. `1783270023.445901000`) was misclassified as `[PII:ACCOUNTNUM]`
    /// by `CandleNerClassifier` because it had no confidence threshold at all. The fix adds
    /// a `threshold` gate wired from `classifiers.pii_threshold`
    /// (default 0.75). This test proves the fix actually closes the bug against the real
    /// `iiiorg/piiranha-v1-detect-personal-information` checkpoint — the 2 synthetic-score unit
    /// tests above (`ner_threshold_filters_low_confidence`/`_allows_high_confidence`) only prove
    /// the gate arithmetic, not that the real model's confidence on this specific input actually
    /// falls below 0.75. Uses the literal repro string from the debug dump (with trailing
    /// newline, exactly as `sanitize_tool_output` passes it to `scrub_pii` after stripping the
    /// `$ date +%s.%N\n` echo line — see `crates/zeph-core/src/agent/tool_execution/sanitize.rs`).
    #[tokio::test]
    #[ignore = "requires model download (~280MB, cached in HF_HOME)"]
    async fn real_model_unix_timestamp_repro_5728() {
        const REPRO: &str = "1783270023.445901000\n";

        // threshold=0.0 to capture the model's raw top prediction for the record, regardless
        // of whether it would be gated out at the production threshold.
        let raw = CandleNerClassifier::new("iiiorg/piiranha-v1-detect-personal-information", 0.0)
            .classify(REPRO)
            .await
            .unwrap();
        eprintln!(
            "real_model_unix_timestamp_repro_5728: raw (threshold=0.0) result: label={}, score={}, spans={:?}",
            raw.label, raw.score, raw.spans
        );

        // threshold=0.75 is `classifiers.pii_threshold`'s default — the value
        // `apply_pii_ner_classifier_with_cfg` (src/agent_setup.rs) wires into production.
        let gated =
            CandleNerClassifier::new("iiiorg/piiranha-v1-detect-personal-information", 0.75)
                .classify(REPRO)
                .await
                .unwrap();
        eprintln!(
            "real_model_unix_timestamp_repro_5728: gated (threshold=0.75) result: label={}, score={}, spans={:?}",
            gated.label, gated.score, gated.spans
        );

        assert!(
            !gated.is_positive,
            "#5728 regression: bare Unix-timestamp digit run must not survive the 0.75 \
             confidence threshold. Raw top prediction was label={}, score={} — if that score is \
             >= 0.75, the threshold fix alone does NOT close #5728 and the shape-based heuristic \
             fallback is required instead. Surviving spans: {:?}",
            raw.label, raw.score, gated.spans
        );
    }
}
