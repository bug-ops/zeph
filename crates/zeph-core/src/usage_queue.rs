// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Calls made outside the turn loop, waiting for an agent to charge them.
//!
//! Subsystems that run beside the turn (memory, skills, learning, quality, security checks,
//! session resume) have no [`CostTracker`](crate::cost::CostTracker). Their providers are
//! [metered](zeph_llm::any::AnyProvider::metered) into a [`UsageQueue`], which the agent drains
//! through its one recording path at turn end and at shutdown, so every request is charged and
//! written to `usage_records` exactly once.

use std::sync::Arc;

use parking_lot::Mutex;
#[cfg(feature = "scheduler")]
use tokio::sync::Notify;
use zeph_common::money::Cents;
use zeph_llm::any::AnyProvider;
use zeph_llm::provider::{ResponseUsage, TokenUsage};
use zeph_llm::{CallUsage, UsageSink};
use zeph_memory::UsageSource;
use zeph_subagent::{BudgetGate, DailyLimitReached};

use crate::cost::CostTracker;

/// Upper bound on calls waiting to be charged; a queue nobody drains must not grow forever.
const MAX_QUEUED_CALLS: usize = 4096;

/// A queue of billed calls, shared between the providers that report them and the agent that
/// charges them.
///
/// Clones share the queue.
///
/// # Examples
///
/// ```
/// use zeph_core::UsageQueue;
/// use zeph_llm::any::AnyProvider;
/// use zeph_llm::ollama::OllamaProvider;
/// use zeph_memory::UsageSource;
///
/// let queue = UsageQueue::default();
/// let provider =
///     AnyProvider::Ollama(OllamaProvider::new("http://localhost:11434", "m".into(), "e".into()));
/// assert!(queue.meter(provider, UsageSource::Background).is_metered());
/// ```
#[derive(Debug, Clone, Default)]
pub struct UsageQueue {
    calls: Arc<Mutex<Vec<(UsageSource, CallUsage)>>>,
    #[cfg(feature = "scheduler")]
    budget_stops: Arc<BudgetStops>,
}

/// Plan sub-agents stopped by the daily limit.
///
/// They send no task event, so this is how the scheduler learns that their tasks will not finish.
/// Entries name the sub-agent, so one left over from an earlier plan run matches nothing.
#[cfg(feature = "scheduler")]
#[derive(Debug, Default)]
pub(crate) struct BudgetStops {
    handles: Mutex<Vec<String>>,
    reported: Notify,
}

#[cfg(feature = "scheduler")]
impl BudgetStops {
    /// Record that the sub-agent `handle_id` stopped and wake the waiter.
    pub(crate) fn report(&self, handle_id: String) {
        self.handles.lock().push(handle_id);
        self.reported.notify_one();
    }

    /// Wait for a report; one made while nobody was waiting completes the next call.
    pub(crate) async fn wait(&self) {
        self.reported.notified().await;
    }

    /// Take the reported sub-agents.
    pub(crate) fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.handles.lock())
    }
}

impl UsageQueue {
    /// A sink that queues each reported call under `source`.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_core::UsageQueue;
    /// use zeph_memory::UsageSource;
    ///
    /// let sink = UsageQueue::default().sink(UsageSource::Background);
    /// // Hand `sink` to a component that reports its own calls.
    /// # drop(sink);
    /// ```
    #[must_use]
    pub fn sink(&self, source: UsageSource) -> UsageSink {
        let queue = Arc::clone(&self.calls);
        Arc::new(move |call| {
            let mut queue = queue.lock();
            if queue.len() < MAX_QUEUED_CALLS {
                queue.push((source, call));
            } else if !merge_embedding(&mut queue, source, &call) {
                tracing::warn!("usage queue full, dropping the usage of one call");
            }
        })
    }

    /// Return `provider` reporting every call into this queue under `source`.
    #[must_use]
    pub fn meter(&self, provider: AnyProvider, source: UsageSource) -> AnyProvider {
        provider.metered(self.sink(source))
    }

    /// Take the queued calls.
    pub(crate) fn take(&self) -> Vec<(UsageSource, CallUsage)> {
        std::mem::take(&mut *self.calls.lock())
    }

    /// Price of the queued calls that are not charged yet.
    fn pending_cost(&self, tracker: &CostTracker) -> Cents {
        self.calls
            .lock()
            .iter()
            .fold(Cents::ZERO, |mut total, (_, call)| {
                let tokens = billed_tokens(&call.usage);
                total += tracker.price_of(&call.model, tokens, call.usage.speed);
                total
            })
    }

    /// Where plan sub-agents stopped by the daily limit are reported to the scheduler.
    #[cfg(feature = "scheduler")]
    pub(crate) fn budget_stops(&self) -> Arc<BudgetStops> {
        Arc::clone(&self.budget_stops)
    }
}

