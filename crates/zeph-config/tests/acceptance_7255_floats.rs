// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7516 (`pii_enabled` default) and #7255 (bad floats are rejected at load).

use zeph_config::{ClassifiersConfig, Config};

/// Loads the dumped defaults with `key = value` set in the table `section`.
#[expect(clippy::unwrap_used, reason = "a failed fixture step fails the test")]
fn load_with(section: &[&str], key: &str, value: &str) -> Result<Config, String> {
    let mut doc: toml_edit::DocumentMut = Config::dump_defaults().unwrap().parse().unwrap();
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for name in section {
        table = table
            .entry(name)
            .or_insert_with(toml_edit::table)
            .as_table_like_mut()
            .unwrap();
    }
    table.insert(key, toml_edit::Item::Value(value.parse().unwrap()));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, doc.to_string()).unwrap();
    Config::load(&path).map_err(|e| e.to_string())
}

fn assert_rejected(section: &[&str], key: &str, good: &str, bad: &[&str]) {
    load_with(section, key, good).unwrap_or_else(|e| panic!("{key} = {good} must load: {e}"));
    for value in bad {
        match load_with(section, key, value) {
            Ok(_) => panic!("{key} = {value} must be rejected"),
            Err(error) => assert!(error.contains(key), "{key} = {value}: {error}"),
        }
    }
}

#[test]
fn classifiers_pii_enabled_defaults_to_true_and_the_master_switch_stays_off() {
    let omitted: ClassifiersConfig = toml::from_str("").unwrap();
    for config in [omitted, ClassifiersConfig::default()] {
        assert!(config.pii_enabled);
        assert!(!config.enabled);
    }
}

#[test]
fn load_rejects_non_finite_or_out_of_range_fractions() {
    assert_rejected(&["skills"], "cosine_weight", "0.5", &["nan", "5.0", "-0.1"]);
    assert_rejected(
        &["skills"],
        "confusability_threshold",
        "0.5",
        &["nan", "5.0"],
    );
    assert_rejected(&["classifiers"], "pii_threshold", "0.8", &["nan", "1.5"]);
}

#[test]
fn load_rejects_nan_infinite_and_negative_weights_and_rates() {
    assert_rejected(
        &["llm", "router", "asi"],
        "penalty_weight",
        "0.3",
        &["nan", "inf", "-1.0"],
    );
    assert_rejected(
        &["mcp", "trust_calibration"],
        "decay_rate_per_day",
        "0.01",
        &["nan", "-1.0"],
    );
}
