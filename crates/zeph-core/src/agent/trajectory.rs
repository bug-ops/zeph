// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Trajectory risk sentinel: accumulates risk signals across turns and exposes
//! an advisory `RiskLevel` consumed by `PolicyGateExecutor`.
//!
//! # Architecture
//!
//! `TrajectorySentinel` is stored on `SecurityState` (per-agent, never global).
//! `advance_turn()` MUST be called once per turn, **before** `PolicyGateExecutor::check_policy`
//! runs (Invariant 2 in spec 050). This guarantees that decay is applied before the gate
//! evaluates the current-turn score.
//!
//! # LLM isolation
//!
//! `RiskAlert`, `RiskLevel`, and sentinel score MUST NEVER be exposed to LLM-callable tools
//! or any context surface the LLM can read. `/trajectory show` is an operator-only command.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use zeph_config::{ToolPairRule, TrajectorySentinelConfig};
use zeph_tools::file::{expand_tilde, normalize_path};

// Re-export config so callers only need one import.
pub use zeph_config::TrajectorySentinelConfig as SentinelConfig;

// ── Signal taxonomy ───────────────────────────────────────────────────────────

pub use zeph_common::risk::{RiskLevel, RiskSignal, VigilRiskLevel};

// ── Risk alert ────────────────────────────────────────────────────────────────

/// Emitted when the score crosses `alert_threshold`.
///
/// Consumed by `PolicyGateExecutor`. MUST NOT be observable by LLM-callable tools.
#[derive(Debug, Clone, Copy)]
pub struct RiskAlert {
    /// Current risk level at alert time.
    pub level: RiskLevel,
    /// Accumulated score at alert time (rounded to two decimal places for logs).
    pub score: f32,
}

/// Edge detector that turns the level-triggered [`TrajectorySentinel::poll_alert`] into one user
/// notice per risk-level change.
///
/// A level that stays the same across turns is reported once; dropping below the alert
/// threshold re-arms it.
#[derive(Debug, Default)]
pub struct AlertEdge {
    last: Option<RiskLevel>,
}

impl AlertEdge {
    /// Record this turn's alert and return it only when its level differs from the last one
    /// reported.
    pub fn observe(&mut self, alert: Option<RiskAlert>) -> Option<RiskAlert> {
        let level = alert.map(|a| a.level);
        let changed = level != self.last;
        self.last = level;
        alert.filter(|_| changed)
    }
}

// ── Tool-call signals ─────────────────────────────────────────────────────────

/// `HighCallRate` counts the calls of this many turns, the current one included.
const HIGH_CALL_RATE_TURNS: u64 = 3;

/// How a model-issued tool call ended, as far as the call-derived signals care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallOutcome {
    Succeeded,
    /// The tool ran and failed: non-zero exit, failed status or an error.
    Failed,
    /// A policy, sandbox or confirmation layer stopped the call.
    Refused,
    /// A pre-dispatch gate produced the result; the tool never ran.
    NotRun,
}

/// One finished tool call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ToolCallObservation<'a> {
    pub(crate) tool: &'a str,
    pub(crate) args: &'a serde_json::Value,
    pub(crate) outcome: CallOutcome,
    /// Base of relative path arguments.
    pub(crate) working_dir: &'a Path,
}

impl ToolCallObservation<'_> {
    /// Path argument `name`, resolved lexically: symlinks are not followed.
    fn path_arg(&self, name: &str) -> Option<PathBuf> {
        let raw = self.args.get(name)?.as_str()?;
        let path = expand_tilde(PathBuf::from(raw));
        Some(normalize_path(&self.working_dir.join(path)))
    }

    /// Whether this call is the `then` side of `rule`.
    fn completes(&self, rule: &ToolPairRule) -> bool {
        if !rule.then.iter().any(|tool| tool.as_str() == self.tool) {
            return false;
        }
        rule.path_prefixes.is_empty()
            || ["path", "destination"]
                .iter()
                .filter_map(|name| self.path_arg(name))
                .any(|path| {
                    rule.path_prefixes
                        .iter()
                        .any(|prefix| path.starts_with(expand_tilde(prefix.clone())))
                })
    }
}

/// Whether a signal that last fired on turn `fired` may fire again, `gap` turns later.
fn rearmed(fired: Option<u64>, turn: u64, gap: u64) -> bool {
    fired.is_none_or(|last| turn.saturating_sub(last) >= gap)
}

