// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7270 `--migrate-config`: unknown values are left for startup to report, and the
//! step is idempotent.

mod migrate_common;

use migrate_common::{guardrail, migrate_all, quarantine};

#[test]
fn migrate_security_providers_is_idempotent_and_keeps_unknown_values() {
    let src = "[[llm.providers]]\nname = \"local\"\ntype = \"ollama\"\n\n\
               [security.guardrail]\nenabled = true\nprovider = \"ollama\"\n";
    let once = migrate_all(src);
    assert_eq!(guardrail(&once, "provider").as_deref(), Some("local"));
    assert_eq!(migrate_all(&once), once);
    assert_eq!(
        quarantine(&once, "model"),
        None,
        "a disabled control gets no key"
    );

    let unknown = migrate_all(
        "[[llm.providers]]\nname = \"local\"\ntype = \"ollama\"\n\n\
         [security.guardrail]\nenabled = true\nprovider = \"mistyped\"\n",
    );
    assert_eq!(guardrail(&unknown, "provider").as_deref(), Some("mistyped"));
}
