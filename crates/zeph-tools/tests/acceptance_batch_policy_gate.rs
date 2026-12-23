// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7365: an adversarial policy gate with no policies makes no LLM call.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use zeph_tools::adversarial_policy::PolicyDecision;
use zeph_tools::{PolicyLlmClient, PolicyMessage, PolicyValidator};

#[derive(Default)]
struct Counting(AtomicUsize);

impl PolicyLlmClient for Counting {
    fn chat<'a>(
        &'a self,
        _messages: &'a [PolicyMessage],
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok("ack".to_owned())))
    }
}

#[tokio::test]
async fn validate_with_no_policies_allows_without_llm_call() {
    for fail_open in [false, true] {
        let validator =
            PolicyValidator::new(Vec::new(), Duration::from_secs(1), fail_open, Vec::new());
        let llm = Counting::default();
        let decision = validator
            .validate("shell", &serde_json::Map::new(), &llm)
            .await;
        assert!(matches!(decision, PolicyDecision::Allow), "{decision:?}");
        assert_eq!(llm.0.load(Ordering::SeqCst), 0, "fail_open = {fail_open}");
    }
}
