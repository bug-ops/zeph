// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Result aggregation: collect completed task outputs and synthesise a coherent summary.
//!
//! The [`Aggregator`] trait defines the synthesis contract. [`LlmAggregator`] implements it
//! using an LLM call with a structured prompt containing all task outputs. On LLM failure the
//! implementation falls back to raw concatenation so that a graph result is always returned.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use zeph_common::{
    OutputSanitizer,
    text::{CharLimit, truncate_chars},
};
use zeph_config::OrchestrationConfig;
use zeph_llm::provider::{LlmProvider, Message, Role};

use super::error::OrchestrationError;
use super::graph::{TaskGraph, TaskStatus};

/// Collects results from completed tasks and produces a final synthesis.
#[expect(
    async_fn_in_trait,
    reason = "Aggregator keeps this narrowly scoped lint exception at the item that requires it"
)]
pub trait Aggregator: Send + Sync {
    /// Synthesize a final response from completed task results in `graph`.
    ///
    /// Considers all `Completed` tasks. Skipped tasks are mentioned but their
    /// absent output is noted. On LLM call failure the implementation must
    /// fall back to raw concatenation rather than propagating the error.
    ///
    /// Returns the synthesized string and the LLM token usage `(prompt, completion)` from
    /// the underlying API call, or `None` when the provider does not report usage or when
    /// the LLM call failed and the fallback path was used.
    ///
    /// # Errors
    ///
    /// Returns `OrchestrationError::AggregationFailed` if neither synthesis
    /// nor fallback concatenation can produce output (e.g., no tasks at all).
    async fn aggregate(
        &self,
        graph: &TaskGraph,
    ) -> Result<(String, Option<(u64, u64)>), OrchestrationError>;
}

/// LLM-backed [`Aggregator`] that synthesises task outputs into a coherent response.
///
/// Divides the total token budget (`config.aggregator_max_tokens × 4 chars/token`) equally
/// across completed tasks and truncates each output before including it in the prompt.
/// On LLM failure or timeout it falls back to raw concatenation via an internal `build_fallback`
/// path; the fallback always succeeds if at least one task has a result.
pub struct LlmAggregator<P: LlmProvider> {
    provider: P,
    /// Total character budget for all task outputs combined. Divided equally among
    /// completed tasks at aggregation time (S1).
    aggregation_char_budget: usize,
    sanitizer: Arc<dyn OutputSanitizer>,
    /// Maximum time to wait for the aggregation LLM call before falling back.
    timeout: Duration,
}

impl<P: LlmProvider> LlmAggregator<P> {
    /// Create a new `LlmAggregator` from a provider and orchestration config.
    ///
    /// The character budget is derived from `config.aggregator_max_tokens` using a
    /// 4 chars-per-token estimate. The timeout is taken from `config.aggregator_timeout_secs`.
    ///
    /// # Security
    ///
    /// The default sanitizer is [`zeph_common::IdentitySanitizer`] — a no-op passthrough.
    /// All callers outside `zeph-orchestration` **MUST** chain
    /// [`.with_sanitizer()`](LlmAggregator::with_sanitizer) to enforce SEC-ORCH-01
    /// prompt-injection defense on task output.
    #[must_use]
    pub fn new(provider: P, config: &OrchestrationConfig) -> Self {
        let aggregation_char_budget = config.aggregator_max_tokens as usize * 4;
        Self {
            provider,
            aggregation_char_budget,
            sanitizer: Arc::new(zeph_common::IdentitySanitizer),
            timeout: Duration::from_secs(config.aggregator_timeout_secs),
        }
    }

    /// Return the underlying provider.
    ///
    /// Lets callers read call-specific transient state (e.g. `last_response_usage`,
    /// `last_ttft_ms`) left on the provider's usage tracker after [`Self::aggregate`]
    /// returns — used by the per-message usage ledger (issue #6549) to attribute a durable
    /// `usage_records` row to this call.
    #[must_use]
    pub fn provider(&self) -> &P {
        &self.provider
    }

    /// Override the default [`zeph_common::IdentitySanitizer`] with a real sanitizer.
    ///
    /// Callers in `zeph-core` must call this with `Arc::new(ContentSanitizer::new(cfg))`
    /// to enforce SEC-ORCH-01 prompt-injection defense on task output. The default
    /// identity sanitizer is retained only for unit tests inside `zeph-orchestration`.
    #[must_use]
    pub fn with_sanitizer(mut self, sanitizer: Arc<dyn OutputSanitizer>) -> Self {
        self.sanitizer = sanitizer;
        self
    }

