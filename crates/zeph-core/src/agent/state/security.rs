// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `SecurityState` impl block: PII scrubbing and guardrail checking.
//!
//! These methods contain only security-state logic (no cross-cutting agent dependencies).
//! The Agent wrappers in `tool_execution/mod.rs` apply metrics and channel side-effects.

use std::sync::Arc;

use parking_lot::RwLock;
#[cfg(feature = "classifiers")]
use zeph_common::text::{ByteLimit, truncate_to_bytes_ref};

use super::SecurityState;

impl Default for SecurityState {
    fn default() -> Self {
        Self {
            sanitizer: zeph_sanitizer::ContentSanitizer::new(
                &zeph_sanitizer::ContentIsolationConfig::default(),
            ),
            quarantine_summarizer: None,
            is_acp_session: false,
            exfiltration_guard: zeph_sanitizer::exfiltration::ExfiltrationGuard::new(
                zeph_sanitizer::exfiltration::ExfiltrationGuardConfig::default(),
            ),
            flagged_urls: std::collections::HashSet::new(),
            user_provided_urls: Arc::new(RwLock::new(std::collections::HashSet::new())),
            memory_consent_trust: Arc::new(RwLock::new(zeph_sanitizer::ContentTrustLevel::Trusted)),
            consent_gate_config: zeph_config::ConsentGateConfig::default(),
            pii_filter: zeph_sanitizer::pii::PiiFilter::new(
                zeph_sanitizer::pii::PiiFilterConfig::default(),
            ),
            #[cfg(feature = "classifiers")]
            pii_ner_backend: None,
            #[cfg(feature = "classifiers")]
            pii_ner_allowlist: std::collections::HashSet::new(),
            #[cfg(feature = "classifiers")]
            pii_ner_timeout_ms: 5000,
            #[cfg(feature = "classifiers")]
            pii_ner_max_bytes: ByteLimit::new(8192),
            #[cfg(feature = "classifiers")]
            pii_ner_circuit_breaker_threshold: 2,
            #[cfg(feature = "classifiers")]
            pii_ner_consecutive_timeouts: 0,
            #[cfg(feature = "classifiers")]
            pii_ner_tripped: false,
            memory_validator: zeph_sanitizer::memory_validation::MemoryWriteValidator::new(
                zeph_sanitizer::memory_validation::MemoryWriteValidationConfig::default(),
            ),
            guardrail: None,
            nli_sanitizer: None,
            secret_registry: None,
            response_verifier: zeph_sanitizer::response_verifier::ResponseVerifier::new(
                zeph_config::ResponseVerificationConfig::default(),
            ),
            causal_analyzer: None,
            vigil: None,
            trajectory: crate::agent::trajectory::TrajectorySentinel::new(
                zeph_config::TrajectorySentinelConfig::default(),
            ),
            trajectory_alert_edge: crate::agent::trajectory::AlertEdge::default(),
            trajectory_risk_slot: std::sync::Arc::new(parking_lot::RwLock::new(
                zeph_tools::RiskLevel::Calm,
            )),
            trajectory_signal_queue: std::sync::Arc::new(parking_lot::Mutex::new(Vec::new())),
            shadow_sentinel: None,
            risk_chain_accumulator: None,
            mage_accumulator: zeph_memory::shadow::TrajectoryRiskAccumulator::new_noop(),
            shadow_memory: None,
        }
    }
}

/// Result returned by [`SecurityState::scrub_pii`], carrying the scrubbed text and
/// side-effect descriptors that the Agent wrapper must apply to metrics.
pub(crate) struct PiiScrubResult {
    pub(crate) text: String,
    /// Whether PII was actually redacted (`scrub_count` increment + `push_classifier_metrics`).
    pub(crate) scrubbed: bool,
    /// Number of NER timeouts that occurred (metrics: `pii_ner_timeouts` increment).
    pub(crate) ner_timeouts: u32,
    /// Whether the circuit breaker tripped during this call (`pii_ner_circuit_breaker_trips` increment).
    pub(crate) circuit_breaker_tripped: bool,
    /// Duration of the NER inference that answered, if one did (`ClassifierTask::Pii` metric).
    pub(crate) ner_latency: Option<std::time::Duration>,
}