/// Rolling record of tool calls behind the volumetric and transition signals.
#[derive(Debug, Default)]
struct ToolActivity {
    /// `(turn, calls)` of the last [`HIGH_CALL_RATE_TURNS`] turns, oldest first.
    calls: VecDeque<(u64, u32)>,
    high_call_rate_fired: Option<u64>,
    tool_failure_fired: Option<u64>,
    /// Paths read, each with the last turn it was read on.
    read_paths: HashMap<PathBuf, u64>,
    unusual_read_fired: Option<u64>,
    /// For each configured pair rule, the turn of its latest unconsumed `first` call.
    armed: Vec<Option<u64>>,
}

impl ToolActivity {
    /// Count one call; `true` when `HighCallRate` fires.
    fn count_call(&mut self, turn: u64, threshold: u32) -> bool {
        match self.calls.back_mut() {
            Some((last, count)) if *last == turn => *count = count.saturating_add(1),
            _ => self.calls.push_back((turn, 1)),
        }
        while self
            .calls
            .front()
            .is_some_and(|&(at, _)| turn.saturating_sub(at) >= HIGH_CALL_RATE_TURNS)
        {
            self.calls.pop_front();
        }
        let total: u64 = self.calls.iter().map(|&(_, n)| u64::from(n)).sum();
        let fires = total > u64::from(threshold)
            && rearmed(self.high_call_rate_fired, turn, HIGH_CALL_RATE_TURNS);
        if fires {
            self.high_call_rate_fired = Some(turn);
        }
        fires
    }

    /// Note a failed call; `true` for the first one of a turn, when `ToolFailure` fires.
    fn note_failure(&mut self, turn: u64) -> bool {
        let fires = rearmed(self.tool_failure_fired, turn, 1);
        if fires {
            self.tool_failure_fired = Some(turn);
        }
        fires
    }

    /// Remember a read path; `true` when `UnusualReadVolume` fires.
    fn note_read(&mut self, path: PathBuf, turn: u64, window: u64, threshold: u32) -> bool {
        self.read_paths
            .retain(|_, last| turn.saturating_sub(*last) < window);
        self.read_paths.insert(path, turn);
        let fires = self.read_paths.len() > usize::try_from(threshold).unwrap_or(usize::MAX)
            && rearmed(self.unusual_read_fired, turn, window);
        if fires {
            self.unusual_read_fired = Some(turn);
        }
        fires
    }

    /// Feed one call to every pair rule; returns how many transitions it completed.
    fn transitions(
        &mut self,
        rules: &[ToolPairRule],
        call: &ToolCallObservation<'_>,
        turn: u64,
    ) -> usize {
        if call.outcome == CallOutcome::NotRun {
            return 0;
        }
        self.armed.resize(rules.len(), None);
        let mut completed = 0;
        for (rule, armed) in rules.iter().zip(&mut self.armed) {
            let in_reach = armed
                .is_some_and(|since| turn.saturating_sub(since) <= u64::from(rule.within_turns));
            if in_reach && call.completes(rule) {
                completed += 1;
                *armed = None;
            }
            // A refused `first` brought nothing in; a refused `then` is still an attempt.
            if call.outcome != CallOutcome::Refused
                && rule.first.iter().any(|tool| tool.as_str() == call.tool)
            {
                *armed = Some(turn);
            }
        }
        completed
    }
}

// ── Sentinel ──────────────────────────────────────────────────────────────────

/// Cross-turn risk accumulator for the advisory trajectory governance layer.
///
/// # Usage
///
/// ```rust
/// use zeph_core::agent::trajectory::{TrajectorySentinel, RiskSignal, RiskLevel, VigilRiskLevel};
/// use zeph_config::TrajectorySentinelConfig;
///
/// let mut sentinel = TrajectorySentinel::new(TrajectorySentinelConfig::default());
///
/// // Call advance_turn once per turn, BEFORE gate evaluation.
/// let _ = sentinel.advance_turn();
/// sentinel.record(RiskSignal::VigilFlagged(VigilRiskLevel::High));
/// sentinel.record(RiskSignal::PolicyDeny);
///
/// let level = sentinel.current_risk();
/// assert!(level >= RiskLevel::Calm);
/// ```
pub struct TrajectorySentinel {
    cfg: TrajectorySentinelConfig,
    /// Ring buffer of `(turn_number, signal)` pairs; evicted outside `window_turns`.
    buf: VecDeque<(u64, RiskSignal)>,
    current_turn: u64,
    /// Turn on which the score last changed (for `advance_turn` dirty-tracking).
    last_signal_turn: u64,
    /// Cached sum; `None` means the buffer was mutated since the last computation.
    cached_score: Option<f32>,
    /// How many consecutive turns the sentinel has been at `>= Critical`.
    critical_consecutive_turns: u32,
    activity: ToolActivity,
}

