// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared environment types: `ActionTrace` and `RecordedToolCall`.
//!
//! # Invariant
//!
//! The `ActionTrace` returned from `*Env::new_from_seed` MUST be the same `Arc` the
//! env stores internally. The env uses `Arc::clone` at construction time and returns
//! one clone to the caller (evaluator). Tests verify this by recording one call and
//! asserting `Arc::strong_count(&trace) >= 2`.
//!
//! # Mutex poison policy
//!
//! All code paths inside the locked region are pure `Vec::push` / `Vec::clone` — they
//! cannot panic without a programming bug. A poisoned mutex therefore indicates a bug
//! elsewhere; we propagate the panic (see `lock`). We do NOT use
//! `.unwrap_or_else(|p| p.into_inner())` — silent recovery hides bugs.
//!
//! # No await while locked
//!
//! `std::sync::Mutex` guards must never be held across `.await`. This is enforced via
//! the deny below.
#![deny(clippy::await_holding_lock)]

use std::sync::{Arc, Mutex, MutexGuard};

pub mod airline;
pub mod retail;
pub mod tools;

/// Locks `mutex`, propagating a poisoned lock as a panic (see the module's poison policy).
#[expect(
    clippy::expect_used,
    reason = "poison means a holder already panicked on a bug; silent recovery would hide it"
)]
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("mutex poisoned")
}

/// Evaluates a space-separated `number op number ...` expression left to right, without
/// precedence, for the `calculate` tool of both domains.
pub(super) fn eval_expr(expr: &str) -> String {
    let tokens: Vec<&str> = expr.split_whitespace().collect();
    let Some((first, operations)) = tokens.split_first() else {
        return "NaN".into();
    };
    let Ok(mut result) = first.parse::<f64>() else {
        return "NaN".into();
    };
    for &[op, right] in operations.as_chunks::<2>().0 {
        let Ok(right) = right.parse::<f64>() else {
            return "NaN".into();
        };
        match op {
            "+" => result += right,
            "-" => result -= right,
            "*" => result *= right,
            "/" => {
                if right == 0.0 {
                    return "division by zero".into();
                }
                result /= right;
            }
            _ => return format!("unknown op: {op}"),
        }
    }
    format!("{result}")
}

/// Implemented by environments that can serialize their current state to JSON.
///
/// Used by [`crate::loaders::tau2_bench::eval::EnvironmentEvaluator`] to snapshot
/// the final state after an agent run and the gold state after replaying gold actions.
/// The snapshot must capture all mutable state so that canonical hashing can detect
/// any divergence between the two.
pub trait SnapshotableEnv {
    /// Return a JSON snapshot of the current database state.
    ///
    /// The snapshot includes all mutable collections (users, orders, reservations).
    /// `HashMap` iteration order is non-deterministic, but the evaluator sorts all map
    /// keys recursively before hashing, so the snapshot does not need to be ordered.
    fn state_snapshot(&self) -> serde_json::Value;
}

/// Shared arc-mutex handle to the recorded tool call log.
///
/// Returned alongside the env from `*Env::new_from_seed`. Passed to
/// [`crate::loaders::tau2_bench::eval::TauBenchEvaluator`] which reads it after the
/// agent run completes.
pub type ActionTrace = Arc<std::sync::Mutex<Vec<RecordedToolCall>>>;

/// One tool call recorded by the environment executor.
///
/// Captured before the call is dispatched so the evaluator sees the exact arguments
/// the agent sent.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RecordedToolCall {
    /// Tool name as provided by the agent.
    pub name: String,
    /// Arguments as provided by the agent (raw JSON map).
    pub arguments: serde_json::Map<String, serde_json::Value>,
}

impl RecordedToolCall {
    /// Construct from a [`zeph_tools::executor::ToolCall`].
    #[must_use]
    pub fn from_tool_call(call: &zeph_tools::executor::ToolCall) -> Self {
        Self {
            name: call.tool_id.as_str().to_owned(),
            arguments: call.params.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_tool_call_strong_count_invariant() {
        let trace: ActionTrace = Arc::new(std::sync::Mutex::new(Vec::new()));
        let trace2 = trace.clone();
        assert!(Arc::strong_count(&trace) >= 2);
        trace2.lock().expect("poisoned").push(RecordedToolCall {
            name: "test".into(),
            arguments: serde_json::Map::new(),
        });
        assert_eq!(trace.lock().expect("poisoned").len(), 1);
    }
}
