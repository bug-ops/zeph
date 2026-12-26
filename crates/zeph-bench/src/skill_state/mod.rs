// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A/B comparison of skill execution state against plain tool history (spec 086 SC-010).
//!
//! Both arms run the `skill-audit` skill with the same model, prompt, generated fixture and the
//! `replace` context layout, each in one continuous session at temperature 0. The only difference
//! is `[skills.state] enabled`. The fixture is a temporary directory of generated skills with
//! planted defects, so every verdict has a known answer; the shell is confined to that directory
//! with network access off.
//!
//! The entry point is [`run_skill_state_bench`].

mod fixture;
mod observer;
mod report;
mod verdict;

pub use report::SkillStateReport;

use std::fmt::Write as _;
use std::mem::DropGuard;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};
use tokio::sync::watch;
use tracing::Instrument as _;
use zeph_common::timestamp;
use zeph_core::agent::Agent;
use zeph_core::config::{Config, ContextLayout};
use zeph_core::metrics::MetricsSnapshot;
use zeph_core::{AgentSessionConfig, SkillConfigParams};
use zeph_llm::any::AnyProvider;
use zeph_llm::provider::LlmProvider as _;
use zeph_skills::matcher::{SkillMatcher, SkillMatcherBackend};
use zeph_skills::registry::SkillRegistry;
use zeph_tools::{SandboxPolicy, ShellConfig, ShellExecutor, build_sandbox_with_policy};

use crate::channel::BenchmarkChannel;
use crate::deterministic::apply_deterministic_overrides;
use crate::error::BenchError;
use observer::{Observed, Observer};
use report::{Arm, Inputs, RunRecord};

const SKILL_NAME: &str = "skill-audit";
const PROMPT: &str = "Use the skill-audit skill to audit every skill under .zeph/skills/ in the \
     current directory. Read each SKILL.md once, then answer with the SKILL AUDIT REPORT covering \
     every skill.";
const MAX_TOOL_ITERATIONS: usize = 60;
/// Above any reachable number of tool pairs: pair summarization would add model calls that
/// neither arm reads, because nothing applies the summaries without a context budget.
const NO_PAIR_SUMMARIES: usize = 10_000;
const LLM_TIMEOUT_SECS: u64 = 600;
const EMBED_TIMEOUT: Duration = Duration::from_secs(60);

/// Inputs of [`run_skill_state_bench`].
///
/// # Examples
///
/// ```no_run
/// use std::num::NonZeroU32;
/// use std::time::Duration;
/// use zeph_bench::SkillStateOptions;
/// use zeph_llm::{any::AnyProvider, mock::MockProvider};
///
/// let provider = AnyProvider::Mock(MockProvider::with_responses(vec![]));
/// let options = SkillStateOptions {
///     embedding_provider: provider.clone(),
///     provider,
///     embedding_model: "embeddinggemma".into(),
///     skill_path: ".zeph/skills/skill-audit/SKILL.md".into(),
///     output_dir: "bench-out".into(),
///     repeats: NonZeroU32::new(5).unwrap(),
///     run_timeout: Duration::from_mins(15),
/// };
/// assert_eq!(options.repeats.get(), 5);
/// ```
#[derive(Debug)]
pub struct SkillStateOptions {
    /// Model that runs the audit.
    pub provider: AnyProvider,
    /// Model that embeds the query and the skill description so the skill body gets injected.
    pub embedding_provider: AnyProvider,
    /// Name of the embedding model behind `embedding_provider`, recorded in the results.
    pub embedding_model: String,
    /// The `skill-audit` `SKILL.md` to run; it must declare a `state:` block.
    pub skill_path: PathBuf,
    /// Directory that receives `results.json` and `summary.md`.
    pub output_dir: PathBuf,
    /// Runs per arm.
    pub repeats: NonZeroU32,
    /// Wall-clock limit of one run.
    pub run_timeout: Duration,
}