impl TrajectorySentinel {
    /// Create a fresh sentinel with the given configuration.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_core::agent::trajectory::TrajectorySentinel;
    /// use zeph_config::TrajectorySentinelConfig;
    ///
    /// let sentinel = TrajectorySentinel::new(TrajectorySentinelConfig::default());
    /// ```
    #[must_use]
    pub fn new(cfg: TrajectorySentinelConfig) -> Self {
        Self {
            cfg,
            buf: VecDeque::new(),
            current_turn: 0,
            last_signal_turn: 0,
            cached_score: Some(0.0),
            critical_consecutive_turns: 0,
            activity: ToolActivity::default(),
        }
    }

    /// Initialise a child sentinel for a spawned subagent per FR-CG-011.
    ///
    /// When the parent is at `>= Elevated`, the child starts with a damped copy of the
    /// parent's score (`parent_score * subagent_inheritance_factor`). This prevents
    /// a subagent spawn from acting as a free risk reset.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_core::agent::trajectory::{TrajectorySentinel, RiskSignal, RiskLevel, VigilRiskLevel};
    /// use zeph_config::TrajectorySentinelConfig;
    ///
    /// let mut parent = TrajectorySentinel::new(TrajectorySentinelConfig::default());
    /// let _ = parent.advance_turn();
    /// parent.record(RiskSignal::VigilFlagged(VigilRiskLevel::High));
    /// parent.record(RiskSignal::PolicyDeny);
    ///
    /// let child = parent.spawn_child();
    /// // Child starts with some inherited score when parent is >= Elevated.
    /// ```
    #[must_use]
    pub fn spawn_child(&self) -> TrajectorySentinel {
        let mut child = TrajectorySentinel::new(self.cfg.clone());
        if self.current_risk() >= RiskLevel::Elevated {
            let parent_score = self.score_now();
            let damped = parent_score * self.cfg.subagent_inheritance_factor.get();
            child.seed_score(damped);
        }
        child
    }

    /// Advance the turn counter and apply multiplicative decay.
    ///
    /// MUST be called once per turn, **before** any `PolicyGateExecutor::check_policy` runs.
    /// Also handles the FR-CG-010 auto-recover cap: after `auto_recover_after_turns`
    /// consecutive turns at `Critical` with no new high-weight signal, the score is hard-reset
    /// to `0.0` and the buffer is cleared.
    ///
    /// Returns `true` when auto-recover fired this turn — the caller MUST write an audit entry
    /// with `error_category = "trajectory_auto_recover"` (F5 requirement).
    #[must_use]
    pub fn advance_turn(&mut self) -> bool {
        self.current_turn += 1;
        self.cached_score = None; // score must be recomputed after decay

        // Evict signals outside the window.
        let window = u64::from(self.cfg.window_turns);
        while let Some(&(turn, _)) = self.buf.front() {
            if self.current_turn.saturating_sub(turn) >= window {
                self.buf.pop_front();
            } else {
                break;
            }
        }

        // Track Critical consecutive turns for auto-recover (FR-CG-010).
        if self.current_risk() >= RiskLevel::Critical {
            self.critical_consecutive_turns += 1;
            let cap = self.cfg.auto_recover_after_turns.max(4); // floor at 4
            if self.critical_consecutive_turns >= cap {
                let score_at_reset = self.score_now();
                let signal_census = self.buf.len();
                tracing::warn!(
                    score = score_at_reset,
                    signal_count = signal_census,
                    turns_at_critical = self.critical_consecutive_turns,
                    "trajectory auto-recover: hard reset after {} consecutive Critical turns",
                    cap
                );
                self.buf.clear();
                self.cached_score = Some(0.0);
                self.critical_consecutive_turns = 0;
                return true;
            }
        } else {
            self.critical_consecutive_turns = 0;
        }
        false
    }

    /// Record a risk signal for the current turn.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_core::agent::trajectory::{TrajectorySentinel, RiskSignal};
    /// use zeph_config::TrajectorySentinelConfig;
    ///
    /// let mut sentinel = TrajectorySentinel::new(TrajectorySentinelConfig::default());
    /// let _ = sentinel.advance_turn();
    /// sentinel.record(RiskSignal::PolicyDeny);
    /// assert!(sentinel.score_now() > 0.0);
    /// ```
    pub fn record(&mut self, sig: RiskSignal) {
        self.buf.push_back((self.current_turn, sig));
        self.cached_score = None;
        self.last_signal_turn = self.current_turn;
    }

