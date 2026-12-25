// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7351 (typed connect outcome) and #7353 (typed OAuth causes).
//!
//! Assumed API: `zeph_mcp::{ConnectStatus, FailureReason}` next to `ServerConnectOutcome`, with
//! `FailureReason::new(&str)` and `FailureReason::as_str()`.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use std::collections::HashMap;
use std::error::Error as _;
use std::time::Duration;

use zeph_mcp::policy::PolicyEnforcer;
use zeph_mcp::{
    ConnectStatus, FailureReason, McpError, McpErrorCode, McpManager, McpTransport, McpTrustLevel,
    ServerEntry,
};

#[test]
fn failure_reason_masks_secrets_and_is_bounded() {
    let secret = "sk-ant-REDACTED";
    let reason = FailureReason::new(&format!("auth failed for token {secret}"));
    assert!(!reason.as_str().contains(secret), "{}", reason.as_str());
    assert!(reason.as_str().contains("auth failed"));

    let long = FailureReason::new(&"x".repeat(10_000));
    assert!(long.as_str().chars().count() <= 513);
}

#[tokio::test]
async fn failed_connection_reports_a_failed_status_with_a_reason() {
    let entry = ServerEntry {
        id: "broken".into(),
        transport: McpTransport::Stdio {
            command: "nonexistent-mcp-binary".into(),
            args: Vec::new(),
            env: HashMap::new(),
        },
        timeout: Duration::from_secs(2),
        trust_level: McpTrustLevel::Untrusted,
        tool_allowlist: None,
        allow_untrusted_without_allowlist: false,
        expected_tools: Vec::new(),
        roots: Vec::new(),
        tool_metadata: HashMap::new(),
        elicitation_enabled: false,
        elicitation_timeout_secs: 120,
        env_isolation: false,
        media_passthrough: false,
    };
    let manager = McpManager::new(vec![entry], vec![], PolicyEnforcer::new(vec![]));

    let (tools, outcomes) = manager.connect_all().await;

    assert_eq!(tools.len(), 0);
    let [outcome] = outcomes.as_slice() else {
        panic!("one outcome expected: {outcomes:?}");
    };
    match &outcome.status {
        ConnectStatus::Failed { reason } => assert_ne!(reason.as_str(), ""),
        ConnectStatus::Connected { .. } => panic!("must not be connected"),
    }
}

#[test]
fn callback_bind_error_keeps_the_io_cause() {
    let error = McpError::OAuthCallbackBind {
        server_id: "github".into(),
        source: std::io::Error::from(std::io::ErrorKind::AddrInUse),
    };
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .unwrap();
    assert_eq!(source.kind(), std::io::ErrorKind::AddrInUse);
    assert_eq!(error.code(), Some(McpErrorCode::AuthFailure));
    assert!(!error.code().unwrap().is_retryable());
    assert!(error.to_string().contains("github"), "{error}");
}
