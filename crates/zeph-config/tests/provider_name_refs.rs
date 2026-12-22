// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7270: one case-insensitive resolver, and security controls that name
//! an unknown provider are rejected.
#![expect(clippy::unwrap_used, reason = "fixture failures fail the test")]

use zeph_config::Config;
use zeph_config::providers::ProviderName;

fn config() -> Config {
    let mut cfg = Config::default();
    cfg.llm.providers =
        vec![toml::from_str("name = \"fast\"\ntype = \"ollama\"\nmodel = \"m\"").unwrap()];
    cfg
}

#[test]
fn validate_provider_ref_differing_only_in_case_is_accepted() {
    let mut cfg = config();
    cfg.validate().expect("baseline config is valid");
    cfg.memory.tiers.scene_provider = ProviderName::new("Fast");
    cfg.validate().expect("`Fast` names the `fast` entry");
}

#[test]
fn validate_enabled_guardrail_with_unknown_provider_fails() {
    let mut cfg = config();
    cfg.security.guardrail = toml::from_str("enabled = true\nprovider = \"ollama\"").unwrap();
    let err = cfg.validate().expect_err("a type string is not a name");
    assert!(
        err.to_string().contains("security.guardrail.provider"),
        "{err}"
    );
}

#[test]
fn validate_enabled_quarantine_with_unknown_provider_fails() {
    let mut cfg = config();
    cfg.security.content_isolation.quarantine =
        toml::from_str("enabled = true\nmodel = \"nope\"").unwrap();
    let err = cfg.validate().expect_err("unknown provider");
    assert!(
        err.to_string()
            .contains("security.content_isolation.quarantine.model"),
        "{err}"
    );
}

#[test]
fn validate_enabled_nli_with_unknown_provider_fails() {
    let mut cfg = config();
    cfg.security.content_isolation.nli =
        toml::from_str("enabled = true\nprovider = \"nope\"").unwrap();
    let err = cfg.validate().expect_err("unknown provider");
    assert!(
        err.to_string()
            .contains("security.content_isolation.nli.provider"),
        "{err}"
    );
}

#[test]
fn validate_enabled_causal_ipi_with_unknown_provider_fails() {
    let mut cfg = config();
    cfg.security.causal_ipi = toml::from_str("enabled = true\nprovider = \"nope\"").unwrap();
    let err = cfg.validate().expect_err("unknown provider");
    assert!(
        err.to_string().contains("security.causal_ipi.provider"),
        "{err}"
    );
}

#[test]
fn validate_disabled_nli_and_causal_ipi_ignore_an_unknown_provider() {
    let mut cfg = config();
    cfg.security.content_isolation.nli = toml::from_str("provider = \"nope\"").unwrap();
    cfg.security.causal_ipi = toml::from_str("provider = \"nope\"").unwrap();
    cfg.validate().expect("disabled controls are not checked");
}