impl SecurityState {
    /// Clear the trajectory sentinel and everything derived from it: the published risk level,
    /// signals not yet ingested and the alert edge detector.
    pub(crate) fn reset_trajectory(&mut self) {
        self.trajectory.reset();
        *self.trajectory_risk_slot.write() = zeph_tools::RiskLevel::Calm;
        self.trajectory_signal_queue.lock().clear();
        self.trajectory_alert_edge = crate::agent::trajectory::AlertEdge::default();
    }

    /// Run regex PII filter and (optionally) NER classifier, merge spans, and redact in one pass.
    ///
    /// Returns a [`PiiScrubResult`] with the scrubbed text and metric side-effects.
    /// The caller is responsible for applying metrics updates from the result.
    #[cfg_attr(
        not(feature = "classifiers"),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "The classifier-disabled path completes without awaiting and has no async trait call."
        )
    )]
    pub(crate) async fn scrub_pii(&mut self, text: &str, tool_name: &str) -> PiiScrubResult {
        use zeph_sanitizer::pii::{merge_spans, redact_spans};

        if !self.pii_filter.is_enabled() {
            return PiiScrubResult {
                text: text.to_owned(),
                scrubbed: false,
                ner_timeouts: 0,
                circuit_breaker_tripped: false,
                ner_latency: None,
            };
        }

        #[cfg_attr(
            not(feature = "classifiers"),
            expect(
                unused_mut,
                reason = "The exception is needed only for this narrowly scoped test or feature configuration."
            )
        )]
        let mut spans = self.pii_filter.detect_spans(text);
        #[cfg_attr(
            not(feature = "classifiers"),
            expect(
                unused_mut,
                reason = "The exception is needed only for this narrowly scoped test or feature configuration."
            )
        )]
        let mut ner_timeouts: u32 = 0;
        #[cfg_attr(
            not(feature = "classifiers"),
            expect(
                unused_mut,
                reason = "The exception is needed only for this narrowly scoped test or feature configuration."
            )
        )]
        let mut circuit_breaker_tripped = false;

        #[cfg(feature = "classifiers")]
        let ner_latency = self
            .run_ner_classifier(
                text,
                tool_name,
                &mut spans,
                &mut ner_timeouts,
                &mut circuit_breaker_tripped,
            )
            .await;
        #[cfg(not(feature = "classifiers"))]
        let ner_latency = None;

        let merged = merge_spans(spans);
        if merged.is_empty() {
            return PiiScrubResult {
                text: text.to_owned(),
                scrubbed: false,
                ner_timeouts,
                circuit_breaker_tripped,
                ner_latency,
            };
        }

        tracing::debug!(tool = %tool_name, span_count = merged.len(), "PII scrubbed from tool output");
        PiiScrubResult {
            text: redact_spans(text, &merged),
            scrubbed: true,
            ner_timeouts,
            circuit_breaker_tripped,
            ner_latency,
        }
    }

    /// Run the NER classifier backend and append any detected spans.
    ///
    /// Updates `ner_timeouts` and `circuit_breaker_tripped` accumulators in place and returns how
    /// long an answered inference took.
    /// No-op when the circuit breaker is already tripped or no backend is configured.
    ///
    /// Callers are responsible for excluding any Zeph-generated (non-command-output) text
    /// from `text` before calling this — e.g. `sanitize_tool_output`
    /// (`crates/zeph-core/src/agent/tool_execution/sanitize.rs`) strips the bash/shell
    /// command-echo line via `split_bash_echo_prefix` before invoking the PII scrub, since
    /// that echo line is Zeph-generated and NER-prone to false positives on it (#5702), while
    /// the rest of `bash`/`shell` output is genuine command output that can legitimately
    /// contain real PII and must still be fully scanned here.
    #[cfg(feature = "classifiers")]
    #[tracing::instrument(name = "core.security.pii_ner", skip_all, level = "debug")]
    async fn run_ner_classifier(
        &mut self,
        text: &str,
        tool_name: &str,
        spans: &mut Vec<zeph_sanitizer::pii::PiiSpan>,
        ner_timeouts: &mut u32,
        circuit_breaker_tripped: &mut bool,
    ) -> Option<std::time::Duration> {
        use zeph_sanitizer::pii::build_char_to_byte_map;

        let backend = self.pii_ner_backend.as_ref()?;

        if self.pii_ner_tripped {
            tracing::debug!(tool = %tool_name, "PII NER circuit breaker open, regex only");
            return None;
        }

        let timeout_ms = self.pii_ner_timeout_ms;
        let ner_input = truncate_to_bytes_ref(text, self.pii_ner_max_bytes);
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_millis(timeout_ms),
            backend.classify(ner_input),
        )
        .await;
        let latency = matches!(outcome, Ok(Ok(_))).then(|| started.elapsed());
        match outcome {
            Ok(Ok(result)) if result.is_positive => {
                let char_to_byte = build_char_to_byte_map(ner_input);
                for ner_span in &result.spans {
                    let byte_start = char_to_byte
                        .get(ner_span.start)
                        .copied()
                        .unwrap_or(ner_input.len());
                    let byte_end = char_to_byte
                        .get(ner_span.end)
                        .copied()
                        .unwrap_or(ner_input.len());
                    // Tokenizer offsets include the space in front of a word.
                    let Some(raw) = ner_input.get(byte_start..byte_end) else {
                        continue;
                    };
                    let start = byte_start + (raw.len() - raw.trim_start().len());
                    let end = byte_start + raw.trim_end().len();
                    let allowed = self.pii_ner_allowlist.contains(&raw.trim().to_lowercase());
                    if end > start && !allowed {
                        spans.push(zeph_sanitizer::pii::PiiSpan {
                            label: ner_span.label.clone(),
                            start,
                            end,
                        });
                    }
                }
                self.pii_ner_consecutive_timeouts = 0;
            }
            Ok(Ok(_)) => {
                self.pii_ner_consecutive_timeouts = 0;
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, tool = %tool_name, "PII NER failed, regex only");
            }
            Err(_) => {
                *ner_timeouts += 1;
                self.pii_ner_consecutive_timeouts += 1;
                let threshold = self.pii_ner_circuit_breaker_threshold;
                if threshold > 0 && self.pii_ner_consecutive_timeouts >= threshold {
                    self.pii_ner_tripped = true;
                    *circuit_breaker_tripped = true;
                    tracing::warn!(
                        consecutive_timeouts = self.pii_ner_consecutive_timeouts,
                        threshold = threshold,
                        tool = %tool_name,
                        "PII NER circuit breaker tripped — NER disabled for this session, falling back to regex-only PII detection"
                    );
                } else {
                    tracing::warn!(
                        timeout_ms = timeout_ms,
                        tool = %tool_name,
                        consecutive = self.pii_ner_consecutive_timeouts,
                        "PII NER timed out, regex only"
                    );
                }
            }
        }
        latency
    }

    /// Run the guardrail filter against a tool output body. Returns the body (possibly replaced).
    ///
    /// Only reads `self.guardrail` — no metric side-effects. Pure security-state logic.
    pub(crate) async fn check_guardrail(&self, mut body: String, tool_name: &str) -> String {
        use zeph_sanitizer::guardrail::GuardrailVerdict;
        let Some(ref guardrail) = self.guardrail else {
            return body;
        };
        if !guardrail.scan_tool_output() {
            return body;
        }
        let verdict = if let Ok(v) =
            tokio::time::timeout(std::time::Duration::from_secs(10), guardrail.check(&body)).await
        {
            v
        } else {
            tracing::warn!(tool = %tool_name, "tool guardrail check timed out after 10s");
            zeph_sanitizer::guardrail::GuardrailVerdict::Error {
                error: "timeout".into(),
            }
        };
        if let GuardrailVerdict::Flagged { reason, .. } = &verdict {
            tracing::warn!(
                tool = %tool_name,
                reason = %reason,
                should_block = verdict.should_block(),
                "guardrail flagged tool output"
            );
            if verdict.should_block() {
                body = format!("[guardrail blocked] Tool output flagged: {reason}");
            }
        } else if let GuardrailVerdict::Error { error } = &verdict {
            if guardrail.error_should_block() {
                tracing::warn!(
                    tool = %tool_name,
                    %error,
                    "guardrail check failed (fail_strategy=closed), blocking tool output"
                );
                "[guardrail blocked] Tool output check failed (see logs)".clone_into(&mut body);
            } else {
                tracing::warn!(
                    tool = %tool_name,
                    %error,
                    "guardrail check failed (fail_strategy=open), allowing tool output"
                );
            }
        }
        body
    }
}