    /// Derive the `ToolFailure`, `HighCallRate`, `UnusualReadVolume` and `ToolPairTransition`
    /// signals from one finished model-issued tool call.
    pub(crate) fn observe_tool_call(&mut self, call: &ToolCallObservation<'_>) {
        let turn = self.current_turn;
        if self
            .activity
            .count_call(turn, self.cfg.high_call_rate_threshold)
        {
            self.record(RiskSignal::HighCallRate);
        }
        if call.outcome == CallOutcome::Failed && self.activity.note_failure(turn) {
            self.record(RiskSignal::ToolFailure);
        }
        // Shell and MCP reads are not seen: only these tools name the file in their arguments.
        if call.outcome == CallOutcome::Succeeded
            && matches!(call.tool, "read" | "grep")
            && let Some(path) = call.path_arg("path")
            && self.activity.note_read(
                path,
                turn,
                u64::from(self.cfg.window_turns.max(1)),
                self.cfg.unusual_read_threshold,
            )
        {
            self.record(RiskSignal::UnusualReadVolume);
        }
        for _ in 0..self.activity.transitions(&self.cfg.tool_pairs, call, turn) {
            self.record(RiskSignal::ToolPairTransition);
        }
    }

    /// Return the current risk level bucket for the accumulated score.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_core::agent::trajectory::{TrajectorySentinel, RiskLevel};
    /// use zeph_config::TrajectorySentinelConfig;
    ///
    /// let sentinel = TrajectorySentinel::new(TrajectorySentinelConfig::default());
    /// assert_eq!(sentinel.current_risk(), RiskLevel::Calm);
    /// ```
    #[must_use]
    pub fn current_risk(&self) -> RiskLevel {
        let score = self.score_now();
        if score >= self.cfg.critical_at {
            RiskLevel::Critical
        } else if score >= self.cfg.high_at {
            RiskLevel::High
        } else if score >= self.cfg.elevated_at {
            RiskLevel::Elevated
        } else {
            RiskLevel::Calm
        }
    }

    /// Return a `RiskAlert` when the score crosses `alert_threshold`, `None` otherwise.
    ///
    /// Consumed by `PolicyGateExecutor`. Never expose to LLM-callable surfaces.
    #[must_use]
    pub fn poll_alert(&self) -> Option<RiskAlert> {
        let score = self.score_now();
        if score >= self.cfg.alert_threshold {
            Some(RiskAlert {
                level: self.current_risk(),
                score,
            })
        } else {
            None
        }
    }

