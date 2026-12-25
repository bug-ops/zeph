// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7391 (the dead `subagent_inheritance_factor` key is migrated away) and
//! #7385 (a Claude provider entry warns that `base_url` is ignored).
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use std::sync::{Arc, Mutex};

use zeph_config::migrate::MIGRATIONS;
use zeph_config::{Config, ProviderEntry};

fn migrate(source: &str) -> String {
    MIGRATIONS.iter().fold(source.to_owned(), |current, step| {
        step.apply(&current).unwrap().output
    })
}

const OLD: &str = "[security.trajectory]\nsubagent_inheritance_factor = 0.5\nhigh_at = 4.0\n";

fn live_keys(toml_src: &str) -> Vec<&str> {
    toml_src
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect()
}

#[test]
fn migration_drops_subagent_inheritance_factor() {
    let migrated = migrate(OLD);
    assert!(
        !live_keys(&migrated)
            .iter()
            .any(|line| line.contains("subagent_inheritance_factor")),
        "{migrated}"
    );
    assert!(migrated.contains("high_at = 4.0"), "{migrated}");
    assert_eq!(migrate(&migrated), migrated);
}

#[test]
fn defaults_no_longer_carry_the_removed_key() {
    let dumped = Config::dump_defaults().unwrap();
    assert!(!dumped.contains("subagent_inheritance_factor"), "{dumped}");
}

/// Records the message and field text of every event.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<String>>>);

struct Text<'a>(&'a mut String);

impl tracing::field::Visit for Text<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl tracing::Subscriber for Capture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut text = String::new();
            event.record(&mut Text(&mut text));
            self.0.lock().unwrap().push(text);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn base_url_warnings(entry: &str) -> Vec<String> {
    let entry: ProviderEntry = toml::from_str(entry).unwrap();
    let capture = Capture::default();
    tracing::subscriber::with_default(capture.clone(), || entry.validate().unwrap());
    let events = capture.0.lock().unwrap();
    events
        .iter()
        .filter(|event| event.contains("base_url"))
        .cloned()
        .collect()
}

#[test]
fn claude_entry_warns_only_when_base_url_is_set() {
    let warnings = base_url_warnings(
        "type = \"claude\"\nname = \"main\"\nbase_url = \"http://proxy.invalid\"\n",
    );
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(
        base_url_warnings("type = \"claude\"\nname = \"main\"\n"),
        Vec::<String>::new()
    );
}