#[cfg(all(test, feature = "classifiers"))]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    use zeph_llm::classifier::{ClassificationResult, ClassifierBackend, NerSpan};
    use zeph_sanitizer::pii::{PiiFilter, PiiFilterConfig};

    use super::SecurityState;

    /// NER backend that reports the given character ranges as `USERNAME` entities.
    struct FixedSpans(Vec<(usize, usize)>);

    impl ClassifierBackend for FixedSpans {
        fn classify<'a>(
            &'a self,
            _text: &'a str,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ClassificationResult, zeph_llm::error::LlmError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                Ok(ClassificationResult {
                    label: "USERNAME".into(),
                    score: 1.0,
                    is_positive: true,
                    spans: self
                        .0
                        .iter()
                        .map(|&(start, end)| NerSpan {
                            label: "USERNAME".into(),
                            score: 1.0,
                            start,
                            end,
                        })
                        .collect(),
                })
            })
        }

        fn backend_name(&self) -> &'static str {
            "fixed-spans"
        }
    }

    async fn scrub(text: &str, spans: Vec<(usize, usize)>) -> String {
        scrub_allowing(text, spans, &[]).await
    }

    async fn scrub_allowing(text: &str, spans: Vec<(usize, usize)>, allowlist: &[&str]) -> String {
        let mut security = SecurityState {
            pii_filter: PiiFilter::new(PiiFilterConfig {
                enabled: true,
                ..Default::default()
            }),
            pii_ner_backend: Some(Arc::new(FixedSpans(spans))),
            pii_ner_allowlist: allowlist.iter().map(|entry| entry.to_lowercase()).collect(),
            ..Default::default()
        };
        security.scrub_pii(text, "read").await.text
    }

    #[tokio::test]
    async fn allowlist_matches_the_whole_span_ignoring_case() {
        let text = "ZEPH and Zephyr";
        assert_eq!(
            scrub_allowing(text, vec![(0, 4), (9, 15)], &["zeph"]).await,
            "ZEPH and [PII:USERNAME]"
        );
    }

    #[tokio::test]
    async fn allowlist_matches_a_span_with_a_leading_space() {
        assert_eq!(
            scrub_allowing("hello Zeph", vec![(5, 10)], &["Zeph"]).await,
            "hello Zeph"
        );
    }

    #[tokio::test]
    async fn every_span_allowlisted_leaves_the_text_unchanged() {
        assert_eq!(
            scrub_allowing("Zeph Rust", vec![(0, 4), (5, 9)], &["Zeph", "Rust"]).await,
            "Zeph Rust"
        );
    }

    #[tokio::test]
    async fn ner_spans_are_character_offsets() {
        let text = "héllo wörld Zoë";
        assert_eq!(
            scrub(text, vec![(12, 15)]).await,
            "héllo wörld [PII:USERNAME]"
        );
        assert_eq!(scrub_allowing(text, vec![(12, 15)], &["zoë"]).await, text);
    }

    #[tokio::test]
    async fn allowlist_never_drops_a_regex_span() {
        assert_eq!(
            scrub_allowing("mail ab@b.io", vec![(5, 12)], &["ab@b.io"]).await,
            "mail [PII:email]"
        );
    }

    /// #7370: the space in front of an entity is part of the tokenizer span.
    #[tokio::test]
    async fn ner_redaction_keeps_the_whitespace_around_an_entity() {
        assert_eq!(
            scrub("the secret word is heliotrope", vec![(18, 29)]).await,
            "the secret word is [PII:USERNAME]"
        );
        assert_eq!(
            scrub("héllo wörld now", vec![(5, 12)]).await,
            "héllo [PII:USERNAME] now"
        );
    }

    #[tokio::test]
    async fn whitespace_only_ner_span_redacts_nothing() {
        assert_eq!(scrub("a   b", vec![(1, 4)]).await, "a   b");
    }
}