/// Add the tokens of an embedding call to a queued call of the same source, provider and model.
///
/// Bulk indexing can fill the queue; merging keeps it billed. Returns `false` for a call with
/// output tokens and when there is no matching entry.
fn merge_embedding(
    queue: &mut [(UsageSource, CallUsage)],
    source: UsageSource,
    call: &CallUsage,
) -> bool {
    let embedding =
        call.usage.output == 0 && call.usage.cache.is_none() && call.usage.auxiliary.is_none();
    if !embedding {
        return false;
    }
    let entry = queue.iter_mut().rev().find(|(queued_source, queued)| {
        *queued_source == source
            && queued.provider_name == call.provider_name
            && queued.model == call.model
            && queued.usage.output == 0
            && queued.usage.speed == call.usage.speed
    });
    let Some((_, queued)) = entry else {
        return false;
    };
    queued.usage.input = queued.usage.input.saturating_add(call.usage.input);
    queued.latency_ms = queued.latency_ms.saturating_add(call.latency_ms);
    true
}

/// Every token of one call that is priced: top-level, cache and auxiliary counters.
pub(crate) fn billed_tokens(usage: &ResponseUsage) -> TokenUsage {
    let cache = usage.cache.unwrap_or_default();
    TokenUsage {
        input: usage.input,
        output: usage.output,
        cache_read: cache.read,
        cache_write: cache.creation,
    } + usage.auxiliary.unwrap_or_default()
}

/// The daily cost limit as sub-agent loops see it: recorded spend plus the calls still queued.
///
/// Sub-agent calls stay queued until the parent drains them, so the tracker alone lags behind.
pub(crate) struct DailyBudgetGate {
    tracker: Arc<CostTracker>,
    own: UsageQueue,
    others: Vec<UsageQueue>,
}

impl DailyBudgetGate {
    /// Gate on `tracker`, counting the calls queued in `own` and in every queue of `others`.
    pub(crate) fn new(
        tracker: Arc<CostTracker>,
        own: UsageQueue,
        others: impl IntoIterator<Item = UsageQueue>,
    ) -> Self {
        Self {
            tracker,
            own,
            others: others.into_iter().collect(),
        }
    }
}

impl BudgetGate for DailyBudgetGate {
    fn check(&self) -> Result<(), DailyLimitReached> {
        let budget = self.tracker.budget();
        let Some(limit) = budget.limit() else {
            return Ok(());
        };
        // Recorded spend first: a drain in between can then only undercount, never stop early.
        let mut spent = self.tracker.current_spend();
        for queue in std::iter::once(&self.own).chain(&self.others) {
            spent += queue.pending_cost(&self.tracker);
        }
        if budget.is_exhausted(spent) {
            return Err(DailyLimitReached { spent, limit });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use zeph_common::money::CentsPer1k;

    use super::*;
    use crate::cost::{DailyBudget, ModelPricing};

    fn priced_tracker(limit_cents: f64) -> Arc<CostTracker> {
        Arc::new(
            CostTracker::new(DailyBudget::Limited(Cents::new(limit_cents))).with_pricing(
                "m",
                ModelPricing {
                    prompt_cents_per_1k: CentsPer1k::new(1.0),
                    completion_cents_per_1k: CentsPer1k::new(1.0),
                    cache_read_cents_per_1k: CentsPer1k::new(0.0),
                    cache_write_cents_per_1k: CentsPer1k::new(0.0),
                },
            ),
        )
    }

    fn call(input: u64) -> CallUsage {
        CallUsage {
            provider_name: "p".into(),
            provider_kind: "cloud",
            model: "m".into(),
            usage: ResponseUsage {
                input,
                ..ResponseUsage::default()
            },
            latency_ms: 1,
            ttft_ms: None,
        }
    }

    /// Regression for #7379: queued, not yet charged calls count against the limit.
    #[tokio::test]
    async fn gate_counts_queued_calls_of_every_queue() {
        let own = UsageQueue::default();
        let shared = UsageQueue::default();
        let gate = DailyBudgetGate::new(priced_tracker(2.0), own.clone(), [shared.clone()]);
        assert!(gate.check().is_ok());

        own.sink(UsageSource::Background)(call(1000));
        assert!(gate.check().is_ok(), "1 of 2 cents is spent");

        shared.sink(UsageSource::Background)(call(1000));
        let stop = gate.check().expect_err("2 of 2 cents are queued");
        assert_eq!(stop.limit, Cents::new(2.0));
        assert_eq!(
            own.take().len(),
            1,
            "checking must not consume queued calls"
        );
    }

    /// Regression for #7327: a full queue keeps the tokens of further embedding calls.
    #[test]
    fn full_queue_merges_embeddings_and_drops_other_calls() {
        let queue = UsageQueue::default();
        let sink = queue.sink(UsageSource::Background);
        for _ in 0..MAX_QUEUED_CALLS {
            sink(call(1));
        }
        sink(call(10));
        let mut chat = call(100);
        chat.usage.output = 1;
        sink(chat);

        let calls = queue.take();
        assert_eq!(calls.len(), MAX_QUEUED_CALLS);
        let input: u64 = calls.iter().map(|(_, c)| c.usage.input).sum();
        assert_eq!(input, MAX_QUEUED_CALLS as u64 + 10);
    }
}
