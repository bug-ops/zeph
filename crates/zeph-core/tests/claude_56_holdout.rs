// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Holdout acceptance tests for #7276: the shipped default config names the 5.6 default model.

#[test]
fn shipped_default_toml_names_no_sonnet_55_default() {
    let src = include_str!("../config/default.toml");
    assert!(
        src.contains("claude-sonnet-5-6"),
        "default.toml must mention claude-sonnet-5-6"
    );
}
