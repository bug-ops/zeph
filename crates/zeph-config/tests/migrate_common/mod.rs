// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Runs the whole migration registry and reads back the security provider keys.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use zeph_config::migrate::MIGRATIONS;

pub fn migrate_all(src: &str) -> String {
    MIGRATIONS.iter().fold(src.to_owned(), |toml, step| {
        step.apply(&toml).unwrap().output
    })
}

fn lookup(out: &str, path: &[&str]) -> Option<String> {
    let mut value: &toml::Value = &toml::Value::Table(toml::from_str(out).unwrap());
    for key in path {
        value = value.get(key)?;
    }
    value.as_str().map(str::to_owned)
}

pub fn quarantine(out: &str, key: &str) -> Option<String> {
    lookup(out, &["security", "content_isolation", "quarantine", key])
}

pub fn guardrail(out: &str, key: &str) -> Option<String> {
    lookup(out, &["security", "guardrail", key])
}
