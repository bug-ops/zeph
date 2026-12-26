// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Verifies that the shipped `default.toml` copies stay in step.
//!
//! The copies are not byte-identical (they have different verbosity levels), but every key added
//! to `McpConfig` must appear in each as a commented-out default so users can discover it, and
//! the `[cost]` values must match the code defaults whichever copy they start from.

#[expect(clippy::expect_used, reason = "fixture failures fail the test")]
fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent() // zeph-config → crates
        .and_then(|p| p.parent()) // crates → workspace root
        .expect("failed to find workspace root")
        .to_owned()
}

const DEFAULT_TOML_PATHS: &[&str] = &[
    "config/default.toml",
    "crates/zeph-core/config/default.toml",
];

fn read_default_tomls() -> Vec<(String, String)> {
    let root = workspace_root();
    DEFAULT_TOML_PATHS
        .iter()
        .map(|rel| {
            let full = root.join(rel);
            let content = std::fs::read_to_string(&full)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", full.display()));
            (full.display().to_string(), content)
        })
        .collect()
}

#[test]
fn default_toml_mcp_section_has_max_connect_attempts() {
    for (path, content) in read_default_tomls() {
        assert!(
            content.contains("max_connect_attempts"),
            "missing 'max_connect_attempts' in {path}"
        );
    }
}

#[test]
fn default_toml_mcp_section_has_startup_retry_backoff_ms() {
    for (path, content) in read_default_tomls() {
        assert!(
            content.contains("startup_retry_backoff_ms"),
            "missing 'startup_retry_backoff_ms' in {path}"
        );
    }
}

#[test]
fn default_toml_mcp_section_has_tool_timeout_secs() {
    for (path, content) in read_default_tomls() {
        assert!(
            content.contains("tool_timeout_secs"),
            "missing 'tool_timeout_secs' in {path}"
        );
    }
}

#[test]
fn default_toml_cost_section_matches_code_defaults() {
    let expected = zeph_config::CostConfig::default();
    for (path, content) in read_default_tomls() {
        let table: toml::Table =
            toml::from_str(&content).unwrap_or_else(|e| panic!("failed to parse {path}: {e}"));
        let cost: zeph_config::CostConfig = table["cost"]
            .clone()
            .try_into()
            .unwrap_or_else(|e| panic!("invalid [cost] in {path}: {e}"));
        assert_eq!(cost.enabled, expected.enabled, "cost.enabled in {path}");
        assert_eq!(
            cost.max_daily_cents, expected.max_daily_cents,
            "cost.max_daily_cents in {path}"
        );
    }
}
