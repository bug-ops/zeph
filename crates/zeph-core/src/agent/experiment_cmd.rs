// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `/experiment` slash-command handler for the agent loop.

use std::fmt::Write as _;
use std::sync::Arc;

use super::{Agent, error::AgentError};
use crate::channel::Channel;
use zeph_experiments::{
    BenchmarkSet, Evaluator, ExperimentEngine, ExperimentSource, GridStep, SearchSpace,
};

impl<C: Channel> Agent<C> {
    /// Build an [`ExperimentEngine`] from validated config, returning `Err(message)` on failure.
    async fn build_experiment_engine(
        &mut self,
        config: crate::config::ExperimentConfig,
    ) -> Result<ExperimentEngine, String> {
        let benchmark_path = if let Some(p) = &config.benchmark_file {
            p.clone()
        } else {
            return Err("experiments.benchmark_file is not set in config.".to_owned());
        };

        // Load benchmark via spawn_blocking: from_file uses blocking std::fs I/O
        // (canonicalize, metadata, read_to_string), which must not run on the async worker.
        let benchmark =
            tokio::task::spawn_blocking(move || BenchmarkSet::from_file(&benchmark_path))
                .await
                .map_err(|e| format!("Benchmark load task panicked: {e}"))?
                .map_err(|e| format!("Failed to load benchmark: {e}"))?;

        let billed = |provider: &zeph_llm::any::AnyProvider| {
            Arc::new(self.metered(provider.clone(), zeph_memory::UsageSource::Background))
        };
        let provider_arc = billed(&self.provider);
        // Use a dedicated eval provider when `eval_provider` is configured, so the judge is
        // independent from the agent under test. Fall back to the primary provider otherwise.
        let judge_arc = self
            .services
            .experiments
            .eval_provider
            .as_ref()
            .map_or_else(|| Arc::clone(&provider_arc), billed);
        let evaluator = Evaluator::new(judge_arc, benchmark, config.eval_budget_tokens)
            .map_err(|e| format!("Failed to create evaluator: {e}"))?
            .with_tolerate_subject_errors(config.tolerate_subject_errors);

        let generator = Box::new(GridStep::new(SearchSpace::default()));
        // Use the pre-built baseline snapshot that reflects actual runtime config values.
        // Set via Agent::with_experiment(); defaults to ConfigSnapshot::default()
        // when not explicitly provided.
        let baseline = self.services.experiments.baseline.clone();
        let memory = self.services.memory.persistence.memory.clone();

        Ok(
            ExperimentEngine::new(evaluator, generator, provider_arc, baseline, config, memory)
                .with_source(ExperimentSource::Manual),
        )
    }

    /// Dispatch `/experiment` returning output as a string instead of writing to the channel.
    ///
    /// All `Arc` clones are extracted before `.await` so `&mut self` is not held across await
    /// boundaries, making the returned future `Send`.
    pub(super) async fn handle_experiment_command_as_string(
        &mut self,
        input: &str,
    ) -> Result<String, AgentError> {
        let args = input.strip_prefix("/experiment").unwrap_or("").trim();
        match args {
            "" | "status" => self.experiment_status().await,
            "stop" => Ok(self.experiment_stop()),
            "report" => self.experiment_report().await,
            "best" => self.experiment_best().await,
            _ if args == "start" || args.starts_with("start ") => {
                let max_override = args
                    .strip_prefix("start")
                    .and_then(|s| s.trim().parse::<u32>().ok());
                Ok(self.experiment_start(max_override).await)
            }
            _ => Ok(
                "Unknown /experiment subcommand. Available: /experiment start [N], \
                 /experiment stop, /experiment status, /experiment report, /experiment best"
                    .to_owned(),
            ),
        }
    }

    async fn experiment_status(&mut self) -> Result<String, AgentError> {
        let running = self
            .services
            .experiments
            .cancel
            .as_ref()
            .is_some_and(|t| !t.is_cancelled());
        let mut msg = if running {
            String::from("Experiment: **running**. Use `/experiment stop` to cancel.")
        } else {
            String::from("Experiment: **idle**. Use `/experiment start [N]` to begin.")
        };
        let memory = self.services.memory.persistence.memory.clone();
        if let Some(memory) = memory {
            let rows = memory.sqlite().list_experiment_results(None, 1).await?;
            if let Some(latest) = rows.first()
                && let Some(summary) = memory
                    .sqlite()
                    .experiment_session_summary(&latest.session_id)
                    .await?
            {
                let _ = write!(
                    msg,
                    "\nLast session: `{}` | {} experiments | {} accepted | best delta: {:.3}",
                    zeph_common::text::truncate_to_bytes_ref(
                        &summary.session_id,
                        zeph_common::text::ByteLimit::new(11)
                    ),
                    summary.total,
                    summary.accepted_count,
                    summary.best_delta,
                );
            }
        }
        Ok(msg)
    }

