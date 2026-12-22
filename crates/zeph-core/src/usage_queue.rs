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
use zeph_llm::any::AnyProvider;
use zeph_llm::{CallUsage, UsageSink};
use zeph_memory::UsageSource;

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
pub struct UsageQueue(Arc<Mutex<Vec<(UsageSource, CallUsage)>>>);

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
        let queue = Arc::clone(&self.0);
        Arc::new(move |call| {
            let mut queue = queue.lock();
            if queue.len() >= MAX_QUEUED_CALLS {
                tracing::warn!("usage queue full, dropping the usage of one call");
                return;
            }
            queue.push((source, call));
        })
    }

    /// Return `provider` reporting every call into this queue under `source`.
    #[must_use]
    pub fn meter(&self, provider: AnyProvider, source: UsageSource) -> AnyProvider {
        provider.metered(self.sink(source))
    }

    /// Take the queued calls.
    pub(crate) fn take(&self) -> Vec<(UsageSource, CallUsage)> {
        std::mem::take(&mut *self.0.lock())
    }
}
