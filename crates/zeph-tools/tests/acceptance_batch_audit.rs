// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7349: the audit base constructor and typed error labels.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use zeph_tools::executor::CallAttribution;
use zeph_tools::{
    AuditEntry, AuditErrorCategory, AuditErrorDomain, AuditResult, ErrorDomain, ToolErrorCategory,
    ToolName,
};

#[test]
fn audit_entry_new_sets_only_the_three_arguments() {
    let entry = AuditEntry::new(
        ToolName::new("shell"),
        AuditResult::Timeout,
        CallAttribution::for_caller("alice"),
    );
    let json = serde_json::to_value(&entry).unwrap();
    let object = json.as_object().unwrap();
    assert_ne!(entry.timestamp, "");
    assert_eq!(object["tool"], "shell");
    assert_eq!(object["result"]["type"], "timeout");
    assert_eq!(object["caller_id"], "alice");
    assert_eq!(object["command"], "");
    assert_eq!(object["duration_ms"], 0);
    let keys: Vec<&str> = object.keys().map(String::as_str).collect();
    for key in keys {
        assert!(
            [
                "timestamp",
                "tool",
                "command",
                "result",
                "duration_ms",
                "caller_id"
            ]
            .contains(&key),
            "unexpected field {key}"
        );
    }
}

#[test]
fn audit_error_labels_keep_the_logged_strings() {
    let categories = [
        (AuditErrorCategory::PreExecutionBlock, "pre_execution_block"),
        (AuditErrorCategory::OutOfScope, "out_of_scope"),
        (
            AuditErrorCategory::TrajectoryCriticalDowngrade,
            "trajectory_critical_downgrade",
        ),
        (
            AuditErrorCategory::TrajectoryAutoRecover,
            "trajectory_auto_recover",
        ),
        (AuditErrorCategory::VigilBlocked, "vigil_blocked"),
        (AuditErrorCategory::VigilSanitized, "vigil_sanitized"),
        (AuditErrorCategory::MediaRejected, "media_rejected"),
        (
            AuditErrorCategory::from(ToolErrorCategory::PolicyBlocked),
            "policy_blocked",
        ),
    ];
    for (category, label) in categories {
        assert_eq!(category.label(), label);
        assert_eq!(serde_json::to_value(category).unwrap(), label);
    }
    let domains = [
        (AuditErrorDomain::Security, "security"),
        (AuditErrorDomain::from(ErrorDomain::Action), "action"),
        (AuditErrorDomain::from(ErrorDomain::System), "system"),
    ];
    for (domain, label) in domains {
        assert_eq!(domain.label(), label);
        assert_eq!(serde_json::to_value(domain).unwrap(), label);
    }
}