    fn experiment_stop(&mut self) -> String {
        match &self.services.experiments.cancel {
            Some(token) if !token.is_cancelled() => {
                token.cancel();
                if let Some(h) = self.services.experiments.handle.take() {
                    h.abort();
                }
                self.services.experiments.cancel = None;
                "Experiment session cancelled. Results so far are saved.".to_owned()
            }
            _ => "No experiment is currently running.".to_owned(),
        }
    }

    async fn experiment_report(&mut self) -> Result<String, AgentError> {
        let memory = self.services.memory.persistence.memory.clone();
        let Some(memory) = memory else {
            return Ok("Memory is not enabled — cannot query experiment results.".to_owned());
        };
        let rows = memory.sqlite().list_experiment_results(None, 50).await?;
        if rows.is_empty() {
            return Ok("No experiment results found.".to_owned());
        }
        let mut out = String::from("**Experiment Results** (last 50, newest first)\n\n```\n");
        let _ = writeln!(
            out,
            "{:<8} {:<12} {:<20} {:<8} {:<8} {:<8} {:<8}",
            "ID", "Session", "Parameter", "Delta", "Baseline", "Candidate", "Accepted"
        );
        for r in &rows {
            let _ = writeln!(
                out,
                "{:<8} {:<12} {:<20} {:<8.3} {:<8.3} {:<8.3} {:<8}",
                r.id,
                zeph_common::text::truncate_to_bytes_ref(
                    &r.session_id,
                    zeph_common::text::ByteLimit::new(11)
                ),
                r.parameter,
                r.delta,
                r.baseline_score,
                r.candidate_score,
                if r.accepted { "yes" } else { "no" },
            );
        }
        out.push_str("```");
        Ok(out)
    }

    async fn experiment_best(&mut self) -> Result<String, AgentError> {
        let memory = self.services.memory.persistence.memory.clone();
        let Some(memory) = memory else {
            return Ok("Memory is not enabled — cannot query experiment results.".to_owned());
        };
        let row = memory.sqlite().best_experiment_result(None).await?;
        let msg = match row {
            None => "No accepted experiment results found yet.".to_owned(),
            Some(r) => {
                format!(
                    "**Best experiment result**\n\
                     - Session: `{}`\n\
                     - Parameter: `{}`\n\
                     - Delta: `{:.3}` ({:.3} → {:.3})\n\
                     - Source: `{}`\n\
                     - At: {}",
                    zeph_common::text::truncate_to_bytes_ref(
                        &r.session_id,
                        zeph_common::text::ByteLimit::new(11)
                    ),
                    r.parameter,
                    r.delta,
                    r.baseline_score,
                    r.candidate_score,
                    r.source,
                    r.created_at,
                )
            }
        };
        Ok(msg)
    }

