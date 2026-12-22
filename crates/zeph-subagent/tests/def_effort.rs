// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #6917: `effort` in the sub-agent definition frontmatter.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use zeph_config::ThinkingEffort;
use zeph_subagent::SubAgentDef;

fn def(extra: &str) -> Result<SubAgentDef, zeph_subagent::SubAgentError> {
    SubAgentDef::parse(&format!(
        "---\nname: worker\ndescription: d\n{extra}---\nbody\n"
    ))
}

#[test]
fn parse_effort_is_read_from_frontmatter() {
    assert_eq!(
        def("effort: high\n").unwrap().effort,
        Some(ThinkingEffort::High)
    );
    assert_eq!(def("").unwrap().effort, None);
}

#[test]
fn parse_unknown_effort_is_rejected() {
    let err = def("effort: extreme\n").unwrap_err().to_string();
    assert!(err.contains("extreme"), "{err}");
}