/// Run the comparison, writing the results after every run.
///
/// A run that times out, loses a model request, or does not exercise its arm is recorded as
/// failed and left out of the statistics. Every run changes the process working directory to its
/// fixture and restores it, so nothing else in the process may depend on the directory meanwhile.
///
/// # Errors
///
/// Returns [`BenchError`] when the skill file cannot be read or declares no `state:` block, the
/// embedding provider does not answer, no OS sandbox is available, or a file cannot be written.
///
/// # Examples
///
/// ```no_run
/// # async fn example(options: zeph_bench::SkillStateOptions) -> Result<(), zeph_bench::BenchError> {
/// let report = zeph_bench::run_skill_state_bench(options).await?;
/// println!("{}", report.summary_markdown());
/// # Ok(())
/// # }
/// ```
pub async fn run_skill_state_bench(
    options: SkillStateOptions,
) -> Result<SkillStateReport, BenchError> {
    let skill_md = std::fs::read_to_string(&options.skill_path)?;
    let output_dir = std::path::absolute(&options.output_dir)?;
    std::fs::create_dir_all(&output_dir)?;
    check_embeddings(&options.embedding_provider).await?;

    let provider = apply_deterministic_overrides(options.provider.clone(), false);
    let mut report = SkillStateReport::new(
        Inputs {
            model: provider.model_identifier().to_owned(),
            embedding_model: options.embedding_model.clone(),
            skill_path: options.skill_path.display().to_string(),
            skill_sha256: sha256_hex(skill_md.as_bytes()),
            run_timeout_secs: options.run_timeout.as_secs(),
            repeats: options.repeats.get(),
        },
        timestamp::utc_now_rfc3339(),
    );
    for repeat in 0..options.repeats.get() {
        for arm in Arm::order(repeat) {
            let session = Session {
                provider: &provider,
                options: &options,
                skill_md: &skill_md,
                repeat,
                arm,
            };
            let span = tracing::info_span!("bench.skill_state.run", repeat, ?arm);
            let run = Box::pin(session.run().instrument(span)).await?;
            tracing::info!(repeat, ?arm, failure = ?run.failure, "skill-state run finished");
            report.push(run);
            report.write(&output_dir)?;
        }
    }
    Ok(report)
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

async fn check_embeddings(provider: &AnyProvider) -> Result<(), BenchError> {
    match tokio::time::timeout(EMBED_TIMEOUT, provider.embed("skill audit")).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(BenchError::Other(format!(
            "the embedding provider cannot embed ({e}); without embeddings the skill body is not \
             injected"
        ))),
        Err(_) => Err(BenchError::Other("the embedding probe timed out".into())),
    }
}

/// One run: a fresh fixture, a fresh agent, one prompt.
struct Session<'a> {
    provider: &'a AnyProvider,
    options: &'a SkillStateOptions,
    skill_md: &'a str,
    repeat: u32,
    arm: Arm,
}

impl Session<'_> {
    async fn run(self) -> Result<RunRecord, BenchError> {
        let workspace = tempfile::tempdir()?;
        let root = workspace.path().canonicalize()?;
        let audit_root = root.join("audit");
        fixture::write_fixtures(&audit_root)?;
        let (registry, marker) = load_skill(&root.join("registry"), self.skill_md)?;

        let previous = std::env::current_dir()?;
        std::env::set_current_dir(&audit_root)?;
        let _cwd = DropGuard::new(previous, |dir| {
            if let Err(e) = std::env::set_current_dir(&dir) {
                tracing::warn!(error = %e, "cannot restore the working directory");
            }
        });

        let observer = Arc::new(Observer::new(marker));
        let (metrics_tx, metrics_rx) = watch::channel(MetricsSnapshot::default());
        let mut agent = self
            .build_agent(registry, &audit_root)
            .await?
            .with_runtime_layer(observer.clone())
            .with_metrics(metrics_tx);
        // `with_metrics` seeds the prompt counter with an estimate of the system prompt.
        let (input_before, output_before) = {
            let m = metrics_rx.borrow();
            (m.prompt_tokens, m.completion_tokens)
        };

        let started = Instant::now();
        let outcome = tokio::time::timeout(self.options.run_timeout, Box::pin(agent.run())).await;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (input_after, output_after) = {
            let m = metrics_rx.borrow();
            (m.prompt_tokens, m.completion_tokens)
        };
        let answer = agent
            .into_channel()
            .into_responses()
            .into_iter()
            .map(|r| r.text)
            .collect::<Vec<_>>()
            .join("\n\n");

        let seen = observer.snapshot();
        let failure = match outcome {
            Err(_) => Some("timed out".to_owned()),
            Ok(Err(e)) => Some(format!("agent error: {e}")),
            Ok(Ok(())) => invalid_run(self.arm, &seen),
        };
        let score = verdict::score(&answer);
        Ok(RunRecord {
            repeat: self.repeat,
            arm: self.arm,
            failure,
            input_tokens: input_after.saturating_sub(input_before),
            output_tokens: output_after.saturating_sub(output_before),
            llm_calls: seen.responses.into(),
            tool_calls: seen.tool_calls.into(),
            patches_accepted: seen.patches_accepted.into(),
            patches_rejected: seen.patches_rejected.into(),
            cleared_results: seen.cleared_results.into(),
            correct_verdicts: score.correct.into(),
            total_verdicts: score.total.into(),
            all_audited: score.all_audited,
            elapsed_ms,
            answer,
        })
    }

    async fn build_agent(
        &self,
        registry: SkillRegistry,
        audit_root: &Path,
    ) -> Result<Agent<BenchmarkChannel>, BenchError> {
        let embed = self.options.embedding_provider.clone();
        let matcher = SkillMatcher::new(&registry.all_meta(), embed.embed_fn())
            .await
            .ok_or_else(|| BenchError::Other("cannot embed the skill description".into()))?;

        let mut config = Config::default();
        config.agent.max_tool_iterations = MAX_TOOL_ITERATIONS;
        config.memory.tool_call_cutoff = NO_PAIR_SUMMARIES;
        config.timeouts.llm_seconds = LLM_TIMEOUT_SECS;
        config.skills.state.enabled = self.arm == Arm::State;
        let mut skills = SkillConfigParams::from(&config.skills);
        skills.min_injection_score = 0.0;
        let mut session = AgentSessionConfig::from_config(&config, 0);
        self.provider
            .model_identifier()
            .clone_into(&mut session.model_name);

        let agent = Agent::new(
            self.provider.clone(),
            BenchmarkChannel::new(vec![PROMPT.to_owned()]),
            registry,
            Some(SkillMatcherBackend::InMemory(matcher)),
            1,
            confined_shell(audit_root)?,
        )
        .apply_session_config(session)
        .with_embedding_provider(embed)
        .with_skill_config(skills)
        .with_context_layout(
            ContextLayout::Replace,
            config.memory.turn_context_budget_ratio.get(),
            config.memory.history_trim_watermark.get(),
        )
        .with_bare_mode(true);
        Ok(agent)
    }
}

