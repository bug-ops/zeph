// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7351: other secret shapes are masked in a failure reason.

use zeph_mcp::FailureReason;

#[test]
fn failure_reason_masks_url_credentials_and_platform_tokens() {
    let token = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";
    let reason = FailureReason::new(&format!(
        "connect https://user:hunter2pass@host.invalid/mcp failed, token {token}"
    ));
    assert!(
        !reason.as_str().contains("hunter2pass"),
        "{}",
        reason.as_str()
    );
    assert!(!reason.as_str().contains(token), "{}", reason.as_str());
}
