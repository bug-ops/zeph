// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-run records of the skill-state comparison, their per-arm statistics and the output files.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::BenchError;
use crate::utils::write_atomic;

/// Which side of the comparison a run belongs to. Only `[skills.state] enabled` differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Arm {
    /// `[skills.state] enabled = true`.
    State,
    /// `[skills.state] enabled = false`: the tool history is the only memory.
    History,
}

impl Arm {
    /// Run order of one repeat; alternates so that neither arm always goes first.
    pub(super) fn order(repeat: u32) -> [Self; 2] {
        if repeat.is_multiple_of(2) {
            [Self::State, Self::History]
        } else {
            [Self::History, Self::State]
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::History => "history",
        }
    }
}

/// One agent session.
#[derive(Debug, Clone, Serialize)]
pub(super) struct RunRecord {
    pub(super) repeat: u32,
    pub(super) arm: Arm,
    /// Why the run cannot be compared; `None` for a completed run.
    pub(super) failure: Option<String>,
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) llm_calls: u64,
    pub(super) tool_calls: u64,
    pub(super) patches_accepted: u64,
    pub(super) patches_rejected: u64,
    pub(super) cleared_results: u64,
    pub(super) correct_verdicts: u64,
    pub(super) total_verdicts: u64,
    pub(super) all_audited: bool,
    pub(super) elapsed_ms: u64,
    /// The text the agent answered with, kept so the scoring can be checked by hand.
    pub(super) answer: String,
}

/// Median and range of one metric over the completed runs of an arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) struct Stat {
    median: u64,
    min: u64,
    max: u64,
}

impl Stat {
    fn of(mut values: Vec<u64>) -> Option<Self> {
        values.sort_unstable();
        let min = *values.first()?;
        let max = *values.last()?;
        let upper = *values.get(values.len() / 2)?;
        let lower = *values.get((values.len() - 1) / 2)?;
        Some(Self {
            median: u64::midpoint(lower, upper),
            min,
            max,
        })
    }
}

type Metric = (&'static str, fn(&RunRecord) -> u64);

const METRICS: [Metric; 8] = [
    ("input tokens", |r| r.input_tokens),
    ("output tokens", |r| r.output_tokens),
    ("LLM calls", |r| r.llm_calls),
    ("tool calls", |r| r.tool_calls),
    ("accepted patches", |r| r.patches_accepted),
    ("rejected patches", |r| r.patches_rejected),
    ("cleared tool results", |r| r.cleared_results),
    ("correct verdicts", |r| r.correct_verdicts),
];

/// What a comparison was run with, so two result files can be told apart.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Inputs {
    pub(super) model: String,
    pub(super) embedding_model: String,
    pub(super) skill_path: String,
    pub(super) skill_sha256: String,
    pub(super) run_timeout_secs: u64,
    pub(super) repeats: u32,
}

/// Outcome of a `skill-state` comparison: every run plus per-arm medians and ranges.
#[derive(Debug, Serialize)]
pub struct SkillStateReport {
    #[serde(flatten)]
    inputs: Inputs,
    started_at: String,
    runs: Vec<RunRecord>,
}

impl SkillStateReport {
    pub(super) fn new(inputs: Inputs, started_at: String) -> Self {
        Self {
            inputs,
            started_at,
            runs: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, run: RunRecord) {
        self.runs.push(run);
    }

    /// Number of runs that finished and therefore count in the statistics.
    #[must_use]
    pub fn completed_runs(&self) -> usize {
        self.runs.iter().filter(|r| r.failure.is_none()).count()
    }

    /// Whether each arm has at least one completed run; without that there is nothing to compare.
    #[must_use]
    pub fn both_arms_completed(&self) -> bool {
        [Arm::State, Arm::History]
            .into_iter()
            .all(|arm| self.completed(arm).next().is_some())
    }

    /// Number of runs recorded so far, failed ones included.
    #[must_use]
    pub fn total_runs(&self) -> usize {
        self.runs.len()
    }

    fn completed(&self, arm: Arm) -> impl Iterator<Item = &RunRecord> {
        self.runs
            .iter()
            .filter(move |r| r.arm == arm && r.failure.is_none())
    }

    fn cell(&self, arm: Arm, metric: fn(&RunRecord) -> u64) -> String {
        Stat::of(self.completed(arm).map(metric).collect()).map_or_else(
            || "-".to_owned(),
            |s| format!("{} [{}, {}]", s.median, s.min, s.max),
        )
    }

    /// The comparison as a Markdown document: median and `[min, max]` per arm, then failures.
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let inputs = &self.inputs;
        let mut md = format!(
            "# skill-audit: skill state vs. history\n\n- Model: {}\n- Embedding model: {}\n\
             - Skill: {} (sha256 {})\n- Repeats per arm: {}\n- Run timeout: {} s\n\
             - Started: {}\n- Verdicts per run: {}\n\n",
            inputs.model,
            inputs.embedding_model,
            inputs.skill_path,
            inputs.skill_sha256,
            inputs.repeats,
            inputs.run_timeout_secs,
            self.started_at,
            self.runs.first().map_or(0, |r| r.total_verdicts)
        );
        // Failed runs are left out of the medians, so the column heads say how many were.
        let completed = |arm: Arm| {
            let runs = self.runs.iter().filter(|r| r.arm == arm).count();
            format!("{}/{runs} runs completed", self.completed(arm).count())
        };
        let _ = writeln!(
            md,
            "| median [min, max] | state ({}) | history ({}) |\n|---|---|---|",
            completed(Arm::State),
            completed(Arm::History)
        );
        for (name, metric) in METRICS {
            let _ = writeln!(
                md,
                "| {name} | {} | {} |",
                self.cell(Arm::State, metric),
                self.cell(Arm::History, metric)
            );
        }
        let audited = |arm: Arm| {
            let all = self.completed(arm).filter(|r| r.all_audited).count();
            format!("{all}/{}", self.completed(arm).count())
        };
        let _ = writeln!(
            md,
            "| all skills audited | {} | {} |",
            audited(Arm::State),
            audited(Arm::History)
        );
        for run in &self.runs {
            if let Some(reason) = &run.failure {
                let _ = writeln!(
                    md,
                    "\nFailed: repeat {} ({}): {reason}",
                    run.repeat,
                    run.arm.label()
                );
            }
        }
        md
    }

