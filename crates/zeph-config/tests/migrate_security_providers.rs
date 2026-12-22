// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7270 `--migrate-config`: type strings in the guardrail and quarantine
//! provider keys are rewritten to entry names.

mod migrate_common;

use migrate_common::{guardrail, migrate_all, quarantine};

const POOL: &str = "[[llm.providers]]\nname = \"main\"\ntype = \"claude\"\n\n\
                    [[llm.providers]]\nname = \"local\"\ntype = \"ollama\"\n\n";

#[test]
fn migrate_type_string_is_rewritten_to_the_entry_name() {
    let out = migrate_all(&format!(
        "{POOL}[security.content_isolation.quarantine]\nenabled = true\nmodel = \"ollama\"\n"
    ));
    assert_eq!(quarantine(&out, "model").as_deref(), Some("local"));
}

#[test]
fn migrate_absent_key_keeps_the_provider_of_the_old_default() {
    let out = migrate_all(&format!(
        "{POOL}[security.content_isolation.quarantine]\nenabled = true\n"
    ));
    assert_eq!(quarantine(&out, "model").as_deref(), Some("main"));
}

#[test]
fn migrate_unmatched_old_default_is_removed() {
    let out = migrate_all(
        "[[llm.providers]]\nname = \"main\"\ntype = \"claude\"\n\n\
         [security.guardrail]\nenabled = true\nprovider = \"ollama\"\n",
    );
    assert_eq!(guardrail(&out, "provider"), None);
}