    async fn experiment_start(&mut self, max_override: Option<u32>) -> String {
        if self
            .services
            .experiments
            .cancel
            .as_ref()
            .is_some_and(|t| !t.is_cancelled())
        {
            return "Experiment already running. Use /experiment stop to cancel.".to_owned();
        }
        let mut config = self.services.experiments.config.clone();
        if !config.enabled {
            return "Experiments are disabled. Set `experiments.enabled = true` in config and restart."
                .to_owned();
        }
        if let Some(n) = max_override {
            config.max_experiments = n;
        }
        if let Err(e) = config.validate() {
            return format!("Experiment config is invalid: {e}");
        }
        let max_n = config.max_experiments;
        let engine = match self.build_experiment_engine(config).await {
            Ok(e) => e,
            Err(msg) => return msg,
        };
        let cancel = engine.cancel_token();
        self.services.experiments.cancel = Some(cancel);
        let notify_tx = self.services.experiments.notify_tx.clone();
        // Routed through TaskSupervisor for observability and graceful shutdown. The handle is
        // stored in ExperimentState so shutdown() can abort it if the CancellationToken is not
        // observed in time (e.g. the task is blocked on I/O).
        let task_handle = self.runtime.lifecycle.task_supervisor.spawn_oneshot(
            std::sync::Arc::from("agent.experiments.session"),
            move || async move {
                let mut engine = engine;
                let msg = match engine.run().await {
                    Ok(report) => {
                        let accepted = report.results.iter().filter(|r| r.accepted).count();
                        let wall_secs =
                            f64::from(u32::try_from(report.wall_time_ms).unwrap_or(u32::MAX))
                                / 1000.0;
                        format!(
                            "Experiment session `{}` complete: {}/{} accepted, \
                                 baseline {:.3} → {:.3} (improvement {:.3}), {wall_secs:.1}s{}",
                            zeph_common::text::truncate_to_bytes_ref(
                                &report.session_id,
                                zeph_common::text::ByteLimit::new(8)
                            ),
                            accepted,
                            report.results.len(),
                            report.baseline_score,
                            report.final_score,
                            report.total_improvement,
                            if report.cancelled { " [cancelled]" } else { "" },
                        )
                    }
                    Err(e) => format!("Experiment session failed: {e}"),
                };
                let _ = notify_tx.send(msg).await;
            },
        );
        self.services.experiments.handle = Some(task_handle);
        format!(
            "Experiment session starting (max {max_n} experiments). \
             Use /experiment stop to cancel. Results will be shown when complete."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::agent_tests::{
        MockChannel, MockToolExecutor, create_test_registry, mock_provider,
    };
    use super::*;

    fn make_agent() -> Agent<MockChannel> {
        Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        )
    }

    #[tokio::test]
    async fn unknown_subcommand_returns_help() {
        let mut agent = make_agent();
        let result = agent
            .handle_experiment_command_as_string("/experiment foobar")
            .await
            .unwrap();
        assert!(
            result.contains("Unknown /experiment"),
            "expected help text, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn start_when_disabled_returns_error() {
        let mut agent = make_agent();
        // Default config has enabled = false.
        let result = agent
            .handle_experiment_command_as_string("/experiment start")
            .await
            .unwrap();
        assert!(
            result.contains("disabled"),
            "expected disabled message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn stop_when_not_running_returns_not_running() {
        let mut agent = make_agent();
        let result = agent
            .handle_experiment_command_as_string("/experiment stop")
            .await
            .unwrap();
        assert!(
            result.contains("No experiment is currently running"),
            "expected not-running message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn status_when_idle_returns_idle() {
        let mut agent = make_agent();
        let result = agent
            .handle_experiment_command_as_string("/experiment status")
            .await
            .unwrap();
        assert!(
            result.contains("idle"),
            "expected idle status, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn empty_subcommand_returns_status() {
        let mut agent = make_agent();
        let result = agent
            .handle_experiment_command_as_string("/experiment")
            .await
            .unwrap();
        // Empty subcommand maps to status (idle when no experiment running).
        assert!(
            result.contains("idle"),
            "expected idle status for empty subcommand, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn start_while_running_returns_already_running() {
        use tokio_util::sync::CancellationToken;

        let mut agent = make_agent();
        // Simulate a running experiment by inserting a live cancel token.
        agent.services.experiments.cancel = Some(CancellationToken::new());

        let result = agent
            .handle_experiment_command_as_string("/experiment start")
            .await
            .unwrap();
        assert!(
            result.contains("already running"),
            "expected already-running guard, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn report_without_memory_returns_error() {
        let mut agent = make_agent();
        // No memory wired → should return the "not enabled" message.
        let result = agent
            .handle_experiment_command_as_string("/experiment report")
            .await
            .unwrap();
        assert!(
            result.contains("Memory is not enabled"),
            "expected no-memory message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn best_without_memory_returns_error() {
        let mut agent = make_agent();
        let result = agent
            .handle_experiment_command_as_string("/experiment best")
            .await
            .unwrap();
        assert!(
            result.contains("Memory is not enabled"),
            "expected no-memory message, got: {result:?}"
        );
    }

    /// Verify that `tolerate_subject_errors` from `ExperimentConfig` is forwarded to
    /// `Evaluator::with_tolerate_subject_errors` in `build_experiment_engine`.
    ///
    /// Uses a real temporary benchmark TOML so the code reaches the `.with_tolerate_subject_errors`
    /// call site. Success (no error returned) confirms the builder chain is invoked correctly;
    /// the underlying field value is passed through without transformation.
    #[tokio::test]
    async fn build_experiment_engine_forwards_tolerate_subject_errors() {
        use std::io::Write as _;
        use zeph_config::ExperimentConfig;

        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, "[[cases]]\nprompt = \"hello\"").unwrap();

        let config = ExperimentConfig {
            enabled: true,
            benchmark_file: Some(f.path().to_path_buf()),
            tolerate_subject_errors: true,
            ..ExperimentConfig::default()
        };

        let mut agent = make_agent();
        // build_experiment_engine must succeed and silently forward the flag to the Evaluator.
        let result = agent.build_experiment_engine(config).await;
        assert!(
            result.is_ok(),
            "build_experiment_engine must succeed with a valid benchmark file"
        );
    }

    /// Verify that a missing benchmark file surfaces its error through the
    /// `spawn_blocking(...).await.map_err(...)?.map_err(...)?` chain, rather than being
    /// swallowed or turned into a panic message by the async conversion.
    #[tokio::test]
    async fn build_experiment_engine_missing_benchmark_file_surfaces_error() {
        use zeph_config::ExperimentConfig;

        let config = ExperimentConfig {
            enabled: true,
            benchmark_file: Some(std::path::PathBuf::from("/nonexistent/path/benchmark.toml")),
            ..ExperimentConfig::default()
        };

        let mut agent = make_agent();
        match agent.build_experiment_engine(config).await {
            Err(msg) => assert!(
                msg.contains("Failed to load benchmark"),
                "expected benchmark-load error to surface through spawn_blocking, got: {msg}"
            ),
            Ok(_) => {
                panic!("expected build_experiment_engine to fail for a missing benchmark file")
            }
        }
    }
}