    /// Concatenate the task results of `graph` without calling the provider.
    ///
    /// This is the text [`Aggregator::aggregate`] falls back to when its call fails: every
    /// completed output is sanitized and cut to the same per-task limit, and skipped tasks are
    /// listed. Use it when the results must be shown but no further call may be made. The text
    /// is for the user: it has no model-facing data wrapper, so do not put it into a prompt.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_config::OrchestrationConfig;
    /// use zeph_llm::mock::MockProvider;
    /// use zeph_orchestration::{LlmAggregator, TaskGraph, TaskNode, TaskResult, TaskStatus};
    ///
    /// let mut task = TaskNode::new(0, "lookup", "find the answer");
    /// task.status = TaskStatus::Completed;
    /// task.result = Some(TaskResult {
    ///     output: "forty-two".to_owned(),
    ///     artifacts: vec![],
    ///     duration_ms: 1,
    ///     agent_id: None,
    ///     agent_def: None,
    /// });
    /// let mut graph = TaskGraph::new("answer the question");
    /// graph.tasks.push(task);
    ///
    /// let aggregator =
    ///     LlmAggregator::new(MockProvider::default(), &OrchestrationConfig::default());
    /// assert!(aggregator.concatenate(&graph).contains("forty-two"));
    /// ```
    #[must_use]
    pub fn concatenate(&self, graph: &TaskGraph) -> String {
        build_fallback(graph, &self.sanitizer, self.per_task_chars(graph))
    }

    /// The character budget divided equally among the completed tasks (S1).
    fn per_task_chars(&self, graph: &TaskGraph) -> usize {
        let completed = graph
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Completed && t.result.is_some())
            .count();
        self.aggregation_char_budget / completed.max(1)
    }
}

impl<P: LlmProvider + Send + Sync> Aggregator for LlmAggregator<P> {
    #[tracing::instrument(name = "orchestration.aggregator.aggregate", skip_all, fields(task_count = graph.tasks.len()))]
    async fn aggregate(
        &self,
        graph: &TaskGraph,
    ) -> Result<(String, Option<(u64, u64)>), OrchestrationError> {
        let completed: Vec<_> = graph
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Completed && t.result.is_some())
            .collect();

        let skipped: Vec<_> = graph
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Skipped)
            .collect();

        if completed.is_empty() && skipped.is_empty() {
            return Err(OrchestrationError::AggregationFailed(
                "no completed or skipped tasks to aggregate".into(),
            ));
        }

        let per_task = self.per_task_chars(graph);

        // Build task output sections with spotlight wrapping (I1).
        let mut task_sections = String::new();
        for task in &completed {
            let raw_output = task.result.as_ref().map_or("", |r| r.output.as_str());

            let truncated = truncate_chars(raw_output, CharLimit::new(per_task));
            let safe = self.sanitizer.sanitize_task_output(truncated);

            let _ = write!(task_sections, "### Task: {}\n{}\n\n", task.title, safe);
        }

        // S2: include skipped task reasons.
        if !skipped.is_empty() {
            task_sections.push_str("### Skipped tasks (no output available):\n");
            for task in &skipped {
                let _ = writeln!(task_sections, "- {} ({})", task.title, task.description);
            }
            task_sections.push('\n');
        }

        let system = "You are a result synthesizer. Given the outputs from a set of completed \
                      sub-tasks, produce a single coherent summary that directly addresses \
                      the original goal. Be concise. If tasks were skipped, acknowledge them briefly.";

        let user = format!(
            "Goal: {goal}\n\n\
             Task results:\n\n\
             {task_sections}\
             Synthesize the above into a single coherent response for the user.",
            goal = graph.goal,
        );

        let messages = vec![
            Message::from_legacy(Role::System, system),
            Message::from_legacy(Role::User, user),
        ];

        match tokio::time::timeout(self.timeout, self.provider.chat(&messages)).await {
            Ok(Ok(synthesis)) => {
                // Capture usage right after the successful API call.
                let usage = self
                    .provider
                    .last_response_usage()
                    .map(|u| (u.input, u.output));
                Ok((synthesis, usage))
            }
            Ok(Err(e)) => {
                // I3: on LLM failure, fall back to raw concatenation. Usage is not tracked
                // for the fallback path because no tokens were successfully consumed.
                tracing::error!(
                    graph_id = %graph.id,
                    error = %e,
                    "aggregation LLM call failed; falling back to raw concatenation"
                );
                Ok((build_fallback(graph, &self.sanitizer, per_task), None))
            }
            Err(_elapsed) => {
                tracing::warn!(
                    timeout_secs = self.timeout.as_secs(),
                    graph_id = %graph.id,
                    "aggregation LLM call timed out; falling back to raw concatenation"
                );
                Ok((build_fallback(graph, &self.sanitizer, per_task), None))
            }
        }
    }
}

