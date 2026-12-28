// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Token usage accounting for ACP sessions.
//!
//! Gated behind the `unstable-session-usage` feature. Per-turn token deltas (from
//! `LoopbackEvent::Usage` events) are reported as `token_usage` session updates to clients that
//! advertise `session.tokenUsage`, while [`SessionUsageAccumulator`] tracks lifetime totals used
//! to populate the session-close usage summary. Isolating this type keeps the feature's
//! surface out of the main agent dispatch logic in [`super`].

use agent_client_protocol as acp;
use zeph_common::money::Cents;
use zeph_llm::provider::TokenUsage;

/// The `token_usage` update for the tokens of one model call.
pub(super) fn token_usage_update(call: TokenUsage) -> acp::v1::schema::TokenUsage {
    let total = call.input.saturating_add(call.output);
    // thought_tokens: not tracked — providers may fold them into output_tokens
    let usage = acp::v1::schema::Usage::new(total)
        .input_tokens(call.input)
        .output_tokens(call.output)
        .cached_read_tokens((call.cache_read > 0).then_some(call.cache_read))
        .cached_write_tokens((call.cache_write > 0).then_some(call.cache_write));
    acp::v1::schema::TokenUsage::new(usage)
}

/// Per-session token and cost totals used to populate the session-close usage summary.
///
/// Token fields accumulate per-call deltas. `last_cost_cents` and `last_context_window`
/// are overwritten on each update (already-cumulative / most-recent-valid values from
/// `LoopbackEvent::Usage`).
#[derive(Debug, Default, Clone)]
pub(crate) struct SessionUsageAccumulator {
    pub(crate) totals: TokenUsage,
    /// Cumulative cost in USD cents — overwrite on each update, do not sum.
    pub(crate) last_cost_cents: Cents,
    /// Most recent context window size in tokens — overwrite on each update.
    pub(crate) last_context_window: u64,
}

impl SessionUsageAccumulator {
    /// Record one LLM call's token deltas, latest cumulative cost, and context window size.
    pub(crate) fn record(&mut self, usage: TokenUsage, cost_cents: Cents, context_window: u64) {
        self.totals += usage;
        // cost_cents and context_window are snapshot values — overwrite, do not accumulate.
        self.last_cost_cents = cost_cents;
        self.last_context_window = context_window;
    }
}

#[cfg(test)]
mod tests {
    use super::{Cents, SessionUsageAccumulator, TokenUsage, token_usage_update};

    #[test]
    fn session_accumulator_sums_tokens_and_overwrites_cost_and_context_window() {
        let mut acc = SessionUsageAccumulator::default();
        acc.record(
            TokenUsage {
                input: 100,
                output: 50,
                cache_read: 10,
                cache_write: 5,
            },
            Cents::new(1.5),
            128_000,
        );
        // cost and context_window must overwrite
        acc.record(
            TokenUsage {
                input: 200,
                output: 80,
                ..TokenUsage::default()
            },
            Cents::new(3.0),
            64_000,
        );
        assert_eq!(
            acc.totals,
            TokenUsage {
                input: 300,
                output: 130,
                cache_read: 10,
                cache_write: 5,
            }
        );
        assert_eq!(acc.last_cost_cents, Cents::new(3.0));
        assert_eq!(acc.last_context_window, 64_000);
    }

    #[test]
    fn session_accumulator_default_is_zero() {
        let acc = SessionUsageAccumulator::default();
        assert_eq!(acc.totals, TokenUsage::default());
        assert_eq!(acc.last_cost_cents, Cents::ZERO);
        assert_eq!(acc.last_context_window, 0);
    }

    #[test]
    fn token_usage_update_reports_counts_of_one_call() {
        let u = token_usage_update(TokenUsage {
            input: 100,
            output: 50,
            cache_read: 10,
            cache_write: 0,
        })
        .usage;
        assert_eq!(u.total_tokens, 150);
        assert_eq!(u.input_tokens, Some(100));
        assert_eq!(u.output_tokens, Some(50));
        assert_eq!(u.cached_read_tokens, Some(10));
        assert_eq!(u.cached_write_tokens, None);
        assert_eq!(u.thought_tokens, None);
    }
}