    /// Path of the machine-readable results below `output_dir`.
    #[must_use]
    pub fn results_path(output_dir: &Path) -> PathBuf {
        output_dir.join("results.json")
    }

    /// Path of the Markdown summary below `output_dir`.
    #[must_use]
    pub fn summary_path(output_dir: &Path) -> PathBuf {
        output_dir.join("summary.md")
    }

    pub(super) fn write(&self, output_dir: &Path) -> Result<(), BenchError> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| BenchError::InvalidFormat(e.to_string()))?;
        write_atomic(&Self::results_path(output_dir), json.as_bytes())?;
        write_atomic(
            &Self::summary_path(output_dir),
            self.summary_markdown().as_bytes(),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(arm: Arm, input_tokens: u64, failure: Option<&str>) -> RunRecord {
        RunRecord {
            repeat: 0,
            arm,
            failure: failure.map(str::to_owned),
            input_tokens,
            output_tokens: 1,
            llm_calls: 1,
            tool_calls: 0,
            patches_accepted: 0,
            patches_rejected: 0,
            cleared_results: 0,
            correct_verdicts: 3,
            total_verdicts: 20,
            all_audited: false,
            elapsed_ms: 1,
            answer: String::new(),
        }
    }

    #[test]
    fn stat_is_median_and_range() {
        let stat = Stat::of(vec![9, 1, 4, 6]).unwrap();
        assert_eq!((stat.median, stat.min, stat.max), (5, 1, 9));
        assert!(Stat::of(Vec::new()).is_none());
    }

    #[test]
    fn arm_order_alternates() {
        assert_eq!(Arm::order(0), [Arm::State, Arm::History]);
        assert_eq!(Arm::order(1), [Arm::History, Arm::State]);
    }

    fn empty_report() -> SkillStateReport {
        SkillStateReport::new(
            Inputs {
                model: "m".into(),
                embedding_model: "e".into(),
                skill_path: "SKILL.md".into(),
                skill_sha256: "abc".into(),
                run_timeout_secs: 900,
                repeats: 2,
            },
            "now".into(),
        )
    }

    #[test]
    fn an_arm_without_a_completed_run_leaves_nothing_to_compare() {
        let mut report = empty_report();
        report.push(run(Arm::State, 10, None));
        report.push(run(Arm::History, 30, Some("timed out")));
        assert!(!report.both_arms_completed());
        report.push(run(Arm::History, 30, None));
        assert!(report.both_arms_completed());
    }

    #[test]
    fn failed_runs_are_listed_and_left_out_of_the_statistics() {
        let mut report = empty_report();
        report.push(run(Arm::State, 10, None));
        report.push(run(Arm::State, 1000, Some("timed out")));
        report.push(run(Arm::History, 30, None));
        let md = report.summary_markdown();
        assert!(
            md.contains("| input tokens | 10 [10, 10] | 30 [30, 30] |"),
            "{md}"
        );
        assert!(
            md.contains("| state (1/2 runs completed) | history (1/1 runs completed) |"),
            "{md}"
        );
        assert!(md.contains("Failed: repeat 0 (state): timed out"), "{md}");
        assert_eq!((report.completed_runs(), report.total_runs()), (2, 3));
    }
}