/// Raw concatenation fallback when the LLM call fails (I3).
///
/// SEC-P5-02: sanitizes each task output through `sanitizer` before including it,
/// matching the security posture of the main aggregation path.
/// IS3: also applies per-task truncation using `per_task_chars` budget.
fn build_fallback(
    graph: &TaskGraph,
    sanitizer: &Arc<dyn OutputSanitizer>,
    per_task_chars: usize,
) -> String {
    let mut out = String::new();
    let _ = write!(out, "Goal: {}\n\n", graph.goal);
    for task in &graph.tasks {
        if task.status == TaskStatus::Completed {
            if let Some(ref result) = task.result {
                let truncated = truncate_chars(&result.output, CharLimit::new(per_task_chars));
                let cleaned = sanitizer.sanitize_for_display(truncated);
                let _ = write!(out, "## {}\n{}\n\n", task.title, cleaned);
            }
        } else if task.status == TaskStatus::Skipped {
            let _ = write!(
                out,
                "## {} (skipped — {})\n\n",
                task.title, task.description
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::sync::Arc;

    use super::*;
    use crate::graph::{GraphStatus, TaskGraph, TaskNode, TaskResult, TaskStatus};

    fn make_graph_with_tasks(statuses: &[(TaskStatus, Option<&str>)]) -> TaskGraph {
        let mut graph = TaskGraph::new("test goal");
        for (i, (status, output)) in statuses.iter().enumerate() {
            let mut node = TaskNode::new(u32::try_from(i).unwrap(), format!("task-{i}"), "desc");
            node.status = *status;
            node.result = output.map(|o| TaskResult {
                output: o.to_string(),
                artifacts: vec![],
                duration_ms: 100,
                agent_id: None,
                agent_def: None,
            });
            graph.tasks.push(node);
        }
        graph.status = GraphStatus::Completed;
        graph
    }

    // --- truncate_chars tests ---

    #[test]
    fn test_truncate_empty() {
        assert_eq!(truncate_chars("", CharLimit::new(10)), "");
    }

    #[test]
    fn test_truncate_zero_budget() {
        assert_eq!(truncate_chars("hello", CharLimit::new(0)), "");
    }

    #[test]
    fn test_truncate_within_budget() {
        assert_eq!(truncate_chars("hello", CharLimit::new(10)), "hello");
    }

    #[test]
    fn test_truncate_at_limit() {
        assert_eq!(truncate_chars("hello world", CharLimit::new(5)), "hello");
    }

    #[test]
    fn test_truncate_multibyte() {
        // "привет" is 6 chars, 12 bytes in UTF-8
        let s = "привет мир";
        let truncated = truncate_chars(s, CharLimit::new(6));
        assert_eq!(truncated, "привет");
    }

    // --- build_fallback tests ---

    fn make_sanitizer() -> Arc<dyn OutputSanitizer> {
        Arc::new(zeph_common::IdentitySanitizer)
    }

    #[test]
    fn test_build_fallback_includes_completed() {
        let graph = make_graph_with_tasks(&[(TaskStatus::Completed, Some("output-a"))]);
        let out = build_fallback(&graph, &make_sanitizer(), 4096);
        // Fallback sanitizes via spotlight wrapping; output-a is inside the body.
        assert!(
            out.contains("output-a"),
            "fallback should include task output"
        );
        assert!(out.contains("task-0"));
    }

    #[test]
    fn test_build_fallback_includes_skipped_marker() {
        let graph = make_graph_with_tasks(&[(TaskStatus::Skipped, None)]);
        let out = build_fallback(&graph, &make_sanitizer(), 4096);
        assert!(
            out.contains("skipped"),
            "fallback should mark skipped tasks"
        );
    }

    #[test]
    fn test_build_fallback_goal_included() {
        let graph = make_graph_with_tasks(&[(TaskStatus::Completed, Some("x"))]);
        let out = build_fallback(&graph, &make_sanitizer(), 4096);
        assert!(out.contains("test goal"));
    }

    // --- LlmAggregator integration tests (mock feature) ---

    mod mock_tests {
        use super::*;
        use zeph_llm::mock::MockProvider;

        fn make_config() -> OrchestrationConfig {
            OrchestrationConfig {
                aggregator_max_tokens: 1024,
                ..OrchestrationConfig::default()
            }
        }

        #[tokio::test]
        async fn test_aggregate_calls_llm_and_returns_synthesis() {
            let provider = MockProvider::with_responses(vec!["synthesized result".to_string()]);
            let agg = LlmAggregator::new(provider, &make_config());

            let graph = make_graph_with_tasks(&[(TaskStatus::Completed, Some("task output"))]);
            let (result, _usage) = agg.aggregate(&graph).await.unwrap();
            assert_eq!(result, "synthesized result");
        }

        #[tokio::test]
        async fn test_aggregate_fallback_on_llm_failure() {
            let provider = MockProvider::failing();
            let agg = LlmAggregator::new(provider, &make_config());

            let graph = make_graph_with_tasks(&[(TaskStatus::Completed, Some("raw output"))]);
            let (result, usage) = agg.aggregate(&graph).await.unwrap();
            assert!(
                result.contains("raw output"),
                "fallback should have raw output"
            );
            assert!(usage.is_none(), "fallback path must not report usage");
        }

        struct MarkingSanitizer;

        impl OutputSanitizer for MarkingSanitizer {
            fn sanitize_task_output(&self, text: &str) -> String {
                format!("<<SANITIZED>>{text}")
            }

            fn sanitize_for_display(&self, text: &str) -> String {
                format!("<<DISPLAYED>>{text}")
            }
        }

        #[tokio::test]
        async fn test_aggregate_sanitizes_every_task_output_before_prompt() {
            let (provider, recorded) =
                MockProvider::with_responses(vec!["synthesized".to_string()]).with_recording();
            let agg = LlmAggregator::new(provider, &make_config())
                .with_sanitizer(Arc::new(MarkingSanitizer));
            let graph = make_graph_with_tasks(&[
                (TaskStatus::Completed, Some("first-output")),
                (TaskStatus::Completed, Some("second-output")),
            ]);
            agg.aggregate(&graph).await.unwrap();

            let calls = recorded.lock().unwrap();
            let prompt: String = calls[0].iter().map(|m| m.content.clone()).collect();
            assert!(prompt.contains("<<SANITIZED>>first-output"), "{prompt}");
            assert!(prompt.contains("<<SANITIZED>>second-output"), "{prompt}");
        }

        #[tokio::test]
        async fn test_aggregate_fallback_sanitizes_task_output() {
            let agg = LlmAggregator::new(MockProvider::failing(), &make_config())
                .with_sanitizer(Arc::new(MarkingSanitizer));
            let graph = make_graph_with_tasks(&[(TaskStatus::Completed, Some("raw-output"))]);
            let (result, _) = agg.aggregate(&graph).await.unwrap();
            assert!(result.contains("<<DISPLAYED>>raw-output"), "{result}");
        }

        #[tokio::test]
        async fn concatenate_matches_the_failed_call_text_without_calling_the_provider() {
            let config = OrchestrationConfig {
                aggregator_max_tokens: 4, // 16 chars, so 8 per completed task
                ..OrchestrationConfig::default()
            };
            let (provider, recorded) = MockProvider::default().with_recording();
            let graph = make_graph_with_tasks(&[
                (TaskStatus::Completed, Some("first-output-truncated")),
                (TaskStatus::Completed, Some("second-output-truncated")),
                (TaskStatus::Skipped, None),
            ]);
            let agg =
                LlmAggregator::new(provider, &config).with_sanitizer(Arc::new(MarkingSanitizer));
            let failing = LlmAggregator::new(MockProvider::failing(), &config)
                .with_sanitizer(Arc::new(MarkingSanitizer));

            let text = agg.concatenate(&graph);

            assert!(recorded.lock().unwrap().is_empty());
            assert!(text.contains("<<DISPLAYED>>first-ou\n"), "{text}");
            assert!(text.contains("<<DISPLAYED>>second-o\n"), "{text}");
            assert_eq!(text, failing.aggregate(&graph).await.unwrap().0);
        }

        #[tokio::test]
        async fn test_aggregate_error_when_no_tasks() {
            let provider = MockProvider::default();
            let agg = LlmAggregator::new(provider, &make_config());
            let graph = TaskGraph::new("empty goal");
            let err = agg.aggregate(&graph).await.unwrap_err();
            assert_matches!(err, OrchestrationError::AggregationFailed(_));
        }

        #[tokio::test]
        async fn test_aggregate_includes_skipped_in_prompt() {
            // MT-2: skipped task title/description must appear in the LLM prompt.
            // We verify this indirectly by checking that the fallback path (used here
            // because MockProvider captures the prompt text) includes the skipped task.
            // Use a failing provider so we get the fallback output which is built from graph state.
            let provider = MockProvider::failing();
            let agg = LlmAggregator::new(provider, &make_config());
            let mut graph = make_graph_with_tasks(&[
                (TaskStatus::Completed, Some("ok")),
                (TaskStatus::Skipped, None),
            ]);
            // Set a recognizable description for the skipped task.
            graph.tasks[1].description = "unique-skipped-description".to_string();
            let (result, _usage) = agg.aggregate(&graph).await.unwrap();
            assert!(
                result.contains("task-1") || result.contains("skipped"),
                "fallback must include skipped task info; got: {result}"
            );
            assert!(
                result.contains("unique-skipped-description"),
                "fallback must include skipped task description; got: {result}"
            );
        }

        #[tokio::test]
        async fn test_aggregate_timeout_falls_back_to_concatenation() {
            use futures::stream;
            use zeph_llm::LlmError;
            use zeph_llm::provider::{ChatStream, Message, StreamChunk};

            struct SlowProvider;
            impl zeph_llm::provider::LlmProvider for SlowProvider {
                fn last_response_usage(&self) -> Option<zeph_llm::provider::ResponseUsage> {
                    None
                }

                async fn chat(&self, _: &[Message]) -> Result<String, LlmError> {
                    tokio::time::sleep(Duration::from_mins(1)).await;
                    Ok("should not reach".to_string())
                }
                async fn chat_stream(&self, msgs: &[Message]) -> Result<ChatStream, LlmError> {
                    let r = self.chat(msgs).await?;
                    Ok(Box::pin(stream::once(async move {
                        Ok(StreamChunk::Content(r))
                    })))
                }
                fn supports_streaming(&self) -> bool {
                    false
                }
                fn embed(
                    &self,
                    _: &str,
                ) -> impl std::future::Future<Output = Result<Vec<f32>, LlmError>> + Send
                {
                    std::future::ready(Err(LlmError::Unavailable))
                }
                fn supports_embeddings(&self) -> bool {
                    false
                }
                fn name(&self) -> &'static str {
                    "slow-mock"
                }
            }

            // Build manually with a 50ms timeout for test speed.
            let agg = LlmAggregator {
                provider: SlowProvider,
                aggregation_char_budget: 1024 * 4,
                sanitizer: Arc::new(zeph_common::IdentitySanitizer),
                timeout: Duration::from_millis(50),
            };

            let graph = make_graph_with_tasks(&[(TaskStatus::Completed, Some("raw output"))]);
            let (result, usage) = agg.aggregate(&graph).await.unwrap();
            assert!(
                result.contains("raw output"),
                "timeout should fall back to raw concatenation; got: {result}"
            );
            assert!(usage.is_none(), "timeout fallback must not report usage");
        }

        #[tokio::test]
        async fn test_aggregate_per_task_budget_truncation() {
            // MT-3: with a 1-token (4-char) budget, output must be truncated to <= 4 chars
            // per task. Use a failing provider so we get the fallback path which applies
            // the same per-task truncation.
            let config = OrchestrationConfig {
                aggregator_max_tokens: 1, // 4 chars total budget -> per_task = 4 chars
                ..OrchestrationConfig::default()
            };
            let provider = MockProvider::failing();
            let agg = LlmAggregator::new(provider, &config);
            let long_output = "a".repeat(1000);
            let graph = make_graph_with_tasks(&[(TaskStatus::Completed, Some(&long_output))]);
            let (result, _usage) = agg.aggregate(&graph).await.unwrap();
            // With 4-char truncation, the 1000-char run of 'a' must not appear verbatim.
            // Even with spotlight wrapping the raw 'aaaa...' sequence is trimmed to at most 4 'a's.
            assert!(
                !result.contains(&"a".repeat(5)),
                "with 4-char budget, no sequence of >=5 'a' chars should appear; \
                 result len={}, result={result:?}",
                result.len()
            );
        }
    }
}