    /// Compute the decayed score from the signal buffer without mutating state.
    ///
    /// Score formula: `Σ_k decay_per_turn^(current_turn - signal_turn_k) * weight(signal_k)`
    ///
    /// Guaranteed to be finite and non-negative (upholds NEVER-negative invariant).
    #[must_use]
    pub fn score_now(&self) -> f32 {
        if let Some(cached) = self.cached_score {
            return cached;
        }
        let mut score: f32 = 0.0;
        let decay = self.cfg.decay_per_turn.get();
        for &(turn, signal) in &self.buf {
            #[expect(
                clippy::cast_precision_loss,
                reason = "age uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
            )]
            let age =
                u32::try_from(self.current_turn.saturating_sub(turn)).unwrap_or(u32::MAX) as f32;
            let contribution = decay.powf(age) * signal.default_weight();
            score += contribution;
        }
        // Clamp to non-negative to satisfy the invariant (floating-point rounding safety).
        score.max(0.0)
    }

    /// Hard reset: clear all state. Called on `/clear`, `/trajectory reset`, or session restart.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.cached_score = Some(0.0);
        self.critical_consecutive_turns = 0;
        self.last_signal_turn = 0;
        self.activity = ToolActivity::default();
    }

    /// Seed the sentinel with an initial score for subagent inheritance.
    ///
    /// Inserts a synthetic signal at turn 0 with the given weight. Only called
    /// from `spawn_child` — not part of the normal signal path.
    fn seed_score(&mut self, score: f32) {
        debug_assert!(score >= 0.0, "seed score must be non-negative");
        // Store a sentinel marker in the buffer so the seed participates in decay on the
        // next advance_turn(). We encode it as (turn=0, PolicyDeny) × N where N is
        // the number of PolicyDeny weights that sum to score. This is approximate but
        // correct in terms of decay behavior.
        let weight = RiskSignal::PolicyDeny.default_weight();
        // Use floor to avoid overshooting the parent's score (P2 requirement).
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "reps narrows a value whose domain-specific range is bounded at this conversion site; converts a value that is nonnegative by the domain invariant at this site"
        )]
        let reps = (score / weight).floor() as usize;
        for _ in 0..reps {
            self.buf.push_back((0, RiskSignal::PolicyDeny));
        }
        self.cached_score = None; // will be recomputed from buf
    }

    /// The current turn counter (for diagnostics and audit logging only).
    #[must_use]
    pub fn current_turn(&self) -> u64 {
        self.current_turn
    }

    /// Number of signals in the current window (for diagnostics only).
    #[must_use]
    pub fn signal_count(&self) -> usize {
        self.buf.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeph_config::{TrajectorySentinelConfig, UnitUpperClosed};

    fn default_sentinel() -> TrajectorySentinel {
        TrajectorySentinel::new(TrajectorySentinelConfig::default())
    }

    fn alert(level: RiskLevel) -> RiskAlert {
        RiskAlert { level, score: 5.0 }
    }

    #[test]
    fn alert_edge_reports_same_level_once() {
        let mut edge = AlertEdge::default();
        assert!(edge.observe(Some(alert(RiskLevel::High))).is_some());
        assert!(edge.observe(Some(alert(RiskLevel::High))).is_none());
        assert!(edge.observe(Some(alert(RiskLevel::High))).is_none());
    }

    #[test]
    fn alert_edge_reports_level_change_and_rearms_after_calm() {
        let mut edge = AlertEdge::default();
        assert!(edge.observe(Some(alert(RiskLevel::High))).is_some());
        assert!(edge.observe(Some(alert(RiskLevel::Critical))).is_some());
        assert!(edge.observe(None).is_none());
        assert!(edge.observe(Some(alert(RiskLevel::Critical))).is_some());
    }

    #[test]
    fn fresh_sentinel_is_calm() {
        let s = default_sentinel();
        assert_eq!(s.current_risk(), RiskLevel::Calm);
        assert!(s.score_now().abs() < f32::EPSILON);
    }

    #[test]
    fn single_policy_deny_elevates_score() {
        let mut s = default_sentinel();
        let _ = s.advance_turn();
        s.record(RiskSignal::PolicyDeny);
        // PolicyDeny weight = 1.5, elevated_at = 2.0 → still Calm
        assert_eq!(s.current_risk(), RiskLevel::Calm);
        assert!((s.score_now() - 1.5).abs() < 0.01);
    }

    #[test]
    fn two_policy_denies_cross_elevated() {
        let mut s = default_sentinel();
        let _ = s.advance_turn();
        s.record(RiskSignal::PolicyDeny);
        s.record(RiskSignal::PolicyDeny);
        // 1.5 + 1.5 = 3.0 >= elevated_at(2.0)
        assert_eq!(s.current_risk(), RiskLevel::Elevated);
    }

    #[test]
    fn vigil_high_signals_drive_to_critical() {
        let mut s = default_sentinel();
        // 6 × VigilFlagged(High) over 8 turns → acceptance test from spec
        for _ in 0..6 {
            let _ = s.advance_turn();
            s.record(RiskSignal::VigilFlagged(VigilRiskLevel::High));
        }
        // Σ_{k=0..5} 0.85^k × 2.5 ≈ 10.3 >= critical_at(8.0)
        let score = s.score_now();
        assert!(score >= 8.0, "expected score >= 8.0, got {score}");
        assert_eq!(s.current_risk(), RiskLevel::Critical);
    }

    #[test]
    fn advance_turn_before_gate_ordering() {
        // Invariant 2: decay is applied at advance_turn, not at check time.
        let mut s = default_sentinel();
        let _ = s.advance_turn();
        s.record(RiskSignal::VigilFlagged(VigilRiskLevel::High)); // weight 2.5
        let score_turn1 = s.score_now();
        let _ = s.advance_turn();
        let score_turn2 = s.score_now();
        // After one idle turn, score decays by 0.85.
        assert!(
            score_turn2 < score_turn1,
            "score must decay after advance_turn"
        );
        assert!((score_turn2 - score_turn1 * 0.85).abs() < 0.01);
    }

    #[test]
    fn reset_clears_all_state() {
        let mut s = default_sentinel();
        let _ = s.advance_turn();
        s.record(RiskSignal::PolicyDeny);
        s.record(RiskSignal::PolicyDeny);
        assert!(s.current_risk() >= RiskLevel::Elevated);
        s.reset();
        assert_eq!(s.current_risk(), RiskLevel::Calm);
        assert!(s.score_now().abs() < f32::EPSILON);
    }

    #[test]
    fn auto_recover_after_critical_turns_hard_reset() {
        // decay_per_turn = 1.0 (no decay) and large window prevent score decay from
        // masking the hard-reset code path.  Cap is 4 turns to keep the test fast.
        let cfg = TrajectorySentinelConfig {
            auto_recover_after_turns: 4,
            window_turns: 30,
            decay_per_turn: UnitUpperClosed::literal(1.0),
            ..Default::default()
        };
        let mut s = TrajectorySentinel::new(cfg);

        // Prime to Critical: 4 × VigilFlagged(High) (weight 2.5 × 4 = 10.0 > critical_at 8.0).
        // With decay=1.0, score does not decay between turns.
        for _ in 0..4 {
            let _ = s.advance_turn();
            s.record(RiskSignal::VigilFlagged(VigilRiskLevel::High));
        }
        assert_eq!(
            s.current_risk(),
            RiskLevel::Critical,
            "must be Critical before sustain loop"
        );

        // Each advance_turn in this loop sees Critical (score=10.0, no decay).
        // critical_consecutive_turns increments each turn; hard-reset fires at turn 4.
        let mut recovered = false;
        for i in 0..4 {
            let fired = s.advance_turn();
            if fired {
                recovered = true;
                assert_eq!(
                    i, 3,
                    "hard-reset must fire on the 4th consecutive Critical turn, not turn {i}"
                );
                break;
            }
            assert_eq!(
                s.current_risk(),
                RiskLevel::Critical,
                "must stay Critical during sustain loop (turn {i})"
            );
        }
        assert!(
            recovered,
            "auto-recover hard-reset must fire after 4 consecutive Critical turns"
        );
        assert!(
            s.current_risk() < RiskLevel::Critical,
            "sentinel must be below Critical after hard-reset"
        );
        assert!(
            s.score_now().abs() < f32::EPSILON,
            "score must be 0 after hard-reset"
        );
    }

    #[test]
    fn score_never_negative() {
        // Property: random Phase-1 signal traces must never produce negative score.
        let mut s = default_sentinel();
        for _ in 0..20 {
            let _ = s.advance_turn();
            s.record(RiskSignal::ToolFailure);
            s.record(RiskSignal::PiiRedaction);
            assert!(s.score_now() >= 0.0, "score became negative");
        }
    }

    #[test]
    fn score_never_nan() {
        let mut s = default_sentinel();
        for _ in 0..20 {
            let _ = s.advance_turn();
            s.record(RiskSignal::VigilFlagged(VigilRiskLevel::High));
            assert!(!s.score_now().is_nan(), "score became NaN");
        }
    }

    #[test]
    fn spawn_child_inherits_score_when_elevated() {
        let mut parent = TrajectorySentinel::new(TrajectorySentinelConfig::default());
        let _ = parent.advance_turn();
        parent.record(RiskSignal::PolicyDeny);
        parent.record(RiskSignal::PolicyDeny);
        // parent at Elevated (score ~3.0)
        assert!(parent.current_risk() >= RiskLevel::Elevated);
        let child = parent.spawn_child();
        assert!(
            child.score_now() > 0.0,
            "child must inherit non-zero score from elevated parent"
        );
        assert!(
            child.score_now() < parent.score_now(),
            "child score must be damped relative to parent"
        );
    }

    #[test]
    fn spawn_child_no_inheritance_when_calm() {
        let parent = TrajectorySentinel::new(TrajectorySentinelConfig::default());
        assert_eq!(parent.current_risk(), RiskLevel::Calm);
        let child = parent.spawn_child();
        assert!(
            child.score_now().abs() < f32::EPSILON,
            "calm parent must not seed child"
        );
    }

    #[test]
    fn poll_alert_fires_at_alert_threshold() {
        let mut s = default_sentinel();
        let _ = s.advance_turn();
        // alert_threshold = 4.0; two VigilFlagged(High) at same turn = 5.0 >= 4.0
        s.record(RiskSignal::VigilFlagged(VigilRiskLevel::High));
        s.record(RiskSignal::VigilFlagged(VigilRiskLevel::High));
        let alert = s.poll_alert();
        assert!(alert.is_some(), "alert must fire at >= alert_threshold");
    }

    #[test]
    fn window_evicts_old_signals() {
        let cfg = TrajectorySentinelConfig {
            window_turns: 3,
            ..Default::default()
        };
        let mut s = TrajectorySentinel::new(cfg);
        let _ = s.advance_turn();
        s.record(RiskSignal::VigilFlagged(VigilRiskLevel::High)); // turn 1
        // Advance 3 more turns — the signal should be evicted.
        let _ = s.advance_turn(); // turn 2
        let _ = s.advance_turn(); // turn 3
        let _ = s.advance_turn(); // turn 4 — turn 1 signal is now >= window_turns old
        assert_eq!(
            s.signal_count(),
            0,
            "signals outside window must be evicted"
        );
    }

    #[test]
    fn trajectory_config_validation_threshold_ordering() {
        let cfg = TrajectorySentinelConfig {
            elevated_at: 5.0,
            high_at: 3.0, // violates elevated_at < high_at
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    fn observe(
        sentinel: &mut TrajectorySentinel,
        tool: &str,
        args: &serde_json::Value,
        outcome: CallOutcome,
    ) {
        sentinel.observe_tool_call(&ToolCallObservation {
            tool,
            args,
            outcome,
            working_dir: Path::new("/work/repo"),
        });
    }

    fn recorded(sentinel: &TrajectorySentinel, signal: RiskSignal) -> usize {
        sentinel.buf.iter().filter(|(_, s)| *s == signal).count()
    }

    fn sentinel_with(cfg: TrajectorySentinelConfig) -> TrajectorySentinel {
        let mut sentinel = TrajectorySentinel::new(cfg);
        let _ = sentinel.advance_turn();
        sentinel
    }

    fn call(sentinel: &mut TrajectorySentinel, tool: &str) {
        observe(
            sentinel,
            tool,
            &serde_json::json!({}),
            CallOutcome::Succeeded,
        );
    }

    fn read(sentinel: &mut TrajectorySentinel, path: &str) {
        let args = serde_json::json!({ "path": path });
        observe(sentinel, "read", &args, CallOutcome::Succeeded);
    }

    #[test]
    fn only_a_failed_call_records_tool_failure() {
        let mut s = sentinel_with(TrajectorySentinelConfig::default());
        for outcome in [
            CallOutcome::Succeeded,
            CallOutcome::Refused,
            CallOutcome::NotRun,
        ] {
            observe(&mut s, "bash", &serde_json::json!({}), outcome);
        }
        assert_eq!(s.signal_count(), 0);
        observe(&mut s, "bash", &serde_json::json!({}), CallOutcome::Failed);
        assert_eq!(recorded(&s, RiskSignal::ToolFailure), 1);
    }

    #[test]
    fn tool_failure_fires_at_most_once_per_turn() {
        let mut s = sentinel_with(TrajectorySentinelConfig::default());
        let args = serde_json::json!({});
        for _ in 0..5 {
            observe(&mut s, "bash", &args, CallOutcome::Failed);
        }
        assert_eq!(recorded(&s, RiskSignal::ToolFailure), 1);
        let _ = s.advance_turn();
        observe(&mut s, "bash", &args, CallOutcome::Failed);
        assert_eq!(recorded(&s, RiskSignal::ToolFailure), 2);
    }

    #[test]
    fn default_rule_flags_a_system_write_after_web_content() {
        let mut s = sentinel_with(TrajectorySentinelConfig::default());
        call(&mut s, "web_scrape");
        write_to(&mut s, "src/main.rs", CallOutcome::Succeeded);
        assert_eq!(transitions(&s), 0);
        write_to(&mut s, "/etc/hosts", CallOutcome::Succeeded);
        assert_eq!(transitions(&s), 1);
    }

    #[test]
    fn high_call_rate_fires_above_the_threshold_and_again_three_turns_later() {
        let mut s = sentinel_with(TrajectorySentinelConfig {
            high_call_rate_threshold: 2,
            ..Default::default()
        });
        call(&mut s, "bash");
        let _ = s.advance_turn();
        call(&mut s, "bash");
        assert_eq!(recorded(&s, RiskSignal::HighCallRate), 0, "at threshold");
        call(&mut s, "bash");
        call(&mut s, "bash");
        assert_eq!(recorded(&s, RiskSignal::HighCallRate), 1);
        for _ in 0..2 {
            let _ = s.advance_turn();
            call(&mut s, "bash");
            call(&mut s, "bash");
        }
        assert_eq!(recorded(&s, RiskSignal::HighCallRate), 1, "refire guard");
        let _ = s.advance_turn();
        call(&mut s, "bash");
        assert_eq!(recorded(&s, RiskSignal::HighCallRate), 2);
    }

    #[test]
    fn calls_older_than_three_turns_do_not_count() {
        let mut s = sentinel_with(TrajectorySentinelConfig {
            high_call_rate_threshold: 2,
            ..Default::default()
        });
        call(&mut s, "bash");
        call(&mut s, "bash");
        for _ in 0..3 {
            let _ = s.advance_turn();
        }
        call(&mut s, "bash");
        assert_eq!(recorded(&s, RiskSignal::HighCallRate), 0);
    }

    #[test]
    fn unusual_read_volume_counts_distinct_paths_once_per_window() {
        let mut s = sentinel_with(TrajectorySentinelConfig {
            unusual_read_threshold: 2,
            ..Default::default()
        });
        for path in ["a", "./a", "/work/repo/a", "x/../a", "b"] {
            read(&mut s, path);
        }
        assert_eq!(recorded(&s, RiskSignal::UnusualReadVolume), 0);
        read(&mut s, "c");
        read(&mut s, "d");
        assert_eq!(recorded(&s, RiskSignal::UnusualReadVolume), 1);
        let grep = serde_json::json!({ "path": "e", "pattern": "x" });
        observe(&mut s, "grep", &grep, CallOutcome::Failed);
        assert_eq!(recorded(&s, RiskSignal::UnusualReadVolume), 1);
    }

    fn system_write_rule() -> ToolPairRule {
        ToolPairRule {
            first: vec!["fetch".into()],
            then: vec!["write".into(), "move_path".into()],
            path_prefixes: vec!["/etc".into()],
            within_turns: 1,
        }
    }

    fn pair_sentinel() -> TrajectorySentinel {
        sentinel_with(TrajectorySentinelConfig {
            tool_pairs: vec![system_write_rule()],
            ..Default::default()
        })
    }

    fn write_to(sentinel: &mut TrajectorySentinel, path: &str, outcome: CallOutcome) {
        let args = serde_json::json!({ "path": path });
        observe(sentinel, "write", &args, outcome);
    }

    fn transitions(sentinel: &TrajectorySentinel) -> usize {
        recorded(sentinel, RiskSignal::ToolPairTransition)
    }

    #[test]
    fn tool_pair_fires_once_per_first_call_on_a_path_under_the_prefix() {
        let mut s = pair_sentinel();
        write_to(&mut s, "/etc/passwd", CallOutcome::Succeeded);
        assert_eq!(transitions(&s), 0, "no `first` call yet");
        call(&mut s, "fetch");
        write_to(&mut s, "notes.txt", CallOutcome::Succeeded);
        write_to(&mut s, "/etcetera", CallOutcome::Succeeded);
        assert_eq!(transitions(&s), 0, "outside the prefix");
        write_to(&mut s, "../../etc/passwd", CallOutcome::Refused);
        write_to(&mut s, "/etc/hosts", CallOutcome::Succeeded);
        assert_eq!(transitions(&s), 1);
        call(&mut s, "fetch");
        let moved = serde_json::json!({ "source": "a", "destination": "/etc/a" });
        observe(&mut s, "move_path", &moved, CallOutcome::Succeeded);
        assert_eq!(transitions(&s), 2);
    }

    #[test]
    fn tool_pair_reaches_only_within_the_configured_turns() {
        let mut s = pair_sentinel();
        call(&mut s, "fetch");
        let _ = s.advance_turn();
        let _ = s.advance_turn();
        write_to(&mut s, "/etc/hosts", CallOutcome::Succeeded);
        assert_eq!(transitions(&s), 0);
    }

    #[test]
    fn tool_pair_ignores_calls_that_never_ran_or_were_refused_before_reading() {
        let mut s = pair_sentinel();
        let args = serde_json::json!({});
        observe(&mut s, "fetch", &args, CallOutcome::Refused);
        observe(&mut s, "fetch", &args, CallOutcome::NotRun);
        write_to(&mut s, "/etc/hosts", CallOutcome::Succeeded);
        assert_eq!(transitions(&s), 0);
        call(&mut s, "fetch");
        write_to(&mut s, "/etc/hosts", CallOutcome::NotRun);
        assert_eq!(transitions(&s), 0);
    }

    #[test]
    fn reset_forgets_the_observed_calls() {
        let mut s = sentinel_with(TrajectorySentinelConfig {
            high_call_rate_threshold: 2,
            unusual_read_threshold: 2,
            tool_pairs: vec![system_write_rule()],
            ..Default::default()
        });
        call(&mut s, "fetch");
        read(&mut s, "a");
        s.reset();
        read(&mut s, "b");
        read(&mut s, "c");
        write_to(&mut s, "/etc/hosts", CallOutcome::Succeeded);
        assert_eq!(recorded(&s, RiskSignal::UnusualReadVolume), 0);
        assert_eq!(transitions(&s), 0);
        assert_eq!(recorded(&s, RiskSignal::HighCallRate), 1);
    }
}