/// Copy the skill into its own registry directory, outside the audited one, and return a line of
/// its body to look for in the requests.
fn load_skill(dir: &Path, skill_md: &str) -> Result<(SkillRegistry, String), BenchError> {
    let skill_dir = dir.join(SKILL_NAME);
    std::fs::create_dir_all(&skill_dir)?;
    std::fs::write(skill_dir.join("SKILL.md"), skill_md)?;
    let registry = SkillRegistry::load(&[dir]);
    let skill = registry
        .skill(SKILL_NAME)
        .map_err(|e| BenchError::InvalidFormat(format!("cannot load {SKILL_NAME}: {e}")))?;
    if skill.meta.state.is_none() {
        return Err(BenchError::InvalidFormat(format!(
            "{SKILL_NAME} declares no `state:` block, so both arms would be identical"
        )));
    }
    let marker = skill
        .body
        .lines()
        .filter(|l| !l.contains(['<', '&']))
        .max_by_key(|l| l.len())
        .unwrap_or_default()
        .trim()
        .to_owned();
    Ok((registry, marker))
}

/// Shell confined to `root` by the path allowlist and the OS sandbox, with network access off.
fn confined_shell(root: &Path) -> Result<ShellExecutor, BenchError> {
    let sandbox = build_sandbox_with_policy(true, true, false)
        .map_err(|e| BenchError::Other(format!("an OS sandbox is required: {e}")))?;
    let policy = SandboxPolicy {
        allow_read: vec![root.to_path_buf()],
        // `2>/dev/null` is a common idiom; without it the model sees spurious errors.
        allow_write: vec![root.to_path_buf(), PathBuf::from("/dev/null")],
        ..SandboxPolicy::default()
    }
    .canonicalized();
    let config = ShellConfig {
        allowed_paths: vec![root.display().to_string()],
        allow_network: false,
        ..ShellConfig::default()
    };
    Ok(ShellExecutor::new(&config).with_sandbox(Arc::from(sandbox), policy))
}

/// Why a finished run does not measure its arm, if it does not.
fn invalid_run(arm: Arm, seen: &Observed) -> Option<String> {
    let reason = if seen.requests == 0 {
        "no model request was sent"
    } else if !seen.last_request_answered {
        "a model request failed"
    } else if !seen.skill_body_seen {
        "the skill body never reached the model"
    } else if seen.patch_tool_offered != (arm == Arm::State) {
        "skill_state_patch was not offered as the arm requires"
    } else {
        return None;
    };
    Some(reason.to_owned())
}
