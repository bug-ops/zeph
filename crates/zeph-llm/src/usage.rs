// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;
use std::time::Instant;

use crate::any::AnyProvider;
use crate::provider::{LlmProvider as _, ResponseUsage};

/// Usage of one LLM call, snapshotted from the provider that served it.
///
/// A provider keeps only the usage of its last response, so the snapshot has to be taken on the
/// serving instance before its next request. The value then travels to whoever keeps the books,
/// independently of the provider.
///
/// # Examples
///
/// ```
/// use zeph_llm::CallUsage;
/// use zeph_llm::any::AnyProvider;
/// use zeph_llm::ollama::OllamaProvider;
///
/// let provider = AnyProvider::Ollama(OllamaProvider::new(
///     "http://localhost:11434",
///     "llama3.2".into(),
///     "nomic-embed-text".into(),
/// ));
/// // Nothing has been called yet, so there is nothing to account for.
/// assert_eq!(CallUsage::from_provider(&provider, 0), None);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallUsage {
    /// Name of the serving provider.
    pub provider_name: String,
    /// Cost class of the serving provider, from [`AnyProvider::provider_kind_str`].
    pub provider_kind: &'static str,
    /// Model the call is priced at.
    pub model: String,
    /// Token counters of the response.
    pub usage: ResponseUsage,
    /// Wall-clock duration of the call in milliseconds.
    pub latency_ms: u64,
    /// Time to first byte, when the provider measured it.
    pub ttft_ms: Option<u64>,
}

impl CallUsage {
    /// Snapshot the usage of the last response of `provider`.
    ///
    /// Call it on the serving instance before that instance sends its next request. Returns
    /// `None` when the response reported no usage, and for a
    /// [metered](AnyProvider::metered) provider, which reports its own calls.
    #[must_use]
    pub fn from_provider(provider: &AnyProvider, latency_ms: u64) -> Option<Self> {
        if provider.is_metered() {
            return None;
        }
        let usage = provider.last_response_usage()?;
        Some(Self {
            provider_name: provider
                .serving_provider_name()
                .unwrap_or_else(|| provider.name().to_owned()),
            provider_kind: provider.provider_kind_str(),
            model: provider.effective_model_identifier().to_owned(),
            usage,
            latency_ms,
            ttft_ms: provider.last_ttft_ms(),
        })
    }
}

/// Receiver of the usage of calls made on behalf of a caller that does the accounting.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use zeph_llm::UsageSink;
///
/// let sink: UsageSink = Arc::new(|call| println!("{}: {:?}", call.model, call.usage));
/// # let _ = sink;
/// ```
pub type UsageSink = Arc<dyn Fn(CallUsage) + Send + Sync>;

/// Hand the usage of the call `provider` just served, started at `started`, to `sink`.
///
/// Billed calls that were not the served one, such as a failed router attempt, are reported too.
/// Does nothing without a sink or without reported usage. Use it right after the call returns,
/// whether it succeeded or failed: a failed call that reached the model is billed too.
///
/// # Examples
///
/// ```no_run
/// # async fn demo(provider: zeph_llm::any::AnyProvider, sink: zeph_llm::UsageSink) {
/// use zeph_llm::provider::LlmProvider as _;
///
/// let provider = provider.with_own_usage_slot();
/// let started = std::time::Instant::now();
/// let result = provider.chat(&[]).await;
/// zeph_llm::report_call_usage(Some(&sink), &provider, started);
/// # let _ = result;
/// # }
/// ```
pub fn report_call_usage(sink: Option<&UsageSink>, provider: &AnyProvider, started: Instant) {
    let Some(sink) = sink else { return };
    if provider.is_metered() {
        return;
    }
    provider
        .take_discarded_usage()
        .into_iter()
        .for_each(|call| sink(call));
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Some(call) = CallUsage::from_provider(provider, latency_ms) {
        sink(call);
    }
}

/// `usage` object of an OpenAI-shaped `/embeddings` response.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
pub(crate) struct EmbeddingUsage {
    #[serde(default)]
    prompt_tokens: u64,
}

impl EmbeddingUsage {
    /// Usage of an endpoint that reports the count under another name.
    pub(crate) fn new(prompt_tokens: u64) -> Self {
        Self { prompt_tokens }
    }
}

/// Reports the billed embedding requests of one provider to a [`UsageSink`], apart from the
/// chat usage slot, which the next chat request owns.
#[derive(Clone)]
pub(crate) struct EmbedMeter {
    sink: UsageSink,
    provider_kind: &'static str,
}

impl EmbedMeter {
    pub(crate) fn new(sink: UsageSink, provider_kind: &'static str) -> Self {
        Self {
            sink,
            provider_kind,
        }
    }

    /// Report the request that started at `started`; a response without usage reports nothing.
    pub(crate) fn report(
        &self,
        provider_name: &str,
        model: &str,
        usage: Option<EmbeddingUsage>,
        started: Instant,
    ) {
        let Some(usage) = usage else { return };
        (self.sink)(CallUsage {
            provider_name: provider_name.to_owned(),
            provider_kind: self.provider_kind,
            model: model.to_owned(),
            usage: ResponseUsage {
                input: usage.prompt_tokens,
                ..ResponseUsage::default()
            },
            latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            ttft_ms: None,
        });
    }
}

/// Cap of the superseded responses a tracker keeps for a caller that never drains them.
const MAX_SUPERSEDED_RESPONSES: usize = 32;

