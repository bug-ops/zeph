// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7391: the key is migrated away when written as a dotted or inline key.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use zeph_config::migrate::MIGRATIONS;

fn live_value(source: &str) -> Option<toml::Value> {
    let migrated = MIGRATIONS.iter().fold(source.to_owned(), |current, step| {
        step.apply(&current).unwrap().output
    });
    let doc: toml::Table = toml::from_str(&migrated).unwrap();
    doc.get("security")?
        .get("trajectory")?
        .get("subagent_inheritance_factor")
        .cloned()
}

#[test]
fn migration_drops_the_key_in_dotted_and_inline_form() {
    for source in [
        "[security]\ntrajectory.subagent_inheritance_factor = 0.3\n",
        "[security]\ntrajectory = { subagent_inheritance_factor = 0.3, high_at = 4.0 }\n",
    ] {
        assert_eq!(live_value(source), None, "{source}");
    }
}
