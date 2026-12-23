// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7365: a policy file that failed to load never reaches the LLM.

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
        Box::pin(std::future::ready(Ok("ALLOW".to_owned())))
    }
}

#[tokio::test]
async fn validate_after_load_failure_still_allows_exempt_tools() {
    let validator = PolicyValidator::load_failed(
        Duration::from_secs(1),
        false,
        vec!["memory_search".to_owned()],
    );
    let llm = Counting::default();
    let decision = validator
        .validate("memory_search", &serde_json::Map::new(), &llm)
        .await;
    assert!(matches!(decision, PolicyDecision::Allow), "{decision:?}");
    assert_eq!(llm.0.load(Ordering::SeqCst), 0);
}