/// Holds the usage snapshot and time-to-first-byte of a provider's last response.
///
/// The snapshot is one value behind one lock, so a reader never observes counters of two
/// different responses. Providers build the whole [`ResponseUsage`] locally and publish it
/// with [`record`](Self::record); a field a response did not report is `None` rather than
/// carried over from an earlier response.
///
/// Usage belongs to the instance that made the call: [`Clone`] yields a fresh, empty tracker
/// instead of crediting the clone with a call it never made.
#[derive(Debug, Default)]
pub(crate) struct UsageTracker {
    last: parking_lot::Mutex<Option<ResponseUsage>>,
    /// Responses a resend of the same call replaced and nothing has billed yet.
    superseded: parking_lot::Mutex<Vec<ResponseUsage>>,
    /// Time-to-first-byte of the last HTTP round-trip, in milliseconds (issue #6549).
    ///
    /// Recorded by `retry::send_with_retry` (or the equivalent per-attempt retry loop for
    /// providers that don't use that shared helper, e.g. gonka) around each attempt's
    /// response-headers arrival — a TTFB proxy, since that is the earliest point observable
    /// from inside `zeph-llm` on the dominant non-streaming path. `None` for providers with
    /// no HTTP round-trip (Candle). This is always a proxy value, never true first-token
    /// time: the one production streaming path (speculative decoding) captures true TTFT
    /// separately, at its own stream-consumption point in `zeph-core`
    /// (`agent::speculative::stream_drainer::SpeculativeStreamDrainer::drive`), and that
    /// value takes priority over this field's TTFB when building a `usage_records` row —
    /// see `Agent::build_usage_record`'s `stream_ttft_ms` parameter.
    last_ttft: parking_lot::Mutex<Option<u64>>,
}

impl UsageTracker {
    /// Forget the usage of the previous response, keeping only the time-to-first-byte.
    ///
    /// Called when a request opens, so a call that fails before reporting any usage leaves no
    /// values from an earlier call behind. The TTFB survives because the HTTP layer records it
    /// for the request that is about to be sent.
    pub(crate) fn clear_response(&self) {
        *self.last.lock() = None;
    }

    /// Set the last response aside before a resend of the same call replaces it, so a billing
    /// caller still finds it through [`take_superseded`](Self::take_superseded).
    pub(crate) fn supersede(&self) {
        if let Some(previous) = self.last.lock().take() {
            let mut superseded = self.superseded.lock();
            if superseded.len() >= MAX_SUPERSEDED_RESPONSES {
                superseded.remove(0);
            }
            superseded.push(previous);
        }
    }

    /// Take the usage of the responses a resend replaced.
    pub(crate) fn take_superseded(&self) -> Vec<ResponseUsage> {
        std::mem::take(&mut *self.superseded.lock())
    }

    /// Publish the usage of the most recent response; `None` clears the previous snapshot.
    pub(crate) fn record(&self, usage: Option<ResponseUsage>) {
        *self.last.lock() = usage;
    }

    /// Return the snapshot published for the most recent response.
    pub(crate) fn last(&self) -> Option<ResponseUsage> {
        *self.last.lock()
    }

    /// Record the time-to-first-token/byte (milliseconds) of the most recent HTTP attempt.
    pub(crate) fn record_ttft(&self, ms: u64) {
        *self.last_ttft.lock() = Some(ms);
    }

    /// Returns the time-to-first-token/byte (milliseconds) of the last HTTP round-trip.
    pub(crate) fn last_ttft_ms(&self) -> Option<u64> {
        *self.last_ttft.lock()
    }
}

impl Clone for UsageTracker {
    /// Returns a fresh, empty tracker: usage belongs to the instance that made the call.
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{CacheUsage, TokenUsage};

    #[test]
    fn last_ttft_ms_initially_none() {
        let tracker = UsageTracker::default();
        assert_eq!(tracker.last_ttft_ms(), None);
    }

    #[test]
    fn record_ttft_updates_last_ttft_ms() {
        let tracker = UsageTracker::default();
        tracker.record_ttft(42);
        assert_eq!(tracker.last_ttft_ms(), Some(42));
    }

    #[test]
    fn record_ttft_overwrites_previous_value() {
        let tracker = UsageTracker::default();
        tracker.record_ttft(100);
        tracker.record_ttft(7);
        assert_eq!(
            tracker.last_ttft_ms(),
            Some(7),
            "issue #6549 D-S2: a later attempt's TTFB must overwrite an earlier one"
        );
    }

    #[test]
    fn record_replaces_whole_snapshot() {
        let tracker = UsageTracker::default();
        tracker.record(Some(ResponseUsage {
            input: 1,
            output: 2,
            cache: Some(CacheUsage {
                creation: 3,
                read: 4,
            }),
            reasoning: Some(5),
            auxiliary: Some(TokenUsage::default()),
            speed: zeph_config::ServiceSpeed::Standard,
        }));
        tracker.record(Some(ResponseUsage {
            input: 10,
            output: 20,
            ..ResponseUsage::default()
        }));
        let last = tracker.last().expect("snapshot recorded");
        assert_eq!((last.input, last.output), (10, 20));
        assert_eq!(last.cache, None, "cache must not carry over");
        assert_eq!(last.reasoning, None, "reasoning must not carry over");
        assert_eq!(last.auxiliary, None);
    }

    #[test]
    fn clear_response_keeps_only_ttft() {
        let tracker = UsageTracker::default();
        tracker.record(Some(ResponseUsage::default()));
        tracker.record_ttft(9);
        tracker.clear_response();
        assert_eq!(tracker.last(), None);
        assert_eq!(tracker.last_ttft_ms(), Some(9));
    }

    #[test]
    fn clone_resets_snapshot_and_ttft() {
        let tracker = UsageTracker::default();
        tracker.record(Some(ResponseUsage::default()));
        tracker.record_ttft(42);
        let cloned = tracker.clone();
        assert_eq!(cloned.last(), None);
        assert_eq!(
            cloned.last_ttft_ms(),
            None,
            "UsageTracker::clone must reset all state, including ttft"
        );
    }
}
