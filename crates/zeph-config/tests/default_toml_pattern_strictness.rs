// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance test for #7319: every `pattern_strictness` value named in the default config parses.
#![expect(clippy::expect_used, reason = "fixture failures fail the test")]

use zeph_config::PatternStrictness;

#[derive(serde::Deserialize)]
struct Wrapper {
    #[expect(dead_code, reason = "only deserialization matters")]
    v: PatternStrictness,
}

#[test]
fn default_toml_lists_only_parseable_pattern_strictness_values() {
    let text = include_str!("../config/default.toml");
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.contains("pattern_strictness"))
        .expect("key is documented");
    let block: String = lines[at.saturating_sub(3)..=at + 3]
        .iter()
        .filter(|l| l.trim_start().starts_with('#'))
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let values: Vec<&str> = block.split('"').skip(1).step_by(2).collect();
    assert!(
        values.len() >= 3,
        "expected the three values, got {values:?} in {block}"
    );
    for value in values {
        let parsed = toml::from_str::<Wrapper>(&format!("v = \"{value}\""));
        assert!(parsed.is_ok(), "documented value {value:?} does not parse");
    }
}
